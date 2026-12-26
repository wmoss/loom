import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import {
  composerRangeRenders,
  composerTextHolds,
  computeLinesSha256,
  exactPositionHolds,
  fileView,
  lineIndex,
  lineIndexFromContent,
  partitionChangeThreads,
  placeChangeAnchor,
  pureSha256Hex,
  relocateAnchorPosition,
  scopeOwnsThread,
} from './reviewPlacement.ts';

const anchor = (over = {}) => ({
  path: { bytes: 'c3JjL2EucnM', display: 'src/a.rs' },
  side: 'new',
  start_line: 2,
  end_line: 3,
  selected: ['let a = 1;', 'let b = 2;'],
  context_before: ['fn main() {'],
  context_after: ['}'],
  hunk_header: '',
  ...over,
});

const lines = (record) => lineIndex(record);

test('step 1: an anchor whose lines render verbatim places in place, fresh', () => {
  const view = fileView(
    true,
    undefined,
    lines({ 1: 'fn main() {', 2: 'let a = 1;', 3: 'let b = 2;', 4: '}' }),
  );
  assert.deepEqual(placeChangeAnchor(anchor(), view, 'all', 'all'), {
    kind: 'placed',
    startLine: 2,
    endLine: 3,
    stale: false,
    relocated: false,
  });
});

test('step 2: a unique content match relocates the anchor, fresh', () => {
  // The block moved down three lines; its recorded position now holds other text.
  const view = fileView(
    true,
    undefined,
    lines({
      1: 'fn main() {',
      2: 'println!("hi");',
      3: '// new line',
      4: 'let a = 1;',
      5: 'let b = 2;',
      6: '}',
    }),
  );
  assert.deepEqual(placeChangeAnchor(anchor(), view, 'all', 'all'), {
    kind: 'placed',
    startLine: 4,
    endLine: 5,
    stale: false,
    relocated: true,
  });
});

test('step 2: ambiguous matches resolve only through recorded context', () => {
  const repeated = ['x = 1;', 'x = 2;'];
  // Two identical blocks, no context to disambiguate: refuse to guess.
  const ambiguous = lines({
    1: 'x = 1;',
    2: 'x = 2;',
    3: 'other',
    4: 'x = 1;',
    5: 'x = 2;',
  });
  const bare = anchor({
    start_line: 3,
    end_line: 4,
    selected: repeated,
    context_before: [],
    context_after: [],
  });
  assert.equal(relocateAnchorPosition(bare, ambiguous), null);
  assert.deepEqual(placeChangeAnchor(bare, fileView(true, undefined, ambiguous), 'all', 'all'), {
    kind: 'placed',
    startLine: 3,
    endLine: 4,
    stale: true,
    relocated: false,
  });

  // With the recorded context, the second match wins uniquely.
  const withContext = anchor({
    start_line: 4,
    end_line: 5,
    selected: repeated,
    context_before: [],
    context_after: ['done()'],
  });
  const contextual = lines({
    1: 'x = 1;',
    2: 'x = 2;',
    3: 'other',
    4: 'x = 1;',
    5: 'x = 2;',
    6: 'done()',
  });
  assert.equal(relocateAnchorPosition(withContext, contextual), 4);
});

test('ambiguous context (both matches score equally) stays unresolved', () => {
  const both = anchor({
    selected: ['x'],
    context_before: ['before'],
    context_after: ['after'],
    start_line: 1,
    end_line: 1,
  });
  const view = lines({
    1: 'x',
    2: 'after',
    3: 'other',
    4: 'x',
    5: 'after',
  });
  assert.equal(relocateAnchorPosition(both, view), null);
});

