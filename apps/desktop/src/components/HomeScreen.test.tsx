import { cleanup, fireEvent, render, screen, waitFor, within } from "@solidjs/testing-library";
import { createRoot } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { AgentChoice, AgentSession, Lane, PendingDialog, Repo } from "../bindings";
import { createFleetStore, type FleetSource } from "../stores/fleet";
import { resetAttentionQueueForTests } from "../stores/home";
import type { PendingApproval } from "../ipc/rpc";
import { createApprovalStore } from "../stores/approvals";
import HomeScreen from "./HomeScreen";

const state = vi.hoisted(() => ({
  agents: [
    { name: "claude-code", command: "claude", detected: true, default: true, custom: false },
  ] as AgentChoice[],
  createCalls: [] as Array<{ repo_id: number; branch: string }>,
  spawnCalls: [] as Array<{ lane_id: number; agent: string; task?: string; model?: string }>,
  nextLaneId: 42,
  // Called for every daemon method before the defaults below; returning anything but
  // `undefined` answers the call.
  intercept: undefined as undefined | ((method: string, params: unknown) => unknown),
  calls: [] as Array<{ method: string; params: unknown }>,
}));

vi.mock("../ipc/rpc", () => ({
  daemonCall: (method: string, params: unknown) => {
    state.calls.push({ method, params });
    const intercepted = state.intercept?.(method, params);
    if (intercepted !== undefined) return intercepted;
    if (method === "agent.detect") return Promise.resolve(state.agents);
    if (method === "lane.headline") return Promise.resolve(null);
    if (method === "repo.pull_requests") return Promise.resolve([]);
    if (method === "lane.create") {
      const p = params as { repo_id: number; branch: string };
      state.createCalls.push(p);
      return Promise.resolve({
        id: state.nextLaneId,
        repo: { id: p.repo_id, name: "repomon", path: "/code/repomon", added_at: "2026-07-20T00:00:00Z", worktree_root_template: null, hidden: false, position: null, label: null, accent: null, description: null },
        worktree: { id: state.nextLaneId, repo_id: p.repo_id, path: "/code/repomon-wt", branch: p.branch, head: "abc", is_main: false, name: p.branch },
        state: { worktree_id: state.nextLaneId, head: "abc", branch: p.branch, upstream: null, ahead: 0, behind: 0, dirty: { staged: 0, unstaged: 0, untracked: 0 }, last_commit_at: null, locked: false, prunable: false, last_change_at: null },
        agent_sessions: [],
        last_activity_at: "2026-09-10T00:00:00Z",
        pinned: false,
        role: null,
      } satisfies Lane);
    }
    if (method === "agent.spawn") {
      state.spawnCalls.push(params as { lane_id: number; agent: string; task?: string; model?: string });
      return Promise.resolve({ lane_id: state.nextLaneId, window: "w", spawn_warnings: [] });
    }
    return Promise.resolve(null);
  },
  subscribeDaemon: () => Promise.resolve(() => undefined),
}));

const boot = vi.hoisted(() => ({ openDaemonLog: vi.fn(() => Promise.resolve()) }));
vi.mock("../ipc/boot", () => boot);

beforeEach(() => {
  // Home reads a row's dialog only from a window that is in the foreground.
  vi.spyOn(document, "hasFocus").mockReturnValue(true);
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  resetAttentionQueueForTests();
  boot.openDaemonLog.mockClear();
  state.agents = [
    { name: "claude-code", command: "claude", detected: true, default: true, custom: false },
  ];
  state.createCalls = [];
  state.spawnCalls = [];
  state.nextLaneId = 42;
  state.intercept = undefined;
  state.calls = [];
});

const calls = (method: string) => state.calls.filter((call) => call.method === method);
const lastCall = (method: string) => { const made = calls(method); return made[made.length - 1]; };

function repo(id: number, name: string): Repo {
  return { id, path: `/code/${name}`, name, added_at: "2026-07-20T00:00:00Z", worktree_root_template: null, hidden: false, position: null, label: null, accent: null, description: null };
}

async function mountedHomeScreen(lanes: Lane[] = []) {
  const target = repo(1, "repomon");
  const source: FleetSource = {
    load: () =>
      Promise.resolve({
        repos: lanes.length ? lanes.map((lane) => lane.repo) : [target],
        lanes,
        usage: [],
        terminals: [],
        sortReposByActivity: false,
        sortMode: "default",
        tabSortMode: "manual",
      }),
    refreshUsage: () => Promise.resolve(),
    subscribe: () => Promise.resolve(() => undefined),
  };
  return createRoot(async (dispose) => {
    const fleet = createFleetStore(source);
    fleet.start();
    await waitFor(() => expect(fleet.synced()).toBe(true));
    render(() => <HomeScreen fleet={fleet} />);
    return { fleet, dispose };
  });
}

