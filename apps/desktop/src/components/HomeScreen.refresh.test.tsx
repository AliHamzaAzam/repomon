import { cleanup, render, screen } from "@solidjs/testing-library";
import { createRoot } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Lane, PullRequestSummary, Repo } from "../bindings";
import { createFleetStore, type FleetSource } from "../stores/fleet";
import { resetPullRequestsForTests } from "../stores/pullRequests";
import HomeScreen from "./HomeScreen";

const rpc = vi.hoisted(() => ({
  headline: (_laneId: number): Promise<string | null> => Promise.resolve(null),
  pullRequests: (): Promise<unknown[]> => Promise.resolve([]),
  calls: [] as Array<{ method: string; params: unknown }>,
}));

vi.mock("../ipc/rpc", () => ({
  daemonCall: (method: string, params: unknown) => {
    rpc.calls.push({ method, params });
    if (method === "agent.detect") return Promise.resolve([{ name: "claude-code", command: "claude", detected: true, default: true, custom: false }]);
    if (method === "lane.headline") return rpc.headline((params as { lane_id: number }).lane_id);
    if (method === "repo.pull_requests") return rpc.pullRequests();
    return Promise.resolve(null);
  },
  subscribeDaemon: () => Promise.resolve(() => undefined),
}));

let focused = true;

