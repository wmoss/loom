import type { ElicitationPayload, ElicitationPropertySchema, ElicitationSchema } from '../types';

// The ACP form-elicitation surface: pure helpers that turn a journaled
// `elicitation_request` schema into typed form fields, mirror the server's
// validation so the operator gets instant feedback, and format the settled
// receipt. No component state lives here.

export type ElicitationFieldKind =
  'text' | 'select' | 'radio' | 'checkbox' | 'number' | 'integer' | 'multiselect' | 'unsupported';

export interface ElicitationOption {
  value: string;
  label: string;
}

export interface ElicitationField {
  key: string;
  kind: ElicitationFieldKind;
  label: string;
  description: string;
  required: boolean;
  options: ElicitationOption[];
  /** The schema's suggested initial value, if it declared one. */
  default?: string | number | boolean | string[];
  format?: string;
  minLength?: number;
  maxLength?: number;
  minimum?: number;
  maximum?: number;
  minItems?: number;
  maxItems?: number;
}

const RADIO_OPTION_CUTOFF = 5;

function singleSelectOptions(property: ElicitationPropertySchema): ElicitationOption[] {
  if (property.enum) {
    return property.enum.map((value, index) => ({
      value,
      label: property.enumNames?.[index] ?? value,
    }));
  }
  return (property.oneOf ?? []).map((choice) => ({
    value: choice.const,
    label: choice.title ?? choice.const,
  }));
}

function multiSelectOptions(property: ElicitationPropertySchema): ElicitationOption[] {
  const items = property.items ?? {};
  if (items.enum) return items.enum.map((value) => ({ value, label: value }));
  return (items.anyOf ?? []).map((choice) => ({
    value: choice.const,
    label: choice.title ?? choice.const,
  }));
}

function classify(property: ElicitationPropertySchema): ElicitationFieldKind {
  switch (property.type) {
    case 'boolean':
      return 'checkbox';
    case 'integer':
      return 'integer';
    case 'number':
      return 'number';
    case 'string':
      if (property.enum || property.oneOf) {
        const options = singleSelectOptions(property);
        return options.length > RADIO_OPTION_CUTOFF ? 'select' : 'radio';
      }
      return 'text';
    case 'array': {
      const items = property.items ?? {};
      if (items.enum?.length || items.anyOf?.length) return 'multiselect';
      return 'unsupported';
    }
    default:
      return 'unsupported';
  }
}

/** Normalize a form schema into typed, renderable field descriptors. A
 * defensively declined question journals no schema (`requested_schema:
 * null`), so a null or non-object schema renders no fields — the receipt
 * alone tells the story. */
export function parseElicitationFields(
  schema: ElicitationSchema | null | undefined,
): ElicitationField[] {
  if (!schema || typeof schema !== 'object' || !schema.properties) return [];
  const required = new Set(schema.required ?? []);
  return Object.entries(schema.properties).map(([key, property]) => {
    const kind = classify(property);
    const options =
      kind === 'multiselect' ? multiSelectOptions(property) : singleSelectOptions(property);
    return {
      key,
      kind,
      label: property.title || key,
      description: property.description ?? '',
      required: required.has(key),
      options: kind === 'radio' || kind === 'select' || kind === 'multiselect' ? options : [],
      default: property.default,
      format: property.format,
      minLength: property.minLength,
      maxLength: property.maxLength,
      minimum: property.minimum,
      maximum: property.maximum,
      minItems: property.minItems,
      maxItems: property.maxItems,
    };
  });
}

function formatOk(format: string, text: string): boolean {
  switch (format) {
    case 'email':
      return (
        !/\s/.test(text) &&
        text.split('@').length === 2 &&
        (/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(text) || /^[^\s@]+@[^\s@.]+$/.test(text))
      );
    case 'uri':
      return /^[a-zA-Z][a-zA-Z0-9+.-]*:\S+$/.test(text);
    case 'date':
      return /^\d{4}-\d{2}-\d{2}$/.test(text) && !Number.isNaN(Date.parse(text));
    case 'date-time':
      return !Number.isNaN(Date.parse(text)) && /^\d{4}-\d{2}-\d{2}T/.test(text);
    default:
      return true;
  }
}

/** Per-field validation messages, mirroring the Rust validator. An empty
 * result means the form may be submitted. `values` holds the raw strings and
 * booleans the form controls produce; numbers parse leniently. */
