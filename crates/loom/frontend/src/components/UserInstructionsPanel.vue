<script setup lang="ts">
import { ref, computed, defineAsyncComponent, onMounted, useId } from 'vue';
import { getUserInstructions, setUserInstructions } from '../api';
import type { UserInstructionsView } from '../types';
import { utf8ByteLength, byteBudgetState } from '../lib/userInstructions';
import ConfirmDialog from './ConfirmDialog.vue';

const MarkdownView = defineAsyncComponent(() => import('./MarkdownView.vue'));

// Settings → Personal → Instructions: the signed-in user's personal markdown,
// injected into their interactive sessions and delegated children at start,
// handoff, and after compaction. Self-contained like the other settings
// panels — it talks to the preferences.instructions operations directly rather
// than routing through the deployment settings drafts.

const inputId = useId();
const stored = ref('');
const updatedAt = ref<string | null>(null);
const maxBytes = ref(0);
const draft = ref('');
const mode = ref<'edit' | 'preview'>('edit');
const busy = ref(false);
const loaded = ref(false);
const loadOk = ref(false);
const confirmClearOpen = ref(false);
const error = ref('');
const notice = ref('');

const bytes = computed(() => utf8ByteLength(draft.value));
const budget = computed(() => byteBudgetState(bytes.value, maxBytes.value));
const dirty = computed(() => draft.value.trim() !== stored.value);
const canSave = computed(
  () => loaded.value && loadOk.value && !busy.value && dirty.value && budget.value !== 'over',
);
const canClear = computed(
  () => loaded.value && loadOk.value && !busy.value && Boolean(stored.value),
);

const byteLabel = computed(
  () => `${bytes.value.toLocaleString('en-US')} / ${maxBytes.value.toLocaleString('en-US')} bytes`,
);

function adopt(view: UserInstructionsView, syncDraft: boolean) {
  stored.value = view.instructions;
  updatedAt.value = view.updated_at ?? null;
  maxBytes.value = view.max_bytes;
  if (syncDraft) draft.value = view.instructions;
}

async function load() {
  busy.value = true;
  error.value = '';
  try {
    adopt(await getUserInstructions(), true);
    loadOk.value = true;
  } catch (e) {
    loadOk.value = false;
    error.value = (e as Error).message;
  } finally {
    loaded.value = true;
    busy.value = false;
  }
}

async function save() {
  if (!canSave.value) return;
  const sent = draft.value;
  busy.value = true;
  error.value = '';
  notice.value = '';
  try {
    const view = await setUserInstructions(sent);
    adopt(view, draft.value === sent);
    notice.value = view.instructions ? 'Saved your instructions.' : 'Cleared your instructions.';
  } catch (e) {
    error.value = (e as Error).message;
  } finally {
    busy.value = false;
  }
}

function requestClear() {
  if (!canClear.value) return;
  if (dirty.value) {
    confirmClearOpen.value = true;
    return;
  }
  void clearAll();
}

async function clearAll() {
  if (!canClear.value) return;
  busy.value = true;
  error.value = '';
  notice.value = '';
  try {
    adopt(await setUserInstructions(''), true);
    confirmClearOpen.value = false;
    mode.value = 'edit';
    notice.value = 'Cleared your instructions.';
  } catch (e) {
    error.value = (e as Error).message;
  } finally {
    busy.value = false;
  }
}

function onInput() {
  if (notice.value) notice.value = '';
}