beforeEach(() => {
  vi.useFakeTimers();
  focused = true;
  vi.spyOn(document, "hasFocus").mockImplementation(() => focused);
  resetPullRequestsForTests();
  rpc.calls = [];
  rpc.headline = () => Promise.resolve(null);
  rpc.pullRequests = () => Promise.resolve([]);
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function repo(id: number, name: string): Repo {
  return { id, path: `/code/${name}`, name, added_at: "2026-07-20T00:00:00Z", worktree_root_template: null, hidden: false, position: null, label: null, accent: null, description: null };
}

function lane(id: number, name: string): Lane {
  return {
    id, repo: repo(id, name),
    worktree: { id, repo_id: id, path: `/code/${name}`, branch: `branch-${id}`, head: "abc", is_main: false, name: `wt-${id}` },
    state: { worktree_id: id, head: "abc", branch: `branch-${id}`, upstream: null, ahead: 0, behind: 0, dirty: { staged: 0, unstaged: 0, untracked: 0 }, last_commit_at: null, locked: false, prunable: false, last_change_at: null },
    agent_sessions: [], last_activity_at: "2026-09-10T10:00:00Z", pinned: false, role: null,
  };
}

const pr = (number: number, title: string): PullRequestSummary => ({ repo_id: 1, repo_name: "repomon", number, title, url: `https://example.test/pr/${number}`, is_draft: false, updated_at: "2026-09-10T10:00:00Z" });
const calls = (method: string) => rpc.calls.filter((call) => call.method === method);
const settle = async () => { await vi.advanceTimersByTimeAsync(0); await vi.advanceTimersByTimeAsync(0); };

async function mounted(lanes: Lane[]) {
  const source: FleetSource = {
    load: () => Promise.resolve({ repos: lanes.map((item) => item.repo), lanes: lanes.map((item) => ({ ...item })), usage: [], terminals: [], sortReposByActivity: false, sortMode: "default", tabSortMode: "manual" }),
    refreshUsage: () => Promise.resolve(),
    subscribe: () => Promise.resolve(() => undefined),
  };
  const view = createRoot((dispose) => {
    const fleet = createFleetStore(source);
    fleet.start();
    return { fleet, dispose };
  });
  await settle();
  render(() => <HomeScreen fleet={view.fleet} />);
  await settle();
  return { ...view, end: () => { view.fleet.stop(); view.dispose(); } };
}

describe("HomeScreen refreshes", () => {
  it("keeps a lane's headline on screen while it is refetched, and when the refetch fails", async () => {
    rpc.headline = () => Promise.resolve("Fix the flaky login test");
    const view = await mounted([lane(1, "repomon")]);
    try {
      expect(screen.getByText("Fix the flaky login test")).toBeInTheDocument();

      // The next cycle's answer is slow: the title must not fall back to the branch meanwhile.
      let fail!: (cause: Error) => void;
      rpc.headline = () => new Promise((_resolve, reject) => { fail = reject; });
      await vi.advanceTimersByTimeAsync(20_000);
      expect(calls("lane.headline")).toHaveLength(2);
      expect(screen.getByText("Fix the flaky login test")).toBeInTheDocument();
      expect(screen.queryByText("branch-1")).not.toBeInTheDocument();

      fail(new Error("request 'lane.headline' timed out"));
      await settle();
      expect(screen.getByText("Fix the flaky login test")).toBeInTheDocument();

      // A later cycle that answers replaces it.
      rpc.headline = () => Promise.resolve("Ship the login fix");
      await vi.advanceTimersByTimeAsync(20_000);
      expect(screen.getByText("Ship the login fix")).toBeInTheDocument();
    } finally { view.end(); }
  });

  it("asks for a headline once per cycle, however often the fleet updates while it is in flight", async () => {
    rpc.headline = () => new Promise(() => {});
    const view = await mounted([lane(1, "repomon"), lane(2, "mira")]);
    try {
      expect(calls("lane.headline")).toHaveLength(2);
      for (let i = 0; i < 5; i += 1) await view.fleet.refresh();
      // Heartbeats while the answers are outstanding, and a cycle that finds the last one unfinished.
      await vi.advanceTimersByTimeAsync(45_000);
      expect(calls("lane.headline")).toHaveLength(2);
    } finally { view.end(); }
  });

  it("keeps the pull requests it has when a refresh fails, and never fetches them twice at once", async () => {
    rpc.pullRequests = () => Promise.resolve([pr(12, "Fix login")]);
    const view = await mounted([lane(1, "repomon")]);
    try {
      expect(screen.getByText("#12 Fix login")).toBeInTheDocument();
      expect(calls("repo.pull_requests")).toHaveLength(1);

      let fail!: (cause: Error) => void;
      rpc.pullRequests = () => new Promise((_resolve, reject) => { fail = reject; });
      await vi.advanceTimersByTimeAsync(30_000);
      expect(calls("repo.pull_requests")).toHaveLength(2);
      // Still outstanding a whole interval later: no second request piles up behind it.
      await vi.advanceTimersByTimeAsync(30_000);
      expect(calls("repo.pull_requests")).toHaveLength(2);

      fail(new Error("request 'repo.pull_requests' timed out"));
      await settle();
      expect(screen.getByText("#12 Fix login")).toBeInTheDocument();
    } finally { view.end(); }
  });

  it("does not refresh from a window that is not in the foreground, and catches up when it returns", async () => {
    rpc.headline = () => Promise.resolve("First headline");
    rpc.pullRequests = () => Promise.resolve([pr(12, "Fix login")]);
    const view = await mounted([lane(1, "repomon")]);
    try {
      const headlinesBefore = calls("lane.headline").length;
      const prsBefore = calls("repo.pull_requests").length;
      focused = false;
      window.dispatchEvent(new Event("blur"));
      await vi.advanceTimersByTimeAsync(120_000);
      expect(calls("lane.headline")).toHaveLength(headlinesBefore);
      expect(calls("repo.pull_requests")).toHaveLength(prsBefore);

      rpc.headline = () => Promise.resolve("Second headline");
      focused = true;
      window.dispatchEvent(new Event("focus"));
      await settle();
      expect(calls("lane.headline")).toHaveLength(headlinesBefore + 1);
      expect(calls("repo.pull_requests")).toHaveLength(prsBefore + 1);
      expect(screen.getByText("Second headline")).toBeInTheDocument();
    } finally { view.end(); }
  });
});
