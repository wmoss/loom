<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import {
  ApiError,
  deleteReviewComment,
  deleteReviewReply,
  resolveReviewThread,
  replyReviewThread,
  updateReviewComment,
  updateReviewReply,
} from '../../api';
import { conflictReviewFrom, threadAnchorLabel, threadSnapshotLabel } from '../../lib/reviewState';
import { timeAgo } from '../../lib/time';
import type { Review, ReviewReply, ReviewThread } from '../../types';
import InlineConfirm from '../InlineConfirm.vue';

// The unified thread card — one shape for change comments, document comments,
// and delivered overall notes (feature spec §7 "Thread controls"). It owns
// its own mutations through the typed api helpers and hands every resulting
// fresh envelope back to the parent via `updated`, so any surface that hosts
// it (diff canvas, note history, file strips, bottom outdated, document
// review) stays in sync. Resolve/reopen is any signed-in human's right; edit,
// delete, reply, and re-anchor belong to the envelope's creator alone.

const props = withDefaults(
  defineProps<{
    review: Review;
    thread: ReviewThread;
    /** The signed-in operator; `created_by === operator` owns the pending words. */
    operator: string;
    /** The parent is collecting a replacement anchor for this thread. */
    reanchoring?: boolean;
    /** A parent-injected error (e.g. a failed re-anchor round trip). */
    error?: string;
  }>(),
  { reanchoring: false, error: '' },
);

const emit = defineEmits<{
  /** Every successful (or conflicted-but-resolved) mutation's fresh review. */
  updated: [review: Review];
  close: [threadId: number];
  /** Begin the re-anchor flow: the parent runs the range/text selection. */
  reanchor: [threadId: number];
}>();

const localError = ref('');
const actionError = computed(() => localError.value || props.error);

const pending = computed(() => props.thread.round_id === null);
const delivered = computed(() => !pending.value);
const isCreator = computed(() => props.review.created_by === props.operator);
const canResolve = computed(() => props.operator !== '' && delivered.value);
const author = computed(() => props.review.created_by);
const anchorLabel = computed(() => threadAnchorLabel(props.thread));
const snapshot = computed(() => threadSnapshotLabel(props.thread));
const showReanchor = computed(
  () =>
    isCreator.value && pending.value && props.thread.is_stale && props.thread.kind !== 'overall',
);

// Replies in order: the reviewer's pending drafts are part of the thread's
// conversation, so they render in sequence with everything delivered.
const orderedReplies = computed(() => [...props.thread.replies]);

const busy = ref(false);
const body = ref(props.thread.body);
const editing = ref(false);
const textareaEl = ref<HTMLTextAreaElement | null>(null);
const replyEditEl = ref<HTMLTextAreaElement | null>(null);

watch(
  () => props.thread.body,
  (next) => {
    // A fresh envelope (refresh, 409 conflict, delivery) never wipes an
    // in-progress edit — the typed draft keeps its place until saved or
    // cancelled by the person who typed it.
    if (!editing.value) body.value = next;
  },
  { immediate: true },
);

/** Run one mutation: hand the fresh envelope to the parent on success,
 *  surface the error (and any conflict state) locally otherwise. Returns
 *  whether the mutation landed, so callers keep local drafts on failure. */
async function run(action: () => Promise<Review>): Promise<boolean> {
  busy.value = true;
  localError.value = '';
  try {
    emit('updated', await action());
    return true;
  } catch (cause) {
    const fresh = conflictReviewFrom(cause);
    if (fresh) {
      // A peer or another tab got there first: install the latest state and
      // keep every local draft (body edit, reply text) where it is.
      emit('updated', fresh);
      localError.value =
        'Someone else changed this review first — the latest state is loaded; check your words and retry.';
    } else {
      localError.value =
        cause instanceof ApiError ? cause.message : 'the change could not be saved';
    }
    return false;
  } finally {
    busy.value = false;
  }
}

/** Run a destructive mutation on behalf of an InlineConfirm action: the
 *  fresh envelope still reaches the parent (on success and on conflict),
 *  but failures rethrow so the confirm stays open and shows the real
 *  error instead of closing silently. */
