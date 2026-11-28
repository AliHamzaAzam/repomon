import { beforeEach, describe, expect, it } from "vitest";

import {
  clearComposerDraft,
  composerDraftKey,
  readComposerDraft,
  resetComposerDraftsForTests,
  writeComposerDraft,
} from "./composerDrafts";

beforeEach(() => resetComposerDraftsForTests());

describe("composer drafts", () => {
  it("keys a draft by lane and window", () => {
    expect(composerDraftKey(7, "lane-7-2")).toBe("7:lane-7-2");
    expect(composerDraftKey(7, undefined)).toBe("7:");
    writeComposerDraft(composerDraftKey(7, "lane-7"), { text: "first", files: [] });
    writeComposerDraft(composerDraftKey(7, "lane-7-2"), { text: "second", files: [] });
    expect(readComposerDraft("7:lane-7")?.text).toBe("first");
    expect(readComposerDraft("7:lane-7-2")?.text).toBe("second");
  });

  it("keeps attachments with the text and copies the list it is given", () => {
    const files = [{ path: "/tmp/a.png", name: "a.png" }];
    writeComposerDraft("7:lane-7", { text: "[Image #1]", files });
    files.push({ path: "/tmp/b.png", name: "b.png" });
    expect(readComposerDraft("7:lane-7")).toEqual({ text: "[Image #1]", files: [{ path: "/tmp/a.png", name: "a.png" }] });
  });

  it("forgets a draft that became empty, and one that was cleared", () => {
    writeComposerDraft("7:lane-7", { text: "typed", files: [] });
    writeComposerDraft("7:lane-7", { text: "", files: [] });
    expect(readComposerDraft("7:lane-7")).toBeUndefined();

    writeComposerDraft("7:lane-7", { text: "typed", files: [] });
    clearComposerDraft("7:lane-7");
    expect(readComposerDraft("7:lane-7")).toBeUndefined();
  });

  it("stays bounded, dropping the draft written longest ago", () => {
    for (let i = 0; i < 70; i += 1) writeComposerDraft(`1:w${i}`, { text: `draft ${i}`, files: [] });
    expect(readComposerDraft("1:w0")).toBeUndefined();
    expect(readComposerDraft("1:w5")).toBeUndefined();
    expect(readComposerDraft("1:w6")?.text).toBe("draft 6");
    expect(readComposerDraft("1:w69")?.text).toBe("draft 69");
  });
});
