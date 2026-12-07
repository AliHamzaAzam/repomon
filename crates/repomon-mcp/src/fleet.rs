//! Keeps a compact fleet snapshot and wakes waiters when it meaningfully changes.
//!
//! Every managed agent runs one of these bridges, so what a bridge does at rest is multiplied by
//! the size of the fleet. It polls at the fast cadence only while something is asking, refreshes
//! on demand otherwise, and backs off on one connection while the daemon is failing.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use repomon_core::client::DaemonClient;
use repomon_core::model::{AgentSession, AgentStatus, Lane};
use repomon_core::protocol::Notification;
use serde::Serialize;
use tokio::sync::{Mutex, Notify, broadcast, watch};

// The attention taxonomy grew out of this module and now lives in core, shared with the TUI's
// badges and the daemon's notifications; re-exported so orchestrator-side callers don't churn.
pub use repomon_core::agent::attention::{
    Attention, agent_attention, agent_attention_in, primary_agent,
};

/// A single agent session, projected to the fields an orchestrator reasons about.
#[derive(Debug, Clone, Serialize)]
pub struct AgentDigest {
    pub kind: String,
    pub status: String,
    pub attention: Attention,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headline: Option<String>,
    pub idle_secs: i64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub external: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub inferred: bool,
    /// The agent looks stuck: alive but neither pane nor transcript has moved (see
    /// `AgentSession.stale`). A watchdog flag alongside `status`, not a status of its own.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stalled: bool,
    /// The worktree's latest dxkit stop-gate verdict, when it runs one - the orchestrator's
    /// strongest done/not-done evidence (see `AgentSession.gate`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<repomon_core::agent::gate::GateVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// The open dialog's summary, when one is present. Skipped from fleet digests (it lives in
    /// `headline`); kept on the struct for fingerprinting and `read_agent`.
    #[serde(skip)]
    pub pending_prompt: Option<String>,
}

/// One lane, with its primary (most-attention-worthy) agent.
#[derive(Debug, Clone, Serialize)]
pub struct LaneDigest {
    pub lane_id: i64,
    pub repo: String,
    pub branch: String,
    pub dirty: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// The lane's role, when it has one. `"controller"` is the repomind home lane: its agents
    /// get the full fleet catalog, and it can be neither deleted nor merged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentDigest>,
    /// How many additional agents share this lane beyond the primary (usually 0).
    #[serde(skip_serializing_if = "is_zero")]
    pub extra_agents: usize,
    /// Counts every active managed session toward the concurrent-agent cap, excluding idle and
    /// external sessions.
    #[serde(skip_serializing_if = "is_zero")]
    pub active_agents: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl LaneDigest {
    /// The lane's rolled-up status string (the primary agent's, or `no-agent`).
    pub fn status(&self) -> &str {
        self.agent
            .as_ref()
            .map(|a| a.status.as_str())
            .unwrap_or("no-agent")
    }
    /// The lane's rolled-up attention (the primary agent's, or none).
    pub fn attention(&self) -> Attention {
        self.agent
            .as_ref()
            .map(|a| a.attention)
            .unwrap_or(Attention::None)
    }
    pub fn headline(&self) -> Option<&str> {
        self.agent.as_ref().and_then(|a| a.headline.as_deref())
    }
}

/// The current fleet state plus a generation that bumps on each meaningful change.
#[derive(Default, Clone)]
pub struct FleetSnapshot {
    pub generation: u64,
    pub stamp: Option<DateTime<Utc>>,
    pub lanes: Vec<LaneDigest>,
}

/// The cadences the poller runs at. A value rather than constants so tests can shrink them.
#[derive(Debug, Clone, Copy)]
struct Tuning {
    /// Poll interval while something is asking about the fleet.
    active_poll: Duration,
    /// Poll interval once nothing has asked for [`Tuning::demand_window`].
    idle_poll: Duration,
    /// How long after the last question the poller stays at the active cadence.
    demand_window: Duration,
    /// A snapshot older than this is refreshed before it answers a question.
    fresh_for: Duration,
    /// The longest a question waits for that refresh before it is answered from what is held.
    refresh_limit: Duration,
    /// Ceiling on the wait between attempts while the daemon is failing.
    max_backoff: Duration,
}

impl Tuning {
    const DEFAULT: Tuning = Tuning {
        active_poll: Duration::from_millis(1500),
        idle_poll: Duration::from_secs(30),
        demand_window: Duration::from_secs(10),
        fresh_for: Duration::from_secs(3),
        refresh_limit: Duration::from_secs(4),
        max_backoff: Duration::from_secs(30),
    };

