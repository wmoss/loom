<script setup lang="ts">
import {
  computed,
  h,
  isVNode,
  nextTick,
  onActivated,
  onBeforeUnmount,
  onDeactivated,
  onMounted,
  ref,
  watch,
  type VNode,
} from 'vue';
import { useRouter } from 'vue-router';
import { renderTokens } from '../markdown-render';
import { useMarkdownDoc, routeDocLink } from '../lib/markdownDoc';
import { me } from '../auth';
import type { IssueRefStatus, Review, ReviewThread } from '../types';
import {
  ApiError,
  createReview,
  createReviewComment,
  listArtifactReviews,
  sendArtifactComment,
  updateReviewComment,
} from '../api';
import {
  captureAnchor,
  locate,
  blockContaining,
  paintHighlights,
  clearHighlights,
  COMMENT_UI_ATTR,
  type TextAnchor,
} from '../discussion-anchor';
import {
  conflictReviewFrom,
  loudestMarkerState,
  wayfindingOrder,
  type WaypointPlacement,
} from '../lib/reviewState';
import { openSessionEvents, type SessionEventsHandle } from '../lib/sessionEvents';
import InlineConfirm from './InlineConfirm.vue';
import ReviewNoteHistory from './review/ReviewNoteHistory.vue';
import ReviewSubmissionTray from './review/ReviewSubmissionTray.vue';
import ReviewThreadCard from './review/ReviewThreadCard.vue';
import ReviewWayfindingPill from './review/ReviewWayfindingPill.vue';

// The document review surface: one rendered artifact revision with the
// unified multi-round review envelope laid over it (feature spec §8). The
// same shared components the change-set workspace uses render here — note
// history at the top, the scope-agnostic submission tray with the single
// overall-note composer, inline thread cards under their anchored blocks,
// and the wayfinding pill across every unresolved thread. Anchors are quoted
// text spans captured from the rendered revision (validated server-side);
// a quote that no longer renders drops to a clearly labeled stale section
// instead of disappearing, and is repaired by selecting replacement text.

// Dock/pop swaps mounts of the same document. Keep a small in-memory scroll
// ledger keyed by session + artifact + revision so the document remains where
// the reader left it across that layout change.
type ScrollSnapshot = { top: number; block?: number; offset?: number };
const scrollPositions = new Map<string, ScrollSnapshot>();
const MAX_SCROLL_POSITIONS = 100;
const LAST_SCROLL_POSITION = 'loom.artifactScrollPosition';

const props = defineProps<{
  id: string;
  path: string;
  source: string;
  refs?: Record<string, IssueRefStatus>;
  artifactName: string;
  /** The artifact revision currently rendered, which may be historical. */
  rev: number;
}>();

const router = useRouter();

// --- markdown body + scroll ownership --------------------------------------

const containerEl = ref<HTMLElement | null>(null);
const scrollerEl = ref<HTMLElement | null>(null);
let activeScrollKey = '';

function scrollKey(): string {
  return `${props.id}:${props.artifactName}:${props.rev}`;
}

function cacheScroll(key = activeScrollKey): ScrollSnapshot | undefined {
  if (!key || !scrollerEl.value) return;
  const scroller = scrollerEl.value;
  const viewportTop = scroller.getBoundingClientRect().top;
  const visible = [...scroller.querySelectorAll<HTMLElement>('[data-block]')].find(
    (element) => element.getBoundingClientRect().bottom > viewportTop,
  );
  const snapshot: ScrollSnapshot = { top: scroller.scrollTop };
  const block = visible?.getAttribute('data-block');
  if (visible && block != null) {
    snapshot.block = Number(block);
    snapshot.offset = visible.getBoundingClientRect().top - viewportTop;
  }
  if (!scrollPositions.has(key) && scrollPositions.size >= MAX_SCROLL_POSITIONS) {
    const oldest = scrollPositions.keys().next().value;
    if (oldest) scrollPositions.delete(oldest);
  }
  scrollPositions.set(key, snapshot);
  return snapshot;
}

function persistScroll(key = activeScrollKey): void {
  const snapshot = cacheScroll(key);
  if (snapshot === undefined) return;
  try {
    sessionStorage.setItem(LAST_SCROLL_POSITION, JSON.stringify({ key, ...snapshot }));
  } catch {
    // The in-module ledger still covers ordinary dock/pop swaps.
  }
}

async function restoreScroll(key: string): Promise<void> {
  await nextTick();
  if (key !== activeScrollKey || !scrollerEl.value) return;
  let snapshot = scrollPositions.get(key);
  if (snapshot === undefined) {
    try {
      const last = JSON.parse(sessionStorage.getItem(LAST_SCROLL_POSITION) ?? 'null') as {
        key?: string;
        top?: number;
        block?: number;
        offset?: number;
      } | null;
      if (last?.key === key && typeof last.top === 'number') {
        snapshot = { top: last.top, block: last.block, offset: last.offset };
      }
    } catch {
      // Invalid tab-local state is equivalent to no saved position.
    }
  }
  const scroller = scrollerEl.value;
  scroller.scrollTop = snapshot?.top ?? 0;
  if (snapshot?.block != null && snapshot.offset != null) {
    const sentinel = scroller.querySelector<HTMLElement>(`[data-block="${snapshot.block}"]`);
    if (sentinel) {
      scroller.scrollTop +=
        sentinel.getBoundingClientRect().top -
        scroller.getBoundingClientRect().top -
        snapshot.offset;
    }
  }
}

watch(
  () => [props.id, props.artifactName, props.rev] as const,
  (_next, previous) => {
    if (previous) persistScroll(`${previous[0]}:${previous[1]}:${previous[2]}`);
    activeScrollKey = scrollKey();
    void restoreScroll(activeScrollKey);
    void loadReviews();
  },
  { flush: 'sync' },
);

