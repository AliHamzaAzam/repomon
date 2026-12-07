//! Models repository/worktree lanes with optional live sessions, UTC timestamps, and lowercase
//! hexadecimal Git object IDs.

use std::borrow::Cow;
use std::fmt;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::agent::supervision::{DialogClass, PolicySource};

pub type RepoId = i64;
pub type WorktreeId = i64;
pub type LaneId = i64;
pub type SessionId = i64;

/// A canonical fleet address as accepted on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[serde(transparent)]
pub struct AgentAddress(pub String);

impl AgentAddress {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AgentAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A fleet address bound to the identity selected when a message was sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct ResolvedAgentAddress {
    pub address: AgentAddress,
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub lane_id: Option<LaneId>,
    #[serde(default)]
    pub slot: Option<u32>,
    #[serde(default)]
    pub window: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub agent_kind: Option<String>,
}

/// A controller credential resolved from its plaintext token. Daemon-internal: it never goes on
/// the wire, so it carries no TypeScript binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerCredential {
    /// The stored hash of the token: a stable key for per-controller state (the action cap)
    /// that is not itself the secret.
    pub key: String,
    pub lane_id: Option<LaneId>,
    pub window: Option<String>,
    /// The controller's action cap; `None` takes the daemon's default.
    pub max_actions: Option<u64>,
    /// A headless standing run, with no human watching.
    pub unattended: bool,
}

/// The durable delivery state of a fleet message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[serde(rename_all = "kebab-case")]
pub enum MessageDeliveryState {
    Queued,
    Delivered,
    Failed,
}

/// The durable read state of a fleet message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[serde(rename_all = "kebab-case")]
pub enum MessageReadState {
    Unread,
    Read,
}

/// One durable fleet message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FleetMessage {
    pub id: String,
    pub requested_to: AgentAddress,
    pub sender: ResolvedAgentAddress,
    pub recipient: ResolvedAgentAddress,
    pub body: String,
    pub thread_id: String,
    #[serde(default)]
    pub reply_to: Option<String>,
    pub remaining_hops: u8,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub delivered_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub read_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub delivery_error: Option<String>,
    pub delivery_state: MessageDeliveryState,
    pub read_state: MessageReadState,
}

/// A newest-first page of durable fleet messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct MessagePage {
    pub messages: Vec<FleetMessage>,
    #[serde(default)]
    pub next_before: Option<String>,
}

/// A stored hash that authenticates one managed agent's restricted MCP server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpIdentity {
    pub token_hash: String,
    pub identity: ResolvedAgentAddress,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

/// (De)serialize a [`gix::ObjectId`] as a lowercase hex string.
pub mod oid_hex {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(oid: &gix::ObjectId, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&oid.to_hex().to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<gix::ObjectId, D::Error> {
        let s = String::deserialize(d)?;
        s.parse::<gix::ObjectId>().map_err(serde::de::Error::custom)
    }
}

/// A registered repository. `path` points at the main worktree, canonical and absolute.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct Repo {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: RepoId,
    pub path: PathBuf,
    pub name: String,
    pub added_at: DateTime<Utc>,
    pub worktree_root_template: Option<String>,
    /// Hidden from client sidebars, but still registered and still watched. Listings return
    /// hidden repos (carrying this flag) rather than filtering them out, so a client can offer a
    /// way back; each client decides what to do with them.
    #[serde(default)]
    pub hidden: bool,
    /// Places explicitly positioned repositories first in manual order, then unpositioned
    /// repositories by name.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub position: Option<i64>,
    /// Optional display-name override shown instead of the folder name. `None` (or empty) means
    /// clients fall back to `name`.
    #[serde(default)]
    pub label: Option<String>,
    /// Which of the eight `--pane-accent-N` tokens this repo claims, 1-8. Set from the repo's own
    /// `repo.json`; `None` means clients keep hashing the id as before.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub accent: Option<u8>,
    #[serde(default)]
    pub description: Option<String>,
}

/// A named, individually revocable paired device. The store keeps only a SHA-256 of its bridge
/// token, so the token itself is never part of this record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct RemoteDevice {
    pub name: String,
    pub role: String,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
}

/// The result of pairing a device: the only moment its plaintext token exists outside the device.
/// `rotated` is true when the name was already paired and this token replaced its previous one.
#[derive(Debug, Clone)]
pub struct RemotePairing {
    pub device: RemoteDevice,
    pub token: String,
    pub rotated: bool,
}

