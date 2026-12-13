import test from 'node:test';
import assert from 'node:assert/strict';
import {
  elicitationContent,
  formatElicitationAnswer,
  parseElicitationFields,
  serverFieldErrors,
  validateElicitationForm,
} from './elicitation.ts';

const SCHEMA = {
  type: 'object',
  title: 'Testy elicitation form',
  properties: {
    name: { type: 'string', title: 'Name' },
    email: { type: 'string', format: 'email' },
    homepage: { type: 'string', format: 'uri' },
    birthday: { type: 'string', format: 'date' },
    available_at: { type: 'string', format: 'date-time' },
    confidence: { type: 'number', minimum: 0, maximum: 1 },
    age: { type: 'integer', minimum: 0, maximum: 120 },
    confirmed: { type: 'boolean' },
    priority: { type: 'string', enum: ['low', 'normal', 'high'] },
    approach: {
      type: 'string',
      oneOf: [
        { const: 'extend', title: 'Extend the reviewed control' },
        { const: 'replace', title: 'Replace with the new checkbox' },
      ],
    },
    tags: { type: 'array', items: { type: 'string', enum: ['rust', 'acp', 'testy'] } },
    nested: { type: 'object', properties: {} },
  },
  required: ['name', 'confidence', 'age', 'confirmed'],
};

test('field extraction covers every supported shape plus the unsupported fallback', () => {
  const fields = parseElicitationFields(SCHEMA);
  const byKey = Object.fromEntries(fields.map((field) => [field.key, field]));
  assert.equal(byKey.name.kind, 'text');
  assert.equal(byKey.confirmed.kind, 'checkbox');
  assert.equal(byKey.age.kind, 'integer');
  assert.equal(byKey.confidence.kind, 'number');
  // 3 options → radio; the enumNames path keeps its labels.
  assert.equal(byKey.priority.kind, 'radio');
  assert.deepEqual(byKey.priority.options, [
    { value: 'low', label: 'low' },
    { value: 'normal', label: 'normal' },
    { value: 'high', label: 'high' },
  ]);
  // oneOf choices use their titles.
  assert.equal(byKey.approach.kind, 'radio');
  assert.deepEqual(byKey.approach.options, [
    { value: 'extend', label: 'Extend the reviewed control' },
    { value: 'replace', label: 'Replace with the new checkbox' },
  ]);
  assert.equal(byKey.tags.kind, 'multiselect');
  assert.equal(byKey.nested.kind, 'unsupported');
  assert.equal(byKey.name.label, 'Name');
  assert.equal(byKey.name.required, true);
  assert.equal(byKey.email.required, false);
});

test('a long single-select renders as a select rather than a radio group', () => {
  const fields = parseElicitationFields({
    type: 'object',
    properties: {
      model: { type: 'string', enum: ['a', 'b', 'c', 'd', 'e', 'f'] },
    },
  });
  assert.equal(fields[0].kind, 'select');
  const short = parseElicitationFields({
    type: 'object',
    properties: { model: { type: 'string', enum: ['a', 'b'] } },
  });
  assert.equal(short[0].kind, 'radio');
});

test('a complete answer validates clean and builds numeric content', () => {
  const fields = parseElicitationFields(SCHEMA);
  const values = {
    name: 'Testy',
    email: 'testy@example.com',
    homepage: 'https://example.com',
    birthday: '2026-01-01',
    available_at: '2026-01-01T10:00:00Z',
    confidence: '0.5',
    age: '30',
    confirmed: true,
    priority: 'high',
    approach: 'extend',
    tags: ['rust', 'acp'],
  };
  assert.deepEqual(validateElicitationForm(fields, values), {});
  assert.deepEqual(elicitationContent(fields, values), {
    name: 'Testy',
    email: 'testy@example.com',
    homepage: 'https://example.com',
    birthday: '2026-01-01',
    available_at: '2026-01-01T10:00:00Z',
    confidence: 0.5,
    age: 30,
    confirmed: true,
    priority: 'high',
    approach: 'extend',
    tags: ['rust', 'acp'],
  });
});

