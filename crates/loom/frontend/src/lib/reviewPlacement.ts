// Placement, relocation, and content-keyed anchoring for change-review
// threads — the frontend mirror of the four-step algorithm in
// `crates/loom-ctx/src/changes.rs` (`is_change_anchor_stale` /
// `relocate_position`), specified by the technical spec §5.1.
//
// Everything here is pure: it reads anchor and line data in, returns a
// deterministic placement out. The authoritative staleness flag remains the
// server's (`ReviewThreadDto.is_stale`); this module answers *where a thread
// renders in the active view*, and whether an unsaved composer's pinned lines
// survived an in-place snapshot refresh.

import type { ChangeAnchor, ChangeSide, ReviewThread } from '../types';

/** A rendered line map for one side of one file: 1-based line number → text.
 *  Sparse by design — it carries exactly the lines the view currently
 *  renders (hunk lines plus client-loaded expanded context). */
export type LineIndex = ReadonlyMap<number, string>;

const EMPTY_INDEX: LineIndex = new Map();

/** Build a line index from a plain record of line number → text. */
export function lineIndex(record: Readonly<Record<number, string>>): LineIndex {
  return new Map(Object.entries(record).map(([n, text]) => [Number(n), text]));
}

/** Build a line index from client-loaded `ContentLineDto` maps (the record
 *  form `sessions.changes.content` responses are stored in). */
export function lineIndexFromContent(
  record: Readonly<Record<number, { text: string }>>,
): LineIndex {
  return new Map(Object.entries(record).map(([n, line]) => [Number(n), line.text]));
}

/** Mirrors the server's refusal to guess on pathological repetition. */
const MAX_RELOCATION_MATCHES = 16;

export type ThreadPlacement =
  | {
      kind: 'placed';
      startLine: number;
      endLine: number;
      /** The rendered lines no longer hold the recorded text. */
      stale: boolean;
      /** Placement moved from the recorded position to the content match. */
      relocated: boolean;
    } /** The file renders but the anchored lines do not: the thread shows in
   *  a strip under its own file's header. */
  | { kind: 'file_strip' } /** The file left the diff in a view that owns the thread (its creation
   *  scope or `all`): the thread drops to the bottom outdated section. */
  | {
      kind: 'bottom_outdated';
    } /** The thread belongs to another scope's snapshot and this narrower view
   *  does not show its lines (even when it touches the file) — never
   *  falsely "outdated", still counted in the scope-agnostic tray. */
  | { kind: 'other_scope' };

/** Step 1 of §5.1: every anchored line still renders and holds the exact
 *  text the comment was written against. */
export function exactPositionHolds(anchor: ChangeAnchor, lines: LineIndex): boolean {
  const length = anchor.end_line - anchor.start_line + 1;
  if (length <= 0 || anchor.selected.length !== length) return false;
  for (let i = 0; i < length; i++) {
    if (lines.get(anchor.start_line + i) !== anchor.selected[i]) return false;
  }
  return true;
}

/**
 * Step 2 of §5.1: where does `selected` occur in the rendered lines — exactly
 * once, or uniquely resolved by scoring the recorded context? Ambiguous
 * matches stay unresolved rather than guess. Returns the 1-based start line
 * of the unique match, or `null`.
 *
 * Scoring mirrors the server: `context_before` is in reading order (the line
 * nearest the selection is last), so the upward walk reads it back-to-front;
 * `context_after` is walked forward. A missing (unrendered) context line
 * simply does not score — a sparse view relocates only when confident.
 */
