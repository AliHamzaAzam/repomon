import { For, Match, Show, Switch, createEffect, createMemo, createSignal, createUniqueId, onCleanup, onMount, untrack, type JSX } from "solid-js";
import { openUrl } from "@tauri-apps/plugin-opener";

import type { AgentChoice, Lane, PendingDialog, PullRequestSummary } from "../bindings";
import { pullRequests, refreshPullRequests } from "../stores/pullRequests";
import { isForeground, startVisibilityPolling } from "../stores/visibilityPolling";
import { fetchAgentChoices, modelChoicesFor, pickDefaultAgent } from "../ipc/agentChoices";
import { openDaemonLog } from "../ipc/boot";
import { pickDirectory } from "../ipc/dialog";
import { translateError } from "../ipc/errors";
import { daemonCall } from "../ipc/rpc";
import type { ActionsStore } from "../stores/actions";
import type { ApprovalStore } from "../stores/approvals";
import type { PendingApproval } from "../ipc/rpc";
import { isUnconfirmed, laneIndicatorTitle, laneState, type FleetStore } from "../stores/fleet";
import {
  formatStripAge,
  inlineOptions,
  laneTitle,
  needsInputLanes,
  promptRows,
  provideAttentionQueue,
  recentLanes,
  stripStatus,
  uniqueBranchName,
  type NeedsYouRow,
} from "../stores/home";
import { plural } from "../plural";
import Select from "./controls/Select";
import { dialogSummary, optionLabel, validDialog } from "./ConversationPane";
import { AgentIcon, IconArrowUp, IconBolt, IconCheck, IconChevronRight, IconFolder, IconGitBranch, IconIdle, IconPlay, IconPlus, IconRefresh, IconShield, IconStop } from "./icons";

/// Re-fetches the headline cache and the PR list on this cadence, matching the daemon's own
/// cache TTLs so a poll never runs ahead of data the daemon hasn't recomputed yet.
const HEADLINE_REFRESH_MS = 20_000;
const PR_REFRESH_MS = 30_000;
/// How many `lane.headline` calls go out at once. A large fleet used to send one per lane in a
/// single burst.
const HEADLINE_BATCH = 6;
/// How long Home shows placeholder strips for a fleet that has not synced before it says so.
/// The same patience the shell gives a dropped connection.
const UNSYNCED_PATIENCE_MS = 5_000;
/// How long an answered row takes to leave. Matches `--motion-snap`.
const ROW_LEAVE_MS = 310;
/// How long an answered lane is kept out of the attention list while the fleet still reports
/// the question it was asking. Past this the answer is taken not to have landed.
const ANSWER_HOLD_MS = 8_000;
/// How long pointer clicks on the board are ignored after an answer lands. The rows below slide
/// up under the pointer, and the second half of a double click must not answer the next
/// question or open whichever lane arrived there.
const ANSWER_GUARD_MS = 600;
/// How long the confirmation of an answer stays in the section header.
const CONFIRMATION_MS = 6_000;
/// How long a failed dialog read waits before it is tried again.
const PROMPT_RETRY_MS = 10_000;
/// A choice this short is never truncated: "Yes" must not give way to its longer neighbours.
const SHORT_CHOICE = 12;
/// Past this many characters across a row's choices, a narrow pane gives them their own line.
const LONG_CHOICES = 28;

// Preserve the strip board, but make the ordinary repo/branch pair its first-class identity.
// Wide windows show more lanes beside repository context, without stretching each strip.
const STATUS_TONE = { attention: "text-attention", signal: "text-signal", fault: "text-fault", muted: "text-muted" };

/// A failure as Home words it: what did not happen, an optional plain next step, and the exact
/// text it failed with for whoever needs it.
interface Problem {
  title: string;
  hint?: string;
  detail?: string;
}

function problemFrom(title: string, cause: unknown, context?: Parameters<typeof translateError>[1]): Problem {
  const translated = translateError(cause, context);
  return {
    title,
    hint: translated.isMissingBinary ? translated.friendly : undefined,
    detail: translated.raw,
  };
}

function ProblemNote(props: { problem: Problem; children?: JSX.Element }) {
  return (
    <div class="home-problem" role="alert">
      <p class="home-problem-title">{props.problem.title}</p>
      <Show when={props.problem.hint}><p class="home-problem-hint">{props.problem.hint}</p></Show>
      <Show when={props.problem.detail}><p class="home-problem-detail">{props.problem.detail}</p></Show>
      {props.children}
    </div>
  );
}

function StripStatusMark(props: { status: ReturnType<typeof stripStatus>; title?: string }) {
  return (
    <span class={`home-state-mark ${STATUS_TONE[props.status.tone]}`} title={props.title ?? props.status.label} aria-hidden="true">
      <Switch>
        <Match when={props.status.icon === "bolt"}><IconBolt size={14} /></Match>
        <Match when={props.status.icon === "play"}><IconPlay size={14} /></Match>
        <Match when={props.status.icon === "check"}><IconCheck size={14} /></Match>
        <Match when={props.status.icon === "stop"}><IconStop size={14} /></Match>
        <Match when={props.status.icon === "idle"}><IconIdle size={14} /></Match>
        <Match when={props.status.icon === "branch"}><IconGitBranch size={14} /></Match>
      </Switch>
    </span>
  );
}

function LaneIdentity(props: { lane: Lane; headline?: string | null; repeated?: boolean }) {
  return (
    <span class="home-identity">
      <span class="home-repo">{props.lane.repo.label ?? props.lane.repo.name}</span>
      <span class={`home-title ${props.headline?.trim() ? "" : "is-branch"}`}>
        <Show when={!props.headline?.trim()}><IconGitBranch size={12} /></Show>
        <span class="truncate">{laneTitle(props.lane, props.headline)}</span>
        <Show when={props.repeated}><span class="shrink-0 text-xs text-muted">lane {props.lane.id}</span></Show>
      </span>
    </span>
  );
}

const repoLabel = (lane: Lane) => lane.repo.label ?? lane.repo.name;
const laneIdentity = (lane: Lane, headline?: string | null) => `${repoLabel(lane)}: ${laneTitle(lane, headline)}`;