// Keep relative links inside Settings preview from pushing a session route and
// discarding an unsaved draft; external http(s)/mailto links still open normally.
function guardPreviewLinks(event: MouseEvent) {
  const target = event.target as HTMLElement | null;
  const anchor = target?.closest('a[href]') as HTMLAnchorElement | null;
  if (!anchor) return;
  const href = anchor.getAttribute('href') ?? '';
  if (!/^(https?:|mailto:|#)/i.test(href)) {
    event.preventDefault();
    event.stopPropagation();
  }
}

onMounted(load);
</script>

<template>
  <div class="space-y-4" data-testid="user-instructions-panel">
    <p v-if="notice" class="text-xs text-accent">{{ notice }}</p>
    <div v-if="error" class="flex items-center gap-2 text-xs text-block">
      <span>{{ error }}</span>
      <button
        v-if="loaded && !loadOk"
        type="button"
        data-testid="user-instructions-retry"
        class="rounded border border-line bg-input px-2 py-0.5 text-fg hover:bg-subtle"
        :disabled="busy"
        @click="load"
      >
        Retry
      </button>
    </div>

    <section class="overflow-hidden rounded-md border border-line bg-surface">
      <div class="flex items-center justify-between border-b border-line px-3 py-2">
        <h3 class="text-sm font-medium">Personal instructions</h3>
        <div
          role="group"
          aria-label="Editor mode"
          class="flex items-center overflow-hidden rounded border border-line"
        >
          <button
            v-for="option in ['edit', 'preview'] as const"
            :key="option"
            type="button"
            :data-testid="`user-instructions-mode-${option}`"
            :aria-pressed="mode === option"
            class="px-2.5 py-1 text-xs capitalize"
            :class="
              mode === option
                ? 'bg-accent text-accent-fg'
                : 'bg-input text-muted hover:bg-subtle hover:text-fg'
            "
            @click="mode = option"
          >
            {{ option }}
          </button>
        </div>
      </div>

      <div class="p-3">
        <p class="mb-2 text-xs text-muted">
          Applies to your interactive sessions and delegated sub-sessions across all repositories
          and profiles. Skipped for GitHub, Slack, automation, and restricted profiles. Do not put
          secrets here.
        </p>

        <label class="sr-only" :for="inputId">Personal instructions</label>
        <textarea
          v-if="mode === 'edit'"
          :id="inputId"
          v-model="draft"
          rows="14"
          :disabled="!loadOk"
          data-testid="user-instructions-input"
          placeholder="Personal preferences for your agents — pull request style, commit conventions, review habits…"
          class="w-full resize-y rounded bg-input px-2 py-1.5 font-mono text-sm outline-none ring-accent focus:ring-1 disabled:opacity-50"
          @input="onInput"
        />
        <div
          v-else
          class="h-96 overflow-hidden rounded ring-1 ring-line"
          @click.capture="guardPreviewLinks"
        >
          <MarkdownView id="" path="" :source="draft" />
        </div>

        <div v-if="loadOk" class="mt-1 flex items-center gap-2">
          <span
            data-testid="user-instructions-byte-count"
            class="font-mono text-2xs tabular-nums"
            :class="{
              'text-block': budget === 'over',
              'text-attn': budget === 'near',
              'text-faint': budget === 'ok',
            }"
          >
            {{ byteLabel }}
          </span>
          <span v-if="budget === 'over'" class="text-2xs text-block">
            Over the limit — trim the draft before saving.
          </span>
        </div>
      </div>

      <div class="flex flex-wrap items-center gap-2 border-t border-line px-3 py-2">
        <button
          class="btn-primary px-3 py-1.5 text-xs disabled:opacity-50"
          data-testid="user-instructions-save"
          :disabled="!canSave"
          @click="save"
        >
          Save
        </button>
        <button
          class="btn-secondary px-3 py-1.5 text-xs disabled:opacity-50"
          data-testid="user-instructions-clear"
          :disabled="!canClear"
          title="Clear your stored instructions"
          @click="requestClear"
        >
          Clear
        </button>
        <span v-if="dirty && loadOk" class="text-2xs text-faint"
          >Unsaved changes — applies to new sessions, handoffs, and future compactions.</span
        >
        <span
          v-else-if="updatedAt && loadOk"
          data-testid="user-instructions-updated-at"
          class="text-2xs text-faint"
          >Saved {{ new Date(updatedAt).toLocaleString() }}</span
        >
      </div>
    </section>

    <ConfirmDialog
      :open="confirmClearOpen"
      title="Clear personal instructions?"
      description="This removes your stored instructions and discards your unsaved edits."
      confirm-label="Clear instructions"
      :busy="busy"
      :error="confirmClearOpen ? error : ''"
      danger
      @confirm="clearAll"
      @cancel="
        confirmClearOpen = false;
        error = '';
      "
    />
  </div>
</template>
