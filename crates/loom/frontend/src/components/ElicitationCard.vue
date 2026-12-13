<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue';
import { answerElicitation } from '../api';
import { localTime } from '../lib/time';
import {
  elicitationContent,
  formatElicitationAnswer,
  parseElicitationFields,
  serverFieldErrors,
  validateElicitationForm,
  type ElicitationField,
} from '../lib/elicitation';
import type { ElicitationPayload } from '../types';

// One inline answerable card for an ACP form elicitation (`elicitation/create`).
// Open, it renders the agent's question as plain text plus the schema-derived
// form; settled, it collapses to a one-line receipt. The amber question
// treatment (left rule + soft wash) follows `.acp-perm` so the two interactive
// cards read as one family.
const props = defineProps<{
  elicitation: ElicitationPayload;
  session: string;
}>();

const fields = computed(() => parseElicitationFields(props.elicitation.requested_schema));
const open = computed(() => props.elicitation.outcome === null);
const hasUnsupported = computed(() => fields.value.some((field) => field.kind === 'unsupported'));
const unsupportedRequired = computed(() =>
  fields.value.some((field) => field.kind === 'unsupported' && field.required),
);

// The operator's draft: strings from text inputs, booleans from checkboxes,
// arrays from the multi-select — seeded from the schema's declared default
// when it has one. Kept across a failed submission so nothing typed is ever
// lost; cleared only when the settled block arrives.
const draft = reactive<Record<string, unknown>>({});
for (const field of fields.value) {
  draft[field.key] =
    field.default ?? (field.kind === 'checkbox' ? false : field.kind === 'multiselect' ? [] : '');
}

const touched = ref(false);
const busy = ref(false);
const error = ref('');
const serverErrors = ref<Record<string, string>>({});

// Local validation stays silent until the operator first submits — red
// "required" alerts on a fresh card are noise, not feedback — while
// server-side rejections always show: they are about the last submit.
const errors = computed(() => {
  const local = touched.value ? validateElicitationForm(fields.value, draft) : {};
  return { ...local, ...serverErrors.value };
});

const maySubmit = computed(() => {
  // An unsupported optional field submits fine left empty; a required one
  // never can — matching the server's validator and the banner copy.
  if (busy.value || unsupportedRequired.value) return false;
  if (!touched.value) return true;
  return Object.keys(errors.value).length === 0;
});

watch(
  () => props.elicitation,
  () => {
    serverErrors.value = {};
    error.value = '';
  },
);

function inputType(field: ElicitationField): string {
  if (field.kind === 'integer' || field.kind === 'number') {
    return 'number';
  }
  switch (field.format) {
    case 'email':
      return 'email';
    case 'uri':
      return 'url';
    case 'date':
      return 'date';
    case 'date-time':
      return 'datetime-local';
    default:
      return 'text';
  }
}

function inputStep(field: ElicitationField): string {
  if (field.kind === 'integer') return '1';
  return 'any';
}

function numberValue(field: ElicitationField): string {
  const value = draft[field.key];
  return value === undefined || value === null || value === '' ? '' : String(value);
}

function onNumber(field: ElicitationField, event: Event) {
  const value = (event.target as HTMLInputElement).value;
  draft[field.key] = value === '' ? '' : Number(value);
}

function toggleMulti(field: ElicitationField, value: string, checked: boolean) {
  const current = Array.isArray(draft[field.key]) ? [...(draft[field.key] as string[])] : [];
  const next = checked ? [...current, value] : current.filter((entry) => entry !== value);
  draft[field.key] = next;
}

function clearError(key: string) {
  if (serverErrors.value[key]) {
    const next = { ...serverErrors.value };
    delete next[key];
    serverErrors.value = next;
  }
}

