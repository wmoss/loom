import test from 'node:test';
import assert from 'node:assert/strict';
import { buildDiffTree } from './diffTree.ts';

const changeFile = (display, over = {}) => ({
  additions: 3,
  content: 'text',
  deletions: 1,
  generated: false,
  hunks: [],
  language: null,
  new_line_count: 10,
  old_line_count: 10,
  old_path: null,
  path: { bytes: Buffer.from(display).toString('base64url'), display },
  sources: ['committed'],
  status: 'modified',
  truncated: false,
  ...over,
});

const flat = (nodes) =>
  nodes.flatMap((node) =>
    node.type === 'dir'
      ? [`${node.path}/ (${node.additions}/-${node.deletions})`, ...flat(node.children)]
      : [node.path],
  );

test('files group under directories, directories sort before files', () => {
  const tree = buildDiffTree([
    changeFile('README.md'),
    changeFile('src/main.rs'),
    changeFile('src/lib.rs'),
    changeFile('docs/guide.md'),
  ]);
  assert.deepEqual(flat(tree), [
    'docs/ (3/-1)',
    'docs/guide.md',
    'src/ (6/-2)',
    'src/lib.rs',
    'src/main.rs',
    'README.md',
  ]);
});

test('single-child directory chains compact into one hop', () => {
  const tree = buildDiffTree([
    changeFile('crates/loom-ctx/src/highlight.rs'),
    changeFile('crates/loom-ctx/src/changes.rs'),
    changeFile('crates/loom-ctx/Cargo.toml'),
  ]);
  const [loomCtx] = tree;
  assert.equal(loomCtx.type, 'dir');
  assert.equal(loomCtx.name, 'crates/loom-ctx');
  assert.deepEqual(
    loomCtx.children.map((c) => c.name),
    ['src', 'Cargo.toml'],
  );
  const [src, cargoToml] = loomCtx.children;
  assert.equal(src.type, 'dir');
  assert.equal(cargoToml.type, 'file');
  assert.equal(src.name, 'src');
  // 'src' holds two files, so it does not compact further.
  assert.deepEqual(
    src.children.map((c) => c.name),
    ['changes.rs', 'highlight.rs'],
  );
});

test('a lone deep file compacts its whole directory chain', () => {
  const tree = buildDiffTree([changeFile('a/b/c/d/only.txt')]);
  const [chain] = tree;
  assert.equal(chain.type, 'dir');
  assert.equal(chain.name, 'a/b/c/d');
  assert.equal(chain.children.length, 1);
  assert.equal(chain.children[0].name, 'only.txt');
});

test('counts roll up through directories; null counts read as zero', () => {
  const tree = buildDiffTree([
    changeFile('src/a.rs', { additions: 10, deletions: 4 }),
    changeFile('src/b.rs', { additions: null, deletions: null }),
  ]);
  const [src] = tree;
  assert.equal(src.additions, 10);
  assert.equal(src.deletions, 4);
  const [, b] = src.children;
  assert.equal(b.additions, null);
  assert.equal(b.deletions, null);
});

test('pending comment counts attach by path identity, generated files carry their flag', () => {
  const generated = changeFile('Cargo.lock', { generated: true, additions: 900, deletions: 12 });
  const normal = changeFile('src/main.rs');
  const tree = buildDiffTree([generated, normal], {
    [normal.path.bytes]: 2,
    [generated.path.bytes]: 3,
  });
  const cargoLock = tree.find((node) => node.type === 'file' && node.name === 'Cargo.lock');
  const main = tree
    .find((node) => node.type === 'dir')
    ?.children.find((node) => node.type === 'file');
  assert.equal(cargoLock?.generated, true);
  assert.equal(cargoLock?.pendingCount, 3);
  assert.equal(main?.pendingCount, 2);
  assert.equal(main?.generated, false);
});

test('an empty change set is an empty tree', () => {
  assert.deepEqual(buildDiffTree([]), []);
  assert.deepEqual(buildDiffTree([], {}), []);
});
