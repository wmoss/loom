<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue';
import type { ExpandAction, ExpandedSides } from '../../lib/diffLayout';
import type {
  ChangeFileView,
  ComposerRequest,
  LineSelection,
  OpenComposer,
  PlacedThread,
} from '../../lib/reviewWorkspace';
import type { Review } from '../../types';
import DiffHunkTable from './DiffHunkTable.vue';
import ReviewLineComposer from './ReviewLineComposer.vue';
import ReviewThreadCard from './ReviewThreadCard.vue';

// One changed file: a sticky header (path, rename, status, counts, collapse
// toggle), the per-file strip of comments whose lines left the view, and the
// diff canvas itself — lazily mounted only once the card scrolls within
// ~600px of the viewport (or immediately when jumped to via the rail or the
// wayfinding pill), so opening a huge diff stays fast (spec §11 "Fast pane").
// Generated files start collapsed; the panel owns that state, this card only
// reports the toggle.

const props = defineProps<{
  file: ChangeFileView;
  layout: 'split' | 'unified';
  expanded: ExpandedSides;
  /** An expand or load-full request is in flight for this file. */
  expanding: boolean;
  /** Change threads placed on this file's rendered lines. */
  threads: PlacedThread[];
  /** This file's unplaceable threads (rendered in the strip, §4.2). */
  stripThreads: PlacedThread[];
  /** This file's live unsaved composers (pinned to rendered lines). */
  composers: OpenComposer[];
  /** This file's composers whose lines vanished — kept, text and all. */
  orphanComposers: OpenComposer[];
  openThreadIds: ReadonlySet<number>;
  operator: string;
  reanchorActive: boolean;
  /** The thread currently having its anchor re-picked, if any. */
  reanchorThreadId: number | null;
  busyComposerIds: ReadonlySet<string>;
  collapsed: boolean;
  /** The panel demands an immediate mount (a rail or pill jump). */
  forceMounted: boolean;
  /** The scroll container the lazy-mount observer measures against. */
  scrollRoot: HTMLElement | null;
}>();

const emit = defineEmits<{
  'toggle-collapse': [];
  expand: [action: ExpandAction];
  'load-full': [];
  'open-composer': [request: ComposerRequest];
  'select-range': [request: ComposerRequest];
  'save-composer': [id: string, body: string];
  'cancel-composer': [id: string];
  'composer-text': [id: string, text: string];
  'thread-updated': [review: Review];
  'thread-close': [threadId: number];
  'thread-reanchor': [threadId: number];
  unfold: [threadIds: number[]];
}>();

// --- Lazy mounting ---------------------------------------------------------------

const bodyEl = ref<HTMLElement | null>(null);
const nearViewport = ref(false);
let observer: IntersectionObserver | null = null;

function observe() {
  observer?.disconnect();
  observer = null;
  const el = bodyEl.value;
  if (!el || nearViewport.value) return;
  observer = new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (entry.isIntersecting) {
          nearViewport.value = true;
          observer?.disconnect();
          observer = null;
        }
      }
    },
    // Pre-mount ~600px before the card enters the scroll container's view;
    // `null` root (the viewport) still honours the container's clipping.
    { root: props.scrollRoot ?? null, rootMargin: '600px' },
  );
  observer.observe(el);
}

onMounted(observe);
watch(() => props.scrollRoot, observe);
watch(bodyEl, observe);
onBeforeUnmount(() => observer?.disconnect());

const tableMounted = computed(() => props.forceMounted || nearViewport.value);

// --- Header helpers ----------------------------------------------------------------

const titleText = computed(() =>
  props.file.old_path
    ? `${props.file.old_path.display} → ${props.file.path.display}`
    : props.file.path.display,
);

const countsText = computed(() => {
  const add = props.file.additions ?? null;
  const del = props.file.deletions ?? null;
  return `+${add ?? '–'} −${del ?? '–'}`;
});

const contentProblem = computed(() => {
  if (props.file.content === 'binary') return 'Binary content is not rendered.';
  if (props.file.content === 'oversize') return 'This file is too large to render.';
  if (props.file.content === 'unsupported')
    return 'This content kind (submodule, symlink) is not rendered.';
  return '';
});

function forwardSelection(selection: LineSelection) {
  const request: ComposerRequest = {
    ...selection,
    pathBytes: props.file.path.bytes,
    pathDisplay: props.file.path.display,
  };
  if (props.reanchorActive) emit('select-range', request);
  else emit('open-composer', request);
}
</script>