describe("HomeScreen compose", () => {
  it("creates a lane, spawns the chosen agent with the task, and focuses the new lane", async () => {
    const { fleet, dispose } = await mountedHomeScreen();

    await screen.findByText("Start with a task");
    const input = screen.getByPlaceholderText("Describe a task") as HTMLInputElement;
    fireEvent.input(input, { target: { value: "Fix flaky login test" } });
    await waitFor(() => expect(screen.getByRole("button", { name: "Start task" })).not.toBeDisabled());
    fireEvent.click(screen.getByRole("button", { name: "Start task" }));

    await waitFor(() => expect(state.spawnCalls).toHaveLength(1));
    expect(state.createCalls).toEqual([{ repo_id: 1, branch: "fix-flaky-login-test" }]);
    expect(state.spawnCalls[0]).toMatchObject({ lane_id: 42, agent: "claude-code", task: "Fix flaky login test" });
    await waitFor(() => expect(fleet.selectedLaneId()).toBe(42));
    expect(fleet.homeSelected()).toBe(false);
    expect(input.value).toBe("");

    fleet.stop();
    dispose();
  });
});


function ordinaryLane(id: number, name: string, status?: AgentSession["status"]): Lane {
  const target = repo(id, name);
  return {
    id, repo: target,
    worktree: { id, repo_id: id, path: `/code/${name}`, branch: "main", head: "abc", is_main: true, name: "main" },
    state: { worktree_id: id, head: "abc", branch: "main", upstream: null, ahead: 0, behind: 0, dirty: { staged: 0, unstaged: 0, untracked: 0 }, last_commit_at: null, locked: false, prunable: false, last_change_at: null }, pinned: false, role: null, last_activity_at: "2026-09-10T10:00:00Z",
    agent_sessions: status ? [{
      id, repo_id: id, worktree_id: id, agent: "codex", status, title: null,
      started_at: "2026-09-10T00:00:00Z", last_activity_at: "2026-09-10T10:00:00Z",
      ended_at: status === "ended" ? "2026-09-10T10:00:00Z" : null,
      manifest_path: "", tool_call_count: 0, external: false, session_id: `s${id}`,
      resume_at: null, inferred: false, tmux_window: `lane-${id}`, last_message: null,
      pending_prompt: null, pending_dialog: null, stale: false, stalled_since: null,
      subagent_running: null, gate: null, config_dir: null, custom_label: null,
      generated_label: null, status_reason: null,
    }] : [],
  };
}

describe("HomeScreen ordinary fleet", () => {
  it("identifies repeated main lanes by repo, exposes distinct states, and opens the right lane by keyboard", async () => {
    const { fleet, dispose } = await mountedHomeScreen([
      ordinaryLane(1, "repomon", "running"), ordinaryLane(2, "Mira", "idle"),
      ordinaryLane(3, "SAAS", "ended"), ordinaryLane(4, "portfolio"),
    ]);
    expect(screen.getByText("Nothing needs you")).toBeTruthy();
    expect(screen.getByText("1 running")).toBeTruthy();
    const first = screen.getByRole("button", { name: "repomon: main, Running" });
    const second = screen.getByRole("button", { name: "Mira: main, Idle" });
    expect(screen.getByRole("button", { name: "SAAS: main, Exited" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "portfolio: main, No agent" })).toBeTruthy();
    expect(second.textContent).toContain("Mira");
    screen.getAllByRole("button").filter((node) => node.classList.contains("home-strip")).forEach((node, index) => {
      const rect = new DOMRect(0, index * 40, 600, 40);
      vi.spyOn(node, "getClientRects").mockReturnValue([rect] as unknown as DOMRectList);
      vi.spyOn(node, "getBoundingClientRect").mockReturnValue(rect);
    });
    first.focus();
    fireEvent.keyDown(first, { key: "ArrowDown" });
    expect(document.activeElement).toBe(second);
    fireEvent.click(second);
    expect(fleet.selectedLaneId()).toBe(2);
    fleet.stop();
    dispose();
  });

  it("adds the lane number only when repo and title still collide", async () => {
    const first = ordinaryLane(1, "repomon");
    const second = ordinaryLane(2, "repomon");
    second.repo = first.repo;
    second.worktree.repo_id = first.repo.id;
    const { fleet, dispose } = await mountedHomeScreen([first, second]);
    expect(screen.getByRole("button", { name: "repomon: main, lane 1, No agent" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "repomon: main, lane 2, No agent" }));
    expect(fleet.selectedLaneId()).toBe(2);
    fleet.stop();
    dispose();
  });

});