export function relocateAnchorPosition(anchor: ChangeAnchor, lines: LineIndex): number | null {
  const selected = anchor.selected;
  if (selected.length === 0) return null;
  const starts = [...lines.keys()]
    .filter((n) => lines.get(n) === selected[0])
    .sort((a, b) => a - b);
  const matches: number[] = [];
  for (const start of starts) {
    let holds = true;
    for (let i = 1; i < selected.length; i++) {
      if (lines.get(start + i) !== selected[i]) {
        holds = false;
        break;
      }
    }
    if (holds) {
      matches.push(start);
      if (matches.length > MAX_RELOCATION_MATCHES) break;
    }
  }
  if (matches.length === 0) return null;
  if (matches.length === 1) return matches[0];
  let bestScore = -1;
  let bestStart = 0;
  let bestCount = 0;
  for (const start of matches) {
    let score = 0;
    for (let i = 0; i < anchor.context_before.length; i++) {
      const expected = anchor.context_before[anchor.context_before.length - 1 - i];
      const text = lines.get(start - 1 - i);
      if (text === undefined || text !== expected) break;
      score++;
    }
    for (let i = 0; i < anchor.context_after.length; i++) {
      const text = lines.get(start + selected.length + i);
      if (text === undefined || text !== anchor.context_after[i]) break;
      score++;
    }
    if (score > bestScore) {
      bestScore = score;
      bestStart = start;
      bestCount = 1;
    } else if (score === bestScore) {
      bestCount++;
    }
  }
  return bestScore >= 1 && bestCount === 1 ? bestStart : null;
}

/** What one side of one file looks like in the active view. `present` is
 *  false when the file does not appear in the diff at all. */
export interface FileView {
  present: boolean;
  oldLines: LineIndex;
  newLines: LineIndex;
}

export function fileView(
  present: boolean,
  oldLines: LineIndex = EMPTY_INDEX,
  newLines: LineIndex = EMPTY_INDEX,
): FileView {
  return { present, oldLines, newLines };
}

/** Does the active scope own this thread's unplaced words — i.e. should an
 *  unplaceable thread surface as bottom-outdated here rather than being
 *  omitted as another scope's snapshot? True for `all` and for the scope the
 *  thread was drafted under. Scope strings are `'all' | 'commit:<sha>' |
 *  'unstaged'`. */
export function scopeOwnsThread(activeScope: string, threadScope: string): boolean {
  return activeScope === 'all' || activeScope === threadScope;
}

/**
 * The full four-step placement of one change anchor within one file's
 * rendered view (§5.1):
 *
 * 1. exact position match → placed, fresh;
 * 2. unique content+context relocation → placed at the match, fresh;
 * 3. the position still renders (at least `start_line`) → placed in place,
 *    stale — the words changed underneath the comment;
 * 4. unplaceable: a per-file strip when the file still renders in a view
 *    that owns the thread, a bottom outdated section when it left such a
 *    view entirely, or omitted as `other_scope` in a narrower view that
 *    never showed the thread's snapshot (even when it touches the file).
 */
export function placeChangeAnchor(
  anchor: ChangeAnchor,
  view: FileView,
  activeScope: string,
  threadScope: string,
): ThreadPlacement {
  if (!view.present) {
    return scopeOwnsThread(activeScope, threadScope)
      ? { kind: 'bottom_outdated' }
      : { kind: 'other_scope' };
  }
  const lines = anchor.side === 'old' ? view.oldLines : view.newLines;
  if (exactPositionHolds(anchor, lines)) {
    return {
      kind: 'placed',
      startLine: anchor.start_line,
      endLine: anchor.end_line,
      stale: false,
      relocated: false,
    };
  }
  const moved = relocateAnchorPosition(anchor, lines);
  if (moved !== null) {
    return {
      kind: 'placed',
      startLine: moved,
      endLine: moved + anchor.selected.length - 1,
      stale: false,
      relocated: true,
    };
  }
  if (lines.has(anchor.start_line)) {
    return {
      kind: 'placed',
      startLine: anchor.start_line,
      endLine: anchor.end_line,
      stale: true,
      relocated: false,
    };
  }
  // The anchored lines do not appear in this view at all. When the active
  // view is a narrower scope the thread was not drafted under, they were
  // never shown here — omit them (still counted in the scope-agnostic tray)
  // rather than falsely parking them in a strip or the outdated section.
  if (!scopeOwnsThread(activeScope, threadScope)) {
    return { kind: 'other_scope' };
  }
  return { kind: 'file_strip' };
}

