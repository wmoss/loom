//! Server-side semantic syntax highlighting for the change viewer.
//!
//! Every rendered diff line is tokenized here, in Rust, over the *full* file:
//! a hunk at line 8,500 inside a multi-line comment highlights exactly the
//! way it would in an editor, because the lexical state is walked from line 1
//! with [`syntect`] and the pure-Rust `two-face` syntax set (no C oniguruma).
//! Spans use **UTF-16 code-unit offsets**, so the browser renders a line with
//! a plain `text.slice(span.start, span.end)` and Unicode or emoji content
//! can never shift a token.
//!
//! Correctness beats coverage: unknown languages, binary bytes, oversized
//! files, and overlong lines degrade to plain rendering (a missing
//! highlight), never a wrong one. Results are memoized in a small bounded
//! LRU cache keyed on the content's SHA-256, so snapshot refreshes re-render
//! for free while the underlying file is unchanged.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

use sha2::{Digest as _, Sha256};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};
use weaver_api::{HighlightClassDto, HighlightSpanDto, InlineChangeSpanDto};

/// Above this size a whole file renders plain.
pub const MAX_HIGHLIGHT_FILE_BYTES: usize = 2 * 1024 * 1024;
/// Above this many lines a whole file renders plain.
pub const MAX_HIGHLIGHT_LINES: usize = 50_000;
/// A single line longer than this renders plain (minified JS, data blobs).
pub const MAX_HIGHLIGHT_LINE_BYTES: usize = 4_096;
/// Word-diff emphasis is skipped on lines beyond the render bound, where the
/// served text is already truncated.
const MAX_WORD_DIFF_LINE_BYTES: usize = 2_048;
/// LRU bounds for the token cache.
const CACHE_MAX_ENTRIES: usize = 64;
const CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Token table for one full file, indexed by 0-based line (`index 0` is
/// line 1). `None` per line renders that line plain.
pub type LineTokens = Vec<Option<Vec<HighlightSpanDto>>>;

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// The highlight language name for a repo-relative path (the Sublime syntax
/// name, e.g. `Rust`, `TypeScript`, `TOML`), when one is known.
pub fn language_for_path(path: &[u8]) -> Option<String> {
    resolve_syntax(path, None).map(|syntax| syntax.name.clone())
}

/// Highlight every line of a full file, or `None` when it cannot be done
/// correctly: unknown language, binary bytes, invalid UTF-8, or a file over
/// the size/line ceilings. Never wrong — plain beats incorrect.
pub fn highlight_for_file(content: &str, path: &[u8]) -> Option<Arc<LineTokens>> {
    if content.contains('\0') || content.len() > MAX_HIGHLIGHT_FILE_BYTES {
        return None;
    }
    if content.lines().count() > MAX_HIGHLIGHT_LINES {
        return None;
    }
    let syntax = resolve_syntax(path, content.lines().next())?;
    let key = (content_sha256(content), syntax.name.clone());
    if let Some(tokens) = cache_get(&key) {
        return Some(tokens);
    }
    let tokens = Arc::new(highlight_lines(content, syntax));
    cache_insert(key, tokens.clone());
    Some(tokens)
}

/// Intra-line word-diff emphasis between a paired deletion and addition
/// line: the exact words that differ, as UTF-16 spans on each side.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WordDiffSpans {
    /// Removed words, on the deletion line.
    pub old: Vec<InlineChangeSpanDto>,
    /// Added words, on the addition line.
    pub new: Vec<InlineChangeSpanDto>,
}

/// Compute word-level change spans with [`similar`]'s word differ. Blank on
/// identical lines, overlong lines, or when either side is empty.
pub fn word_diff(old: &str, new: &str) -> WordDiffSpans {
    let mut spans = WordDiffSpans::default();
    if old == new || old.is_empty() || new.is_empty() {
        return spans;
    }
    if old.len() > MAX_WORD_DIFF_LINE_BYTES || new.len() > MAX_WORD_DIFF_LINE_BYTES {
        return spans;
    }
    let diff = similar::TextDiff::from_words(old, new);
    let mut old_pos = 0_u32;
    let mut new_pos = 0_u32;
    for change in diff.iter_all_changes() {
        let width: u32 = change.value().chars().map(|ch| ch.len_utf16() as u32).sum();
        match change.tag() {
            similar::ChangeTag::Equal => {
                old_pos += width;
                new_pos += width;
            }
            similar::ChangeTag::Delete => {
                push_merged(&mut spans.old, old_pos, old_pos + width);
                old_pos += width;
            }
            similar::ChangeTag::Insert => {
                push_merged(&mut spans.new, new_pos, new_pos + width);
                new_pos += width;
            }
        }
    }
    spans
}