it("moves spatially through the wide board's two columns", async () => {
  const {fleet,dispose} = await mountedHomeScreen([ordinaryLane(1,"one"),ordinaryLane(2,"two"),ordinaryLane(3,"three"),ordinaryLane(4,"four")]);
  const rows = screen.getAllByRole("button").filter((node) => node.classList.contains("home-strip"));
  rows.forEach((node,index) => {
    const rect = new DOMRect(index % 2 * 400, Math.floor(index / 2) * 48, 400, 48);
    vi.spyOn(node,"getClientRects").mockReturnValue([rect] as unknown as DOMRectList);
    vi.spyOn(node,"getBoundingClientRect").mockReturnValue(rect);
  });
  rows[0].focus();
  fireEvent.keyDown(rows[0],{key:"ArrowDown"}); expect(document.activeElement).toBe(rows[2]);
  fireEvent.keyDown(rows[2],{key:"ArrowRight"}); expect(document.activeElement).toBe(rows[3]);
  fireEvent.keyDown(rows[3],{key:"ArrowUp"}); expect(document.activeElement).toBe(rows[1]);
  fireEvent.keyDown(rows[1],{key:"ArrowLeft"}); expect(document.activeElement).toBe(rows[0]);
  fleet.stop(); dispose();
});

// --- Home states, the composer as a field, and answering from Home -----------------------------

const yesNo: PendingDialog = { title: "Bash command", question: "Do you want to proceed?", body: ["bun run build"], options: [{ number: 1, text: "Yes" }, { number: 2, text: "No" }], selected: 0 };

/// A lane whose agent is waiting on `dialog`. Lower ids are more recent, so they list first.
function asking(id: number, name: string, dialog: PendingDialog): Lane {
  const lane = ordinaryLane(id, name, "waiting");
  lane.last_activity_at = `2026-09-10T10:${String(59 - id).padStart(2, "0")}:00Z`;
  lane.agent_sessions[0].pending_dialog = dialog;
  lane.agent_sessions[0].pending_prompt = dialog.question;
  return lane;
}

/// The same lane once its question has been answered and the agent is working again.
function resumed(lane: Lane): Lane {
  return { ...lane, agent_sessions: lane.agent_sessions.map((session) => ({ ...session, status: "running" as const, pending_dialog: null, pending_prompt: null })) };
}

type HomeProps = Omit<Parameters<typeof HomeScreen>[0], "fleet">;

/// Mounts Home over a fleet that reads `lanes()` on every load, so a test can change what the
/// daemon reports. `repos` defaults to the lanes' own repositories.
function mountHome(lanes: () => Lane[], options: { repos?: () => Repo[]; props?: HomeProps; load?: FleetSource["load"]; waitForSync?: boolean } = {}) {
  const source: FleetSource = {
    load: options.load ?? (() => Promise.resolve({
      repos: options.repos ? options.repos() : lanes().map((lane) => lane.repo),
      lanes: lanes().map((lane) => structuredClone(lane)),
      usage: [], terminals: [], sortReposByActivity: false, sortMode: "default", tabSortMode: "manual",
    })),
    refreshUsage: () => Promise.resolve(),
    subscribe: () => Promise.resolve(() => undefined),
  };
  return createRoot(async (dispose) => {
    const fleet = createFleetStore(source);
    fleet.start();
    if (options.waitForSync !== false) await waitFor(() => expect(fleet.synced()).toBe(true));
    const view = render(() => <HomeScreen fleet={fleet} {...options.props} />);
    return { fleet, view, end: () => { fleet.stop(); dispose(); } };
  });
}

/// Answers `agent.prompt` from the lanes as they stand and applies `agent.answer` to them.
function daemonWith(lanes: { current: Lane[] }, answer?: (params: { lane_id: number; choice: number }) => unknown) {
  state.intercept = (method, params) => {
    if (method === "agent.prompt") {
      const lane = lanes.current.find((item) => item.id === (params as { lane_id: number }).lane_id);
      return Promise.resolve({ dialog: lane?.agent_sessions[0]?.pending_dialog ?? null });
    }
    if (method === "agent.answer") {
      const p = params as { lane_id: number; choice: number };
      if (answer) return answer(p);
      const lane = lanes.current.find((item) => item.id === p.lane_id)!;
      const label = lane.agent_sessions[0].pending_dialog!.options[p.choice].text;
      lanes.current = lanes.current.map((item) => (item.id === p.lane_id ? resumed(item) : item));
      return Promise.resolve({ answered: label, sent: [String(p.choice + 1)] });
    }
    return undefined;
  };
}