/// The tooltip every lane row carries: who it is, why it reads the way it does, where it lives,
/// and whether the daemon's latest report still mentions it.
function laneRowTitle(lane: Lane, headline: string | null | undefined, status: string): string {
  const lines = [laneIdentity(lane, headline), laneIndicatorTitle(lane) ?? status, lane.worktree.path];
  if (isUnconfirmed(lane)) lines.push("Not in the daemon's latest report. Showing what it last said.");
  return lines.join("\n");
}

function LaneStrip(props: { lane: Lane; headline?: string | null; repeated?: boolean; answered?: string; onOpen: () => void }) {
  // An answered lane waits here until the fleet catches up: saying "Decision" for a question
  // that has just been answered would send the operator back to it.
  const status = (): ReturnType<typeof stripStatus> =>
    props.answered !== undefined ? { icon: "check", tone: "muted", label: "Answered" } : stripStatus(props.lane);
  return (
    <button
      type="button"
      data-home-row
      class="home-strip focus-ring"
      onClick={props.onOpen}
      aria-label={`${laneIdentity(props.lane, props.headline)}${props.repeated ? `, lane ${props.lane.id}` : ""}, ${status().label}`}
      title={laneRowTitle(props.lane, props.headline, status().label)}
    >
      <StripStatusMark status={status()} title={props.answered !== undefined ? `Answered ${props.answered}` : laneIndicatorTitle(props.lane)} />
      <LaneIdentity lane={props.lane} headline={props.headline} repeated={props.repeated} />
      <span class={`home-state ${STATUS_TONE[status().tone]}`}>{status().label}</span>
      <span class="home-age" title={`Last activity: ${props.lane.last_activity_at}`}>{formatStripAge(props.lane.last_activity_at)}</span>
    </button>
  );
}

/// A lane that needs the operator. The row opens the lane, as every row does; a short list of
/// choices is answered in place, by button or by its number while the row has focus.
function AttentionRow(props: {
  row: NeedsYouRow;
  headline?: string | null;
  repeated?: boolean;
  /// The dialog read for this row. `undefined` while unread or unreadable, `null` for none.
  dialog: PendingDialog | null | undefined;
  /// An answer is on its way to the daemon, for this row or another.
  busy: boolean;
  sending: boolean;
  leaving: boolean;
  onOpen: () => void;
  onAnswer: (index: number) => void;
}) {
  const questionId = createUniqueId();
  const lane = () => props.row.lane;
  const status = () => stripStatus(lane());
  const options = createMemo(() => inlineOptions(props.dialog));
  const body = createMemo(() => (props.dialog?.body ?? []).filter((line) => line.trim()));
  // Choices too long to share a line with the question in a narrow pane get a line of their own.
  const longChoices = createMemo(() => options().reduce((total, option) => total + optionLabel(option).length, 0) > LONG_CHOICES);
  const question = () => {
    const dialog = props.dialog;
    if (dialog) return dialog.title ? `${dialog.title}: "${dialog.question}"` : `"${dialog.question}"`;
    if (props.row.question) return props.row.isQuestion ? `"${props.row.question}"` : props.row.question;
    return status().label === "Turn complete" ? "Ready for your review" : "Waiting on you";
  };
  function onKeyDown(event: KeyboardEvent) {
    if (event.metaKey || event.ctrlKey || event.altKey || event.repeat) return;
    if (!/^[1-9]$/.test(event.key)) return;
    const index = Number(event.key) - 1;
    if (index >= options().length) return;
    event.preventDefault();
    props.onAnswer(index);
  }
  return (
    <div class="home-attention-slot" classList={{ "is-leaving": props.leaving }} inert={props.leaving || undefined} aria-hidden={props.leaving ? "true" : undefined}>
      <div class="home-attention" classList={{ "is-sending": props.sending, "has-long-choices": longChoices() }}>
        <StripStatusMark status={status()} title={laneIndicatorTitle(lane())} />
        <button
          type="button"
          data-home-row
          data-lane-id={lane().id}
          class="home-attention-open"
          onClick={props.onOpen}
          onKeyDown={onKeyDown}
          aria-label={`${laneIdentity(lane(), props.headline)}${props.repeated ? `, lane ${lane().id}` : ""}, ${status().label}`}
          aria-describedby={questionId}
          aria-keyshortcuts={options().length ? options().map((_, index) => String(index + 1)).join(" ") : undefined}
          title={laneRowTitle(lane(), props.headline, status().label)}
        >
          <LaneIdentity lane={lane()} headline={props.headline} repeated={props.repeated} />
        </button>
        <span class="home-meta">
          <span class={`home-state ${STATUS_TONE[status().tone]}`}>{status().label}</span>
          <span class="home-age" title={`Last activity: ${lane().last_activity_at}`}>{formatStripAge(lane().last_activity_at)}</span>
        </span>
        <span class="home-question" id={questionId}>
          <span class="truncate">{question()}</span>
          <Show when={body()[0]}>
            {(line) => (
              <span class="home-question-body" title={body().join("\n")}>
                <span class="truncate">{line()}</span>
                <Show when={body().length > 1}><span class="home-question-more">+{plural(body().length - 1, "line")}</span></Show>
              </span>
            )}
          </Show>
        </span>
        <Show
          when={options().length > 0}
          fallback={<span class="home-answer home-answer-open" aria-hidden="true">Open</span>}
        >
          <div class="home-answers" role="group" aria-label={`Answer ${laneIdentity(lane(), props.headline)}`}>
            <For each={options()}>
              {(option, index) => (
                <button
                  type="button"
                  class="home-answer focus-ring"
                  classList={{ "is-primary": index() === 0, "is-short": optionLabel(option).length <= SHORT_CHOICE }}
                  disabled={props.busy}
                  title={option.description ? `${option.text}\n${option.description}` : option.text}
                  onClick={() => props.onAnswer(index())}
                >
                  <span class="home-answer-key" aria-hidden="true">{index() + 1}</span>
                  <span class="truncate">{optionLabel(option)}</span>
                </button>
              )}
            </For>
          </div>
        </Show>
      </div>
    </div>
  );
}

/// When a held action stops being approvable, as a local clock time.
function expiryLabel(expiresAt: string): string {
  const at = new Date(expiresAt);
  if (Number.isNaN(at.getTime())) return "";
  return `expires ${at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}`;
}

