<script setup lang="ts">
import {
  computed,
  nextTick,
  onActivated,
  onBeforeUnmount,
  onDeactivated,
  onMounted,
  ref,
  watch,
} from 'vue';
import { useRoute, useRouter } from 'vue-router';
import {
  ApiError,
  createReview,
  createReviewComment,
  getChangeFileContent,
  getChanges,
  getReviewDiffLayout,
  getSessionCommits,
  listChangesReviews,
  setReviewDiffLayout,
  updateReviewComment,
  type ReviewDiffLayout,
} from '../../api';
import { me } from '../../auth';
import {
  NO_EXPANSIONS,
  type ExpandAction,
  type ExpandedSides,
  type LineSpan,
} from '../../lib/diffLayout';
import {
  computeLinesSha256,
  composerRangeRenders,
  fileView,
  partitionChangeThreads,
  type ChangeThreadPlacement,
  type FileView,
} from '../../lib/reviewPlacement';
import {
  conflictReviewFrom,
  reconcileConflict,
  wayfindingOrder,
  type WaypointPlacement,
} from '../../lib/reviewState';
import {
  nextComposerId,
  parseScopeString,
  scopeLabel,
  scopeToString,
  type ChangeFileView,
  type ComposerRequest,
  type LineSelection,
  type OpenComposer,
  type PlacedThread,
} from '../../lib/reviewWorkspace';
import { openSessionEvents, type SessionEventsHandle } from '../../lib/sessionEvents';
import type {
  ChangeAnchor,
  ChangeFile,
  ChangeHunk,
  ChangeScope,
  ChangeSet,
  CommitsView,
  Review,
  ReviewThread,
} from '../../types';
import DiffFileCard from './DiffFileCard.vue';
import DiffFileRail from './DiffFileRail.vue';
import ReviewLineComposer from './ReviewLineComposer.vue';
import ReviewNoteHistory from './ReviewNoteHistory.vue';
import ReviewSubmissionTray from './ReviewSubmissionTray.vue';
import ReviewThreadCard from './ReviewThreadCard.vue';
import ReviewWayfindingPill from './ReviewWayfindingPill.vue';

// The Code Review tab root: the change-set review workspace of feature spec
// §7 / technical spec §8. One scope lens over the session's git work (all
// changes, one commit, or unstaged), the note history on top, the file rail
// beside the diff canvas, the unplaceable words persisted at the bottom, the
// wayfinding pill across every unresolved thread, and the scope-agnostic
// submission tray. The panel owns ALL mutable state — open threads, open
// composers, expansions, collapse, re-anchor mode — so a refresh that changes
// nothing is invisible, and a refresh that does installs new state without
// losing a typed word (§10 "Freshness and liveness").

const props = defineProps<{ id: string; active: boolean }>();

const route = useRoute();
const router = useRouter();

const operator = computed(() => me.username ?? '');

// --- Scope: the lens over the same, single review subject ------------------------

const initialScope =
  typeof route.query.scope === 'string' ? parseScopeString(route.query.scope) : null;
const scope = ref<ChangeScope>(initialScope ?? { kind: 'all' });
const scopeString = computed(() => scopeToString(scope.value));

function setScopeFromString(value: string) {
  const next = parseScopeString(value);
  if (!next || scopeToString(next) === scopeString.value) return;
  scope.value = next;
}

// A deep link (`?scope=commit:<sha>` from the Commits tab or a shared URL)
// retargets the lens. A tab re-entry without a query keeps the current lens —
// the reviewer's place is preserved, like the Artifacts tab choice before it.
watch(
  () => route.query.scope,
  (value) => {
    if (typeof value === 'string') setScopeFromString(value);
  },
);

watch(scope, () => {
  void router.replace({ query: { ...route.query, scope: scopeString.value } });
  clearPerSnapshotState();
  void refresh();
});

// --- Snapshot data ---------------------------------------------------------------

const changes = ref<ChangeSet | null>(null);
const reviews = ref<Review[]>([]);
const commitsView = ref<CommitsView | null>(null);
const loading = ref(false);
const error = ref('');
const actionError = ref('');

const ownReview = computed(
  () => reviews.value.find((review) => review.created_by === operator.value) ?? null,
);

function replaceReview(next: Review) {
  const index = reviews.value.findIndex((review) => review.id === next.id);
  if (index < 0) reviews.value = [next, ...reviews.value];
  else reviews.value = reviews.value.map((review, i) => (i === index ? next : review));
}

function reviewByThreadId(threadId: number): Review | null {
  for (const review of reviews.value) {
    if (review.threads.some((thread) => thread.id === threadId)) return review;
  }
  return null;
}

// --- Split / Unified preference --------------------------------------------------

const layout = ref<ReviewDiffLayout>('split');
onMounted(() => {
  void getReviewDiffLayout().then((saved) => {
    layout.value = saved;
  });
});