describe("HomeScreen before the first sync", () => {
  it("shows placeholder strips and a disabled composer, then a calm block, and never first-run copy or an agent error", async () => {
    vi.useFakeTimers();
    state.intercept = (method) => (method === "agent.detect" ? Promise.reject(new Error("connect ECONNREFUSED daemon.sock")) : undefined);
    let release!: () => void;
    const openSettingsTab = vi.fn();
    const { end } = await mountHome(() => [ordinaryLane(1, "repomon", "running")], {
      waitForSync: false,
      props: { actions: { addRepo: vi.fn(), openSettingsTab } },
      load: () => new Promise((resolve) => {
        release = () => resolve({ repos: [repo(1, "repomon")], lanes: [ordinaryLane(1, "repomon", "running")], usage: [], terminals: [], sortReposByActivity: false, sortMode: "default", tabSortMode: "manual" });
      }),
    });
    try {
      expect(screen.getByRole("status", { name: "Connecting to the daemon" })).toBeInTheDocument();
      const input = screen.getByRole("textbox", { name: "Describe a task" });
      expect(input).toBeDisabled();
      expect(input).toHaveAttribute("placeholder", "Waiting for the daemon");
      expect(screen.getByRole("button", { name: "Start task" })).toBeDisabled();
      expect(screen.queryByText("Start with a task")).not.toBeInTheDocument();
      expect(screen.queryByText("Add a repository to begin")).not.toBeInTheDocument();
      expect(screen.queryByText("Can't reach the daemon yet")).not.toBeInTheDocument();
      // Nothing is asked of a daemon that has not answered once, so nothing can fail.
      expect(calls("agent.detect")).toHaveLength(0);
      expect(screen.queryByRole("alert")).not.toBeInTheDocument();

      await vi.advanceTimersByTimeAsync(5_000);
      expect(screen.queryByRole("status", { name: "Connecting to the daemon" })).not.toBeInTheDocument();
      expect(screen.getByText("Can't reach the daemon yet")).toBeInTheDocument();
      expect(screen.getByText("Your repositories and agents are untouched. Repomon keeps trying.")).toBeInTheDocument();
      expect(screen.queryByText(/ECONNREFUSED/)).not.toBeInTheDocument();
      fireEvent.click(screen.getByRole("button", { name: "Show log" }));
      expect(boot.openDaemonLog).toHaveBeenCalledTimes(1);
      fireEvent.click(screen.getByRole("button", { name: "Open System settings" }));
      expect(openSettingsTab).toHaveBeenCalledWith("system");

      // The daemon answers: the board replaces the block and the agent list is asked for now.
      state.intercept = undefined;
      release();
      await vi.advanceTimersByTimeAsync(0);
      await vi.advanceTimersByTimeAsync(0);
      expect(screen.queryByText("Can't reach the daemon yet")).not.toBeInTheDocument();
      expect(screen.getByText("Nothing needs you")).toBeInTheDocument();
      expect(calls("agent.detect")).toHaveLength(1);
      expect(screen.getByRole("textbox", { name: "Describe a task" })).not.toBeDisabled();
      expect(screen.getByRole("textbox", { name: "Describe a task" })).toHaveAttribute("placeholder", "Describe a task");
    } finally { end(); }
  });

  it("offers only the log when the shell has not handed it the settings action", async () => {
    vi.useFakeTimers();
    const { end } = await mountHome(() => [], { waitForSync: false, load: () => new Promise(() => {}) });
    try {
      await vi.advanceTimersByTimeAsync(5_000);
      expect(screen.getByRole("button", { name: "Show log" })).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: "Open System settings" })).not.toBeInTheDocument();
    } finally { end(); }
  });
});

describe("HomeScreen empty fleet", () => {
  it("says to add a repository, with the action, and explains why the composer is off", async () => {
    const addRepo = vi.fn(() => Promise.resolve());
    const onReplayOnboarding = vi.fn();
    const { end } = await mountHome(() => [], { repos: () => [], props: { actions: { addRepo, openSettingsTab: vi.fn() }, onReplayOnboarding } });
    try {
      expect(screen.getByText("Add a repository to begin")).toBeInTheDocument();
      expect(screen.queryByText("Start with a task")).not.toBeInTheDocument();
      expect(screen.getByRole("textbox", { name: "Describe a task" })).toBeDisabled();
      expect(screen.getByText("Add a repository to start a task.")).toBeInTheDocument();
      expect(screen.getByRole("combobox", { name: "Repository" })).toBeDisabled();
      // No rail of zeros beside the block.
      expect(screen.queryByRole("complementary", { name: "Fleet context" })).not.toBeInTheDocument();
      fireEvent.click(screen.getByRole("button", { name: "Add repository" }));
      expect(addRepo).toHaveBeenCalledTimes(1);
      fireEvent.click(screen.getByRole("button", { name: "Replay setup" }));
      expect(onReplayOnboarding).toHaveBeenCalledTimes(1);
    } finally { end(); }
  });
});

