import { createHash } from "node:crypto";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  linkSync,
  mkdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { cpus } from "node:os";
import { dirname, resolve } from "node:path";
import { gunzipSync } from "node:zlib";

const desktopRoot = resolve(import.meta.dir, "..");
const repoRoot = resolve(desktopRoot, "../..");
// The tmux build cache stays in the repo's own target/ whatever cargo uses: it holds no cargo
// output, and a shared cargo target dir is shared between worktrees that may pin other tmux builds.
const cacheDir = resolve(repoRoot, "target", "sidecar-cache");

/** Where cargo writes build output. `CARGO_TARGET_DIR` and `build.target-dir` in any cargo
 * config (scripts/setup-shared-cargo-target.sh sets the latter) both move it out of
 * `<repo>/target`, so ask cargo rather than assume. */
function cargoTargetDir(): string {
  try {
    const metadata = Bun.spawnSync(["cargo", "metadata", "--format-version", "1", "--no-deps"], {
      cwd: repoRoot,
      stdout: "pipe",
      stderr: "pipe",
    });
    if (metadata.exitCode === 0) {
      const dir = JSON.parse(metadata.stdout.toString()).target_directory;
      if (typeof dir === "string" && dir) return dir;
    }
  } catch {
    // cargo missing or unreadable output: fall through to what the environment says.
  }
  const fromEnv = process.env.CARGO_TARGET_DIR;
  return fromEnv ? resolve(repoRoot, fromEnv) : resolve(repoRoot, "target");
}

const isStrict = Boolean(
  process.env.CI ||
  process.env.STRICT_SIDECAR ||
  process.env.RELEASE ||
  process.env.GITHUB_ACTIONS
);

/** Linux uses pinned static tmux artifacts; macOS builds pinned sources with static libevent and
 * system dylibs. */
const PINNED = {
  linuxX64StaticTmux: {
    url: "https://github.com/mjakob-gh/build-static-tmux/releases/download/v3.6b/tmux.linux-amd64.gz",
    sha256: "fdcae78ea948d721172fae45853abbaba8ceaa1b3769ad3ab7cad3771fb5230d",
    version: "3.6b",
    minSizeBytes: 500_000,
  },
  linuxArm64StaticTmux: {
    url: "https://github.com/mjakob-gh/build-static-tmux/releases/download/v3.6b/tmux.linux-arm64.gz",
    sha256: "ca582d2d6783d0053c36ab8b0a570e744e486b323be2c83cb473a5b9fa881a45",
    version: "3.6b",
    minSizeBytes: 500_000,
  },
  libevent: {
    url: "https://github.com/libevent/libevent/releases/download/release-2.1.12-stable/libevent-2.1.12-stable.tar.gz",
    sha256: "92e6de1be9ec176428fd2367677e61ceffc2ee1cb119035037a27d346b0403bb",
    version: "2.1.12-stable",
    dirName: "libevent-2.1.12-stable",
    minSizeBytes: 500_000,
  },
  tmuxSource: {
    url: "https://github.com/tmux/tmux/releases/download/3.8/tmux-3.8.tar.gz",
    sha256: "e79c699c7e949dccd0a4a125e17b8d1261e311b16979dbc8eb34542f3966d82e",
    version: "3.8",
    dirName: "tmux-3.8",
    minSizeBytes: 500_000,
  },
};

function hostTarget(): string {
  const result = Bun.spawnSync(["rustc", "-vV"], { cwd: repoRoot });
  const output = result.stdout.toString();
  const host = output.match(/^host: (.+)$/m)?.[1];
  if (!host) throw new Error("rustc did not report a host target");
  return host;
}

const host = hostTarget();
const target =
  process.env.TAURI_ENV_TARGET_TRIPLE ||
  process.env.REPOMON_DESKTOP_TARGET ||
  host;
const windows = target.includes("windows");
const targetArgs =
  process.env.TAURI_ENV_TARGET_TRIPLE || process.env.REPOMON_DESKTOP_TARGET
    ? ["--target", target]
    : [];
// The daemon and the CLI ship on every platform: the daemon because the app is useless without
// one, the CLI because Settings > System installs it from the bundle rather than sending people
// to a download page. The ConPTY agent host is Windows only (tmux plays its part elsewhere).
const packages = ["-p", "repomon-daemon", "-p", "repomon-tui"];
if (windows) packages.push("-p", "repomon-host");

