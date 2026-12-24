<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from 'vue';
import {
  ApiError,
  createReview,
  discardReview,
  retryReviewRound,
  submitReview,
  updateReviewNote,
} from '../../api';
import {
  conflictReviewFrom,
  pendingManifest,
  threadAnchorLabel,
  threadSnapshotLabel,
} from '../../lib/reviewState';
import type { Review, ReviewRound, ReviewThread } from '../../types';
import InlineConfirm from '../InlineConfirm.vue';

// The scope-agnostic submission tray (feature spec §7, technical spec §8.4).
// It manifests EVERY pending word on the subject from every scope — note
// first, then pending comments, then the reviewer's not-yet-delivered
// replies — houses THE SINGLE overall-note composer (debounced autosave,
// blur save, and an explicit flush before submit so the round always carries
// what the reviewer typed and the preview stays current), previews the exact
// server-rendered message, and carries submit + discard. A submit sends
// pending words only, so open composers with unsaved text get a visible
// warning naming how many would be left out. Failed rounds surface their
// real delivery error with a retry.

const props = withDefaults(
  defineProps<{
    /** The operator's own envelope, or null before one exists. */
    review: Review | null;
    sessionId: string;
    subject: { kind: 'changes' | 'artifact'; key: string };
    /** How many open line composers hold unsaved text right now. */
    unsavedComposerCount?: number;
    error?: string;
  }>(),
  { unsavedComposerCount: 0, error: '' },
);

const emit = defineEmits<{
  /** A mutation produced a fresh envelope (note saves, retries, submits…). */
  updated: [review: Review];
  /** The note composer's dirty state changed — a dirty note is typed words
   *  the server has not seen yet, so surfaces gate quick-send on it. */
  noteDirtyChange: [dirty: boolean];
  /** All pending words were discarded; the parent should re-list. */
  discarded: [reviewId: number];
  /** A round was frozen and queued for delivery. */
  submitted: [review: Review];
  /** Jump to a pending comment's anchor (file, line, or block). */
  'focus-comment': [thread: ReviewThread];
}>();

const trayError = ref('');
const NOTE_AUTOSAVE_MS = 500;
let saveTimer: ReturnType<typeof setTimeout> | null = null;
let saveInFlight: Promise<Review | null> | null = null;

// --- the single overall-note composer ----------------------------------------

const note = ref('');
const savedNote = ref('');
const noteDirty = computed(() => note.value !== savedNote.value);
const noteSaving = ref(false);

watch(
  () => props.review,
  (fresh) => {
    if (!fresh) return;
    // A clean composer follows the server; a dirty one keeps its typed words
    // standing (they re-apply against the fresh state on the next flush —
    // reconcileConflict's rule, lived here).
    if (note.value === savedNote.value) {
      note.value = fresh.pending_note;
      savedNote.value = fresh.pending_note;
    }
  },
  { immediate: true },
);

function scheduleAutosave() {
  if (saveTimer !== null) clearTimeout(saveTimer);
  saveTimer = setTimeout(() => {
    void flushNote();
  }, NOTE_AUTOSAVE_MS);
}

watch(note, () => {
  if (noteDirty.value) scheduleAutosave();
});

// Report the composer's dirty state as it flips: the host surfaces gate
// quick-send on it (a typed note is words a send-at-once would strand).
watch(noteDirty, (dirty) => emit('noteDirtyChange', dirty));

/** Persist the note now (autosave tick, blur, or the pre-submit flush).
 *  Resolves with the fresh envelope a save produced, if one did. */