test('every violation is reported per field', () => {
  const fields = parseElicitationFields(SCHEMA);
  const errors = validateElicitationForm(fields, {
    email: 'not-an-email',
    homepage: 'no scheme',
    birthday: '01/02/2026',
    available_at: 'tomorrow',
    confidence: '1.5',
    age: '200.5',
    confirmed: 'yes',
    priority: 'urgent',
    tags: ['rust', 'rust', 'ruby'],
  });
  assert.deepEqual(Object.keys(errors).sort(), [
    'age',
    'available_at',
    'birthday',
    'confidence',
    'confirmed',
    'email',
    'homepage',
    'name',
    'priority',
    'tags',
  ]);
  assert.match(errors.name, /required/);
  assert.match(errors.age, /whole number/);
  assert.match(errors.confidence, /at most 1/);
  assert.match(errors.confirmed, /true or false/);
  assert.match(errors.email, /email/);
  assert.match(errors.homepage, /uri/);
  assert.match(errors.birthday, /date/);
  assert.match(errors.available_at, /date-time/);
  assert.match(errors.priority, /offered choices/);
  assert.match(errors.tags, /offered choices|repeat/);
});

test('an unsupported field explains itself whether or not it was filled', () => {
  const fields = parseElicitationFields(SCHEMA);
  const empty = validateElicitationForm(fields, {
    name: 'x',
    confidence: 0,
    age: 0,
    confirmed: true,
  });
  assert.deepEqual(empty, {});
  assert.match(
    validateElicitationForm(fields, {
      name: 'x',
      confidence: 0,
      age: 0,
      confirmed: true,
      nested: { any: 'object' },
    }).nested,
    /cannot submit/,
  );
  const requiredUnsupported = parseElicitationFields({
    type: 'object',
    properties: { deep: { type: 'object', properties: {} } },
    required: ['deep'],
  });
  assert.match(validateElicitationForm(requiredUnsupported, {}).deep, /decline or dismiss/);
});

test('the receipt renders option titles and arrays readably', () => {
  const payload = (outcome) => ({
    request_id: '42',
    mode: 'form',
    message: 'How should I proceed?',
    tool_call_id: null,
    requested_schema: SCHEMA,
    outcome,
  });
  assert.equal(formatElicitationAnswer(payload(null)), 'pending');
  assert.equal(
    formatElicitationAnswer(
      payload({
        action: 'decline',
        content: null,
        by: 'wmoss',
        at: '',
        automatic: false,
        reason: null,
      }),
    ),
    'declined',
  );
  assert.equal(
    formatElicitationAnswer(
      payload({
        action: 'cancel',
        content: null,
        by: 'loom',
        at: '',
        automatic: true,
        reason: 'turn_cancelled',
      }),
    ),
    'cancelled (turn_cancelled)',
  );
  assert.equal(
    formatElicitationAnswer(
      payload({
        action: 'accept',
        content: { name: 'Testy', approach: 'extend', tags: ['rust', 'acp'], confirmed: true },
        by: 'wmoss',
        at: '',
        automatic: false,
        reason: null,
      }),
    ),
    'Name: Testy · confirmed: true · approach: Extend the reviewed control · tags: rust, acp',
  );
  assert.equal(
    formatElicitationAnswer(
      payload({
        action: 'accept',
        content: {},
        by: 'wmoss',
        at: '',
        automatic: false,
        reason: null,
      }),
    ),
    'accepted',
  );
});

test('a datetime-local value is normalized to full RFC3339 before submit', () => {
  const fields = parseElicitationFields(SCHEMA);
  // The browser control emits neither seconds nor an offset; the server's
  // validator requires both.
  const content = elicitationContent(fields, { available_at: '2026-12-13T10:30' });
  assert.match(
    content.available_at,
    /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$/,
    'normalized to a UTC RFC3339 timestamp',
  );
  assert.ok(!Number.isNaN(Date.parse(content.available_at)));
  // A value that already carries an offset passes through untouched.
  const kept = elicitationContent(fields, { available_at: '2026-12-13T10:30:00+02:00' });
  assert.equal(kept.available_at, '2026-12-13T10:30:00+02:00');
});

test('a null schema (a defensively declined question) renders no fields', () => {
  assert.deepEqual(parseElicitationFields(null), []);
  assert.deepEqual(parseElicitationFields(undefined), []);
  assert.deepEqual(parseElicitationFields('not a schema'), []);
  // The receipt still names the outcome without a schema to walk.
  const payload = {
    request_id: '9',
    mode: 'url',
    message: 'Open this link',
    tool_call_id: null,
    requested_schema: null,
    outcome: {
      action: 'decline',
      content: null,
      by: 'loom',
      at: '',
      automatic: true,
      reason: 'policy_declined',
    },
  };
  assert.equal(formatElicitationAnswer(payload), 'declined');
});