function setLayout(next: ReviewDiffLayout) {
  if (layout.value === next) return;
  layout.value = next;
  void setReviewDiffLayout(next).catch(() => {});
}

// --- Per-snapshot ephemera: expansions, full hunks, collapse ----------------------

const expandedByFile = ref<Record<string, ExpandedSides>>({});
const fullHunks = ref<Record<string, ChangeHunk[]>>({});
const expandingPaths = ref<ReadonlySet<string>>(new Set());
const collapsedFiles = ref<ReadonlySet<string>>(new Set());
const forceMounted = ref<ReadonlySet<string>>(new Set());

const seenFilePaths = new Set<string>();
// Generated files start collapsed — but only the first time each file is
// seen: a refresh must never re-collapse what the operator opened by hand.
watch(
  () => changes.value,
  (snapshot) => {
    if (!snapshot) return;
    let next: Set<string> | null = null;
    for (const file of snapshot.files) {
      if (seenFilePaths.has(file.path.bytes)) continue;
      seenFilePaths.add(file.path.bytes);
      if (file.generated) {
        next ??= new Set(collapsedFiles.value);
        next.add(file.path.bytes);
      }
    }
    if (next) collapsedFiles.value = next;
  },
);

/** The effective file each card renders: served hunks, or the full hunks a
 *  `mode = "hunks"` load replaced them with. */
const effectiveFiles = computed<ChangeFileView[]>(() =>
  (changes.value?.files ?? []).map((file) => {
    const full = fullHunks.value[file.path.bytes];
    return full ? { ...file, hunks: full, truncated: false } : file;
  }),
);

/** Every rendered line per file and side — hunk lines plus client-loaded
 *  expanded context — exactly what `reviewPlacement` validates anchors and
 *  composers against. */
const fileViews = computed<ReadonlyMap<string, FileView>>(() => {
  const map = new Map<string, FileView>();
  for (const file of effectiveFiles.value) {
    const oldLines = new Map<number, string>();
    const newLines = new Map<number, string>();
    for (const hunk of file.hunks) {
      for (const line of hunk.lines) {
        if (line.old_line !== null) oldLines.set(line.old_line, line.text);
        if (line.new_line !== null) newLines.set(line.new_line, line.text);
      }
    }
    const expanded = expandedByFile.value[file.path.bytes];
    if (expanded) {
      for (const [n, line] of Object.entries(expanded.old)) oldLines.set(Number(n), line.text);
      for (const [n, line] of Object.entries(expanded.new)) newLines.set(Number(n), line.text);
    }
    map.set(file.path.bytes, fileView(true, oldLines, newLines));
  }
  return map;
});

function clearPerSnapshotState() {
  expandedByFile.value = {};
  fullHunks.value = {};
}

function setAdd<T>(current: ReadonlySet<T>, value: T): ReadonlySet<T> {
  const next = new Set(current);
  next.add(value);
  return next;
}

function setDelete<T>(current: ReadonlySet<T>, value: T): ReadonlySet<T> {
  const next = new Set(current);
  next.delete(value);
  return next;
}

function toggleCollapse(pathBytes: string) {
  collapsedFiles.value = collapsedFiles.value.has(pathBytes)
    ? setDelete(collapsedFiles.value, pathBytes)
    : setAdd(collapsedFiles.value, pathBytes);
}

function unfoldThreads(threadIds: number[]) {
  let next = openThreadIds.value;
  for (const id of threadIds) next = setAdd(next, id);
  openThreadIds.value = next;
}

// --- Thread placement ------------------------------------------------------------

const allThreads = computed<ReviewThread[]>(() =>
  reviews.value.flatMap((review) => review.threads),
);

interface Placements {
  byFile: ReadonlyMap<string, PlacedThread[]>;
  strips: ReadonlyMap<string, PlacedThread[]>;
  bottomOutdated: PlacedThread[];
}

const placements = computed<Placements>(() => {
  const partitioned = partitionChangeThreads(allThreads.value, fileViews.value, scopeString.value);
  const reviewOf = new Map<number, Review>();
  for (const review of reviews.value) {
    for (const thread of review.threads) reviewOf.set(thread.id, review);
  }
  const withReview = (entries: readonly ChangeThreadPlacement[]): PlacedThread[] =>
    entries
      .filter((entry) => reviewOf.has(entry.thread.id))
      .map((entry) => ({ ...entry, review: reviewOf.get(entry.thread.id)! }));
  const byFile = new Map<string, PlacedThread[]>();
  for (const [path, entries] of partitioned.placed) byFile.set(path, withReview(entries));
  const strips = new Map<string, PlacedThread[]>();
  for (const [path, entries] of partitioned.fileStrips) strips.set(path, withReview(entries));
  return {
    byFile,
    strips,
    bottomOutdated: withReview(partitioned.bottomOutdated),
  };
});