/** One change thread with its resolved placement. */
export interface ChangeThreadPlacement {
  thread: ReviewThread;
  anchor: ChangeAnchor;
  placement: ThreadPlacement;
}

/** Change threads bucketed for rendering: placed threads grouped per file
 *  (path bytes → entries in reading order), the per-file strips, and the
 *  bottom / other-scope pools. Non-change threads pass through untouched —
 *  their surfaces (document, overall) place themselves. */
export interface ChangeThreadPlacements {
  placed: Map<string, ChangeThreadPlacement[]>;
  fileStrips: Map<string, ChangeThreadPlacement[]>;
  bottomOutdated: ChangeThreadPlacement[];
  otherScope: ChangeThreadPlacement[];
}

function pushEntry(
  map: Map<string, ChangeThreadPlacement[]>,
  key: string,
  entry: ChangeThreadPlacement,
): void {
  const list = map.get(key);
  if (list) list.push(entry);
  else map.set(key, [entry]);
}

export function partitionChangeThreads(
  threads: readonly ReviewThread[],
  fileViews: ReadonlyMap<string, FileView>,
  activeScope: string,
): ChangeThreadPlacements {
  const result: ChangeThreadPlacements = {
    placed: new Map(),
    fileStrips: new Map(),
    bottomOutdated: [],
    otherScope: [],
  };
  for (const thread of threads) {
    if (thread.kind !== 'change' || !thread.anchor || !('path' in thread.anchor)) continue;
    const anchor = thread.anchor as ChangeAnchor;
    const view = fileViews.get(anchor.path.bytes) ?? fileView(false);
    const placement = placeChangeAnchor(anchor, view, activeScope, thread.scope);
    const entry: ChangeThreadPlacement = { thread, anchor, placement };
    if (placement.kind === 'placed') {
      pushEntry(result.placed, anchor.path.bytes, entry);
    } else if (placement.kind === 'file_strip') {
      pushEntry(result.fileStrips, anchor.path.bytes, entry);
    } else if (placement.kind === 'bottom_outdated') {
      result.bottomOutdated.push(entry);
    } else {
      result.otherScope.push(entry);
    }
  }
  for (const list of result.placed.values()) {
    list.sort((a, b) => {
      const pa = a.placement as Extract<ThreadPlacement, { kind: 'placed' }>;
      const pb = b.placement as Extract<ThreadPlacement, { kind: 'placed' }>;
      if (pa.startLine !== pb.startLine) return pa.startLine - pb.startLine;
      const sideOrder = (side: ChangeSide) => (side === 'old' ? 0 : 1);
      const sa = sideOrder(a.anchor.side);
      const sb = sideOrder(b.anchor.side);
      if (sa !== sb) return sa - sb;
      return a.thread.id - b.thread.id;
    });
  }
  return result;
}

// --- SHA-256 of the selected lines -------------------------------------------

const HEX = '0123456789abcdef';

function toHex(bytes: Uint8Array): string {
  let out = '';
  for (const byte of bytes) {
    out += HEX[byte >> 4] + HEX[byte & 0xf];
  }
  return out;
}

/**
 * Hex SHA-256 of the `\n`-joined lines — exactly what the server's
 * `validate_and_derive_anchor` computes over the reviewer's selection, so a
 * composer sends `expected_text_hash` the server will verify byte-for-byte.
 * Lowercase hex, matching `hex::encode`.
 *
 * Uses Web Crypto (`crypto.subtle`) where available — the browser and modern
 * Node both provide it — and falls back to a small pure-JS implementation on
 * non-secure contexts where `subtle` is unavailable.
 */
