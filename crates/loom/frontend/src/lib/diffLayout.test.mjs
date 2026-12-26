import test from 'node:test';
import assert from 'node:assert/strict';
import {
  EXPAND_ALL_MAX,
  EXPAND_STEP,
  buildGap,
  buildSplitRows,
  buildUnifiedRows,
  parseHunkHeader,
  renderLineSegments,
  segmentsOfLine,
} from './diffLayout.ts';

const line = (over = {}) => ({
  kind: 'context',
  old_line: null,
  new_line: null,
  text: '',
  tokens: null,
  changed_spans: [],
  ...over,
});

const file = (over = {}) => ({
  additions: 2,
  content: 'text',
  deletions: 1,
  generated: false,
  hunks: [],
  language: 'Rust',
  new_line_count: 0,
  old_line_count: 0,
  old_path: null,
  path: { bytes: 'c3JjL2E', display: 'src/a.rs' },
  sources: ['committed'],
  status: 'modified',
  truncated: false,
  ...over,
});

// --- hunk headers ---------------------------------------------------------------

test('hunk headers parse with and without explicit counts', () => {
  assert.deepEqual(parseHunkHeader('@@ -12,4 +13,5 @@ fn main() {'), {
    oldStart: 12,
    oldCount: 4,
    newStart: 13,
    newCount: 5,
  });
  assert.deepEqual(parseHunkHeader('@@ -1 +1 @@'), {
    oldStart: 1,
    oldCount: 1,
    newStart: 1,
    newCount: 1,
  });
  assert.deepEqual(parseHunkHeader('@@ -5,0 +6,3 @@'), {
    oldStart: 5,
    oldCount: 0,
    newStart: 6,
    newCount: 3,
  });
  assert.equal(parseHunkHeader('not a header'), null);
});

// --- expand gaps -------------------------------------------------------------------

test('gap expansion walks from the content it names: up from the following hunk, down from the preceding one', () => {
  assert.equal(EXPAND_STEP, 20);
  assert.equal(EXPAND_ALL_MAX, 40);
  const gap = buildGap('g', { start: 10, end: 75 }, { start: 12, end: 77 }, 100, 90);
  assert.ok(gap);
  assert.equal(gap.lines, 66);
  // ↑ reveals the lines immediately above the following hunk (the gap's
  // last 20), ↓ the lines immediately below the preceding hunk (its first 20).
  assert.deepEqual(gap.expandUp, {
    old: { start: 56, end: 75 },
    new: { start: 58, end: 77 },
  });
  assert.deepEqual(gap.expandDown, {
    old: { start: 10, end: 29 },
    new: { start: 12, end: 31 },
  });
  assert.equal(gap.expandAll, null); // 66 > 40
  assert.equal(gap.atTop, false);
  assert.equal(gap.atBottom, false);
});

test('small gaps offer expand-all and clamp both steps to the gap', () => {
  const gap = buildGap('g', { start: 1, end: 8 }, { start: 1, end: 8 }, 200, 200);
  assert.equal(gap.lines, 8);
  assert.equal(gap.atTop, true);
  assert.equal(gap.atBottom, false);
  assert.deepEqual(gap.expandUp, { old: { start: 1, end: 8 }, new: { start: 1, end: 8 } });
  assert.deepEqual(gap.expandDown, { old: { start: 1, end: 8 }, new: { start: 1, end: 8 } });
  assert.deepEqual(gap.expandAll, { old: { start: 1, end: 8 }, new: { start: 1, end: 8 } });
  const bottom = buildGap('g', { start: 190, end: 200 }, { start: 190, end: 200 }, 200, 200);
  assert.equal(bottom.atBottom, true);
});

test('a 40-line gap is the expand-all ceiling, and 41 is not', () => {
  const fits = buildGap('g', { start: 1, end: 40 }, { start: 1, end: 40 }, 100, 100);
  assert.ok(fits.expandAll);
  const overflow = buildGap('g', { start: 1, end: 41 }, { start: 1, end: 41 }, 100, 100);
  assert.equal(overflow.expandAll, null);
});

test('an added file has no old side in its gaps', () => {
  const gap = buildGap('g', null, { start: 30, end: 50 }, 0, 50);
  assert.ok(gap);
  assert.equal(gap.lines, 21);
  // ↑ walks up from the file's bottom edge; ↓ walks down from its top.
  assert.deepEqual(gap.expandUp, { old: null, new: { start: 31, end: 50 } });
  assert.deepEqual(gap.expandDown, { old: null, new: { start: 30, end: 49 } });
  assert.equal(gap.atBottom, true);
});

// --- unified rows -----------------------------------------------------------------

