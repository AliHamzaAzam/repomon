import { describe, expect, it } from "vitest";

import { claimedHost, classifyImageSource, misleadingHost, resolveLink } from "./links";

describe("resolveLink", () => {
  it("passes web and mail addresses in their parsed form", () => {
    expect(resolveLink("https://example.com")).toEqual({
      kind: "external",
      href: "https://example.com/",
      host: "example.com",
      label: "https://example.com/",
    });
    expect(resolveLink("  http://example.com:8080/a b?q=1#frag ")).toMatchObject({
      kind: "external",
      href: "http://example.com:8080/a%20b?q=1#frag",
      host: "example.com:8080",
    });
    expect(resolveLink("mailto:someone@example.com")).toMatchObject({
      kind: "external",
      href: "mailto:someone@example.com",
      host: "",
    });
  });

  it("passes a heading fragment and refuses an empty one", () => {
    expect(resolveLink("#section-level-2")).toEqual({ kind: "fragment", slug: "section-level-2" });
    expect(resolveLink("#")).toEqual({ kind: "blocked" });
  });

  it("refuses every other scheme however it is spelled", () => {
    for (const address of [
      "javascript:alert(1)",
      "JaVaScRiPt:alert(1)",
      " javascript:alert(1)",
      "java\nscript:alert(1)",
      "java\tscript:alert(1)",
      "java\r\nscript:alert(1)",
      "\u0001javascript:alert(1)",
      "vbscript:msgbox(1)",
      "data:text/html,<script>alert(1)</script>",
      "data:text/html;base64,PHNjcmlwdD5hbGVydCgxKTwvc2NyaXB0Pg==",
      "DATA:text/html,x",
      "data:image/svg+xml,<svg onload=alert(1)>",
      "data:image/png;base64,AAAA",
      "file:///etc/passwd",
      "file://localhost/etc/passwd",
      "FILE:///C:/Windows/System32/calc.exe",
      "blob:https://example.com/5f0c",
      "tel:+15551234567",
      "sms:+15551234567",
      "repomon://203.0.113.5:7878#token",
      "tauri://localhost/index.html",
      "asset://localhost/etc/passwd",
      "ipc://localhost/daemon_call",
      "vscode://file/etc/passwd",
      "ftp://example.com/file",
      "about:blank",
      "view-source:https://example.com",
    ]) {
      expect(resolveLink(address), JSON.stringify(address)).toEqual({ kind: "blocked" });
    }
  });

  it("refuses relative paths, bare hosts and empty text, which have no parsed address", () => {
    for (const address of ["./other.md", "docs/guide.md", "/etc/passwd", "//evil.example/x", "example.com", "", "   "]) {
      expect(resolveLink(address), JSON.stringify(address)).toEqual({ kind: "blocked" });
    }
  });

  it("refuses a web address that carries a sign-in name", () => {
    expect(resolveLink("https://github.com@evil.example/login")).toEqual({ kind: "blocked" });
    expect(resolveLink("https://user:secret@example.com/")).toEqual({ kind: "blocked" });
  });

  it("opens what the platform parsed, not what was written", () => {
    // Stray whitespace and control characters are dropped by the parser. Judging and opening the
    // parsed form means the two can never disagree.
    expect(resolveLink("ht\ntps://example.com/pa\tth")).toMatchObject({ href: "https://example.com/path" });
    expect(resolveLink("https:\\\\example.com\\path")).toMatchObject({ href: "https://example.com/path" });
    expect(resolveLink("HTTPS://EXAMPLE.COM/Path")).toMatchObject({ href: "https://example.com/Path", host: "example.com" });
    // A look-alike host shows up in its encoded form, which is what gives it away.
    const lookalike = resolveLink("https://g\u0456thub.com/");
    expect(lookalike.kind === "external" && lookalike.host).toMatch(/^xn--.+\.com$/);
  });

  it("can be told to refuse mail addresses", () => {
    expect(resolveLink("mailto:someone@example.com", { mail: false })).toEqual({ kind: "blocked" });
    expect(resolveLink("https://example.com", { mail: false }).kind).toBe("external");
  });
});

