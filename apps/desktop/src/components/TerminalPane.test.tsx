import { cleanup, fireEvent, render, screen } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { FleetStore } from "../stores/fleet";
import { DaemonRpcError } from "../ipc/rpc";
import type { TermWatchAck, TerminalGrid, TerminalStreamState } from "../ipc/term";
import TerminalPane, {
  SYNC_WRITE_HOLD_MS,
  WEBGL_RELEASE_AFTER_HIDDEN_MS,
  WEBGL_RETRY_DELAYS_MS,
  devicePixelAlignedInsets,
} from "./TerminalPane";

const watchTerminalMock = vi.hoisted(() => vi.fn());
const daemonCallMock = vi.hoisted(() => vi.fn().mockResolvedValue(null));
const terminalInstances = vi.hoisted(() => [] as Array<{
  cols: number;
  rows: number;
  refresh: ReturnType<typeof vi.fn>;
  scrollToBottom: ReturnType<typeof vi.fn>;
  write: (data: string | Uint8Array, callback?: () => void) => void;
  resize: (cols: number, rows: number) => void;
  dataHandler?: (data: string) => void;
  keyHandler?: (event: KeyboardEvent) => boolean;
}>);
const webglInstances = vi.hoisted(() => [] as Array<{ disposed: boolean; lose: () => void }>);

vi.mock("../ipc/term", async () => {
  const actual = await vi.importActual<typeof import("../ipc/term")>("../ipc/term");
  return {
    ...actual,
    watchTerminal: (...args: unknown[]) => watchTerminalMock(...args),
  };
});

vi.mock("../ipc/rpc", async () => {
  const actual = await vi.importActual<typeof import("../ipc/rpc")>("../ipc/rpc");
  return {
    ...actual,
    daemonCall: (...args: unknown[]) => daemonCallMock(...args),
    subscribeDaemon: vi.fn().mockResolvedValue(() => undefined),
  };
});

vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: vi.fn() }));

const markChatLatencyMock = vi.hoisted(() => vi.fn());
vi.mock("../ipc/chatLatency", () => ({ markChatLatency: (...args: unknown[]) => markChatLatencyMock(...args) }));

vi.mock("@xterm/xterm", () => ({
  Terminal: class {
    cols = 80;
    rows = 24;
    options: Record<string, unknown>;
    unicode = { activeVersion: "" };
    buffer = { active: { type: "normal" } };
    element: HTMLElement | null = null;

    constructor(options: Record<string, unknown>) {
      this.options = options;
      terminalInstances.push(this);
    }

    loadAddon() {}
    open(element: HTMLElement) {
      this.element = element;
      const screen = document.createElement("div");
      screen.className = "xterm-screen";
      Object.defineProperty(screen, "getBoundingClientRect", {
        configurable: true,
        value: () => new DOMRect(0, 28, 1200, this.rows * 16.5),
      });
      element.appendChild(screen);
    }
    keyHandler?: (event: KeyboardEvent) => boolean;
    dataHandler?: (data: string) => void;
    attachCustomKeyEventHandler(handler: (event: KeyboardEvent) => boolean) { this.keyHandler = handler; }
    onData(handler: (data: string) => void) { this.dataHandler = handler; return { dispose() {} }; }
    write(_data: string | Uint8Array, callback?: () => void) { callback?.(); }
    resize(cols: number, rows: number) { this.cols = cols; this.rows = rows; }
    refresh = vi.fn();
    focus() {}
    blur() {}
    scrollLines() {}
    scrollToBottom = vi.fn();
    linkProviders: Array<{ provideLinks: (bufferLineNumber: number, callback: (links: any[] | undefined) => void) => void }> = [];
    registerLinkProvider(provider: { provideLinks: (bufferLineNumber: number, callback: (links: any[] | undefined) => void) => void }) {
      this.linkProviders.push(provider);
      return { dispose: vi.fn() };
    }
    dispose() {}
  },
}));

vi.mock("@xterm/addon-fit", () => ({
  FitAddon: class {
    fit() {}
    proposeDimensions() { return { cols: 40, rows: 5 }; }
  },
}));
vi.mock("@xterm/addon-search", () => ({
  SearchAddon: class {
    findNext() {}
    findPrevious() {}
  },
}));
vi.mock("@xterm/addon-clipboard", () => ({ ClipboardAddon: class {} }));
vi.mock("@xterm/addon-unicode11", () => ({ Unicode11Addon: class {} }));
vi.mock("@xterm/addon-webgl", () => ({
  WebglAddon: class {
    disposed = false;
    private contextLost?: () => void;
    constructor() { webglInstances.push(this); }
    onContextLoss(handler: () => void) { this.contextLost = handler; }
    /** What the browser does when it evicts this pane's WebGL context. */
    lose() { this.contextLost?.(); }
    dispose() { this.disposed = true; }
  },
}));

class ResizeObserverMock {
  observe() {}
  unobserve() {}
  disconnect() {}
}

async function flushMicrotasks() {
  for (let i = 0; i < 6; i += 1) await Promise.resolve();
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("ResizeObserver", ResizeObserverMock);
  vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
    queueMicrotask(() => callback(0));
    return 1;
  });
  vi.stubGlobal("cancelAnimationFrame", vi.fn());
  watchTerminalMock.mockReset();
  daemonCallMock.mockClear();
  markChatLatencyMock.mockClear();
  terminalInstances.splice(0);
  webglInstances.splice(0);
});

