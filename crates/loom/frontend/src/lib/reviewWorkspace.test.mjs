import test from 'node:test';
import assert from 'node:assert/strict';
import { parseScopeString, scopeLabel, scopeToString } from './reviewWorkspace.ts';

test('scopeToString spells each scope the way threads and URLs do', () => {
  assert.equal(scopeToString({ kind: 'all' }), 'all');
  assert.equal(scopeToString({ kind: 'unstaged' }), 'unstaged');
  assert.equal(scopeToString({ kind: 'commit', sha: 'abc123' }), 'commit:abc123');
});

test('parseScopeString round-trips the canonical forms and tolerates padding', () => {
  assert.deepEqual(parseScopeString(''), { kind: 'all' });
  assert.deepEqual(parseScopeString('all'), { kind: 'all' });
  assert.deepEqual(parseScopeString('unstaged'), { kind: 'unstaged' });
  assert.deepEqual(parseScopeString('commit:deadbeef'), { kind: 'commit', sha: 'deadbeef' });
  assert.deepEqual(parseScopeString('  commit:deadbeef  '), { kind: 'commit', sha: 'deadbeef' });
});

test('parseScopeString rejects garbage rather than guessing a lens', () => {
  assert.equal(parseScopeString('commit:'), null);
  assert.equal(parseScopeString('commit:   '), null);
  assert.equal(parseScopeString('staged'), null);
  assert.equal(parseScopeString('commit'), null);
});

test('scopeLabel names the lens a banner can carry', () => {
  assert.equal(scopeLabel({ kind: 'all' }), 'all changes');
  assert.equal(scopeLabel({ kind: 'unstaged' }), 'unstaged changes');
  assert.equal(scopeLabel({ kind: 'commit', sha: '0123456789abcdef' }), 'commit 01234567');
});

test('scope strings round-trip through the pair', () => {
  const scopes = [{ kind: 'all' }, { kind: 'unstaged' }, { kind: 'commit', sha: 'f' }];
  for (const scope of scopes) {
    assert.deepEqual(parseScopeString(scopeToString(scope)), scope);
  }
});