/** This reviewer's pending change comments per file — the rail's badges. */
const pendingCounts = computed<Record<string, number>>(() => {
  const counts: Record<string, number> = {};
  for (const thread of allThreads.value) {
    if (thread.round_id !== null || thread.kind !== 'change' || !thread.anchor) continue;
    if (!('path' in thread.anchor)) continue;
    const path = (thread.anchor as ChangeAnchor).path.bytes;
    counts[path] = (counts[path] ?? 0) + 1;
  }
  return counts;
});

// --- Open threads: pending + unresolved start open, resolved start folded --------
// A resolved thread that reopens (an agent's reply, a peer's reopen) unfolds
// on its own — a fresh answer must never hide inside a folded card.

const openThreadIds = ref<ReadonlySet<number>>(new Set());
const seenThreadIds = new Set<number>();
const seenResolved = new Map<number, boolean>();

function seedThreadStates(list: readonly Review[]) {
  let next: ReadonlySet<number> | null = null;
  for (const review of list) {
    for (const thread of review.threads) {
      const wasResolved = seenResolved.get(thread.id);
      seenResolved.set(thread.id, thread.resolved);
      if (wasResolved === undefined) {
        if (seenThreadIds.has(thread.id)) continue;
        seenThreadIds.add(thread.id);
        if (thread.round_id === null || !thread.resolved) {
          next = setAdd(next ?? openThreadIds.value, thread.id);
        }
      } else if (wasResolved && !thread.resolved) {
        next = setAdd(next ?? openThreadIds.value, thread.id);
      }
    }
  }
  if (next) openThreadIds.value = next;
}

function closeThread(threadId: number) {
  openThreadIds.value = setDelete(openThreadIds.value, threadId);
}

// --- Unsaved composers (any number open, never moved or co-opted) ------------------

const composers = ref<OpenComposer[]>([]);
const busyComposerIds = ref<ReadonlySet<string>>(new Set());

const unsavedComposerCount = computed(
  () => composers.value.filter((composer) => composer.text.trim() !== '').length,
);

/** Composers whose file left the diff entirely (§4.2's never-lose rule): the
 *  per-file strip cannot host them, so they render in a visible section
 *  beside the bottom outdated section — always seen, closed, or saved. */
const lostComposers = computed(() => {
  const paths = new Set(effectiveFiles.value.map((file) => file.path.bytes));
  return composers.value.filter((composer) => !paths.has(composer.pathBytes));
});

function openComposer(request: ComposerRequest) {
  composers.value = [
    ...composers.value,
    {
      id: nextComposerId(),
      pathBytes: request.pathBytes,
      pathDisplay: request.pathDisplay,
      side: request.side,
      startLine: request.startLine,
      endLine: request.endLine,
      selected: request.selected,
      // The anchor saves against the snapshot this lens names; the composer
      // keeps the lens it was opened under even if the operator switches.
      scope: scope.value,
      text: '',
      orphaned: false,
    },
  ];
}

function removeComposer(id: string) {
  composers.value = composers.value.filter((composer) => composer.id !== id);
  busyComposerIds.value = setDelete(busyComposerIds.value, id);
}

function composerText(id: string, text: string) {
  const composer = composers.value.find((entry) => entry.id === id);
  if (composer) composer.text = text;
}

/** Keep every composer whose lines still render (re-accepting the current
 *  text); park the rest with their typed words and a warning. */
function refreshComposerAnchors() {
  for (const composer of composers.value) {
    const view = fileViews.value.get(composer.pathBytes);
    if (!view || !composerRangeRenders(composer, view)) {
      composer.orphaned = true;
      continue;
    }
    composer.orphaned = false;
    const lines = composer.side === 'old' ? view.oldLines : view.newLines;
    const selected: string[] = [];
    for (let n = composer.startLine; n <= composer.endLine; n++) {
      const text = lines.get(n);
      if (text === undefined) {
        composer.orphaned = true;
        selected.length = 0;
        break;
      }
      selected.push(text);
    }
    if (!composer.orphaned) composer.selected = selected;
  }
}