function flushNote(): Promise<Review | null> {
  if (!noteDirty.value) return Promise.resolve(props.review);
  if (saveInFlight) return saveInFlight;
  const text = note.value.trim() === '' ? '' : note.value;
  noteSaving.value = true;
  trayError.value = '';
  saveInFlight = (async () => {
    try {
      let review = props.review;
      if (!review) {
        review = await createReview(props.sessionId, {
          subject_kind: props.subject.kind,
          subject_key: props.subject.key,
        });
        emit('updated', review);
      }
      const fresh = await updateReviewNote(review.id, review.revision, text);
      // Only mark clean when the composer still holds exactly what was saved;
      // keystrokes that landed mid-flight stay dirty for the next flush.
      if (note.value === text || note.value.trim() === '') savedNote.value = note.value;
      emit('updated', fresh);
      return fresh;
    } catch (cause) {
      const fresh = conflictReviewFrom(cause);
      if (fresh) {
        emit('updated', fresh);
        trayError.value =
          'Someone else changed this review first — the latest state is loaded; your note is kept and will save against it.';
      } else {
        trayError.value = cause instanceof ApiError ? cause.message : 'the note could not be saved';
      }
      return null;
    } finally {
      noteSaving.value = false;
      saveInFlight = null;
      // Typing that happened during the save gets its own debounce cycle.
      if (noteDirty.value) scheduleAutosave();
    }
  })();
  return saveInFlight;
}

// --- the manifest ---------------------------------------------------------------

const pendingWords = computed(() => (props.review ? pendingManifest(props.review) : []));
const pendingComments = computed(() =>
  pendingWords.value.filter(
    (w): w is Extract<(typeof pendingWords.value)[number], { kind: 'comment' }> =>
      w.kind === 'comment',
  ),
);
const pendingReplies = computed(() =>
  pendingWords.value.filter(
    (w): w is Extract<(typeof pendingWords.value)[number], { kind: 'reply' }> => w.kind === 'reply',
  ),
);
const hasPendingNote = computed(() => pendingWords.value.some((w) => w.kind === 'note'));
/** The composer holds text the server has not seen yet — not pending words,
 *  but words the person would expect a discard to clear too. */
const hasUnsavedNote = computed(() => noteDirty.value && note.value.trim() !== '');

const failedRounds = computed(() =>
  (props.review?.rounds ?? []).filter((round: ReviewRound) => round.delivery_state === 'failed'),
);

const canSubmit = computed(
  () => (props.review?.pending_count ?? 0) > 0 || (noteDirty.value && note.value.trim() !== ''),
);

const discardMessage = computed(() => {
  const parts: string[] = [];
  if (hasPendingNote.value || hasUnsavedNote.value) {
    parts.push(hasUnsavedNote.value ? 'the note with its unsaved edits' : 'the pending note');
  }
  if (pendingComments.value.length > 0) {
    parts.push(
      `${pendingComments.value.length} pending comment${pendingComments.value.length > 1 ? 's' : ''}`,
    );
  }
  if (pendingReplies.value.length > 0) {
    parts.push(
      `${pendingReplies.value.length} pending repl${pendingReplies.value.length > 1 ? 'ies' : 'y'}`,
    );
  }
  const lost = parts.length > 0 ? parts.join(', ') : 'every pending word';
  const kept = (props.review?.rounds.length ?? 0) > 0 ? ' Delivered history is kept.' : '';
  return `Discard ${lost}? This cannot be undone.${kept}`;
});

// --- submit / discard / retry -------------------------------------------------

const submitting = ref(false);
const previewOpen = ref(false);

async function submit() {
  if (!canSubmit.value || submitting.value) return;
  submitting.value = true;
  trayError.value = '';
  try {
    // Flush first — and keep flushing while keystrokes landed during an
    // earlier save — so the round freezes exactly what the reviewer typed
    // and the server-rendered preview matches what is actually sent.
    let review = props.review;
    while (noteDirty.value) {
      const flushed = await flushNote();
      if (!flushed) {
        // The note could not be saved: abort the submit outright. Never
        // fall back to stale state, never submit a batch the typed words
        // are not part of, never drop the typed words.
        if (!trayError.value) {
          trayError.value = 'The note could not be saved — nothing was submitted.';
        }
        return;
      }
      review = flushed;
    }
    if (!review) return;
    const fresh = await submitReview(review.id, review.revision);
    emit('updated', fresh);
    emit('submitted', fresh);
    // The composer clears on submit — there is no standing note to edit.
    note.value = '';
    savedNote.value = '';
  } catch (cause) {
    const fresh = conflictReviewFrom(cause);
    if (fresh) {
      emit('updated', fresh);
      trayError.value =
        'Someone else submitted first — the latest state is loaded; your pending words are kept and can be submitted again.';
    } else {
      trayError.value =
        cause instanceof ApiError ? cause.message : 'the review could not be submitted';
    }
  } finally {
    submitting.value = false;
  }
}