const { body, error, tokens, ctx } = useMarkdownDoc(props, () => {
  locateCycle();
  if (activeScrollKey) void restoreScroll(activeScrollKey);
});

// --- review state -----------------------------------------------------------

/** One document thread and the envelope it lives on. */
interface ThreadEntry {
  review: Review;
  thread: ReviewThread;
}

const reviews = ref<Review[]>([]);
const reviewError = ref('');
const reviewNotice = ref('');
const composerError = ref('');
const commentErrors = ref<Record<number, string>>({});
const activeId = ref<number | null>(null);
const layoutBusy = ref(false);
let layoutReturnFocus: HTMLElement | null = null;
// Live swap requests: the host freezes the surface around a route navigation
// while the panel freezes it again for the content swap inside, so a busy
// surface is nested under — not refused by — a second request.
let layoutDepth = 0;
const reanchorCommentId = ref<number | null>(null);

/** The signed-in operator; `created_by === operator` owns the pending words. */
const operator = computed(() => me.username ?? '');
/** The caller's own envelope, wherever the note and pending words live. */
const ownReview = computed(
  () => reviews.value.find((review) => review.created_by === operator.value) ?? null,
);
/** Every pending word the caller has on this document — the quick-send gate. */
const pendingWords = computed(() => ownReview.value?.pending_count ?? 0);
/** The tray's note composer holds typed words the server has not seen yet;
 *  quick-send must not be offered while it is dirty. */
const trayNoteDirty = ref(false);
/** A review is in progress once any pending words exist or a note is dirty. */
const reviewInProgress = computed(() => pendingWords.value > 0 || trayNoteDirty.value);

const reviewSubject = computed(() => ({
  kind: 'artifact' as const,
  key: props.artifactName,
}));

/** Document threads across every review (mine and peers'), in id order. */
const allEntries = computed<ThreadEntry[]>(() => {
  const entries: ThreadEntry[] = [];
  for (const review of reviews.value) {
    for (const thread of review.threads) {
      if (thread.kind === 'document') entries.push({ review, thread });
    }
  }
  return entries;
});

function replaceReview(next: Review) {
  const index = reviews.value.findIndex((review) => review.id === next.id);
  if (index === -1) reviews.value = [next, ...reviews.value];
  else {
    const copy = [...reviews.value];
    copy[index] = next;
    reviews.value = copy;
  }
}

/** Install a 409's fresh envelope, then say what happened in one line. */
function mutationMessage(error: unknown): string {
  const fresh = conflictReviewFrom(error);
  if (fresh) {
    replaceReview(fresh);
    return 'This review changed elsewhere. The latest review is loaded; review it before retrying.';
  }
  return error instanceof Error ? error.message : 'the change could not be saved';
}

// --- load + live freshness --------------------------------------------------

let refreshEpoch = 0;
let refreshTimer: ReturnType<typeof setTimeout> | null = null;
const REFRESH_DEBOUNCE_MS = 250;

/** A burst of events coalesces into one refresh (§10). */
function scheduleRefresh() {
  if (refreshTimer != null) return;
  refreshTimer = setTimeout(() => {
    refreshTimer = null;
    void loadReviews();
  }, REFRESH_DEBOUNCE_MS);
}

async function loadReviews() {
  const epoch = ++refreshEpoch;
  try {
    const loaded = await listArtifactReviews(props.id, props.artifactName);
    if (epoch !== refreshEpoch) return; // a newer snapshot superseded this one
    reviewError.value = '';
    // A re-snapshot that changes nothing must be invisible (§10): no
    // re-render, no scroll reset, no disruption of open editors.
    if (JSON.stringify(loaded) !== JSON.stringify(reviews.value)) reviews.value = loaded;
    const liveIds = new Set(allEntries.value.map((entry) => entry.thread.id));
    if (activeId.value != null && !liveIds.has(activeId.value)) activeId.value = null;
    if (reanchorCommentId.value != null && !liveIds.has(reanchorCommentId.value)) {
      reanchorCommentId.value = null;
    }
  } catch (e) {
    reviewError.value = (e as Error).message;
  }
  await nextTick();
  locateCycle();
}

const REVIEW_EVENT_KINDS = [
  'review_submitted',
  'review_delivery',
  'review_reply',
  'review_resolved',
];

function onReviewEvent(event: unknown): void {
  const data = (
    event as {
      data?: {
        session_id?: string;
        subject_kind?: string;
        subject_key?: string;
        subject?: { kind?: string; key?: string };
      };
    } | null
  )?.data;
  if (data?.session_id && data.session_id !== props.id) return;
  // `review_submitted` nests the subject; `review_delivery`, `review_reply`,
  // and `review_resolved` carry it flat — read both spellings so an
  // unrelated artifact's traffic never costs this surface a refresh.
  const kind = data?.subject?.kind ?? data?.subject_kind;
  const key = data?.subject?.key ?? data?.subject_key;
  if (kind && kind !== 'artifact') return;
  if (key && key !== props.artifactName) return;
  scheduleRefresh();
}

function onArtifactWritten(event: unknown): void {
  const name = (event as { data?: { name?: string } } | null)?.data?.name;
  if (name && name !== props.artifactName) return;
  scheduleRefresh();
}

/** Still called by ArtifactsPanel, which forwards its own topic handle's
 *  frames here; the panel's subscription and ours coalesce into one refresh. */