/// A single worktree of a repo (the main checkout is also a worktree).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct Worktree {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: WorktreeId,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub repo_id: RepoId,
    pub path: PathBuf,
    /// `None` when HEAD is detached.
    pub branch: Option<String>,
    #[serde(with = "oid_hex")]
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub head: gix::ObjectId,
    pub is_main: bool,
    /// Last path component - what the UI shows.
    pub name: String,
}

/// Counts of staged / unstaged / untracked changes in a worktree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct DirtyState {
    pub staged: u32,
    pub unstaged: u32,
    pub untracked: u32,
}

impl DirtyState {
    pub fn is_clean(&self) -> bool {
        self.total() == 0
    }
    pub fn total(&self) -> u32 {
        self.staged + self.unstaged + self.untracked
    }
}

/// The live git state of a worktree - the part that changes as work happens.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct WorktreeState {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub worktree_id: WorktreeId,
    #[serde(with = "oid_hex")]
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub head: gix::ObjectId,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub dirty: DirtyState,
    pub last_commit_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub prunable: bool,
    /// Carries the newest changed-file mtime as a live, unpersisted activity signal, absent for
    /// clean worktrees.
    #[serde(default)]
    pub last_change_at: Option<DateTime<Utc>>,
    /// Marks non-default attached branches already contained in the default branch, computed live
    /// and omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merged: bool,
    /// Set when this state is the last one read rather than a current one: the worktree's drive
    /// has not answered, or its repo's `git worktree list` failed. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub last_known: bool,
}

/// A single commit, summarized for timelines and the Today view.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct Commit {
    #[serde(with = "oid_hex")]
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub oid: gix::ObjectId,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub repo_id: RepoId,
    pub author_name: String,
    pub author_email: String,
    /// First line of the commit message.
    pub summary: String,
    pub time: DateTime<Utc>,
    pub parent_count: u32,
}

/// One orchestration-journal row: an orchestrator-initiated action (or a `session_start`
/// marker), what it targeted, and how it went. Params/detail are pre-truncated digests, never
/// full payloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct JournalEntry {
    /// Rowid; 0 on insert (assigned by the store).
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: i64,
    pub at: DateTime<Utc>,
    /// Opaque per-orchestrator-process marker; `session_start` rows carrying it delimit recaps.
    pub session: String,
    /// Tool/action name, e.g. `spawn_agent`, `merge_lane`, `session_start`.
    pub action: String,
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub lane_id: Option<i64>,
    #[serde(default)]
    pub repo: Option<String>,
    /// Compact JSON digest of the arguments (truncated at write time).
    #[serde(default)]
    pub params: Option<String>,
    /// `"ok"` or `"error"`.
    pub outcome: String,
    /// Error text or a short result digest (truncated at write time).
    #[serde(default)]
    pub detail: Option<String>,
}

/// An audit entry recording an agent supervision event, decision, and outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct SupervisionEntry {
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: i64,
    pub at: DateTime<Utc>,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub lane_id: LaneId,
    pub window: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<String>,
    pub trigger: String, // "dialog" | "mail" | "stall" | "manual_nudge" | "legacy_rule"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog_class: Option<DialogClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_scoped: Option<bool>,
    pub decision: String, // "approve" | "deny" | "hold" | "nudge" | "skip" | "error"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_source: Option<PolicySource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>, // keys actually sent; None when nothing was sent
    pub outcome: String, // "sent" | "skipped" | "failed" | "held"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_excerpt: Option<String>,
}

/// A playbook: procedural memory drafted by the orchestrator, inert until a human approves it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct Playbook {
    pub name: String,
    /// The live text: draft text before approval, approved text after.
    pub content: String,
    /// `"draft"` or `"approved"`.
    pub status: String,
    /// A pending revision saved over an approved playbook, awaiting re-approval.
    #[serde(default)]
    pub draft_content: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub approved_at: Option<DateTime<Utc>>,
}

/// A standing-orchestration schedule: a bounded headless repomind run the daemon fires on a
/// spec ("daily 09:00", "every 30m", ...).
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: i64,
    pub spec: String,
    pub prompt: String,
    /// The run's action cap - deliberately lower than an attended session's.
    pub max_actions: u32,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub last_run_at: Option<DateTime<Utc>>,
}

