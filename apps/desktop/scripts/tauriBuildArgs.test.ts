import { describe, expect, it } from "vitest";

import { NO_UPDATER_ARTIFACTS, tauriBuildArgs } from "./tauriBuildArgs";

describe("tauri:build arguments", () => {
  it("builds without updater artifacts when no signing key is set", () => {
    const args = tauriBuildArgs({}, "darwin");
    expect(args).toEqual([
      "bun", "tauri", "build",
      "--config", "src-tauri/tauri.release.conf.json",
      "--config", NO_UPDATER_ARTIFACTS,
    ]);
    expect(JSON.parse(NO_UPDATER_ARTIFACTS)).toEqual({ bundle: { createUpdaterArtifacts: false } });
  });

  it("leaves updater artifacts on when the signing key is set", () => {
    const args = tauriBuildArgs({ TAURI_SIGNING_PRIVATE_KEY: "key" }, "darwin");
    expect(args).toEqual(["bun", "tauri", "build", "--config", "src-tauri/tauri.release.conf.json"]);
  });

  it("adds the Windows release config before the override, so the override still wins", () => {
    const args = tauriBuildArgs({ REPOMON_DESKTOP_TARGET: "x86_64-pc-windows-msvc" }, "linux");
    expect(args.slice(3)).toEqual([
      "--config", "src-tauri/tauri.release.conf.json",
      "--config", "src-tauri/tauri.release.win.conf.json",
      "--config", NO_UPDATER_ARTIFACTS,
    ]);
  });
});
