import { resolve } from "node:path";

import { tauriBuildArgs } from "./tauriBuildArgs";

const desktopRoot = resolve(import.meta.dir, "..");

function run(command: string[]) {
  const result = Bun.spawnSync(command, { cwd: desktopRoot, stdout: "inherit", stderr: "inherit" });
  if (result.exitCode !== 0) process.exit(result.exitCode);
}

run(["bun", "run", "sidecar:prepare"]);
if (!process.env.TAURI_SIGNING_PRIVATE_KEY) {
  console.info("TAURI_SIGNING_PRIVATE_KEY is not set: building without updater artifacts.");
}
run(tauriBuildArgs(process.env, process.platform));