describe("TerminalPane multitasking tail follow", () => {
  it("preserves host size while snapping fractional grid positions to device pixels", () => {
    const original = { left: 8, right: 8, top: 28, bottom: 0 };
    const aligned = devicePixelAlignedInsets(original, 677.6640625, 68.5, 2);

    expect((677.6640625 + aligned.left - original.left) * 2).toBe(1355);
    expect((68.5 + aligned.top - original.top) * 2).toBe(137);
    expect(aligned.left + aligned.right).toBe(original.left + original.right);
    expect(aligned.top + aligned.bottom).toBe(original.top + original.bottom);
  });

  it("realigns a reused pane when its wrapper moves without changing size", async () => {
    watchTerminalMock.mockResolvedValue({
      ack: { cols: 40, rows: 5, generation: 1, sequence: 9 },
      stop: vi.fn().mockResolvedValue(undefined),
    });
    daemonCallMock.mockImplementation(async (method: string) => (
      method === "agent.fit" ? { cols: 40, rows: 5 } : null
    ));

    const { container } = render(() => (
      <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible followTail />
    ));
    await flushMicrotasks();
    const host = container.querySelector<HTMLElement>(".terminal-host")!;
    host.style.left = "8px";
    host.style.right = "8px";
    host.style.top = "28px";
    host.style.bottom = "0px";
    Object.defineProperties(host, {
      clientWidth: { configurable: true, value: 314 },
      clientHeight: { configurable: true, value: 232 },
      getBoundingClientRect: {
        configurable: true,
        value: () => {
          const left = 677.6640625 + (Number.parseFloat(host.style.left || "8") - 8);
          return new DOMRect(left, 68.5, 314, 232);
        },
      },
    });

    const wrapper = host.closest("section")!.parentElement!;
    wrapper.style.order = "2";
    await flushMicrotasks();

    const alignedDeviceX = host.getBoundingClientRect().left * 2;
    expect(alignedDeviceX).toBe(Math.round(alignedDeviceX));
    expect(terminalInstances[0].refresh).toHaveBeenCalled();
  });

  it("reports enough grid height for every daemon-authoritative row", async () => {
    const [visible, setVisible] = createSignal(false);
    const onMinimumHeight = vi.fn();
    watchTerminalMock.mockImplementation(async (
      _target: unknown,
      _bytes: unknown,
      onAck: (ack: { cols: number; rows: number }) => void,
    ) => {
      // A warm pane can still carry its old full-screen grid. It must not make that stale height
      // the multitasking row floor before the visible cell gets its own fit.
      onAck({ cols: 211, rows: 60 });
      return {
        ack: { cols: 211, rows: 60, generation: 1, sequence: 9 },
        stop: vi.fn().mockResolvedValue(undefined),
      };
    });
    daemonCallMock.mockImplementation(async (method: string) => (
      method === "agent.fit" ? { cols: 166, rows: 24 } : null
    ));

    const { container } = render(() => (
      <TerminalPane
        laneId={7}
        window="lane-7-1"
        label="Codex"
        visible={visible()}
        followTail
        onMinimumHeight={onMinimumHeight}
      />
    ));
    await flushMicrotasks();
    expect(terminalInstances[0].rows).toBe(60);
    expect(onMinimumHeight).not.toHaveBeenCalled();
    const pane = container.querySelector<HTMLElement>("section")!;
    const host = container.querySelector<HTMLElement>(".terminal-host")!;
    Object.defineProperties(host, {
      clientWidth: { configurable: true, value: 1184 },
      clientHeight: { configurable: true, value: 196 },
      getBoundingClientRect: {
        configurable: true,
        value: () => new DOMRect(8, 28, 1184, 196),
      },
    });
    Object.defineProperty(pane, "getBoundingClientRect", {
      configurable: true,
      value: () => new DOMRect(0, 0, 1200, 224),
    });

    setVisible(true);
    await flushMicrotasks();

    // 24 actual xterm rows × 16.5px plus the measured 28px header/chrome.
    expect(onMinimumHeight).toHaveBeenCalledWith(424);
    expect(terminalInstances[0].rows).toBe(24);
  });

  it("retries a zero-size warm pane until its visible grid cell is measurable", async () => {
    const frames: FrameRequestCallback[] = [];
    vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
      frames.push(callback);
      return frames.length;
    });
    const [visible, setVisible] = createSignal(false);
    watchTerminalMock.mockResolvedValue({
      ack: { cols: 120, rows: 40, generation: 1, sequence: 9 },
      stop: vi.fn().mockResolvedValue(undefined),
    });
    daemonCallMock.mockImplementation(async (method: string) => (
      method === "agent.fit" ? { cols: 40, rows: 5 } : null
    ));

    const { container } = render(() => (
      <TerminalPane
        laneId={7}
        window="lane-7-1"
        label="Codex"
        visible={visible()}
        followTail
      />
    ));
    await flushMicrotasks();
    expect(daemonCallMock).not.toHaveBeenCalledWith("agent.fit", expect.anything());
    expect(terminalInstances[0].scrollToBottom).not.toHaveBeenCalled();
    const host = container.querySelector<HTMLElement>(".terminal-host")!;
    let laidOut = false;
    Object.defineProperties(host, {
      clientWidth: { configurable: true, get: () => (laidOut ? 400 : 0) },
      clientHeight: { configurable: true, get: () => (laidOut ? 100 : 0) },
    });

    setVisible(true);
    await flushMicrotasks();
    expect(frames).toHaveLength(1);

    frames.shift()!(0);
    await flushMicrotasks();
    expect(daemonCallMock).not.toHaveBeenCalledWith("agent.fit", expect.anything());
    expect(frames).toHaveLength(1);

    laidOut = true;
    frames.shift()!(16);
    await flushMicrotasks();

    expect(daemonCallMock).toHaveBeenCalledWith("agent.fit", {
      lane_id: 7,
      window: "lane-7-1",
      cols: 40,
      rows: 5,
    });
    expect(terminalInstances[0].scrollToBottom).toHaveBeenCalled();
  });

  it("keeps a visible multitasking pane at the tail after long output", async () => {
    let onBytes: ((bytes: Uint8Array) => void) | undefined;
    watchTerminalMock.mockImplementation(async (_target, bytes) => {
      onBytes = bytes;
      return {
        ack: { cols: 40, rows: 5, generation: 1, sequence: 9 },
        stop: vi.fn().mockResolvedValue(undefined),
      };
    });
    daemonCallMock.mockImplementation(async (method: string) => (
      method === "agent.fit" ? { cols: 40, rows: 5 } : null
    ));

    render(() => (
      <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible followTail />
    ));
    await flushMicrotasks();
    terminalInstances[0].scrollToBottom.mockClear();

    onBytes?.(new TextEncoder().encode(
      `${Array.from({ length: 80 }, (_, index) => `line-${index}`).join("\r\n")}\r\nPROMPT> `,
    ));

    expect(terminalInstances[0].scrollToBottom).toHaveBeenCalledTimes(1);
  });

  it("preserves manual scrollback outside multitasking", async () => {
    let onBytes: ((bytes: Uint8Array) => void) | undefined;
    watchTerminalMock.mockImplementation(async (_target, bytes) => {
      onBytes = bytes;
      return {
        ack: { cols: 40, rows: 5, generation: 1, sequence: 9 },
        stop: vi.fn().mockResolvedValue(undefined),
      };
    });

    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();
    onBytes?.(new TextEncoder().encode("new output while reviewing history"));

    expect(terminalInstances[0].scrollToBottom).not.toHaveBeenCalled();
  });
});

