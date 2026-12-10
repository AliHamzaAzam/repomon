import { readFileSync } from "node:fs";
import path from "node:path";

import { describe, expect, it } from "vitest";

const workflowPath = path.resolve(
  import.meta.dirname,
  "../../../.github/workflows/desktop-release.yml",
);

describe("desktop-release workflow", () => {
  it("runs only via workflow_dispatch with tag input and without push tag triggers", () => {
    const workflow = readFileSync(workflowPath, "utf-8");
    const onMatch = workflow.match(/^on:\n([\s\S]*?)^\S/m);
    expect(onMatch).not.toBeNull();
    const onBlock = onMatch?.[1] ?? "";

    expect(onBlock).toMatch(/^\s*workflow_dispatch:/m);
    expect(onBlock).toMatch(/^\s*tag:/m);
    expect(onBlock).not.toMatch(/^\s*push:/m);
    expect(onBlock).not.toMatch(/^\s*tags:/m);

    expect(workflow).toContain("ref: ${{ needs.validate.outputs.tag }}");
    expect(workflow).toContain("platform: macos-15");
    expect(workflow).toContain("includeUpdaterJson: true");
    expect(workflow).toContain("releaseDraft: true");
    expect(workflow).not.toContain("\u2014");
  });
});
