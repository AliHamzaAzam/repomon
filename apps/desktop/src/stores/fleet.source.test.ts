import { beforeEach, describe, expect, it, vi } from "vitest";

const rpc = vi.hoisted(() => ({ fail: new Set<string>(), calls: [] as string[] }));

vi.mock("../ipc/rpc", () => ({
  subscribeDaemon: async () => () => {},
  daemonCall: (method: string) => {
    rpc.calls.push(method);
    if (rpc.fail.has(method)) return Promise.reject(new Error(`request '${method}' timed out`));
    switch (method) {
      case "repo.list": return Promise.resolve([]);
      case "lane.list": return Promise.resolve([]);
      case "usage.get": return Promise.resolve([{ key: "default", label: "main", age_secs: 1, report: { windows: [] } }]);
      case "terminal.list_all": return Promise.resolve([{ lane_id: 7, id: "term-7-1" }]);
      case "config.get": return Promise.resolve({ sort_repos_by_activity: true, sort_mode: "activity", tab_sort_mode: "manual" });
      case "usage.summary": return Promise.resolve({ totals: { cost_usd: 3.25 } });
      default: return Promise.resolve(null);
    }
  },
}));

import { daemonFleetSource } from "./fleet";

beforeEach(() => {
  rpc.fail.clear();
  rpc.calls = [];
});

describe("daemonFleetSource", () => {
  it("reads every part of the snapshot when the daemon answers", async () => {
    const snapshot = await daemonFleetSource.load();
    expect(snapshot.terminals).toEqual([{ lane_id: 7, id: "term-7-1" }]);
    expect(snapshot.usage).toHaveLength(1);
    expect(snapshot.costToday).toBe(3.25);
    expect(snapshot.sortMode).toBe("activity");
    expect(snapshot.tabSortMode).toBe("manual");
  });

  it("reports a failed optional call as unknown, never as empty", async () => {
    rpc.fail.add("terminal.list_all");
    rpc.fail.add("usage.get");
    rpc.fail.add("usage.summary");
    rpc.fail.add("config.get");
    const snapshot = await daemonFleetSource.load();
    // An empty list would close every shell tab and blank the rate-limits card.
    expect(snapshot.terminals).toBeNull();
    expect(snapshot.usage).toBeNull();
    expect(snapshot.costToday).toBeUndefined();
    expect(snapshot.sortMode).toBeNull();
  });

  it("reads only lanes and shells on a fast load, and says the rest was not read", async () => {
    const snapshot = await daemonFleetSource.load("fast");
    expect(rpc.calls.sort()).toEqual(["lane.list", "terminal.list_all"]);
    expect(snapshot.lanes).toEqual([]);
    expect(snapshot.terminals).toEqual([{ lane_id: 7, id: "term-7-1" }]);
    // Not read, so the store keeps what it has: never an empty list or a reset setting.
    expect(snapshot.repos).toBeNull();
    expect(snapshot.usage).toBeNull();
    expect(snapshot.costToday).toBeUndefined();
    expect(snapshot.sortMode).toBeNull();
    expect(snapshot.tabSortMode).toBeNull();
  });

  it("reads all six parts on a full load", async () => {
    await daemonFleetSource.load("full");
    expect(rpc.calls.sort()).toEqual(["config.get", "lane.list", "repo.list", "terminal.list_all", "usage.get", "usage.summary"]);
  });

  it("still fails the load when the fleet itself cannot be read", async () => {
    rpc.fail.add("lane.list");
    await expect(daemonFleetSource.load()).rejects.toThrow("lane.list");
  });
});
