import type { ChatAttachment } from "../components/controls/AttachmentChip";

/// Unsent composer text and attachments, kept outside the composer component.
///
/// A pane's composer lives exactly as long as the pane is mounted, and a pane can be remounted
/// for reasons that have nothing to do with the operator: its window drops out of the fleet for
/// longer than the grace period and comes back, or the warm cache evicts it. Text someone typed
/// and has not sent must not depend on that, so it lives here, keyed by the pane's lane and
/// window, for the life of the app window.
export interface ComposerDraft {
  text: string;
  files: ChatAttachment[];
}

/// Enough for every pane anyone keeps half-written replies in; the oldest is dropped past this.
const MAX_DRAFTS = 64;

const drafts = new Map<string, ComposerDraft>();

export function composerDraftKey(laneId: number, window: string | null | undefined): string {
  return `${laneId}:${window ?? ""}`;
}

export function readComposerDraft(key: string): ComposerDraft | undefined {
  return drafts.get(key);
}

/// Store the draft, or forget it when there is nothing left to keep.
export function writeComposerDraft(key: string, draft: ComposerDraft): void {
  drafts.delete(key);
  if (!draft.text && draft.files.length === 0) return;
  drafts.set(key, { text: draft.text, files: [...draft.files] });
  while (drafts.size > MAX_DRAFTS) {
    const oldest = drafts.keys().next().value;
    if (oldest === undefined) break;
    drafts.delete(oldest);
  }
}

export function clearComposerDraft(key: string): void {
  drafts.delete(key);
}

// Test-only: clears every stored draft between test cases.
export function resetComposerDraftsForTests(): void {
  drafts.clear();
}