fn content_sha256(content: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hasher.finalize().into()
}

/// Resolve a repo-relative path (plus an optional first line for shebang
/// detection) to a known syntax. Paths that are not valid UTF-8, or name no
/// known language, stay plain.
fn resolve_syntax(path: &[u8], first_line: Option<&str>) -> Option<&'static SyntaxReference> {
    let path = std::str::from_utf8(path).ok()?;
    let set: &'static SyntaxSet = &SYNTAX_SET;
    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match file_name {
        "Dockerfile" | "Containerfile" => return set.find_syntax_by_name("Dockerfile"),
        "Makefile" | "GNUmakefile" => return set.find_syntax_by_name("Makefile"),
        "CMakeLists.txt" => {
            if let Some(syntax) = set.find_syntax_by_name("CMake") {
                return Some(syntax);
            }
        }
        "Rakefile" | "Gemfile" => {
            if let Some(syntax) = set.find_syntax_by_name("Ruby") {
                return Some(syntax);
            }
        }
        _ => {}
    }
    if let Some((_, extension)) = file_name.rsplit_once('.') {
        if !extension.is_empty() {
            if let Some(syntax) = set.find_syntax_by_extension(&extension.to_ascii_lowercase()) {
                return Some(syntax);
            }
        }
    }
    if let Some(line) = first_line {
        if let Some(syntax) = set.find_syntax_by_first_line(line) {
            return Some(syntax);
        }
    }
    None
}

/// Walk the whole file once, keeping exact per-line lexical state.
fn highlight_lines(content: &str, syntax: &'static SyntaxReference) -> LineTokens {
    let set: &'static SyntaxSet = &SYNTAX_SET;
    let lines = lines_with_newline(content);
    let mut table = Vec::with_capacity(lines.len());
    let mut state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut classifier = ScopeClassifier::default();
    for line in lines.iter() {
        let line: &str = line;
        let clean_len = line.trim_end_matches(['\n', '\r']).len();
        let ops = match state.parse_line(line, set) {
            Ok(ops) => ops,
            // A parsing failure corrupts the lexical state; everything from
            // here on renders plain rather than wrong.
            Err(_) => {
                let remaining = lines.len() - table.len();
                table.resize(remaining, None);
                break;
            }
        };
        let mut spans = Vec::new();
        let mut pos = 0_usize;
        let mut broken = false;
        for (op_pos, op) in ops {
            if op_pos > pos {
                if let Some(cls) = classifier.classify(&stack) {
                    push_byte_span(&mut spans, pos, op_pos.min(clean_len), cls, line, clean_len);
                }
                pos = op_pos;
            }
            if stack.apply(&op).is_err() {
                broken = true;
                break;
            }
        }
        if !broken && pos < clean_len {
            if let Some(cls) = classifier.classify(&stack) {
                push_byte_span(&mut spans, pos, clean_len, cls, line, clean_len);
            }
        }
        // Overlong lines render plain; the state still advances so later
        // lines keep their correct context.
        table.push((!broken && clean_len <= MAX_HIGHLIGHT_LINE_BYTES).then_some(spans));
    }
    table
}

/// Add a run's span, merging with the previous one when the class continues
/// and the text is contiguous. Byte offsets are converted to UTF-16 code
/// units against the raw line, the exact units the served text preserves.
fn push_byte_span(
    spans: &mut Vec<HighlightSpanDto>,
    start: usize,
    end: usize,
    cls: HighlightClassDto,
    line: &str,
    clean_len: usize,
) {
    if start >= end || start >= clean_len {
        return;
    }
    let end = end.min(clean_len);
    let (start, end) = match (byte_to_utf16(line, start), byte_to_utf16(line, end)) {
        (Some(start), Some(end)) if start < end => (start, end),
        _ => return,
    };
    if let Some(last) = spans.last_mut() {
        if last.cls == cls && last.end == start {
            last.end = end;
            return;
        }
    }
    spans.push(HighlightSpanDto { start, end, cls });
}

