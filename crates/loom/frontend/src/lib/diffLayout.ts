// Pure row builders for the review diff surface. `ChangeFileDto` hunks plus
// the client's on-demand expanded context (`sessions.changes.content`, held
// as line-number → `ContentLineDto` maps per side) become the exact row list
// the unified and side-by-side tables render — hunk headers, diff lines,
// expanded context, and expand-gap bars with their exact up/down/all
// calculations. Nothing here touches the DOM or the API; the Vue layer in
// Phase 5 maps rows to markup.

import type {
  ChangeFile,
  ChangeHunk,
  ChangeLineKind,
  ContentLine,
  HighlightClass,
  HighlightSpan,
  InlineChangeSpan,
} from '../types';

/** Lines revealed by one expand step / expand-all click. */
export const EXPAND_STEP = 20;
/** A gap this small offers expand-all in one click. */
export const EXPAND_ALL_MAX = 40;

/** An inclusive 1-based line range on one side. */
export interface LineSpan {
  start: number;
  end: number;
}

/** What one expansion request must load: a range on each present side. */
export interface ExpandAction {
  old: LineSpan | null;
  new: LineSpan | null;
}

/** A run of unrendered unchanged lines between rendered content — the
 *  expand bar. `oldRange`/`newRange` name the gap on each side (equal
 *  lengths: an unchanged region), null when that side does not exist
 *  (added/deleted file). */
export interface ExpandGap {
  key: string;
  /** Total lines in the gap. */
  lines: number;
  oldRange: LineSpan | null;
  newRange: LineSpan | null;
  /** The last `EXPAND_STEP` lines of the gap — immediately above the
   *  following hunk, walking upward toward the earlier context or the top
   *  of the file. */
  expandUp: ExpandAction | null;
  /** The first `EXPAND_STEP` lines of the gap — immediately below the
   *  preceding hunk, walking downward toward the later context or the
   *  bottom of the file. */
  expandDown: ExpandAction | null;
  /** The whole gap, offered only while it fits `EXPAND_ALL_MAX`. */
  expandAll: ExpandAction | null;
  /** The gap starts at line 1 (top-of-file expansion). */
  atTop: boolean;
  /** The gap ends at the file's last line (bottom-of-file expansion). */
  atBottom: boolean;
}

/** Client-loaded expanded context: line number → served line, per side. */
export interface ExpandedSides {
  old: Record<number, ContentLine>;
  new: Record<number, ContentLine>;
}

export const NO_EXPANSIONS: ExpandedSides = { old: {}, new: {} };

// --- Hunk header parsing -------------------------------------------------------

interface HunkMeta {
  oldStart: number;
  oldCount: number;
  newStart: number;
  newCount: number;
}

/** Parse `@@ -a[,b] +c[,d] @@ …` — the exact old/new start and count each
 *  hunk covers. An omitted count means one line (git's convention). */
export function parseHunkHeader(header: string): HunkMeta | null {
  const match = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/.exec(header);
  if (!match) return null;
  return {
    oldStart: Number(match[1]),
    oldCount: match[2] === undefined ? 1 : Number(match[2]),
    newStart: Number(match[3]),
    newCount: match[4] === undefined ? 1 : Number(match[4]),
  };
}

/** Hunk starts derived from the rendered lines, for headers that do not
 *  parse (the old side of a pure insertion starts at the last rendered old
 *  line, not at 0). */
function hunkStarts(hunk: ChangeHunk): { oldStart: number | null; newStart: number | null } {
  let oldStart: number | null = null;
  let newStart: number | null = null;
  for (const line of hunk.lines) {
    if (oldStart === null && line.old_line !== null) oldStart = line.old_line;
    if (newStart === null && line.new_line !== null) newStart = line.new_line;
    if (oldStart !== null && newStart !== null) break;
  }
  return { oldStart, newStart };
}

// --- Gap construction -----------------------------------------------------------

function clampSpan(span: LineSpan | null): LineSpan | null {
  if (!span || span.end < span.start) return null;
  return span;
}

function expandAction(
  oldRange: LineSpan | null,
  newRange: LineSpan | null,
  oldSlice: (range: LineSpan) => LineSpan,
  newSlice: (range: LineSpan) => LineSpan,
): ExpandAction | null {
  if (!oldRange && !newRange) return null;
  return {
    old: oldRange ? oldSlice(oldRange) : null,
    new: newRange ? newSlice(newRange) : null,
  };
}

/** Build one gap (a sub-range of unrendered lines) with its exact expand
 *  actions, bounded by the file's true old/new line counts. */
