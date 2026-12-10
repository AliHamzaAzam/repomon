import { Channel } from "@tauri-apps/api/core";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { CHANNEL_GAP_WAIT_MS, CHANNEL_MAX_PENDING, OrderedChannel } from "./orderedChannel";

type Internals = { runCallback: (id: number, data: unknown) => void };
const send = (id: number, index: number, message: unknown) =>
  (window as unknown as { __TAURI_INTERNALS__: Internals }).__TAURI_INTERNALS__.runCallback(id, { index, message });
const end = (id: number, index: number) =>
  (window as unknown as { __TAURI_INTERNALS__: Internals }).__TAURI_INTERNALS__.runCallback(id, { index, end: true });

beforeEach(() => {
  mockIPC(() => null);
  vi.useFakeTimers();
});

afterEach(() => {
  vi.useRealTimers();
  clearMocks();
});

describe("Tauri's own Channel (why OrderedChannel exists)", () => {
  it("delivers nothing after one lost index and keeps every later message", () => {
    const seen: number[] = [];
    const channel = new Channel<number>((message) => seen.push(message));
    // Index 0 never arrives: its fetch failed on the host and was only logged.
    for (let index = 1; index <= 1_000; index += 1) send(channel.id, index, index);
    vi.advanceTimersByTime(60_000);
    expect(seen).toEqual([]);
  });
});

describe("OrderedChannel", () => {
  it("serializes like Tauri's Channel", () => {
    const channel = new OrderedChannel<number>();
    expect(JSON.stringify({ onBytes: channel })).toBe(`{"onBytes":"__CHANNEL__:${channel.id}"}`);
  });

  it("delivers in order and puts early messages back in order", () => {
    const channel = new OrderedChannel<string>();
    const seen: string[] = [];
    channel.onmessage = (message) => seen.push(message);
    send(channel.id, 0, "a");
    send(channel.id, 2, "c");
    send(channel.id, 1, "b");
    expect(seen).toEqual(["a", "b", "c"]);
    expect(channel.pendingCount).toBe(0);
  });

  it("skips a lost message after the wait, delivers the rest and reports the gap", () => {
    const channel = new OrderedChannel<number>();
    const seen: number[] = [];
    const gaps: number[] = [];
    channel.onmessage = (message) => seen.push(message);
    channel.onGap = (skipped) => gaps.push(skipped);
    send(channel.id, 0, 0);
    send(channel.id, 2, 2);
    send(channel.id, 3, 3);
    vi.advanceTimersByTime(CHANNEL_GAP_WAIT_MS - 1);
    expect(seen).toEqual([0]);
    vi.advanceTimersByTime(1);
    expect(seen).toEqual([0, 2, 3]);
    expect(gaps).toEqual([1]);
    expect(channel.pendingCount).toBe(0);
    // Later messages flow straight through again.
    send(channel.id, 4, 4);
    expect(seen).toEqual([0, 2, 3, 4]);
  });

  it("drops a skipped message that turns up late", () => {
    const channel = new OrderedChannel<number>();
    const seen: number[] = [];
    channel.onmessage = (message) => seen.push(message);
    send(channel.id, 1, 1);
    vi.advanceTimersByTime(CHANNEL_GAP_WAIT_MS);
    send(channel.id, 0, 0);
    expect(seen).toEqual([1]);
  });

  it("never holds more than its cap, even before the wait is up", () => {
    const channel = new OrderedChannel<number>();
    let delivered = 0;
    let largest = 0;
    const gaps: number[] = [];
    channel.onmessage = () => { delivered += 1; };
    channel.onGap = (skipped) => gaps.push(skipped);
    // A busy stream with index 0 lost and no time passing.
    for (let index = 1; index <= 10_000; index += 1) {
      send(channel.id, index, index);
      largest = Math.max(largest, channel.pendingCount);
    }
    expect(largest).toBeLessThanOrEqual(CHANNEL_MAX_PENDING);
    expect(gaps).toEqual([1]);
    expect(delivered).toBe(10_000);
  });

  it("closes and unregisters at the host's end marker", () => {
    const channel = new OrderedChannel<number>();
    const seen: number[] = [];
    channel.onmessage = (message) => seen.push(message);
    send(channel.id, 0, 0);
    end(channel.id, 1);
    send(channel.id, 1, 1);
    expect(seen).toEqual([0]);
  });

  it("stops delivering once closed", () => {
    const channel = new OrderedChannel<number>();
    const seen: number[] = [];
    channel.onmessage = (message) => seen.push(message);
    send(channel.id, 1, 1);
    channel.close();
    vi.advanceTimersByTime(CHANNEL_GAP_WAIT_MS);
    expect(seen).toEqual([]);
    expect(channel.pendingCount).toBe(0);
  });
});
