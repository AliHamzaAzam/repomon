// Decides what a link or image address in untrusted text is allowed to do.
//
// Everything rendered as markdown, and every hyperlink a terminal prints, can come from an agent
// that has been told what to write by a hostile file or web page. So an address is never trusted
// by its spelling: it is parsed the way the platform parses it and judged by the result, and
// what gets opened is the parsed form, not the text that was written.

/** A link the app is willing to act on, or the reason it will not. */
export type LinkTarget =
  /** Opens in the system browser or mail app. */
  | { kind: "external"; href: string; host: string; label: string }
  /** Scrolls to a heading in the same document. */
  | { kind: "fragment"; slug: string }
  | { kind: "blocked" };

const BLOCKED: LinkTarget = { kind: "blocked" };

/**
 * Parse an address from untrusted text. Web and mail links pass, and so does `#heading`.
 * Everything else is refused: other schemes (`javascript:`, `data:`, `file:`, `tel:`, app
 * links), relative paths, and web addresses that carry a sign-in name, which exist mostly to
 * make `https://github.com@evil.example` look like GitHub.
 */
export function resolveLink(raw: string, options: { mail?: boolean } = {}): LinkTarget {
  const text = raw.trim();
  if (text.startsWith("#")) {
    const slug = text.slice(1);
    return slug ? { kind: "fragment", slug } : BLOCKED;
  }
  let url: URL;
  try {
    url = new URL(text);
  } catch {
    return BLOCKED;
  }
  if (url.protocol === "http:" || url.protocol === "https:") {
    if (!url.hostname || url.username || url.password) return BLOCKED;
    return { kind: "external", href: url.href, host: url.host, label: url.href };
  }
  if (url.protocol === "mailto:" && options.mail !== false && url.pathname) {
    return { kind: "external", href: url.href, host: "", label: url.href };
  }
  return BLOCKED;
}

const SCHEME = /^[a-z][a-z0-9+.-]*:\/\//i;
// A bare host as people write one: labels joined by dots, ending in an alphabetic label.
const HOST_LIKE = /^(?:[\p{L}\p{N}](?:[\p{L}\p{N}-]*[\p{L}\p{N}])?\.)+\p{L}{2,}$/u;
// File and product names end like hosts (`package.json`, `Node.js`) but in endings no real host
// has, so they claim nothing. Endings that are also real domains (`.md`, `.rs`, `.sh`, `.py`,
// `.io`, `.dev`, `.zip`) are deliberately absent: `docs.rs` or `bun.sh` as link text is a claim
// about where the link goes, and saying "(opens github.com)" beside `README.md` is merely true.
const NOT_A_DOMAIN = new Set(
  (
    "js mjs cjs jsx ts tsx json jsonc toml yaml yml txt html htm css scss less lock map " +
    "go mod sum vue svelte astro env graphql proto java scala kts gradle dart lua hs ex exs erl clj " +
    "cpp hpp php rb kt jl hcl nix zig asm bat cmd exe dll dylib obj bin dat db sqlite " +
    "tar gz tgz xz rar iso dmg pkg deb rpm apk ipa jar war class pyc whl egg gem crate wasm " +
    "patch diff tmp bak old orig log ini cfg conf xml csv tsv sql rst tex adoc ipynb plist sln csproj cmake " +
    "png jpg jpeg gif svg webp avif bmp ico tiff pdf mp3 mp4 wav ogg webm ttf otf woff " +
    "doc docx xls xlsx ppt pptx odt rtf epub"
  ).split(" "),
);

function looksLikeHost(candidate: string): boolean {
  const host = (candidate.split(/[/?#]/)[0].split("@").pop() ?? "").replace(/:\d+$/, "");
  return HOST_LIKE.test(host) && !NOT_A_DOMAIN.has(host.slice(host.lastIndexOf(".") + 1).toLowerCase());
}

const sameSite = (a: string, b: string) =>
  a.toLowerCase().replace(/^www\./, "") === b.toLowerCase().replace(/^www\./, "");

/**
 * The host a piece of visible link text claims to lead to, when it reads like an address:
 * `https://github.com/org/repo`, `github.com/org/repo`, `www.github.com`. Ordinary words and
 * sentences claim nothing.
 */
export function claimedHost(text: string): string | null {
  for (const word of text.trim().split(/\s+/)) {
    const candidate = word.replace(/^[<(["']+/, "").replace(/[>)\]"'.,;:!?]+$/, "");
    if (!candidate) continue;
    const explicit = SCHEME.test(candidate);
    if (!explicit && !looksLikeHost(candidate)) continue;
    try {
      const parsed = new URL(explicit ? candidate : `https://${candidate}`);
      if (parsed.hostname) return parsed.hostname;
    } catch {
      // Not an address after all.
    }
  }
  return null;
}

/**
 * The real destination host, when the visible text names a different one. `null` when the text
 * names no host or names the same one, so the caller only has to speak up for a mismatch.
 */
export function misleadingHost(text: string, target: LinkTarget): string | null {
  if (target.kind !== "external" || !target.host) return null;
  const claimed = claimedHost(text);
  if (!claimed) return null;
  let actual: string;
  try {
    actual = new URL(target.href).hostname;
  } catch {
    return null;
  }
  return sameSite(claimed, actual) ? null : target.host;
}

/** What an image address in untrusted text may load. */
export type ImageSource =
  /** On the web. Never fetched until the user asks for this one image. */
  | { kind: "remote"; href: string; host: string }
  /** Embedded raster bytes. */
  | { kind: "data"; uri: string }
  /** A path inside the lane, read through the daemon. */
  | { kind: "local"; path: string }
  | { kind: "blocked" };

// Raster formats only. SVG is markup, and nothing agent-written is handed to the SVG parser here.
const INLINE_IMAGE = /^data:image\/(?:png|jpeg|gif|webp|avif|bmp)(?:;[a-z0-9=-]+)*;base64,[a-z0-9+/=\s]*$/i;

export function classifyImageSource(raw: string): ImageSource {
  const text = raw.trim();
  if (!text) return { kind: "blocked" };
  let url: URL;
  try {
    url = new URL(text);
  } catch {
    // No scheme, so it is a path. The daemon resolves it inside the lane and refuses the rest.
    return { kind: "local", path: text };
  }
  if (url.protocol === "http:" || url.protocol === "https:") {
    if (!url.hostname || url.username || url.password) return { kind: "blocked" };
    return { kind: "remote", href: url.href, host: url.host };
  }
  if (url.protocol === "data:") {
    return INLINE_IMAGE.test(text) ? { kind: "data", uri: text } : { kind: "blocked" };
  }
  return { kind: "blocked" };
}