async function runDestructive(action: () => Promise<Review>): Promise<void> {
  busy.value = true;
  try {
    emit('updated', await action());
  } catch (cause) {
    const fresh = conflictReviewFrom(cause);
    if (fresh) emit('updated', fresh);
    throw cause instanceof Error ? cause : new Error('the change could not be saved');
  } finally {
    busy.value = false;
  }
}

function beginEdit() {
  editing.value = true;
  body.value = props.thread.body;
  requestAnimationFrame(() => textareaEl.value?.focus());
}

function cancelEdit() {
  editing.value = false;
  body.value = props.thread.body;
}

async function saveBody(): Promise<void> {
  const next = body.value.trim();
  if (!next || busy.value) return;
  if (next === props.thread.body) {
    cancelEdit();
    return;
  }
  // A body-only edit also re-accepts the anchor where it sits: the editor
  // just re-read the range, so a stale badge clears when the lines hold.
  // The editor only closes when the save landed — a failure or a 409 keeps
  // it open with the typed draft standing.
  const ok = await run(() =>
    updateReviewComment(props.review.id, props.thread.id, {
      body: next,
      expected_revision: props.review.revision,
    }),
  );
  if (ok) editing.value = false;
}

async function deleteThread(): Promise<void> {
  await runDestructive(() =>
    deleteReviewComment(props.review.id, props.thread.id, props.review.revision),
  );
}

function toggleResolved() {
  void run(() => resolveReviewThread(props.review.id, props.thread.id, !props.thread.resolved));
}

// --- replies -------------------------------------------------------------------

const replyText = ref('');
const replyBusy = ref(false);
const editingReplyId = ref<number | null>(null);
const editReplyText = ref('');

const replyPending = (reply: ReviewReply) =>
  reply.author_role === 'reviewer' && reply.round_id === null;

function sendReply() {
  const next = replyText.value.trim();
  if (!next || replyBusy.value) return;
  replyBusy.value = true;
  const sent = next;
  void run(() =>
    replyReviewThread(props.review.id, props.thread.id, {
      body: sent,
      expected_revision: props.review.revision,
    }),
  ).then((ok) => {
    replyBusy.value = false;
    // Typed words are never silently lost: the composer only clears on success.
    if (ok) replyText.value = '';
  });
}

function beginEditReply(reply: ReviewReply) {
  editingReplyId.value = reply.id;
  editReplyText.value = reply.body;
  requestAnimationFrame(() => replyEditEl.value?.focus());
}

// A function ref, not `ref="replyEditEl"`: a template ref inside v-for
// collects an array, and calling .focus() on it would throw. Only the
// edited reply renders a textarea at a time, so this sees exactly one
// element — or null when it unmounts.
function replyEditRef(el: unknown): void {
  replyEditEl.value = el instanceof HTMLTextAreaElement ? el : null;
}

function saveEditReply(reply: ReviewReply) {
  const next = editReplyText.value.trim();
  if (!next || busy.value) return;
  if (next === reply.body) {
    editingReplyId.value = null;
    return;
  }
  void run(() => updateReviewReply(props.review.id, reply.id, props.review.revision, next)).then(
    (ok) => {
      if (ok) editingReplyId.value = null;
    },
  );
}

async function deleteReply(reply: ReviewReply): Promise<void> {
  await runDestructive(() => deleteReviewReply(props.review.id, reply.id, props.review.revision));
}
</script>