export function buildGap(
  key: string,
  oldRange: LineSpan | null,
  newRange: LineSpan | null,
  oldTotal: number,
  newTotal: number,
): ExpandGap | null {
  oldRange = clampSpan(oldRange);
  newRange = clampSpan(newRange);
  if (!oldRange && !newRange) return null;
  const lines = oldRange
    ? oldRange.end - oldRange.start + 1
    : (newRange as LineSpan).end - (newRange as LineSpan).start + 1;
  // Walking upward: the LAST `EXPAND_STEP` lines, adjacent to the content
  // below the gap (GitHub-style ↑ — expand up from the following hunk).
  const up = expandAction(
    oldRange,
    newRange,
    (r) => ({ start: Math.max(r.start, r.end - EXPAND_STEP + 1), end: r.end }),
    (r) => ({ start: Math.max(r.start, r.end - EXPAND_STEP + 1), end: r.end }),
  );
  // Walking downward: the FIRST `EXPAND_STEP` lines, adjacent to the content
  // above the gap (↓ — expand down from the preceding hunk).
  const down = expandAction(
    oldRange,
    newRange,
    (r) => ({ start: r.start, end: Math.min(r.start + EXPAND_STEP - 1, r.end) }),
    (r) => ({ start: r.start, end: Math.min(r.start + EXPAND_STEP - 1, r.end) }),
  );
  const all =
    lines <= EXPAND_ALL_MAX
      ? expandAction(
          oldRange,
          newRange,
          (r) => r,
          (r) => r,
        )
      : null;
  return {
    key,
    lines,
    oldRange,
    newRange,
    expandUp: up,
    expandDown: down,
    expandAll: all,
    atTop: oldRange ? oldRange.start === 1 : newRange !== null && newRange.start === 1,
    atBottom: oldRange ? oldRange.end === oldTotal : newRange !== null && newRange.end === newTotal,
  };
}

/** Emit the gap region between rendered content: expanded rows for the
 *  contiguous runs already loaded, expand-gap rows for the runs still
 *  missing. `offset` maps an old line number to its new-side twin
 *  (`newLine = oldLine + offset`) inside this unchanged region. */
function emitGapRegion(
  emitGap: (gap: ExpandGap) => void,
  emitExpanded: (oldLine: number | null, newLine: number | null, line: ContentLine) => void,
  expanded: ExpandedSides,
  oldRange: LineSpan | null,
  newRange: LineSpan | null,
  offset: number,
  keyPrefix: string,
  oldTotal: number,
  newTotal: number,
): void {
  if (!oldRange && !newRange) return;
  // Walk the gap on whichever side exists; an unchanged region has equal
  // line counts on both sides, so either walks the same number of steps.
  const first = oldRange?.start ?? (newRange as LineSpan).start;
  const last = oldRange?.end ?? (newRange as LineSpan).end;
  let runStart: number | null = null; // start of the current missing run
  let loadedStart: number | null = null; // start of the current loaded run
  const flushMissing = (upto: number | null) => {
    if (runStart === null || upto === null) return;
    const gap = buildGap(
      `${keyPrefix}:${runStart}`,
      oldRange ? { start: runStart, end: upto } : null,
      newRange ? { start: runStart + offset, end: upto + offset } : null,
      oldTotal,
      newTotal,
    );
    if (gap) emitGap(gap);
    runStart = null;
  };
  const flushLoaded = (upto: number | null) => {
    if (loadedStart === null || upto === null) return;
    for (let n = loadedStart; n <= upto; n++) {
      const oldLine = oldRange ? n : null;
      const newLine = newRange ? n + offset : null;
      const line =
        (oldLine !== null ? expanded.old[oldLine] : undefined) ??
        (newLine !== null ? expanded.new[newLine] : undefined);
      if (line) emitExpanded(oldLine, newLine, line);
    }
    loadedStart = null;
  };
  for (let n = first; n <= last; n++) {
    const loaded =
      (oldRange && expanded.old[n] !== undefined) ||
      (newRange && expanded.new[n + offset] !== undefined);
    if (loaded) {
      flushMissing(n - 1);
      if (loadedStart === null) loadedStart = n;
    } else {
      flushLoaded(n - 1);
      if (runStart === null) runStart = n;
    }
  }
  flushMissing(last);
  flushLoaded(last);
}

// --- Unified rows ----------------------------------------------------------------