/// A human-confirmed approval rule: routine Bash permission dialogs matching `pattern` in
/// `repo` are auto-approved by the daemon (the always-escalate sniffer still wins).
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRule {
    pub repo: String,
    pub pattern: String,
    pub created_at: DateTime<Utc>,
}

/// The read-only `repomind.status` payload: where the home lives, which lane and window carry
/// the controller, how the one-way export is doing, and what the home holds. Assembled per call
/// and never persisted.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepomindStatus {
    /// The home repo path, tilde already expanded.
    pub home: String,
    /// Whether it is on disk yet. `repomind.status` never creates anything.
    pub exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub repo_id: Option<RepoId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub lane_id: Option<LaneId>,
    /// The controller lane's last recorded tmux window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    /// How many controllers may run in the lane at once (`[repomind] max_controllers`).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub max_controllers: usize,
    pub export: RepomindExportStatus,
    pub counts: RepomindCounts,
    /// The assembled boot context: when it was last regenerated, how big it came out, and what
    /// the budget forced out of it.
    #[serde(default)]
    pub boot: RepomindBootStatus,
}

/// How the daemon's one-way export into the home is doing.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepomindExportStatus {
    /// When the last export run finished, successfully or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<DateTime<Utc>>,
    /// Whether a write is waiting for the debounced run.
    pub pending: bool,
    /// The last export failure, cleared by the next successful run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// The state of the daemon-owned boot context at `<home>/.repomind/boot.md`, which every
/// controller is handed at spawn. All zero/empty before the first regeneration.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepomindBootStatus {
    /// When the document was last assembled. `None` until the first spawn or `repomind.boot`.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "string | null"))]
    pub generated_at: Option<DateTime<Utc>>,
    /// Its size in the budget's own units (four characters to a token).
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub tokens_estimate: usize,
    /// Home-relative paths the token budget forced out of the document, least important first.
    #[serde(default)]
    pub trimmed: Vec<String>,
}

/// What the home holds right now, counted from its directories. `README.md` in any of them is
/// the home's own guide, never a plan or a playbook.
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepomindCounts {
    /// Goals in flight: `plans/active/*.md`.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub active_plans: usize,
    /// Standing orchestrations mirrored from the schedules: `plans/standing/*.md`.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub standing: usize,
    /// Approved playbooks: `playbooks/*.md`.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub playbooks: usize,
    /// Drafts awaiting a human: `playbooks/drafts/*.md`.
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub drafts: usize,
}

/// The kind of coding agent backing a session. An open enum from day one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentKind {
    ClaudeCode,
    Cursor,
    Aider,
    Codex,
    Hermes,
    Antigravity,
    OpenCode,
    Other(String),
}

impl AgentKind {
    /// The canonical wire/storage string.
    pub fn as_str(&self) -> Cow<'static, str> {
        match self {
            AgentKind::ClaudeCode => Cow::Borrowed("claude-code"),
            AgentKind::Cursor => Cow::Borrowed("cursor"),
            AgentKind::Aider => Cow::Borrowed("aider"),
            AgentKind::Codex => Cow::Borrowed("codex"),
            AgentKind::Hermes => Cow::Borrowed("hermes"),
            AgentKind::Antigravity => Cow::Borrowed("antigravity"),
            AgentKind::OpenCode => Cow::Borrowed("opencode"),
            AgentKind::Other(s) => Cow::Owned(s.clone()),
        }
    }

    /// The short label shown in the lane row's agent column.
    pub fn short(&self) -> &str {
        match self {
            AgentKind::ClaudeCode => "claude",
            AgentKind::Cursor => "cursor",
            AgentKind::Aider => "aider",
            AgentKind::Codex => "codex",
            AgentKind::Hermes => "hermes",
            AgentKind::Antigravity => "agy",
            AgentKind::OpenCode => "opencode",
            AgentKind::Other(s) => s,
        }
    }

    /// The CLI binary to launch for this agent kind.
    pub fn command(&self) -> &str {
        match self {
            AgentKind::ClaudeCode => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Hermes => "hermes",
            AgentKind::Antigravity => "agy",
            AgentKind::OpenCode => "opencode",
            AgentKind::Aider => "aider",
            AgentKind::Cursor => "cursor-agent",
            AgentKind::Other(s) => s,
        }
    }

    /// Parse from the wire/storage string (infallible - unknown kinds become `Other`).
    pub fn from_kind_str(s: &str) -> Self {
        match s {
            "claude-code" | "claude" => AgentKind::ClaudeCode,
            "codex" => AgentKind::Codex,
            "hermes" | "hermes-agent" => AgentKind::Hermes,
            "antigravity" | "agy" => AgentKind::Antigravity,
            "opencode" | "open-code" => AgentKind::OpenCode,
            "aider" => AgentKind::Aider,
            "cursor" => AgentKind::Cursor,
            other => AgentKind::Other(other.to_string()),
        }
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str())
    }
}

