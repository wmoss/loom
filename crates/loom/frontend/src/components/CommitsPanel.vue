<script setup lang="ts">
import { computed, onActivated, onBeforeUnmount, onDeactivated, onMounted, ref, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { getSessionCommits } from '../api';
import { timeAgo } from '../lib/time';
import { openSessionEvents, type SessionEventsHandle } from '../lib/sessionEvents';
import type { CommitsView } from '../types';

// The Commits tab: the session's branch commits over its merge-base — subject,
// short sha, author, relative age, the full message unfolding on request, a
// bounded-listing notice, and each commit's Review button deep-linking the
// Code Review tab scoped to that commit's own changes (feature spec §9).
// Fresh like every review surface: the multiplexed session stream with a
// coalesced refresh, SSE reconnect, tab return, and window focus.

const props = defineProps<{ id: string; active: boolean }>();

const router = useRouter();
const route = useRoute();

const commits = ref<CommitsView | null>(null);
const loading = ref(false);
const error = ref('');
const expandedShas = ref<ReadonlySet<string>>(new Set());

const baseProblem = computed(() => {
  const base = commits.value?.base;
  if (!base || base.state !== 'unavailable') return '';
  const reasons: Record<string, string> = {
    unborn_head: 'this worktree has no commits yet',
    missing_base: `no local or remote-tracking ref resolves the base ${base.reference}`,
    no_merge_base: `this branch shares no history with ${base.reference}`,
  };
  return `Commits unavailable: ${reasons[base.reason] ?? base.reason}.`;
});

async function load() {
  if (!props.active) return;
  loading.value = true;
  try {
    const view = await getSessionCommits(props.id);
    commits.value = view;
    error.value = '';
  } catch (cause) {
    error.value = (cause as Error).message;
  } finally {
    loading.value = false;
  }
}

function toggleExpand(sha: string) {
  const next = new Set(expandedShas.value);
  if (next.has(sha)) next.delete(sha);
  else next.add(sha);
  expandedShas.value = next;
}

/** Review this commit's own changes: the Code Review tab scoped to it. */
function reviewCommit(sha: string) {
  void router.push({
    path: `/s/${props.id}/review`,
    query: { ...route.query, scope: `commit:${sha}` },
  });
}

// --- Live freshness ------------------------------------------------------------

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
    void load();
  }, COALESCE_MS);
}

function openStream() {
  events = openSessionEvents(props.id);
  for (const kind of REFRESH_KINDS) events.on(kind, scheduleRefresh);
  events.onOpen(() => void load());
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
  if (props.active) void load();
}

onMounted(() => {
  openStream();
  void load();
  window.addEventListener('focus', onWindowFocus);
});
onActivated(() => {
  // A kept-alive return re-snapshots; the initial mount already loaded and
  // opened the stream (onActivated fires on that first mount too).
  if (events) return;
  openStream();
  void load();
});
// A warm v-show tab flip back to the Commits pane re-snapshots too: the
// branch moved while the surface was hidden (feature spec §10).
watch(
  () => props.active,
  (active) => {
    if (active) void load();
  },
);
onDeactivated(closeStream);
onBeforeUnmount(() => {
  closeStream();
  window.removeEventListener('focus', onWindowFocus);
});
</script>

<template>
  <section
    class="flex h-full min-h-0 flex-col overflow-hidden"
    aria-label="Branch commits"
    data-testid="commits-panel"
  >
    <header class="flex flex-wrap items-center gap-2 border-b border-line px-3 py-2">
      <div class="min-w-0 flex-1">
        <h2 class="text-sm font-semibold text-fg">Commits</h2>
        <p
          v-if="commits?.base.state === 'available'"
          class="truncate font-mono text-2xs text-faint"
        >
          over merge-base {{ commits.base.reference }} ·
          {{ commits.base.oid.slice(0, 10) }}
        </p>
      </div>
      <span v-if="commits" class="text-xs text-muted">
        {{ commits.total_count }} commit{{ commits.total_count === 1 ? '' : 's' }}
      </span>
      <button
        type="button"
        class="btn-secondary px-2 py-1 text-xs"
        data-testid="commits-refresh"
        @click="load"
      >
        Refresh
      </button>
    </header>

    <div class="min-h-0 flex-1 overflow-y-auto">
      <p v-if="error" class="m-3 rounded bg-block-soft p-2 text-xs text-block" role="alert">
        {{ error }}
      </p>
      <p v-else-if="baseProblem" class="m-3 rounded border border-line p-3 text-sm text-muted">
        {{ baseProblem }}
      </p>
      <p v-else-if="loading && !commits" class="p-3 text-sm text-muted">Loading commits…</p>
      <p v-else-if="commits && commits.commits.length === 0" class="p-3 text-sm text-muted">
        No commits over the merge-base yet.
      </p>
      <template v-if="commits">
        <p
          v-if="commits.truncated"
          class="m-3 rounded bg-block-soft p-2 text-xs text-block"
          role="status"
          data-testid="commits-truncated-notice"
        >
          Showing the newest {{ commits.commits.length }} of {{ commits.total_count }} commits.
        </p>
        <article
          v-for="commit in commits.commits"
          :key="commit.sha"
          class="border-b border-line"
          :data-testid="`commit-row-${commit.short_sha}`"
        >
          <button
            type="button"
            class="flex w-full flex-wrap items-baseline gap-x-2 gap-y-1 px-3 py-2 text-left hover:bg-subtle focus-visible:bg-subtle"
            :aria-expanded="expandedShas.has(commit.sha)"
            :data-testid="`commit-expand-${commit.short_sha}`"
            @click="toggleExpand(commit.sha)"
          >
            <span class="min-w-0 flex-1 truncate text-xs text-fg">{{ commit.subject }}</span>
            <span class="font-mono text-2xs text-accent">{{ commit.short_sha }}</span>
            <span class="text-2xs text-muted">{{ commit.author_name }}</span>
            <span class="text-2xs text-faint" :title="commit.authored_at">{{
              timeAgo(commit.authored_at)
            }}</span>
          </button>
          <div v-if="expandedShas.has(commit.sha)" class="px-3 pb-2">
            <pre
              v-if="commit.body.trim() !== ''"
              class="whitespace-pre-wrap rounded border border-line bg-input p-2 text-2xs text-fg"
              :data-testid="`commit-body-${commit.short_sha}`"
              >{{ commit.body }}</pre>
            <p v-else class="text-2xs text-faint">No further commit message.</p>
            <button
              type="button"
              class="btn-primary mt-2 px-2.5 py-1 text-2xs"
              :data-testid="`commit-review-${commit.short_sha}`"
              @click.stop="reviewCommit(commit.sha)"
            >
              Review this commit
            </button>
          </div>
        </article>
      </template>
    </div>
  </section>
</template>
