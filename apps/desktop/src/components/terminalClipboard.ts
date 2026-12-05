// What a program inside a pane may do to the system clipboard through OSC 52.
//
// xterm's clipboard addon answers OSC 52 with the browser clipboard by default. Pane output is
// not trusted: a file that gets printed, an ssh banner or a prompt-injected agent can emit the
// sequence. With the default provider any of them could replace the clipboard (with a command
// the user later pastes into another terminal) or ask for its contents, which xterm then types
// into the pane for the foreground program to read.
//
// Reading is never allowed. Writing is allowed only when the user turned it on, and only for
// text of a bounded size. Ordinary copy and paste do not go through here: xterm handles those
// from the keyboard, the selection and the context menu using the browser's own copy and paste
// events.

import { ClipboardAddon, type ClipboardSelectionType, type IClipboardProvider } from "@xterm/addon-clipboard";
import type { IDisposable, ITerminalAddon, Terminal } from "@xterm/xterm";

/** Set to `"true"` in `localStorage` to let programs in a pane set the system clipboard. */
export const TERMINAL_CLIPBOARD_WRITE_KEY = "repomon.terminal.clipboard-write";
/** The longest text a program may put on the clipboard, in UTF-16 code units. */
export const TERMINAL_CLIPBOARD_WRITE_MAX_CHARS = 100_000;

export function terminalClipboardWriteEnabled(): boolean {
  try {
    return localStorage.getItem(TERMINAL_CLIPBOARD_WRITE_KEY) === "true";
  } catch {
    return false;
  }
}

/** Turn OSC 52 clipboard writes on or off. Panes read the setting on every write. */
export function setTerminalClipboardWriteEnabled(enabled: boolean): void {
  try {
    if (enabled) localStorage.setItem(TERMINAL_CLIPBOARD_WRITE_KEY, "true");
    else localStorage.removeItem(TERMINAL_CLIPBOARD_WRITE_KEY);
  } catch {
    // Storage unavailable: the setting stays off, which is the safe side.
  }
}

/** Whether an OSC 52 payload (`Pc;Pd`) asks for the clipboard instead of setting it. */
export function isClipboardReadRequest(data: string): boolean {
  const args = data.split(";");
  return args.length >= 2 && args[1] === "?";
}

export interface GuardedClipboardOptions {
  /** Whether writes are allowed right now. Read on every write, so a setting applies at once. */
  writeEnabled?: () => boolean;
  writeText?: (text: string) => Promise<void>;
}

export function createGuardedClipboardProvider(options: GuardedClipboardOptions = {}): IClipboardProvider {
  const writeEnabled = options.writeEnabled ?? terminalClipboardWriteEnabled;
  const writeText = options.writeText ?? ((text: string) => navigator.clipboard.writeText(text));
  return {
    // Never the real clipboard, whatever is asked for.
    readText: () => "",
    async writeText(selection: ClipboardSelectionType, text: string) {
      // "c" is the system clipboard; an empty selection means the same. The X11 primary
      // selection has no counterpart here.
      if (selection !== "c" && (selection as string) !== "") return;
      if (!writeEnabled() || text.length > TERMINAL_CLIPBOARD_WRITE_MAX_CHARS) return;
      try {
        await writeText(text);
      } catch {
        // The webview refused (no focus, no permission). Pane output must not be able to break
        // the terminal by failing here.
      }
    },
  };
}

/**
 * The clipboard addon with the guarded provider, plus a handler that drops read requests before
 * the addon sees them. The addon would answer even an empty read by typing a reply into the
 * pane, and that reply starts with Escape: printed output could then press Escape in an agent
 * that treats it as "interrupt". A request that gets no answer cannot be used that way.
 */
export function createTerminalClipboardAddon(options: GuardedClipboardOptions = {}): ITerminalAddon {
  const addon = new ClipboardAddon(undefined, createGuardedClipboardProvider(options));
  let guard: IDisposable | undefined;
  return {
    activate(terminal: Terminal) {
      addon.activate(terminal);
      // Registered last, so it runs first. `true` means handled: the addon is not consulted.
      guard = terminal.parser.registerOscHandler(52, isClipboardReadRequest);
    },
    dispose() {
      guard?.dispose();
      guard = undefined;
      addon.dispose();
    },
  };
}