export function validateElicitationForm(
  fields: ElicitationField[],
  values: Record<string, unknown>,
): Record<string, string> {
  const errors: Record<string, string> = {};
  for (const field of fields) {
    const value = values[field.key];
    // An unchecked multi-select (`[]`) is as empty as a blank text input:
    // an optional one is simply omitted; a required one is missing.
    const empty =
      value === undefined ||
      value === null ||
      value === '' ||
      (Array.isArray(value) && value.length === 0);
    if (field.kind === 'unsupported') {
      if (!empty) {
        errors[field.key] =
          'This field uses a schema this client cannot submit; decline or dismiss instead.';
      } else if (field.required) {
        errors[field.key] =
          'This field cannot be submitted in this client; decline or dismiss instead.';
      }
      continue;
    }
    if (empty) {
      if (field.required) errors[field.key] = 'This field is required.';
      continue;
    }
    switch (field.kind) {
      case 'text': {
        const text = String(value);
        if (field.minLength !== undefined && text.length < field.minLength)
          errors[field.key] = `Must be at least ${field.minLength} characters.`;
        if (field.maxLength !== undefined && text.length > field.maxLength)
          errors[field.key] = `Must be at most ${field.maxLength} characters.`;
        if (field.format && !formatOk(field.format, text))
          errors[field.key] = `Not a valid ${field.format}.`;
        break;
      }
      case 'radio':
      case 'select': {
        if (!field.options.some((option) => option.value === value))
          errors[field.key] = 'Must be one of the offered choices.';
        break;
      }
      case 'checkbox':
        if (typeof value !== 'boolean') errors[field.key] = 'Must be true or false.';
        break;
      case 'integer': {
        const number = typeof value === 'number' ? value : Number(value);
        if (!Number.isInteger(number)) errors[field.key] = 'Must be a whole number.';
        else if (field.minimum !== undefined && number < field.minimum)
          errors[field.key] = `Must be at least ${field.minimum}.`;
        else if (field.maximum !== undefined && number > field.maximum)
          errors[field.key] = `Must be at most ${field.maximum}.`;
        break;
      }
      case 'number': {
        const number = typeof value === 'number' ? value : Number(value);
        if (Number.isNaN(number)) errors[field.key] = 'Must be a number.';
        else if (field.minimum !== undefined && number < field.minimum)
          errors[field.key] = `Must be at least ${field.minimum}.`;
        else if (field.maximum !== undefined && number > field.maximum)
          errors[field.key] = `Must be at most ${field.maximum}.`;
        break;
      }
      case 'multiselect': {
        const entries = Array.isArray(value) ? value : [value];
        const allowed = field.options.map((option) => option.value);
        if (entries.some((entry) => !allowed.includes(String(entry))))
          errors[field.key] = 'Must only contain offered choices.';
        if (new Set(entries.map(String)).size !== entries.length)
          errors[field.key] = 'Must not repeat a choice.';
        if (field.minItems !== undefined && entries.length < field.minItems)
          errors[field.key] =
            `Needs at least ${field.minItems} choice${field.minItems === 1 ? '' : 's'}.`;
        if (field.maxItems !== undefined && entries.length > field.maxItems)
          errors[field.key] = `Allows at most ${field.maxItems} choices.`;
        break;
      }
    }
  }
  return errors;
}

/** The submitted values an accept sends: numbers parsed, empty optionals
 * omitted so the server never sees a required-typed null. A
 * `datetime-local` value is normalized to UTC RFC3339, because the
 * browser control emits `YYYY-MM-DDTHH:mm` — no timezone — while the
 * server's validator requires a full RFC3339 timestamp. */
export function elicitationContent(
  fields: ElicitationField[],
  values: Record<string, unknown>,
): Record<string, unknown> {
  const content: Record<string, unknown> = {};
  for (const field of fields) {
    const value = values[field.key];
    if (
      value === undefined ||
      value === null ||
      value === '' ||
      (Array.isArray(value) && value.length === 0)
    ) {
      continue;
    }
    if (field.kind === 'integer' || field.kind === 'number') {
      const number = typeof value === 'number' ? value : Number(value);
      if (!Number.isNaN(number)) content[field.key] = number;
    } else {
      content[field.key] =
        field.format === 'date-time' && typeof value === 'string'
          ? toRfc3339DateTime(value)
          : value;
    }
  }
  return content;
}

// `datetime-local` emits local wall time with neither seconds nor an offset;
// RFC3339 needs both. Values that already carry an offset pass through
// untouched.
function toRfc3339DateTime(text: string): string {
  if (/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(:\d{2})?$/.test(text)) {
    const parsed = new Date(text);
    if (!Number.isNaN(parsed.getTime())) return parsed.toISOString();
  }
  return text;
}

/** Map a failed `answerElicitation` to per-field server messages, or null
 * when the failure carries no per-field detail (the caller then shows the
 * generic message). The server nests each invalid field's message under the
 * error body's `details.fields` — the same place every other form in the
 * tree reads its structured rejections. */
export function serverFieldErrors(
  fields: ElicitationField[],
  failure: unknown,
): Record<string, string> | null {
  const body = (failure as { body?: { details?: { fields?: unknown } } } | null)?.body;
  const messages = body?.details?.fields;
  if (!Array.isArray(messages)) return null;
  const errors: Record<string, string> = {};
  for (const message of messages) {
    if (typeof message !== 'string') continue;
    const field = fields.find((candidate) =>
      message.toLowerCase().includes(`"${candidate.label.toLowerCase()}"`),
    );
    if (field && !errors[field.key]) errors[field.key] = message;
  }
  return Object.keys(errors).length > 0 ? errors : null;
}

/** One-line receipt for a settled question: the action, human-readable
 * field values, and who answered. */
export function formatElicitationAnswer(payload: ElicitationPayload): string {
  const outcome = payload.outcome;
  if (!outcome) return 'pending';
  if (outcome.action === 'decline') return 'declined';
  if (outcome.action === 'cancel')
    return outcome.automatic ? `cancelled (${outcome.reason ?? 'automatic'})` : 'dismissed';
  const fields = parseElicitationFields(payload.requested_schema);
  const parts: string[] = [];
  const content = (outcome.content ?? {}) as Record<string, unknown>;
  const render = (field: ElicitationField, value: unknown): string => {
    const option = field.options.find((entry) => entry.value === value);
    if (option) return option.label;
    if (Array.isArray(value)) {
      return value
        .map((entry) => {
          const match = field.options.find((option) => option.value === entry);
          return match ? match.label : String(entry);
        })
        .join(', ');
    }
    return String(value);
  };
  for (const field of fields) {
    const value = content[field.key];
    if (value === undefined || value === null) continue;
    parts.push(`${field.label}: ${render(field, value)}`);
  }
  return parts.length ? parts.join(' · ') : 'accepted';
}