impl Serialize for AgentKind {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.as_str())
    }
}

impl<'de> Deserialize<'de> for AgentKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(AgentKind::from_kind_str(&s))
    }
}

/// Whether an agent is actively working, waiting on the user, idle, or finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[serde(rename_all = "kebab-case")]
pub enum AgentStatus {
    Running,
    /// Waiting for user input - this is what drives the `pause` "needs you" flag.
    Waiting,
    /// Paused on a usage limit; repomon auto-continues it at the reset time (so it does *not*
    /// count as "needs you" while auto-continue is armed).
    RateLimited,
    #[default]
    Idle,
    Ended,
}

impl AgentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentStatus::Running => "running",
            AgentStatus::Waiting => "waiting",
            AgentStatus::RateLimited => "rate-limited",
            AgentStatus::Idle => "idle",
            AgentStatus::Ended => "ended",
        }
    }
    /// Does this agent need the user's attention?
    pub fn needs_you(&self) -> bool {
        matches!(self, AgentStatus::Waiting)
    }
}

/// A live (or historical) agent session tied to a `(repo, worktree)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct AgentSession {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: SessionId,
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub agent: AgentKind,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub repo_id: RepoId,
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub worktree_id: Option<WorktreeId>,
    pub started_at: DateTime<Utc>,
    pub last_activity_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub manifest_path: PathBuf,
    pub tool_call_count: u32,
    pub title: Option<String>,
    /// Live status, overlaid by the daemon (not persisted).
    #[serde(default)]
    pub status: AgentStatus,
    /// True when detected from a transcript but NOT managed by repomon - i.e. running in
    /// another terminal. Overlaid at list time; adopt it to interact from within repomon.
    #[serde(default)]
    pub external: bool,
    /// The agent's session id (Claude transcript id), when known - lets adopt resume this
    /// exact session even when several run in the same worktree.
    #[serde(default)]
    pub session_id: Option<String>,
    /// When a rate-limited agent will be auto-continued (UTC). Overlaid by the daemon for the
    /// `RateLimited` status; `None` when the reset time couldn't be parsed (periodic retry).
    #[serde(default)]
    pub resume_at: Option<DateTime<Utc>>,
    /// Marks sessions inferred from worktree file activity rather than an identified transcript or
    /// process, excluding them from needs-you alerts.
    #[serde(default)]
    pub inferred: bool,
    /// The managed tmux window this session runs in, when repomon manages it. Several agents
    /// can run side by side in one lane (one window each); keys/captures/stops are routed to
    /// this window. `None` for external and inferred sessions.
    #[serde(default)]
    pub tmux_window: Option<String>,
    /// The agent's most recent message text (truncated) - what it said or asked when it last
    /// ended a turn. Gives needs-you notifications their "why".
    #[serde(default)]
    pub last_message: Option<String>,
    /// Set only when the pane is sitting on an interactive dialog (permission prompt, plan
    /// approval, option question): the dialog's summary. Clients show approve/menu controls
    /// exactly when this is present - a plain end-of-turn `Waiting` has none.
    #[serde(default)]
    pub pending_prompt: Option<String>,
    /// The full parsed dialog behind `pending_prompt` - question, body, options, cursor - so
    /// clients can render answer controls without capturing the pane themselves. Overlaid at
    /// list time alongside `pending_prompt`; not persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_dialog: Option<crate::agent::prompt::PendingDialog>,
    /// Overlaid when the agent looks stuck: its window/process is alive, no dialog is up, it
    /// did not end its turn - and neither the pane nor the transcript has moved for the stall
    /// window. A watchdog signal, not a status: `status` still reads Running/Idle underneath.
    #[serde(default)]
    pub stale: bool,
    /// When the stall began (the last time the pane changed), for "stalled 7m" display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalled_since: Option<DateTime<Utc>>,
    /// Set when background subagent(s) are actively running in the session's pane (e.g.
    /// "Drafting 2026-08-api-contract.md (3m 16s)" or "Waiting for 1 background agent to finish").
    /// Overlaid at list time; not persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_running: Option<String>,
    /// A live, unpersisted explanation of the session status for tooltips.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    /// Exposes the shared attention kind at list time, distinguishing a completed turn from a
    /// prompt that needs the operator without persisting the overlay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_kind: Option<String>,
    /// Whether the transcript's last entry is the agent speaking with no tool call - i.e. it
    /// finished its turn - independent of the Idle time-decay that hides this in `status`.
    /// Daemon-internal (feeds the stall detector); never serialized.
    #[serde(skip)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub ended_turn: bool,
    /// The latest dxkit stop-gate verdict from the worktree's `.dxkit/loop/ledger.jsonl`,
    /// when the lane uses dxkit. Overlaid at list time; not persisted. A fresh `allowed`
    /// grants done-candidate, a fresh block vetoes it (see `agent_attention_in`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<crate::agent::gate::GateVerdict>,
    /// The Claude account (config dir) this agent runs under, overlaid at list time from the
    /// transcript. `None` = the default `~/.claude`; `Some` = a variant (`~/.claude-work`). Lets a
    /// client attribute account-level usage (the `/usage` probe) to the focused agent. Not persisted.
    #[serde(default)]
    pub config_dir: Option<PathBuf>,
    /// A user-set short label for this session, overlaid at list time from the persisted
    /// `session_labels` store. Managed agents use a window identity; external agents use their
    /// transcript id. When set, clients show it instead of the auto-derived summary.
    #[serde(default)]
    pub custom_label: Option<String>,
    /// An auto-generated concise summary slug from the local LLM subsystem (e.g. "fix-auth-tokens"),
    /// overlaid at list time using the same managed-window/external-transcript identity.
    #[serde(default)]
    pub generated_label: Option<String>,
}