test('an unchecked optional multi-select with minItems is omitted, not rejected', () => {
  const properties = {
    tags: { type: 'array', minItems: 1, items: { type: 'string', enum: ['a', 'b'] } },
  };
  const optional = parseElicitationFields({ type: 'object', properties });
  assert.deepEqual(validateElicitationForm(optional, { tags: [] }), {});
  assert.deepEqual(elicitationContent(optional, { tags: [] }), {});
  const required = parseElicitationFields({ type: 'object', properties, required: ['tags'] });
  assert.match(validateElicitationForm(required, { tags: [] }).tags, /required/);
});

test('schema defaults seed the fields and produce a submittable draft', () => {
  const fields = parseElicitationFields({
    type: 'object',
    properties: {
      approach: {
        type: 'string',
        oneOf: [{ const: 'extend', title: 'Extend' }],
        default: 'extend',
      },
      confidence: { type: 'number', default: 0.5 },
      confirmed: { type: 'boolean', default: true },
      tags: { type: 'array', items: { type: 'string', enum: ['a'] }, default: ['a'] },
    },
  });
  const byKey = Object.fromEntries(fields.map((field) => [field.key, field]));
  assert.equal(byKey.approach.default, 'extend');
  assert.equal(byKey.confidence.default, 0.5);
  assert.equal(byKey.confirmed.default, true);
  assert.deepEqual(byKey.tags.default, ['a']);
  const draft = {};
  for (const field of fields) {
    draft[field.key] =
      field.default ?? (field.kind === 'checkbox' ? false : field.kind === 'multiselect' ? [] : '');
  }
  assert.deepEqual(validateElicitationForm(fields, draft), {});
  assert.deepEqual(elicitationContent(fields, draft), {
    approach: 'extend',
    confidence: 0.5,
    confirmed: true,
    tags: ['a'],
  });
});

test('the receipt renders multi-select choices by their titles', () => {
  const payload = {
    request_id: '7',
    mode: 'form',
    message: 'Tag it',
    tool_call_id: null,
    requested_schema: {
      type: 'object',
      properties: {
        tags: {
          type: 'array',
          items: {
            type: 'string',
            anyOf: [
              { const: 'rust', title: 'Rust' },
              { const: 'acp', title: 'ACP' },
            ],
          },
        },
      },
    },
    outcome: {
      action: 'accept',
      content: { tags: ['acp', 'rust'] },
      by: 'wmoss',
      at: '',
      automatic: false,
      reason: null,
    },
  };
  assert.equal(formatElicitationAnswer(payload), 'tags: ACP, Rust');
});

test('email validation rejects whitespace and multiple at-signs', () => {
  const fields = parseElicitationFields({
    type: 'object',
    properties: { email: { type: 'string', format: 'email' } },
  });
  assert.match(validateElicitationForm(fields, { email: 'a b@example.com' }).email, /email/);
  assert.match(validateElicitationForm(fields, { email: 'a@b@example.com' }).email, /email/);
  assert.deepEqual(validateElicitationForm(fields, { email: 'a@b' }), {});
});

test('server field errors are read from the error body, where the API nests them', () => {
  const fields = parseElicitationFields(SCHEMA);
  // answerElicitation rejects with ApiError, which carries the server's
  // structured body as `.body`; the per-field messages live under
  // `body.details.fields` — the same place every other form reads them.
  const failure = new Error('the submitted answer does not satisfy the question');
  failure.body = {
    error: 'the submitted answer does not satisfy the question',
    details: { fields: ['"Name" is required', '"Approach" must be one of the offered choices'] },
  };
  assert.deepEqual(serverFieldErrors(fields, failure), {
    name: '"Name" is required',
    approach: '"Approach" must be one of the offered choices',
  });
  // No per-field detail anywhere → null, so the caller shows the generic
  // message instead of an empty error map.
  assert.equal(serverFieldErrors(fields, new Error('session not found')), null);
  assert.equal(
    serverFieldErrors(fields, {
      body: { details: { fields: ['nothing matches a field label here'] } },
    }),
    null,
  );
  assert.equal(serverFieldErrors(fields, { body: { details: {} } }), null);
});
