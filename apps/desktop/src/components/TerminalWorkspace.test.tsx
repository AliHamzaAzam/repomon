import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";
import { createRoot } from "solid-js";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import type { AgentSession, Lane, Repo } from "../bindings";
import { createFleetStore, type FleetSource } from "../stores/fleet";
import { createWorkspaceStore } from "../stores/workspace";
import TerminalWorkspace, {
  multitaskRowMinimumFromHeights,
  pruneInvisiblePaneMinimumHeights,
} from "./TerminalWorkspace";

const daemonCallMock = vi.hoisted(() => vi.fn().mockResolvedValue(null));
vi.mock("../ipc/rpc", async () => {
  const actual = await vi.importActual<typeof import("../ipc/rpc")>("../ipc/rpc");
  return { ...actual, daemonCall: (...args: unknown[]) => daemonCallMock(...args) };
});

beforeAll(() => {
  // jsdom gaps the component hits while rendering panes.
  Element.prototype.scrollIntoView = vi.fn();
  HTMLCanvasElement.prototype.getContext = vi.fn(() => null);
});

afterEach(() => {
  cleanup();
  daemonCallMock.mockClear();
});

function session(overrides: Partial<AgentSession> = {}): AgentSession {
  return {
    id: 1,
    agent: "claude-code",
    repo_id: 1,
    worktree_id: 1,
    started_at: "2026-07-20T00:00:00Z",
    last_activity_at: "2026-07-20T00:00:00Z",
    ended_at: null,
    manifest_path: "",
    tool_call_count: 0,
    title: "Ship",
    status: "running",
    external: false,
    session_id: "s1",
    resume_at: null,
    inferred: false,
    tmux_window: "lane-10-1",
    last_message: null,
    pending_prompt: null,
    pending_dialog: null,
    stale: false,
    stalled_since: null,
    subagent_running: null,
    gate: null,
    config_dir: null,
    custom_label: null,
    generated_label: null,
    ...overrides,
  };
}

function lane(sessions: AgentSession[]): Lane {
  const repo: Repo = {
    id: 1,
    name: "repomon",
    path: "/code/repomon",
    added_at: "2026-07-20T00:00:00Z",
    worktree_root_template: null,
    hidden: false,
    position: null,
    label: null,
    accent: null,
    description: null,
  };
  return {
    id: 10,
    repo,
    worktree: { id: 1, repo_id: 1, path: "/code/repomon", branch: "main", head: "abc", is_main: true, name: "main" },
    state: { worktree_id: 1, head: "abc", branch: "main", upstream: null, ahead: 0, behind: 0, dirty: { staged: 0, unstaged: 0, untracked: 0 }, last_commit_at: null, last_change_at: null, locked: false, prunable: false },
    agent_sessions: sessions,
    last_activity_at: "2026-07-20T00:00:00Z",
    pinned: false,
    role: null,
  };
}

async function mountedWorkspace(sessions: AgentSession[], terminals: Array<{ lane_id: number; id: string }> = []) {
  let currentSessions = sessions;
  const source: FleetSource = {
    load: () =>
      Promise.resolve({
        repos: [currentSessions[0] ? lane(currentSessions).repo : lane([]).repo],
        lanes: [lane(currentSessions)],
        usage: [],
        terminals,
        sortReposByActivity: false,
        sortMode: "default",
        tabSortMode: "manual",
      }),
    refreshUsage: () => Promise.resolve(),
    subscribe: () => Promise.resolve(() => undefined),
  };
  const actions = {
    spawn: vi.fn(),
    stopAgent: vi.fn(),
    adoptAgent: vi.fn(),
    rename: vi.fn(),
    setAgentTabOrder: vi.fn().mockResolvedValue(undefined),
  };
  return createRoot(async (dispose) => {
    const fleet = createFleetStore(source);
    const workspace = createWorkspaceStore(fleet);
    fleet.start();
    await waitFor(() => expect(fleet.synced()).toBe(true));
    fleet.setSelectedLaneId(10);
    render(() => <TerminalWorkspace fleet={fleet} actions={actions as never} workspace={workspace} />);
    return {
      fleet,
      workspace,
      actions,
      dispose,
      setSessions: (next: AgentSession[]) => {
        currentSessions = next;
      },
    };
  });
}

