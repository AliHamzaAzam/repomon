import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { afterEach, describe, expect, it, vi } from "vitest";

import { CHANNEL_GAP_WAIT_MS } from "./orderedChannel";
import { DaemonRpcError, RPC_NOT_CONNECTED, RPC_TIMED_OUT } from "./rpc";
import {
  TERMINAL_TRACE_KEY,
  asTransportError,
  classifyInputFailure,
  createInputCoalescer,
  createTerminalFrameGate,
  decodeTerminalChannelFrame,
  isTerminalFindChord,
  isTerminalReleaseChord,
  recordTrace,
  takeWheelBatch,
  terminalPointerCell,
  terminalTraceEnabled,
  terminalWatchRetryDelay,
  translateKeyboardKey,
  watchTerminal,
  wheelLines,
  type InputDelivery,
  type TerminalStreamState,
} from "./term";

const daemonCallMock = vi.hoisted(() => vi.fn().mockResolvedValue(null));
vi.mock("./rpc", async () => {
  const actual = await vi.importActual<typeof import("./rpc")>("./rpc");
  return {
    ...actual,
    daemonCall: (...args: unknown[]) => daemonCallMock(...args),
  };
});

afterEach(() => {
  clearMocks();
  daemonCallMock.mockReset();
  daemonCallMock.mockResolvedValue(null);
  vi.useRealTimers();
});

function key(value: string, modifiers: Partial<KeyboardEvent> = {}): KeyboardEvent {
  return new KeyboardEvent("keydown", { key: value, ...modifiers });
}

describe("asTransportError", () => {
  it("surfaces the daemon message from a structured RpcFailure", () => {
    const error = asTransportError({ code: -32009, message: "terminal 'lane-7' is already watched", data: null });
    expect(error).toBeInstanceOf(DaemonRpcError);
    expect(error.message).toBe("terminal 'lane-7' is already watched");
  });

  it("passes through a plain string rejection", () => {
    expect(asTransportError("boom").message).toBe("boom");
  });

  it("keeps an existing Error untouched", () => {
    const original = new Error("already an error");
    expect(asTransportError(original)).toBe(original);
  });
});

describe("createTerminalFrameGate", () => {
  it("holds the initial repaint until the caller has applied the acknowledged grid", () => {
    const seen: number[] = [];
    const gate = createTerminalFrameGate((bytes) => seen.push(...bytes));
    gate.push({ type: "bytes", bytes: Uint8Array.of(1, 2) });
    expect(seen).toEqual([]);
    gate.open();
    gate.push({ type: "bytes", bytes: Uint8Array.of(3) });
    expect(seen).toEqual([1, 2, 3]);
  });

  it("drops queued and future frames after close", () => {
    const seen: number[] = [];
    const gate = createTerminalFrameGate((bytes) => seen.push(...bytes));
    gate.push({ type: "bytes", bytes: Uint8Array.of(1) });
    gate.close();
    gate.open();
    gate.push({ type: "bytes", bytes: Uint8Array.of(2) });
    expect(seen).toEqual([]);
  });

  it("preserves grid and byte ordering while the initial checkpoint is gated", () => {
    const seen: string[] = [];
    const gate = createTerminalFrameGate(
      (bytes) => seen.push(`bytes:${bytes[0]}`),
      ({ cols, rows }) => seen.push(`grid:${cols}x${rows}`),
    );
    gate.push({ type: "bytes", bytes: Uint8Array.of(1) });
    gate.push({ type: "grid", cols: 120, rows: 40 });
    gate.push({ type: "bytes", bytes: Uint8Array.of(2) });
    gate.open();
    expect(seen).toEqual(["bytes:1", "grid:120x40", "bytes:2"]);
  });

  it("passes stream states through in order with the frames around them", () => {
    const seen: string[] = [];
    const gate = createTerminalFrameGate(
      (bytes) => seen.push(`bytes:${bytes[0]}`),
      ({ cols, rows }) => seen.push(`grid:${cols}x${rows}`),
      (state) => seen.push(`state:${state}`),
    );
    // A slow first repaint: the host says so, then delivers it, then says it is live again.
    gate.push({ type: "state", state: "stalled" });
    gate.push({ type: "grid", cols: 80, rows: 24 });
    gate.push({ type: "bytes", bytes: Uint8Array.of(1) });
    gate.push({ type: "state", state: "live" });
    expect(seen).toEqual([]);
    gate.open();
    gate.push({ type: "state", state: "closed" });
    expect(seen).toEqual(["state:stalled", "grid:80x24", "bytes:1", "state:live", "state:closed"]);
  });

  it("ignores states when the caller does not ask for them", () => {
    const gate = createTerminalFrameGate(() => undefined);
    gate.open();
    expect(() => gate.push({ type: "state", state: "stalled" })).not.toThrow();
  });
});

