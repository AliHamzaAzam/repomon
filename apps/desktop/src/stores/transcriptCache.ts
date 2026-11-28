import type { ConversationRow } from "./transcript";

/// The last rendered page for a given watch identity, kept outside any one `ConversationPane`
/// mount so a lane that already painted once (this session) repaints instantly the next time its
/// pane mounts, instead of a blank "Opening conversation…" wait while the watch re-attaches.
/// Keyed by the exact watch params (the same identity `createTranscript` already uses to decide
/// whether it retained state), so a fresh identity - a different lane, window, session, or kind -
/// never reads another identity's entry; a stale or mismatched session can't leak another agent's
/// history into this window's first paint.
export interface CachedTranscriptPage {
  rows: ConversationRow[];
  nextBefore: number | null;
  remaining: number | null;
}

/// How many identities keep a cached page. Every window ever opened used to keep one for the
/// life of the app; the least recently used is dropped past this.
export const MAX_CACHED_PAGES = 24;
/// How many rows one cached page keeps: the newest, which is what a fresh mount renders first
/// (ConversationPane's own render cap). Tool output and diffs make rows large, and a lane left
/// open for a day would otherwise cache its whole loaded history.
export const MAX_CACHED_ROWS = 250;

const pages = new Map<string, CachedTranscriptPage>();

export function getCachedTranscriptPage(key: string): CachedTranscriptPage | undefined {
  const page = pages.get(key);
  if (page) {
    // Reading counts as use: re-insert so the map's order stays least recently used first.
    pages.delete(key);
    pages.set(key, page);
  }
  return page;
}

export function setCachedTranscriptPage(key: string, page: CachedTranscriptPage): void {
  pages.delete(key);
  // A trimmed page no longer starts where its paging cursor says it does, so the cursor goes
  // with the dropped rows. The watch that re-attaches on the next mount supplies a current one.
  pages.set(key, page.rows.length > MAX_CACHED_ROWS
    ? { rows: page.rows.slice(-MAX_CACHED_ROWS), nextBefore: null, remaining: null }
    : page);
  while (pages.size > MAX_CACHED_PAGES) {
    const oldest = pages.keys().next().value;
    if (oldest === undefined) break;
    pages.delete(oldest);
  }
}

// Test-only: clears every cached page between test cases.
export function resetTranscriptCacheForTests(): void {
  pages.clear();
}
