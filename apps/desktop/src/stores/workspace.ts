import { createMemo, createRenderEffect, createSignal } from "solid-js";

import { daemonCall } from "../ipc/rpc";
import type { TerminalRenderer } from "../ipc/term";
import { agentViewDefaults, resolveAgentView, type AgentView } from "./agentViews";
import { agentLabel } from "../components/agentLabel";
import {
  dedupe,
  stabilizeTargets,
  type PaneTarget,
} from "../components/terminalTargets";
import { agentSessionTargetId } from "../components/agentIdentity";
import { isControllerLane, type FleetStore } from "./fleet";

export type WorkspaceLayout = "auto" | "focused" | "split" | "grid";

export interface PaneSpan {
  columns: number;
  rows: number;
}

const LANE_PANES_KEY = "repomon.workspace.lane-panes.v1";
const MULTITASK_PANES_KEY = "repomon.workspace.multitask-panes.v1";
const MULTITASK_SPANS_KEY = "repomon.workspace.multitask-spans.v1";

function readRecord<T>(key: string): Record<string, T> {
  try {
    const parsed: unknown = JSON.parse(localStorage.getItem(key) ?? "{}");
    return parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? parsed as Record<string, T>
      : {};
  } catch {
    return {};
  }
}

function persist(key: string, value: unknown) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {}
}

function liveSelection(
  available: PaneTarget[],
  saved: string[] | undefined,
  fallbackLimit?: number,
): PaneTarget[] {
  if (!Array.isArray(saved)) return fallbackLimit ? available.slice(0, fallbackLimit) : available;
  const byWindow = new Map(available.map((target) => [target.window, target]));
  const selected = saved.flatMap((window) => {
    const target = byWindow.get(window);
    return target ? [target] : [];
  });
  if (selected.length) return selected;
  return fallbackLimit ? available.slice(0, fallbackLimit) : available;
}

function readLayout(): WorkspaceLayout {
  const value = localStorage.getItem("repomon.workspace.layout");
  return value === "auto" || value === "split" || value === "grid" || value === "focused" ? value : "auto";
}

function readRenderer(): TerminalRenderer {
  const value = localStorage.getItem("repomon.terminal.renderer");
  // Default to "auto" (WebGL with automatic DOM fallback on context loss/failure): the DOM
  // renderer re-lays-out on every frame and is by far the slowest way to run a busy terminal.
  return value === "webgl" || value === "dom" ? value : "auto";
}

