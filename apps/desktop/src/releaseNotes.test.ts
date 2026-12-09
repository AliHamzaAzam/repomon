import { readFileSync } from "node:fs";
import path from "node:path";

import { describe, expect, it } from "vitest";

const releaseNotesPath = path.resolve(
  import.meta.dirname,
  "../../../docs/release-notes.md",
);

describe("0.11.0 release notes", () => {
  const notes = readFileSync(releaseNotesPath, "utf-8");
  const normalized = notes.replace(/\s+/g, " ");

  it("contains no em dashes", () => {
    expect(notes).not.toContain("\u2014");
  });

  it("preserves key baseline fb10c91 passages verbatim", () => {
    for (const passage of [
      "pending_approval.approve",
      "merge_needs_approval = false",
      "The old `confirm` tokens are gone.",
      "The MCP configuration files the daemon writes for agents and the orchestrator",
      "Fleet reads answer within 750 ms from the last known state while a slow recompute finishes in the background",
      "Read only the new bytes of a transcript, skip the project-folder walk for lanes with no session",
      "With one viewer attached and six idle agents, daemon CPU over a minute fell from 760 ms to 470 ms.",
      "The iOS app keeps its fleet through a slow connection and received a matching design and security pass.",
      "The desktop app no longer freezes about 30 seconds after launch.",
      "After Stop Daemon, the stopped strip offers Start daemon.",
      "the first `lane.list` went from about 40 s to 5 to 8 s",
      "Ten tests that timed out on a machine with a large transcript history now pass there.",
    ]) {
      expect(normalized).toContain(passage);
    }
  });

  it("rejects stale or inaccurate claims", () => {
    expect(normalized).not.toContain("Protocol revision bumped to");
    expect(normalized).not.toContain("while retrying");
    expect(normalized).not.toContain("stopped or retrying");
    expect(normalized).not.toContain("(marked `last_known`)");
    expect(normalized).not.toMatch(
      /tmux`? call hangs: the daemon serves the last known fleet \(marked/,
    );
    expect(normalized).not.toContain(
      "restarts an already-running systemd user service",
    );
  });

  it("documents accurate additions from the 0.11.0 review fixes", () => {
    expect(normalized).toContain("REPOMON_ALLOW_UNVERIFIED=1");
    expect(normalized).toContain("REPOMON_REQUIRE_CHECKSUM=1");
    expect(normalized).toContain("REPOMON_MCP_CONTROLLER_TOKEN");
    expect(normalized).toContain("config.set");
    expect(normalized).toContain("remote.pair");
    expect(normalized).toContain("System health");
    expect(normalized).toContain("Settings > System");
    expect(normalized).toContain("Start daemon");
    expect(normalized).toContain("Last known");
    expect(normalized).toContain("single plain commands");
    expect(normalized).toContain("is_protected_write_path");
    expect(normalized).toContain("command_from_lines");
  });
});
