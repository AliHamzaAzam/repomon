import { invoke } from "@tauri-apps/api/core";

import { OrderedChannel } from "./orderedChannel";
import { DaemonRpcError, RPC_TIMED_OUT, daemonCall, isRpcFailure } from "./rpc";

export type TerminalRenderer = "auto" | "webgl" | "dom";

export interface TerminalTarget {
  laneId: number;
  window: string;
}

export interface TermWatchAck {
  cols: number | null;
  rows: number | null;
  generation: number | null;
  sequence: number | null;
}

export interface TerminalGrid {
  cols: number;
  rows: number;
}

export interface TranslatedKey {
  key: string;
  literal: boolean;
}

const namedKeys: Record<string, string> = {
  Escape: "Escape",
  Enter: "Enter",
  Backspace: "BSpace",
  Tab: "Tab",
  ArrowUp: "Up",
  ArrowDown: "Down",
  ArrowLeft: "Left",
  ArrowRight: "Right",
  Delete: "DC",
  Home: "Home",
  End: "End",
  PageUp: "PageUp",
  PageDown: "PageDown",
};

export function translateKeyboardKey(event: KeyboardEvent): TranslatedKey | null {
  const control = event.ctrlKey;
  const alt = event.altKey;
  if (event.key.length === 1) {
    if (control) return { key: `C-${event.key.toLowerCase()}`, literal: false };
    if (alt) return { key: `M-${event.key}`, literal: false };
    return null;
  }
  let base = namedKeys[event.key];
  if (!base) return null;
  if (event.key === "Tab" && event.shiftKey) base = "BTab";
  return { key: `${control ? "C-" : alt ? "M-" : ""}${base}`, literal: false };
}

/// True when a key event should release focus from the terminal back to the app shell.
/// Shift is required: plain Escape must keep reaching the agent, since Claude Code uses it to
/// interrupt its own work.
export function isTerminalReleaseChord(event: KeyboardEvent): boolean {
  return event.key === "Escape" && event.shiftKey;
}

/// Recognizes Ctrl/Cmd+Shift+F on either platform because the focused terminal already owns both
/// modifiers.
export function isTerminalFindChord(event: KeyboardEvent): boolean {
  return (event.metaKey || event.ctrlKey) && event.shiftKey && event.key.toLowerCase() === "f";
}

/// Converts wheel deltas to signed fractional lines so callers can accumulate trackpad movement
/// proportionally.
export function wheelLines(
  deltaY: number,
  deltaMode: number,
  pageRows: number,
  pixelsPerLine: number,
): number {
  if (!Number.isFinite(deltaY) || deltaY === 0) return 0;
  if (deltaMode === 1) return deltaY; // already in lines
  if (deltaMode === 2) return deltaY * Math.max(1, pageRows); // pages
  return deltaY / Math.max(1, pixelsPerLine); // pixels
}

/// Take one bounded whole-line batch while preserving unsent lines and the fractional remainder.
export function takeWheelBatch(accumulated: number, maxTicks = 40): {
  ticks: number;
  remainder: number;
} {
  const whole = Math.trunc(Number.isFinite(accumulated) ? accumulated : 0);
  const ticks = Math.sign(whole) * Math.min(Math.abs(whole), Math.max(0, maxTicks));
  return { ticks, remainder: accumulated - ticks };
}

/// Map a browser pointer position to a clamped, 1-based terminal cell.
export function terminalPointerCell(
  clientX: number,
  clientY: number,
  left: number,
  top: number,
  width: number,
  height: number,
  cols: number,
  rows: number,
): { col: number; row: number } {
  if (width <= 0 || height <= 0 || cols <= 0 || rows <= 0) return { col: 1, row: 1 };
  const col = Math.floor(((clientX - left) / width) * cols) + 1;
  const row = Math.floor(((clientY - top) / height) * rows) + 1;
  return {
    col: Math.min(cols, Math.max(1, col)),
    row: Math.min(rows, Math.max(1, row)),
  };
}