async function onCommentEvent(
  kind: string,
  data: { artifact?: string; subject_key?: string; session_id?: string },
): Promise<void> {
  if (data.session_id && data.session_id !== props.id) return;
  if (data.artifact && data.artifact !== props.artifactName) return;
  if (kind === 'artifact_written' || REVIEW_EVENT_KINDS.includes(kind)) scheduleRefresh();
}

// --- open/fold lifecycle ----------------------------------------------------

// Pending and unresolved threads start open; resolved threads start folded.
// Only newly seen (or reopened) threads are seeded — a re-snapshot or refresh
// never resets the threads the person already toggled by hand.
const openThreadIds = ref(new Set<number>());
const seenResolved = new Map<number, boolean>();
watch(
  allEntries,
  (entries) => {
    const next = new Set<number>();
    for (const { thread } of entries) {
      const was = seenResolved.get(thread.id);
      seenResolved.set(thread.id, thread.resolved);
      if (was === undefined) {
        if (thread.round_id === null || !thread.resolved) next.add(thread.id);
      } else {
        // A reply on a resolved thread reopens it — never leave a fresh
        // answer hidden inside a folded card.
        if ((was && !thread.resolved) || openThreadIds.value.has(thread.id)) {
          next.add(thread.id);
        }
      }
    }
    openThreadIds.value = next;
  },
  { immediate: true },
);

function openThread(threadId: number) {
  if (openThreadIds.value.has(threadId)) return;
  const next = new Set(openThreadIds.value);
  next.add(threadId);
  openThreadIds.value = next;
}

function markerKeyFor(threadId: number): string {
  for (const [block, entries] of cardsByBlock.value) {
    if (entries.some((entry) => entry.thread.id === threadId)) return `block-${block}`;
  }
  return 'stale';
}

async function closeThread(threadId: number) {
  if (activeId.value === threadId) activeId.value = null;
  const next = new Set(openThreadIds.value);
  next.delete(threadId);
  openThreadIds.value = next;
  const markerKey = markerKeyFor(threadId);
  await nextTick();
  scrollerEl.value?.querySelector<HTMLElement>(`[data-folded-key="${markerKey}"]`)?.focus();
}

// --- locate + paint + group -------------------------------------------------

const cardsByBlock = ref<Map<number, ThreadEntry[]>>(new Map());
const locatedEntries = ref<{ entry: ThreadEntry; range: Range }[]>([]);
const orphaned = ref<ThreadEntry[]>([]);

const pending = ref<{
  anchor: TextAnchor & { block_index?: number | null };
  subjectVersion: string;
} | null>(null);
let pendingRange: Range | null = null;
const pendingBlock = ref(-1);
const pendingDraft = ref('');
const savingComment = ref(false);

function locateCycle() {
  const root = body.value;
  if (!root) {
    cardsByBlock.value = new Map();
    locatedEntries.value = [];
    orphaned.value = allEntries.value;
    clearHighlights();
    return;
  }
  const located: { entry: ThreadEntry; range: Range; block: number }[] = [];
  const unlocated: ThreadEntry[] = [];
  for (const entry of allEntries.value) {
    const anchor = entry.thread.anchor;
    if (!anchor || !('quote' in anchor)) {
      unlocated.push(entry);
      continue;
    }
    // The generated DTO marks the disambiguation context optional; `locate`
    // wants it spelled out, so default the fields exactly as the server's
    // serde defaults read them.
    const range = locate(root, {
      quote: anchor.quote,
      prefix: anchor.prefix ?? '',
      suffix: anchor.suffix ?? '',
    });
    if (!range) {
      unlocated.push(entry);
      continue;
    }
    const element =
      blockContaining(root, range.endContainer) ?? blockContaining(root, range.startContainer);
    const attr = element?.getAttribute('data-block');
    const block = attr != null ? Number(attr) : -1;
    located.push({ entry, range, block });
  }
  locatedEntries.value = located.map(({ entry, range }) => ({ entry, range }));

  const paintable = located.filter(({ entry }) => !entry.thread.resolved);
  const activeRange =
    paintable.find(({ entry }) => entry.thread.id === activeId.value)?.range ?? null;
  paintHighlights(
    paintable.map(({ range }) => range),
    activeRange,
  );

  located.sort((a, b) => a.range.compareBoundaryPoints(Range.START_TO_START, b.range));
  const byBlock = new Map<number, ThreadEntry[]>();
  for (const { entry, block } of located) {
    const entries = byBlock.get(block);
    if (entries) entries.push(entry);
    else byBlock.set(block, [entry]);
  }
  cardsByBlock.value = byBlock;
  orphaned.value = unlocated;

  if (pending.value && pendingRange && root.contains(pendingRange.endContainer)) {
    const element = blockContaining(root, pendingRange.endContainer);
    const attr = element?.getAttribute('data-block');
    pendingBlock.value = attr != null ? Number(attr) : -1;
    pending.value.anchor.block_index = pendingBlock.value;
  } else if (!pending.value) {
    pendingBlock.value = -1;
  }
}

watch(activeId, locateCycle);
watch(allEntries, () => nextTick(locateCycle));

// --- keyboard/mouse selection affordance -----------------------------------

const selectionButton = ref<{
  anchor: TextAnchor & { block_index?: number | null };
  subjectVersion: string;
  top: number;
  left: number;
} | null>(null);
const buttonEl = ref<HTMLElement | null>(null);
const noteHistoryRef = ref<InstanceType<typeof ReviewNoteHistory> | null>(null);

