import { describe, expect, it } from "vitest";

import type { AgentSession, Lane } from "../bindings";
import {
  RETAIN_MAX_MS,
  RETAIN_MIN_MISSES,
  RETAIN_MIN_MS,
  createRetentionState,
  expectGone,
  isUnconfirmed,
  laneKey,
  retainLanes,
  retainTerminals,
  windowKey,
} from "./fleetRetention";

function session(window: string | null, overrides: Partial<AgentSession> = {}): AgentSession {
  return {
    id: 1, agent: "claude-code", repo_id: 2, worktree_id: 3, started_at: "", last_activity_at: "", ended_at: null,
    manifest_path: "", tool_call_count: 0, title: null, status: "running", external: false, session_id: window,
    resume_at: null, inferred: false, tmux_window: window, last_message: null, pending_prompt: null, stale: false,
    config_dir: null, custom_label: null, generated_label: null, ...overrides,
  };
}

function lane(id: number, windows: Array<string | null> = []): Lane {
  return {
    id,
    repo: { id: 2, path: "/code/r", name: "r", added_at: "", worktree_root_template: null, hidden: false, position: null, label: null, accent: null, description: null },
    worktree: { id: id + 100, repo_id: 2, path: `/code/r-${id}`, branch: `b${id}`, head: "abc", is_main: false, name: `wt${id}` },
    state: { worktree_id: id + 100, head: "abc", branch: `b${id}`, upstream: null, ahead: 0, behind: 0, dirty: { staged: 0, unstaged: 0, untracked: 0 }, last_commit_at: null, locked: false, prunable: false, last_change_at: null },
    agent_sessions: windows.map((window) => session(window)),
    last_activity_at: "",
    pinned: false,
    role: null,
  };
}

const windowsOf = (lanes: Lane[], id: number) =>
  lanes.find((item) => item.id === id)?.agent_sessions.map((item) => item.tmux_window);

