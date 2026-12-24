<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import InlineConfirm from '../InlineConfirm.vue';

// One independent, unsaved line composer pinned to a line/range anchor.
// Each `+` click or drag-select opens a NEW composer — an already-open one is
// never moved or co-opted — and its text is a local draft, not pending words:
// it is not counted in the tray, not in the submit preview, and not sent by a
// submit (feature spec §7 "Commenting"). Closing one that holds text confirms
// first; typed words are never silently lost.

const props = withDefaults(
  defineProps<{
    /** The file's display path the composer is pinned to. */
    pathDisplay: string;
    /** Which side of the diff the anchor reads (old or new). */
    side: 'old' | 'new';
    startLine: number;
    endLine: number;
    saving?: boolean;
    /** A save error from the parent; the text stays editable for retry. */
    error?: string;
  }>(),
  { saving: false, error: '' },
);

const emit = defineEmits<{
  /** Save the trimmed text as a pending comment on this anchor. */
  save: [body: string];
  /** Close without saving (already confirmed when text was held). */
  cancel: [];
  /** The composer's unsaved-draft state changed (drives the tray's warning). */
  dirtyChange: [dirty: boolean];
}>();

const text = ref('');

const location = computed(() => {
  const range =
    props.startLine === props.endLine
      ? `${props.startLine}`
      : `${props.startLine}–${props.endLine}`;
  return `${props.pathDisplay}:${range} (${props.side})`;
});

const dirty = computed(() => text.value.trim() !== '');
watch(dirty, (next) => emit('dirtyChange', next));
watch(
  () => props.saving,
  (saving, was) => {
    // A successful save unmounts the composer; leaving the dirty flag raised
    // would keep the tray's unsaved-composer warning stuck on.
    if (was && !saving && !props.error) emit('dirtyChange', false);
  },
);

function save() {
  const body = text.value.trim();
  if (!body || props.saving) return;
  emit('save', body);
}
</script>

<template>
  <div
    class="my-1.5 rounded border border-accent/60 bg-subtle/40 p-2 ring-1 ring-accent/30"
    data-testid="review-line-composer"
    @keydown.esc.stop.prevent="!saving && !dirty && emit('cancel')"
  >
    <div class="mb-1.5 flex items-center gap-2">
      <span
        class="inline-flex shrink-0 items-center rounded-full bg-accent px-1.5 py-0.5 text-2xs font-semibold uppercase tracking-wide text-accent-fg"
      >
        New comment
      </span>
      <span class="min-w-0 flex-1 truncate font-mono text-2xs text-muted" :title="location">
        {{ location }}
      </span>
    </div>
    <textarea
      v-model="text"
      rows="3"
      class="w-full resize-y rounded border border-line bg-input p-1.5 text-xs text-fg outline-none focus:border-accent"
      data-testid="review-composer-textarea"
      aria-label="Comment body"
      @keydown.ctrl.enter.prevent="save"
      @keydown.meta.enter.prevent="save"
    ></textarea>
    <div class="mt-1.5 flex flex-wrap items-center gap-1.5">
      <button
        type="button"
        class="btn-primary px-2 py-1 text-2xs"
        data-testid="review-composer-save"
        :disabled="saving || !dirty"
        @click.stop="save"
      >
        {{ saving ? 'Saving…' : 'Save' }}
      </button>
      <InlineConfirm
        v-if="dirty"
        label="Close"
        message="Discard the unsaved comment text?"
        confirm-label="Discard"
        danger
        data-testid="review-composer-cancel"
        @confirm="emit('cancel')"
      />
      <button
        v-else
        type="button"
        class="btn-secondary px-2 py-1 text-2xs"
        data-testid="review-composer-cancel"
        :disabled="saving"
        @click.stop="emit('cancel')"
      >
        Close
      </button>
      <span class="text-2xs text-faint">Ctrl/⌘ Enter saves</span>
    </div>
    <p
      v-if="error"
      class="mt-2 rounded bg-block-soft px-2 py-1 text-2xs text-block"
      role="alert"
      data-testid="review-composer-error"
    >
      {{ error }}
    </p>
  </div>
</template>
