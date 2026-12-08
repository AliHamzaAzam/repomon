import { isForeground, startVisibilityPolling } from "./visibilityPolling";
import { createSignal } from "solid-js";

import type { RepomindStatus } from "../bindings";
import { newPlanDocument, planSlugFor } from "../components/repomindDocs";
import { daemonCall, subscribeDaemon, type DaemonEvent } from "../ipc/rpc";
import { keepDaemonSubscribed, type DaemonSubscriptionHandle } from "./daemonSubscribe";

/// How often `repomind.status` is re-read. Matches the fleet heartbeat so the pinned Repomind row
/// never lags the lane rows beside it by a beat.
export const REPOMIND_POLL_MS = 1200;

export interface RepomindSource {
  status(): Promise<RepomindStatus>;
  boot(): Promise<void>;
  export(): Promise<void>;
  subscribe(onEvent: (event: DaemonEvent) => void): Promise<() => void>;
}

export const daemonRepomindSource: RepomindSource = {
  status: () => daemonCall("repomind.status"),
  boot: async () => {
    await daemonCall("repomind.boot");
  },
  export: async () => {
    await daemonCall("repomind.export");
  },
  subscribe: subscribeDaemon,
};

const ACTIVE_PLANS_DIR = "plans/active";

export interface AddGoalOutcome {
  /// The home-relative path the goal was written to.
  path: string;
  /// Whether the primary controller was actually told about the goal.
  told: boolean;
}

/// Notifies the controller before saving a goal so ownership is recorded once, still saving an
/// unassigned goal when notification fails.
export async function addGoal(
  laneId: number,
  title: string,
  intent: string,
): Promise<AddGoalOutcome> {
  const path = `${ACTIVE_PLANS_DIR}/${planSlugFor(title)}.md`;
  let told = true;
  try {
    await daemonCall("repomind.instruct", {
      text: `New goal in ${path}: ${title}. Pick it up.`,
    });
  } catch {
    told = false;
  }
  await daemonCall("file.write", {
    lane_id: laneId,
    path,
    content: newPlanDocument(title, intent, told ? "repomind" : "unassigned"),
  });
  return { path, told };
}

/// The `event.agent.status` payload the daemon broadcasts when a session changes state. Only the
/// window matters here: it says whether the change happened inside the controller lane.
interface AgentStatusEvent {
  window?: unknown;
}

/// Shares home status across sidebar and panel, refreshing on heartbeat and controller activity.
export function createRepomindStore(source: RepomindSource = daemonRepomindSource) {
  const [status, setStatus] = createSignal<RepomindStatus | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal<"boot" | "export" | null>(null);

  let active = false;
  let inFlight = false;
  let token = 0;
  let stopPolling: (() => void) | undefined;
  let refreshTimer: ReturnType<typeof setTimeout> | undefined;
  let subscription: DaemonSubscriptionHandle | undefined;
  // Windows the controller lane owns, kept up to date by the caller so the event filter does not
  // need its own copy of the fleet.
  let controllerWindows: ReadonlySet<string> = new Set();

  function message(cause: unknown): string {
    return cause instanceof Error ? cause.message : String(cause);
  }

  async function refresh() {
    // `repomind.status` walks the home's directories; overlapping calls would queue disk work
    // behind a heartbeat that has already moved on.
    if (!active || inFlight) return;
    inFlight = true;
    const mine = ++token;
    try {
      const next = await source.status();
      // A slower call that resolves after a newer one must not roll the state back.
      if (!active || mine !== token) return;
      setStatus(next);
      setError(null);
    } catch (cause) {
      if (active && mine === token) setError(message(cause));
    } finally {
      inFlight = false;
    }
  }

  /// Tell the store which tmux windows belong to the controller lane, so `event.agent.status` for
  /// one of them can trigger an immediate re-read.
  function setControllerWindows(windows: string[]) {
    controllerWindows = new Set(windows);
  }

  function queueRefresh() {
    if (!active || !isForeground() || refreshTimer !== undefined) return;
    refreshTimer = setTimeout(() => {
      refreshTimer = undefined;
      if (active && isForeground()) void refresh();
    }, 60);
  }

  function onEvent(event: DaemonEvent) {
    // The native forwarder dropped events: whatever this store reacts to may have been among them.
    if (event.method === "event.client.lagged") {
      void refresh();
      return;
    }
    if (event.method === "event.repo.changed") {
      // The daemon sends this for every file an agent writes under any watched repo, naming the
      // path. Only a change inside the repomind home (or one that names no path) can move what
      // this store shows.
      const path = (event.params as { path?: unknown } | null | undefined)?.path;
      const home = status()?.home;
      if (typeof path === "string" && path !== "" && home && !path.startsWith(home)) return;
      queueRefresh();
      return;
    }
    if (event.method.startsWith("event.repomind.")) {
      queueRefresh();
      return;
    }
    if (event.method !== "event.agent.status") return;
    const window = (event.params as AgentStatusEvent).window;
    if (typeof window === "string" && controllerWindows.has(window)) queueRefresh();
  }

  /// Rewrite the boot document, then re-read the status so the panel shows the new size and trim
  /// list rather than the one it was assembled from.
  async function regenerateBoot() {
    setBusy("boot");
    setError(null);
    try {
      await source.boot();
      await refresh();
    } catch (cause) {
      if (active) setError(message(cause));
    } finally {
      setBusy(null);
    }
  }

  /// Run the daemon's one-way export now instead of waiting out its debounce.
  async function runExport() {
    setBusy("export");
    setError(null);
    try {
      await source.export();
      await refresh();
    } catch (cause) {
      if (active) setError(message(cause));
    } finally {
      setBusy(null);
    }
  }

  function start() {
    if (active) return;
    active = true;
    void refresh();
    stopPolling = startVisibilityPolling(() => void refresh(), REPOMIND_POLL_MS);
    subscription = keepDaemonSubscribed(source.subscribe, onEvent, {
      onRecovered: () => void refresh(),
    });
  }

  function stop() {
    active = false;
    if (refreshTimer !== undefined) clearTimeout(refreshTimer);
    refreshTimer = undefined;
    stopPolling?.();
    stopPolling = undefined;
    subscription?.stop();
    subscription = undefined;
  }

  return {
    status,
    error,
    busy,
    dismissError: () => setError(null),
    setControllerWindows,
    refresh,
    regenerateBoot,
    runExport,
    start,
    stop,
  };
}

export type RepomindStore = ReturnType<typeof createRepomindStore>;