function updateSelectionButton() {
  const root = body.value;
  const selection = window.getSelection();
  if (!root || !selection || selection.rangeCount === 0 || selection.isCollapsed) {
    selectionButton.value = null;
    return;
  }
  const range = selection.getRangeAt(0);
  if (!root.contains(range.startContainer) || !root.contains(range.endContainer)) {
    selectionButton.value = null;
    return;
  }
  const start = range.startContainer;
  if ((start instanceof Element ? start : start.parentElement)?.closest(`[${COMMENT_UI_ATTR}]`)) {
    selectionButton.value = null;
    return;
  }
  const anchor = captureAnchor(root, range) as
    (TextAnchor & { block_index?: number | null }) | null;
  if (!anchor) {
    selectionButton.value = null;
    return;
  }
  const element =
    blockContaining(root, range.endContainer) ?? blockContaining(root, range.startContainer);
  const attr = element?.getAttribute('data-block');
  anchor.block_index = attr != null ? Number(attr) : null;
  const container = containerEl.value;
  if (!container) return;
  const containerRect = container.getBoundingClientRect();
  const rect = range.getBoundingClientRect();
  selectionButton.value = {
    anchor,
    subjectVersion: String(props.rev),
    top: rect.bottom - containerRect.top + 4,
    left: Math.max(0, rect.right - containerRect.left - 150),
  };
}

function onMouseUp() {
  updateSelectionButton();
}

function onSelectionChange() {
  updateSelectionButton();
}

function firstDocumentText(root: HTMLElement): Text | null {
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
    acceptNode(node) {
      if (!(node as Text).data.length) return NodeFilter.FILTER_REJECT;
      return node.parentElement?.closest(`[${COMMENT_UI_ATTR}]`)
        ? NodeFilter.FILTER_REJECT
        : NodeFilter.FILTER_ACCEPT;
    },
  });
  return walker.nextNode() as Text | null;
}

function onArticleKeydown(event: KeyboardEvent) {
  const root = body.value;
  if (!root) return;
  if (event.key === 'Escape') {
    if (reanchorCommentId.value != null) cancelReanchor();
    window.getSelection()?.removeAllRanges();
    selectionButton.value = null;
    return;
  }
  if (!event.shiftKey || !['ArrowLeft', 'ArrowRight'].includes(event.key)) return;

  const selection = window.getSelection();
  if (!selection) return;
  const current = selection.rangeCount ? selection.getRangeAt(0) : null;
  if (
    !current ||
    !root.contains(current.startContainer) ||
    (current.collapsed && current.startContainer.nodeType !== Node.TEXT_NODE)
  ) {
    const text = firstDocumentText(root);
    if (!text) return;
    const range = document.createRange();
    const offset = event.key === 'ArrowLeft' ? text.data.length : 0;
    range.setStart(text, offset);
    range.collapse(true);
    selection.removeAllRanges();
    selection.addRange(range);
  }
  const directional = selection as Selection & {
    modify?: (alter: string, direction: string, granularity: string) => void;
  };
  if (!directional.modify) return;
  event.preventDefault();
  directional.modify('extend', event.key === 'ArrowLeft' ? 'backward' : 'forward', 'character');
  updateSelectionButton();
}

function onDocMouseDown(event: MouseEvent) {
  const target = event.target as Node;
  if (buttonEl.value?.contains(target)) return;
  selectionButton.value = null;
}

function focusComposer() {
  containerEl.value
    ?.querySelector<HTMLTextAreaElement>('[data-testid="review-comment-composer"] textarea')
    ?.focus();
}

async function useSelection() {
  const button = selectionButton.value;
  if (!button) return;
  const selection = window.getSelection();
  const range = selection?.rangeCount ? selection.getRangeAt(0).cloneRange() : null;
  const anchor = button.anchor;
  const subjectVersion = button.subjectVersion;

  // One selection composer at a time; typed words are never silently lost.
  if (reanchorCommentId.value == null && pending.value && pendingDraft.value.trim() !== '') {
    composerError.value = 'Add or cancel the open comment before starting another.';
    await nextTick();
    focusComposer();
    return;
  }
  selectionButton.value = null;

  const reanchorId = reanchorCommentId.value;
  if (reanchorId != null) {
    const entry = allEntries.value.find((candidate) => candidate.thread.id === reanchorId);
    if (!entry) {
      reanchorCommentId.value = null;
      return;
    }
    commentErrors.value[reanchorId] = '';
    savingComment.value = true;
    try {
      const updated = await tracked(() =>
        updateReviewComment(entry.review.id, reanchorId, {
          expected_revision: entry.review.revision,
          anchor: { kind: 'document', ...anchor },
          subject_version: subjectVersion,
        }),
      );
      replaceReview(updated);
      activeId.value = reanchorId;
      reanchorCommentId.value = null;
      reviewNotice.value = `Comment re-anchored to revision ${subjectVersion}.`;
      selection?.removeAllRanges();
      await nextTick();
      locateCycle();
    } catch (e) {
      commentErrors.value[reanchorId] = mutationMessage(e);
    } finally {
      savingComment.value = false;
    }
    return;
  }

  pendingRange = range;
  pending.value = { anchor, subjectVersion };
  pendingDraft.value = '';
  composerError.value = '';
  selection?.removeAllRanges();
  locateCycle();
  await nextTick();
  focusComposer();
}

// --- links + click-to-focus -------------------------------------------------

function onArticleClick(event: MouseEvent) {
  if (routeDocLink(event, router, body.value)) return;
  const selection = window.getSelection();
  if (selection && !selection.isCollapsed) return;
  const doc = document as Document & {
    caretRangeFromPoint?: (x: number, y: number) => Range | null;
    caretPositionFromPoint?: (x: number, y: number) => { offsetNode: Node; offset: number } | null;
  };
  let node: Node | null = null;
  let offset = 0;
  if (doc.caretRangeFromPoint) {
    const range = doc.caretRangeFromPoint(event.clientX, event.clientY);
    if (range) {
      node = range.startContainer;
      offset = range.startOffset;
    }
  } else if (doc.caretPositionFromPoint) {
    const position = doc.caretPositionFromPoint(event.clientX, event.clientY);
    if (position) {
      node = position.offsetNode;
      offset = position.offset;
    }
  }
  if (!node) return;
  const hit = locatedEntries.value.find(({ range }) => {
    try {
      return range.isPointInRange(node as Node, offset);
    } catch {
      return false;
    }
  });
  if (hit) void focusComment(hit.entry.thread.id);
}