const build = Bun.spawnSync(
  ["cargo", "build", "--release", "--locked", ...packages, ...targetArgs],
  { cwd: repoRoot, stdout: "inherit", stderr: "inherit" },
);
if (build.exitCode !== 0) throw new Error("desktop sidecar release build failed");

const cargoTarget = cargoTargetDir();

function copySidecar(name: string) {
  const executable = `${name}${windows ? ".exe" : ""}`;
  const source = resolve(
    cargoTarget,
    targetArgs.length ? target : "",
    "release",
    executable
  );
  const destination = resolve(
    desktopRoot,
    "src-tauri",
    "binaries",
    `${name}-${target}${windows ? ".exe" : ""}`
  );
  mkdirSync(dirname(destination), { recursive: true });
  copyFileSync(source, destination);
  chmodSync(destination, 0o755);
  console.info(`Prepared ${destination}`);
}

/** The MCP bridge is a second *name* for the daemon binary, not a second program. macOS reports a
 * process by its executable, so a bridge launched as `repomond` shows up as another daemon no
 * matter what its arguments say; a differently-named executable is the only thing that changes it.
 * A hard link keeps staging to one copy - Tauri copies each sidecar into the bundle regardless. */
function linkBridgeSidecar() {
  const suffix = windows ? ".exe" : "";
  const binaries = resolve(desktopRoot, "src-tauri", "binaries");
  const daemon = resolve(binaries, `repomond-${target}${suffix}`);
  const bridge = resolve(binaries, `repomond-mcp-${target}${suffix}`);
  rmSync(bridge, { force: true });
  try {
    linkSync(daemon, bridge);
  } catch {
    copyFileSync(daemon, bridge);
  }
  chmodSync(bridge, 0o755);
  console.info(`Prepared ${bridge}`);
}

copySidecar("repomond");
copySidecar("repomon");
linkBridgeSidecar();
if (windows) copySidecar("repomon-agent-host");

function computeSha256(data: Buffer | Uint8Array): string {
  return createHash("sha256").update(data).digest("hex");
}

async function downloadWithChecksum(
  url: string,
  expectedSha256: string,
  destPath: string,
  minSizeBytes: number = 200_000
): Promise<void> {
  if (existsSync(destPath)) {
    const stats = statSync(destPath);
    if (stats.size >= minSizeBytes) {
      const existing = readFileSync(destPath);
      if (computeSha256(existing) === expectedSha256) {
        return;
      }
    }
  }

  mkdirSync(dirname(destPath), { recursive: true });
  console.info(`Downloading ${url}...`);
  const response = await fetch(url, { redirect: "follow" });
  if (!response.ok) {
    throw new Error(
      `Failed to download ${url}: HTTP ${response.status} ${response.statusText}`
    );
  }

  const buffer = Buffer.from(await response.arrayBuffer());
  if (buffer.length < minSizeBytes) {
    throw new Error(
      `Downloaded artifact from ${url} is suspiciously small (${buffer.length} bytes < ${minSizeBytes} bytes minimum expected size)`
    );
  }

  const actualSha256 = computeSha256(buffer);
  if (actualSha256 !== expectedSha256) {
    throw new Error(
      `Checksum mismatch for ${url}.\nExpected SHA256: ${expectedSha256}\nActual SHA256:   ${actualSha256}\nDownloaded size: ${buffer.length} bytes`
    );
  }

  writeFileSync(destPath, buffer);
}

function verifyMacOsDylibs(binaryPath: string) {
  const otool = Bun.spawnSync(["otool", "-L", binaryPath]);
  if (otool.exitCode !== 0) {
    throw new Error(`otool -L failed on ${binaryPath}: ${otool.stderr.toString()}`);
  }
  const lines = otool.stdout.toString().split("\n").slice(1);
  for (const rawLine of lines) {
    const line = rawLine.trim();
    if (!line) continue;
    const match = line.match(/^(\S+)/);
    if (!match) continue;
    const libPath = match[1];
    if (!libPath.startsWith("/usr/lib/") && !libPath.startsWith("/System/")) {
      throw new Error(
        `Non-portable dylib linked by ${binaryPath}: ${libPath} (full line: ${line})`
      );
    }
  }
}