test('step 3: lines that render with different text place in place, stale', () => {
  const view = fileView(
    true,
    undefined,
    lines({ 1: 'fn main() {', 2: 'let a = 1;', 3: 'let b = 3; !', 4: '}' }),
  );
  assert.deepEqual(placeChangeAnchor(anchor(), view, 'all', 'all'), {
    kind: 'placed',
    startLine: 2,
    endLine: 3,
    stale: true,
    relocated: false,
  });
  // Staleness is content-keyed: a comment on unchanged code is fresh even
  // if only the rendered map is sparse around it.
  assert.equal(exactPositionHolds(anchor(), lines({ 2: 'let a = 1;', 3: 'let b = 2;' })), true);
});

test('step 4: a present file whose range vanished drops to its file strip', () => {
  const view = fileView(true, undefined, lines({ 1: 'fn main() {}' }));
  assert.deepEqual(placeChangeAnchor(anchor(), view, 'all', 'all'), { kind: 'file_strip' });
});

test('step 4: an absent file is bottom-outdated in a view that owns the thread', () => {
  assert.deepEqual(placeChangeAnchor(anchor(), fileView(false), 'all', 'all'), {
    kind: 'bottom_outdated',
  });
  assert.deepEqual(placeChangeAnchor(anchor(), fileView(false), 'unstaged', 'unstaged'), {
    kind: 'bottom_outdated',
  });
});

test('step 4: an absent file in a narrower foreign scope is omitted, never "outdated"', () => {
  assert.deepEqual(placeChangeAnchor(anchor(), fileView(false), 'commit:abc123', 'all'), {
    kind: 'other_scope',
  });
  assert.deepEqual(placeChangeAnchor(anchor(), fileView(false), 'unstaged', 'commit:abc123'), {
    kind: 'other_scope',
  });
  assert.equal(scopeOwnsThread('all', 'commit:abc'), true);
  assert.equal(scopeOwnsThread('commit:abc', 'commit:abc'), true);
  assert.equal(scopeOwnsThread('unstaged', 'commit:abc'), false);
});

test('step 4: a foreign narrower scope omits unplaceable threads even when it touches the file', () => {
  // The file renders in the commit's own diff, but the anchored range (5–6)
  // is not part of it: the thread was drafted against another snapshot, so
  // it is omitted rather than parked in this scope's strip or outdated pool.
  const view = fileView(true, undefined, lines({ 1: 'unrelated', 2: 'other' }));
  const moved = anchor({ start_line: 5, end_line: 6 });
  assert.deepEqual(placeChangeAnchor(moved, view, 'commit:abc123', 'all'), {
    kind: 'other_scope',
  });
  assert.deepEqual(placeChangeAnchor(moved, view, 'unstaged', 'commit:abc123'), {
    kind: 'other_scope',
  });
  // A view that owns the thread still gives it its per-file strip.
  assert.deepEqual(placeChangeAnchor(moved, view, 'commit:abc123', 'commit:abc123'), {
    kind: 'file_strip',
  });
  assert.deepEqual(placeChangeAnchor(moved, view, 'all', 'all'), { kind: 'file_strip' });
});

test('relocation is judged on the anchor side only', () => {
  const oldSide = anchor({ side: 'old', start_line: 1, end_line: 1, selected: ['old text'] });
  const view = fileView(true, lines({ 1: 'old text' }), lines({ 1: 'new text' }));
  assert.deepEqual(placeChangeAnchor(oldSide, view, 'all', 'all'), {
    kind: 'placed',
    startLine: 1,
    endLine: 1,
    stale: false,
    relocated: false,
  });
});