/// The materialized `(repo, worktree, agent?)` join - the UI's primary unit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct Lane {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: LaneId,
    pub repo: Repo,
    pub worktree: Worktree,
    pub state: WorktreeState,
    /// Active sessions only.
    pub agent_sessions: Vec<AgentSession>,
    pub last_activity_at: DateTime<Utc>,
    #[serde(default)]
    pub pinned: bool,
    /// The lane's role in the fleet. `None` is an ordinary work lane; `"controller"` marks the
    /// repomind home lane, whose agents get the full fleet catalog and which cannot be deleted
    /// or merged.
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional = nullable))]
    pub view_mode: Option<String>,
}

/// Persisted per-lane metadata not derivable from git (pin state, tmux window, agent kind).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct LaneMeta {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub id: LaneId,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub repo_id: RepoId,
    pub worktree_path: PathBuf,
    pub pinned: bool,
    pub tmux_window: Option<String>,
    /// The agent kind repomon last spawned in this lane, if any.
    pub agent_kind: Option<String>,
    /// The lane's role. See [`Lane::role`].
    #[serde(default)]
    pub role: Option<String>,
    /// Null inherits the configured default for the agent kind.
    #[serde(default)]
    pub view_mode: Option<String>,
}

/// Parameters for creating a new lane (and its worktree).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct CreateLaneParams {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub repo_id: RepoId,
    pub branch: String,
    #[serde(default)]
    pub source_branch: Option<String>,
    #[serde(default)]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub copy_files: Vec<String>,
}

/// A half-open UTC time range `[from, to)`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct TimeRange {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

/// The result of indexing a repo's commits.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct SyncReport {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub repo_id: RepoId,
    pub commits_added: u32,
    pub commits_skipped: u32,
    pub errors: Vec<String>,
}

/// Whether a work session was focused on one repo or spanned several in parallel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[serde(rename_all = "kebab-case")]
pub enum SessionKind {
    Focused,
    Parallel,
}

/// Describes a detected window of activity.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct WorkSession {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub kind: SessionKind,
    #[cfg_attr(feature = "ts", ts(type = "Array<number>"))]
    pub repo_ids: Vec<RepoId>,
    pub repo_names: Vec<String>,
    pub commit_count: u32,
}

impl WorkSession {
    pub fn duration_minutes(&self) -> i64 {
        (self.to - self.from).num_minutes()
    }
}

/// One repo's density row in the timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct TimelineRow {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub repo_id: RepoId,
    pub repo_name: String,
    /// Density level (0–5) per time bucket.
    pub density: Vec<u8>,
}