async function saveComposer(id: string, body: string) {
  const composer = composers.value.find((entry) => entry.id === id);
  if (!composer || body.trim() === '') return;
  busyComposerIds.value = setAdd(busyComposerIds.value, id);
  composer.error = '';
  try {
    let review = ownReview.value;
    if (!review) {
      review = await createReview(props.id, { subject_kind: 'changes', subject_key: 'changes' });
      replaceReview(review);
    }
    const expectedTextHash = await computeLinesSha256(composer.selected);
    const fresh = await createReviewComment(review.id, {
      expected_revision: review.revision,
      anchor: {
        kind: 'change',
        scope: composer.scope,
        path_bytes: composer.pathBytes,
        side: composer.side,
        start_line: composer.startLine,
        end_line: composer.endLine,
        expected_text_hash: expectedTextHash,
      },
      body,
    });
    replaceReview(fresh);
    removeComposer(id);
    seedThreadStates([fresh]);
    const newest = fresh.threads.filter((thread) => thread.kind === 'change').at(-1);
    if (newest) unfoldThreads([newest.id]);
  } catch (cause) {
    const fresh = conflictReviewFrom(cause);
    if (fresh) {
      // A peer or another tab got there first: install the latest state and
      // keep every composer that holds words (§5.4) — never a silent loss.
      const reconciled = reconcileConflict(
        ownReview.value ?? fresh,
        fresh,
        composers.value.map((entry) => ({
          id: entry.id,
          pathDisplay: entry.pathDisplay,
          side: entry.side,
          startLine: entry.startLine,
          endLine: entry.endLine,
          text: entry.text,
        })),
      );
      replaceReview(fresh);
      const kept = new Set(reconciled.composers.map((entry) => entry.id));
      composers.value = composers.value.filter((entry) => kept.has(entry.id));
      const surviving = composers.value.find((entry) => entry.id === id);
      if (surviving) {
        surviving.error =
          'Someone else changed this review first — the latest state is loaded; save again to add your comment.';
      }
    } else {
      const surviving = composers.value.find((entry) => entry.id === id);
      if (surviving) {
        surviving.error =
          cause instanceof ApiError ? cause.message : 'the comment could not be saved';
      }
    }
  } finally {
    busyComposerIds.value = setDelete(busyComposerIds.value, id);
  }
}

// --- Re-anchor: pick a fresh range for a pending stale change comment --------------

const reanchorThreadId = ref<number | null>(null);
const reanchorActive = computed(() => reanchorThreadId.value !== null);

function toggleReanchor(threadId: number) {
  reanchorThreadId.value = reanchorThreadId.value === threadId ? null : threadId;
  actionError.value = '';
}

async function applyReanchor(request: ComposerRequest) {
  const threadId = reanchorThreadId.value;
  if (threadId === null) return;
  const review = reviewByThreadId(threadId);
  if (!review) {
    reanchorThreadId.value = null;
    return;
  }
  try {
    const expectedTextHash = await computeLinesSha256(request.selected);
    const fresh = await updateReviewComment(review.id, threadId, {
      expected_revision: review.revision,
      anchor: {
        kind: 'change',
        scope: scope.value,
        path_bytes: request.pathBytes,
        side: request.side,
        start_line: request.startLine,
        end_line: request.endLine,
        expected_text_hash: expectedTextHash,
      },
    });
    replaceReview(fresh);
    reanchorThreadId.value = null;
    actionError.value = '';
  } catch (cause) {
    const fresh = conflictReviewFrom(cause);
    if (fresh) {
      replaceReview(fresh);
      actionError.value =
        'Someone else changed this review first — the latest state is loaded; pick the replacement range again.';
    } else {
      actionError.value =
        cause instanceof ApiError ? cause.message : 'the comment could not be re-anchored';
    }
  }
}

// --- On-demand content: expand context, load a truncated file's full diff ----------

async function expand(pathBytes: string, action: ExpandAction) {
  expandingPaths.value = setAdd(expandingPaths.value, pathBytes);
  try {
    const sides: Array<['old' | 'new', LineSpan | null]> = [
      ['old', action.old],
      ['new', action.new],
    ];
    const loaded = await Promise.all(
      sides.map(([side, span]) =>
        span
          ? getChangeFileContent(props.id, {
              scope: scope.value,
              path_bytes: pathBytes,
              side,
              mode: { mode: 'lines', start_line: span.start, end_line: span.end },
            })
          : null,
      ),
    );
    const current = expandedByFile.value[pathBytes] ?? NO_EXPANSIONS;
    const merged: ExpandedSides = { old: { ...current.old }, new: { ...current.new } };
    loaded.forEach((result, index) => {
      const [side] = sides[index];
      if (!result) return;
      for (const line of result.lines) merged[side][line.line_number] = line;
    });
    expandedByFile.value = { ...expandedByFile.value, [pathBytes]: merged };
    // An expansion can rescue a parked composer whose lines came back.
    refreshComposerAnchors();
  } catch (cause) {
    actionError.value =
      cause instanceof ApiError ? cause.message : 'the context lines could not be loaded';
  } finally {
    expandingPaths.value = setDelete(expandingPaths.value, pathBytes);
  }
}

async function loadFullDiff(pathBytes: string) {
  expandingPaths.value = setAdd(expandingPaths.value, pathBytes);
  try {
    const result = await getChangeFileContent(props.id, {
      scope: scope.value,
      path_bytes: pathBytes,
      side: 'new',
      mode: { mode: 'hunks' },
    });
    if (result.hunks) {
      fullHunks.value = { ...fullHunks.value, [pathBytes]: result.hunks };
      refreshComposerAnchors();
    }
  } catch (cause) {
    actionError.value =
      cause instanceof ApiError ? cause.message : 'the full diff could not be loaded';
  } finally {
    expandingPaths.value = setDelete(expandingPaths.value, pathBytes);
  }
}