/** Discard every pending word. Runs as an InlineConfirm action, so failures
 *  rethrow: the confirm stays open and shows the real error instead of
 *  closing silently. A 409 still installs the latest state first — the
 *  retry then runs against it. */
function discard(): Promise<void> {
  const review = props.review;
  if (!review) return Promise.resolve();
  return discardReview(review.id, review.revision)
    .then(() => {
      note.value = '';
      savedNote.value = '';
      emit('discarded', review.id);
    })
    .catch((cause: unknown) => {
      const fresh = conflictReviewFrom(cause);
      if (fresh) emit('updated', fresh);
      throw cause instanceof Error ? cause : new Error('the pending words could not be discarded');
    });
}

function retry(roundId: number) {
  const review = props.review;
  if (!review) return;
  void retryReviewRound(review.id, roundId)
    .then((fresh) => emit('updated', fresh))
    .catch((cause: unknown) => {
      trayError.value = cause instanceof ApiError ? cause.message : 'the retry could not be queued';
    });
}

onBeforeUnmount(() => {
  if (saveTimer !== null) clearTimeout(saveTimer);
  // A typed note is never silently lost with the tray: a dirty composer gets
  // one last flush as the surface unmounts. The request outlives the
  // component; on failure the words are still recoverable from the draft
  // the reviewer can re-open on the next visit.
  if (noteDirty.value) void flushNote();
});
</script>