describe("claimedHost", () => {
  it("reads a host out of text that looks like an address", () => {
    expect(claimedHost("https://github.com/org/repo")).toBe("github.com");
    expect(claimedHost("github.com/org/repo")).toBe("github.com");
    expect(claimedHost("See www.github.com.")).toBe("www.github.com");
    expect(claimedHost("(docs.rs)")).toBe("docs.rs");
    expect(claimedHost("example.com:8443/login")).toBe("example.com");
    expect(claimedHost("someone@example.com")).toBe("example.com");
  });

  it("reads nothing out of ordinary words, file names and product names", () => {
    for (const text of ["Repomon Project", "the docs", "e.g. this", "v1.2.3", "package.json", "Node.js", "main.go", "Cargo.lock", "src/index.tsx", "src/lib.rs", "", "#12"]) {
      expect(claimedHost(text), text).toBeNull();
    }
  });

  it("still reads a claim out of a name whose ending is a real domain", () => {
    // These read like files and are also real sites people install software from.
    expect(claimedHost("bun.sh")).toBe("bun.sh");
    expect(claimedHost("docs.rs")).toBe("docs.rs");
    expect(claimedHost("README.md")).toBe("readme.md");
  });
});

describe("misleadingHost", () => {
  const to = (address: string) => resolveLink(address);

  it("names the real host when the text claims another", () => {
    expect(misleadingHost("https://github.com/org/repo", to("https://evil.example/login"))).toBe("evil.example");
    expect(misleadingHost("github.com", to("https://github.com.evil.example/"))).toBe("github.com.evil.example");
    expect(misleadingHost("docs.rs", to("http://203.0.113.5:8080/"))).toBe("203.0.113.5:8080");
  });

  it("stays quiet when the text names the same site or no site", () => {
    expect(misleadingHost("https://github.com/org/repo", to("https://github.com/other"))).toBeNull();
    expect(misleadingHost("example.com", to("https://www.example.com/"))).toBeNull();
    expect(misleadingHost("WWW.Example.COM", to("https://example.com/"))).toBeNull();
    expect(misleadingHost("Repomon Project", to("https://github.com/example/repomon"))).toBeNull();
    expect(misleadingHost("write to us", to("mailto:someone@example.com"))).toBeNull();
    expect(misleadingHost("github.com", to("#heading"))).toBeNull();
    expect(misleadingHost("github.com", to("javascript:alert(1)"))).toBeNull();
  });
});

describe("classifyImageSource", () => {
  it("marks web images as remote, to be loaded only on request", () => {
    expect(classifyImageSource("https://attacker.example/p.png?d=c2VjcmV0")).toEqual({
      kind: "remote",
      href: "https://attacker.example/p.png?d=c2VjcmV0",
      host: "attacker.example",
    });
    expect(classifyImageSource("http://example.com/logo.png").kind).toBe("remote");
    expect(classifyImageSource("ht\ntps://example.com/logo.png").kind).toBe("remote");
  });

  it("passes embedded raster images and nothing else under data:", () => {
    const png = "data:image/png;base64,iVBORw0KGgo=";
    expect(classifyImageSource(png)).toEqual({ kind: "data", uri: png });
    for (const type of ["jpeg", "gif", "webp", "avif", "bmp"]) {
      expect(classifyImageSource(`data:image/${type};base64,AAAA`).kind, type).toBe("data");
    }
    for (const uri of [
      "data:image/svg+xml;base64,PHN2Zz48c2NyaXB0PmFsZXJ0KDEpPC9zY3JpcHQ+PC9zdmc+",
      "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'/>",
      "data:image/svg+xml;utf8,<svg/>",
      "data:text/html,<script>alert(1)</script>",
      "data:text/html;base64,PHNjcmlwdD4=",
      "data:application/pdf;base64,JVBERi0=",
      "data:image/png,not-base64",
      "data:image/png;base64,AAAA\"><script>",
      "data:,",
      "data:image/x-icon;base64,AAAA",
    ]) {
      expect(classifyImageSource(uri), uri).toEqual({ kind: "blocked" });
    }
  });

  it("treats anything without a scheme as a path inside the lane", () => {
    for (const path of ["./assets/diagram.png", "img.png", "../shared/logo.png", "/docs/a.png", "//evil.example/x.png"]) {
      expect(classifyImageSource(path), path).toEqual({ kind: "local", path });
    }
  });

  it("blocks every other scheme, so nothing but http and https can reach the network", () => {
    for (const address of [
      "file:///etc/passwd",
      "blob:https://example.com/5f0c",
      "javascript:alert(1)",
      "asset://localhost/etc/passwd",
      "tauri://localhost/favicon.svg",
      "ftp://example.com/a.png",
      "https://user:secret@example.com/a.png",
      "C:\\Users\\me\\a.png",
      "",
    ]) {
      expect(classifyImageSource(address), address).toEqual({ kind: "blocked" });
    }
  });
});
