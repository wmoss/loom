import test from 'node:test';
import assert from 'node:assert/strict';
import {
  ALL_SCOPE,
  conflictReviewFrom,
  defaultOpenThreadIds,
  loudestMarkerState,
  pendingManifest,
  reconcileConflict,
  threadAnchorLabel,
  threadSnapshotLabel,
  wayfindingOrder,
} from './reviewState.ts';

const thread = (id, over = {}) => ({
  id,
  round_id: null,
  round_number: null,
  kind: 'change',
  scope: 'all',
  snapshot_label: '',
  subject_version: 'v1',
  anchor: {
    path: { bytes: 'c3JjL2E', display: 'src/a.rs' },
    side: 'new',
    start_line: 3,
    end_line: 4,
    context_before: [],
    context_after: [],
    selected: ['line 3', 'line 4'],
    hunk_header: '',
  },
  body: `body ${id}`,
  is_stale: false,
  resolved: false,
  resolved_by: null,
  resolved_at: null,
  replies: [],
  created_at: '2026-12-24T00:00:00Z',
  updated_at: '2026-12-24T00:00:00Z',
  ...over,
});

const reply = (id, threadId, over = {}) => ({
  id,
  thread_id: threadId,
  round_id: null,
  round_number: null,
  author_role: 'reviewer',
  author: 'reviewer',
  body: `reply ${id}`,
  created_at: '2026-12-24T00:00:00Z',
  updated_at: '2026-12-24T00:00:00Z',
  ...over,
});

const review = (over = {}) => ({
  id: 1,
  session_id: 's1',
  subject: { kind: 'changes', id: 'b1', key: 'changes', label: 'Changes', current_version: 'v1' },
  created_by: 'ada',
  revision: 3,
  pending_note: '',
  pending_count: 0,
  pending_message: '',
  rounds: [],
  threads: [],
  created_at: '2026-12-24T00:00:00Z',
  updated_at: '2026-12-24T00:00:00Z',
  ...over,
});

// --- pendingManifest -----------------------------------------------------------

test('the manifest orders note, then pending comments, then pending replies', () => {
  const pendingComment = thread(11);
  const deliveredComment = thread(12, { round_id: 9, round_number: 1 });
  const deliveredWithPendingReply = thread(13, {
    round_id: 9,
    round_number: 1,
    replies: [
      reply(22, 13), // pending reviewer reply — queued for the next round
      reply(23, 13, { round_id: 8, round_number: 1 }), // already frozen
    ],
  });
  const r = review({
    pending_note: 'overall words',
    threads: [
      deliveredWithPendingReply,
      deliveredComment,
      pendingComment,
      thread(14, {
        round_id: 9,
        round_number: 1,
        kind: 'overall',
        anchor: null,
        replies: [reply(21, 14, { author_role: 'session' })],
      }),
    ],
  });
  const manifest = pendingManifest(r);
  assert.deepEqual(
    manifest.map((w) => w.kind),
    ['note', 'comment', 'reply'],
  );
  assert.equal(manifest[0].body, 'overall words');
  assert.equal(manifest[1].thread.id, 11);
  assert.equal(manifest[2].reply.id, 22);
  assert.equal(manifest[2].thread.id, 13);
});

test('a blank note is not a pending word; session replies never appear', () => {
  const r = review({
    threads: [
      thread(11, {
        round_id: 9,
        round_number: 1,
        replies: [reply(21, 11, { author_role: 'session' })],
      }),
    ],
  });
  assert.deepEqual(pendingManifest(r), []);
});

// --- Anchor labels ---------------------------------------------------------------

test('anchor labels spell change ranges and truncated document quotes', () => {
  assert.equal(threadAnchorLabel(thread(1)), 'src/a.rs:3–4 (new)');
  const single = thread(2, { anchor: { ...thread(1).anchor, start_line: 7, end_line: 7 } });
  assert.equal(threadAnchorLabel(single), 'src/a.rs:7 (new)');
  const doc = thread(3, {
    kind: 'document',
    anchor: { quote: 'a fairly long quoted passage that runs past the cut' },
  });
  assert.equal(threadAnchorLabel(doc), '“a fairly long quoted passage that runs past the…”');
  assert.equal(threadAnchorLabel(thread(4, { kind: 'overall', anchor: null })), '');
});

test('snapshot labels surface only for narrower-than-all scopes', () => {
  assert.equal(threadSnapshotLabel(thread(1)), null);
  assert.equal(
    threadSnapshotLabel(thread(2, { scope: 'commit:abc', snapshot_label: 'commit abc1234' })),
    'commit abc1234',
  );
  assert.equal(ALL_SCOPE, 'all');
});

// --- wayfinding --------------------------------------------------------------------

const changeFile = (bytes, display) => ({
  additions: 1,
  content: 'text',
  deletions: 1,
  generated: false,
  hunks: [],
  language: null,
  new_line_count: 10,
  old_line_count: 10,
  old_path: null,
  path: { bytes, display },
  sources: ['committed'],
  status: 'modified',
  truncated: false,
});