async function focusComment(threadId: number) {
  activeId.value = threadId;
  openThread(threadId);
  // A wayfinding jump must open even a note the person folded by hand.
  noteHistoryRef.value?.openNote(threadId);
  await nextTick();
  const scroller = scrollerEl.value;
  if (!scroller) return;
  const located = locatedEntries.value.find((entry) => entry.entry.thread.id === threadId);
  if (located) {
    const scrollerRect = scroller.getBoundingClientRect();
    const rect = located.range.getBoundingClientRect();
    if (rect.top < scrollerRect.top || rect.bottom > scrollerRect.bottom) {
      const element =
        located.range.startContainer.nodeType === Node.TEXT_NODE
          ? located.range.startContainer.parentElement
          : (located.range.startContainer as Element);
      element?.scrollIntoView({ block: 'center' });
    }
  } else {
    scroller
      .querySelector<HTMLElement>(
        `[data-review-card="${threadId}"], [data-testid="review-thread-${threadId}"]`,
      )
      ?.scrollIntoView({ block: 'center' });
  }
  await nextTick();
  scroller.querySelector<HTMLElement>(`[data-review-card="${threadId}"]`)?.focus();
}

// --- wayfinding -------------------------------------------------------------

/** Every unresolved thread on the document — pending comments, delivered
 *  comments, and delivered overall notes — in reading order: notes first,
 *  then threads at their anchored blocks, then the unplaceable ones. */
const wayfindingThreads = computed(() => {
  const placements = new Map<number, WaypointPlacement>();
  for (const [block, entries] of cardsByBlock.value) {
    if (block < 0) continue;
    for (const { thread } of entries) {
      placements.set(thread.id, { pathBytes: props.artifactName, line: block });
    }
  }
  return wayfindingOrder(reviews.value, [], placements);
});

const waypointIndex = ref(0);
watch(
  () => wayfindingThreads.value.length,
  (count) => {
    if (waypointIndex.value >= count) waypointIndex.value = Math.max(0, count - 1);
  },
);

function onWayfindingMove(thread: ReviewThread, index: number) {
  waypointIndex.value = index;
  void focusComment(thread.id);
}

// --- composer: quick-send vs open review ------------------------------------

// With no review in progress, a comment can go to the agent at once, as a
// review of its own (`reviews.send` creates, fills, and submits in one
// transaction). Once the caller has pending words on the document, new words
// join that review and go with Submit review.
function closeComposer() {
  pending.value = null;
  pendingRange = null;
  pendingDraft.value = '';
  composerError.value = '';
}

function cancelComposer() {
  closeComposer();
  locateCycle();
}

async function savePendingComment() {
  const text = pendingDraft.value.trim();
  if (!pending.value || !text || savingComment.value) return;
  const selection = pending.value;
  savingComment.value = true;
  composerError.value = '';
  try {
    await tracked(async () => {
      let review = ownReview.value;
      if (!review) {
        review = await createReview(props.id, {
          subject_kind: 'artifact',
          subject_key: props.artifactName,
        });
        replaceReview(review);
      }
      const updated = await createReviewComment(review.id, {
        expected_revision: review.revision,
        subject_version: selection.subjectVersion,
        anchor: { kind: 'document', ...selection.anchor },
        body: text,
      });
      replaceReview(updated);
      activeId.value = updated.threads.at(-1)?.id ?? null;
    });
    closeComposer();
    reviewNotice.value = 'Pending comment saved. Submit the review when your feedback is complete.';
    await nextTick();
    locateCycle();
  } catch (e) {
    composerError.value = mutationMessage(e);
  } finally {
    savingComment.value = false;
  }
}

async function sendPendingComment() {
  const text = pendingDraft.value.trim();
  if (!pending.value || !text || savingComment.value) return;
  if (reviewInProgress.value) {
    composerError.value = 'A review is already in progress — add this comment to it.';
    return;
  }
  const selection = pending.value;
  savingComment.value = true;
  composerError.value = '';
  try {
    const submitted = await tracked(() =>
      sendArtifactComment(props.id, {
        subject_key: props.artifactName,
        subject_version: selection.subjectVersion,
        anchor: selection.anchor,
        body: text,
      }),
    );
    replaceReview(submitted);
    activeId.value = submitted.threads.at(-1)?.id ?? null;
    closeComposer();
    reviewNotice.value =
      submitted.rounds.at(-1)?.delivery_state === 'delivered'
        ? 'Comment sent to the conversation.'
        : 'Comment sent and queued for the conversation.';
    await nextTick();
    locateCycle();
  } catch (e) {
    if (e instanceof ApiError && e.status === 409) {
      // A review opened between the selection and the send (this tab's
      // autosaved note, or another tab's words): join it instead.
      composerError.value = 'A review is in progress — add this comment to it instead.';
      await loadReviews();
    } else {
      composerError.value = mutationMessage(e);
    }
  } finally {
    savingComment.value = false;
  }
}

// --- re-anchor --------------------------------------------------------------

function toggleReanchor(threadId: number) {
  if (reanchorCommentId.value === threadId) {
    cancelReanchor();
    return;
  }
  reanchorCommentId.value = threadId;
  activeId.value = threadId;
  openThread(threadId);
  commentErrors.value[threadId] = '';
  reviewNotice.value = 'Select replacement text in the document, then choose Re-anchor selection.';
}

