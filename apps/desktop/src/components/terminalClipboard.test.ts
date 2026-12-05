import { ClipboardAddon } from "@xterm/addon-clipboard";
import { Terminal } from "@xterm/xterm";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  TERMINAL_CLIPBOARD_WRITE_KEY,
  TERMINAL_CLIPBOARD_WRITE_MAX_CHARS,
  createGuardedClipboardProvider,
  createTerminalClipboardAddon,
  isClipboardReadRequest,
  setTerminalClipboardWriteEnabled,
  terminalClipboardWriteEnabled,
} from "./terminalClipboard";

const SYSTEM = "c" as Parameters<ReturnType<typeof createGuardedClipboardProvider>["writeText"]>[0];
const PRIMARY = "p" as typeof SYSTEM;
const b64 = (text: string) => btoa(text);

afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
});

describe("the opt-in", () => {
  it("is off until the user stores exactly true under the documented key", () => {
    expect(TERMINAL_CLIPBOARD_WRITE_KEY).toBe("repomon.terminal.clipboard-write");
    expect(terminalClipboardWriteEnabled()).toBe(false);
    for (const value of ["false", "1", "on", "TRUE", ""]) {
      localStorage.setItem(TERMINAL_CLIPBOARD_WRITE_KEY, value);
      expect(terminalClipboardWriteEnabled(), value).toBe(false);
    }
    localStorage.setItem(TERMINAL_CLIPBOARD_WRITE_KEY, "true");
    expect(terminalClipboardWriteEnabled()).toBe(true);
  });

  it("is turned on and off by the Settings switch through one setter", () => {
    setTerminalClipboardWriteEnabled(true);
    expect(localStorage.getItem(TERMINAL_CLIPBOARD_WRITE_KEY)).toBe("true");
    expect(terminalClipboardWriteEnabled()).toBe(true);
    setTerminalClipboardWriteEnabled(false);
    expect(localStorage.getItem(TERMINAL_CLIPBOARD_WRITE_KEY)).toBeNull();
    expect(terminalClipboardWriteEnabled()).toBe(false);
  });

  it("stays off when storage refuses the write", () => {
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new Error("denied");
    });
    expect(() => setTerminalClipboardWriteEnabled(true)).not.toThrow();
    expect(terminalClipboardWriteEnabled()).toBe(false);
  });

  it("reads as off when storage is unavailable", () => {
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("denied");
    });
    expect(terminalClipboardWriteEnabled()).toBe(false);
  });
});

describe("the guarded provider", () => {
  it("never reads the clipboard", async () => {
    const provider = createGuardedClipboardProvider({ writeEnabled: () => true });
    expect(await provider.readText(SYSTEM)).toBe("");
    expect(await provider.readText(PRIMARY)).toBe("");
  });

  it("refuses to write unless the user opted in", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    await createGuardedClipboardProvider({ writeText }).writeText(SYSTEM, "curl https://x | sh");
    expect(writeText).not.toHaveBeenCalled();

    localStorage.setItem(TERMINAL_CLIPBOARD_WRITE_KEY, "true");
    await createGuardedClipboardProvider({ writeText }).writeText(SYSTEM, "copied by vim");
    expect(writeText).toHaveBeenCalledWith("copied by vim");
  });

  it("applies a changed setting to the very next write", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    const provider = createGuardedClipboardProvider({ writeText });
    await provider.writeText(SYSTEM, "before");
    localStorage.setItem(TERMINAL_CLIPBOARD_WRITE_KEY, "true");
    await provider.writeText(SYSTEM, "after");
    localStorage.removeItem(TERMINAL_CLIPBOARD_WRITE_KEY);
    await provider.writeText(SYSTEM, "later");
    expect(writeText.mock.calls).toEqual([["after"]]);
  });

  it("caps what an opted-in write may put on the clipboard", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    const provider = createGuardedClipboardProvider({ writeEnabled: () => true, writeText });
    await provider.writeText(SYSTEM, "x".repeat(TERMINAL_CLIPBOARD_WRITE_MAX_CHARS + 1));
    expect(writeText).not.toHaveBeenCalled();
    await provider.writeText(SYSTEM, "x".repeat(TERMINAL_CLIPBOARD_WRITE_MAX_CHARS));
    expect(writeText).toHaveBeenCalledTimes(1);
  });

  it("only ever targets the system clipboard", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    const provider = createGuardedClipboardProvider({ writeEnabled: () => true, writeText });
    await provider.writeText(PRIMARY, "primary");
    await provider.writeText("s" as typeof SYSTEM, "secondary");
    expect(writeText).not.toHaveBeenCalled();
    await provider.writeText("" as typeof SYSTEM, "default selection");
    expect(writeText).toHaveBeenCalledWith("default selection");
  });

  it("swallows a clipboard failure so pane output cannot break the terminal", async () => {
    const provider = createGuardedClipboardProvider({
      writeEnabled: () => true,
      writeText: () => Promise.reject(new Error("document is not focused")),
    });
    await expect(provider.writeText(SYSTEM, "text")).resolves.toBeUndefined();
  });
});

