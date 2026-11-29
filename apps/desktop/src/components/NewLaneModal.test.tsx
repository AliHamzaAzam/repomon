import { cleanup, fireEvent, render, screen } from "@solidjs/testing-library";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { Repo } from "../bindings";
import NewLaneModal from "./NewLaneModal";

const state = vi.hoisted(() => ({
  createError: null as string | null,
  createCalls: [] as Array<{ repo_id: number; branch: string; source_branch?: string }>,
  agents: null as Array<{ name: string; detected: boolean; default: boolean }> | null,
  spawnCalls: [] as Array<{ lane_id: number; agent: string; task?: string }>,
  spawnError: null as string | null,
}));

vi.mock("../ipc/rpc", () => ({
  daemonCall: (method: string, params: unknown) => {
    if (method === "lane.create") {
      state.createCalls.push(params as { repo_id: number; branch: string; source_branch?: string });
      if (state.createError) return Promise.reject(new Error(state.createError));
      return Promise.resolve({ id: 10, repo_id: 1, path: "/tmp/wt" });
    }
    if (method === "agent.detect") return Promise.resolve(state.agents);
    if (method === "agent.spawn") {
      state.spawnCalls.push(params as { lane_id: number; agent: string; task?: string });
      if (state.spawnError) return Promise.reject(new Error(state.spawnError));
      return Promise.resolve({ ok: true });
    }
    return Promise.resolve(null);
  },
}));

afterEach(() => {
  cleanup();
  state.createError = null;
  state.createCalls = [];
  state.agents = null;
  state.spawnCalls = [];
  state.spawnError = null;
});

describe("NewLaneModal error rendering", () => {
  const dummyRepos: Repo[] = [
    { id: 1, name: "repomon", path: "/tmp/repo", hidden: false, added_at: "2026-08-01T00:00:00Z", worktree_root_template: null, position: null, label: null, accent: null, description: null },
  ];

  it("renders friendly error and details when lane creation fails due to missing git", async () => {
    state.createError = "failed to run git worktree add: No such file or directory (os error 2)";

    render(() => (
      <NewLaneModal repos={dummyRepos} onClose={vi.fn()} onDone={vi.fn()} />
    ));

    const branchInput = screen.getByPlaceholderText("feature/my-change");
    fireEvent.input(branchInput, { target: { value: "feature/auth" } });

    const createButton = screen.getByRole("button", { name: "Create lane" });
    fireEvent.click(createButton);

    const friendlyMsg = await screen.findByText(
      "git isn't installed or couldn't be found. Repomon needs git to manage repositories and worktrees",
    );
    expect(friendlyMsg).toBeInTheDocument();
    expect(screen.getByText("Technical details")).toBeInTheDocument();
  });

  it("creates the lane and starts the chosen agent in one step", async () => {
    state.agents = [{ name: "codex", detected: true, default: true }];
    const onDone = vi.fn().mockResolvedValue(undefined);
    const onClose = vi.fn();
    render(() => <NewLaneModal repos={dummyRepos} onClose={onClose} onDone={onDone} />);

    fireEvent.input(screen.getByPlaceholderText("feature/my-change"), { target: { value: "feature/auth" } });
    fireEvent.input(await screen.findByPlaceholderText("Describe what this agent should start on"), { target: { value: "Add login" } });
    fireEvent.click(screen.getByRole("button", { name: "Create lane and start agent" }));

    await vi.waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(state.createCalls).toHaveLength(1);
    expect(state.spawnCalls).toEqual([{ lane_id: 10, agent: "codex", task: "Add login" }]);
    expect(onDone).toHaveBeenCalledWith(10);
  });

  it("keeps the lane and offers a retry when the agent does not start", async () => {
    state.agents = [{ name: "codex", detected: true, default: true }];
    state.spawnError = "tmux refused the window";
    const onClose = vi.fn();
    render(() => <NewLaneModal repos={dummyRepos} onClose={onClose} onDone={vi.fn().mockResolvedValue(undefined)} />);

    fireEvent.input(screen.getByPlaceholderText("feature/my-change"), { target: { value: "feature/auth" } });
    fireEvent.click(await screen.findByRole("button", { name: "Create lane and start agent" }));

    expect(await screen.findByText(/The lane was created, but codex did not start\./)).toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();
    // The retry starts the agent again; it must not create a second lane.
    state.spawnError = null;
    fireEvent.click(screen.getByRole("button", { name: "Retry agent" }));
    await vi.waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(state.createCalls).toHaveLength(1);
    expect(state.spawnCalls).toHaveLength(2);
  });
});
