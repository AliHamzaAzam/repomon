import { describe, expect, it } from "vitest";

import { plural } from "./plural";

describe("plural", () => {
  it("uses the singular for exactly one", () => {
    expect(plural(1, "lane")).toBe("1 lane");
  });

  it("adds an s for zero and for many", () => {
    expect(plural(0, "lane")).toBe("0 lanes");
    expect(plural(7, "lane")).toBe("7 lanes");
  });

  it("takes an irregular plural", () => {
    expect(plural(1, "repository", "repositories")).toBe("1 repository");
    expect(plural(3, "repository", "repositories")).toBe("3 repositories");
  });
});