export type UnifiedRow =
  | { kind: 'header'; header: string; hunkIndex: number }
  | { kind: 'gap'; gap: ExpandGap }
  | { kind: 'line'; cell: UnifiedLineCell };

export interface UnifiedLineCell {
  kind: ChangeLineKind | 'expanded';
  oldLine: number | null;
  newLine: number | null;
  text: string;
  tokens: HighlightSpan[] | null;
  changedSpans: InlineChangeSpan[];
}

/**
 * The unified (single-column) row list for one file: hunk headers, diff
 * lines with both line numbers, expanded context rows where lines were
 * loaded, and expand-gap bars for everything still unrendered — including
 * the top-of-file and bottom-of-file regions.
 */
export function buildUnifiedRows(
  file: ChangeFile,
  expanded: ExpandedSides = NO_EXPANSIONS,
): UnifiedRow[] {
  const rows: UnifiedRow[] = [];
  if (file.hunks.length === 0) return rows;
  const oldTotal = file.old_line_count;
  const newTotal = file.new_line_count;
  // A truncated file serves bounded hunks only: expanding "context" here
  // would fetch unserved diff lines and paste them as plain context, so the
  // gaps stay hidden until the reviewer loads the full diff (which clears
  // `truncated` and re-arms real expansion).
  const expandable = !file.truncated;
  let lastOld: number | null = null;
  let lastNew: number | null = null;

  const gapBefore = (oldStart: number | null, newStart: number | null) => {
    if (!expandable) return;
    const oldRange =
      oldStart !== null && oldStart - 1 > (lastOld ?? 0)
        ? { start: (lastOld ?? 0) + 1, end: oldStart - 1 }
        : null;
    const newRange =
      newStart !== null && newStart - 1 > (lastNew ?? 0)
        ? { start: (lastNew ?? 0) + 1, end: newStart - 1 }
        : null;
    if (!oldRange && !newRange) return;
    const offset = oldRange && newRange ? newRange.start - oldRange.start : 0;
    emitGapRegion(
      (gap) => rows.push({ kind: 'gap', gap }),
      (oldLine, newLine, line) =>
        rows.push({
          kind: 'line',
          cell: {
            kind: 'expanded',
            oldLine,
            newLine,
            text: line.text,
            tokens: line.tokens,
            changedSpans: [],
          },
        }),
      expanded,
      oldRange,
      newRange,
      offset,
      'gap',
      oldTotal,
      newTotal,
    );
  };

  for (let hunkIndex = 0; hunkIndex < file.hunks.length; hunkIndex++) {
    const hunk = file.hunks[hunkIndex];
    const meta = parseHunkHeader(hunk.header);
    const starts = hunkStarts(hunk);
    gapBefore(meta?.oldStart ?? starts.oldStart, meta?.newStart ?? starts.newStart);
    rows.push({ kind: 'header', header: hunk.header, hunkIndex });
    for (const line of hunk.lines) {
      rows.push({
        kind: 'line',
        cell: {
          kind: line.kind,
          oldLine: line.old_line,
          newLine: line.new_line,
          text: line.text,
          tokens: line.tokens,
          changedSpans: line.changed_spans,
        },
      });
      if (line.old_line !== null) lastOld = line.old_line;
      if (line.new_line !== null) lastNew = line.new_line;
    }
  }

  // The bottom-of-file region: expandable to the file's true last line.
  if (expandable) emitBottom();
  return rows;

  function emitBottom() {
    const oldRange =
      oldTotal > (lastOld ?? 0) ? { start: (lastOld ?? 0) + 1, end: oldTotal } : null;
    const newRange =
      newTotal > (lastNew ?? 0) ? { start: (lastNew ?? 0) + 1, end: newTotal } : null;
    if (!oldRange && !newRange) return;
    const offset = oldRange && newRange ? newRange.start - oldRange.start : 0;
    emitGapRegion(
      (gap) => rows.push({ kind: 'gap', gap }),
      (oldLine, newLine, line) =>
        rows.push({
          kind: 'line',
          cell: {
            kind: 'expanded',
            oldLine,
            newLine,
            text: line.text,
            tokens: line.tokens,
            changedSpans: [],
          },
        }),
      expanded,
      oldRange,
      newRange,
      offset,
      'gap',
      oldTotal,
      newTotal,
    );
  }
}

// --- Side-by-side rows -------------------------------------------------------------

export type SplitRow =
  | { kind: 'header'; header: string; hunkIndex: number }
  | { kind: 'gap'; gap: ExpandGap }
  | { kind: 'pair'; left: SplitLineCell | null; right: SplitLineCell | null };

