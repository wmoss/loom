<script setup lang="ts">
import { computed, onBeforeUnmount, ref } from 'vue';
import {
  buildSplitRows,
  buildUnifiedRows,
  renderLineSegments,
  type ExpandAction,
  type ExpandGap,
  type ExpandedSides,
  type LineSegment,
  type SplitLineCell,
  type UnifiedLineCell,
} from '../../lib/diffLayout';
import type {
  ChangeFileView,
  LineSelection,
  OpenComposer,
  PlacedThread,
} from '../../lib/reviewWorkspace';
import type { ChangeSide, Review } from '../../types';
import DiffRowAttachments from './DiffRowAttachments.vue';

// The per-file diff canvas. `diffLayout.ts` already did the pure work — hunk
// headers, diff lines, client-loaded expanded context, and expand-gap bars
// with their exact up/down/all ranges — so this component only maps rows to
// markup with pure Vue text interpolation over the server's UTF-16 token and
// word-diff slices (never v-html, technical spec §8.3). It owns the two
// anchoring gestures on BOTH sides of ANY rendered line (hunk or expanded
// context): the per-line '+' control, and pointer-drag range selection. Every
// gesture reports upward — a NEW composer per invocation (never moving one
// that is already open), or a fresh range while a re-anchor is in flight —
// and the panel owns all state, so nothing here closes a thread or co-opts
// a composer on its own.

const props = defineProps<{
  file: ChangeFileView;
  layout: 'split' | 'unified';
  /** This file's client-loaded expanded context, per side. */
  expanded: ExpandedSides;
  /** An expand or load-full request is in flight for this file. */
  expanding: boolean;
  /** The change threads placed on this file's rendered lines. */
  threads: PlacedThread[];
  openThreadIds: ReadonlySet<number>;
  operator: string;
  /** Re-anchor mode: line gestures produce a fresh range for the pending
   *  comment instead of opening a composer. */
  reanchorActive: boolean;
  /** The thread currently having its anchor re-picked, if any. */
  reanchorThreadId: number | null;
  /** This file's live (non-orphaned) unsaved composers. */
  composers: OpenComposer[];
  busyComposerIds: ReadonlySet<string>;
}>();

const emit = defineEmits<{
  expand: [action: ExpandAction];
  'load-full': [];
  'open-composer': [selection: LineSelection];
  'select-range': [selection: LineSelection];
  'save-composer': [id: string, body: string];
  'cancel-composer': [id: string];
  'composer-text': [id: string, text: string];
  'thread-updated': [review: Review];
  'thread-close': [threadId: number];
  'thread-reanchor': [threadId: number];
  unfold: [threadIds: number[]];
}>();

// --- Rows with pre-sliced segments ---------------------------------------------

const wordDiffOf = (kind: string): 'del' | 'add' | null =>
  kind === 'deletion' ? 'del' : kind === 'addition' ? 'add' : null;

type UnifiedDisplayRow =
  | { kind: 'header'; header: string; hunkIndex: number }
  | { kind: 'gap'; gap: ExpandGap }
  | {
      kind: 'line';
      cell: UnifiedLineCell;
      segments: LineSegment[];
      addSide: ChangeSide;
      addLine: number | null;
    };

type SplitCellView = SplitLineCell & { segments: LineSegment[] };
type SplitDisplayRow =
  | { kind: 'header'; header: string; hunkIndex: number }
  | { kind: 'gap'; gap: ExpandGap }
  | { kind: 'pair'; left: SplitCellView | null; right: SplitCellView | null };

const unifiedRows = computed<UnifiedDisplayRow[]>(() =>
  buildUnifiedRows(props.file, props.expanded).map((row) => {
    if (row.kind !== 'line') return row;
    return {
      kind: 'line',
      cell: row.cell,
      segments: renderLineSegments(
        row.cell.text,
        row.cell.tokens,
        row.cell.changedSpans,
        wordDiffOf(row.cell.kind),
      ),
      addSide: row.cell.newLine !== null ? 'new' : 'old',
      addLine: row.cell.newLine !== null ? row.cell.newLine : row.cell.oldLine,
    } satisfies UnifiedDisplayRow;
  }),
);

const splitRows = computed<SplitDisplayRow[]>(() =>
  buildSplitRows(props.file, props.expanded).map((row) => {
    if (row.kind !== 'pair') return row;
    const view = (cell: SplitLineCell | null): SplitCellView | null =>
      cell
        ? {
            ...cell,
            segments: renderLineSegments(
              cell.text,
              cell.tokens,
              cell.changedSpans,
              wordDiffOf(cell.kind),
            ),
          }
        : null;
    return { kind: 'pair', left: view(row.left), right: view(row.right) };
  }),
);

