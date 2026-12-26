<script setup lang="ts">
import { computed } from 'vue';
import type { ReviewThread } from '../../types';

// The floating wayfinding pill: the unresolved threads as `i / N` with
// previous and next buttons (feature spec §7 "Wayfinding"). The parent owns
// the order (reviewState.wayfindingOrder) and the scrolling; the pill just
// reports position and emits movement, wrapping around the list. It
// disappears entirely when nothing is unresolved.

const props = defineProps<{
  /** The unresolved threads in reading order — the pill's whole world. */
  threads: ReviewThread[];
  /** Which entry is currently focused (0-based index into `threads`). */
  index: number;
}>();

const emit = defineEmits<{
  /** Move to the thread at `index` — open and center its card. */
  move: [thread: ReviewThread, index: number];
}>();

const count = computed(() => props.threads.length);
const position = computed(() => (count.value > 0 ? props.index + 1 : 0));

function goTo(index: number) {
  if (count.value === 0) return;
  const next = ((index % count.value) + count.value) % count.value;
  emit('move', props.threads[next], next);
}

function prev() {
  goTo(props.index - 1);
}

function next() {
  goTo(props.index + 1);
}
</script>

<template>
  <nav
    v-if="count > 0"
    class="pointer-events-auto fixed bottom-16 right-4 z-20 flex items-center gap-1 rounded border border-line bg-surface px-1.5 py-1 shadow-md"
    aria-label="Unresolved threads"
    data-testid="review-wayfinding-pill"
  >
    <button
      type="button"
      class="btn-secondary px-1.5 py-0.5 text-xs"
      data-testid="review-wayfinding-prev"
      aria-label="Previous unresolved thread"
      @click="prev"
    >
      ↑
    </button>
    <span class="px-1 font-mono text-xs tabular-nums text-fg" data-testid="review-wayfinding-count">
      {{ position }} / {{ count }}
    </span>
    <button
      type="button"
      class="btn-secondary px-1.5 py-0.5 text-xs"
      data-testid="review-wayfinding-next"
      aria-label="Next unresolved thread"
      @click="next"
    >
      ↓
    </button>
  </nav>
</template>
