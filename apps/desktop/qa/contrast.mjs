#!/usr/bin/env node
// Checks text contrast at 4.5:1 and chart/focus contrast at 3:1 against their theme grounds; an
// optional selector limits the check to one theme.

import { readFileSync, readdirSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const css = readFileSync(path.resolve(here, "../src/index.css"), "utf-8");

const TEXT_TOKENS = ["--foreground", "--muted", "--signal", "--attention", "--fault"];
const GROUNDS = ["--background", "--surface", "--raised"];
const ANSI_TOKENS = ["--ansi-black", "--ansi-red", "--ansi-green", "--ansi-yellow", "--ansi-blue", "--ansi-magenta", "--ansi-cyan", "--ansi-white", "--ansi-bright-black", "--ansi-bright-red", "--ansi-bright-green", "--ansi-bright-yellow", "--ansi-bright-blue", "--ansi-bright-magenta", "--ansi-bright-cyan", "--ansi-bright-white"];
const CHART_TOKENS = ["--chart-1", "--chart-2", "--chart-3", "--chart-4", "--chart-5", "--chart-6"];

function parseBlocks(source) {
  const blocks = new Map();
  const stripped = source.replace(/\/\*[\s\S]*?\*\//g, "");
  const re = /([^{}]*?)\s*\{([^{}]*)\}/g;
  let match;
  while ((match = re.exec(stripped))) {
    const selectors = match[1].split("\n").filter((line) => !line.trim().startsWith("@import")).join(" ").split(",").map((s) => s.trim()).filter(Boolean);
    const body = match[2];
    const vars = {};
    for (const line of body.split("\n")) {
      const m = line.match(/^\s*(--[a-z0-9-]+)\s*:\s*([^;]+);/i);
      if (m) vars[m[1]] = m[2].trim();
    }
    if (Object.keys(vars).length === 0) continue;
    for (const selector of selectors) {
      blocks.set(selector, { ...(blocks.get(selector) ?? {}), ...vars });
    }
  }
  return blocks;
}

function hslToRgb(h, s, l) {
  s /= 100;
  l /= 100;
  const k = (n) => (n + h / 30) % 12;
  const a = s * Math.min(l, 1 - l);
  const f = (n) => l - a * Math.max(-1, Math.min(k(n) - 3, Math.min(9 - k(n), 1)));
  return [f(0) * 255, f(8) * 255, f(4) * 255];
}

function parseColor(value) {
  const hsl = value.match(/^hsl\(\s*([\d.]+)\s+([\d.]+)%\s+([\d.]+)%/i);
  if (hsl) return hslToRgb(Number(hsl[1]), Number(hsl[2]), Number(hsl[3]));
  const hex = value.match(/^#([0-9a-f]{6})$/i);
  if (hex) {
    const n = parseInt(hex[1], 16);
    return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
  }
  return null;
}

function luminance([r, g, b]) {
  const lin = (c) => {
    const v = c / 255;
    return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
}

function ratio(a, b) {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

const blocks = parseBlocks(css);
const root = blocks.get(":root") ?? {};
const only = process.argv[2];
let failures = 0;

for (const [selector, vars] of blocks) {
  if (only && selector !== only) continue;
  if (!vars["--background"] && !vars["--chart-1"]) continue;
  // A theme inherits :root, and every dark theme is applied together with `.dark`, so its
  // unset tokens (chart steps, the ANSI palette) resolve through that block, not :root.
  const darkFamily = /^\.(dark|theme-(dark|midnight|nord|dracula))/.test(selector);
  const dark = darkFamily && selector !== ".dark" ? (blocks.get(".dark") ?? {}) : {};
  const resolved = { ...root, ...dark, ...vars };
  const color = (name) => parseColor(resolved[name] ?? "");
  if (!color("--background")) continue;

  console.log(`\n${selector}`);
  const rows = [];
  for (const token of TEXT_TOKENS) {
    for (const ground of GROUNDS) {
      const a = color(token);
      const b = color(ground);
      if (!a || !b) continue;
      const r = ratio(a, b);
      const ok = r >= 4.5;
      if (!ok) failures += 1;
      rows.push(`${ok ? "ok  " : "FAIL"} ${r.toFixed(2).padStart(5)}  ${token} on ${ground}`);
    }
  }
  const surface = color("--surface");
  for (const token of CHART_TOKENS) {
    const a = color(token);
    if (!a || !surface) continue;
    const r = ratio(a, surface);
    const ok = r >= 3;
    if (!ok) failures += 1;
    rows.push(`${ok ? "ok  " : "FAIL"} ${r.toFixed(2).padStart(5)}  ${token} on --surface (3:1 floor)`);
  }
  const background = color("--background");
  for (let i = 0; i < ANSI_TOKENS.length; i += 1) {
    const token = ANSI_TOKENS[i];
    const a = color(token);
    if (!a || !background) continue;
    // ANSI black is the pane ground's own family by convention (TUIs paint it as a background,
    // never as running text), so it is the one slot exempt from the text floor.
    if (token === "--ansi-black") continue;
    const r = ratio(a, background);
    // The terminal draws these as text on the pane ground: 4.5:1 like any other body text.
    const ok = r >= 4.5;
    if (!ok) failures += 1;
    rows.push(`${ok ? "ok  " : "FAIL"} ${r.toFixed(2).padStart(5)}  ${token} on --background`);
  }
  const focus = ratio(color("--signal"), color("--background"));
  const focusOk = focus >= 3;
  if (!focusOk) failures += 1;
  rows.push(`${focusOk ? "ok  " : "FAIL"} ${focus.toFixed(2).padStart(5)}  focus ring (--signal) on --background (3:1 floor)`);
  console.log(rows.map((row) => `  ${row}`).join("\n"));
}

// Alpha-dimmed text. A whole token can pass every pair above while `text-muted/70` in a component
// fails: the class composites the token over whatever is behind it, and nothing above looks at
// components. So: work out how far --muted can be dimmed before it drops under 4.5:1 on a ground
// in any theme, then count every dimmed use in src/components that goes further. Files on the
// cleared list must have none, and the list only grows; the rest are reported so the number is
// visible and can be driven down one component at a time.
const DIMMED_TEXT_FREE = [
  "ConnectionTrouble.tsx",
  "ControlCenter.tsx",
  "ExtensionsView.tsx",
  "FleetSidebar.tsx",
  "GitExplorerPanel.tsx",
  "LaneRowMenu.tsx",
  "MailPanel.tsx",
  "NewLaneModal.tsx",
  "PanePicker.tsx",
  "PolicySettings.tsx",
  "RepomindPanel.tsx",
  "SettingsModal.tsx",
  "SpawnModal.tsx",
  "SupervisionPanel.tsx",
  "SystemHealthView.tsx",
  "TerminalWorkspace.tsx",
  "UsageSettingsView.tsx",
  "UsageView.tsx",
  "controls/ColorField.tsx",
  "controls/EmptyState.tsx",
  "controls/Select.tsx",
  "controls/Switch.tsx",
];

function dimmedMutedFloor() {
  // The weakest ratio muted reaches at a given alpha, over every ground of every theme.
  const weakestAt = (alpha) => {
    let weakest = Infinity;
    for (const [selector, vars] of blocks) {
      if (!vars["--background"]) continue;
      const resolved = { ...root, ...vars };
      const muted = parseColor(resolved["--muted"] ?? "");
      if (!muted) continue;
      for (const ground of GROUNDS) {
        const base = parseColor(resolved[ground] ?? "");
        if (!base) continue;
        const mixed = muted.map((channel, i) => channel * alpha + base[i] * (1 - alpha));
        weakest = Math.min(weakest, ratio(mixed, base));
      }
    }
    return weakest;
  };
  let lowestPassing = 100;
  for (let percent = 95; percent >= 5; percent -= 5) {
    if (weakestAt(percent / 100) >= 4.5) lowestPassing = percent;
    else break;
  }
  return { lowestPassing, weakestAt };
}

function listComponents(dir, prefix = "") {
  const out = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.isDirectory()) out.push(...listComponents(path.join(dir, entry.name), `${prefix}${entry.name}/`));
    else if (/\.tsx$/.test(entry.name) && !/\.test\.tsx$/.test(entry.name)) out.push(`${prefix}${entry.name}`);
  }
  return out;
}

if (!only) {
  const { lowestPassing, weakestAt } = dimmedMutedFloor();
  const componentsDir = path.resolve(here, "../src/components");
  const offenders = [];
  let dimmedUses = 0;
  for (const file of listComponents(componentsDir)) {
    const source = readFileSync(path.join(componentsDir, file), "utf-8");
    const uses = [...source.matchAll(/(?:placeholder:)?text-muted\/(\d+)/g)].filter((match) => Number(match[1]) < lowestPassing);
    if (uses.length === 0) continue;
    dimmedUses += uses.length;
    offenders.push({ file, count: uses.length });
  }
  offenders.sort((a, b) => b.count - a.count);
  console.log("\nalpha-dimmed --muted text");
  console.log(lowestPassing >= 100
    ? "  --muted has no headroom: any alpha puts it under 4.5:1 on some ground in some theme"
    : `  --muted must stay at ${lowestPassing}% or more to hold 4.5:1 on every ground in every theme`);
  console.log(`  (at 70% the weakest pair is ${weakestAt(0.7).toFixed(2)}:1)`);
  console.log(`  ${dimmedUses} use(s) below that in ${offenders.length} component(s)`);
  for (const { file, count } of offenders.slice(0, 12)) console.log(`    ${String(count).padStart(3)}  ${file}`);
  for (const { file, count } of offenders) {
    if (!DIMMED_TEXT_FREE.includes(file)) continue;
    failures += 1;
    console.log(`  FAIL  ${file} is on the cleared list but has ${count} dimmed use(s)`);
  }
}

console.log(failures === 0 ? "\nAll required pairs pass." : `\n${failures} pair(s) below the floor.`);
process.exit(failures === 0 ? 0 : 1);