// --- Wayfinding: every unresolved thread, in reading order --------------------------

// A wayfinding jump must unfold even a delivered note the person folded by
// hand inside the note history, so the target card exists to center on.
const noteHistoryRef = ref<InstanceType<typeof ReviewNoteHistory> | null>(null);

const waypoints = computed<ReadonlyMap<number, WaypointPlacement>>(() => {
  const map = new Map<number, WaypointPlacement>();
  for (const [pathBytes, list] of placements.value.byFile) {
    for (const placed of list) {
      if (placed.placement.kind !== 'placed') continue;
      map.set(placed.thread.id, { pathBytes, line: placed.placement.startLine });
    }
  }
  return map;
});

const wayThreads = computed<ReviewThread[]>(() =>
  wayfindingOrder(reviews.value, effectiveFiles.value, waypoints.value),
);

const wayIndex = ref(0);

async function expandAndMountFile(pathBytes: string) {
  collapsedFiles.value = setDelete(collapsedFiles.value, pathBytes);
  forceMounted.value = setAdd(forceMounted.value, pathBytes);
  await nextTick();
  await nextTick();
}

async function jumpToThread(thread: ReviewThread) {
  if (thread.kind === 'change' && thread.anchor && 'path' in thread.anchor) {
    await expandAndMountFile((thread.anchor as ChangeAnchor).path.bytes);
  }
  // An overall note folds inside the note history, not the thread set: open
  // it there so the card below has something to scroll to and center.
  if (thread.kind === 'overall') noteHistoryRef.value?.openNote(thread.id);
  unfoldThreads([thread.id]);
  await nextTick();
  panelEl.value
    ?.querySelector(`[data-thread-id="${thread.id}"]`)
    ?.scrollIntoView({ block: 'center' });
}

function onWayfindingMove(thread: ReviewThread, index: number) {
  wayIndex.value = index;
  void jumpToThread(thread);
}

function onTrayFocusComment(thread: ReviewThread) {
  wayIndex.value = Math.max(
    0,
    wayThreads.value.findIndex((entry) => entry.id === thread.id),
  );
  void jumpToThread(thread);
}

// --- Rail jumps + scroll spy ---------------------------------------------------------

const panelEl = ref<HTMLElement | null>(null);
const scrollRoot = ref<HTMLElement | null>(null);
const activePath = ref('');

async function jumpToFile(pathBytes: string) {
  await expandAndMountFile(pathBytes);
  panelEl.value
    ?.querySelector(`[data-file-card="${CSS.escape(pathBytes)}"]`)
    ?.scrollIntoView({ block: 'start' });
}

let spyFrame: number | null = null;
function onScroll() {
  if (spyFrame !== null) return;
  spyFrame = requestAnimationFrame(() => {
    spyFrame = null;
    const root = scrollRoot.value;
    if (!root) return;
    const rootTop = root.getBoundingClientRect().top;
    let active = '';
    for (const header of root.querySelectorAll<HTMLElement>('[data-file-header]')) {
      const top = header.getBoundingClientRect().top;
      if (top - rootTop <= 48) active = header.dataset.fileHeader ?? active;
      else break;
    }
    if (active !== '') activePath.value = active;
  });
}

// --- Snapshot loading + the invisible no-op refresh -----------------------------------

let refreshEpoch = 0;

function hunkSignature(file: ChangeFile): string {
  return JSON.stringify(file.hunks);
}

async function refresh() {
  if (!props.active) return;
  const epoch = ++refreshEpoch;
  const scopeAtCall = scope.value;
  loading.value = true;
  try {
    const [nextChanges, nextReviews] = await Promise.all([
      getChanges(props.id, scopeAtCall),
      listChangesReviews(props.id),
    ]);
    if (epoch !== refreshEpoch || scopeAtCall !== scope.value) return;
    // A successful read clears the banner — including the no-op path below,
    // so a refresh that changes nothing still retires a stale error.
    error.value = '';
    if (JSON.stringify(nextReviews) !== JSON.stringify(reviews.value)) {
      reviews.value = nextReviews;
      seedThreadStates(nextReviews);
    }
    const current = changes.value;
    if (
      current &&
      nextChanges.snapshot_id !== null &&
      nextChanges.snapshot_id === current.snapshot_id
    ) {
      // Invisible no-op: nothing changed — do not swap the changes ref or
      // disturb scroll, expansions, open threads, or open composers.
      return;
    }
    changes.value = nextChanges;
    installSnapshotEphemera(current, nextChanges);
  } catch (cause) {
    error.value = (cause as Error).message;
  } finally {
    if (epoch === refreshEpoch) loading.value = false;
  }
}