/// A correlation between two repos' active-bucket sets.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct Correlation {
    pub a: String,
    pub b: String,
    pub windows: u32,
    pub overlap: f64,
}

/// The full timeline payload: density rows + correlations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct TimelineData {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub bucket_secs: i64,
    pub rows: Vec<TimelineRow>,
    pub correlations: Vec<Correlation>,
}

/// One normalized conversation row. The original role/text/at fields remain readable by legacy
/// history clients; optional fields describe richer transcript rows and live pane previews.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct TranscriptItem {
    /// "user" | "assistant" | "tools".
    pub role: String,
    /// Markdown message text, or a readable fallback for tool and status rows.
    pub text: String,
    /// The entry's timestamp, when the transcript records one.
    pub at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub mail: Option<TranscriptMail>,

    /// user, assistant, mail, tool_call, dialog, status, or terminal_block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub kind: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub model: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub name: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub input_summary: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub result_summary: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub status: Option<ToolCallStatus>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub diff: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub status_kind: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cost_usd: Option<f64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub partial: Option<bool>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub dialog: Option<crate::agent::prompt::PendingDialog>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct TranscriptMail {
    pub id: String,
    pub sender: String,
    pub reply_to: Option<String>,
}

/// A spawnable agent choice: a built-in kind (detected on PATH) or a configured custom one.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct AgentChoice {
    /// The name to pass to `agent.spawn` (a kind like "claude-code", or a custom name).
    pub name: String,
    /// The launch command line.
    pub command: String,
    /// Whether the command's binary was found on PATH.
    pub detected: bool,
    /// True if user-defined in config (vs a built-in kind).
    pub custom: bool,
    /// True if this is the configured default agent (preselected in New Lane).
    #[serde(default)]
    pub default: bool,
}

/// One open pull request for the home screen's PR strips, from `gh pr list`. Only produced when
/// `gh` is on PATH; a repo with none, or a missing `gh`, yields no rows rather than an error.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct PullRequestSummary {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub repo_id: RepoId,
    pub repo_name: String,
    /// `u32`, not `u64`: ts-rs maps `u64` to a TS `bigint`, which JSON responses never actually
    /// carry, and no PR number will approach the `u32` ceiling.
    pub number: u32,
    pub title: String,
    pub url: String,
    pub is_draft: bool,
    pub updated_at: DateTime<Utc>,
}

/// One entry in the interactive repo browser (directories only).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct BrowseEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_repo: bool,
    pub added: bool,
}

/// A directory listing for the repo browser.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct BrowseResult {
    pub path: PathBuf,
    pub parent: Option<PathBuf>,
    pub entries: Vec<BrowseEntry>,
}

/// One entry in a `file.list` directory listing (one worktree level - not a recursive tree, the
/// desktop's file tree expands lazily). `size` is `None` for directories.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileEntry {
    pub name: String,
    /// Relative to the lane's worktree root, forward-slash separated.
    pub path: String,
    pub is_dir: bool,
    #[cfg_attr(feature = "ts", ts(type = "number | null"))]
    pub size: Option<u64>,
    /// From a batched `git check-ignore --stdin` over the whole listing (see
    /// `repomon-daemon/src/files.rs`), not a per-entry shell-out. `.git` itself is never listed
    /// at all (independent of gitignore - see `file.list`'s handler).
    pub ignored: bool,
}

/// `file.list`'s result: one directory level of a lane's worktree.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileListResult {
    pub entries: Vec<FileEntry>,
    /// True when the directory had more entries than the cap and the tail was dropped.
    pub truncated: bool,
}

/// `file.read`'s result: whole-file content plus enough metadata for the editor's dirty/conflict
/// checks. `mtime_ms` round-trips back into `file.write`'s `expected_mtime_ms`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileReadResult {
    pub content: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub mtime_ms: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub size: u64,
    /// Always false because file.read rejects oversized files instead of returning truncated
    /// content that an editor could save over the original.
    pub truncated: bool,
    pub kind: String,
    /// `true` when the file size exceeds 2 MiB (large file mode).
    #[serde(default)]
    pub large: bool,
}

/// `file.read_raw`'s result: base64-encoded file payload plus MIME type and size in bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileReadRawResult {
    pub base64: String,
    pub mime: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub size: u64,
}

/// `file.write`'s result: enough for the editor to adopt the new on-disk state as its baseline
/// without a round-trip `file.read`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileWriteResult {
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub mtime_ms: u64,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub size: u64,
}

