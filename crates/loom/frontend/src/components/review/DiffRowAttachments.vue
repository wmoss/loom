<script setup lang="ts">
import { loudestMarkerState } from '../../lib/reviewState';
import type { OpenComposer, PlacedThread } from '../../lib/reviewWorkspace';
import type { Review } from '../../types';
import ReviewLineComposer from './ReviewLineComposer.vue';
import ReviewThreadCard from './ReviewThreadCard.vue';

// What renders under one anchored line: this reviewer's open unsaved
// composers, the line's open thread cards, and — when some of the line's
// threads are folded away — ONE count marker showing the folded count and
// their loudest state (pending over unresolved over resolved, feature spec
// §7 "Inline threads"). Opening and unfolding are the parent's state; this
// component only reports clicks, so any number of threads stay open at once
// and unfolding one line never disturbs another.

defineProps<{
  composers: OpenComposer[];
  openThreads: PlacedThread[];
  foldedThreads: PlacedThread[];
  /** The signed-in operator, for the thread cards' permission logic. */
  operator: string;
  busyComposerIds: ReadonlySet<string>;
  /** The thread currently having its anchor re-picked, if any. */
  reanchorThreadId: number | null;
}>();

const emit = defineEmits<{
  'save-composer': [id: string, body: string];
  'cancel-composer': [id: string];
  'composer-text': [id: string, text: string];
  'thread-updated': [review: Review];
  'thread-close': [threadId: number];
  'thread-reanchor': [threadId: number];
  /** Unfold every folded thread on this line. */
  unfold: [threadIds: number[]];
}>();
</script>

<template>
  <div class="my-1 border-l-2 border-line pl-2" data-testid="diff-row-attachments" @click.stop>
    <ReviewLineComposer
      v-for="composer in composers"
      :key="composer.id"
      :path-display="composer.pathDisplay"
      :side="composer.side"
      :start-line="composer.startLine"
      :end-line="composer.endLine"
      :saving="busyComposerIds.has(composer.id)"
      :error="composer.error ?? ''"
      :initial-text="composer.text"
      @save="(body) => emit('save-composer', composer.id, body)"
      @cancel="emit('cancel-composer', composer.id)"
      @text-change="(text) => emit('composer-text', composer.id, text)"
    />
    <ReviewThreadCard
      v-for="placed in openThreads"
      :key="placed.thread.id"
      :review="placed.review"
      :thread="placed.thread"
      :operator="operator"
      :reanchoring="reanchorThreadId === placed.thread.id"
      @updated="emit('thread-updated', $event)"
      @close="emit('thread-close', $event)"
      @reanchor="emit('thread-reanchor', $event)"
    />
    <button
      v-if="foldedThreads.length > 0"
      type="button"
      class="my-1 inline-flex items-center gap-1.5 rounded-full border border-line bg-subtle px-2 py-0.5 text-2xs text-muted hover:border-accent hover:text-fg"
      :data-testid="`diff-folded-threads-${foldedThreads[0].thread.id}`"
      :data-folded-count="foldedThreads.length"
      :aria-label="`Unfold ${foldedThreads.length} folded thread${foldedThreads.length > 1 ? 's' : ''} on this line`"
      @click.stop="
        emit(
          'unfold',
          foldedThreads.map((placed) => placed.thread.id),
        )
      "
    >
      <span class="font-semibold">{{ foldedThreads.length }}</span>
      <span>folded thread{{ foldedThreads.length > 1 ? 's' : '' }}</span>
      <span
        class="rounded-full px-1.5 py-0.5 font-semibold uppercase tracking-wide"
        :data-loudest="loudestMarkerState(foldedThreads.map((placed) => placed.thread))"
        :class="
          loudestMarkerState(foldedThreads.map((placed) => placed.thread)) === 'pending'
            ? 'bg-accent text-accent-fg'
            : loudestMarkerState(foldedThreads.map((placed) => placed.thread)) === 'unresolved'
              ? 'bg-input text-fg'
              : 'bg-input text-faint'
        "
      >
        {{ loudestMarkerState(foldedThreads.map((placed) => placed.thread)) }}
      </span>
    </button>
  </div>
</template>
