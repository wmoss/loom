// Pure selectors and reconciliation helpers over the unified review
// envelope (`ReviewDto`). The panels own fetching and mutation; this module
// answers the state questions every surface of the review shares: what is
// pending, in what order threads read, which marker is loudest, which
// threads start open, and how a 409 conflict installs fresh state without
// discarding a single typed word.

import type { ChangeFile, ChangeSide, Review, ReviewReply, ReviewThread } from '../types';

/** Scope strings as `ReviewThreadDto.scope` carries them. */
export const ALL_SCOPE = 'all';

// --- Pending manifest ---------------------------------------------------------

/** One pending word in the submit manifest. The note first, then pending
 *  comments, then the reviewer's not-yet-delivered replies. */
export type PendingWord =
  | { kind: 'note'; body: string }
  | { kind: 'comment'; thread: ReviewThread }
  | { kind: 'reply'; reply: ReviewReply; thread: ReviewThread };

/** Every pending word on the review, across all scopes — exactly the set
 *  the one submit would freeze and deliver (§5.2's delivered cursors are
 *  already folded into `pending_note` / `round_id IS NULL`). */
export function pendingManifest(review: Review): PendingWord[] {
  const words: PendingWord[] = [];
  if (review.pending_note.trim() !== '') {
    words.push({ kind: 'note', body: review.pending_note });
  }
  for (const thread of review.threads) {
    // Only the creator's own pending comments carry `round_id === null`;
    // a delivered overall note is history, and pending notes live in
    // `pending_note`, never in threads.
    if (thread.round_id === null && thread.kind !== 'overall') {
      words.push({ kind: 'comment', thread });
    }
  }
  for (const thread of review.threads) {
    for (const reply of thread.replies) {
      if (reply.author_role === 'reviewer' && reply.round_id === null) {
        words.push({ kind: 'reply', reply, thread });
      }
    }
  }
  return words;
}

/** A one-line location for a thread's anchor — the tray row and card header
 *  spell it identically. */
export function threadAnchorLabel(thread: ReviewThread): string {
  const anchor = thread.anchor;
  if (!anchor) return '';
  if ('path' in anchor) {
    const range =
      anchor.start_line === anchor.end_line
        ? `${anchor.start_line}`
        : `${anchor.start_line}–${anchor.end_line}`;
    return `${anchor.path.display}:${range} (${anchor.side})`;
  }
  const quote = anchor.quote.length > 48 ? `${anchor.quote.slice(0, 48).trimEnd()}…` : anchor.quote;
  return `“${quote}”`;
}

/** The snapshot a thread was made against, when narrower than the branch —
 *  the badge every card carries wherever its content renders (§3). */
export function threadSnapshotLabel(thread: ReviewThread): string | null {
  return thread.scope === ALL_SCOPE ? null : thread.snapshot_label;
}

// --- Wayfinding ----------------------------------------------------------------

/** Where one unresolved thread sits in the reading order: which file (by
 *  its index in the diff's file list) and which line its placement starts
 *  at. `null` line for unplaced threads. */
export interface WaypointPlacement {
  pathBytes: string;
  line: number;
}

/** Every unresolved thread across every review — pending comments included,
 *  resolved threads excluded — in wayfinding order (§7):
 *
 * 1. unresolved delivered overall notes, oldest round first;
 * 2. placed change/document threads in file-then-line reading order;
 * 3. unplaced threads (strips, bottom outdated, other-scope, omitted),
 *    oldest first.
 *
 * `placements` maps thread id → file/line for the threads the active view
 * placed; threads without a placement fall to the end bucket. */
export function wayfindingOrder(
  reviews: readonly Review[],
  files: readonly ChangeFile[],
  placements: ReadonlyMap<number, WaypointPlacement>,
): ReviewThread[] {
  const overall: ReviewThread[] = [];
  const placed: { thread: ReviewThread; file: number; line: number }[] = [];
  const unplaced: ReviewThread[] = [];
  const fileIndex = new Map(files.map((file, index) => [file.path.bytes, index]));
  for (const review of reviews) {
    for (const thread of review.threads) {
      if (thread.resolved) continue;
      const waypoint = placements.get(thread.id);
      if (thread.kind === 'overall') {
        overall.push(thread);
      } else if (waypoint) {
        placed.push({
          thread,
          file: fileIndex.get(waypoint.pathBytes) ?? files.length,
          line: waypoint.line,
        });
      } else {
        unplaced.push(thread);
      }
    }
  }
  overall.sort(
    (a, b) => (a.round_number ?? Infinity) - (b.round_number ?? Infinity) || a.id - b.id,
  );
  placed.sort((a, b) => a.file - b.file || a.line - b.line || a.thread.id - b.thread.id);
  unplaced.sort((a, b) => a.id - b.id);
  return [...overall, ...placed.map((p) => p.thread), ...unplaced];
}