async function acquireTmuxForLinux(destination: string): Promise<void> {
  const isArm64 = target.startsWith("aarch64");
  const pin = isArm64 ? PINNED.linuxArm64StaticTmux : PINNED.linuxX64StaticTmux;
  const cachedBinary = resolve(cacheDir, `tmux-${pin.version}-${target}`);

  if (!existsSync(cachedBinary) || statSync(cachedBinary).size < 500_000) {
    const gzPath = resolve(
      cacheDir,
      "downloads",
      `tmux-linux-${isArm64 ? "arm64" : "amd64"}-v${pin.version}.gz`
    );
    await downloadWithChecksum(
      pin.url,
      pin.sha256,
      gzPath,
      pin.minSizeBytes
    );
    const compressed = readFileSync(gzPath);
    const decompressed = gunzipSync(compressed);

    if (decompressed.length < 500_000) {
      throw new Error(
        `Decompressed Linux tmux binary is unexpectedly small (${decompressed.length} bytes)`
      );
    }

    // Verify ELF magic header: 0x7f 'E' 'L' 'F'
    if (
      decompressed[0] !== 0x7f ||
      decompressed[1] !== 0x45 ||
      decompressed[2] !== 0x4c ||
      decompressed[3] !== 0x46
    ) {
      throw new Error("Decompressed Linux artifact does not have a valid ELF binary header");
    }

    mkdirSync(dirname(cachedBinary), { recursive: true });
    writeFileSync(cachedBinary, decompressed);
    chmodSync(cachedBinary, 0o755);
  }

  copyFileSync(cachedBinary, destination);
  chmodSync(destination, 0o755);
  console.info(`Prepared static Linux tmux (${pin.version}): ${destination}`);
}