describe("decodeTerminalChannelFrame", () => {
  it("decodes tagged output and grid frames", () => {
    expect(decodeTerminalChannelFrame(Uint8Array.of(0, 27, 91, 72).buffer)).toEqual({
      type: "bytes",
      bytes: Uint8Array.of(27, 91, 72),
    });
    expect(decodeTerminalChannelFrame(Uint8Array.of(1, 0, 120, 0, 40).buffer)).toEqual({
      type: "grid",
      cols: 120,
      rows: 40,
    });
    expect(decodeTerminalChannelFrame(Uint8Array.of(1, 0).buffer)).toBeNull();
  });

  it("decodes the stream state frame without disturbing the older tags", () => {
    const states: Array<[number, TerminalStreamState]> = [[0, "live"], [1, "stalled"], [2, "closed"]];
    for (const [code, state] of states) {
      expect(decodeTerminalChannelFrame(Uint8Array.of(2, code).buffer)).toEqual({ type: "state", state });
    }
    // A state this build does not know, or a malformed frame, is dropped rather than guessed at.
    expect(decodeTerminalChannelFrame(Uint8Array.of(2, 9).buffer)).toBeNull();
    expect(decodeTerminalChannelFrame(Uint8Array.of(2).buffer)).toBeNull();
    expect(decodeTerminalChannelFrame(Uint8Array.of(2, 0, 0).buffer)).toBeNull();
    expect(decodeTerminalChannelFrame(Uint8Array.of(3, 0).buffer)).toBeNull();
    // Tag 0 is still output, even when its payload happens to look like a state frame.
    expect(decodeTerminalChannelFrame(Uint8Array.of(0, 2).buffer)).toEqual({ type: "bytes", bytes: Uint8Array.of(2) });
  });

  it("hands out output as a view of the message buffer instead of a copy", () => {
    const buffer = Uint8Array.of(0, 104, 105).buffer;
    const frame = decodeTerminalChannelFrame(buffer);
    expect(frame?.type).toBe("bytes");
    const bytes = (frame as { bytes: Uint8Array }).bytes;
    expect(bytes.buffer).toBe(buffer);
    expect(bytes.byteOffset).toBe(1);
    expect(Array.from(bytes)).toEqual([104, 105]);
    // An empty output frame is still a frame.
    expect(decodeTerminalChannelFrame(Uint8Array.of(0).buffer)).toEqual({ type: "bytes", bytes: new Uint8Array(0) });
  });
});

