import type { AgentSession, Lane } from "../bindings";

/// Client-side hysteresis for the fleet snapshot.
///
/// A successful `lane.list` can omit a lane, an agent window or a shell that is still alive: a
/// busy host answers its probe late, a `git worktree list` fails once, a reconnect lands between
/// two overlays. Everything downstream (the sidebar, the pane targets, the selection) treats
/// absence from one snapshot as removal, and removal is expensive: the pane unmounts, its
/// scrollback and composer draft go with it, and the reattach is the call most likely to fail on
/// a busy machine.
///
/// So an entity that was present and is now absent is carried forward, marked `unconfirmed`, until
/// its absence is believable: enough consecutive snapshots AND enough wall time, with a hard cap.
/// Removals the client already knows are real (it asked for them, or the daemon announced them)
/// skip the wait entirely.

/// How many consecutive successful snapshots must omit an entity before it may be dropped.
export const RETAIN_MIN_MISSES = 3;
/// How long an entity must have been absent before it may be dropped. Snapshots can arrive
/// several times a second, so a count alone would expire in under a second.
export const RETAIN_MIN_MS = 15_000;
/// Absolute ceiling: past this an absent entity is dropped whatever the snapshot count, so a
/// background window polling every 30 s does not hold a dead row for minutes.
export const RETAIN_MAX_MS = 30_000;
/// How long a "this is expected to disappear" mark stays armed. The snapshot right after a stop
/// can still list the window (the daemon caches its overlay briefly), so the mark has to outlive
/// more than one poll.
export const EXPECTED_GONE_TTL_MS = 30_000;

/// The client-only marker carried by a retained lane, agent session or shell. Named
/// `unconfirmed` rather than `stale` because `AgentSession.stale` already exists on the wire and
/// means something else (the daemon's stalled-pane watchdog).
export interface Unconfirmed {
  unconfirmed?: true;
}

export type TerminalEntry = { lane_id: number; id: string } & Unconfirmed;

export interface RetentionState {
  /// First-missed time and consecutive miss count per absent entity.
  missing: Map<string, { since: number; misses: number }>;
  /// When each entity was marked as expected to disappear.
  expectedGone: Map<string, number>;
}

export function createRetentionState(): RetentionState {
  return { missing: new Map(), expectedGone: new Map() };
}

export const laneKey = (id: number) => `lane:${id}`;
/// Agent windows and shell ids share one namespace on the daemon, so they share one here.
export const windowKey = (window: string) => `win:${window}`;

/// True for an entity the latest snapshot did not report and the store is still holding.
export function isUnconfirmed(entity: unknown): boolean {
  return typeof entity === "object" && entity !== null && (entity as Unconfirmed).unconfirmed === true;
}

/// Arm an immediate drop for these keys: the next snapshot that omits one removes it at once.
export function expectGone(state: RetentionState, keys: Iterable<string>, now: number): void {
  for (const key of keys) state.expectedGone.set(key, now);
}

function seen(state: RetentionState, key: string): void {
  state.missing.delete(key);
}

/// Decide the fate of an entity the snapshot omitted. Returns true to keep holding it.
function keep(state: RetentionState, key: string, now: number): boolean {
  const marked = state.expectedGone.get(key);
  if (marked !== undefined) {
    state.expectedGone.delete(key);
    if (now - marked <= EXPECTED_GONE_TTL_MS) {
      state.missing.delete(key);
      return false;
    }
  }
  const miss = state.missing.get(key) ?? { since: now, misses: 0 };
  miss.misses += 1;
  const elapsed = now - miss.since;
  if (elapsed >= RETAIN_MAX_MS || (miss.misses >= RETAIN_MIN_MISSES && elapsed >= RETAIN_MIN_MS)) {
    state.missing.delete(key);
    return false;
  }
  state.missing.set(key, miss);
  return true;
}

/// Drop bookkeeping that can no longer matter, so neither map grows with fleet churn.
function sweep(state: RetentionState, now: number): void {
  for (const [key, marked] of state.expectedGone) {
    if (now - marked > EXPECTED_GONE_TTL_MS) state.expectedGone.delete(key);
  }
  for (const [key, miss] of state.missing) {
    if (now - miss.since > RETAIN_MAX_MS * 2) state.missing.delete(key);
  }
}

function unconfirmedSession(session: AgentSession): AgentSession {
  return { ...session, unconfirmed: true } as AgentSession;
}

/// Carry forward the windowed sessions `lane` no longer lists. Sessions without a window
/// (external or inferred) are not panes and are never held.
function retainSessions(before: Lane, lane: Lane, state: RetentionState, now: number): Lane {
  const present = new Set<string>();
  for (const session of lane.agent_sessions) {
    if (!session.tmux_window) continue;
    present.add(session.tmux_window);
    seen(state, windowKey(session.tmux_window));
  }
  let sessions: AgentSession[] | null = null;
  before.agent_sessions.forEach((session, index) => {
    const window = session.tmux_window;
    if (!window || present.has(window)) return;
    if (!keep(state, windowKey(window), now)) return;
    sessions ??= [...lane.agent_sessions];
    // Back at the slot it held, so the tab strip does not shuffle while it is unconfirmed.
    sessions.splice(Math.min(index, sessions.length), 0, unconfirmedSession(session));
  });
  return sessions ? { ...lane, agent_sessions: sessions } : lane;
}

/// Merge a fresh lane list with what the store already holds: every lane and windowed session
/// that was present and is now absent is kept, marked unconfirmed, until its grace runs out.
export function retainLanes(
  previous: readonly Lane[],
  incoming: Lane[],
  state: RetentionState,
  now: number,
): Lane[] {
  sweep(state, now);
  const previousById = new Map(previous.map((lane) => [lane.id, lane]));
  const incomingIds = new Set<number>();
  const merged = incoming.map((lane) => {
    incomingIds.add(lane.id);
    seen(state, laneKey(lane.id));
    const before = previousById.get(lane.id);
    if (before) return retainSessions(before, lane, state, now);
    for (const session of lane.agent_sessions) {
      if (session.tmux_window) seen(state, windowKey(session.tmux_window));
    }
    return lane;
  });
  previous.forEach((lane, index) => {
    if (incomingIds.has(lane.id)) return;
    if (!keep(state, laneKey(lane.id), now)) {
      for (const session of lane.agent_sessions) {
        if (session.tmux_window) state.missing.delete(windowKey(session.tmux_window));
      }
      return;
    }
    const held = {
      ...lane,
      unconfirmed: true,
      agent_sessions: lane.agent_sessions.map(unconfirmedSession),
    } as Lane;
    merged.splice(Math.min(index, merged.length), 0, held);
  });
  return merged;
}

/// The same rule for plain shells, which arrive from `terminal.list_all` rather than `lane.list`.
export function retainTerminals(
  previous: readonly TerminalEntry[],
  incoming: readonly TerminalEntry[],
  state: RetentionState,
  now: number,
): TerminalEntry[] {
  const present = new Set<string>();
  for (const terminal of incoming) {
    present.add(terminal.id);
    seen(state, windowKey(terminal.id));
  }
  const merged: TerminalEntry[] = incoming.map((terminal) => ({ lane_id: terminal.lane_id, id: terminal.id }));
  previous.forEach((terminal, index) => {
    if (present.has(terminal.id)) return;
    if (!keep(state, windowKey(terminal.id), now)) return;
    merged.splice(Math.min(index, merged.length), 0, { lane_id: terminal.lane_id, id: terminal.id, unconfirmed: true });
  });
  return merged;
}