/** Keep a file's expansions and full-hunk load only while its served hunks
 *  are byte-identical — the same diff against the same base means the same
 *  file content on both sides, so the loaded lines still describe it. */
function installSnapshotEphemera(previous: ChangeSet | null, next: ChangeSet) {
  const previousFiles = new Map((previous?.files ?? []).map((file) => [file.path.bytes, file]));
  const nextExpanded: Record<string, ExpandedSides> = {};
  const nextFullHunks: Record<string, ChangeHunk[]> = {};
  for (const file of next.files) {
    const before = previousFiles.get(file.path.bytes);
    const unchanged = before ? hunkSignature(before) === hunkSignature(file) : false;
    if (!unchanged) continue;
    const expanded = expandedByFile.value[file.path.bytes];
    if (expanded) nextExpanded[file.path.bytes] = expanded;
    const full = fullHunks.value[file.path.bytes];
    if (full) nextFullHunks[file.path.bytes] = full;
  }
  expandedByFile.value = nextExpanded;
  fullHunks.value = nextFullHunks;
  refreshComposerAnchors();
}

async function loadCommits() {
  if (!props.active) return;
  try {
    commitsView.value = await getSessionCommits(props.id);
  } catch {
    // The picker is optional chrome; a failed commits read leaves the last
    // list in place and never blocks the review.
  }
}

/** The active commit scope when the listing's first page does not include
 *  it (an older commit deep-linked from a shared URL): the picker still
 *  needs a visible, selected row naming the lens. */
const unlistedCommitScope = computed(() => {
  if (scope.value.kind !== 'commit') return null;
  const sha = scope.value.sha;
  if ((commitsView.value?.commits ?? []).some((commit) => commit.sha === sha)) return null;
  return sha;
});

const baseProblem = computed(() => {
  const base = changes.value?.base;
  if (!base || base.state !== 'unavailable') return '';
  const reasons: Record<string, string> = {
    unborn_head: 'this worktree has no commits yet',
    missing_base: `no local or remote-tracking ref resolves the base ${base.reference}`,
    no_merge_base: `this branch shares no history with ${base.reference}`,
  };
  return `Changes unavailable: ${reasons[base.reason] ?? base.reason}.`;
});

// --- Live freshness (§10): one multiplexed stream, coalesced --------------------------

const REFRESH_KINDS = [
  'review_submitted',
  'review_delivery',
  'review_reply',
  'review_resolved',
  'turn_completed',
  'session_status',
  'hook',
  'artifact_written',
] as const;
const COALESCE_MS = 250;

let events: SessionEventsHandle | null = null;
let refreshTimer: ReturnType<typeof setTimeout> | null = null;

function scheduleRefresh() {
  if (refreshTimer !== null) clearTimeout(refreshTimer);
  refreshTimer = setTimeout(() => {
    refreshTimer = null;
    void refresh();
    void loadCommits();
  }, COALESCE_MS);
}

function openStream() {
  events = openSessionEvents(props.id);
  for (const kind of REFRESH_KINDS) events.on(kind, scheduleRefresh);
  // The stream is live-only: a reconnect can drop events, so every
  // (re)connection re-snapshots.
  events.onOpen(() => {
    void refresh();
    void loadCommits();
  });
}

function closeStream() {
  events?.close();
  events = null;
  if (refreshTimer !== null) {
    clearTimeout(refreshTimer);
    refreshTimer = null;
  }
}

function onWindowFocus() {
  // Another tab may have edited the operator's private draft — no SSE event
  // carries that, but focus is when the person expects to see it.
  if (props.active) {
    void refresh();
    void loadCommits();
  }
}

onMounted(() => {
  openStream();
  void refresh();
  void loadCommits();
  window.addEventListener('focus', onWindowFocus);
});

// Returning to the pane (kept-alive session return, or a warm v-show tab
// flip) re-snapshots: the world moved while the surface was hidden. The
// initial mount already loaded and opened the stream — onActivated fires on
// that first mount too, so guard like SessionDetail does.
onActivated(() => {
  if (events) return;
  openStream();
  void refresh();
  void loadCommits();
});
watch(
  () => props.active,
  (active) => {
    if (active) {
      void refresh();
      void loadCommits();
    }
  },
);

onDeactivated(closeStream);
onBeforeUnmount(() => {
  closeStream();
  window.removeEventListener('focus', onWindowFocus);
  if (spyFrame !== null) cancelAnimationFrame(spyFrame);
});

// --- Tray events ----------------------------------------------------------------------

function onTrayDiscarded() {
  void refresh();
}

function onTraySubmitted(fresh: Review) {
  replaceReview(fresh);
  wayIndex.value = 0;
}
</script>