describe("watchTerminal", () => {
  it("delivers bytes, grids and stream states from the host channel in order", async () => {
    const seen: string[] = [];
    let channel: { onmessage: (buffer: ArrayBuffer) => void } | undefined;
    const commands: string[] = [];
    mockIPC((command, args) => {
      commands.push(command);
      if (command === "term_watch") {
        channel = (args as { onBytes: { onmessage: (buffer: ArrayBuffer) => void } }).onBytes;
        // The host reports a slow repaint, then delivers it, before the call itself returns.
        channel.onmessage(Uint8Array.of(2, 1).buffer);
        channel.onmessage(Uint8Array.of(1, 0, 100, 0, 30).buffer);
        channel.onmessage(Uint8Array.of(0, 65).buffer);
        channel.onmessage(Uint8Array.of(2, 0).buffer);
        return { cols: 80, rows: 24, generation: 3, sequence: 7 };
      }
      return null;
    });

    const watch = await watchTerminal(
      { laneId: 7, window: "lane-7" },
      (bytes) => seen.push(`bytes:${bytes[0]}`),
      (ack) => seen.push(`ack:${ack.cols}x${ack.rows}`),
      ({ cols, rows }) => seen.push(`grid:${cols}x${rows}`),
      (state) => seen.push(`state:${state}`),
    );
    expect(seen).toEqual(["ack:80x24", "state:stalled", "grid:100x30", "bytes:65", "state:live"]);

    channel?.onmessage(Uint8Array.of(2, 2).buffer);
    expect(seen[seen.length - 1]).toBe("state:closed");

    await watch.stop();
    expect(commands).toEqual(["term_watch", "term_unwatch"]);
    // Nothing reaches the pane after it stopped watching.
    channel?.onmessage(Uint8Array.of(0, 66).buffer);
    expect(seen[seen.length - 1]).toBe("state:closed");
  });
});

describe("watchTerminal when host output goes missing", () => {
  it("skips the lost frame, keeps the screen moving and asks for a fresh watch", async () => {
    vi.useFakeTimers();
    let channelId = -1;
    mockIPC((command, args) => {
      if (command === "term_watch") {
        channelId = Number(String((args as { onBytes: { toJSON(): string } }).onBytes.toJSON()).split(":")[1]);
        return { cols: 80, rows: 24, generation: 1, sequence: 1 };
      }
      return null;
    });
    const seen: number[] = [];
    const onGap = vi.fn();
    await watchTerminal({ laneId: 7, window: "lane-7" }, (bytes) => seen.push(bytes[0]), undefined, undefined, undefined, onGap);
    const run = (window as unknown as { __TAURI_INTERNALS__: { runCallback: (id: number, data: unknown) => void } }).__TAURI_INTERNALS__.runCallback;
    // Frame 0 was lost on the host (a failed fetch); frames 1 and 2 arrive.
    run(channelId, { index: 1, message: Uint8Array.of(0, 66).buffer });
    run(channelId, { index: 2, message: Uint8Array.of(0, 67).buffer });
    expect(seen).toEqual([]);
    vi.advanceTimersByTime(CHANNEL_GAP_WAIT_MS);
    expect(seen).toEqual([66, 67]);
    expect(onGap).toHaveBeenCalledTimes(1);
  });
});

describe("terminalWatchRetryDelay", () => {
  it("tries quickly three times, then backs off from two seconds to thirty and stays there", () => {
    const delays = Array.from({ length: 10 }, (_, attempt) => terminalWatchRetryDelay(attempt));
    expect(delays).toEqual([0, 300, 900, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000, 30_000]);
    expect(terminalWatchRetryDelay(10_000)).toBe(30_000);
  });
});

describe("terminal trace", () => {
  it("is off unless asked for, so the hot path builds no previews", () => {
    expect(terminalTraceEnabled()).toBe(false);
    recordTrace("XTERM_DIRECT_WRITE", "lane-1", Uint8Array.of(27, 91, 72));
    expect(window.__REPOMON_TERM_TRACE__).toBeUndefined();
  });

  it("records when the flag was set before the app started", async () => {
    window.localStorage.setItem(TERMINAL_TRACE_KEY, "1");
    vi.resetModules();
    try {
      const traced = await import("./term");
      expect(traced.terminalTraceEnabled()).toBe(true);
      traced.recordTrace("XTERM_DIRECT_WRITE", "lane-1", Uint8Array.of(27, 91, 72, 65));
      expect(window.__REPOMON_TERM_TRACE__).toEqual([
        expect.objectContaining({ type: "XTERM_DIRECT_WRITE", window: "lane-1", len: 4, preview: "\\e[HA" }),
      ]);
    } finally {
      window.localStorage.removeItem(TERMINAL_TRACE_KEY);
      delete window.__REPOMON_TERM_TRACE__;
      vi.resetModules();
    }
  });
});

