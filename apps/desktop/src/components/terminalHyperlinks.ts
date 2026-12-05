// What happens when a hyperlink printed in a pane (OSC 8) is clicked.
//
// The program in the pane chooses both the visible text and the address, and the two need not
// agree: `https://github.com/org/repo` on screen can lead anywhere. These links get the same
// rules as links in rendered markdown: web addresses only, opened in their parsed form, with
// the real destination shown before a link whose text names a different site is opened.

import { misleadingHost, resolveLink } from "./markdown/links";

export type HyperlinkDecision =
  | { action: "open"; href: string }
  /** Not opened yet. `message` says where the link really goes; a second click opens it. */
  | { action: "confirm"; href: string; message: string }
  | { action: "refuse"; message: string };

/** How long a first click on a mismatched link stays armed for the second. */
export const HYPERLINK_CONFIRM_WINDOW_MS = 30_000;
const SHOWN_ADDRESS_MAX = 120;

const shown = (href: string) => (href.length > SHOWN_ADDRESS_MAX ? `${href.slice(0, SHOWN_ADDRESS_MAX)}…` : href);

/** The address a terminal hyperlink really leads to, for a tooltip. Empty when it will not open. */
export function hyperlinkDestination(uri: string): string {
  const target = resolveLink(uri, { mail: false });
  return target.kind === "external" ? target.href : "";
}

export function createHyperlinkGate(now: () => number = Date.now) {
  let armed: { href: string; at: number } | undefined;
  return {
    /** Decide what a click on `uri`, shown on screen as `visibleText`, does. */
    decide(uri: string, visibleText: string): HyperlinkDecision {
      const target = resolveLink(uri, { mail: false });
      if (target.kind !== "external") {
        armed = undefined;
        return { action: "refuse", message: "Link not opened. Only web links open from the terminal." };
      }
      const confirmed = armed?.href === target.href && now() - armed.at <= HYPERLINK_CONFIRM_WINDOW_MS;
      armed = undefined;
      if (!confirmed && misleadingHost(visibleText, target)) {
        armed = { href: target.href, at: now() };
        return {
          action: "confirm",
          href: target.href,
          message: `This link goes to ${shown(target.href)}, not the address it shows. Click it again to open it.`,
        };
      }
      return { action: "open", href: target.href };
    },
  };
}