<template>
  <article
    class="my-1.5 rounded border p-2 text-xs"
    :class="pending ? 'border-accent/70 bg-subtle/50' : 'border-line bg-surface'"
    :data-testid="`review-thread-${thread.id}`"
    :data-thread-id="thread.id"
    :aria-label="`Review thread ${thread.id}`"
  >
    <header class="mb-1.5 flex flex-wrap items-center gap-1.5">
      <span
        class="inline-flex shrink-0 items-center rounded-full px-1.5 py-0.5 text-2xs font-semibold uppercase tracking-wide"
        :class="pending ? 'bg-accent text-accent-fg' : 'bg-input text-faint'"
        :data-testid="`review-thread-${thread.id}-state`"
      >
        {{ pending ? 'Pending' : thread.resolved ? 'Resolved' : 'Delivered' }}
      </span>
      <span class="font-mono text-2xs text-muted">{{ author }}</span>
      <span class="text-2xs text-faint" :title="thread.created_at">{{
        timeAgo(thread.created_at)
      }}</span>
      <span
        v-if="snapshot"
        class="meta-chip shrink-0"
        :data-testid="`review-thread-${thread.id}-snapshot`"
        :title="`Made against ${snapshot}`"
      >
        {{ snapshot }}
      </span>
      <span
        v-if="thread.is_stale"
        class="inline-flex shrink-0 items-center rounded-full bg-block-soft px-1.5 py-0.5 text-2xs font-medium text-block"
        :data-testid="`review-thread-${thread.id}-stale`"
      >
        Stale
      </span>
      <span
        v-if="thread.resolved"
        class="inline-flex shrink-0 items-center rounded-full bg-input px-1.5 py-0.5 text-2xs font-medium text-muted"
        :data-testid="`review-thread-${thread.id}-resolved`"
      >
        Resolved
      </span>
      <button
        type="button"
        class="btn-secondary ml-auto px-1.5 py-0.5 text-2xs"
        :aria-label="`Close thread ${thread.id}`"
        :data-testid="`review-thread-${thread.id}-close`"
        @click.stop="emit('close', thread.id)"
      >
        ✕
      </button>
    </header>

    <div
      v-if="anchorLabel"
      class="mb-1 truncate font-mono text-2xs italic text-muted"
      :title="anchorLabel"
    >
      {{ anchorLabel }}
    </div>

    <textarea
      v-if="editing"
      v-model="body"
      rows="3"
      class="w-full resize-y rounded border border-line bg-input p-1.5 text-xs text-fg outline-none focus:border-accent"
      :data-testid="`review-thread-${thread.id}-edit`"
      aria-label="Edit comment body"
      @keydown.ctrl.enter.prevent="saveBody"
      @keydown.meta.enter.prevent="saveBody"
      @keydown.esc.stop.prevent="cancelEdit"
    ></textarea>
    <!-- The body is readable prose: pre-wrap, the human voice, not monospace chrome. -->
    <p v-else class="whitespace-pre-wrap text-fg" :data-testid="`review-thread-${thread.id}-body`">
      {{ thread.body }}
    </p>

    <div v-if="editing" class="mt-1.5 flex flex-wrap items-center gap-1.5">
      <button
        type="button"
        class="btn-primary px-2 py-1 text-2xs"
        :disabled="busy"
        @click.stop="saveBody"
      >
        {{ busy ? 'Saving…' : 'Save' }}
      </button>
      <button type="button" class="btn-secondary px-2 py-1 text-2xs" @click.stop="cancelEdit">
        Cancel
      </button>
    </div>

    <!-- Replies, in order: role badge, pending indicator on unsubmitted reviewer replies. -->
    <div
      v-for="reply in orderedReplies"
      :key="reply.id"
      class="mt-2 border-t border-line pt-1.5"
      :data-testid="`review-thread-${thread.id}-reply-${reply.id}`"
    >
      <div class="flex flex-wrap items-center gap-1.5">
        <span
          class="inline-flex shrink-0 items-center rounded-full px-1.5 py-0.5 text-2xs font-semibold uppercase tracking-wide"
          :class="
            reply.author_role === 'session' ? 'bg-agent-soft text-agent' : 'bg-input text-faint'
          "
        >
          {{ reply.author_role === 'session' ? 'Session' : 'Reviewer' }}
        </span>
        <span class="font-mono text-2xs text-muted">{{ reply.author }}</span>
        <span class="text-2xs text-faint">{{ timeAgo(reply.created_at) }}</span>
        <span
          v-if="replyPending(reply)"
          class="inline-flex shrink-0 items-center rounded-full bg-accent px-1.5 py-0.5 text-2xs font-semibold uppercase tracking-wide text-accent-fg"
        >
          Pending
        </span>
      </div>
      <template v-if="editingReplyId === reply.id">
        <textarea
          :ref="replyEditRef"
          v-model="editReplyText"
          rows="2"
          class="mt-1 w-full resize-y rounded border border-line bg-input p-1.5 text-xs text-fg outline-none focus:border-accent"
          :aria-label="`Edit reply ${reply.id}`"
          @keydown.ctrl.enter.prevent="saveEditReply(reply)"
          @keydown.meta.enter.prevent="saveEditReply(reply)"
          @keydown.esc.stop.prevent="editingReplyId = null"
        ></textarea>
        <div class="mt-1 flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            class="btn-primary px-2 py-1 text-2xs"
            :disabled="busy"
            @click.stop="saveEditReply(reply)"
          >
            {{ busy ? 'Saving…' : 'Save' }}
          </button>
          <button
            type="button"
            class="btn-secondary px-2 py-1 text-2xs"
            @click.stop="editingReplyId = null"
          >
            Cancel
          </button>
        </div>
      </template>
      <template v-else>
        <p class="mt-1 whitespace-pre-wrap text-fg">{{ reply.body }}</p>
        <div
          v-if="isCreator && replyPending(reply)"
          class="mt-1 flex flex-wrap items-center gap-1.5"
        >
          <button
            type="button"
            class="btn-secondary px-2 py-0.5 text-2xs"
            @click.stop="beginEditReply(reply)"
          >
            Edit
          </button>
          <InlineConfirm
            label="Delete"
            message="Delete this pending reply?"
            confirm-label="Delete reply"
            danger
            :action="() => deleteReply(reply)"
          />
        </div>
      </template>
    </div>

    <!-- The reviewer's reply composer on delivered threads: any reply reopens a resolved thread. -->
    <div v-if="delivered && isCreator" class="mt-2 border-t border-line pt-1.5">
      <textarea
        v-model="replyText"
        rows="2"
        class="w-full resize-y rounded border border-line bg-input p-1.5 text-xs text-fg outline-none focus:border-accent"
        :data-testid="`review-thread-${thread.id}-reply-text`"
        aria-label="Reply to this thread"
        @keydown.ctrl.enter.prevent="sendReply"
        @keydown.meta.enter.prevent="sendReply"
      ></textarea>
      <div class="mt-1 flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          class="btn-primary px-2 py-1 text-2xs"
          :data-testid="`review-thread-${thread.id}-reply-save`"
          :disabled="replyBusy || replyText.trim() === ''"
          @click.stop="sendReply"
        >
          {{ replyBusy ? 'Sending…' : 'Reply' }}
        </button>
        <span
          v-if="thread.resolved"
          class="text-2xs text-faint"
          title="Any reply reopens a resolved thread"
        >
          replying reopens the thread
        </span>
      </div>
    </div>

    <!-- Controls: resolve/reopen (any human), edit & delete (pending, creator), re-anchor (pending stale). -->
    <div class="mt-2 flex flex-wrap items-center gap-1.5">
      <button
        v-if="canResolve"
        type="button"
        class="btn-secondary px-2 py-1 text-2xs"
        :data-testid="`review-thread-${thread.id}-${thread.resolved ? 'reopen' : 'resolve'}`"
        :disabled="busy"
        @click.stop="toggleResolved"
      >
        {{ thread.resolved ? 'Reopen' : 'Resolve' }}
      </button>
      <template v-if="isCreator && pending && !editing">
        <button
          type="button"
          class="btn-secondary px-2 py-1 text-2xs"
          :data-testid="`review-thread-${thread.id}-edit`"
          @click.stop="beginEdit"
        >
          Edit
        </button>
        <InlineConfirm
          label="Delete"
          message="Delete this pending comment?"
          confirm-label="Delete comment"
          danger
          :action="deleteThread"
        />
      </template>
      <button
        v-if="showReanchor"
        type="button"
        class="btn-secondary px-2 py-1 text-2xs"
        :data-testid="`review-thread-${thread.id}-reanchor`"
        @click.stop="emit('reanchor', thread.id)"
      >
        {{ reanchoring ? 'Cancel re-anchor' : 'Re-anchor' }}
      </button>
    </div>

    <p
      v-if="reanchoring"
      class="mt-2 rounded bg-subtle px-2 py-1 text-2xs text-accent"
      data-testid="review-thread-reanchor-hint"
    >
      {{
        thread.kind === 'change'
          ? 'Choose the replacement line range in the current changes.'
          : 'Select the replacement text in this document, then choose Re-anchor selection.'
      }}
    </p>

    <p
      v-if="actionError"
      class="mt-2 rounded bg-block-soft px-2 py-1 text-2xs text-block"
      role="alert"
      :data-testid="`review-thread-${thread.id}-error`"
    >
      {{ actionError }}
    </p>
  </article>
</template>