/// `file.index`'s result: list of all non-ignored relative file paths in the worktree.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileIndexResult {
    pub paths: Vec<String>,
    pub truncated: bool,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub generation: u64,
}

/// `file.create`'s result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileCreateResult {
    pub path: String,
    pub is_dir: bool,
}

/// `file.rename`'s result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileRenameResult {
    pub from: String,
    pub to: String,
}

/// `file.delete`'s result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileDeleteResult {
    pub path: String,
}

/// A single hit in `file.search`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileSearchHit {
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub preview: String,
}

/// `file.search`'s result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileSearchResult {
    pub query: String,
    pub hits: Vec<FileSearchHit>,
    pub truncated: bool,
}

/// `file.diff_base`'s result: the HEAD version of a file in the worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FileDiffBaseResult {
    pub content: Option<String>,
    #[cfg_attr(feature = "ts", ts(type = "\"text\" | \"binary\" | \"missing\""))]
    pub kind: String,
}

/// Where a plugin's enabled/disabled value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[serde(rename_all = "snake_case")]
pub enum EnabledSource {
    Global,
    Repo,
    Default,
}

/// Component counts inside an installed plugin's cache directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct PluginProvides {
    pub skills: u32,
    pub commands: u32,
    pub agents: u32,
}

/// One Claude Code plugin as seen by the extensions manager.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct PluginInfo {
    /// Full id, e.g. "superpowers@claude-plugins-official".
    pub id: String,
    pub name: String,
    pub marketplace: String,
    pub version: Option<String>,
    pub enabled: bool,
    pub enabled_source: EnabledSource,
    pub provides: Option<PluginProvides>,
    /// False when the plugin appears in enabledPlugins but has no install record.
    pub installed: bool,
}

/// Where a skill lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    User,
    Project,
}

/// One standalone skill (SKILL.md directory) as seen by the extensions manager.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct SkillInfo {
    pub name: String,
    pub description: Option<String>,
    pub source: SkillSource,
    pub path: PathBuf,
}

/// One configured plugin marketplace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct MarketplaceInfo {
    pub name: String,
    /// "github", "url", or "local".
    pub kind: String,
    /// Repo slug, URL, or path.
    pub reference: String,
    pub last_updated: Option<String>,
}

/// One account or agent ecosystem scope the extensions view can target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct ExtAccount {
    /// Stable key: `"default"` for `~/.claude`, the config-dir path for a variant
    /// (e.g. `~/.claude-work`), `"antigravity"`, `"codex"`, `"opencode"`, `"cursor"`.
    pub key: String,
    /// Short human label: `"Claude (main)"`, `"Claude (work)"`, `"Antigravity"`, `"Codex"`, `"OpenCode"`, `"Cursor"`.
    pub label: String,
    /// Whether repomon manages Claude-style extensions (marketplaces/plugins/skills) for this account.
    pub claude: bool,
    /// The agent kind this extension scope belongs to (e.g. ClaudeCode, Antigravity, Codex, OpenCode, Cursor).
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "string | null"))]
    pub agent_kind: Option<AgentKind>,
}

/// The full extensions snapshot for one scope, returned by `ext.list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct ExtSnapshot {
    /// None when the `claude` CLI is not on PATH (install/update UI disables).
    pub cli_version: Option<String>,
    pub marketplaces: Vec<MarketplaceInfo>,
    pub plugins: Vec<PluginInfo>,
    pub skills: Vec<SkillInfo>,
    /// Accounts available to view and manage. The account picker is built from this.
    pub accounts: Vec<ExtAccount>,
    /// The account key this snapshot reflects (echo of the request; `"default"` when unspecified).
    pub account: String,
}

/// A lane worktree the repo-scope fan-out could not sync.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct SkippedLane {
    pub lane: String,
    pub reason: String,
}

/// Result of fanning a repo-scope change out to lane worktrees.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct FanoutSummary {
    pub synced_lanes: Vec<String>,
    pub skipped_lanes: Vec<SkippedLane>,
}

/// Where the detected tmux binary originates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub enum TmuxDoctorSource {
    System,
    Bundled,
}