test('partitionChangeThreads buckets and orders threads for rendering', () => {
  const mk = (id, over = {}) => ({
    id,
    round_id: null,
    kind: 'change',
    scope: 'all',
    snapshot_label: '',
    subject_version: 'v',
    anchor: anchor({ path: { bytes: 'Zg', display: 'f' }, ...over.anchor }),
    body: `comment ${id}`,
    is_stale: false,
    resolved: false,
    resolved_by: null,
    resolved_at: null,
    round_number: null,
    replies: [],
    created_at: '2026-12-24T00:00:00Z',
    updated_at: '2026-12-24T00:00:00Z',
  });
  const threads = [
    mk(3, { anchor: { start_line: 9, end_line: 9, selected: ['nine'] } }),
    mk(1, { anchor: { start_line: 4, end_line: 4, selected: ['four'] } }),
    mk(2, { anchor: { start_line: 2, end_line: 2, selected: ['two'] } }),
    mk(4, {
      anchor: {
        path: { bytes: 'Z29uZQ', display: 'gone' },
        start_line: 1,
        end_line: 1,
        selected: ['gone'],
      },
    }),
    { ...mk(5), kind: 'document', anchor: { quote: 'not a change thread' } },
  ];
  const views = new Map([
    ['Zg', fileView(true, undefined, lines({ 2: 'two', 4: 'four', 9: 'nine' }))],
  ]);
  const result = partitionChangeThreads(threads, views, 'all');
  assert.deepEqual(
    result.placed.get('Zg').map((e) => e.thread.id),
    [2, 1, 3],
  );
  assert.equal(result.fileStrips.size, 0);
  assert.deepEqual(
    result.bottomOutdated.map((e) => e.thread.id),
    [4],
  );
  assert.deepEqual(
    result.otherScope.map((e) => e.thread.id),
    [],
  );
});

test('lineIndex and lineIndexFromContent read records and served content maps', () => {
  assert.deepEqual(
    [...lineIndex({ 1: 'a', 2: 'b' })],
    [
      [1, 'a'],
      [2, 'b'],
    ],
  );
  const fromContent = lineIndexFromContent({
    7: { line_number: 7, text: 'seven', tokens: null },
  });
  assert.equal(fromContent.get(7), 'seven');
});

// --- SHA-256 -----------------------------------------------------------------

const oracle = (text) => createHash('sha256').update(text, 'utf8').digest('hex');

test('computeLinesSha256 hashes the newline-joined lines like the server', async () => {
  const linesIn = ['let a = 1;', 'let b = 2;', 'x = "ünïcödé ✓";'];
  assert.equal(await computeLinesSha256(linesIn), oracle(linesIn.join('\n')));
  // The empty selection is the hash of the empty string.
  assert.equal(
    await computeLinesSha256([]),
    'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855',
  );
  assert.equal(await computeLinesSha256(['a']), oracle('a'));
  assert.equal(await computeLinesSha256(['a', '']), oracle('a\n'));
});

test('the pure fallback agrees with Web Crypto and known vectors', async () => {
  const samples = ['', 'a', 'hello world', 'x\ny\nz', 'ünïcödé ✓ 🦀', 'a\n'.repeat(1000)];
  for (const sample of samples) {
    assert.equal(pureSha256Hex(sample), oracle(sample));
    assert.equal(await computeLinesSha256(sample.split('\n')), oracle(sample));
  }
  // FIPS 180-4 vector: one-block message "abc".
  assert.equal(
    pureSha256Hex('abc'),
    'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad',
  );
});

// --- Unsaved composers ---------------------------------------------------------

const composer = {
  id: 'c1',
  pathBytes: 'c3JjL2EucnM',
  side: 'new',
  startLine: 2,
  endLine: 3,
  selected: ['let a = 1;', 'let b = 2;'],
};

test('a composer survives a refresh while its pinned range still renders', () => {
  const moved = fileView(
    true,
    undefined,
    lines({ 1: 'fn main() {', 2: 'let a = 1;', 3: 'let b = 9;' }),
  );
  assert.equal(composerRangeRenders(composer, moved), true);
  assert.equal(composerTextHolds(composer, moved), false);

  const holds = fileView(
    true,
    undefined,
    lines({ 1: 'fn main() {', 2: 'let a = 1;', 3: 'let b = 2;' }),
  );
  assert.equal(composerTextHolds(composer, holds), true);

  const vanished = fileView(true, undefined, lines({ 1: 'fn main() {}' }));
  assert.equal(composerRangeRenders(composer, vanished), false);
  assert.equal(composerTextHolds(composer, vanished), false);
  assert.equal(composerRangeRenders(composer, fileView(false)), false);
});
