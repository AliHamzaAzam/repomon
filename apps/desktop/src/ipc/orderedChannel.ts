import { SERIALIZE_TO_IPC_FN, transformCallback } from "@tauri-apps/api/core";

/** How long a message that arrived ahead of a missing one waits for it before the gap is skipped. */
export const CHANNEL_GAP_WAIT_MS = 1_000;
/** How many early messages a channel holds while it waits; one more skips the gap at once. */
export const CHANNEL_MAX_PENDING = 256;

type RawChannelMessage<T> = { index: number; message: T } | { index: number; end: true };

export interface OrderedChannelOptions {
  gapWaitMs?: number;
  maxPending?: number;
}

/**
 * A drop-in for Tauri's `Channel` that cannot strand its messages.
 *
 * Tauri's `Channel` delivers messages in index order and parks any that arrive early until the
 * missing index shows up. Its host side can lose an index for good: a payload of 1 KiB or more is
 * fetched in a second IPC round trip whose failure is only logged (`.catch(console.error)`), and
 * an `eval` that fails still consumes its index. After one lost message the stock channel parks
 * every later message for the rest of its life and delivers none of them. On a terminal watch
 * behind a busy agent that is every frame it prints: the pane stops updating while the webview
 * keeps all of it (62 GB overnight).
 *
 * This channel keeps the ordering, but waits for a missing index only `gapWaitMs`, or until
 * `maxPending` messages are parked, then skips it, delivers what it holds, and reports how many
 * messages it gave up on through `onGap` so the owner can resync. A skipped message that turns up
 * later is dropped. It serializes exactly as Tauri's `Channel` does, so the host is unchanged.
 */
export class OrderedChannel<T> {
  readonly id: number;
  onmessage: (message: T) => void = () => undefined;
  onGap: (skipped: number) => void = () => undefined;

  private next = 0;
  private readonly pending = new Map<number, T>();
  private endIndex: number | undefined;
  private gapTimer: ReturnType<typeof setTimeout> | undefined;
  private closed = false;
  private readonly gapWaitMs: number;
  private readonly maxPending: number;

  constructor(options: OrderedChannelOptions = {}) {
    this.gapWaitMs = options.gapWaitMs ?? CHANNEL_GAP_WAIT_MS;
    this.maxPending = options.maxPending ?? CHANNEL_MAX_PENDING;
    this.id = transformCallback((raw: RawChannelMessage<T>) => this.receive(raw));
  }

  /** Messages parked while an earlier one is missing. */
  get pendingCount(): number {
    return this.pending.size;
  }

  private receive(raw: RawChannelMessage<T>) {
    if (this.closed) return;
    if ("end" in raw) {
      this.endIndex = raw.index;
    } else if (raw.index === this.next) {
      this.deliver(raw.message);
      this.drain();
    } else if (raw.index > this.next) {
      this.pending.set(raw.index, raw.message);
      if (this.pending.size > this.maxPending) this.skipGap();
      else this.armGapTimer();
    }
    // An index below `next` belongs to a gap that was already skipped: drop it.
    this.endIfDone();
  }

  private deliver(message: T) {
    this.next += 1;
    this.onmessage(message);
  }

  private drain() {
    while (!this.closed && this.pending.has(this.next)) {
      const message = this.pending.get(this.next) as T;
      this.pending.delete(this.next);
      this.deliver(message);
    }
    if (this.pending.size === 0) this.clearGapTimer();
  }

  private armGapTimer() {
    if (this.gapTimer !== undefined) return;
    this.gapTimer = setTimeout(() => {
      this.gapTimer = undefined;
      this.skipGap();
      this.endIfDone();
    }, this.gapWaitMs);
  }

  private clearGapTimer() {
    if (this.gapTimer === undefined) return;
    clearTimeout(this.gapTimer);
    this.gapTimer = undefined;
  }

  private skipGap() {
    if (this.closed || this.pending.size === 0) return;
    let lowest = Number.POSITIVE_INFINITY;
    for (const index of this.pending.keys()) if (index < lowest) lowest = index;
    const skipped = lowest - this.next;
    this.next = lowest;
    this.clearGapTimer();
    if (skipped > 0) this.onGap(skipped);
    this.drain();
    if (this.pending.size > 0) this.armGapTimer();
  }

  private endIfDone() {
    if (this.endIndex !== undefined && this.next >= this.endIndex) this.close();
  }

  /** Stop delivering and release the callback the host addresses. */
  close() {
    if (this.closed) return;
    this.closed = true;
    this.clearGapTimer();
    this.pending.clear();
    // Tauri installs this on the window (the mocks too); its own `Channel` cleans up the same way.
    (window as { __TAURI_INTERNALS__?: { unregisterCallback?: (id: number) => void } })
      .__TAURI_INTERNALS__?.unregisterCallback?.(this.id);
  }

  [SERIALIZE_TO_IPC_FN]() {
    return `__CHANNEL__:${this.id}`;
  }

  toJSON() {
    return this[SERIALIZE_TO_IPC_FN]();
  }
}