async function answer(action: 'accept' | 'decline' | 'cancel') {
  if (busy.value) return;
  if (action === 'accept') {
    touched.value = true;
    const invalid = validateElicitationForm(fields.value, draft);
    if (Object.keys(invalid).length > 0) return;
  }
  busy.value = true;
  error.value = '';
  serverErrors.value = {};
  try {
    await answerElicitation(
      props.session,
      props.elicitation.request_id,
      action,
      action === 'accept' ? elicitationContent(fields.value, draft) : undefined,
    );
    // The resolved block arrives over SSE and collapses the card; keep the
    // draft until then so a re-render never flashes an empty form.
  } catch (e) {
    const fieldErrors = serverFieldErrors(fields.value, e);
    if (fieldErrors) {
      serverErrors.value = fieldErrors;
    } else {
      error.value = e instanceof Error && e.message ? e.message : 'Answering the question failed.';
    }
    // The draft survives: the operator can fix the flagged fields and retry.
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <div class="acp-elicitation" :data-testid="'acp-elicitation'" :class="{ resolved: !open }">
    <div class="acp-elicitation-label">Question</div>
    <!-- The prompt renders as plain text: form-mode elicitations must never
         auto-link URLs. -->
    <p class="acp-elicitation-message">{{ elicitation.message }}</p>

    <div
      v-if="!open && elicitation.outcome"
      class="acp-elicitation-receipt"
      data-testid="acp-elicitation-receipt"
    >
      <span class="acp-elicitation-answer">{{ formatElicitationAnswer(elicitation) }}</span>
      <span class="acp-elicitation-byline">
        — {{ elicitation.outcome.automatic ? 'loom' : elicitation.outcome.by }} ·
        {{ localTime(elicitation.outcome.at) }}
      </span>
    </div>

    <template v-else>
      <p
        v-if="hasUnsupported"
        class="acp-elicitation-unsupported"
        data-testid="acp-elicitation-unsupported"
      >
        This question includes fields this client cannot render. Decline the question or dismiss
        it{{
          unsupportedRequired ? ' — one of them is required, so it cannot be submitted here' : ''
        }}.
      </p>

      <form
        class="acp-elicitation-form"
        data-testid="acp-elicitation-form"
        novalidate
        @submit.prevent="answer('accept')"
      >
        <template v-for="field in fields" :key="field.key">
          <!-- Unsupported fields explain themselves; no control renders. -->
          <p v-if="field.kind === 'unsupported'" class="acp-elicitation-field-error">
            {{ field.label }}: not supported by this client.
          </p>

          <label v-else-if="field.kind === 'checkbox'" class="acp-elicitation-check">
            <input
              v-model="draft[field.key]"
              type="checkbox"
              :data-testid="`acp-elicitation-field-${field.key}`"
              @change="clearError(field.key)"
            />
            <span>
              {{ field.label }}
              <em v-if="field.required" class="acp-elicitation-required" title="Required">*</em>
            </span>
            <small v-if="field.description">{{ field.description }}</small>
          </label>

          <fieldset
            v-else-if="field.kind === 'radio'"
            class="acp-elicitation-fieldset"
            :data-testid="`acp-elicitation-field-${field.key}`"
          >
            <legend>
              {{ field.label }}
              <em v-if="field.required" class="acp-elicitation-required" title="Required">*</em>
            </legend>
            <label
              v-for="option in field.options"
              :key="option.value"
              class="acp-elicitation-radio"
            >
              <input
                v-model="draft[field.key]"
                type="radio"
                :name="`elicit-${elicitation.request_id}-${field.key}`"
                :value="option.value"
                @change="clearError(field.key)"
              />
              <span>{{ option.label }}</span>
            </label>
            <small v-if="field.description">{{ field.description }}</small>
          </fieldset>

          <label v-else-if="field.kind === 'select'" class="acp-elicitation-field">
            <span>
              {{ field.label }}
              <em v-if="field.required" class="acp-elicitation-required" title="Required">*</em>
            </span>
            <select
              v-model="draft[field.key]"
              :data-testid="`acp-elicitation-field-${field.key}`"
              @change="clearError(field.key)"
            >
              <!-- An optional select can be cleared back to the placeholder;
                   a required one cannot be emptied again. -->
              <option value="" :disabled="field.required">Choose…</option>
              <option v-for="option in field.options" :key="option.value" :value="option.value">
                {{ option.label }}
              </option>
            </select>
            <small v-if="field.description">{{ field.description }}</small>
          </label>

          <fieldset
            v-else-if="field.kind === 'multiselect'"
            class="acp-elicitation-fieldset"
            :data-testid="`acp-elicitation-field-${field.key}`"
          >
            <legend>
              {{ field.label }}
              <em v-if="field.required" class="acp-elicitation-required" title="Required">*</em>
              <small v-if="field.minItems !== undefined || field.maxItems !== undefined">
                (choose
                {{ field.minItems ?? 0 }}–{{ field.maxItems ?? 'any' }})
              </small>
            </legend>
            <label
              v-for="option in field.options"
              :key="option.value"
              class="acp-elicitation-check"
            >
              <input
                type="checkbox"
                :checked="(draft[field.key] as string[]).includes(option.value)"
                @change="
                  toggleMulti(field, option.value, ($event.target as HTMLInputElement).checked);
                  clearError(field.key);
                "
              />
              <span>{{ option.label }}</span>
            </label>
          </fieldset>

          <label v-else class="acp-elicitation-field">
            <span>
              {{ field.label }}
              <em v-if="field.required" class="acp-elicitation-required" title="Required">*</em>
            </span>
            <input
              :value="
                field.kind === 'integer' || field.kind === 'number'
                  ? numberValue(field)
                  : (draft[field.key] as string)
              "
              :type="inputType(field)"
              :step="inputStep(field)"
              :min="field.kind === 'integer' || field.kind === 'number' ? field.minimum : undefined"
              :max="field.kind === 'integer' || field.kind === 'number' ? field.maximum : undefined"
              :data-testid="`acp-elicitation-field-${field.key}`"
              :aria-describedby="errors[field.key] ? `elicit-error-${field.key}` : undefined"
              @input="
                field.kind === 'integer' || field.kind === 'number'
                  ? onNumber(field, $event)
                  : (draft[field.key] = ($event.target as HTMLInputElement).value)
              "
              @change="clearError(field.key)"
            />
            <small v-if="field.description">{{ field.description }}</small>
          </label>

          <p
            v-if="errors[field.key]"
            :id="`elicit-error-${field.key}`"
            class="acp-elicitation-field-error"
            role="alert"
          >
            {{ errors[field.key] }}
          </p>
        </template>

        <p
          v-if="error"
          class="acp-elicitation-field-error"
          role="alert"
          data-testid="acp-elicitation-error"
        >
          {{ error }}
        </p>

        <div class="acp-elicitation-actions">
          <button
            type="submit"
            class="btn-primary px-2.5 py-1 text-xs"
            :disabled="busy || !maySubmit"
            data-testid="acp-elicitation-submit"
            title="Answer the question with the values above"
          >
            Submit
          </button>
          <button
            type="button"
            class="btn-secondary px-2.5 py-1 text-xs"
            :disabled="busy"
            data-testid="acp-elicitation-decline"
            @click="answer('decline')"
          >
            Decline
          </button>
          <button
            type="button"
            class="btn-secondary px-2.5 py-1 text-xs"
            :disabled="busy"
            data-testid="acp-elicitation-dismiss"
            @click="answer('cancel')"
          >
            Dismiss
          </button>
        </div>
      </form>
    </template>
  </div>
</template>

<style scoped>
.acp-elicitation {
  margin-top: 0.85rem;
  max-width: 46rem;
  border: 1px solid var(--line);
  border-left: 2px solid var(--attn-line);
  border-radius: 0.375rem;
  background: var(--attn-soft);
  padding: 0.65rem 0.8rem;
}
.acp-elicitation.resolved {
  border-left-color: var(--line);
  background: transparent;
}
.acp-elicitation-label {
  font-family: var(--font-sans);
  font-size: 0.6875rem;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.09em;
  color: var(--attn);
}
.acp-elicitation-message {
  margin-top: 0.3rem;
  font-family: var(--font-serif);
  font-size: 0.9375rem;
  color: var(--fg);
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}
.acp-elicitation-receipt {
  margin-top: 0.4rem;
  font-family: var(--font-sans);
  font-size: 0.75rem;
  color: var(--muted);
}
.acp-elicitation-answer {
  color: var(--fg);
}
.acp-elicitation-byline {
  margin-left: 0.25rem;
}
.acp-elicitation-form {
  margin-top: 0.6rem;
  display: flex;
  flex-direction: column;
  gap: 0.5rem;
}
.acp-elicitation-field {
  display: flex;
  flex-direction: column;
  gap: 0.2rem;
  font-family: var(--font-sans);
  font-size: 0.75rem;
  color: var(--fg);
  max-width: 24rem;
}
.acp-elicitation-field > span:first-child {
  font-weight: 600;
}
.acp-elicitation-field small,
.acp-elicitation-fieldset small {
  color: var(--muted);
  font-size: 0.6875rem;
}
.acp-elicitation-field input,
.acp-elicitation-field select {
  border: 1px solid var(--line);
  border-radius: 0.25rem;
  background: var(--bg);
  color: var(--fg);
  padding: 0.25rem 0.4rem;
  font-size: 0.75rem;
}
.acp-elicitation-fieldset {
  border: none;
  margin: 0;
  padding: 0;
  font-family: var(--font-sans);
  font-size: 0.75rem;
  color: var(--fg);
}
.acp-elicitation-fieldset legend {
  font-weight: 600;
  padding: 0;
}
.acp-elicitation-radio,
.acp-elicitation-check {
  display: flex;
  align-items: baseline;
  gap: 0.35rem;
  font-size: 0.75rem;
}
.acp-elicitation-check {
  flex-direction: row;
  align-items: center;
}
.acp-elicitation-radio {
  display: inline-flex;
  margin-right: 0.9rem;
}
.acp-elicitation-required {
  color: var(--attn);
  font-style: normal;
  margin-left: 0.1rem;
}
.acp-elicitation-unsupported {
  margin-top: 0.5rem;
  font-family: var(--font-sans);
  font-size: 0.72rem;
  color: var(--attn);
}
.acp-elicitation-field-error {
  margin: 0;
  font-family: var(--font-sans);
  font-size: 0.72rem;
  color: var(--block);
}
.acp-elicitation-actions {
  margin-top: 0.35rem;
  display: flex;
  flex-wrap: wrap;
  gap: 0.5rem;
}
</style>