<template>
  <section
    ref="panelEl"
    class="flex h-full min-h-0 flex-col overflow-hidden"
    aria-label="Code review"
    data-testid="code-review-panel"
  >
    <!-- Header: scope picker, non-default scope banner, layout toggle, refresh. -->
    <header class="shrink-0 border-b border-line px-3 py-2" data-testid="code-review-header">
      <div class="flex flex-wrap items-center gap-2">
        <h2 class="text-sm font-semibold text-fg">Code Review</h2>
        <label class="sr-only" for="review-scope-picker">Review scope</label>
        <select
          id="review-scope-picker"
          class="rounded border border-line bg-input px-1.5 py-1 text-xs text-fg"
          data-testid="review-scope-picker"
          :value="scopeString"
          @change="setScopeFromString(($event.target as HTMLSelectElement).value)"
        >
          <option value="all">All changes</option>
          <option value="unstaged">Unstaged changes</option>
          <optgroup v-if="commitsView?.commits.length || unlistedCommitScope" label="Commits">
            <option
              v-for="commit in commitsView?.commits ?? []"
              :key="commit.sha"
              :value="`commit:${commit.sha}`"
            >
              {{ commit.short_sha }} · {{ commit.subject }}
            </option>
            <!-- A commit scope outside the listing's first page still needs a
                 selected, readable row — a deep link must not blank the picker. -->
            <option v-if="unlistedCommitScope" :value="`commit:${unlistedCommitScope}`">
              {{ unlistedCommitScope.slice(0, 8) }} · this commit
            </option>
          </optgroup>
        </select>
        <div
          class="flex items-center rounded border border-line text-xs"
          role="group"
          aria-label="Diff layout"
        >
          <button
            type="button"
            class="px-2 py-1"
            :class="layout === 'split' ? 'bg-accent text-accent-fg' : 'text-muted hover:text-fg'"
            :aria-pressed="layout === 'split'"
            data-testid="review-layout-split"
            @click="setLayout('split')"
          >
            Split
          </button>
          <button
            type="button"
            class="px-2 py-1"
            :class="layout === 'unified' ? 'bg-accent text-accent-fg' : 'text-muted hover:text-fg'"
            :aria-pressed="layout === 'unified'"
            data-testid="review-layout-unified"
            @click="setLayout('unified')"
          >
            Unified
          </button>
        </div>
        <span v-if="loading && !changes" class="text-xs text-muted">Loading…</span>
        <span
          v-else-if="changes && changes.truncated"
          class="text-2xs text-block"
          title="This response reached its display bounds"
        >
          bounded view
        </span>
        <button
          type="button"
          class="btn-secondary ml-auto px-2 py-1 text-xs"
          data-testid="code-review-refresh"
          @click="
            void refresh();
            void loadCommits();
          "
        >
          Refresh
        </button>
      </div>
      <p
        v-if="scope.kind !== 'all'"
        class="mt-1.5 flex flex-wrap items-center gap-2 rounded border border-attn-line bg-attn-soft px-2 py-1 text-2xs text-attn"
        data-testid="review-scope-banner"
      >
        <span>
          Reviewing {{ scopeLabel(scope) }} — words drafted here join the same single review.
        </span>
        <button
          type="button"
          class="btn-secondary px-1.5 py-0.5 text-2xs"
          data-testid="review-scope-return-all"
          @click="setScopeFromString('all')"
        >
          ← All changes
        </button>
      </p>
    </header>

    <p v-if="error" class="mx-3 mt-2 rounded bg-block-soft p-2 text-xs text-block" role="alert">
      {{ error }}
    </p>
    <p
      v-if="actionError"
      class="mx-3 mt-2 rounded bg-block-soft p-2 text-xs text-block"
      role="alert"
      data-testid="code-review-action-error"
    >
      {{ actionError }}
    </p>

    <!-- The review surface scrolls as one: note history on top, the rail
         sticky beside the file cards, the outdated section and the tray below. -->
    <div
      ref="scrollRoot"
      class="min-h-0 flex-1 overflow-y-auto"
      data-testid="code-review-scroll"
      @scroll.passive="onScroll"
    >
      <div class="px-3 pt-2">
        <ReviewNoteHistory
          ref="noteHistoryRef"
          :reviews="reviews"
          :operator="operator"
          @updated="replaceReview"
        />
      </div>

      <div class="flex items-start px-3 pb-3">
        <aside class="sticky top-0 hidden max-h-[60vh] w-64 shrink-0 overflow-y-auto sm:block">
          <DiffFileRail
            :files="effectiveFiles"
            :pending-counts="pendingCounts"
            :active-path="activePath"
            @select="jumpToFile"
          />
        </aside>

        <div class="min-w-0 flex-1 sm:pl-3">
          <p v-if="baseProblem" class="rounded border border-line p-3 text-sm text-muted">
            {{ baseProblem }}
          </p>
          <p
            v-else-if="changes && effectiveFiles.length === 0"
            class="rounded border border-line p-3 text-sm text-muted"
            data-testid="code-review-empty"
          >
            No changes in this scope.
          </p>
          <template v-else>
            <DiffFileCard
              v-for="file in effectiveFiles"
              :key="file.path.bytes"
              :file="file"
              :layout="layout"
              :expanded="expandedByFile[file.path.bytes] ?? NO_EXPANSIONS"
              :expanding="expandingPaths.has(file.path.bytes)"
              :threads="placements.byFile.get(file.path.bytes) ?? []"
              :strip-threads="placements.strips.get(file.path.bytes) ?? []"
              :composers="
                composers.filter(
                  (composer) => composer.pathBytes === file.path.bytes && !composer.orphaned,
                )
              "
              :orphan-composers="
                composers.filter(
                  (composer) => composer.pathBytes === file.path.bytes && composer.orphaned,
                )
              "
              :open-thread-ids="openThreadIds"
              :operator="operator"
              :reanchor-active="reanchorActive"
              :reanchor-thread-id="reanchorThreadId"
              :busy-composer-ids="busyComposerIds"
              :collapsed="collapsedFiles.has(file.path.bytes)"
              :force-mounted="forceMounted.has(file.path.bytes)"
              :scroll-root="scrollRoot"
              @toggle-collapse="toggleCollapse(file.path.bytes)"
              @expand="(action) => void expand(file.path.bytes, action)"
              @load-full="void loadFullDiff(file.path.bytes)"
              @open-composer="openComposer"
              @select-range="void applyReanchor($event)"
              @save-composer="(id, body) => void saveComposer(id, body)"
              @cancel-composer="removeComposer"
              @composer-text="composerText"
              @thread-updated="replaceReview"
              @thread-close="closeThread"
              @thread-reanchor="toggleReanchor"
              @unfold="unfoldThreads"
            />

            <!-- Unsaved composers whose file left the diff (§4.2): always
                 visible beside the outdated section, never silently lost. -->
            <section
              v-if="lostComposers.length > 0"
              class="mt-3 rounded border border-line p-2"
              aria-label="Unsaved comments off the current diff"
              data-testid="review-bottom-composers"
            >
              <h3
                class="mb-1 font-mono text-2xs font-semibold uppercase tracking-[0.16em] text-faint"
              >
                Unsaved comments off the current diff
              </h3>
              <div v-for="composer in lostComposers" :key="composer.id" class="mb-1">
                <p
                  class="mb-1 rounded bg-attn-soft px-2 py-1 text-2xs text-attn"
                  role="status"
                  :data-testid="`diff-composer-lost-${composer.id}`"
                >
                  The file this comment was started on is not in this scope — its text is kept here.
                </p>
                <ReviewLineComposer
                  :path-display="composer.pathDisplay"
                  :side="composer.side"
                  :start-line="composer.startLine"
                  :end-line="composer.endLine"
                  :saving="busyComposerIds.has(composer.id)"
                  :error="composer.error ?? ''"
                  :initial-text="composer.text"
                  @save="(body) => void saveComposer(composer.id, body)"
                  @cancel="removeComposer(composer.id)"
                  @text-change="(text) => composerText(composer.id, text)"
                />
              </div>
            </section>

            <!-- Unplaceable words whose file left the diff (§4.2): never lost. -->
            <section
              v-if="placements.bottomOutdated.length > 0"
              class="mt-3 rounded border border-line p-2"
              aria-label="Comments off the current diff"
              data-testid="review-bottom-outdated"
            >
              <h3
                class="mb-1 font-mono text-2xs font-semibold uppercase tracking-[0.16em] text-faint"
              >
                Off the current diff
              </h3>
              <ReviewThreadCard
                v-for="placed in placements.bottomOutdated"
                :key="placed.thread.id"
                :review="placed.review"
                :thread="placed.thread"
                :operator="operator"
                @updated="replaceReview"
                @close="closeThread(placed.thread.id)"
                @reanchor="toggleReanchor"
              />
            </section>
          </template>
        </div>
      </div>

      <!-- The scope-agnostic tray: one submit from any lens sends the whole
           pending set; the single overall-note composer lives here. -->
      <div class="px-3 pb-3">
        <ReviewSubmissionTray
          :review="ownReview"
          :session-id="props.id"
          :subject="{ kind: 'changes', key: 'changes' }"
          :unsaved-composer-count="unsavedComposerCount"
          @updated="replaceReview"
          @discarded="onTrayDiscarded"
          @submitted="onTraySubmitted"
          @focus-comment="onTrayFocusComment"
        />
      </div>
    </div>

    <ReviewWayfindingPill :threads="wayThreads" :index="wayIndex" @move="onWayfindingMove" />
  </section>
</template>
