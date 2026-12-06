import { describe, expect, it, vi } from "vitest";
import { createRoot } from "solid-js";

import type { DaemonEvent, PendingApproval } from "../ipc/rpc";
import { applyApproval, createApprovalStore } from "./approvals";

function held(id: string, status: PendingApproval["status"] = "pending", minute = 0): PendingApproval {
  return {
    id,
    action: "lane.delete",
    params: { lane_id: 4 },
    summary: `Delete lane 4 (${id})`,
    lane_id: 4,
    requested_by: "repomind",
    created_at: `2026-08-13T00:0${minute}:00.000Z`,
    expires_at: `2026-08-13T00:1${minute}:00.000Z`,
    status,
  };
}

function event(method: string, approval: unknown): DaemonEvent {
  return { jsonrpc: "2.0", method: method as `event.${string}`, params: { approval } };
}

describe("approval store", () => {
  it("keeps only the waiting ones, oldest first", () => {
    const list = applyApproval(applyApproval([], held("b", "pending", 2)), held("a", "pending", 1));
    expect(list.map((item) => item.id)).toEqual(["a", "b"]);
    expect(applyApproval(list, held("a", "approved"))).toHaveLength(1);
    expect(applyApproval(list, held("c", "expired"))).toHaveLength(2);
  });

  it("loads the waiting list and follows created and resolved events", async () => {
    let listener: ((event: DaemonEvent) => void) | undefined;
    const { store, dispose } = createRoot((dispose) => ({
      store: createApprovalStore({
        list: async () => ({ approvals: [held("a"), held("old", "rejected")] }),
        subscribe: async (next) => {
          listener = next;
          return () => undefined;
        },
      }),
      dispose,
    }));
    try {
      await store.start();
      expect(store.items().map((item) => item.id)).toEqual(["a"]);
      listener?.(event("event.pending_approval.created", held("b", "pending", 1)));
      expect(store.count()).toBe(2);
      listener?.(event("event.pending_approval.resolved", held("a", "expired")));
      expect(store.items().map((item) => item.id)).toEqual(["b"]);
      listener?.(event("event.message.stored", held("c")));
      expect(store.count()).toBe(1);
    } finally {
      store.stop();
      dispose();
    }
  });

  it("approves and rejects through the daemon and drops the row", async () => {
    let waiting = [held("a"), held("b", "pending", 1)];
    const approve = vi.fn(async (id: string) => {
      waiting = waiting.filter((item) => item.id !== id);
      return { approval: held(id, "approved") };
    });
    const reject = vi.fn(async (id: string) => {
      waiting = waiting.filter((item) => item.id !== id);
      return { approval: held(id, "rejected") };
    });
    const { store, dispose } = createRoot((dispose) => ({
      store: createApprovalStore({
        list: async () => ({ approvals: waiting }),
        approve,
        reject,
        subscribe: async () => () => undefined,
      }),
      dispose,
    }));
    try {
      await store.start();
      await store.approve("a");
      expect(approve).toHaveBeenCalledWith("a");
      expect(store.items().map((item) => item.id)).toEqual(["b"]);
      await store.reject("b");
      expect(reject).toHaveBeenCalledWith("b");
      expect(store.count()).toBe(0);
      expect(store.busy()).toBeNull();
    } finally {
      store.stop();
      dispose();
    }
  });

  it("surfaces a refused approval and re-reads the list", async () => {
    const list = vi.fn(async () => ({ approvals: [] as PendingApproval[] }));
    const { store, dispose } = createRoot((dispose) => ({
      store: createApprovalStore({
        list,
        approve: async () => { throw new Error("approval pa-1 expired"); },
        subscribe: async () => () => undefined,
      }),
      dispose,
    }));
    try {
      await store.start();
      await expect(store.approve("pa-1")).rejects.toThrow("expired");
      expect(list).toHaveBeenCalledTimes(2);
      expect(store.busy()).toBeNull();
    } finally {
      store.stop();
      dispose();
    }
  });

  it("treats a daemon without held actions as an empty list", async () => {
    const { store, dispose } = createRoot((dispose) => ({
      store: createApprovalStore({
        list: async () => { throw new Error("method not found"); },
        subscribe: async () => () => undefined,
      }),
      dispose,
    }));
    try {
      await store.start();
      expect(store.count()).toBe(0);
    } finally {
      store.stop();
      dispose();
    }
  });
});