/// Owns workspace-level state that spans the terminal bay: layout mode, renderer choice, the
/// active tab, and the derived pane target lists. Created once in App.tsx and handed down so the
/// keyboard shortcut handlers (layout and tab cycling) have something to call.
export function createWorkspaceStore(fleet: FleetStore) {
  const [viewOverrides, setViewOverrides] = createSignal<Record<number, AgentView | null>>({});
  const viewWrites = new Map<number, Promise<unknown>>();
  const confirmedViews = new Map<number, AgentView | null>();
  // The lane's saved view as the fleet last reported it. A pane can outlive its lane's row for a
  // moment (the fleet briefly without the lane, or the row past its grace while the pane is still
  // warm), and reading "no saved view" then would flip a Chat pane to Terminal and back.
  const lastLaneView = new Map<number, string | null | undefined>();
  function savedLaneView(laneId: number): string | null | undefined {
    const lane = fleet.lanes().find((item) => item.id === laneId);
    if (!lane) return lastLaneView.get(laneId);
    lastLaneView.set(laneId, lane.view_mode);
    return lane.view_mode;
  }
  function viewFor(target: Pick<PaneTarget, "laneId" | "agent" | "shell">): AgentView {
    if (target.shell) return "terminal";
    const overrides = viewOverrides();
    const override = Object.prototype.hasOwnProperty.call(overrides, target.laneId) ? overrides[target.laneId] : savedLaneView(target.laneId);
    return resolveAgentView(override, target.agent, agentViewDefaults());
  }
  async function setView(laneId: number, view: AgentView | null) {
    if (!confirmedViews.has(laneId)) {
      const saved = fleet.lanes().find((lane) => lane.id === laneId)?.view_mode;
      confirmedViews.set(laneId, saved === "conversation" || saved === "terminal" ? saved : null);
    }
    setViewOverrides((previous) => ({ ...previous, [laneId]: view }));
    const write = (viewWrites.get(laneId) ?? Promise.resolve()).catch(() => undefined).then(() => daemonCall("lane.set_view", { lane_id: laneId, view_mode: view }));
    viewWrites.set(laneId, write);
    try { await write; confirmedViews.set(laneId, view); } catch (cause) {
      if (viewWrites.get(laneId) === write) setViewOverrides((previous) => ({ ...previous, [laneId]: confirmedViews.get(laneId) ?? null }));
      throw cause;
    }
  }
  function toggleView(onError?: (message: string) => void) {
    const target = targets().find((item) => item.window === activeWindow());
    if (!target || target.shell) return;
    void setView(target.laneId, viewFor(target) === "terminal" ? "conversation" : "terminal").catch((error) => onError?.(String(error)));
  }
  const [layout, setLayout] = createSignal<WorkspaceLayout>(readLayout());
  const [renderer, setRenderer] = createSignal<TerminalRenderer>(readRenderer());
  const [activeWindow, setActiveWindowSignal] = createSignal<string | null>(null);
  const [multitasking, setMultitaskingSignal] = createSignal(false);
  const [editorWorkspace, setEditorWorkspaceSignal] = createSignal(false);
  const [lanePaneSelections, setLanePaneSelections] = createSignal<Record<string, string[]>>(
    readRecord<string[]>(LANE_PANES_KEY),
  );
  const [multitaskSelection, setMultitaskSelection] = createSignal<string[] | null>((() => {
    try {
      const parsed: unknown = JSON.parse(localStorage.getItem(MULTITASK_PANES_KEY) ?? "null");
      return Array.isArray(parsed) && parsed.every((item) => typeof item === "string") ? parsed : null;
    } catch {
      return null;
    }
  })());
  const [multitaskSpans, setMultitaskSpans] = createSignal<Record<string, PaneSpan>>(
    readRecord<PaneSpan>(MULTITASK_SPANS_KEY),
  );
  const lastWindowByLane = new Map<number, string>();

  // Mirror the focused pane synchronously so account usage updates in the same cycle as tab
  // selection.
  createRenderEffect(() => fleet.setFocusedWindow(activeWindow()));

  // Retain per-window references so reference-keyed rendering does not remount terminal watches on
  // each poll.
  const targetCache = new Map<string, PaneTarget>();
  // `equals` keeps the previous array when the window set is unchanged (stabilizeTargets
  // reuses object refs), so the 2s fleet poll stops cascading through laneTargets /
  // visibleTargets / the viewport.set effect when nothing actually changed.
  const sameTargets = (a: PaneTarget[], b: PaneTarget[]) =>
    a.length === b.length && a.every((target, index) => target === b[index]);
  const lanes = () => fleet.lanes();
  const terminals = () => fleet.terminals();
  const targets = createMemo(() => stabilizeTargets(targetCache, dedupe(lanes().flatMap((lane) => [
    ...lane.agent_sessions.flatMap((agent): PaneTarget[] => agent.tmux_window ? [{
      laneId: lane.id,
      repoId: lane.repo.id,
      repoName: lane.repo.label || lane.repo.name,
      repoAccent: lane.repo.accent,
      laneName: lane.worktree.name,
      branch: lane.worktree.branch,
      window: agent.tmux_window,
      label: agentLabel(agent),
      shell: false,
      sessionId: agent.session_id,
      targetId: agentSessionTargetId(agent),
      agent: agent.agent,
      controller: isControllerLane(lane),
    }] : []),
    ...terminals()
      .filter((terminal) => terminal.lane_id === lane.id)
      .map((terminal): PaneTarget => ({
        laneId: lane.id,
        repoId: lane.repo.id,
        repoName: lane.repo.label || lane.repo.name,
      repoAccent: lane.repo.accent,
        laneName: lane.worktree.name,
        branch: lane.worktree.branch,
        window: terminal.id,
        label: `shell ${terminal.id.split("-").slice(-1)[0]}`,
        shell: true,
        sessionId: null,
        targetId: null,
        agent: null,
        controller: isControllerLane(lane),
      })),
  ]))), undefined, { equals: sameTargets });

  const laneTargets = createMemo(() => targets().filter((target) => target.laneId === fleet.selectedLaneId()));
  const selectedLaneTargets = createMemo(() => {
    const laneId = fleet.selectedLaneId();
    if (laneId === null) return [];
    return liveSelection(laneTargets(), lanePaneSelections()[String(laneId)]);
  });
  // Preserve first-seen pane order until a saved picker order exists, preventing activity polls
  // from rearranging the grid.
  const multitaskTargets = createMemo<PaneTarget[]>((previous) => {
    const available = targets();
    const saved = multitaskSelection();
    if (saved !== null) return liveSelection(available, saved, 6);

    const byWindow = new Map(available.map((target) => [target.window, target]));
    const retained = previous.flatMap((target) => {
      const live = byWindow.get(target.window);
      return live ? [live] : [];
    });
    const retainedWindows = new Set(retained.map((target) => target.window));
    const appended = available.filter((target) => !retainedWindows.has(target.window));
    return [...retained, ...appended].slice(0, 6);
  }, []);

  function setActiveWindow(window: string | null) {
    setActiveWindowSignal(window);
    const target = targets().find((item) => item.window === window);
    if (target && !target.shell) lastWindowByLane.set(target.laneId, target.window);
  }

  let previousLaneId: number | null | undefined;
  createRenderEffect(() => {
    const laneId = fleet.selectedLaneId();
    const available = laneTargets();
    const active = activeWindow();
    if (laneId !== previousLaneId) {
      const remembered = laneId === null ? null : lastWindowByLane.get(laneId);
      const desired = available.find((target) => target.window === active)?.window
        ?? available.find((target) => target.window === remembered)?.window
        ?? available[0]?.window
        ?? null;
      setActiveWindowSignal(desired);
      const desiredTarget = available.find((target) => target.window === desired);
      if (laneId !== null && desiredTarget && !desiredTarget.shell) {
        lastWindowByLane.set(laneId, desiredTarget.window);
      }
      previousLaneId = laneId;
      return;
    }
    const activeTarget = available.find((target) => target.window === active);
    if (laneId !== null && activeTarget && !activeTarget.shell) {
      lastWindowByLane.set(laneId, activeTarget.window);
    } else if (laneId !== null && available.length && (!active || !targets().some((target) => target.window === active))) {
      setActiveWindow(available[0].window);
    }
  });

  function setLanePaneSelection(laneId: number, windows: string[]) {
    const next = { ...lanePaneSelections(), [String(laneId)]: [...new Set(windows)] };
    setLanePaneSelections(next);
    persist(LANE_PANES_KEY, next);
  }

  function setMultitaskPaneSelection(windows: string[]) {
    const next = [...new Set(windows)];
    setMultitaskSelection(next);
    persist(MULTITASK_PANES_KEY, next);
  }

  function setMultitaskSpan(window: string, span: PaneSpan) {
    const next = {
      ...multitaskSpans(),
      [window]: {
        columns: Math.max(1, Math.min(3, Math.round(span.columns))),
        rows: Math.max(1, Math.min(2, Math.round(span.rows))),
      },
    };
    setMultitaskSpans(next);
    persist(MULTITASK_SPANS_KEY, next);
  }

  function setMultitasking(value: boolean | ((prev: boolean) => boolean)) {
    const next = typeof value === "function" ? value(multitasking()) : value;
    if (next) {
      setEditorWorkspaceSignal(false);
    }
    setMultitaskingSignal(next);
  }

  function toggleMultitasking() {
    setMultitasking((value) => !value);
  }

  function setEditorWorkspace(value: boolean | ((prev: boolean) => boolean)) {
    const next = typeof value === "function" ? value(editorWorkspace()) : value;
    if (next) {
      setMultitaskingSignal(false);
    }
    setEditorWorkspaceSignal(next);
  }

  function toggleEditorWorkspace() {
    setEditorWorkspace((value) => !value);
  }

  function chooseLayout(next: WorkspaceLayout) {
    setLayout(next);
    localStorage.setItem("repomon.workspace.layout", next);
  }

  function chooseRenderer(next: TerminalRenderer) {
    setRenderer(next);
    localStorage.setItem("repomon.terminal.renderer", next);
  }

  /// Move to the next or previous tab, wrapping at both ends. `targets` is the lane's tab strip
  /// in render order, passed in by the component so the store does not duplicate that memo.
  function cycleTab(delta: number, targets: PaneTarget[]) {
    if (targets.length === 0) return;
    const index = targets.findIndex((target) => target.window === activeWindow());
    // Nothing active yet: step in from the start rather than jumping to the end.
    const next = index < 0 ? 0 : (index + delta + targets.length) % targets.length;
    setActiveWindow(targets[next].window);
  }

  /// Opens a shell terminal for the selected lane. Never rejects: a caller that does not pass
  /// `onError` (the keyboard shortcut path, unlike the toolbar) would otherwise turn a daemon
  /// failure into an unhandled rejection with no feedback for the user.
  async function openShell(onError?: (message: string) => void) {
    const laneId = fleet.selectedLaneId();
    if (laneId === null) return;
    try {
      const terminal = await daemonCall("terminal.open", { lane_id: laneId });
      await fleet.refresh();
      setActiveWindow(terminal.id);
    } catch (cause) {
      onError?.(cause instanceof Error ? cause.message : String(cause));
    }
  }

  const [closingWindows, setClosingWindows] = createSignal<Set<string>>(new Set());

  function markClosing(window: string) {
    setClosingWindows((prev) => {
      const next = new Set(prev);
      next.add(window);
      return next;
    });
    if (activeWindow() === window) {
      const remaining = laneTargets().filter((t) => t.window !== window && !closingWindows().has(t.window));
      setActiveWindow(remaining[0]?.window ?? null);
    }
  }

  function unmarkClosing(window: string) {
    setClosingWindows((prev) => {
      if (!prev.has(window)) return prev;
      const next = new Set(prev);
      next.delete(window);
      return next;
    });
  }

  function isClosing(window: string): boolean {
    return closingWindows().has(window);
  }

  createRenderEffect(() => {
    const activeIds = new Set(targets().map((t) => t.window));
    setClosingWindows((prev) => {
      let changed = false;
      const next = new Set<string>();
      for (const win of prev) {
        if (activeIds.has(win)) {
          next.add(win);
        } else {
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  });

  return {
    viewFor, setView, toggleView,
    layout,
    chooseLayout,
    renderer,
    chooseRenderer,
    activeWindow,
    setActiveWindow,
    multitasking,
    setMultitasking,
    toggleMultitasking,
    editorWorkspace,
    setEditorWorkspace,
    toggleEditorWorkspace,
    targets,
    laneTargets,
    selectedLaneTargets,
    lanePaneSelections,
    setLanePaneSelection,
    multitaskTargets,
    multitaskSelection,
    setMultitaskPaneSelection,
    multitaskSpans,
    setMultitaskSpan,
    cycleTab,
    openShell,
    closingWindows,
    markClosing,
    unmarkClosing,
    isClosing,
  };
}

export type WorkspaceStore = ReturnType<typeof createWorkspaceStore>;