describe("classifyInputFailure", () => {
  const failure = (code: number, message: string) => new DaemonRpcError({ code, message, data: null });

  it("retries input that never reached the daemon or that the daemon could not deliver", () => {
    expect(classifyInputFailure(failure(RPC_NOT_CONNECTED, "daemon connection is still starting"))).toBe("retry");
    expect(classifyInputFailure(failure(-32000, "daemon connection closed"))).toBe("retry");
    expect(classifyInputFailure(failure(-32000, "can't find window: lane-1"))).toBe("retry");
    expect(classifyInputFailure(new Error("ipc unavailable"))).toBe("retry");
    expect(classifyInputFailure("boom")).toBe("retry");
  });

  it("never resends input the daemon may still deliver", () => {
    expect(classifyInputFailure(failure(RPC_TIMED_OUT, "request 'agent.send_input' timed out"))).toBe("unconfirmed");
    // The same failure without the host's code (an older host, say) is recognized by its text.
    expect(classifyInputFailure({ code: -32000, message: "request 'agent.key' timed out", data: null })).toBe("unconfirmed");
  });

  it("gives up at once on input the daemon will never accept", () => {
    expect(classifyInputFailure(failure(-32602, "window does not belong to lane"))).toBe("permanent");
    expect(classifyInputFailure(failure(-32601, "method not found: agent.send_input"))).toBe("permanent");
  });
});

describe("terminal key translation", () => {
  it("lets xterm collect printable runs", () => {
    expect(translateKeyboardKey(key("a"))).toBeNull();
  });

  it("matches tmux control and navigation syntax", () => {
    expect(translateKeyboardKey(key("o", { ctrlKey: true }))).toEqual({ key: "C-o", literal: false });
    expect(translateKeyboardKey(key("ArrowLeft", { altKey: true }))).toEqual({ key: "M-Left", literal: false });
    expect(translateKeyboardKey(key("Tab", { shiftKey: true }))).toEqual({ key: "BTab", literal: false });
    expect(translateKeyboardKey(key("Escape"))).toEqual({ key: "Escape", literal: false });
  });
});

describe("isTerminalReleaseChord", () => {
  it("releases on shift+escape", () => {
    expect(isTerminalReleaseChord(new KeyboardEvent("keydown", { key: "Escape", shiftKey: true }))).toBe(true);
  });

  it("leaves a plain escape for the agent, which uses it to interrupt", () => {
    expect(isTerminalReleaseChord(new KeyboardEvent("keydown", { key: "Escape" }))).toBe(false);
  });

  it("ignores other shifted keys", () => {
    expect(isTerminalReleaseChord(new KeyboardEvent("keydown", { key: "Enter", shiftKey: true }))).toBe(false);
  });
});

describe("isTerminalFindChord", () => {
  it("opens find on Cmd+Shift+F", () => {
    expect(
      isTerminalFindChord(new KeyboardEvent("keydown", { key: "f", metaKey: true, shiftKey: true })),
    ).toBe(true);
  });

  it("also opens find on Ctrl+Shift+F, even on a platform where mod is Cmd", () => {
    expect(
      isTerminalFindChord(new KeyboardEvent("keydown", { key: "f", ctrlKey: true, shiftKey: true })),
    ).toBe(true);
  });

  it("requires shift", () => {
    expect(isTerminalFindChord(new KeyboardEvent("keydown", { key: "f", metaKey: true }))).toBe(false);
  });

  it("ignores plain f", () => {
    expect(isTerminalFindChord(new KeyboardEvent("keydown", { key: "f" }))).toBe(false);
  });
});

