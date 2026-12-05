import { readFileSync, readdirSync } from "node:fs";
import path from "node:path";

import { describe, expect, it } from "vitest";

/// The webview's content security policy and the things that would quietly defeat it: a build
/// variant that unsets it, an inline script, or a `<style>` element in index.html (Tauri adds a
/// nonce for each one, and a nonce makes browsers ignore 'unsafe-inline', which the terminal and
/// editor need for the styles they inject at run time).
const root = process.cwd();
const tauriDir = path.join(root, "src-tauri");
const readJson = (file: string) => JSON.parse(readFileSync(path.join(tauriDir, file), "utf-8"));

const policy: Record<string, string> = readJson("tauri.conf.json").app.security.csp;
const sources = (directive: string) => (policy[directive] ?? "").split(/\s+/).filter(Boolean);

describe("content security policy", () => {
  it("is set in the shared configuration as a directive map", () => {
    expect(policy).toBeTypeOf("object");
    expect(policy).not.toBeNull();
    expect(sources("default-src")).toEqual(["'self'"]);
  });

  it("is not unset or replaced by any build variant", () => {
    const variants = readdirSync(tauriDir).filter((file) => /^tauri\..+\.conf\.json$/.test(file));
    expect(variants).toEqual(expect.arrayContaining([
      "tauri.preview.conf.json",
      "tauri.preview.win.conf.json",
      "tauri.release.conf.json",
      "tauri.release.win.conf.json",
    ]));
    for (const file of variants) {
      // Tauri merges a variant over the shared file key by key, so a variant that never mentions
      // `app.security` leaves the policy and the empty asset scope exactly as they are.
      expect(readJson(file).app?.security, file).toBeUndefined();
    }
  });

  it("runs only the app's own scripts: nothing inline, no eval, no remote host", () => {
    expect(sources("script-src")).toEqual(["'self'"]);
  });

  it("lets only the app's own files run as workers, so no script can be smuggled in as a blob", () => {
    // Tauri sends the policy with the page only. A worker's script arrives without one and is
    // not bound by the page's rules, so which scripts may become workers is what matters.
    expect(sources("worker-src")).toEqual(["'self'"]);
  });

  it("lets images come from the app, the asset protocol and embedded bytes, never from the web", () => {
    const allowed = sources("img-src");
    expect(allowed).toEqual(["'self'", "asset:", "http://asset.localhost", "data:", "blob:"]);
    for (const source of allowed) {
      expect(source, source).not.toMatch(/^https?:$|^\*$|^https:\/\/|^http:\/\/(?!asset\.localhost$)/);
    }
  });

  it("lets requests reach only the app, Tauri's IPC and the asset protocol", () => {
    expect(sources("connect-src")).toEqual(["'self'", "ipc:", "http://ipc.localhost", "asset:", "http://asset.localhost"]);
  });

  it("names no wildcard and no web origin in any directive", () => {
    const local = new Set(["http://asset.localhost", "http://ipc.localhost"]);
    for (const [directive, value] of Object.entries(policy)) {
      for (const source of value.split(/\s+/)) {
        expect(source, `${directive}: ${source}`).not.toBe("*");
        expect(source, `${directive}: ${source}`).not.toMatch(/^(https?|wss?):$/);
        if (/^(https?|wss?):\/\//.test(source)) expect(local.has(source), `${directive}: ${source}`).toBe(true);
      }
    }
  });

  it("forbids frames, plugins, a base element and form posts outright", () => {
    for (const directive of ["object-src", "frame-src", "frame-ancestors", "base-uri", "form-action"]) {
      expect(sources(directive), directive).toEqual(["'none'"]);
    }
  });

  it("keeps the asset protocol's static scope empty, so access is only ever granted at run time", () => {
    expect(readJson("tauri.conf.json").app.security.assetProtocol).toEqual({ enable: true, scope: [] });
  });
});

describe("index.html under that policy", () => {
  const html = readFileSync(path.join(root, "index.html"), "utf-8");

  it("has no inline script", () => {
    const scripts = [...html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)];
    expect(scripts.length).toBeGreaterThan(0);
    for (const [, attributes, body] of scripts) {
      expect(attributes).toMatch(/\bsrc=/);
      expect(body.trim()).toBe("");
    }
    expect(html).not.toMatch(/\son[a-z]+\s*=/i);
  });

  it("loads the theme before first paint from a file the policy allows", () => {
    expect(html).toContain('<script src="/theme-boot.js"></script>');
    const boot = readFileSync(path.join(root, "public", "theme-boot.js"), "utf-8");
    expect(boot).toContain('localStorage.getItem("repomon-theme")');
    expect(boot).toContain("document.documentElement.classList.add");
  });

  it("has no style element, which would make Tauri add a nonce and void 'unsafe-inline'", () => {
    expect(html).not.toMatch(/<style\b/i);
    expect(sources("style-src")).toEqual(["'self'", "'unsafe-inline'"]);
  });
});