/// Normalize whatever `invoke` rejected with into a real `Error`, so callers surface the
/// daemon's message instead of stringifying a `{code, message}` object into `[object Object]`.
export function asTransportError(error: unknown): Error {
  if (error instanceof Error) return error;
  if (isRpcFailure(error)) return new DaemonRpcError(error);
  return new Error(typeof error === "string" ? error : "terminal transport unavailable");
}

export interface TermTraceItem {
  ts: number;
  type: string;
  window?: string;
  len: number;
  preview: string;
}

declare global {
  interface Window {
    __REPOMON_TERM_TRACE__?: TermTraceItem[];
  }
}

/** localStorage key that turns the in-page terminal trace on for the next launch. */
export const TERMINAL_TRACE_KEY = "repomon.terminal.trace";

// The trace builds a preview string and keeps up to 4000 entries, for every chunk on the
// terminal's hot path. It is a debugging aid, so it is off unless asked for, and the question is
// asked once at startup rather than per chunk. To turn it on, set `localStorage["repomon.terminal.trace"] = "1"`
// in the webview's devtools and reload, or define `window.__REPOMON_TERM_TRACE__ = []` before the
// app's scripts run (an e2e init script, for instance).
function readTraceFlag(): boolean {
  if (typeof window === "undefined") return false;
  if (Array.isArray(window.__REPOMON_TERM_TRACE__)) return true;
  try {
    return window.localStorage?.getItem(TERMINAL_TRACE_KEY) === "1";
  } catch {
    return false;
  }
}

const traceEnabled = readTraceFlag();

/** Whether the in-page terminal trace is recording. Fixed for the life of the page. */
export function terminalTraceEnabled(): boolean {
  return traceEnabled;
}

export function recordTrace(type: string, windowName: string | undefined, bytes: Uint8Array | string) {
  if (!traceEnabled) return;
  if (!window.__REPOMON_TERM_TRACE__) window.__REPOMON_TERM_TRACE__ = [];
  const raw = typeof bytes === "string" ? new TextEncoder().encode(bytes) : bytes;
  let preview = "";
  for (let i = 0; i < Math.min(raw.length, 128); i++) {
    const b = raw[i];
    if (b === 0x1b) preview += "\\e";
    else if (b === 0x0d) preview += "\\r";
    else if (b === 0x0a) preview += "\\n";
    else if (b === 0x09) preview += "\\t";
    else if (b >= 32 && b <= 126) preview += String.fromCharCode(b);
    else preview += `\\x${b.toString(16).padStart(2, "0")}`;
  }
  window.__REPOMON_TERM_TRACE__.push({
    ts: Date.now(),
    type,
    window: windowName,
    len: raw.length,
    preview,
  });
  if (window.__REPOMON_TERM_TRACE__.length > 4000) {
    window.__REPOMON_TERM_TRACE__.splice(0, 1000);
  }
}

/** What the host says about the stream behind a pane. `stalled`: sync was lost and the repaint
 *  that restores it has not arrived, so what is on screen may be out of date. `closed`: the
 *  daemon ended the stream and nothing more will arrive on this watch. */
export type TerminalStreamState = "live" | "stalled" | "closed";

export type TerminalChannelFrame =
  | { type: "bytes"; bytes: Uint8Array }
  | { type: "grid"; cols: number; rows: number }
  | { type: "state"; state: TerminalStreamState };

const STREAM_STATES: readonly TerminalStreamState[] = ["live", "stalled", "closed"];

export function decodeTerminalChannelFrame(buffer: ArrayBuffer): TerminalChannelFrame | null {
  const frame = new Uint8Array(buffer);
  // A view, not a copy: every channel message arrives in a buffer of its own that nothing else
  // writes to, so the consumer may keep the view for as long as it likes.
  if (frame[0] === 0) return { type: "bytes", bytes: frame.subarray(1) };
  if (frame[0] === 1 && frame.length === 5) {
    const view = new DataView(buffer);
    return { type: "grid", cols: view.getUint16(1), rows: view.getUint16(3) };
  }
  if (frame[0] === 2 && frame.length === 2) {
    const state = STREAM_STATES[frame[1]];
    return state ? { type: "state", state } : null;
  }
  return null;
}