describe("wheelLines", () => {
  it("returns signed fractional lines by delta mode", () => {
    expect(wheelLines(-14, 0, 30, 14)).toBe(-1);
    expect(wheelLines(35, 0, 30, 14)).toBeCloseTo(2.5);
    expect(wheelLines(-2, 1, 30, 14)).toBe(-2);
    expect(wheelLines(1, 2, 30, 14)).toBe(30);
  });

  it("returns 0 for empty or invalid deltas", () => {
    expect(wheelLines(0, 0, 30, 14)).toBe(0);
    expect(wheelLines(Number.NaN, 0, 30, 14)).toBe(0);
  });

  it("a tiny trackpad delta is a fraction of a line (not a full line)", () => {
    expect(Math.abs(wheelLines(3, 0, 30, 14))).toBeLessThan(1);
  });
});

describe("takeWheelBatch", () => {
  it("caps one send without discarding the queued tail", () => {
    expect(takeWheelBatch(95.5)).toEqual({ ticks: 40, remainder: 55.5 });
    expect(takeWheelBatch(-95.5)).toEqual({ ticks: -40, remainder: -55.5 });
  });

  it("keeps sub-line movement for a later frame", () => {
    expect(takeWheelBatch(0.75)).toEqual({ ticks: 0, remainder: 0.75 });
  });
});

describe("terminalPointerCell", () => {
  it("maps the pointer to a 1-based terminal cell", () => {
    expect(terminalPointerCell(150, 70, 50, 20, 200, 100, 80, 40)).toEqual({
      col: 41,
      row: 21,
    });
  });

  it("clamps outside positions and invalid geometry", () => {
    expect(terminalPointerCell(-20, 999, 0, 0, 200, 100, 80, 40)).toEqual({
      col: 1,
      row: 40,
    });
    expect(terminalPointerCell(1, 1, 0, 0, 0, 0, 0, 0)).toEqual({ col: 1, row: 1 });
  });
});