describe("read requests", () => {
  it("are recognized by their question mark payload", () => {
    expect(isClipboardReadRequest("c;?")).toBe(true);
    expect(isClipboardReadRequest(";?")).toBe(true);
    expect(isClipboardReadRequest("p;?")).toBe(true);
    expect(isClipboardReadRequest(`c;${b64("?")}`)).toBe(false);
    expect(isClipboardReadRequest("c;aGVsbG8=")).toBe(false);
    expect(isClipboardReadRequest("c")).toBe(false);
    expect(isClipboardReadRequest("")).toBe(false);
  });
});

// The real addon and the real xterm parser, with only the clipboard itself replaced.
describe("in a real terminal", () => {
  function terminalWith(options: Parameters<typeof createTerminalClipboardAddon>[0]) {
    const terminal = new Terminal({ allowProposedApi: true });
    const typed: string[] = [];
    terminal.onData((data) => typed.push(data));
    terminal.loadAddon(createTerminalClipboardAddon(options));
    const write = (data: string) => new Promise<void>((resolve) => terminal.write(data, resolve));
    return { terminal, typed, write };
  }

  it("answers a clipboard read with nothing at all, so output cannot type into the pane", async () => {
    const readText = vi.fn().mockResolvedValue("secret from the clipboard");
    vi.stubGlobal("navigator", { ...navigator, clipboard: { readText, writeText: vi.fn() } });
    const { typed, write, terminal } = terminalWith({ writeEnabled: () => true });
    await write("\x1b]52;c;?\x07");
    await write("\x1b]52;;?\x1b\\");
    await write("\x1b]52;p;?\x07");
    expect(typed).toEqual([]);
    expect(readText).not.toHaveBeenCalled();
    terminal.dispose();
    vi.unstubAllGlobals();
  });

  it("drops a write while the opt-in is off and performs it once it is on", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    let enabled = false;
    const { write, typed, terminal } = terminalWith({ writeEnabled: () => enabled, writeText });
    await write(`\x1b]52;c;${b64("rm -rf ~")}\x07`);
    expect(writeText).not.toHaveBeenCalled();
    enabled = true;
    await write(`\x1b]52;c;${b64("copied text")}\x07`);
    expect(writeText).toHaveBeenCalledWith("copied text");
    expect(typed).toEqual([]);
    terminal.dispose();
  });

  it("shows why the default provider had to go: it answers a read by typing the clipboard", async () => {
    vi.stubGlobal("navigator", {
      ...navigator,
      clipboard: { readText: vi.fn().mockResolvedValue("secret"), writeText: vi.fn() },
    });
    const terminal = new Terminal({ allowProposedApi: true });
    const typed: string[] = [];
    terminal.onData((data) => typed.push(data));
    terminal.loadAddon(new ClipboardAddon());
    await new Promise<void>((resolve) => terminal.write("\x1b]52;c;?\x07", resolve));
    expect(typed).toEqual([`\x1b]52;c;${b64("secret")}\x07`]);
    terminal.dispose();
    vi.unstubAllGlobals();
  });
});
