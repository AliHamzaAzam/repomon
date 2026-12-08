import { createMemo, createSignal } from "solid-js";

import { daemonCall, subscribeDaemon, type DaemonEvent, type PendingApproval } from "../ipc/rpc";
import { keepDaemonSubscribed, type DaemonSubscriptionHandle } from "./daemonSubscribe";

/// Actions repomind asked for that the daemon holds until a person releases them: deleting or
/// merging a lane, or allowing an agent's permission request. The list is the daemon's, kept
/// fresh by `event.pending_approval.created` and `event.pending_approval.resolved`; only the
/// ones still waiting are shown. Approving runs the held call on the daemon, as this app.
interface ApprovalStoreOptions {
  list?: () => Promise<{ approvals: PendingApproval[] }>;
  approve?: (id: string) => Promise<{ approval: PendingApproval }>;
  reject?: (id: string) => Promise<{ approval: PendingApproval }>;
  subscribe?: (onEvent: (event: DaemonEvent) => void) => Promise<() => void>;
}

const EVENTS = new Set(["event.pending_approval.created", "event.pending_approval.resolved"]);

function isPendingApproval(value: unknown): value is PendingApproval {
  return typeof value === "object"
    && value !== null
    && "id" in value
    && typeof value.id === "string"
    && "status" in value
    && typeof value.status === "string"
    && "summary" in value
    && typeof value.summary === "string";
}

/// Merge one approval's latest state into the waiting list, oldest first.
export function applyApproval(current: PendingApproval[], incoming: PendingApproval): PendingApproval[] {
  const rest = current.filter((item) => item.id !== incoming.id);
  if (incoming.status !== "pending") return rest;
  return [...rest, incoming].sort((left, right) => left.created_at.localeCompare(right.created_at));
}

export function createApprovalStore(options: ApprovalStoreOptions = {}) {
  const [items, setItems] = createSignal<PendingApproval[]>([]);
  const [busy, setBusy] = createSignal<string | null>(null);
  const list = options.list ?? (() => daemonCall("pending_approval.list", {}));
  const approveCall = options.approve ?? ((id) => daemonCall("pending_approval.approve", { id }));
  const rejectCall = options.reject ?? ((id) => daemonCall("pending_approval.reject", { id }));
  const subscribe = options.subscribe ?? subscribeDaemon;
  let active = false;
  let subscription: DaemonSubscriptionHandle | undefined;

  const count = createMemo(() => items().length);

  async function refresh() {
    const answer = await list();
    if (!active || !Array.isArray(answer?.approvals)) return;
    setItems(answer.approvals.filter((item) => item.status === "pending"));
  }

  function onEvent(event: DaemonEvent) {
    if (event.method === "event.client.lagged") {
      void refresh().catch(() => undefined);
      return;
    }
    if (!EVENTS.has(event.method)) return;
    const approval = (event.params as { approval?: unknown } | null)?.approval;
    if (isPendingApproval(approval)) {
      setItems((current) => applyApproval(current, approval));
    } else {
      void refresh().catch(() => undefined);
    }
  }

  async function start() {
    if (active) return;
    active = true;
    // An older daemon has no such method: an empty list is the honest answer then.
    await refresh().catch(() => undefined);
    if (!active) return;
    subscription = keepDaemonSubscribed(subscribe, onEvent, {
      onRecovered: () => void refresh().catch(() => undefined),
    });
    await subscription.ready;
  }

  function stop() {
    active = false;
    subscription?.stop();
    subscription = undefined;
  }

  /// Approve or reject one. The row leaves as soon as the daemon answers; a failure (expired,
  /// already resolved, or the held call itself failing) is thrown for the caller to show, and
  /// the list is re-read so it matches the daemon either way.
  async function resolve(id: string, approve: boolean): Promise<PendingApproval> {
    setBusy(id);
    try {
      const answer = await (approve ? approveCall(id) : rejectCall(id));
      setItems((current) => applyApproval(current, answer.approval));
      return answer.approval;
    } finally {
      setBusy(null);
      await refresh().catch(() => undefined);
    }
  }

  return {
    items,
    count,
    busy,
    refresh,
    start,
    stop,
    approve: (id: string) => resolve(id, true),
    reject: (id: string) => resolve(id, false),
  };
}

export type ApprovalStore = ReturnType<typeof createApprovalStore>;
