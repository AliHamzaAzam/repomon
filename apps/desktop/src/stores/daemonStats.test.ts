import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, createSignal } from "solid-js";

import type { ConnectionSnapshot, DaemonStatus } from "../ipc/connection";
import { createDaemonStats, DAEMON_STATS_REFRESH_MS } from "./daemonStats";

function status(uptime_secs: number, version = "0.11.0"): DaemonStatus {
  return { uptime_secs, repos: 2, lanes: 1479, db_size_bytes: 1, version };
}

function connected(daemon: DaemonStatus, epoch = 1): ConnectionSnapshot {
  return { phase: "connected", endpoint: "/tmp/s", message: null, hint: null, log_path: null, daemon, epoch } as ConnectionSnapshot;
}

const retrying: ConnectionSnapshot = { phase: "retrying", endpoint: "/tmp/s", message: "gone", hint: null, log_path: null, daemon: null };

async function settle() {
  for (let i = 0; i < 5; i++) await Promise.resolve();
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(new Date("2026-12-07T10:00:00Z"));
});

afterEach(() => {
  vi.useRealTimers();
});

describe("daemon stats in the status bar", () => {
  it("counts uptime on between refreshes, even when no new status arrives", async () => {
    await createRoot(async (dispose) => {
      const [connection] = createSignal(connected(status(120)));
      const fetchCurrent = vi.fn(() => new Promise<ConnectionSnapshot>(() => {}));
      const stats = createDaemonStats({ connection, fetchCurrent });
      await settle();
      expect(stats.uptimeSecs()).toBe(120);

      await vi.advanceTimersByTimeAsync(5 * DAEMON_STATS_REFRESH_MS);
      expect(stats.uptimeSecs()).toBe(120 + 150);
      dispose();
    });
  });

  it("asks for a fresh status every 30 s while connected, and no faster", async () => {
    await createRoot(async (dispose) => {
      const [connection, setConnection] = createSignal(connected(status(10)));
      let uptime = 10;
      const fetchCurrent = vi.fn(async () => connected(status(uptime)));
      const stats = createDaemonStats({ connection, fetchCurrent });
      await settle();
      expect(fetchCurrent).toHaveBeenCalledTimes(1);

      // Pushed snapshots that leave the phase and epoch alone do not trigger extra asks.
      setConnection(connected(status(70)));
      setConnection(connected(status(130)));
      await vi.advanceTimersByTimeAsync(DAEMON_STATS_REFRESH_MS - 1);
      expect(fetchCurrent).toHaveBeenCalledTimes(1);

      uptime = 5000;
      await vi.advanceTimersByTimeAsync(1);
      expect(fetchCurrent).toHaveBeenCalledTimes(2);
      expect(stats.uptimeSecs()).toBe(5000);
      dispose();
    });
  });

  it("drops the old daemon on disconnect and asks at once on reconnect", async () => {
    await createRoot(async (dispose) => {
      const [connection, setConnection] = createSignal(connected(status(5400, "0.10.0")));
      let current = connected(status(5400, "0.10.0"));
      const fetchCurrent = vi.fn(async () => current);
      const stats = createDaemonStats({ connection, fetchCurrent });
      await settle();
      expect(stats.status()?.version).toBe("0.10.0");

      setConnection(retrying);
      await settle();
      expect(stats.status()).toBeNull();
      expect(stats.uptimeSecs()).toBeUndefined();

      // The shell reports the reconnect with the new daemon's status, then its store has it too.
      current = connected(status(3, "0.11.0"), 2);
      const calls = fetchCurrent.mock.calls.length;
      setConnection(connected(status(3, "0.11.0"), 2));
      await settle();
      expect(fetchCurrent.mock.calls.length).toBe(calls + 1);
      expect(stats.status()?.version).toBe("0.11.0");
      expect(stats.uptimeSecs()).toBe(3);
      dispose();
    });
  });

  it("a reconnect seen only as a new epoch still asks at once", async () => {
    await createRoot(async (dispose) => {
      const [connection, setConnection] = createSignal(connected(status(5400), 1));
      const fetchCurrent = vi.fn(async () => connected(status(2), 2));
      const stats = createDaemonStats({ connection, fetchCurrent });
      await settle();
      const calls = fetchCurrent.mock.calls.length;

      setConnection(connected(status(5400), 2));
      await settle();
      expect(fetchCurrent.mock.calls.length).toBe(calls + 1);
      expect(stats.uptimeSecs()).toBe(2);
      dispose();
    });
  });
});