describe("terminal workspace tab strip ordering and rename", () => {
  it("keeps split/grid visibility scoped to the selected lane while fleet panes stay warm", async () => {
    const current = lane([
      session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" }),
      session({ id: 2, agent: "claude-code", tmux_window: "lane-10-2", session_id: "s2" }),
    ]);
    const other: Lane = {
      ...lane([session({ id: 3, agent: "opencode", tmux_window: "lane-20-1", session_id: "s3" })]),
      id: 20,
      repo: { ...current.repo, id: 2, name: "other", path: "/code/other" },
      worktree: { ...current.worktree, id: 2, repo_id: 2, name: "feature", branch: "feature", path: "/code/other-feature" },
    };
    const source: FleetSource = {
      load: () => Promise.resolve({
        repos: [current.repo, other.repo],
        lanes: [current, other],
        usage: [],
        terminals: [],
        sortReposByActivity: false,
        sortMode: "default",
        tabSortMode: "activity",
      }),
      refreshUsage: () => Promise.resolve(),
      subscribe: () => Promise.resolve(() => undefined),
    };
    const actions = { spawn: vi.fn(), stopAgent: vi.fn(), adoptAgent: vi.fn(), rename: vi.fn(), setAgentTabOrder: vi.fn() };
    const { dispose } = await createRoot(async (dispose) => {
      const fleet = createFleetStore(source);
      const workspace = createWorkspaceStore(fleet);
      fleet.start();
      await waitFor(() => expect(fleet.synced()).toBe(true));
      fleet.setSelectedLaneId(10);
      workspace.chooseLayout("grid");
      render(() => <TerminalWorkspace fleet={fleet} actions={actions as never} workspace={workspace} />);
      return { dispose };
    });

    await waitFor(() => {
      const viewportCalls = daemonCallMock.mock.calls.filter(([method]) => method === "viewport.set");
      expect(viewportCalls[viewportCalls.length - 1]?.[1]).toMatchObject({ lane_ids: [10] });
    });
    const visiblePanes = [...document.querySelectorAll(".terminal-layout > div")]
      .filter((element) => !element.classList.contains("warm-terminal-hidden"));
    expect(visiblePanes).toHaveLength(2);
    expect(visiblePanes.some((element) => element.querySelector("section")?.getAttribute("aria-label")?.includes("opencode"))).toBe(false);
    dispose();
  });

  it("drags a pill past its neighbor's midpoint to reorder, and commits on release", async () => {
    const { actions, dispose } = await mountedWorkspace([
      session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" }),
      session({ id: 2, agent: "claude-code", tmux_window: "lane-10-2", session_id: "s2" }),
    ]);

    // The reorderable element is the pill DIV wrapping the activate button.
    const codexPill = (await screen.findByText("codex 1")).parentElement!.parentElement!;
    const claudePill =
      screen.getAllByText("claude-code 2")[0].parentElement!.parentElement!;
    // Synthetic horizontal geometry: codex [0,100), claude-code [100,200). Dragging the second
    // pill left past the first's midpoint proves a real reorder.
    Object.defineProperty(codexPill, "getBoundingClientRect", {
      value: () => new DOMRect(0, 0, 100, 28),
      configurable: true,
    });
    Object.defineProperty(claudePill, "getBoundingClientRect", {
      value: () => new DOMRect(100, 0, 100, 28),
      configurable: true,
    });

    fireEvent.pointerDown(claudePill, { button: 0, clientX: 150, clientY: 14, pointerId: 1 });
    fireEvent.pointerMove(window, { clientX: 140, clientY: 14, pointerId: 1 });
    fireEvent.pointerMove(window, { clientX: 40, clientY: 14, pointerId: 1 });
    await new Promise((resolve) =>
      requestAnimationFrame(() => requestAnimationFrame(resolve)),
    );
    expect(actions.setAgentTabOrder).not.toHaveBeenCalled();

    fireEvent.pointerUp(window, { clientX: 40, clientY: 14, pointerId: 1 });
    expect(actions.setAgentTabOrder).toHaveBeenCalledTimes(1);
    expect(actions.setAgentTabOrder).toHaveBeenCalledWith(10, ["win:lane-10-2", "win:lane-10-1"]);
    dispose();
  });

  it("right-clicks an agent pill to open the durable rename flow", async () => {
    const { actions, dispose } = await mountedWorkspace([
      session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" }),
    ]);

    const pill = (await screen.findAllByText("codex 1"))[0];
    fireEvent.contextMenu(pill.parentElement!);

    expect(actions.rename).toHaveBeenCalledWith({
      targetId: "win:lane-10-1",
      sessionId: "s1",
      current: "Codex #1",
    });
    dispose();
  });

  it("renames and arms drag for a managed tab without a transcript id", async () => {
    const { actions, dispose } = await mountedWorkspace([
      session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: null }),
    ]);

    const label = (await screen.findAllByText("codex 1"))[0];
    const pill = label.parentElement!.parentElement!;
    expect(pill.getAttribute("data-reorder-id")).toBe("win:lane-10-1");
    fireEvent.contextMenu(pill);
    expect(actions.rename).toHaveBeenCalledWith({
      targetId: "win:lane-10-1",
      sessionId: null,
      current: "Codex #1",
    });
    dispose();
  });

  it("leaves shell tabs out of reordering and renaming", async () => {
    const { actions, dispose } = await mountedWorkspace(
      [session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" })],
      [{ lane_id: 10, id: "term-abc" }],
    );

    const shellLabel = (await screen.findAllByText("shell abc"))[0];
    const shellTab = shellLabel.parentElement!.parentElement!;
    // Shells get no data-reorder-id, so the pointer primitive never arms on them.
    expect(shellTab.hasAttribute("data-reorder-id")).toBe(false);
    expect(shellTab.getAttribute("draggable")).toBe(null);

    const dragged = screen.getAllByText("codex 1")[0].parentElement!;
    fireEvent.pointerDown(dragged, { button: 0, clientX: 5, clientY: 5, pointerId: 1 });
    fireEvent.pointerMove(window, { clientX: 400, clientY: 5, pointerId: 1 });
    await new Promise((resolve) =>
      requestAnimationFrame(() => requestAnimationFrame(resolve)),
    );
    fireEvent.pointerUp(window, { clientX: 400, clientY: 5, pointerId: 1 });
    fireEvent.contextMenu(shellTab);

    expect(actions.setAgentTabOrder).not.toHaveBeenCalled();
    expect(actions.rename).not.toHaveBeenCalled();
    dispose();
  });

  it("keeps pills fixed when the tab sort mode is activity", async () => {
    // Re-render with the same store machinery but activity mode: the strip renders from the
    // wire order and drops are ignored.
    const source: FleetSource = {
      load: () =>
        Promise.resolve({
          repos: [],
          lanes: [
            lane([
              session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" }),
              session({ id: 2, agent: "claude-code", tmux_window: "lane-10-2", session_id: "s2" }),
            ]),
          ],
          usage: [],
          terminals: [],
          sortReposByActivity: false,
          sortMode: "default",
          tabSortMode: "activity",
        }),
      refreshUsage: () => Promise.resolve(),
      subscribe: () => Promise.resolve(() => undefined),
    };
    const actions = { spawn: vi.fn(), stopAgent: vi.fn(), adoptAgent: vi.fn(), rename: vi.fn(), setAgentTabOrder: vi.fn() };
    const { dispose } = await createRoot(async (dispose) => {
      const fleet = createFleetStore(source);
      const workspace = createWorkspaceStore(fleet);
      fleet.start();
      await waitFor(() => expect(fleet.synced()).toBe(true));
      fleet.setSelectedLaneId(10);
      render(() => <TerminalWorkspace fleet={fleet} actions={actions as never} workspace={workspace} />);
      return { dispose };
    });

    const dragged = await screen.findByText("claude-code 2");
    fireEvent.pointerDown(dragged.parentElement!, { button: 0, clientX: 5, clientY: 5, pointerId: 1 });
    fireEvent.pointerMove(window, { clientX: 400, clientY: 5, pointerId: 1 });
    await new Promise((resolve) =>
      requestAnimationFrame(() => requestAnimationFrame(resolve)),
    );
    fireEvent.pointerUp(window, { clientX: 400, clientY: 5, pointerId: 1 });

    expect(actions.setAgentTabOrder).not.toHaveBeenCalled();
    dispose();
  });

  it("drops a stale optimistic order when the backend order changes externally", async () => {
    const first = session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" });
    const second = session({ id: 2, agent: "claude-code", tmux_window: "lane-10-2", session_id: "s2" });
    const third = session({ id: 3, agent: "opencode", tmux_window: "lane-10-3", session_id: "s3" });
    const { actions, fleet, setSessions, dispose } = await mountedWorkspace([first, second, third]);

    const firstPill = (await screen.findAllByText("codex 1"))[0].parentElement!.parentElement!;
    const secondPill = screen.getAllByText("claude-code 2")[0].parentElement!.parentElement!;
    Object.defineProperty(firstPill, "getBoundingClientRect", {
      value: () => new DOMRect(0, 0, 100, 28), configurable: true,
    });
    Object.defineProperty(secondPill, "getBoundingClientRect", {
      value: () => new DOMRect(100, 0, 100, 28), configurable: true,
    });
    const thirdPill = screen.getAllByText("opencode 3")[0].parentElement!.parentElement!;
    Object.defineProperty(thirdPill, "getBoundingClientRect", {
      value: () => new DOMRect(200, 0, 100, 28), configurable: true,
    });

    fireEvent.pointerDown(secondPill, { button: 0, clientX: 150, clientY: 14, pointerId: 1 });
    fireEvent.pointerMove(window, { clientX: 140, clientY: 14, pointerId: 1 });
    fireEvent.pointerMove(window, { clientX: 40, clientY: 14, pointerId: 1 });
    await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    fireEvent.pointerUp(window, { clientX: 40, clientY: 14, pointerId: 1 });
    expect(actions.setAgentTabOrder).toHaveBeenCalledWith(10, [
      "win:lane-10-2",
      "win:lane-10-1",
      "win:lane-10-3",
    ]);

    // Simulate a fleet refresh with a different authoritative order from the roster popover.
    // The changed backend key must invalidate the strip's prior optimistic order.
    setSessions([third, first, second]);
    await fleet.refresh();
    const tabStrip = screen.getByRole("group", { name: "Lane terminals and actions" });
    expect([...tabStrip.querySelectorAll("[data-reorder-id]")].map((el) => el.getAttribute("data-reorder-id"))).toEqual([
      "win:lane-10-3",
      "win:lane-10-1",
      "win:lane-10-2",
    ]);
    dispose();
  });
});