const twoHunkFile = file({
  old_line_count: 30,
  // Hunk 1 adds one net line (+5,5 over -5,4), hunk 2 is even: 30 + 1 = 31.
  new_line_count: 31,
  hunks: [
    {
      header: '@@ -5,4 +5,5 @@',
      truncated: false,
      lines: [
        line({ kind: 'context', old_line: 5, new_line: 5, text: 'ctx-5' }),
        line({
          kind: 'deletion',
          old_line: 6,
          text: 'old-6',
          changed_spans: [{ start: 0, end: 3 }],
        }),
        line({
          kind: 'addition',
          new_line: 6,
          text: 'new-6',
          changed_spans: [{ start: 0, end: 3 }],
        }),
        line({ kind: 'addition', new_line: 7, text: 'new-7' }),
        line({ kind: 'context', old_line: 7, new_line: 8, text: 'ctx-7' }),
      ],
    },
    {
      header: '@@ -20,2 +21,2 @@',
      truncated: false,
      lines: [
        line({ kind: 'context', old_line: 20, new_line: 21, text: 'ctx-20' }),
        line({ kind: 'deletion', old_line: 21, text: 'old-21' }),
        line({ kind: 'addition', new_line: 22, text: 'new-22' }),
      ],
    },
  ],
});

test('unified rows carry headers, both line numbers, and the expandable margins', () => {
  const rows = buildUnifiedRows(twoHunkFile);
  const kinds = rows.map((r) => r.kind);
  assert.deepEqual(kinds, [
    'gap', // top-of-file region: old 1..4 / new 1..4
    'header',
    'line',
    'line',
    'line',
    'line',
    'line',
    'gap', // between the hunks: old 8..19 / new 9..20
    'header',
    'line',
    'line',
    'line',
    'gap', // bottom-of-file region: old 22..30 / new 23..32
  ]);
  const top = rows[0].gap;
  assert.deepEqual(top.oldRange, { start: 1, end: 4 });
  assert.deepEqual(top.newRange, { start: 1, end: 4 });
  assert.equal(top.atTop, true);
  const mid = rows[7].gap;
  assert.deepEqual(mid.oldRange, { start: 8, end: 19 });
  assert.deepEqual(mid.newRange, { start: 9, end: 20 });
  const bottom = rows[12].gap;
  assert.deepEqual(bottom.oldRange, { start: 22, end: 30 });
  assert.deepEqual(bottom.newRange, { start: 23, end: 31 });
  assert.equal(bottom.atBottom, true);
  const addition = rows[4].cell;
  assert.equal(addition.kind, 'addition');
  assert.equal(addition.oldLine, null);
  assert.equal(addition.newLine, 6);
});

test('loaded expansions replace gap stretches with real expanded context rows', () => {
  const expanded = {
    old: {
      1: { line_number: 1, text: 'real-1', tokens: null },
      2: { line_number: 2, text: 'real-2', tokens: null },
    },
    new: {
      1: { line_number: 1, text: 'real-1', tokens: null },
      2: { line_number: 2, text: 'real-2', tokens: null },
    },
  };
  const rows = buildUnifiedRows(twoHunkFile, { old: expanded.old, new: expanded.new });
  // The top gap splits: expanded rows 1..2, then a gap bar for 3..4.
  assert.deepEqual(
    rows.slice(0, 3).map((r) => r.kind),
    ['line', 'line', 'gap'],
  );
  assert.deepEqual(rows[0].cell, {
    kind: 'expanded',
    oldLine: 1,
    newLine: 1,
    text: 'real-1',
    tokens: null,
    changedSpans: [],
  });
  const remaining = rows[2].gap;
  assert.deepEqual(remaining.oldRange, { start: 3, end: 4 });
  assert.deepEqual(remaining.newRange, { start: 3, end: 4 });
  assert.deepEqual(remaining.expandUp, { old: { start: 3, end: 4 }, new: { start: 3, end: 4 } });
});