export async function computeLinesSha256(lines: readonly string[]): Promise<string> {
  const text = lines.join('\n');
  const subtle = globalThis.crypto?.subtle;
  if (subtle) {
    const digest = await subtle.digest('SHA-256', new TextEncoder().encode(text));
    return toHex(new Uint8Array(digest));
  }
  return pureSha256Hex(text);
}

const SHA256_K = [
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
] as const;

function rotr(value: number, bits: number): number {
  return ((value >>> bits) | (value << (32 - bits))) >>> 0;
}

/** The non-secure-context fallback behind `computeLinesSha256`. Pure
 *  TypeScript SHA-256 (FIPS 180-4), verified against Web Crypto and known
 *  vectors in the unit tests. */
export function pureSha256Hex(text: string): string {
  const bytes = new TextEncoder().encode(text);
  const bitLength = bytes.length * 8;
  const padded = new Uint8Array((((bytes.length + 8) >> 6) << 6) + 64);
  padded.set(bytes);
  padded[bytes.length] = 0x80;
  const view = new DataView(padded.buffer);
  // 64-bit big-endian bit length; inputs here are far below 2^32 bits, so
  // the high word stays zero and only the low word is written.
  view.setUint32(padded.length - 4, bitLength >>> 0, false);
  const h = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
  ];
  const w = new Int32Array(64);
  for (let offset = 0; offset < padded.length; offset += 64) {
    for (let i = 0; i < 16; i++) w[i] = view.getInt32(offset + i * 4, false);
    for (let i = 16; i < 64; i++) {
      const s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >>> 3);
      const s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >>> 10);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) | 0;
    }
    let [a, b, c, d, e, f, g, hh] = h;
    for (let i = 0; i < 64; i++) {
      const S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
      const ch = (e & f) ^ (~e & g);
      const t1 = (hh + S1 + ch + SHA256_K[i] + w[i]) | 0;
      const S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (S0 + maj) | 0;
      hh = g;
      g = f;
      f = e;
      e = (d + t1) | 0;
      d = c;
      c = b;
      b = a;
      a = (t1 + t2) | 0;
    }
    for (let i = 0; i < 8; i++) h[i] = (h[i] + [a, b, c, d, e, f, g, hh][i]) | 0;
  }
  let out = '';
  for (const word of h) out += (word >>> 0).toString(16).padStart(8, '0');
  return out;
}

// --- Unsaved composers across a snapshot refresh ------------------------------

/** An open, unsaved line composer pinned to an anchor — its text is a local
 *  draft, not pending words, and must survive re-snapshots. */
export interface ComposerAnchorRef {
  id: string;
  pathBytes: string;
  side: ChangeSide;
  startLine: number;
  endLine: number;
  selected: string[];
}

/** Do the composer's pinned lines still render after an in-place snapshot
 *  refresh? The composer stays put (same path, side, range); only the text
 *  underneath may have moved. */
export function composerRangeRenders(composer: ComposerAnchorRef, view: FileView): boolean {
  if (!view.present) return false;
  const lines = composer.side === 'old' ? view.oldLines : view.newLines;
  for (let n = composer.startLine; n <= composer.endLine; n++) {
    if (!lines.has(n)) return false;
  }
  return true;
}

/** Do the pinned lines still render *and* hold the text the composer was
 *  opened against? True means the composer can save straight through a
 *  refresh — its `expected_text_hash` still verifies. */
export function composerTextHolds(composer: ComposerAnchorRef, view: FileView): boolean {
  if (!view.present) return false;
  const lines = composer.side === 'old' ? view.oldLines : view.newLines;
  const length = composer.endLine - composer.startLine + 1;
  if (composer.selected.length !== length) return false;
  for (let i = 0; i < length; i++) {
    if (lines.get(composer.startLine + i) !== composer.selected[i]) return false;
  }
  return true;
}
