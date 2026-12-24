// Pure helpers and view-model shapes shared by the code review workspace
// components (CodeReviewPanel, DiffFileCard, DiffHunkTable, DiffFileRail).
// Like its Phase 4 siblings (`reviewPlacement`, `reviewState`, `diffLayout`,
// `diffTree`), this module holds no DOM and no API access: the panels own
// fetching and mutation, the components own markup, and everything a test
// might want to pin lives here.

import type { ChangeFile, ChangeScope, ChangeSide, Review } from '../types';
import type { ChangeThreadPlacement } from './reviewPlacement';

// --- Scope strings ------------------------------------------------------------
// `ReviewThreadDto.scope` and the `?scope=` deep-link query spell a scope the
// same way: `all`, `unstaged`, or `commit:<full-sha>`. These two functions are
// that wire format's whole grammar.

/** The canonical string form of a scope — thread scopes, URL queries, banners. */
export function scopeToString(scope: ChangeScope): string {
  if (scope.kind === 'commit') return `commit:${scope.sha}`;
  if (scope.kind === 'unstaged') return 'unstaged';
  return 'all';
}

/** Parse a scope string (`?scope=` deep link, thread scope). `''` reads as
 *  `all`; anything unrecognizable reads as nothing at all, so a bad query
 *  never silently re-targets the review. */
export function parseScopeString(value: string): ChangeScope | null {
  const trimmed = value.trim();
  if (trimmed === '' || trimmed === 'all') return { kind: 'all' };
  if (trimmed === 'unstaged') return { kind: 'unstaged' };
  if (trimmed.startsWith('commit:')) {
    const sha = trimmed.slice('commit:'.length).trim();
    if (sha !== '') return { kind: 'commit', sha };
  }
  return null;
}

/** Human phrasing of a scope for the header banner and picker. */
export function scopeLabel(scope: ChangeScope): string {
  if (scope.kind === 'commit') return `commit ${scope.sha.slice(0, 8)}`;
  if (scope.kind === 'unstaged') return 'unstaged changes';
  return 'all changes';
}

// --- View-model shapes -----------------------------------------------------------

/** A contiguous picked line range on one side of one file, with the exact
 *  rendered texts — everything a composer or re-anchor needs. */
export interface LineSelection {
  side: ChangeSide;
  startLine: number;
  endLine: number;
  selected: string[];
}

/** A change thread with its resolved placement plus the envelope it belongs
 *  to — what every diff surface needs to render one card. */
export interface PlacedThread extends ChangeThreadPlacement {
  review: Review;
}

/** The effective file a diff card renders: the served `ChangeFileDto`, or a
 *  copy whose `hunks` were replaced wholesale after a `mode = "hunks"` load
 *  of a previously truncated file. */
export type ChangeFileView = ChangeFile;

/** One open, unsaved line composer pinned into the diff. Panel-owned state,
 *  never pending words: not counted by the tray's manifest, not sent by a
 *  submit, and preserved across snapshot refreshes. */
export interface OpenComposer {
  id: string;
  pathBytes: string;
  pathDisplay: string;
  side: ChangeSide;
  startLine: number;
  endLine: number;
  /** The lines' texts as rendered when the composer opened — the
   *  `expected_text_hash` input the server re-verifies on save. */
  selected: string[];
  /** The scope the composer was opened under; the anchor saves against the
   *  snapshot that scope names, not whatever lens is active at save time. */
  scope: ChangeScope;
  /** Mirrored unsaved text, so a refresh never loses a typed word. */
  text: string;
  /** The pinned lines no longer render in the current view — the composer
   *  parks with a clear warning instead of vanishing. */
  orphaned: boolean;
  error?: string;
}

/** A composer request resolved to the file that produced it. */
export interface ComposerRequest extends LineSelection {
  pathBytes: string;
  pathDisplay: string;
}

/** Fresh composer ids, without a runtime id dependency. */
let composerSeq = 0;
export function nextComposerId(): string {
  composerSeq += 1;
  return `composer-${Date.now().toString(36)}-${composerSeq}`;
}