function cancelReanchor() {
  reanchorCommentId.value = null;
  selectionButton.value = null;
  reviewNotice.value = 'Re-anchor cancelled.';
}

// --- tray events ------------------------------------------------------------

function onTraySubmitted(review: Review) {
  reviewNotice.value =
    review.rounds.at(-1)?.delivery_state === 'delivered'
      ? 'Review submitted to the conversation.'
      : 'Review submitted and queued for the conversation.';
}

function onTrayDiscarded() {
  reviewNotice.value = 'Pending words discarded.';
  void loadReviews();
}

// --- layout swap barrier ----------------------------------------------------

// One parent-owned mutation in flight at a time (comment save, quick send,
// re-anchor); a layout swap waits for it so the swap never orphans a request
// whose result this surface still wants to install.
let inFlight: Promise<unknown> | null = null;
function tracked<T>(fn: () => Promise<T>): Promise<T> {
  const run: Promise<T> = fn().finally(() => {
    if (inFlight === run) inFlight = null;
  });
  // The caller awaits `run` inside its own try/catch; this branch only
  // absorbs the rejection if a future caller forgets, so an in-flight
  // mutation can never surface as an unhandled rejection.
  run.catch(() => {});
  inFlight = run;
  return run;
}

async function prepareLayoutSwap(): Promise<boolean> {
  layoutDepth += 1;
  if (layoutDepth > 1) return true; // nested under a swap already in charge
  // An empty selection composer is safe to drop; typed words never are.
  if (pending.value && pendingDraft.value.trim() === '') closeComposer();
  if (pending.value) {
    composerError.value = 'Add or cancel this pending comment before changing the layout.';
    await nextTick();
    focusComposer();
    layoutDepth -= 1;
    return false;
  }
  const active = document.activeElement;
  layoutReturnFocus =
    active instanceof HTMLElement && containerEl.value?.contains(active) ? active : null;
  // Blur synchronously so any blur-owned save (the tray's note composer) is
  // issued before the surface turns inert; the request outlives the swap.
  layoutReturnFocus?.blur();
  layoutBusy.value = true;
  try {
    if (inFlight) await inFlight;
  } catch {
    // A parent-owned mutation failed; its own flow already surfaced the
    // error. Release the freeze and refuse the swap — never wedge the
    // host's layout guard.
    layoutBusy.value = false;
    layoutDepth -= 1;
    const restore = layoutReturnFocus;
    layoutReturnFocus = null;
    await nextTick();
    if (restore?.isConnected) restore.focus();
    return false;
  }
  persistScroll();
  return true;
}

function finishLayoutSwap() {
  if (layoutDepth === 0) return;
  layoutDepth -= 1;
  if (layoutDepth > 0) return; // an outer swap still owns the freeze
  layoutBusy.value = false;
  layoutReturnFocus = null;
}

defineExpose({ onCommentEvent, prepareLayoutSwap, finishLayoutSwap });

// --- lifecycle --------------------------------------------------------------

function refreshPrivateDraft() {
  if (document.visibilityState === 'visible') scheduleRefresh();
}

let eventsHandle: SessionEventsHandle | null = null;

function openEvents() {
  const handle = openSessionEvents(props.id);
  for (const kind of REVIEW_EVENT_KINDS) handle.on(kind, onReviewEvent);
  handle.on('artifact_written', onArtifactWritten);
  handle.onOpen(() => scheduleRefresh());
  return handle;
}

onMounted(() => {
  activeScrollKey = scrollKey();
  void restoreScroll(activeScrollKey);
  document.addEventListener('selectionchange', onSelectionChange);
  document.addEventListener('mousedown', onDocMouseDown, true);
  document.addEventListener('visibilitychange', refreshPrivateDraft);
  window.addEventListener('focus', refreshPrivateDraft);
  // Live freshness over the multiplexed per-session stream (§10): review
  // activity from anywhere re-snapshots this surface, and every (re)connect
  // re-snapshots too because the stream is live-only.
  eventsHandle = openEvents();
  void loadReviews();
});

// A kept-alive tab swap hides this surface without unmounting it: drop the
// subscription while away (no hidden-surface refresh churn) and re-open
// with a fresh snapshot on return — the stream is live-only, so anything
// missed while deactivated arrives with the re-snapshot.
onDeactivated(() => {
  eventsHandle?.close();
  eventsHandle = null;
});

onActivated(() => {
  if (!eventsHandle) eventsHandle = openEvents();
  scheduleRefresh();
});

onBeforeUnmount(() => {
  persistScroll();
  if (refreshTimer) {
    clearTimeout(refreshTimer);
    refreshTimer = null;
  }
  document.removeEventListener('selectionchange', onSelectionChange);
  document.removeEventListener('mousedown', onDocMouseDown, true);
  document.removeEventListener('visibilitychange', refreshPrivateDraft);
  window.removeEventListener('focus', refreshPrivateDraft);
  eventsHandle?.close();
  eventsHandle = null;
  clearHighlights();
});

// --- interleaved render -----------------------------------------------------

function stop<T extends Event>(fn: () => void) {
  return (event: T) => {
    event.stopPropagation();
    fn();
  };
}

