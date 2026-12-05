import { createSignal } from "solid-js";

import type { Lane, PendingDialog } from "../bindings";
import { agentStateIn, agentStateReason, isUnconfirmed, isUrgentState, laneState, type AgentState, type FleetStore, type LaneTone } from "./fleet";

/// How many attention rows Home reads a live dialog for at once. Each read costs the daemon a
/// pane capture, so a long queue is answered from the top down.
export const HOME_PROMPT_LIMIT = 5;
/// The most choices a row offers inline. A longer list is read with its descriptions, in the lane.
export const HOME_OPTION_LIMIT = 3;

/// Where a row's prompt can be read and answered, and what it was asking when the fleet last
/// reported it. The fingerprint changes when the agent asks something else.
export interface RowPrompt {
  window: string;
  fingerprint: string;
}

export interface NeedsYouRow {
  lane: Lane;
  /// The strip's second line. `null` when the agent has neither a dialog/prompt nor a status
  /// reason to show.
  question: string | null;
  /// Whether `question` is the agent's actual question (`pending_dialog.question` or
  /// `pending_prompt`), which the strip quotes, as opposed to the daemon's `status_reason`
  /// (e.g. "no output for 4m", "pane unchanged for 4m") describing why it's waiting, which
  /// the strip shows plain - quoting a status description would misrepresent it as something
  /// the agent asked.
  isQuestion: boolean;
  /// Set when the agent the row speaks for is asking something through a window the daemon
  /// manages. Null for a status reason, an agent with no window, and anything the daemon's
  /// latest report left out: none of those can be answered from here.
  prompt: RowPrompt | null;
}

function activityMs(lane: Lane): number {
  const ms = Date.parse(lane.last_activity_at);
  return Number.isNaN(ms) ? 0 : ms;
}

function byNewestActivity(a: Lane, b: Lane): number {
  return activityMs(b) - activityMs(a);
}

/// The strip's second line for a lane's most urgent agent: its actual question when it has
/// one (the parsed dialog's `question`, else the compact `pending_prompt`), falling back to
/// the daemon's status reason - the same source `laneIndicatorTitle`'s tooltip reads - only
/// when there is no question to show.
function needsYouLine(lane: Lane): Pick<NeedsYouRow, "question" | "isQuestion" | "prompt"> {
  const state = laneState(lane);
  if (state === null) return { question: null, isQuestion: false, prompt: null };
  const agent = lane.agent_sessions.find((session) => agentStateIn(lane, session) === state);
  if (!agent) return { question: null, isQuestion: false, prompt: null };
  const asked = agent.pending_dialog?.question ?? agent.pending_prompt;
  if (!asked) return { question: agentStateReason(agent), isQuestion: false, prompt: null };
  const answerable = agent.tmux_window && !isUnconfirmed(lane) && !isUnconfirmed(agent);
  // Title, question and body together: "Do you want to proceed?" is asked about every command,
  // and a second one must not pass for the first.
  const prompt = answerable
    ? { window: agent.tmux_window!, fingerprint: [agent.tmux_window, agent.pending_dialog?.title ?? "", asked, ...(agent.pending_dialog?.body ?? [])].join("\n") }
    : null;
  return { question: asked, isQuestion: true, prompt };
}

/// The rows Home reads a live dialog for: the first few that are asking something answerable.
export function promptRows(rows: NeedsYouRow[], limit: number = HOME_PROMPT_LIMIT): NeedsYouRow[] {
  return rows.filter((row) => row.prompt !== null).slice(0, limit);
}

/// The choices a row offers as buttons. Empty for a free-text question and for a list too long
/// to judge from one line, where the row offers the lane instead.
export function inlineOptions(dialog: PendingDialog | null | undefined): PendingDialog["options"] {
  const options = dialog?.options ?? [];
  return options.length > 0 && options.length <= HOME_OPTION_LIMIT ? options : [];
}

/// The lanes that need the operator, in Home's order, with the two moves a view outside Home
/// can offer once one of them is dealt with: open the next, or go back to Home.
export interface AttentionQueue {
  rows: () => NeedsYouRow[];
  open: (laneId: number) => void;
  home: () => void;
}

const [queue, setQueue] = createSignal<AttentionQueue | null>(null);

/// Null until a fleet has been provided. A view that reads it must work without it.
export const attentionQueue = queue;

/// Share the fleet's attention queue with views that are not handed the fleet store, such as a
/// lane's Chat pane. Called wherever the store is in reach; calling it again replaces the source.
export function provideAttentionQueue(fleet: Pick<FleetStore, "fleetLanes" | "setSelectedLaneId" | "selectHome">): void {
  setQueue({
    rows: () => needsInputLanes(fleet.fleetLanes()),
    open: (laneId) => fleet.setSelectedLaneId(laneId),
    home: () => fleet.selectHome(),
  });
}