test('expandUp reveals the lines immediately above the following hunk, walking upward cleanly', () => {
  // A 53-line gap between two hunks: old 7..59. ↑ loads old 40..59 (the
  // lines the second hunk sits on), leaving the rest of the gap above.
  const wideGapFile = file({
    old_line_count: 100,
    new_line_count: 100,
    hunks: [
      {
        header: '@@ -5,2 +5,2 @@',
        truncated: false,
        lines: [
          line({ kind: 'context', old_line: 5, new_line: 5, text: 'ctx-5' }),
          line({ kind: 'context', old_line: 6, new_line: 6, text: 'ctx-6' }),
        ],
      },
      {
        header: '@@ -60,2 +60,2 @@',
        truncated: false,
        lines: [
          line({ kind: 'context', old_line: 60, new_line: 60, text: 'ctx-60' }),
          line({ kind: 'context', old_line: 61, new_line: 61, text: 'ctx-61' }),
        ],
      },
    ],
  });
  const rows = buildUnifiedRows(wideGapFile);
  const mid = rows
    .map((r) => (r.kind === 'gap' ? r.gap : null))
    .find((g) => g?.oldRange?.start === 7);
  assert.ok(mid);
  assert.deepEqual(mid.oldRange, { start: 7, end: 59 });
  assert.deepEqual(mid.expandUp, { old: { start: 40, end: 59 }, new: { start: 40, end: 59 } });
  assert.deepEqual(mid.expandDown, { old: { start: 7, end: 26 }, new: { start: 7, end: 26 } });
  assert.equal(mid.expandAll, null); // 53 > 40

  // Load what ↑ asked for: the expanded rows land directly above the second
  // hunk, and the remaining gap (7..39) still walks upward from there.
  const expanded = {
    old: Object.fromEntries(
      Array.from({ length: 20 }, (_, i) => [
        40 + i,
        { line_number: 40 + i, text: `real-${40 + i}`, tokens: null },
      ]),
    ),
    new: Object.fromEntries(
      Array.from({ length: 20 }, (_, i) => [
        40 + i,
        { line_number: 40 + i, text: `real-${40 + i}`, tokens: null },
      ]),
    ),
  };
  const next = buildUnifiedRows(wideGapFile, expanded);
  const hunk2Header = next.findIndex(
    (r) => r.kind === 'header' && r.header === '@@ -60,2 +60,2 @@',
  );
  assert.ok(hunk2Header > 0);
  // … gap(7..39) … expanded(40..59) header(60) — the reveal is adjacent.
  const before = next.slice(0, hunk2Header);
  const expandedRows = before.filter((r) => r.kind === 'line' && r.cell.kind === 'expanded');
  assert.equal(expandedRows.length, 20);
  assert.equal(expandedRows[0].cell.oldLine, 40);
  assert.equal(expandedRows.at(-1).cell.oldLine, 59);
  const rest = before
    .map((r) => (r.kind === 'gap' ? r.gap : null))
    .find((g) => g?.oldRange?.start === 7);
  assert.ok(rest);
  assert.deepEqual(rest.oldRange, { start: 7, end: 39 });
  assert.deepEqual(rest.expandUp, { old: { start: 20, end: 39 }, new: { start: 20, end: 39 } });
});

test('a truncated file suppresses expand gaps in both layouts', () => {
  const truncated = file({
    truncated: true,
    old_line_count: 30,
    new_line_count: 31,
    hunks: [
      {
        header: '@@ -5,4 +5,5 @@',
        truncated: false,
        lines: [
          line({ kind: 'context', old_line: 5, new_line: 5, text: 'ctx-5' }),
          line({ kind: 'addition', new_line: 6, text: 'new-6' }),
        ],
      },
    ],
  });
  // No gap bars anywhere — the bounded hunks are all the view serves, so
  // the reviewer loads the full diff rather than "expanding" unserved lines.
  assert.equal(buildUnifiedRows(truncated).filter((r) => r.kind === 'gap').length, 0);
  assert.equal(buildSplitRows(truncated).filter((r) => r.kind === 'gap').length, 0);
  // The same file, untruncated, still offers its margins.
  const whole = file({ ...truncated, truncated: false });
  assert.equal(buildUnifiedRows(whole).filter((r) => r.kind === 'gap').length, 2);
  assert.equal(buildSplitRows(whole).filter((r) => r.kind === 'gap').length, 2);
});

// --- split rows --------------------------------------------------------------------

test('split rows pair deletions with adjacent additions and contexts across columns', () => {
  const rows = buildSplitRows(twoHunkFile);
  const pairs = rows.filter((r) => r.kind === 'pair');
  // Hunk 1: ctx pair, del+add pair, lone add pair, ctx pair. Hunk 2: ctx pair, del+add pair.
  assert.deepEqual(
    pairs.map((p) => [
      p.left?.kind ?? null,
      p.left?.line ?? null,
      p.right?.kind ?? null,
      p.right?.line ?? null,
    ]),
    [
      ['context', 5, 'context', 5],
      ['deletion', 6, 'addition', 6],
      [null, null, 'addition', 7],
      ['context', 7, 'context', 8],
      ['context', 20, 'context', 21],
      ['deletion', 21, 'addition', 22],
    ],
  );
  // Gap bars span both columns — one row object each.
  const gaps = rows.filter((r) => r.kind === 'gap');
  assert.equal(gaps.length, 3);
  const headers = rows.filter((r) => r.kind === 'header');
  assert.equal(headers.length, 2);
});