    /// How long to wait after `failures` consecutive failed polls: doubling from twice the active
    /// interval, capped. A daemon that is slow to answer is not helped by being asked more often.
    fn backoff(&self, failures: u32) -> Duration {
        let doubled = self
            .active_poll
            .saturating_mul(1u32 << failures.clamp(1, 16));
        doubled.min(self.max_backoff)
    }

    /// The interval to the next poll after a successful one.
    fn cadence(&self, waiters: usize, since_demand: Duration) -> Duration {
        if waiters > 0 || since_demand < self.demand_window {
            self.active_poll
        } else {
            self.idle_poll
        }
    }
}

/// The snapshot with what is needed to tell whether a new listing changed it.
#[derive(Default)]
struct State {
    snapshot: FleetSnapshot,
    fingerprint: u64,
    refreshed: Option<Instant>,
}

/// What the handles and the poller share.
struct Shared {
    client: DaemonClient,
    tuning: Tuning,
    state: Mutex<State>,
    /// Serializes refreshes so a question arriving mid-poll waits for that poll instead of
    /// issuing a second `lane.list`.
    refreshing: Mutex<()>,
    gen_tx: watch::Sender<u64>,
    last_demand: std::sync::Mutex<Instant>,
    /// Wakes the poller out of its idle sleep when something asks again.
    demand: Notify,
}

impl Shared {
    fn note_demand(&self) {
        *self.last_demand.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.demand.notify_one();
    }

    fn since_demand(&self) -> Duration {
        self.last_demand
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    /// Fetch the fleet once and fold it into the snapshot, bumping the generation on a
    /// meaningful change. A snapshot refreshed within `fresh_for` (including one a concurrent
    /// refresh produced while this call waited its turn) is left alone.
    async fn refresh(&self, fresh_for: Duration) -> anyhow::Result<()> {
        let _flight = self.refreshing.lock().await;
        let fresh = self
            .state
            .lock()
            .await
            .refreshed
            .is_some_and(|at| at.elapsed() < fresh_for);
        if fresh {
            return Ok(());
        }
        let lanes = self
            .client
            .call_typed::<Vec<Lane>>("lane.list", None)
            .await?;
        let now = Utc::now();
        let digests: Vec<LaneDigest> = lanes.iter().map(|l| project_lane(l, now)).collect();
        let fingerprint = fingerprint(&digests);
        let changed = {
            let mut state = self.state.lock().await;
            // The first listing is generation 1 whatever it holds, as it always was.
            let changed = state.refreshed.is_none() || fingerprint != state.fingerprint;
            if changed {
                state.fingerprint = fingerprint;
                state.snapshot.generation += 1;
            }
            state.snapshot.lanes = digests;
            state.snapshot.stamp = Some(now);
            state.refreshed = Some(Instant::now());
            changed.then_some(state.snapshot.generation)
        };
        if let Some(generation) = changed {
            let _ = self.gen_tx.send(generation);
        }
        Ok(())
    }
}

/// A handle to the live fleet: read the current snapshot, or watch for changes.
#[derive(Clone)]
pub struct Fleet {
    shared: Arc<Shared>,
    gen_rx: watch::Receiver<u64>,
}

impl Fleet {
    /// Connect the poller and return a handle. Does one inline poll so the first `fleet_status`
    /// isn't empty, then spawns the background loop.
    ///
    /// `_socket` is no longer used: the client reconnects underneath by itself, and opening a
    /// second client per failed poll left the first one connected for good.
    pub async fn start(client: DaemonClient, _socket: PathBuf) -> Fleet {
        Self::start_with(client, Tuning::DEFAULT).await
    }