// Test-only: forget the provided fleet between test cases.
export function resetAttentionQueueForTests(): void {
  setQueue(null);
}

/// Lanes needing the operator, any kind, newest activity first - the home screen's strips above
/// the hairline rule.
export function needsInputLanes(lanes: Lane[]): NeedsYouRow[] {
  return lanes
    .filter((lane) => {
      const state = laneState(lane);
      return state !== null && isUrgentState(state);
    })
    .sort(byNewestActivity)
    .map((lane) => ({ lane, ...needsYouLine(lane) }));
}

/// Every other lane, newest activity first - the plain one-line strips under the rule.
export function recentLanes(lanes: Lane[]): Lane[] {
  const urgent = new Set(needsInputLanes(lanes).map((row) => row.lane.id));
  return lanes.filter((lane) => !urgent.has(lane.id)).sort(byNewestActivity);
}

/// Lowercase, hyphenated, ascii-only, capped so a long task description makes a reasonable branch
/// segment. Never empty: a title with no latin/digit characters still gets a name.
export function slugify(text: string): string {
  const slug = text
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 40)
    .replace(/-+$/g, "");
  return slug || "task";
}

/// A branch name derived from the compose text, unique against the repo's existing lane
/// branches: the bare slug, or the slug with the smallest free `-n` suffix.
export function uniqueBranchName(headline: string, existingBranches: Iterable<string>): string {
  const base = slugify(headline);
  const taken = new Set(existingBranches);
  if (!taken.has(base)) return base;
  for (let n = 2; ; n += 1) {
    const candidate = `${base}-${n}`;
    if (!taken.has(candidate)) return candidate;
  }
}

/// A strip's title: the lane's transcript headline when the daemon has one cached, else the
/// branch name, else the worktree name for a detached lane. `headline` is `undefined` while the
/// `lane.headline` RPC is still in flight, in which case the fallback shows rather than a blank.
export function laneTitle(lane: Lane, headline: string | null | undefined): string {
  return headline?.trim() || lane.worktree.branch || lane.worktree.name;
}

/// The strip board's compact age column: no "ago" suffix, so it fits the mock's narrow fixed
/// column. Distinct from `formatRelativeTime`, which is prose-length for use elsewhere.
export function formatStripAge(iso: string, now: number = Date.now()): string {
  const then = Date.parse(iso);
  if (Number.isNaN(then)) return "";
  const diffSecs = Math.max(0, Math.round((now - then) / 1000));
  const MINUTE = 60;
  const HOUR = MINUTE * 60;
  const DAY = HOUR * 24;
  if (diffSecs < MINUTE) return "now";
  if (diffSecs < HOUR) return `${Math.floor(diffSecs / MINUTE)}m`;
  if (diffSecs < DAY) return `${Math.floor(diffSecs / HOUR)}h`;
  return `${Math.floor(diffSecs / DAY)}d`;
}

/// Which SVG mark and tone a strip's status column shows, from the same state vocabulary the
/// sidebar reads. Empty rosters, quiet sessions and exited processes have distinct marks.
export function stripMark(state: AgentState | null): { icon: "bolt" | "play" | "stop" | "check" | "idle" | "branch"; tone: LaneTone } {
  if (state === null) return { icon: "branch", tone: "muted" };
  if (state === "stalled" || state === "limited") return { icon: "bolt", tone: "fault" };
  if (state !== null && isUrgentState(state)) return { icon: "bolt", tone: "attention" };
  if (state === "running" || state === "inferred") return { icon: "play", tone: "signal" };
  if (state === "exited") return { icon: "stop", tone: "muted" };
  return { icon: "idle", tone: "muted" };
}

/// Exited means the process is gone, not that the task succeeded. A check requires the
/// daemon's explicit end-of-turn classification; keep shared urgency and sorting unchanged.
export function stripStatus(lane: Lane): ReturnType<typeof stripMark> & { label: string } {
  const state = laneState(lane);
  const sessions = lane.agent_sessions.filter((agent) => agentStateIn(lane, agent) === state);
  if (state === "needs-you" && sessions.length > 0 && sessions.every((agent) =>
    !agent.pending_dialog && !agent.pending_prompt
    && (agent.attention_kind === "end_of_turn" || agent.attention_kind === "done_candidate")
  )) return { icon: "check", tone: "attention", label: "Turn complete" };
  return { ...stripMark(state), label: stateLabel(state) };
}

const STATE_LABELS: Record<AgentState, string> = {
  decision: "Decision", stalled: "Stalled", limited: "Limited", "needs-you": "Needs you",
  external: "External", running: "Running", inferred: "Activity", idle: "Idle", exited: "Exited",
};

/// The word a state is shown as, in sentence case, wherever Home or a lane's context names it.
export function stateLabel(state: AgentState | null): string {
  return state === null ? "No agent" : STATE_LABELS[state];
}