describe("retainLanes", () => {
  it("holds a lane one snapshot left out, in its old position, marked unconfirmed", () => {
    const state = createRetentionState();
    const first = retainLanes([], [lane(1, ["lane-1"]), lane(2, ["lane-2"]), lane(3)], state, 0);
    expect(first.some(isUnconfirmed)).toBe(false);

    const second = retainLanes(first, [lane(1, ["lane-1"]), lane(3)], state, 1_000);
    expect(second.map((item) => item.id)).toEqual([1, 2, 3]);
    expect(isUnconfirmed(second[1])).toBe(true);
    expect(second[1].agent_sessions.every(isUnconfirmed)).toBe(true);
    expect(isUnconfirmed(second[0])).toBe(false);
  });

  it("clears the mark as soon as the lane is reported again", () => {
    const state = createRetentionState();
    const first = retainLanes([], [lane(1, ["lane-1"])], state, 0);
    const held = retainLanes(first, [], state, 1_000);
    const back = retainLanes(held, [lane(1, ["lane-1"])], state, 2_000);
    expect(back.map((item) => item.id)).toEqual([1]);
    expect(isUnconfirmed(back[0])).toBe(false);
    expect(back[0].agent_sessions.some(isUnconfirmed)).toBe(false);
    expect(state.missing.size).toBe(0);
  });

  it("holds a windowed session its lane stopped listing, at the slot it had", () => {
    const state = createRetentionState();
    const first = retainLanes([], [lane(1, ["lane-1", "lane-1-2", "lane-1-3"])], state, 0);
    const second = retainLanes(first, [lane(1, ["lane-1", "lane-1-3"])], state, 1_000);
    expect(windowsOf(second, 1)).toEqual(["lane-1", "lane-1-2", "lane-1-3"]);
    expect(second[0].agent_sessions.map(isUnconfirmed)).toEqual([false, true, false]);
    expect(isUnconfirmed(second[0])).toBe(false);
  });

  it("never holds a session without a window: external and inferred sessions are not panes", () => {
    const state = createRetentionState();
    const first = retainLanes([], [lane(1, ["lane-1", null])], state, 0);
    const second = retainLanes(first, [lane(1, ["lane-1"])], state, 1_000);
    expect(windowsOf(second, 1)).toEqual(["lane-1"]);
  });

  it("needs both enough snapshots and enough time before it believes an absence", () => {
    const state = createRetentionState();
    let current = retainLanes([], [lane(1, ["lane-1"])], state, 0);
    // Many snapshots in a short burst: the count is met, the time is not.
    for (let i = 1; i <= RETAIN_MIN_MISSES + 5; i += 1) {
      current = retainLanes(current, [], state, i * 100);
      expect(current.map((item) => item.id)).toEqual([1]);
    }
    // Time met on a snapshot that also satisfies the count: now it goes.
    current = retainLanes(current, [], state, 100 + RETAIN_MIN_MS);
    expect(current).toEqual([]);
    expect(state.missing.size).toBe(0);
  });

  it("drops at the hard cap even when snapshots are too sparse to reach the count", () => {
    const state = createRetentionState();
    let current = retainLanes([], [lane(1, ["lane-1"])], state, 0);
    current = retainLanes(current, [], state, 1_000);
    expect(current).toHaveLength(1);
    current = retainLanes(current, [], state, 1_000 + RETAIN_MAX_MS);
    expect(current).toEqual([]);
  });

  it("drops at once what the client already knows is gone", () => {
    const state = createRetentionState();
    const first = retainLanes([], [lane(1, ["lane-1", "lane-1-2"]), lane(2, ["lane-2"])], state, 0);
    expectGone(state, [windowKey("lane-1-2"), laneKey(2)], 500);
    const second = retainLanes(first, [lane(1, ["lane-1"])], state, 1_000);
    expect(second.map((item) => item.id)).toEqual([1]);
    expect(windowsOf(second, 1)).toEqual(["lane-1"]);
  });

  it("keeps a removal mark armed across a snapshot that still lists the window", () => {
    const state = createRetentionState();
    const first = retainLanes([], [lane(1, ["lane-1", "lane-1-2"])], state, 0);
    expectGone(state, [windowKey("lane-1-2")], 100);
    // The daemon's cached overlay still lists the window right after the stop.
    const second = retainLanes(first, [lane(1, ["lane-1", "lane-1-2"])], state, 200);
    expect(windowsOf(second, 1)).toEqual(["lane-1", "lane-1-2"]);
    const third = retainLanes(second, [lane(1, ["lane-1"])], state, 1_400);
    expect(windowsOf(third, 1)).toEqual(["lane-1"]);
  });
});

describe("retainTerminals", () => {
  it("holds a shell one listing left out and drops it once the absence is believable", () => {
    const state = createRetentionState();
    const first = retainTerminals([], [{ lane_id: 1, id: "term-1-1" }, { lane_id: 1, id: "term-1-2" }], state, 0);
    let current = retainTerminals(first, [{ lane_id: 1, id: "term-1-2" }], state, 1_000);
    expect(current.map((item) => item.id)).toEqual(["term-1-1", "term-1-2"]);
    expect(current.map(isUnconfirmed)).toEqual([true, false]);
    for (let i = 0; i < RETAIN_MIN_MISSES; i += 1) {
      current = retainTerminals(current, [{ lane_id: 1, id: "term-1-2" }], state, 2_000 + RETAIN_MIN_MS + i);
    }
    expect(current.map((item) => item.id)).toEqual(["term-1-2"]);
  });

  it("drops a shell the operator closed without waiting", () => {
    const state = createRetentionState();
    const first = retainTerminals([], [{ lane_id: 1, id: "term-1-1" }], state, 0);
    expectGone(state, [windowKey("term-1-1")], 10);
    expect(retainTerminals(first, [], state, 20)).toEqual([]);
  });
});
