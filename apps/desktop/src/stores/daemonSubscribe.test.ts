import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { DaemonEvent } from "../ipc/rpc";
import { keepDaemonSubscribed } from "./daemonSubscribe";

describe("keepDaemonSubscribed", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("retries failed startup subscriptions and invokes onRecovered once attached", async () => {
    let attempts = 0;
    let listener: ((event: DaemonEvent) => void) | undefined;
    const unsub = vi.fn();
    const onEvent = vi.fn();
    const onRecovered = vi.fn();

    const sub = keepDaemonSubscribed(
      async (cb) => {
        attempts += 1;
        if (attempts < 3) throw new Error("NOT_CONNECTED");
        listener = cb;
        return unsub;
      },
      onEvent,
      { onRecovered, delaysMs: [100, 200] },
    );

    await sub.ready;
    expect(attempts).toBe(1);
    expect(onRecovered).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(100);
    expect(attempts).toBe(2);
    expect(onRecovered).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(200);
    expect(attempts).toBe(3);
    expect(onRecovered).toHaveBeenCalledTimes(1);

    const payload: DaemonEvent = { jsonrpc: "2.0", method: "event.file.changed", params: { lane_id: 1, path: "a.ts" } };
    listener?.(payload);
    expect(onEvent).toHaveBeenCalledWith(payload);

    sub.stop();
    expect(unsub).toHaveBeenCalledTimes(1);
  });

  it("cancels pending backoff and attaches immediately on retryNow()", async () => {
    let fail = true;
    const unsub = vi.fn();
    const subscribe = vi.fn(async () => {
      if (fail) throw new Error("NOT_CONNECTED");
      return unsub;
    });

    const sub = keepDaemonSubscribed(subscribe, () => undefined, { delaysMs: [10_000] });
    await sub.ready;
    expect(subscribe).toHaveBeenCalledTimes(1);

    fail = false;
    sub.retryNow();
    await Promise.resolve();
    await Promise.resolve();

    expect(subscribe).toHaveBeenCalledTimes(2);
    sub.stop();
    expect(unsub).toHaveBeenCalledTimes(1);
  });

  it("cleans up if stopped while an attach promise is still in flight", async () => {
    let resolveAttach!: (stop: () => void) => void;
    const unsub = vi.fn();
    const sub = keepDaemonSubscribed(
      () => new Promise<() => void>((resolve) => { resolveAttach = resolve; }),
      () => undefined,
    );

    sub.stop();
    resolveAttach(unsub);
    await Promise.resolve();
    await Promise.resolve();

    expect(unsub).toHaveBeenCalledTimes(1);
  });
});