test('a deletion-heavy run leaves empty right cells', () => {
  const pureDel = file({
    old_line_count: 4,
    new_line_count: 1,
    hunks: [
      {
        header: '@@ -1,4 +1,1 @@',
        truncated: false,
        lines: [
          line({ kind: 'deletion', old_line: 1, text: 'a' }),
          line({ kind: 'deletion', old_line: 2, text: 'b' }),
          line({ kind: 'deletion', old_line: 3, text: 'c' }),
          line({ kind: 'context', old_line: 4, new_line: 1, text: 'end' }),
        ],
      },
    ],
  });
  const rows = buildSplitRows(pureDel).filter((r) => r.kind === 'pair');
  assert.deepEqual(
    rows.map((p) => [p.left?.line ?? null, p.right?.line ?? null]),
    [
      [1, null],
      [2, null],
      [3, null],
      [4, 1],
    ],
  );
});

// --- token & word-diff segments ------------------------------------------------------

test('a plain line renders as one unstyled segment', () => {
  assert.deepEqual(renderLineSegments('let x = 1;', null), [
    { text: 'let x = 1;', highlight: null, wordDiff: null },
  ]);
  assert.deepEqual(renderLineSegments('', [{ cls: 'keyword', start: 0, end: 1 }]), []);
});

test('highlight spans slice the text by their exact UTF-16 offsets', () => {
  const tokens = [
    { cls: 'keyword', start: 0, end: 3 },
    { cls: 'variable', start: 4, end: 5 },
    { cls: 'number', start: 8, end: 9 },
  ];
  assert.deepEqual(renderLineSegments('let x = 1;', tokens), [
    { text: 'let', highlight: 'keyword', wordDiff: null },
    { text: ' ', highlight: null, wordDiff: null },
    { text: 'x', highlight: 'variable', wordDiff: null },
    { text: ' = ', highlight: null, wordDiff: null },
    { text: '1', highlight: 'number', wordDiff: null },
    { text: ';', highlight: null, wordDiff: null },
  ]);
});

test('word-diff spans emphasize exactly the changed words', () => {
  const segments = renderLineSegments('let count = 10;', null, [{ start: 12, end: 14 }], 'add');
  assert.deepEqual(segments, [
    { text: 'let count = ', highlight: null, wordDiff: null },
    { text: '10', highlight: null, wordDiff: 'add' },
    { text: ';', highlight: null, wordDiff: null },
  ]);
});

test('overlapping highlight and word-diff spans split cleanly at every edge', () => {
  // A keyword token [0,10] crossed by a word-diff span [5,15].
  const segments = renderLineSegments(
    'let value = old;',
    [{ cls: 'keyword', start: 0, end: 10 }],
    [{ start: 5, end: 15 }],
    'del',
  );
  assert.deepEqual(segments, [
    { text: 'let v', highlight: 'keyword', wordDiff: null },
    { text: 'alue ', highlight: 'keyword', wordDiff: 'del' },
    { text: '= old', highlight: null, wordDiff: 'del' },
    { text: ';', highlight: null, wordDiff: null },
  ]);
});

test('empty, inverted, and out-of-bounds spans are ignored or clamped', () => {
  const segments = renderLineSegments(
    'abc',
    [
      { cls: 'string', start: 2, end: 1 }, // inverted: dropped
      { cls: 'type', start: 1, end: 0 }, // empty: dropped
      { cls: 'constant', start: -5, end: 2 }, // clamps to [0,2]
      { cls: 'function', start: 2, end: 99 }, // clamps to [2,3]
    ],
    [{ start: 10, end: 20 }], // entirely out of bounds: dropped
    'add',
  );
  assert.deepEqual(segments, [
    { text: 'ab', highlight: 'constant', wordDiff: null },
    { text: 'c', highlight: 'function', wordDiff: null },
  ]);
});

test('segmentsOfLine reads a served diff line with its word-diff kind', () => {
  const diffLine = line({
    kind: 'deletion',
    old_line: 6,
    text: 'old-6',
    tokens: [{ cls: 'keyword', start: 0, end: 3 }],
    changed_spans: [{ start: 4, end: 5 }],
  });
  assert.deepEqual(segmentsOfLine(diffLine, 'del'), [
    { text: 'old', highlight: 'keyword', wordDiff: null },
    { text: '-', highlight: null, wordDiff: null },
    { text: '6', highlight: null, wordDiff: 'del' },
  ]);
});