const rows = computed(() => (props.layout === 'split' ? splitRows.value : unifiedRows.value));

/** The split halves of one pair row, in render order. */
function splitSides(row: SplitDisplayRow & { kind: 'pair' }): Array<{
  side: ChangeSide;
  cell: SplitCellView | null;
}> {
  return [
    { side: 'old', cell: row.left },
    { side: 'new', cell: row.right },
  ];
}

// --- Line lookup: text per side, and the last row rendering each line -----------

const lineIndex = computed(() => {
  const texts = { old: new Map<number, string>(), new: new Map<number, string>() };
  const rowsBy = { old: new Map<number, number>(), new: new Map<number, number>() };
  for (const [index, row] of rows.value.entries()) {
    if (row.kind === 'line') {
      if (row.cell.oldLine !== null) {
        texts.old.set(row.cell.oldLine, row.cell.text);
        rowsBy.old.set(row.cell.oldLine, index);
      }
      if (row.cell.newLine !== null) {
        texts.new.set(row.cell.newLine, row.cell.text);
        rowsBy.new.set(row.cell.newLine, index);
      }
    } else if (row.kind === 'pair') {
      for (const { side, cell } of splitSides(row)) {
        if (cell && cell.line !== null) {
          texts[side].set(cell.line, cell.text);
          rowsBy[side].set(cell.line, index);
        }
      }
    }
  }
  return { texts, rowsBy };
});

// --- Anchoring gestures: '+' and pointer-drag -------------------------------------

const drag = ref<{ side: ChangeSide; anchor: number; start: number; end: number } | null>(null);

function beginDrag(side: ChangeSide, line: number, event: PointerEvent) {
  if (event.button !== 0) return;
  event.preventDefault();
  drag.value = { side, anchor: line, start: line, end: line };
  window.addEventListener('pointermove', onDragMove);
  window.addEventListener('pointerup', endDrag);
  window.addEventListener('pointercancel', endDrag);
}

function onDragMove(event: PointerEvent) {
  const current = drag.value;
  if (!current) return;
  const target = document
    .elementFromPoint(event.clientX, event.clientY)
    ?.closest('[data-side][data-line]');
  if (!target) return;
  const side = target.getAttribute('data-side');
  const rawLine = target.getAttribute('data-line');
  if (side !== current.side || rawLine === null) return;
  const line = Number(rawLine);
  if (!Number.isFinite(line)) return;
  current.start = Math.min(current.anchor, line);
  current.end = Math.max(current.anchor, line);
}

function endDrag() {
  window.removeEventListener('pointermove', onDragMove);
  window.removeEventListener('pointerup', endDrag);
  window.removeEventListener('pointercancel', endDrag);
  const current = drag.value;
  drag.value = null;
  if (!current) return;
  const selection = selectionFor(current.side, current.anchor, current.start, current.end);
  if (!selection) return;
  if (props.reanchorActive) emit('select-range', selection);
  else emit('open-composer', selection);
}

onBeforeUnmount(() => {
  window.removeEventListener('pointermove', onDragMove);
  window.removeEventListener('pointerup', endDrag);
  window.removeEventListener('pointercancel', endDrag);
});

/** The contiguous rendered run around the anchor, clamped inside the dragged
 *  span — a drag may cross an expand gap, and an anchor never spans lines
 *  the view does not show. */
function selectionFor(
  side: ChangeSide,
  anchor: number,
  start: number,
  end: number,
): LineSelection | null {
  const texts = lineIndex.value.texts[side];
  if (!texts.has(anchor)) return null;
  const lowBound = Math.min(start, end);
  const highBound = Math.max(start, end);
  let low = anchor;
  let high = anchor;
  while (low > lowBound && texts.has(low - 1)) low--;
  while (high < highBound && texts.has(high + 1)) high++;
  const selected: string[] = [];
  for (let n = low; n <= high; n++) {
    const text = texts.get(n);
    if (text === undefined) return null;
    selected.push(text);
  }
  return { side, startLine: low, endLine: high, selected };
}

function addComment(side: ChangeSide, line: number | null) {
  if (line === null) return;
  const selection = selectionFor(side, line, line, line);
  if (!selection) return;
  if (props.reanchorActive) emit('select-range', selection);
  else emit('open-composer', selection);
}