afterEach(() => {
  cleanup();
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

type WatchCallbacks = {
  bytes: (bytes: Uint8Array) => void;
  ready: (ack: TermWatchAck) => void;
  grid: (grid: TerminalGrid) => void;
  state: (state: TerminalStreamState) => void;
  gap: () => void;
};

/** A watch that opens like the real one (the ack is applied before anything else) and hands the
 *  test the callbacks the host would drive. */
function openingWatch(ack: TermWatchAck = { cols: 80, rows: 24, generation: 1, sequence: 1 }) {
  const opened: WatchCallbacks[] = [];
  const stop = vi.fn().mockResolvedValue(undefined);
  const open = async (_target: unknown, bytes: WatchCallbacks["bytes"], ready: WatchCallbacks["ready"], grid: WatchCallbacks["grid"], state: WatchCallbacks["state"], gap: WatchCallbacks["gap"]) => {
    ready(ack);
    opened.push({ bytes, ready, grid, state, gap });
    return { ack, stop };
  };
  return { opened, stop, open };
}

describe("TerminalPane transport recovery", () => {
  it("shows a failed watch after three quick tries and offers to retry now", async () => {
    const stop = vi.fn().mockResolvedValue(undefined);
    watchTerminalMock
      .mockRejectedValueOnce(new Error("boot screen still changing"))
      .mockRejectedValueOnce(new Error("capture temporarily unavailable"))
      .mockRejectedValueOnce(new Error("watch could not open"))
      .mockResolvedValue({
        ack: { cols: 120, rows: 40, generation: 1, sequence: 9 },
        stop,
      });

    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" />);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    await vi.advanceTimersByTimeAsync(300);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    await vi.advanceTimersByTimeAsync(900);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(3);
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Terminal transport unavailable: watch could not open",
    );

    // The pane is already retrying by itself. The button only skips the wait.
    fireEvent.click(screen.getByRole("button", { name: "Retry now" }));
    expect(screen.getByRole("button", { name: "Retrying…" })).toBeDisabled();
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(4);
    expect(watchTerminalMock).toHaveBeenLastCalledWith(
      { laneId: 7, window: "lane-7-1" },
      expect.any(Function),
      expect.any(Function),
      expect.any(Function),
      expect.any(Function),
      expect.any(Function),
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("keeps retrying a failed watch by itself, backing off, until it opens", async () => {
    watchTerminalMock
      .mockRejectedValueOnce(new Error("daemon connection is still starting"))
      .mockRejectedValueOnce(new Error("daemon connection is still starting"))
      .mockRejectedValueOnce(new Error("daemon connection is still starting"))
      .mockRejectedValueOnce(new Error("request 'agent.watch_bytes' timed out"))
      .mockRejectedValueOnce(new Error("request 'agent.watch_bytes' timed out"))
      .mockResolvedValue({
        ack: { cols: 120, rows: 40, generation: 1, sequence: 9 },
        stop: vi.fn().mockResolvedValue(undefined),
      });

    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" />);
    await flushMicrotasks();
    await vi.advanceTimersByTimeAsync(300);
    await vi.advanceTimersByTimeAsync(900);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(3);
    expect(screen.getByRole("alert")).toHaveTextContent("daemon connection is still starting");

    // Nobody clicks anything from here on.
    await vi.advanceTimersByTimeAsync(1_999);
    expect(watchTerminalMock).toHaveBeenCalledTimes(3);
    await vi.advanceTimersByTimeAsync(1);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(4);
    // The alert follows the latest failure and the button stays available between tries.
    expect(screen.getByRole("alert")).toHaveTextContent("request 'agent.watch_bytes' timed out");
    expect(screen.getByRole("button", { name: "Retry now" })).toBeEnabled();

    await vi.advanceTimersByTimeAsync(4_000);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(5);
    expect(screen.getByRole("alert")).toBeInTheDocument();

    await vi.advanceTimersByTimeAsync(8_000);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(6);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("stops retrying when the pane is unmounted", async () => {
    watchTerminalMock.mockRejectedValue(new Error("daemon connection is still starting"));
    const { unmount } = render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" />);
    await flushMicrotasks();
    await vi.advanceTimersByTimeAsync(300);
    await vi.advanceTimersByTimeAsync(900);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(3);

    unmount();
    await vi.advanceTimersByTimeAsync(120_000);
    expect(watchTerminalMock).toHaveBeenCalledTimes(3);
  });
});

describe("TerminalPane stream state", () => {
  it("says quietly that the screen is out of date while the host is waiting for a repaint", async () => {
    const watch = openingWatch();
    watchTerminalMock.mockImplementation(watch.open);
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();
    expect(screen.queryByRole("status")).not.toBeInTheDocument();

    watch.opened[0].state("stalled");
    expect(screen.getByRole("status")).toHaveTextContent("Screen out of date, refreshing");
    // A stall is not a failure: no alert, nothing to click, and the watch is left alone.
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(watch.stop).not.toHaveBeenCalled();

    watch.opened[0].state("live");
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(watchTerminalMock).toHaveBeenCalledTimes(1);
  });

  it("keeps a state the host sent with the first frames", async () => {
    // A starved daemon: the watch opens before its first repaint, already marked stalled.
    watchTerminalMock.mockImplementation(async (_target: unknown, _bytes: unknown, ready: WatchCallbacks["ready"], _grid: unknown, state: WatchCallbacks["state"]) => {
      const ack = { cols: 80, rows: 24, generation: 1, sequence: 1 };
      ready(ack);
      state("stalled");
      return { ack, stop: vi.fn().mockResolvedValue(undefined) };
    });
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();
    expect(screen.getByRole("status")).toHaveTextContent("Screen out of date, refreshing");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("opens a fresh watch when some of its output never arrived", async () => {
    const watch = openingWatch();
    watchTerminalMock.mockImplementation(watch.open);
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(1);

    // The channel skipped a frame that never came: the old watch is released and a new one,
    // which starts from the host's repaint, takes its place.
    watch.opened[0].gap();
    await flushMicrotasks();
    expect(watch.stop).toHaveBeenCalledTimes(1);
    expect(watchTerminalMock).toHaveBeenCalledTimes(2);
    expect(watch.opened).toHaveLength(2);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    // A late gap from the replaced watch changes nothing.
    watch.opened[0].gap();
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(2);
  });

  it("reports a closed stream quietly and keeps looking for the window", async () => {
    const watch = openingWatch();
    watchTerminalMock.mockImplementation(watch.open);
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();

    watch.opened[0].state("closed");
    await flushMicrotasks();
    expect(screen.getByRole("status")).toHaveTextContent("Terminal closed");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    // The ended watch is released on the host.
    expect(watch.stop).toHaveBeenCalledTimes(1);
    expect(watchTerminalMock).toHaveBeenCalledTimes(1);

    // The window is still gone: a quiet retry that fails changes nothing on screen.
    watchTerminalMock.mockRejectedValueOnce(new Error("can't find window: lane-7-1"));
    await vi.advanceTimersByTimeAsync(2_000);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("status")).toHaveTextContent("Terminal closed");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    // It was opened again under the same name: the pane comes back without anyone touching it.
    await vi.advanceTimersByTimeAsync(4_000);
    await flushMicrotasks();
    expect(watchTerminalMock).toHaveBeenCalledTimes(3);
    expect(watch.opened).toHaveLength(2);
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("ignores a late state from a watch it has already replaced", async () => {
    const watch = openingWatch();
    watchTerminalMock.mockImplementation(watch.open);
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();
    watch.opened[0].state("closed");
    await vi.advanceTimersByTimeAsync(2_000);
    await flushMicrotasks();
    expect(watch.opened).toHaveLength(2);

    watch.opened[0].state("stalled");
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });
});

describe("TerminalPane output during a resize", () => {
  it("stops holding output behind a resize the daemon is slow to answer", async () => {
    const watch = openingWatch({ cols: 120, rows: 40, generation: 1, sequence: 9 });
    watchTerminalMock.mockImplementation(watch.open);
    let answerFit: (() => void) | undefined;
    daemonCallMock.mockImplementation((method: string) => (
      method === "agent.fit"
        ? new Promise((resolve) => { answerFit = () => resolve({ cols: 40, rows: 5 }); })
        : Promise.resolve(null)
    ));
    const [visible, setVisible] = createSignal(false);
    const { container } = render(() => (
      <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible={visible()} />
    ));
    await flushMicrotasks();
    const host = container.querySelector<HTMLElement>(".terminal-host")!;
    Object.defineProperties(host, {
      clientWidth: { configurable: true, value: 400 },
      clientHeight: { configurable: true, value: 100 },
    });
    const terminal = terminalInstances[0];
    const log: string[] = [];
    vi.spyOn(terminal, "write").mockImplementation((data) => { log.push(`write:${(data as Uint8Array)[0]}`); });
    vi.spyOn(terminal, "resize").mockImplementation((cols, rows) => {
      log.push(`resize:${cols}x${rows}`);
      terminal.cols = cols;
      terminal.rows = rows;
    });

    setVisible(true);
    await flushMicrotasks();
    expect(daemonCallMock).toHaveBeenCalledWith("agent.fit", { lane_id: 7, window: "lane-7-1", cols: 40, rows: 5 });

    // Output keeps coming while the daemon sits on the resize, including a grid change that
    // belongs between two chunks.
    watch.opened[0].bytes(Uint8Array.of(65));
    watch.opened[0].grid({ cols: 100, rows: 30 });
    watch.opened[0].bytes(Uint8Array.of(66));
    await vi.advanceTimersByTimeAsync(SYNC_WRITE_HOLD_MS - 1);
    expect(log).toEqual([]);

    await vi.advanceTimersByTimeAsync(1);
    // Released in arrival order, at the grid each chunk was produced for.
    expect(log).toEqual(["write:65", "resize:100x30", "write:66"]);

    // From here the pane streams as usual although the resize is still unanswered.
    watch.opened[0].bytes(Uint8Array.of(67));
    expect(log).toEqual(["write:65", "resize:100x30", "write:66", "write:67"]);

    answerFit?.();
    await flushMicrotasks();
    expect(log[log.length - 1]).toBe("resize:40x5");
  });

  it("releases held output as soon as a prompt resize answers", async () => {
    const watch = openingWatch({ cols: 120, rows: 40, generation: 1, sequence: 9 });
    watchTerminalMock.mockImplementation(watch.open);
    let answerFit: (() => void) | undefined;
    daemonCallMock.mockImplementation((method: string) => (
      method === "agent.fit"
        ? new Promise((resolve) => { answerFit = () => resolve({ cols: 40, rows: 5 }); })
        : Promise.resolve(null)
    ));
    const [visible, setVisible] = createSignal(false);
    const { container } = render(() => (
      <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible={visible()} />
    ));
    await flushMicrotasks();
    const host = container.querySelector<HTMLElement>(".terminal-host")!;
    Object.defineProperties(host, {
      clientWidth: { configurable: true, value: 400 },
      clientHeight: { configurable: true, value: 100 },
    });
    const terminal = terminalInstances[0];
    const write = vi.spyOn(terminal, "write");
    setVisible(true);
    await flushMicrotasks();

    watch.opened[0].bytes(Uint8Array.of(65));
    expect(write).not.toHaveBeenCalled();
    answerFit?.();
    await flushMicrotasks();
    // Painted at the confirmed grid, with no timer left behind.
    expect(terminal.cols).toBe(40);
    expect(write).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(SYNC_WRITE_HOLD_MS);
    expect(write).toHaveBeenCalledTimes(1);
  });
});

describe("TerminalPane input delivery", () => {
  function slowInput() {
    const answers: Array<{ resolve: () => void; reject: (error: unknown) => void }> = [];
    const sent: string[] = [];
    daemonCallMock.mockImplementation((method: string, params: { text?: string; key?: string }) => {
      if (method !== "agent.send_input" && method !== "agent.key") return Promise.resolve(null);
      sent.push(method === "agent.key" ? `key:${params.key}` : `text:${params.text}`);
      return new Promise((resolve, reject) => answers.push({ resolve: () => resolve(null), reject }));
    });
    return { answers, sent };
  }

  it("shows a slow send as a quiet input state instead of the transport alert", async () => {
    const watch = openingWatch();
    watchTerminalMock.mockImplementation(watch.open);
    const { answers, sent } = slowInput();
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();

    terminalInstances[0].dataHandler?.("l");
    terminalInstances[0].dataHandler?.("s");
    await vi.advanceTimersByTimeAsync(1_500);
    expect(screen.getByRole("status")).toHaveTextContent("Input delayed");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    answers.shift()?.resolve();
    await flushMicrotasks();
    answers.shift()?.resolve();
    await flushMicrotasks();
    expect(sent).toEqual(["text:l", "text:s"]);
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
    // The healthy stream was never touched.
    expect(watchTerminalMock).toHaveBeenCalledTimes(1);
    expect(watch.stop).not.toHaveBeenCalled();
  });

  it("delivers a named key after the text typed before it", async () => {
    const watch = openingWatch();
    watchTerminalMock.mockImplementation(watch.open);
    const { answers, sent } = slowInput();
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();

    terminalInstances[0].dataHandler?.("ls");
    const enter = new KeyboardEvent("keydown", { key: "Enter", cancelable: true });
    expect(terminalInstances[0].keyHandler?.(enter)).toBe(false);
    terminalInstances[0].dataHandler?.("pwd");
    for (let i = 0; i < 3; i += 1) {
      answers.shift()?.resolve();
      await flushMicrotasks();
    }
    expect(sent).toEqual(["text:ls", "key:Enter", "text:pwd"]);
  });

  it("says so when input had to be given up, without offering to reopen the terminal", async () => {
    const watch = openingWatch();
    watchTerminalMock.mockImplementation(watch.open);
    daemonCallMock.mockImplementation((method: string) => (
      method === "agent.send_input" || method === "agent.key"
        ? Promise.reject(new DaemonRpcError({ code: -32602, message: "window does not belong to lane", data: null }))
        : Promise.resolve(null)
    ));
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();

    const escape = new KeyboardEvent("keydown", { key: "Escape", cancelable: true });
    terminalInstances[0].keyHandler?.(escape);
    await flushMicrotasks();
    expect(screen.getByRole("alert")).toHaveTextContent("Input not delivered: window does not belong to lane");
    expect(screen.queryByRole("button", { name: "Retry now" })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(watchTerminalMock).toHaveBeenCalledTimes(1);
    expect(watch.stop).not.toHaveBeenCalled();
  });

  it("stops reporting unconfirmed input once the pane produces output again", async () => {
    const watch = openingWatch();
    watchTerminalMock.mockImplementation(watch.open);
    const { answers } = slowInput();
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible />);
    await flushMicrotasks();

    terminalInstances[0].dataHandler?.("y");
    await flushMicrotasks();
    answers.shift()?.reject(new DaemonRpcError({ code: -32097, message: "request 'agent.send_input' timed out", data: null }));
    await flushMicrotasks();
    expect(screen.getByRole("status")).toHaveTextContent("Input not confirmed");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    watch.opened[0].bytes(Uint8Array.of(121));
    expect(screen.queryByRole("status")).not.toBeInTheDocument();
  });
});

describe("TerminalPane WebGL renderer", () => {
  it("gets the WebGL renderer back after a lost context, a bounded number of times", async () => {
    watchTerminalMock.mockImplementation(openingWatch().open);
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" renderer="auto" visible />);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(1);

    for (const [index, delay] of WEBGL_RETRY_DELAYS_MS.entries()) {
      webglInstances[index].lose();
      expect(webglInstances[index].disposed).toBe(true);
      await vi.advanceTimersByTimeAsync(delay - 1);
      expect(webglInstances).toHaveLength(index + 1);
      await vi.advanceTimersByTimeAsync(1);
      await flushMicrotasks();
      expect(webglInstances).toHaveLength(index + 2);
    }

    // The budget is spent: the pane stays on the DOM renderer rather than fight for a context.
    webglInstances[WEBGL_RETRY_DELAYS_MS.length].lose();
    await vi.advanceTimersByTimeAsync(600_000);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(WEBGL_RETRY_DELAYS_MS.length + 1);
  });

  it("retries a context lost while hidden when the pane is next shown", async () => {
    watchTerminalMock.mockImplementation(openingWatch().open);
    const [visible, setVisible] = createSignal(true);
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" renderer="auto" visible={visible()} />);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(1);

    setVisible(false);
    webglInstances[0].lose();
    await vi.advanceTimersByTimeAsync(WEBGL_RETRY_DELAYS_MS[0] * 2);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(1);

    setVisible(true);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(2);
    expect(webglInstances[1].disposed).toBe(false);
  });

  it("gives the WebGL context back while hidden for a while and takes one again when shown", async () => {
    watchTerminalMock.mockImplementation(openingWatch().open);
    const [visible, setVisible] = createSignal(true);
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" renderer="auto" visible={visible()} />);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(1);

    // A quick switch away and back keeps the context.
    setVisible(false);
    await vi.advanceTimersByTimeAsync(WEBGL_RELEASE_AFTER_HIDDEN_MS - 1);
    setVisible(true);
    await vi.advanceTimersByTimeAsync(WEBGL_RELEASE_AFTER_HIDDEN_MS);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(1);
    expect(webglInstances[0].disposed).toBe(false);

    // Hidden for good: the context goes back to the browser, the emulator and its stream stay.
    setVisible(false);
    await vi.advanceTimersByTimeAsync(WEBGL_RELEASE_AFTER_HIDDEN_MS);
    await flushMicrotasks();
    expect(webglInstances[0].disposed).toBe(true);
    expect(webglInstances).toHaveLength(1);
    expect(terminalInstances).toHaveLength(1);
    expect(watchTerminalMock).toHaveBeenCalledTimes(1);

    setVisible(true);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(2);
    expect(webglInstances[1].disposed).toBe(false);
    expect(terminalInstances).toHaveLength(1);
    expect(watchTerminalMock).toHaveBeenCalledTimes(1);
  });

  it("does not take a WebGL context for a warm pane until it is shown", async () => {
    watchTerminalMock.mockImplementation(openingWatch().open);
    const [visible, setVisible] = createSignal(false);
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" renderer="auto" visible={visible()} />);
    await flushMicrotasks();
    await vi.advanceTimersByTimeAsync(WEBGL_RELEASE_AFTER_HIDDEN_MS);
    expect(webglInstances).toHaveLength(0);

    setVisible(true);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(1);
  });

  it("drops WebGL at once when the DOM renderer is chosen", async () => {
    watchTerminalMock.mockImplementation(openingWatch().open);
    const [renderer, setRenderer] = createSignal<"auto" | "dom">("auto");
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" renderer={renderer()} visible />);
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(1);

    setRenderer("dom");
    await flushMicrotasks();
    expect(webglInstances[0].disposed).toBe(true);
    setRenderer("auto");
    await flushMicrotasks();
    expect(webglInstances).toHaveLength(2);
  });
});

describe("TerminalPane identity", () => {
  it("keeps its agent, session and view through a fleet poll that misses them", async () => {
    watchTerminalMock.mockImplementation(openingWatch().open);
    daemonCallMock.mockImplementation(async (method: string) => {
      if (method === "agent.prompt") return { dialog: null };
      if (method === "agent.transcript_watch") return { items: [], next_before: null };
      if (method === "agent.command_catalog") return { commands: [], models: [], model_command: null, efforts: [], effort_command: null };
      return null;
    });
    const lane = {
      id: 7,
      repo: { id: 1, name: "fixture" },
      worktree: { branch: "feature/sticky", name: "sticky", path: "/fixture" },
      state: { dirty: { staged: 0, unstaged: 0, untracked: 0 }, ahead: 0, behind: 0 },
      agent_sessions: [{ tmux_window: "lane-7-1", agent: "codex", status: "idle", session_id: "session-abc" }],
    };
    const [lanes, setLanes] = createSignal<unknown[]>([lane]);
    const fleet = { lanes } as unknown as FleetStore;
    render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" visible fleet={fleet} />);
    await flushMicrotasks();
    fireEvent.click(screen.getByRole("button", { name: "Chat" }));
    await flushMicrotasks();
    const draft = screen.getByRole("textbox", { name: "Reply to codex" });
    fireEvent.input(draft, { target: { value: "half a thought" } });
    const transcriptCalls = () => daemonCallMock.mock.calls.filter(([method]) => method === "agent.transcript_watch").length;
    const watches = transcriptCalls();
    const titles = screen.getAllByText("feature/sticky").length;
    expect(titles).toBeGreaterThan(0);
    expect(daemonCallMock).toHaveBeenCalledWith("agent.transcript_watch", expect.objectContaining({ session_id: "session-abc", kind: "codex" }));

    // One poll answers without this window's session, the next without the lane at all.
    setLanes([{ ...lane, agent_sessions: [] }]);
    await flushMicrotasks();
    setLanes([]);
    await flushMicrotasks();

    // Same agent, same composer, same draft, same title: nothing was retargeted.
    expect(screen.getByRole("textbox", { name: "Reply to codex" })).toBe(draft);
    expect(draft).toHaveValue("half a thought");
    expect(screen.getAllByText("feature/sticky")).toHaveLength(titles);
    expect(screen.getByRole("button", { name: "Chat" })).toHaveAttribute("aria-pressed", "true");
    expect(transcriptCalls()).toBe(watches);

    // When the fleet does say something new about this window, the pane follows it.
    setLanes([{ ...lane, agent_sessions: [{ ...lane.agent_sessions[0], agent: "opencode", session_id: null }] }]);
    await flushMicrotasks();
    expect(screen.getByRole("textbox", { name: "Reply to opencode" })).toBeInTheDocument();
  });
});

describe("TerminalPane header containment (bug 5: header can disappear under high-throughput panes)", () => {
  it("always mounts the header bar, and clips the terminal host to its own box below it", async () => {
    watchTerminalMock.mockResolvedValue({
      ack: { cols: 120, rows: 40, generation: 1, sequence: 9 },
      stop: vi.fn().mockResolvedValue(undefined),
    });

    const { container } = render(() => <TerminalPane laneId={7} window="lane-7-1" label="Codex" />);
    await flushMicrotasks();

    // Header render is unconditional in TerminalPane.tsx - no <Show> gates it - so it must
    // always be present regardless of transport/view state.
    expect(screen.getByText("Codex")).toBeInTheDocument();

    const section = container.querySelector("section[aria-label='Codex']");
    expect(section).not.toBeNull();
    // Each pane gets its own stacking context, so a sibling pane's header/canvas can never win a
    // paint-order tie against this one regardless of DOM position.
    expect(section!.classList.contains("isolate")).toBe(true);

    const host = container.querySelector(".terminal-host");
    expect(host).not.toBeNull();
    // The terminal host is clipped at its own box (starting below the h-7 header, `top-7`), not
    // just at the section's full-pane bounds - so an oversized/mis-sized xterm canvas during a
    // burst of live output can't paint upward over the header strip.
    expect(host!.classList.contains("overflow-hidden")).toBe(true);
    expect(host!.classList.contains("top-10")).toBe(true);
  });
});

describe("TerminalPane clickable path links", () => {
  it.each([
    { platform: "MacIntel", modifier: "Cmd", metaKey: true, ctrlKey: false },
    { platform: "Linux x86_64", modifier: "Ctrl", metaKey: false, ctrlKey: true },
    { platform: "Win32", modifier: "Ctrl", metaKey: false, ctrlKey: true },
  ])("verifies path links against file.index and opens on $modifier-click on $platform", async ({ platform, metaKey, ctrlKey }) => {
    // jsdom's default user agent follows the host OS; exercise every modifier explicitly.
    vi.stubGlobal("navigator", { platform });
    watchTerminalMock.mockResolvedValue({
      ack: { cols: 80, rows: 24, generation: 1, sequence: 1 },
      stop: vi.fn().mockResolvedValue(undefined),
    });

    const openAt = vi.fn();
    const isPathInIndex = vi.fn((_laneId: number, path: string) => path === "src/foo.rs");
    const ensureIndex = vi.fn();
    const onEnsureEditorOpen = vi.fn();

    const mockFleet = {
      lanes: () => [{
        id: 1,
        repo: { name: "repo", label: null },
        state: { dirty: { staged: 0, unstaged: 0, untracked: 0 }, ahead: 0, behind: 0 },
        agent_sessions: [],
        worktree: { path: "/tmp/worktree", name: "worktree", branch: "main", is_main: true, id: 1, repo_id: 1 },
      }],
    } as any;

    const mockEditor = {
      openAt,
      isPathInIndex,
      ensureIndex,
    } as any;

    render(() => (
      <TerminalPane
        laneId={1}
        window="lane-1-1"
        label="Terminal"
        fleet={mockFleet}
        editor={mockEditor}
        onEnsureEditorOpen={onEnsureEditorOpen}
      />
    ));
    await vi.waitFor(() => {
      expect(ensureIndex).toHaveBeenCalledWith(1);
      expect((terminalInstances[terminalInstances.length - 1] as any)?.linkProviders.length).toBeGreaterThan(0);
    });

    const termInstance = terminalInstances[terminalInstances.length - 1] as any;

    const provider = termInstance.linkProviders[0];

    termInstance.buffer = {
      active: {
        getLine: (lineIdx: number) => {
          if (lineIdx === 0) {
            return {
              translateToString: () => "error at src/foo.rs:12:4 and src/missing.rs:1",
            };
          }
          return null;
        },
      },
    };

    let providedLinks: any[] | undefined;
    provider.provideLinks(1, (links: any[] | undefined) => {
      providedLinks = links;
    });

    expect(providedLinks).toBeDefined();
    expect(providedLinks).toHaveLength(1);
    expect(providedLinks![0].text).toBe("src/foo.rs:12:4");

    const plainClickEvent = { metaKey: false, ctrlKey: false } as MouseEvent;
    providedLinks![0].activate(plainClickEvent, "src/foo.rs:12:4");
    expect(openAt).not.toHaveBeenCalled();
    expect(onEnsureEditorOpen).not.toHaveBeenCalled();

    const wrongModifierEvent = { metaKey: !metaKey, ctrlKey: !ctrlKey } as MouseEvent;
    providedLinks![0].activate(wrongModifierEvent, "src/foo.rs:12:4");
    expect(openAt).not.toHaveBeenCalled();
    expect(onEnsureEditorOpen).not.toHaveBeenCalled();

    const modifierClickEvent = { metaKey, ctrlKey } as MouseEvent;
    providedLinks![0].activate(modifierClickEvent, "src/foo.rs:12:4");
    expect(onEnsureEditorOpen).toHaveBeenCalledTimes(1);
    expect(openAt).toHaveBeenCalledWith("src/foo.rs", 12, 4);
  });
});


describe("Terminal / Chat, round 6 item 2 - session targeting", () => {
  it("omits session_id for a non-Claude window even when another window in the same lane has one", async () => {
    watchTerminalMock.mockResolvedValue({ ack: { cols: 80, rows: 24, generation: 1, sequence: 1 }, stop: vi.fn().mockResolvedValue(undefined) });
    daemonCallMock.mockImplementation(async (method: string) => {
      if (method === "agent.capture") return { content: "" };
      if (method === "agent.prompt") return { dialog: null };
      if (method === "agent.transcript_watch") return { items: [], next_before: null };
      return null;
    });
    const mockFleet = {
      lanes: () => [{
        id: 1,
        repo: { name: "repo", label: null },
        state: { dirty: { staged: 0, unstaged: 0, untracked: 0 }, ahead: 0, behind: 0 },
        worktree: { path: "/tmp/worktree", name: "worktree", branch: "main", is_main: true, id: 1, repo_id: 1 },
        agent_sessions: [
          { agent: "claude-code", tmux_window: "lane-1-1", session_id: "claude-session-abc" },
          { agent: "antigravity", tmux_window: "lane-1-2", session_id: null },
        ],
      }],
    } as any;
    render(() => <TerminalPane laneId={1} window="lane-1-2" label="antigravity" fleet={mockFleet} renderer="dom" visible focused />);
    await flushMicrotasks();
    fireEvent.click(screen.getByRole("button", { name: "Chat" }));
    await flushMicrotasks();
    const watchCall = daemonCallMock.mock.calls.find(([method, params]) => method === "agent.transcript_watch" && (params as { on?: boolean }).on);
    expect(watchCall?.[1]).toMatchObject({ lane_id: 1, window: "lane-1-2" });
    expect(watchCall?.[1]).not.toHaveProperty("session_id", "claude-session-abc");
    expect((watchCall?.[1] as { session_id?: unknown }).session_id).toBeUndefined();
  });
});

describe("Terminal / Chat", () => {
  it("switches a transcript-less pane without restarting its terminal watch or emulator", async () => {
    watchTerminalMock.mockResolvedValue({ ack: { cols: 80, rows: 24, generation: 1, sequence: 1 }, stop: vi.fn().mockResolvedValue(undefined) });
    daemonCallMock.mockImplementation(async (method: string) => {
      if (method === "agent.capture") return { content: "Waiting at the prompt" };
      if (method === "agent.prompt") return { dialog: null };
      if (method === "agent.transcript_watch") return { items: [{ id: "pane:lane-7", role: "tools", kind: "terminal_block", text: "Waiting at the prompt", at: null }], next_before: null };
      return null;
    });
    render(() => <TerminalPane laneId={7} window="lane-7" label="opencode" renderer="dom" visible focused />);
    await flushMicrotasks();
    const terminal = terminalInstances[terminalInstances.length - 1];
    const count = terminalInstances.length;
    const watchCount = watchTerminalMock.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "Chat" }));
    await flushMicrotasks();
    expect(screen.getByRole("button", { name: "Chat" })).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(screen.getByRole("button", { name: "Terminal" }));
    await flushMicrotasks();
    expect(terminalInstances).toHaveLength(count);
    expect(terminalInstances[terminalInstances.length - 1]).toBe(terminal);
    expect(watchTerminalMock).toHaveBeenCalledTimes(watchCount);
  });

  it("round 6 item 6: does not re-subscribe or re-page the transcript on a Terminal/Chat toggle, only on genuine unmount", async () => {
    watchTerminalMock.mockResolvedValue({ ack: { cols: 80, rows: 24, generation: 1, sequence: 1 }, stop: vi.fn().mockResolvedValue(undefined) });
    const stopWatch = vi.fn().mockResolvedValue(null);
    daemonCallMock.mockImplementation(async (method: string, params?: unknown) => {
      if (method === "agent.capture") return { content: "" };
      if (method === "agent.prompt") return { dialog: null };
      if (method === "agent.transcript_watch") {
        if (!(params as { on?: boolean })?.on) return stopWatch();
        return { items: [{ id: "a1", kind: "assistant", role: "assistant", text: "Answer", at: null }], next_before: null };
      }
      return null;
    });
    const { unmount } = render(() => <TerminalPane laneId={9} window="lane-9" label="codex" renderer="dom" visible focused />);
    await flushMicrotasks();
    fireEvent.click(screen.getByRole("button", { name: "Chat" }));
    await flushMicrotasks();
    await screen.findByText("Answer");
    const watchStarts = () => daemonCallMock.mock.calls.filter(([method, p]) => method === "agent.transcript_watch" && (p as { on?: boolean })?.on).length;
    expect(watchStarts()).toBe(1);
    // Toggling away and back must not tear the watch down at all - the pane is still mounted.
    fireEvent.click(screen.getByRole("button", { name: "Terminal" }));
    await flushMicrotasks();
    expect(stopWatch).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Chat" }));
    await flushMicrotasks();
    await screen.findByText("Answer");
    expect(watchStarts()).toBe(1);
    expect(stopWatch).not.toHaveBeenCalled();
    // Only unmounting the pane entirely (navigating away) tears it down.
    unmount();
    await flushMicrotasks();
    expect(stopWatch).toHaveBeenCalledTimes(1);
  });

  it("round 9: marks chat_clicked with the lane/window on the click that switches into Chat, not on the click back to Terminal", async () => {
    watchTerminalMock.mockResolvedValue({ ack: { cols: 80, rows: 24, generation: 1, sequence: 1 }, stop: vi.fn().mockResolvedValue(undefined) });
    daemonCallMock.mockImplementation(async (method: string) => {
      if (method === "agent.capture") return { content: "" };
      if (method === "agent.prompt") return { dialog: null };
      if (method === "agent.transcript_watch") return { items: [], next_before: null };
      return null;
    });
    render(() => <TerminalPane laneId={11} window="lane-11" label="codex" renderer="dom" visible focused />);
    await flushMicrotasks();
    expect(markChatLatencyMock).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Chat" }));
    await flushMicrotasks();
    expect(markChatLatencyMock).toHaveBeenCalledWith("chat_clicked", { lane_id: 11, window: "lane-11" });
    markChatLatencyMock.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "Terminal" }));
    await flushMicrotasks();
    expect(markChatLatencyMock).not.toHaveBeenCalledWith("chat_clicked", expect.anything());
  });
});

describe("Pane header stability", () => {
  it("keeps the Terminal/Chat picker as the header's last control in both views, so its position cannot depend on view()", async () => {
    watchTerminalMock.mockResolvedValue({ ack: { cols: 80, rows: 24, generation: 1, sequence: 1 }, stop: vi.fn().mockResolvedValue(undefined) });
    daemonCallMock.mockImplementation(async (method: string) => {
      if (method === "agent.capture") return { content: "" };
      if (method === "agent.prompt") return { dialog: null };
      if (method === "agent.transcript_watch") return { items: [], next_before: null };
      return null;
    });
    const { container } = render(() => <TerminalPane laneId={21} window="lane-21" label="codex" renderer="dom" visible focused />);
    await flushMicrotasks();
    expect(screen.queryByText("Use default")).not.toBeInTheDocument();
    const picker = () => container.querySelector(".view-toggle");
    // Right-anchored group: whatever sits after the picker pushes it left. Last child, always.
    expect(picker()?.nextElementSibling).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Chat" }));
    await flushMicrotasks();
    expect(picker()?.nextElementSibling).toBeNull();
    expect(picker()?.previousElementSibling).not.toBeNull();
  });
});

it("reuses the mounted terminal for command controls and returns to the same chat draft", async () => {
  watchTerminalMock.mockResolvedValue({ack:{cols:120,rows:32,generation:1,sequence:1},stop:vi.fn().mockResolvedValue(undefined)});
  daemonCallMock.mockImplementation(async (method: string) => {
    if (method === "agent.prompt") return {dialog:null};
    if (method === "agent.transcript_watch") return {items:[],next_before:null};
    if (method === "agent.command_catalog") return {commands:[],models:[],model_command:null, efforts: [], effort_command: null};
    return null;
  });
  const {container} = render(() => <TerminalPane laneId={7} window="lane-7-1" label="Claude" visible fleet={{lanes:()=>[{id:7,repo:{id:1,name:"fixture"},worktree:{branch:"main",name:"main",path:"/fixture"},state:{dirty:{staged:0,unstaged:0,untracked:0},ahead:0,behind:0},agent_sessions:[{tmux_window:"lane-7-1",agent:"claude-code",status:"idle"}]}]} as unknown as FleetStore} />);
  await flushMicrotasks();
  fireEvent.click(screen.getByRole("button", {name:"Chat"}));
  await flushMicrotasks();
  const draft = screen.getByRole("textbox", {name:"Reply to claude-code"});
  fireEvent.input(draft,{target:{value:"Keep this draft"}});
  const host = container.querySelector(".terminal-host");
  fireEvent.click(screen.getByRole("button", {name:"Agent controls"}));
  await flushMicrotasks();
  expect(screen.getByRole("region", {name:"Agent command controls"})).toBeInTheDocument();
  expect(host).toHaveAttribute("aria-hidden","false");
  expect(terminalInstances).toHaveLength(1);
  expect(watchTerminalMock).toHaveBeenCalledTimes(1);
  fireEvent.click(screen.getByRole("button", {name:"Back to chat"}));
  await flushMicrotasks();
  expect(container.querySelector(".terminal-host")).toBe(host);
  expect(host).toHaveAttribute("aria-hidden","true");
  expect(draft).toHaveValue("Keep this draft");
});

describe("hyperlinks printed in a pane", () => {
  // What xterm hands the link handler: the address the pane chose, and the cells it covers.
  async function mountWithLine(line: string) {
    watchTerminalMock.mockResolvedValue({ack:{cols:120,rows:32,generation:1,sequence:1},stop:vi.fn().mockResolvedValue(undefined)});
    const { openUrl } = await import("@tauri-apps/plugin-opener");
    vi.mocked(openUrl).mockReset().mockResolvedValue(undefined);
    const view = render(() => <TerminalPane laneId={7} window="lane-7-1" label="Shell" visible />);
    await flushMicrotasks();
    const terminal = terminalInstances[terminalInstances.length - 1] as unknown as {
      options: { linkHandler: {
        allowNonHttpProtocols?: boolean;
        activate: (event: MouseEvent, uri: string, range: unknown) => void;
        hover: (event: MouseEvent, uri: string, range: unknown) => void;
        leave: (event: MouseEvent, uri: string, range: unknown) => void;
      } };
      buffer: unknown;
    };
    terminal.buffer = { active: { type: "normal", getLine: (index: number) => index === 0
      ? { translateToString: (_trim: boolean, from = 0, to = line.length) => line.slice(from, to) }
      : undefined } };
    const range = (text: string) => {
      const start = line.indexOf(text);
      return { start: { x: start + 1, y: 1 }, end: { x: start + text.length, y: 1 } };
    };
    const click = (uri: string, text: string) => terminal.options.linkHandler.activate({} as MouseEvent, uri, range(text));
    return { ...view, openUrl: vi.mocked(openUrl), handler: terminal.options.linkHandler, click, range };
  }

  it("leaves xterm's own filter for non-web addresses switched on", async () => {
    const { handler } = await mountWithLine("see the docs");
    expect(handler.allowNonHttpProtocols).toBeUndefined();
  });

  it("opens a web link in its parsed form", async () => {
    const { click, openUrl } = await mountWithLine("see the docs for details");
    click("HTTPS://Example.com/docs", "the docs");
    expect(openUrl).toHaveBeenCalledWith("https://example.com/docs");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("refuses anything that is not a web address, even if xterm lets it through", async () => {
    const { click, openUrl } = await mountWithLine("open the report");
    for (const uri of ["file:///Users/me/report.html", "java\nscript:alert(1)", "mailto:someone@example.com"]) {
      click(uri, "the report");
    }
    expect(openUrl).not.toHaveBeenCalled();
    expect(screen.getByRole("alert")).toHaveTextContent("Link not opened. Only web links open from the terminal.");
  });

  it("shows where a link really goes before opening it when its text names another site", async () => {
    const { click, openUrl } = await mountWithLine("PR: https://github.com/org/repo/pull/7 is ready");
    click("https://evil.example/login", "https://github.com/org/repo/pull/7");
    expect(openUrl).not.toHaveBeenCalled();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "This link goes to https://evil.example/login, not the address it shows. Click it again to open it.",
    );
    click("https://evil.example/login", "https://github.com/org/repo/pull/7");
    expect(openUrl).toHaveBeenCalledTimes(1);
    expect(openUrl).toHaveBeenCalledWith("https://evil.example/login");
    // The notice has done its job once the link opens.
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("opens at once when the text shows the same site it links to", async () => {
    const { click, openUrl } = await mountWithLine("PR: https://github.com/org/repo/pull/7 is ready");
    click("https://github.com/org/repo/pull/7", "https://github.com/org/repo/pull/7");
    expect(openUrl).toHaveBeenCalledWith("https://github.com/org/repo/pull/7");
  });

  it("shows the destination as a tooltip while the link is hovered", async () => {
    const { container, handler, range } = await mountWithLine("see the docs");
    const host = container.querySelector<HTMLElement>(".terminal-host")!;
    handler.hover({} as MouseEvent, "https://example.com/docs", range("the docs"));
    expect(host).toHaveAttribute("title", "https://example.com/docs");
    handler.leave({} as MouseEvent, "https://example.com/docs", range("the docs"));
    expect(host).not.toHaveAttribute("title");
    handler.hover({} as MouseEvent, "file:///etc/passwd", range("the docs"));
    expect(host).not.toHaveAttribute("title");
  });
});