function renderCard(entry: ThreadEntry, unplaced = false): VNode {
  const thread = entry.thread;
  const children: VNode[] = [
    h(ReviewThreadCard, {
      review: entry.review,
      thread,
      operator: operator.value,
      reanchoring: reanchorCommentId.value === thread.id,
      error: commentErrors.value[thread.id] ?? '',
      onUpdated: replaceReview,
      onClose: (threadId: number) => void closeThread(threadId),
      onReanchor: toggleReanchor,
    }),
  ];
  // A quote that vanished from the rendered revision without the server
  // flagging it stale (an older revision is on screen) still needs the
  // re-anchor remedy; the card offers it only for server-stale threads.
  if (
    unplaced &&
    thread.round_id === null &&
    !thread.is_stale &&
    entry.review.created_by === operator.value
  ) {
    children.push(
      h(
        'button',
        {
          type: 'button',
          class: 'btn-secondary mt-1 px-2 py-1 text-2xs',
          'data-testid': `review-thread-${thread.id}-reanchor`,
          onClick: (event: Event) => {
            event.stopPropagation();
            toggleReanchor(thread.id);
          },
        },
        'Re-anchor by selection',
      ),
    );
  }
  return h(
    'div',
    {
      [COMMENT_UI_ATTR]: '',
      key: `review-${entry.review.id}-${thread.id}`,
      'data-review-card': String(thread.id),
      tabindex: '-1',
      class: 'rounded focus:outline-none focus-visible:ring-1 focus-visible:ring-accent',
    },
    children,
  );
}

/** One count marker per anchored spot (§7): the folded threads and their
 *  loudest state; one click unfolds them all. */
function renderFoldedMarker(markerKey: string, folded: ThreadEntry[]): VNode {
  const state = loudestMarkerState(folded.map((entry) => entry.thread));
  const label = `${folded.length} folded thread${folded.length > 1 ? 's' : ''} · ${state}`;
  return h(
    'button',
    {
      type: 'button',
      key: `folded-${markerKey}`,
      [COMMENT_UI_ATTR]: '',
      class:
        'my-1 flex w-full items-center gap-2 rounded border border-line bg-surface px-2 py-1 text-left text-2xs text-muted hover:border-accent',
      'data-testid': 'review-folded-threads',
      'data-folded-key': markerKey,
      'data-review-collapsed': String(folded[0]?.thread.id ?? ''),
      onClick: (event: Event) => {
        event.stopPropagation();
        const next = new Set(openThreadIds.value);
        for (const entry of folded) next.add(entry.thread.id);
        openThreadIds.value = next;
      },
    },
    label,
  );
}

function renderComposer(): VNode {
  const reviewing = reviewInProgress.value;
  const actions = reviewing
    ? [
        h(
          'button',
          {
            type: 'button',
            class: 'btn-primary px-2 py-1 text-2xs',
            disabled: savingComment.value,
            onClick: stop(() => void savePendingComment()),
          },
          savingComment.value ? 'Saving…' : 'Add to review',
        ),
      ]
    : [
        h(
          'button',
          {
            type: 'button',
            class: 'btn-primary px-2 py-1 text-2xs',
            title: 'Send this comment to the agent now',
            disabled: savingComment.value,
            onClick: stop(() => void sendPendingComment()),
          },
          savingComment.value ? 'Sending…' : 'Comment',
        ),
        h(
          'button',
          {
            type: 'button',
            class: 'btn-secondary px-2 py-1 text-2xs',
            title: 'Keep this comment pending, and send it with the review',
            disabled: savingComment.value,
            onClick: stop(() => void savePendingComment()),
          },
          'Start a review',
        ),
      ];
  const cancel =
    pendingDraft.value.trim() === ''
      ? h(
          'button',
          {
            type: 'button',
            class: 'btn-secondary px-2 py-1 text-2xs',
            disabled: savingComment.value,
            onClick: stop(cancelComposer),
          },
          'Cancel',
        )
      : h(InlineConfirm, {
          label: 'Cancel',
          message: 'Discard the unsaved comment text?',
          confirmLabel: 'Discard',
          danger: true,
          onConfirm: cancelComposer,
        });
  return h(
    'div',
    {
      key: 'pending-review-comment',
      [COMMENT_UI_ATTR]: '',
      class: 'my-2 rounded border border-accent bg-subtle/50 p-2 text-xs ring-1 ring-accent/40',
      'data-testid': 'review-comment-composer',
      onClick: (event: Event) => event.stopPropagation(),
    },
    [
      h(
        'div',
        { class: 'mb-1 text-2xs font-semibold uppercase tracking-wide text-accent' },
        reviewing ? 'Pending review comment' : 'Comment',
      ),
      h('textarea', {
        value: pendingDraft.value,
        rows: 3,
        placeholder: 'Leave feedback for this selection…',
        class:
          'w-full resize-y rounded border border-line bg-input p-1.5 text-xs text-fg outline-none focus:border-accent',
        'data-testid': 'review-composer-textarea',
        onInput: (event: Event) => {
          pendingDraft.value = (event.target as HTMLTextAreaElement).value;
        },
        onKeydown: (event: KeyboardEvent) => {
          if (event.key === 'Escape') {
            event.preventDefault();
            if (pendingDraft.value.trim() === '') cancelComposer();
          }
          if ((event.ctrlKey || event.metaKey) && event.key === 'Enter') {
            event.preventDefault();
            void (reviewing ? savePendingComment() : sendPendingComment());
          }
        },
        onClick: (event: Event) => event.stopPropagation(),
        onMousedown: (event: Event) => event.stopPropagation(),
      }),
      h('div', { class: 'mt-1.5 flex flex-wrap items-center gap-1.5' }, [...actions, cancel]),
      composerError.value
        ? h(
            'p',
            {
              class: 'mt-1.5 rounded bg-block-soft px-2 py-1 text-2xs text-block',
              role: 'alert',
            },
            composerError.value,
          )
        : null,
    ],
  );
}