describe("panes survive what used to unmount them", () => {
  // The pane is a lazy chunk; resolve it once so the waits below measure the workspace, not the import.
  beforeAll(async () => { await import("./TerminalPane"); }, 30_000);

  const paneWrapper = (label: string) =>
    [...document.querySelectorAll<HTMLElement>(".terminal-layout > div")]
      .find((element) => element.querySelector("section")?.getAttribute("aria-label") === label);

  it("keeps the same pane mounted through a snapshot that left its window out", async () => {
    const first = session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" });
    const second = session({ id: 2, agent: "claude-code", tmux_window: "lane-10-2", session_id: "s2" });
    const { fleet, workspace, setSessions, dispose } = await mountedWorkspace([first, second]);
    workspace.chooseLayout("grid");
    workspace.setActiveWindow("lane-10-2");

    await waitFor(() => expect(paneWrapper("claude-code 2")).toBeTruthy());
    const pane = paneWrapper("claude-code 2")!;
    const section = pane.querySelector("section");
    const target = workspace.targets().find((item) => item.window === "lane-10-2");

    // One snapshot omits the window: a busy host, a late probe.
    setSessions([first]);
    await fleet.refresh();
    expect(workspace.targets().find((item) => item.window === "lane-10-2")).toBe(target);
    expect(paneWrapper("claude-code 2")).toBe(pane);
    expect(pane.isConnected).toBe(true);
    expect(pane.classList.contains("warm-terminal-hidden")).toBe(false);
    expect(workspace.activeWindow()).toBe("lane-10-2");
    expect(screen.getAllByText("claude-code 2").length).toBeGreaterThan(0);

    setSessions([first, second]);
    await fleet.refresh();
    expect(paneWrapper("claude-code 2")).toBe(pane);
    // The pane itself, not a remount of it: its terminal, scrollback and draft are the same.
    expect(pane.querySelector("section")).toBe(section);
    expect(workspace.activeWindow()).toBe("lane-10-2");
    dispose();
  });

  it("removes the pane at once when the operator stopped the agent", async () => {
    const first = session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" });
    const second = session({ id: 2, agent: "claude-code", tmux_window: "lane-10-2", session_id: "s2" });
    const { fleet, workspace, setSessions, dispose } = await mountedWorkspace([first, second]);
    workspace.chooseLayout("grid");
    await waitFor(() => expect(paneWrapper("claude-code 2")).toBeTruthy());

    fleet.forget({ window: "lane-10-2" });
    setSessions([first]);
    await fleet.refresh();
    expect(paneWrapper("claude-code 2")).toBeUndefined();
    expect(workspace.targets().map((item) => item.window)).toEqual(["lane-10-1"]);
    dispose();
  });

  it("keeps warm panes mounted while a lane with nothing to show is selected", async () => {
    const busy = lane([session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" })]);
    const empty: Lane = {
      ...lane([]),
      id: 30,
      worktree: { ...busy.worktree, id: 3, name: "quiet", branch: "quiet", path: "/code/repomon-quiet", is_main: false },
    };
    const source: FleetSource = {
      load: () => Promise.resolve({ repos: [busy.repo], lanes: [busy, empty], usage: [], terminals: [], sortReposByActivity: false, sortMode: "default", tabSortMode: "activity" }),
      refreshUsage: () => Promise.resolve(),
      subscribe: () => Promise.resolve(() => undefined),
    };
    const actions = { spawn: vi.fn(), stopAgent: vi.fn(), adoptAgent: vi.fn(), rename: vi.fn(), setAgentTabOrder: vi.fn() };
    const { fleet, dispose } = await createRoot(async (dispose) => {
      const fleet = createFleetStore(source);
      const workspace = createWorkspaceStore(fleet);
      fleet.start();
      await waitFor(() => expect(fleet.synced()).toBe(true));
      fleet.setSelectedLaneId(10);
      render(() => <TerminalWorkspace fleet={fleet} actions={actions as never} workspace={workspace} />);
      return { fleet, dispose };
    });

    await waitFor(() => expect(paneWrapper("codex 1")).toBeTruthy());
    const pane = paneWrapper("codex 1")!;
    const section = pane.querySelector("section");
    expect(screen.queryByTestId("workspace-empty-state")).toBeNull();

    fleet.setSelectedLaneId(30);
    await waitFor(() => expect(screen.getByTestId("workspace-empty-state")).toBeInTheDocument());
    expect(screen.getByText("Spawn agent")).toBeInTheDocument();
    // Still mounted, only hidden: the empty state covers the pane layer instead of replacing it.
    expect(paneWrapper("codex 1")).toBe(pane);
    expect(pane.isConnected).toBe(true);
    expect(pane.classList.contains("warm-terminal-hidden")).toBe(true);
    expect(document.querySelector(".terminal-layout")?.getAttribute("aria-hidden")).toBe("true");

    fleet.setSelectedLaneId(10);
    await waitFor(() => expect(screen.queryByTestId("workspace-empty-state")).toBeNull());
    expect(paneWrapper("codex 1")).toBe(pane);
    expect(pane.querySelector("section")).toBe(section);
    expect(pane.classList.contains("warm-terminal-hidden")).toBe(false);
    dispose();
  });

  it("does not open terminals for panes never looked at while nothing is on screen", async () => {
    // A workspace that starts under the home screen: nothing has been visited yet.
    const only = lane([session({ id: 1, agent: "codex", tmux_window: "lane-10-1", session_id: "s1" })]);
    const source: FleetSource = {
      load: () => Promise.resolve({ repos: [only.repo], lanes: [only], usage: [], terminals: [], sortReposByActivity: false, sortMode: "default", tabSortMode: "activity" }),
      refreshUsage: () => Promise.resolve(),
      subscribe: () => Promise.resolve(() => undefined),
    };
    const { fleet, dispose } = await createRoot(async (dispose) => {
      const fleet = createFleetStore(source);
      const workspace = createWorkspaceStore(fleet);
      fleet.start();
      await waitFor(() => expect(fleet.synced()).toBe(true));
      fleet.selectHome();
      render(() => <TerminalWorkspace fleet={fleet} actions={{} as never} workspace={workspace} />);
      return { fleet, dispose };
    });
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(document.querySelectorAll(".terminal-layout > div")).toHaveLength(0);

    fleet.setSelectedLaneId(10);
    await waitFor(() => expect(paneWrapper("codex 1")).toBeTruthy());
    dispose();
  });
});

describe("multitaskRowMinimumFromHeights", () => {
  const FALLBACK = 224;

  it("lowers the row minimum when a pane later reports a smaller minimum", () => {
    const grown = multitaskRowMinimumFromHeights(FALLBACK, { "lane-10-1": 1000 }, ["lane-10-1"]);
    expect(grown).toBe(1000);

    // Same pane, same visible set: only the reported minimum shrinks. The row minimum must
    // shrink with it: nothing about this computation can only grow.
    const shrunk = multitaskRowMinimumFromHeights(FALLBACK, { "lane-10-1": 224 }, ["lane-10-1"]);
    expect(shrunk).toBe(224);
  });

  it("drops a pane's contribution to the max once it leaves visibleTargets", () => {
    const heights = { "lane-10-1": 1000, "lane-10-2": 300 };

    expect(multitaskRowMinimumFromHeights(FALLBACK, heights, ["lane-10-1", "lane-10-2"])).toBe(1000);
    // lane-10-1 leaves the visible set (still present in `heights`, stale); its 1000px minimum
    // must no longer be able to elevate the row minimum.
    expect(multitaskRowMinimumFromHeights(FALLBACK, heights, ["lane-10-2"])).toBe(300);
  });

  it("falls back to the fallback height when nothing has reported yet", () => {
    expect(multitaskRowMinimumFromHeights(FALLBACK, {}, ["lane-10-1"])).toBe(FALLBACK);
  });
});

describe("pruneInvisiblePaneMinimumHeights", () => {
  it("removes entries for windows no longer visible", () => {
    const heights = { "lane-10-1": 1000, "lane-10-2": 300 };
    const pruned = pruneInvisiblePaneMinimumHeights(heights, new Set(["lane-10-2"]));
    expect(pruned).toEqual({ "lane-10-2": 300 });
  });

  it("keeps the same object reference when nothing needs pruning", () => {
    const heights = { "lane-10-1": 1000, "lane-10-2": 300 };
    const pruned = pruneInvisiblePaneMinimumHeights(heights, new Set(["lane-10-1", "lane-10-2"]));
    expect(pruned).toBe(heights);
  });
});
