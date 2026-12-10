import { beforeEach, describe, expect, it } from "vitest";

import { transcriptRow } from "./transcript";
import {
  MAX_CACHED_PAGES,
  MAX_CACHED_ROWS,
  getCachedTranscriptPage,
  resetTranscriptCacheForTests,
  setCachedTranscriptPage,
} from "./transcriptCache";

const rows = (count: number) => Array.from({ length: count }, (_, i) => transcriptRow({ id: `r${i}`, kind: "assistant", role: "assistant", text: `row ${i}`, at: null }, `r${i}`));

beforeEach(() => resetTranscriptCacheForTests());

describe("transcript cache bounds", () => {
  it("keeps a page as given while it is within the row cap", () => {
    const page = { rows: rows(3), nextBefore: 40, remaining: 12 };
    setCachedTranscriptPage("a", page);
    expect(getCachedTranscriptPage("a")).toBe(page);
  });

  it("keeps only the newest rows of a long page, and drops the cursor that no longer matches them", () => {
    setCachedTranscriptPage("a", { rows: rows(MAX_CACHED_ROWS + 30), nextBefore: 40, remaining: 12 });
    const cached = getCachedTranscriptPage("a")!;
    expect(cached.rows).toHaveLength(MAX_CACHED_ROWS);
    expect(cached.rows[0].key).toBe("r30");
    expect(cached.rows[cached.rows.length - 1].key).toBe(`r${MAX_CACHED_ROWS + 29}`);
    expect(cached.nextBefore).toBeNull();
    expect(cached.remaining).toBeNull();
  });

  it("drops the identity used longest ago once there are too many", () => {
    for (let i = 0; i < MAX_CACHED_PAGES; i += 1) setCachedTranscriptPage(`pane-${i}`, { rows: rows(1), nextBefore: null, remaining: null });
    // Reading the oldest makes it the most recently used.
    expect(getCachedTranscriptPage("pane-0")).toBeDefined();
    setCachedTranscriptPage("pane-new", { rows: rows(1), nextBefore: null, remaining: null });
    expect(getCachedTranscriptPage("pane-0")).toBeDefined();
    expect(getCachedTranscriptPage("pane-1")).toBeUndefined();
    expect(getCachedTranscriptPage("pane-new")).toBeDefined();
  });
});