<template>
  <article
    class="border-b border-line"
    :data-file-card="file.path.bytes"
    :data-testid="`diff-file-card`"
    :data-generated="file.generated ? 'true' : undefined"
  >
    <header
      class="sticky top-0 z-20 flex flex-wrap items-center gap-2 border-b border-line bg-surface px-2 py-1.5"
      :data-file-header="file.path.bytes"
    >
      <button
        type="button"
        class="w-4 shrink-0 text-faint hover:text-fg"
        :aria-expanded="!collapsed"
        :aria-label="collapsed ? `Expand ${file.path.display}` : `Collapse ${file.path.display}`"
        :data-testid="`diff-file-toggle`"
        :data-collapsed="collapsed ? 'true' : 'false'"
        @click="emit('toggle-collapse')"
      >
        {{ collapsed ? '▸' : '▾' }}
      </button>
      <span
        class="shrink-0 rounded bg-subtle px-1.5 py-0.5 text-2xs uppercase text-muted"
        :data-testid="'diff-file-status'"
        >{{ file.status.replace('_', ' ') }}</span
      >
      <code class="min-w-0 flex-1 truncate text-xs text-fg" :title="titleText">
        {{ titleText }}
      </code>
      <span
        v-if="file.generated"
        class="meta-chip shrink-0"
        data-testid="diff-file-generated"
        title="Lockfile / minified / generated content"
      >
        generated
      </span>
      <span class="shrink-0 font-mono text-2xs text-muted">{{ countsText }}</span>
    </header>

    <template v-if="!collapsed">
      <!-- Per-file strip: comments whose anchored lines left this view, plus
           composers whose lines vanished on a refresh. Neither is ever lost. -->
      <div
        v-if="stripThreads.length > 0 || orphanComposers.length > 0"
        class="border-b border-line bg-subtle/30 px-2 py-1.5"
        data-testid="diff-file-strip"
      >
        <p class="mb-1 text-2xs font-semibold uppercase tracking-wide text-faint">
          Off the current lines
        </p>
        <ReviewThreadCard
          v-for="placed in stripThreads"
          :key="placed.thread.id"
          :review="placed.review"
          :thread="placed.thread"
          :operator="operator"
          @updated="emit('thread-updated', $event)"
          @close="emit('thread-close', $event)"
          @reanchor="emit('thread-reanchor', $event)"
        />
        <div v-for="composer in orphanComposers" :key="composer.id" class="mb-1">
          <p
            class="mb-1 rounded bg-attn-soft px-2 py-1 text-2xs text-attn"
            role="status"
            :data-testid="`diff-composer-orphaned-${composer.id}`"
          >
            The lines this comment was started on no longer render — its text is kept here.
          </p>
          <ReviewLineComposer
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
        </div>
      </div>

      <div ref="bodyEl" class="min-h-16 overflow-x-auto bg-code">
        <p v-if="contentProblem" class="px-3 py-4 text-xs text-muted">
          {{ contentProblem }}
        </p>
        <template v-else-if="file.hunks.length === 0 && !file.truncated">
          <p class="px-3 py-4 text-xs text-muted">No text changes.</p>
        </template>
        <DiffHunkTable
          v-else-if="tableMounted"
          :file="file"
          :layout="layout"
          :expanded="expanded"
          :expanding="expanding"
          :threads="threads"
          :open-thread-ids="openThreadIds"
          :operator="operator"
          :reanchor-active="reanchorActive"
          :reanchor-thread-id="reanchorThreadId"
          :composers="composers"
          :busy-composer-ids="busyComposerIds"
          @expand="emit('expand', $event)"
          @load-full="emit('load-full')"
          @open-composer="forwardSelection"
          @select-range="
            (selection) =>
              emit('select-range', {
                ...selection,
                pathBytes: file.path.bytes,
                pathDisplay: file.path.display,
              })
          "
          @save-composer="(id, body) => emit('save-composer', id, body)"
          @cancel-composer="(id) => emit('cancel-composer', id)"
          @composer-text="(id, text) => emit('composer-text', id, text)"
          @thread-updated="emit('thread-updated', $event)"
          @thread-close="emit('thread-close', $event)"
          @thread-reanchor="emit('thread-reanchor', $event)"
          @unfold="emit('unfold', $event)"
        />
        <p
          v-else
          class="select-none px-3 py-4 text-2xs text-faint"
          data-testid="diff-file-placeholder"
        >
          Diff loads as it approaches the viewport…
        </p>
      </div>
    </template>
  </article>
</template>
