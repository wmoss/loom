// Byte budget for the personal-instructions editor: the server rejects a save
// past `max_bytes` (64 KiB), and the cap counts UTF-8 bytes — not code points —
// so the editor counts the same way and can flag a multi-byte-heavy draft
// before the save fails.

export function utf8ByteLength(text: string): number {
  return new TextEncoder().encode(text).length;
}

export type ByteBudgetState = 'ok' | 'near' | 'over';

/** `over` means the server will reject the save; `near` is the final tenth of
 * the budget, surfaced as a warning before the draft crosses the line. */
export function byteBudgetState(bytes: number, maxBytes: number): ByteBudgetState {
  if (bytes > maxBytes) return 'over';
  if (bytes >= Math.ceil(maxBytes * 0.9)) return 'near';
  return 'ok';
}