export function createTerminalFrameGate(
  onBytes: (bytes: Uint8Array) => void,
  onGrid: (grid: TerminalGrid) => void = () => undefined,
  onState: (state: TerminalStreamState) => void = () => undefined,
) {
  let active = true;
  let streaming = false;
  let queued: TerminalChannelFrame[] = [];

  const dispatch = (frame: TerminalChannelFrame) => {
    if (frame.type === "bytes") onBytes(frame.bytes);
    else if (frame.type === "grid") onGrid(frame);
    else onState(frame.state);
  };

  return {
    push(frame: TerminalChannelFrame) {
      if (!active) return;
      if (streaming) dispatch(frame);
      else queued.push(frame);
    },
    open() {
      if (!active) return;
      streaming = true;
      for (const frame of queued) dispatch(frame);
      queued = [];
    },
    close() {
      active = false;
      queued = [];
    },
  };
}

export async function watchTerminal(
  target: TerminalTarget,
  onBytes: (bytes: Uint8Array) => void,
  onReady?: (ack: TermWatchAck) => void,
  onGrid?: (grid: TerminalGrid) => void,
  onState?: (state: TerminalStreamState) => void,
  /** Some of this watch's output never arrived, so the screen may be wrong: open a fresh watch. */
  onGap?: () => void,
): Promise<{ ack: TermWatchAck; stop: () => Promise<void> }> {
  const channel = new OrderedChannel<ArrayBuffer>();
  const gate = createTerminalFrameGate(onBytes, onGrid, onState);
  channel.onGap = (skipped) => {
    if (traceEnabled) recordTrace("CHANNEL_GAP", target.window, `${skipped} skipped`);
    onGap?.();
  };
  channel.onmessage = (buffer) => {
    const frame = decodeTerminalChannelFrame(buffer);
    if (!frame) return;
    if (traceEnabled) {
      if (frame.type === "bytes") recordTrace("CHANNEL_ONMESSAGE", target.window, frame.bytes);
      else if (frame.type === "grid") recordTrace("CHANNEL_GRID", target.window, `${frame.cols}x${frame.rows}`);
      else recordTrace("CHANNEL_STATE", target.window, frame.state);
    }
    gate.push(frame);
  };
  let ack: TermWatchAck;
  try {
    ack = await invoke<TermWatchAck>("term_watch", {
      laneId: target.laneId,
      window: target.window,
      onBytes: channel,
    });
  } catch (error) {
    gate.close();
    channel.close();
    throw asTransportError(error);
  }
  // The host can deliver its authoritative repaint before the invoke promise resolves. Resize
  // the emulator to the acknowledged pane grid before releasing any queued frame, including for
  // proactively warmed panes that have never been visible.
  try {
    onReady?.(ack);
  } catch (error) {
    gate.close();
    channel.close();
    await invoke("term_unwatch", { window: target.window }).catch(() => undefined);
    throw error;
  }
  gate.open();
  return {
    ack,
    async stop() {
      gate.close();
      channel.close();
      await invoke("term_unwatch", { window: target.window });
    },
  };
}

/** Delay before watch attempt `attempt` (0-based). Three quick tries cover an agent that is still
 *  booting. After that the pane keeps trying for as long as it is mounted, backing off from two
 *  seconds to thirty so a daemon that is down or starved is not hammered. */
export function terminalWatchRetryDelay(attempt: number): number {
  const quick = [0, 300, 900];
  if (attempt < quick.length) return quick[Math.max(0, attempt)];
  return Math.min(30_000, 2_000 * 2 ** Math.min(attempt - quick.length, 10));
}