/// Convert a byte offset in a line to a UTF-16 code-unit offset. `None` when
/// the offset is not on a char boundary (never the case for parser ops, but
/// guarded rather than sliced blindly).
fn byte_to_utf16(line: &str, byte: usize) -> Option<u32> {
    if byte > line.len() || !line.is_char_boundary(byte) {
        return None;
    }
    Some(line[..byte].chars().map(|ch| ch.len_utf16() as u32).sum())
}

fn push_merged(spans: &mut Vec<InlineChangeSpanDto>, start: u32, end: u32) {
    if start >= end {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.end == start {
            last.end = end;
            return;
        }
    }
    spans.push(InlineChangeSpanDto { start, end });
}

fn lines_with_newline(content: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = content;
    while let Some(index) = rest.find('\n') {
        lines.push(&rest[..=index]);
        rest = &rest[index + 1..];
    }
    if !rest.is_empty() {
        lines.push(rest);
    }
    lines
}

/// Classifies scope stacks to semantic classes, innermost scope first, with
/// a per-file memo so each distinct scope builds its string once.
#[derive(Default)]
struct ScopeClassifier {
    cache: HashMap<Scope, Option<HighlightClassDto>>,
}

impl ScopeClassifier {
    fn classify(&mut self, stack: &ScopeStack) -> Option<HighlightClassDto> {
        for scope in stack.as_slice().iter().rev() {
            if let Some(cls) = *self
                .cache
                .entry(*scope)
                .or_insert_with(|| classify_scope(&scope.build_string()))
            {
                return Some(cls);
            }
        }
        None
    }
}

/// Map a Sublime dot-joined scope (e.g. `keyword.control.rust`) to a class.
/// Specific patterns come before generic ones so `keyword.operator` wins
/// over `keyword`; unmatched scopes fall through to enclosing ones.
fn classify_scope(scope: &str) -> Option<HighlightClassDto> {
    use HighlightClassDto as H;
    const RULES: &[(&str, HighlightClassDto)] = &[
        ("comment", H::Comment),
        ("punctuation.definition.string", H::String),
        ("string", H::String),
        ("constant.numeric", H::Number),
        ("constant.character.escape", H::String),
        ("variable.language", H::Keyword),
        ("variable.function", H::Function),
        ("constant", H::Constant),
        ("keyword.operator", H::Operator),
        ("keyword", H::Keyword),
        ("storage.modifier", H::Keyword),
        ("storage.type", H::Keyword),
        ("storage", H::Keyword),
        ("entity.name.function", H::Function),
        ("entity.name.tag", H::Tag),
        ("entity.other.attribute-name", H::Attribute),
        ("entity.name.type", H::Type),
        ("entity.name.class", H::Type),
        ("entity.name.struct", H::Type),
        ("entity.name.enum", H::Type),
        ("entity.name.interface", H::Type),
        ("entity.name", H::Type),
        ("support.function", H::Function),
        ("support.class", H::Type),
        ("support.type", H::Type),
        ("support.constant", H::Constant),
        ("variable.parameter", H::Variable),
        ("variable.other", H::Variable),
        ("variable", H::Variable),
        ("punctuation", H::Punctuation),
        ("markup.heading", H::Type),
        ("markup", H::Meta),
        ("meta", H::Meta),
    ];
    RULES
        .iter()
        .find(|(needle, _)| scope.contains(needle))
        .map(|(_, cls)| *cls)
}

// --- Bounded LRU cache ------------------------------------------------------

struct CacheEntry {
    tokens: Arc<LineTokens>,
    approx_bytes: usize,
}

#[derive(Default)]
struct TokenCache {
    entries: HashMap<([u8; 32], String), CacheEntry>,
    order: VecDeque<([u8; 32], String)>,
    bytes: usize,
}

static CACHE: LazyLock<Mutex<TokenCache>> = LazyLock::new(|| Mutex::new(TokenCache::default()));

impl TokenCache {
    fn evict(&mut self) {
        while self.entries.len() >= CACHE_MAX_ENTRIES || self.bytes > CACHE_MAX_BYTES {
            let Some(key) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(entry.approx_bytes);
            }
        }
    }
}

fn cache_get(key: &([u8; 32], String)) -> Option<Arc<LineTokens>> {
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = cache.entries.get(key) {
        let tokens = entry.tokens.clone();
        if let Some(position) = cache.order.iter().position(|item| item == key) {
            cache.order.remove(position);
            cache.order.push_back(key.clone());
        }
        return Some(tokens);
    }
    None
}