/// Carries tmux probe results for wire compatibility; when not_applicable is true on Windows,
/// clients must omit tmux from dependency rows and health summaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct TmuxDoctorInfo {
    pub available: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub source: Option<TmuxDoctorSource>,
    #[serde(default)]
    pub path: Option<String>,
    /// True on Windows, where tmux plays no role. Older clients that don't know this field
    /// default it to `false` and keep their pre-Windows behavior.
    #[serde(default)]
    pub not_applicable: bool,
}

/// Machine health and probe info for `git`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct GitDoctorInfo {
    pub available: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}

/// The platform `system.doctor` ran on. Clients use this instead of user-agent sniffing to pick
/// platform-correct rows, hints, and install commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub enum DoctorPlatform {
    Macos,
    Linux,
    Windows,
}

impl DoctorPlatform {
    /// The platform this process is actually running on.
    pub fn current() -> Self {
        match std::env::consts::OS {
            "windows" => DoctorPlatform::Windows,
            "macos" => DoctorPlatform::Macos,
            _ => DoctorPlatform::Linux,
        }
    }
}

/// Where a resolved `repomon-agent-host.exe` originates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub enum AgentHostSource {
    Bundled,
    Path,
    Missing,
}

/// Machine health and probe info for the Windows ConPTY agent host (`repomon-agent-host.exe`),
/// the Windows counterpart of [`TmuxDoctorInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct AgentHostDoctorInfo {
    pub available: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    pub source: AgentHostSource,
}

/// Detected agent choice and probe info for doctor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct AgentDoctorInfo {
    pub kind: String,
    pub name: String,
    pub command: String,
    pub detected: bool,
}

/// Result of the `system.doctor` machine-health check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct SystemDoctorResult {
    pub platform: DoctorPlatform,
    pub tmux: TmuxDoctorInfo,
    pub git: GitDoctorInfo,
    /// Populated on Windows only; `null` elsewhere, where tmux is the relevant runtime instead.
    #[serde(default)]
    pub agent_host: Option<AgentHostDoctorInfo>,
    pub agents: Vec<AgentDoctorInfo>,
}

/// State of a tool invocation, shared by pane previews and durable transcript rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Running,
    Ok,
    Error,
}

impl TranscriptItem {
    pub fn new(kind: &str, text: impl Into<String>, at: Option<DateTime<Utc>>) -> Self {
        Self {
            role: match kind {
                "user" => "user",
                "tool_call" => "tools",
                _ => "assistant",
            }
            .into(),
            kind: Some(kind.into()),
            text: text.into(),
            at,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_kind_roundtrips_through_string() {
        for k in [
            AgentKind::ClaudeCode,
            AgentKind::Codex,
            AgentKind::Hermes,
            AgentKind::Aider,
            AgentKind::Cursor,
            AgentKind::Antigravity,
            AgentKind::OpenCode,
            AgentKind::Other("amp".into()),
        ] {
            let s = k.as_str().to_string();
            assert_eq!(AgentKind::from_kind_str(&s), k);
        }

        assert_eq!(AgentKind::from_kind_str("claude"), AgentKind::ClaudeCode);
        assert_eq!(AgentKind::from_kind_str("hermes-agent"), AgentKind::Hermes);
        assert_eq!(AgentKind::Hermes.command(), "hermes");
    }

    #[test]
    fn agent_kind_serde_is_a_flat_string() {
        let json = serde_json::to_string(&AgentKind::ClaudeCode).unwrap();
        assert_eq!(json, "\"claude-code\"");
        let back: AgentKind = serde_json::from_str("\"codex\"").unwrap();
        assert_eq!(back, AgentKind::Codex);
    }

    #[test]
    fn dirty_state_cleanliness() {
        assert!(DirtyState::default().is_clean());
        let d = DirtyState {
            staged: 1,
            unstaged: 0,
            untracked: 2,
        };
        assert!(!d.is_clean());
        assert_eq!(d.total(), 3);
    }

    #[test]
    fn oid_serializes_as_hex() {
        let oid: gix::ObjectId = format!("{:040x}", 0xab).parse().unwrap();
        #[derive(Serialize)]
        struct W {
            #[serde(with = "oid_hex")]
            oid: gix::ObjectId,
        }
        let json = serde_json::to_string(&W { oid }).unwrap();
        assert!(json.contains("00000000000000000000000000000000000000ab"));
    }

    #[test]
    fn agent_status_needs_you() {
        assert!(AgentStatus::Waiting.needs_you());
        assert!(!AgentStatus::Running.needs_you());
        assert_eq!(AgentStatus::default(), AgentStatus::Idle);
    }
}
