<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import {
  buildDiffTree,
  type DiffTreeDirectory,
  type DiffTreeFile,
  type DiffTreeNode,
} from '../../lib/diffTree';
import type { ChangeFile } from '../../types';

// The rail: the change set's files as a navigable tree (built by
// `diffTree.ts`, with single-child directory compaction), each row carrying
// its +N −M counts, the generated marker, and this reviewer's pending-comment
// count. The panel owns the active-file highlight (scroll spy) and mounting;
// clicking a file here expands its card and scrolls to it (feature spec §7
// "Rail").

const props = defineProps<{
  files: ChangeFile[];
  /** path bytes → the file's pending-comment count. */
  pendingCounts: Record<string, number>;
  /** The file whose card is currently under the viewport's top edge. */
  activePath: string;
}>();

const emit = defineEmits<{ select: [pathBytes: string] }>();

const tree = computed(() => buildDiffTree(props.files, props.pendingCounts));

const collapsedDirs = ref<ReadonlySet<string>>(new Set());
function toggleDir(path: string) {
  const next = new Set(collapsedDirs.value);
  if (next.has(path)) next.delete(path);
  else next.add(path);
  collapsedDirs.value = next;
}

type RailRow =
  | { key: string; depth: number; type: 'dir'; node: DiffTreeDirectory }
  | { key: string; depth: number; type: 'file'; node: DiffTreeFile };

const rows = computed<RailRow[]>(() => {
  const out: RailRow[] = [];
  const walk = (nodes: DiffTreeNode[], depth: number) => {
    for (const node of nodes) {
      if (node.type === 'dir') {
        out.push({ key: `d:${node.path}`, depth, type: 'dir', node });
        if (!collapsedDirs.value.has(node.path)) {
          walk(node.children, depth + 1);
        }
      } else {
        out.push({ key: `f:${node.pathBytes}`, depth, type: 'file', node });
      }
    }
  };
  walk(tree.value, 0);
  return out;
});

const railEl = ref<HTMLElement | null>(null);

// Keep the highlighted file visible in the rail without stealing the
// operator's own rail scroll: `nearest` only scrolls when it must.
watch(
  () => props.activePath,
  (path) => {
    if (!path || !railEl.value) return;
    railEl.value
      .querySelector(`[data-rail-file="${CSS.escape(path)}"]`)
      ?.scrollIntoView({ block: 'nearest' });
  },
);
</script>

<template>
  <nav
    ref="railEl"
    class="flex h-full min-h-0 w-full flex-col overflow-hidden text-xs"
    aria-label="Changed files"
    data-testid="diff-file-rail"
  >
    <div class="flex-1 overflow-y-auto">
      <button
        v-for="row in rows"
        :key="row.key"
        type="button"
        class="flex w-full items-center gap-1.5 rounded px-1.5 py-1 text-left hover:bg-subtle focus-visible:bg-subtle"
        :style="{ paddingLeft: `${0.375 + row.depth * 0.75}rem` }"
        :class="
          row.type === 'file' && row.node.pathBytes === activePath
            ? 'bg-subtle text-fg'
            : 'text-muted'
        "
        :data-testid="row.type === 'file' ? `diff-rail-file` : `diff-rail-dir`"
        :data-rail-file="row.type === 'file' ? row.node.pathBytes : undefined"
        :data-rail-path="row.node.path"
        :aria-current="
          row.type === 'file' && row.node.pathBytes === activePath ? 'true' : undefined
        "
        :aria-expanded="row.type === 'dir' ? !collapsedDirs.has(row.node.path) : undefined"
        :title="row.node.path"
        @click="row.type === 'dir' ? toggleDir(row.node.path) : emit('select', row.node.pathBytes)"
      >
        <span v-if="row.type === 'dir'" class="w-3 shrink-0 text-faint">
          {{ collapsedDirs.has(row.node.path) ? '▸' : '▾' }}
        </span>
        <span v-else class="w-3 shrink-0 text-faint">·</span>
        <span class="min-w-0 flex-1 truncate font-mono">
          {{ row.node.name }}<span v-if="row.type === 'dir'" class="text-faint">/</span>
        </span>
        <span
          v-if="row.type === 'file' && row.node.generated"
          class="shrink-0 text-2xs text-faint"
          title="Generated file — starts collapsed"
        >
          gen
        </span>
        <span
          v-if="row.type === 'file' && row.node.pendingCount > 0"
          class="shrink-0 rounded-full bg-accent px-1.5 text-2xs font-semibold tabular-nums text-accent-fg"
          :data-testid="`diff-rail-pending-${row.node.pathBytes}`"
          :aria-label="`${row.node.pendingCount} pending comments`"
        >
          {{ row.node.pendingCount }}
        </span>
        <span
          v-if="row.type === 'file' && row.node.additions === null && row.node.deletions === null"
          class="shrink-0 font-mono text-2xs tabular-nums text-faint"
          title="Binary or otherwise uncountable content"
        >
          binary
        </span>
        <span v-else class="shrink-0 font-mono text-2xs tabular-nums text-faint">
          +{{ row.node.additions ?? '–' }} −{{ row.node.deletions ?? '–' }}
        </span>
      </button>
    </div>
  </nav>
</template>