test('wayfinding orders overall notes, then placed threads in reading order, then unplaced', () => {
  const files = [changeFile('QQ', 'a.rs'), changeFile('wg', 'b.rs')];
  const r = review({
    threads: [
      thread(31, { kind: 'overall', anchor: null, round_id: 9, round_number: 2, resolved: false }),
      thread(32, { kind: 'overall', anchor: null, round_id: 8, round_number: 1, resolved: true }),
      thread(33, {
        anchor: { ...thread(1).anchor, path: files[1].path, start_line: 5, end_line: 5 },
      }),
      thread(34, {
        anchor: { ...thread(1).anchor, path: files[0].path, start_line: 9, end_line: 9 },
      }),
      thread(35, {
        anchor: { ...thread(1).anchor, path: files[0].path, start_line: 2, end_line: 2 },
      }),
      thread(36, { anchor: { ...thread(1).anchor, path: { bytes: 'Z29uZQ', display: 'gone' } } }),
      thread(37, { round_id: 9, round_number: 1, resolved: true, replies: [] }),
    ],
  });
  const placements = new Map([
    [33, { pathBytes: 'wg', line: 5 }],
    [34, { pathBytes: 'QQ', line: 9 }],
    [35, { pathBytes: 'QQ', line: 2 }],
  ]);
  const order = wayfindingOrder([r], files, placements);
  // The resolved overall note (32) and resolved comment (37) never appear;
  // the unresolved overall note leads; unplaced threads close the list.
  assert.deepEqual(
    order.map((t) => t.id),
    [31, 35, 34, 33, 36],
  );
});

test('pending comments count as unresolved in wayfinding', () => {
  const files = [changeFile('QQ', 'a.rs')];
  const r = review({ threads: [thread(41)] });
  const order = wayfindingOrder([r], files, new Map([[41, { pathBytes: 'QQ', line: 3 }]]));
  assert.deepEqual(
    order.map((t) => t.id),
    [41],
  );
});

// --- markers & fold defaults ---------------------------------------------------

test('the loudest marker state is pending over unresolved over resolved', () => {
  const delivered = (id, over = {}) => thread(id, { round_id: 9, round_number: 1, ...over });
  assert.equal(
    loudestMarkerState([delivered(1, { resolved: true }), delivered(2, { resolved: true })]),
    'resolved',
  );
  assert.equal(loudestMarkerState([delivered(1, { resolved: true }), delivered(2)]), 'unresolved');
  assert.equal(loudestMarkerState([delivered(1, { resolved: true }), thread(2)]), 'pending');
  assert.equal(loudestMarkerState([]), 'resolved');
});

test('fresh loads open pending and unresolved threads, fold resolved ones', () => {
  const r = review({
    threads: [
      thread(1),
      thread(2, { round_id: 9, round_number: 1 }),
      thread(3, { round_id: 9, round_number: 1, resolved: true }),
    ],
  });
  assert.deepEqual([...defaultOpenThreadIds([r])].sort(), [1, 2]);
});

// --- conflict reconciliation ----------------------------------------------------

test('a 409 installs the fresh envelope but keeps every typed word', () => {
  const current = review({ revision: 3, pending_note: 'old note' });
  const fresh = review({ revision: 4, pending_note: 'server note' });
  const composers = [
    {
      id: 'c1',
      pathDisplay: 'src/a.rs',
      side: 'new',
      startLine: 2,
      endLine: 2,
      text: 'typed draft',
    },
    { id: 'c2', pathDisplay: 'src/b.rs', side: 'old', startLine: 5, endLine: 5, text: '   ' },
  ];
  const state = reconcileConflict(current, fresh, composers, 'my typed note');
  assert.equal(state.review, fresh);
  assert.equal(state.note, 'my typed note');
  assert.equal(state.noteDirty, true);
  assert.deepEqual(
    state.composers.map((c) => c.id),
    ['c1'],
  );
});

test('a clean note adopts the fresh state without marking itself dirty', () => {
  const fresh = review({ revision: 4, pending_note: 'server note' });
  const state = reconcileConflict(review({ revision: 3 }), fresh, [], null);
  assert.equal(state.review, fresh);
  assert.equal(state.note, 'server note');
  assert.equal(state.noteDirty, false);
  assert.deepEqual(state.composers, []);
});

test('a dirty note matching the fresh state is no longer dirty', () => {
  const fresh = review({ revision: 4, pending_note: 'same words' });
  const state = reconcileConflict(review({ revision: 3 }), fresh, [], 'same words');
  assert.equal(state.noteDirty, false);
});

test('conflictReviewFrom reads the 409 body and rejects everything else', () => {
  const fresh = review({ revision: 4 });
  const error = {
    status: 409,
    body: { error: 'draft revision conflict', details: { review: fresh } },
  };
  assert.equal(conflictReviewFrom(error), fresh);
  assert.equal(conflictReviewFrom({ status: 409, body: { error: 'no details' } }), null);
  assert.equal(conflictReviewFrom({ status: 500, body: {} }), null);
  assert.equal(conflictReviewFrom(new Error('plain')), null);
  assert.equal(conflictReviewFrom(null), null);
  // Malformed payloads never masquerade as a review.
  assert.equal(conflictReviewFrom({ body: { details: { review: { id: 'x' } } } }), null);
});