export interface SplitLineCell {
  kind: ChangeLineKind | 'expanded';
  line: number | null;
  text: string;
  tokens: HighlightSpan[] | null;
  changedSpans: InlineChangeSpan[];
}

/**
 * The side-by-side paired row list for one file: aligned `{ left, right }`
 * pairs — consecutive deletions paired with their adjacent additions
 * index-wise (the shorter run leaves empty cells), context lines on both
 * sides, expanded context paired across the columns, and expand-gap bars
 * spanning both.
 */
export function buildSplitRows(
  file: ChangeFile,
  expanded: ExpandedSides = NO_EXPANSIONS,
): SplitRow[] {
  const rows: SplitRow[] = [];
  if (file.hunks.length === 0) return rows;
  const oldTotal = file.old_line_count;
  const newTotal = file.new_line_count;
  // Truncated files offer Load full diff, not context expansion (see
  // buildUnifiedRows).
  const expandable = !file.truncated;
  let lastOld: number | null = null;
  let lastNew: number | null = null;

  const emitGap = (gap: ExpandGap) => rows.push({ kind: 'gap', gap });
  const emitExpandedPair = (oldLine: number | null, newLine: number | null, line: ContentLine) => {
    rows.push({
      kind: 'pair',
      left:
        oldLine === null
          ? null
          : {
              kind: 'expanded',
              line: oldLine,
              text: line.text,
              tokens: line.tokens,
              changedSpans: [],
            },
      right:
        newLine === null
          ? null
          : {
              kind: 'expanded',
              line: newLine,
              text: line.text,
              tokens: line.tokens,
              changedSpans: [],
            },
    });
  };

  const gapBefore = (oldStart: number | null, newStart: number | null) => {
    if (!expandable) return;
    const oldRange =
      oldStart !== null && oldStart - 1 > (lastOld ?? 0)
        ? { start: (lastOld ?? 0) + 1, end: oldStart - 1 }
        : null;
    const newRange =
      newStart !== null && newStart - 1 > (lastNew ?? 0)
        ? { start: (lastNew ?? 0) + 1, end: newStart - 1 }
        : null;
    if (!oldRange && !newRange) return;
    const offset = oldRange && newRange ? newRange.start - oldRange.start : 0;
    emitGapRegion(
      emitGap,
      emitExpandedPair,
      expanded,
      oldRange,
      newRange,
      offset,
      'gap',
      oldTotal,
      newTotal,
    );
  };

  for (let hunkIndex = 0; hunkIndex < file.hunks.length; hunkIndex++) {
    const hunk = file.hunks[hunkIndex];
    const meta = parseHunkHeader(hunk.header);
    const starts = hunkStarts(hunk);
    gapBefore(meta?.oldStart ?? starts.oldStart, meta?.newStart ?? starts.newStart);
    rows.push({ kind: 'header', header: hunk.header, hunkIndex });

    let deletions: BufferedLineCell[] = [];
    let additions: BufferedLineCell[] = [];
    const flushRuns = () => {
      const width = Math.max(deletions.length, additions.length);
      for (let i = 0; i < width; i++) {
        const del = deletions[i] ?? null;
        const add = additions[i] ?? null;
        rows.push({
          kind: 'pair',
          left: del
            ? {
                kind: 'deletion',
                line: del.line,
                text: del.text,
                tokens: del.tokens,
                changedSpans: del.changedSpans,
              }
            : null,
          right: add
            ? {
                kind: 'addition',
                line: add.line,
                text: add.text,
                tokens: add.tokens,
                changedSpans: add.changedSpans,
              }
            : null,
        });
      }
      deletions = [];
      additions = [];
    };

    for (const line of hunk.lines) {
      if (line.kind === 'deletion') {
        deletions.push({
          line: line.old_line,
          text: line.text,
          tokens: line.tokens,
          changedSpans: line.changed_spans,
        });
      } else if (line.kind === 'addition') {
        additions.push({
          line: line.new_line,
          text: line.text,
          tokens: line.tokens,
          changedSpans: line.changed_spans,
        });
      } else {
        flushRuns();
        rows.push({
          kind: 'pair',
          left: {
            kind: 'context',
            line: line.old_line,
            text: line.text,
            tokens: line.tokens,
            changedSpans: [],
          },
          right: {
            kind: 'context',
            line: line.new_line,
            text: line.text,
            tokens: line.tokens,
            changedSpans: [],
          },
        });
      }
      if (line.old_line !== null) lastOld = line.old_line;
      if (line.new_line !== null) lastNew = line.new_line;
    }
    flushRuns();
  }

  // The bottom-of-file region, paired across both columns.
  if (!expandable) return rows;
  const oldRange = oldTotal > (lastOld ?? 0) ? { start: (lastOld ?? 0) + 1, end: oldTotal } : null;
  const newRange = newTotal > (lastNew ?? 0) ? { start: (lastNew ?? 0) + 1, end: newTotal } : null;
  if (oldRange || newRange) {
    const offset = oldRange && newRange ? newRange.start - oldRange.start : 0;
    emitGapRegion(
      emitGap,
      emitExpandedPair,
      expanded,
      oldRange,
      newRange,
      offset,
      'gap',
      oldTotal,
      newTotal,
    );
  }
  return rows;
}