/** What a failed input call means for the text it carried. */
export type InputFailureKind =
  /** Not delivered. Sending it again is safe. */
  | "retry"
  /** The daemon holds the request and has not answered. Sending it again could type it twice. */
  | "unconfirmed"
  /** The daemon will never accept it as sent. */
  | "permanent";

export function classifyInputFailure(error: unknown): InputFailureKind {
  const failure = isRpcFailure(error) ? error : null;
  if (failure) {
    // Matching the message too covers a timeout reported by anything but this app's own host.
    if (failure.code === RPC_TIMED_OUT || /timed out/i.test(String(failure.message))) return "unconfirmed";
    if (failure.code === -32601 || failure.code === -32602) return "permanent";
  }
  return "retry";
}

/** How input to a pane is doing, for the pane to show. */
export type InputDelivery =
  | { state: "ok" }
  /** A send is slow or is being retried. Nothing is lost. */
  | { state: "delayed" }
  /** The daemon did not confirm the last input. It may still arrive. */
  | { state: "unconfirmed" }
  /** Retrying was given up. Everything queued was discarded and is named in the count. */
  | { state: "failed"; message: string; dropped: number };

export interface InputCoalescerOptions {
  /** A send in flight this long is reported as delayed. */
  slowAfterMs?: number;
  /** Delay before retry `attempt` (0-based) of input that was not delivered. */
  retryDelayMs?: (attempt: number) => number;
  /** Stop retrying once input has been failing for this long. */
  giveUpAfterMs?: number;
}

const INPUT_SLOW_AFTER_MS = 1_500;
const INPUT_GIVE_UP_AFTER_MS = 30_000;
const inputRetryDelay = (attempt: number) => Math.min(4_000, 250 * 2 ** Math.min(attempt, 10));

type QueuedInput =
  | { kind: "text"; text: string }
  | { kind: "key"; key: TranslatedKey; resolve: () => void; reject: (error: unknown) => void };