fn cache_insert(key: ([u8; 32], String), tokens: Arc<LineTokens>) {
    let approx_bytes = 8 * tokens.len()
        + tokens
            .iter()
            .flatten()
            .map(|spans| 24 + spans.len() * 12)
            .sum::<usize>()
        + key.1.len();
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // A re-inserted key must not leave a stale position in the LRU order.
    if cache.entries.contains_key(&key) {
        if let Some(position) = cache.order.iter().position(|item| item == &key) {
            cache.order.remove(position);
        }
    } else {
        cache.evict();
    }
    cache.order.push_back(key.clone());
    cache.bytes += approx_bytes;
    if let Some(previous) = cache.entries.insert(
        key,
        CacheEntry {
            tokens,
            approx_bytes,
        },
    ) {
        cache.bytes = cache.bytes.saturating_sub(previous.approx_bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16_len(text: &str) -> u32 {
        text.chars().map(|ch| ch.len_utf16() as u32).sum()
    }

    fn slice_utf16(text: &str, start: u32, end: u32) -> String {
        let mut units = 0_u32;
        let mut out = String::new();
        for ch in text.chars() {
            let width = ch.len_utf16() as u32;
            if units + width > start && units < end {
                out.push(ch);
            }
            units += width;
        }
        assert_eq!(units, utf16_len(text), "line must be fully scanned");
        out
    }

    /// A 5,000-line Rust file whose block comment opens at line 10 and
    /// closes at line 4,900: a hunk deep inside it must highlight with the
    /// comment's lexical state, not a fresh one.
    #[test]
    fn multi_line_comment_highlights_accurately_at_line_4895() {
        let mut file = String::new();
        for _ in 0..9 {
            file.push_str("fn filler() {\n    let value = 42;\n}\n");
        }
        // 27 lines of code so far (9 * 3); pad to start the comment at line 10.
        while file.lines().count() < 9 {
            file.push_str("let pad = 1;\n");
        }
        file.push_str("/* block comment opens here\n");
        while file.lines().count() < 4_899 {
            file.push_str(" * still inside the block comment 12345\n");
        }
        file.push_str(" */\n");
        while file.lines().count() < 5_000 {
            file.push_str("let after = 900;\n");
        }

        let tokens = highlight_for_file(&file, b"src/big.rs").expect("rust highlights");
        assert_eq!(tokens.len(), 5_000);

        // Line 4,895 sits deep inside the block comment.
        let line = 4_895;
        let spans = tokens[line - 1].as_ref().expect("line 4895 has tokens");
        assert!(!spans.is_empty(), "comment line must be highlighted");
        assert!(spans
            .iter()
            .all(|span| span.cls == HighlightClassDto::Comment));
        assert_eq!(spans[0].start, 0);
        assert_eq!(
            spans.last().expect("nonempty").end,
            utf16_len(" * still inside the block comment 12345"),
            "the comment span covers the whole line"
        );

        // Lines outside the comment highlight as ordinary code.
        let code = tokens[4_999 - 1].as_ref().expect("code line has tokens");
        assert!(code
            .iter()
            .any(|span| span.cls != HighlightClassDto::Comment));
    }

    /// Spans are UTF-16 code units: an emoji inside a string literal must be
    /// counted as two units and never split.
    #[test]
    fn utf16_offsets_are_exact_with_multibyte_and_emoji() {
        let line = "let s = \"héllo 🎉 wörld\";";
        let file = format!("fn f() {{\n{line}\n}}\n");
        let tokens = highlight_for_file(&file, b"emoji.rs").expect("rust file highlights");
        let spans = tokens[1].as_ref().expect("line 2 has tokens");

        // Every span slices to real, non-empty text at exact UTF-16 offsets.
        for span in spans {
            let text = slice_utf16(line, span.start, span.end);
            assert!(!text.is_empty());
        }

        // The string literal is one span covering both quotes, with the
        // emoji's two code units wholly inside it.
        let quote_start = utf16_len("let s = ");
        let inner = "héllo 🎉 wörld";
        let expected_end = quote_start + 1 + utf16_len(inner) + 1;
        let literal = spans
            .iter()
            .find(|span| span.cls == HighlightClassDto::String)
            .expect("string literal is highlighted");
        assert_eq!((literal.start, literal.end), (quote_start, expected_end));
        assert_eq!(
            slice_utf16(line, literal.start, literal.end),
            "\"héllo 🎉 wörld\""
        );
    }

    #[test]
    fn oversize_unknown_and_binary_files_render_plain() {
        // Over the line ceiling.
        let mut many = String::new();
        for _ in 0..(MAX_HIGHLIGHT_LINES + 1) {
            many.push_str("let x = 1;\n");
        }
        assert!(highlight_for_file(&many, b"many.rs").is_none());

        // Over the byte ceiling.
        let huge = "x".repeat(MAX_HIGHLIGHT_FILE_BYTES + 1);
        assert!(highlight_for_file(&huge, b"huge.rs").is_none());

        // Unknown language.
        assert!(highlight_for_file("let x = 1;\n", b"weird.zzz").is_none());

        // Binary.
        assert!(highlight_for_file("let x = 1;\0\n", b"bin.rs").is_none());

        // Invalid UTF-8 path bytes.
        assert!(highlight_for_file("plain\n", b"bad\xff.rs").is_none());
    }

    #[test]
    fn overlong_lines_render_plain_but_do_not_break_the_file() {
        let long = "x".repeat(MAX_HIGHLIGHT_LINE_BYTES + 1);
        let file = format!("let a = 1;\n{long}\nlet b = 2;\n");
        let tokens = highlight_for_file(&file, b"long.rs").expect("file still highlights");
        assert!(tokens[0].is_some(), "short lines keep their tokens");
        assert!(
            tokens[1].is_none(),
            "the overlong line renders plain, never wrong"
        );
        assert!(tokens[2].is_some());
    }

    #[test]
    fn known_paths_resolve_languages() {
        assert_eq!(language_for_path(b"src/lib.rs").as_deref(), Some("Rust"));
        assert_eq!(
            language_for_path(b"Dockerfile").as_deref(),
            Some("Dockerfile")
        );
        assert_eq!(language_for_path(b"a/b/main.py").as_deref(), Some("Python"));
        assert_eq!(language_for_path(b"x.lockfile.zzz"), None);
    }

    #[test]
    fn word_diff_marks_the_exact_changed_words() {
        // `similar`'s word tokens are whitespace-delimited runs, so a changed
        // word carries its attached punctuation into the span.
        let spans = word_diff("let x = 1;", "let x = 2;");
        assert_eq!(spans.old, vec![InlineChangeSpanDto { start: 8, end: 10 }]);
        assert_eq!(spans.new, vec![InlineChangeSpanDto { start: 8, end: 10 }]);

        let spans = word_diff("let total = old_value;", "let total = new_value;");
        assert_eq!(
            spans.old,
            vec![InlineChangeSpanDto { start: 12, end: 22 }],
            "`old_value;` is the exact removed word"
        );
        assert_eq!(spans.new, vec![InlineChangeSpanDto { start: 12, end: 22 }]);

        // Emoji offsets are UTF-16 code units.
        let old = "call 🎉();";
        let new = "call 🎉(x);";
        let spans = word_diff(old, new);
        let old_word = utf16_len("call ");
        assert_eq!(
            spans.old,
            vec![InlineChangeSpanDto {
                start: old_word,
                end: utf16_len(old),
            }]
        );
        assert_eq!(
            spans.new,
            vec![InlineChangeSpanDto {
                start: old_word,
                end: utf16_len(new),
            }]
        );

        // Bounds and no-op cases.
        assert_eq!(word_diff("same", "same"), WordDiffSpans::default());
        assert_eq!(word_diff("", "added"), WordDiffSpans::default());
        let long = "x".repeat(MAX_WORD_DIFF_LINE_BYTES + 1);
        assert_eq!(
            word_diff(&long, "short"),
            WordDiffSpans::default(),
            "overlong lines get no emphasis spans"
        );
    }

    #[test]
    fn repeated_files_hit_the_cache_and_the_cache_stays_bounded() {
        let content = "fn one() {\n    let a = 42;\n}\n";
        let first = highlight_for_file(content, b"cached.rs").expect("highlights");
        let second = highlight_for_file(content, b"cached.rs").expect("highlights");
        assert!(
            Arc::ptr_eq(&first, &second),
            "identical content must reuse the cached token table"
        );

        for index in 0..(CACHE_MAX_ENTRIES + 8) {
            let filler = format!("fn f{index}() {{}}\n");
            highlight_for_file(&filler, b"filler.rs");
        }
        let cache = CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(cache.entries.len() <= CACHE_MAX_ENTRIES);
        assert!(cache.bytes <= CACHE_MAX_BYTES);
    }
}
