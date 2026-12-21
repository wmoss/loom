import test from 'node:test';
import assert from 'node:assert/strict';
import { byteBudgetState, utf8ByteLength } from './userInstructions.ts';

test('utf8ByteLength counts UTF-8 bytes, not code points', () => {
  assert.equal(utf8ByteLength(''), 0);
  assert.equal(utf8ByteLength('abc'), 3);
  assert.equal(utf8ByteLength('héllo'), 6); // é is two bytes
  assert.equal(utf8ByteLength('你好'), 6); // each CJK char is three bytes
});

test('byteBudgetState flags the final tenth as near and the cap as over', () => {
  const max = 64 * 1024;
  assert.equal(byteBudgetState(0, max), 'ok');
  assert.equal(byteBudgetState(58_982, max), 'ok'); // just under 90%
  assert.equal(byteBudgetState(58_983, max), 'near'); // ceil(0.9 · max)
  assert.equal(byteBudgetState(max, max), 'near'); // at the cap a save still succeeds
  assert.equal(byteBudgetState(max + 1, max), 'over');
});

test('byteBudgetState treats a zero budget as spent from the first byte', () => {
  assert.equal(byteBudgetState(0, 0), 'near');
  assert.equal(byteBudgetState(1, 0), 'over');
});