describe("HomeScreen composer", () => {
  it("says what is being created while a task starts, and locks the field", async () => {
    state.agents = [{ name: "pilot", command: "pilot", detected: true, default: true, custom: true }];
    let finishCreate!: (lane: Lane) => void;
    let finishSpawn!: (result: unknown) => void;
    state.intercept = (method) => {
      if (method === "lane.create") return new Promise((resolve) => { finishCreate = resolve as (lane: Lane) => void; });
      if (method === "agent.spawn") return new Promise((resolve) => { finishSpawn = resolve; });
      return undefined;
    };
    const { fleet, end } = await mountHome(() => [], { repos: () => [repo(1, "repomon")] });
    try {
      const input = screen.getByRole("textbox", { name: "Describe a task" }) as HTMLInputElement;
      fireEvent.input(input, { target: { value: "Fix flaky login test" } });
      await waitFor(() => expect(screen.getByRole("button", { name: "Start task" })).not.toBeDisabled());
      fireEvent.click(screen.getByRole("button", { name: "Start task" }));
      expect(await screen.findByText("Creating lane fix-flaky-login-test in repomon, then starting pilot.")).toBeInTheDocument();
      expect(input).toBeDisabled();
      expect(screen.getByRole("button", { name: "Starting task" })).toBeDisabled();
      expect(screen.getByRole("combobox", { name: "Repository" })).toBeDisabled();

      const made = ordinaryLane(42, "repomon");
      made.repo = repo(1, "repomon");
      finishCreate(made);
      expect(await screen.findByText("Lane fix-flaky-login-test is ready. Starting pilot.")).toBeInTheDocument();
      expect(input).toBeDisabled();
      finishSpawn({ lane_id: 42, window: "w", spawn_warnings: [] });
      await waitFor(() => expect(fleet.selectedLaneId()).toBe(42));
      expect(screen.queryByText(/Starting pilot/)).not.toBeInTheDocument();
    } finally { end(); }
  });

  it("reports a failed start in plain words with the raw text beneath, and keeps the task", async () => {
    state.intercept = (method) => (method === "lane.create" ? Promise.reject(new Error("fatal: 'fix-flaky-login-test' is already checked out")) : undefined);
    const { view, end } = await mountHome(() => [], { repos: () => [repo(1, "repomon")] });
    try {
      const input = screen.getByRole("textbox", { name: "Describe a task" }) as HTMLInputElement;
      fireEvent.input(input, { target: { value: "Fix flaky login test" } });
      await waitFor(() => expect(screen.getByRole("button", { name: "Start task" })).not.toBeDisabled());
      fireEvent.click(screen.getByRole("button", { name: "Start task" }));
      const alert = await screen.findByRole("alert");
      expect(within(alert).getByText("Couldn't create the lane")).toHaveClass("home-problem-title");
      expect(view.container.querySelector(".home-problem-detail")).toHaveTextContent("fatal: 'fix-flaky-login-test' is already checked out");
      expect(input.value).toBe("Fix flaky login test");
      expect(input).not.toBeDisabled();
    } finally { end(); }
  });

  it("asks for the agent list again on request when it could not be loaded", async () => {
    let fail = true;
    state.intercept = (method) => (method === "agent.detect" && fail ? Promise.reject(new Error("request 'agent.detect' timed out")) : undefined);
    const { end } = await mountHome(() => [], { repos: () => [repo(1, "repomon")] });
    try {
      const alert = await screen.findByRole("alert");
      expect(within(alert).getByText("Couldn't load the agent list")).toBeInTheDocument();
      expect(within(alert).getByText("request 'agent.detect' timed out")).toHaveClass("home-problem-detail");
      fail = false;
      fireEvent.click(within(alert).getByRole("button", { name: "Try again" }));
      await waitFor(() => expect(screen.queryByRole("alert")).not.toBeInTheDocument());
      expect(calls("agent.detect")).toHaveLength(2);
    } finally { end(); }
  });
});