/** Unplaceable anchors persist here (§4.2): never deleted, never hidden. */
function renderStaleSection(): VNode {
  const open: ThreadEntry[] = [];
  const folded: ThreadEntry[] = [];
  for (const entry of orphaned.value) {
    (openThreadIds.value.has(entry.thread.id) ? open : folded).push(entry);
  }
  return h(
    'section',
    {
      key: 'stale-review-anchors',
      [COMMENT_UI_ATTR]: '',
      class: 'my-4 border-t border-line pt-3',
      'data-testid': 'review-stale-anchors',
    },
    [
      h('h3', { class: 'mb-1 text-xs font-semibold text-block' }, [
        `Stale anchors (${orphaned.value.length})`,
      ]),
      h(
        'p',
        { class: 'mb-2 text-2xs text-muted' },
        'The quoted text is no longer in this revision. Re-anchor a comment by selecting replacement text in the document.',
      ),
      ...open.map((entry) => renderCard(entry, true)),
      folded.length ? renderFoldedMarker('stale', folded) : null,
    ],
  );
}

const DocBody = () => {
  const renderContext = ctx.value;
  if (!renderContext) return null;
  const blocks = renderTokens(tokens.value, renderContext);
  const output: (VNode | string)[] = [];
  const placed = new Set<number>();
  const renderBlockThreads = (entries: ThreadEntry[], markerKey: string) => {
    const open: ThreadEntry[] = [];
    const folded: ThreadEntry[] = [];
    for (const entry of entries) {
      (openThreadIds.value.has(entry.thread.id) ? open : folded).push(entry);
    }
    for (const entry of open) output.push(renderCard(entry));
    if (folded.length) output.push(renderFoldedMarker(markerKey, folded));
  };
  blocks.forEach((block, index) => {
    output.push(isVNode(block) ? block : String(block));
    renderBlockThreads(cardsByBlock.value.get(index) ?? [], `block-${index}`);
    if (pending.value && pendingBlock.value === index) output.push(renderComposer());
    placed.add(index);
  });
  for (const [block, entries] of cardsByBlock.value) {
    if (!placed.has(block)) renderBlockThreads(entries, `block-${block}`);
  }
  if (pending.value && !placed.has(pendingBlock.value)) output.push(renderComposer());
  if (orphaned.value.length) output.push(renderStaleSection());
  return output;
};
</script>

<template>
  <div
    ref="containerEl"
    class="relative h-full min-h-0 w-full overflow-hidden"
    data-testid="review-surface"
    :inert="layoutBusy"
    :aria-busy="layoutBusy"
  >
    <div
      v-if="layoutBusy"
      class="absolute inset-0 z-50 cursor-wait"
      aria-label="Saving review before changing layout"
      data-testid="review-layout-barrier"
    ></div>
    <div
      ref="scrollerEl"
      class="h-full min-h-0 w-full overflow-auto bg-surface"
      data-testid="artifact-scroll"
      @scroll.passive="cacheScroll()"
    >
      <p
        v-if="error"
        class="m-4 rounded border border-block-line bg-block-soft p-3 text-sm text-block"
      >
        {{ error }}
      </p>
      <p
        v-if="reviewError"
        class="mx-auto mt-3 max-w-3xl rounded border border-block-line bg-block-soft px-3 py-2 text-xs text-block"
        data-testid="review-error"
        role="alert"
      >
        {{ reviewError }}
      </p>

      <!-- The review surface's top: delivered overall notes in delivery
           order, then the scope-agnostic submission tray with the single
           overall-note composer. -->
      <div class="mx-auto max-w-3xl px-6 pt-4">
        <ReviewNoteHistory
          ref="noteHistoryRef"
          :reviews="reviews"
          :operator="operator"
          @updated="replaceReview"
        />
        <ReviewSubmissionTray
          class="mb-2 mt-2"
          :review="ownReview"
          :session-id="id"
          :subject="reviewSubject"
          :unsaved-composer-count="pending && pendingDraft.trim() !== '' ? 1 : 0"
          @updated="replaceReview"
          @note-dirty-change="trayNoteDirty = $event"
          @discarded="onTrayDiscarded"
          @submitted="onTraySubmitted"
          @focus-comment="(thread: ReviewThread) => void focusComment(thread.id)"
        />
      </div>

      <article
        ref="body"
        class="markdown-body mx-auto max-w-3xl px-6 pb-32 pt-5"
        tabindex="0"
        @click="onArticleClick"
        @keydown="onArticleKeydown"
        @mouseup="onMouseUp"
      >
        <DocBody />
      </article>
    </div>

    <button
      v-if="selectionButton"
      ref="buttonEl"
      type="button"
      class="btn-primary absolute z-30 gap-1 px-2 py-1 text-xs shadow-sm"
      data-testid="review-selection-button"
      :aria-label="
        reanchorCommentId == null
          ? 'Add pending review comment to selection'
          : 'Re-anchor pending comment to selection'
      "
      :style="{ top: selectionButton.top + 'px', left: selectionButton.left + 'px' }"
      @mousedown.prevent
      @click="useSelection"
      @keydown.esc.stop.prevent="cancelReanchor"
    >
      {{ reanchorCommentId == null ? '＋ Add comment' : '↪ Re-anchor selection' }}
    </button>

    <ReviewWayfindingPill
      :threads="wayfindingThreads"
      :index="waypointIndex"
      @move="onWayfindingMove"
    />

    <div
      v-if="reviewNotice"
      class="pointer-events-none absolute bottom-1 left-1/2 z-40 -translate-x-1/2 rounded bg-fg px-2 py-1 text-2xs text-surface opacity-90"
      aria-live="polite"
    >
      {{ reviewNotice }}
    </div>
  </div>
</template>