describe("createInputCoalescer", () => {
  const target = { laneId: 1, window: "lane-1" };

  it("sends a small paste as a single agent.send_input call", async () => {
    const coalescer = createInputCoalescer(target);
    coalescer.push("hello");
    await coalescer.flush();

    expect(daemonCallMock).toHaveBeenCalledTimes(1);
    expect(daemonCallMock).toHaveBeenCalledWith("agent.send_input", {
      lane_id: 1,
      window: "lane-1",
      text: "hello",
      enter: false,
    });
  });

  it("splits a paste larger than the chunk cap into multiple bounded sends", async () => {
    // Bound paste chunks so large input cannot exceed backend argument limits or stall a single
    // request.
    const big = "x".repeat(40 * 1024); // 40 KiB, > the 8 KiB chunk cap
    const coalescer = createInputCoalescer(target);
    coalescer.push(big);
    await coalescer.flush();

    expect(daemonCallMock).toHaveBeenCalledTimes(5);
    const sentTexts = daemonCallMock.mock.calls.map((call) => (call[1] as { text: string }).text);
    expect(sentTexts.every((text) => text.length <= 8 * 1024)).toBe(true);
    expect(sentTexts.join("")).toBe(big);
  });

  it("never splits a UTF-16 surrogate pair across a chunk boundary", async () => {
    // An astral character (e.g. an emoji) is two UTF-16 code units. Slicing between them
    // would hand the backend two lone, invalid surrogates instead of one valid character.
    const emoji = "\u{1F600}"; // one astral character = a high + low surrogate pair
    const padding = "y".repeat(8 * 1024 - 1); // chunk boundary lands exactly on the pair
    const big = padding + emoji + "z".repeat(10);
    const coalescer = createInputCoalescer(target);
    coalescer.push(big);
    await coalescer.flush();

    const sentTexts = daemonCallMock.mock.calls.map((call) => (call[1] as { text: string }).text);
    expect(sentTexts.join("")).toBe(big);
    for (const text of sentTexts) {
      // A lone surrogate at either edge means the pair was split.
      const firstCode = text.charCodeAt(0);
      const lastCode = text.charCodeAt(text.length - 1);
      expect(lastCode >= 0xd800 && lastCode <= 0xdbff).toBe(false);
      expect(firstCode >= 0xdc00 && firstCode <= 0xdfff).toBe(false);
    }
  });

  it("sends text and named keys in the order they were typed", async () => {
    // "ls", Enter, "pwd", Enter typed faster than the daemon answers. Keys used to wait only
    // for the text queued before them, so text typed after a key could overtake it.
    const order: string[] = [];
    const answers: Array<() => void> = [];
    daemonCallMock.mockImplementation((method: string, params: { text?: string; key?: string }) => {
      order.push(method === "agent.key" ? `key:${params.key}` : `text:${params.text}`);
      return new Promise<null>((resolve) => answers.push(() => resolve(null)));
    });
    const coalescer = createInputCoalescer(target);
    coalescer.push("l");
    coalescer.push("s");
    const enter = coalescer.key({ key: "Enter", literal: false });
    coalescer.push("pwd");
    const secondEnter = coalescer.key({ key: "Enter", literal: false });

    while (answers.length > 0 || order.length < 5) {
      answers.shift()?.();
      await Promise.resolve();
      await Promise.resolve();
    }
    await Promise.all([enter, secondEnter, coalescer.flush()]);
    expect(order).toEqual(["text:l", "text:s", "key:Enter", "text:pwd", "key:Enter"]);
  });

  it("keeps input that was not delivered at the front of the queue and retries it", async () => {
    vi.useFakeTimers();
    const deliveries: InputDelivery[] = [];
    const sent: string[] = [];
    let reachable = false;
    daemonCallMock.mockImplementation(async (_method: string, params: { text: string }) => {
      if (!reachable) throw new DaemonRpcError({ code: RPC_NOT_CONNECTED, message: "daemon connection is still starting", data: null });
      sent.push(params.text);
      return null;
    });
    const coalescer = createInputCoalescer(target, (delivery) => deliveries.push(delivery), { retryDelayMs: () => 100 });

    coalescer.push("git status");
    await vi.advanceTimersByTimeAsync(0);
    // Typed while the first send is failing: it must come out after it, exactly once.
    coalescer.push(" --short");
    await vi.advanceTimersByTimeAsync(250);
    expect(sent).toEqual([]);
    expect(deliveries).toEqual([{ state: "delayed" }]);

    reachable = true;
    await vi.advanceTimersByTimeAsync(100);
    await coalescer.flush();
    expect(sent.join("")).toBe("git status --short");
    expect(deliveries).toEqual([{ state: "delayed" }, { state: "ok" }]);
  });

  it("does not resend input the daemon may still deliver, and keeps sending what follows", async () => {
    vi.useFakeTimers();
    const deliveries: InputDelivery[] = [];
    const sent: string[] = [];
    daemonCallMock.mockImplementation(async (_method: string, params: { text: string }) => {
      sent.push(params.text);
      // The first call outlives the client's ceiling. The daemon still holds it.
      if (sent.length === 1) throw new DaemonRpcError({ code: RPC_TIMED_OUT, message: "request 'agent.send_input' timed out", data: null });
      return null;
    });
    const coalescer = createInputCoalescer(target, (delivery) => deliveries.push(delivery));

    coalescer.push("rm -rf build");
    await vi.advanceTimersByTimeAsync(0);
    await coalescer.flush();
    // Sent once. Typing it again for the user could run the command twice.
    expect(sent).toEqual(["rm -rf build"]);
    expect(deliveries).toEqual([{ state: "unconfirmed" }]);

    coalescer.push("\r");
    await coalescer.flush();
    expect(sent).toEqual(["rm -rf build", "\r"]);
    // The daemon runs one pane's input in order, so this answer confirms the earlier send too.
    expect(deliveries).toEqual([{ state: "unconfirmed" }, { state: "ok" }]);
  });

  it("says input is delayed while a send is slow, without failing it", async () => {
    vi.useFakeTimers();
    const deliveries: InputDelivery[] = [];
    let answer: (() => void) | undefined;
    daemonCallMock.mockImplementation(() => new Promise<null>((resolve) => { answer = () => resolve(null); }));
    const coalescer = createInputCoalescer(target, (delivery) => deliveries.push(delivery), { slowAfterMs: 1_000 });

    coalescer.push("a");
    await vi.advanceTimersByTimeAsync(999);
    expect(deliveries).toEqual([]);
    await vi.advanceTimersByTimeAsync(1);
    expect(deliveries).toEqual([{ state: "delayed" }]);

    answer?.();
    await coalescer.flush();
    expect(deliveries).toEqual([{ state: "delayed" }, { state: "ok" }]);
    expect(daemonCallMock).toHaveBeenCalledTimes(1);
  });

  it("gives up after its ceiling, drops everything queued and says so", async () => {
    vi.useFakeTimers();
    const deliveries: InputDelivery[] = [];
    daemonCallMock.mockRejectedValue(new DaemonRpcError({ code: -32000, message: "daemon connection closed", data: null }));
    const coalescer = createInputCoalescer(target, (delivery) => deliveries.push(delivery), {
      retryDelayMs: () => 1_000,
      giveUpAfterMs: 5_000,
    });

    coalescer.push("echo one");
    const enter = coalescer.key({ key: "Enter", literal: false });
    const enterResult = enter.then(() => "sent", () => "dropped");
    coalescer.push("echo two");

    await vi.advanceTimersByTimeAsync(4_999);
    expect(deliveries).toEqual([{ state: "delayed" }]);
    await vi.advanceTimersByTimeAsync(1);
    await coalescer.flush();

    expect(deliveries).toEqual([
      { state: "delayed" },
      { state: "failed", message: "daemon connection closed", dropped: "echo one".length + 1 + "echo two".length },
    ]);
    await expect(enterResult).resolves.toBe("dropped");
    // Only the head of the queue was ever tried: nothing behind it went out of order.
    expect(daemonCallMock.mock.calls.every((call) => (call[1] as { text?: string }).text === "echo one")).toBe(true);
    const attempts = daemonCallMock.mock.calls.length;

    // The queue is usable again afterwards.
    daemonCallMock.mockResolvedValue(null);
    coalescer.push("x");
    await coalescer.flush();
    expect(daemonCallMock).toHaveBeenCalledTimes(attempts + 1);
    expect(deliveries[deliveries.length - 1]).toEqual({ state: "ok" });
  });

  it("stops at once on input the daemon will never accept", async () => {
    const deliveries: InputDelivery[] = [];
    daemonCallMock.mockRejectedValue(new DaemonRpcError({ code: -32602, message: "window does not belong to lane", data: null }));
    const coalescer = createInputCoalescer(target, (delivery) => deliveries.push(delivery));
    coalescer.push("a");
    await coalescer.flush();
    expect(daemonCallMock).toHaveBeenCalledTimes(1);
    expect(deliveries).toEqual([{ state: "failed", message: "window does not belong to lane", dropped: 1 }]);
  });

  it("makes one last attempt when the pane goes away, and reports to nobody", async () => {
    vi.useFakeTimers();
    const deliveries: InputDelivery[] = [];
    daemonCallMock.mockRejectedValue(new DaemonRpcError({ code: -32000, message: "daemon connection closed", data: null }));
    const coalescer = createInputCoalescer(target, (delivery) => deliveries.push(delivery), { retryDelayMs: () => 60_000 });
    coalescer.push("a");
    await vi.advanceTimersByTimeAsync(0);
    expect(daemonCallMock).toHaveBeenCalledTimes(1);

    coalescer.dispose();
    await coalescer.flush();
    // The backoff was cut short for one more try, and nothing keeps retrying after it.
    expect(daemonCallMock).toHaveBeenCalledTimes(2);
    expect(deliveries).toEqual([{ state: "delayed" }]);
    expect(vi.getTimerCount()).toBe(0);
  });
});