<template>
  <section
    class="rounded border border-line bg-surface p-2 text-xs"
    aria-label="Submission tray"
    data-testid="review-submission-tray"
  >
    <header class="mb-1.5 flex flex-wrap items-center gap-2">
      <h3 class="font-mono text-2xs font-semibold uppercase tracking-[0.16em] text-faint">
        Submit review
      </h3>
      <span v-if="pendingWords.length > 0" class="pill shrink-0" data-testid="review-tray-pending">
        {{ pendingWords.length }} pending
      </span>
      <span v-else class="pill shrink-0" data-testid="review-tray-pending-0">0 pending</span>
      <button
        type="button"
        class="btn-secondary ml-auto px-2 py-0.5 text-2xs"
        data-testid="review-tray-preview-toggle"
        :aria-expanded="previewOpen"
        @click="previewOpen = !previewOpen"
      >
        {{ previewOpen ? 'Hide preview' : 'Preview message' }}
      </button>
    </header>

    <!-- Failed rounds: the real error, with a retry. -->
    <div
      v-for="round in failedRounds"
      :key="round.id"
      class="mb-2 rounded border border-block-line bg-block-soft px-2 py-1.5"
      role="alert"
      :data-testid="`review-tray-round-${round.id}-failed`"
    >
      <div class="flex flex-wrap items-center gap-2">
        <span class="font-mono text-2xs font-semibold text-block">
          Round {{ round.round_number }} failed to deliver
        </span>
        <button
          type="button"
          class="btn-secondary ml-auto px-2 py-0.5 text-2xs"
          :data-testid="`review-tray-round-${round.id}-retry`"
          @click="retry(round.id)"
        >
          Retry delivery
        </button>
      </div>
      <p class="mt-1 font-mono text-2xs text-block">{{ round.delivery_error }}</p>
    </div>

    <!-- THE single overall-note composer: same tray in every scope. -->
    <div class="mb-2">
      <label class="mb-1 block text-2xs text-muted" for="review-overall-note">
        Overall note — speaks to the review as a whole
      </label>
      <textarea
        id="review-overall-note"
        v-model="note"
        rows="2"
        class="w-full resize-y rounded border border-line bg-input p-1.5 text-xs text-fg outline-none focus:border-accent"
        data-testid="review-note-composer"
        @blur="void flushNote()"
      ></textarea>
      <div class="mt-1 flex items-center gap-2 text-2xs text-faint">
        <span v-if="noteSaving">saving…</span>
        <span v-else-if="noteDirty">unsaved</span>
        <span v-else-if="review && review.pending_note">saved with the next round</span>
        <span v-else>free text; submits with the next round</span>
      </div>
    </div>

    <!-- The manifest of everything a submit would send, from every scope. -->
    <ul
      v-if="pendingWords.length > 0"
      class="mb-2 divide-y divide-line rounded border border-line"
      data-testid="review-tray-manifest"
    >
      <li v-if="hasPendingNote" class="px-2 py-1" data-testid="review-tray-manifest-note">
        <span
          class="mr-1.5 inline-flex items-center rounded-full bg-accent px-1.5 py-0.5 text-2xs font-semibold uppercase tracking-wide text-accent-fg"
        >
          Note
        </span>
        <span class="whitespace-pre-wrap">{{ review?.pending_note }}</span>
      </li>
      <li v-for="word in pendingComments" :key="word.thread.id" class="px-2 py-1">
        <button
          type="button"
          class="flex w-full items-start gap-1.5 rounded px-1 py-0.5 text-left hover:bg-subtle"
          :data-testid="`review-tray-manifest-comment-${word.thread.id}`"
          :title="threadAnchorLabel(word.thread)"
          @click="emit('focus-comment', word.thread)"
        >
          <span class="shrink-0 font-mono text-2xs text-muted">
            {{ threadAnchorLabel(word.thread) }}
          </span>
          <span
            v-if="threadSnapshotLabel(word.thread)"
            class="shrink-0 font-mono text-2xs text-faint"
          >
            {{ threadSnapshotLabel(word.thread) }}
          </span>
          <span v-if="word.thread.is_stale" class="shrink-0 text-2xs font-medium text-block">
            Stale — submits as it stands
          </span>
          <span class="min-w-0 flex-1 truncate">{{ word.thread.body }}</span>
        </button>
      </li>
      <li
        v-for="word in pendingReplies"
        :key="word.reply.id"
        class="px-2 py-1"
        :data-testid="`review-tray-manifest-reply-${word.reply.id}`"
      >
        <span
          class="mr-1.5 inline-flex items-center rounded-full bg-input px-1.5 py-0.5 text-2xs font-semibold uppercase tracking-wide text-faint"
        >
          Reply
        </span>
        <span class="mr-1.5 font-mono text-2xs text-muted" :title="threadAnchorLabel(word.thread)">
          on thread #{{ word.thread.id }}
        </span>
        <span class="align-middle">{{ word.reply.body }}</span>
      </li>
    </ul>

    <!-- The exact conversation message a submit would deliver. -->
    <div v-if="previewOpen" class="mb-2">
      <pre
        class="max-h-64 overflow-auto rounded bg-code p-2 font-mono text-2xs text-code-fg"
        data-testid="review-tray-preview"
        >{{
          review?.pending_message || 'Nothing pending — a submit would be a harmless read.'
        }}</pre>
    </div>

    <!-- A submit sends pending words only; unsaved composer drafts stay behind. -->
    <p
      v-if="unsavedComposerCount > 0"
      class="mb-2 rounded border border-attn-line bg-attn-soft px-2 py-1.5 text-2xs text-attn"
      role="status"
      data-testid="review-tray-unsaved-warning"
    >
      {{ unsavedComposerCount }} open composer{{ unsavedComposerCount > 1 ? 's' : '' }} hold{{
        unsavedComposerCount > 1 ? '' : 's'
      }}
      unsaved text — a submit sends pending words only and would leave
      {{ unsavedComposerCount > 1 ? 'them' : 'it' }} out.
    </p>

    <div class="flex flex-wrap items-center gap-2">
      <button
        type="button"
        class="btn-primary px-3 py-1.5 text-xs"
        data-testid="review-tray-submit"
        :disabled="!canSubmit || submitting"
        @click="submit"
      >
        {{ submitting ? 'Submitting…' : 'Submit review' }}
      </button>
      <InlineConfirm
        v-if="review"
        label="Discard"
        :message="discardMessage"
        confirm-label="Discard pending words"
        danger
        data-testid="review-tray-discard"
        :action="discard"
      />
    </div>

    <p
      v-if="trayError || error"
      class="mt-2 rounded bg-block-soft px-2 py-1 text-2xs text-block"
      role="alert"
      data-testid="review-tray-error"
    >
      {{ trayError || error }}
    </p>
  </section>
</template>