/// An action repomind asked for that the daemon holds for a person: what it would do, when the
/// request lapses, and the two answers. Nothing runs until Approve is pressed.
function ApprovalRow(props: { item: PendingApproval; busy: boolean; onApprove: () => void; onReject: () => void }) {
  const detailId = createUniqueId();
  return (
    <div class="home-attention-slot">
      <div class="home-attention" data-approval-id={props.item.id}>
        <span class="home-state-mark text-attention" aria-hidden="true"><IconShield size={14} /></span>
        <span class="home-identity">
          <span class="home-title truncate" title={props.item.summary}>{props.item.summary}</span>
        </span>
        <span class="home-meta">
          <span class="home-state text-attention">Held</span>
        </span>
        <span class="home-question" id={detailId}>
          <span class="truncate">{props.item.requested_by} asked · {props.item.action} · {expiryLabel(props.item.expires_at)}</span>
        </span>
        <div class="home-answers" role="group" aria-label={`Answer: ${props.item.summary}`} aria-describedby={detailId}>
          <button type="button" class="home-answer is-primary is-short focus-ring" disabled={props.busy} onClick={props.onApprove}>
            <span class="truncate">Approve</span>
          </button>
          <button type="button" class="home-answer is-short focus-ring" disabled={props.busy} onClick={props.onReject}>
            <span class="truncate">Reject</span>
          </button>
        </div>
      </div>
    </div>
  );
}

function PrStrip(props: { pr: PullRequestSummary }) {
  return (
    <button
      type="button"
      data-home-row
      class="home-strip focus-ring"
      onClick={() => void openUrl(props.pr.url)}
      aria-label={`${props.pr.repo_name}: ${props.pr.title}, pull request`}
    >
      <span class="home-state-mark text-muted"><IconGitBranch size={14} /></span>
      <span class="home-identity">
        <span class="home-repo">{props.pr.repo_name}</span>
        <span class="home-title truncate">#{props.pr.number} {props.pr.title}</span>
      </span>
      <span class="home-state text-muted">Pull request</span>
      <span class="home-age"><IconChevronRight size={12} /></span>
    </button>
  );
}

export interface HomeScreenProps {
  fleet: FleetStore;
  /// The shell's shared actions. Optional so the screen mounts on its own: without them it adds
  /// a repository through the same picker and RPC directly, and does not offer System settings.
  actions?: Pick<ActionsStore, "addRepo" | "openSettingsTab">;
  /// Reopens the setup wizard. Offered on an empty fleet when provided.
  onReplayOnboarding?: () => void;
  /// Actions repomind asked for that wait on a person. Listed above "Needs you" when present.
  approvals?: ApprovalStore;
}

