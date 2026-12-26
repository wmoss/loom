<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import type { Review, ReviewThread } from '../../types';
import ReviewThreadCard from './ReviewThreadCard.vue';

// The top of the review surface: every delivered overall note, in delivery
// order, rendered as a thread like any other (feature spec §5.3) — so the
// review reads round-by-round from the top. Unresolved notes render open;
// resolved notes render collapsed to a quiet row that unfolds on demand.
// The note composer itself lives in ReviewSubmissionTray — this is history.

const props = defineProps<{
  /** Every review on the subject (the operator's own plus peers'). */
  reviews: Review[];
  /** The signed-in operator, for the thread cards' permission logic. */
  operator: string;
}>();

const emit = defineEmits<{
  updated: [review: Review];
}>();

interface NoteEntry {
  review: Review;
  thread: ReviewThread;
}

/** Delivered overall notes across every review, oldest round first. */
const notes = computed<NoteEntry[]>(() => {
  const entries: NoteEntry[] = [];
  for (const review of props.reviews) {
    for (const thread of review.threads) {
      if (thread.kind === 'overall' && thread.round_id !== null) {
        entries.push({ review, thread });
      }
    }
  }
  entries.sort(
    (a, b) =>
      (a.thread.round_number ?? 0) - (b.thread.round_number ?? 0) || a.thread.id - b.thread.id,
  );
  return entries;
});

// Resolved notes start folded; unresolved start open. Only *newly seen*
// notes get that seed — a re-snapshot or refresh never resets the notes
// the person already toggled by hand.
const openIds = ref(new Set<number>());
const seenIds = new Set<number>();
watch(
  notes,
  (entries) => {
    const next = new Set(openIds.value);
    for (const { thread } of entries) {
      if (!seenIds.has(thread.id)) {
        seenIds.add(thread.id);
        if (!thread.resolved) next.add(thread.id);
      }
    }
    openIds.value = next;
  },
  { immediate: true },
);

function toggle(id: number) {
  const next = new Set(openIds.value);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  openIds.value = next;
}

/** Open one note's card on demand (a wayfinding jump), even when the person
 *  had folded it by hand. */
function openNote(id: number) {
  if (openIds.value.has(id)) return;
  const next = new Set(openIds.value);
  next.add(id);
  openIds.value = next;
}

defineExpose({ openNote });
</script>

<template>
  <section
    v-if="notes.length > 0"
    class="mb-3"
    aria-label="Overall notes"
    data-testid="review-note-history"
  >
    <h3 class="mb-1 font-mono text-2xs font-semibold uppercase tracking-[0.16em] text-faint">
      Overall notes
    </h3>
    <template v-for="{ review, thread } in notes" :key="thread.id">
      <button
        v-if="!openIds.has(thread.id)"
        type="button"
        class="my-1 flex w-full items-center gap-2 rounded border px-2 py-1 text-left text-xs"
        :class="
          thread.resolved
            ? 'border-line bg-subtle/50 text-muted'
            : 'border-accent/60 bg-subtle text-fg hover:border-accent'
        "
        :data-testid="`review-note-${thread.id}-collapsed`"
        @click="toggle(thread.id)"
      >
        <span
          class="inline-flex shrink-0 items-center rounded-full px-1.5 py-0.5 text-2xs font-semibold uppercase tracking-wide"
          :class="thread.resolved ? 'bg-surface text-faint' : 'bg-input text-faint'"
        >
          Round {{ thread.round_number }}
        </span>
        <span class="min-w-0 flex-1 truncate">{{ thread.body }}</span>
        <span v-if="thread.resolved" class="shrink-0 text-2xs text-faint">Resolved</span>
      </button>
      <ReviewThreadCard
        v-else
        :review="review"
        :thread="thread"
        :operator="operator"
        @updated="emit('updated', $event)"
        @close="toggle(thread.id)"
      />
    </template>
  </section>
</template>