// --- Fold markers ---------------------------------------------------------------

/** The loudest state a line's folded threads can show: pending over
 *  unresolved over resolved (§7). */
export type ThreadMarkerState = 'pending' | 'unresolved' | 'resolved';

export function loudestMarkerState(threads: readonly ReviewThread[]): ThreadMarkerState {
  if (threads.some((t) => t.round_id === null)) return 'pending';
  if (threads.some((t) => !t.resolved)) return 'unresolved';
  return 'resolved';
}

/** Fresh-load fold state: pending and unresolved threads start open,
 *  resolved threads start closed (§1 #10). Opening one thread never closes
 *  another; this only seeds the set. */
export function defaultOpenThreadIds(reviews: readonly Review[]): Set<number> {
  const ids = new Set<number>();
  for (const review of reviews) {
    for (const thread of review.threads) {
      if (thread.round_id === null || !thread.resolved) ids.add(thread.id);
    }
  }
  return ids;
}

// --- 409 conflict reconciliation -------------------------------------------------

/** The text an open, unsaved line composer holds (local only — never pending
 *  words, never counted by the tray, never sent by a submit). */
export interface UnsavedComposerText {
  id: string;
  pathDisplay: string;
  side: ChangeSide;
  startLine: number;
  endLine: number;
  text: string;
}

/** The state to install after a 409 `DraftRevisionConflict`. */
export interface ReconciledReview {
  /** The server's fresh, authoritative envelope. */
  review: Review;
  /** The note text to keep showing: the operator's typed draft when one was
   *  in flight, else the fresh pending note. */
  note: string;
  /** Whether the kept note still differs from what the server has. */
  noteDirty: boolean;
  /** The open composers to retain: every one holding non-whitespace text. */
  composers: UnsavedComposerText[];
}

/** Install the fresh envelope a 409 carried, preserving every typed word:
 *  the dirty overall note stays in the composer (still marked dirty against
 *  the fresh state), and unsaved composers keep their text. A peer's submit
 *  or another tab's edit never silently discards a keystroke (§5.4).
 *
 * `dirtyNote` is the composer's current local text when the operator had
 *  unsaved edits in flight, or `null` when the composer was clean. */
export function reconcileConflict(
  current: Review,
  fresh: Review,
  unsavedComposers: readonly UnsavedComposerText[] = [],
  dirtyNote: string | null = null,
): ReconciledReview {
  // `current` is the superseded local view; the fresh envelope wins outright
  // for everything persisted. Only the local-only drafts below survive it.
  void current;
  const note = dirtyNote ?? fresh.pending_note;
  return {
    review: fresh,
    note,
    noteDirty: dirtyNote !== null && dirtyNote !== fresh.pending_note,
    composers: unsavedComposers.filter((c) => c.text.trim() !== ''),
  };
}

/** Extract the fresh `ReviewDto` a 409 conflict carries under
 *  `details.review` (see `web/reviews.rs`: every `DraftRevisionConflict`
 *  returns it), or `null` when the error is not such a conflict. Accepts
 *  the `ApiError` shape without importing it, so this module stays pure. */
export function conflictReviewFrom(error: unknown): Review | null {
  if (typeof error !== 'object' || error === null) return null;
  const body = (error as { body?: unknown }).body;
  if (typeof body !== 'object' || body === null) return null;
  const details = (body as { details?: unknown }).details;
  if (typeof details !== 'object' || details === null) return null;
  const review = (details as { review?: unknown }).review;
  if (
    typeof review === 'object' &&
    review !== null &&
    typeof (review as Review).id === 'number' &&
    typeof (review as Review).revision === 'number' &&
    Array.isArray((review as Review).threads) &&
    Array.isArray((review as Review).rounds)
  ) {
    return review as Review;
  }
  return null;
}
