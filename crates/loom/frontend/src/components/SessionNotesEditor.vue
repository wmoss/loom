<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, watch } from 'vue';
import { saveSessionNotes } from '../api';
import { useDismissablePopover } from '../lib/dismissablePopover';

// The session's notes affordance: one icon that opens a small overlay for the
// user-authored memo. Edits autosave — debounced while typing, flushed on
// close — so there is no save button to forget; only an all-blank draft
// clears the memo. The host reloads on `saved`.
const props = defineProps<{
  sessionId: string;
  notes: string;
  /** Which screen edge the overlay grows away from. */
  align?: 'left' | 'right';
}>();
const emit = defineEmits<{ saved: [] }>();

const root = ref<HTMLElement | null>(null);
const trigger = ref<HTMLButtonElement | null>(null);
const open = ref(false);
const draft = ref('');
const busy = ref(false);
const error = ref('');
// The memo as last persisted — the autosave baseline, seeded at open.
let saved = '';
let timer: number | undefined;
let flushing = false;

function toggle() {
  if (open.value) {
    void close(true);
    return;
  }
  draft.value = props.notes;
  saved = props.notes;
  error.value = '';
  open.value = true;
}

async function close(focusTrigger = false): Promise<boolean> {
  if (!open.value) return false;
  const failed = await flush();
  // Keep the overlay open on a failed save so the error stays visible.
  if (failed) return false;
  open.value = false;
  if (focusTrigger) void nextTick(() => trigger.value?.focus());
  return true;
}

// Persist the draft; keystrokes landing mid-save queue behind the in-flight
// request instead of being dropped. The memo is stored verbatim — only an
// entirely blank draft clears it. Returns whether the flush failed.
async function flush(): Promise<boolean> {
  if (flushing) return false;
  flushing = true;
  error.value = '';
  try {
    for (;;) {
      const notes = draft.value.trim() ? draft.value : '';
      if (notes === saved) break;
      busy.value = true;
      await saveSessionNotes(props.sessionId, notes);
      saved = notes;
      emit('saved');
    }
    return false;
  } catch (cause) {
    error.value = (cause as Error).message;
    return true;
  } finally {
    busy.value = false;
    flushing = false;
  }
}

watch(draft, () => {
  if (draft.value === saved) return;
  window.clearTimeout(timer);
  timer = window.setTimeout(() => void flush(), 600);
});
onBeforeUnmount(() => {
  window.clearTimeout(timer);
  void flush();
});

const statusLine = computed(() => {
  if (busy.value) return 'Saving…';
  return draft.value === saved ? 'Saved' : '';
});

useDismissablePopover({
  open,
  root: () => root.value,
  close: () => void close(),
});
</script>

<template>
  <div ref="root" class="relative shrink-0" @keydown.esc.stop.prevent="close(true)">
    <button
      ref="trigger"
      type="button"
      class="min-h-7 rounded px-1 text-xs text-faint hover:bg-subtle hover:text-fg"
      data-testid="session-notes-edit"
      :aria-expanded="open"
      :title="notes ? 'Edit session notes' : 'Add session notes'"
      aria-label="Session notes"
      @click="toggle"
    >
      <svg
        width="14"
        height="14"
        viewBox="0 0 24 24"
        fill="none"
        stroke="currentColor"
        stroke-width="2"
        stroke-linecap="round"
        stroke-linejoin="round"
        aria-hidden="true"
      >
        <path d="M16 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h9l7-7V5a2 2 0 0 0-2-2z" />
        <path d="M14 21v-5a2 2 0 0 1 2-2h5" />
      </svg>
    </button>
    <div
      v-if="open"
      class="absolute top-full z-40 mt-1 w-[min(20rem,calc(100vw-2rem))] rounded border border-line bg-surface p-3 shadow-lg"
      :class="align === 'right' ? 'right-0' : 'left-0'"
      data-testid="session-notes-popover"
    >
      <label class="block text-2xs text-muted">
        Operator memo
        <textarea
          v-model="draft"
          rows="5"
          class="mt-1 block w-full resize-y rounded bg-input px-2 py-1.5 text-xs text-fg"
        />
      </label>
      <p v-if="error" class="mt-2 text-xs text-block" role="alert">{{ error }}</p>
      <p v-else-if="statusLine" class="mt-2 text-2xs text-faint" role="status">
        {{ statusLine }}
      </p>
    </div>
  </div>
</template>