async function acquireTmuxForMacOs(destination: string): Promise<void> {
  // The version is part of the name so a binary built from an older pin is never reused.
  const cachedBinary = resolve(cacheDir, `tmux-${PINNED.tmuxSource.version}-${target}`);
  let isCacheValid = false;

  if (existsSync(cachedBinary) && statSync(cachedBinary).size >= 500_000) {
    try {
      verifyMacOsDylibs(cachedBinary);
      isCacheValid = true;
    } catch {
      isCacheValid = false;
    }
  }

  if (!isCacheValid) {
    const downloadsDir = resolve(cacheDir, "downloads");
    const libeventTar = resolve(
      downloadsDir,
      `libevent-${PINNED.libevent.version}.tar.gz`
    );
    const tmuxTar = resolve(
      downloadsDir,
      `tmux-${PINNED.tmuxSource.version}.tar.gz`
    );

    await downloadWithChecksum(
      PINNED.libevent.url,
      PINNED.libevent.sha256,
      libeventTar,
      PINNED.libevent.minSizeBytes
    );
    await downloadWithChecksum(
      PINNED.tmuxSource.url,
      PINNED.tmuxSource.sha256,
      tmuxTar,
      PINNED.tmuxSource.minSizeBytes
    );

    const buildRoot = resolve(cacheDir, `build-${target}`);
    rmSync(buildRoot, { recursive: true, force: true });
    mkdirSync(buildRoot, { recursive: true });

    const untarLibevent = Bun.spawnSync(["tar", "-xzf", libeventTar, "-C", buildRoot]);
    if (untarLibevent.exitCode !== 0) {
      throw new Error(`Failed to extract libevent: ${untarLibevent.stderr.toString()}`);
    }

    const untarTmux = Bun.spawnSync(["tar", "-xzf", tmuxTar, "-C", buildRoot]);
    if (untarTmux.exitCode !== 0) {
      throw new Error(`Failed to extract tmux: ${untarTmux.stderr.toString()}`);
    }

    const libeventDir = resolve(buildRoot, PINNED.libevent.dirName);
    const tmuxDir = resolve(buildRoot, PINNED.tmuxSource.dirName);
    const depsInstallDir = resolve(buildRoot, "deps");
    const numCpus = String(Math.max(1, cpus().length));

    const archFlags: string[] = [];
    if (target.startsWith("aarch64")) {
      archFlags.push("CFLAGS=-arch arm64", "LDFLAGS=-arch arm64");
    } else if (target.startsWith("x86_64")) {
      archFlags.push("CFLAGS=-arch x86_64", "LDFLAGS=-arch x86_64");
    }

    console.info(`Building static libevent for ${target}...`);
    const libeventConfigure = Bun.spawnSync(
      [
        "./configure",
        "--disable-shared",
        "--enable-static",
        "--disable-samples",
        "--disable-openssl",
        `--prefix=${depsInstallDir}`,
        ...archFlags,
      ],
      { cwd: libeventDir, stdout: "pipe", stderr: "pipe" }
    );
    if (libeventConfigure.exitCode !== 0) {
      throw new Error(
        `libevent configure failed:\n${libeventConfigure.stderr.toString()}`
      );
    }

    const libeventMake = Bun.spawnSync(["make", `-j${numCpus}`, "install"], {
      cwd: libeventDir,
      stdout: "pipe",
      stderr: "pipe",
    });
    if (libeventMake.exitCode !== 0) {
      throw new Error(`libevent build failed:\n${libeventMake.stderr.toString()}`);
    }

    console.info(`Building tmux for ${target} with static libevent...`);
    const tmuxConfigure = Bun.spawnSync(
      [
        "./configure",
        "--disable-utf8proc",
        // tmux 3.8 refuses to configure on macOS without an explicit choice. The bundle links
        // only system libraries and its own static libevent, so it stays on the system
        // allocator, as every earlier bundled build did.
        "--disable-jemalloc",
        `--prefix=${resolve(buildRoot, "dist")}`,
        ...archFlags,
      ],
      {
        cwd: tmuxDir,
        env: {
          ...process.env,
          PKG_CONFIG_PATH: resolve(depsInstallDir, "lib", "pkgconfig"),
          // Replace the default search path too, so a Homebrew library on the build machine
          // (jemalloc, utf8proc, ncurses) can never be linked into a binary meant to be portable.
          PKG_CONFIG_LIBDIR: resolve(depsInstallDir, "lib", "pkgconfig"),
        },
        stdout: "pipe",
        stderr: "pipe",
      }
    );
    if (tmuxConfigure.exitCode !== 0) {
      throw new Error(`tmux configure failed:\n${tmuxConfigure.stderr.toString()}`);
    }

    const tmuxMake = Bun.spawnSync(["make", `-j${numCpus}`], {
      cwd: tmuxDir,
      stdout: "pipe",
      stderr: "pipe",
    });
    if (tmuxMake.exitCode !== 0) {
      throw new Error(`tmux make failed:\n${tmuxMake.stderr.toString()}`);
    }

    const builtTmux = resolve(tmuxDir, "tmux");
    verifyMacOsDylibs(builtTmux);
    Bun.spawnSync(["strip", builtTmux]);

    mkdirSync(dirname(cachedBinary), { recursive: true });
    copyFileSync(builtTmux, cachedBinary);
    chmodSync(cachedBinary, 0o755);
  }

  copyFileSync(cachedBinary, destination);
  chmodSync(destination, 0o755);
  console.info(`Prepared portable macOS tmux (${PINNED.tmuxSource.version}): ${destination}`);
}

async function prepareTmuxSidecar() {
  if (windows) {
    return;
  }

  const destination = resolve(
    desktopRoot,
    "src-tauri",
    "binaries",
    `tmux-${target}`
  );
  mkdirSync(dirname(destination), { recursive: true });

  try {
    if (target.includes("linux")) {
      await acquireTmuxForLinux(destination);
    } else if (target.includes("apple-darwin") || target.includes("darwin")) {
      await acquireTmuxForMacOs(destination);
    } else {
      throw new Error(`Unsupported target for bundled tmux: ${target}`);
    }

    // Only run execution verification if targeting the current host architecture
    if (target === host) {
      const testRun = Bun.spawnSync([destination, "-V"]);
      if (testRun.exitCode !== 0) {
        throw new Error(
          `Prepared tmux binary failed verification (${destination} -V): ${testRun.stderr.toString()}`
        );
      }
      const versionOutput = testRun.stdout.toString().trim();
      console.info(`Verified ${destination} -> ${versionOutput}`);
    } else {
      console.info(`Cross-target preparation complete for ${target}`);
    }
  } catch (error) {
    if (isStrict) {
      throw error;
    } else {
      console.warn(
        `⚠️  [prepare-sidecar] Warning: failed to acquire bundled tmux sidecar (${(error as Error).message}). Dev builds will continue without bundled tmux.`
      );
    }
  }
}

await prepareTmuxSidecar();