function inSelection(side: ChangeSide, line: number | null): boolean {
  const current = drag.value;
  return (
    line !== null &&
    current !== null &&
    current.side === side &&
    line >= current.start &&
    line <= current.end
  );
}

// --- Attachments: composers + threads under anchored lines --------------------------

interface RowAttachment {
  key: string;
  composers: OpenComposer[];
  openThreads: PlacedThread[];
  foldedThreads: PlacedThread[];
}

function attachRowFor(side: ChangeSide, startLine: number, endLine: number): number | null {
  const rowsBy = lineIndex.value.rowsBy[side];
  for (let n = endLine; n >= startLine; n--) {
    const index = rowsBy.get(n);
    if (index !== undefined) return index;
  }
  return null;
}

const attachments = computed(() => {
  const map = new Map<number, RowAttachment>();
  const entryAt = (index: number): RowAttachment => {
    let entry = map.get(index);
    if (!entry) {
      entry = { key: `attach-${index}`, composers: [], openThreads: [], foldedThreads: [] };
      map.set(index, entry);
    }
    return entry;
  };
  for (const composer of props.composers) {
    const index = attachRowFor(composer.side, composer.startLine, composer.endLine);
    if (index !== null) entryAt(index).composers.push(composer);
  }
  for (const placed of props.threads) {
    if (placed.placement.kind !== 'placed') continue;
    const index = attachRowFor(
      placed.anchor.side,
      placed.placement.startLine,
      placed.placement.endLine,
    );
    if (index === null) continue;
    if (props.openThreadIds.has(placed.thread.id)) entryAt(index).openThreads.push(placed);
    else entryAt(index).foldedThreads.push(placed);
  }
  return map;
});

// --- Small template helpers -----------------------------------------------------------

function actionLines(action: ExpandAction | null): number {
  if (!action) return 0;
  const span = action.old ?? action.new;
  return span ? span.end - span.start + 1 : 0;
}

function signOf(kind: string): string {
  if (kind === 'addition') return '+';
  if (kind === 'deletion') return '−';
  return ' ';
}

function segmentClass(segment: LineSegment): string[] {
  const classes: string[] = [];
  if (segment.highlight) classes.push(`hl-${segment.highlight}`);
  if (segment.wordDiff) classes.push(`diff-word-${segment.wordDiff}`);
  return classes;
}
</script>