export default function HomeScreen(props: HomeScreenProps) {
  let inputRef: HTMLInputElement | undefined;
  let stripsRef: HTMLDivElement | undefined;
  let disposed = false;
  onCleanup(() => { disposed = true; });

  // The Chat view of a lane is not handed the fleet. This lets it offer the next lane that
  // needs the operator once it has answered one.
  provideAttentionQueue(props.fleet);

  const [choices, setChoices] = createSignal<AgentChoice[]>([]);
  const [agentsLoaded, setAgentsLoaded] = createSignal(false);
  const [text, setText] = createSignal("");
  const [repoId, setRepoId] = createSignal<number | null>(null);
  const [agent, setAgent] = createSignal("");
  const [model, setModel] = createSignal("");
  // What a task being started is doing right now. Non-null for exactly as long as it is busy.
  const [progress, setProgress] = createSignal<{ branch: string; repo: string; agent: string; laneMade: boolean } | null>(null);
  const busy = () => progress() !== null;
  const [composeProblem, setComposeProblem] = createSignal<Problem | null>(null);
  const [detectProblem, setDetectProblem] = createSignal<Problem | null>(null);
  const [stillWaiting, setStillWaiting] = createSignal(false);
  const [logProblem, setLogProblem] = createSignal<string | null>(null);

  const [headlines, setHeadlines] = createSignal<Record<number, string | null>>({});
  const prs = pullRequests;

  const synced = () => props.fleet.synced();
  const needsInput = createMemo(() => needsInputLanes(props.fleet.fleetLanes()));
  const recent = createMemo(() => recentLanes(props.fleet.fleetLanes()));
  const repeatedIdentities = createMemo(() => {
    const counts = new Map<string, number>();
    for (const lane of props.fleet.fleetLanes()) {
      const key = `${lane.repo.id}:${laneTitle(lane, headlines()[lane.id])}`;
      counts.set(key, (counts.get(key) ?? 0) + 1);
    }
    return counts;
  });
  const repeated = (lane: Lane) => (repeatedIdentities().get(`${lane.repo.id}:${laneTitle(lane, headlines()[lane.id])}`) ?? 0) > 1;
  const modelOptions = createMemo(() => modelChoicesFor(agent()));
  const hasContent = createMemo(() => props.fleet.fleetLanes().length > 0 || prs().length > 0);
  const noRepos = () => props.fleet.visibleRepos().length === 0;
  const emptyFleet = () => noRepos() && props.fleet.fleetLanes().length === 0;
  const ready = () => synced() && !noRepos();

  let detecting = false;
  function loadAgentChoices() {
    if (detecting) return;
    detecting = true;
    setDetectProblem(null);
    void fetchAgentChoices()
      .then((detected) => {
        if (disposed) return;
        const list = Array.isArray(detected) ? detected : [];
        setChoices(list);
        setAgent(pickDefaultAgent(list));
        setAgentsLoaded(true);
      })
      .catch((cause: unknown) => { if (!disposed) setDetectProblem(problemFrom("Couldn't load the agent list", cause)); })
      .finally(() => { detecting = false; });
  }

  // The agent list is asked for once the fleet has synced, never before: a daemon that is still
  // starting has no answer, and its refusal is not an error in the task the operator has not
  // typed yet. A later outage is the shell's to report, so a failure that arrives with one stays
  // quiet here and is asked again when the fleet loads.
  createEffect(() => {
    if (!synced() || props.fleet.error() || agentsLoaded()) return;
    untrack(loadAgentChoices);
  });

  onMount(() => {
    inputRef?.focus();
    if (!synced()) {
      const patience = setTimeout(() => setStillWaiting(true), UNSYNCED_PATIENCE_MS);
      onCleanup(() => clearTimeout(patience));
    }

    // Both refreshes below keep what is on screen while they run and when they fail: a title or
    // a pull request strip is replaced by a newer answer, never by nothing. Neither runs while
    // the window is hidden or unfocused; returning to it refreshes at once.
    void refreshPullRequests();
    const stopPrPolling = startVisibilityPolling(() => {
      // The interval and the freshness window are the same length, so allow for timer jitter.
      if (isForeground()) void refreshPullRequests(PR_REFRESH_MS - 1_000);
    }, PR_REFRESH_MS);
    const stopHeadlinePolling = startVisibilityPolling(() => {
      if (isForeground()) void revalidateHeadlines();
    }, HEADLINE_REFRESH_MS);
    onCleanup(() => {
      headlinesDisposed = true;
      stopPrPolling();
      stopHeadlinePolling();
    });
  });

  // The first sync is when the composer becomes usable and the pull requests answerable. It was
  // disabled until now, so the focus it was given on mount did not take.
  let wasSynced = untrack(synced);
  createEffect(() => {
    if (!synced() || wasSynced) return;
    wasSynced = true;
    void refreshPullRequests();
    queueMicrotask(() => {
      if (!disposed && (document.activeElement === document.body || document.activeElement === null)) inputRef?.focus();
    });
  });

  createEffect(() => {
    if (repoId() !== null) return;
    const first = props.fleet.visibleRepos()[0];
    if (first) setRepoId(first.id);
  });

  createEffect(() => {
    const opts = modelOptions();
    if (opts.length === 0) {
      if (model() !== "") setModel("");
      return;
    }
    if (!opts.includes(model())) setModel(opts[0]);
  });

  // Lanes whose headline was asked for in the current refresh cycle, answered or not. A lane is
  // asked once per cycle: the fleet re-renders this board every heartbeat, and without this a
  // headline still in flight (or one that failed) was requested again on every one of them.
  const headlineAsked = new Set<number>();
  // Lanes whose headline call has been issued or queued and has not settled. A new cycle never
  // asks for these again: a slow daemon would otherwise collect one more call per lane per cycle.
  const headlinePending = new Set<number>();
  let headlineCycleRunning = false;
  let headlinesDisposed = false;
  const stripLaneIds = () => [...needsInput().map((row) => row.lane.id), ...recent().map((lane) => lane.id)];

  async function fetchHeadlines(ids: number[]) {
    const wanted = ids.filter((id) => !headlineAsked.has(id) && !headlinePending.has(id));
    if (!wanted.length) return;
    for (const id of wanted) { headlineAsked.add(id); headlinePending.add(id); }
    for (let start = 0; start < wanted.length; start += HEADLINE_BATCH) {
      const answers = await Promise.all(
        wanted.slice(start, start + HEADLINE_BATCH).map((id) =>
          daemonCall("lane.headline", { lane_id: id })
            .then((headline) => [id, headline] as const)
            // A failed call leaves the lane's current title alone until the next cycle.
            .catch(() => null)
            .finally(() => headlinePending.delete(id)),
        ),
      );
      if (headlinesDisposed) return;
      const fresh = answers.filter((answer): answer is readonly [number, string | null] => answer !== null);
      if (fresh.length) setHeadlines((prev) => ({ ...prev, ...Object.fromEntries(fresh) }));
    }
  }

  /// Ask for every strip's headline again, leaving the current titles in place until each new
  /// one arrives. Skipped while the previous cycle is still running.
  async function revalidateHeadlines() {
    if (headlineCycleRunning) return;
    headlineCycleRunning = true;
    try {
      headlineAsked.clear();
      await fetchHeadlines(untrack(stripLaneIds));
    } finally {
      headlineCycleRunning = false;
    }
  }

  // A lane that joins the board gets its headline without waiting for the next cycle.
  createEffect(() => {
    void fetchHeadlines(stripLaneIds());
  });

  // --- Answering from Home ---------------------------------------------------------------------

  // Lanes answered from here, until the fleet stops reporting the question they were asked.
  // `row` and `index` are where the row stood, so it can be seen leaving from that place even
  // when the fleet has already moved the lane on.
  const [answered, setAnswered] = createSignal<Record<number, { label: string; fingerprint: string; leaving: boolean; row: NeedsYouRow; index: number }>>({});
  const [answering, setAnswering] = createSignal<number | null>(null);
  const [answerProblem, setAnswerProblem] = createSignal<Problem | null>(null);
  const [confirmation, setConfirmation] = createSignal<string | null>(null);
  const answerTimers = new Map<number, ReturnType<typeof setTimeout>[]>();
  let confirmationTimer: ReturnType<typeof setTimeout> | undefined;
  let problemTimer: ReturnType<typeof setTimeout> | undefined;
  let guardUntil = 0;

  const answeredFor = (row: NeedsYouRow) => {
    const done = answered()[row.lane.id];
    return done && (done.leaving || done.fingerprint === (row.prompt?.fingerprint ?? "")) ? done : undefined;
  };
  // What the attention list renders: every lane that needs the operator, less the ones just
  // answered. A row on its way out is still listed so it can be seen leaving.
  const attention = createMemo(() => {
    const rows = needsInput().filter((row) => { const done = answeredFor(row); return !done || done.leaving; });
    for (const [id, done] of Object.entries(answered())) {
      if (done.leaving && !rows.some((row) => row.lane.id === Number(id))) rows.splice(Math.min(done.index, rows.length), 0, done.row);
    }
    return rows;
  });
  const waiting = createMemo(() => attention().filter((row) => !answeredFor(row)));
  // Answered lanes the fleet still reports as asking. They sit at the head of the recent lanes,
  // marked Answered, until the next report moves them there for real.
  const settled = createMemo(() => needsInput().filter((row) => { const done = answeredFor(row); return !!done && !done.leaving; }));
  const settledIds = createMemo(() => new Set(settled().map((row) => row.lane.id)));
  const recentList = createMemo(() => [...settled().map((row) => row.lane), ...recent()]);
  // Rows keyed by lane, so a fleet update repaints a row in place instead of replacing the
  // element the operator has focus on.
  const attentionById = createMemo(() => new Map(attention().map((row) => [row.lane.id, row])));
  const attentionIds = createMemo(() => attention().map((row) => row.lane.id), [] as number[], {
    equals: (a, b) => a.length === b.length && a.every((id, index) => id === b[index]),
  });

  function dropAnswered(laneId: number) {
    for (const timer of answerTimers.get(laneId) ?? []) clearTimeout(timer);
    answerTimers.delete(laneId);
    setAnswered((prev) => {
      if (!(laneId in prev)) return prev;
      const next = { ...prev };
      delete next[laneId];
      return next;
    });
  }
  // The fleet has caught up with an answer once the lane stops asking, or asks something else.
  createEffect(() => {
    const rows = new Map(needsInput().map((row) => [row.lane.id, row]));
    for (const [id, done] of Object.entries(answered())) {
      if (done.leaving) continue;
      const row = rows.get(Number(id));
      if (!row || (row.prompt?.fingerprint ?? "") !== done.fingerprint) dropAnswered(Number(id));
    }
  });
  onCleanup(() => {
    for (const timers of answerTimers.values()) timers.forEach(clearTimeout);
    if (confirmationTimer !== undefined) clearTimeout(confirmationTimer);
    if (problemTimer !== undefined) clearTimeout(problemTimer);
  });

  // The dialog read for each row, with what the row was asking when it was read.
  const [dialogs, setDialogs] = createSignal<Record<number, { fingerprint: string; dialog: PendingDialog | null }>>({});
  const promptInFlight = new Map<number, string>();
  const promptFailedAt = new Map<number, number>();
  const [foreground, setForeground] = createSignal(isForeground());
  onMount(() => {
    const update = () => setForeground(isForeground());
    window.addEventListener("focus", update);
    window.addEventListener("blur", update);
    document.addEventListener("visibilitychange", update);
    onCleanup(() => {
      window.removeEventListener("focus", update);
      window.removeEventListener("blur", update);
      document.removeEventListener("visibilitychange", update);
    });
  });
  const dialogFor = (row: NeedsYouRow) => {
    const read = dialogs()[row.lane.id];
    return read && read.fingerprint === row.prompt?.fingerprint ? read.dialog : undefined;
  };
  // Read the live dialog for the first few rows that are asking something, once per question.
  // Each read costs the daemon a pane capture, and nobody answers from a window they are not
  // in, so a background window waits until it is back in front.
  createEffect(() => {
    const wanted = promptRows(waiting());
    if (!foreground()) return;
    const known = dialogs();
    for (const row of wanted) {
      const { window: target, fingerprint } = row.prompt!;
      const laneId = row.lane.id;
      if (known[laneId]?.fingerprint === fingerprint || promptInFlight.get(laneId) === fingerprint) continue;
      if (Date.now() - (promptFailedAt.get(laneId) ?? 0) < PROMPT_RETRY_MS) continue;
      promptInFlight.set(laneId, fingerprint);
      void daemonCall("agent.prompt", { lane_id: laneId, window: target })
        .then((result) => {
          if (disposed) return;
          promptFailedAt.delete(laneId);
          setDialogs((prev) => ({ ...prev, [laneId]: { fingerprint, dialog: validDialog(result?.dialog) ? result.dialog : null } }));
        })
        // An unread row offers the lane instead of choices. Nothing is lost by waiting.
        .catch(() => { promptFailedAt.set(laneId, Date.now()); })
        .finally(() => { if (promptInFlight.get(laneId) === fingerprint) promptInFlight.delete(laneId); });
    }
  });
  function forgetDialog(laneId: number) {
    promptFailedAt.delete(laneId);
    setDialogs((prev) => {
      if (!(laneId in prev)) return prev;
      const next = { ...prev };
      delete next[laneId];
      return next;
    });
  }

  /// Put the keyboard on the next question that can be answered here, so it is one key away:
  /// the nearest one below the answered row, else the nearest above. With none left it goes to
  /// the row that took the answered one's place, and with no attention rows at all to the first
  /// recent lane. Never to the composer, where the next digit would be typed into a task.
  function focusAfterAnswer(order: NeedsYouRow[], laneId: number) {
    const index = order.findIndex((row) => row.lane.id === laneId);
    const remaining = order.filter((row) => row.lane.id !== laneId);
    const answerable = (row: NeedsYouRow) => inlineOptions(dialogFor(row)).length > 0;
    const target = remaining.slice(index).find(answerable)
      ?? remaining.slice(0, index).reverse().find(answerable)
      ?? remaining[index]
      ?? remaining[index - 1];
    const next = target
      ? stripsRef?.querySelector<HTMLElement>(`[data-home-row][data-lane-id="${target.lane.id}"]`)
      : stripsRef?.querySelector<HTMLElement>(".home-lane-grid [data-home-row]");
    next?.focus();
  }

  async function answer(row: NeedsYouRow, index: number) {
    const prompt = row.prompt;
    const dialog = dialogFor(row);
    const option = dialog?.options[index];
    const laneId = row.lane.id;
    if (!prompt || !dialog || !option || answering() !== null || untrack(answered)[laneId]) return;
    const repo = repoLabel(row.lane);
    const hadFocus = !!stripsRef?.querySelector(`[data-home-row][data-lane-id="${laneId}"]`)?.closest(".home-attention")?.contains(document.activeElement);
    setAnswering(laneId);
    setAnswerProblem(null);
    try {
      const result = await daemonCall("agent.answer", { lane_id: laneId, window: prompt.window, choice: index, expect_summary: dialogSummary(dialog), expect_fingerprint: dialog.fingerprint });
      if (disposed) return;
      const label = result?.answered?.trim() || optionLabel(option);
      const order = untrack(waiting);
      guardUntil = Date.now() + ANSWER_GUARD_MS;
      setAnswered((prev) => ({ ...prev, [laneId]: { label, fingerprint: prompt.fingerprint, leaving: true, row, index: Math.max(0, order.findIndex((item) => item.lane.id === laneId)) } }));
      answerTimers.set(laneId, [
        setTimeout(() => setAnswered((prev) => (prev[laneId] ? { ...prev, [laneId]: { ...prev[laneId], leaving: false } } : prev)), ROW_LEAVE_MS),
        // Still asking the same thing after this long: the answer did not land. Bring the row
        // back with a fresh read rather than keep saying Answered.
        setTimeout(() => { forgetDialog(laneId); dropAnswered(laneId); }, ANSWER_HOLD_MS),
      ]);
      setConfirmation(`Answered ${label} · ${repo}`);
      if (confirmationTimer !== undefined) clearTimeout(confirmationTimer);
      confirmationTimer = setTimeout(() => setConfirmation(null), CONFIRMATION_MS);
      if (hadFocus) focusAfterAnswer(order, laneId);
      void props.fleet.refresh();
    } catch (cause) {
      if (disposed) return;
      // Most often the question changed underneath the row. Read it again.
      forgetDialog(laneId);
      setAnswerProblem(problemFrom(`Couldn't answer ${repo}`, cause));
      if (problemTimer !== undefined) clearTimeout(problemTimer);
      problemTimer = setTimeout(() => setAnswerProblem(null), 12_000);
    } finally {
      setAnswering(null);
    }
  }

  // --- Starting a task -------------------------------------------------------------------------

  async function submit(event: Event) {
    event.preventDefault();
    const task = text().trim();
    const repo = repoId();
    if (!ready() || !task || repo === null || !agent() || busy()) return;
    const existingBranches = props.fleet
      .lanes()
      .filter((lane) => lane.repo.id === repo)
      .map((lane) => lane.worktree.branch)
      .filter((branch): branch is string => Boolean(branch));
    const branch = uniqueBranchName(task, existingBranches);
    const target = props.fleet.visibleRepos().find((item) => item.id === repo);
    const starting = agent();
    setProgress({ branch, repo: target?.label ?? target?.name ?? "the repository", agent: starting, laneMade: false });
    setComposeProblem(null);
    let laneMade = false;
    try {
      const lane = await daemonCall("lane.create", { repo_id: repo, branch });
      laneMade = true;
      setProgress((current) => current && { ...current, laneMade: true });
      await daemonCall("agent.spawn", { lane_id: lane.id, agent: starting, task, model: model() || undefined });
      await props.fleet.refresh();
      props.fleet.setSelectedLaneId(lane.id);
      setText("");
    } catch (cause) {
      setComposeProblem(laneMade
        ? problemFrom(`Lane ${branch} was created, but ${starting} didn't start`, cause, { agent: starting })
        : problemFrom("Couldn't create the lane", cause, { binary: "git" }));
      // The lane exists even though its agent does not: show it rather than leave it a surprise.
      if (laneMade) void props.fleet.refresh();
    } finally {
      setProgress(null);
    }
  }

  async function addRepository() {
    if (props.actions) { void props.actions.addRepo(); return; }
    setComposeProblem(null);
    try {
      const path = await pickDirectory("Choose a git repository");
      if (!path) return;
      await daemonCall("repo.add", { path });
      await props.fleet.refresh();
    } catch (cause) {
      setComposeProblem(problemFrom("Couldn't add the repository", cause, { binary: "git" }));
    }
  }

  async function showLog() {
    setLogProblem(null);
    try {
      await openDaemonLog();
    } catch (cause) {
      setLogProblem(cause instanceof Error ? cause.message : String(cause));
    }
  }

  // --- Pointer and keyboard --------------------------------------------------------------------

  /// Swallow pointer clicks on the board for a moment after an answer lands. A click made from
  /// the keyboard carries no pointer detail and is let through.
  function guardClick(event: MouseEvent) {
    if (event.detail === 0 || Date.now() >= guardUntil) return;
    event.stopPropagation();
    event.preventDefault();
  }

  /// Arrow keys follow the board as it is laid out, one column or two. From a choice button,
  /// left and right step through that row's choices, and up and down leave for the next row.
  function navigate(event: KeyboardEvent & { currentTarget: HTMLDivElement }) {
    if (!["ArrowDown", "ArrowUp", "ArrowLeft", "ArrowRight"].includes(event.key)) return;
    const active = document.activeElement;
    const down = event.key === "ArrowDown", up = event.key === "ArrowUp";
    const vertical = down || up;
    const direction = down || event.key === "ArrowRight" ? 1 : -1;
    const answers = active instanceof HTMLElement ? active.closest(".home-answers") : null;
    if (answers && !vertical) {
      const buttons = Array.from(answers.querySelectorAll<HTMLButtonElement>("button:not(:disabled)"));
      const next = buttons[buttons.indexOf(active as HTMLButtonElement) + direction];
      if (next) { event.preventDefault(); next.focus(); }
      return;
    }
    const rows = Array.from(event.currentTarget.querySelectorAll<HTMLElement>("[data-home-row]"))
      .filter((row) => row.getClientRects().length > 0 && !row.closest("[inert]"));
    const current = answers
      ? answers.closest(".home-attention")?.querySelector<HTMLElement>("[data-home-row]")
      : rows.find((row) => row === active);
    if (!current) return;
    const from = current.getBoundingClientRect();
    const candidates = rows.filter((row) => row !== current).map((row) => ({row, rect:row.getBoundingClientRect()}))
      .filter(({rect}) => vertical ? (rect.top - from.top) * direction > 1 : Math.abs(rect.top - from.top) < 2 && (rect.left - from.left) * direction > 1)
      .sort((a, b) => vertical ? Math.abs(a.rect.top - from.top) - Math.abs(b.rect.top - from.top) || Math.abs(a.rect.left - from.left) - Math.abs(b.rect.left - from.left) : Math.abs(a.rect.left - from.left) - Math.abs(b.rect.left - from.left));
    event.preventDefault();
    candidates[0]?.row.focus();
  }

  // One problem at a time under the field: a failed start outranks an agent list that did not
  // load, and the latter stays quiet while the fleet itself is failing to load.
  const shownProblem = () => composeProblem() ?? (props.fleet.error() ? null : detectProblem());
  const running = () => recent().filter((lane) => laneState(lane) === "running" || laneState(lane) === "inferred").length;
  const attentionHeading = createUniqueId();
  const approvalHeading = createUniqueId();
  const [approvalProblem, setApprovalProblem] = createSignal<Problem | null>(null);
  const [approvalNote, setApprovalNote] = createSignal<string | null>(null);
  const heldApprovals = () => props.approvals?.items() ?? [];
  async function answerApproval(item: PendingApproval, approve: boolean) {
    const store = props.approvals;
    if (!store) return;
    setApprovalProblem(null);
    try {
      await (approve ? store.approve(item.id) : store.reject(item.id));
      if (!disposed) setApprovalNote(`${approve ? "Approved" : "Rejected"}: ${item.summary}`);
    } catch (cause) {
      if (!disposed) setApprovalProblem(problemFrom(`Could not ${approve ? "approve" : "reject"} "${item.summary}"`, cause));
    }
  }
  const recentHeading = createUniqueId();
  const prHeading = createUniqueId();
  const composeNote = createUniqueId();

  return (
    <div class="home-screen h-full min-h-0 overflow-y-auto bg-background">
      <div class="home-layout" classList={{ "is-bare": !synced() || emptyFleet() }}><div class="home-board">
        <form class="home-compose" classList={{ "has-problem": !!shownProblem() && !busy() }} onSubmit={(event) => void submit(event)}>
          <div class="home-compose-field rounded" classList={{ "is-disabled": !ready() || busy() }}>
            <span class="home-compose-mark" aria-hidden="true">
              <IconChevronRight size={16} />
            </span>
            <input
              ref={inputRef}
              aria-label="Describe a task"
              aria-describedby={composeNote}
              class="home-compose-input"
              value={text()}
              placeholder={synced() ? "Describe a task" : "Waiting for the daemon"}
              disabled={!ready() || busy()}
              onInput={(event) => setText(event.currentTarget.value)}
            />
            <div class="home-compose-controls">
              <Select
                ariaLabel="Repository"
                variant="frameless"
                value={repoId() === null ? "" : String(repoId())}
                options={noRepos()
                  ? [{ value: "", label: synced() ? "No repository" : "Repository" }]
                  : props.fleet.visibleRepos().map((repo) => ({ value: String(repo.id), label: repo.label ?? repo.name }))}
                onChange={(value) => setRepoId(Number(value))}
                disabled={!ready() || busy()}
              />
              <Select
                ariaLabel="Agent kind"
                variant="frameless"
                value={agent()}
                options={choices().length
                  ? choices().map((choice) => ({
                      value: choice.name,
                      label: choice.name,
                      icon: <AgentIcon agent={choice.name} size={12} />,
                    }))
                  : [{ value: "", label: "Agent" }]}
                onChange={setAgent}
                disabled={!ready() || busy() || choices().length === 0}
              />
              <Show when={modelOptions().length > 0}>
                <Select
                  ariaLabel="Model"
                  variant="frameless"
                  value={model()}
                  options={modelOptions().map((value) => ({ value, label: value }))}
                  onChange={setModel}
                  disabled={!ready() || busy()}
                />
              </Show>
              <kbd class="home-compose-kbd" aria-hidden="true">Enter</kbd>
              <button
                type="submit"
                class="home-compose-send focus-ring rounded"
                aria-label={busy() ? "Starting task" : "Start task"}
                disabled={!ready() || busy() || !text().trim() || repoId() === null || !agent()}
              >
                <IconArrowUp size={16} />
              </button>
            </div>
          </div>
          <p class="home-compose-note" id={composeNote} role="status">
            <Show when={progress()} fallback={<Show when={synced() && noRepos()}>Add a repository to start a task.</Show>}>
              {(step) => <>{step().laneMade
                ? `Lane ${step().branch} is ready. Starting ${step().agent}.`
                : `Creating lane ${step().branch} in ${step().repo}, then starting ${step().agent}.`}</>}
            </Show>
          </p>
          <Show when={shownProblem()}>
            {(failed) => (
              <ProblemNote problem={failed()}>
                <Show when={failed() === detectProblem()}>
                  <button type="button" class="home-problem-action focus-ring" onClick={loadAgentChoices}>Try again</button>
                </Show>
              </ProblemNote>
            )}
          </Show>
        </form>

        <Switch>
          <Match when={!synced()}>
            <Show
              when={stillWaiting()}
              fallback={
                <div class="home-skeleton" role="status" aria-label="Connecting to the daemon">
                  <For each={[38, 52, 30, 46, 34]}>
                    {(width) => (
                      <div class="home-skeleton-strip">
                        <span class="home-skeleton-bar" style={{ width: "88px" }} />
                        <span class="home-skeleton-bar" style={{ width: `${width}%` }} />
                      </div>
                    )}
                  </For>
                </div>
              }
            >
              <div class="home-blank">
                <div class="empty-block" role="status">
                  <span class="empty-block-tile"><IconRefresh size={16} /></span>
                  <p class="empty-block-title">Can't reach the daemon yet</p>
                  <p class="empty-block-text">Your repositories and agents are untouched. Repomon keeps trying.</p>
                  <div class="empty-block-actions">
                    <button type="button" class="block-action focus-ring" onClick={() => void showLog()}>Show log</button>
                    <Show when={props.actions}>
                      {(actions) => <button type="button" class="block-action focus-ring" onClick={() => actions().openSettingsTab("system")}>Open System settings</button>}
                    </Show>
                  </div>
                  <Show when={logProblem()}>
                    {(raw) => <><p class="empty-block-text" role="alert">Couldn't open the log.</p><p class="empty-block-detail">{raw()}</p></>}
                  </Show>
                </div>
              </div>
            </Show>
          </Match>
          <Match when={emptyFleet()}>
            <div class="home-blank">
              <div class="empty-block">
                <span class="empty-block-tile"><IconFolder size={16} /></span>
                <Show
                  when={props.fleet.hiddenRepos().length > 0}
                  fallback={<>
                    <p class="empty-block-title">Add a repository to begin</p>
                    <p class="empty-block-text">Repomon tracks its worktrees as lanes and runs your agents in them.</p>
                  </>}
                >
                  <p class="empty-block-title">Every repository is hidden</p>
                  <p class="empty-block-text">Show one again from the sidebar, or add another.</p>
                </Show>
                <div class="empty-block-actions">
                  <button type="button" class="block-action is-primary focus-ring" onClick={() => void addRepository()}>
                    <IconPlus size={13} />
                    <span>Add repository</span>
                  </button>
                  <Show when={props.onReplayOnboarding}>
                    <button type="button" class="block-action focus-ring" onClick={() => props.onReplayOnboarding?.()}>Replay setup</button>
                  </Show>
                </div>
              </div>
            </div>
          </Match>
          <Match when={!hasContent()}>
            <div class="home-blank">
              <div class="empty-block">
                <span class="empty-block-tile"><IconGitBranch size={16} /></span>
                <p class="empty-block-title">Start with a task</p>
                <p class="empty-block-text">Repomon makes a lane in the repository you pick and hands it to the agent.</p>
              </div>
            </div>
          </Match>
          <Match when={true}>
            <div class="home-strips" ref={(element) => { stripsRef = element; element.addEventListener("click", guardClick, true); }} onKeyDown={navigate}>
              <Show when={heldApprovals().length > 0 || approvalProblem()}>
                <section aria-labelledby={approvalHeading}>
                  <header class="home-section-head">
                    <h2 id={approvalHeading}>Waiting for your approval <span>{heldApprovals().length}</span></h2>
                    <span class="home-status" role="status">
                      <Show when={approvalNote()}>
                        {(message) => <><IconCheck size={14} /><span class="truncate">{message()}</span></>}
                      </Show>
                    </span>
                  </header>
                  <Show when={approvalProblem()}>{(failed) => <ProblemNote problem={failed()} />}</Show>
                  <For each={heldApprovals()}>
                    {(item) => (
                      <ApprovalRow
                        item={item}
                        busy={props.approvals?.busy() !== null}
                        onApprove={() => void answerApproval(item, true)}
                        onReject={() => void answerApproval(item, false)}
                      />
                    )}
                  </For>
                </section>
                <div class="home-attention-rule" role="separator" aria-label="End of approvals" />
              </Show>
              <Show when={props.fleet.fleetLanes().length > 0}>
                <section aria-labelledby={attentionHeading}>
                  <header class="home-section-head" classList={{ "home-quiet": waiting().length === 0 }}>
                    <Show
                      when={waiting().length > 0}
                      fallback={<>
                        <IconCheck size={16} />
                        <h2 id={attentionHeading}>Nothing needs you</h2>
                        <span class="home-quiet-detail">{running()} running</span>
                        <span class="home-quiet-detail">{plural(props.fleet.fleetLanes().length, "lane")}</span>
                      </>}
                    >
                      <h2 id={attentionHeading}>Needs you <span>{waiting().length}</span></h2>
                    </Show>
                    <span class="home-status" role="status">
                      <Show when={confirmation()}>
                        {(message) => <><IconCheck size={14} /><span class="truncate">{message()}</span></>}
                      </Show>
                    </span>
                  </header>
                  <Show when={answerProblem()}>{(failed) => <ProblemNote problem={failed()} />}</Show>
                  <For each={attentionIds()}>
                    {(laneId) => (
                      <Show when={attentionById().get(laneId)}>
                        {(row) => (
                          <AttentionRow
                            row={row()}
                            headline={headlines()[laneId]}
                            repeated={repeated(row().lane)}
                            dialog={dialogFor(row())}
                            busy={answering() !== null}
                            sending={answering() === laneId}
                            leaving={!!answeredFor(row())?.leaving}
                            onOpen={() => props.fleet.setSelectedLaneId(laneId)}
                            onAnswer={(index) => void answer(row(), index)}
                          />
                        )}
                      </Show>
                    )}
                  </For>
                </section>
                <div class="home-attention-rule" role="separator" aria-label="End of attention strip" />
              </Show>
              <Show when={recentList().length > 0}>
                <section aria-labelledby={recentHeading}>
                  <header class="home-section-head">
                    <h2 id={recentHeading}>Recent lanes <span>{recentList().length}</span></h2>
                  </header>
                  <div class="home-lane-grid"><For each={recentList()}>
                    {(lane) => (
                      <LaneStrip
                        lane={lane}
                        headline={headlines()[lane.id]}
                        repeated={repeated(lane)}
                        answered={settledIds().has(lane.id) ? answered()[lane.id]?.label : undefined}
                        onOpen={() => props.fleet.setSelectedLaneId(lane.id)}
                      />
                    )}
                  </For>
                  </div>
                </section>
              </Show>
              <Show when={prs().length > 0}>
                <section class="home-inline-prs" aria-labelledby={prHeading}>
                  <header class="home-section-head">
                    <h2 id={prHeading}>Pull requests <span>{prs().length}</span></h2>
                  </header>
                  <For each={prs()}>{(pr) => <PrStrip pr={pr} />}</For>
                </section>
              </Show>
            </div>
          </Match>
        </Switch>
      </div>
      <Show when={synced() && !emptyFleet()}>
        <aside class="context-rail home-context" aria-label="Fleet context">
          <section><h2>Repositories <span>{props.fleet.visibleRepos().length}</span></h2><For each={props.fleet.visibleRepos()}>{(repo) => {
            const lanes = () => props.fleet.fleetLanes().filter((lane) => lane.repo.id === repo.id);
            const changed = () => lanes().filter((lane) => lane.state.dirty.staged + lane.state.dirty.unstaged + lane.state.dirty.untracked > 0);
            return <div class="context-repository"><p class="context-repo">{repo.label ?? repo.name}</p><p class="text-xs text-muted">{plural(lanes().length, "lane")} · {changed().length} with changes</p><For each={changed()}>{(lane) => <button class="context-link focus-ring" onClick={() => props.fleet.setSelectedLaneId(lane.id)}><span class="truncate">{lane.worktree.branch ?? lane.worktree.name}</span><IconChevronRight size={12} /></button>}</For></div>;
          }}</For></section>
          <section><h2>Pull requests <span>{prs().length}</span></h2><Show when={prs().length} fallback={<p class="text-xs text-muted">No open pull requests.</p>}><For each={prs()}>{(pr) => <button class="context-pr focus-ring" onClick={() => void openUrl(pr.url)}><span><span class="text-muted">{pr.repo_name} · #{pr.number}</span><br />{pr.title}</span><IconChevronRight size={12} /></button>}</For></Show></section>
        </aside>
      </Show></div>
    </div>
  );
}