describe("HomeScreen sections and counts", () => {
  it("heads each section with its count and words a single lane in the singular", async () => {
    const { end } = await mountHome(() => [ordinaryLane(1, "repomon", "idle")]);
    try {
      expect(screen.getByRole("heading", { name: "Nothing needs you" })).toBeInTheDocument();
      expect(screen.getByText("1 lane")).toBeInTheDocument();
      expect(screen.queryByText("1 lanes")).not.toBeInTheDocument();
      expect(screen.getByRole("heading", { name: "Recent lanes 1" })).toBeInTheDocument();
      expect(screen.getByRole("complementary", { name: "Fleet context" })).toHaveTextContent("1 lane · 0 with changes");
    } finally { end(); }
  });

  it("puts state and age on an attention row's first line and the question on its second", async () => {
    const lanes = { current: [asking(1, "repomon", { ...yesNo, options: [] })] };
    daemonWith(lanes);
    const { view, end } = await mountHome(() => lanes.current);
    try {
      expect(screen.getByRole("heading", { name: "Needs you 1" })).toBeInTheDocument();
      const row = screen.getByRole("button", { name: "repomon: main, Decision" });
      const strip = row.closest(".home-attention") as HTMLElement;
      expect(strip.querySelector(".home-meta")).toHaveTextContent("Decision");
      expect(strip.querySelector(".home-meta .home-age")).toBeInTheDocument();
      await waitFor(() => expect(strip.querySelector(".home-question")).toHaveTextContent('Bash command: "Do you want to proceed?"'));
      expect(strip.querySelector(".home-question-body")).toHaveTextContent("bun run build");
      // The old lower-case marker is gone; the state word is sentence case.
      expect(view.container.textContent).not.toContain("needs you");
      expect(row).toHaveAccessibleDescription(/Do you want to proceed/);
    } finally { end(); }
  });
});

