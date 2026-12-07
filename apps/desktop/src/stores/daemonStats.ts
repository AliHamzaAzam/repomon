import { createEffect, createMemo, createSignal, onCleanup, untrack, type Accessor } from "solid-js";

import type { ConnectionSnapshot, DaemonStatus } from "../ipc/connection";

/// How often the footer asks the native shell for the daemon's latest status while connected.
/// The shell probes every few seconds, but a lost or delayed event left the footer on whatever it
/// was first given, so this asks rather than waits. Not faster: it is only a status line.
export const DAEMON_STATS_REFRESH_MS = 30_000;

interface Stamped {
  status: DaemonStatus;
  /// Wall clock when this status was received, so uptime can be advanced locally.
  receivedAt: number;
}

export interface DaemonStatsOptions {
  connection: Accessor<ConnectionSnapshot>;
  /// Reads the native shell's latest snapshot (`connection_status`).
  fetchCurrent: () => Promise<ConnectionSnapshot>;
  refreshMs?: number;
  now?: () => number;
}

/// The daemon status the status bar shows, kept fresh while connected and with an uptime that
/// keeps counting between refreshes.
export function createDaemonStats(options: DaemonStatsOptions) {
  const refreshMs = options.refreshMs ?? DAEMON_STATS_REFRESH_MS;
  const now = options.now ?? Date.now;
  const [latest, setLatest] = createSignal<Stamped | null>(null);
  const [clock, setClock] = createSignal(now());

  const take = (snapshot: ConnectionSnapshot | null | undefined) => {
    if (snapshot?.phase !== "connected" || !snapshot.daemon) return;
    setLatest({ status: snapshot.daemon, receivedAt: now() });
    setClock(now());
  };

  let generation = 0;
  const refresh = () => {
    const asked = generation;
    void options
      .fetchCurrent()
      .then((snapshot) => {
        // A reply from before a disconnect must not bring back the daemon it described.
        if (asked === generation) take(snapshot);
      })
      .catch(() => undefined);
  };

  // Every snapshot the shell pushes is the newest word on the daemon.
  createEffect(() => {
    const snapshot = options.connection();
    untrack(() => take(snapshot));
  });

  // Memos, so a pushed snapshot that changes neither does not restart the interval below.
  const connected = createMemo(() => options.connection().phase === "connected");
  const epoch = createMemo(() => (options.connection() as { epoch?: unknown }).epoch);

  // On every (re)connect, including a reconnect the shell reports only by a new epoch, ask at
  // once and then on a fixed interval for as long as the connection lasts.
  createEffect(() => {
    if (!connected()) {
      generation += 1;
      return;
    }
    epoch();
    untrack(refresh);
    const timer = setInterval(() => {
      setClock(now());
      refresh();
    }, refreshMs);
    onCleanup(() => clearInterval(timer));
  });

  const status = () => (connected() ? latest()?.status ?? null : null);

  /// Uptime as of the last clock tick, counted on from when the status arrived.
  const uptimeSecs = () => {
    const stamped = latest();
    if (!stamped || !connected()) return undefined;
    const elapsed = Math.max(0, Math.floor((clock() - stamped.receivedAt) / 1000));
    return stamped.status.uptime_secs + elapsed;
  };

  return { status, uptimeSecs };
}
