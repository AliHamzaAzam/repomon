import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { afterEach, describe, expect, it, vi } from "vitest";

import { CHANNEL_GAP_WAIT_MS } from "./orderedChannel";
import { daemonCall, resetDaemonSubscriptionForTests, subscribeDaemon, type DaemonEvent } from "./rpc";

afterEach(() => {
  clearMocks();
  resetDaemonSubscriptionForTests();
});

describe("daemon RPC bridge", () => {
  it("passes typed method parameters through the host", async () => {
    mockIPC((command, args) => {
      expect(command).toBe("daemon_call");
      expect(args).toEqual({
        method: "agent.capture",
        params: { lane_id: 7, window: "lane-7", lines: 30 },
      });
      return { content: "ready" };
    });

    await expect(
      daemonCall("agent.capture", { lane_id: 7, window: "lane-7", lines: 30 }),
    ).resolves.toEqual({ content: "ready" });
  });

  it("exposes daemon error code and replacement data", async () => {
    mockIPC(() => {
      throw { code: -32010, message: "dialog changed", data: { dialog: null } };
    });

    const promise = daemonCall("agent.answer", {
      lane_id: 7,
      choice: 0,
      expect_summary: "old prompt",
    });

    await expect(promise).rejects.toMatchObject({
      name: "DaemonRpcError",
      code: -32010,
      data: { dialog: null },
    });
  });
});

describe("daemon event subscription", () => {
  const event = (method: string): DaemonEvent => ({ jsonrpc: "2.0", method: `event.${method}`, params: {} });

  /** A host that accepts subscriptions and lets the test push events into each one. */
  function host() {
    const channels: Array<{ onmessage: (event: DaemonEvent) => void }> = [];
    mockIPC((command, args) => {
      expect(command).toBe("daemon_subscribe");
      channels.push((args as { onEvent: { onmessage: (event: DaemonEvent) => void } }).onEvent);
      return null;
    });
    return channels;
  }

  it("opens one native subscription however many listeners there are", async () => {
    const channels = host();
    const first = vi.fn();
    const second = vi.fn();
    const third = vi.fn();

    // Stores starting together, and one arriving later.
    const [stopFirst] = await Promise.all([subscribeDaemon(first), subscribeDaemon(second)]);
    const stopThird = await subscribeDaemon(third);
    expect(channels).toHaveLength(1);

    channels[0].onmessage(event("lane.updated"));
    expect(first).toHaveBeenCalledWith(event("lane.updated"));
    expect(second).toHaveBeenCalledTimes(1);
    expect(third).toHaveBeenCalledTimes(1);

    // Unsubscribing removes that listener and nobody else, and never touches the host.
    stopFirst();
    stopThird();
    channels[0].onmessage(event("agent.grid"));
    expect(first).toHaveBeenCalledTimes(1);
    expect(third).toHaveBeenCalledTimes(1);
    expect(second).toHaveBeenCalledTimes(2);

    // A later listener (a store restarted after a reconnect) reuses the same subscription.
    const fourth = vi.fn();
    await subscribeDaemon(fourth);
    expect(channels).toHaveLength(1);
    channels[0].onmessage(event("client.lagged"));
    expect(fourth).toHaveBeenCalledWith(event("client.lagged"));
  });

  it("tells every listener to resync when host events go missing", async () => {
    vi.useFakeTimers();
    let channelId = -1;
    mockIPC((_command, args) => {
      channelId = Number(String((args as { onEvent: { toJSON(): string } }).onEvent.toJSON()).split(":")[1]);
      return null;
    });
    const listener = vi.fn();
    const stop = await subscribeDaemon(listener);
    const run = (window as unknown as { __TAURI_INTERNALS__: { runCallback: (id: number, data: unknown) => void } }).__TAURI_INTERNALS__.runCallback;
    // Event 0 never arrives; event 1 does.
    run(channelId, { index: 1, message: event("lane.updated") });
    expect(listener).not.toHaveBeenCalled();
    vi.advanceTimersByTime(CHANNEL_GAP_WAIT_MS);
    expect(listener.mock.calls.map(([e]) => (e as DaemonEvent).method)).toEqual(["event.client.lagged", "event.lane.updated"]);
    stop();
    vi.useRealTimers();
  });

  it("keeps two subscriptions of the same function independent", async () => {
    const channels = host();
    const listener = vi.fn();
    const stopOne = await subscribeDaemon(listener);
    await subscribeDaemon(listener);

    channels[0].onmessage(event("notification"));
    expect(listener).toHaveBeenCalledTimes(2);

    stopOne();
    stopOne();
    channels[0].onmessage(event("notification"));
    expect(listener).toHaveBeenCalledTimes(3);
  });

  it("lets a listener unsubscribe while an event is being delivered", async () => {
    const channels = host();
    const late = vi.fn();
    let stopLate: () => void = () => undefined;
    await subscribeDaemon(() => stopLate());
    stopLate = await subscribeDaemon(late);

    channels[0].onmessage(event("lane.updated"));
    expect(late).not.toHaveBeenCalled();
  });

  it("rejects when the host cannot subscribe yet and tries again for the next caller", async () => {
    let connected = false;
    const channels: Array<{ onmessage: (event: DaemonEvent) => void }> = [];
    mockIPC((_command, args) => {
      if (!connected) throw { code: -32098, message: "daemon connection is still starting", data: null };
      channels.push((args as { onEvent: { onmessage: (event: DaemonEvent) => void } }).onEvent);
      return null;
    });

    const early = vi.fn();
    await expect(subscribeDaemon(early)).rejects.toMatchObject({ code: -32098 });

    connected = true;
    const listener = vi.fn();
    await subscribeDaemon(listener);
    expect(channels).toHaveLength(1);
    channels[0].onmessage(event("lane.updated"));
    expect(listener).toHaveBeenCalledTimes(1);
    // The caller whose subscription was refused is not left registered behind its back.
    expect(early).not.toHaveBeenCalled();
  });

  it("delivers to the remaining listeners when one throws", async () => {
    vi.useFakeTimers();
    const uncaught = vi.fn();
    process.on("uncaughtException", uncaught);
    try {
      const channels = host();
      const after = vi.fn();
      await subscribeDaemon(() => {
        throw new Error("listener failed");
      });
      await subscribeDaemon(after);

      expect(() => channels[0].onmessage(event("lane.updated"))).not.toThrow();
      expect(after).toHaveBeenCalledTimes(1);
      // The failure still surfaces, outside the dispatch loop.
      await vi.runAllTimersAsync();
      await new Promise<void>((resolve) => process.nextTick(resolve));
      expect(uncaught).toHaveBeenCalledTimes(1);
      expect((uncaught.mock.calls[0][0] as Error).message).toBe("listener failed");
    } finally {
      process.off("uncaughtException", uncaught);
      vi.useRealTimers();
    }
  });
});