describe("HomeScreen answering from Home", () => {
  it("clears three yes or no prompts in three actions, with the same guard the Chat view sends", async () => {
    const lanes = { current: [asking(1, "repomon", yesNo), asking(2, "Mira", yesNo), asking(3, "SAAS", { ...yesNo, title: null, fingerprint: "e943e75976868fd0ac9af91de433844a" }), ordinaryLane(4, "portfolio", "running")] };
    daemonWith(lanes);
    const { end } = await mountHome(() => lanes.current);
    try {
      await waitFor(() => expect(screen.getAllByRole("button", { name: "Yes" })).toHaveLength(3));
      expect(screen.getByRole("heading", { name: "Needs you 3" })).toBeInTheDocument();
      const first = screen.getByRole("group", { name: "Answer repomon: main" });
      expect(within(first).getAllByRole("button").map((button) => button.textContent)).toEqual(["1Yes", "2No"]);
      expect(within(first).getByRole("button", { name: "Yes" })).toHaveClass("is-primary");
      expect(within(first).getByRole("button", { name: "No" })).not.toHaveClass("is-primary");

      fireEvent.click(within(first).getByRole("button", { name: "Yes" }));
      expect(await screen.findByText("Answered Yes · repomon")).toBeInTheDocument();
      expect(lastCall("agent.answer")?.params).toEqual({ lane_id: 1, window: "lane-1", choice: 0, expect_summary: "Bash command: Do you want to proceed?" });
      await waitFor(() => expect(screen.getByRole("heading", { name: "Needs you 2" })).toBeInTheDocument());

      fireEvent.click(within(screen.getByRole("group", { name: "Answer Mira: main" })).getByRole("button", { name: "No" }));
      expect(await screen.findByText("Answered No · Mira")).toBeInTheDocument();
      expect(lastCall("agent.answer")?.params).toEqual({ lane_id: 2, window: "lane-2", choice: 1, expect_summary: "Bash command: Do you want to proceed?" });

      fireEvent.click(within(screen.getByRole("group", { name: "Answer SAAS: main" })).getByRole("button", { name: "Yes" }));
      expect(await screen.findByText("Answered Yes · SAAS")).toBeInTheDocument();
      expect(lastCall("agent.answer")?.params).toEqual({ lane_id: 3, window: "lane-3", choice: 0, expect_summary: "Do you want to proceed?", expect_fingerprint: "e943e75976868fd0ac9af91de433844a" });

      expect(calls("agent.answer")).toHaveLength(3);
      expect(await screen.findByRole("heading", { name: "Nothing needs you" })).toBeInTheDocument();
      // The answered lanes are back among the recent ones, as the fleet now reports them.
      await waitFor(() => expect(screen.getByRole("button", { name: "repomon: main, Running" })).toBeInTheDocument());
      expect(screen.getByRole("heading", { name: "Recent lanes 4" })).toBeInTheDocument();
    } finally { end(); }
  });

  it("answers with 1 to 3 on a focused row and moves to the next question that can be answered", async () => {
    const lanes = { current: [asking(1, "repomon", yesNo), asking(2, "Mira", { ...yesNo, options: [] }), asking(3, "SAAS", yesNo)] };
    daemonWith(lanes);
    const { end } = await mountHome(() => lanes.current);
    try {
      await waitFor(() => expect(screen.getAllByRole("button", { name: "Yes" })).toHaveLength(2));
      const row = screen.getByRole("button", { name: "repomon: main, Decision" });
      expect(row).toHaveAttribute("aria-keyshortcuts", "1 2");
      row.focus();
      // A number the dialog does not offer does nothing, and neither does a held key.
      fireEvent.keyDown(row, { key: "3" });
      fireEvent.keyDown(row, { key: "2", repeat: true });
      expect(calls("agent.answer")).toHaveLength(0);

      fireEvent.keyDown(row, { key: "2" });
      expect(await screen.findByText("Answered No · repomon")).toBeInTheDocument();
      expect(calls("agent.answer")[0].params).toEqual({ lane_id: 1, window: "lane-1", choice: 1, expect_summary: "Bash command: Do you want to proceed?" });
      // Mira asks a free-text question, so the keyboard skips to SAAS.
      expect(screen.getByRole("button", { name: "SAAS: main, Decision" })).toHaveFocus();

      // Enter still opens the lane: the row is a button and digits are the only keys it takes.
      const mira = screen.getByRole("button", { name: "Mira: main, Decision" });
      expect(mira).not.toHaveAttribute("aria-keyshortcuts");
      fireEvent.keyDown(mira, { key: "1" });
      expect(calls("agent.answer")).toHaveLength(1);
    } finally { end(); }
  });

  it("offers the lane instead of buttons for a free-text question and for a list too long to judge in a line", async () => {
    const four = { ...yesNo, options: [1, 2, 3, 4].map((number) => ({ number, text: `Choice ${number}` })) };
    const lanes = { current: [asking(1, "repomon", { ...yesNo, options: [] }), asking(2, "Mira", four)] };
    daemonWith(lanes);
    const { fleet, view, end } = await mountHome(() => lanes.current);
    try {
      await waitFor(() => expect(calls("agent.prompt")).toHaveLength(2));
      await waitFor(() => expect(view.container.querySelectorAll(".home-question-body")).toHaveLength(2));
      expect(screen.queryByRole("group", { name: /^Answer/ })).not.toBeInTheDocument();
      expect(view.container.querySelectorAll(".home-answer-open")).toHaveLength(2);
      fireEvent.click(screen.getByRole("button", { name: "Mira: main, Decision" }));
      expect(fleet.selectedLaneId()).toBe(2);
    } finally { end(); }
  });

  it("reads a dialog for at most five rows, and for the next one once a slot frees up", async () => {
    const lanes = { current: [1, 2, 3, 4, 5, 6, 7].map((id) => asking(id, `repo-${id}`, yesNo)) };
    daemonWith(lanes);
    const { end } = await mountHome(() => lanes.current);
    try {
      await waitFor(() => expect(screen.getAllByRole("button", { name: "Yes" })).toHaveLength(5));
      expect(calls("agent.prompt").map((call) => (call.params as { lane_id: number }).lane_id)).toEqual([1, 2, 3, 4, 5]);
      expect(calls("agent.prompt")[0].params).toEqual({ lane_id: 1, window: "lane-1" });
      expect(screen.getByRole("heading", { name: "Needs you 7" })).toBeInTheDocument();

      fireEvent.click(within(screen.getByRole("group", { name: "Answer repo-1: main" })).getByRole("button", { name: "Yes" }));
      await waitFor(() => expect(calls("agent.prompt").map((call) => (call.params as { lane_id: number }).lane_id)).toEqual([1, 2, 3, 4, 5, 6]));
      await waitFor(() => expect(screen.getByRole("group", { name: "Answer repo-6: main" })).toBeInTheDocument());
      expect(screen.queryByRole("group", { name: "Answer repo-7: main" })).not.toBeInTheDocument();
    } finally { end(); }
  });

  it("says so in plain words when an answer does not go through, and reads the question again", async () => {
    const lanes = { current: [asking(1, "repomon", yesNo)] };
    daemonWith(lanes, () => Promise.reject(new Error("dialog changed")));
    const { view, end } = await mountHome(() => lanes.current);
    try {
      fireEvent.click(await screen.findByRole("button", { name: "Yes" }));
      const alert = await screen.findByRole("alert");
      expect(within(alert).getByText("Couldn't answer repomon")).toHaveClass("home-problem-title");
      expect(view.container.querySelector(".home-problem-detail")).toHaveTextContent("dialog changed");
      expect(screen.queryByText(/Answered/)).not.toBeInTheDocument();
      expect(screen.getByRole("heading", { name: "Needs you 1" })).toBeInTheDocument();
      await waitFor(() => expect(calls("agent.prompt")).toHaveLength(2));
      expect(await screen.findByRole("button", { name: "Yes" })).not.toBeDisabled();
    } finally { end(); }
  });

  it("keeps an answered lane out of the attention list, marked Answered, until the fleet catches up", async () => {
    const lanes = { current: [asking(1, "repomon", yesNo), asking(2, "Mira", yesNo)] };
    // The daemon takes the answer but its next report still shows the question.
    daemonWith(lanes, () => Promise.resolve({ answered: "Yes", sent: ["1"] }));
    const { end } = await mountHome(() => lanes.current);
    try {
      await waitFor(() => expect(screen.getAllByRole("button", { name: "Yes" })).toHaveLength(2));
      fireEvent.click(within(screen.getByRole("group", { name: "Answer repomon: main" })).getByRole("button", { name: "Yes" }));
      expect(await screen.findByRole("button", { name: "repomon: main, Answered" })).toBeInTheDocument();
      expect(screen.getByRole("heading", { name: "Needs you 1" })).toBeInTheDocument();
      expect(screen.queryByRole("group", { name: "Answer repomon: main" })).not.toBeInTheDocument();
    } finally { end(); }
  });

  it("ignores a pointer click that lands on the board just after an answer", async () => {
    const lanes = { current: [asking(1, "repomon", yesNo), asking(2, "Mira", yesNo)] };
    daemonWith(lanes);
    const { fleet, end } = await mountHome(() => lanes.current);
    try {
      await waitFor(() => expect(screen.getAllByRole("button", { name: "Yes" })).toHaveLength(2));
      fireEvent.click(within(screen.getByRole("group", { name: "Answer repomon: main" })).getByRole("button", { name: "Yes" }), { detail: 1 });
      expect(await screen.findByText("Answered Yes · repomon")).toBeInTheDocument();
      // The second half of a double click: Mira's row has slid under the pointer.
      fireEvent.click(within(screen.getByRole("group", { name: "Answer Mira: main" })).getByRole("button", { name: "Yes" }), { detail: 2 });
      fireEvent.click(screen.getByRole("button", { name: "Mira: main, Decision" }), { detail: 2 });
      expect(calls("agent.answer")).toHaveLength(1);
      expect(fleet.selectedLaneId()).not.toBe(2);
    } finally { end(); }
  });
});