<template>
  <div
    class="diff-hunk-table min-w-full font-mono text-xs"
    :data-layout="layout"
    :data-reanchor="reanchorActive ? 'true' : undefined"
    data-testid="diff-hunk-table"
  >
    <p
      v-if="reanchorActive"
      class="sticky left-0 z-10 mb-1 rounded bg-attn-soft px-2 py-1 text-2xs text-attn"
      data-testid="diff-reanchor-hint"
    >
      Pick the replacement range — click a line or drag across several on either side.
    </p>

    <div v-if="file.truncated" class="mb-1 flex flex-wrap items-center gap-2 px-1 py-1">
      <span class="text-2xs text-faint">This file's diff was bounded on first load.</span>
      <button
        type="button"
        class="btn-secondary px-2 py-0.5 text-2xs"
        data-testid="diff-load-full"
        :disabled="expanding"
        @click="emit('load-full')"
      >
        {{ expanding ? 'Loading…' : 'Load full diff' }}
      </button>
    </div>

    <template v-for="(row, index) in rows" :key="index">
      <div
        v-if="row.kind === 'header'"
        class="diff-hunk-header sticky left-0 z-10 bg-subtle px-2 py-1 text-2xs text-accent"
        :data-testid="`diff-hunk-header-${row.hunkIndex}`"
      >
        {{ row.header }}
      </div>

      <div
        v-else-if="row.kind === 'gap'"
        class="flex flex-wrap items-center gap-2 border-y border-line bg-subtle/50 px-2 py-1 text-2xs text-muted"
        data-testid="diff-expand-gap"
        :data-gap-lines="row.gap.lines"
      >
        <button
          v-if="row.gap.expandUp"
          type="button"
          class="btn-secondary px-1.5 py-0.5"
          data-testid="diff-expand-up"
          :disabled="expanding"
          :aria-label="`Expand ${actionLines(row.gap.expandUp)} lines above`"
          @click="emit('expand', row.gap.expandUp)"
        >
          ↑ +{{ actionLines(row.gap.expandUp) }}
        </button>
        <span class="text-faint">… {{ row.gap.lines }} hidden lines …</span>
        <button
          v-if="row.gap.expandAll"
          type="button"
          class="btn-secondary px-1.5 py-0.5"
          data-testid="diff-expand-all"
          :disabled="expanding"
          @click="emit('expand', row.gap.expandAll)"
        >
          Expand all
        </button>
        <button
          v-if="row.gap.expandDown"
          type="button"
          class="btn-secondary px-1.5 py-0.5"
          data-testid="diff-expand-down"
          :disabled="expanding"
          :aria-label="`Expand ${actionLines(row.gap.expandDown)} lines below`"
          @click="emit('expand', row.gap.expandDown)"
        >
          ↓ +{{ actionLines(row.gap.expandDown) }}
        </button>
      </div>

      <!-- Unified: one column, both line numbers, +/− prefixes. The leading
           slot carries the per-line '+' control so the gutters stay fully
           drag-selectable. -->
      <template v-else-if="row.kind === 'line'">
        <div
          class="diff-row flex items-stretch"
          :class="`diff-${row.cell.kind}`"
          :data-line-kind="row.cell.kind"
          :data-old-line="row.cell.oldLine ?? undefined"
          :data-new-line="row.cell.newLine ?? undefined"
        >
          <span class="diff-add-slot shrink-0">
            <button
              v-if="row.addLine !== null"
              type="button"
              class="diff-add h-full w-5 text-accent hover:text-fg"
              :data-testid="`diff-add-${row.addSide}-line-${row.addLine}`"
              :aria-label="`Comment on ${file.path.display} ${row.addSide} line ${row.addLine}`"
              :title="`Comment on ${row.addSide} line ${row.addLine}`"
              @click.stop="addComment(row.addSide, row.addLine)"
            >
              +
            </button>
          </span>
          <button
            v-if="row.cell.oldLine !== null"
            type="button"
            class="diff-num shrink-0 select-none border-r border-line/60 px-1 text-right tabular-nums text-faint hover:bg-subtle focus-visible:bg-subtle"
            :class="{ 'bg-accent/20': inSelection('old', row.cell.oldLine) }"
            data-side="old"
            :data-line="row.cell.oldLine"
            :data-testid="`diff-gutter-old-${row.cell.oldLine}`"
            :aria-label="`Select old line ${row.cell.oldLine}`"
            @pointerdown="beginDrag('old', row.cell.oldLine!, $event)"
          >
            {{ row.cell.oldLine }}
          </button>
          <span v-else class="diff-num shrink-0 select-none px-1 text-right tabular-nums"
            >&nbsp;</span
          >
          <button
            v-if="row.cell.newLine !== null"
            type="button"
            class="diff-num shrink-0 select-none border-r border-line/60 px-1 text-right tabular-nums text-faint hover:bg-subtle focus-visible:bg-subtle"
            :class="{ 'bg-accent/20': inSelection('new', row.cell.newLine) }"
            data-side="new"
            :data-line="row.cell.newLine"
            :data-testid="`diff-gutter-new-${row.cell.newLine}`"
            :aria-label="`Select new line ${row.cell.newLine}`"
            @pointerdown="beginDrag('new', row.cell.newLine!, $event)"
          >
            {{ row.cell.newLine }}
          </button>
          <span v-else class="diff-num shrink-0 select-none px-1 text-right tabular-nums"
            >&nbsp;</span
          >
          <span
            class="diff-sign w-4 shrink-0 select-none text-center"
            :data-sign="signOf(row.cell.kind)"
            >{{ signOf(row.cell.kind) }}</span
          >
          <code class="diff-code min-w-0 flex-1 whitespace-pre pr-2 text-code-fg">
            <span v-for="(segment, si) in row.segments" :key="si" :class="segmentClass(segment)">{{
              segment.text
            }}</span
            ><template v-if="row.segments.length === 0">&nbsp;</template>
          </code>
        </div>
        <DiffRowAttachments
          v-if="attachments.has(index)"
          :composers="attachments.get(index)!.composers"
          :open-threads="attachments.get(index)!.openThreads"
          :folded-threads="attachments.get(index)!.foldedThreads"
          :operator="operator"
          :busy-composer-ids="busyComposerIds"
          :reanchor-thread-id="reanchorThreadId"
          @save-composer="(id, body) => emit('save-composer', id, body)"
          @cancel-composer="(id) => emit('cancel-composer', id)"
          @composer-text="(id, text) => emit('composer-text', id, text)"
          @thread-updated="(review) => emit('thread-updated', review)"
          @thread-close="(threadId) => emit('thread-close', threadId)"
          @thread-reanchor="(threadId) => emit('thread-reanchor', threadId)"
          @unfold="(ids) => emit('unfold', ids)"
        />
      </template>

      <!-- Split: old left, new right, aligned pairs. -->
      <template v-else>
        <div class="diff-row diff-row-split grid grid-cols-2">
          <div
            v-for="{ side, cell } in splitSides(row)"
            :key="side"
            class="flex min-w-0 items-stretch"
            :class="side === 'old' ? 'border-r border-line/60' : ''"
          >
            <span class="diff-add-slot shrink-0">
              <button
                v-if="cell && cell.line !== null"
                type="button"
                class="diff-add h-full w-5 text-accent hover:text-fg"
                :data-testid="`diff-add-${side}-line-${cell.line}`"
                :aria-label="`Comment on ${file.path.display} ${side} line ${cell.line}`"
                :title="`Comment on ${side} line ${cell.line}`"
                @click.stop="addComment(side, cell.line)"
              >
                +
              </button>
            </span>
            <template v-if="cell">
              <button
                type="button"
                class="diff-num shrink-0 select-none border-r border-line/60 px-1 text-right tabular-nums text-faint hover:bg-subtle focus-visible:bg-subtle"
                :class="[`diff-${cell.kind}`, { 'bg-accent/20': inSelection(side, cell.line) }]"
                :data-side="side"
                :data-line="cell.line ?? undefined"
                :data-testid="`diff-gutter-${side}-${cell.line}`"
                :aria-label="`Select ${side} line ${cell.line}`"
                @pointerdown="beginDrag(side, cell.line!, $event)"
              >
                {{ cell.line }}
              </button>
              <code
                class="diff-code min-w-0 flex-1 whitespace-pre pr-2 text-code-fg"
                :class="`diff-${cell.kind}`"
              >
                <span
                  v-for="(segment, si) in cell.segments"
                  :key="si"
                  :class="segmentClass(segment)"
                  >{{ segment.text }}</span
                ><template v-if="cell.segments.length === 0">&nbsp;</template>
              </code>
            </template>
            <template v-else>
              <span class="diff-num diff-empty shrink-0 select-none px-1">&nbsp;</span>
              <code class="diff-code diff-empty min-w-0 flex-1 whitespace-pre">&nbsp;</code>
            </template>
          </div>
        </div>
        <DiffRowAttachments
          v-if="attachments.has(index)"
          :composers="attachments.get(index)!.composers"
          :open-threads="attachments.get(index)!.openThreads"
          :folded-threads="attachments.get(index)!.foldedThreads"
          :operator="operator"
          :busy-composer-ids="busyComposerIds"
          :reanchor-thread-id="reanchorThreadId"
          @save-composer="(id, body) => emit('save-composer', id, body)"
          @cancel-composer="(id) => emit('cancel-composer', id)"
          @composer-text="(id, text) => emit('composer-text', id, text)"
          @thread-updated="(review) => emit('thread-updated', review)"
          @thread-close="(threadId) => emit('thread-close', threadId)"
          @thread-reanchor="(threadId) => emit('thread-reanchor', threadId)"
          @unfold="(ids) => emit('unfold', ids)"
        />
      </template>
    </template>
  </div>
</template>

<style scoped>
/* Row tints: addition/deletion washes over the code background, themed via
   the same custom-property pattern as the --hl-* and word-diff tokens. */
.diff-row {
  background: var(--code);
}
.diff-addition .diff-code,
.diff-addition.diff-code {
  background: var(--diff-row-add-bg);
}
.diff-deletion .diff-code,
.diff-deletion.diff-code {
  background: var(--diff-row-del-bg);
}
.diff-code {
  padding-top: 1px;
  padding-bottom: 1px;
}
.diff-num {
  min-width: 3rem;
  cursor: pointer;
}
.diff-add-slot {
  width: 1.25rem;
}
.diff-row-split .diff-num {
  min-width: 2.75rem;
}
.diff-hunk-header {
  cursor: default;
}
.diff-add {
  cursor: pointer;
  opacity: 0;
}
.diff-row:hover .diff-add,
.diff-add:focus-visible {
  opacity: 1;
}
.diff-empty {
  background: var(--canvas, transparent);
  opacity: 0.6;
}
/* Re-anchor mode makes every gutter read as a pickable target. */
.diff-hunk-table[data-reanchor='true'] .diff-num {
  box-shadow: inset 2px 0 0 var(--accent);
}
</style>