/// One ordered queue of everything typed into a pane. Text and named keys go to the daemon in
/// the order they were typed, one call at a time. Input that could not be delivered stays at the
/// front of the queue and is retried, so a slow or briefly unreachable daemon delays typing
/// instead of losing it.
export function createInputCoalescer(
  target: TerminalTarget,
  onDelivery: (delivery: InputDelivery) => void = () => undefined,
  options: InputCoalescerOptions = {},
) {
  // Empirically, a real tmux `send-keys` call on this machine accepts at most 16,331 bytes;
  // the target/window string consumes part of that same argv budget, so keep a wide margin
  // across varying lane/window names and prevent large pastes from stalling the daemon.
  const MAX_INPUT_CHUNK = 8 * 1024;
  const slowAfterMs = options.slowAfterMs ?? INPUT_SLOW_AFTER_MS;
  const giveUpAfterMs = options.giveUpAfterMs ?? INPUT_GIVE_UP_AFTER_MS;
  const retryDelayMs = options.retryDelayMs ?? inputRetryDelay;
  const queue: QueuedInput[] = [];
  let running: Promise<void> | null = null;
  let disposed = false;
  let reported: InputDelivery["state"] = "ok";
  let wakeRetry: (() => void) | undefined;

  function report(delivery: InputDelivery) {
    // A failure is always news. The other states are reported when they change.
    if (delivery.state !== "failed" && delivery.state === reported) return;
    reported = delivery.state;
    if (!disposed) onDelivery(delivery);
  }

  function nextChunk(text: string): string {
    const size = Math.min(MAX_INPUT_CHUNK, text.length);
    // Avoid splitting a UTF-16 surrogate pair at a chunk boundary.
    const end = size > 0 && size < text.length && text.charCodeAt(size - 1) >= 0xd800 && text.charCodeAt(size - 1) <= 0xdbff ? size - 1 : size;
    return text.slice(0, end || size);
  }

  /// Send the head of the queue without removing it. Returns how to remove it once delivered.
  function sendHead(head: QueuedInput): { call: Promise<unknown>; commit: () => void } {
    if (head.kind === "key") {
      return {
        call: daemonCall("agent.key", {
          lane_id: target.laneId,
          window: target.window,
          key: head.key.key,
          literal: head.key.literal,
        }),
        commit: () => {
          queue.shift();
          head.resolve();
        },
      };
    }
    const text = nextChunk(head.text);
    return {
      call: daemonCall("agent.send_input", {
        lane_id: target.laneId,
        window: target.window,
        text,
        enter: false,
      }),
      // Typing during the call lands behind `text` in the same entry, so only the sent prefix
      // goes.
      commit: () => {
        head.text = head.text.slice(text.length);
        if (!head.text) queue.shift();
      },
    };
  }

  function discardQueue(error: unknown): number {
    let dropped = 0;
    for (const item of queue.splice(0)) {
      dropped += item.kind === "text" ? item.text.length : 1;
      if (item.kind === "key") item.reject(error);
    }
    return dropped;
  }

  function pause(ms: number): Promise<void> {
    return new Promise((resolve) => {
      const timer = setTimeout(done, ms);
      function done() {
        clearTimeout(timer);
        wakeRetry = undefined;
        resolve();
      }
      wakeRetry = done;
    });
  }

  // Send the leading keystroke immediately and batch subsequent input during the request round
  // trip.
  async function run() {
    let failingSince: number | null = null;
    let attempt = 0;
    while (queue.length > 0) {
      const { call, commit } = sendHead(queue[0]);
      const slow = setTimeout(() => report({ state: "delayed" }), slowAfterMs);
      try {
        await call;
        clearTimeout(slow);
        commit();
        failingSince = null;
        attempt = 0;
        // The daemon runs one pane's input in order, so this answer also confirms whatever was
        // sent before it.
        if (queue.length === 0) report({ state: "ok" });
      } catch (error) {
        clearTimeout(slow);
        const kind = classifyInputFailure(error);
        if (kind === "unconfirmed") {
          // The daemon has the request and will run it when it gets there. It is not sent again,
          // and what was typed after it follows in order.
          commit();
          report({ state: queue.length > 0 ? "delayed" : "unconfirmed" });
          continue;
        }
        const now = Date.now();
        failingSince ??= now;
        if (disposed || kind === "permanent" || now - failingSince >= giveUpAfterMs) {
          // Give up on everything queued, not only on the input that failed: what was typed
          // after it was typed on the assumption that it went through.
          const dropped = discardQueue(error);
          report({ state: "failed", message: asTransportError(error).message, dropped });
          return;
        }
        report({ state: "delayed" });
        await pause(retryDelayMs(attempt));
        attempt += 1;
      }
    }
  }

  function drain(): Promise<void> {
    if (!running) {
      running = run().finally(() => {
        running = null;
      });
    }
    return running;
  }

  /// Resolves once nothing is queued or in flight: everything was delivered, handed to the
  /// daemon, or given up on.
  async function flush() {
    while (queue.length > 0 || running) await drain();
  }

  function push(text: string) {
    if (!text) return;
    const tail = queue[queue.length - 1];
    if (tail?.kind === "text") tail.text += text;
    else queue.push({ kind: "text", text });
    void drain();
  }

  /// Queue a named key behind everything typed before it. Resolves when the daemon has it,
  /// rejects if it had to be given up.
  function key(translated: TranslatedKey): Promise<void> {
    const sent = new Promise<void>((resolve, reject) => {
      queue.push({ kind: "key", key: translated, resolve, reject });
    });
    void drain();
    return sent;
  }

  /// The pane is going away: what is queued gets one more try, without waiting out a backoff
  /// and without reporting to a pane that is no longer there.
  function dispose() {
    disposed = true;
    wakeRetry?.();
  }

  return { push, flush, key, dispose };
}