describe("HomeScreen held approvals", () => {
  function held(id: string): PendingApproval {
    return {
      id,
      action: "lane.delete",
      params: { lane_id: 7 },
      summary: `Delete lane 7 (${id})`,
      lane_id: 7,
      requested_by: "repomind",
      created_at: "2026-08-13T00:00:00.000Z",
      expires_at: "2026-08-13T00:15:00.000Z",
      status: "pending",
    };
  }

  async function mountedWithApprovals(waiting: PendingApproval[], approve: (id: string) => Promise<{ approval: PendingApproval }>) {
    const lanes = [ordinaryLane(7, "repomon")];
    const source: FleetSource = {
      load: () => Promise.resolve({ repos: lanes.map((lane) => lane.repo), lanes, usage: [], terminals: [], sortReposByActivity: false, sortMode: "default", tabSortMode: "manual" }),
      refreshUsage: () => Promise.resolve(),
      subscribe: () => Promise.resolve(() => undefined),
    };
    return createRoot(async (dispose) => {
      const fleet = createFleetStore(source);
      fleet.start();
      await waitFor(() => expect(fleet.synced()).toBe(true));
      const approvals = createApprovalStore({
        list: async () => ({ approvals: waiting }),
        approve,
        reject: async (id) => ({ approval: { ...held(id), status: "rejected" } }),
        subscribe: async () => () => undefined,
      });
      await approvals.start();
      render(() => <HomeScreen fleet={fleet} approvals={approvals} />);
      return { approvals, dispose: () => { approvals.stop(); dispose(); } };
    });
  }

  it("lists what repomind is waiting on and releases it with Approve", async () => {
    let waiting = [held("pa-1")];
    const approve = vi.fn(async (id: string) => {
      waiting = [];
      return { approval: { ...held(id), status: "approved" as const } };
    });
    const { dispose } = await mountedWithApprovals(waiting, approve);
    try {
      const section = (await screen.findByRole("heading", { name: /Waiting for your approval/ })).closest("section")!;
      expect(within(section).getByText("Delete lane 7 (pa-1)")).toBeInTheDocument();
      fireEvent.click(within(section).getByRole("button", { name: "Approve" }));
      await waitFor(() => expect(approve).toHaveBeenCalledWith("pa-1"));
      await waitFor(() => expect(screen.queryByRole("heading", { name: /Waiting for your approval/ })).toBeNull());
    } finally {
      dispose();
    }
  });

  it("explains a refused approval instead of dropping it silently", async () => {
    const { dispose } = await mountedWithApprovals([held("pa-2")], async () => {
      throw new Error("approval pa-2 expired at 00:15; ask repomind to request it again");
    });
    try {
      const section = (await screen.findByRole("heading", { name: /Waiting for your approval/ })).closest("section")!;
      fireEvent.click(within(section).getByRole("button", { name: "Approve" }));
      expect(await screen.findByText(/Could not approve/)).toBeInTheDocument();
    } finally {
      dispose();
    }
  });
});