    async fn start_with(client: DaemonClient, tuning: Tuning) -> Fleet {
        let (gen_tx, gen_rx) = watch::channel(0u64);
        let shared = Arc::new(Shared {
            client,
            tuning,
            state: Mutex::new(State::default()),
            refreshing: Mutex::new(()),
            gen_tx,
            last_demand: std::sync::Mutex::new(Instant::now()),
            demand: Notify::new(),
        });
        let _ = shared.refresh(Duration::ZERO).await;
        tokio::spawn(run_poller(shared.clone()));
        Fleet { shared, gen_rx }
    }

    /// The current generation and a clone of the lane digests.
    ///
    /// Asking is what keeps the poller at its fast cadence. If the snapshot has gone stale while
    /// nothing was asking, it is refreshed first, for a bounded time; a daemon too slow to answer
    /// within that gets the question answered from the snapshot already held.
    pub async fn current(&self) -> (u64, Vec<LaneDigest>) {
        self.shared.note_demand();
        let tuning = self.shared.tuning;
        let _ =
            tokio::time::timeout(tuning.refresh_limit, self.shared.refresh(tuning.fresh_for)).await;
        let state = self.shared.state.lock().await;
        (state.snapshot.generation, state.snapshot.lanes.clone())
    }

    /// A receiver that fires when the generation bumps. While one is held the poller keeps its
    /// fast cadence, since a waiter cannot ask again until it is told something changed.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.shared.note_demand();
        self.gen_rx.clone()
    }
}

/// How many receivers are waiting on the generation beyond the one each [`Fleet`] handle holds.
/// The poller's own reference to `shared` is the one that is not a handle.
fn waiters(shared: &Arc<Shared>) -> usize {
    let handles = Arc::strong_count(shared).saturating_sub(1);
    shared.gen_tx.receiver_count().saturating_sub(handles)
}

/// Finds an active managed agent for one-shot callers that must avoid duplicate spawns, without
/// restricting intentional multi-agent daemon requests.
pub fn live_managed_agent(lane: &Lane) -> Option<&AgentSession> {
    lane.agent_sessions
        .iter()
        .find(|s| s.tmux_window.is_some() && is_active_status(&s.status) && !s.external)
}
/// Project a live `Lane` into its compact digest.
pub fn project_lane(lane: &Lane, now: DateTime<Utc>) -> LaneDigest {
    let agent = primary_agent(lane).map(|s| project_agent(lane, s, now));
    let extra = lane.agent_sessions.len().saturating_sub(1);
    let active_agents = lane
        .agent_sessions
        .iter()
        .filter(|s| s.tmux_window.is_some() && is_active_status(&s.status))
        .count();
    LaneDigest {
        lane_id: lane.id,
        repo: lane.repo.name.clone(),
        branch: lane
            .state
            .branch
            .clone()
            .unwrap_or_else(|| "(detached)".into()),
        dirty: fmt_dirty(&lane.state.dirty),
        pinned: lane.pinned,
        role: lane.role.clone(),
        agent,
        extra_agents: extra,
        active_agents,
    }
}

/// Whether a session counts toward the live agent load (mirrors the server-side `is_active`):
/// working, waiting on you, or paused on a rate limit, as opposed to idle/ended.
pub fn is_active_status(s: &AgentStatus) -> bool {
    matches!(
        s,
        AgentStatus::Running | AgentStatus::Waiting | AgentStatus::RateLimited
    )
}

fn project_agent(lane: &Lane, s: &AgentSession, now: DateTime<Utc>) -> AgentDigest {
    let attention = agent_attention_in(lane, s);
    let headline = match s.status {
        AgentStatus::Waiting => s.pending_prompt.clone().or_else(|| s.last_message.clone()),
        AgentStatus::RateLimited => Some(match s.resume_at {
            Some(t) => format!("rate-limited, resumes ~{}", t.format("%H:%M")),
            None => "rate-limited".into(),
        }),
        _ => s.last_message.clone(),
    }
    .map(|h| truncate(&h, 160));
    AgentDigest {
        kind: s.agent.short().to_string(),
        status: s.status.as_str().to_string(),
        attention,
        headline,
        idle_secs: (now - s.last_activity_at).num_seconds().max(0),
        external: s.external,
        inferred: s.inferred,
        stalled: s.stale,
        gate: s.gate.clone(),
        window: s.tmux_window.clone(),
        pending_prompt: s.pending_prompt.clone(),
    }
}

fn fmt_dirty(d: &repomon_core::model::DirtyState) -> String {
    if d.is_clean() {
        "clean".into()
    } else {
        format!("+{} ~{} ?{}", d.staged, d.unstaged, d.untracked)
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Ignore changing prose and counters so waiters wake on actionable state transitions rather than
/// every token or file save.
fn fingerprint(lanes: &[LaneDigest]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut ordered: Vec<&LaneDigest> = lanes.iter().collect();
    ordered.sort_by_key(|d| d.lane_id);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for d in ordered {
        d.lane_id.hash(&mut h);
        match &d.agent {
            Some(a) => {
                1u8.hash(&mut h);
                a.kind.hash(&mut h);
                a.status.hash(&mut h);
                a.attention.as_str().hash(&mut h);
                a.stalled.hash(&mut h);
                match &a.gate {
                    Some(g) => {
                        g.allowed.hash(&mut h);
                        g.net_new_findings.hash(&mut h);
                    }
                    None => 2u8.hash(&mut h),
                }
                a.pending_prompt.as_deref().unwrap_or("").hash(&mut h);
            }
            None => 0u8.hash(&mut h),
        }
    }
    h.finish()
}

async fn run_poller(shared: Arc<Shared>) {
    let _ = shared.client.call("subscribe", None).await;
    let mut events = shared.client.subscribe();
    let mut failures: u32 = 0;

    loop {
        // The wait runs from the end of a poll, so a daemon that takes a long time to answer is
        // asked proportionally less often.
        let (wait, idle) = {
            let waiting = waiters(&shared);
            let wait = match failures {
                0 => shared.tuning.cadence(waiting, shared.since_demand()),
                n => shared.tuning.backoff(n),
            };
            (wait, failures == 0 && wait > shared.tuning.active_poll)
        };

        // Re-poll on the cadence, or at once when a lane is created/deleted (structural changes
        // the orchestrator wants to see fast). Non-structural events (agent output) are ignored
        // here so they don't drive a tight poll loop. A question arriving during the idle wait
        // ends it; one arriving during a failure backoff does not, or asking would undo it.
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = wait_structural(&mut events) => {}
            _ = shared.demand.notified(), if idle => {}
        }

        // Half an interval of slack: a question that just refreshed the snapshot itself (which
        // is also what woke this loop) is not followed by a second identical request.
        match shared.refresh(shared.tuning.active_poll / 2).await {
            Ok(()) => {
                if failures > 0 {
                    tracing::info!(failures, "mcp poller: lane.list recovered");
                }
                failures = 0;
            }
            Err(e) => {
                // No new connection: the client reconnects by itself on the next call, and a
                // timeout is a slow daemon, not a closed socket. Say so once per outage.
                if failures == 0 {
                    tracing::warn!("mcp poller: lane.list failed: {e}; backing off");
                }
                failures = failures.saturating_add(1);
            }
        }
    }
}

async fn wait_structural(events: &mut broadcast::Receiver<Notification>) {
    loop {
        match events.recv().await {
            Ok(n) if n.method.ends_with("lane.created") || n.method.ends_with("lane.deleted") => {
                return;
            }
            Ok(_) => continue,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            // Every client handle is gone; let the timer drive what polling is left.
            Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use repomon_core::model::AgentKind;
    use std::path::PathBuf;

    fn sess(status: AgentStatus, pending: Option<&str>) -> AgentSession {
        AgentSession {
            id: 1,
            agent: AgentKind::ClaudeCode,
            repo_id: 1,
            worktree_id: Some(1),
            started_at: Utc::now(),
            last_activity_at: Utc::now(),
            ended_at: None,
            manifest_path: PathBuf::from("/tmp/x.jsonl"),
            tool_call_count: 0,
            title: None,
            status,
            external: false,
            session_id: None,
            resume_at: None,
            inferred: false,
            tmux_window: Some("lane-1".into()),
            last_message: None,
            pending_prompt: pending.map(str::to_string),
            pending_dialog: None,
            stale: false,
            stalled_since: None,
            subagent_running: None,
            ended_turn: false,
            gate: None,
            config_dir: None,
            custom_label: None,
            generated_label: None,
            status_reason: None,
            attention_kind: None,
        }
    }

    use repomon_core::protocol::{Request, Response, RpcError, read_frame, write_message};
    use repomon_core::transport::{self, Endpoint};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A daemon that answers `subscribe` and `ping`, fails the first `failing` `lane.list` calls
    /// and answers the rest with an empty fleet, counting connections and listings as it goes.
    struct FakeDaemon {
        socket: PathBuf,
        connections: Arc<AtomicUsize>,
        listings: Arc<AtomicUsize>,
    }

    impl FakeDaemon {
        async fn start(tag: &str, failing: usize) -> FakeDaemon {
            let socket = std::env::temp_dir()
                .join(format!("repomon-fleet-{tag}-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&socket);
            let mut listener = transport::listen(&Endpoint::from_path(&socket))
                .await
                .unwrap();
            let connections = Arc::new(AtomicUsize::new(0));
            let listings = Arc::new(AtomicUsize::new(0));
            let (conns, lists) = (connections.clone(), listings.clone());
            tokio::spawn(async move {
                while let Ok(stream) = listener.accept().await {
                    conns.fetch_add(1, Ordering::SeqCst);
                    let lists = lists.clone();
                    tokio::spawn(async move {
                        let (mut rd, mut wr) = tokio::io::split(stream);
                        while let Ok(Some(frame)) = read_frame(&mut rd).await {
                            let Ok(req) = serde_json::from_slice::<Request>(&frame) else {
                                continue;
                            };
                            let response = if req.method == "lane.list" {
                                let nth = lists.fetch_add(1, Ordering::SeqCst);
                                if nth < failing {
                                    Response::err(req.id, RpcError::new(-32000, "busy"))
                                } else {
                                    Response::ok(req.id, serde_json::json!([]))
                                }
                            } else {
                                Response::ok(req.id, serde_json::Value::Null)
                            };
                            if write_message(&mut wr, &response).await.is_err() {
                                break;
                            }
                        }
                    });
                }
            });
            FakeDaemon {
                socket,
                connections,
                listings,
            }
        }
    }

    impl Drop for FakeDaemon {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    fn quick() -> Tuning {
        Tuning {
            active_poll: Duration::from_millis(20),
            idle_poll: Duration::from_secs(60),
            demand_window: Duration::from_secs(60),
            fresh_for: Duration::from_millis(10),
            refresh_limit: Duration::from_secs(2),
            max_backoff: Duration::from_millis(200),
        }
    }

    #[test]
    fn backoff_doubles_from_twice_the_poll_interval_up_to_its_ceiling() {
        let tuning = Tuning::DEFAULT;
        assert_eq!(tuning.backoff(1), Duration::from_secs(3));
        assert_eq!(tuning.backoff(2), Duration::from_secs(6));
        assert_eq!(tuning.backoff(3), Duration::from_secs(12));
        assert_eq!(tuning.backoff(4), Duration::from_secs(24));
        assert_eq!(tuning.backoff(5), Duration::from_secs(30));
        assert_eq!(tuning.backoff(u32::MAX), Duration::from_secs(30));
    }

    #[test]
    fn the_fast_cadence_is_only_for_when_something_is_asking() {
        let tuning = Tuning::DEFAULT;
        let long_ago = Duration::from_secs(3600);
        // Nothing asked recently and nothing is waiting: the slow cadence.
        assert_eq!(tuning.cadence(0, long_ago), Duration::from_secs(30));
        // A recent question keeps it fast for the demand window.
        assert_eq!(
            tuning.cadence(0, Duration::from_secs(2)),
            Duration::from_millis(1500)
        );
        // A held `wait_for_change` receiver keeps it fast however long ago it was taken.
        assert_eq!(tuning.cadence(1, long_ago), Duration::from_millis(1500));
    }

    #[tokio::test]
    async fn a_failing_daemon_is_retried_on_the_one_connection() {
        let daemon = FakeDaemon::start("backoff", 3).await;
        let client = DaemonClient::connect(&daemon.socket).await.unwrap();
        let fleet = Fleet::start_with(client, quick()).await;

        // Read the snapshot directly: asking through `current()` would refresh it too.
        let recovered = async {
            while fleet.shared.state.lock().await.snapshot.generation == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), recovered)
            .await
            .expect("the poller recovers once the daemon answers");

        assert!(daemon.listings.load(Ordering::SeqCst) >= 4);
        assert_eq!(
            daemon.connections.load(Ordering::SeqCst),
            1,
            "a failed poll must not open another connection"
        );
    }

    #[tokio::test]
    async fn an_idle_bridge_stops_polling_and_a_question_still_gets_a_fresh_answer() {
        let daemon = FakeDaemon::start("idle", 0).await;
        let client = DaemonClient::connect(&daemon.socket).await.unwrap();
        let tuning = Tuning {
            demand_window: Duration::from_millis(50),
            ..quick()
        };
        let fleet = Fleet::start_with(client, tuning).await;

        // Past the demand window the poller is on its 60 s cadence: no listing in a whole second.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let settled = daemon.listings.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(daemon.listings.load(Ordering::SeqCst), settled);

        // Asking refreshes before it answers, rather than serving a snapshot two seconds old.
        let (generation, lanes) = fleet.current().await;
        assert_eq!(generation, 1);
        assert!(lanes.is_empty());
        assert!(daemon.listings.load(Ordering::SeqCst) > settled);
    }

    #[tokio::test]
    async fn a_held_change_receiver_counts_as_a_waiter_and_a_handle_does_not() {
        let daemon = FakeDaemon::start("waiters", 0).await;
        let client = DaemonClient::connect(&daemon.socket).await.unwrap();
        let fleet = Fleet::start_with(client, quick()).await;
        let second_handle = fleet.clone();
        assert_eq!(waiters(&fleet.shared), 0);
        let receiver = fleet.watch();
        assert_eq!(waiters(&fleet.shared), 1);
        drop(receiver);
        assert_eq!(waiters(&fleet.shared), 0);
        drop(second_handle);
        assert_eq!(waiters(&fleet.shared), 0);
    }

    // `agent_attention`'s own unit tests moved to core with the taxonomy
    // (repomon_core::agent::attention); the tests here cover the fleet projection on top.

    #[test]
    fn permission_dialog_outranks_a_running_sibling() {
        let mut lane = Lane {
            id: 1,
            repo: repomon_core::model::Repo {
                id: 1,
                path: PathBuf::from("/r"),
                name: "r".into(),
                added_at: Utc::now(),
                worktree_root_template: None,
                hidden: false,
                position: None,
                label: None,
                accent: None,
                description: None,
            },
            worktree: repomon_core::model::Worktree {
                id: 1,
                repo_id: 1,
                path: PathBuf::from("/r"),
                branch: Some("main".into()),
                head: "0".repeat(40).parse().unwrap(),
                is_main: true,
                name: "main".into(),
            },
            state: repomon_core::model::WorktreeState {
                worktree_id: 1,
                head: "0".repeat(40).parse().unwrap(),
                branch: Some("main".into()),
                upstream: None,
                ahead: 0,
                behind: 0,
                dirty: Default::default(),
                last_commit_at: None,
                locked: false,
                prunable: false,
                last_change_at: None,
                merged: false,
                last_known: false,
            },
            agent_sessions: vec![
                sess(AgentStatus::Running, None),
                sess(AgentStatus::Waiting, Some("Do you want to proceed?")),
            ],
            last_activity_at: Utc::now(),
            pinned: false,
            view_mode: None,
            role: None,
        };
        let digest = project_lane(&lane, Utc::now());
        assert_eq!(digest.attention(), Attention::Permission);
        assert_eq!(digest.extra_agents, 1);

        lane.agent_sessions = vec![sess(AgentStatus::Running, None)];
        assert_eq!(project_lane(&lane, Utc::now()).attention(), Attention::None);
    }

    fn lane_with(sessions: Vec<AgentSession>) -> Lane {
        Lane {
            id: 1,
            repo: repomon_core::model::Repo {
                id: 1,
                path: PathBuf::from("/r"),
                name: "r".into(),
                added_at: Utc::now(),
                worktree_root_template: None,
                hidden: false,
                position: None,
                label: None,
                accent: None,
                description: None,
            },
            worktree: repomon_core::model::Worktree {
                id: 1,
                repo_id: 1,
                path: PathBuf::from("/r"),
                branch: Some("main".into()),
                head: "0".repeat(40).parse().unwrap(),
                is_main: true,
                name: "main".into(),
            },
            state: repomon_core::model::WorktreeState {
                worktree_id: 1,
                head: "0".repeat(40).parse().unwrap(),
                branch: Some("main".into()),
                upstream: None,
                ahead: 0,
                behind: 0,
                dirty: Default::default(),
                last_commit_at: None,
                locked: false,
                prunable: false,
                last_change_at: None,
                merged: false,
                last_known: false,
            },
            agent_sessions: sessions,
            last_activity_at: Utc::now(),
            pinned: false,
            view_mode: None,
            role: None,
        }
    }

    #[test]
    fn live_managed_agent_detects_a_working_managed_session() {
        // A managed (windowed) active session is detected, and its window is reported.
        let lane = lane_with(vec![sess(AgentStatus::Running, None)]);
        assert_eq!(
            live_managed_agent(&lane).and_then(|s| s.tmux_window.as_deref()),
            Some("lane-1")
        );
        let lane = lane_with(vec![sess(AgentStatus::Waiting, Some("proceed?"))]);
        assert!(live_managed_agent(&lane).is_some());

        // Idle-only -> none (idle is not "live" for the clobber check).
        assert!(live_managed_agent(&lane_with(vec![sess(AgentStatus::Idle, None)])).is_none());

        let windowless = {
            let mut s = sess(AgentStatus::Running, None);
            s.tmux_window = None;
            s
        };
        assert!(live_managed_agent(&lane_with(vec![windowless])).is_none());

        // Active managed but external -> none (don't refuse over the user's own claude).
        let external = {
            let mut s = sess(AgentStatus::Running, None);
            s.external = true;
            s
        };
        assert!(live_managed_agent(&lane_with(vec![external])).is_none());

        // Multi-session: picks the managed active one among idle siblings.
        let lane = lane_with(vec![
            sess(AgentStatus::Idle, None),
            sess(AgentStatus::Running, None),
        ]);
        assert!(live_managed_agent(&lane).is_some());
    }

    #[test]
    fn active_agents_counts_managed_active_sessions_not_lanes() {
        let windowless = {
            let mut s = sess(AgentStatus::Running, None);
            s.tmux_window = None;
            s
        };
        let lane = lane_with(vec![
            sess(AgentStatus::Running, None),
            sess(AgentStatus::Waiting, Some("proceed?")),
            sess(AgentStatus::Idle, None),
            windowless,
        ]);
        // Three-plus agents in ONE lane: the cap must see 2 active, not 1-per-lane.
        assert_eq!(project_lane(&lane, Utc::now()).active_agents, 2);

        let idle_only = lane_with(vec![sess(AgentStatus::Idle, None)]);
        assert_eq!(project_lane(&idle_only, Utc::now()).active_agents, 0);
    }
}