/** Internal shape used while buffering deletion/addition runs before they
 *  are paired index-wise. */
interface BufferedLineCell {
  line: number | null;
  text: string;
  tokens: HighlightSpan[] | null;
  changedSpans: InlineChangeSpan[];
}

// --- Line token & word-diff renderer ---------------------------------------------

/** One styled stretch of a line: the text slice plus the semantic highlight
 *  class covering it and whether it sits inside a word-diff emphasis span.
 *  Adjacent stretches with identical style arrive already merged. */
export interface LineSegment {
  text: string;
  highlight: HighlightClass | null;
  wordDiff: 'del' | 'add' | null;
}

/**
 * Split a line's text into non-overlapping styled segments using its UTF-16
 * `HighlightSpanDto` tokens and `InlineChangeSpanDto` word-diff spans — the
 * exact offsets the server already computed, so the browser only slices.
 * Overlapping highlight and word-diff spans are handled cleanly: every span
 * edge becomes a boundary, each stretch between boundaries carries the
 * token class covering it plus the word-diff emphasis covering it, and
 * adjacent stretches with identical style merge. Empty and inverted spans
 * are ignored; spans are clamped to the text.
 */
export function renderLineSegments(
  text: string,
  tokens: readonly HighlightSpan[] | null,
  changedSpans: readonly InlineChangeSpan[] = [],
  wordDiffKind: 'del' | 'add' | null = null,
): LineSegment[] {
  const length = text.length;
  if (length === 0) return [];
  const boundaries = new Set<number>([0, length]);
  const clamp = (n: number) => Math.min(Math.max(n, 0), length);
  const validTokens: HighlightSpan[] = [];
  for (const token of tokens ?? []) {
    if (token.start >= token.end) continue;
    const start = clamp(token.start);
    const end = clamp(token.end);
    if (start >= end) continue;
    boundaries.add(start);
    boundaries.add(end);
    validTokens.push({ cls: token.cls, start, end });
  }
  const validChanges: InlineChangeSpan[] = [];
  for (const span of changedSpans) {
    if (span.start >= span.end) continue;
    const start = clamp(span.start);
    const end = clamp(span.end);
    if (start >= end) continue;
    boundaries.add(start);
    boundaries.add(end);
    validChanges.push({ start, end });
  }
  const points = [...boundaries].sort((a, b) => a - b);
  const segments: LineSegment[] = [];
  for (let i = 0; i < points.length - 1; i++) {
    const start = points[i];
    const end = points[i + 1];
    if (end <= start) continue;
    let highlight: HighlightClass | null = null;
    for (const token of validTokens) {
      if (token.start <= start && token.end >= end) {
        highlight = token.cls;
        break;
      }
    }
    let wordDiff: 'del' | 'add' | null = null;
    if (wordDiffKind !== null) {
      for (const span of validChanges) {
        if (span.start <= start && span.end >= end) {
          wordDiff = wordDiffKind;
          break;
        }
      }
    }
    const last = segments[segments.length - 1];
    if (last && last.highlight === highlight && last.wordDiff === wordDiff) {
      last.text += text.slice(start, end);
    } else {
      segments.push({ text: text.slice(start, end), highlight, wordDiff });
    }
  }
  return segments;
}

/** Convenience for a whole served line: diff lines pass their word-diff
 *  kind (deletions `del`, additions `add`); context and expanded lines
 *  pass none. */
export function segmentsOfLine(
  line: { text: string; tokens: HighlightSpan[] | null; changed_spans?: InlineChangeSpan[] },
  wordDiffKind: 'del' | 'add' | null = null,
): LineSegment[] {
  return renderLineSegments(line.text, line.tokens, line.changed_spans ?? [], wordDiffKind);
}
