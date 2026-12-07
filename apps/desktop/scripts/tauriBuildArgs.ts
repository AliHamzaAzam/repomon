/** The `tauri build` arguments behind `bun run tauri:build`, kept free of Bun APIs so a test can
 * check them. */

/** Turns off updater artifacts. Tauri signs them with TAURI_SIGNING_PRIVATE_KEY and fails the
 * whole build, after the app and DMG are written, when the base config carries a public key and
 * no private key is set. Only release CI holds the key; a local build has no use for them. */
export const NO_UPDATER_ARTIFACTS = JSON.stringify({ bundle: { createUpdaterArtifacts: false } });

export function tauriBuildArgs(env: Record<string, string | undefined>, platform: string): string[] {
  const target = env.TAURI_ENV_TARGET_TRIPLE || env.REPOMON_DESKTOP_TARGET || "";
  const windows = platform === "win32" || target.includes("windows");
  const args = ["bun", "tauri", "build", "--config", "src-tauri/tauri.release.conf.json"];
  if (windows) args.push("--config", "src-tauri/tauri.release.win.conf.json");
  // Last, so it wins over both release configs.
  if (!env.TAURI_SIGNING_PRIVATE_KEY) args.push("--config", NO_UPDATER_ARTIFACTS);
  return args;
}
