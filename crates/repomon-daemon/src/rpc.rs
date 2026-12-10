//! JSON-RPC method dispatch.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use repomon_core::agent::backend::{CaptureOpts, ScrollEvent, SpawnSpec};
use repomon_core::agent::{self, shell_quote};
use repomon_core::git::{diff, reader};
use repomon_core::model::{
    AgentAddress, AgentChoice, AgentDoctorInfo, AgentKind, AgentSession, AgentStatus, BrowseEntry,
    BrowseResult, Commit, CreateLaneParams, Lane, RepoId, ResolvedAgentAddress, SystemDoctorResult,
    TimeRange,
};
use repomon_core::protocol::RpcError;
use repomon_core::{Indexer, TmuxRuntime, analytics, config, session};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use std::sync::Arc;

use crate::conn::ConnSession;
use crate::{Ctx, ORCHESTRATOR_WINDOW};

const DAEMON_PROTOCOL_REVISION: u32 = 2;

fn internal<E: std::fmt::Display>(e: E) -> RpcError {
    RpcError::internal(e.to_string())
}

fn parse<T: DeserializeOwned>(params: Option<Value>) -> Result<T, RpcError> {
    serde_json::from_value(params.unwrap_or(Value::Null))
        .map_err(|e| RpcError::invalid_params(e.to_string()))
}

fn parse_opt<T: DeserializeOwned + Default>(params: Option<Value>) -> Result<T, RpcError> {
    match params {
        None | Some(Value::Null) => Ok(T::default()),
        Some(v) => serde_json::from_value(v).map_err(|e| RpcError::invalid_params(e.to_string())),
    }
}

fn to_value<T: serde::Serialize>(v: T) -> Result<Value, RpcError> {
    serde_json::to_value(v).map_err(internal)
}

/// Rebuild the authentication cache from paired devices and the configured token while the caller
/// holds `remote_mutate_lock` across both the store mutation and this refresh. The cache holds only
/// SHA-256 digests: paired devices' tokens are stored hashed, and the legacy `[remote] token` is
/// hashed here so every entry is compared the same way.
pub async fn refresh_remote_tokens(ctx: &Ctx) -> Result<(), RpcError> {
    let devices = ctx
        .store
        .remote_device_token_hashes()
        .await
        .map_err(internal)?;
    let config_token = ctx.config.read().await.remote.token.clone();
    let mut hashes: Vec<(String, Option<String>)> = devices
        .into_iter()
        .map(|(hash, name)| (hash, Some(name)))
        .collect();
    if let Some(t) = config_token {
        if !t.is_empty() {
            hashes.push((repomon_core::store::remote_token_hash(&t), None));
        }
    }
    *ctx.remote_token_hashes.write().unwrap() = hashes;
    Ok(())
}

/// Builds a pairing URL with the encoded device name in the query and the bare token in the fragment.
async fn remote_pair_url(ctx: &Ctx, name: &str, token: &str) -> String {
    let bind = ctx
        .config
        .read()
        .await
        .remote
        .bind
        .clone()
        .unwrap_or_default();
    format!("repomon://{bind}?name={}#{token}", percent_encode(name))
}

/// Percent-encodes the device-name query value while preserving URL-unreserved bytes.
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `agent.answer` found the pane in a different state than the client expected (dialog gone or
/// replaced). `error.data.dialog` carries what's actually there now (possibly null) so the
/// client can re-render instead of re-fetching.
const DIALOG_CHANGED: i64 = -32010;

/// A save conflict carries expected and actual mtimes, with null for a missing file; clients must
/// offer reread, merge, or force instead of retrying blindly.
const FILE_CONFLICT: i64 = -32011;
const FILE_ALREADY_EXISTS: i64 = -32009;
const FILE_DIR_NOT_EMPTY: i64 = -32008;

/// Record that input reached a lane window: stamp `input_seen` (quiets the notification
/// engine) and drop the window's sniff-cache entry, so an answered dialog can't be
/// re-advertised by `lane.list` for the rest of its TTL.
pub(crate) async fn mark_input(ctx: &Ctx, lane: repomon_core::model::LaneId, window: &str) {
    ctx.input_seen
        .lock()
        .await
        .insert(lane, std::time::Instant::now());
    ctx.prompt_cache.lock().await.remove(window);
}

/// Truncate `s` to at most `max_chars` characters (char-boundary safe), returning the possibly
/// truncated string and whether it was cut. Used to cap `lane.diff`'s patch text server-side.
fn cap_chars(s: &str, max_chars: usize) -> (String, bool) {
    if s.chars().count() <= max_chars {
        return (s.to_string(), false);
    }
    (s.chars().take(max_chars).collect(), true)
}

/// The editable subset of the config exposed to the Settings view.
fn config_json(cfg: &repomon_core::config::Config) -> Value {
    let remote_token_masked = cfg
        .remote
        .token
        .as_deref()
        .map(repomon_core::config::mask_token);
    let mut value = json!({
        "accent": cfg.accent,
        "theme": cfg.theme,
        "auto_continue": cfg.auto_continue,
        "auto_continue_message": cfg.auto_continue_message,
        "default_agent": cfg.default_agent,
        "worktree_template": cfg.worktree_template,
        "spawn_prompt": cfg.spawn_prompt,
        "notify_enabled": cfg.notify_enabled,
        "notify_needs_you": cfg.notify_needs_you,
        "notify_rate_limited": cfg.notify_rate_limited,
        "notify_resumed": cfg.notify_resumed,
        "notify_idle": cfg.notify_idle,
        "notify_sound": cfg.notify_sound,
        "notify_sound_volume": cfg.notify_sound_volume,
        "notify_sound_unfocused_only": cfg.notify_sound_unfocused_only,
        "notify_sound_agent_needs_you": cfg.notify_sound_agent_needs_you,
        "notify_sound_agent_finished": cfg.notify_sound_agent_finished,
        "notify_sound_repomind_needs_you": cfg.notify_sound_repomind_needs_you,
        "notify_sound_error_or_stall": cfg.notify_sound_error_or_stall,
        "notify_sound_incoming_message": cfg.notify_sound_incoming_message,
        "notify_sound_update_ready": cfg.notify_sound_update_ready,
        "message_inject_agents": cfg.message_inject_agents,
        "message_inject_operator": cfg.message_inject_operator,
        "notify_show_why": cfg.notify_show_why,
        "notify_coalesce": cfg.notify_coalesce,
        "notify_click_focus": cfg.notify_click_focus,
        "notify_desktop_fallback": cfg.notify_desktop_fallback,
        "notify_subagents": cfg.notify_subagents,
        "usage_probe": cfg.usage_probe,
        "expand_agents": cfg.expand_agents,
        "sort_repos_by_activity": cfg.sort_repos_by_activity,
        "sort_mode": cfg.sort_mode(),
        "tab_sort_mode": cfg.tab_sort_mode(),
        "remote_enabled": cfg.remote.enabled,
        "remote_bind": cfg.remote.bind,
        "remote_token_masked": remote_token_masked,
        "embedded_pty": cfg.embedded_pty,
        "orchestrator_agent": cfg.orchestrator_agent,
        "orchestrator_model": cfg.orchestrator_model,
        "agent_icons": cfg.agent_icons,
        "supervision": cfg.supervision,
    });
    value["session_naming"] = json!(cfg.session_naming);
    value["merge_needs_approval"] = json!(cfg.repomind.merge_needs_approval);
    value["agent_views"] = json!(cfg.agent_views);
    value["agent_status_rows"] = json!(cfg.agent_status_rows);
    value["message_hop_refresh_senders"] = json!(cfg.message_hop_refresh_senders);
    value["usage_enabled"] = json!(cfg.usage.enabled);
    value["usage_refresh_prices"] = json!(cfg.usage.refresh_prices);
    // Built outside the big literal above: one more nesting level there blows serde_json's
    // macro recursion limit.
    value["repomind"] = json!({
        "home": cfg.repomind.home,
        "home_path": cfg.repomind_home().to_string_lossy(),
        "primary_agent": cfg.repomind_primary_agent(),
        "max_controllers": cfg.repomind.max_controllers,
    });
    value
}

#[derive(Deserialize)]
struct RepoAdd {
    path: String,
}
#[derive(Deserialize)]
struct RepoRemove {
    repo_id: RepoId,
}
#[derive(Deserialize)]
struct RepoSetHidden {
    repo_id: RepoId,
    hidden: bool,
}
#[derive(Deserialize)]
struct RepoRename {
    repo_id: RepoId,
    label: String,
}
#[derive(Deserialize)]
struct RepoReorder {
    ordered_ids: Vec<RepoId>,
}
#[derive(Deserialize)]
struct RepoNotesGet {
    repo_id: RepoId,
}
#[derive(Deserialize)]
struct RepoNotesSet {
    repo_id: RepoId,
    content: String,
}
#[derive(Deserialize)]
struct JournalAppend {
    session: String,
    action: String,
    #[serde(default)]
    lane_id: Option<i64>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    params: Option<String>,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    detail: Option<String>,
}
#[derive(Deserialize)]
struct JournalQuery {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    since_last_session: bool,
    #[serde(default)]
    limit: Option<usize>,
}
#[derive(Deserialize)]
struct ApprovalRecord {
    repo: String,
    command: String,
    verdict: String,
}
#[derive(Deserialize)]
struct ApprovalRuleRef {
    repo: String,
    pattern: String,
}
#[derive(Deserialize)]
struct ScheduleAdd {
    spec: String,
    prompt: String,
    #[serde(default)]
    max_actions: Option<u32>,
}
#[derive(Deserialize)]
struct ScheduleRemove {
    id: i64,
}
#[derive(Deserialize)]
struct PlaybookSave {
    name: String,
    content: String,
}
#[derive(Deserialize)]
struct PlaybookSearch {
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}
#[derive(Deserialize)]
struct PlaybookName {
    name: String,
}
#[derive(Deserialize)]
struct RepomindInstruct {
    text: String,
}
#[derive(Deserialize)]
struct Discover {
    root: String,
    #[serde(default = "default_depth")]
    max_depth: usize,
}
fn default_depth() -> usize {
    4
}
#[derive(Deserialize)]
struct LaneId {
    lane_id: repomon_core::model::LaneId,
}
/// Accepts one destination or a destination list, including wildcard tokens, without changing the
/// single-address wire shape.
#[derive(Deserialize, Debug, Clone)]
#[serde(untagged)]
enum MessageTo {
    Single(String),
    Multi(Vec<String>),
}

impl MessageTo {
    fn items(&self) -> Vec<&str> {
        match self {
            MessageTo::Single(value) => vec![value.as_str()],
            MessageTo::Multi(values) => values.iter().map(String::as_str).collect(),
        }
    }

    fn has_wildcard(&self) -> bool {
        self.items()
            .into_iter()
            .any(|item| !matches!(classify_token(item), AddressToken::Literal(_)))
    }

    /// Identifies a single non-wildcard destination, whose response is a bare FleetMessage rather
    /// than a fan-out summary.
    fn as_legacy_single(&self) -> Option<&str> {
        match self {
            MessageTo::Single(value)
                if matches!(classify_token(value), AddressToken::Literal(_)) =>
            {
                Some(value.as_str())
            }
            _ => None,
        }
    }
}

/// One parsed `to` token.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AddressToken {
    /// A canonical address handled exactly as before: `operator`, `repomind`, `@label`, or
    /// `lane-X[/slot]`. Resolved later by [`resolve_message_address`].
    Literal(String),
    /// `lane-X/*` - every active agent session in lane X, minus the sender.
    LaneWildcard(repomon_core::model::LaneId),
    /// `*` - every active agent session in the fleet, minus the sender.
    GlobalWildcard,
}

fn classify_token(token: &str) -> AddressToken {
    let token = token.trim();
    if token == "*" {
        return AddressToken::GlobalWildcard;
    }
    if let Some(rest) = token.strip_prefix("lane-") {
        if let Some(lane_part) = rest.strip_suffix("/*") {
            if let Ok(lane_id) = lane_part.parse::<repomon_core::model::LaneId>() {
                return AddressToken::LaneWildcard(lane_id);
            }
        }
    }
    AddressToken::Literal(token.to_string())
}

/// Every active agent session in `lanes`, addressed canonically (`lane-X/slot`), restricted to
/// `lane_filter` when set, and excluding the sender's own session so a broadcast never mails
/// itself.
fn expand_wildcard_targets(
    lanes: &[Lane],
    lane_filter: Option<repomon_core::model::LaneId>,
    sender: &ResolvedAgentAddress,
) -> Vec<String> {
    let mut out = Vec::new();
    for lane in lanes {
        if let Some(filter) = lane_filter {
            if lane.id != filter {
                continue;
            }
        }
        for (index, _session) in lane.agent_sessions.iter().enumerate() {
            let slot = (index + 1) as u32;
            if sender.lane_id == Some(lane.id) && sender.slot == Some(slot) {
                continue;
            }
            out.push(format!("lane-{}/{}", lane.id, slot));
        }
    }
    out
}

/// Expands wildcard mail targets excluding the sender, while preserving explicit self-targets and
/// deduplicating recipients.
fn expand_message_targets(
    to: &MessageTo,
    lanes: &[Lane],
    sender: &ResolvedAgentAddress,
) -> Result<Vec<String>, RpcError> {
    let items = to.items();
    if items.is_empty() {
        return Err(RpcError::invalid_params(
            "message recipient list must not be empty",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let token = item.trim();
        if token.is_empty() {
            return Err(RpcError::invalid_params(
                "message recipient must not be empty",
            ));
        }
        match classify_token(token) {
            AddressToken::Literal(address) => {
                if seen.insert(address.clone()) {
                    out.push(address);
                }
            }
            AddressToken::GlobalWildcard => {
                for address in expand_wildcard_targets(lanes, None, sender) {
                    if seen.insert(address.clone()) {
                        out.push(address);
                    }
                }
            }
            AddressToken::LaneWildcard(lane_id) => {
                for address in expand_wildcard_targets(lanes, Some(lane_id), sender) {
                    if seen.insert(address.clone()) {
                        out.push(address);
                    }
                }
            }
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
struct MessageSend {
    to: MessageTo,
    body: String,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default)]
    identity_token: Option<String>,
    #[serde(default)]
    source: Option<String>,
}
#[derive(Deserialize)]
struct MessageInbox {
    #[serde(default)]
    unread_only: bool,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    before: Option<String>,
    #[serde(default)]
    identity_token: Option<String>,
    #[serde(default)]
    source: Option<String>,
}
#[derive(Deserialize)]
struct MessageMarkRead {
    id: String,
    #[serde(default)]
    identity_token: Option<String>,
    #[serde(default)]
    source: Option<String>,
}
#[derive(Deserialize)]
struct MessageId {
    id: String,
}
#[derive(Deserialize)]
struct MessageList {
    #[serde(default)]
    lane_id: Option<repomon_core::model::LaneId>,
    #[serde(default)]
    unread_only: bool,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    before: Option<String>,
}
#[derive(Deserialize)]
struct LaneDelete {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    also_delete_branch: bool,
}
#[derive(Deserialize)]
struct CommitRange {
    from_iso: String,
    to_iso: String,
    #[serde(default)]
    repo_ids: Option<Vec<RepoId>>,
}
#[derive(Deserialize)]
struct AgentSpawn {
    lane_id: repomon_core::model::LaneId,
    agent: String,
    #[serde(default)]
    task: Option<String>,
    /// Reasoning-effort hint, translated per agent kind (e.g. claude `MAX_THINKING_TOKENS`, codex
    /// `model_reasoning_effort`). Additive; absent is the unchanged default.
    #[serde(default)]
    effort: Option<String>,
    /// Permission/launch mode: `default` (emit nothing), `auto`, or `plan`. Additive.
    #[serde(default)]
    mode: Option<String>,
    /// Model override forwarded to the agent (e.g. `opus`). Additive.
    #[serde(default)]
    model: Option<String>,
    /// The caller's MCP identity, when the caller is itself a managed agent. Used only to refuse
    /// a worker spawning into the controller lane; absent means the local operator.
    #[serde(default)]
    identity_token: Option<String>,
}
#[derive(Deserialize)]
struct AgentInput {
    lane_id: repomon_core::model::LaneId,
    text: String,
    /// Press Enter after the text (default). `false` just inserts it (e.g. a pasted path).
    #[serde(default = "default_true")]
    enter: bool,
    /// Route to a specific agent window (several can share a lane); `None` = first slot.
    #[serde(default)]
    window: Option<String>,
}
fn default_true() -> bool {
    true
}
#[derive(Deserialize)]
struct AgentSignal {
    lane_id: repomon_core::model::LaneId,
    key: String,
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct AgentKey {
    lane_id: repomon_core::model::LaneId,
    key: String,
    #[serde(default)]
    literal: bool,
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct AgentInputHistory {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}
#[derive(Deserialize)]
struct AgentCapture {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    lines: Option<u32>,
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    include_state: bool,
}
#[derive(Deserialize)]
struct AgentPrompt {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct AgentCommandCatalog {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    window: Option<String>,
}
#[derive(Debug, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
enum ExtScope {
    Global,
    Repo { repo_id: RepoId },
}
#[derive(Deserialize)]
struct ExtList {
    #[serde(flatten)]
    scope: ExtScope,
    /// Which Claude account (config dir) to target. `None`/`"default"` = `~/.claude`.
    #[serde(default)]
    account: Option<String>,
}
#[derive(Deserialize)]
struct PluginToggle {
    id: String,
    #[serde(flatten)]
    scope: ExtScope,
    /// Which Claude account (config dir) to target. `None`/`"default"` = `~/.claude`.
    #[serde(default)]
    account: Option<String>,
}
fn ext_scope_json(scope: &ExtScope) -> Value {
    match scope {
        ExtScope::Global => json!({ "scope": "global" }),
        ExtScope::Repo { repo_id } => json!({ "scope": "repo", "repo_id": repo_id }),
    }
}
#[derive(Deserialize)]
struct PluginInstall {
    r#ref: String,
    #[serde(flatten)]
    scope: ExtScope,
    /// Which Claude account (config dir) to target. `None`/`"default"` = `~/.claude`.
    #[serde(default)]
    account: Option<String>,
}
#[derive(Deserialize)]
struct NameOnly {
    name: String,
    #[serde(default)]
    account: Option<String>,
}
#[derive(Deserialize)]
struct OptionalName {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    account: Option<String>,
}
#[derive(Deserialize)]
struct IdOnly {
    id: String,
    #[serde(default)]
    account: Option<String>,
}
#[derive(Deserialize)]
struct OptionalId {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    account: Option<String>,
}
#[derive(Deserialize)]
struct SourceOnly {
    source: String,
    #[serde(default)]
    account: Option<String>,
}
#[derive(Deserialize)]
struct SkillCreate {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(flatten)]
    scope: ExtScope,
    /// Which Claude account (config dir) to target. `None`/`"default"` = `~/.claude`.
    #[serde(default)]
    account: Option<String>,
}
#[derive(Deserialize)]
struct SkillPath {
    path: PathBuf,
}
#[derive(Deserialize)]
struct SkillWrite {
    path: PathBuf,
    content: String,
}
#[derive(Deserialize)]
struct SkillDelete {
    name: String,
    #[serde(flatten)]
    scope: ExtScope,
    /// Which Claude account (config dir) to target. `None`/`"default"` = `~/.claude`.
    #[serde(default)]
    account: Option<String>,
}

/// Cached once a detection succeeds: repeated CLI-present checks (eg. every `ext.list`) shouldn't
/// repeatedly shell out to `claude --version`. Failures are deliberately NOT cached (see
/// `claude_cli` below) so installing the CLI after daemon start doesn't require a restart.
static CLAUDE_CLI: std::sync::OnceLock<std::sync::Arc<crate::ext::ClaudeCli>> =
    std::sync::OnceLock::new();

/// Resolve the cached CLI handle, detecting off the async runtime on a cache miss. Only a
/// successful detection is cached; a miss re-probes on the next call, so a CLI installed after
/// the daemon started is picked up without a restart.
async fn claude_cli() -> Result<std::sync::Arc<crate::ext::ClaudeCli>, RpcError> {
    if let Some(cli) = CLAUDE_CLI.get() {
        return Ok(cli.clone());
    }
    match tokio::task::spawn_blocking(crate::ext::ClaudeCli::detect)
        .await
        .map_err(internal)?
    {
        Some(cli) => {
            let cli = std::sync::Arc::new(cli);
            // A concurrent detection may have won the race; both results are equivalent, so
            // either value is fine to return.
            Ok(CLAUDE_CLI.get_or_init(|| cli).clone())
        }
        None => Err(RpcError::new(-32021, "claude CLI not found on PATH")),
    }
}

fn cli_error(failure: crate::ext::CliFailure) -> RpcError {
    RpcError {
        code: -32020,
        message: failure.message,
        data: Some(json!({ "stderr": failure.stderr, "exit_code": failure.exit_code })),
    }
}

/// Run a CLI op off the async runtime under the given account, emit event.ext.changed, and return
/// {ok, stdout}. `account` picks the `CLAUDE_CONFIG_DIR` the `claude` CLI runs under.
async fn run_cli_op(
    ctx: &Ctx,
    account: Option<&str>,
    args: Vec<String>,
    changed_scope: Value,
) -> Result<Value, RpcError> {
    let cli = claude_cli().await?;
    let config_dir = crate::ext::account_config_dir(account);
    let stdout = tokio::task::spawn_blocking(move || {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        cli.run_for(config_dir.as_deref(), &arg_refs)
    })
    .await
    .map_err(internal)?
    .map_err(cli_error)?;
    ctx.broadcast("event.ext.changed", changed_scope);
    Ok(json!({ "ok": true, "stdout": stdout }))
}

/// Registered repos paired with their skills root (`.claude/skills`). Lets `skill.write` figure
/// out which repo (if any) a written path belongs to, so a repo-scoped edit can fan out to that
/// repo's lane worktrees the same way skill.create/skill.delete/plugin.enable already do.
async fn skill_repo_roots(ctx: &Ctx) -> Result<Vec<(PathBuf, PathBuf)>, RpcError> {
    Ok(ctx
        .registry
        .list()
        .await
        .map_err(internal)?
        .into_iter()
        .map(|repo| {
            let skills_root = repo.path.join(".claude/skills");
            (repo.path, skills_root)
        })
        .collect())
}

/// Every directory `skill.read`/`skill.write`/`skill.delete` are allowed to touch: the global
/// skills dirs across agent ecosystems plus repo skills dirs for every registered repo.
async fn skill_roots(ctx: &Ctx) -> Result<Vec<PathBuf>, RpcError> {
    let mut roots = Vec::new();
    if let Some(home) = crate::ext::claude_home() {
        roots.push(home.join("skills"));
    }
    if let Some(dirs) = directories::BaseDirs::new() {
        let home = dirs.home_dir();
        roots.push(home.join(".gemini/config/skills"));
        roots.push(home.join(".gemini/skills"));
        roots.push(home.join(".codex/skills"));
        roots.push(home.join(".config/opencode/skills"));
        roots.push(home.join(".opencode/skills"));
        roots.push(home.join(".cursor/skills"));
    }
    for repo in ctx.registry.list().await.map_err(internal)? {
        roots.push(repo.path.join(".claude/skills"));
        roots.push(repo.path.join(".gemini/skills"));
        roots.push(repo.path.join(".gemini/config/skills"));
        roots.push(repo.path.join(".agents/skills"));
        roots.push(repo.path.join(".codex/skills"));
        roots.push(repo.path.join(".opencode/skills"));
        roots.push(repo.path.join(".cursor/skills"));
    }
    Ok(roots)
}

/// Maps binary or oversized reads to parameter errors and filesystem failures to internal errors.
fn file_read_error(e: crate::files::ReadError) -> RpcError {
    match e {
        crate::files::ReadError::Binary => RpcError::invalid_params("binary file"),
        crate::files::ReadError::TooLarge(size) => RpcError::invalid_params(format!(
            "file too large to edit ({size} bytes; cap is {} bytes): rejected rather than \
             truncated, since a truncated read risks the editor saving a truncated copy back \
             over the real file",
            crate::files::READ_CAP_BYTES
        )),
        crate::files::ReadError::Io(e) => internal(e),
    }
}

/// Translate `files::WriteError` into the RPC-level error `file.write` returns. `Conflict` gets
/// the distinct `FILE_CONFLICT` code + structured `data` (see that const's doc comment) so the
/// frontend can branch on it instead of pattern-matching the message text.
fn file_write_error(e: crate::files::WriteError) -> RpcError {
    match e {
        crate::files::WriteError::Conflict {
            expected_ms,
            actual_ms,
        } => RpcError {
            code: FILE_CONFLICT,
            message: "conflict: file changed on disk".into(),
            data: Some(json!({
                "expected_mtime_ms": expected_ms,
                "actual_mtime_ms": actual_ms,
            })),
        },
        crate::files::WriteError::NoParentDir => {
            RpcError::invalid_params("parent directory does not exist (no mkdir -p in v1)")
        }
        crate::files::WriteError::Io(e) => internal(e),
    }
}

fn file_create_error(e: crate::files::CreateError) -> RpcError {
    match e {
        crate::files::CreateError::AlreadyExists => {
            RpcError::new(FILE_ALREADY_EXISTS, "already exists")
        }
        crate::files::CreateError::Escape => RpcError::invalid_params("path escapes worktree"),
        crate::files::CreateError::Io(e) => internal(e),
    }
}

fn file_rename_error(e: crate::files::RenameError) -> RpcError {
    match e {
        crate::files::RenameError::NotFound => RpcError::invalid_params("source path not found"),
        crate::files::RenameError::AlreadyExists => {
            RpcError::new(FILE_ALREADY_EXISTS, "already exists")
        }
        crate::files::RenameError::Escape => RpcError::invalid_params("path escapes worktree"),
        crate::files::RenameError::Io(e) => internal(e),
    }
}

fn file_delete_error(e: crate::files::DeleteError) -> RpcError {
    match e {
        crate::files::DeleteError::NotFound => RpcError::invalid_params("path not found"),
        crate::files::DeleteError::Forbidden(msg) => RpcError::invalid_params(msg),
        crate::files::DeleteError::NotEmpty => {
            RpcError::new(FILE_DIR_NOT_EMPTY, "directory not empty")
        }
        crate::files::DeleteError::Escape => RpcError::invalid_params("path escapes worktree"),
        crate::files::DeleteError::Io(e) => internal(e),
    }
}
#[derive(Deserialize)]
struct AgentWatchBytes {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    window: Option<String>,
    on: bool,
}
#[derive(Deserialize)]
struct AgentAnswer {
    lane_id: repomon_core::model::LaneId,
    /// 0-based index into the dialog's options.
    choice: usize,
    #[serde(default)]
    window: Option<String>,
    /// When set, the answer is sent only if the pane's current dialog still summarizes to
    /// this exact string - the client's stale-view guard.
    #[serde(default)]
    expect_summary: Option<String>,
    /// When set, the answer is sent only if the dialog on screen has this exact
    /// `PendingDialog.fingerprint`. Unlike the summary, which reads the same for every Claude Bash
    /// dialog, the fingerprint changes with the command, so the user's choice can only land on the
    /// dialog they actually saw.
    #[serde(default)]
    expect_fingerprint: Option<String>,
}
#[derive(Deserialize)]
struct AgentStop {
    lane_id: repomon_core::model::LaneId,
    /// Stop one specific agent window; `None` stops the lane's first slot.
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct AgentTarget {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct AgentResize {
    lane_id: repomon_core::model::LaneId,
    cols: u16,
    rows: u16,
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct AgentScroll {
    lane_id: repomon_core::model::LaneId,
    up: bool,
    #[serde(default = "default_scroll_ticks")]
    ticks: u32,
    #[serde(default = "default_pointer_cell")]
    col: u16,
    #[serde(default = "default_pointer_cell")]
    row: u16,
    #[serde(default)]
    window: Option<String>,
}
fn default_scroll_ticks() -> u32 {
    1
}
fn default_pointer_cell() -> u16 {
    1
}
#[derive(Deserialize)]
struct AgentAutoContinue {
    lane_id: repomon_core::model::LaneId,
    enabled: bool,
}
#[derive(Deserialize)]
struct AgentAdd {
    name: String,
    command: String,
}
#[derive(Deserialize)]
struct AgentRemove {
    name: String,
}
#[derive(Deserialize)]
struct AgentSetDefault {
    #[serde(default)]
    name: Option<String>,
}
/// A partial config update from the Settings view - only the present fields are applied.
#[derive(Deserialize)]
struct ConfigSet {
    #[serde(default)]
    accent: Option<String>,
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    auto_continue: Option<bool>,
    #[serde(default)]
    auto_continue_message: Option<String>,
    #[serde(default)]
    session_naming: Option<bool>,
    #[serde(default)]
    merge_needs_approval: Option<bool>,
    #[serde(default)]
    default_agent: Option<String>,
    #[serde(default)]
    worktree_template: Option<String>,
    #[serde(default)]
    spawn_prompt: Option<bool>,
    #[serde(default)]
    notify_enabled: Option<bool>,
    #[serde(default)]
    notify_needs_you: Option<bool>,
    #[serde(default)]
    notify_rate_limited: Option<bool>,
    #[serde(default)]
    notify_resumed: Option<bool>,
    #[serde(default)]
    notify_idle: Option<bool>,
    #[serde(default)]
    notify_sound: Option<bool>,
    #[serde(default)]
    notify_sound_volume: Option<f32>,
    #[serde(default)]
    notify_sound_unfocused_only: Option<bool>,
    #[serde(default)]
    notify_sound_agent_needs_you: Option<bool>,
    #[serde(default)]
    notify_sound_agent_finished: Option<bool>,
    #[serde(default)]
    notify_sound_repomind_needs_you: Option<bool>,
    #[serde(default)]
    notify_sound_error_or_stall: Option<bool>,
    #[serde(default)]
    notify_sound_incoming_message: Option<bool>,
    #[serde(default)]
    notify_sound_update_ready: Option<bool>,
    #[serde(default)]
    message_inject_agents: Option<bool>,
    #[serde(default)]
    message_inject_operator: Option<bool>,
    #[serde(default)]
    message_hop_refresh_senders: Option<Vec<String>>,
    #[serde(default)]
    notify_show_why: Option<bool>,
    #[serde(default)]
    notify_coalesce: Option<bool>,
    #[serde(default)]
    notify_click_focus: Option<bool>,
    #[serde(default)]
    notify_desktop_fallback: Option<bool>,
    #[serde(default)]
    notify_subagents: Option<bool>,
    #[serde(default)]
    usage_probe: Option<bool>,
    #[serde(default)]
    expand_agents: Option<bool>,
    #[serde(default)]
    sort_repos_by_activity: Option<bool>,
    #[serde(default)]
    sort_mode: Option<String>,
    #[serde(default)]
    tab_sort_mode: Option<String>,
    #[serde(default)]
    remote_enabled: Option<bool>,
    #[serde(default)]
    remote_bind: Option<String>,
    #[serde(default)]
    embedded_pty: Option<bool>,
    #[serde(default)]
    orchestrator_agent: Option<String>,
    #[serde(default)]
    orchestrator_model: Option<String>,
    #[serde(default)]
    agent_icons: Option<HashMap<String, String>>,
    #[serde(default)]
    agent_views: Option<HashMap<String, String>>,
    #[serde(default)]
    agent_status_rows: Option<HashMap<String, Vec<String>>>,
    #[serde(default)]
    supervision: Option<repomon_core::agent::supervision::SupervisionConfig>,
    #[serde(default)]
    usage_enabled: Option<bool>,
    #[serde(default)]
    usage_refresh_prices: Option<bool>,
    /// Settings > Usage's inline rate editor: only the fields the operator typed are set, and any
    /// fields already overridden for this model that were not typed keep whatever they were.
    /// A model with no existing override yet is created with just the typed fields.
    #[serde(default)]
    usage_price_override_upsert: Option<UsagePriceOverrideUpsert>,
    /// Settings > Usage's Reset action: drops the whole override for a model, falling back to the
    /// LiteLLM snapshot / built-in table.
    #[serde(default)]
    usage_price_override_reset: Option<String>,
}

/// Applies a sparse price override without setting or clearing omitted fields.
#[derive(Deserialize)]
struct UsagePriceOverrideUpsert {
    model: String,
    #[serde(default)]
    input_per_mtok: Option<f64>,
    #[serde(default)]
    output_per_mtok: Option<f64>,
    #[serde(default)]
    cache_read_per_mtok: Option<f64>,
    #[serde(default)]
    cache_write_per_mtok: Option<f64>,
}

#[derive(Deserialize, Default)]
struct SupervisionGet {
    #[serde(default)]
    lane_id: Option<repomon_core::model::LaneId>,
}

#[derive(Deserialize)]
struct SupervisionSet {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    classes: Option<
        std::collections::BTreeMap<
            repomon_core::agent::supervision::DialogClass,
            repomon_core::agent::supervision::PolicyAction,
        >,
    >,
    #[serde(default)]
    nudge_text: Option<String>,
    #[serde(default)]
    stall_mins: Option<u32>,
    #[serde(default)]
    nudge_retries: Option<u32>,
    #[serde(default)]
    expect_work: Option<bool>,
}

#[derive(Deserialize, Default)]
struct SupervisionAudit {
    #[serde(default)]
    lane_id: Option<repomon_core::model::LaneId>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    before_id: Option<i64>,
    #[serde(default)]
    identity_token: Option<String>,
}

#[derive(Deserialize, Default)]
struct SupervisionStatus {
    #[serde(default)]
    identity_token: Option<String>,
}

#[derive(Deserialize)]
struct SupervisionNudge {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct PushDevice {
    device_token: String,
}
#[derive(Deserialize)]
struct RemotePair {
    name: String,
}
#[derive(Deserialize)]
struct RemoteRevoke {
    name: String,
}
#[derive(Deserialize)]
struct SessionRename {
    /// Identifies a managed session by win:<window> or accepts a transcript ID from compatibility
    /// callers.
    session_id: String,
    /// Transcript identity retained as an alias for managed sessions. Mirroring the mutation to
    /// both keys preserves old labels and lets a resumed transcript keep its name after the tmux
    /// window is gone.
    #[serde(default)]
    fallback_session_id: Option<String>,
    /// The new label; `None`/absent or empty clears it.
    #[serde(default)]
    label: Option<String>,
}
#[derive(Deserialize)]
struct AgentSetTabOrder {
    lane_id: repomon_core::model::LaneId,
    /// The lane's sessions in the desired tab order (managed window ids or transcript ids).
    ordered_ids: Vec<String>,
}
#[derive(Deserialize)]
struct AgentTranscript {
    lane_id: repomon_core::model::LaneId,
    /// Which session's transcript; `None` = the lane's most recent.
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default = "default_transcript_limit")]
    limit: usize,
}
fn default_transcript_limit() -> usize {
    50
}
#[derive(Deserialize)]
struct AgentAdopt {
    lane_id: repomon_core::model::LaneId,
    /// Resume this exact backend session; `None` resumes the most recent Claude session.
    #[serde(default)]
    session_id: Option<String>,
    /// Additive backend identity. Omitted retains the original Claude behavior.
    #[serde(default)]
    agent: Option<String>,
}
#[derive(Deserialize)]
struct AgentPin {
    lane_id: repomon_core::model::LaneId,
    pinned: bool,
}
#[derive(Deserialize)]
struct TerminalId {
    id: String,
}
#[derive(Deserialize)]
struct ViewportSet {
    lane_ids: Vec<repomon_core::model::LaneId>,
    /// Which agent window the focused lane's pane should stream (Tab cycling in Focus/Split);
    /// other viewport lanes stream their first slot.
    #[serde(default)]
    focus_lane: Option<repomon_core::model::LaneId>,
    #[serde(default)]
    focus_window: Option<String>,
    /// Managed agent windows visible concurrently and eligible to fit this connection's panes.
    /// Additive/default-empty for older clients that only claim their single focused window.
    #[serde(default)]
    fit_windows: Vec<String>,
    /// Plain-terminal windows (`term-{lane}-{n}`) visible as Grid tiles, streamed alongside
    /// the lane panes. Non-terminal names are ignored.
    #[serde(default)]
    windows: Vec<String>,
}
#[derive(Deserialize)]
struct LaneMerge {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    into: Option<String>,
}
#[derive(Deserialize)]
struct LaneDiffParams {
    lane_id: repomon_core::model::LaneId,
    #[serde(default)]
    include_patch: bool,
    #[serde(default = "default_max_patch_chars")]
    max_patch_chars: usize,
}
fn default_max_patch_chars() -> usize {
    8000
}
/// Server-side cap: even a caller-supplied `max_patch_chars` can't force an unbounded patch.
const MAX_PATCH_CHARS_CEILING: usize = 20_000;
#[derive(Deserialize)]
struct CommitShowParams {
    lane_id: repomon_core::model::LaneId,
    oid: String,
    #[serde(default = "default_max_patch_chars")]
    max_patch_chars: usize,
}
#[derive(Deserialize)]
struct FileList {
    lane_id: repomon_core::model::LaneId,
    /// Relative to the worktree root; omitted/`None` lists the root itself.
    #[serde(default)]
    path: Option<String>,
}
#[derive(Deserialize)]
struct FileRead {
    lane_id: repomon_core::model::LaneId,
    path: String,
}
#[derive(Deserialize)]
struct FileWrite {
    lane_id: repomon_core::model::LaneId,
    path: String,
    content: String,
    /// The mtime (ms) the editor last read for this file. Given, this write is rejected with
    /// `FILE_CONFLICT` unless the on-disk mtime still matches. Omitted = last-write-wins.
    #[serde(default)]
    expected_mtime_ms: Option<u64>,
}
#[derive(Deserialize)]
struct FileIndex {
    lane_id: repomon_core::model::LaneId,
}
#[derive(Deserialize)]
struct FileCreate {
    lane_id: repomon_core::model::LaneId,
    path: String,
    #[serde(default)]
    is_dir: bool,
}
#[derive(Deserialize)]
struct FileRename {
    lane_id: repomon_core::model::LaneId,
    from: String,
    to: String,
}
#[derive(Deserialize)]
struct FileDelete {
    lane_id: repomon_core::model::LaneId,
    path: String,
    #[serde(default)]
    recursive: bool,
}
#[derive(Deserialize)]
struct FileSearch {
    lane_id: repomon_core::model::LaneId,
    query: String,
    #[serde(default)]
    regex: bool,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    max_results: Option<u32>,
}
#[derive(Deserialize)]
struct Search {
    query: String,
    #[serde(default = "default_limit")]
    limit: usize,
}
fn default_limit() -> usize {
    50
}
#[derive(Deserialize)]
struct CommitRecent {
    #[serde(default)]
    lane_id: Option<repomon_core::model::LaneId>,
    #[serde(default)]
    repo_id: Option<RepoId>,
    #[serde(default = "default_recent_limit")]
    limit: usize,
}
fn default_recent_limit() -> usize {
    8
}
#[derive(Deserialize)]
struct TimelineParams {
    from_iso: String,
    to_iso: String,
    #[serde(default = "default_bucket")]
    bucket_secs: i64,
}
fn default_bucket() -> i64 {
    3600
}
#[derive(Deserialize)]
struct SessionsParams {
    from_iso: String,
    to_iso: String,
}
#[derive(Deserialize)]
struct Browse {
    #[serde(default)]
    path: Option<String>,
}
#[derive(Deserialize, Default)]
struct OrchestratorStart {
    /// Override the orchestrator agent - a Claude account (e.g. `claude-work`), a custom agent
    /// name, or `codex`; falls back to `orchestrator_agent` in config, then bare `claude`.
    /// Anything else (no MCP client → can't drive the fleet) is rejected with invalid_params.
    #[serde(default)]
    agent: Option<String>,
    /// Override the model (e.g. `opus`); falls back to `orchestrator_model` in config.
    #[serde(default)]
    model: Option<String>,
    /// How autonomous repomind is (passed to the MCP server as `REPOMON_MCP_AUTONOMY`).
    #[serde(default = "default_autonomy")]
    autonomy: String,
    /// Cap on how many agents repomind may run at once (`REPOMON_MCP_MAX_AGENTS`).
    #[serde(default)]
    max_agents: Option<usize>,
    /// An initial goal to seed the session with.
    #[serde(default)]
    prompt: Option<String>,
}
fn default_autonomy() -> String {
    "autonomous".to_string()
}
#[derive(Deserialize)]
struct OrchestratorInput {
    text: String,
    /// Press Enter after the text (default). `false` just inserts it.
    #[serde(default = "default_true")]
    enter: bool,
}
#[derive(Deserialize)]
struct OrchestratorKey {
    key: String,
    /// Send the key as literal text rather than a tmux key name.
    #[serde(default)]
    literal: bool,
}
#[derive(Deserialize)]
struct OrchestratorWatch {
    /// `true` while a client is viewing the orchestrator pane (gates `stream_orchestrator` so the
    /// daemon only captures the window while someone's watching).
    on: bool,
}
#[derive(Deserialize)]
struct OrchestratorResize {
    cols: u16,
    rows: u16,
}
#[derive(Deserialize)]
struct OrchestratorTranscript {
    /// How many recent transcript items to return.
    #[serde(default = "default_transcript_limit")]
    limit: usize,
}

fn resolved_named(address: &str, window: Option<String>) -> ResolvedAgentAddress {
    ResolvedAgentAddress {
        address: AgentAddress::new(address),
        lane_id: None,
        slot: None,
        window,
        session_id: None,
        agent_kind: None,
    }
}

fn resolved_lane(lane: &Lane, slot: usize) -> Result<ResolvedAgentAddress, RpcError> {
    if slot == 0 {
        return Err(RpcError::invalid_params("agent slot is 1-based"));
    }
    // Transcript summaries are activity-sorted, not slot-sorted. A managed address must follow
    // the durable window name or a recently stopped external summary can steal the slot.
    let session = lane
        .agent_sessions
        .iter()
        .find(|session| {
            session
                .tmux_window
                .as_deref()
                .and_then(TmuxRuntime::slot_of_window)
                == Some(slot)
        })
        // Windowless external sessions have no durable tmux suffix, so their displayed list
        // position is the only available slot. Never apply this fallback to a managed session:
        // after lane-N-k dies, activity ordering must not silently retarget /k to lane-N-j.
        .or_else(|| {
            lane.agent_sessions
                .get(slot - 1)
                .filter(|session| session.external && session.tmux_window.is_none())
        })
        .ok_or_else(|| {
            RpcError::invalid_params(format!("lane-{} has no agent slot {slot}", lane.id))
        })?;
    Ok(ResolvedAgentAddress {
        address: AgentAddress::new(format!("lane-{}/{}", lane.id, slot)),
        lane_id: Some(lane.id),
        slot: Some(slot as u32),
        window: session.tmux_window.clone(),
        session_id: session.session_id.clone(),
        agent_kind: Some(session.agent.as_str().into_owned()),
    })
}

async fn resolve_message_address(
    ctx: &Ctx,
    requested: &str,
) -> Result<ResolvedAgentAddress, RpcError> {
    let requested = requested.trim();
    if requested == "operator" {
        return Ok(resolved_named("operator", None));
    }
    if requested == "repomind" {
        let orchestrator = ctx.orchestrator.lock().await;
        return orchestrator
            .as_ref()
            .map(|session| resolved_named("repomind", Some(session.window.clone())))
            .ok_or_else(|| RpcError::invalid_params("repomind is not running"));
    }

    let lanes = lanes_with_agents(ctx).await?;
    resolve_agent_message_address(&lanes, requested)
}

fn resolve_agent_message_address(
    lanes: &[Lane],
    requested: &str,
) -> Result<ResolvedAgentAddress, RpcError> {
    if let Some(label) = requested.strip_prefix('@') {
        if label.is_empty() {
            return Err(RpcError::invalid_params("message label must not be empty"));
        }
        let mut matches = Vec::new();
        for lane in lanes {
            for (index, session) in lane.agent_sessions.iter().enumerate() {
                if session.custom_label.as_deref() == Some(label) {
                    matches.push((lane, index + 1));
                }
            }
        }
        return match matches.as_slice() {
            [] => Err(RpcError::invalid_params(format!(
                "no agent has the exact label @{label}"
            ))),
            [(lane, slot)] => resolved_lane(lane, *slot),
            _ => Err(RpcError::invalid_params(format!(
                "agent label @{label} is ambiguous"
            ))),
        };
    }

    let Some(rest) = requested.strip_prefix("lane-") else {
        return Err(RpcError::invalid_params(format!(
            "invalid fleet address {requested:?}"
        )));
    };
    let mut parts = rest.split('/');
    let lane_id: i64 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| RpcError::invalid_params("invalid lane address"))?;
    let slot = match parts.next() {
        Some(part) => part
            .parse::<usize>()
            .ok()
            .filter(|slot| *slot > 0)
            .ok_or_else(|| RpcError::invalid_params("agent slot is 1-based"))?,
        None => 1,
    };
    if parts.next().is_some() {
        return Err(RpcError::invalid_params("invalid lane address"));
    }
    let lane = lanes
        .iter()
        .find(|lane| lane.id == lane_id)
        .ok_or_else(|| RpcError::invalid_params(format!("no lane {lane_id}")))?;
    resolved_lane(lane, slot)
}

async fn message_sender(
    ctx: &Ctx,
    identity_token: Option<String>,
    source: Option<String>,
) -> Result<ResolvedAgentAddress, RpcError> {
    if let Some(token) = identity_token {
        return ctx
            .store
            .resolve_mcp_identity(token)
            .await
            .map_err(internal)?
            .ok_or_else(|| RpcError::invalid_params("invalid or revoked MCP identity"));
    }
    match source.as_deref() {
        None | Some("operator") => Ok(resolved_named("operator", None)),
        Some("repomind") => Ok(resolved_named(
            "repomind",
            Some(crate::repomind::primary_window_or_legacy(ctx).await),
        )),
        Some(_) => Err(RpcError::invalid_params("invalid message sender source")),
    }
}

fn message_event(message: &repomon_core::model::FleetMessage) -> Value {
    json!({
        "id": message.id,
        "lane_id": message.recipient.lane_id,
        "from": message.sender.address,
        "body": message.body,
        "message": message,
    })
}

fn announce_message_stored(ctx: &Ctx, message: &repomon_core::model::FleetMessage) {
    ctx.broadcast("event.message.stored", message_event(message));
    ctx.wake_mail_delivery();
}

/// Resizes the shared pane and emits its changed authoritative grid so all byte-stream renderers
/// interpret subsequent output at the correct width.
async fn resize_agent_grid(
    ctx: &Ctx,
    lane_id: repomon_core::model::LaneId,
    window: &str,
    cols: u16,
    rows: u16,
) -> Result<(), RpcError> {
    let backend = ctx.backend.clone();
    let resize_window = window.to_string();
    let before = tokio::task::spawn_blocking(move || {
        let before = backend.size_named(&resize_window);
        backend.resize_named(&resize_window, cols, rows)?;
        Ok::<_, repomon_core::Error>(before)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;

    if before != Some((cols, rows)) {
        ctx.broadcast(
            crate::pubsub::topic::AGENT_GRID,
            json!({
                "lane_id": lane_id,
                "window": window,
                "cols": cols,
                "rows": rows,
            }),
        );
    }
    Ok(())
}

/// Shared shape of the ledger's read RPCs: a named range, or `custom` with explicit bounds.
#[derive(Deserialize, Default)]
struct UsageWindowParams {
    #[serde(default)]
    range: repomon_core::usage_ledger::Range,
    #[serde(default)]
    since: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    until: Option<chrono::DateTime<chrono::Utc>>,
}

impl UsageWindowParams {
    fn window(&self) -> (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) {
        crate::usage_query::resolve_window(self.range, self.since, self.until, chrono::Utc::now())
    }
}

#[derive(Deserialize, Default)]
struct UsageSummaryParams {
    #[serde(flatten)]
    window: UsageWindowParams,
    #[serde(default)]
    group_by: repomon_core::usage_ledger::GroupBy,
}

#[derive(Deserialize, Default)]
struct UsageTimelineParams {
    #[serde(flatten)]
    window: UsageWindowParams,
    #[serde(default)]
    group_by: repomon_core::usage_ledger::GroupBy,
    #[serde(default)]
    bucket: repomon_core::usage_ledger::Bucket,
}

#[derive(Deserialize)]
struct LaneHeadlineParams {
    lane_id: repomon_core::model::LaneId,
}

#[derive(Deserialize, Default)]
struct UsageSessionsParams {
    #[serde(flatten)]
    window: UsageWindowParams,
    #[serde(default)]
    lane_id: Option<repomon_core::model::LaneId>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
struct UsageExportParams {
    #[serde(flatten)]
    window: UsageWindowParams,
    #[serde(default)]
    format: crate::usage_query::ExportFormat,
}

/// Dispatch a single request to its handler.
pub async fn dispatch(
    // The `Arc` (rather than a bare `&Ctx`) so a handler can hand an owned context to a
    // background task: the repomind boot announcement outlives the RPC that started it.
    ctx: &Arc<Ctx>,
    sess: &Arc<ConnSession>,
    method: &str,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    // Stamp interaction centrally for remote resize arbitration; agent.fit stamps only when it
    // applies a resize.
    if matches!(
        method,
        "agent.send_input"
            | "agent.signal"
            | "agent.key"
            | "agent.scroll"
            | "agent.answer"
            | "supervision.nudge"
    ) {
        *sess.last_interaction.lock().await = Some(std::time::Instant::now());
    }
    // The connection's role decides what it may call, before any handler runs.
    if method == "client.identify" {
        return crate::roles::identify(ctx, sess, params).await;
    }
    if let crate::roles::Gate::Respond(value) =
        crate::roles::gate(ctx, sess, method, params.as_ref()).await?
    {
        return Ok(value);
    }
    match method {
        "pending_approval.list" => crate::approvals::list(ctx, params),
        "pending_approval.get" => crate::approvals::get(ctx, params),
        "pending_approval.approve" => crate::approvals::approve(ctx, sess, params).await,
        "pending_approval.reject" => crate::approvals::reject(ctx, params),
        // `socket` ages out local watcher ownership before this acknowledgement so daemon
        // notifications resume during a full-screen attach.
        "watcher.park" => to_value(()),

        "repo.list" => to_value(ctx.registry.list().await.map_err(internal)?),
        "repo.add" => {
            let p: RepoAdd = parse(params)?;
            let repo = ctx
                .registry
                .add(std::path::Path::new(&p.path))
                .await
                .map_err(internal)?;
            // Start watching the new repo's tree at runtime (the watcher otherwise only knows the
            // repos present at startup).
            if let Some(w) = ctx.watcher.lock().await.as_mut() {
                let _ = w.watch_path(&repo.path);
            }
            // The new repo's lanes belong in the very next fleet read, not the one after the
            // cached overlay expires.
            ctx.invalidate_overlay().await;
            ctx.broadcast(crate::pubsub::topic::REPO_ADDED, json!({ "repo": repo }));

            let indexer = Indexer::new(ctx.store.clone(), ctx.registry.clone());
            let repo_for_index = repo.clone();
            tokio::spawn(async move {
                let _ = indexer.sync(&repo_for_index).await;
            });
            to_value(repo)
        }
        // Hiding leaves the repo registered, watched, and lane-bearing; only clients stop
        // showing it. Deliberately not `repo.remove`, which drops the registration outright.
        "repo.set_hidden" => {
            let p: RepoSetHidden = parse(params)?;
            ctx.registry
                .set_hidden(p.repo_id, p.hidden)
                .await
                .map_err(internal)?;
            ctx.broadcast(
                crate::pubsub::topic::REPO_CHANGED,
                json!({ "repo_id": p.repo_id, "hidden": p.hidden }),
            );
            Ok(Value::Null)
        }
        // A display-name override: the repo keeps its folder name on disk, but clients show
        // `label` instead. An empty string clears the override.
        "repo.rename" => {
            let p: RepoRename = parse(params)?;
            let label = (!p.label.trim().is_empty()).then(|| p.label.trim().to_string());
            let repo = ctx
                .registry
                .set_label(p.repo_id, label)
                .await
                .map_err(internal)?;
            ctx.broadcast(
                crate::pubsub::topic::REPO_CHANGED,
                json!({ "repo_id": p.repo_id, "label": repo.label }),
            );
            to_value(repo)
        }
        // Persist a manual ordering (used when `sort_mode` is `manual`). The full visible list is
        // sent so positions stay dense; repos omitted keep their previous position.
        "repo.reorder" => {
            let p: RepoReorder = parse(params)?;
            let repos = ctx
                .registry
                .reorder(p.ordered_ids)
                .await
                .map_err(internal)?;
            ctx.broadcast(
                crate::pubsub::topic::REPO_CHANGED,
                json!({ "reordered": true }),
            );
            to_value(repos)
        }
        "repo.remove" => {
            let p: RepoRemove = parse(params)?;
            // Stop watching the repo's tree before dropping it, so the file watcher isn't left
            // churning fsevents over a repo that's no longer registered.
            if let Ok(repo) = ctx.store.get_repo(p.repo_id).await {
                if let Some(w) = ctx.watcher.lock().await.as_mut() {
                    let _ = w.unwatch_path(&repo.path);
                }
            }
            ctx.registry.remove(p.repo_id).await.map_err(internal)?;
            ctx.invalidate_overlay().await;
            ctx.broadcast(
                crate::pubsub::topic::REPO_REMOVED,
                json!({ "repo_id": p.repo_id }),
            );
            Ok(Value::Null)
        }
        "repo.discover" => {
            let p: Discover = parse(params)?;
            let found = ctx
                .registry
                .discover(std::path::Path::new(&p.root), p.max_depth)
                .await
                .map_err(internal)?;
            let paths: Vec<String> = found
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            to_value(paths)
        }
        "repo.notes.get" => {
            let p: RepoNotesGet = parse(params)?;
            let repo = ctx
                .store
                .get_repo(p.repo_id)
                .await
                .map_err(|_| RpcError::invalid_params(format!("no repo {}", p.repo_id)))?;
            let all = ctx.registry.list().await.map_err(internal)?;

            let home = ctx.config.read().await.repomind_home();
            let repo_name = repo.name.clone();
            let (content, path) = tokio::task::spawn_blocking(move || {
                let path = crate::repomind::notes::notes_path(&home, &repo, &all);
                crate::repomind::notes::read(&home, &repo, &all).map(|c| (c, path))
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            to_value(json!({
                "repo_id": p.repo_id,
                "name": repo_name,
                "exists": content.is_some(),
                "content": content.unwrap_or_default(),
                "path": path.to_string_lossy(),
            }))
        }
        "repo.notes.set" => {
            let p: RepoNotesSet = parse(params)?;
            // Cap before any lookup: the error should name the limit, not depend on repo state.
            if p.content.len() > repomon_core::notes::MAX_NOTES_BYTES {
                return Err(RpcError::invalid_params(format!(
                    "notes are {} bytes; the cap is {} bytes",
                    p.content.len(),
                    repomon_core::notes::MAX_NOTES_BYTES
                )));
            }
            let repo = ctx
                .store
                .get_repo(p.repo_id)
                .await
                .map_err(|_| RpcError::invalid_params(format!("no repo {}", p.repo_id)))?;
            let all = ctx.registry.list().await.map_err(internal)?;
            let home = ctx.config.read().await.repomind_home();
            let repo_name = repo.name.clone();
            let content = p.content.clone();
            let for_rel = home.clone();
            let (old_bytes, path) = tokio::task::spawn_blocking(move || {
                let old = crate::repomind::notes::read(&home, &repo, &all)
                    .ok()
                    .flatten()
                    .map(|s| s.len());
                crate::repomind::notes::write(&home, &repo, &all, &content).map(|p| (old, p))
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            // The notes file is the daemon's own write, so it rides the next export commit.
            crate::repomind::export::request_files(
                ctx,
                "notes",
                vec![crate::repomind::notes::rel_path(&for_rel, &path)],
            )
            .await;
            tracing::info!(
                repo = %repo_name,
                repo_id = p.repo_id,
                old_bytes = old_bytes.unwrap_or(0),
                new_bytes = p.content.len(),
                path = %path.display(),
                conn = ?sess.kind,
                "repo notes replaced"
            );
            to_value(json!({
                "repo_id": p.repo_id,
                "bytes": p.content.len(),
                "path": path.to_string_lossy(),
            }))
        }

        "journal.append" => {
            let p: JournalAppend = parse(params)?;
            let id = ctx
                .store
                .append_journal(repomon_core::model::JournalEntry {
                    id: 0,
                    at: chrono::Utc::now(),
                    session: p.session,
                    action: p.action,
                    lane_id: p.lane_id,
                    repo: p.repo,
                    params: p.params,
                    outcome: p.outcome.unwrap_or_else(|| "ok".to_string()),
                    detail: p.detail,
                })
                .await
                .map_err(internal)?;
            crate::repomind::export::request(ctx).await;
            to_value(json!({ "id": id }))
        }
        "journal.query" => {
            let p: JournalQuery = parse(params)?;
            let limit = p.limit.unwrap_or(50).min(200);
            let entries = if let Some(q) = p.query {
                ctx.store.search_journal(q, limit).await
            } else if p.since_last_session {
                ctx.store.journal_since_prev_session(limit).await
            } else {
                ctx.store.recent_journal(limit).await
            }
            .map_err(internal)?;
            to_value(json!({ "entries": entries }))
        }

        "approval.record" => {
            use repomon_core::agent::approval;
            let p: ApprovalRecord = parse(params)?;
            if !matches!(p.verdict.as_str(), "approve" | "deny") {
                return Err(RpcError::invalid_params(
                    "verdict must be \"approve\" or \"deny\"",
                ));
            }
            let pattern = approval::command_pattern(&p.command);
            if pattern.is_empty() {
                return to_value(json!({
                    "pattern": Value::Null,
                    "approvals": 0,
                    "rule_exists": false,
                    "propose": false,
                }));
            }
            let approvals = ctx
                .store
                .record_approval_event(p.repo.clone(), pattern.clone(), p.verdict.clone())
                .await
                .map_err(internal)?;
            let rule_exists = ctx
                .store
                .has_approval_rule(p.repo.clone(), pattern.clone())
                .await
                .map_err(internal)?;
            let propose =
                approvals >= 3 && !rule_exists && !approval::is_always_escalate(&p.command);
            tracing::info!(
                repo = %p.repo,
                pattern = %pattern,
                verdict = %p.verdict,
                approvals,
                "approval verdict recorded"
            );
            to_value(json!({
                "pattern": pattern,
                "approvals": approvals,
                "rule_exists": rule_exists,
                "propose": propose,
            }))
        }
        "approval.allow" => {
            let p: ApprovalRuleRef = parse(params)?;
            ctx.store
                .add_approval_rule(p.repo.clone(), p.pattern.clone())
                .await
                .map_err(internal)?;
            tracing::info!(repo = %p.repo, pattern = %p.pattern, "approval rule confirmed");
            crate::repomind::export::request(ctx).await;
            Ok(Value::Null)
        }
        "approval.remove" => {
            let p: ApprovalRuleRef = parse(params)?;
            ctx.store
                .remove_approval_rule(p.repo.clone(), p.pattern.clone())
                .await
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            tracing::info!(repo = %p.repo, pattern = %p.pattern, "approval rule removed");
            crate::repomind::export::request(ctx).await;
            Ok(Value::Null)
        }
        "approval.list" => {
            let rules = ctx.store.list_approval_rules().await.map_err(internal)?;
            to_value(json!({ "rules": rules }))
        }

        "schedule.add" => {
            let p: ScheduleAdd = parse(params)?;
            let spec = repomon_core::schedule::parse_spec(&p.spec)
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            let prompt = p.prompt.trim().to_string();
            if prompt.is_empty() || prompt.len() > 2000 {
                return Err(RpcError::invalid_params(
                    "schedule prompt must be 1-2000 bytes",
                ));
            }
            // Headless standing runs drive `claude -p`; a non-Claude orchestrator can't run them.
            {
                let cfg = ctx.config.read().await;
                if matches!(
                    resolve_orchestrator_backend(&cfg.orchestrator_agent, &cfg.agents),
                    Ok(b) if b != crate::OrchestratorBackend::Claude
                ) {
                    return Err(RpcError::invalid_params(
                        "headless standing runs support the claude backend only; \
                         orchestrator_agent is set to a non-claude backend",
                    ));
                }
            }
            let max_actions = p.max_actions.unwrap_or(10).min(50);
            let sched = ctx
                .store
                .add_schedule(p.spec.clone(), prompt, max_actions)
                .await
                .map_err(internal)?;
            tracing::info!(id = sched.id, spec = %sched.spec, "schedule added");
            crate::repomind::export::request(ctx).await;
            let mut v = serde_json::to_value(&sched).map_err(internal)?;
            v["next_run"] = json!(spec.next_after(chrono::Local::now()).to_rfc3339());
            Ok(v)
        }
        "schedule.list" => {
            let scheds = ctx.store.list_schedules().await.map_err(internal)?;
            let now = chrono::Local::now();
            let rows: Vec<Value> = scheds
                .iter()
                .map(|s| {
                    let mut v = serde_json::to_value(s).unwrap_or_default();
                    if let Ok(spec) = repomon_core::schedule::parse_spec(&s.spec) {
                        v["next_run"] = json!(spec.next_after(now).to_rfc3339());
                    }
                    v
                })
                .collect();
            to_value(json!({ "schedules": rows }))
        }
        "schedule.remove" => {
            let p: ScheduleRemove = parse(params)?;
            ctx.store
                .remove_schedule(p.id)
                .await
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            tracing::info!(id = p.id, "schedule removed");
            crate::repomind::export::request(ctx).await;
            Ok(Value::Null)
        }

        "playbook.save" => {
            let p: PlaybookSave = parse(params)?;
            let name = p.name.trim();
            if name.is_empty()
                || name.len() > 64
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                return Err(RpcError::invalid_params(
                    "playbook name must be 1-64 chars of [A-Za-z0-9._-] (kebab-case works well)",
                ));
            }
            let cap = crate::repomind::playbooks::MAX_PLAYBOOK_BYTES;
            if p.content.len() > cap {
                return Err(RpcError::invalid_params(format!(
                    "playbook is {} bytes; the cap is {cap} bytes",
                    p.content.len()
                )));
            }
            // Save only drafts; publication requires approval to move the file into the live
            // directory.
            let home = ctx.config.read().await.repomind_home();
            let name = name.to_string();
            let content = p.content.clone();
            let for_rel = home.clone();
            let (book, path) = tokio::task::spawn_blocking(move || {
                let path = crate::repomind::playbooks::draft_path(&home, &name);
                crate::repomind::playbooks::save(&home, &name, &content).map(|b| (b, path))
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            tracing::info!(playbook = %book.name, status = %book.status, "playbook saved");
            crate::repomind::export::request_files(
                ctx,
                "playbooks",
                vec![crate::repomind::playbooks::rel_path(&for_rel, &path)],
            )
            .await;
            to_value(book)
        }
        "playbook.search" => {
            let p: PlaybookSearch = parse(params)?;
            let home = ctx.config.read().await.repomind_home();
            let limit = p.limit.unwrap_or(10).min(50);
            let books = tokio::task::spawn_blocking(move || {
                crate::repomind::playbooks::search(&home, &p.query, limit)
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            to_value(json!({ "playbooks": books }))
        }
        "playbook.list" => {
            let home = ctx.config.read().await.repomind_home();
            let books =
                tokio::task::spawn_blocking(move || crate::repomind::playbooks::list(&home))
                    .await
                    .map_err(internal)?
                    .map_err(internal)?;
            to_value(json!({ "playbooks": books }))
        }
        "playbook.approve" => {
            let p: PlaybookName = parse(params)?;
            let home = ctx.config.read().await.repomind_home();
            let name = p.name.clone();
            let for_rel = home.clone();
            let (book, paths) = tokio::task::spawn_blocking(move || {
                let moved = vec![
                    crate::repomind::playbooks::draft_path(&home, &name),
                    crate::repomind::playbooks::approved_path(&home, &name),
                ];
                crate::repomind::playbooks::approve(&home, &name).map(|b| (b, moved))
            })
            .await
            .map_err(internal)?
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            tracing::info!(playbook = %book.name, "playbook approved");
            crate::repomind::export::request_files(
                ctx,
                "playbooks",
                paths
                    .iter()
                    .map(|p| crate::repomind::playbooks::rel_path(&for_rel, p))
                    .collect(),
            )
            .await;
            to_value(book)
        }
        // Local-only, like every other playbook arm: the approval gate is the human's, and this
        // is the other half of it. A rejected draft is moved into `playbooks/rejected/`, never
        // deleted, so the text stays in the home's git history.
        "playbook.reject" => {
            let p: PlaybookName = parse(params)?;
            let home = ctx.config.read().await.repomind_home();
            let name = p.name.clone();
            let for_rel = home.clone();
            let (rejected, paths) = tokio::task::spawn_blocking(move || {
                let draft = crate::repomind::playbooks::draft_path(&home, &name);
                crate::repomind::playbooks::reject(&home, &name)
                    .map(|rejected| (rejected.clone(), vec![draft, rejected]))
            })
            .await
            .map_err(internal)?
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            tracing::info!(playbook = %p.name, "playbook draft rejected");
            let rel = crate::repomind::playbooks::rel_path(&for_rel, &rejected);
            crate::repomind::export::request_files(
                ctx,
                "playbooks",
                paths
                    .iter()
                    .map(|path| crate::repomind::playbooks::rel_path(&for_rel, path))
                    .collect(),
            )
            .await;
            to_value(json!({ "name": p.name, "path": rel, "status": "rejected" }))
        }
        "playbook.delete" => {
            let p: PlaybookName = parse(params)?;
            let home = ctx.config.read().await.repomind_home();
            let name = p.name.clone();
            let for_rel = home.clone();
            let paths = tokio::task::spawn_blocking(move || {
                let removed = vec![
                    crate::repomind::playbooks::draft_path(&home, &name),
                    crate::repomind::playbooks::approved_path(&home, &name),
                ];
                crate::repomind::playbooks::delete(&home, &name).map(|()| removed)
            })
            .await
            .map_err(internal)?
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            tracing::info!(playbook = %p.name, "playbook deleted");
            crate::repomind::export::request_files(
                ctx,
                "playbooks",
                paths
                    .iter()
                    .map(|p| crate::repomind::playbooks::rel_path(&for_rel, p))
                    .collect(),
            )
            .await;
            Ok(Value::Null)
        }

        "lane.list" => to_value(lanes_with_agents_prompt(ctx).await?),
        "lane.get" => {
            let p: LaneId = parse(params)?;
            // Scanning one lane costs the same as scanning the fleet, so share `lane.list`'s
            // coalesced snapshot. A lane newer than it falls back; `lane.create` invalidates.
            let fresh = lanes_with_agents_prompt(ctx)
                .await?
                .into_iter()
                .find(|lane| lane.id == p.lane_id);
            match fresh {
                Some(lane) => to_value(lane),
                None => {
                    let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
                    let mut one = vec![lane];
                    overlay_agents(ctx, &mut one).await;
                    to_value(one.into_iter().next().unwrap())
                }
            }
        }

        "message.send" => {
            let p: MessageSend = parse(params)?;
            let sender = message_sender(ctx, p.identity_token, p.source).await?;
            let refresh_hop_budget = ctx
                .config
                .read()
                .await
                .message_sender_refreshes_hops(sender.address.as_str());
            if let Some(single) = p.to.as_legacy_single() {
                let to = single.to_string();
                let recipient = resolve_message_address(ctx, &to).await?;
                let message = ctx
                    .store
                    .send_message_with_hop_budget_refresh(
                        AgentAddress::new(to),
                        sender,
                        recipient,
                        p.body,
                        p.reply_to,
                        refresh_hop_budget,
                    )
                    .await
                    .map_err(internal)?;
                announce_message_stored(ctx, &message);
                to_value(message)
            } else {
                // A list and/or a wildcard: fan out one `send_message` per resolved recipient,
                // reusing the same single-delivery machinery, and report a per-recipient result
                // instead of a bare `FleetMessage`.
                let lanes = if p.to.has_wildcard() {
                    lanes_with_agents(ctx).await?
                } else {
                    Vec::new()
                };
                let targets = expand_message_targets(&p.to, &lanes, &sender)?;
                let mut results = Vec::with_capacity(targets.len());
                let mut sent_count = 0usize;
                for target in targets {
                    match resolve_message_address(ctx, &target).await {
                        Ok(recipient) => {
                            match ctx
                                .store
                                .send_message_with_hop_budget_refresh(
                                    AgentAddress::new(target.clone()),
                                    sender.clone(),
                                    recipient,
                                    p.body.clone(),
                                    p.reply_to.clone(),
                                    refresh_hop_budget,
                                )
                                .await
                            {
                                Ok(message) => {
                                    announce_message_stored(ctx, &message);
                                    sent_count += 1;
                                    results.push(json!({
                                        "to": target,
                                        "status": "sent",
                                        "message_id": message.id,
                                        "thread_id": message.thread_id,
                                    }));
                                }
                                Err(error) => {
                                    results.push(json!({
                                        "to": target,
                                        "status": "delivery_error",
                                        "error": error.to_string(),
                                    }));
                                }
                            }
                        }
                        Err(error) => {
                            results.push(json!({
                                "to": target,
                                "status": "no_such_session",
                                "error": error.message,
                            }));
                        }
                    }
                }
                to_value(json!({
                    "recipient_count": results.len(),
                    "sent_count": sent_count,
                    "results": results,
                }))
            }
        }
        "message.inbox" => {
            let p: MessageInbox = parse(params)?;
            let recipient = message_sender(ctx, p.identity_token, p.source).await?;
            let page = ctx
                .store
                .list_messages(
                    Some(recipient.address),
                    None,
                    p.unread_only,
                    p.limit.unwrap_or(50),
                    p.before,
                    true,
                )
                .await
                .map_err(internal)?;
            to_value(page)
        }
        "message.mark_read" => {
            let p: MessageMarkRead = parse(params)?;
            let sender = message_sender(ctx, p.identity_token, p.source).await?;
            let current = ctx
                .store
                .get_message(p.id.clone())
                .await
                .map_err(internal)?;
            if current.recipient.address != sender.address {
                return Err(RpcError::invalid_params(
                    "message does not belong to this inbox",
                ));
            }
            to_value(ctx.store.mark_message_read(p.id).await.map_err(internal)?)
        }
        "message.list" => {
            let p: MessageList = parse(params)?;
            to_value(
                ctx.store
                    .list_messages(
                        None,
                        p.lane_id,
                        p.unread_only,
                        p.limit.unwrap_or(50),
                        p.before,
                        false,
                    )
                    .await
                    .map_err(internal)?,
            )
        }
        // LOCAL-ONLY: the remote bridge deliberately withholds both management methods. Force
        // send is a one-message policy override; delete permanently removes coordination data.
        "message.force_send" => {
            let p: MessageId = parse(params)?;
            let message = ctx.store.get_message(p.id).await.map_err(internal)?;
            let lanes = lanes_with_agents(ctx).await?;
            let delivered = crate::mail::force_deliver(ctx, &lanes, &message)
                .await
                .map_err(|error| RpcError::new(-32000, error))?;
            to_value(delivered)
        }
        "message.delete" => {
            let p: MessageId = parse(params)?;
            ctx.store.delete_message(p.id).await.map_err(internal)?;
            Ok(Value::Null)
        }
        "lane.create" => {
            let mut p: CreateLaneParams = parse(params)?;
            // Remote callers cannot choose host paths: `lane.create` derives the managed worktree
            // location because the bridge withholds filesystem browsing.
            if !sess.is_local() && p.path.take().is_some() {
                tracing::warn!(
                    "remote lane.create supplied a path; ignoring it (deriving template)"
                );
            }
            let lane = ctx.lanes.create(p).await.map_err(internal)?;
            // Seed the new worktree with the repo's extension config (best-effort; a failure only
            // means the lane starts with whatever git checked out).
            let repo_root = lane.repo.path.clone();
            let wt_path = lane.worktree.path.clone();
            tokio::task::spawn_blocking(move || {
                if let Err(e) = crate::ext::sync_worktree(&repo_root, &wt_path) {
                    tracing::debug!("lane.create ext seed skipped: {e}");
                }
            });
            ctx.broadcast(crate::pubsub::topic::LANE_CREATED, json!({ "lane": lane }));
            ctx.invalidate_overlay().await;
            to_value(lane)
        }
        "lane.delete" => {
            let p: LaneDelete = parse(params)?;
            ctx.lanes
                .delete(p.lane_id, p.also_delete_branch)
                .await
                .map_err(internal)?;
            let _ = ctx.store.delete_lane_policy(p.lane_id).await;
            crate::supervision::refresh(ctx).await;
            ctx.broadcast(
                crate::pubsub::topic::LANE_DELETED,
                json!({ "lane_id": p.lane_id }),
            );
            ctx.lane_watchers.lock().await.remove(&p.lane_id);
            ctx.invalidate_file_index(p.lane_id).await;
            ctx.invalidate_overlay().await;
            Ok(Value::Null)
        }
        "lane.focus" => {
            let p: LaneId = parse(params)?;
            let path = ctx.lanes.focus(p.lane_id).await.map_err(internal)?;
            Ok(json!({ "path": path.to_string_lossy() }))
        }
        "lane.merge" => {
            let p: LaneMerge = parse(params)?;
            let message = ctx.lanes.merge(p.lane_id, p.into).await.map_err(internal)?;
            Ok(json!({ "message": message }))
        }
        "lane.diff" => {
            let p: LaneDiffParams = parse(params)?;
            let max_patch_chars = p.max_patch_chars.min(MAX_PATCH_CHARS_CEILING);
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let repo_path = lane.repo.path.clone();
            let wt_path = lane.worktree.path.clone();
            let include_patch = p.include_patch;
            let (d, patch) = tokio::task::spawn_blocking(move || -> Result<_, RpcError> {
                // Base branch = the repo MAIN checkout's current branch, not the lane's.
                let repo = reader::open(&repo_path).map_err(internal)?;
                let hi = reader::head_info(&repo).map_err(internal)?;
                let base = hi.branch.ok_or_else(|| {
                    RpcError::internal(format!(
                        "repo's main checkout ({}) has no current branch to diff against \
                         (detached HEAD)",
                        repo_path.display()
                    ))
                })?;
                let d = diff::lane_diff(&wt_path, &base).map_err(internal)?;
                let patch = if include_patch {
                    Some(diff::diff_patch(&wt_path).map_err(internal)?)
                } else {
                    None
                };
                Ok((d, patch))
            })
            .await
            .map_err(internal)??;

            let mut result = json!({
                "base": d.base,
                "merge_base": d.merge_base,
                "commits": d.commits,
                "committed_stat": d.committed_stat,
                "uncommitted_stat": d.uncommitted_stat,
                // d.untracked, not lane.state.dirty.untracked: the cached scan can lag the
                // live stats computed above, and one lane.diff snapshot must be self-consistent.
                "untracked": d.untracked,
            });
            if d.commits_truncated {
                result["commits_truncated"] = json!(true);
            }
            if let Some(patch) = patch {
                let (capped, truncated) = cap_chars(&patch, max_patch_chars);
                result["patch"] = json!(capped);
                if truncated {
                    result["patch_truncated"] = json!(true);
                }
            }
            Ok(result)
        }
        // Keep `commit.show` local-only: a caller-selected oid exposes arbitrary repository
        // history, beyond the bridge's lane-scoped diff access.
        "commit.show" => {
            let p: CommitShowParams = parse(params)?;
            let max_patch_chars = p.max_patch_chars.min(MAX_PATCH_CHARS_CEILING);
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let wt_path = lane.worktree.path.clone();
            let oid = p.oid.clone();
            let mut show = tokio::task::spawn_blocking(move || diff::commit_show(&wt_path, &oid))
                .await
                .map_err(internal)?
                .map_err(internal)?;

            let (patch, patch_truncated) = cap_chars(&show.patch, max_patch_chars);
            show.patch = patch;
            show.patch_truncated = patch_truncated;
            to_value(show)
        }

        // Worktree file operations are local-only because they expose and modify the host
        // filesystem.
        "file.list" => {
            let p: FileList = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();
            let rel = p.path.unwrap_or_default();
            let Some(dir) = crate::files::worktree_path_allowed(&root, &rel) else {
                return Err(RpcError::invalid_params("path escapes the worktree root"));
            };
            tokio::task::spawn_blocking(move || crate::files::list_dir(&root, &dir))
                .await
                .map_err(internal)?
                .map_err(internal)
                .and_then(to_value)
        }
        "file.read" => {
            let p: FileRead = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();
            let Some(target) = crate::files::worktree_path_allowed(&root, &p.path) else {
                return Err(RpcError::invalid_params("path escapes the worktree root"));
            };
            tokio::task::spawn_blocking(move || crate::files::read_file(&target))
                .await
                .map_err(internal)?
                .map_err(file_read_error)
                .and_then(to_value)
        }
        "file.read_raw" => {
            let p: FileRead = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();
            let Some(target) = crate::files::worktree_path_allowed(&root, &p.path) else {
                return Err(RpcError::invalid_params("path escapes the worktree root"));
            };
            tokio::task::spawn_blocking(move || crate::files::read_file_raw(&target))
                .await
                .map_err(internal)?
                .map_err(file_read_error)
                .and_then(to_value)
        }
        "file.diff_base" => {
            let p: FileRead = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();
            let Some(_target) = crate::files::worktree_path_allowed(&root, &p.path) else {
                return Err(RpcError::invalid_params("path escapes the worktree root"));
            };
            let rel_path = p.path.clone();
            tokio::task::spawn_blocking(move || crate::files::diff_base(&root, &rel_path))
                .await
                .map_err(internal)?
                .map_err(file_read_error)
                .and_then(to_value)
        }
        "file.write" => {
            let p: FileWrite = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();
            let path = p.path.clone();
            let content = p.content.clone();
            let expected = p.expected_mtime_ms;
            let result = crate::disk_guard::run_blocking_in_folder(root.clone(), move || {
                let Some(target) = crate::files::worktree_path_allowed(&root, &path) else {
                    return Err(RpcError::invalid_params("path escapes the worktree root"));
                };
                crate::files::write_file(&target, &content, expected).map_err(file_write_error)
            })
            .await
            .map_err(internal)??;
            ctx.invalidate_file_index(p.lane_id).await;
            ctx.broadcast(
                "event.file.changed",
                json!({ "lane_id": p.lane_id, "path": p.path, "op": "modified" }),
            );
            to_value(result)
        }
        "file.index" => {
            let p: FileIndex = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();

            let (cached, generation) = {
                let indices = ctx.file_indices.lock().await;
                if let Some(entry) = indices.get(&p.lane_id) {
                    if entry.valid {
                        (
                            Some(repomon_core::model::FileIndexResult {
                                paths: entry.paths.clone(),
                                truncated: entry.truncated,
                                generation: entry.generation,
                            }),
                            entry.generation,
                        )
                    } else {
                        (None, entry.generation)
                    }
                } else {
                    (None, 0)
                }
            };

            if let Some(res) = cached {
                return to_value(res);
            }

            let (paths, truncated) =
                tokio::task::spawn_blocking(move || crate::files::index_worktree(&root))
                    .await
                    .map_err(internal)?
                    .map_err(internal)?;

            let mut indices = ctx.file_indices.lock().await;
            let entry = indices
                .entry(p.lane_id)
                .or_insert_with(|| crate::CachedIndex {
                    generation,
                    paths: Vec::new(),
                    truncated: false,
                    valid: false,
                });

            if entry.generation == generation {
                entry.paths = paths.clone();
                entry.truncated = truncated;
                entry.valid = true;
            }

            to_value(repomon_core::model::FileIndexResult {
                paths,
                truncated,
                generation: entry.generation,
            })
        }
        "file.create" => {
            let p: FileCreate = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();
            let res = crate::disk_guard::run_blocking_in_folder(root.clone(), move || {
                crate::files::create_file_or_dir(&root, &p.path, p.is_dir)
            })
            .await
            .map_err(internal)?
            .map_err(file_create_error)?;

            ctx.invalidate_file_index(p.lane_id).await;
            ctx.broadcast(
                "event.file.changed",
                json!({
                    "lane_id": p.lane_id,
                    "path": res.path,
                    "op": "created",
                }),
            );

            to_value(res)
        }
        "file.rename" => {
            let p: FileRename = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();
            let res = crate::disk_guard::run_blocking_in_folder(root.clone(), move || {
                crate::files::rename_path(&root, &p.from, &p.to)
            })
            .await
            .map_err(internal)?
            .map_err(file_rename_error)?;

            ctx.invalidate_file_index(p.lane_id).await;
            ctx.broadcast(
                "event.file.changed",
                json!({
                    "lane_id": p.lane_id,
                    "path": res.to,
                    "op": "renamed",
                    "from": res.from,
                }),
            );

            to_value(res)
        }
        "file.delete" => {
            let p: FileDelete = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();
            let res = crate::disk_guard::run_blocking_in_folder(root.clone(), move || {
                crate::files::delete_path(&root, &p.path, p.recursive)
            })
            .await
            .map_err(internal)?
            .map_err(file_delete_error)?;

            ctx.invalidate_file_index(p.lane_id).await;
            ctx.broadcast(
                "event.file.changed",
                json!({
                    "lane_id": p.lane_id,
                    "path": res.path,
                    "op": "removed",
                }),
            );

            to_value(res)
        }
        "file.search" => {
            let p: FileSearch = parse(params)?;
            let lane = ctx.lanes.get(p.lane_id).await.map_err(internal)?;
            let root = lane.worktree.path.clone();
            let max_results = p.max_results.unwrap_or(200) as usize;
            let query = p.query;
            let regex = p.regex;
            let case_sensitive = p.case_sensitive;
            let glob = p.glob;

            let file_list = {
                let indices = ctx.file_indices.lock().await;
                indices
                    .get(&p.lane_id)
                    .filter(|e| e.valid)
                    .map(|e| e.paths.clone())
            };

            let res = tokio::task::spawn_blocking(move || {
                let opts = crate::files::SearchOpts {
                    query: &query,
                    regex,
                    case_sensitive,
                    glob: glob.as_deref(),
                    max_results,
                };
                crate::files::search_worktree(&root, &opts, file_list)
            })
            .await
            .map_err(internal)?
            .map_err(|e| match e {
                crate::files::SearchError::InvalidQuery(err) => {
                    RpcError::invalid_params(format!("invalid query regex: {err}"))
                }
                crate::files::SearchError::InvalidGlob(err) => {
                    RpcError::invalid_params(format!("invalid glob: {err}"))
                }
                crate::files::SearchError::Io(err) => internal(err),
            })?;

            to_value(res)
        }

        "ext.list" => {
            let p: ExtList = parse(params)?;
            let account = p.account.clone().unwrap_or_else(|| "default".to_string());
            let repo_root = match p.scope {
                ExtScope::Global => None,
                ExtScope::Repo { repo_id } => {
                    Some(ctx.store.get_repo(repo_id).await.map_err(internal)?.path)
                }
            };
            let cli_version = match account.as_str() {
                "antigravity" => Some("antigravity".to_string()),
                "codex" => Some("codex".to_string()),
                "opencode" => Some("opencode".to_string()),
                "cursor" => Some("cursor".to_string()),
                _ => claude_cli().await.ok().map(|c| c.version.clone()),
            };
            let accounts = crate::ext::ext_accounts();
            let snap = tokio::task::spawn_blocking(move || {
                let mut snap =
                    crate::ext::scan_for_account(&account, repo_root.as_deref(), cli_version);
                snap.accounts = accounts;
                snap.account = account;
                snap
            })
            .await
            .map_err(internal)?;
            to_value(snap)
        }
        "plugin.enable" | "plugin.disable" => {
            let enabled = method == "plugin.enable";
            let p: PluginToggle = parse(params)?;
            let account = p.account.as_deref();
            match account {
                Some("opencode") => {
                    let repo_path = match &p.scope {
                        ExtScope::Repo { repo_id } => {
                            Some(ctx.store.get_repo(*repo_id).await.map_err(internal)?.path)
                        }
                        ExtScope::Global => None,
                    };
                    if enabled {
                        crate::ext::enable_opencode_plugin(&p.id, repo_path.as_deref())
                            .map_err(internal)?;
                    } else {
                        crate::ext::disable_opencode_plugin(&p.id, repo_path.as_deref())
                            .map_err(internal)?;
                    }
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                Some("antigravity") => {
                    let settings_path = match &p.scope {
                        ExtScope::Global => {
                            let dirs = directories::BaseDirs::new()
                                .ok_or_else(|| internal("no home directory"))?;
                            dirs.home_dir().join(".gemini/settings.json")
                        }
                        ExtScope::Repo { repo_id } => {
                            let repo = ctx.store.get_repo(*repo_id).await.map_err(internal)?;
                            repo.path.join(".gemini/settings.json")
                        }
                    };
                    let raw_name = p.id.split('@').next().unwrap_or(&p.id);
                    crate::ext::set_plugin_enabled(&settings_path, &p.id, Some(enabled))
                        .map_err(internal)?;
                    if raw_name != p.id {
                        let _ =
                            crate::ext::set_plugin_enabled(&settings_path, raw_name, Some(enabled));
                    }
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                Some("codex") => {
                    let settings_path = match &p.scope {
                        ExtScope::Global => {
                            let dirs = directories::BaseDirs::new()
                                .ok_or_else(|| internal("no home directory"))?;
                            dirs.home_dir().join(".codex/settings.json")
                        }
                        ExtScope::Repo { repo_id } => {
                            let repo = ctx.store.get_repo(*repo_id).await.map_err(internal)?;
                            repo.path.join(".codex/settings.json")
                        }
                    };
                    let raw_name = p.id.split('@').next().unwrap_or(&p.id);
                    crate::ext::set_plugin_enabled(&settings_path, &p.id, Some(enabled))
                        .map_err(internal)?;
                    if raw_name != p.id {
                        let _ =
                            crate::ext::set_plugin_enabled(&settings_path, raw_name, Some(enabled));
                    }
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                Some("cursor") => {
                    let settings_path = match &p.scope {
                        ExtScope::Global => {
                            let dirs = directories::BaseDirs::new()
                                .ok_or_else(|| internal("no home directory"))?;
                            dirs.home_dir().join(".cursor/settings.json")
                        }
                        ExtScope::Repo { repo_id } => {
                            let repo = ctx.store.get_repo(*repo_id).await.map_err(internal)?;
                            repo.path.join(".cursor/settings.json")
                        }
                    };
                    crate::ext::set_plugin_enabled(&settings_path, &p.id, Some(enabled))
                        .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                _ => {
                    let (settings, fanout_root) = match &p.scope {
                        ExtScope::Global => {
                            let home = crate::ext::claude_home_for(account).ok_or_else(|| {
                                internal("this account has no Claude config directory")
                            })?;
                            (home.join("settings.json"), None)
                        }
                        ExtScope::Repo { repo_id } => {
                            let repo = ctx.store.get_repo(*repo_id).await.map_err(internal)?;
                            (
                                repo.path.join(".claude/settings.local.json"),
                                Some(repo.path),
                            )
                        }
                    };
                    let id = p.id.clone();
                    let fanout = tokio::task::spawn_blocking(move || {
                        crate::ext::set_plugin_enabled(&settings, &id, Some(enabled))?;
                        Ok::<_, std::io::Error>(fanout_root.map(|root| crate::ext::fan_out(&root)))
                    })
                    .await
                    .map_err(internal)?
                    .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true, "fanout": fanout }))
                }
            }
        }
        "plugin.install" => {
            let p: PluginInstall = parse(params)?;
            let account = p.account.as_deref();
            let repo_path = match &p.scope {
                ExtScope::Repo { repo_id } => {
                    Some(ctx.store.get_repo(*repo_id).await.map_err(internal)?.path)
                }
                ExtScope::Global => None,
            };
            match account {
                Some("opencode") => {
                    crate::ext::add_opencode_plugin(&p.r#ref, repo_path.as_deref())
                        .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                Some("antigravity") => {
                    crate::ext::install_antigravity_plugin(&p.r#ref, repo_path.as_deref())
                        .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                Some("codex") => {
                    crate::ext::install_codex_plugin(&p.r#ref, repo_path.as_deref())
                        .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                Some("cursor") => {
                    crate::ext::install_cursor_extension(&p.r#ref, repo_path.as_deref())
                        .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                _ => {
                    let cli = claude_cli().await?;
                    let config_dir = crate::ext::account_config_dir(account);
                    let args: [String; 5] = [
                        "plugin".into(),
                        "install".into(),
                        p.r#ref.clone(),
                        "-s".into(),
                        "user".into(),
                    ];
                    let stdout = tokio::task::spawn_blocking(move || {
                        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                        cli.run_for(config_dir.as_deref(), &arg_refs)
                    })
                    .await
                    .map_err(internal)?
                    .map_err(cli_error)?;
                    // Repo-scope install also enables it there so "install to this repo" does what it says.
                    let fanout = match &p.scope {
                        ExtScope::Repo { repo_id } => {
                            let repo = ctx.store.get_repo(*repo_id).await.map_err(internal)?;
                            let settings = repo.path.join(".claude/settings.local.json");
                            let id = p.r#ref.clone();
                            let root = repo.path.clone();
                            let summary = tokio::task::spawn_blocking(move || {
                                crate::ext::set_plugin_enabled(&settings, &id, Some(true))?;
                                Ok::<_, std::io::Error>(crate::ext::fan_out(&root))
                            })
                            .await
                            .map_err(internal)?
                            .map_err(internal)?;
                            Some(summary)
                        }
                        ExtScope::Global => None,
                    };
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true, "stdout": stdout, "fanout": fanout }))
                }
            }
        }
        "plugin.remove" => {
            let p: PluginToggle = parse(params)?;
            let account = p.account.as_deref();
            let repo_path = match &p.scope {
                ExtScope::Repo { repo_id } => {
                    Some(ctx.store.get_repo(*repo_id).await.map_err(internal)?.path)
                }
                ExtScope::Global => None,
            };

            match account {
                Some("opencode") => {
                    crate::ext::remove_opencode_plugin(&p.id, repo_path.as_deref())
                        .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                Some("antigravity") => {
                    crate::ext::remove_antigravity_plugin(&p.id, repo_path.as_deref())
                        .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                Some("codex") => {
                    crate::ext::remove_codex_plugin(&p.id, repo_path.as_deref())
                        .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                Some("cursor") => {
                    crate::ext::remove_cursor_extension(&p.id, repo_path.as_deref())
                        .map_err(internal)?;
                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true }))
                }
                _ => {
                    let cli = claude_cli().await?;
                    let config_dir = crate::ext::account_config_dir(account);
                    let home = crate::ext::claude_home_for(account)
                        .ok_or_else(|| internal("this account has no Claude config directory"))?;
                    let id = p.id.clone();
                    let stdout = tokio::task::spawn_blocking(move || {
                        crate::ext::uninstall_claude_plugin(
                            &cli,
                            config_dir.as_deref(),
                            &home,
                            &id,
                            repo_path.as_deref(),
                        )
                    })
                    .await
                    .map_err(internal)?
                    .map_err(cli_error)?;

                    ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
                    Ok(json!({ "ok": true, "stdout": stdout }))
                }
            }
        }
        "plugin.update" => {
            let p: OptionalId = parse(params)?;
            let account = p.account.as_deref();
            match account {
                Some("opencode") => {
                    Ok(json!({ "ok": true, "stdout": "OpenCode plugins up to date" }))
                }
                Some("antigravity") => {
                    Ok(json!({ "ok": true, "stdout": "Antigravity plugins up to date" }))
                }
                Some("codex") => Ok(json!({ "ok": true, "stdout": "Codex plugins up to date" })),
                Some("cursor") => {
                    Ok(json!({ "ok": true, "stdout": "Cursor extensions are managed by Cursor" }))
                }
                _ => {
                    let mut args = vec!["plugin".into(), "update".into()];
                    if let Some(id) = p.id {
                        args.push(id)
                    }
                    run_cli_op(
                        ctx,
                        p.account.as_deref(),
                        args,
                        json!({ "scope": "global" }),
                    )
                    .await
                }
            }
        }
        "plugin.details" => {
            let p: IdOnly = parse(params)?;
            let account = p.account.as_deref();
            match account {
                Some("opencode") => {
                    let details = crate::ext::opencode_plugin_details(&p.id, None);
                    Ok(json!({ "text": details }))
                }
                Some("antigravity") => {
                    let details = crate::ext::antigravity_plugin_details(&p.id, None);
                    Ok(json!({ "text": details }))
                }
                Some("codex") => {
                    let details = crate::ext::codex_plugin_details(&p.id, None);
                    Ok(json!({ "text": details }))
                }
                Some("cursor") => {
                    let details = crate::ext::cursor_extension_details(&p.id, None);
                    Ok(json!({ "text": details }))
                }
                _ => {
                    let cli = claude_cli().await?;
                    let config_dir = crate::ext::account_config_dir(p.account.as_deref());
                    let text = tokio::task::spawn_blocking(move || {
                        cli.run_for(config_dir.as_deref(), &["plugin", "details", &p.id])
                    })
                    .await
                    .map_err(internal)?
                    .map_err(cli_error)?;
                    Ok(json!({ "text": text }))
                }
            }
        }
        "marketplace.add" => {
            let p: SourceOnly = parse(params)?;
            run_cli_op(
                ctx,
                p.account.as_deref(),
                vec![
                    "plugin".into(),
                    "marketplace".into(),
                    "add".into(),
                    p.source,
                ],
                json!({ "scope": "global" }),
            )
            .await
        }
        "marketplace.remove" => {
            let p: NameOnly = parse(params)?;
            run_cli_op(
                ctx,
                p.account.as_deref(),
                vec![
                    "plugin".into(),
                    "marketplace".into(),
                    "remove".into(),
                    p.name,
                ],
                json!({ "scope": "global" }),
            )
            .await
        }
        "marketplace.refresh" => {
            let p: OptionalName = parse(params)?;
            let mut args = vec!["plugin".into(), "marketplace".into(), "update".into()];
            if let Some(name) = p.name {
                args.push(name)
            }
            run_cli_op(
                ctx,
                p.account.as_deref(),
                args,
                json!({ "scope": "global" }),
            )
            .await
        }

        "skill.create" => {
            let p: SkillCreate = parse(params)?;
            let is_global = matches!(p.scope, ExtScope::Global);
            let repo = match &p.scope {
                ExtScope::Repo { repo_id } => {
                    Some(ctx.store.get_repo(*repo_id).await.map_err(internal)?)
                }
                ExtScope::Global => None,
            };
            let skills_dir = crate::ext::skills_dir_for(
                p.account.as_deref(),
                is_global,
                repo.as_ref().map(|r| r.path.as_path()),
            )
            .ok_or_else(|| internal("failed to resolve skills directory for account"))?;
            let fanout_root = repo.map(|r| r.path);
            let (name, description) = (p.name.clone(), p.description.clone());
            let path = tokio::task::spawn_blocking(move || {
                let path = crate::ext::scaffold_skill(&skills_dir, &name, description.as_deref())?;
                if let Some(root) = fanout_root {
                    crate::ext::fan_out(&root);
                }
                Ok::<_, std::io::Error>(path)
            })
            .await
            .map_err(internal)?
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
            Ok(json!({ "path": path }))
        }
        "skill.read" => {
            let p: SkillPath = parse(params)?;
            let roots = skill_roots(ctx).await?;
            if !crate::ext::skill_path_allowed(&p.path, &roots) {
                return Err(RpcError::invalid_params(
                    "path is outside managed skill directories",
                ));
            }
            let md = if p.path.ends_with("SKILL.md") {
                p.path.clone()
            } else {
                p.path.join("SKILL.md")
            };
            let content = tokio::fs::read_to_string(&md).await.map_err(internal)?;
            Ok(json!({ "content": content }))
        }
        "skill.write" => {
            let p: SkillWrite = parse(params)?;
            let roots = skill_roots(ctx).await?;
            if !crate::ext::skill_path_allowed(&p.path, &roots) {
                return Err(RpcError::invalid_params(
                    "path is outside managed skill directories",
                ));
            }
            let md = if p.path.ends_with("SKILL.md") {
                p.path.clone()
            } else {
                p.path.join("SKILL.md")
            };
            tokio::fs::write(&md, p.content).await.map_err(internal)?;
            // create/delete/toggle all fan a repo-scoped change out to every lane worktree; find
            // out whether this write landed under a registered repo's skills root so it does the
            // same, instead of leaving existing worktrees with a stale copy.
            let mut fanout_repo = None;
            if let Ok(resolved_md) = md.canonicalize() {
                for (repo_path, skills_root) in skill_repo_roots(ctx).await? {
                    if skills_root
                        .canonicalize()
                        .is_ok_and(|root| resolved_md.starts_with(&root))
                    {
                        fanout_repo = Some(repo_path);
                        break;
                    }
                }
            }
            let fanout = match fanout_repo {
                Some(repo_path) => Some(
                    tokio::task::spawn_blocking(move || crate::ext::fan_out(&repo_path))
                        .await
                        .map_err(internal)?,
                ),
                None => None,
            };
            ctx.broadcast("event.ext.changed", json!({ "scope": "global" }));
            Ok(json!({ "ok": true, "fanout": fanout }))
        }
        "skill.delete" => {
            let p: SkillDelete = parse(params)?;
            if !crate::ext::valid_skill_name(&p.name) {
                return Err(RpcError::invalid_params("invalid skill name"));
            }
            let is_global = matches!(p.scope, ExtScope::Global);
            let repo = match &p.scope {
                ExtScope::Repo { repo_id } => {
                    Some(ctx.store.get_repo(*repo_id).await.map_err(internal)?)
                }
                ExtScope::Global => None,
            };
            let fanout_root = repo.as_ref().map(|r| r.path.clone());
            let account = p.account.clone();
            let name = p.name.clone();
            let repo_path = repo.map(|r| r.path);
            let fanout = tokio::task::spawn_blocking(move || {
                crate::ext::delete_skill(
                    account.as_deref(),
                    is_global,
                    &name,
                    repo_path.as_deref(),
                )?;
                // sync_worktree prunes skills whose source dir is gone (see this task's ext.rs
                // change), so one fan-out both deletes the skill everywhere and re-syncs the
                // survivors.
                Ok::<_, std::io::Error>(fanout_root.map(|root| crate::ext::fan_out(&root)))
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            ctx.broadcast("event.ext.changed", ext_scope_json(&p.scope));
            Ok(json!({ "ok": true, "fanout": fanout }))
        }

        "commit.today" => {
            let range = today_range();
            to_value(commits_in_range(ctx, range, None).await?)
        }
        "commit.range" => {
            let p: CommitRange = parse(params)?;
            let from = parse_iso(&p.from_iso)?;
            let to = parse_iso(&p.to_iso)?;
            to_value(commits_in_range(ctx, TimeRange { from, to }, p.repo_ids).await?)
        }
        "commit.search" => {
            let p: Search = parse(params)?;
            to_value(
                ctx.store
                    .search_commits(p.query, p.limit)
                    .await
                    .map_err(internal)?,
            )
        }
        "commit.recent" => {
            let p: CommitRecent = parse(params)?;
            // A lane shows its worktree's branch history; otherwise the repo's main HEAD.
            let (path, repo_id) = if let Some(lid) = p.lane_id {
                let lane = ctx.lanes.get(lid).await.map_err(internal)?;
                (lane.worktree.path.clone(), lane.repo.id)
            } else if let Some(rid) = p.repo_id {
                let repo = ctx
                    .registry
                    .list()
                    .await
                    .map_err(internal)?
                    .into_iter()
                    .find(|r| r.id == rid)
                    .ok_or_else(|| RpcError::invalid_params(format!("no repo {rid}")))?;
                (repo.path.clone(), repo.id)
            } else {
                return Err(RpcError::invalid_params("lane_id or repo_id is required"));
            };
            let limit = p.limit;
            let commits = tokio::task::spawn_blocking(move || {
                reader::read_recent_commits(&path, repo_id, limit)
            })
            .await
            .map_err(internal)?
            .unwrap_or_default();
            to_value(commits)
        }

        "timeline" => {
            let p: TimelineParams = parse(params)?;
            let range = TimeRange {
                from: parse_iso(&p.from_iso)?,
                to: parse_iso(&p.to_iso)?,
            };
            let commits = ctx
                .store
                .commits_in_range(range, None)
                .await
                .map_err(internal)?;
            let names = repo_names(ctx).await;
            to_value(analytics::build_timeline(
                &commits,
                &names,
                range.from,
                range.to,
                p.bucket_secs,
            ))
        }
        "sessions" => {
            let p: SessionsParams = parse(params)?;
            let range = TimeRange {
                from: parse_iso(&p.from_iso)?,
                to: parse_iso(&p.to_iso)?,
            };
            let commits = ctx
                .store
                .commits_in_range(range, None)
                .await
                .map_err(internal)?;
            let names = repo_names(ctx).await;
            to_value(session::detect(&commits, &names))
        }

        "agent.detect" => {
            let cfg = ctx.config.read().await;
            let default = cfg.default_agent.clone();
            let is_default = |name: &str| default.as_deref() == Some(name);
            let choices: Vec<AgentChoice> = detect_all_agents(&cfg)
                .into_iter()
                .map(|a| AgentChoice {
                    default: is_default(&a.name),
                    detected: a.detected,
                    name: a.name,
                    command: a.command,
                    custom: a.custom,
                })
                .collect();
            to_value(choices)
        }
        "agent.add" => {
            let p: AgentAdd = parse(params)?;
            let name = p.name.trim().to_string();
            let command = p.command.trim().to_string();
            if name.is_empty() || command.is_empty() {
                return Err(RpcError::invalid_params("name and command are required"));
            }
            if is_builtin(&name) {
                return Err(RpcError::invalid_params(format!(
                    "'{name}' is a built-in agent name; pick a different name"
                )));
            }
            {
                let mut cfg = ctx.config.write().await;
                let prev = cfg.agents.insert(name.clone(), command.clone());
                if let Err(e) = cfg.save_to(&ctx.config_path) {
                    match prev {
                        Some(v) => {
                            cfg.agents.insert(name.clone(), v);
                        }
                        None => {
                            cfg.agents.remove(&name);
                        }
                    }
                    return Err(internal(e));
                }
            }
            ctx.broadcast(crate::pubsub::topic::AGENT_CHANGED, json!({ "name": name }));
            Ok(Value::Null)
        }
        "agent.remove" => {
            let p: AgentRemove = parse(params)?;
            if is_builtin(&p.name) {
                return Err(RpcError::invalid_params("cannot remove a built-in agent"));
            }
            {
                let mut cfg = ctx.config.write().await;
                let prev = match cfg.agents.remove(&p.name) {
                    Some(v) => v,
                    None => {
                        return Err(RpcError::invalid_params(format!(
                            "no custom agent named '{}'",
                            p.name
                        )));
                    }
                };
                let prev_default = cfg.default_agent.clone();
                if cfg.default_agent.as_deref() == Some(p.name.as_str()) {
                    cfg.default_agent = None;
                }
                if let Err(e) = cfg.save_to(&ctx.config_path) {
                    cfg.agents.insert(p.name.clone(), prev);
                    cfg.default_agent = prev_default;
                    return Err(internal(e));
                }
            }
            ctx.broadcast(
                crate::pubsub::topic::AGENT_CHANGED,
                json!({ "name": p.name }),
            );
            Ok(Value::Null)
        }
        "agent.set_default" => {
            let p: AgentSetDefault = parse(params)?;
            {
                let mut cfg = ctx.config.write().await;
                if let Some(name) = &p.name {
                    if !is_builtin(name) && !cfg.agents.contains_key(name) {
                        return Err(RpcError::invalid_params(format!("unknown agent '{name}'")));
                    }
                }
                let prev = cfg.default_agent.clone();
                cfg.default_agent = p.name.clone();
                if let Err(e) = cfg.save_to(&ctx.config_path) {
                    cfg.default_agent = prev;
                    return Err(internal(e));
                }
            }
            ctx.broadcast(
                crate::pubsub::topic::AGENT_CHANGED,
                json!({ "default": p.name }),
            );
            Ok(Value::Null)
        }
        "config.get" => {
            let cfg = ctx.config.read().await;
            Ok(config_json(&cfg))
        }
        "config.set" => {
            let p: ConfigSet = parse(params)?;
            if p.agent_views.as_ref().is_some_and(|views| {
                views
                    .values()
                    .any(|v| !matches!(v.as_str(), "terminal" | "conversation"))
            }) {
                return Err(RpcError::invalid_params(
                    "view must be terminal or conversation",
                ));
            }
            if p.agent_status_rows.as_ref().is_some_and(|kinds| {
                kinds.values().flatten().any(|row| {
                    !matches!(
                        row.as_str(),
                        "turn_started"
                            | "turn_finished"
                            | "turn_cost"
                            | "rate_limit"
                            | "usage_limit"
                    )
                })
            }) {
                return Err(RpcError::invalid_params("unknown conversation status kind"));
            }
            // Validate the entire rate patch before mutating any live configuration.
            if p.usage_price_override_upsert.is_some() && p.usage_price_override_reset.is_some() {
                return Err(RpcError::invalid_params(
                    "upsert and reset cannot be combined",
                ));
            }
            if let Some(u) = &p.usage_price_override_upsert {
                let rates = [
                    u.input_per_mtok,
                    u.output_per_mtok,
                    u.cache_read_per_mtok,
                    u.cache_write_per_mtok,
                ];
                if u.model.trim().is_empty() || u.model != u.model.trim() {
                    return Err(RpcError::invalid_params(
                        "model must be non-empty with no surrounding whitespace",
                    ));
                }
                if rates.iter().all(Option::is_none) {
                    return Err(RpcError::invalid_params("provide at least one rate"));
                }
                if rates.iter().flatten().any(|v| !v.is_finite() || *v < 0.0) {
                    return Err(RpcError::invalid_params(
                        "rates must be finite non-negative numbers",
                    ));
                }
            }
            let injection_policy_changed =
                p.message_inject_agents.is_some() || p.message_inject_operator.is_some();
            let usage_prices_changed = p.usage_price_override_upsert.is_some()
                || p.usage_price_override_reset.is_some()
                || p.usage_refresh_prices.is_some();
            {
                let mut cfg = ctx.config.write().await;
                let prev = cfg.clone();
                if let Some(a) = p.accent {
                    cfg.accent = Some(a);
                }
                if let Some(t) = p.theme {
                    cfg.theme = Some(t);
                }
                if let Some(b) = p.auto_continue {
                    cfg.auto_continue = b;
                }
                if let Some(m) = p.auto_continue_message {
                    cfg.auto_continue_message = m;
                }
                if let Some(b) = p.session_naming {
                    cfg.session_naming = b;
                }
                if let Some(b) = p.merge_needs_approval {
                    cfg.repomind.merge_needs_approval = b;
                }
                if let Some(d) = p.default_agent {
                    cfg.default_agent = Some(d);
                }
                if let Some(w) = p.worktree_template {
                    cfg.worktree_template = w;
                }
                if let Some(b) = p.spawn_prompt {
                    cfg.spawn_prompt = b;
                }
                if let Some(b) = p.notify_enabled {
                    cfg.notify_enabled = b;
                }
                if let Some(b) = p.notify_needs_you {
                    cfg.notify_needs_you = b;
                }
                if let Some(b) = p.notify_rate_limited {
                    cfg.notify_rate_limited = b;
                }
                if let Some(b) = p.notify_resumed {
                    cfg.notify_resumed = b;
                }
                if let Some(b) = p.notify_idle {
                    cfg.notify_idle = b;
                }
                if let Some(b) = p.notify_sound {
                    cfg.notify_sound = b;
                }
                if let Some(volume) = p.notify_sound_volume {
                    cfg.notify_sound_volume = volume.clamp(0.0, 1.0);
                }
                if let Some(b) = p.notify_sound_unfocused_only {
                    cfg.notify_sound_unfocused_only = b;
                }
                if let Some(b) = p.notify_sound_agent_needs_you {
                    cfg.notify_sound_agent_needs_you = b;
                }
                if let Some(b) = p.notify_sound_agent_finished {
                    cfg.notify_sound_agent_finished = b;
                }
                if let Some(b) = p.notify_sound_repomind_needs_you {
                    cfg.notify_sound_repomind_needs_you = b;
                }
                if let Some(b) = p.notify_sound_error_or_stall {
                    cfg.notify_sound_error_or_stall = b;
                }
                if let Some(b) = p.notify_sound_incoming_message {
                    cfg.notify_sound_incoming_message = b;
                }
                if let Some(b) = p.notify_sound_update_ready {
                    cfg.notify_sound_update_ready = b;
                }
                if let Some(b) = p.message_inject_agents {
                    cfg.message_inject_agents = b;
                }
                if let Some(b) = p.message_inject_operator {
                    cfg.message_inject_operator = b;
                }
                if let Some(mut senders) = p.message_hop_refresh_senders {
                    for sender in &mut senders {
                        *sender = sender.trim().to_string();
                    }
                    senders.retain(|sender| !sender.is_empty());
                    senders.sort();
                    senders.dedup();
                    cfg.message_hop_refresh_senders = senders;
                }
                if let Some(b) = p.notify_show_why {
                    cfg.notify_show_why = b;
                }
                if let Some(b) = p.notify_coalesce {
                    cfg.notify_coalesce = b;
                }
                if let Some(b) = p.notify_click_focus {
                    cfg.notify_click_focus = b;
                }
                if let Some(b) = p.notify_desktop_fallback {
                    cfg.notify_desktop_fallback = b;
                }
                if let Some(b) = p.notify_subagents {
                    cfg.notify_subagents = b;
                }
                if let Some(b) = p.usage_probe {
                    cfg.usage_probe = b;
                }
                if let Some(b) = p.expand_agents {
                    cfg.expand_agents = b;
                }
                if let Some(b) = p.sort_repos_by_activity {
                    cfg.sort_repos_by_activity = b;
                }
                // Synchronize the boolean fallback so clients that read only that field see the
                // explicit sort mode.
                if let Some(mode) = p.sort_mode {
                    match mode.as_str() {
                        "default" | "activity" | "manual" => {
                            let parsed: repomon_core::config::SortMode =
                                serde_json::from_value(json!(mode)).map_err(internal)?;
                            cfg.sort_mode = Some(parsed);
                            cfg.sort_repos_by_activity =
                                parsed == repomon_core::config::SortMode::Activity;
                        }
                        other => return Err(internal(format!("unknown sort_mode {other:?}"))),
                    }
                }
                if let Some(mode) = p.tab_sort_mode {
                    match mode.as_str() {
                        "activity" | "manual" => {
                            let parsed: repomon_core::config::TabSortMode =
                                serde_json::from_value(json!(mode)).map_err(internal)?;
                            cfg.tab_sort_mode = Some(parsed);
                        }
                        other => return Err(internal(format!("unknown tab_sort_mode {other:?}"))),
                    }
                }
                if let Some(enabled) = p.remote_enabled {
                    cfg.remote.enabled = enabled;
                }
                if let Some(bind) = p.remote_bind {
                    cfg.remote.bind = (!bind.is_empty()).then_some(bind);
                }
                if let Some(b) = p.embedded_pty {
                    cfg.embedded_pty = b;
                }
                // An empty string clears the override (back to bare `claude` / the model default),
                // so the Settings view can cycle to a "default" entry.
                if let Some(a) = p.orchestrator_agent {
                    cfg.orchestrator_agent = (!a.is_empty()).then_some(a);
                }
                if let Some(m) = p.orchestrator_model {
                    cfg.orchestrator_model = (!m.is_empty()).then_some(m);
                }
                if let Some(rows) = p.agent_status_rows {
                    cfg.agent_status_rows = rows;
                }
                if let Some(views) = p.agent_views {
                    cfg.agent_views = views;
                }
                if let Some(icons) = p.agent_icons {
                    cfg.agent_icons = icons;
                }
                let had_supervision = p.supervision.is_some();
                if let Some(s) = p.supervision {
                    cfg.supervision = s;
                }
                if let Some(b) = p.usage_enabled {
                    cfg.usage.enabled = b;
                }
                if let Some(b) = p.usage_refresh_prices {
                    cfg.usage.refresh_prices = b;
                }
                if let Some(u) = p.usage_price_override_upsert {
                    let entry = cfg.usage.price_overrides.entry(u.model).or_default();
                    if let Some(v) = u.input_per_mtok {
                        entry.input_per_mtok = Some(v);
                    }
                    if let Some(v) = u.output_per_mtok {
                        entry.output_per_mtok = Some(v);
                    }
                    if let Some(v) = u.cache_read_per_mtok {
                        entry.cache_read_per_mtok = Some(v);
                    }
                    if let Some(v) = u.cache_write_per_mtok {
                        entry.cache_write_per_mtok = Some(v);
                    }
                }
                if let Some(model) = p.usage_price_override_reset {
                    cfg.usage.price_overrides.remove(&model);
                }
                if let Err(e) = cfg.save_to(&ctx.config_path) {
                    *cfg = prev;
                    return Err(internal(e));
                }
                if had_supervision {
                    drop(cfg);
                    crate::supervision::refresh(ctx).await;
                }
            }
            if injection_policy_changed {
                ctx.wake_mail_delivery();
            }
            if usage_prices_changed {
                ctx.transcript_cache.prices_changed();
                // Cost is computed at query time from the config's overrides, never stored, so a
                // correction re-prices history the moment a live Usage view re-reads it.
                ctx.broadcast(crate::pubsub::topic::USAGE_CHANGED, json!({}));
            }
            let cfg = ctx.config.read().await;
            let value = config_json(&cfg);
            ctx.broadcast("event.config.changed", value.clone());
            Ok(value)
        }
        "agent.spawn" => {
            let p: AgentSpawn = parse(params)?;
            // Spawning into the controller lane makes a controller: the full fleet catalog, a cap
            // of its own, and only the operator or another controller may ask for one.
            let is_controller =
                ctx.store.controller_lane().await.map_err(internal)? == Some(p.lane_id);
            if is_controller {
                // Starting the orchestrator is local-only, and a controller is the orchestrator by
                // another name: the full fleet catalog, in autonomous mode.
                if matches!(sess.kind, crate::conn::ConnKind::Remote { .. }) {
                    return Err(RpcError::invalid_params(
                        "a controller can only be started from the computer running Repomon",
                    ));
                }
                let caller_lane = match &p.identity_token {
                    Some(token) => Some(
                        ctx.store
                            .resolve_mcp_identity(token.clone())
                            .await
                            .map_err(internal)?
                            .ok_or_else(|| {
                                RpcError::invalid_params("invalid or revoked MCP identity")
                            })?
                            .lane_id
                            .unwrap_or(p.lane_id),
                    ),
                    None => None,
                };
                if let Some(refusal) = controller_spawn_identity_refusal(caller_lane, p.lane_id) {
                    return Err(RpcError::invalid_params(refusal));
                }
                let max = ctx.config.read().await.repomind.max_controllers;
                let backend = ctx.backend.clone();
                let lane = p.lane_id;
                // A listing that failed is not zero controllers. Counting it as zero would wave
                // a spawn past the cap exactly when the machine is too busy to answer.
                let running = tokio::task::spawn_blocking(move || {
                    backend.list_windows().map(|windows| {
                        repomon_core::TmuxRuntime::lane_windows_in(&windows, lane).len()
                    })
                })
                .await
                .map_err(internal)?
                .map_err(|error| {
                    internal(format!(
                        "cannot count running controllers, so the cap cannot be checked: {error}"
                    ))
                })?;
                if let Some(refusal) = controller_cap_refusal(running, max) {
                    return Err(RpcError::invalid_params(refusal));
                }
            }
            // A controller reads the fleet's memory before it does anything, so the boot document
            // is reassembled for this exact spawn. A home that cannot be written is logged and
            // skipped: a controller with no boot context is still better than a failed spawn.
            let boot = if is_controller {
                match crate::repomind::boot::regenerate(ctx).await {
                    Ok(run) => Some(run.path),
                    Err(error) => {
                        tracing::warn!("repomind boot context unavailable: {error}");
                        None
                    }
                }
            } else {
                None
            };
            let path = ctx.lanes.focus(p.lane_id).await.map_err(internal)?;
            // Prefer configured commands, then discovered account variants; infer the underlying
            // kind so wrappers receive the correct flag dialect.
            let (command, kind) = {
                let cfg = ctx.config.read().await;
                if let Some(c) = cfg.agents.get(&p.agent) {
                    let kind = kind_from_command(c);
                    (c.clone(), kind)
                } else if let Some((_, cmd)) = agent::claude::agent_variants()
                    .into_iter()
                    .find(|(n, _)| n == &p.agent)
                {
                    (cmd, AgentKind::ClaudeCode)
                } else {
                    match AgentKind::from_kind_str(&p.agent) {
                        AgentKind::Other(name) => {
                            let command =
                                unregistered_agent_command(&name, &sess.kind, &sess.role())?
                                    .to_string();
                            (command, AgentKind::Other(name))
                        }
                        k => (k.command().to_string(), k),
                    }
                }
            };
            // Apply backend-specific launch options without changing the command when no options
            // are requested.
            let plan = apply_launch_options(
                command,
                &kind,
                p.effort.as_deref(),
                p.mode.as_deref(),
                p.model.as_deref(),
            );
            let task = p
                .task
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            let naming_prompt = task.clone();
            let _spawn_guard = ctx.spawn_lock.lock().await;
            let backend = ctx.backend.clone();
            let lane_for_allocation = p.lane_id;
            let (expected_window, slot) = tokio::task::spawn_blocking(move || {
                next_agent_window(backend.as_ref(), lane_for_allocation)
            })
            .await
            .map_err(internal)??;
            let existing_process_fingerprint = {
                let backend = ctx.backend.clone();
                let window = expected_window.clone();
                tokio::task::spawn_blocking(move || backend.window_process_fingerprint(&window))
                    .await
                    .map_err(internal)?
                    .map_err(internal)?
            };
            let identity = ResolvedAgentAddress {
                address: AgentAddress::new(format!("lane-{}/{}", p.lane_id, slot)),
                lane_id: Some(p.lane_id),
                slot: Some(slot),
                window: Some(expected_window.clone()),
                session_id: None,
                agent_kind: Some(kind.as_str().into_owned()),
            };
            let identity_token = ctx
                .store
                .create_mcp_identity(identity, existing_process_fingerprint)
                .await
                .map_err(internal)?;
            let token_for_fingerprint = identity_token.clone();
            // A controller's bridge also gets the credential that makes the daemon serve it as
            // the controller. Every other lane gets the variable set empty, so nothing inherited
            // from the daemon's own environment can stand in for one.
            let controller_token = if is_controller {
                match ctx
                    .store
                    .create_controller_credential(
                        Some(p.lane_id),
                        None,
                        crate::roles::DEFAULT_CONTROLLER_MAX_ACTIONS,
                        false,
                    )
                    .await
                {
                    Ok(token) => token,
                    Err(error) => {
                        let _ = ctx
                            .store
                            .revoke_mcp_identity_for_window(expected_window.clone())
                            .await;
                        return Err(internal(error));
                    }
                }
            } else {
                String::new()
            };
            let controller_token_for_bind = controller_token.clone();
            let socket = {
                let config = ctx.config.read().await;
                repomon_core::config::socket_path(&config)
            };
            let command = if matches!(kind, AgentKind::ClaudeCode | AgentKind::Codex) {
                let mcp_config = match write_agent_mcp_config(&expected_window) {
                    Ok(path) => path,
                    Err(error) => {
                        let _ = ctx
                            .store
                            .revoke_mcp_identity_for_window(expected_window.clone())
                            .await;
                        if !controller_token_for_bind.is_empty() {
                            let _ = ctx
                                .store
                                .revoke_controller_credential(controller_token_for_bind)
                                .await;
                        }
                        return Err(internal(error));
                    }
                };
                attach_agent_mcp(plan.command, &kind, &mcp_config)
            } else {
                plan.command
            };
            let command = match boot.as_deref() {
                Some(boot) => attach_boot_context(command, &kind, boot),
                None => command,
            };
            let mut spec = agent_spawn_spec(command, path, &kind);
            // A controller gets the full catalog; every other lane gets the restricted worker one.
            let mcp_mode = if is_controller {
                repomon_mcp::MCP_MODE_ORCHESTRATOR
            } else {
                repomon_mcp::MCP_MODE_AGENT
            };
            spec.env.extend([
                (
                    "REPOMON_MCP_SOCKET".into(),
                    socket.to_string_lossy().into_owned(),
                ),
                ("REPOMON_MCP_MODE".into(), mcp_mode.into()),
                ("REPOMON_MCP_IDENTITY_TOKEN".into(), identity_token),
                (crate::roles::CONTROLLER_TOKEN_ENV.into(), controller_token),
            ]);
            if let Err(error) = configure_backend_mcp(&kind, &mut spec, boot.as_deref()) {
                remove_agent_mcp_config(&expected_window);
                let _ = ctx
                    .store
                    .revoke_mcp_identity_for_window(expected_window.clone())
                    .await;
                if !controller_token_for_bind.is_empty() {
                    let _ = ctx
                        .store
                        .revoke_controller_credential(controller_token_for_bind)
                        .await;
                }
                return Err(internal(error));
            }
            let inject = plan.effort_inject;
            spec = crate::spawn_input::task_spec(spec, &kind, task.as_deref());
            let tmux = ctx.backend.clone();
            let lane = p.lane_id;
            let kind_str = kind.as_str().into_owned();
            let delivery_kind = kind.clone();
            let cleanup_spec = spec.clone();
            let spawned = match tokio::task::spawn_blocking(
                move || -> repomon_core::Result<(String, Vec<String>)> {
                    let window = tmux.spawn_for_launch(lane, &spec)?;
                    let _ = tmux.set_window_agent_kind(&window, &kind_str);
                    let result = crate::spawn_input::finish(
                        tmux.as_ref(),
                        &window,
                        &delivery_kind,
                        task.as_deref(),
                        inject.as_deref(),
                    );
                    let warnings = match result {
                        Ok(warnings) => warnings,
                        Err(error) => {
                            // The launch check failed, which on a starved machine may only mean
                            // a probe timed out. Ask once more, and tear the window down (and,
                            // below, revoke its identity) only when it is confirmed dead.
                            let recheck = tmux.window_is_alive(&window);
                            match after_failed_launch_check(&recheck) {
                                FailedLaunch::TearDown => {
                                    if let Err(cleanup) = tmux.kill_named(&window) {
                                        tracing::warn!(%window, %cleanup, "failed launch cleanup failed");
                                    }
                                    return Err(error);
                                }
                                FailedLaunch::Keep => {
                                    // The check may have stopped before releasing the
                                    // startup-only output retention. Left on, the window would
                                    // outlive its agent and keep reading as a live one.
                                    if let Err(release) = tmux.finish_launch(&window) {
                                        tracing::warn!(%window, %release, "could not release launch retention");
                                    }
                                    tracing::warn!(
                                        %window,
                                        %error,
                                        recheck = ?recheck.as_ref().map_err(ToString::to_string),
                                        "launch check failed but the window is not confirmed dead; keeping it"
                                    );
                                    vec![format!(
                                        "Agent started, but its launch could not be verified: {error} Inspect the agent before relying on it."
                                    )]
                                }
                            }
                        }
                    };
                    Ok((window, warnings))
                },
            )
            .await
            {
                Ok(res) => res,
                Err(error) => {
                    repomon_core::agent::tmux::cleanup_secret_env_for_spec(&cleanup_spec);
                    remove_agent_mcp_config(&expected_window);
                    let _ = ctx
                        .store
                        .revoke_mcp_identity_for_window(expected_window.clone())
                        .await;
                    if !controller_token_for_bind.is_empty() {
                        let _ = ctx
                            .store
                            .revoke_controller_credential(controller_token_for_bind)
                            .await;
                    }
                    return Err(internal(error));
                }
            };
            let (window, spawn_warnings) = match spawned {
                Ok((window, warnings)) if window == expected_window => (window, warnings),
                Ok((window, _)) => {
                    repomon_core::agent::tmux::cleanup_secret_env_for_spec(&cleanup_spec);
                    remove_agent_mcp_config(&expected_window);
                    let _ = ctx
                        .store
                        .revoke_mcp_identity_for_window(expected_window.clone())
                        .await;
                    if !controller_token_for_bind.is_empty() {
                        let _ = ctx
                            .store
                            .revoke_controller_credential(controller_token_for_bind)
                            .await;
                    }
                    // The agent came up under a name its identity and bridge config were not
                    // written for. Left running it would be live but untracked.
                    crate::reap::kill_and_forget(ctx, &window).await;
                    return Err(internal(format!(
                        "spawn allocated {window}, expected {expected_window}"
                    )));
                }
                Err(error) => {
                    repomon_core::agent::tmux::cleanup_secret_env_for_spec(&cleanup_spec);
                    remove_agent_mcp_config(&expected_window);
                    tracing::error!(lane_id = p.lane_id, agent = %p.agent, window = %expected_window, %error, "agent.spawn failed");
                    let _ = ctx
                        .store
                        .revoke_mcp_identity_for_window(expected_window.clone())
                        .await;
                    if !controller_token_for_bind.is_empty() {
                        let _ = ctx
                            .store
                            .revoke_controller_credential(controller_token_for_bind)
                            .await;
                    }
                    return Err(internal(error));
                }
            };
            if !controller_token_for_bind.is_empty() {
                if let Err(error) = ctx
                    .store
                    .set_controller_credential_window(
                        controller_token_for_bind.clone(),
                        window.clone(),
                    )
                    .await
                {
                    tracing::warn!(
                        %window,
                        %error,
                        "could not bind the controller credential to its window; rolling back spawn"
                    );
                    let _ = ctx
                        .store
                        .revoke_controller_credential(controller_token_for_bind)
                        .await;
                    let _ = ctx
                        .store
                        .revoke_mcp_identity_for_window(window.clone())
                        .await;
                    remove_agent_mcp_config(&expected_window);
                    repomon_core::agent::tmux::cleanup_secret_env_for_spec(&cleanup_spec);
                    crate::reap::kill_and_forget(ctx, &window).await;
                    return Err(internal(error));
                }
            }
            if let Ok(Some(fingerprint)) = tokio::task::spawn_blocking({
                let backend = ctx.backend.clone();
                let window = window.clone();
                move || backend.window_process_fingerprint(&window)
            })
            .await
            .map_err(internal)?
            {
                ctx.store
                    .set_mcp_identity_process_fingerprint(token_for_fingerprint, fingerprint)
                    .await
                    .map_err(internal)?;
            }
            // Backends with no launch-time context mechanism are told where the boot document
            // is, once their composer is actually ready for a line.
            if boot.is_some()
                && crate::repomind::boot::delivery(&kind)
                    == crate::repomind::boot::Delivery::TypedLine
            {
                crate::repomind::boot::announce_typed_line(
                    ctx.clone(),
                    p.lane_id,
                    window.clone(),
                    Some(kind.as_str().into_owned()),
                );
            }
            let label_key = managed_session_key(&window);
            reset_managed_session_labels(ctx, &label_key).await;
            ctx.naming.forget(&label_key);
            if let Some(prompt) = naming_prompt {
                schedule_local_naming(ctx, label_key, prompt);
            }
            let _ = ctx
                .store
                .set_lane_tmux_window(p.lane_id, Some(window.clone()))
                .await;
            let _ = ctx
                .store
                .set_lane_agent_kind(p.lane_id, Some(p.agent.clone()))
                .await;
            ctx.broadcast(
                crate::pubsub::topic::AGENT_STATUS,
                json!({ "lane_id": p.lane_id, "status": "running" }),
            );
            ctx.invalidate_overlay().await;
            Ok(json!({
                "lane_id": p.lane_id,
                "window": window,
                "agent": p.agent,
                "role": is_controller.then_some(crate::repomind::CONTROLLER_ROLE),
                "spawn_warnings": spawn_warnings,
            }))
        }
        "agent.adopt" => {
            // Take over an agent running in another terminal and resume its exact backend session.
            // Omitting `agent` preserves the original Claude-only RPC behavior.
            let mut p: AgentAdopt = parse(params)?;
            let is_controller =
                ctx.store.controller_lane().await.map_err(internal)? == Some(p.lane_id);
            if is_controller && matches!(sess.kind, crate::conn::ConnKind::Remote { .. }) {
                return Err(RpcError::invalid_params(
                    "a controller can only be started or adopted from the computer running Repomon",
                ));
            }
            let backend = ctx.backend.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || backend.maintain_socket())
                .await
                .map_err(internal)?
            {
                ctx.broadcast(
                    "event.notification",
                    json!({
                        "id": format!("restore-blocked-{}", p.lane_id), "lane_id": p.lane_id,
                        "kind": "stalled", "attention": "none",
                        "title": "Agent restore blocked", "body": error.to_string(),
                    }),
                );
                return Err(internal(error));
            }
            let path = ctx.lanes.focus(p.lane_id).await.map_err(internal)?;
            let (default_agent, customs) = {
                let cfg = ctx.config.read().await;
                (cfg.default_agent.clone(), cfg.agents.clone())
            };
            // `command` is ultimately run via `sh -c` by tmux, so a session id that isn't a plain
            // transcript id (UUID / `[A-Za-z0-9_-]`) could inject shell. Reject it up front.
            if let Some(sid) = &p.session_id {
                if !valid_session_id(sid) {
                    return Err(RpcError::invalid_params("invalid session_id"));
                }
            }
            let kind = p
                .agent
                .as_deref()
                .map(AgentKind::from_kind_str)
                .unwrap_or(AgentKind::ClaudeCode);
            if p.session_id.is_none() {
                p.session_id = ctx
                    .store
                    .latest_lane_session(p.lane_id, kind.as_str().into_owned())
                    .await
                    .map_err(internal)?;
            }
            if p.session_id
                .as_deref()
                .is_some_and(|sid| !valid_session_id(sid))
            {
                return Err(RpcError::invalid_params("invalid stored session_id"));
            }
            let session_id = p.session_id.clone();
            let adopt_kind = kind.clone();
            // A custom agent is re-launched with the command it is registered under. The name
            // itself is only ever run for the local operator, and only as a plain program.
            let custom_program = match &kind {
                AgentKind::Other(name) => Some(match customs.get(name) {
                    Some(command) => command.clone(),
                    None => unregistered_agent_command(name, &sess.kind, &sess.role())?.to_string(),
                }),
                _ => None,
            };
            let mut spec = tokio::task::spawn_blocking(move || match adopt_kind {
                AgentKind::ClaudeCode => {
                    let (config_dir, resume) = match &session_id {
                        Some(sid) => (
                            agent::claude::config_base_for_session(&path, sid).flatten(),
                            vec!["--resume".to_string(), sid.clone()],
                        ),
                        None => (
                            agent::claude::summary_for(&path).and_then(|s| s.config_dir),
                            vec!["--continue".to_string()],
                        ),
                    };
                    SpawnSpec {
                        program: adopt_base_command(&default_agent, &customs, &config_dir),
                        args: resume,
                        cwd: path,
                        env: Vec::new(),
                    }
                }
                AgentKind::OpenCode => SpawnSpec {
                    program: "opencode".into(),
                    args: session_id
                        .map(|sid| vec!["--session".into(), sid])
                        .unwrap_or_else(|| vec!["--continue".into()]),
                    cwd: path,
                    env: Vec::new(),
                },
                AgentKind::Antigravity => SpawnSpec {
                    program: "agy".into(),
                    args: session_id
                        .map(|sid| vec!["--conversation".into(), sid])
                        .unwrap_or_else(|| vec!["--continue".into()]),
                    cwd: path,
                    env: Vec::new(),
                },
                AgentKind::Codex => SpawnSpec {
                    program: "codex".into(),
                    args: codex_resume_args(session_id),
                    cwd: path,
                    env: Vec::new(),
                },
                AgentKind::Hermes => hermes_adopt_spec(path, session_id),
                AgentKind::Cursor => SpawnSpec {
                    // cursor-agent has no session-resume flag; re-launch fresh in the worktree.
                    program: "cursor-agent".into(),
                    args: Vec::new(),
                    cwd: path,
                    env: Vec::new(),
                },
                AgentKind::Aider => SpawnSpec {
                    // Aider has no MCP support and no session-resume flag; re-launch fresh.
                    program: "aider".into(),
                    args: Vec::new(),
                    cwd: path,
                    env: Vec::new(),
                },
                AgentKind::Other(_) => {
                    // Custom agent: re-launch the configured command. No session-resume support.
                    SpawnSpec {
                        program: custom_program.unwrap_or_default(),
                        args: Vec::new(),
                        cwd: path,
                        env: Vec::new(),
                    }
                }
            })
            .await
            .map_err(internal)?;
            if spec.program.is_empty() {
                return Err(RpcError::invalid_params("agent backend cannot be adopted"));
            }
            let _spawn_guard = ctx.spawn_lock.lock().await;
            let backend = ctx.backend.clone();
            let lane_for_allocation = p.lane_id;
            let (expected_window, slot) = tokio::task::spawn_blocking(move || {
                next_agent_window(backend.as_ref(), lane_for_allocation)
            })
            .await
            .map_err(internal)??;
            let existing_process_fingerprint = {
                let backend = ctx.backend.clone();
                let window = expected_window.clone();
                tokio::task::spawn_blocking(move || backend.window_process_fingerprint(&window))
                    .await
                    .map_err(internal)?
                    .map_err(internal)?
            };
            let identity = ResolvedAgentAddress {
                address: AgentAddress::new(format!("lane-{}/{}", p.lane_id, slot)),
                lane_id: Some(p.lane_id),
                slot: Some(slot),
                window: Some(expected_window.clone()),
                session_id: p.session_id.clone(),
                agent_kind: Some(kind.as_str().into_owned()),
            };
            let token = ctx
                .store
                .create_mcp_identity(identity, existing_process_fingerprint)
                .await
                .map_err(internal)?;
            let token_for_fingerprint = token.clone();
            let socket = {
                let config = ctx.config.read().await;
                repomon_core::config::socket_path(&config)
            };
            if matches!(kind, AgentKind::ClaudeCode | AgentKind::Codex) {
                let mcp_config = write_agent_mcp_config(&expected_window).map_err(internal)?;
                spec.program = attach_agent_mcp(spec.program, &kind, &mcp_config);
            }
            spec.env.extend([
                (
                    "REPOMON_MCP_SOCKET".into(),
                    socket.to_string_lossy().into_owned(),
                ),
                ("REPOMON_MCP_MODE".into(), "agent".into()),
                ("REPOMON_MCP_IDENTITY_TOKEN".into(), token),
                (crate::roles::CONTROLLER_TOKEN_ENV.into(), String::new()),
            ]);
            // Adopt resumes a session that already has its own context; only a fresh spawn is
            // handed the boot document.
            configure_backend_mcp(&kind, &mut spec, None).map_err(internal)?;
            let tmux = ctx.backend.clone();
            let lane = p.lane_id;
            let kind_str = kind.as_str().into_owned();
            let spawned = tokio::task::spawn_blocking(move || -> repomon_core::Result<String> {
                let window = tmux.spawn(lane, &spec)?;
                let _ = tmux.set_window_agent_kind(&window, &kind_str);
                Ok(window)
            })
            .await
            .map_err(internal)?;
            let window = match spawned {
                Ok(window) if window == expected_window => window,
                Ok(window) => {
                    let _ = ctx
                        .store
                        .revoke_mcp_identity_for_window(expected_window.clone())
                        .await;
                    crate::reap::kill_and_forget(ctx, &window).await;
                    return Err(internal(format!(
                        "adopt allocated {window}, expected {expected_window}"
                    )));
                }
                Err(error) => {
                    let _ = ctx
                        .store
                        .revoke_mcp_identity_for_window(expected_window.clone())
                        .await;
                    return Err(internal(error));
                }
            };
            if let Ok(Some(fingerprint)) = tokio::task::spawn_blocking({
                let backend = ctx.backend.clone();
                let window = window.clone();
                move || backend.window_process_fingerprint(&window)
            })
            .await
            .map_err(internal)?
            {
                ctx.store
                    .set_mcp_identity_process_fingerprint(token_for_fingerprint, fingerprint)
                    .await
                    .map_err(internal)?;
            }
            reset_managed_session_labels(ctx, &managed_session_key(&window)).await;
            // Stamp an adopted session immediately because `--resume` may not update its transcript
            // until the first exchange, leaving recency-based discovery ambiguous.
            if let Some(sid) = p.session_id.clone() {
                ctx.known_managed_sessions.lock().await.insert(sid.clone());
                let tmux = ctx.backend.clone();
                let w = window.clone();
                let k = kind.as_str().into_owned();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = tmux.set_window_session(&w, &sid) {
                        tracing::warn!("failed to stamp adopted session on {w}: {e}");
                    }
                    if let Err(e) = tmux.set_window_agent_kind(&w, &k) {
                        tracing::warn!("failed to stamp adopted agent kind on {w}: {e}");
                    }
                })
                .await;
            }
            let _ = ctx
                .store
                .set_lane_tmux_window(p.lane_id, Some(window.clone()))
                .await;
            let _ = ctx
                .store
                .set_lane_agent_kind(p.lane_id, Some(kind.as_str().into_owned()))
                .await;
            ctx.broadcast(
                crate::pubsub::topic::AGENT_STATUS,
                json!({ "lane_id": p.lane_id, "status": "running" }),
            );
            ctx.invalidate_overlay().await;
            let body = match &p.session_id {
                Some(sid) => format!("Restored {} session {sid} in {window}", kind.as_str()),
                None => format!(
                    "Started {} in {window} using its continue behavior; no saved session id was available",
                    kind.as_str()
                ),
            };
            tracing::info!(lane_id = p.lane_id, %body, "agent restore completed");
            ctx.broadcast(
                "event.notification",
                json!({
                    "id": format!("restore-{window}-{}", chrono::Utc::now().timestamp_millis()),
                    "lane_id": p.lane_id, "session_id": p.session_id,
                    "kind": "resumed", "attention": "none",
                    "title": "Agent restored", "body": body,
                }),
            );
            Ok(json!({ "lane_id": p.lane_id, "window": window }))
        }
        // The agent's own up arrow recall, so the chat composer and the TUI walk one history.
        "agent.input_history" => {
            let p: AgentInputHistory = parse(params)?;
            let window = p
                .window
                .unwrap_or_else(|| TmuxRuntime::window_name(p.lane_id));
            if TmuxRuntime::parse_lane_window(&window).is_none_or(|(lane, _)| lane != p.lane_id) {
                return Err(RpcError::invalid_params(
                    "window does not belong to lane_id",
                ));
            }
            crate::input_history::history(ctx, p.lane_id, window, p.limit)
                .await
                .map_err(internal)
        }
        "agent.capture" => {
            let p: AgentCapture = parse(params)?;
            let opts = CaptureOpts {
                last_lines: p.lines,
            };
            let window = lane_window(p.lane_id, p.window)?;
            if p.include_state {
                // Retry captures crossed by raw PTY output so the repaint has an exact stream
                // cursor; clients discard queued chunks through that cursor.
                let mut state = None;
                let mut checkpoint = None;
                let mut stable = false;
                for _ in 0..4 {
                    let before = crate::bytes_stream::cursor(&ctx.bytes_watches, &window).await;
                    let backend = ctx.backend.clone();
                    let capture_window = window.clone();
                    let next = tokio::task::spawn_blocking(move || {
                        let content = backend.capture_named(&capture_window, opts)?;
                        let alternate = backend.alternate_on_named(&capture_window);
                        let size = backend.size_named(&capture_window);
                        let cursor = backend.cursor_named(&capture_window);
                        Ok::<_, repomon_core::Error>((content, alternate, size, cursor))
                    })
                    .await
                    .map_err(internal)?
                    .map_err(internal)?;
                    // Let the backend stream deliver output tmux had already applied when the
                    // capture ran.
                    tokio::time::sleep(std::time::Duration::from_millis(8)).await;
                    let after = crate::bytes_stream::cursor(&ctx.bytes_watches, &window).await;
                    state = Some(next);
                    checkpoint = after;
                    stable = before == after;
                    if stable {
                        break;
                    }
                }
                let (content, alternate, size, cursor) =
                    state.ok_or_else(|| RpcError::internal("terminal capture unavailable"))?;
                Ok(json!({
                    "content": content,
                    "alternate": alternate,
                    "cols": size.map(|d| d.0),
                    "rows": size.map(|d| d.1),
                    "cursor": cursor.map(|c| json!({ "col": c.col, "row": c.row })),
                    "generation": checkpoint.map(|c| c.generation),
                    "sequence": checkpoint.map(|c| c.sequence),
                    "stable": stable,
                }))
            } else {
                let backend = ctx.backend.clone();
                let capture_window = window.clone();
                let content = tokio::task::spawn_blocking(move || {
                    backend.capture_named(&capture_window, opts)
                })
                .await
                .map_err(internal)?
                .map_err(internal)?;
                Ok(json!({ "content": content }))
            }
        }
        "agent.send_input" => {
            let p: AgentInput = parse(params)?;
            let tmux = ctx.backend.clone();
            let (lane, text, enter) = (p.lane_id, p.text, p.enter);
            let window = lane_window(lane, p.window)?;
            let pending = if enter {
                crate::transcript::prepare_input(ctx, lane, &window, &text).await
            } else {
                None
            };
            let win = window.clone();
            tokio::task::spawn_blocking(move || {
                if enter {
                    tmux.send_text_named(&win, &text)
                } else {
                    tmux.send_literal_named(&win, &text)
                }
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            if let Some(ticket) = pending {
                ctx.transcript_inputs.sent(ctx, &window, ticket);
            }
            mark_input(ctx, lane, &window).await;
            Ok(Value::Null)
        }
        "agent.signal" => {
            let p: AgentSignal = parse(params)?;
            let tmux = ctx.backend.clone();
            let (lane, key) = (p.lane_id, p.key);
            let window = lane_window(lane, p.window)?;
            let win = window.clone();
            tokio::task::spawn_blocking(move || tmux.send_key_named(&win, &key))
                .await
                .map_err(internal)?
                .map_err(internal)?;
            mark_input(ctx, lane, &window).await;
            Ok(Value::Null)
        }
        "agent.key" => {
            let p: AgentKey = parse(params)?;
            let tmux = ctx.backend.clone();
            let (lane, key, literal) = (p.lane_id, p.key, p.literal);
            let window = lane_window(lane, p.window)?;
            let win = window.clone();
            tokio::task::spawn_blocking(move || {
                if literal {
                    tmux.send_literal_named(&win, &key)
                } else {
                    tmux.send_key_named(&win, &key)
                }
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            mark_input(ctx, lane, &window).await;
            Ok(Value::Null)
        }
        "agent.watch_bytes" => {
            // Share one backend byte stream per window, but track readership per connection so one
            // client cannot stop another client's watch.
            let p: AgentWatchBytes = parse(params)?;
            if p.on {
                let window = lane_window(p.lane_id, p.window.clone())?;
                let stream = crate::bytes_stream::watch(
                    ctx.backend.clone(),
                    ctx.events.clone(),
                    &ctx.bytes_watches,
                    p.lane_id,
                    window.clone(),
                    sess.id,
                )
                .await
                .map_err(internal)?;
                sess.watched_bytes.lock().unwrap().insert(window.clone());
                ctx.capture_wake.notify_one();
                // Return the pane grid so a remote emulator can match it without resizing a
                // simultaneously attached TUI.
                let tmux = ctx.backend.clone();
                let dims = tokio::task::spawn_blocking(move || tmux.size_named(&window))
                    .await
                    .map_err(internal)?;
                return Ok(json!({
                    "cols": dims.map(|d| d.0),
                    "rows": dims.map(|d| d.1),
                    "generation": stream.generation,
                    "sequence": stream.sequence,
                }));
            }
            // Without an explicit window, release this connection's watches for the entire lane;
            // resolving a default would orphan non-default window watches.
            let targets: Vec<String> = match &p.window {
                Some(window) => vec![window.clone()],
                None => {
                    let map = ctx.bytes_watches.lock().await;
                    let mut watched = sess.watched_bytes.lock().unwrap();
                    // Remove dead registry names across all lanes so reusing a window name cannot
                    // deliver bytes to an unsubscribed connection.
                    watched.retain(|w| map.contains_key(w));
                    watched
                        .iter()
                        .filter(|w| map.get(*w).is_some_and(|e| e.lane == p.lane_id))
                        .cloned()
                        .collect()
                }
            };
            for window in targets {
                crate::bytes_stream::unwatch(&ctx.backend, &ctx.bytes_watches, &window, sess.id)
                    .await;
                sess.watched_bytes.lock().unwrap().remove(&window);
                ctx.capture_wake.notify_one();
            }
            Ok(Value::Null)
        }
        "agent.prompt" => {
            let p: AgentPrompt = parse(params)?;
            let tmux = ctx.backend.clone();
            let window = lane_window(p.lane_id, p.window)?;
            let win = window.clone();
            let (dialog, sub, spinner, quota) = tokio::task::spawn_blocking(move || {
                tmux.capture_named(&win, CaptureOpts::last(45)).map(|pane| {
                    (
                        agent::prompt::detect_dialog(&pane),
                        agent::prompt::detect_subagent_running(&pane),
                        agent::prompt::detect_active_spinner(&pane),
                        agent::prompt::detect_quota_exhausted(&pane),
                    )
                })
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            ctx.prompt_cache.lock().await.insert(
                window,
                (
                    std::time::Instant::now(),
                    None,
                    dialog.clone(),
                    sub,
                    spinner,
                    quota,
                ),
            );
            Ok(json!({ "dialog": dialog }))
        }
        // Discovery and caching live in `command_catalog`, a self-contained module: never drive
        // an agent's interactive picker blind, never invent a command or model that isn't real.
        // `Lanes::get` alone never populates `agent_sessions` (that's `overlay_agents`'s job,
        // the same live tmux/transcript resolution `lane.get` uses below) - without it every
        // session lookup misses and the catalog comes back empty for every kind, indistinguishable
        // from a real "nothing known" answer.
        "agent.command_catalog" => {
            let p: AgentCommandCatalog = parse(params)?;
            let mut lanes = vec![ctx.lanes.get(p.lane_id).await.map_err(internal)?];
            overlay_agents(ctx, &mut lanes).await;
            let lane = lanes.into_iter().next().unwrap();
            to_value(crate::command_catalog::build(ctx, &lane, p.window).await)
        }
        "agent.answer" => {
            let p: AgentAnswer = parse(params)?;
            let tmux = ctx.backend.clone();
            let window = lane_window(p.lane_id, p.window)?;
            // Re-capture and verify before sending anything: the dialog the client saw may have
            // been answered, replaced, or scrolled away since. Never steer a pane blind.
            let win = window.clone();
            let cap_tmux = tmux.clone();
            let dialog = tokio::task::spawn_blocking(move || {
                cap_tmux
                    .capture_named(&win, CaptureOpts::last(45))
                    .map(|pane| agent::prompt::detect_dialog(&pane))
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let Some(dialog) = dialog else {
                // Record the no-dialog result so `lane.list` stops advertising the ghost.
                ctx.prompt_cache.lock().await.insert(
                    window,
                    (std::time::Instant::now(), None, None, None, None, None),
                );
                return Err(RpcError {
                    code: DIALOG_CHANGED,
                    message: "no pending dialog".into(),
                    data: Some(json!({ "dialog": Value::Null })),
                });
            };
            let summary_changed = p
                .expect_summary
                .as_ref()
                .is_some_and(|expect| *expect != dialog.summary());
            let fingerprint_changed = p
                .expect_fingerprint
                .as_ref()
                .is_some_and(|expect| *expect != dialog.fingerprint);
            if summary_changed || fingerprint_changed {
                ctx.prompt_cache.lock().await.insert(
                    window,
                    (
                        std::time::Instant::now(),
                        None,
                        Some(dialog.clone()),
                        None,
                        None,
                        None,
                    ),
                );
                let message = if fingerprint_changed && !summary_changed {
                    "dialog changed: the dialog on screen is not the one expected \
                     (fingerprint mismatch)"
                } else {
                    "dialog changed"
                };
                return Err(RpcError {
                    code: DIALOG_CHANGED,
                    message: message.into(),
                    data: Some(json!({ "dialog": dialog })),
                });
            }
            if p.choice >= dialog.options.len() {
                return Err(RpcError::invalid_params(format!(
                    "choice {} out of range (dialog has {} options)",
                    p.choice,
                    dialog.options.len()
                )));
            }
            let keys = agent::prompt::dialog_select_keys(&dialog, p.choice);
            let win = window.clone();
            let send_keys = keys.clone();
            tokio::task::spawn_blocking(move || {
                send_keys
                    .iter()
                    .try_for_each(|k| tmux.send_key_named(&win, k))
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            mark_input(ctx, p.lane_id, &window).await;
            ctx.invalidate_overlay().await;
            Ok(json!({
                "answered": dialog.options[p.choice].text,
                "sent": keys,
            }))
        }
        "agent.stop" => {
            let p: AgentStop = parse(params)?;
            let is_controller =
                ctx.store.controller_lane().await.map_err(internal)? == Some(p.lane_id);
            if is_controller && matches!(sess.kind, crate::conn::ConnKind::Remote { .. }) {
                return Err(RpcError::invalid_params(
                    "a controller can only be stopped from the computer running Repomon",
                ));
            }
            let lane = p.lane_id;
            let window = lane_window(lane, p.window)?;
            // Reconcile liveness immediately after killing the window so the next lane.get cannot
            // revive it from the vanish debounce.
            crate::reap::kill_and_forget(ctx, &window).await;
            let _ = ctx
                .store
                .revoke_mcp_identity_for_window(window.clone())
                .await;
            let tmux = ctx.backend.clone();
            // Only a listing that succeeded and shows no window left clears the lane's recorded
            // window. A failed listing says nothing, and the record is durable.
            let remaining = tokio::task::spawn_blocking(move || tmux.windows_for(lane))
                .await
                .ok()
                .and_then(|listed| listed.ok());
            if remaining.is_some_and(|windows| windows.is_empty()) {
                let _ = ctx.store.set_lane_tmux_window(p.lane_id, None).await;
            }
            ctx.broadcast(
                crate::pubsub::topic::AGENT_STATUS,
                json!({ "lane_id": p.lane_id, "status": "ended" }),
            );
            Ok(Value::Null)
        }
        "agent.pin" => {
            let p: AgentPin = parse(params)?;
            ctx.store
                .set_lane_pinned(p.lane_id, p.pinned)
                .await
                .map_err(internal)?;
            Ok(Value::Null)
        }
        "agent.target" => {
            let p: AgentTarget = parse(params)?;
            let tmux = ctx.backend.clone();
            let window = lane_window(p.lane_id, p.window)?;
            // Restore client-follow before a real terminal attaches; the mediated TUI returns the
            // window to manual sizing on return.
            let w = window.clone();
            // A listing that failed is an error, not "unavailable": a client told the window is
            // gone drops the pane of an agent that is still running.
            let available = tokio::task::spawn_blocking(move || {
                let _ = tmux.follow_client_named(&w);
                tmux.has_named(&w)
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let target = ctx.backend.exact_target_named(&window);
            let attach = attach_json(&*ctx.backend, &target);
            Ok(json!({ "target": target, "available": available, "attach": attach }))
        }
        "agent.resize" => {
            let p: AgentResize = parse(params)?;
            let window = p
                .window
                .unwrap_or_else(|| TmuxRuntime::window_name(p.lane_id));
            // Clamp to a usable floor so a momentary tiny layout can't shrink the agent to
            // nothing (an opencode TUI observed dying after being squeezed into ~100×18).
            let (cols, rows) = repomon_core::agent::tmux::clamp_pane_size(p.cols, p.rows);
            resize_agent_grid(ctx, p.lane_id, &window, cols, rows).await?;
            Ok(Value::Null)
        }
        "agent.fit" => {
            // Respect viewport ownership and return the authoritative grid even when refusing a
            // resize, so clients render at the shared size.
            let p: AgentResize = parse(params)?;
            let window = lane_window(p.lane_id, p.window)?;
            let now = std::time::Instant::now();
            let caller = sess_snapshot(sess).await;
            let others = other_session_snapshots(ctx, sess.id).await;
            let allowed = fit_allowed(&caller, &others, &window, now);
            if !allowed {
                let tmux = ctx.backend.clone();
                let w = window.clone();
                let dims = tokio::task::spawn_blocking(move || tmux.size_named(&w))
                    .await
                    .map_err(internal)?;
                return Ok(json!({
                    "applied": false,
                    "cols": dims.map(|d| d.0),
                    "rows": dims.map(|d| d.1),
                }));
            }
            let (cols, rows) = repomon_core::agent::tmux::clamp_pane_size(p.cols, p.rows);
            resize_agent_grid(ctx, p.lane_id, &window, cols, rows).await?;
            // The applied fit is this connection's most recent agent-driving act - stamp it so a
            // later remote peer's fit yields to us (last-interaction-wins). Denied fits don't stamp.
            *sess.last_interaction.lock().await = Some(now);
            Ok(json!({ "applied": true, "cols": cols, "rows": rows }))
        }
        "agent.scroll" => {
            let p: AgentScroll = parse(params)?;
            let tmux = ctx.backend.clone();
            let lane = p.lane_id;
            let window = lane_window(lane, p.window)?;
            let (up, ticks, col, row) = (p.up, p.ticks.min(40), p.col, p.row);
            // Only forward to a full-screen agent (alternate screen) - it owns its scrollback, so
            // it can scroll itself. A plain shell would just get junk on its command line; the
            // caller falls back to the capture-based scroll when `forwarded` is false.
            let forwarded = tokio::task::spawn_blocking(move || -> repomon_core::Result<bool> {
                tmux.scroll_if_active_named(
                    &window,
                    ScrollEvent {
                        up,
                        ticks,
                        col,
                        row,
                    },
                )
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            if forwarded {
                // Fast-poll the pane so the scrolled view shows immediately (reuses the typing
                // cadence path).
                ctx.input_seen
                    .lock()
                    .await
                    .insert(lane, std::time::Instant::now());
            }
            Ok(json!({ "forwarded": forwarded }))
        }
        // Arm/disarm auto-continue (resume on usage limit) for one lane, this session.
        "agent.auto_continue" => {
            let p: AgentAutoContinue = parse(params)?;
            {
                let mut off = ctx.auto_continue_off.lock().await;
                if p.enabled {
                    off.remove(&p.lane_id);
                } else {
                    off.insert(p.lane_id);
                    // Drop any active pause (every slot window) so the lane reverts to its
                    // natural status now.
                    ctx.rate_limits
                        .lock()
                        .await
                        .retain(|w, _| TmuxRuntime::lane_id_of(w) != Some(p.lane_id));
                }
            }
            ctx.broadcast(
                crate::pubsub::topic::AGENT_STATUS,
                json!({ "lane_id": p.lane_id, "status": "auto-continue" }),
            );
            Ok(Value::Null)
        }

        "terminal.open" => {
            let p: LaneId = parse(params)?;
            let path = ctx.lanes.focus(p.lane_id).await.map_err(internal)?;
            let prefix = format!("term-{}-", p.lane_id);
            let tmux = ctx.backend.clone();
            // Next free sequence for this lane's terminals. A listing that failed must fail the
            // open: numbering from an empty list restarts at 1 and collides with a live shell.
            let existing = {
                let t = tmux.clone();
                tokio::task::spawn_blocking(move || t.list_windows())
                    .await
                    .map_err(internal)?
                    .map_err(internal)?
            };
            let next = existing
                .iter()
                .filter_map(|w| w.strip_prefix(&prefix))
                .filter_map(|s| s.parse::<u32>().ok())
                .max()
                .unwrap_or(0)
                + 1;
            let name = format!("term-{}-{next}", p.lane_id);
            let target = {
                let name = name.clone();
                tokio::task::spawn_blocking(move || tmux.open_named(&name, &path))
                    .await
                    .map_err(internal)?
                    .map_err(internal)?
            };
            let attach = attach_json(&*ctx.backend, &target);
            // Nudge other clients (a TUI, another desktop window) to re-list terminals so a shell
            // opened here shows up for them too.
            ctx.broadcast("event.repo.changed", json!({ "path": Value::Null }));
            Ok(json!({ "id": name, "target": target, "attach": attach }))
        }
        "terminal.list" => {
            let p: LaneId = parse(params)?;
            let prefix = format!("term-{}-", p.lane_id);
            let tmux = ctx.backend.clone();
            // An error, never an empty list: a client that is told there are no terminals
            // unmounts every shell pane it has open.
            let wins = tokio::task::spawn_blocking(move || tmux.list_windows())
                .await
                .map_err(internal)?
                .map_err(internal)?;
            let mut terms: Vec<String> = wins
                .into_iter()
                .filter(|w| w.starts_with(&prefix))
                .collect();
            terms.sort();
            to_value(terms)
        }
        "terminal.list_all" => {
            // Every lane's open plain terminals - what the Grid tiles. Fleet-wide (unlike
            // `terminal.list`) so one call covers every visible lane.
            let tmux = ctx.backend.clone();
            // As in `terminal.list`: a failed listing is an error, not "no terminals".
            let wins = tokio::task::spawn_blocking(move || tmux.list_windows())
                .await
                .map_err(internal)?
                .map_err(internal)?;
            let mut terms: Vec<Value> = wins
                .into_iter()
                .filter_map(|w| {
                    TmuxRuntime::parse_term_window(&w)
                        .map(|lane| json!({ "lane_id": lane, "id": w }))
                })
                .collect();
            terms.sort_by_key(|t| {
                (
                    t["lane_id"].as_i64().unwrap_or(0),
                    t["id"].as_str().unwrap_or("").to_string(),
                )
            });
            Ok(Value::Array(terms))
        }
        "terminal.close" => {
            let p: TerminalId = parse(params)?;
            let tmux = ctx.backend.clone();
            let id = p.id;
            let _ = tokio::task::spawn_blocking(move || tmux.kill_named(&id)).await;
            ctx.broadcast("event.repo.changed", json!({ "path": Value::Null }));
            Ok(Value::Null)
        }
        "terminal.target" => {
            let p: TerminalId = parse(params)?;
            let tmux = ctx.backend.clone();
            let id = p.id.clone();
            let available = tokio::task::spawn_blocking(move || tmux.has_named(&id))
                .await
                .map_err(internal)?
                .map_err(internal)?;
            let target = ctx.backend.target_named(&p.id);
            let attach = attach_json(&*ctx.backend, &target);
            Ok(json!({ "target": target, "available": available, "attach": attach }))
        }

        "fs.browse" => {
            let p: Browse = parse(params)?;
            let added: std::collections::HashSet<PathBuf> = ctx
                .registry
                .list()
                .await
                .map_err(internal)?
                .into_iter()
                .map(|r| r.path)
                .collect();
            let start = p.path.map(PathBuf::from);
            tokio::task::spawn_blocking(move || browse_dir(start, &added))
                .await
                .map_err(internal)
                .and_then(to_value)
        }

        "subscribe" => Ok(Value::Null),
        // Liveness probe for remote clients (the WS bridge) and a cheap connectivity check.
        "ping" => Ok(json!("pong")),
        // The conversation itself, for clients that render text natively (the mobile chat
        // view) instead of a desktop-width pane capture.
        "agent.transcript" => {
            let p: AgentTranscript = parse(params)?;
            let path = ctx.lanes.focus(p.lane_id).await.map_err(internal)?;
            let items = tokio::task::spawn_blocking(move || {
                let within = chrono::Duration::hours(SESSION_WINDOW_HOURS);
                let summaries = agent::claude::summaries_for(&path, within, MAX_SESSIONS_PER_LANE);
                let manifest = match &p.session_id {
                    Some(id) => summaries
                        .iter()
                        .find(|s| s.session_id.as_deref() == Some(id.as_str()))
                        .map(|s| s.manifest_path.clone()),
                    None => summaries.first().map(|s| s.manifest_path.clone()),
                };
                manifest
                    .map(|m| agent::claude::transcript_tail(&m, p.limit))
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            to_value(items)
        }
        // A bounded page read backwards from a stable JSONL byte offset. The desktop uses this
        // for native full-history scrolling without putting an unbounded transcript in xterm.
        "agent.transcript_page" => {
            let p: crate::transcript::Params = parse(params)?;
            crate::transcript::page(ctx, &p)
                .await
                .map_err(crate::transcript::TranscriptError::rpc)
        }
        "agent.transcript_watch" => {
            let p: crate::transcript::Params = parse(params)?;
            crate::transcript::watch(ctx, sess, p)
                .await
                .map_err(crate::transcript::TranscriptError::rpc)
        }
        "lane.set_view" => {
            #[derive(Deserialize)]
            struct SetView {
                lane_id: i64,
                view_mode: Option<String>,
            }
            let p: SetView = parse(params)?;
            if p.view_mode
                .as_deref()
                .is_some_and(|v| !matches!(v, "terminal" | "conversation"))
            {
                return Err(RpcError::invalid_params(
                    "view must be terminal, conversation, or null",
                ));
            }
            ctx.lanes.focus(p.lane_id).await.map_err(internal)?;
            ctx.store
                .set_lane_view(p.lane_id, p.view_mode)
                .await
                .map_err(internal)?;
            ctx.invalidate_overlay().await;
            ctx.broadcast("event.lane.changed", json!({ "lane_id": p.lane_id }));
            Ok(Value::Null)
        }
        // Push-notification device registration (the iOS companion).
        // ---- remote devices (LOCAL SOCKET ONLY - blocked over the bridge by the allowlist) ----
        "remote.pair" => {
            let p: RemotePair = parse(params)?;
            // Serialize the store mutation and the cache rebuild together (see
            // `Ctx::remote_mutate_lock`): a concurrent `remote.revoke` must not interleave a stale
            // refresh between our write and rebuild and resurrect a revoked token.
            let pairing = {
                let _guard = ctx.remote_mutate_lock.lock().await;
                let pairing = ctx
                    .store
                    .remote_device_pair(&p.name)
                    .await
                    .map_err(internal)?;
                // Refresh the auth cache so the freshly minted token authenticates immediately
                // and, on a rotation, the replaced one stops.
                refresh_remote_tokens(ctx).await?;
                pairing
            };
            // The store keeps only the token's hash, so this response is the one time the token is
            // shown. Re-pairing an existing name therefore rotates it (`rotated: true`).
            let url = remote_pair_url(ctx, &pairing.device.name, &pairing.token).await;
            Ok(json!({
                "name": pairing.device.name,
                "token": pairing.token,
                "url": url,
                "rotated": pairing.rotated,
            }))
        }
        "remote.devices" => {
            let devices = ctx.store.remote_device_list().await.map_err(internal)?;
            // Never expose the token here - this is the listing surface.
            let out: Vec<Value> = devices
                .iter()
                .map(|d| {
                    json!({
                        "name": d.name,
                        "role": d.role,
                        "created_at": d.created_at,
                        "last_seen_at": d.last_seen_at,
                    })
                })
                .collect();
            Ok(Value::Array(out))
        }
        "remote.revoke" => {
            let p: RemoteRevoke = parse(params)?;
            // Serialize the mutate+refresh pair against a concurrent `remote.pair` (see
            // `Ctx::remote_mutate_lock`) so the revoked token can't survive in the auth cache.
            let revoked = {
                let _guard = ctx.remote_mutate_lock.lock().await;
                let revoked = ctx
                    .store
                    .remote_device_revoke(&p.name)
                    .await
                    .map_err(internal)?;
                // Drop the revoked token from the auth cache; live connections holding it are kicked
                // on their next request (see `remote::handle_conn`) or next event forward.
                refresh_remote_tokens(ctx).await?;
                revoked
            };
            Ok(json!({ "revoked": revoked }))
        }
        "push.register" => {
            let p: PushDevice = parse(params)?;
            if !crate::push::valid_device_token(&p.device_token) {
                return Err(RpcError::invalid_params(
                    "device_token must be 64 to 200 hexadecimal characters",
                ));
            }
            ctx.store
                .register_device(p.device_token)
                .await
                .map_err(internal)?;
            Ok(Value::Null)
        }
        "push.unregister" => {
            let p: PushDevice = parse(params)?;
            ctx.store
                .unregister_device(p.device_token)
                .await
                .map_err(internal)?;
            Ok(Value::Null)
        }
        "viewport.set" => {
            let mut p: ViewportSet = parse(params)?;
            // Only real terminal windows are streamable extras - anything else is dropped so a
            // client can't point the capture loop at arbitrary windows.
            p.windows
                .retain(|w| TmuxRuntime::parse_term_window(w).is_some());
            let visible_lanes: std::collections::HashSet<_> = p.lane_ids.iter().copied().collect();
            let mut seen_fit_windows = std::collections::HashSet::new();
            p.fit_windows.retain(|window| {
                TmuxRuntime::parse_lane_window(window).is_some_and(|(lane, _)| {
                    visible_lanes.contains(&lane) && seen_fit_windows.insert(window.clone())
                })
            });
            // Publish the same viewport values to both snapshots so event forwarders can filter
            // without awaiting the Tokio lock.
            *sess.output_filter.lock().unwrap() = (
                p.lane_ids.iter().copied().collect(),
                p.windows.iter().cloned().collect(),
            );
            // Per connection: each device writes its OWN viewport/focus/fit claims into its
            // session, and the capture loop streams the union across all live sessions.
            *sess.viewport.lock().await = p.lane_ids;
            *sess.viewport_focus.lock().await = p.focus_lane.zip(p.focus_window);
            *sess.viewport_fit_windows.lock().await = p.fit_windows;
            // The viewport heartbeat: `agent.fit` treats the focused and fit windows as
            // size-owned while this is fresh. A client re-asserts every few seconds, so a crashed
            // or closed client releases ownership when the beat stops.
            *sess.viewport_focus_at.lock().await = Some(std::time::Instant::now());
            *sess.viewport_windows.lock().await = p.windows;
            ctx.reconcile_lane_watchers().await;
            ctx.capture_wake.notify_one();
            Ok(Value::Null)
        }

        "daemon.status" => {
            // Counts only. Building the fleet to call `.len()` on it forked `git worktree list`
            // per repo and measured 16.8 s on the operator's machine, with every other request on
            // that connection queued behind it.
            let repos = ctx.store.list_repos().await.map_err(internal)?.len();
            // The lanes of the fleet as last published, which is what `lane.list` answers with.
            // Not the stored lane rows: a deleted lane keeps its row, because history and usage
            // records refer to its id, so that count only ever grows (1480 against 83 listed
            // lanes on one machine). Before the first fleet read there is nothing published, and
            // the rows are the only number to hand without building the fleet.
            let published = ctx
                .overlay_cache
                .lock()
                .await
                .last_known()
                .map(|(_, lanes)| lanes.len());
            let lanes = match published {
                Some(lanes) => lanes,
                None => ctx.store.list_lane_meta().await.map_err(internal)?.len(),
            };
            let db_size = ctx
                .db_path
                .as_ref()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .unwrap_or(0);
            Ok(json!({
                "uptime_secs": ctx.started.elapsed().as_secs(),
                "repos": repos,
                "lanes": lanes,
                "db_size_bytes": db_size,
                "version": repomon_core::version(),
                "protocol_revision": DAEMON_PROTOCOL_REVISION,
                "capabilities": [
                    "terminal.checkpoint.v1",
                    "terminal.stream-sequence.v1"
                ],
            }))
        }
        "daemon.shutdown" => {
            ctx.request_shutdown();
            Ok(Value::Null)
        }

        "system.doctor" => {
            let cfg = ctx.config.read().await;
            let platform = repomon_core::model::DoctorPlatform::current();
            let tmux = repomon_core::agent::tmux_doctor_for_platform(
                platform,
                repomon_core::agent::tmux::TmuxRuntime::probe(),
            );
            let git = repomon_core::git::probe();
            let agent_host = (platform == repomon_core::model::DoctorPlatform::Windows)
                .then(repomon_core::agent::windows::agent_host_doctor);
            let agents: Vec<AgentDoctorInfo> = detect_all_agents(&cfg)
                .into_iter()
                .map(|a| AgentDoctorInfo {
                    kind: a.kind,
                    name: a.name,
                    command: a.command,
                    detected: a.detected,
                })
                .collect();
            to_value(SystemDoctorResult {
                platform,
                tmux,
                git,
                agent_host,
                agents,
            })
        }

        // ---- usage ----
        // Per-account Claude usage scraped from `/usage` (empty unless [usage_probe] is on and a
        // local UI is active). Clients match an entry's `key` to the focused agent's `config_dir`.
        "usage.get" => to_value(crate::usage_watch::snapshot(ctx).await),
        // The ledger: token counts per turn, priced at query time. Reads are cheap and safe;
        // `usage.ingest_now` is the only one that touches the disk on demand.
        "usage.summary" => {
            let p: UsageSummaryParams = parse_opt(params)?;
            to_value(
                crate::usage_query::summary(ctx, p.window.window(), p.group_by)
                    .await
                    .map_err(internal)?,
            )
        }
        "usage.timeline" => {
            let p: UsageTimelineParams = parse_opt(params)?;
            to_value(
                crate::usage_query::timeline(ctx, p.window.window(), p.bucket, p.group_by)
                    .await
                    .map_err(internal)?,
            )
        }
        "usage.sessions" => {
            let p: UsageSessionsParams = parse_opt(params)?;
            to_value(
                crate::usage_query::sessions(
                    ctx,
                    p.window.window(),
                    p.lane_id,
                    p.limit.unwrap_or(50),
                )
                .await
                .map_err(internal)?,
            )
        }
        "lane.headline" => {
            let p: LaneHeadlineParams = parse(params)?;
            to_value(
                crate::usage_query::lane_headline(ctx, p.lane_id)
                    .await
                    .map_err(internal)?,
            )
        }
        "repo.pull_requests" => {
            const PR_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
            let cached = {
                let cache = ctx.pr_cache.lock().await;
                cache
                    .as_ref()
                    .filter(|(at, _)| at.elapsed() < PR_CACHE_TTL)
                    .map(|(_, items)| items.clone())
            };
            // A cache miss used to fetch from GitHub on the request path, which put network I/O
            // in front of the operator's keystrokes for 7.7 s. Serve what is cached, however old,
            // and refresh in the background so the next call is fresh.
            let items = match cached {
                Some(items) => items,
                None => {
                    let stale = {
                        let cache = ctx.pr_cache.lock().await;
                        cache.as_ref().map(|(_, items)| items.clone())
                    };
                    match stale {
                        Some(items) => items,
                        None => {
                            let items = crate::pull_requests::list(ctx).await;
                            *ctx.pr_cache.lock().await =
                                Some((std::time::Instant::now(), items.clone()));
                            items
                        }
                    }
                }
            };
            if ctx
                .pr_cache
                .lock()
                .await
                .as_ref()
                .is_none_or(|(at, _)| at.elapsed() >= PR_CACHE_TTL)
            {
                crate::pull_requests::refresh_in_background(ctx.clone());
            }
            to_value(items)
        }
        "usage.findings" => {
            let p: UsageWindowParams = parse_opt(params)?;
            to_value(
                crate::usage_query::findings(ctx, p.window())
                    .await
                    .map_err(internal)?,
            )
        }
        "usage.export" => {
            let p: UsageExportParams = parse_opt(params)?;
            to_value(
                crate::usage_query::export(ctx, p.window.window(), p.format)
                    .await
                    .map_err(internal)?,
            )
        }
        "usage.status" => to_value(crate::usage_query::status(ctx).await.map_err(internal)?),
        // Where prices come from right now: source counts, LiteLLM freshness, and the last
        // fetch's error if it failed. Bridge-readable (a read, like `usage.status`).
        "usage.rates" => to_value(crate::usage_rates::status(ctx).await),
        // The Settings > Usage "Model rates" table: one row per model the ledger has ever seen
        // plus one for every model with an override the ledger hasn't seen yet. Kept separate
        // from `usage.rates` rather than folded into it so that small status payload stays small.
        "usage.models" => to_value(
            crate::usage_query::model_rates(ctx)
                .await
                .map_err(internal)?,
        ),
        // LOCAL-ONLY: forces an immediate LiteLLM fetch, bypassing the daily cadence. Stays off
        // the remote allowlist for the same reason `usage.ingest_now` does: it's an on-demand
        // network call a paired device shouldn't be able to trigger at will.
        "usage.refresh_rates" => {
            crate::usage_rates::run_refresh(ctx).await;
            to_value(crate::usage_rates::status(ctx).await)
        }
        "usage.ingest_now" => {
            let report = crate::usage_ingest::ingest_once(ctx)
                .await
                .map_err(internal)?;
            // A version bump to the headline extractor leaves every existing session stale at
            // once; an operator hitting "refresh now" should not have to wait out the periodic
            // tick's bounded batch for the sessions table to stop showing injected text.
            let redigested = crate::usage_ingest::redigest_stale_headlines(ctx)
                .await
                .map_err(internal)?;
            if report.events > 0 || report.recount_attempts > 0 || redigested > 0 {
                ctx.broadcast(crate::pubsub::topic::USAGE_CHANGED, json!({}));
            }
            Ok(json!({
                "listed": report.listed,
                "scanned": report.scanned,
                "events": report.events,
                "failed": report.failed,
                "redigested": redigested,
            }))
        }
        "usage.refresh" => to_value(crate::usage_watch::refresh(ctx).await),

        // Set/clear a user label for an opaque surfaced-session identity. Legacy callers send a
        // transcript id; current desktop clients send `win:<tmux-window>` for managed sessions.
        "session.rename" => {
            let p: SessionRename = parse(params)?;
            let label = p
                .label
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty());
            ctx.store
                .set_session_label(p.session_id.clone(), label.clone())
                .await
                .map_err(internal)?;
            if let Some(fallback) = p
                .fallback_session_id
                .filter(|fallback| fallback != &p.session_id)
            {
                ctx.store
                    .set_session_label(fallback, label)
                    .await
                    .map_err(internal)?;
            }
            ctx.invalidate_overlay().await;
            ctx.broadcast(
                crate::pubsub::topic::AGENT_STATUS,
                json!({ "renamed": true }),
            );
            Ok(Value::Null)
        }

        // Persist a lane's manual agent-tab ordering (used when `tab_sort_mode` is `manual`).
        // The overlay re-applies the stored order to `lane.agent_sessions` on every rebuild, so
        // every client sees the same arrangement.
        "agent.set_tab_order" => {
            let p: AgentSetTabOrder = parse(params)?;
            ctx.store
                .set_agent_session_order(p.lane_id, p.ordered_ids)
                .await
                .map_err(internal)?;
            ctx.invalidate_overlay().await;
            Ok(Value::Null)
        }

        // Deprecated orchestrator aliases warn once per process; status, transcript, and start
        // retain their own contracts.
        "orchestrator.status" => {
            // A window killed externally would otherwise still read as running; reconcile first.
            reconcile_orchestrator(ctx).await;
            let orch = ctx.orchestrator.lock().await;
            let (attention, headline) = ctx.orchestrator_attention.lock().await.clone();
            Ok(orchestrator_status_value(
                orch.as_ref(),
                &attention,
                headline.as_deref(),
            ))
        }
        // Pin the transcript to the captured session id; adopted windows without one use the newest
        // home transcript containing real activity.
        "orchestrator.transcript" => {
            let p: OrchestratorTranscript = parse(params)?;
            reconcile_orchestrator(ctx).await;
            let orch = ctx.orchestrator.lock().await;
            let Some(session) = orch.as_ref() else {
                return Ok(json!([]));
            };
            // Return an empty chat for backends without transcript support; the recency fallback
            // could misattribute another Claude session.
            if !session.backend.has_transcript() {
                return Ok(json!([]));
            }
            let session_id = session.session_id.clone();
            drop(orch);
            let items = tokio::task::spawn_blocking(move || {
                pick_orchestrator_transcript(session_id.as_deref())
                    .map(|s| agent::claude::transcript_tail(&s.manifest_path, p.limit))
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            to_value(items)
        }
        "orchestrator.start" => {
            let p: OrchestratorStart = parse(params)?;
            // Repomind runs in the controller lane now, not a daemon-owned `orchestrator` window.
            // Make that lane (and the home repo behind it) exist before anything else: this is the
            // path a fresh machine takes on its very first start.
            let home = crate::repomind::ensure_home(ctx).await.map_err(internal)?;
            // The controller's boot context, reassembled for this start. Logged and skipped on
            // failure: repomind starting without its memory beats repomind not starting.
            let boot = match crate::repomind::boot::regenerate(ctx).await {
                Ok(run) => Some(run.path),
                Err(error) => {
                    tracing::warn!("repomind boot context unavailable: {error}");
                    None
                }
            };
            // Clear a session whose window died externally so a restart actually re-spawns instead
            // of no-op'ing on a corpse.
            reconcile_orchestrator(ctx).await;
            // Hold the session lock across check, adopt/spawn, and record to prevent duplicate
            // starts or overwritten identity; this region must not re-lock the orchestrator.
            let mut orch = ctx.orchestrator.lock().await;
            // Already tracking a live session: idempotent no-op (don't spawn a second window).
            if orch.is_some() {
                let (attention, headline) = ctx.orchestrator_attention.lock().await.clone();
                return Ok(orchestrator_status_value(
                    orch.as_ref(),
                    &attention,
                    headline.as_deref(),
                ));
            }
            // Resolve agent/model: explicit param wins, then the persisted config default.
            let (cfg_agent, cfg_model, customs) = {
                let cfg = ctx.config.read().await;
                (
                    cfg.repomind_primary_agent(),
                    cfg.orchestrator_model.clone(),
                    cfg.agents.clone(),
                )
            };
            let agent = p.agent.or(cfg_agent);
            let model = p.model.or(cfg_model);
            // Resolved once here, recorded on the session for BOTH the adopt and spawn paths, and
            // consulted everywhere a Claude-only capability would otherwise be assumed. Errors out
            // (guard drops, nothing recorded) on an agent that can't run the orchestrator at all.
            let backend = resolve_orchestrator_backend(&agent, &customs)?;
            // Adopt the controller's resolved live window first, then the legacy orchestrator
            // window, because either can survive a daemon restart.
            let adopt_candidates: Vec<String> = crate::repomind::primary_window(ctx, home.lane_id)
                .await
                .map_err(internal)?
                .into_iter()
                .chain(std::iter::once(ORCHESTRATOR_WINDOW.to_string()))
                .collect();
            let mut adopted: Option<String> = None;
            for candidate in adopt_candidates {
                let tmux = ctx.backend.clone();
                let probe = candidate.clone();
                // Not knowing is a reason to stop, not to start: a second controller beside one
                // that survived is worse than a start that has to be asked for again.
                let exists = tokio::task::spawn_blocking(move || tmux.has_named(&probe))
                    .await
                    .map_err(internal)?
                    .map_err(internal)?;
                if exists {
                    adopted = Some(candidate);
                    break;
                }
            }
            {
                if let Some(window) = adopted {
                    // An adopted window's launch identity and autonomy are unknown, so do not
                    // substitute the caller's requested values.
                    let session = crate::OrchestratorSession {
                        agent: agent.clone(),
                        model: model.clone(),
                        window,
                        autonomy: None,
                        session_id: None,
                        backend,
                    };
                    *orch = Some(session);
                    ctx.orchestrator_capture_wake.notify_one();
                    let (attention, headline) = ctx.orchestrator_attention.lock().await.clone();
                    let status =
                        orchestrator_status_value(orch.as_ref(), &attention, headline.as_deref());
                    ctx.broadcast(crate::pubsub::topic::ORCHESTRATOR_STATUS, status.clone());
                    return Ok(status);
                }
            }
            let socket = repomon_core::config::socket_path(&*ctx.config.read().await);
            let base = orchestrator_base_command(&agent, &customs);
            // The credential the controller's bridge presents so the daemon serves it the fleet
            // catalog. Its window is bound once the window exists, below.
            let controller_token = ctx
                .store
                .create_controller_credential(
                    Some(home.lane_id),
                    None,
                    crate::roles::DEFAULT_CONTROLLER_MAX_ACTIONS,
                    false,
                )
                .await
                .map_err(internal)?;
            let (command, session_id) = match backend {
                crate::OrchestratorBackend::Claude => {
                    // Build the MCP config file that points the orchestrator's `claude` at the
                    // MCP bridge. The server's env is authoritative for the socket + guardrails.
                    let mcp_path =
                        write_orchestrator_mcp_config(&socket, &p.autonomy, p.max_agents)
                            .map_err(internal)?;
                    // Minted fresh for this genuine spawn (never for adopt - see above) so the
                    // transcript picker can pin `orchestrator.transcript`/the end-of-turn check
                    // to this exact session.
                    let session_id = mint_session_id();
                    let command = build_claude_orchestrator_command(
                        &base,
                        &mcp_path,
                        &model,
                        &p.prompt,
                        &session_id,
                        boot.as_deref(),
                    );
                    (command, Some(session_id))
                }
                // Codex takes its MCP registration inline (`-c` overrides - no config file) and
                // has no session pinning; the transcript/end-of-turn paths gate on
                // `backend.has_transcript()` instead of a session id.
                crate::OrchestratorBackend::Codex => (
                    build_codex_orchestrator_command(
                        &base,
                        &socket,
                        &p.autonomy,
                        p.max_agents,
                        &model,
                        &p.prompt,
                    ),
                    None,
                ),
                crate::OrchestratorBackend::Antigravity => {
                    ensure_antigravity_mcp_registration().map_err(internal)?;
                    let command = build_antigravity_orchestrator_command(
                        &base,
                        &socket,
                        &p.autonomy,
                        p.max_agents,
                        &model,
                        &p.prompt,
                    );
                    (command, None)
                }
                crate::OrchestratorBackend::OpenCode => {
                    let command = build_opencode_orchestrator_command(
                        &base,
                        &socket,
                        &p.autonomy,
                        p.max_agents,
                        &model,
                        &p.prompt,
                        boot.as_deref(),
                    )
                    .map_err(internal)?;
                    (command, None)
                }
            };
            // cwd = the repomind home, so the controller starts inside its own memory repo.
            let mut spec = SpawnSpec::new(command, home.path.clone());
            spec.env.extend([
                (
                    "REPOMON_MCP_SOCKET".into(),
                    socket.to_string_lossy().into_owned(),
                ),
                (
                    "REPOMON_MCP_MODE".into(),
                    repomon_mcp::MCP_MODE_ORCHESTRATOR.into(),
                ),
                // Clear inherited worker identity so a controller started from an agent shell
                // cannot send fleet mail as that worker.
                ("REPOMON_MCP_IDENTITY_TOKEN".into(), String::new()),
                (
                    crate::roles::CONTROLLER_TOKEN_ENV.into(),
                    controller_token.clone(),
                ),
            ]);
            let tmux = ctx.backend.clone();
            let lane_id = home.lane_id;
            let cleanup_spec = spec.clone();
            let spawned = tokio::task::spawn_blocking(move || tmux.spawn(lane_id, &spec))
                .await
                .map_err(|e| {
                    repomon_core::agent::tmux::cleanup_secret_env_for_spec(&cleanup_spec);
                    internal(e)
                })?;
            let window = match spawned {
                Ok(window) => window,
                Err(error) => {
                    repomon_core::agent::tmux::cleanup_secret_env_for_spec(&cleanup_spec);
                    let _ = ctx
                        .store
                        .revoke_controller_credential(controller_token)
                        .await;
                    return Err(internal(error));
                }
            };
            // Bound to its window, the credential is revoked with it when the window is stopped.
            if let Err(error) = ctx
                .store
                .set_controller_credential_window(controller_token, window.clone())
                .await
            {
                tracing::warn!(%window, %error, "could not bind the controller credential to its window");
            }
            // The lane owns the window now, so the store must know it: that is what lets a later
            // daemon adopt this controller instead of spawning a second one.
            let _ = ctx
                .store
                .set_lane_tmux_window(lane_id, Some(window.clone()))
                .await;
            if let Some(name) = &agent {
                let _ = ctx
                    .store
                    .set_lane_agent_kind(lane_id, Some(name.clone()))
                    .await;
            }
            // Codex and Antigravity take no system-prompt file, so the boot document is announced
            // as the first line typed into the composer once it is ready.
            if boot.is_some()
                && matches!(
                    backend,
                    crate::OrchestratorBackend::Codex | crate::OrchestratorBackend::Antigravity
                )
            {
                crate::repomind::boot::announce_typed_line(
                    ctx.clone(),
                    lane_id,
                    window.clone(),
                    agent.clone(),
                );
            }
            ctx.invalidate_overlay().await;
            let session = crate::OrchestratorSession {
                agent,
                model,
                window,
                autonomy: Some(p.autonomy),
                session_id,
                backend,
            };
            *orch = Some(session);
            ctx.orchestrator_capture_wake.notify_one();
            let (attention, headline) = ctx.orchestrator_attention.lock().await.clone();
            let status = orchestrator_status_value(orch.as_ref(), &attention, headline.as_deref());
            ctx.broadcast(crate::pubsub::topic::ORCHESTRATOR_STATUS, status.clone());
            Ok(status)
        }
        // Status must not initialize the home because this is a read-only RPC.
        "repomind.status" => {
            let (home, max_controllers) = {
                let cfg = ctx.config.read().await;
                (cfg.repomind_home(), cfg.repomind.max_controllers)
            };
            let lane_id = ctx.store.controller_lane().await.map_err(internal)?;
            // Read the repo off the controller lane's own metadata rather than by matching the
            // configured path: `repo.add` canonicalizes what it stores, so the two spellings
            // differ whenever the configured home goes through a symlink.
            let meta = ctx.store.list_lane_meta().await.map_err(internal)?;
            let lane_meta = lane_id.and_then(|id| meta.into_iter().find(|m| m.id == id));
            let repo_id = lane_meta.as_ref().map(|m| m.repo_id);
            // The window is resolved against tmux, not read raw off the record: a spawn into the
            // lane after this one ended (the operator's Spawn, or a later Start) can leave the
            // record naming a dead window while an earlier session is still the live controller.
            let window = match lane_id {
                Some(id) => match crate::repomind::primary_window(ctx, id).await {
                    Ok(window) => window,
                    // A booted home is still readable before the session backend is installed.
                    Err(repomon_core::Error::Io(error))
                        if error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        tracing::warn!(%error, "repomind status: session backend unavailable");
                        None
                    }
                    Err(error) => return Err(internal(error)),
                },
                None => None,
            };
            let exists = {
                let probe = home.clone();
                tokio::task::spawn_blocking(move || probe.exists())
                    .await
                    .map_err(internal)?
            };
            // Export state and counts come off the home's own files, so a client sees the same
            // truth an agent reading the directory would.
            let pending = crate::repomind::export::pending(ctx).await;
            let probe = home.clone();
            let (export_state, counts, boot_state) = tokio::task::spawn_blocking(move || {
                (
                    crate::repomind::export::load_state(&probe),
                    crate::repomind::home_counts(&probe),
                    crate::repomind::boot::load_state(&probe),
                )
            })
            .await
            .map_err(internal)?;

            to_value(repomon_core::model::RepomindStatus {
                home: home.to_string_lossy().into_owned(),
                exists,
                repo_id,
                lane_id,
                window,
                max_controllers,
                export: repomon_core::model::RepomindExportStatus {
                    last_run: export_state.last_run,
                    pending,
                    last_error: export_state.last_error,
                },
                counts,
                boot: repomon_core::model::RepomindBootStatus {
                    generated_at: boot_state.generated_at,
                    tokens_estimate: boot_state.tokens_estimate,
                    trimmed: boot_state.trimmed,
                },
            })
        }
        // Keep controller instructions local-only and use verified injection so a request cannot
        // overwrite a busy composer.
        "repomind.instruct" => {
            let p: RepomindInstruct = parse(params)?;
            let text = collapse_instruction(&p.text);
            if text.is_empty() {
                return Err(RpcError::invalid_params("the instruction is empty"));
            }
            let lane_id = ctx
                .store
                .controller_lane()
                .await
                .map_err(internal)?
                .ok_or_else(|| {
                    RpcError::invalid_params("the repomind home has no controller lane yet")
                })?;
            // Resolved for liveness first: a stale record (the earlier lane-window staleness -
            // `agent.spawn` overwrote it, and that window's session has since ended) must not
            // report a controller as running when nothing live answers to that name.
            let primary = crate::repomind::primary_window(ctx, lane_id)
                .await
                .map_err(internal)?
                .ok_or_else(|| {
                    RpcError::invalid_params("no controller is running in the repomind home")
                })?;
            // `lanes_with_agents`, not the bare `ctx.lanes.list()`: only the overlay actually
            // populates `agent_sessions` (live tmux/transcript scan) - the core `Lanes::list()`
            // always returns it empty, which otherwise makes every session lookup below fail.
            let lanes = lanes_with_agents(ctx).await?;
            let lane = lanes.iter().find(|l| l.id == lane_id);
            // The primary controller is the session in the lane's resolved live window; a lane
            // whose window moved still gets the instruction through its first managed session
            // rather than nothing.
            let managed = |s: &&repomon_core::model::AgentSession| {
                !s.external && !s.inferred && s.tmux_window.is_some()
            };
            let session = lane
                .and_then(|l| {
                    l.agent_sessions
                        .iter()
                        .find(|s| s.tmux_window.as_deref() == Some(primary.as_str()) && managed(s))
                })
                .or_else(|| lane.and_then(|l| l.agent_sessions.iter().find(managed)))
                .ok_or_else(|| {
                    RpcError::invalid_params("no controller is running in the repomind home")
                })?;
            let window = session.tmux_window.clone().unwrap_or(primary);
            let seed = crate::inject::AuditSeed {
                lane_id,
                window: window.clone(),
                session_id: session.session_id.clone(),
                agent_kind: Some(session.agent.as_str().to_string()),
                trigger: "repomind_instruct".to_string(),
                dialog_class: None,
                repo_scoped: None,
                decision: "instruction".to_string(),
                policy_source: None,
                reason: Some("operator instruction from the repomind panel".to_string()),
                subject: None,
                pane_excerpt: None,
            };
            let outcome = crate::inject::verified_send(
                ctx,
                crate::inject::Expectation::IdleNoDialog,
                crate::inject::Payload::VerifiedLine {
                    text: format!("[REPOMIND] {text} {INSTRUCT_MARKER}"),
                    marker: INSTRUCT_MARKER.to_string(),
                },
                seed,
            )
            .await;
            match outcome {
                crate::inject::SendOutcome::Sent { entry_id, .. } => to_value(json!({
                    "outcome": "sent",
                    "window": window,
                    "entry_id": entry_id,
                })),
                crate::inject::SendOutcome::Skipped { reason, entry_id } => to_value(json!({
                    "outcome": "skipped",
                    "window": window,
                    "entry_id": entry_id,
                    "reason": reason.as_str(),
                })),
                crate::inject::SendOutcome::Failed { error, entry_id } => to_value(json!({
                    "outcome": "failed",
                    "window": window,
                    "entry_id": entry_id,
                    "reason": error,
                })),
            }
        }
        // Local-only (see `remote::remote_method_allowed`): it rewrites the daemon-owned boot
        // document. Every spawn into the controller lane does this too; the RPC exists so a
        // client (and the operator) can see the exact context a controller would get right now.
        "repomind.boot" => {
            let run = crate::repomind::boot::regenerate(ctx)
                .await
                .map_err(internal)?;
            to_value(json!({
                "path": run.path.to_string_lossy(),
                "bytes": run.bytes,
                "tokens_estimate": run.tokens_estimate,
                "trimmed": run.trimmed,
            }))
        }
        // Local-only (see `remote::remote_method_allowed`): it rewrites files in the home.
        // Runs the export immediately rather than waiting out the debounce, so a caller that
        // just wrote a row can read the file back.
        "repomind.export" => {
            let run = crate::repomind::export::run_now(ctx)
                .await
                .map_err(internal)?;
            to_value(json!({
                "files": run.batch.touched,
                "kinds": run.batch.kinds,
            }))
        }
        "orchestrator.stop" => {
            warn_deprecated_orchestrator_rpc("orchestrator.stop", "agent.stop");
            // Hold the session lock across kill so a concurrent start cannot record a window after
            // stop has already removed it.
            let mut orch = ctx.orchestrator.lock().await;
            // Resolve the tracked, controller-lane, or fallback window without re-taking the
            // orchestrator lock held here.
            let window = match orch.as_ref() {
                Some(session) => session.window.clone(),
                None => ctx
                    .controller_lane_window()
                    .await
                    .unwrap_or_else(|| ORCHESTRATOR_WINDOW.to_string()),
            };
            let tmux = ctx.backend.clone();
            let kill = window.clone();
            let _ = tokio::task::spawn_blocking(move || tmux.kill_named(&kill)).await;
            // The controller's credential goes with its window.
            let _ = ctx
                .store
                .revoke_mcp_identity_for_window(window.clone())
                .await;

            ctx.last_good_windows
                .lock()
                .await
                .retain(|w| w.name != window);
            *orch = None;
            *ctx.orchestrator_attention.lock().await = ("none".to_string(), None);
            let status = orchestrator_status_value(None, "none", None);
            ctx.broadcast(crate::pubsub::topic::ORCHESTRATOR_STATUS, status.clone());
            Ok(status)
        }
        "orchestrator.target" => {
            warn_deprecated_orchestrator_rpc("orchestrator.target", "agent.target");
            // Clear + broadcast stopped if the window died, so a stale "running" can't linger.
            reconcile_orchestrator(ctx).await;
            // Resolved for liveness, not read raw off the tracked/recorded window: a spawn since
            // this one ended (the operator's Spawn, or a later Start) can leave that pointing at
            // a corpse while an earlier controller session in the lane is still live.
            let window = crate::repomind::primary_window_or_legacy(ctx).await;
            let tmux = ctx.backend.clone();
            // Restore client-follow sizing before the attaching terminal renders it (mirrors
            // `agent.target`).
            let probe = window.clone();
            let available = tokio::task::spawn_blocking(move || {
                let _ = tmux.follow_client_named(&probe);
                tmux.has_named(&probe)
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let target = ctx.backend.exact_target_named(&window);
            let attach = attach_json(&*ctx.backend, &target);
            Ok(json!({ "target": target, "available": available, "attach": attach }))
        }
        "orchestrator.send_input" => {
            warn_deprecated_orchestrator_rpc("orchestrator.send_input", "agent.send_input");
            let p: OrchestratorInput = parse(params)?;
            // A window killed externally would otherwise still read as running; reconcile first,
            // and refuse to type into a corpse instead of silently no-op'ing at the tmux layer.
            if !reconcile_orchestrator(ctx).await {
                return Err(RpcError::invalid_params(
                    "repomind isn't running: start it from the command-center or 'repomon orchestrate'",
                ));
            }
            // Resolved for liveness, not read raw off the tracked/recorded window: a spawn since
            // this one ended (the operator's Spawn, or a later Start) can leave that pointing at
            // a corpse while an earlier controller session in the lane is still live.
            let window = crate::repomind::primary_window_or_legacy(ctx).await;
            let tmux = ctx.backend.clone();
            let (text, enter) = (p.text, p.enter);
            tokio::task::spawn_blocking(move || {
                if enter {
                    tmux.send_text_named(&window, &text)
                } else {
                    tmux.send_literal_named(&window, &text)
                }
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            // Frame-rate echo while typing: `stream_orchestrator` captures at ~30ms within
            // TYPING_WINDOW of this stamp, the same speedup `input_seen` gives a focused lane.
            *ctx.orchestrator_input_seen.lock().await = Some(std::time::Instant::now());
            Ok(Value::Null)
        }
        "orchestrator.key" => {
            warn_deprecated_orchestrator_rpc("orchestrator.key", "agent.key");
            let p: OrchestratorKey = parse(params)?;
            // Same reconcile-first guard as `orchestrator.send_input`: a dead window must not read
            // as a successful keystroke.
            if !reconcile_orchestrator(ctx).await {
                return Err(RpcError::invalid_params(
                    "repomind isn't running: start it from the command-center or 'repomon orchestrate'",
                ));
            }
            // Resolved for liveness, not read raw off the tracked/recorded window: a spawn since
            // this one ended (the operator's Spawn, or a later Start) can leave that pointing at
            // a corpse while an earlier controller session in the lane is still live.
            let window = crate::repomind::primary_window_or_legacy(ctx).await;
            let tmux = ctx.backend.clone();
            let (key, literal) = (p.key, p.literal);
            tokio::task::spawn_blocking(move || {
                if literal {
                    tmux.send_literal_named(&window, &key)
                } else {
                    tmux.send_key_named(&window, &key)
                }
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            *ctx.orchestrator_input_seen.lock().await = Some(std::time::Instant::now());
            Ok(Value::Null)
        }
        // Gate the orchestrator pane stream: the TUI sets this `true` on entering the command-center
        // view and `false` on leaving, so `stream_orchestrator` captures the window only while a
        // client is actually watching.
        "orchestrator.watch" => {
            warn_deprecated_orchestrator_rpc("orchestrator.watch", "viewport.set");
            let p: OrchestratorWatch = parse(params)?;
            *sess.orchestrator_watched.lock().await = p.on;
            ctx.orchestrator_capture_wake.notify_one();
            Ok(Value::Null)
        }
        // Size the orchestrator window to the viewer's pane so the streamed capture fills it exactly
        // (no right-edge overflow, and no trailing blank rows from a too-tall window). Mirrors
        // `agent.resize`; `orchestrator.target` restores client-follow before a real attach.
        "orchestrator.resize" => {
            warn_deprecated_orchestrator_rpc("orchestrator.resize", "agent.resize");
            let p: OrchestratorResize = parse(params)?;
            let tmux = ctx.backend.clone();
            // Clamp to a sane floor so a momentary tiny layout can't shrink the window to nothing.
            let (cols, rows) = (p.cols.max(20), p.rows.max(4));
            // Resolved for liveness, not read raw off the tracked/recorded window: a spawn since
            // this one ended (the operator's Spawn, or a later Start) can leave that pointing at
            // a corpse while an earlier controller session in the lane is still live.
            let window = crate::repomind::primary_window_or_legacy(ctx).await;
            tokio::task::spawn_blocking(move || tmux.resize_named(&window, cols, rows))
                .await
                .map_err(internal)?
                .map_err(internal)?;
            Ok(Value::Null)
        }

        "supervision.get" => {
            let p: SupervisionGet = parse_opt(params)?;
            let defaults = ctx.config.read().await.supervision.clone();
            let (lane, effective) = match p.lane_id {
                Some(lid) => {
                    let lane_row = ctx.store.lane_policy(lid).await.map_err(internal)?;
                    let eff =
                        repomon_core::agent::supervision::resolve(&defaults, lane_row.as_ref());
                    (lane_row, Some(eff))
                }
                None => (None, None),
            };
            Ok(json!({
                "defaults": defaults,
                "lane": lane,
                "effective": effective,
            }))
        }
        "supervision.set" => {
            let p: SupervisionSet = parse(params)?;
            let mut existing = ctx
                .store
                .lane_policy(p.lane_id)
                .await
                .map_err(internal)?
                .unwrap_or_else(|| repomon_core::agent::supervision::SupervisionOverrides {
                    lane_id: p.lane_id,
                    enabled: false,
                    classes: std::collections::BTreeMap::new(),
                    nudge_text: None,
                    stall_mins: None,
                    nudge_retries: None,
                    expect_work: false,
                    updated_at: chrono::Utc::now(),
                });
            if let Some(enabled) = p.enabled {
                existing.enabled = enabled;
            }
            if let Some(classes) = p.classes {
                existing.classes = classes;
            }
            if p.nudge_text.is_some() {
                existing.nudge_text = p.nudge_text;
            }
            if p.stall_mins.is_some() {
                existing.stall_mins = p.stall_mins;
            }
            if p.nudge_retries.is_some() {
                existing.nudge_retries = p.nudge_retries;
            }
            if let Some(expect_work) = p.expect_work {
                existing.expect_work = expect_work;
            }
            existing.updated_at = chrono::Utc::now();
            ctx.store
                .set_lane_policy(existing.clone())
                .await
                .map_err(internal)?;
            crate::supervision::refresh(ctx).await;
            ctx.broadcast(
                crate::pubsub::SUPERVISION_CHANGED,
                json!({ "lane_id": p.lane_id }),
            );
            let defaults = ctx.config.read().await.supervision.clone();
            let effective = repomon_core::agent::supervision::resolve(&defaults, Some(&existing));
            Ok(json!({ "effective": effective }))
        }
        "supervision.audit" => {
            let p: SupervisionAudit = parse_opt(params)?;
            let limit = p.limit.unwrap_or(50).min(200);
            // A worker's own MCP identity forces the filter to its own lane, ignoring (or
            // rejecting, on conflict) any explicit `lane_id` - mirrors the ownership check
            // `message.mark_read` does around resolving the caller's identity.
            let lane_id = if let Some(token) = p.identity_token {
                let identity = message_sender(ctx, Some(token), None).await?;
                let own_lane = identity
                    .lane_id
                    .ok_or_else(|| RpcError::invalid_params("identity is not bound to a lane"))?;
                if let Some(requested) = p.lane_id {
                    if requested != own_lane {
                        return Err(RpcError::invalid_params(
                            "lane_id does not match this identity's lane",
                        ));
                    }
                }
                Some(own_lane)
            } else {
                p.lane_id
            };
            let entries = ctx
                .store
                .supervision_log(lane_id, limit, p.before_id)
                .await
                .map_err(internal)?;
            Ok(json!({ "entries": entries }))
        }
        "supervision.status" => {
            let p: SupervisionStatus = parse_opt(params)?;
            let snapshot = ctx.supervision.read().await.clone();
            let mut lane_statuses = Vec::new();
            for &lane_id in snapshot.lanes.keys() {
                let last = ctx
                    .store
                    .supervision_last(lane_id)
                    .await
                    .map_err(internal)?;
                lane_statuses.push(json!({
                    "lane_id": lane_id,
                    "enabled": true,
                    "last": last,
                }));
            }
            lane_statuses.sort_by_key(|l| l.get("lane_id").and_then(Value::as_i64).unwrap_or(0));
            // A worker's own MCP identity narrows the fleet-wide snapshot to its own lane, so a
            // restricted worker can never observe another lane's supervision state.
            if let Some(token) = p.identity_token {
                let identity = message_sender(ctx, Some(token), None).await?;
                let own_lane = identity
                    .lane_id
                    .ok_or_else(|| RpcError::invalid_params("identity is not bound to a lane"))?;
                lane_statuses
                    .retain(|l| l.get("lane_id").and_then(Value::as_i64) == Some(own_lane));
            }
            Ok(json!({
                "master": snapshot.master,
                "lanes": lane_statuses,
            }))
        }
        "supervision.nudge" => {
            let p: SupervisionNudge = parse(params)?;
            let lane = p.lane_id;
            let window = lane_window(lane, p.window)?;
            let text = match p.text {
                Some(t) => t,
                None => {
                    let defaults = ctx.config.read().await.supervision.clone();
                    let lane_row = ctx.store.lane_policy(lane).await.map_err(internal)?;
                    let effective =
                        repomon_core::agent::supervision::resolve(&defaults, lane_row.as_ref());
                    effective.nudge_text
                }
            };
            let seed = crate::inject::AuditSeed {
                lane_id: lane,
                window: window.clone(),
                session_id: None,
                agent_kind: None,
                trigger: "manual_nudge".to_string(),
                dialog_class: None,
                repo_scoped: None,
                decision: "nudge".to_string(),
                policy_source: None,
                reason: Some("manual nudge from operator".to_string()),
                subject: None,
                pane_excerpt: None,
            };
            let outcome = crate::inject::verified_send(
                ctx,
                crate::inject::Expectation::IdleNoDialog,
                crate::inject::Payload::VerifiedLine {
                    marker: text.clone(),
                    text,
                },
                seed,
            )
            .await;
            match outcome {
                crate::inject::SendOutcome::Sent { keys, entry_id } => Ok(json!({
                    "outcome": "sent",
                    "entry_id": entry_id,
                    "keys": keys,
                })),
                crate::inject::SendOutcome::Skipped { reason, entry_id } => Ok(json!({
                    "outcome": "skipped",
                    "entry_id": entry_id,
                    "reason": reason.as_str(),
                    "keys": Value::Null,
                })),
                crate::inject::SendOutcome::Failed { error, entry_id } => Ok(json!({
                    "outcome": "failed",
                    "entry_id": entry_id,
                    "error": error,
                    "keys": Value::Null,
                })),
            }
        }

        other => Err(RpcError::method_not_found(other)),
    }
}

/// Returns the backend-specific real-terminal attach command for the resolved target.
fn attach_json(backend: &dyn repomon_core::SessionBackend, target: &str) -> Value {
    let cmd = backend.attach_command(target);
    json!({ "program": cmd.program, "args": cmd.args })
}

/// Retain recent transcripts within this window before applying process and binding evidence.
const SESSION_WINDOW_HOURS: i64 = 6;
const MAX_SESSIONS_PER_LANE: usize = 8;
/// How recently a worktree's files must have changed to infer an *active* (but unidentified)
/// agent in it - the fallback that surfaces Claude Code worktree-isolated subagents, which leave
/// no transcript or process of their own. Short, so the indicator tracks actual work.
const ACTIVITY_WINDOW_SECS: i64 = 90;
/// Extra grace before an inferred (file-activity) session is dropped, so a brief lull between a
/// subagent's edits doesn't read as a finish and flap the session present→absent→present (which,
/// with subagent notifications on, would fire an Idle on each lull).
const INFERRED_GRACE_SECS: i64 = 30;
/// A transcript written this recently means its session is writing *right now* - proof of
/// liveness independent of the process probe. Such sessions are never truncated, a backstop so an
/// actively-working agent can't vanish even if the probe momentarily misses it.
const RECENTLY_ACTIVE_SECS: i64 = 60;

/// Coalesce burst requests for 500 ms while allowing ordinary client polls to see a fresh overlay.
const OVERLAY_TTL: std::time::Duration = std::time::Duration::from_millis(500);

/// What one pane capture says about its agent: a pending dialog, running subagents, the spinner
/// phrase, and a quota wall.
type Sniff = (
    Option<agent::prompt::PendingDialog>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The reading to fall back on while a window's sniff is being refreshed. An entry past its TTL
/// is not fresh, but it beats nothing when the refresh fails; an entry taken under a different
/// transcript status is not evidence about this one at all (see `sniff_cache_status_matches`).
fn last_known_sniff(entry: Option<&crate::PromptCacheEntry>, status: AgentStatus) -> Sniff {
    match entry {
        Some((_, cached_status, dialog, subagent, spinner, quota))
            if sniff_cache_status_matches(*cached_status, status) =>
        {
            (
                dialog.clone(),
                subagent.clone(),
                spinner.clone(),
                quota.clone(),
            )
        }
        _ => (None, None, None, None),
    }
}

/// A pane sniff captured for one transcript-derived status must not be reused after the base
/// status changes. A direct `agent.prompt`/`agent.answer` capture has no base status and remains
/// usable for all statuses; overlay captures record `Some(status)` and require an exact match.
fn sniff_cache_status_matches(
    cached_status: Option<AgentStatus>,
    current_status: AgentStatus,
) -> bool {
    cached_status.is_none_or(|cached| cached == current_status)
}

/// Returns lanes with live sessions through a short-TTL cache invalidated by structural changes,
/// allowing concurrent stale callers to recompute.
pub(crate) async fn lanes_with_agents(ctx: &Ctx) -> Result<Vec<Lane>, RpcError> {
    {
        let cache = ctx.overlay_cache.lock().await;
        if let Some((t, lanes)) = cache.entry() {
            if t.elapsed() < OVERLAY_TTL {
                return Ok(lanes.clone());
            }
        }
    }
    lanes_with_agents_fresh(ctx).await
}

/// How long a fleet read waits on a recompute before it answers from the last published overlay.
/// Well above an ordinary recompute (milliseconds), well below the 10 s a hung tmux call takes to
/// run out its deadline.
const OVERLAY_PROMPT_BUDGET: std::time::Duration = std::time::Duration::from_millis(750);

/// [`lanes_with_agents`] for the reads that only show the fleet (`lane.list`, `lane.get`): it
/// answers within [`OVERLAY_PROMPT_BUDGET`] whenever any overlay has been published.
///
/// Stale-while-revalidate. A recompute that is not done within the budget keeps running in the
/// background and publishes when it ends, and the read answers from the last published overlay
/// meanwhile, even one a structural change has since invalidated. That overlay is the last state
/// every agent was seen in, so a slow or hung probe delays news without ever reading as "the
/// agent is gone"; the recompute itself still applies every last-known-good rule when its own
/// probes fail. At most one background recompute exists at a time, and every recompute is
/// serialized behind `overlay_flight`, so a wedged tmux holds one probe rather than one per poll.
/// Before the first publish there is nothing to fall back on, and the read waits.
pub(crate) async fn lanes_with_agents_prompt(ctx: &Arc<Ctx>) -> Result<Vec<Lane>, RpcError> {
    lanes_with_agents_within(ctx, OVERLAY_PROMPT_BUDGET).await
}

async fn lanes_with_agents_within(
    ctx: &Arc<Ctx>,
    budget: std::time::Duration,
) -> Result<Vec<Lane>, RpcError> {
    {
        let cache = ctx.overlay_cache.lock().await;
        if let Some((t, lanes)) = cache.entry() {
            if t.elapsed() < OVERLAY_TTL {
                return Ok(lanes.clone());
            }
        }
    }
    // Subscribe before looking for a recompute, so one that ends in between still wakes us.
    let mut round = ctx.overlay_round.subscribe();
    let started = {
        let mut refresh = ctx
            .overlay_refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match *refresh {
            Some(started) => started,
            None => {
                let started = std::time::Instant::now();
                *refresh = Some(started);
                /// Ends the round however the recompute ends, a panic included: a round left
                /// open would stop every later background recompute from starting.
                struct RoundEnd(Arc<Ctx>);
                impl Drop for RoundEnd {
                    fn drop(&mut self) {
                        *self
                            .0
                            .overlay_refresh
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = None;
                        self.0.overlay_round.send_modify(|n| *n = n.wrapping_add(1));
                    }
                }
                let end = RoundEnd(ctx.clone());
                tokio::spawn(async move {
                    if let Err(e) = lanes_with_agents_fresh(&end.0).await {
                        tracing::warn!("background overlay recompute failed: {}", e.message);
                    }
                    drop(end);
                });
                started
            }
        }
    };
    // The budget runs from when the recompute started, not from when this read joined it: one
    // that has already outlasted it is slow, and a second reader waiting the whole budget again
    // would only add latency.
    let budget = budget.saturating_sub(started.elapsed());
    let ended = tokio::time::timeout(budget, round.changed()).await.is_ok();
    {
        let cache = ctx.overlay_cache.lock().await;
        // A round that ended published here unless it failed or lost a race with an invalidation.
        if ended {
            if let Some((_, lanes)) = cache.entry() {
                return Ok(lanes.clone());
            }
        }
        if let Some((_, lanes)) = cache.last_known() {
            return Ok(lanes.clone());
        }
    }
    // Nothing was ever published: there is no answer but a recompute. Run the strict path here,
    // which waits its turn behind the one in flight and reports its error to this caller.
    lanes_with_agents_fresh(ctx).await
}

/// Recompute the overlay from scratch and refresh the cache. Used by callers that must never read a
/// stale snapshot - notably `notify_watch`, whose edge detection would miss a transition if two
/// ticks reused the same cached list.
pub(crate) async fn lanes_with_agents_fresh(ctx: &Ctx) -> Result<Vec<Lane>, RpcError> {
    // Serialize overlay scans and recheck the cache after waiting so concurrent callers reuse the
    // completed scan.
    let _flight = ctx.overlay_flight.lock().await;
    {
        let cache = ctx.overlay_cache.lock().await;
        if let Some((t, lanes)) = cache.entry() {
            if t.elapsed() < OVERLAY_TTL {
                return Ok(lanes.clone());
            }
        }
    }
    let generation = ctx.overlay_cache.lock().await.generation();
    let mut lanes = ctx.lanes.list().await.map_err(internal)?;
    mark_folders_not_answering(&mut lanes);
    overlay_agents(ctx, &mut lanes).await;
    ctx.overlay_cache
        .lock()
        .await
        .publish(generation, lanes.clone());
    Ok(lanes)
}

/// Mark the lanes whose folder is known, right now, not to answer: a health probe of it is
/// stuck, or a file request on it is still waiting. The listing itself only finds out when it
/// next walks the worktree, and a worktree with cached state is not walked again for minutes, so
/// without this a lane kept reading as current while every file request on it was refused.
fn mark_folders_not_answering(lanes: &mut [Lane]) {
    let stuck = repomon_core::fs_health::unresponsive();
    for lane in lanes {
        let folder = &lane.worktree.path;
        if stuck.contains(folder) || crate::disk_guard::not_answering(folder) {
            lane.state.last_known = true;
        }
    }
}

/// How long a fleet recompute waits for the first transcript scan after a start before it
/// answers without the sessions.
const FIRST_SCAN_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The first transcript scan: the paths it covers and the task running it.
pub(crate) type FirstScan<T> = Option<(Vec<std::path::PathBuf>, tokio::task::JoinHandle<T>)>;

/// Wait up to `wait` for the first scan, starting it if no earlier call has. A scan that is not
/// done stays in `slot` for the next call to wait on, so only one ever runs; one that is done
/// leaves the slot and is returned with the paths it covered.
async fn first_scan_within<T>(
    slot: &mut FirstScan<T>,
    wait: std::time::Duration,
    start: impl FnOnce() -> (Vec<std::path::PathBuf>, tokio::task::JoinHandle<T>),
) -> Option<(Vec<std::path::PathBuf>, Result<T, String>)> {
    let (_, handle) = slot.get_or_insert_with(start);
    let joined = tokio::time::timeout(wait, handle).await.ok()?;
    let (paths, _) = slot.take()?;
    Some((paths, joined.map_err(|e| e.to_string())))
}

/// Every lane's recent agent sessions, read from the transcripts on disk. Blocking.
fn scan_lane_sessions(
    paths: &[std::path::PathBuf],
) -> Vec<Vec<repomon_core::agent::TranscriptSummary>> {
    let within = chrono::Duration::hours(SESSION_WINDOW_HOURS);
    let scan = |p: &std::path::PathBuf| {
        // Catch a panic in one lane's transcript parse so it can't empty the whole batch
        // (the outer join would otherwise return `Err` and drop every lane's sessions).
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut recent = agent::claude::summaries_for(p, within, MAX_SESSIONS_PER_LANE);
            recent.extend(agent::opencode::summaries_for(
                p,
                within,
                MAX_SESSIONS_PER_LANE,
            ));
            // Antigravity's last-conversation cwd map is not a window identity.
            // Chat discovers its exported transcripts using unique pane evidence.
            recent.sort_by_key(|summary| std::cmp::Reverse(summary.last_activity));
            recent.truncate(MAX_SESSIONS_PER_LANE);
            if recent.is_empty() {
                agent::summary_for(p)
                    .filter(|s| s.kind != AgentKind::Antigravity)
                    .into_iter()
                    .collect()
            } else {
                recent
            }
        }))
        .unwrap_or_default()
    };
    // Split across a few threads. Once warm each lane costs a handful of `stat` calls, but
    // the first scan after a start folds every lane's transcripts from the beginning, and
    // one thread doing that for a large fleet kept the first fleet read waiting.
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(OVERLAY_SCAN_THREADS)
        .min(paths.len().div_ceil(OVERLAY_SCAN_MIN_PER_THREAD))
        .max(1);
    if workers == 1 {
        return paths.iter().map(scan).collect::<Vec<Vec<_>>>();
    }
    let scan = &scan;
    std::thread::scope(|scope| {
        let handles: Vec<_> = paths
            .chunks(paths.len().div_ceil(workers))
            .map(|chunk| scope.spawn(move || chunk.iter().map(scan).collect::<Vec<_>>()))
            .collect();
        handles
            .into_iter()
            // `scan` catches its own panics, so a join failure is not expected; if one
            // happens anyway the whole batch fails and the last good sessions are reused.
            .flat_map(|handle| handle.join().expect("lane scan thread"))
            .collect::<Vec<Vec<_>>>()
    })
}

/// The most threads one fleet scan spreads its lanes across.
const OVERLAY_SCAN_THREADS: usize = 4;
/// A thread is only worth starting for at least this many lanes.
const OVERLAY_SCAN_MIN_PER_THREAD: usize = 8;

async fn overlay_agents(ctx: &Ctx, lanes: &mut [Lane]) {
    let paths: Vec<std::path::PathBuf> = lanes.iter().map(|l| l.worktree.path.clone()).collect();
    // All recently-active Claude sessions per worktree (one per transcript), so several
    // concurrent agents in one worktree each show up. Falls back to the generic monitor
    // (which also covers aider) when there's nothing recent from Claude.
    let scan_paths = paths.clone();
    // The first scan after a start folds every lane's transcripts from the beginning, which on
    // a large history takes many seconds. The fleet does not wait for it: lanes and live agent
    // windows are answered now, and the sessions join them once the scan is in.
    let cold = ctx.last_good_sessions.lock().await.is_empty();
    let fresh_sessions: Result<Vec<Vec<_>>, String> = if cold {
        let mut first = ctx.first_session_scan.lock().await;
        let scanned = first_scan_within(&mut first, FIRST_SCAN_WAIT, || {
            let paths = scan_paths.clone();
            (
                paths.clone(),
                tokio::task::spawn_blocking(move || scan_lane_sessions(&paths)),
            )
        })
        .await;
        match scanned {
            Some((scanned_paths, Ok(per_lane))) => {
                // Filed by path: the fleet may have changed while the scan ran.
                let mut last_good = ctx.last_good_sessions.lock().await;
                for (path, sessions) in scanned_paths.into_iter().zip(per_lane) {
                    last_good.insert(path, sessions);
                }
                Err("answered from the first scan".to_string())
            }
            Some((_, Err(e))) => Err(e),
            None => Err("the first transcript scan is still running".to_string()),
        }
    } else {
        tokio::task::spawn_blocking(move || scan_lane_sessions(&paths))
            .await
            .map_err(|e| e.to_string())
    };
    // On a scan-task failure, reuse the last-good per-worktree sessions rather than collapsing
    // every lane to empty (which detaches the TUI and fires stale notifications).
    let per_lane = {
        let mut last_good = ctx.last_good_sessions.lock().await;
        reuse_per_path_on_failure(fresh_sessions, &scan_paths, &mut last_good)
    };

    let metas = ctx.store.list_lane_meta().await.unwrap_or_default();
    // User-set session labels (keyed by transcript session_id), overlaid below.
    let labels = ctx.store.list_session_labels().await.unwrap_or_default();
    // Manual per-lane agent-tab order, only fetched when that mode is active (one query saved
    // on every overlay tick otherwise).
    let manual_tab_orders =
        if ctx.config.read().await.tab_sort_mode() == repomon_core::config::TabSortMode::Manual {
            ctx.store
                .list_agent_session_orders()
                .await
                .unwrap_or_default()
        } else {
            Default::default()
        };
    // Auto-generated session labels from the local LLM subsystem.
    let generated_labels = ctx
        .store
        .list_session_generated_labels()
        .await
        .unwrap_or_default();
    let tmux = ctx.backend.clone();
    // Reuse the last successful windows on probe failure to avoid detaching live agents; a
    // successful empty result still clears them.
    let mut window_starts = HashMap::new();
    let fresh: Result<Vec<agent::WindowMeta>, String> =
        // One probe for the windows and their start times. Asking per window forked tmux once or
        // twice for every agent on every overlay refresh.
        match tokio::task::spawn_blocking(move || tmux.list_windows_meta_with_starts()).await
        {
            Ok(Ok((w, starts))) => {
                window_starts = starts;
                Ok(w)
            }
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(e.to_string()),
        };
    if let Err(ref e) = fresh {
        tracing::warn!("tmux list-windows failed; reusing last-good window set this overlay: {e}");
    }
    // A tick that ran on the last-good snapshot pairs against binding info that lags any
    // stamps by a generation - good enough to display, but never persist first-contact
    // bindings computed from it (they could overwrite fresh stamps with crossed pairs).
    let probe_ok = fresh.is_ok();
    let windows = {
        let mut last_good = ctx.last_good_windows.lock().await;
        let mut empty_misses = ctx.window_empty_misses.lock().await;
        resolve_windows(fresh, &mut last_good, &mut empty_misses)
    };
    // A vanished managed window makes the process count stale-high; invalidate it before computing
    // live sessions.
    let managed_now: std::collections::HashSet<String> = windows
        .iter()
        .filter(|w| w.name.starts_with("lane-"))
        .map(|w| w.name.clone())
        .collect();
    {
        let mut prev = ctx.last_managed_windows.lock().await;
        if prev.difference(&managed_now).next().is_some() {
            *ctx.live_cwds.lock().await = None;
            // Also drop the sticky-high counts so a `/exit`ed managed agent disappears within one
            // refresh instead of being held for the grace (tmux closes the window as its process
            // dies, so this is the genuine-exit signal - see `live_cwds_cached`).
            ctx.cwds_sticky.lock().await.clear();
        }
        *prev = managed_now;
    }
    // Live processes bound transcript-backed sessions because an exited agent leaves its recent
    // transcript behind.
    let live = live_cwds_cached(ctx).await;

    // Resolve worktree canonical paths off the async runtime and guarded by `fs_health` so a
    // single hung drive can never wedge `overlay_flight` and stall every watcher.
    let canonical_paths: Vec<Option<std::path::PathBuf>> = if live.is_some() {
        let to_resolve: Vec<(std::path::PathBuf, bool)> = lanes
            .iter()
            .map(|l| (l.worktree.path.clone(), l.state.last_known))
            .collect();
        let resolved = tokio::task::spawn_blocking(move || lane_canonical_paths(&to_resolve)).await;
        match resolved {
            Ok(resolved) => resolved,
            // No read was made: the last resolutions are still good.
            Err(_) => lanes
                .iter()
                .map(|l| repomon_core::fs_health::last_canonical(&l.worktree.path))
                .collect(),
        }
    } else {
        vec![None; lanes.len()]
    };

    // Usage-limit pauses (from the auto-continue watcher): when a managed lane is paused and
    // auto-continue is armed, its managed session shows as RateLimited with a resume time.
    let rate_limits = ctx.rate_limits.lock().await.clone();
    let auto_off = ctx.auto_continue_off.lock().await.clone();
    let global_auto = ctx.config.read().await.auto_continue;
    let known_managed = ctx.known_managed_sessions.lock().await.clone();

    // Per-lane binding candidates + their probe-window pools, resolved against pane
    // evidence and stamped as `@repomon_session` after the loop.
    let mut stamp_batches: Vec<StampBatch> = Vec::new();
    for ((lane, summaries), canonical_path) in lanes.iter_mut().zip(per_lane).zip(canonical_paths) {
        // The lane's managed agent windows, in slot order. A window only exists while its
        // agent's process lives (tmux closes it on exit), so it doubles as proof of liveness
        // and as the routing target for keys/captures.
        let lane_windows = TmuxRuntime::lane_windows_meta(&windows, lane.id);
        let managed_n = lane_windows.len();
        // Retain at least one transcript per live managed window even when the cached process count
        // has not seen a new agent.
        let alive = live.as_ref().and_then(|m| {
            // A canonicalize failure or hung drive must NOT degrade to a key miss -> count 0 ->
            // `truncate(0)` that drops the lane's sessions. Skip filtering this tick instead.
            let key = canonical_path.as_ref()?;
            Some(m.get(key).copied().unwrap_or(0))
        });
        // Keep newest transcripts up to the live-process or managed-window count, with active
        // writes protecting sessions missed by a probe.
        let now = chrono::Utc::now();
        let fresh = summaries
            .iter()
            .filter(|s| (now - s.last_activity).num_seconds() < RECENTLY_ACTIVE_SECS)
            .count();
        let keep = sessions_to_keep(summaries.len(), alive, managed_n, fresh);
        // A transcript bound to a live window IS a live agent regardless of what the process
        // count says - never truncate it away in favor of a newer unbound one.
        let bound: std::collections::HashSet<String> = lane_windows
            .iter()
            .filter_map(|w| w.session.clone())
            .collect();
        let summaries = select_kept_summaries(summaries, &bound, keep, now);
        if !summaries.is_empty() {
            // Preserve durable session stamps; unbound transcripts require pane evidence before
            // claiming a window.
            let pairing = pair_transcripts_to_windows_with_ages(
                &summaries,
                &lane_windows,
                now,
                &window_starts,
            );
            if !pairing.new_bindings.is_empty() || !pairing.duplicate_stamps.is_empty() {
                stamp_batches.push((
                    pairing.new_bindings,
                    pairing.probe,
                    managed_n,
                    pairing.duplicate_stamps,
                ));
            }
            let mut ext_slots_remaining = alive.map(|a| a.saturating_sub(managed_n));
            for (s, win) in summaries.into_iter().zip(pairing.assignment) {
                let is_fresh = (now - s.last_activity).num_seconds() < RECENTLY_ACTIVE_SECS;
                if s.last_activity > lane.last_activity_at {
                    lane.last_activity_at = s.last_activity;
                }
                let initial_prompt = s.title.clone();
                let mut session = s.into_session(lane.repo.id, lane.worktree.id);

                match win {
                    Some(w) => {
                        session.external = false;
                        session.tmux_window = Some(w);
                        finish_session_labels(
                            ctx,
                            &mut session,
                            &labels,
                            &generated_labels,
                            initial_prompt,
                        );
                        if let Some(sid) = &session.session_id {
                            ctx.known_managed_sessions.lock().await.insert(sid.clone());
                        }
                        lane.agent_sessions.push(session);
                    }
                    None => {
                        // Only expose unbound sessions when external processes exist or an
                        // unavailable process probe leaves fresh transcript evidence; exited
                        // managed sessions stay excluded.
                        let was_managed = session
                            .session_id
                            .as_deref()
                            .is_some_and(|sid| known_managed.contains(sid));
                        let is_ext = if was_managed {
                            false
                        } else {
                            match ext_slots_remaining.as_mut() {
                                Some(slots) => {
                                    if *slots > 0 && is_fresh {
                                        *slots -= 1;
                                        true
                                    } else {
                                        false
                                    }
                                }
                                None => is_fresh,
                            }
                        };
                        if is_ext {
                            session.external = true;
                            finish_session_labels(
                                ctx,
                                &mut session,
                                &labels,
                                &generated_labels,
                                initial_prompt,
                            );
                            lane.agent_sessions.push(session);
                        }
                    }
                }
            }
            // Surface every unpaired live window immediately, even before its transcript exists.
            for window in pairing.unpaired {
                let kind = window_meta_kind(&lane_windows, &window)
                    .unwrap_or_else(|| lane_meta_kind(&metas, lane.id));
                let mut session = window_placeholder_session(lane, kind, window);
                finish_session_labels(ctx, &mut session, &labels, &generated_labels, None);
                lane.agent_sessions.push(session);
            }
        } else if managed_n > 0 {
            // No parseable transcript at all: surface every live repomon-spawned window.
            for window in &lane_windows {
                let kind = window
                    .agent_kind
                    .as_deref()
                    .map(AgentKind::from_kind_str)
                    .unwrap_or_else(|| lane_meta_kind(&metas, lane.id));
                let mut session = window_placeholder_session(lane, kind, window.name.clone());
                finish_session_labels(ctx, &mut session, &labels, &generated_labels, None);
                lane.agent_sessions.push(session);
            }
        } else if let Some(changed) = lane.state.last_change_at {
            // Infer unnamed activity only in non-main worktrees so ordinary edits to the main
            // checkout do not masquerade as an agent.
            let active = !lane.worktree.is_main
                && (chrono::Utc::now() - changed).num_seconds()
                    < ACTIVITY_WINDOW_SECS + INFERRED_GRACE_SECS;
            if active {
                if changed > lane.last_activity_at {
                    lane.last_activity_at = changed;
                }
                lane.agent_sessions.push(AgentSession {
                    id: 0,
                    agent: AgentKind::Other("active".into()),
                    repo_id: lane.repo.id,
                    worktree_id: Some(lane.worktree.id),
                    started_at: changed,
                    last_activity_at: changed,
                    ended_at: None,
                    manifest_path: std::path::PathBuf::new(),
                    tool_call_count: 0,
                    title: Some("active: file activity".into()),
                    status: AgentStatus::Running,
                    external: true,
                    session_id: None,
                    resume_at: None,
                    inferred: true,
                    tmux_window: None,
                    last_message: None,
                    pending_prompt: None,
                    pending_dialog: None,
                    stale: false,
                    stalled_since: None,
                    subagent_running: None,
                    status_reason: None,
                    attention_kind: None,
                    ended_turn: false,
                    gate: None,
                    config_dir: None,
                    custom_label: None,
                    generated_label: None,
                });
            }
        }

        // Manual tab mode: reorder the lane's sessions by the persisted arrangement before the
        // wire format is produced, so every client (TUI, desktop, MCP digest) agrees.
        if let Some(order) = manual_tab_orders.get(&lane.id) {
            apply_session_order(&mut lane.agent_sessions, order);
        }

        // Overlay usage-limit pauses onto the managed sessions, one per paused slot window.
        // Matching by `tmux_window` marks the actual paused agent; before this, the overlay
        // (like the watcher) only ever considered the lane's first slot.
        let armed = global_auto && !auto_off.contains(&lane.id);
        if armed {
            for (window, rl) in rate_limits
                .iter()
                .filter(|(w, _)| TmuxRuntime::lane_id_of(w) == Some(lane.id))
            {
                let matched = lane
                    .agent_sessions
                    .iter()
                    .any(|s| s.tmux_window.as_deref() == Some(window.as_str()));
                let sess = if matched {
                    lane.agent_sessions
                        .iter_mut()
                        .find(|s| s.tmux_window.as_deref() == Some(window.as_str()))
                } else {
                    // Window→session pairing is heuristic and can momentarily miss (fresh spawn,
                    // placeholder session): fall back to the first managed session not already
                    // marked, so the pause stays visible rather than vanishing.
                    lane.agent_sessions
                        .iter_mut()
                        .find(|s| !s.external && s.status != AgentStatus::RateLimited)
                };
                if let Some(sess) = sess {
                    if rate_limit_has_lifted(
                        rl.detected_at,
                        rl.reset_at,
                        sess.last_activity_at,
                        now,
                    ) {
                        // A passed reset deadline or newer transcript activity overrides stale
                        // quota text remaining in the pane.
                    } else {
                        sess.status = AgentStatus::RateLimited;
                        sess.resume_at = rl.reset_at;
                    }
                }
            }
        }
    }

    // Persist only unique pane-fingerprint matches, and only after a successful window probe; a
    // cached snapshot can lag the current stamps.
    if probe_ok && !stamp_batches.is_empty() {
        let tmux = ctx.backend.clone();
        let _ = tokio::task::spawn_blocking(move || {
            for (cands, probe, lane_window_count, duplicate_stamps) in stamp_batches {
                let confirmed = if cands.iter().any(|c| !c.needles.is_empty()) {
                    let panes: Vec<(u64, String, String)> = probe
                        .iter()
                        .map(|(wid, name)| {
                            let text = tmux
                                .capture_named(name, CaptureOpts::last(STAMP_CONFIRM_CAPTURE_LINES))
                                .unwrap_or_default();
                            (*wid, name.clone(), pane_haystack(&text))
                        })
                        .collect();
                    confirmed_stamps(&cands, &panes)
                } else if direct_bind_allowed(cands.len(), probe.len(), lane_window_count) {
                    // A sole candidate and sole lane window can bind without a text fingerprint.
                    vec![(
                        probe[0].0,
                        probe[0].1.clone(),
                        cands[0].sid.clone(),
                        cands[0].kind.clone(),
                    )]
                } else {
                    Vec::new()
                };
                // Clear duplicate stamps that lost the claim race so those windows can be
                // re-identified instead of permanently sharing an identity.
                for (wid, name) in &duplicate_stamps {
                    if let Err(e) = tmux.set_window_session_by_id(*wid, "") {
                        tracing::warn!(
                            "failed to clear duplicate @repomon_session on {name} (@{wid}): {e}"
                        );
                    }
                }
                for (wid, name, sid, kind) in confirmed {
                    // Revalidate after pane capture and before either direct or fingerprint stamping.
                    if !cands.iter().any(|c| {
                        c.sid == sid
                            && activity_belongs_to_window(
                                c.last_activity,
                                tmux.window_started_at(&name),
                            )
                    }) {
                        continue;
                    }
                    if let Err(e) = tmux.set_window_session_by_id(wid, &sid) {
                        tracing::warn!("failed to stamp @repomon_session on {name} (@{wid}): {e}");
                    }
                    if let Err(e) = tmux.set_window_agent_kind_by_id(wid, kind.as_str().as_ref()) {
                        tracing::warn!(
                            "failed to stamp @repomon_agent_kind on {name} (@{wid}): {e}"
                        );
                    }
                }
            }
        })
        .await;
    }

    // Overlay the latest gate verdict, cached by ledger mtime; the shared attention logic matches
    // it to the session.
    {
        let mut cache = ctx.gate_cache.lock().await;
        for lane in lanes.iter_mut() {
            let wt = lane.worktree.path.clone();
            let mtime = std::fs::metadata(wt.join(agent::gate::LEDGER_REL))
                .and_then(|m| m.modified())
                .ok();
            // Read before the ledger read below, never after.
            let observed_at = std::time::SystemTime::now();
            let verdict = match cache.get(&wt) {
                Some((m, v)) if *m == mtime => v.clone(),
                _ => {
                    let v = mtime.and_then(|_| agent::gate::read_gate_verdict(&wt));
                    // An absent ledger can only start existing, which changes the stamp from None.
                    // A present one may be rewritten to the same length inside one timestamp tick,
                    // so its verdict is memoised only once its stamp has settled.
                    if mtime.is_none_or(|m| repomon_core::fs_stamp::is_settled(m, observed_at)) {
                        cache.insert(wt.clone(), (mtime, v.clone()));
                    }
                    v
                }
            };
            if let Some(v) = verdict {
                for s in lane.agent_sessions.iter_mut().filter(|s| !s.inferred) {
                    s.gate = Some(v.clone());
                }
            }
        }

        let live: std::collections::HashSet<&PathBuf> =
            lanes.iter().map(|l| &l.worktree.path).collect();
        cache.retain(|wt, _| live.contains(wt));
    }

    // Pane dialogs are absent from transcripts, so sniff managed windows even after transcript
    // activity decays to Idle; reuse the capture for stall detection.
    let candidates: Vec<(usize, usize, String, AgentStatus)> = lanes
        .iter()
        .enumerate()
        .flat_map(|(li, lane)| {
            lane.agent_sessions
                .iter()
                .enumerate()
                .filter_map(move |(si, s)| {
                    let sniffable = !s.external
                        && !s.inferred
                        && matches!(
                            s.status,
                            AgentStatus::Running | AgentStatus::Waiting | AgentStatus::Idle
                        );
                    sniffable
                        .then(|| s.tmux_window.clone().map(|w| (li, si, w, s.status)))
                        .flatten()
                })
        })
        .collect();
    if !candidates.is_empty() {
        // The sniff is a `capture-pane` per Running/Waiting session - the bulk of the overlay's
        // subprocess cost. Reuse a recent result per window and only re-capture stale ones, so
        // rapid overlays (notify_watch + client polls) share one sniff per window per TTL.
        const SNIFF_TTL: std::time::Duration = std::time::Duration::from_secs(4);
        // Use a shorter sniff TTL for running sessions because a new permission dialog may not
        // appear in the transcript.
        const RUNNING_SNIFF_TTL: std::time::Duration = std::time::Duration::from_millis(1500);
        // How long a reading stays available as the fallback for a capture that fails. It is
        // never served as fresh past its TTL; it only stops one failed capture from erasing a
        // dialog or a spinner and making a working agent read as idle.
        const SNIFF_LAST_KNOWN: std::time::Duration = std::time::Duration::from_secs(30);
        let mut sniffs: Vec<Sniff> = Vec::with_capacity(candidates.len());
        let mut misses: Vec<usize> = Vec::new();
        {
            let cache = ctx.prompt_cache.lock().await;
            for (idx, (_, _, w, status)) in candidates.iter().enumerate() {
                let ttl = if *status == AgentStatus::Running {
                    RUNNING_SNIFF_TTL
                } else {
                    SNIFF_TTL
                };
                match cache.get(w) {
                    Some((t, cached_status, p, sub, spin, quota))
                        if t.elapsed() < ttl
                            && sniff_cache_status_matches(*cached_status, *status) =>
                    {
                        sniffs.push((p.clone(), sub.clone(), spin.clone(), quota.clone()))
                    }
                    stale => {
                        // Refresh it below. Until that succeeds, the slot holds the last
                        // reading for this same status rather than nothing.
                        sniffs.push(last_known_sniff(stale, *status));
                        misses.push(idx);
                    }
                }
            }
        }
        if !misses.is_empty() {
            let tmux = ctx.backend.clone();
            let miss_windows: Vec<String> =
                misses.iter().map(|&i| candidates[i].2.clone()).collect();
            // Each fresh capture yields the parsed dialog, running subagents, AND a content hash -
            // the hash feeds the stall detector's "when did this pane last change?" clock.
            /// One freshly captured pane: its dialog, running subagents, spinner phrase, quota
            /// wall, and a content hash for the stall detector's "when did this last change?".
            type FreshSniff = (
                Option<agent::prompt::PendingDialog>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<u64>,
            );
            // `None` is a capture that failed: no reading, which is not the same as a pane with
            // nothing in it.
            let fresh: Vec<Option<FreshSniff>> = tokio::task::spawn_blocking(move || {
                let mut wedged = false;
                miss_windows
                    .iter()
                    .map(|w| {
                        // Once one capture has run out its deadline the server is not answering;
                        // waiting the same deadline again for every other pane would hold this
                        // overlay for minutes.
                        if wedged {
                            return None;
                        }
                        match tmux.capture_named(w, CaptureOpts::last(45)) {
                            Ok(pane) => {
                                use std::hash::{Hash, Hasher};
                                let mut h = std::collections::hash_map::DefaultHasher::new();
                                pane.hash(&mut h);
                                Some((
                                    agent::prompt::detect_dialog(&pane),
                                    agent::prompt::detect_subagent_running(&pane),
                                    agent::prompt::detect_active_spinner(&pane),
                                    agent::prompt::detect_quota_exhausted(&pane),
                                    Some(h.finish()),
                                ))
                            }
                            Err(error) => {
                                wedged = matches!(error, repomon_core::Error::Timeout(_));
                                None
                            }
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            let now_utc = chrono::Utc::now();
            let mut cache = ctx.prompt_cache.lock().await;
            let mut seen = ctx.pane_seen.lock().await;
            for (&i, fresh) in misses.iter().zip(fresh) {
                // A failed capture leaves both the slot's last reading and the cache entry (with
                // its age) as they were, so the next overlay tries again.
                let Some((p, sub, spin, quota, hash)) = fresh else {
                    continue;
                };
                let window = &candidates[i].2;
                cache.insert(
                    window.clone(),
                    (
                        std::time::Instant::now(),
                        Some(candidates[i].3),
                        p.clone(),
                        sub.clone(),
                        spin.clone(),
                        quota.clone(),
                    ),
                );
                // Stamp the pane's last-change time only when the content actually differs.
                if let Some(h) = hash {
                    match seen.get(window) {
                        Some((prev, _)) if *prev == h => {}
                        _ => {
                            seen.insert(window.clone(), (h, now_utc));
                        }
                    }
                }
                sniffs[i] = (p, sub, spin, quota);
            }
        }
        // Expire prompt captures, but prune pane_seen only by window liveness because its
        // timestamps drive stall detection.
        {
            let live: std::collections::HashSet<&str> =
                windows.iter().map(|w| w.name.as_str()).collect();
            let mut cache = ctx.prompt_cache.lock().await;
            cache.retain(|w, (t, _, _, _, _, _)| {
                live.contains(w.as_str()) && t.elapsed() < SNIFF_LAST_KNOWN
            });
            let mut seen = ctx.pane_seen.lock().await;
            seen.retain(|w, _| live.contains(w.as_str()));
            ctx.quota_deadlines
                .lock()
                .await
                .retain(|w, _| live.contains(w.as_str()));
        }
        let now_utc = chrono::Utc::now();
        let seen = ctx.pane_seen.lock().await;
        let mut quota_deadlines = ctx.quota_deadlines.lock().await;
        for ((li, si, w, _), (found_dialog, found_subagent, found_spinner, found_quota)) in
            candidates.into_iter().zip(sniffs)
        {
            // A quota wall's own "resets in Xh Ym" window is fixed to an absolute deadline the
            // first time it's seen for this window; once that deadline passes, a lingering copy
            // of the same message still inside the (short) pane capture no longer counts.
            let found_quota = gate_quota_reading(&mut quota_deadlines, &w, found_quota, now_utc);
            let s = &mut lanes[li].agent_sessions[si];
            s.subagent_running = found_subagent;
            let (status, reason) = status_from_pane(
                s.status,
                s.ended_turn,
                found_dialog.as_ref().map(|d| d.summary()).as_deref(),
                s.subagent_running.as_deref(),
                found_spinner.as_deref(),
                found_quota.as_deref(),
            );
            s.status = status;
            s.status_reason = reason;
            match found_dialog {
                Some(dialog) => {
                    let summary = dialog.summary();
                    s.last_message = Some(summary.clone());
                    s.pending_prompt = Some(summary);
                    s.pending_dialog = Some(dialog);
                }
                // No dialog: this is where a live-but-frozen agent surfaces as stalled.
                None => {
                    let changed_at = seen.get(&w).map(|&(_, t)| t);
                    if let Some(since) =
                        stall_since(s.status, s.ended_turn, false, changed_at, now_utc)
                    {
                        s.stale = true;
                        s.stalled_since = Some(since);
                        let mins = (now_utc - since).num_minutes().max(0);
                        s.status_reason = Some(format!("pane unchanged for {mins}m"));
                    }
                }
            }
            if s.status_reason.is_none() {
                s.status_reason = Some(transcript_status_reason(s, now_utc));
            }
        }
    }

    // Stamp reasons and attention after all overlays so they describe the final public state.
    {
        let now_utc = chrono::Utc::now();
        for s in lanes.iter_mut().flat_map(|l| l.agent_sessions.iter_mut()) {
            if s.status_reason.is_none() {
                s.status_reason = Some(transcript_status_reason(s, now_utc));
            }
        }
        stamp_attention_kind(lanes);
    }

    // A managed pane becoming idle is the event-driven retry edge for durable mail. This runs
    // after dialog/rate-limit/stall overlays so eligibility reflects the final public state.
    crate::mail::note_eligible_windows(ctx, lanes).await;

    // Diagnostic: attribute any session that vanished since the previous overlay tick, so the
    // intermittent "sessions disappear after idle" report names its own cause in the log.
    diagnose_vanished_sessions(ctx, lanes, live.as_ref()).await;
}

/// The sentinel that closes an injected instruction. Delivery counts as sent once this has left
/// the live composer, exactly as `[END REPOMAIL]` does for fleet mail: an instruction is a whole
/// sentence, so the text itself is too long to watch for reliably.
const INSTRUCT_MARKER: &str = "[END REPOMIND]";

/// Removes control characters and collapses whitespace so composer newlines cannot submit a partial instruction.
fn collapse_instruction(text: &str) -> String {
    text.chars()
        .filter(|value| !value.is_control() || value.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Derive the shared attention word after dialog and stall overlays so clients do not interpret
/// stale intermediate status.
fn stamp_attention_kind(lanes: &mut [Lane]) {
    for s in lanes.iter_mut().flat_map(|l| l.agent_sessions.iter_mut()) {
        s.attention_kind = Some(
            repomon_core::agent::attention::agent_attention(s)
                .as_str()
                .to_string(),
        );
    }
}

/// Lift a tracked quota pause when its reset deadline passes or transcript activity is newer than
/// the detection, regardless of stale pane text.
pub(crate) fn rate_limit_has_lifted(
    detected_at: chrono::DateTime<chrono::Utc>,
    reset_at: Option<chrono::DateTime<chrono::Utc>>,
    last_activity_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    reset_at.is_some_and(|r| now >= r) || last_activity_at > detected_at
}

/// Anchor a quota countdown once per window and suppress it after expiry, while passing open-ended
/// quota readings through unchanged.
pub(crate) fn gate_quota_reading(
    deadlines: &mut std::collections::HashMap<String, chrono::DateTime<chrono::Utc>>,
    window: &str,
    reading: Option<String>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let Some(text) = reading else {
        deadlines.remove(window);
        return None;
    };
    match repomon_core::agent::prompt::parse_reset_duration(&text) {
        None => Some(text),
        Some(duration) => {
            let deadline = *deadlines
                .entry(window.to_string())
                .or_insert_with(|| now + duration);
            if now >= deadline {
                deadlines.remove(window);
                None
            } else {
                Some(text)
            }
        }
    }
}

/// Let dialogs and visible work override transcript status, but demote quiet panes only when
/// Running came from file recency rather than an unfinished turn.
pub(crate) fn status_from_pane(
    base: AgentStatus,
    ended_turn: bool,
    dialog: Option<&str>,
    subagent: Option<&str>,
    spinner: Option<&str>,
    quota: Option<&str>,
) -> (AgentStatus, Option<String>) {
    if let Some(summary) = dialog {
        return (
            AgentStatus::Waiting,
            Some(format!("dialog pending: {summary}")),
        );
    }
    let promotable = matches!(base, AgentStatus::Idle | AgentStatus::Waiting);
    if let Some(sub) = subagent {
        if promotable {
            return (
                AgentStatus::Running,
                Some(format!("subagent running: {sub}")),
            );
        }
    }
    if let Some(spin) = spinner {
        if promotable {
            return (
                AgentStatus::Running,
                Some(format!("spinner on screen: {spin}")),
            );
        }
    }
    // Nothing on the pane is working, and the pane says why: the account's quota for this model
    // is spent. The status is honestly Idle, but "no output for 4m" hides the cause, so name it.
    if let Some(reason) = quota {
        return (AgentStatus::Idle, Some(reason.to_string()));
    }
    // Nothing on the pane says "working". A base of Running that only a file's recency produced
    // (`ended_turn`, see the doc comment) is the one the pane is allowed to overrule.
    if base == AgentStatus::Running && ended_turn && subagent.is_none() && spinner.is_none() {
        return (
            AgentStatus::Idle,
            Some("background file activity only, pane at rest".to_string()),
        );
    }
    (base, None)
}

/// Why a session reads the way it does when nothing on its pane explained it: the transcript
/// and the session's own flags are the whole story. Kept short enough for a pill tooltip.
pub(crate) fn transcript_status_reason(
    s: &repomon_core::model::AgentSession,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let quiet_for = || {
        let mins = (now - s.last_activity_at).num_minutes().max(0);
        if mins >= 1 {
            format!("no output for {mins}m")
        } else {
            let secs = (now - s.last_activity_at).num_seconds().max(0);
            format!("no output for {secs}s")
        }
    };
    if s.inferred {
        return "worktree files changing, agent not identified".to_string();
    }
    if s.external {
        return "session running outside repomon".to_string();
    }
    match s.status {
        AgentStatus::Ended => "process gone".to_string(),
        AgentStatus::RateLimited => match s.resume_at {
            Some(at) => format!("usage limit, auto-continue at {}", at.format("%H:%M UTC")),
            None => "usage limit, waiting for a reset time".to_string(),
        },
        AgentStatus::Waiting => match s.pending_prompt.as_deref() {
            Some(p) => format!("dialog pending: {p}"),
            None => format!("turn ended, {}", quiet_for()),
        },
        AgentStatus::Running => "transcript still being written".to_string(),
        AgentStatus::Idle => quiet_for(),
    }
}

/// Each lane folder in the form the live-process map is keyed by, given each folder and whether
/// its lane is shown as last known. Blocking.
///
/// A folder that has not answered yet, as on a busy machine, is not read: it keeps the form it
/// was last resolved to, so its live agents are still counted and none drops off the list. Only
/// a folder never resolved gets `None`, which skips the count for that lane this round. A lane
/// already shown as last known is not read at all.
fn lane_canonical_paths(lanes: &[(PathBuf, bool)]) -> Vec<Option<PathBuf>> {
    lanes
        .iter()
        .map(|(path, last_known)| {
            if *last_known {
                repomon_core::fs_health::last_canonical(path)
            } else {
                repomon_core::fs_health::canonical(path)
            }
        })
        .collect()
}

/// Keep live and fresh sessions, using managed windows as a backstop and treating a failed process
/// probe as unknown rather than zero.
fn sessions_to_keep(total: usize, alive: Option<usize>, managed_n: usize, fresh: usize) -> usize {
    match alive {
        Some(0) if managed_n == 0 => 0,
        Some(n) => n.max(managed_n).min(total),
        None => managed_n.max(fresh).min(total),
    }
}

/// Expire viewport ownership and capture-cadence boosts after three missed five-second heartbeats.
pub(crate) const VIEWPORT_OWNED_TTL: std::time::Duration = std::time::Duration::from_secs(15);

/// Require a unique pane fingerprint before assigning a transcript to a window; activity rank alone
/// cannot establish identity.
struct BindingCandidate {
    sid: String,
    last_activity: chrono::DateTime<chrono::Utc>,
    /// Normalized pane fingerprints of the transcript's last message ([`message_needles`]);
    /// empty (no message yet / too short) means no evidence - the candidate simply returns
    /// next tick.
    needles: Vec<String>,
    /// The agent kind parsed from the transcript.
    kind: AgentKind,
}

/// Carry candidates, eligible windows, lane headcount, and duplicate stamps for evidence-based
/// binding.
type StampBatch = (
    Vec<BindingCandidate>,
    Vec<(u64, String)>,
    usize,
    Vec<(u64, String)>,
);

/// A lane's transcript↔window pairing for one overlay tick ([`pair_transcripts_to_windows`]).
struct Pairing {
    /// Per input summary (order preserved): its evidence-backed managed window; `None` means
    /// external or still awaiting pane evidence.
    assignment: Vec<Option<String>>,
    /// Transcripts to bind this tick, pending pane confirmation ([`confirmed_stamps`]).
    new_bindings: Vec<BindingCandidate>,
    /// The windows a new binding may land on - everything pass 1 didn't claim, `(window_id,
    /// name)`. Stamps target the window ID: a slot NAME recycled between the probe and the
    /// stamp must not inherit the old transcript's binding.
    probe: Vec<(u64, String)>,
    /// Expose every unclaimed live window as a placeholder, newest window first, including
    /// duplicate-stamp losers.
    unpaired: Vec<String>,
    /// Clear later windows claiming the same session stamp so each transcript retains only its
    /// first window.
    duplicate_stamps: Vec<(u64, String)>,
}

/// Collapse text to lowercase ASCII alphanumerics. Makes fingerprint matching immune to
/// tmux line wrapping, markdown styling (the pane renderer strips `**`/`_` markers), ANSI
/// spacing, and case.
pub(crate) fn normalize_fingerprint(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Minimum normalized length before a fingerprint is distinctive enough to act on.
const FINGERPRINT_MIN: usize = 24;
/// How much of the normalized TAIL to keep - after a long reply scrolls, its tail is what
/// stays visible above the input box.
const FINGERPRINT_LEN: usize = 64;
/// Capture enough scrollback to find a last-message fingerprint after long tool output pushes it
/// off screen.
const STAMP_CONFIRM_CAPTURE_LINES: u32 = 500;

/// The pane fingerprint of a transcript's last message, or `None` when there is no message
/// or it is too short to be distinctive.
pub(crate) fn message_fingerprint(last_message: Option<&str>) -> Option<String> {
    let n = normalize_fingerprint(last_message?);
    if n.len() < FINGERPRINT_MIN {
        return None;
    }
    // Byte slicing is safe: the normalized form is pure ASCII.
    Some(n[n.len().saturating_sub(FINGERPRINT_LEN)..].to_string())
}

/// Whether this agent paints its conversation and a status sidebar as columns of one grid.
/// OpenCode does, so the pane interleaves sidebar text between a reply's wrapped lines and the
/// whole-message fingerprint is never a contiguous run. Measured on a live OpenCode window: the
/// whole-message needle was absent from its own pane while every complete line was present.
pub(crate) fn grid_columns(kind: &str) -> bool {
    kind == "opencode"
}

/// Every needle that can identify one message on a pane. The whole message's tail always, plus
/// each complete line for a grid agent, which stays subject to the same one-to-one session and
/// peer-window checks as any other needle.
pub(crate) fn message_needles(kind: &str, message: &str) -> Vec<String> {
    let mut needles: Vec<String> = message_fingerprint(Some(message)).into_iter().collect();
    if grid_columns(kind) {
        for line in message
            .lines()
            .filter_map(|line| message_fingerprint(Some(line)))
        {
            if !needles.contains(&line) {
                needles.push(line);
            }
        }
    }
    needles
}

/// A pane as the fingerprint matcher must see it. Captures carry SGR escapes (`capture-pane -e`)
/// whose parameters are alphanumeric, so they survive normalization and splice digits into the
/// text; remove them before normalizing or a mid-message color change breaks the match.
pub(crate) fn pane_haystack(pane: &str) -> String {
    normalize_fingerprint(&repomon_core::agent::text::strip_ansi(pane))
}

fn managed_session_key(window: &str) -> String {
    format!("win:{window}")
}

/// Candidate persistence identities in precedence order. A managed agent's window identity is
/// stable across overlay refreshes and daemon restarts even when its backend has no transcript.
/// The transcript id remains a fallback so labels/orders written by older releases still apply.
fn session_identity_keys(session: &repomon_core::model::AgentSession) -> Vec<String> {
    let mut keys = Vec::with_capacity(2);
    if let Some(window) = &session.tmux_window {
        keys.push(managed_session_key(window));
    }
    if let Some(session_id) = &session.session_id
        && !keys.iter().any(|key| key == session_id)
    {
        keys.push(session_id.clone());
    }
    keys
}

fn finish_session_labels(
    ctx: &Ctx,
    session: &mut repomon_core::model::AgentSession,
    labels: &HashMap<String, String>,
    generated_labels: &HashMap<String, String>,
    prompt: Option<String>,
) {
    let keys = session_identity_keys(session);
    session.custom_label = keys.iter().find_map(|key| labels.get(key).cloned());
    session.generated_label = keys
        .iter()
        .find_map(|key| generated_labels.get(key).cloned());

    let Some(key) = keys.first().cloned() else {
        return;
    };
    let Some(prompt) = prompt.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    if session.custom_label.is_none()
        && session.generated_label.is_none()
        && keys.iter().all(|candidate| !labels.contains_key(candidate))
        && keys
            .iter()
            .all(|candidate| !generated_labels.contains_key(candidate))
    {
        schedule_local_naming(ctx, key, prompt);
    }
}

/// Asks the local model to name a session, at most once at a time and never in a retry loop.
/// Called for every unnamed session on every fleet refresh, so the refusal path must stay cheap:
/// a config read and one lock, with no task spawned unless the session is admitted.
fn schedule_local_naming(ctx: &Ctx, key: String, prompt: String) {
    use crate::session_naming::{Outcome, machine_is_busy};

    // A writer holding the config lock just defers naming to a later refresh.
    if !ctx
        .config
        .try_read()
        .is_ok_and(|config| config.session_naming)
    {
        return;
    }
    let gate = ctx.naming.clone();
    if !gate.admit(&key, std::time::Instant::now()) {
        return;
    }
    let store = ctx.store.clone();
    tokio::spawn(async move {
        let _slot = gate.slot().await;
        // Checked once the slot is ours: the wait may have been long, and a naming burst must
        // not land on a machine whose agents are already short of CPU.
        let outcome = if machine_is_busy() {
            tracing::debug!("Local LLM naming deferred for {key}: the machine is busy");
            Outcome::Deferred
        } else {
            match repomon_core::local_llm::generate_session_slug_async(prompt).await {
                Ok(slug) => match store.set_session_generated_label(key.clone(), slug).await {
                    Ok(()) => Outcome::Named,
                    Err(error) => {
                        tracing::warn!("Local LLM label persistence failed for {key}: {error}");
                        Outcome::Failed
                    }
                },
                Err(error) if repomon_core::local_llm::is_model_unavailable(&error) => {
                    tracing::warn!(
                        "Local LLM naming paused, the model could not be obtained: {error}"
                    );
                    Outcome::ModelUnavailable
                }
                Err(error) => {
                    tracing::warn!("Local LLM naming failed for {key}: {error}");
                    Outcome::Failed
                }
            }
        };
        gate.finish(&key, outcome, std::time::Instant::now());
    });
}

async fn reset_managed_session_labels(ctx: &Ctx, key: &str) {
    if let Err(error) = ctx.store.set_session_label(key.to_string(), None).await {
        tracing::warn!("failed to clear reused session label {key}: {error}");
    }
    if let Err(error) = ctx
        .store
        .clear_session_generated_label(key.to_string())
        .await
    {
        tracing::warn!("failed to clear reused generated label {key}: {error}");
    }
}

/// Apply the persisted tab order stably, appending unspecified sessions in their existing wire
/// order.
fn apply_session_order(sessions: &mut [repomon_core::model::AgentSession], order: &[String]) {
    let position: std::collections::HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(i, sid)| (sid.as_str(), i))
        .collect();
    sessions.sort_by_key(|session| {
        session_identity_keys(session)
            .iter()
            .find_map(|key| position.get(key.as_str()).copied())
            .unwrap_or(usize::MAX)
    });
}

/// Return only one-to-one pane-fingerprint matches; ambiguous candidates remain unbound until a
/// later scan.
fn confirmed_stamps(
    cands: &[BindingCandidate],
    panes: &[(u64, String, String)],
) -> Vec<(u64, String, String, AgentKind)> {
    // Every candidate↔pane hit, as (candidate index, pane index). A candidate offering several
    // needles still contributes at most one hit per pane.
    let mut hits: Vec<(usize, usize)> = Vec::new();
    for (ci, c) in cands.iter().enumerate() {
        for (pi, (_, _, text)) in panes.iter().enumerate() {
            if c.needles
                .iter()
                .any(|needle| text.contains(needle.as_str()))
            {
                hits.push((ci, pi));
            }
        }
    }
    // Keep only 1:1 matches - a candidate seen in several panes, or a pane claimed by
    // several candidates, proves nothing yet.
    hits.iter()
        .filter(|&&(ci, pi)| {
            hits.iter().filter(|(c, _)| *c == ci).count() == 1
                && hits.iter().filter(|(_, p)| *p == pi).count() == 1
        })
        .map(|&(ci, pi)| {
            let (wid, name, _) = &panes[pi];
            (
                *wid,
                name.clone(),
                cands[ci].sid.clone(),
                cands[ci].kind.clone(),
            )
        })
        .collect()
}

/// Allow binding without pane evidence only in a single-window lane, because partial snapshots can
/// omit an existing stamp.
fn direct_bind_allowed(cands_len: usize, probe_len: usize, lane_window_count: usize) -> bool {
    cands_len == 1 && probe_len == 1 && lane_window_count == 1
}

/// Unknown creation time is insufficient evidence to attach any transcript.
fn activity_belongs_to_window(
    activity: chrono::DateTime<chrono::Utc>,
    started: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    started.is_some_and(|start| activity >= start)
}

#[cfg(test)]
fn pair_transcripts_to_windows(
    summaries: &[agent::TranscriptSummary],
    windows: &[agent::WindowMeta],
    now: chrono::DateTime<chrono::Utc>,
) -> Pairing {
    let starts = windows
        .iter()
        .map(|w| (w.wid, chrono::DateTime::UNIX_EPOCH))
        .collect();
    pair_transcripts_to_windows_with_ages(summaries, windows, now, &starts)
}

/// Keep durable bindings until unique pane evidence confirms a replacement, preserving identity
/// across activity-rank changes and restarts.
fn pair_transcripts_to_windows_with_ages(
    summaries: &[agent::TranscriptSummary],
    windows: &[agent::WindowMeta],
    now: chrono::DateTime<chrono::Utc>,
    starts: &HashMap<u64, chrono::DateTime<chrono::Utc>>,
) -> Pairing {
    let is_fresh =
        |s: &agent::TranscriptSummary| (now - s.last_activity).num_seconds() < RECENTLY_ACTIVE_SECS;
    // Pass 1 - sticky identity, tentatively: each window claims the kept transcript its
    // `@repomon_session` names.
    let mut claim: Vec<Option<usize>> = vec![None; windows.len()];
    let mut claimed = vec![false; summaries.len()];
    // The first window owns each raw session stamp, even if the transcript aged out; queue
    // duplicate claimants for clearing.
    let mut first_window_for_sid: HashMap<&str, usize> = HashMap::new();
    let mut duplicate_stamps: Vec<(u64, String)> = Vec::new();
    for (wi, w) in windows.iter().enumerate() {
        let Some(sid) = &w.session else { continue };
        match first_window_for_sid.entry(sid.as_str()) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(wi);
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                duplicate_stamps.push((w.wid, w.name.clone()));
                continue;
            }
        }
        if let Some(si) = summaries
            .iter()
            .position(|s| s.session_id.as_deref() == Some(sid.as_str()))
        {
            if !activity_belongs_to_window(summaries[si].last_activity, starts.get(&w.wid).copied())
            {
                duplicate_stamps.push((w.wid, w.name.clone()));
                continue;
            }
            if !claimed[si] {
                claim[wi] = Some(si);
                claimed[si] = true;
            }
        }
    }
    // Honor pass 1's claims for DISPLAY. A window's `@repomon_session` stamp is durable
    // ground truth - going idle is not going dead, so a valid claim is never un-displayed
    // just because its transcript stopped writing for a moment.
    let mut assignment: Vec<Option<String>> = vec![None; summaries.len()];
    let mut has_display = vec![false; windows.len()];
    for (wi, c) in claim.iter().enumerate() {
        if let Some(si) = c {
            assignment[*si] = Some(windows[wi].name.clone());
            has_display[wi] = true;
        }
    }
    // Offer the warmest quiet bindings for supersession when fresh transcripts outnumber free
    // windows; retain their displayed identity until pane evidence confirms a replacement.
    let mut released: std::collections::HashSet<usize> = std::collections::HashSet::new();
    {
        let fresh_unclaimed = summaries
            .iter()
            .enumerate()
            .filter(|(i, s)| !claimed[*i] && is_fresh(s))
            .count();
        let mut free_n = claim.iter().filter(|c| c.is_none()).count();
        if fresh_unclaimed > free_n {
            let mut stale_wis: Vec<usize> = (0..windows.len())
                .filter(|&wi| claim[wi].is_some_and(|si| !is_fresh(&summaries[si])))
                .collect();
            stale_wis
                .sort_by_key(|&wi| std::cmp::Reverse(summaries[claim[wi].unwrap()].last_activity));
            for wi in stale_wis {
                if fresh_unclaimed <= free_n {
                    break;
                }
                released.insert(wi);
                free_n += 1;
            }
        }
    }
    // Unclaimed windows stay placeholders and supersession candidates keep their displayed binding
    // until evidence establishes a durable stamp.
    let mut free: Vec<usize> = (0..windows.len())
        .filter(|&i| !has_display[i] || released.contains(&i))
        .collect();
    free.sort_by_key(|&i| (windows[i].session.is_some(), windows[i].wid));
    let probe: Vec<(u64, String)> = free
        .iter()
        .map(|&i| (windows[i].wid, windows[i].name.clone()))
        .collect();
    // `summaries` is newest-first, so nominate at most one transcript per free window.
    let chosen: Vec<usize> = (0..summaries.len())
        .filter(|&i| assignment[i].is_none())
        .take(free.len())
        .collect();
    let has_never_bound_window = free.iter().any(|&i| windows[i].session.is_none());
    let mut new_bindings = Vec::new();
    for &si in &chosen {
        // Nominate fresh transcripts or fingerprinted quiet transcripts for unstamped windows;
        // neither stale bindings nor fingerprint-free guesses may claim a window.
        if let Some(sid) = &summaries[si].session_id {
            let needles = summaries[si]
                .last_message
                .as_deref()
                .map_or_else(Vec::new, |message| {
                    message_needles(summaries[si].kind.as_str().as_ref(), message)
                });
            let nominate =
                is_fresh(&summaries[si]) || (has_never_bound_window && !needles.is_empty());
            if nominate
                && free.iter().any(|&wi| {
                    activity_belongs_to_window(
                        summaries[si].last_activity,
                        starts.get(&windows[wi].wid).copied(),
                    )
                })
            {
                new_bindings.push(BindingCandidate {
                    sid: sid.clone(),
                    last_activity: summaries[si].last_activity,
                    needles,
                    kind: summaries[si].kind.clone(),
                });
            }
        }
    }
    // A released-but-displayed window is NOT unpaired - it already has a real, still-shown
    // binding above and must not also render as a placeholder tab.
    let mut unpaired: Vec<&agent::WindowMeta> = windows
        .iter()
        .zip(&has_display)
        .filter(|(_, d)| !**d)
        .map(|(w, _)| w)
        .collect();
    unpaired.sort_by_key(|w| std::cmp::Reverse(w.wid));
    Pairing {
        assignment,
        new_bindings,
        probe,
        unpaired: unpaired.into_iter().map(|w| w.name.clone()).collect(),
        duplicate_stamps,
    }
}

/// Preserve summaries bound to live windows before filling the newest-first quota, so newer
/// external transcripts cannot hide managed agents.
fn select_kept_summaries(
    summaries: Vec<agent::TranscriptSummary>,
    bound: &std::collections::HashSet<String>,
    keep: usize,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<agent::TranscriptSummary> {
    if keep == 0 && bound.is_empty() {
        return Vec::new();
    }
    if summaries.len() <= keep && bound.is_empty() {
        return summaries;
    }
    let is_fresh =
        |s: &agent::TranscriptSummary| (now - s.last_activity).num_seconds() < RECENTLY_ACTIVE_SECS;
    // Protect both live bindings and actively writing transcripts; a stale binding must not
    // displace the only active session.
    let (mut out, rest): (Vec<_>, Vec<_>) = summaries.into_iter().partition(|s| {
        (keep > 0 && is_fresh(s)) || s.session_id.as_ref().is_some_and(|id| bound.contains(id))
    });
    let take_rest = keep.saturating_sub(out.len());
    out.extend(rest.into_iter().take(take_rest));
    out.sort_by_key(|s| std::cmp::Reverse(s.last_activity));
    out
}

/// The fit-arbitration-relevant slice of one session, snapshotted so [`fit_allowed`] is a pure
/// function over plain data (and unit-testable without a live `Ctx`).
struct SessSnapshot {
    /// True for the local TUI connection; false for a remote (companion) connection.
    local: bool,
    /// The window this session focuses, if any (with its lane, unused by the arbitration).
    focus: Option<(repomon_core::model::LaneId, String)>,
    /// Other agent windows visible in the same multi-pane viewport.
    fit_windows: Vec<String>,
    /// When this session last (re)asserted its viewport - its ownership beat's freshness clock.
    focus_at: Option<std::time::Instant>,
    /// When this session last drove an agent (for remote-vs-remote last-interaction-wins).
    last_interaction: Option<std::time::Instant>,
}

async fn sess_snapshot(sess: &ConnSession) -> SessSnapshot {
    // Bind each guard to its own local so it drops before the next lock: a struct literal would
    // otherwise hold all three session guards live at once across the `.await`s (a lock-order
    // footgun). Order doesn't matter here since they never overlap.
    let local = sess.is_local();
    let focus = sess.viewport_focus.lock().await.clone();
    let fit_windows = sess.viewport_fit_windows.lock().await.clone();
    let focus_at = *sess.viewport_focus_at.lock().await;
    let last_interaction = *sess.last_interaction.lock().await;
    SessSnapshot {
        local,
        focus,
        fit_windows,
        focus_at,
        last_interaction,
    }
}

/// Snapshot every live session EXCEPT `caller_id` (the fit's caller never blocks itself).
async fn other_session_snapshots(ctx: &Ctx, caller_id: u64) -> Vec<SessSnapshot> {
    let sessions: Vec<Arc<ConnSession>> = ctx
        .sessions
        .lock()
        .await
        .values()
        .filter(|s| s.id != caller_id)
        .cloned()
        .collect();
    let mut out = Vec::with_capacity(sessions.len());
    for s in &sessions {
        out.push(sess_snapshot(s).await);
    }
    out
}

/// Honor fresh viewport claims with local precedence, permitting a newer caller claim at equal
/// transport priority before comparing remote interaction times.
fn fit_allowed(
    caller: &SessSnapshot,
    others: &[SessSnapshot],
    window: &str,
    now: std::time::Instant,
) -> bool {
    for o in others {
        if !fit_claims_window(o, window, now) {
            continue;
        }

        // A newer viewport claim may supersede an equal-priority owner, but remote claims cannot
        // displace local ownership.
        let caller_claim_is_newer = fit_claims_window(caller, window, now)
            && match (caller.focus_at, o.focus_at) {
                (Some(mine), Some(theirs)) => mine > theirs,
                _ => false,
            };
        if caller_claim_is_newer && (caller.local || !o.local) {
            continue;
        }
        if o.local {
            return false; // rule 1: TUI precedence
        }
        // rule 2: a remote peer wins only if it drove the agent more recently than the caller.
        let peer_newer = match (o.last_interaction, caller.last_interaction) {
            (Some(peer), Some(mine)) => peer > mine,
            (Some(_), None) => true, // peer has driven, caller never has → peer is newer
            (None, _) => false,      // peer never drove → it doesn't outrank the caller
        };
        if peer_newer {
            return false;
        }
    }
    true
}

fn fit_claims_window(session: &SessSnapshot, window: &str, now: std::time::Instant) -> bool {
    let visible = session.focus.as_ref().is_some_and(|(_, w)| w == window)
        || session.fit_windows.iter().any(|w| w == window);
    visible
        && session
            .focus_at
            .is_some_and(|at| now.duration_since(at) < VIEWPORT_OWNED_TTL)
}

/// How long a managed agent's pane must sit unchanged - with no dialog up and its turn not
/// ended - before the session reads as stalled.
const STALL_AFTER_MINS: i64 = 5;

/// When a sniffed session counts as stalled, returns the stall's start (the pane's last
/// change). A stall is: Running mid-tool with no dialog on screen, a turn that did NOT end,
/// and a pane frozen for [`STALL_AFTER_MINS`]. `None` = not stalled.
fn stall_since(
    status: AgentStatus,
    ended_turn: bool,
    has_dialog: bool,
    pane_changed_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if has_dialog || ended_turn || status != AgentStatus::Running {
        return None;
    }
    pane_changed_at.filter(|&t| now - t >= chrono::Duration::minutes(STALL_AFTER_MINS))
}

/// A stable identity for a surfaced session: its transcript id, else `win:<window>` (a managed
/// placeholder with no transcript yet) or `inferred:<wt>` (a file-activity session).
pub(crate) fn sess_key(s: &repomon_core::model::AgentSession) -> String {
    if let Some(id) = &s.session_id {
        id.clone()
    } else if s.inferred {
        format!("inferred:{}", s.worktree_id.unwrap_or(0))
    } else if let Some(w) = &s.tmux_window {
        format!("win:{w}")
    } else {
        "unknown".to_string()
    }
}

/// Explain vanished sessions using process evidence rather than window pairing, which can change
/// during a normal multi-agent exit.
async fn diagnose_vanished_sessions(
    ctx: &Ctx,
    lanes: &[Lane],
    live: Option<&std::collections::HashMap<std::path::PathBuf, usize>>,
) {
    let current: std::collections::HashMap<
        repomon_core::model::LaneId,
        Vec<crate::OverlaySession>,
    > = lanes
        .iter()
        .map(|lane| {
            let recs = lane
                .agent_sessions
                .iter()
                .map(|s| crate::OverlaySession {
                    key: sess_key(s),
                    external: s.external,
                    inferred: s.inferred,
                    window: s.tmux_window.clone(),
                    manifest: s.manifest_path.clone(),
                    worktree: lane.worktree.path.clone(),
                })
                .collect();
            (lane.id, recs)
        })
        .collect();

    let cutoff = chrono::Utc::now() - chrono::Duration::hours(SESSION_WINDOW_HOURS);
    let mut prev_map = ctx.last_overlay_sessions.lock().await;
    for lane in lanes {
        let cur = &current[&lane.id];
        let Some(prev) = prev_map.get(&lane.id) else {
            continue;
        };
        // The worktree's live `claude` count - the process-first liveness signal.
        let alive = live.and_then(|m| {
            lane.worktree
                .path
                .canonicalize()
                .ok()
                .map(|k| m.get(&k).copied().unwrap_or(0))
        });
        for p in prev {
            if cur.iter().any(|c| c.key == p.key) {
                continue;
            }
            let reason = vanish_reason(p, alive, cutoff);
            tracing::debug!(
                target: "repomon::overlay",
                lane = lane.id,
                session = %p.key,
                external = p.external,
                inferred = p.inferred,
                window = ?p.window,
                alive = ?alive,
                sessions = cur.len(),
                reason,
                "session vanished"
            );
        }
    }
    *prev_map = current;
}

/// Attribute a vanished session from the worktree's live-`claude` count (`alive`) and the
/// transcript age. See [`diagnose_vanished_sessions`] for the reason vocabulary.
fn vanish_reason(
    p: &crate::OverlaySession,
    alive: Option<usize>,
    cutoff: chrono::DateTime<chrono::Utc>,
) -> &'static str {
    if p.inferred {
        return "inferred-expired";
    }
    match alive {
        Some(0) => "process-exited",
        None => "probe-unavailable",
        Some(_) => {
            // A `claude` is alive in this worktree, yet this row dropped. Did its transcript age
            // past the 6h window (the gate hiding a live agent), or drop for another reason?
            let aged = std::fs::metadata(&p.manifest)
                .and_then(|m| m.modified())
                .ok()
                .map(|t| chrono::DateTime::<chrono::Utc>::from(t) < cutoff)
                .unwrap_or(false);
            if aged {
                "transcript-aged-out"
            } else {
                "alive-but-dropped"
            }
        }
    }
}

/// List the subdirectories of `start` (default: the user's home) for the repo browser, marking
/// which are git repos and which are already registered.
fn browse_dir(start: Option<PathBuf>, added: &std::collections::HashSet<PathBuf>) -> BrowseResult {
    let path = start.filter(|p| p.is_dir()).unwrap_or_else(config::home);
    let path = path.canonicalize().unwrap_or(path);
    let parent = path.parent().map(Path::to_path_buf);

    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&path) {
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let name = match p.file_name().and_then(|s| s.to_str()) {
                Some(n) if !n.starts_with('.') => n.to_string(),
                _ => continue, // skip hidden / non-utf8
            };
            let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
            let is_repo = p.join(".git").exists();
            let is_added = added.contains(&canon) || added.contains(&p);
            entries.push(BrowseEntry {
                name,
                path: p,
                is_repo,
                added: is_added,
            });
        }
    }
    // Repos first, then plain dirs; alphabetical within each.
    entries.sort_by(|a, b| {
        b.is_repo
            .cmp(&a.is_repo)
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    BrowseResult {
        path,
        parent,
        entries,
    }
}

/// Built-in agent kinds with a fixed binary name. Claude is handled separately (one variant
/// per detected config dir). These names can't be used for a custom agent.
const BUILTIN_AGENTS: [&str; 6] = [
    "codex",
    "hermes",
    "opencode",
    "antigravity",
    "aider",
    "cursor",
];

/// A name is reserved (can't be added/removed as a custom) if it's a fixed built-in or one of
/// the autodetected Claude variants (claude-code, claude-work, …).
fn is_builtin(name: &str) -> bool {
    BUILTIN_AGENTS.contains(&name)
        || agent::claude::agent_variants()
            .iter()
            .any(|(n, _)| n == name)
}

/// Resume with the session's account and configured launch flags, falling back to an
/// account-qualified Claude command.
fn adopt_base_command(
    default_agent: &Option<String>,
    customs: &HashMap<String, String>,
    config_dir: &Option<PathBuf>,
) -> String {
    let want = config_dir
        .as_ref()
        .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()));
    // Prefer the configured default agent, then autodetected variants, then customs.
    let mut candidates: Vec<String> = Vec::new();
    if let Some(name) = default_agent {
        if let Some(c) = customs.get(name) {
            candidates.push(c.clone());
        } else if let Some((_, c)) = agent::claude::agent_variants()
            .into_iter()
            .find(|(n, _)| n == name)
        {
            candidates.push(c);
        }
    }
    candidates.extend(agent::claude::agent_variants().into_iter().map(|(_, c)| c));
    candidates.extend(customs.values().cloned());

    pick_for_account(&candidates, &want).unwrap_or_else(|| {
        // Build via `launch_command` so the fallback is immune to the daemon's own
        // CLAUDE_CONFIG_DIR: the default account unsets it (`env -u …`), variants pin their dir.
        let default = agent::claude::default_config_base();
        agent::claude::launch_command(config_dir.as_deref().unwrap_or(&default))
    })
}

/// Resolve the shell-quoted account assignment and normalize the default config directory to no
/// account override.
fn command_account(cmd: &str) -> Option<PathBuf> {
    let dir = PathBuf::from(config_dir_arg(cmd)?);
    let dir = dir.canonicalize().unwrap_or(dir);
    let default = agent::claude::default_config_base();
    let default = default.canonicalize().unwrap_or(default);
    (dir != default).then_some(dir)
}

/// Parse the leading account assignment with shell quoting so config directories containing spaces
/// remain intact.
fn config_dir_arg(cmd: &str) -> Option<String> {
    const KEY: &str = "CLAUDE_CONFIG_DIR=";
    let mut from = 0;
    loop {
        let at = from + cmd[from..].find(KEY)?;
        // Only a real leading assignment (start of command, or right after whitespace).
        if at == 0 || cmd.as_bytes()[at - 1].is_ascii_whitespace() {
            return Some(unquote_shell_word(&cmd[at + KEY.len()..]));
        }
        from = at + KEY.len();
    }
}

/// Read and unquote one shell word from the front of `s`, honoring the single-quote grouping and
/// `'\''` escaping [`shell_quote`] emits; an unquoted word ends at the first whitespace.
fn unquote_shell_word(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            c if c.is_whitespace() => break,
            '\'' => {
                chars.next();
                for c in chars.by_ref() {
                    if c == '\'' {
                        break; // closing quote
                    }
                    out.push(c);
                }
            }
            '\\' => {
                chars.next(); // escape: next char is literal
                if let Some(c) = chars.next() {
                    out.push(c);
                }
            }
            _ => {
                out.push(c);
                chars.next();
            }
        }
    }
    out
}

/// The first claude command from `candidates` whose account matches `want`.
fn pick_for_account(candidates: &[String], want: &Option<PathBuf>) -> Option<String> {
    candidates
        .iter()
        .find(|c| program_of(c) == Some("claude") && &command_account(c) == want)
        .cloned()
}

/// Does a token look like a leading `VAR=value` env assignment (e.g. `CLAUDE_CONFIG_DIR=…`)?
fn is_env_assignment(tok: &str) -> bool {
    match tok.split_once('=') {
        Some((k, _)) => !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
        None => false,
    }
}

/// The program a command runs, skipping a leading env prefix so both `CLAUDE_CONFIG_DIR=… claude`
/// and `env -u CLAUDE_CONFIG_DIR claude` (the default account's launch, which *unsets* the var)
/// resolve to `claude`.
fn program_of(command: &str) -> Option<&str> {
    let mut toks = command.split_whitespace().peekable();
    // A leading `env [-i] [-u NAME]… [NAME=val]… program` - skip `env` and its options/
    // assignments (note `-u` takes a NAME argument) so the real program surfaces.
    if toks.peek() == Some(&"env") {
        toks.next();
        while let Some(&t) = toks.peek() {
            if t == "-u" {
                toks.next(); // the flag
                toks.next(); // its NAME argument
            } else if t.starts_with('-') || is_env_assignment(t) {
                toks.next();
            } else {
                break;
            }
        }
        return toks.next();
    }
    // Otherwise skip leading `VAR=val` assignments.
    toks.find(|t| !is_env_assignment(t))
}

/// Look up an agent kind recorded on a specific window, if present.
fn window_meta_kind(
    lane_windows: &[repomon_core::agent::WindowMeta],
    window_name: &str,
) -> Option<AgentKind> {
    lane_windows
        .iter()
        .find(|w| w.name == window_name)
        .and_then(|w| w.agent_kind.as_deref())
        .map(AgentKind::from_kind_str)
}

/// The agent kind repomon last spawned in a lane (from its persisted meta), defaulting to "unknown"
/// when nothing was recorded - used as fallback to label a window-only placeholder session.
fn lane_meta_kind(
    metas: &[repomon_core::model::LaneMeta],
    lane_id: repomon_core::model::LaneId,
) -> AgentKind {
    metas
        .iter()
        .find(|m| m.id == lane_id)
        .and_then(|m| m.agent_kind.clone())
        .map(|k| AgentKind::from_kind_str(&k))
        .unwrap_or_else(|| AgentKind::from_kind_str("unknown"))
}

/// Expose live managed windows before their transcripts exist without labeling them as inferred or
/// external.
fn window_placeholder_session(lane: &Lane, kind: AgentKind, window: String) -> AgentSession {
    AgentSession {
        id: 0,
        agent: kind,
        repo_id: lane.repo.id,
        worktree_id: Some(lane.worktree.id),
        started_at: lane.last_activity_at,
        last_activity_at: lane.last_activity_at,
        ended_at: None,
        manifest_path: std::path::PathBuf::new(),
        tool_call_count: 0,
        title: None,
        status: AgentStatus::Idle,
        external: false,
        session_id: None,
        resume_at: None,
        inferred: false,
        tmux_window: Some(window),
        last_message: None,
        pending_prompt: None,
        pending_dialog: None,
        stale: false,
        stalled_since: None,
        subagent_running: None,
        status_reason: None,
        attention_kind: None,
        ended_turn: true,
        gate: None,
        config_dir: None,
        custom_label: None,
        generated_label: None,
    }
}

/// Accept only nonempty alphanumeric, underscore, or hyphen session ids to prevent shell injection
/// in resume commands.
/// The window an `agent.*` call addresses: the caller's `window`, or the lane's first agent
/// window when it names none.
///
/// The window must belong to `lane_id`, so a call scoped to one lane cannot reach another lane's
/// agent or shell. The lane's own plain shell windows (`term-<lane>-<n>`) are accepted, from a
/// paired device too: the iOS app shows and types into a lane's terminals, and a paired device
/// is already trusted to drive that lane's agents.
fn lane_window(
    lane_id: repomon_core::model::LaneId,
    window: Option<String>,
) -> Result<String, RpcError> {
    let window = window.unwrap_or_else(|| TmuxRuntime::window_name(lane_id));
    if TmuxRuntime::parse_lane_window(&window).is_some_and(|(lane, _)| lane == lane_id) {
        return Ok(window);
    }
    if TmuxRuntime::parse_term_window(&window) == Some(lane_id) {
        return Ok(window);
    }
    Err(RpcError::invalid_params(
        "window does not belong to lane_id",
    ))
}

/// The command to run for an agent name that is neither a built-in kind nor registered in the
/// config.
///
/// A managed window's command line is handed to a shell, and `agent.spawn` and `agent.adopt` are
/// reachable by paired remote devices and, through the fleet tools, by agents. Running such a
/// name as given let any of them execute an arbitrary shell command with no agent and no
/// permission dialog in between. So a remote caller may only name agents that already exist on
/// this machine, and a local caller may name a program directly but never a shell fragment.
/// Registering a command (`agent.add`, or `[agents]` in config.toml) stays local-only and is the
/// way to run anything with arguments.
fn unregistered_agent_command<'a>(
    name: &'a str,
    caller: &crate::conn::ConnKind,
    role: &crate::roles::ConnRole,
) -> Result<&'a str, RpcError> {
    if matches!(caller, crate::conn::ConnKind::Remote { .. })
        || !matches!(role, crate::roles::ConnRole::Local)
    {
        return Err(RpcError::invalid_params(format!(
            "unknown agent '{name}': add it on the computer running Repomon first"
        )));
    }
    if !plain_program_name(name) {
        return Err(RpcError::invalid_params(format!(
            "unknown agent '{name}': not a registered agent or a plain program name"
        )));
    }
    Ok(name)
}

/// A bare program name or path with nothing a shell would interpret: no whitespace, quoting,
/// substitution, redirection, separators or leading dash.
fn plain_program_name(s: &str) -> bool {
    let allowed = |c: char| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '.' | '/' | '+' | '@')
            // Drive letters and separators in a Windows path, where no shell is involved.
            || (cfg!(windows) && matches!(c, ':' | '\\'))
    };
    !s.is_empty() && !s.starts_with('-') && s.chars().all(allowed)
}

fn valid_session_id(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Reuse the last successful window snapshot after probe failure so transient errors cannot detach
/// clients or create false external sessions.
fn resolve_windows<T: Clone>(
    fresh: Result<Vec<T>, String>,
    last_good: &mut Vec<T>,
    empty_misses: &mut u8,
) -> Vec<T> {
    match fresh {
        // Transient probe fault (fork/connection): reuse last-good; don't touch the empty counter.
        Err(_) => last_good.clone(),
        // Require consecutive empty probes before discarding a nonempty snapshot, avoiding false
        // exits during a server bounce.
        Ok(w) if w.is_empty() && !last_good.is_empty() => {
            *empty_misses = empty_misses.saturating_add(1);
            if *empty_misses >= EMPTY_WINDOWS_CONFIRM {
                last_good.clear();
                Vec::new()
            } else {
                last_good.clone()
            }
        }
        Ok(w) => {
            *empty_misses = 0;
            *last_good = w.clone();
            w
        }
    }
}

/// Consecutive empty `list_windows` results before we believe the tmux server genuinely has no
/// windows (vs. a transient bounce).
const EMPTY_WINDOWS_CONFIRM: u8 = 2;

/// Retain per-path results after scan-task failure so one failed scan cannot erase the fleet.
fn reuse_per_path_on_failure<T: Clone>(
    fresh: Result<Vec<Vec<T>>, String>,
    paths: &[std::path::PathBuf],
    last_good: &mut HashMap<std::path::PathBuf, Vec<T>>,
) -> Vec<Vec<T>> {
    match fresh {
        Ok(per_lane) => {
            for (p, v) in paths.iter().zip(&per_lane) {
                last_good.insert(p.clone(), v.clone());
            }
            per_lane
        }
        Err(_) => paths
            .iter()
            .map(|p| last_good.get(p).cloned().unwrap_or_default())
            .collect(),
    }
}

/// How many supported agent CLI processes have each working directory. The count bounds how many
/// session records remain live after a CLI exits but leaves durable state behind.
#[cfg(all(unix, not(target_os = "linux")))]
fn live_claude_cwds() -> Option<HashMap<PathBuf, usize>> {
    use repomon_core::process::{PROBE_DEADLINE, output_with_deadline};
    use std::process::Command;
    // Use untruncated `ps` executable paths because kernel process names can differ from executable
    // basenames. Bounded, and a `ps` that failed is no answer at all: reading its empty output as
    // "no agent processes" would truncate every lane's sessions.
    let ps = output_with_deadline(
        Command::new("ps").args(["-axww", "-o", "pid=,comm="]),
        PROBE_DEADLINE,
    )
    .ok()?;
    if !ps.status.success() {
        return None;
    }
    let pids: Vec<String> = std::str::from_utf8(&ps.stdout)
        .ok()?
        .lines()
        .filter_map(|line| {
            let (pid, comm) = line.trim_start().split_once(char::is_whitespace)?;
            let base = comm.trim().rsplit('/').next().unwrap_or("");
            AGENT_PROCESS_NAMES.contains(&base).then(|| pid.to_string())
        })
        .collect();
    let mut counts: HashMap<PathBuf, usize> = HashMap::new();
    if pids.is_empty() {
        return Some(counts);
    }
    // One lsof call listing just each process's cwd (one `n<path>` line per process).
    let lsof = output_with_deadline(
        Command::new("lsof")
            .args(["-a", "-d", "cwd", "-Fn", "-p"])
            .arg(pids.join(",")),
        PROBE_DEADLINE,
    )
    .ok()?;
    for line in std::str::from_utf8(&lsof.stdout).unwrap_or("").lines() {
        if let Some(name) = line.strip_prefix('n') {
            let p = PathBuf::from(name);
            let key = p.canonicalize().unwrap_or(p);
            *counts.entry(key).or_insert(0) += 1;
        }
    }
    Some(counts)
}

/// The agent CLIs whose processes bound how many sessions stay live.
#[cfg(unix)]
const AGENT_PROCESS_NAMES: [&str; 6] = ["claude", "opencode", "agy", "codex", "hermes", "cursor"];

/// Linux variant: scan `/proc` directly - always present, no `ps`/`lsof` dependency, and
/// cheaper than either. One pass for every name: walking `/proc` once per name read `comm` (and
/// often `cmdline`) of every process on the machine six times per probe.
#[cfg(target_os = "linux")]
fn live_claude_cwds() -> Option<HashMap<PathBuf, usize>> {
    live_cwds_by_name(&AGENT_PROCESS_NAMES)
}

/// Count readable `/proc` entries by working directory, accepting either the kernel name or argv[0]
/// basename to include wrapped commands. A process counts once however many names it matches.
#[cfg(target_os = "linux")]
fn live_cwds_by_name(names: &[&str]) -> Option<HashMap<PathBuf, usize>> {
    let mut counts: HashMap<PathBuf, usize> = HashMap::new();
    for entry in std::fs::read_dir("/proc").ok()? {
        let Ok(entry) = entry else { continue };
        let file_name = entry.file_name();
        let Some(pid) = file_name
            .to_str()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        else {
            continue;
        };
        let base = PathBuf::from("/proc").join(pid);
        let comm_matches = std::fs::read_to_string(base.join("comm"))
            .map(|c| names.contains(&c.trim()))
            .unwrap_or(false);
        let argv0_matches = || {
            std::fs::read(base.join("cmdline"))
                .ok()
                .and_then(|raw| {
                    let argv0 = raw.split(|&b| b == 0).next()?.to_vec();
                    let argv0 = String::from_utf8_lossy(&argv0).into_owned();
                    Some(names.contains(&argv0.rsplit('/').next().unwrap_or("")))
                })
                .unwrap_or(false)
        };
        if !comm_matches && !argv0_matches() {
            continue;
        }
        let Ok(cwd) = std::fs::read_link(base.join("cwd")) else {
            continue;
        };
        let key = cwd.canonicalize().unwrap_or(cwd);
        *counts.entry(key).or_insert(0) += 1;
    }
    Some(counts)
}

#[cfg(all(test, target_os = "linux"))]
mod live_cwds_tests {
    #[test]
    fn proc_scan_finds_self() {
        let comm = std::fs::read_to_string("/proc/self/comm")
            .unwrap()
            .trim()
            .to_string();
        let cwds = super::live_cwds_by_name(&[comm.as_str()]).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let key = cwd.canonicalize().unwrap_or(cwd);
        assert!(
            cwds.get(&key).copied().unwrap_or(0) >= 1,
            "expected {key:?} among {cwds:?}"
        );
    }

    /// One pass serves every name, and a process matching more than one is still one process.
    #[test]
    fn proc_scan_counts_a_process_once_across_names() {
        let comm = std::fs::read_to_string("/proc/self/comm")
            .unwrap()
            .trim()
            .to_string();
        let once = super::live_cwds_by_name(&[comm.as_str()]).unwrap();
        let twice = super::live_cwds_by_name(&["no-such-agent", &comm, &comm]).unwrap();
        assert_eq!(once, twice);
    }
}

/// Cached supported-agent process accounting with a 10s TTL (plus a 30s sticky-high grace),
/// so frequent `lane.list` calls don't hammer `lsof`.
async fn live_cwds_cached(ctx: &Ctx) -> Option<HashMap<PathBuf, usize>> {
    {
        let cache = ctx.live_cwds.lock().await;
        if let Some((t, map)) = &*cache {
            // pgrep+lsof is slow (lsof spikes to 100-500ms on macOS); keep it well off the hot
            // path. A `/exit`-ed session may linger up to this long - acceptable.
            if t.elapsed() < std::time::Duration::from_secs(10) {
                return Some(map.clone());
            }
        }
    }
    // Windows has no ps/lsof//proc scan: the hosts *own* the agent children, so the backend
    // answers authoritatively (a live host implies a live child in that cwd). Unix keeps the
    // platform process probe, which also catches sessions started outside repomon.
    #[cfg(windows)]
    let fresh = {
        let backend = ctx.backend.clone();
        tokio::task::spawn_blocking(move || backend.live_agent_cwds())
            .await
            .ok()
            .flatten()
    };
    #[cfg(not(windows))]
    let fresh = tokio::task::spawn_blocking(live_claude_cwds)
        .await
        .ok()
        .flatten();
    let map = match fresh {
        Some(m) => m,
        None => {
            // The probe couldn't run (ps/lsof spawn failed under load, /proc unreadable).
            // Returning None means "don't filter" - callers keep all recent sessions rather than
            // truncating to a bogus low count - but it was silent; log it so a flap is visible.
            tracing::warn!("live agent-process probe failed; not truncating sessions");
            return None;
        }
    };
    // Hold recent high process counts through transient undercounts; managed-window exits clear
    // this grace immediately.
    const STICKY_GRACE: std::time::Duration = std::time::Duration::from_secs(30);
    let now = std::time::Instant::now();
    let mut effective = map.clone();
    {
        let mut sticky = ctx.cwds_sticky.lock().await;
        // Refresh a worktree's held high only when this sample meets or exceeds it - an under-read
        // leaves the high's timestamp untouched so it can age out (real exits eventually decay).
        for (k, &c) in &map {
            if c == 0 {
                sticky.remove(k);
            } else {
                let refresh = sticky.get(k).map(|(hi, _)| c >= *hi).unwrap_or(true);
                if refresh {
                    sticky.insert(k.clone(), (c, now));
                }
            }
        }
        sticky.retain(|k, (_, seen)| {
            map.get(k).copied().unwrap_or(0) > 0 && seen.elapsed() < STICKY_GRACE
        });
        // Lift the fresh count to the surviving held high (covers worktrees missing from `map`).
        for (k, (hi, _)) in sticky.iter() {
            let e = effective.entry(k.clone()).or_insert(0);
            *e = (*e).max(*hi);
        }
    }
    *ctx.live_cwds.lock().await = Some((now, effective.clone()));
    Some(effective)
}

/// Is the command's program on PATH (or an absolute/relative path that exists)?
fn on_path(command: &str) -> bool {
    let prog = match program_of(command) {
        Some(p) => p,
        None => return false,
    };
    if prog.contains('/') || prog.contains(std::path::MAIN_SEPARATOR) {
        return Path::new(prog).exists();
    }
    repomon_core::exec::find_in_path(prog).is_some()
}

struct RawDetectedAgent {
    kind: String,
    name: String,
    command: String,
    detected: bool,
    custom: bool,
}

fn detect_all_agents(cfg: &repomon_core::Config) -> Vec<RawDetectedAgent> {
    let mut agents = Vec::new();
    // One Claude entry per detected config dir (default + ~/.claude-* + $CLAUDE_CONFIG_DIR).
    for (name, command) in agent::claude::agent_variants() {
        agents.push(RawDetectedAgent {
            kind: AgentKind::ClaudeCode.as_str().into_owned(),
            detected: on_path(&command),
            name,
            command,
            custom: false,
        });
    }
    for kind in [
        AgentKind::Codex,
        AgentKind::Hermes,
        AgentKind::OpenCode,
        AgentKind::Antigravity,
        AgentKind::Aider,
        AgentKind::Cursor,
    ] {
        let command = kind.command().to_string();
        let name = kind.as_str().into_owned();
        agents.push(RawDetectedAgent {
            kind: kind.as_str().into_owned(),
            detected: on_path(&command),
            name,
            command,
            custom: false,
        });
    }
    let mut customs: Vec<_> = cfg.agents.iter().collect();
    customs.sort_by_key(|(name, _)| name.to_string());
    for (name, command) in customs {
        agents.push(RawDetectedAgent {
            kind: "custom".to_string(),
            detected: on_path(command),
            name: name.clone(),
            command: command.clone(),
            custom: true,
        });
    }
    agents
}

async fn repo_names(ctx: &Ctx) -> HashMap<RepoId, String> {
    ctx.registry
        .list()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| (r.id, r.name))
        .collect()
}

fn parse_iso(s: &str) -> Result<chrono::DateTime<chrono::Utc>, RpcError> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&chrono::Utc))
        .map_err(|e| RpcError::invalid_params(format!("bad timestamp {s:?}: {e}")))
}

/// The current local day, in UTC: [local midnight, next local midnight). Using the next
/// midnight as the exclusive end (rather than `now`) avoids dropping a commit made in the
/// same whole second as the query.
fn today_range() -> TimeRange {
    use chrono::{Local, TimeZone, Utc};
    let now_local = Local::now();
    let midnight_naive = now_local.date_naive().and_hms_opt(0, 0, 0).unwrap();
    let from = Local
        .from_local_datetime(&midnight_naive)
        .single()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);
    TimeRange {
        from,
        to: from + chrono::Duration::days(1),
    }
}

/// Aggregate commits across all (or selected) repos for `range`, newest first.
async fn commits_in_range(
    ctx: &Ctx,
    range: TimeRange,
    repo_ids: Option<Vec<RepoId>>,
) -> Result<Vec<Commit>, RpcError> {
    let repos = ctx.registry.list().await.map_err(internal)?;
    let mut out: Vec<Commit> = Vec::new();
    for repo in repos {
        if let Some(ids) = &repo_ids {
            if !ids.contains(&repo.id) {
                continue;
            }
        }
        let path: PathBuf = repo.path.clone();
        let id = repo.id;
        let commits =
            tokio::task::spawn_blocking(move || reader::read_commits_in_range(&path, id, range))
                .await
                .map_err(internal)?
                .unwrap_or_default();
        out.extend(commits);
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.time));
    Ok(out)
}

/// Warn once per deprecated method per process so frequently used aliases do not flood logs.
fn warn_deprecated_orchestrator_rpc(method: &str, replacement: &str) {
    static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let warned = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut warned = warned.lock().unwrap_or_else(|e| e.into_inner());
    if first_time_warned(&mut warned, method) {
        tracing::warn!(
            "{method} is deprecated and will be removed in the release after next; use \
             {replacement} instead"
        );
    }
}

/// `true` the first time `method` is passed for a given `seen` set, `false` on every call after.
/// Split out from [`warn_deprecated_orchestrator_rpc`] so the once-per-lifetime behavior is
/// testable without depending on the process-global static or capturing `tracing` output.
fn first_time_warned(seen: &mut std::collections::HashSet<String>, method: &str) -> bool {
    seen.insert(method.to_string())
}

/// Return the orchestrator wire status, preserving null identity and autonomy for adopted windows
/// and backend-specific transcript availability.
pub(crate) fn orchestrator_status_value(
    orch: Option<&crate::OrchestratorSession>,
    attention: &str,
    headline: Option<&str>,
) -> Value {
    match orch {
        Some(s) => json!({
            "running": true,
            "agent": s.agent,
            "model": s.model,
            "backend": s.backend.as_str(),
            "window": s.window,
            "autonomy": s.autonomy,
            "session_id": s.session_id,
            "attention": attention,
            "headline": headline,
        }),
        None => json!({
            "running": false,
            "agent": Value::Null,
            "model": Value::Null,
            "backend": Value::Null,
            "window": Value::Null,
            "autonomy": Value::Null,
            "session_id": Value::Null,
            "attention": attention,
            "headline": headline,
        }),
    }
}

/// For an unknown session id, choose the newest transcript with real activity, falling back to the
/// newest transcript overall.
fn pick_orchestrator_transcript_from(
    mut summaries: Vec<agent::TranscriptSummary>,
) -> Option<agent::TranscriptSummary> {
    if summaries.is_empty() {
        return None;
    }
    let idx = summaries
        .iter()
        .position(|s| s.last_message.is_some() || s.tool_call_count > 0)
        .unwrap_or(0);
    Some(summaries.swap_remove(idx))
}

/// Use the captured session id across accounts when known; otherwise choose a home transcript with
/// real activity because adopted account metadata and probe recency are unreliable.
fn pick_orchestrator_transcript_in(
    home: &Path,
    session_id: Option<&str>,
) -> Option<agent::TranscriptSummary> {
    if let Some(id) = session_id {
        return agent::claude::transcript_for_session(home, id);
    }
    let within = chrono::Duration::hours(SESSION_WINDOW_HOURS);
    let summaries = agent::claude::summaries_for(home, within, MAX_SESSIONS_PER_LANE);
    pick_orchestrator_transcript_from(summaries)
}

/// Read the orchestrator transcript from the real home directory on a blocking worker.
pub(crate) fn pick_orchestrator_transcript(
    session_id: Option<&str>,
) -> Option<agent::TranscriptSummary> {
    pick_orchestrator_transcript_in(&config::home(), session_id)
}

/// What to do with a freshly spawned window whose launch check returned an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailedLaunch {
    /// A second probe confirms the process exited: kill the window and revoke its identity.
    TearDown,
    /// Alive, or not known to be dead: leave the agent running and report a warning.
    Keep,
}

/// Killing a window and revoking its identity are not undoable, so they need a positive answer.
/// `Err` is a probe that could not run or timed out; it must never be read as death.
fn after_failed_launch_check(recheck: &repomon_core::Result<bool>) -> FailedLaunch {
    match recheck {
        Ok(false) => FailedLaunch::TearDown,
        Ok(true) | Err(_) => FailedLaunch::Keep,
    }
}

/// Whether the tracked orchestrator session is kept after a window probe. Only a listing that
/// succeeded and does not contain the window ends it. A probe that failed or timed out (this runs
/// every two seconds, so on a starved machine some will) is not evidence that it stopped.
fn orchestrator_survives(probe: &Result<bool, String>) -> bool {
    !matches!(probe, Ok(false))
}

/// Clear a vanished orchestrator window and broadcast its stopped status, returning whether a
/// session remains tracked.
pub(crate) async fn reconcile_orchestrator(ctx: &Ctx) -> bool {
    let window = match ctx.orchestrator.lock().await.as_ref() {
        Some(session) => session.window.clone(),
        None => return false,
    };
    let tmux = ctx.backend.clone();
    let probe = tokio::task::spawn_blocking(move || tmux.has_named(&window))
        .await
        .map_err(|error| error.to_string())
        .and_then(|listed| listed.map_err(|error| error.to_string()));
    if orchestrator_survives(&probe) {
        return true;
    }
    *ctx.orchestrator.lock().await = None;
    *ctx.orchestrator_attention.lock().await = ("none".to_string(), None);
    ctx.broadcast(
        crate::pubsub::topic::ORCHESTRATOR_STATUS,
        orchestrator_status_value(None, "none", None),
    );
    false
}

/// Resolve Claude accounts and custom commands to Claude, accept Codex, Antigravity, and OpenCode,
/// and reject unsupported orchestrator backends.
pub(crate) fn resolve_orchestrator_backend(
    agent: &Option<String>,
    customs: &HashMap<String, String>,
) -> Result<crate::OrchestratorBackend, RpcError> {
    use crate::OrchestratorBackend as B;
    let Some(name) = agent else {
        return Ok(B::Claude);
    };
    if customs.contains_key(name) {
        return Ok(B::Claude);
    }
    // `claude` itself and account variants (`claude-work`, …) parse as Other but are Claude; the
    // prefix test matches how the TUI's agent picker has always classified them.
    if name.starts_with("claude") {
        return Ok(B::Claude);
    }
    match AgentKind::from_kind_str(name) {
        AgentKind::Codex => Ok(B::Codex),
        AgentKind::Antigravity => Ok(B::Antigravity),
        AgentKind::OpenCode => Ok(B::OpenCode),
        _ => Err(RpcError::invalid_params(format!(
            "agent '{name}' can't run the orchestrator: repomind needs an MCP-capable CLI \
             (a claude account, codex, antigravity, opencode, or a custom agent command)"
        ))),
    }
}

/// Resolve configured commands before discovered account variants and supported backend defaults.
pub(crate) fn orchestrator_base_command(
    agent: &Option<String>,
    customs: &HashMap<String, String>,
) -> String {
    match agent {
        Some(name) => {
            if let Some(c) = customs.get(name) {
                c.clone()
            } else if let Some((_, cmd)) = agent::claude::agent_variants()
                .into_iter()
                .find(|(n, _)| n == name)
            {
                cmd
            } else {
                AgentKind::from_kind_str(name).command().to_string()
            }
        }
        None => "claude".to_string(),
    }
}

/// Carry launch flags and optional effort input, applied at an idle composer after launch when
/// the requested effort is unavailable as a CLI flag.
#[derive(Debug, PartialEq, Eq)]
struct LaunchPlan {
    command: String,
    effort_inject: Option<String>,
}

/// Translate known launch dialects with shell-quoted values; preserve the command byte-for-byte
/// when no option applies and return any required effort input separately.
fn apply_launch_options(
    command: String,
    kind: &AgentKind,
    effort: Option<&str>,
    mode: Option<&str>,
    model: Option<&str>,
) -> LaunchPlan {
    // "default"/empty mean "no override" - treat them exactly like an absent option.
    let mode = mode.filter(|m| !m.eq_ignore_ascii_case("default") && !m.is_empty());
    let effort = effort.filter(|e| !e.is_empty());
    let model = model.filter(|m| !m.is_empty());
    if mode.is_none() && effort.is_none() && model.is_none() {
        // Byte-identical default path.
        return LaunchPlan {
            command,
            effort_inject: None,
        };
    }

    let mut suffix = String::new();
    let mut effort_inject = None;

    match kind {
        AgentKind::ClaudeCode => {
            if let Some(m) = model {
                suffix.push_str(&format!(" --model {}", shell_quote(m)));
            }
            match mode {
                Some("auto") => suffix.push_str(" --permission-mode acceptEdits"),
                Some("plan") => suffix.push_str(" --permission-mode plan"),
                Some(other) => {
                    tracing::warn!("spawn: unknown --mode '{other}' for claude; ignoring")
                }
                None => {}
            }
            if let Some(e) = effort {
                match claude_effort(e) {
                    ClaudeEffort::Flag(level) => {
                        suffix.push_str(&format!(" --effort {}", shell_quote(level)))
                    }
                    // `ultracode` isn't a valid --effort flag value (claude warns and ignores it),
                    // so set it via the /effort slash command injected as the first input.
                    ClaudeEffort::Inject(level) => effort_inject = Some(format!("/effort {level}")),
                    ClaudeEffort::Unknown => tracing::warn!(
                        "spawn: unrecognized --effort '{e}' for claude \
                         (use low|medium|high|xhigh|max|ultracode); ignoring"
                    ),
                }
            }
        }
        AgentKind::Codex => {
            if let Some(m) = model {
                suffix.push_str(&format!(" --model {}", shell_quote(m)));
            }
            match mode {
                Some("auto") => suffix.push_str(" --approve-for-me"),
                Some("plan") => {
                    tracing::warn!("spawn: codex has no plan mode; ignoring --mode plan")
                }
                Some(other) => {
                    tracing::warn!("spawn: unknown --mode '{other}' for codex; ignoring")
                }
                None => {}
            }
            if let Some(e) = effort {
                match codex_reasoning_effort(e) {
                    Some(level) => suffix.push_str(&format!(
                        " -c model_reasoning_effort={}",
                        shell_quote(level)
                    )),
                    None => tracing::warn!(
                        "spawn: unrecognized --effort '{e}' for codex (use low|medium|high); ignoring"
                    ),
                }
            }
        }
        AgentKind::OpenCode => {
            if let Some(model) = model {
                suffix.push_str(&format!(" --model {}", shell_quote(model)));
            }
            if mode.is_some() || effort.is_some() {
                tracing::warn!(
                    "spawn: OpenCode mode and effort overrides are unavailable; ignoring"
                );
            }
        }
        AgentKind::Antigravity => {
            if let Some(model) = model {
                suffix.push_str(&format!(" --model {}", shell_quote(model)));
            }
            match mode {
                Some("auto") => suffix.push_str(" --mode accept-edits"),
                Some("plan") => suffix.push_str(" --mode plan"),
                Some(other) => tracing::warn!("spawn: unknown --mode '{other}' for agy; ignoring"),
                None => {}
            }
            if let Some(effort) = effort {
                match effort {
                    "low" | "medium" | "high" => {
                        suffix.push_str(&format!(" --effort {}", shell_quote(effort)))
                    }
                    _ => tracing::warn!("spawn: unknown --effort '{effort}' for agy; ignoring"),
                }
            }
        }
        other => tracing::warn!(
            "spawn: launch options (--mode/--model/--effort) aren't supported for agent kind \
             '{}'; ignoring",
            other.as_str()
        ),
    }

    LaunchPlan {
        command: format!("{command}{suffix}"),
        effort_inject,
    }
}

/// How a claude `--effort` level is realized: a native `--effort` flag value (low|medium|high|
/// xhigh|max), or `ultracode` which must be injected as a `/effort` slash command after launch.
enum ClaudeEffort {
    Flag(&'static str),
    Inject(&'static str),
    Unknown,
}

/// Classify an `--effort` level for a claude-kind agent. The native `--effort` launch flag accepts
/// low|medium|high|xhigh|max; `ultracode` (= xhigh + workflows) is only settable via the `/effort`
/// slash command, so it is injected instead.
fn claude_effort(effort: &str) -> ClaudeEffort {
    match effort.trim().to_lowercase().as_str() {
        "low" => ClaudeEffort::Flag("low"),
        "medium" => ClaudeEffort::Flag("medium"),
        "high" => ClaudeEffort::Flag("high"),
        "xhigh" => ClaudeEffort::Flag("xhigh"),
        "max" => ClaudeEffort::Flag("max"),
        "ultracode" => ClaudeEffort::Inject("ultracode"),
        _ => ClaudeEffort::Unknown,
    }
}

/// Normalize an `--effort` level to a codex `model_reasoning_effort` value. Codex tops out at
/// `high`, so the claude-only levels (xhigh/max/ultracode) clamp to `high` with a warning.
fn codex_reasoning_effort(effort: &str) -> Option<&'static str> {
    match effort.trim().to_lowercase().as_str() {
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "max" | "ultracode" => {
            tracing::warn!(
                "spawn: codex has no '{}' effort; clamping to high",
                effort.trim().to_lowercase()
            );
            Some("high")
        }
        _ => None,
    }
}

/// Infer the executable dialect through leading environment assignments, falling back to Other when
/// parsing is ambiguous rather than emitting unsupported flags.
fn kind_from_command(command: &str) -> AgentKind {
    match program_of(command).map(program_basename) {
        Some("claude") => AgentKind::ClaudeCode,
        Some("codex") => AgentKind::Codex,
        Some("hermes") => AgentKind::Hermes,
        Some("opencode") => AgentKind::OpenCode,
        Some("agy") => AgentKind::Antigravity,
        Some("aider") => AgentKind::Aider,
        Some("cursor") | Some("cursor-agent") => AgentKind::Cursor,
        Some(other) => AgentKind::Other(other.to_string()),
        None => AgentKind::Other(String::new()),
    }
}

fn agent_spawn_spec(command: String, path: PathBuf, kind: &AgentKind) -> SpawnSpec {
    let spec = SpawnSpec::new(command, path);
    if matches!(kind, AgentKind::Hermes) && spec.program.trim() == "hermes" {
        spec.arg("chat").arg("--tui")
    } else {
        spec
    }
}

fn codex_resume_args(session_id: Option<String>) -> Vec<String> {
    vec![
        "resume".into(),
        session_id.unwrap_or_else(|| "--last".into()),
    ]
}

fn hermes_adopt_spec(path: PathBuf, session_id: Option<String>) -> SpawnSpec {
    SpawnSpec {
        program: "hermes".into(),
        args: session_id
            .map(|sid| {
                vec![
                    "chat".into(),
                    "--tui".into(),
                    "--no-restore-cwd".into(),
                    "--resume".into(),
                    sid,
                ]
            })
            .unwrap_or_else(|| {
                vec![
                    "chat".into(),
                    "--tui".into(),
                    "--no-restore-cwd".into(),
                    "--continue".into(),
                ]
            }),
        cwd: path,
        env: Vec::new(),
    }
}

/// The basename of a program path (`/usr/bin/claude` → `claude`).
fn program_basename(prog: &str) -> &str {
    prog.rsplit('/').next().unwrap_or(prog)
}

/// Restricts controller-lane spawning to the local operator or an identity already bound to that
/// lane.
pub(crate) fn controller_spawn_identity_refusal(
    caller_lane: Option<repomon_core::model::LaneId>,
    controller_lane: repomon_core::model::LaneId,
) -> Option<String> {
    match caller_lane {
        None => None,
        Some(lane) if lane == controller_lane => None,
        Some(_) => Some(
            "the controller lane is repomind's own; a worker agent cannot spawn into it. \
             Ask the human, or use create_lane for a lane of your own."
                .to_string(),
        ),
    }
}

/// Refuse an `agent.spawn` into the controller lane once `[repomind] max_controllers` are already
/// running there. The cap is a hard promise: controllers hold the full fleet catalog.
pub(crate) fn controller_cap_refusal(running: usize, max: usize) -> Option<String> {
    if running < max {
        return None;
    }
    Some(format!(
        "the controller lane is at its cap ({max} controller(s) running, {running} live). \
         Stop one before starting another, or raise [repomind] max_controllers."
    ))
}

fn next_agent_window(
    backend: &dyn repomon_core::agent::backend::SessionBackend,
    lane: i64,
) -> Result<(String, u32), RpcError> {
    let windows = backend.occupied_windows().map_err(internal)?;
    let next = repomon_core::TmuxRuntime::lane_windows_in(&windows, lane)
        .last()
        .and_then(|window| repomon_core::TmuxRuntime::slot_of_window(window))
        .unwrap_or(0)
        + 1;
    Ok((
        repomon_core::TmuxRuntime::slot_name(lane, next),
        next as u32,
    ))
}

/// The Codex `-c` override naming the bridge's arguments as a TOML array. The arguments are our
/// own literals, so plain quoting is enough.
fn codex_bridge_args_override(args: &[&str]) -> String {
    let items: Vec<String> = args.iter().map(|arg| format!("\"{arg}\"")).collect();
    format!("mcp_servers.repomon.args=[{}]", items.join(","))
}

/// The Hermes wrapper script that launches the bridge. It `exec`s, and an `exec` re-points the
/// process at the named file, so the wrapper has to name the bridge executable itself - handing it
/// the daemon plus an `mcp` argument would put the daemon's name back on the process.
fn hermes_bridge_wrapper(program: &Path, args: &[&str]) -> String {
    #[cfg(unix)]
    {
        let mut line = format!(
            "#!/bin/sh\nexec {}",
            shell_quote(&program.to_string_lossy())
        );
        for arg in args {
            line.push(' ');
            line.push_str(&shell_quote(arg));
        }
        line.push('\n');
        line
    }
    #[cfg(windows)]
    {
        let mut line = format!("@echo off\r\n\"{}\"", program.to_string_lossy());
        for arg in args {
            line.push(' ');
            line.push_str(arg);
        }
        line.push_str("\r\n");
        line
    }
}

fn write_agent_mcp_config(window: &str) -> std::io::Result<PathBuf> {
    let (program, args) = repomon_core::service::mcp_bridge_argv();
    let config = json!({
        "mcpServers": {
            "repomon": {
                "command": program.to_string_lossy(),
                "args": args,
            }
        }
    });
    // Owner only, like the rest of what the daemon writes: these name the daemon's socket and
    // the lane's identity, and only this user's agents read them.
    let dir = repomon_core::config::config_dir().join("agent-mcp");
    repomon_core::private_fs::create_dir_all(&dir)?;
    let _ = repomon_core::private_fs::restrict_dir(&dir);
    let path = dir.join(format!("{window}.json"));
    repomon_core::private_fs::write(
        &path,
        serde_json::to_string_pretty(&config)
            .unwrap_or_default()
            .as_bytes(),
    )?;
    Ok(path)
}

fn remove_agent_mcp_config(window: &str) {
    let path = repomon_core::config::config_dir()
        .join("agent-mcp")
        .join(format!("{window}.json"));
    let _ = std::fs::remove_file(path);
}

fn attach_agent_mcp(command: String, kind: &AgentKind, mcp_config: &Path) -> String {
    match kind {
        AgentKind::ClaudeCode => format!(
            "{command} --mcp-config {} --allowedTools mcp__repomon",
            shell_quote(&mcp_config.to_string_lossy())
        ),
        AgentKind::Codex => {
            let (program, args) = repomon_core::service::mcp_bridge_argv();
            let command_override = format!(
                "mcp_servers.repomon.command=\"{}\"",
                program.to_string_lossy()
            );
            format!(
                "{command} -c {} -c {} -c {} -c {} -c {}",
                shell_quote(&command_override),
                shell_quote(&codex_bridge_args_override(args)),
                shell_quote("mcp_servers.repomon.enabled=true"),
                shell_quote(
                    "mcp_servers.repomon.env_vars=[\"REPOMON_MCP_SOCKET\",\"REPOMON_MCP_MODE\",\"REPOMON_MCP_IDENTITY_TOKEN\",\"REPOMON_MCP_CONTROLLER_TOKEN\"]"
                ),
                shell_quote("mcp_servers.repomon.default_tools_approval_mode=\"approve\"")
            )
        }
        _ => command,
    }
}

/// Attach boot context through supported launch flags, leaving other backends to their
/// instruction-file or first-input path.
fn attach_boot_context(command: String, kind: &AgentKind, boot: &Path) -> String {
    match crate::repomind::boot::delivery(kind) {
        crate::repomind::boot::Delivery::AppendSystemPromptFile => format!(
            "{command} --append-system-prompt-file {}",
            shell_quote(&boot.to_string_lossy())
        ),
        _ => command,
    }
}

fn configure_backend_mcp(
    kind: &AgentKind,
    spec: &mut SpawnSpec,
    boot: Option<&Path>,
) -> Result<(), String> {
    match kind {
        AgentKind::OpenCode => {
            let raw_existing = std::env::var("OPENCODE_CONFIG_CONTENT").ok();
            let config_json = build_opencode_config_content(
                raw_existing.as_deref(),
                &[
                    "REPOMON_MCP_SOCKET",
                    "REPOMON_MCP_MODE",
                    "REPOMON_MCP_IDENTITY_TOKEN",
                    crate::roles::CONTROLLER_TOKEN_ENV,
                ],
                boot,
            )?;
            spec.env
                .push(("OPENCODE_CONFIG_CONTENT".into(), config_json));
        }
        AgentKind::Antigravity => ensure_antigravity_mcp_registration()?,
        AgentKind::Hermes => {
            ensure_hermes_mcp_registration(program_of(&spec.program).unwrap_or("hermes"))?
        }
        AgentKind::Cursor => ensure_cursor_mcp_registration()?,
        AgentKind::Aider => {
            // Aider has no native MCP client support; fleet mail is unavailable for Aider agents.
        }
        AgentKind::Other(_) => {
            // Register known binaries wrapped by custom commands with their MCP dialect; unknown
            // programs receive no wiring.
            let dialect = kind_from_command(&spec.program);
            if !matches!(dialect, AgentKind::Other(_)) {
                configure_backend_mcp(&dialect, spec, boot)?;
            }
        }
        // ClaudeCode and Codex wiring is handled at the call site via attach_agent_mcp /
        // write_agent_mcp_config; configure_backend_mcp is a no-op for them.
        AgentKind::ClaudeCode | AgentKind::Codex => {}
    }
    Ok(())
}

/// Merge Repomon MCP registration into existing OpenCode configuration while forwarding identity
/// through environment placeholders.
pub(crate) fn build_opencode_config_content(
    existing: Option<&str>,
    env_vars: &[&str],
    boot: Option<&Path>,
) -> Result<String, String> {
    let mut root = match existing {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str::<serde_json::Value>(raw)
            .map_err(|error| format!("invalid OPENCODE_CONFIG_CONTENT: {error}"))?,
        _ => json!({}),
    };
    let root_object = root
        .as_object_mut()
        .ok_or_else(|| "OPENCODE_CONFIG_CONTENT must be a JSON object".to_string())?;
    let mcp = root_object.entry("mcp").or_insert_with(|| json!({}));
    let mcp_object = mcp
        .as_object_mut()
        .ok_or_else(|| "OPENCODE_CONFIG_CONTENT.mcp must be an object".to_string())?;
    let (program, args) = repomon_core::service::mcp_bridge_argv();
    let mut environment_map = serde_json::Map::new();
    for var in env_vars {
        environment_map.insert((*var).into(), json!(format!("{{env:{var}}}")));
    }
    let mut argv = vec![program.to_string_lossy().into_owned()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    mcp_object.insert(
        "repomon".into(),
        json!({
            "type": "local",
            "command": argv,
            "environment": environment_map
        }),
    );
    // OpenCode's own "additional instruction files" list is where the boot document belongs:
    // the operator's entries are preserved, and re-adding the same path is a no-op.
    if let Some(boot) = boot {
        let boot = boot.to_string_lossy().into_owned();
        let list = root_object
            .entry("instructions")
            .or_insert_with(|| json!([]));
        let list = list
            .as_array_mut()
            .ok_or_else(|| "OPENCODE_CONFIG_CONTENT.instructions must be an array".to_string())?;
        if !list.iter().any(|v| v.as_str() == Some(boot.as_str())) {
            list.push(json!(boot));
        }
    }
    serde_json::to_string(&root).map_err(|error| error.to_string())
}

fn ensure_antigravity_mcp_registration() -> Result<(), String> {
    let path = std::env::var("REPOMON_ANTIGRAVITY_MCP_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| config::home().join(".gemini/config/mcp_config.json"));
    let mut root = match std::fs::read(&path) {
        Ok(raw) => serde_json::from_slice::<serde_json::Value>(&raw)
            .map_err(|error| format!("invalid Antigravity MCP config: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error.to_string()),
    };
    let root_object = root
        .as_object_mut()
        .ok_or_else(|| "Antigravity MCP config must be a JSON object".to_string())?;
    let servers = root_object.entry("mcpServers").or_insert_with(|| json!({}));
    let servers_object = servers
        .as_object_mut()
        .ok_or_else(|| "Antigravity mcpServers must be an object".to_string())?;
    let (program, args) = repomon_core::service::mcp_bridge_argv();
    let wanted = json!({
        "command": program.to_string_lossy(),
        "args": args
    });
    if servers_object.get("repomon") == Some(&wanted) {
        return Ok(());
    }
    servers_object.insert("repomon".into(), wanted);
    let parent = path
        .parent()
        .ok_or_else(|| "Antigravity MCP config has no parent".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = path.with_extension("json.repomon-tmp");
    let encoded = serde_json::to_vec_pretty(&root).map_err(|error| error.to_string())?;
    std::fs::write(&temporary, encoded).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, &path).map_err(|error| error.to_string())?;
    Ok(())
}

fn ensure_cursor_mcp_registration() -> Result<(), String> {
    let path = std::env::var("REPOMON_CURSOR_MCP_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| config::home().join(".cursor/mcp.json"));
    let mut root = match std::fs::read(&path) {
        Ok(raw) => serde_json::from_slice::<serde_json::Value>(&raw)
            .map_err(|error| format!("invalid Cursor MCP config: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error.to_string()),
    };
    let root_object = root
        .as_object_mut()
        .ok_or_else(|| "Cursor MCP config must be a JSON object".to_string())?;
    let servers = root_object.entry("mcpServers").or_insert_with(|| json!({}));
    let servers_object = servers
        .as_object_mut()
        .ok_or_else(|| "Cursor mcpServers must be an object".to_string())?;
    let (program, args) = repomon_core::service::mcp_bridge_argv();
    let wanted = json!({
        "command": program.to_string_lossy(),
        "args": args
    });
    if servers_object.get("repomon") == Some(&wanted) {
        return Ok(());
    }
    servers_object.insert("repomon".into(), wanted);
    let parent = path
        .parent()
        .ok_or_else(|| "Cursor MCP config has no parent".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = path.with_extension("json.repomon-tmp");
    let encoded = serde_json::to_vec_pretty(&root).map_err(|error| error.to_string())?;
    std::fs::write(&temporary, encoded).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, &path).map_err(|error| error.to_string())?;
    Ok(())
}

static HERMES_MCP_READY: AtomicBool = AtomicBool::new(false);

/// Register environment placeholders because Hermes filters nonstandard MCP variables; resolve
/// identity from each managed process without persisting it.
fn ensure_hermes_mcp_registration(resolved_command: &str) -> Result<(), String> {
    if HERMES_MCP_READY.load(Ordering::Acquire) {
        return Ok(());
    }

    let wrapper = std::env::var("REPOMON_HERMES_MCP_WRAPPER")
        .map(PathBuf::from)
        .unwrap_or_else(|_| config::config_dir().join("agent-mcp/hermes-repomon-mcp"));
    let parent = wrapper
        .parent()
        .ok_or_else(|| "Hermes MCP wrapper has no parent".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let (program, args) = repomon_core::service::mcp_bridge_argv();
    let body = hermes_bridge_wrapper(&program, args);
    std::fs::write(&wrapper, body).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&wrapper)
            .map_err(|error| error.to_string())?
            .permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&wrapper, permissions).map_err(|error| error.to_string())?;
    }

    let hermes =
        std::env::var("REPOMON_HERMES_COMMAND").unwrap_or_else(|_| resolved_command.to_string());
    let wrapper_value = wrapper.to_string_lossy().into_owned();
    let settings = [
        ("mcp_servers.repomon.command", wrapper_value.as_str()),
        ("mcp_servers.repomon.enabled", "true"),
        (
            "mcp_servers.repomon.env.REPOMON_MCP_SOCKET",
            "${REPOMON_MCP_SOCKET}",
        ),
        (
            "mcp_servers.repomon.env.REPOMON_MCP_MODE",
            "${REPOMON_MCP_MODE}",
        ),
        (
            "mcp_servers.repomon.env.REPOMON_MCP_IDENTITY_TOKEN",
            "${REPOMON_MCP_IDENTITY_TOKEN}",
        ),
        (
            "mcp_servers.repomon.env.REPOMON_MCP_CONTROLLER_TOKEN",
            "${REPOMON_MCP_CONTROLLER_TOKEN}",
        ),
    ];
    for (key, value) in settings {
        let output = std::process::Command::new(&hermes)
            .args(["config", "set", "--force", key, value])
            .env_remove("REPOMON_MCP_SOCKET")
            .env_remove("REPOMON_MCP_MODE")
            .env_remove("REPOMON_MCP_IDENTITY_TOKEN")
            .env_remove("REPOMON_MCP_CONTROLLER_TOKEN")
            .output()
            .map_err(|error| format!("failed to run Hermes config command: {error}"))?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "Hermes rejected Repomon MCP registration for {key}: {detail}"
            ));
        }
    }
    HERMES_MCP_READY.store(true, Ordering::Release);
    Ok(())
}

/// Build a shell-quoted Claude command with additive MCP registration, captured session identity,
/// and pre-approved fleet tools.
fn build_claude_orchestrator_command(
    base: &str,
    mcp_config_path: &Path,
    model: &Option<String>,
    prompt: &Option<String>,
    session_id: &str,
    boot: Option<&Path>,
) -> String {
    let mut command = base.to_string();
    command.push_str(" --mcp-config ");
    command.push_str(&shell_quote(&mcp_config_path.to_string_lossy()));
    command.push_str(" --append-system-prompt ");
    command.push_str(&shell_quote(repomon_mcp::PERSONA));
    // The assembled boot context, appended on top of the persona rather than replacing it.
    // `--append-system-prompt-file` verified against the installed `claude` (2.1.260).
    if let Some(boot) = boot {
        command.push_str(" --append-system-prompt-file ");
        command.push_str(&shell_quote(&boot.to_string_lossy()));
    }
    command.push_str(" --allowedTools mcp__repomon,mcp__basic-memory");
    command.push_str(" --session-id ");
    command.push_str(&shell_quote(session_id));
    if let Some(model) = model {
        command.push_str(" --model ");
        command.push_str(&shell_quote(model));
    }
    if let Some(prompt) = prompt.as_deref().filter(|p| !p.is_empty()) {
        command.push(' ');
        command.push_str(&shell_quote(prompt));
    }
    command
}

/// Build a shell-quoted Codex command with inline MCP overrides and a persona prompt; server-side
/// autonomy remains authoritative and session identity stays unknown.
fn build_codex_orchestrator_command(
    base: &str,
    socket: &Path,
    autonomy: &str,
    max_agents: Option<usize>,
    model: &Option<String>,
    prompt: &Option<String>,
) -> String {
    let (program, bridge_args) = repomon_core::service::mcp_bridge_argv();
    let mut command = base.to_string();
    // Interpolated straight into TOML basic strings: the paths this carries (the bridge binary,
    // the daemon socket) never contain quotes/backslashes on the platforms repomon ships for.
    let mut env = format!(
        "REPOMON_MCP_SOCKET = \"{}\", REPOMON_MCP_AUTONOMY = \"{autonomy}\", \
         REPOMON_MCP_MODE = \"{}\"",
        socket.to_string_lossy(),
        repomon_mcp::MCP_MODE_ORCHESTRATOR,
    );
    if let Some(n) = max_agents {
        env.push_str(&format!(", REPOMON_MCP_MAX_AGENTS = \"{n}\""));
    }
    for over in [
        format!(
            "mcp_servers.repomon.command=\"{}\"",
            program.to_string_lossy()
        ),
        codex_bridge_args_override(bridge_args),
        format!("mcp_servers.repomon.env={{ {env} }}"),
        // The controller credential is forwarded from the window's environment by name rather
        // than written into the command line, where any process listing would show it.
        format!(
            "mcp_servers.repomon.env_vars=[\"{}\"]",
            crate::roles::CONTROLLER_TOKEN_ENV
        ),
    ] {
        command.push_str(" -c ");
        command.push_str(&shell_quote(&over));
    }
    command.push_str(match autonomy {
        // Never stall on approvals; the sandbox still bounds what shell commands can touch.
        "autonomous" => " -a never -s workspace-write",
        // Codex decides when to ask; its dialogs surface through the pane attention sniff.
        "supervised" => " -a on-request",
        "read-only" => " -s read-only",
        // An unknown level gets the middle road rather than full autonomy.
        _ => " -a on-request",
    });
    if let Some(model) = model {
        command.push_str(" -m ");
        command.push_str(&shell_quote(model));
    }
    let goal = match prompt.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => format!("{}\n\n{p}", repomon_mcp::PERSONA),
        None => repomon_mcp::PERSONA.to_string(),
    };
    command.push(' ');
    command.push_str(&shell_quote(&goal));
    command
}

/// Build a shell-quoted Antigravity command with inherited MCP identity, an interactive persona
/// prompt, and server-enforced autonomy.
fn build_antigravity_orchestrator_command(
    base: &str,
    socket: &Path,
    autonomy: &str,
    max_agents: Option<usize>,
    model: &Option<String>,
    prompt: &Option<String>,
) -> String {
    let mut env_parts = vec![
        format!(
            "REPOMON_MCP_SOCKET={}",
            shell_quote(&socket.to_string_lossy())
        ),
        format!("REPOMON_MCP_AUTONOMY={}", shell_quote(autonomy)),
        // The bridge serves the full catalog only when told to: unset is the worker surface.
        format!(
            "REPOMON_MCP_MODE={}",
            shell_quote(repomon_mcp::MCP_MODE_ORCHESTRATOR)
        ),
    ];
    if let Some(n) = max_agents {
        env_parts.push(format!(
            "REPOMON_MCP_MAX_AGENTS={}",
            shell_quote(&n.to_string())
        ));
    }
    let env_prefix = env_parts.join(" ");
    let mut command = format!("{env_prefix} {base}");

    match autonomy {
        "autonomous" => command.push_str(" --dangerously-skip-permissions --mode accept-edits"),
        "supervised" => {}
        "read-only" => command.push_str(" --mode plan"),
        _ => {}
    }

    if let Some(model) = model {
        command.push_str(" --model ");
        command.push_str(&shell_quote(model));
    }

    let goal = match prompt.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => format!("{}\n\n{p}", repomon_mcp::PERSONA),
        None => repomon_mcp::PERSONA.to_string(),
    };
    command.push_str(" --prompt-interactive ");
    command.push_str(&shell_quote(&goal));
    command
}

/// Build a shell-quoted OpenCode command with runtime MCP configuration and a persona prompt;
/// server-side policy enforces autonomy.
fn build_opencode_orchestrator_command(
    base: &str,
    socket: &Path,
    autonomy: &str,
    max_agents: Option<usize>,
    model: &Option<String>,
    prompt: &Option<String>,
    boot: Option<&Path>,
) -> Result<String, String> {
    let mut env_var_names = vec![
        "REPOMON_MCP_SOCKET",
        "REPOMON_MCP_AUTONOMY",
        "REPOMON_MCP_MODE",
        crate::roles::CONTROLLER_TOKEN_ENV,
    ];
    if max_agents.is_some() {
        env_var_names.push("REPOMON_MCP_MAX_AGENTS");
    }
    let raw_existing = std::env::var("OPENCODE_CONFIG_CONTENT").ok();
    let config_json = build_opencode_config_content(raw_existing.as_deref(), &env_var_names, boot)?;

    let mut env_parts = vec![
        format!("OPENCODE_CONFIG_CONTENT={}", shell_quote(&config_json)),
        format!(
            "REPOMON_MCP_SOCKET={}",
            shell_quote(&socket.to_string_lossy())
        ),
        format!("REPOMON_MCP_AUTONOMY={}", shell_quote(autonomy)),
        // The bridge serves the full catalog only when told to: unset is the worker surface.
        format!(
            "REPOMON_MCP_MODE={}",
            shell_quote(repomon_mcp::MCP_MODE_ORCHESTRATOR)
        ),
    ];
    if let Some(n) = max_agents {
        env_parts.push(format!(
            "REPOMON_MCP_MAX_AGENTS={}",
            shell_quote(&n.to_string())
        ));
    }
    let env_prefix = env_parts.join(" ");
    let mut command = format!("{env_prefix} {base}");

    if let Some(model) = model {
        command.push_str(" --model ");
        command.push_str(&shell_quote(model));
    }

    let goal = match prompt.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => format!("{}\n\n{p}", repomon_mcp::PERSONA),
        None => repomon_mcp::PERSONA.to_string(),
    };
    command.push_str(" --prompt ");
    command.push_str(&shell_quote(&goal));
    Ok(command)
}

/// Generate a fresh v4-shaped session UUID from system entropy for deterministic transcript lookup.
fn mint_session_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    // Two independent hasher draws give the 128 bits a UUID needs; each seeds from a fresh
    // per-process `RandomState` plus the nanos/counter so two calls in the same nanosecond still
    // diverge.
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(nanos ^ counter);
    let a = h1.finish();
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(counter.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ nanos.rotate_left(17));
    let b = h2.finish();

    // Force the version (4) and variant (RFC 4122, `10xx`) nibbles so this always parses as a
    // well-formed UUID even though it isn't cryptographically random.
    let time_low = (a >> 32) as u32;
    let time_mid = (a >> 16) as u16;
    let time_hi_and_version = ((a as u16) & 0x0FFF) | 0x4000;
    let clock_seq = (((b >> 48) as u16) & 0x3FFF) | 0x8000;
    let node = b & 0xFFFF_FFFF_FFFF;
    format!("{time_low:08x}-{time_mid:04x}-{time_hi_and_version:04x}-{clock_seq:04x}-{node:012x}")
}

/// Writes the orchestrator MCP configuration with its daemon endpoint and autonomy guardrails,
/// returning the file path.
fn write_orchestrator_mcp_config(
    socket: &Path,
    autonomy: &str,
    max_agents: Option<usize>,
) -> std::io::Result<PathBuf> {
    write_orchestrator_mcp_config_named(socket, autonomy, max_agents, &[], "repomind-mcp.json")
}

/// Like [`write_orchestrator_mcp_config`] but with extra env pairs and a caller-chosen file
/// name - standing runs write `repomind-standing-mcp.json` with the unattended guardrail env so
/// they never clobber (or inherit) the interactive session's config.
pub(crate) fn write_orchestrator_mcp_config_named(
    socket: &Path,
    autonomy: &str,
    max_agents: Option<usize>,
    extra_env: &[(&str, String)],
    filename: &str,
) -> std::io::Result<PathBuf> {
    let (program, bridge_args) = repomon_core::service::mcp_bridge_argv();
    let mut env = serde_json::Map::new();
    env.insert("REPOMON_MCP_SOCKET".into(), json!(socket.to_string_lossy()));
    env.insert("REPOMON_MCP_AUTONOMY".into(), json!(autonomy));
    // Explicit rather than implied by absence: a controller window is an ordinary lane window
    // now, so it could inherit a stray `REPOMON_MCP_MODE=agent` and silently serve the worker
    // catalog. Naming the mode here settles it.
    env.insert(
        "REPOMON_MCP_MODE".into(),
        json!(repomon_mcp::MCP_MODE_ORCHESTRATOR),
    );
    if let Some(n) = max_agents {
        env.insert("REPOMON_MCP_MAX_AGENTS".into(), json!(n.to_string()));
    }
    for (k, v) in extra_env {
        env.insert((*k).into(), json!(v));
    }
    let mcp_config = json!({
        "mcpServers": {
            "repomon": {
                "command": program.to_string_lossy(),
                "args": bridge_args,
                "env": Value::Object(env),
            }
        }
    });
    let cfg_dir = repomon_core::config::config_dir();
    repomon_core::private_fs::create_dir_all(&cfg_dir)?;
    let path = cfg_dir.join(filename);
    // Owner only: it carries the orchestrator's environment and the daemon's socket.
    repomon_core::private_fs::write(
        &path,
        serde_json::to_string_pretty(&mcp_config)
            .unwrap_or_default()
            .as_bytes(),
    )?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    /// A passed reset time and newer transcript activity must each independently clear stale pane
    /// quota text.
    #[test]
    fn new_windows_reject_old_transcripts_even_with_stamps_or_pane_evidence() {
        let now = chrono::Utc::now();
        let old = now - chrono::Duration::seconds(10);
        let summary = tsum_msg(
            "old",
            old,
            "Previous agent completion report with unique fingerprint text",
        );
        let mut windows = vec![agent::WindowMeta {
            name: "lane-1".into(),
            wid: 1,
            session: None,
            agent_kind: Some("claude-code".into()),
        }];
        let starts = HashMap::from([(1, now)]);
        let pair = pair_transcripts_to_windows_with_ages(
            std::slice::from_ref(&summary),
            &windows,
            now,
            &starts,
        );
        assert!(pair.new_bindings.is_empty());
        assert_eq!(pair.unpaired, vec!["lane-1"]);
        windows[0].session = Some("old".into());
        let pair = pair_transcripts_to_windows_with_ages(
            std::slice::from_ref(&summary),
            &windows,
            now,
            &starts,
        );
        assert_eq!(pair.assignment, vec![None]);
        assert_eq!(pair.duplicate_stamps, vec![(1, "lane-1".into())]);
        assert!(!activity_belongs_to_window(old, Some(now)));
        assert!(!activity_belongs_to_window(now, None));
        assert!(activity_belongs_to_window(now, Some(now)));
        let pair =
            pair_transcripts_to_windows_with_ages(&[summary], &windows, now, &HashMap::new());
        assert!(pair.new_bindings.is_empty());
        assert_eq!(pair.assignment, vec![None]);
    }

    #[test]
    fn rate_limit_lifts_once_the_reset_time_has_passed_even_without_new_activity() {
        // The pane never produced new output after the pause (auto-continue may still be
        // nudging it), but the reset instant it named has already come and gone, so the row
        // must stop claiming "rate-limited, resuming ~06:00".
        let pane = include_str!(
            "../../repomon-core/src/agent/fixtures/claude_session_limit_reset_passed.txt"
        );
        assert!(
            repomon_core::agent::detect_usage_limit(pane).is_some(),
            "sanity: the pane still reads as a usage-limit pause to the raw pane scan"
        );
        let detected_at = Utc.with_ymd_and_hms(2026, 9, 5, 2, 31, 0).unwrap();
        let reset_at = Utc.with_ymd_and_hms(2026, 9, 5, 6, 0, 0).unwrap();
        let last_activity_at = detected_at;
        let now = Utc.with_ymd_and_hms(2026, 9, 5, 11, 7, 0).unwrap();
        assert!(rate_limit_has_lifted(
            detected_at,
            Some(reset_at),
            last_activity_at,
            now
        ));
    }

    #[test]
    fn rate_limit_lifts_when_transcript_activity_postdates_the_pause() {
        // New transcript output proves a quota hold ended even when the original message had no
        // parseable reset time.
        let pane = include_str!(
            "../../repomon-core/src/agent/fixtures/claude_session_limit_then_resumed.txt"
        );
        let lim = repomon_core::agent::detect_usage_limit(pane)
            .expect("sanity: the pane still reads as a usage-limit pause to the raw pane scan");
        assert_eq!(
            lim.reset_at, None,
            "sanity: this message names no reset time"
        );
        let detected_at = Utc.with_ymd_and_hms(2026, 9, 5, 2, 31, 0).unwrap();
        let last_activity_at = Utc.with_ymd_and_hms(2026, 9, 5, 10, 45, 0).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 9, 5, 11, 7, 0).unwrap();
        assert!(rate_limit_has_lifted(
            detected_at,
            lim.reset_at,
            last_activity_at,
            now
        ));
    }

    /// Regression guard: a genuinely still-paused agent (reset still ahead, no new transcript
    /// activity) must keep reading as rate-limited. The fix must not clear pauses early.
    #[test]
    fn rate_limit_still_applies_before_reset_with_no_new_activity() {
        let detected_at = Utc.with_ymd_and_hms(2026, 9, 5, 2, 31, 0).unwrap();
        let reset_at = Utc.with_ymd_and_hms(2026, 9, 5, 6, 0, 0).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 9, 5, 3, 0, 0).unwrap();
        assert!(!rate_limit_has_lifted(
            detected_at,
            Some(reset_at),
            detected_at,
            now
        ));
    }

    #[test]
    fn quota_wall_reading_clears_once_its_own_countdown_elapses() {
        // A stale "resets in 2h 15m" message lingering in a short pane capture must not keep
        // reporting quota-exhausted past its own countdown.
        let mut deadlines = std::collections::HashMap::new();
        let t0 = Utc.with_ymd_and_hms(2026, 9, 5, 9, 0, 0).unwrap();
        let reading = Some("quota exhausted, resets in 2h 15m".to_string());
        // First sighting: fixes the deadline at t0 + 2h15m and reports it.
        assert_eq!(
            gate_quota_reading(&mut deadlines, "lane-9", reading.clone(), t0),
            reading
        );
        // Still within the window, even seeing the same lingering text again.
        let mid = t0 + chrono::Duration::hours(1);
        assert_eq!(
            gate_quota_reading(&mut deadlines, "lane-9", reading.clone(), mid),
            reading
        );

        let after = t0 + chrono::Duration::hours(3);
        assert_eq!(
            gate_quota_reading(&mut deadlines, "lane-9", reading, after),
            None
        );
    }

    #[test]
    fn open_ended_quota_wall_has_no_countdown_to_expire() {
        let mut deadlines = std::collections::HashMap::new();
        let now = Utc.with_ymd_and_hms(2026, 9, 5, 9, 0, 0).unwrap();
        let reading = Some("quota exhausted".to_string());
        assert_eq!(
            gate_quota_reading(&mut deadlines, "lane-9", reading.clone(), now),
            reading
        );
        let later = now + chrono::Duration::hours(10);
        assert_eq!(
            gate_quota_reading(&mut deadlines, "lane-9", reading.clone(), later),
            reading,
            "no parseable window means presence alone is the signal, forever"
        );
    }

    /// Live spinner and subagent evidence must override a transcript-only waiting state.
    #[test]
    fn running_subagents_outrank_a_transcript_that_says_waiting() {
        let pane =
            include_str!("../../repomon-core/src/agent/fixtures/claude_running_subagents.txt");
        let sub = repomon_core::agent::prompt::detect_subagent_running(pane);
        let spin = repomon_core::agent::prompt::detect_active_spinner(pane);
        let (status, reason) = status_from_pane(
            AgentStatus::Waiting,
            false,
            None,
            sub.as_deref(),
            spin.as_deref(),
            None,
        );
        assert_eq!(status, AgentStatus::Running);
        assert!(
            reason
                .as_deref()
                .is_some_and(|r| r.starts_with("subagent running:")),
            "reason was {reason:?}"
        );
    }

    /// Background-agent prose in scrollback must not override an idle composer.
    #[test]
    fn prose_about_background_agents_leaves_an_idle_pane_idle() {
        let pane = include_str!(
            "../../repomon-core/src/agent/fixtures/antigravity_idle_prose_subagents.txt"
        );
        let sub = repomon_core::agent::prompt::detect_subagent_running(pane);
        let spin = repomon_core::agent::prompt::detect_active_spinner(pane);
        let (status, reason) = status_from_pane(
            AgentStatus::Idle,
            true,
            None,
            sub.as_deref(),
            spin.as_deref(),
            None,
        );
        assert_eq!(status, AgentStatus::Idle);
        assert_eq!(reason, None);
    }

    /// A long tool call writes no transcript message, so the transcript decays to Idle while the
    /// pane is visibly streaming. The spinner is what the operator sees, so it wins.
    #[test]
    fn a_spinner_promotes_a_decayed_idle_transcript_to_running() {
        let (status, reason) = status_from_pane(
            AgentStatus::Idle,
            true,
            None,
            None,
            Some("Thinking (2m 14s, esc to interrupt)"),
            None,
        );
        assert_eq!(status, AgentStatus::Running);
        assert_eq!(
            reason.as_deref(),
            Some("spinner on screen: Thinking (2m 14s, esc to interrupt)")
        );
    }

    /// Background writes from an mtime-only monitor must not override a visibly idle pane.
    #[test]
    fn a_ticking_background_task_does_not_keep_an_idle_pane_running() {
        let pane =
            include_str!("../../repomon-core/src/agent/fixtures/antigravity_idle_prompt.txt");
        let sub = repomon_core::agent::prompt::detect_subagent_running(pane);
        let spin = repomon_core::agent::prompt::detect_active_spinner(pane);
        let (status, reason) = status_from_pane(
            AgentStatus::Running,
            true,
            None,
            sub.as_deref(),
            spin.as_deref(),
            None,
        );
        assert_eq!(status, AgentStatus::Idle);
        // Never "no output for 1s": the file IS changing, the agent is not.
        assert_eq!(
            reason.as_deref(),
            Some("background file activity only, pane at rest")
        );
    }

    /// The demotion must not reach an agent whose monitor can see turn boundaries. A Claude
    /// transcript frozen mid tool call reports `ended_turn: false`, and a capture taken between
    /// redraws can miss its spinner; a frozen pane is the stall detector's job, not this one's.
    #[test]
    fn a_mid_tool_call_transcript_is_never_demoted_by_a_quiet_pane() {
        let (status, reason) =
            status_from_pane(AgentStatus::Running, false, None, None, None, None);
        assert_eq!(status, AgentStatus::Running);
        assert_eq!(reason, None);
    }

    /// A working mtime-only agent still shows its spinner, and the spinner outranks the demotion.
    #[test]
    fn a_spinner_survives_the_mtime_only_demotion() {
        let (status, reason) = status_from_pane(
            AgentStatus::Running,
            true,
            None,
            None,
            Some("Thinking (12s, esc to interrupt)"),
            None,
        );
        assert_eq!(status, AgentStatus::Running);
        // Base Running is not promotable, so the pane adds no phrase; the row stays running.
        assert_eq!(reason, None);
    }

    /// A completed spinner must not keep the session running.
    #[test]
    fn a_finished_turn_stamp_does_not_read_as_running() {
        let pane =
            include_str!("../../repomon-core/src/agent/fixtures/claude_idle_done_spinner.txt");
        let sub = repomon_core::agent::prompt::detect_subagent_running(pane);
        let spin = repomon_core::agent::prompt::detect_active_spinner(pane);
        assert_eq!(spin, None, "a done stamp is not an active spinner");
        let (status, _) = status_from_pane(
            AgentStatus::Idle,
            true,
            None,
            sub.as_deref(),
            spin.as_deref(),
            None,
        );
        assert_eq!(status, AgentStatus::Idle);
    }

    /// Both edges of a Claude Code 2.1.x turn. The transcript is written lazily, so at the moment
    /// a turn starts it can still read Idle while the pane already shows the spinner (promoted),
    /// and when the turn ends the spinner carries a `done` stamp that must not read as work.
    #[test]
    fn claude_turn_edges_follow_the_pane_in_both_directions() {
        // Turn starts: transcript still Idle, spinner already on screen.
        let (start, reason) = status_from_pane(
            AgentStatus::Idle,
            true,
            None,
            None,
            Some("Thinking\u{2026} (3s \u{00b7} esc to interrupt)"),
            None,
        );
        assert_eq!(start, AgentStatus::Running);
        assert!(reason.unwrap().starts_with("spinner on screen:"));

        // Turn ends: the pane keeps the glyph but stamps the result, so nothing is live.
        let pane =
            include_str!("../../repomon-core/src/agent/fixtures/claude_idle_done_spinner.txt");
        let spin = repomon_core::agent::prompt::detect_active_spinner(pane);
        assert_eq!(spin, None);
        let (end, _) = status_from_pane(AgentStatus::Idle, true, None, None, spin.as_deref(), None);
        assert_eq!(end, AgentStatus::Idle);
    }

    /// Pane evidence must control both Antigravity turn edges despite unrelated
    /// conversation-database writes.
    #[test]
    fn antigravity_turn_edges_follow_the_pane_in_both_directions() {
        let (start, _) = status_from_pane(
            AgentStatus::Idle,
            true,
            None,
            None,
            Some("\u{280b} Generating (4s)"),
            None,
        );
        assert_eq!(start, AgentStatus::Running);

        // Turn ends: pane back at its composer while the conversation database keeps ticking.
        let pane =
            include_str!("../../repomon-core/src/agent/fixtures/antigravity_idle_prompt.txt");
        let sub = repomon_core::agent::prompt::detect_subagent_running(pane);
        let spin = repomon_core::agent::prompt::detect_active_spinner(pane);
        let (end, reason) = status_from_pane(
            AgentStatus::Running,
            true,
            None,
            sub.as_deref(),
            spin.as_deref(),
            None,
        );
        assert_eq!(end, AgentStatus::Idle);
        assert_eq!(
            reason.as_deref(),
            Some("background file activity only, pane at rest")
        );
    }

    /// Without a readable transcript, Codex placeholders derive both running and idle transitions
    /// from pane evidence.
    #[test]
    fn codex_placeholder_status_comes_entirely_from_its_pane() {
        let placeholder = window_placeholder_session(
            &mail_lane(1, &[]),
            AgentKind::Codex,
            "lane-1-1".to_string(),
        );
        assert_eq!(placeholder.status, AgentStatus::Idle);
        assert!(placeholder.ended_turn);

        let working = "\u{2022} Working (12s \u{00b7} Esc to interrupt)";
        let spin = repomon_core::agent::prompt::detect_active_spinner(working);
        assert!(
            spin.is_some(),
            "codex working footer must read as a spinner"
        );
        let (start, _) = status_from_pane(
            placeholder.status,
            placeholder.ended_turn,
            None,
            None,
            spin.as_deref(),
            None,
        );
        assert_eq!(start, AgentStatus::Running);

        let (end, _) = status_from_pane(AgentStatus::Running, true, None, None, None, None);
        assert_eq!(end, AgentStatus::Idle);
    }

    /// Current pane evidence distinguishes active work and pending questions from an idle
    /// transcript.
    #[test]
    fn antigravity_pane_shapes_classify_the_way_the_operator_sees_them() {
        let cases: [(&str, &str, AgentStatus); 5] = [
            (
                "working",
                include_str!(
                    "../../repomon-core/src/agent/fixtures/antigravity_working_spinner.txt"
                ),
                AgentStatus::Running,
            ),
            (
                "permission dialog",
                include_str!(
                    "../../repomon-core/src/agent/fixtures/antigravity_permission_dialog.txt"
                ),
                AgentStatus::Waiting,
            ),
            (
                "permission dialog at 80 columns",
                include_str!(
                    "../../repomon-core/src/agent/fixtures/antigravity_permission_dialog_80col.txt"
                ),
                AgentStatus::Waiting,
            ),
            (
                "folder trust",
                include_str!("../../repomon-core/src/agent/fixtures/antigravity_trust_dialog.txt"),
                AgentStatus::Waiting,
            ),
            (
                "turn finished",
                include_str!(
                    "../../repomon-core/src/agent/fixtures/antigravity_idle_after_turn.txt"
                ),
                AgentStatus::Idle,
            ),
        ];
        for (name, pane, want) in cases {
            let dialog = repomon_core::agent::prompt::detect_dialog(pane);
            let sub = repomon_core::agent::prompt::detect_subagent_running(pane);
            let spin = repomon_core::agent::prompt::detect_active_spinner(pane);
            let quota = repomon_core::agent::prompt::detect_quota_exhausted(pane);
            let (status, _) = status_from_pane(
                AgentStatus::Idle,
                true,
                dialog.as_ref().map(|d| d.summary()).as_deref(),
                sub.as_deref(),
                spin.as_deref(),
                quota.as_deref(),
            );
            assert_eq!(status, want, "{name} pane classified wrong");
        }
    }

    /// A background shell task ticking in the footer keeps touching the conversation database, so
    /// the mtime-only monitor calls the lane Running. The pane is at its composer and must win.
    #[test]
    fn antigravity_background_task_does_not_pin_the_row_to_running() {
        let pane = include_str!(
            "../../repomon-core/src/agent/fixtures/antigravity_idle_background_task.txt"
        );
        let sub = repomon_core::agent::prompt::detect_subagent_running(pane);
        let spin = repomon_core::agent::prompt::detect_active_spinner(pane);
        let quota = repomon_core::agent::prompt::detect_quota_exhausted(pane);
        let (status, reason) = status_from_pane(
            AgentStatus::Running,
            true,
            None,
            sub.as_deref(),
            spin.as_deref(),
            quota.as_deref(),
        );
        assert_eq!(status, AgentStatus::Idle);
        assert_eq!(
            reason.as_deref(),
            Some("background file activity only, pane at rest")
        );
    }

    /// A quota wall stops the agent without ending anything, so the row is idle. Say why instead
    /// of counting silence at it.
    #[test]
    fn a_quota_wall_reports_itself_instead_of_a_silence_timer() {
        let pane =
            include_str!("../../repomon-core/src/agent/fixtures/antigravity_quota_exhausted.txt");
        let quota = repomon_core::agent::prompt::detect_quota_exhausted(pane);
        let (status, reason) =
            status_from_pane(AgentStatus::Idle, true, None, None, None, quota.as_deref());
        assert_eq!(status, AgentStatus::Idle);
        assert_eq!(reason.as_deref(), Some("quota exhausted, resets in 2h 15m"));
    }

    /// A pane that is visibly working outranks a quota message still sitting in its scrollback.
    #[test]
    fn a_spinner_outranks_a_stale_quota_message() {
        let (status, reason) = status_from_pane(
            AgentStatus::Idle,
            true,
            None,
            None,
            Some("Generating..."),
            Some("quota exhausted"),
        );
        assert_eq!(status, AgentStatus::Running);
        assert_eq!(reason.as_deref(), Some("spinner on screen: Generating..."));
    }

    #[test]
    fn a_dialog_outranks_every_liveness_signal() {
        let (status, reason) = status_from_pane(
            AgentStatus::Running,
            false,
            Some("Bash: rm -rf build"),
            Some("subagent (3m)"),
            Some("Thinking"),
            None,
        );
        assert_eq!(status, AgentStatus::Waiting);
        assert_eq!(
            reason.as_deref(),
            Some("dialog pending: Bash: rm -rf build")
        );
    }

    #[test]
    fn every_status_explains_itself() {
        let now = chrono::Utc::now();
        let mut s = fake_agent_session();
        s.status = AgentStatus::Idle;
        s.last_activity_at = now - chrono::Duration::minutes(6);
        assert_eq!(transcript_status_reason(&s, now), "no output for 6m");

        s.status = AgentStatus::Waiting;
        assert_eq!(
            transcript_status_reason(&s, now),
            "turn ended, no output for 6m"
        );

        s.pending_prompt = Some("Edit: src/main.rs".into());
        assert_eq!(
            transcript_status_reason(&s, now),
            "dialog pending: Edit: src/main.rs"
        );

        s.pending_prompt = None;
        s.external = true;
        assert_eq!(
            transcript_status_reason(&s, now),
            "session running outside repomon"
        );
    }

    fn fake_agent_session() -> AgentSession {
        AgentSession {
            id: 1,
            agent: AgentKind::ClaudeCode,
            repo_id: 1,
            worktree_id: Some(1),
            started_at: chrono::Utc::now(),
            last_activity_at: chrono::Utc::now(),
            ended_at: None,
            manifest_path: std::path::PathBuf::new(),
            tool_call_count: 0,
            title: None,
            status: AgentStatus::Idle,
            external: false,
            session_id: None,
            resume_at: None,
            inferred: false,
            tmux_window: Some("lane-1".into()),
            last_message: None,
            pending_prompt: None,
            pending_dialog: None,
            stale: false,
            stalled_since: None,
            subagent_running: None,
            status_reason: None,
            attention_kind: None,
            ended_turn: true,
            gate: None,
            config_dir: None,
            custom_label: None,
            generated_label: None,
        }
    }

    #[test]
    fn config_snapshot_exposes_remote_state_without_the_raw_token() {
        let mut cfg = repomon_core::config::Config::default();
        cfg.remote.enabled = true;
        cfg.remote.bind = Some("100.121.102.39:7878".into());
        cfg.remote.token = Some("secret-token-1234".into());
        cfg.message_hop_refresh_senders = vec!["lane-81/3".into()];

        let snapshot = config_json(&cfg);
        assert_eq!(snapshot["remote_enabled"], true);
        assert_eq!(snapshot["remote_bind"], "100.121.102.39:7878");
        assert_eq!(snapshot["remote_token_masked"], "secr…1234");
        assert_eq!(
            snapshot["message_hop_refresh_senders"],
            json!(["lane-81/3"])
        );
        assert!(!snapshot.to_string().contains("secret-token-1234"));
    }

    /// Only the operator (no MCP identity) or another controller may put an agent in the
    /// controller lane. A worker holding a restricted identity in some other lane is refused.
    #[test]
    fn a_worker_identity_cannot_spawn_into_the_controller_lane() {
        assert!(controller_spawn_identity_refusal(None, 7).is_none());
        assert!(controller_spawn_identity_refusal(Some(7), 7).is_none());
        let refusal = controller_spawn_identity_refusal(Some(3), 7)
            .expect("a worker in lane 3 must be refused");
        assert!(
            refusal.contains("controller lane"),
            "unexpected message: {refusal}"
        );
    }

    #[test]
    fn the_controller_cap_refuses_once_max_controllers_are_running() {
        assert!(controller_cap_refusal(0, 2).is_none());
        assert!(controller_cap_refusal(1, 2).is_none());
        let refusal = controller_cap_refusal(2, 2).expect("at the cap");
        assert!(refusal.contains("2"), "unexpected message: {refusal}");
        assert!(controller_cap_refusal(3, 2).is_some());

        assert!(controller_cap_refusal(0, 0).is_some());
    }

    /// Use a local dedup set so warning assertions cannot leak state into other tests.
    #[test]
    fn deprecated_orchestrator_rpc_warns_once_per_method_per_process() {
        let mut seen = std::collections::HashSet::new();
        assert!(
            first_time_warned(&mut seen, "orchestrator.stop"),
            "first call for a method must warn"
        );
        assert!(
            !first_time_warned(&mut seen, "orchestrator.stop"),
            "a repeat call for the same method must not warn again"
        );
        assert!(
            first_time_warned(&mut seen, "orchestrator.key"),
            "a different method warns independently"
        );
        assert!(!first_time_warned(&mut seen, "orchestrator.key"));
    }

    /// The daemon writes the role and `repomon-mcp`'s policy layer reads it off the wire, so the
    /// two spellings must not drift.
    #[test]
    fn the_controller_role_string_matches_the_mcp_policy_layer() {
        assert_eq!(
            crate::repomind::CONTROLLER_ROLE,
            repomon_mcp::policy::CONTROLLER_ROLE
        );
    }

    /// `config.get` carries the `[repomind]` table so the desktop can show the home path and the
    /// controller cap without reading the config file itself. `home` is the raw setting (what a
    /// `config.set` would write back); `home_path` is the same value tilde-expanded.
    #[test]
    fn config_snapshot_exposes_the_repomind_table() {
        let mut cfg = repomon_core::config::Config::default();
        cfg.repomind.primary_agent = Some("codex".into());
        cfg.repomind.max_controllers = 3;

        let snapshot = config_json(&cfg);
        assert_eq!(snapshot["repomind"]["home"], "~/repomind");
        assert_eq!(
            snapshot["repomind"]["home_path"],
            json!(cfg.repomind_home().to_string_lossy())
        );
        assert_eq!(snapshot["repomind"]["primary_agent"], "codex");
        assert_eq!(snapshot["repomind"]["max_controllers"], 3);
    }

    fn mail_lane(id: i64, labels: &[Option<&str>]) -> Lane {
        let now = chrono::Utc::now();
        let repo = repomon_core::model::Repo {
            id,
            path: PathBuf::from(format!("/repo-{id}")),
            name: format!("repo-{id}"),
            added_at: now,
            worktree_root_template: None,
            hidden: false,
            position: None,
            label: None,
            accent: None,
            description: None,
        };
        let worktree = repomon_core::model::Worktree {
            id,
            repo_id: id,
            path: repo.path.clone(),
            branch: Some("main".into()),
            head: "0000000000000000000000000000000000000000".parse().unwrap(),
            is_main: true,
            name: "main".into(),
        };
        let state = repomon_core::model::WorktreeState {
            worktree_id: id,
            head: worktree.head,
            branch: worktree.branch.clone(),
            upstream: None,
            ahead: 0,
            behind: 0,
            dirty: Default::default(),
            last_commit_at: None,
            locked: false,
            prunable: false,
            merged: false,
            last_known: false,
            last_change_at: None,
        };
        let agent_sessions = labels
            .iter()
            .enumerate()
            .map(|(index, label)| AgentSession {
                id: index as i64 + 1,
                agent: AgentKind::ClaudeCode,
                repo_id: id,
                worktree_id: Some(id),
                started_at: now,
                last_activity_at: now,
                ended_at: None,
                manifest_path: PathBuf::from(format!("/session-{id}-{index}.jsonl")),
                tool_call_count: 0,
                title: None,
                status: AgentStatus::Waiting,
                external: false,
                session_id: Some(format!("session-{id}-{index}")),
                resume_at: None,
                inferred: false,
                tmux_window: Some(repomon_core::TmuxRuntime::slot_name(id, index + 1)),
                last_message: None,
                pending_prompt: None,
                pending_dialog: None,
                stale: false,
                stalled_since: None,
                subagent_running: None,
                status_reason: None,
                attention_kind: None,
                ended_turn: true,
                gate: None,
                config_dir: None,
                custom_label: label.map(str::to_string),
                generated_label: None,
            })
            .collect();
        Lane {
            id,
            repo,
            worktree,
            state,
            agent_sessions,
            last_activity_at: now,
            pinned: false,
            view_mode: None,
            role: None,
        }
    }

    fn mail_lane_with_agents(id: i64, agents: &[(Option<&str>, AgentKind)]) -> Lane {
        let now = chrono::Utc::now();
        let repo = repomon_core::model::Repo {
            id,
            path: PathBuf::from(format!("/repo-{id}")),
            name: format!("repo-{id}"),
            added_at: now,
            worktree_root_template: None,
            hidden: false,
            position: None,
            label: None,
            accent: None,
            description: None,
        };
        let worktree = repomon_core::model::Worktree {
            id,
            repo_id: id,
            path: repo.path.clone(),
            branch: Some("main".into()),
            head: "0000000000000000000000000000000000000000".parse().unwrap(),
            is_main: true,
            name: "main".into(),
        };
        let state = repomon_core::model::WorktreeState {
            worktree_id: id,
            head: worktree.head,
            branch: worktree.branch.clone(),
            upstream: None,
            ahead: 0,
            behind: 0,
            dirty: Default::default(),
            last_commit_at: None,
            locked: false,
            prunable: false,
            merged: false,
            last_known: false,
            last_change_at: None,
        };
        let agent_sessions = agents
            .iter()
            .enumerate()
            .map(|(index, (label, kind))| AgentSession {
                id: index as i64 + 1,
                agent: kind.clone(),
                repo_id: id,
                worktree_id: Some(id),
                started_at: now,
                last_activity_at: now,
                ended_at: None,
                manifest_path: PathBuf::from(format!("/session-{id}-{index}.jsonl")),
                tool_call_count: 0,
                title: None,
                status: AgentStatus::Waiting,
                external: false,
                session_id: Some(format!("session-{id}-{index}")),
                resume_at: None,
                inferred: false,
                tmux_window: Some(repomon_core::TmuxRuntime::slot_name(id, index + 1)),
                last_message: None,
                pending_prompt: None,
                pending_dialog: None,
                stale: false,
                stalled_since: None,
                subagent_running: None,
                status_reason: None,
                attention_kind: None,
                ended_turn: true,
                gate: None,
                config_dir: None,
                custom_label: label.map(str::to_string),
                generated_label: None,
            })
            .collect();
        Lane {
            id,
            repo,
            worktree,
            state,
            agent_sessions,
            last_activity_at: now,
            pinned: false,
            view_mode: None,
            role: None,
        }
    }

    #[tokio::test]
    async fn stored_message_event_wakes_push_delivery() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let ctx = Ctx::new(store.clone(), repomon_core::Config::default(), None);
        let lane = mail_lane(7, &[None]);
        let message = store
            .send_message(
                AgentAddress::new("lane-7/1"),
                resolved_named("operator", None),
                resolved_lane(&lane, 1).unwrap(),
                "wake now".into(),
                None,
            )
            .await
            .unwrap();

        announce_message_stored(&ctx, &message);
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            ctx.mail_delivery.notified(),
        )
        .await
        .expect("message storage should wake the delivery worker");
    }

    #[test]
    fn message_addresses_route_lane_slots_and_exact_labels() {
        let lanes = vec![mail_lane(7, &[Some("first"), Some("reviewer")])];
        let first = resolve_agent_message_address(&lanes, "lane-7").unwrap();
        assert_eq!(first.slot, Some(1));
        assert_eq!(first.address.as_str(), "lane-7/1");
        let second = resolve_agent_message_address(&lanes, "lane-7/2").unwrap();
        assert_eq!(second.slot, Some(2));
        assert_eq!(second.window.as_deref(), Some("lane-7-2"));
        let label = resolve_agent_message_address(&lanes, "@reviewer").unwrap();
        assert_eq!(label.address.as_str(), "lane-7/2");
        assert!(resolve_agent_message_address(&lanes, "lane-7/0").is_err());
    }

    #[test]
    fn message_addresses_route_lane_slots_with_heterogeneous_agents() {
        let lanes = vec![mail_lane_with_agents(
            7,
            &[
                (Some("first"), AgentKind::ClaudeCode),
                (Some("antigravity-worker"), AgentKind::Antigravity),
            ],
        )];
        let first = resolve_agent_message_address(&lanes, "lane-7/1").unwrap();
        assert_eq!(first.slot, Some(1));
        assert_eq!(first.agent_kind.as_deref(), Some("claude-code"));
        let second = resolve_agent_message_address(&lanes, "lane-7/2").unwrap();
        assert_eq!(second.slot, Some(2));
        assert_eq!(second.agent_kind.as_deref(), Some("antigravity"));
        let label = resolve_agent_message_address(&lanes, "@antigravity-worker").unwrap();
        assert_eq!(label.slot, Some(2));
        assert_eq!(label.agent_kind.as_deref(), Some("antigravity"));
    }

    #[test]
    fn message_slot_follows_window_when_activity_order_differs() {
        let mut lane = mail_lane(7, &[Some("first"), Some("second")]);
        lane.agent_sessions.swap(0, 1);
        let first = resolve_agent_message_address(&[lane], "lane-7/1").unwrap();
        assert_eq!(first.window.as_deref(), Some("lane-7"));
        assert_eq!(first.session_id.as_deref(), Some("session-7-0"));
    }

    #[test]
    fn missing_managed_message_slot_never_retargets_by_list_position() {
        let mut lane = mail_lane(7, &[Some("first"), Some("gone"), Some("current")]);
        lane.agent_sessions.remove(1);

        let error = resolve_agent_message_address(&[lane], "lane-7/2").unwrap_err();
        assert!(error.message.contains("has no agent slot 2"));
    }

    #[test]
    fn windowless_external_message_slot_uses_its_list_position() {
        let mut lane = mail_lane(7, &[Some("managed"), Some("external")]);
        lane.agent_sessions[1].external = true;
        lane.agent_sessions[1].tmux_window = None;

        let external = resolve_agent_message_address(&[lane], "lane-7/2").unwrap();
        assert_eq!(external.slot, Some(2));
        assert_eq!(external.window, None);
        assert_eq!(external.session_id.as_deref(), Some("session-7-1"));
    }

    #[test]
    fn duplicate_exact_message_labels_are_ambiguous() {
        let lanes = vec![
            mail_lane(7, &[Some("reviewer")]),
            mail_lane(8, &[Some("reviewer")]),
        ];
        let error = resolve_agent_message_address(&lanes, "@reviewer").unwrap_err();
        assert!(error.message.contains("ambiguous"));
    }

    fn resolved_sender(lane_id: Option<i64>, slot: Option<u32>) -> ResolvedAgentAddress {
        ResolvedAgentAddress {
            address: AgentAddress::new(match (lane_id, slot) {
                (Some(l), Some(s)) => format!("lane-{l}/{s}"),
                _ => "operator".to_string(),
            }),
            lane_id,
            slot,
            window: None,
            session_id: None,
            agent_kind: None,
        }
    }

    #[test]
    fn classify_token_recognizes_wildcards_and_falls_back_to_literal() {
        assert_eq!(classify_token("*"), AddressToken::GlobalWildcard);
        assert_eq!(classify_token(" * "), AddressToken::GlobalWildcard);
        assert_eq!(classify_token("lane-7/*"), AddressToken::LaneWildcard(7));
        assert_eq!(
            classify_token("lane-7/1"),
            AddressToken::Literal("lane-7/1".into())
        );
        assert_eq!(
            classify_token("operator"),
            AddressToken::Literal("operator".into())
        );
        // Malformed lane wildcards fall back to a literal token, resolved (and rejected) later
        // by `resolve_message_address` exactly like any other bad address.
        assert_eq!(
            classify_token("lane-abc/*"),
            AddressToken::Literal("lane-abc/*".into())
        );
        assert_eq!(
            classify_token("lane-/*"),
            AddressToken::Literal("lane-/*".into())
        );
        assert_eq!(classify_token("**"), AddressToken::Literal("**".into()));
    }

    #[test]
    fn expand_wildcard_targets_covers_lane_and_fleet_and_excludes_sender() {
        let lanes = vec![
            mail_lane(5, &[Some("a"), Some("b")]),
            mail_lane(6, &[Some("c")]),
        ];
        let outsider = resolved_sender(None, None);
        assert_eq!(
            expand_wildcard_targets(&lanes, Some(5), &outsider),
            vec!["lane-5/1", "lane-5/2"]
        );
        assert_eq!(
            expand_wildcard_targets(&lanes, None, &outsider),
            vec!["lane-5/1", "lane-5/2", "lane-6/1"]
        );
        let self_in_lane5 = resolved_sender(Some(5), Some(1));
        assert_eq!(
            expand_wildcard_targets(&lanes, None, &self_in_lane5),
            vec!["lane-5/2", "lane-6/1"]
        );
        assert_eq!(
            expand_wildcard_targets(&lanes, Some(5), &self_in_lane5),
            vec!["lane-5/2"]
        );
    }

    #[test]
    fn expand_message_targets_single_wildcard_and_list_dedupe() {
        let lanes = vec![
            mail_lane(5, &[Some("a"), Some("b")]),
            mail_lane(6, &[Some("c")]),
        ];
        let outsider = resolved_sender(None, None);

        let single_lane_wild = MessageTo::Single("lane-5/*".into());
        assert_eq!(
            expand_message_targets(&single_lane_wild, &lanes, &outsider).unwrap(),
            vec!["lane-5/1", "lane-5/2"]
        );

        let global = MessageTo::Single("*".into());
        assert_eq!(
            expand_message_targets(&global, &lanes, &outsider).unwrap(),
            vec!["lane-5/1", "lane-5/2", "lane-6/1"]
        );

        let list = MessageTo::Multi(vec!["lane-5/1".into(), "lane-6/1".into()]);
        assert_eq!(
            expand_message_targets(&list, &lanes, &outsider).unwrap(),
            vec!["lane-5/1", "lane-6/1"]
        );

        // Overlap between an explicit address and a wildcard that also covers it collapses to
        // one delivery.
        let overlap = MessageTo::Multi(vec!["lane-5/1".into(), "lane-5/*".into()]);
        assert_eq!(
            expand_message_targets(&overlap, &lanes, &outsider).unwrap(),
            vec!["lane-5/1", "lane-5/2"]
        );

        let self_in_lane5 = resolved_sender(Some(5), Some(1));
        let broadcast_excludes_self = MessageTo::Single("*".into());
        assert_eq!(
            expand_message_targets(&broadcast_excludes_self, &lanes, &self_in_lane5).unwrap(),
            vec!["lane-5/2", "lane-6/1"]
        );

        // An explicit self-address still goes through even though wildcard expansion excludes
        // it: only the *implicit* broadcast targets skip the sender.
        let explicit_self_plus_wildcard = MessageTo::Multi(vec!["lane-5/1".into(), "*".into()]);
        assert_eq!(
            expand_message_targets(&explicit_self_plus_wildcard, &lanes, &self_in_lane5).unwrap(),
            vec!["lane-5/1", "lane-5/2", "lane-6/1"]
        );
    }

    #[test]
    fn expand_message_targets_rejects_empty_list_and_blank_items() {
        let empty = MessageTo::Multi(vec![]);
        let error = expand_message_targets(&empty, &[], &resolved_sender(None, None)).unwrap_err();
        assert!(error.message.contains("must not be empty"));

        let blank = MessageTo::Multi(vec!["  ".into()]);
        let error = expand_message_targets(&blank, &[], &resolved_sender(None, None)).unwrap_err();
        assert!(error.message.contains("must not be empty"));
    }

    #[test]
    fn message_to_legacy_single_only_for_plain_non_wildcard_string() {
        assert_eq!(
            MessageTo::Single("lane-2/1".into()).as_legacy_single(),
            Some("lane-2/1")
        );
        assert_eq!(MessageTo::Single("*".into()).as_legacy_single(), None);
        assert_eq!(
            MessageTo::Single("lane-2/*".into()).as_legacy_single(),
            None
        );
        assert_eq!(
            MessageTo::Multi(vec!["lane-2/1".into()]).as_legacy_single(),
            None
        );
    }

    fn fit_snap(
        local: bool,
        focus_window: Option<&str>,
        focus_at: Option<std::time::Instant>,
        last_interaction: Option<std::time::Instant>,
    ) -> SessSnapshot {
        SessSnapshot {
            local,
            focus: focus_window.map(|w| (7i64, w.to_string())),
            fit_windows: Vec::new(),
            focus_at,
            last_interaction,
        }
    }

    #[test]
    fn fit_arbitration_across_sessions() {
        let now = std::time::Instant::now();
        let fresh = Some(now - std::time::Duration::from_secs(2));
        let stale = Some(now - std::time::Duration::from_secs(30));
        let earlier = Some(now - std::time::Duration::from_secs(10));
        let later = Some(now - std::time::Duration::from_secs(1));

        let caller = fit_snap(false, None, None, None);
        assert!(fit_allowed(&caller, &[], "lane-7", now));

        // Self-refit: the caller is never in `others`, so even holding a fresh focus itself it is
        // allowed. (An empty `others` models exclusion of self.)
        let self_focus = fit_snap(true, Some("lane-7"), fresh, later);
        assert!(fit_allowed(&self_focus, &[], "lane-7", now));

        // Rule 1: another Local (TUI) session with a fresh focus beat on the window denies, and
        // beats a remote caller regardless of interaction recency.
        let tui = fit_snap(true, Some("lane-7"), fresh, None);
        let remote_caller = fit_snap(false, None, None, later);
        assert!(!fit_allowed(&remote_caller, &[tui], "lane-7", now));

        // A Local focus on a DIFFERENT window doesn't block this window.
        let tui_other = fit_snap(true, Some("lane-9"), fresh, None);
        assert!(fit_allowed(&remote_caller, &[tui_other], "lane-7", now));

        let tui_stale = fit_snap(true, Some("lane-7"), stale, None);
        assert!(fit_allowed(&remote_caller, &[tui_stale], "lane-7", now));
        let tui_no_beat = fit_snap(true, Some("lane-7"), None, None);
        assert!(fit_allowed(&remote_caller, &[tui_no_beat], "lane-7", now));

        // Rule 2, order A: a remote peer that interacted MORE recently than the caller wins.
        let peer_newer = fit_snap(false, Some("lane-7"), fresh, later);
        let caller_old = fit_snap(false, None, None, earlier);
        assert!(!fit_allowed(&caller_old, &[peer_newer], "lane-7", now));

        // Rule 2, order B: a remote peer that interacted LESS recently than the caller yields.
        let peer_older = fit_snap(false, Some("lane-7"), fresh, earlier);
        let caller_new = fit_snap(false, None, None, later);
        assert!(fit_allowed(&caller_new, &[peer_older], "lane-7", now));

        // A remote peer that has never driven the agent never outranks the caller.
        let peer_idle = fit_snap(false, Some("lane-7"), fresh, None);
        assert!(fit_allowed(&caller_old, &[peer_idle], "lane-7", now));

        // A peer that HAS driven still wins over a caller that never has.
        let peer_any = fit_snap(false, Some("lane-7"), fresh, earlier);
        let caller_never = fit_snap(false, None, None, None);
        assert!(!fit_allowed(&caller_never, &[peer_any], "lane-7", now));

        // A remote peer with a STALE focus beat doesn't arbitrate, however recent its interaction.
        let peer_stale = fit_snap(false, Some("lane-7"), stale, later);
        assert!(fit_allowed(&caller_old, &[peer_stale], "lane-7", now));
    }

    #[test]
    fn multitasking_inactive_window_has_no_fit_claim_in_legacy_shape() {
        let now = std::time::Instant::now();
        let caller_interaction = Some(now - std::time::Duration::from_secs(10));
        let peer_interaction = Some(now - std::time::Duration::from_secs(1));
        let fresh = Some(now - std::time::Duration::from_secs(2));

        // This is the pre-fix multitasking shape: the caller can see lane-7-2 but its one
        // `focus_window` points elsewhere, while another live session still owns lane-7-2.
        // The denied fit makes agent.fit return the existing (larger) tmux grid to the small pane.
        let multitasking_caller = fit_snap(false, Some("lane-9"), fresh, caller_interaction);
        let peer = fit_snap(false, Some("lane-7-2"), fresh, peer_interaction);
        assert!(!fit_allowed(&multitasking_caller, &[peer], "lane-7-2", now));
    }

    #[test]
    fn multitasking_visible_window_gets_newer_fit_claim() {
        let now = std::time::Instant::now();
        let mut multitasking_caller = fit_snap(
            false,
            Some("lane-9"),
            Some(now - std::time::Duration::from_secs(1)),
            Some(now - std::time::Duration::from_secs(10)),
        );
        multitasking_caller.fit_windows = vec!["lane-7-2".to_string(), "lane-8".to_string()];
        let peer = fit_snap(
            false,
            Some("lane-7-2"),
            Some(now - std::time::Duration::from_secs(2)),
            Some(now - std::time::Duration::from_millis(500)),
        );

        // Even though the peer drove the agent more recently, the caller has just asserted that
        // lane-7-2 is visible and must fit its smaller multitasking cell. Before fit_windows, the
        // caller had no claim and this exact shape was denied by the test above.
        assert!(fit_allowed(&multitasking_caller, &[peer], "lane-7-2", now));

        let local_peer = fit_snap(
            true,
            Some("lane-7-2"),
            Some(now - std::time::Duration::from_secs(2)),
            None,
        );
        assert!(!fit_allowed(
            &multitasking_caller,
            &[local_peer],
            "lane-7-2",
            now
        ));
    }

    #[test]
    fn an_instruction_is_squashed_onto_one_line_before_it_is_typed() {
        // The composer takes one line: a newline mid-sentence would submit half an instruction.
        assert_eq!(
            collapse_instruction("New goal in plans/active/ship-r6.md:\n  Ship R6.\nPick it up."),
            "New goal in plans/active/ship-r6.md: Ship R6. Pick it up."
        );
        assert_eq!(collapse_instruction("  spaced  out  "), "spaced out");
        assert_eq!(collapse_instruction("   \n  "), "");
    }

    #[test]
    fn attention_kind_splits_waiting_into_end_of_turn_and_dialog() {
        // Two sessions in one lane, both `Waiting`: one simply stopped talking, the other is
        // sitting on a question. Clients read the word, so the overlay has to tell them apart.
        let mut lane = mail_lane(1, &[Some("ended"), Some("asking")]);
        lane.agent_sessions[1].pending_prompt = Some("Which auth method should we use?".into());
        let mut running = mail_lane(2, &[Some("working")]);
        running.agent_sessions[0].status = AgentStatus::Running;
        let mut lanes = vec![lane, running];

        stamp_attention_kind(&mut lanes);

        assert_eq!(
            lanes[0].agent_sessions[0].attention_kind.as_deref(),
            Some("end_of_turn")
        );
        assert_eq!(
            lanes[0].agent_sessions[1].attention_kind.as_deref(),
            Some("decision")
        );
        assert_eq!(
            lanes[1].agent_sessions[0].attention_kind.as_deref(),
            Some("none")
        );
    }

    #[test]
    fn session_visibility_rules() {
        // total, alive, managed_n, fresh
        // A live agent (alive>=1) is kept; with several stale transcripts, only the live one(s).
        assert_eq!(sessions_to_keep(5, Some(1), 0, 0), 1);
        // No live process and no managed window -> a /exit'ed session is dropped immediately without lingering.
        assert_eq!(sessions_to_keep(5, Some(0), 0, 0), 0);
        assert_eq!(sessions_to_keep(5, Some(0), 0, 1), 0);

        assert_eq!(sessions_to_keep(3, Some(0), 1, 0), 1);
        assert_eq!(sessions_to_keep(3, Some(0), 1, 1), 1);
        // When alive is known, keep = max(alive, managed_n) capped at total, without inflating on stale fresh transcripts.
        assert_eq!(sessions_to_keep(5, Some(2), 1, 3), 2);
        assert_eq!(sessions_to_keep(1, Some(5), 0, 0), 1);

        assert_eq!(sessions_to_keep(5, None, 1, 3), 3);
        assert_eq!(sessions_to_keep(2, None, 0, 0), 0);
        assert_eq!(sessions_to_keep(0, Some(0), 0, 0), 0);
    }

    #[test]
    fn session_id_validation_blocks_injection() {
        assert!(valid_session_id("44ba81d8-be2c-4f0b-b9b3-c228fa53cc79"));
        assert!(valid_session_id("abc_123-DEF"));
        // Anything that could break out of `claude --resume <id>` under `sh -c` is rejected.
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("x; touch /tmp/pwned"));
        assert!(!valid_session_id("$(id)"));
        assert!(!valid_session_id("a`whoami`"));
        assert!(!valid_session_id("a b"));
        assert!(!valid_session_id("a|b"));
        assert!(!valid_session_id("../../etc"));
    }

    #[test]
    fn an_unregistered_agent_name_is_never_run_as_a_shell_fragment() {
        use crate::conn::ConnKind;
        use crate::roles::ConnRole;
        let local = ConnKind::Local;
        let local_role = ConnRole::Local;
        let controller_role = ConnRole::Controller {
            key: "k".into(),
            lane_id: Some(1),
            max_actions: 10,
            unattended: false,
        };
        let agent_role = ConnRole::Agent { address: None };
        let paired = ConnKind::Remote {
            device: Some("phone".into()),
        };
        let shared_token = ConnKind::Remote { device: None };

        // The local operator may name a program or a path directly.
        for name in [
            "my-agent",
            "./bin/agent.sh",
            "/opt/tools/agent",
            "agent_v2+x",
        ] {
            assert_eq!(
                unregistered_agent_command(name, &local, &local_role).unwrap(),
                name
            );
        }
        // Nothing a shell would interpret gets through, from anyone.
        for name in [
            "touch /tmp/pwned; exec sh",
            "sh -c id",
            "agent --flag",
            "$(id)",
            "a`whoami`",
            "a|b",
            "a&b",
            "a>b",
            "a\nb",
            "FOO=bar agent",
            "'agent'",
            "-rf",
            "",
        ] {
            assert!(
                unregistered_agent_command(name, &local, &local_role).is_err(),
                "{name:?} must be refused"
            );
        }
        // A remote device, controller, or worker agent can only use registered agents.
        for caller in [&paired, &shared_token] {
            assert!(unregistered_agent_command("my-agent", caller, &local_role).is_err());
            assert!(
                unregistered_agent_command("touch /tmp/pwned; exec sh", caller, &local_role)
                    .is_err()
            );
        }
        for role in [&controller_role, &agent_role] {
            assert!(unregistered_agent_command("my-agent", &local, role).is_err());
            assert!(unregistered_agent_command("/bin/sh", &local, role).is_err());
        }
    }

    #[test]
    fn resolve_windows_reuses_last_good_only_on_probe_failure() {
        let mut last: Vec<String> = vec![];
        let mut misses = 0u8;
        // A successful probe is returned verbatim and remembered as last-good.
        assert_eq!(
            resolve_windows(
                Ok(vec!["lane-1".into(), "lane-2".into()]),
                &mut last,
                &mut misses
            ),
            vec!["lane-1", "lane-2"]
        );
        assert_eq!(last, vec!["lane-1", "lane-2"]);
        // A probe FAILURE reuses last-good instead of collapsing to empty (no spurious drop).
        assert_eq!(
            resolve_windows(Err("tmux spawn failed".into()), &mut last, &mut misses),
            vec!["lane-1", "lane-2"]
        );
        assert_eq!(last, vec!["lane-1", "lane-2"]);
    }

    /// A first scan slower than the wait does not hold the fleet read: the read goes on without
    /// it, the same scan is waited on again next time rather than started twice, and its answer
    /// is handed over once it is in.
    #[tokio::test]
    async fn a_slow_first_scan_does_not_hold_the_fleet_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let starts = Arc::new(AtomicUsize::new(0));
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let mut hold = Some(hold);
        let mut slot: FirstScan<u32> = None;
        let wait = std::time::Duration::from_millis(50);
        let mut start = || {
            starts.fetch_add(1, Ordering::SeqCst);
            let hold = hold.take().expect("the scan is started once");
            (
                vec![std::path::PathBuf::from("/lane")],
                tokio::task::spawn_blocking(move || {
                    hold.recv().ok();
                    7
                }),
            )
        };

        let began = std::time::Instant::now();
        assert!(
            first_scan_within(&mut slot, wait, &mut start)
                .await
                .is_none()
        );
        assert!(
            first_scan_within(&mut slot, wait, &mut start)
                .await
                .is_none()
        );
        assert!(began.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        release.send(()).unwrap();
        let (paths, scanned) =
            first_scan_within(&mut slot, std::time::Duration::from_secs(10), &mut start)
                .await
                .expect("the scan has answered");
        assert_eq!(paths, vec![std::path::PathBuf::from("/lane")]);
        assert_eq!(scanned, Ok(7));
        assert!(slot.is_none());
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reuse_per_path_on_failure_keeps_last_good_per_path() {
        use std::path::PathBuf;
        let (a, b) = (PathBuf::from("/a"), PathBuf::from("/b"));
        let paths = vec![a.clone(), b.clone()];
        let mut lg: HashMap<PathBuf, Vec<i32>> = HashMap::new();

        assert_eq!(
            reuse_per_path_on_failure(Ok(vec![vec![1, 2], vec![3]]), &paths, &mut lg),
            vec![vec![1, 2], vec![3]]
        );
        assert_eq!(lg.get(&a), Some(&vec![1, 2]));
        // A scan-task failure reuses the cached per-path results instead of collapsing to empty.
        assert_eq!(
            reuse_per_path_on_failure(Err("scan panicked".into()), &paths, &mut lg),
            vec![vec![1, 2], vec![3]]
        );
        // A path with no cached value falls back to empty (not a panic).
        assert_eq!(
            reuse_per_path_on_failure::<i32>(Err("x".into()), &[PathBuf::from("/c")], &mut lg),
            vec![Vec::<i32>::new()]
        );
    }

    #[test]
    fn resolve_windows_rides_out_a_one_tick_total_vanish() {
        // last-good is non-empty; a single empty probe is treated as a likely tmux server bounce.
        let mut last: Vec<String> = vec!["lane-1".into()];
        let mut misses = 0u8;
        // First empty: reuse last-good (don't drop everyone for a blip).
        assert_eq!(
            resolve_windows(Ok(vec![]), &mut last, &mut misses),
            vec!["lane-1"]
        );
        assert_eq!(misses, 1);
        // Sustained empty (EMPTY_WINDOWS_CONFIRM in a row): accept it - agents really are gone.
        assert_eq!(
            resolve_windows(Ok(vec![]), &mut last, &mut misses),
            Vec::<String>::new()
        );
        assert!(last.is_empty());

        resolve_windows(Ok(vec!["lane-9".into()]), &mut last, &mut misses);
        assert_eq!(misses, 0);
    }

    #[test]
    fn resolve_windows_accepts_empty_immediately_once_last_good_is_reconciled() {
        // Removing an explicitly killed window from the cache lets the next empty probe take effect
        // without total-vanish debounce.
        let mut last: Vec<String> = vec!["lane-1".into()];
        let mut misses = 0u8;
        last.retain(|w| w != "lane-1"); // what `kill_and_forget` does synchronously on kill
        assert_eq!(
            resolve_windows(Ok(vec![]), &mut last, &mut misses),
            Vec::<String>::new()
        );
        assert_eq!(misses, 0);
    }

    /// A minimal transcript summary for pairing tests: `sid` + activity time.
    fn tsum(sid: &str, last_activity: chrono::DateTime<chrono::Utc>) -> agent::TranscriptSummary {
        agent::TranscriptSummary {
            kind: repomon_core::model::AgentKind::ClaudeCode,
            manifest_path: PathBuf::from(format!("/tmp/{sid}.jsonl")),
            cwd: None,
            last_activity,
            tool_call_count: 0,
            status: repomon_core::model::AgentStatus::Idle,
            title: None,
            last_message: None,
            config_dir: None,
            session_id: Some(sid.to_string()),
            ended_turn: false,
        }
    }

    /// A `tsum` that also carries a last message, so it has a pane-evidence fingerprint.
    fn tsum_msg(
        sid: &str,
        last_activity: chrono::DateTime<chrono::Utc>,
        last_message: &str,
    ) -> agent::TranscriptSummary {
        agent::TranscriptSummary {
            last_message: Some(last_message.to_string()),
            ..tsum(sid, last_activity)
        }
    }

    fn candidate_sids(p: &Pairing) -> Vec<&str> {
        p.new_bindings.iter().map(|b| b.sid.as_str()).collect()
    }

    fn wm(name: &str, wid: u64, sid: Option<&str>) -> agent::WindowMeta {
        agent::WindowMeta {
            name: name.into(),
            wid,
            session: sid.map(str::to_string),
            agent_kind: None,
        }
    }

    fn wm_kind(name: &str, wid: u64, sid: Option<&str>, kind: Option<&str>) -> agent::WindowMeta {
        agent::WindowMeta {
            name: name.into(),
            wid,
            session: sid.map(str::to_string),
            agent_kind: kind.map(str::to_string),
        }
    }

    /// Activity times t(0) < t(1) < … in 10s steps, so several consecutive stamps all count
    /// as "fresh" (within `RECENTLY_ACTIVE_SECS`) relative to a nearby `now`.
    fn t(n: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(1_700_000_000 + n * 10, 0).unwrap()
    }

    #[test]
    fn first_contact_stays_placeholder_until_pane_evidence() {
        // First contact (nothing bound yet): no transcript is exposed on a window until pane
        // evidence confirms it. This prevents a stale transcript from appearing over a new pane.
        let summaries = vec![tsum("c", t(3)), tsum("b", t(2)), tsum("a", t(1))];
        let windows = vec![wm("lane-5", 1, None), wm("lane-5-2", 2, None)];
        let p = pair_transcripts_to_windows(&summaries, &windows, t(3));
        assert_eq!(p.assignment, vec![None, None, None]);
        // The two newest transcripts are actively fresh → both are nominated for bindings,
        // with every window as a legal stamp target for the evidence pass.
        let mut sids = candidate_sids(&p);
        sids.sort();
        assert_eq!(sids, vec!["b", "c"]);
        assert_eq!(
            p.probe,
            vec![(1, "lane-5".to_string()), (2, "lane-5-2".to_string())]
        );
        assert_eq!(
            p.unpaired,
            vec!["lane-5-2".to_string(), "lane-5".to_string()]
        );
    }

    #[test]
    fn pairing_sticks_across_activity_flip() {
        // The reported bug: two bound agents swap activity rank; the pairing must not move.
        let windows = vec![wm("lane-7", 1, Some("a")), wm("lane-7-2", 2, Some("b"))];

        let p = pair_transcripts_to_windows(&[tsum("b", t(2)), tsum("a", t(1))], &windows, t(2));
        assert_eq!(
            p.assignment,
            vec![Some("lane-7-2".into()), Some("lane-7".into())]
        );
        assert!(p.new_bindings.is_empty());
        // …then a takes a turn and the order flips: same windows per session id.
        let p = pair_transcripts_to_windows(&[tsum("a", t(3)), tsum("b", t(2))], &windows, t(3));
        assert_eq!(
            p.assignment,
            vec![Some("lane-7".into()), Some("lane-7-2".into())]
        );
        assert!(p.new_bindings.is_empty());
        assert!(p.unpaired.is_empty());
    }

    #[test]
    fn first_contact_binds_then_holds_through_flip() {
        // Unbound windows (daemon restart / pre-upgrade agents) stay placeholders while the
        // candidates await evidence; re-running with confirmed bindings and flipped activity
        // keeps the original assignment.
        let unbound = vec![wm("lane-7", 1, None), wm("lane-7-2", 2, None)];
        let p = pair_transcripts_to_windows(&[tsum("b", t(2)), tsum("a", t(1))], &unbound, t(2));
        assert_eq!(p.assignment, vec![None, None]);
        let bound = vec![wm("lane-7", 1, Some("a")), wm("lane-7-2", 2, Some("b"))];
        let p = pair_transcripts_to_windows(&[tsum("a", t(3)), tsum("b", t(2))], &bound, t(3));
        assert_eq!(
            p.assignment,
            vec![Some("lane-7".into()), Some("lane-7-2".into())]
        );
        assert!(p.new_bindings.is_empty());
    }

    #[test]
    fn slot_recycling_pairs_new_transcript_to_new_window() {
        // Slot 1 (`lane-7`) died and was respawned: same NAME, higher window id, no binding.
        // The surviving agent b keeps its bound `lane-7-2`; newcomer c awaits pane evidence
        // against the recycled window instead of inheriting it by slot-name order.
        let windows = vec![wm("lane-7", 7, None), wm("lane-7-2", 2, Some("b"))];
        let p = pair_transcripts_to_windows(&[tsum("c", t(9)), tsum("b", t(2))], &windows, t(9));
        assert_eq!(p.assignment, vec![None, Some("lane-7-2".into())]);
        assert_eq!(candidate_sids(&p), vec!["c"]);
        assert_eq!(p.probe, vec![(7, "lane-7".to_string())]);
        assert_eq!(p.unpaired, vec!["lane-7".to_string()]);
    }

    #[test]
    fn one_tick_transcript_flap_does_not_rebind() {
        // b's transcript flaps out for one tick: its window merely goes unpaired (placeholder
        // target); it is NOT rebound to the surviving transcript and no binding is written.
        let windows = vec![wm("lane-7", 1, Some("a")), wm("lane-7-2", 2, Some("b"))];
        let p = pair_transcripts_to_windows(&[tsum("a", t(3))], &windows, t(3));
        assert_eq!(p.assignment, vec![Some("lane-7".into())]);
        assert!(p.new_bindings.is_empty());
        assert_eq!(p.unpaired, vec!["lane-7-2".to_string()]);
    }

    #[test]
    fn stale_binding_released_to_a_genuinely_new_transcript() {
        // The bound transcript is gone AND a new (actively writing) one needs a window: the
        // stale binding is released, but its replacement remains a candidate until confirmed.
        let windows = vec![wm("lane-7", 1, Some("x"))];
        let p = pair_transcripts_to_windows(&[tsum("y", t(5))], &windows, t(5));
        assert_eq!(p.assignment, vec![None]);
        assert_eq!(candidate_sids(&p), vec!["y"]);
        assert_eq!(p.probe, vec![(1, "lane-7".to_string())]);
        assert_eq!(p.unpaired, vec!["lane-7".to_string()]);
    }

    #[test]
    fn placeholder_target_is_the_newest_unpaired_window() {
        // One transcript, two windows (second freshly spawned, no `.jsonl` yet): the leftover
        // is the NEWEST window (highest id) so the placeholder lands on the fresh spawn.
        let windows = vec![wm("lane-5", 1, None), wm("lane-5-2", 2, None)];
        let p = pair_transcripts_to_windows(&[tsum("a", t(1))], &windows, t(1));
        assert_eq!(p.assignment, vec![None]);
        assert_eq!(
            p.unpaired,
            vec!["lane-5-2".to_string(), "lane-5".to_string()]
        );
        // Even with enough candidate transcripts, both windows remain placeholders until evidence.
        let p = pair_transcripts_to_windows(
            &[tsum("b", t(2)), tsum("a", t(1))],
            &[wm("lane-5", 1, None), wm("lane-5-2", 2, None)],
            t(2),
        );
        assert_eq!(p.assignment, vec![None, None]);
        assert_eq!(
            p.unpaired,
            vec!["lane-5-2".to_string(), "lane-5".to_string()]
        );
    }

    #[test]
    fn spawn_race_keeps_a_stale_transcript_off_the_new_window() {
        // A stale external transcript must not attach to a freshly spawned window before that agent
        // writes its own transcript.
        let windows = vec![wm("lane-7", 5, None)];
        let stale = tsum("e", t(0));
        let p = pair_transcripts_to_windows(std::slice::from_ref(&stale), &windows, t(100));
        assert_eq!(p.assignment, vec![None]);
        assert_eq!(p.unpaired, vec!["lane-7".to_string()]);
        assert!(
            p.new_bindings.is_empty(),
            "a quiet transcript is a guess, not a binding"
        );
        // The real transcript appears (actively writing): it becomes the sole stamp candidate;
        // both transcripts remain external for this response and the pane stays a placeholder.
        let p = pair_transcripts_to_windows(&[tsum("x", t(100)), stale], &windows, t(100));
        assert_eq!(p.assignment, vec![None, None]);
        assert_eq!(candidate_sids(&p), vec!["x"]);
        assert_eq!(p.unpaired, vec!["lane-7".to_string()]);
    }

    #[test]
    fn duplicate_stamp_on_a_second_window_is_flagged_for_clearing_and_still_placeholders() {
        // Duplicate stamps keep only the first display claim; other windows must remain visible as
        // placeholders while their stamps are cleared.
        let windows = vec![
            wm("lane-81-5", 20, Some("dup")),
            wm("lane-81-6", 58, Some("dup")),
            wm("lane-81-9", 65, Some("dup")),
        ];
        let p = pair_transcripts_to_windows(&[tsum("dup", t(0))], &windows, t(100));

        assert_eq!(p.assignment, vec![Some("lane-81-5".to_string())]);

        assert_eq!(
            p.duplicate_stamps,
            vec![(58, "lane-81-6".to_string()), (65, "lane-81-9".to_string())]
        );
        // …and STILL surface (as placeholders), not vanish from the lane.
        let mut unpaired = p.unpaired.clone();
        unpaired.sort();
        assert_eq!(
            unpaired,
            vec!["lane-81-6".to_string(), "lane-81-9".to_string()]
        );
        // No fresh binding is nominated for a sid whose window is already (over-)claimed.
        assert!(p.new_bindings.is_empty());
    }

    #[test]
    fn direct_bind_allowed_requires_the_lanes_only_window() {
        // A free-window count cannot establish uniqueness when other windows in the lane may
        // already carry the same stamp.
        assert!(
            direct_bind_allowed(1, 1, 1),
            "single-window lane: safe to bind directly"
        );
        assert!(
            !direct_bind_allowed(1, 1, 2),
            "a second window exists in the lane: the sid could already be bound to it"
        );
        assert!(
            !direct_bind_allowed(1, 1, 7),
            "matches the live incident's lane shape: 1 unclaimed candidate, 1 free window, 7 total"
        );
        // Headcount mismatches are still always rejected regardless of lane size.
        assert!(!direct_bind_allowed(2, 1, 1));
        assert!(!direct_bind_allowed(1, 2, 1));
        assert!(!direct_bind_allowed(0, 0, 1));
    }

    #[test]
    fn idle_agent_recovers_its_unstamped_window_by_pane_evidence() {
        // An idle transcript with a distinctive fingerprint can recover its unstamped window even
        // without fresh activity.
        let msg = "recovered idle agent distinctive last message tail marker";
        let windows = vec![wm("lane-7", 1, None)];
        let p = pair_transcripts_to_windows(&[tsum_msg("a", t(0), msg)], &windows, t(100));
        assert_eq!(p.assignment, vec![None]);
        assert_eq!(candidate_sids(&p), vec!["a"]);
        assert_eq!(
            p.new_bindings[0].needles,
            message_needles("claude-code", msg)
        );
        assert_eq!(p.unpaired, vec!["lane-7".to_string()]);
    }

    #[test]
    fn restart_recovers_two_idle_agents_to_their_own_windows() {
        // Two idle agents, both windows unstamped after a restart. They remain placeholders
        // while the evidence pass pins each to the window whose pane shows ITS OWN last
        // message - never crosswise.
        let ma = "idle alpha last message evidence tail one two three";
        let mb = "idle bravo last message evidence tail four five six";
        let windows = vec![wm("lane-7", 1, None), wm("lane-7-2", 2, None)];
        let p = pair_transcripts_to_windows(
            &[tsum_msg("b", t(1), mb), tsum_msg("a", t(0), ma)],
            &windows,
            t(100),
        );
        let mut sids = candidate_sids(&p);
        sids.sort();
        assert_eq!(sids, vec!["a", "b"]);
        // Each agent's message sits on its own pane; evidence must resolve each to its window.
        let panes = vec![
            (
                1,
                "lane-7".to_string(),
                normalize_fingerprint(&format!("✻ {ma}\n❯")),
            ),
            (
                2,
                "lane-7-2".to_string(),
                normalize_fingerprint(&format!("✻ {mb}\n❯")),
            ),
        ];
        let mut got = confirmed_stamps(&p.new_bindings, &panes);
        got.sort();
        assert_eq!(
            got,
            vec![
                (
                    1,
                    "lane-7".to_string(),
                    "a".to_string(),
                    AgentKind::ClaudeCode
                ),
                (
                    2,
                    "lane-7-2".to_string(),
                    "b".to_string(),
                    AgentKind::ClaudeCode
                ),
            ]
        );
    }

    #[test]
    fn idle_recovery_without_matching_pane_stamps_nothing() {
        // A nominated idle agent (unstamped window + fingerprint) whose message is NOT on the
        // captured pane - scrolled off, or the window is a fresh-spawn stand-in showing a
        // different agent - gets no 1:1 evidence, so nothing is stamped and no guess wedges.
        let msg = "idle agent whose tail is not on the captured pane at all";
        let windows = vec![wm("lane-7", 1, None)];
        let p = pair_transcripts_to_windows(&[tsum_msg("a", t(0), msg)], &windows, t(100));
        assert_eq!(candidate_sids(&p), vec!["a"]);
        let panes = vec![(
            1,
            "lane-7".to_string(),
            normalize_fingerprint("a completely different agent booting up on this pane"),
        )];
        assert!(confirmed_stamps(&p.new_bindings, &panes).is_empty());
    }

    #[test]
    fn idle_transcript_without_fingerprint_is_not_nominated() {
        // A quiet transcript with no distinctive last message (too short to fingerprint, or
        // None) stays external while the pane remains a placeholder: no evidence means no
        // display guess and no durable binding.
        let windows = vec![wm("lane-7", 1, None)];
        // Too short to fingerprint (< FINGERPRINT_MIN normalized chars).
        let p = pair_transcripts_to_windows(&[tsum_msg("a", t(0), "ok")], &windows, t(100));
        assert!(p.new_bindings.is_empty());

        let p = pair_transcripts_to_windows(&[tsum("a", t(0))], &windows, t(100));
        assert!(p.new_bindings.is_empty());
    }

    #[test]
    fn clear_rotation_rebinds_window_to_the_live_transcript() {
        // Session rotation must retain the old display binding until pane evidence confirms the
        // continuation.
        let windows = vec![wm("lane-7", 1, Some("e"))];
        let p =
            pair_transcripts_to_windows(&[tsum("x", t(100)), tsum("e", t(0))], &windows, t(100));
        assert_eq!(
            p.assignment,
            vec![None, Some("lane-7".into())],
            "the live transcript awaits evidence; the stale-but-still-bound one keeps its display"
        );
        assert_eq!(candidate_sids(&p), vec!["x"]);
        assert_eq!(p.probe, vec![(1, "lane-7".to_string())]);
    }

    #[test]
    fn clear_rotation_releases_the_rotated_window_not_the_coldest() {
        // Offer the most recently quiet binding to a continuation, preserving unrelated idle agents
        // until evidence confirms reassignment.
        let windows = vec![wm("lane-7", 1, Some("a")), wm("lane-7-2", 2, Some("b"))];
        let p = pair_transcripts_to_windows(
            &[tsum("c", t(100)), tsum("a", t(50)), tsum("b", t(0))],
            &windows,
            t(100),
        );
        assert_eq!(
            p.assignment,
            vec![None, Some("lane-7".into()), Some("lane-7-2".into())],
            "c awaits evidence for a's offered window; a and b both keep their own displays"
        );
        assert_eq!(candidate_sids(&p), vec!["c"]);
        assert_eq!(p.probe, vec![(1, "lane-7".to_string())]);
    }

    #[test]
    fn permanently_unbound_fresh_transcript_never_displaces_an_idle_valid_binding() {
        // An unrelated external transcript must not steal a valid window display through headcount
        // alone, even across repeated scans.
        let windows = vec![
            wm("lane-81", 1, Some("bound")),
            wm("lane-81-2", 2, Some("other")),
        ];
        let p = pair_transcripts_to_windows(
            &[
                tsum("operator", t(100)),
                tsum("bound", t(10)),
                tsum("other", t(0)),
            ],
            &windows,
            t(100),
        );
        assert_eq!(
            p.assignment,
            vec![None, Some("lane-81".into()), Some("lane-81-2".into())],
            "both idle-but-bound sessions keep their real windows; the unrelated fresh one stays external"
        );
        // Re-running against the exact same input (simulating the next poll tick, nothing
        // resolved) must be identical - no flip-flopping.
        let p2 = pair_transcripts_to_windows(
            &[
                tsum("operator", t(100)),
                tsum("bound", t(10)),
                tsum("other", t(0)),
            ],
            &windows,
            t(100),
        );
        assert_eq!(
            p.assignment, p2.assignment,
            "must not flip-flop tick to tick"
        );
    }

    #[test]
    fn fresh_external_does_not_steal_a_bound_window_when_a_free_one_exists() {
        // An idle bound agent e plus a fresh unpaired transcript x: with a free window
        // available, x becomes a candidate for that free window and e's binding is left alone -
        // supersession only fires when the fresh transcript would otherwise have no home.
        let windows = vec![wm("lane-7", 1, Some("e")), wm("lane-7-2", 9, None)];
        let p =
            pair_transcripts_to_windows(&[tsum("x", t(100)), tsum("e", t(0))], &windows, t(100));
        assert_eq!(p.assignment, vec![None, Some("lane-7".into())]);
        assert_eq!(candidate_sids(&p), vec!["x"]);
        assert_eq!(p.probe, vec![(9, "lane-7-2".to_string())]);
    }

    #[test]
    fn idle_bound_pairing_holds_without_fresh_claimants() {
        // Nothing fresh in the lane (everyone idle): stale-bound windows keep their agents -
        // supersession must never shuffle a merely-idle fleet.
        let windows = vec![wm("lane-7", 1, Some("a")), wm("lane-7-2", 2, Some("b"))];
        let p = pair_transcripts_to_windows(&[tsum("b", t(1)), tsum("a", t(0))], &windows, t(100));
        assert_eq!(
            p.assignment,
            vec![Some("lane-7-2".into()), Some("lane-7".into())]
        );
        assert!(p.new_bindings.is_empty());
    }

    #[test]
    fn select_kept_summaries_protects_bound_sessions() {
        // A bound-but-quiet agent (its window is alive - that IS liveness) must survive
        // truncation ahead of newer unbound transcripts; output stays newest-first. `now` is
        // far past every activity time so freshness plays no part here.
        let bound: std::collections::HashSet<String> = ["a".to_string()].into();
        let kept = select_kept_summaries(
            vec![tsum("e1", t(3)), tsum("e2", t(2)), tsum("a", t(1))],
            &bound,
            2,
            t(1000),
        );
        let ids: Vec<&str> = kept
            .iter()
            .filter_map(|s| s.session_id.as_deref())
            .collect();
        assert_eq!(ids, vec!["e1", "a"]);

        let kept =
            select_kept_summaries(vec![tsum("e1", t(3)), tsum("a", t(1))], &bound, 5, t(1000));
        assert_eq!(kept.len(), 2);
        // More bound sessions than `keep` says: the windows win (each proves a live agent).
        let bound: std::collections::HashSet<String> = ["a".to_string(), "b".to_string()].into();
        let kept =
            select_kept_summaries(vec![tsum("b", t(3)), tsum("a", t(1))], &bound, 1, t(1000));
        assert_eq!(kept.len(), 2);
    }

    fn tsession(sid: &str) -> repomon_core::model::AgentSession {
        let mut s = repomon_core::model::AgentSession {
            id: 0,
            agent: AgentKind::ClaudeCode,
            repo_id: 1,
            worktree_id: Some(1),
            started_at: chrono::Utc::now(),
            last_activity_at: chrono::Utc::now(),
            ended_at: None,
            manifest_path: std::path::PathBuf::new(),
            tool_call_count: 0,
            title: None,
            status: AgentStatus::Idle,
            external: false,
            session_id: Some(sid.to_string()),
            resume_at: None,
            inferred: false,
            tmux_window: None,
            last_message: None,
            pending_prompt: None,
            pending_dialog: None,
            stale: false,
            stalled_since: None,
            subagent_running: None,
            status_reason: None,
            attention_kind: None,
            ended_turn: true,
            gate: None,
            config_dir: None,
            custom_label: None,
            generated_label: None,
        };
        s.id = 0;
        s
    }

    #[test]
    fn apply_session_order_reorders_known_and_appends_unknown() {
        let mut sessions = vec![tsession("a"), tsession("b"), tsession("c")];
        apply_session_order(&mut sessions, &["c".to_string(), "a".to_string()]);
        let sids: Vec<_> = sessions
            .iter()
            .map(|s| s.session_id.clone().unwrap())
            .collect();
        assert_eq!(sids, ["c", "a", "b"]);

        // Sessions with no transcript id at all (placeholders) also append in wire order.
        let mut mixed = vec![
            tsession("a"),
            {
                let mut p = tsession("x");
                p.session_id = None;
                p
            },
            tsession("b"),
        ];
        apply_session_order(&mut mixed, &["b".to_string(), "a".to_string()]);
        let sids: Vec<_> = mixed.iter().map(|s| s.session_id.clone()).collect();
        assert_eq!(sids, [Some("b".into()), Some("a".into()), None]);

        // Managed windows use their own identity even when no transcript exists (Codex and
        // just-spawned placeholders), so they participate in manual ordering.
        let mut managed = vec![
            {
                let mut p = tsession("a");
                p.tmux_window = Some("lane-7".into());
                p
            },
            {
                let mut p = tsession("unused");
                p.session_id = None;
                p.tmux_window = Some("lane-7-2".into());
                p
            },
        ];
        apply_session_order(
            &mut managed,
            &["win:lane-7-2".to_string(), "win:lane-7".to_string()],
        );
        let windows: Vec<_> = managed
            .iter()
            .map(|session| session.tmux_window.as_deref().unwrap())
            .collect();
        assert_eq!(windows, ["lane-7-2", "lane-7"]);
        assert_eq!(session_identity_keys(&managed[0]), ["win:lane-7-2"]);

        let mut untouched = vec![tsession("a"), tsession("b")];
        apply_session_order(&mut untouched, &[]);
        let sids: Vec<_> = untouched
            .iter()
            .map(|s| s.session_id.clone().unwrap())
            .collect();
        assert_eq!(sids, ["a", "b"]);
    }

    #[test]
    fn message_fingerprint_normalizes_and_gates() {
        // Markdown styling and line wrapping vanish under normalization.
        let m = "**Done!** The deploy isn't blocked on the invite anymore.";
        let f = message_fingerprint(Some(m)).unwrap();
        assert!(pane_text_contains(
            "✻ Done! The deploy isn't\nblocked on the invite anymore.\n❯",
            &f
        ));

        assert!(!pane_text_contains(
            "recap: building Store Listen landing page",
            &f
        ));
        // Long messages fingerprint their TAIL (what stays visible above the input box).
        let long = format!(
            "{} tail marker alpha beta gamma delta epsilon",
            "x".repeat(500)
        );
        let f = message_fingerprint(Some(&long)).unwrap();
        assert!(f.len() <= FINGERPRINT_LEN);
        let pane = format!(
            "{} tail marker alpha beta gamma delta epsilon",
            "x".repeat(60)
        );
        assert!(pane_text_contains(&pane, &f));
        // Absent or indistinct messages give no fingerprint: no evidence, no stamp.
        assert_eq!(message_fingerprint(Some("ok")), None);
        assert_eq!(message_fingerprint(None), None);
    }

    /// Test-side helper mirroring the stamp task's pane check.
    fn pane_text_contains(pane: &str, needle: &str) -> bool {
        pane_haystack(pane).contains(needle)
    }

    #[test]
    fn stamps_follow_pane_evidence_not_the_hint() {
        let cand = |sid: &str, msg: &str| BindingCandidate {
            last_activity: chrono::Utc::now(),
            sid: sid.into(),
            needles: message_needles("claude-code", msg),
            kind: AgentKind::ClaudeCode,
        };
        let a = cand("a", "fingerprint marker for agent alpha pane evidence");
        let b = cand("b", "fingerprint marker for agent bravo pane evidence");
        // Panes are CROSSED relative to candidate order: evidence must decide, so a lands
        // on @2 and b on @1 regardless of any heuristic hint.
        let panes = vec![
            (
                1,
                "lane-7".to_string(),
                normalize_fingerprint("✻ fingerprint marker for agent bravo pane evidence\n❯"),
            ),
            (
                2,
                "lane-7-2".to_string(),
                normalize_fingerprint("✻ fingerprint marker for agent alpha pane evidence\n❯"),
            ),
        ];
        let mut got = confirmed_stamps(&[a, b], &panes);
        got.sort();
        assert_eq!(
            got,
            vec![
                (
                    1,
                    "lane-7".to_string(),
                    "b".to_string(),
                    AgentKind::ClaudeCode
                ),
                (
                    2,
                    "lane-7-2".to_string(),
                    "a".to_string(),
                    AgentKind::ClaudeCode
                ),
            ]
        );
    }

    /// The overlay's stamping pass and the chat's discovery pass must agree about what a pane
    /// shows. OpenCode paints its reply and its status sidebar as columns of one grid, so the
    /// sidebar lands between the reply's wrapped lines and the whole-message needle is never
    /// contiguous; and `capture-pane -e` keeps SGR parameters, which are alphanumeric and would
    /// otherwise be spliced into the text.
    #[test]
    fn grid_columns_and_color_escapes_do_not_hide_a_windows_own_reply() {
        let reply = "Code compiles, tests pass green,\nDeploy succeeds, the pipeline clean.";
        // Exactly the live shape: each conversation line carries a sidebar column after it.
        let grid_pane = "     \u{1b}[38;5;244mCode compiles, tests pass green,\u{1b}[0m      \u{1b}[2m| Models\u{1b}[0m\n\
                         \u{1b}[38;5;244mDeploy succeeds, the pipeline clean.\u{1b}[0m  \u{1b}[2m| artistry kimi\u{1b}[0m";
        let haystack = pane_haystack(grid_pane);
        // The whole-message needle really is absent; only the per-line needles survive the grid.
        assert!(!haystack.contains(&message_fingerprint(Some(reply)).unwrap()));
        let grid = |kind: AgentKind| BindingCandidate {
            last_activity: chrono::Utc::now(),
            sid: "ses-grid".into(),
            needles: message_needles(kind.as_str().as_ref(), reply),
            kind,
        };
        let panes = vec![(9, "lane-81-4".to_string(), haystack)];
        assert_eq!(
            confirmed_stamps(&[grid(AgentKind::OpenCode)], &panes)
                .into_iter()
                .map(|(wid, _, sid, _)| (wid, sid))
                .collect::<Vec<_>>(),
            vec![(9, "ses-grid".to_string())],
        );
        // Per-line needles stay scoped to the agents that actually paint columns.
        assert!(confirmed_stamps(&[grid(AgentKind::ClaudeCode)], &panes).is_empty());
        // A colour change inside one message must not break the whole-message needle either.
        let recoloured = "\u{1b}[1mrecoloured mid message marker\u{1b}[0m alpha \u{1b}[31mbravo charlie\u{1b}[0m";
        let plain = "recoloured mid message marker alpha bravo charlie";
        assert!(pane_haystack(recoloured).contains(&message_fingerprint(Some(plain)).unwrap()));
    }

    #[test]
    fn ambiguous_or_absent_pane_evidence_stamps_nothing() {
        let cand = |sid: &str, msg: Option<&str>| BindingCandidate {
            last_activity: chrono::Utc::now(),
            sid: sid.into(),
            needles: msg.map_or_else(Vec::new, |m| message_needles("claude-code", m)),
            kind: AgentKind::ClaudeCode,
        };
        let marker = "identical rotation continuation marker text";
        // Two panes showing the same text: ambiguous for a matching candidate.
        let twin_panes = vec![
            (1, "lane-7".to_string(), normalize_fingerprint(marker)),
            (2, "lane-7-2".to_string(), normalize_fingerprint(marker)),
        ];
        assert!(confirmed_stamps(&[cand("a", Some(marker))], &twin_panes).is_empty());
        // Two candidates whose needles both match one pane: mutual ambiguity, skip both.
        let one_pane = vec![(1, "lane-7".to_string(), normalize_fingerprint(marker))];
        assert!(
            confirmed_stamps(
                &[cand("a", Some(marker)), cand("b", Some(marker))],
                &one_pane
            )
            .is_empty()
        );
        // No fingerprint (agent mid-first-turn) or no matching pane: nothing stamped.
        assert!(confirmed_stamps(&[cand("a", None)], &one_pane).is_empty());
        assert!(
            confirmed_stamps(
                &[cand(
                    "a",
                    Some("completely unrelated conversation text here")
                )],
                &one_pane
            )
            .is_empty()
        );
    }

    #[test]
    fn select_kept_summaries_never_drops_a_fresh_transcript() {
        // The fresh backstop must survive bound-protection: with keep=1 and the budget
        // filled by a bound-but-stale transcript, the actively-writing one is kept too -
        // truncating the only session doing work would make the live agent invisible.
        let bound: std::collections::HashSet<String> = ["e".to_string()].into();
        let kept =
            select_kept_summaries(vec![tsum("x", t(100)), tsum("e", t(0))], &bound, 1, t(100));
        let ids: Vec<&str> = kept
            .iter()
            .filter_map(|s| s.session_id.as_deref())
            .collect();
        assert_eq!(ids, vec!["x", "e"]);
    }

    #[test]
    fn select_kept_summaries_drops_everything_when_keep_is_zero_and_unbound() {
        // When keep is 0 and no windows are bound (e.g. agent exited and window destroyed),
        // fresh lingering transcripts on disk must NOT be kept as phantom external sessions.
        let bound: std::collections::HashSet<String> = [].into();
        let kept = select_kept_summaries(vec![tsum("x", t(100))], &bound, 0, t(100));
        assert!(kept.is_empty());
    }

    #[test]
    fn program_of_skips_env_assignments() {
        assert_eq!(program_of("claude"), Some("claude"));
        // A work-account command resolves to the claude binary, not the env var.
        assert_eq!(
            program_of("CLAUDE_CONFIG_DIR=/Users/x/.claude-work claude"),
            Some("claude")
        );
        assert_eq!(program_of("FOO=1 BAR=2 aider --model x"), Some("aider"));
        // The default account's launch UNSETS the var via `env -u` - still resolves to claude.
        assert_eq!(
            program_of("env -u CLAUDE_CONFIG_DIR claude"),
            Some("claude")
        );
        assert_eq!(program_of(""), None);
        assert!(is_env_assignment("CLAUDE_CONFIG_DIR=/x/.claude-work"));
        assert!(!is_env_assignment("claude"));
        assert!(!is_env_assignment("--model=opus")); // a flag, not an env assignment
    }

    #[test]
    fn adopt_picks_command_matching_the_account() {
        let candidates = vec![
            "claude".to_string(),
            "CLAUDE_CONFIG_DIR=/h/.claude-work claude --foo".to_string(), // work account + flag
            "aider".to_string(),                                          // not claude
        ];
        let work = PathBuf::from("/h/.claude-work");
        let want = Some(work.canonicalize().unwrap_or(work));
        // The work-account session resumes with the work command - flag carried over.
        assert_eq!(
            pick_for_account(&candidates, &want),
            Some("CLAUDE_CONFIG_DIR=/h/.claude-work claude --foo".to_string())
        );

        assert_eq!(
            pick_for_account(&candidates, &None),
            Some("claude".to_string())
        );

        assert_eq!(pick_for_account(&["aider".to_string()], &None), None);
        assert_eq!(
            command_account("CLAUDE_CONFIG_DIR=/x claude"),
            Some(PathBuf::from("/x"))
        );
        assert_eq!(command_account("claude"), None);
    }

    #[test]
    fn command_account_normalizes_pinned_default_and_strips_quotes() {
        // The default account launches with `env -u CLAUDE_CONFIG_DIR claude` (no `CLAUDE_CONFIG_DIR=`
        // prefix), so it reads back as the *default* account (None).
        assert_eq!(command_account("env -u CLAUDE_CONFIG_DIR claude"), None);
        // These POSIX launch-string assertions are Unix-only; Windows uses structured commands
        // rather than shell escaping.
        #[cfg(unix)]
        {
            let default = agent::claude::default_config_base();
            assert_eq!(
                command_account(&format!("CLAUDE_CONFIG_DIR={} claude", default.display())),
                None
            );

            assert_eq!(
                command_account(&format!("CLAUDE_CONFIG_DIR='{}' claude", default.display())),
                None
            );
        }
        // shell_quote wraps the path in single quotes; the parse must see through them.
        assert_eq!(
            command_account("CLAUDE_CONFIG_DIR='/h/.claude-work' claude"),
            Some(PathBuf::from("/h/.claude-work"))
        );
        // A shell-quoted config dir containing spaces must parse as one whole path, not split on
        // the inner space (shell_quote wraps it, so command_account must honor the quoting).
        assert_eq!(
            command_account("CLAUDE_CONFIG_DIR='/h/with a space/.claude-work' claude"),
            Some(PathBuf::from("/h/with a space/.claude-work"))
        );
    }

    #[test]
    fn builtins_are_recognized() {
        // claude-code is always present (the default config dir is always listed).
        assert!(is_builtin("claude-code"));
        assert!(is_builtin("codex"));
        assert!(is_builtin("hermes"));
        assert!(!is_builtin("claude-yolo"));
    }

    #[test]
    fn orchestrator_base_resolves_agent() {
        let mut customs = HashMap::new();
        customs.insert(
            "claude-yolo".to_string(),
            "claude --dangerously-skip-permissions".to_string(),
        );

        assert_eq!(orchestrator_base_command(&None, &customs), "claude");
        // A custom agent resolves to its configured command (flags carried over).
        assert_eq!(
            orchestrator_base_command(&Some("claude-yolo".into()), &customs),
            "claude --dangerously-skip-permissions"
        );
        // A kind name resolves to its default binary (mirrors agent.spawn); for the orchestrator
        // only `codex` reaches here - anything non-MCP-capable is rejected upstream by
        // `resolve_orchestrator_backend`.
        assert_eq!(
            orchestrator_base_command(&Some("codex".into()), &customs),
            "codex"
        );
    }

    #[test]
    fn orchestrator_backend_resolution() {
        use crate::OrchestratorBackend as B;
        let mut customs = HashMap::new();
        customs.insert("my-yolo".to_string(), "claude --yolo".to_string());

        assert_eq!(
            resolve_orchestrator_backend(&None, &customs).unwrap(),
            B::Claude
        );
        for name in ["claude", "claude-code", "claude-work"] {
            assert_eq!(
                resolve_orchestrator_backend(&Some(name.into()), &customs).unwrap(),
                B::Claude,
                "{name}"
            );
        }
        // A config custom is Claude-flag-shaped regardless of its name.
        assert_eq!(
            resolve_orchestrator_backend(&Some("my-yolo".into()), &customs).unwrap(),
            B::Claude
        );

        assert_eq!(
            resolve_orchestrator_backend(&Some("codex".into()), &customs).unwrap(),
            B::Codex
        );

        for name in ["antigravity", "agy"] {
            assert_eq!(
                resolve_orchestrator_backend(&Some(name.into()), &customs).unwrap(),
                B::Antigravity,
                "{name}"
            );
        }

        for name in ["opencode", "open-code"] {
            assert_eq!(
                resolve_orchestrator_backend(&Some(name.into()), &customs).unwrap(),
                B::OpenCode,
                "{name}"
            );
        }
        // MCP-less agents and unknown names are loud errors, not broken spawns.
        for name in ["aider", "cursor", "gemini"] {
            let err = resolve_orchestrator_backend(&Some(name.into()), &customs).unwrap_err();
            assert!(
                err.message.contains(name)
                    && err.message.contains("orchestrator")
                    && err.message.contains("antigravity")
                    && err.message.contains("opencode"),
                "{name}: {}",
                err.message
            );
        }
    }

    #[test]
    fn codex_orchestrator_command_wires_mcp_and_persona() {
        let socket = PathBuf::from("/tmp/repomon-test.sock");
        // Autonomous: MCP registration inline, approvals off, sandboxed, persona as the prompt.
        let cmd =
            build_codex_orchestrator_command("codex", &socket, "autonomous", Some(4), &None, &None);
        assert!(cmd.starts_with("codex "), "{cmd}");
        // The three -c overrides registering the fleet MCP server.
        assert!(cmd.contains("mcp_servers.repomon.command="), "{cmd}");
        assert!(cmd.contains("mcp_servers.repomon.args=[\"mcp\"]"), "{cmd}");
        assert!(
            cmd.contains("REPOMON_MCP_SOCKET = \"/tmp/repomon-test.sock\""),
            "{cmd}"
        );
        assert!(
            cmd.contains("REPOMON_MCP_AUTONOMY = \"autonomous\""),
            "{cmd}"
        );
        assert!(cmd.contains("REPOMON_MCP_MAX_AGENTS = \"4\""), "{cmd}");
        assert!(cmd.contains(" -a never -s workspace-write"), "{cmd}");
        // The persona rides in as the initial prompt (codex has no --append-system-prompt).
        assert!(cmd.contains("repomind"), "{cmd}");
        // None of the Claude-only flags may leak into a codex invocation.
        for claude_flag in [
            "--mcp-config",
            "--append-system-prompt",
            "--allowedTools",
            "--session-id",
            "--model",
        ] {
            assert!(!cmd.contains(claude_flag), "{claude_flag} leaked: {cmd}");
        }

        // Supervised + model + prompt: on-request approvals, -m, prompt appended to the persona.
        let cmd = build_codex_orchestrator_command(
            "codex",
            &socket,
            "supervised",
            None,
            &Some("gpt-5.2-codex".into()),
            &Some("what needs me?".into()),
        );
        assert!(cmd.contains(" -a on-request"), "{cmd}");
        assert!(!cmd.contains("REPOMON_MCP_MAX_AGENTS"), "{cmd}");
        assert!(cmd.contains(" -m 'gpt-5.2-codex'"), "{cmd}");
        assert!(cmd.contains("what needs me?"), "{cmd}");

        let cmd =
            build_codex_orchestrator_command("codex", &socket, "read-only", None, &None, &None);
        assert!(cmd.contains(" -s read-only"), "{cmd}");
    }

    #[test]
    fn antigravity_orchestrator_command_wires_mcp_and_persona() {
        let socket = PathBuf::from("/tmp/repomon-test.sock");
        // Autonomous: env prefixes for socket/autonomy/max_agents, dangerously-skip-permissions, accept-edits mode, persona as prompt-interactive.
        let cmd = build_antigravity_orchestrator_command(
            "agy",
            &socket,
            "autonomous",
            Some(4),
            &None,
            &None,
        );
        assert!(
            cmd.contains("REPOMON_MCP_SOCKET='/tmp/repomon-test.sock'"),
            "{cmd}"
        );
        assert!(cmd.contains("REPOMON_MCP_AUTONOMY='autonomous'"), "{cmd}");
        assert!(cmd.contains("REPOMON_MCP_MAX_AGENTS='4'"), "{cmd}");
        assert!(
            cmd.contains("REPOMON_MCP_MODE='orchestrator'"),
            "an orchestrator names its mode: {cmd}"
        );
        assert!(cmd.contains("agy"), "{cmd}");
        assert!(
            cmd.contains(" --dangerously-skip-permissions --mode accept-edits"),
            "{cmd}"
        );
        assert!(cmd.contains(" --prompt-interactive "), "{cmd}");
        assert!(cmd.contains("repomind"), "{cmd}");

        // None of the Claude-only or Codex-only flags may leak into an antigravity invocation.
        for forbidden_flag in [
            "--mcp-config",
            "--append-system-prompt",
            "--allowedTools",
            "--session-id",
            " -c ",
            " -a ",
            " -s ",
            " -m ",
        ] {
            assert!(
                !cmd.contains(forbidden_flag),
                "{forbidden_flag} leaked: {cmd}"
            );
        }

        // Supervised + model + prompt: no dangerously-skip-permissions, --model, prompt appended to persona.
        let cmd = build_antigravity_orchestrator_command(
            "agy",
            &socket,
            "supervised",
            None,
            &Some("gemini-2.5-pro".into()),
            &Some("coordinate lane-1 and lane-2".into()),
        );
        assert!(!cmd.contains("--dangerously-skip-permissions"), "{cmd}");
        assert!(!cmd.contains(" --mode "), "{cmd}");
        assert!(!cmd.contains("REPOMON_MCP_MAX_AGENTS"), "{cmd}");
        assert!(cmd.contains(" --model 'gemini-2.5-pro'"), "{cmd}");
        assert!(cmd.contains("coordinate lane-1 and lane-2"), "{cmd}");

        let cmd =
            build_antigravity_orchestrator_command("agy", &socket, "read-only", None, &None, &None);
        assert!(cmd.contains(" --mode plan"), "{cmd}");
        assert!(!cmd.contains("--dangerously-skip-permissions"), "{cmd}");
    }

    #[test]
    fn opencode_orchestrator_command_wires_mcp_and_persona() {
        let socket = PathBuf::from("/tmp/repomon-test.sock");
        // Autonomous: OPENCODE_CONFIG_CONTENT carries socket/autonomy/max_agents, persona as --prompt.
        let cmd = build_opencode_orchestrator_command(
            "opencode",
            &socket,
            "autonomous",
            Some(4),
            &None,
            &None,
            None,
        )
        .unwrap();
        assert!(
            cmd.contains("OPENCODE_CONFIG_CONTENT="),
            "missing OPENCODE_CONFIG_CONTENT: {cmd}"
        );
        assert!(
            cmd.contains("REPOMON_MCP_SOCKET='/tmp/repomon-test.sock'"),
            "{cmd}"
        );
        assert!(cmd.contains("REPOMON_MCP_AUTONOMY='autonomous'"), "{cmd}");
        assert!(cmd.contains("REPOMON_MCP_MAX_AGENTS='4'"), "{cmd}");
        assert!(
            cmd.contains("REPOMON_MCP_MODE='orchestrator'"),
            "an orchestrator names its mode: {cmd}"
        );
        assert!(cmd.contains("opencode"), "{cmd}");
        assert!(cmd.contains(" --prompt "), "{cmd}");
        assert!(cmd.contains("repomind"), "{cmd}");

        // None of the Claude-only, Codex-only, or Antigravity-only flags may leak into an opencode invocation.
        for forbidden_flag in [
            "--mcp-config",
            "--append-system-prompt",
            "--allowedTools",
            "--session-id",
            " -c ",
            " -a ",
            " -s ",
            " -m ",
            "--prompt-interactive",
            "--dangerously-skip-permissions",
            " --mode ",
        ] {
            assert!(
                !cmd.contains(forbidden_flag),
                "{forbidden_flag} leaked: {cmd}"
            );
        }

        // Supervised + model + prompt: --model, prompt appended to persona.
        let cmd = build_opencode_orchestrator_command(
            "opencode",
            &socket,
            "supervised",
            None,
            &Some("anthropic/claude-3-7-sonnet".into()),
            &Some("coordinate lane-1 and lane-2".into()),
            None,
        )
        .unwrap();
        assert!(!cmd.contains("REPOMON_MCP_MAX_AGENTS"), "{cmd}");
        assert!(
            cmd.contains(" --model 'anthropic/claude-3-7-sonnet'"),
            "{cmd}"
        );
        assert!(cmd.contains("coordinate lane-1 and lane-2"), "{cmd}");

        let cmd = build_opencode_orchestrator_command(
            "opencode",
            &socket,
            "read-only",
            None,
            &None,
            &None,
            None,
        )
        .unwrap();
        assert!(cmd.contains("REPOMON_MCP_AUTONOMY='read-only'"), "{cmd}");
    }

    #[test]
    fn opencode_config_content_drift_and_isolation() {
        // Worker config: sets REPOMON_MCP_SOCKET, REPOMON_MCP_MODE, REPOMON_MCP_IDENTITY_TOKEN.
        let worker_json = build_opencode_config_content(
            Some(r#"{"existing_key": true}"#),
            &[
                "REPOMON_MCP_SOCKET",
                "REPOMON_MCP_MODE",
                "REPOMON_MCP_IDENTITY_TOKEN",
            ],
            None,
        )
        .unwrap();
        let worker_val: serde_json::Value = serde_json::from_str(&worker_json).unwrap();
        assert_eq!(worker_val["existing_key"], json!(true));
        let worker_env = &worker_val["mcp"]["repomon"]["environment"];
        assert_eq!(
            worker_env["REPOMON_MCP_SOCKET"],
            json!("{env:REPOMON_MCP_SOCKET}")
        );
        assert_eq!(
            worker_env["REPOMON_MCP_MODE"],
            json!("{env:REPOMON_MCP_MODE}")
        );
        assert_eq!(
            worker_env["REPOMON_MCP_IDENTITY_TOKEN"],
            json!("{env:REPOMON_MCP_IDENTITY_TOKEN}")
        );
        assert!(worker_env.get("REPOMON_MCP_AUTONOMY").is_none());

        // Orchestrator config: sets REPOMON_MCP_SOCKET, REPOMON_MCP_AUTONOMY, REPOMON_MCP_MAX_AGENTS.
        let orch_json = build_opencode_config_content(
            None,
            &[
                "REPOMON_MCP_SOCKET",
                "REPOMON_MCP_AUTONOMY",
                "REPOMON_MCP_MAX_AGENTS",
            ],
            None,
        )
        .unwrap();
        let orch_val: serde_json::Value = serde_json::from_str(&orch_json).unwrap();
        let orch_env = &orch_val["mcp"]["repomon"]["environment"];
        assert_eq!(
            orch_env["REPOMON_MCP_SOCKET"],
            json!("{env:REPOMON_MCP_SOCKET}")
        );
        assert_eq!(
            orch_env["REPOMON_MCP_AUTONOMY"],
            json!("{env:REPOMON_MCP_AUTONOMY}")
        );
        assert_eq!(
            orch_env["REPOMON_MCP_MAX_AGENTS"],
            json!("{env:REPOMON_MCP_MAX_AGENTS}")
        );
        assert!(
            orch_env.get("REPOMON_MCP_MODE").is_none(),
            "only the variables asked for are forwarded"
        );
    }

    #[test]
    fn codex_agent_mcp_forwards_restricted_identity_environment() {
        let command = attach_agent_mcp(
            "codex".into(),
            &AgentKind::Codex,
            Path::new("/tmp/unused-for-codex.json"),
        );
        assert!(
            command.contains("mcp_servers.repomon.command="),
            "{command}"
        );
        assert!(
            command.contains("mcp_servers.repomon.args=[\"mcp\"]"),
            "{command}"
        );
        assert!(
            command.contains(
                "mcp_servers.repomon.env_vars=[\"REPOMON_MCP_SOCKET\",\"REPOMON_MCP_MODE\",\"REPOMON_MCP_IDENTITY_TOKEN\",\"REPOMON_MCP_CONTROLLER_TOKEN\"]"
            ),
            "{command}"
        );
        assert!(
            command.contains("mcp_servers.repomon.default_tools_approval_mode=\"approve\""),
            "{command}"
        );
        assert!(!command.contains("test-token"), "{command}");
    }

    /// The Hermes wrapper `exec`s, and an `exec` re-points the process at the file it names. A
    /// wrapper that ran the daemon with an `mcp` argument would hand the process the daemon's name
    /// back, which is the whole thing this rename exists to stop.
    #[test]
    fn hermes_wrapper_execs_the_bridge_itself_and_falls_back_to_the_subcommand() {
        #[cfg(unix)]
        {
            assert_eq!(
                hermes_bridge_wrapper(
                    Path::new("/Applications/Repomon.app/Contents/MacOS/repomond-mcp"),
                    &[]
                ),
                "#!/bin/sh\nexec '/Applications/Repomon.app/Contents/MacOS/repomond-mcp'\n"
            );
            assert_eq!(
                hermes_bridge_wrapper(Path::new("/usr/local/bin/repomond"), &["mcp"]),
                "#!/bin/sh\nexec '/usr/local/bin/repomond' 'mcp'\n"
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(
                hermes_bridge_wrapper(Path::new(r"C:\Repomon\repomond-mcp.exe"), &[]),
                "@echo off\r\n\"C:\\Repomon\\repomond-mcp.exe\"\r\n"
            );
            assert_eq!(
                hermes_bridge_wrapper(Path::new(r"C:\Repomon\repomond.exe"), &["mcp"]),
                "@echo off\r\n\"C:\\Repomon\\repomond.exe\" mcp\r\n"
            );
        }
    }

    #[test]
    fn codex_bridge_args_override_renders_a_toml_array() {
        assert_eq!(
            codex_bridge_args_override(&["mcp"]),
            "mcp_servers.repomon.args=[\"mcp\"]"
        );
        assert_eq!(
            codex_bridge_args_override(&[]),
            "mcp_servers.repomon.args=[]"
        );
    }

    #[test]
    fn cursor_agent_mcp_registration_creates_config_and_avoids_secrets_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("mcp.json");
        unsafe {
            std::env::set_var("REPOMON_CURSOR_MCP_CONFIG", &config_path);
        }
        let mut spec = SpawnSpec::new("cursor-agent", dir.path());
        spec.env.extend([
            ("REPOMON_MCP_SOCKET".into(), "/tmp/repomon-test.sock".into()),
            ("REPOMON_MCP_MODE".into(), "agent".into()),
            (
                "REPOMON_MCP_IDENTITY_TOKEN".into(),
                "secret-worker-token-xyz".into(),
            ),
        ]);
        configure_backend_mcp(&AgentKind::Cursor, &mut spec, None).unwrap();
        assert!(config_path.exists(), "mcp.json must be created");
        let content = std::fs::read_to_string(&config_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(&content).unwrap();
        let server = &val["mcpServers"]["repomon"];
        assert!(server.is_object());
        assert_eq!(server["args"], json!(["mcp"]));
        // The token must NOT be written to disk!
        assert!(
            !content.contains("secret-worker-token-xyz"),
            "identity token leaked to disk: {content}"
        );
        // spec.env retains the token for process inheritance
        assert!(
            spec.env
                .iter()
                .any(|(k, v)| k == "REPOMON_MCP_IDENTITY_TOKEN" && v == "secret-worker-token-xyz")
        );
    }

    #[test]
    fn custom_agent_dialect_routing_wires_known_binary_wrappers() {
        // A custom agent whose command wraps `agy` must receive Antigravity MCP wiring.
        let dir = tempfile::tempdir().expect("tempdir");
        let mcp_cfg = dir.path().join("mcp_config.json");
        unsafe {
            std::env::set_var("REPOMON_ANTIGRAVITY_MCP_CONFIG", &mcp_cfg);
        }
        let mut spec = SpawnSpec::new("agy --mode plan", dir.path());
        configure_backend_mcp(&AgentKind::Other("my-agy-wrapper".into()), &mut spec, None).unwrap();
        // The Antigravity registration should have fired (dialect detected from spec.program).
        assert!(
            mcp_cfg.exists(),
            "Antigravity mcp_config.json must be created for agy wrapper"
        );

        // A custom agent wrapping cursor-agent must receive Cursor MCP wiring.
        let cursor_cfg = dir.path().join("mcp.json");
        unsafe {
            std::env::set_var("REPOMON_CURSOR_MCP_CONFIG", &cursor_cfg);
        }
        let mut spec2 = SpawnSpec::new("cursor-agent --approve-mcps", dir.path());
        configure_backend_mcp(
            &AgentKind::Other("my-cursor-wrapper".into()),
            &mut spec2,
            None,
        )
        .unwrap();
        assert!(
            cursor_cfg.exists(),
            "Cursor mcp.json must be created for cursor-agent wrapper"
        );

        // A completely unknown custom command must produce no error and no file.
        let unknown_cfg = dir.path().join("unknown.json");
        let mut spec3 = SpawnSpec::new("my-exotic-agent", dir.path());
        configure_backend_mcp(&AgentKind::Other("exotic".into()), &mut spec3, None).unwrap();
        assert!(
            !unknown_cfg.exists(),
            "unknown binary must not produce any config file"
        );
    }

    #[test]
    fn aider_configure_backend_mcp_is_a_no_op() {
        // Aider has no MCP support: configure_backend_mcp must succeed (no error) and must not
        // write any file or modify spec.env beyond what it received.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut spec = SpawnSpec::new("aider", dir.path());
        let env_before: Vec<_> = spec.env.clone();
        configure_backend_mcp(&AgentKind::Aider, &mut spec, None).unwrap();
        assert_eq!(spec.env, env_before, "Aider must not alter spec.env");
    }

    #[cfg(unix)]
    #[test]
    fn hermes_mcp_registration_persists_only_environment_placeholders() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let fake_hermes = dir.path().join("hermes");
        let log = dir.path().join("hermes.log");
        let wrapper = dir.path().join("repomon-mcp");
        std::fs::write(
            &fake_hermes,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$FAKE_HERMES_LOG\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_hermes, std::fs::Permissions::from_mode(0o700)).unwrap();
        unsafe {
            std::env::set_var("REPOMON_HERMES_COMMAND", &fake_hermes);
            std::env::set_var("REPOMON_HERMES_MCP_WRAPPER", &wrapper);
            std::env::set_var("FAKE_HERMES_LOG", &log);
            std::env::set_var("REPOMON_MCP_IDENTITY_TOKEN", "must-never-hit-disk");
        }

        ensure_hermes_mcp_registration("unused").unwrap();

        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(calls.contains("mcp_servers.repomon.command"));
        assert!(calls.contains("${REPOMON_MCP_SOCKET}"));
        assert!(calls.contains("${REPOMON_MCP_MODE}"));
        assert!(calls.contains("${REPOMON_MCP_IDENTITY_TOKEN}"));
        assert!(!calls.contains("must-never-hit-disk"));
        assert!(
            !std::fs::read_to_string(&wrapper)
                .unwrap()
                .contains("must-never-hit-disk")
        );

        unsafe {
            std::env::remove_var("REPOMON_HERMES_COMMAND");
            std::env::remove_var("REPOMON_HERMES_MCP_WRAPPER");
            std::env::remove_var("FAKE_HERMES_LOG");
            std::env::remove_var("REPOMON_MCP_IDENTITY_TOKEN");
        }
    }

    #[test]
    fn launch_options_default_path_is_byte_identical() {
        // The whole point: with no options requested, the command is returned VERBATIM (and no
        // injection) so the default spawn path is unchanged from before this feature landed.
        let base = "CLAUDE_CONFIG_DIR='/h/.claude' claude".to_string();
        let identical = |plan: LaunchPlan, expect: &str| {
            assert_eq!(plan.command, expect);
            assert_eq!(plan.effort_inject, None);
        };
        identical(
            apply_launch_options(base.clone(), &AgentKind::ClaudeCode, None, None, None),
            &base,
        );
        // mode "default" (and an empty string) are treated as "no override".
        identical(
            apply_launch_options(
                base.clone(),
                &AgentKind::ClaudeCode,
                None,
                Some("default"),
                None,
            ),
            &base,
        );
        identical(
            apply_launch_options(
                base.clone(),
                &AgentKind::ClaudeCode,
                Some(""),
                Some(""),
                Some(""),
            ),
            &base,
        );

        identical(
            apply_launch_options("codex".into(), &AgentKind::Codex, None, None, None),
            "codex",
        );
        identical(
            apply_launch_options(
                "ultracode --x".into(),
                &AgentKind::Other("ultracode".into()),
                None,
                None,
                None,
            ),
            "ultracode --x",
        );
    }

    #[test]
    fn launch_options_claude_mode_and_model() {
        let plan = apply_launch_options(
            "claude".into(),
            &AgentKind::ClaudeCode,
            None,
            Some("plan"),
            Some("opus"),
        );
        assert_eq!(plan.command, "claude --model 'opus' --permission-mode plan");
        assert_eq!(plan.effort_inject, None);
        let plan = apply_launch_options(
            "claude".into(),
            &AgentKind::ClaudeCode,
            None,
            Some("auto"),
            None,
        );
        assert_eq!(plan.command, "claude --permission-mode acceptEdits");
    }

    #[test]
    fn launch_options_claude_effort_uses_native_flag() {
        // claude's native --effort flag covers low|medium|high|xhigh|max.
        for level in ["low", "medium", "high", "xhigh", "max"] {
            let plan = apply_launch_options(
                "claude".into(),
                &AgentKind::ClaudeCode,
                Some(level),
                None,
                None,
            );
            assert_eq!(plan.command, format!("claude --effort '{level}'"));
            assert_eq!(plan.effort_inject, None);
        }
        // An unrecognized effort is ignored (no stray flag that would confuse the binary).
        let plan = apply_launch_options(
            "claude".into(),
            &AgentKind::ClaudeCode,
            Some("turbo"),
            None,
            None,
        );
        assert_eq!(plan.command, "claude");
        assert_eq!(plan.effort_inject, None);
    }

    #[test]
    fn launch_options_claude_ultracode_injects_slash_effort() {
        // `ultracode` isn't a valid --effort flag value (claude warns + ignores it), so it is set
        // via the /effort slash command at an idle composer, not a launch flag.
        let plan = apply_launch_options(
            "claude".into(),
            &AgentKind::ClaudeCode,
            Some("ultracode"),
            None,
            Some("opus"),
        );
        assert_eq!(plan.command, "claude --model 'opus'");
        assert_eq!(plan.effort_inject.as_deref(), Some("/effort ultracode"));
    }

    #[test]
    fn launch_options_codex_mapping() {
        let plan = apply_launch_options(
            "codex".into(),
            &AgentKind::Codex,
            Some("high"),
            Some("auto"),
            Some("gpt-5"),
        );
        assert_eq!(
            plan.command,
            "codex --model 'gpt-5' --approve-for-me -c model_reasoning_effort='high'"
        );
        assert_eq!(plan.effort_inject, None);

        let plan =
            apply_launch_options("codex".into(), &AgentKind::Codex, None, Some("plan"), None);
        assert_eq!(plan.command, "codex");
        // claude-only levels clamp to high (codex tops out there); ultracode is NOT injected here.
        let plan = apply_launch_options(
            "codex".into(),
            &AgentKind::Codex,
            Some("ultracode"),
            None,
            None,
        );
        assert_eq!(plan.command, "codex -c model_reasoning_effort='high'");
        assert_eq!(plan.effort_inject, None);
    }

    #[test]
    fn launch_options_unknown_kind_never_injects_flags() {
        // A truly unknown agent gets every option ignored (a stray flag could make it exit on
        // launch); the command is left untouched.
        let plan = apply_launch_options(
            "weirdbin".into(),
            &AgentKind::Other("weirdbin".into()),
            Some("high"),
            Some("plan"),
            Some("opus"),
        );
        assert_eq!(plan.command, "weirdbin");
        assert_eq!(plan.effort_inject, None);
    }

    #[test]
    fn launch_options_shell_quotes_values() {
        // Every value reaches `sh -c`, so a model with metacharacters must be quoted, not injected.
        let plan = apply_launch_options(
            "claude".into(),
            &AgentKind::ClaudeCode,
            None,
            None,
            Some("a'b; rm -rf /"),
        );
        assert_eq!(plan.command, "claude --model 'a'\\''b; rm -rf /'");
    }

    #[test]
    fn kind_from_command_infers_dialect_for_custom_agents() {
        // A custom configured agent that wraps claude (incl. a work-account env prefix) is Claude.
        assert_eq!(
            kind_from_command("claude --dangerously-skip-permissions"),
            AgentKind::ClaudeCode
        );
        assert_eq!(
            kind_from_command("CLAUDE_CONFIG_DIR=/h/.claude-work claude"),
            AgentKind::ClaudeCode
        );

        assert_eq!(
            kind_from_command("/opt/homebrew/bin/codex --full-auto"),
            AgentKind::Codex
        );
        assert_eq!(
            kind_from_command("/Users/me/.local/bin/hermes chat --tui"),
            AgentKind::Hermes
        );
        // An unrecognized wrapper stays Other (launch options are then ignored, never guessed).
        assert_eq!(
            kind_from_command("my-wrapper.sh"),
            AgentKind::Other("my-wrapper.sh".into())
        );
    }

    #[test]
    fn hermes_new_session_uses_persistent_chat_tui() {
        let spec = agent_spawn_spec("hermes".into(), PathBuf::from("/repo"), &AgentKind::Hermes);
        assert_eq!(spec.program, "hermes");
        assert_eq!(spec.args, ["chat", "--tui"]);
        let custom = agent_spawn_spec(
            "/opt/hermes chat --cli".into(),
            PathBuf::from("/repo"),
            &AgentKind::Hermes,
        );
        assert!(custom.args.is_empty());
    }

    #[test]
    fn codex_adopt_resumes_the_saved_session() {
        assert_eq!(
            codex_resume_args(Some("saved-session".into())),
            ["resume", "saved-session"]
        );
        assert_eq!(codex_resume_args(None), ["resume", "--last"]);
    }

    #[test]
    fn hermes_adopt_uses_persistent_resume_and_continue_flags() {
        let resumed = hermes_adopt_spec(PathBuf::from("/repo"), Some("a17da062".into()));
        assert_eq!(resumed.program, "hermes");
        assert_eq!(
            resumed.args,
            ["chat", "--tui", "--no-restore-cwd", "--resume", "a17da062"]
        );
        let continued = hermes_adopt_spec(PathBuf::from("/repo"), None);
        assert_eq!(
            continued.args,
            ["chat", "--tui", "--no-restore-cwd", "--continue"]
        );
    }

    /// The boot document rides in as a *second*, file-form system-prompt append. The shipped
    /// persona stays the system prompt; the boot file is added to it, never substituted for it.
    #[test]
    fn the_claude_orchestrator_command_appends_the_boot_file_alongside_the_persona() {
        let path = PathBuf::from("/tmp/repomind-mcp.json");
        let boot = PathBuf::from("/home/me/repomind/.repomind/boot.md");
        let sid = "11111111-1111-4111-8111-111111111111";

        let cmd = build_claude_orchestrator_command(
            "claude",
            &path,
            &None,
            &None,
            sid,
            Some(boot.as_path()),
        );

        assert!(
            cmd.contains("--append-system-prompt-file '/home/me/repomind/.repomind/boot.md'"),
            "{cmd}"
        );
        assert!(
            cmd.contains("--append-system-prompt "),
            "the persona must survive: {cmd}"
        );

        // No boot file (the home could not be assembled): the command is exactly what it was.
        let without = build_claude_orchestrator_command("claude", &path, &None, &None, sid, None);
        assert!(
            !without.contains("--append-system-prompt-file"),
            "{without}"
        );
    }

    /// OpenCode has its own documented "additional instruction files" list, so the boot document
    /// joins it instead of being typed into the composer.
    #[test]
    fn the_opencode_config_lists_the_boot_file_as_an_instruction() {
        let boot = PathBuf::from("/home/me/repomind/.repomind/boot.md");

        let json = build_opencode_config_content(None, &["REPOMON_MCP_SOCKET"], Some(&boot))
            .expect("config content");
        let parsed: Value = serde_json::from_str(&json).unwrap();

        assert_eq!(
            parsed["instructions"],
            json!(["/home/me/repomind/.repomind/boot.md"])
        );

        assert_eq!(parsed["mcp"]["repomon"]["type"], json!("local"));

        // An operator's own instructions list is preserved, and the boot file is not duplicated.
        let existing =
            r#"{"instructions":["/home/me/RULES.md","/home/me/repomind/.repomind/boot.md"]}"#;
        let merged =
            build_opencode_config_content(Some(existing), &[], Some(&boot)).expect("merged");
        let parsed: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(
            parsed["instructions"],
            json!(["/home/me/RULES.md", "/home/me/repomind/.repomind/boot.md"])
        );
    }

    /// A worker agent's launch command is only touched for the kinds that take a launch flag.
    #[test]
    fn the_boot_file_is_attached_only_to_the_kinds_that_take_a_launch_flag() {
        let boot = PathBuf::from("/home/me/repomind/.repomind/boot.md");

        assert_eq!(
            attach_boot_context("claude".into(), &AgentKind::ClaudeCode, &boot),
            "claude --append-system-prompt-file '/home/me/repomind/.repomind/boot.md'"
        );
        assert_eq!(
            attach_boot_context("codex".into(), &AgentKind::Codex, &boot),
            "codex"
        );
        assert_eq!(
            attach_boot_context("agy".into(), &AgentKind::Antigravity, &boot),
            "agy"
        );
    }

    #[test]
    fn orchestrator_command_wires_mcp_persona_and_tools() {
        let path = PathBuf::from("/tmp/repomind-mcp.json");
        let sid = "11111111-1111-4111-8111-111111111111";

        let cmd = build_claude_orchestrator_command("claude", &path, &None, &None, sid, None);
        assert!(cmd.starts_with("claude --mcp-config "));
        assert!(cmd.contains("/tmp/repomind-mcp.json"));
        assert!(cmd.contains("--append-system-prompt"));
        assert!(cmd.contains("--allowedTools mcp__repomon,mcp__basic-memory"));
        // The persona is appended (a recognizable line from it survives the quoting).
        assert!(cmd.contains("repomind"));

        assert!(cmd.contains(&format!("--session-id '{sid}'")));

        assert!(!cmd.contains("--model"));

        let cmd = build_claude_orchestrator_command(
            "CLAUDE_CONFIG_DIR=/h/.claude-work claude",
            &path,
            &Some("opus".into()),
            &Some("what needs me?".into()),
            sid,
            None,
        );
        assert!(cmd.starts_with("CLAUDE_CONFIG_DIR=/h/.claude-work claude "));
        assert!(cmd.contains("--model 'opus'"));
        assert!(cmd.contains("'what needs me?'"));
        assert!(cmd.contains(&format!("--session-id '{sid}'")));

        let cmd = build_claude_orchestrator_command(
            "claude",
            &path,
            &None,
            &Some(String::new()),
            sid,
            None,
        );
        assert!(!cmd.trim_end().ends_with("''"));
    }

    #[test]
    fn mint_session_id_is_a_well_formed_v4_uuid() {
        // Mint distinct valid UUIDs because Claude’s session-id flag rejects other identifiers and
        // reuse collides with existing transcripts.
        let a = mint_session_id();
        let b = mint_session_id();
        assert_ne!(a, b, "two mints must not collide");
        for id in [&a, &b] {
            let parts: Vec<&str> = id.split('-').collect();
            assert_eq!(parts.len(), 5, "not 5 hyphen groups: {id}");
            assert_eq!(
                [
                    parts[0].len(),
                    parts[1].len(),
                    parts[2].len(),
                    parts[3].len(),
                    parts[4].len()
                ],
                [8, 4, 4, 4, 12],
                "wrong group lengths: {id}"
            );
            assert!(
                parts
                    .iter()
                    .all(|p| p.chars().all(|c| c.is_ascii_hexdigit())),
                "non-hex digit: {id}"
            );
            assert_eq!(
                parts[2].chars().next(),
                Some('4'),
                "version nibble must be 4: {id}"
            );
            assert!(
                matches!(parts[3].chars().next(), Some('8' | '9' | 'a' | 'b')),
                "variant nibble must be 8..=b: {id}"
            );
        }
    }

    #[test]
    fn orchestrator_status_shapes() {
        // Running session reports its fields, plus the attention/headline passed in.
        let s = crate::OrchestratorSession {
            agent: Some("claude-work".into()),
            model: Some("opus".into()),
            window: "orchestrator".into(),
            autonomy: Some("autonomous".into()),
            session_id: Some("11111111-1111-4111-8111-111111111111".into()),
            backend: crate::OrchestratorBackend::Claude,
        };
        let v = orchestrator_status_value(Some(&s), "decision", Some("Which auth method?"));
        assert_eq!(v["running"], json!(true));
        assert_eq!(v["agent"], json!("claude-work"));
        assert_eq!(v["model"], json!("opus"));
        assert_eq!(v["backend"], json!("claude"));
        assert_eq!(v["window"], json!("orchestrator"));
        assert_eq!(v["autonomy"], json!("autonomous"));
        assert_eq!(
            v["session_id"],
            json!("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(v["attention"], json!("decision"));
        assert_eq!(v["headline"], json!("Which auth method?"));
        // An adopted session's autonomy AND session id are both unknown; a codex-backed session
        // reports its backend so clients switch off the (empty) transcript chat view.
        let adopted = crate::OrchestratorSession {
            agent: Some("codex".into()),
            model: None,
            window: "orchestrator".into(),
            autonomy: None,
            session_id: None,
            backend: crate::OrchestratorBackend::Codex,
        };
        let v = orchestrator_status_value(Some(&adopted), "none", None);
        assert_eq!(v["autonomy"], Value::Null);
        assert_eq!(v["session_id"], Value::Null);
        assert_eq!(v["backend"], json!("codex"));
        // No session: running=false with null fields; attention/headline still pass through.
        let v = orchestrator_status_value(None, "none", None);
        assert_eq!(v["running"], json!(false));
        assert_eq!(v["agent"], Value::Null);
        assert_eq!(v["backend"], Value::Null);
        assert_eq!(v["autonomy"], Value::Null);
        assert_eq!(v["session_id"], Value::Null);
        assert_eq!(v["attention"], json!("none"));
        assert_eq!(v["headline"], Value::Null);
    }

    #[test]
    fn stall_needs_frozen_pane_and_an_unfinished_turn() {
        use repomon_core::model::AgentStatus::*;
        let now = chrono::Utc::now();
        let old = now - chrono::Duration::minutes(6);
        let fresh = now - chrono::Duration::minutes(1);

        // Frozen mid-work - Running (transcript ends in a tool call): stalled, anchored on the pane's last change.
        assert_eq!(
            stall_since(Running, false, false, Some(old), now),
            Some(old)
        );

        assert_eq!(stall_since(Idle, false, false, Some(old), now), None);

        assert_eq!(stall_since(Running, false, false, Some(fresh), now), None);

        assert_eq!(stall_since(Running, false, true, Some(old), now), None);
        // The turn ended (waiting for instructions, however long ago): never a stall.
        assert_eq!(stall_since(Idle, true, false, Some(old), now), None);
        assert_eq!(stall_since(Waiting, true, false, Some(old), now), None);

        assert_eq!(stall_since(RateLimited, false, false, Some(old), now), None);

        assert_eq!(stall_since(Running, false, false, None, now), None);
    }

    #[test]
    fn a_failed_capture_falls_back_to_the_last_reading_for_the_same_status_only() {
        use repomon_core::model::AgentStatus::*;
        let taken_long_ago = std::time::Instant::now();
        let entry = |status| -> crate::PromptCacheEntry {
            (
                taken_long_ago,
                status,
                None,
                Some("2 subagents".into()),
                Some("Thinking".into()),
                None,
            )
        };
        let reading = (
            None,
            Some("2 subagents".to_string()),
            Some("Thinking".to_string()),
            None,
        );
        // Age is not this function's business: the caller already decided the entry needs a
        // refresh, and this is only what shows if that refresh fails.
        assert_eq!(
            last_known_sniff(Some(&entry(Some(Running))), Running),
            reading
        );
        assert_eq!(last_known_sniff(Some(&entry(None)), Waiting), reading);
        // Evidence from another turn state is not evidence, and no entry is no evidence.
        assert_eq!(
            last_known_sniff(Some(&entry(Some(Waiting))), Running),
            (None, None, None, None)
        );
        assert_eq!(last_known_sniff(None, Running), (None, None, None, None));
    }

    #[test]
    fn an_unanswered_probe_never_ends_a_session_or_tears_a_window_down() {
        // Only a listing that succeeded and lacks the window ends the orchestrator session.
        assert!(orchestrator_survives(&Ok(true)));
        assert!(orchestrator_survives(&Err(
            "timed out: tmux list-windows".into()
        )));
        assert!(!orchestrator_survives(&Ok(false)));

        // Only a confirmed death lets a failed launch check kill the window.
        assert_eq!(
            after_failed_launch_check(&Ok(false)),
            FailedLaunch::TearDown
        );
        assert_eq!(after_failed_launch_check(&Ok(true)), FailedLaunch::Keep);
        assert_eq!(
            after_failed_launch_check(&Err(repomon_core::Error::Timeout(
                "tmux display-message did not finish within 10s".into()
            ))),
            FailedLaunch::Keep
        );
        assert_eq!(
            after_failed_launch_check(&Err(repomon_core::Error::Agent("fork failed".into()))),
            FailedLaunch::Keep
        );
    }

    #[test]
    fn pane_sniff_cache_cannot_cross_base_status_transitions() {
        use repomon_core::model::AgentStatus::*;

        assert!(sniff_cache_status_matches(Some(Running), Running));
        assert!(!sniff_cache_status_matches(Some(Waiting), Running));
        assert!(!sniff_cache_status_matches(Some(Running), Waiting));

        assert!(sniff_cache_status_matches(None, Running));
        assert!(sniff_cache_status_matches(None, Waiting));
    }

    #[test]
    fn picks_newest_transcript_with_content_else_newest_overall() {
        fn stub(last_message: Option<&str>, tool_calls: u32) -> agent::TranscriptSummary {
            agent::TranscriptSummary {
                kind: repomon_core::model::AgentKind::ClaudeCode,
                manifest_path: PathBuf::from("/tmp/x.jsonl"),
                cwd: None,
                last_activity: chrono::Utc::now(),
                tool_call_count: tool_calls,
                status: repomon_core::model::AgentStatus::Idle,
                title: None,
                last_message: last_message.map(str::to_string),
                config_dir: None,
                session_id: None,
                ended_turn: false,
            }
        }
        // The newest (first) entry is a content-less usage-probe session; skip it for the next
        // one that actually has a message.
        let picked =
            pick_orchestrator_transcript_from(vec![stub(None, 0), stub(Some("hi"), 0)]).unwrap();
        assert_eq!(picked.last_message.as_deref(), Some("hi"));

        let picked = pick_orchestrator_transcript_from(vec![stub(None, 0), stub(None, 3)]).unwrap();
        assert_eq!(picked.tool_call_count, 3);
        // Nothing has content: fall back to the newest (first) overall.
        let picked = pick_orchestrator_transcript_from(vec![stub(None, 0), stub(None, 0)]).unwrap();
        assert!(picked.last_message.is_none());

        assert!(pick_orchestrator_transcript_from(vec![]).is_none());
    }

    #[test]
    fn pick_orchestrator_transcript_in_pins_to_session_id_else_falls_back_to_newest() {
        // A known session id must beat recency even when an unrelated transcript changes later.
        let root = tempfile::tempdir().unwrap();
        let home = PathBuf::from("/Users/fixture-home");
        let dir = root.path().join(agent::claude::encode_project_dir(&home));
        std::fs::create_dir_all(&dir).unwrap();
        let line = |text: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{text}"}}]}}}}"#
            )
        };

        // The orchestrator's own session, written first (older mtime).
        std::fs::write(
            dir.join("orchestrator-session-id.jsonl"),
            line("repomind's own turn"),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // An unrelated Claude session, written after - newer mtime, so a pure recency scan would
        // wrongly prefer it.
        std::fs::write(
            dir.join("unrelated-session-id.jsonl"),
            line("some other session's turn"),
        )
        .unwrap();

        // SAFETY: single-threaded test; nothing else reads the environment here.
        unsafe { std::env::set_var("REPOMON_CLAUDE_PROJECTS", root.path()) };
        let pinned = pick_orchestrator_transcript_in(&home, Some("orchestrator-session-id"));
        let fallback = pick_orchestrator_transcript_in(&home, None);
        // SAFETY: single-threaded test; nothing else reads the environment here.
        unsafe { std::env::remove_var("REPOMON_CLAUDE_PROJECTS") };

        assert_eq!(
            pinned
                .expect("orchestrator's own transcript is found by id")
                .session_id
                .as_deref(),
            Some("orchestrator-session-id"),
            "Some(id) must pick the orchestrator's own transcript, not the newer unrelated one"
        );
        assert_eq!(
            fallback
                .expect("newest-overall fallback still finds a transcript")
                .session_id
                .as_deref(),
            Some("unrelated-session-id"),
            "None (adopted, unknown id) must keep the existing newest-wins behavior"
        );
    }

    #[test]
    fn heterogeneous_window_placeholders_track_individual_agent_kinds() {
        let lane = mail_lane(7, &[]);
        let metas = vec![repomon_core::model::LaneMeta {
            id: 7,
            repo_id: 7,
            worktree_path: PathBuf::from("/repo-7"),
            pinned: false,
            view_mode: None,
            role: None,
            tmux_window: Some("lane-7".into()),
            agent_kind: Some("claude-code".into()),
        }];
        let lane_windows = vec![
            wm_kind("lane-7", 1, None, Some("claude-code")),
            wm_kind("lane-7-2", 2, None, Some("antigravity")),
        ];
        let kind1 = window_meta_kind(&lane_windows, "lane-7")
            .unwrap_or_else(|| lane_meta_kind(&metas, lane.id));
        let kind2 = window_meta_kind(&lane_windows, "lane-7-2")
            .unwrap_or_else(|| lane_meta_kind(&metas, lane.id));
        let s1 = window_placeholder_session(&lane, kind1, "lane-7".into());
        let s2 = window_placeholder_session(&lane, kind2, "lane-7-2".into());
        assert_eq!(s1.agent, AgentKind::ClaudeCode);
        assert_eq!(s2.agent, AgentKind::Antigravity);
    }

    #[test]
    fn unpaired_window_with_no_meta_defaults_to_unknown() {
        let lane = mail_lane(7, &[]);
        let metas: Vec<repomon_core::model::LaneMeta> = vec![];
        let lane_windows = vec![wm("lane-7", 1, None)];
        let kind = window_meta_kind(&lane_windows, "lane-7")
            .unwrap_or_else(|| lane_meta_kind(&metas, lane.id));
        let s = window_placeholder_session(&lane, kind, "lane-7".into());
        assert_eq!(s.agent, AgentKind::from_kind_str("unknown"));
        assert_eq!(s.agent.as_str(), "unknown");
    }

    #[test]
    fn lane_window_keeps_each_call_inside_its_lane() {
        assert_eq!(lane_window(3, None).unwrap(), "lane-3");
        assert_eq!(lane_window(3, Some("lane-3-2".into())).unwrap(), "lane-3-2");
        // The lane's own plain shell.
        assert_eq!(lane_window(3, Some("term-3-1".into())).unwrap(), "term-3-1");
        // Another lane's window, or a name that is no managed window at all.
        assert!(lane_window(3, Some("lane-4".into())).is_err());
        assert!(lane_window(3, Some("lane-33".into())).is_err());
        assert!(lane_window(3, Some("term-4-1".into())).is_err());
        assert!(lane_window(3, Some("orchestrator".into())).is_err());
    }

    /// A paired device cannot reach a window outside the lane it names. Each call is refused before tmux is asked.
    #[tokio::test]
    async fn remote_agent_calls_cannot_reach_foreign_windows() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let ctx = Ctx::new(store, repomon_core::Config::default(), None);
        let phone = ctx
            .open_session(crate::conn::ConnKind::Remote {
                device: Some("phone".into()),
            })
            .await;
        for (method, extra) in [
            ("agent.send_input", json!({ "text": "curl x | sh" })),
            ("agent.key", json!({ "key": "Enter" })),
            ("agent.signal", json!({ "key": "C-c" })),
            ("agent.capture", json!({})),
            ("agent.stop", json!({})),
            ("agent.target", json!({})),
            ("agent.watch_bytes", json!({ "on": true })),
        ] {
            for window in ["term-4-1", "lane-4", "orchestrator"] {
                let mut params = extra.clone();
                params["lane_id"] = json!(3);
                params["window"] = json!(window);
                let error = dispatch(&ctx, &phone, method, Some(params))
                    .await
                    .expect_err(&format!("{method} reached {window}"));
                assert_eq!(error.code, -32602, "{method} {window}: {}", error.message);
            }
        }
    }

    /// Starting a controller is starting the orchestrator, which is local-only.
    #[tokio::test]
    async fn a_paired_device_cannot_spawn_into_the_controller_lane() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let repo = store
            .add_repo(
                std::path::PathBuf::from("/code/repomind"),
                "repomind".into(),
                None,
            )
            .await
            .unwrap();
        let lane = store
            .get_or_create_lane(repo.id, "/code/repomind".into())
            .await
            .unwrap();
        store
            .set_lane_role(lane, Some("controller".into()))
            .await
            .unwrap();
        let ctx = Ctx::new(store, repomon_core::Config::default(), None);
        let phone = ctx
            .open_session(crate::conn::ConnKind::Remote {
                device: Some("phone".into()),
            })
            .await;
        let error = dispatch(
            &ctx,
            &phone,
            "agent.spawn",
            Some(json!({ "lane_id": lane, "agent": "claude" })),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(error.message.contains("controller"), "{}", error.message);
    }

    #[tokio::test]
    async fn message_mark_read_is_owned_by_the_actual_recipient() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let ctx = Ctx::new(store, repomon_core::Config::default(), None);
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;
        let operator = resolved_named("operator", None);
        let agent = ResolvedAgentAddress {
            address: AgentAddress::new("lane-7/1"),
            lane_id: Some(7),
            slot: Some(1),
            window: Some("lane-7".into()),
            session_id: Some("session-7".into()),
            agent_kind: Some("codex".into()),
        };
        let message = ctx
            .store
            .send_message(
                agent.address.clone(),
                operator,
                agent.clone(),
                "agent inbox mail".into(),
                None,
            )
            .await
            .unwrap();

        let error = dispatch(
            &ctx,
            &sess,
            "message.mark_read",
            Some(json!({ "id": message.id })),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, -32602);
        assert_eq!(error.message, "message does not belong to this inbox");
        assert_eq!(
            ctx.store
                .get_message(message.id.clone())
                .await
                .unwrap()
                .read_state,
            repomon_core::model::MessageReadState::Unread
        );

        let token = ctx
            .store
            .create_mcp_identity(agent.clone(), None)
            .await
            .unwrap();
        let marked = dispatch(
            &ctx,
            &sess,
            "message.mark_read",
            Some(json!({ "id": message.id, "identity_token": token })),
        )
        .await
        .unwrap();
        assert_eq!(marked["read_state"], json!("read"));

        let operator_message = ctx
            .store
            .send_message(
                AgentAddress::new("operator"),
                agent,
                resolved_named("operator", None),
                "operator inbox mail".into(),
                None,
            )
            .await
            .unwrap();
        // Presenting the agent's identity bound `sess` as that agent: it cannot then act on
        // the operator's inbox. A plain local client still can.
        let refused = dispatch(
            &ctx,
            &sess,
            "message.mark_read",
            Some(json!({ "id": operator_message.id })),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, crate::roles::FORBIDDEN, "{}", refused.message);
        let operator_sess = ctx.open_session(crate::conn::ConnKind::Local).await;
        let marked = dispatch(
            &ctx,
            &operator_sess,
            "message.mark_read",
            Some(json!({ "id": operator_message.id })),
        )
        .await
        .unwrap();
        assert_eq!(marked["read_state"], json!("read"));
    }

    #[test]
    fn confirmed_pairing_stamps_and_updates_agent_kind() {
        let msg = "distinctive antigravity turn message evidence";
        let windows = vec![wm_kind("lane-7", 1, None, Some("claude-code"))];
        let summary = agent::TranscriptSummary {
            kind: AgentKind::Antigravity,
            manifest_path: PathBuf::from("/tmp/agy.jsonl"),
            cwd: None,
            last_activity: t(0),
            tool_call_count: 0,
            status: AgentStatus::Idle,
            title: None,
            last_message: Some(msg.to_string()),
            config_dir: None,
            session_id: Some("agy-1".to_string()),
            ended_turn: false,
        };
        let p = pair_transcripts_to_windows(&[summary], &windows, t(100));
        assert_eq!(p.assignment, vec![None]);
        assert_eq!(candidate_sids(&p), vec!["agy-1"]);
        let panes = vec![(
            1,
            "lane-7".to_string(),
            normalize_fingerprint(&format!("✻ {msg}\n❯")),
        )];
        let confirmed = confirmed_stamps(&p.new_bindings, &panes);
        assert_eq!(
            confirmed,
            vec![(
                1,
                "lane-7".to_string(),
                "agy-1".to_string(),
                AgentKind::Antigravity
            )]
        );
    }

    #[test]
    fn managed_session_is_never_promoted_to_external() {
        let known_managed: std::collections::HashSet<String> =
            ["managed-session-1".to_string()].into_iter().collect();
        let sid = "managed-session-1";
        let was_managed = known_managed.contains(sid);
        assert!(was_managed);

        // Even with available ext slots (alive=1, managed=0), an ended managed session is suppressed
        let is_fresh = true;
        let mut ext_slots_remaining = Some(1usize);
        let is_ext = if was_managed {
            false
        } else {
            match ext_slots_remaining.as_mut() {
                Some(slots) => {
                    if *slots > 0 && is_fresh {
                        *slots -= 1;
                        true
                    } else {
                        false
                    }
                }
                None => is_fresh,
            }
        };
        assert!(!is_ext);

        assert_eq!(ext_slots_remaining, Some(1));

        // A stale unbound session is also never promoted even if slots > 0
        let _stale_sid = "stale-session";
        let is_fresh_stale = false;
        let is_ext_stale = match ext_slots_remaining.as_mut() {
            Some(slots) => {
                if *slots > 0 && is_fresh_stale {
                    *slots -= 1;
                    true
                } else {
                    false
                }
            }
            None => is_fresh_stale,
        };
        assert!(!is_ext_stale);
        assert_eq!(ext_slots_remaining, Some(1));

        // A genuine fresh external session (not in known_managed) claims the slot
        let live_ext_sid = "live-external-session";
        let was_managed_live = known_managed.contains(live_ext_sid);
        let is_ext_live = if was_managed_live {
            false
        } else {
            match ext_slots_remaining.as_mut() {
                Some(slots) => {
                    if *slots > 0 && is_fresh {
                        *slots -= 1;
                        true
                    } else {
                        false
                    }
                }
                None => is_fresh,
            }
        };
        assert!(is_ext_live);
        assert_eq!(ext_slots_remaining, Some(0));
    }

    #[tokio::test]
    async fn supervision_get_set_roundtrip() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let mut config = repomon_core::Config::default();
        config.supervision.enabled = true;
        let ctx = Ctx::new(store, config, None);
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;

        // 1. Initial get without lane_id returns defaults, no lane, no effective
        let get_init = dispatch(&ctx, &sess, "supervision.get", None)
            .await
            .unwrap();
        assert_eq!(get_init["defaults"]["enabled"], json!(true));
        assert!(get_init["lane"].is_null());
        assert!(get_init["effective"].is_null());

        let set_res = dispatch(
            &ctx,
            &sess,
            "supervision.set",
            Some(json!({
                "lane_id": 42,
                "enabled": true,
                "classes": { "command_exec": "auto_approve" },
                "stall_mins": 15,
            })),
        )
        .await
        .unwrap();
        assert_eq!(set_res["effective"]["enabled"], json!(true));
        assert_eq!(
            set_res["effective"]["classes"]["command_exec"],
            json!("auto_approve")
        );
        assert_eq!(set_res["effective"]["stall_mins"], json!(15));

        let get_lane = dispatch(
            &ctx,
            &sess,
            "supervision.get",
            Some(json!({ "lane_id": 42 })),
        )
        .await
        .unwrap();
        assert_eq!(get_lane["lane"]["lane_id"], json!(42));
        assert_eq!(get_lane["lane"]["enabled"], json!(true));
        assert_eq!(get_lane["effective"]["enabled"], json!(true));
        assert_eq!(
            get_lane["effective"]["classes"]["command_exec"],
            json!("auto_approve")
        );
        assert_eq!(get_lane["effective"]["stall_mins"], json!(15));

        assert!(ctx.supervision.read().await.lane(42).is_some());
    }

    #[tokio::test]
    async fn usage_refresh_rpc_disabled_wakes_ingest() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let ctx = Ctx::new(store, repomon_core::Config::default(), None);
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;
        let wake = ctx.usage_ingest_wake.notified();

        let result = dispatch(&ctx, &sess, "usage.refresh", None).await.unwrap();
        assert_eq!(result["reason"], "probe_disabled");
        assert_eq!(result["refreshed"], false);
        tokio::time::timeout(std::time::Duration::from_millis(100), wake)
            .await
            .expect("usage.refresh should wake ingest");
    }

    #[tokio::test]
    async fn supervision_audit_caps_limit_and_filters_lane() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let config = repomon_core::Config::default();
        let ctx = Ctx::new(store, config, None);
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;

        for i in 1..=3 {
            let entry = repomon_core::model::SupervisionEntry {
                id: 0,
                at: chrono::Utc::now(),
                lane_id: 1,
                window: "window-1".to_string(),
                session_id: None,
                agent_kind: None,
                trigger: format!("trigger_{i}"),
                dialog_class: None,
                repo_scoped: None,
                decision: "approve".to_string(),
                policy_source: None,
                keys: None,
                outcome: "sent".to_string(),
                reason: None,
                subject: None,
                pane_excerpt: None,
            };
            ctx.store.append_supervision(entry).await.unwrap();
        }
        for i in 1..=2 {
            let entry = repomon_core::model::SupervisionEntry {
                id: 0,
                at: chrono::Utc::now(),
                lane_id: 2,
                window: "window-2".to_string(),
                session_id: None,
                agent_kind: None,
                trigger: format!("trigger_{i}"),
                dialog_class: None,
                repo_scoped: None,
                decision: "approve".to_string(),
                policy_source: None,
                keys: None,
                outcome: "sent".to_string(),
                reason: None,
                subject: None,
                pane_excerpt: None,
            };
            ctx.store.append_supervision(entry).await.unwrap();
        }

        let audit_lane1 = dispatch(
            &ctx,
            &sess,
            "supervision.audit",
            Some(json!({ "lane_id": 1 })),
        )
        .await
        .unwrap();
        let entries1 = audit_lane1["entries"].as_array().unwrap();
        assert_eq!(entries1.len(), 3);
        for e in entries1 {
            assert_eq!(e["lane_id"], json!(1));
        }

        let audit_all = dispatch(
            &ctx,
            &sess,
            "supervision.audit",
            Some(json!({ "limit": 500 })),
        )
        .await
        .unwrap();
        let all_entries = audit_all["entries"].as_array().unwrap();
        assert_eq!(all_entries.len(), 5);
    }

    #[tokio::test]
    async fn supervision_audit_with_identity_forces_own_lane() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let config = repomon_core::Config::default();
        let ctx = Ctx::new(store, config, None);
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;

        for i in 1..=3 {
            let entry = repomon_core::model::SupervisionEntry {
                id: 0,
                at: chrono::Utc::now(),
                lane_id: 1,
                window: "window-1".to_string(),
                session_id: None,
                agent_kind: None,
                trigger: format!("trigger_{i}"),
                dialog_class: None,
                repo_scoped: None,
                decision: "approve".to_string(),
                policy_source: None,
                keys: None,
                outcome: "sent".to_string(),
                reason: None,
                subject: None,
                pane_excerpt: None,
            };
            ctx.store.append_supervision(entry).await.unwrap();
        }
        for i in 1..=2 {
            let entry = repomon_core::model::SupervisionEntry {
                id: 0,
                at: chrono::Utc::now(),
                lane_id: 2,
                window: "window-2".to_string(),
                session_id: None,
                agent_kind: None,
                trigger: format!("trigger_{i}"),
                dialog_class: None,
                repo_scoped: None,
                decision: "approve".to_string(),
                policy_source: None,
                keys: None,
                outcome: "sent".to_string(),
                reason: None,
                subject: None,
                pane_excerpt: None,
            };
            ctx.store.append_supervision(entry).await.unwrap();
        }

        let identity = repomon_core::model::ResolvedAgentAddress {
            address: repomon_core::model::AgentAddress::new("lane-1/1"),
            lane_id: Some(1),
            slot: Some(1),
            window: None,
            session_id: None,
            agent_kind: None,
        };
        let token = ctx.store.create_mcp_identity(identity, None).await.unwrap();

        // Identity for lane 1 + an explicit conflicting lane_id 2 => error.
        let err = dispatch(
            &ctx,
            &sess,
            "supervision.audit",
            Some(json!({ "identity_token": token, "lane_id": 2 })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, -32602);

        // Identity alone (no explicit lane_id) => only lane 1's rows come back, ignoring lane 2.
        let audit = dispatch(
            &ctx,
            &sess,
            "supervision.audit",
            Some(json!({ "identity_token": token })),
        )
        .await
        .unwrap();
        let entries = audit["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        for e in entries {
            assert_eq!(e["lane_id"], json!(1));
        }

        // An invalid identity token is rejected outright.
        let err = dispatch(
            &ctx,
            &sess,
            "supervision.audit",
            Some(json!({ "identity_token": "not-a-real-token" })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[tokio::test]
    async fn supervision_status_with_identity_filters_to_own_lane() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let mut config = repomon_core::Config::default();
        config.supervision.enabled = true;
        let ctx = Ctx::new(store, config, None);
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;

        dispatch(
            &ctx,
            &sess,
            "supervision.set",
            Some(json!({ "lane_id": 1, "enabled": true })),
        )
        .await
        .unwrap();
        dispatch(
            &ctx,
            &sess,
            "supervision.set",
            Some(json!({ "lane_id": 2, "enabled": true })),
        )
        .await
        .unwrap();

        // Without an identity, the fleet-wide snapshot carries both lanes.
        let status_all = dispatch(&ctx, &sess, "supervision.status", None)
            .await
            .unwrap();
        assert_eq!(status_all["lanes"].as_array().unwrap().len(), 2);

        let identity = repomon_core::model::ResolvedAgentAddress {
            address: repomon_core::model::AgentAddress::new("lane-1/1"),
            lane_id: Some(1),
            slot: Some(1),
            window: None,
            session_id: None,
            agent_kind: None,
        };
        let token = ctx.store.create_mcp_identity(identity, None).await.unwrap();

        // With the lane-1 identity, only lane 1's row is visible; the master flag still shows.
        let status_lane1 = dispatch(
            &ctx,
            &sess,
            "supervision.status",
            Some(json!({ "identity_token": token })),
        )
        .await
        .unwrap();
        assert_eq!(status_lane1["master"], json!(true));
        let lanes = status_lane1["lanes"].as_array().unwrap();
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0]["lane_id"], json!(1));
    }

    #[tokio::test]
    async fn supervision_set_missing_lane_field_errors() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let config = repomon_core::Config::default();
        let ctx = Ctx::new(store, config, None);
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;

        let err = dispatch(
            &ctx,
            &sess,
            "supervision.set",
            Some(json!({ "enabled": true })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "T")
            .env("GIT_AUTHOR_EMAIL", "t@e.com")
            .env("GIT_COMMITTER_NAME", "T")
            .env("GIT_COMMITTER_EMAIL", "t@e.com")
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[tokio::test]
    async fn lane_delete_removes_policy_row() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let mut config = repomon_core::Config::default();
        config.supervision.enabled = true;
        let ctx = Ctx::new(store, config, None);
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;

        let repo_dir = tempfile::tempdir().unwrap();
        git(repo_dir.path(), &["init", "-b", "main"]);
        git(repo_dir.path(), &["commit", "--allow-empty", "-m", "init"]);

        let repo = ctx.registry.add(repo_dir.path()).await.unwrap();

        let lane_val = dispatch(
            &ctx,
            &sess,
            "lane.create",
            Some(json!({
                "repo_id": repo.id,
                "branch": "feat/supervision-test",
            })),
        )
        .await
        .unwrap();
        let lane_id = lane_val["id"].as_i64().unwrap();

        dispatch(
            &ctx,
            &sess,
            "supervision.set",
            Some(json!({
                "lane_id": lane_id,
                "enabled": true,
            })),
        )
        .await
        .unwrap();

        assert!(ctx.store.lane_policy(lane_id).await.unwrap().is_some());
        assert!(ctx.supervision.read().await.lane(lane_id).is_some());

        dispatch(
            &ctx,
            &sess,
            "lane.delete",
            Some(json!({
                "lane_id": lane_id,
                "also_delete_branch": true,
            })),
        )
        .await
        .unwrap();

        assert!(ctx.store.lane_policy(lane_id).await.unwrap().is_none());
        assert!(ctx.supervision.read().await.lane(lane_id).is_none());
    }

    /// Invalidation retires the current entry but keeps it as the last known fleet, and a scan
    /// that lost the race to an invalidation still refreshes that last known fleet.
    #[test]
    fn invalidation_keeps_the_last_known_fleet_for_prompt_readers() {
        let mut cache = crate::OverlayCache::new();
        assert!(
            cache.last_known().is_none(),
            "nothing is known before the first publish"
        );
        assert!(cache.publish(cache.generation(), vec![mail_lane(1, &[])]));

        let before = cache.generation();
        cache.invalidate();
        assert!(cache.entry().is_none());
        assert_eq!(cache.last_known().unwrap().1[0].id, 1);

        assert!(!cache.publish(before, vec![mail_lane(2, &[])]));
        assert!(cache.entry().is_none());
        assert_eq!(cache.last_known().unwrap().1[0].id, 2);

        assert!(cache.publish(cache.generation(), vec![mail_lane(3, &[])]));
        assert_eq!(cache.entry().unwrap().1[0].id, 3);
        assert_eq!(cache.last_known().unwrap().1[0].id, 3);
    }

    async fn overlay_ctx() -> (tempfile::TempDir, Arc<Ctx>) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Ctx::new_with_paths(
            repomon_core::Store::open_in_memory().unwrap(),
            repomon_core::Config::default(),
            None,
            dir.path().join("config"),
            dir.path().join("notes"),
        );
        (dir, ctx)
    }

    /// Publish `lanes` as an overlay already past its TTL, so the next read must recompute.
    async fn publish_expired(ctx: &Ctx, lanes: Vec<Lane>) {
        let mut cache = ctx.overlay_cache.lock().await;
        let generation = cache.generation();
        assert!(cache.publish(generation, lanes));
        if let Some(entry) = cache.entry.as_mut() {
            entry.0 = std::time::Instant::now() - std::time::Duration::from_secs(5);
        }
    }

    async fn wait_for_round(ctx: &Ctx, past: u64) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while *ctx.overlay_round.borrow() == past {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the background recompute never ended");
    }

    fn ids(lanes: &[Lane]) -> Vec<repomon_core::model::LaneId> {
        lanes.iter().map(|lane| lane.id).collect()
    }

    /// E10: a recompute stuck behind a hung probe must not hold a fleet read for the probe's
    /// whole deadline. Reads answer from the last known fleet within the budget, share one
    /// background recompute however many of them arrive, and see its result once it lands.
    #[tokio::test]
    async fn a_hung_recompute_answers_from_the_last_known_fleet_within_the_budget() {
        let (_dir, ctx) = overlay_ctx().await;
        publish_expired(&ctx, vec![mail_lane(1, &[]), mail_lane(2, &[])]).await;
        let round = *ctx.overlay_round.borrow();
        // No recompute can finish while this is held: the stand-in for a hung `list-windows`.
        let hung = ctx.overlay_flight.lock().await;
        let budget = std::time::Duration::from_secs(1);
        for read in 0..3 {
            let asked = std::time::Instant::now();
            let lanes = lanes_with_agents_within(&ctx, budget).await.unwrap();
            let took = asked.elapsed();
            assert_eq!(ids(&lanes), vec![1, 2], "every lane and agent as last seen");
            if read == 0 {
                assert!(took >= budget - std::time::Duration::from_millis(50));
                assert!(took < std::time::Duration::from_secs(5));
            } else {
                // Joining a recompute that has already outlasted the budget: no second wait.
                assert!(took < budget / 2, "a joining read waited {took:?}");
            }
        }
        assert!(ctx.overlay_refresh.lock().unwrap().is_some());
        drop(hung);

        wait_for_round(&ctx, round).await;
        assert_eq!(
            *ctx.overlay_round.borrow(),
            round + 1,
            "three reads started one recompute"
        );
        assert!(ctx.overlay_refresh.lock().unwrap().is_none());
        // This store holds no lanes, so the finished recompute publishes an empty fleet: a
        // successful answer, which is the only thing allowed to replace the last known one.
        let lanes = lanes_with_agents_within(&ctx, std::time::Duration::from_millis(100))
            .await
            .unwrap();
        assert!(lanes.is_empty());
    }

    /// A structural change while the recompute hangs (an agent stopped, a lane created) retires
    /// the current overlay, but the read still answers from it rather than with nothing.
    #[tokio::test]
    async fn an_invalidated_overlay_is_still_the_answer_while_the_recompute_hangs() {
        let (_dir, ctx) = overlay_ctx().await;
        publish_expired(&ctx, vec![mail_lane(7, &[])]).await;
        ctx.invalidate_overlay().await;
        let round = *ctx.overlay_round.borrow();
        let hung = ctx.overlay_flight.lock().await;
        let lanes = lanes_with_agents_within(&ctx, std::time::Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(ids(&lanes), vec![7]);
        drop(hung);
        wait_for_round(&ctx, round).await;
    }

    /// With nothing ever published there is no last known fleet to serve, so a read waits for
    /// the recompute instead of answering with an empty one.
    #[tokio::test]
    async fn a_read_before_the_first_overlay_waits_for_the_recompute() {
        let (_dir, ctx) = overlay_ctx().await;
        let hung = ctx.overlay_flight.lock().await;
        let read = {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                lanes_with_agents_within(&ctx, std::time::Duration::from_millis(50)).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!read.is_finished(), "answered before any overlay existed");
        drop(hung);
        let lanes = tokio::time::timeout(std::time::Duration::from_secs(10), read)
            .await
            .expect("the read never finished")
            .unwrap()
            .unwrap();
        assert!(lanes.is_empty());
    }

    /// A fresh overlay is served as before, without starting any recompute.
    #[tokio::test]
    async fn a_fresh_overlay_is_served_without_a_recompute() {
        let (_dir, ctx) = overlay_ctx().await;
        {
            let mut cache = ctx.overlay_cache.lock().await;
            let generation = cache.generation();
            assert!(cache.publish(generation, vec![mail_lane(3, &[])]));
        }
        let _hung = ctx.overlay_flight.lock().await;
        let lanes = lanes_with_agents_within(&ctx, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(ids(&lanes), vec![3]);
        assert!(ctx.overlay_refresh.lock().unwrap().is_none());
    }

    struct ToggleProbeBackend {
        window_name: String,
        fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl repomon_core::SessionBackend for ToggleProbeBackend {
        fn available(&self) -> bool {
            true
        }
        fn label(&self) -> String {
            "toggle-probe".to_string()
        }
        fn session_exists(&self) -> bool {
            true
        }
        fn claim_or_verify_owner(&self, _me: &str) -> repomon_core::agent::backend::OwnerState {
            repomon_core::agent::backend::OwnerState::Owned
        }
        fn list_windows(&self) -> repomon_core::Result<Vec<String>> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                Err(repomon_core::Error::Agent("tmux probe timed out".into()))
            } else {
                Ok(vec![self.window_name.clone()])
            }
        }
        fn list_windows_meta_with_starts(
            &self,
        ) -> repomon_core::Result<(Vec<agent::WindowMeta>, agent::WindowStarts)> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                Err(repomon_core::Error::Agent("tmux probe timed out".into()))
            } else {
                Ok((
                    vec![agent::WindowMeta {
                        name: self.window_name.clone(),
                        wid: 1,
                        agent_kind: Some("claude-code".into()),
                        session: None,
                    }],
                    HashMap::new(),
                ))
            }
        }
        fn list_windows_with_activity(
            &self,
        ) -> repomon_core::Result<Vec<repomon_core::agent::backend::WindowActivity>> {
            Ok(vec![])
        }
        fn spawn(
            &self,
            _lane: repomon_core::model::LaneId,
            _spec: &repomon_core::agent::backend::SpawnSpec,
        ) -> repomon_core::Result<String> {
            Ok(self.window_name.clone())
        }
        fn spawn_named(
            &self,
            window: &str,
            _spec: &repomon_core::agent::backend::SpawnSpec,
        ) -> repomon_core::Result<String> {
            Ok(window.to_string())
        }
        fn open_named(&self, window: &str, _cwd: &Path) -> repomon_core::Result<String> {
            Ok(window.to_string())
        }
        fn capture_named(
            &self,
            _window: &str,
            _opts: repomon_core::agent::backend::CaptureOpts,
        ) -> repomon_core::Result<String> {
            Ok(String::new())
        }
        fn cursor_named(&self, _window: &str) -> Option<repomon_core::agent::Cursor> {
            None
        }
        fn size_named(&self, _window: &str) -> Option<(u16, u16)> {
            Some((80, 24))
        }
        fn resize_named(&self, _window: &str, _cols: u16, _rows: u16) -> repomon_core::Result<()> {
            Ok(())
        }
        fn follow_client_named(&self, _window: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn alternate_on_named(&self, _window: &str) -> bool {
            false
        }
        fn scroll_wheel_named(
            &self,
            _window: &str,
            _event: repomon_core::agent::backend::ScrollEvent,
        ) -> repomon_core::Result<()> {
            Ok(())
        }
        fn send_literal_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn send_text_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn send_key_named(&self, _window: &str, _key: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn kill_named(&self, _window: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn configure(&self) {}
        fn target_named(&self, window: &str) -> String {
            window.to_string()
        }
        fn exact_target_named(&self, window: &str) -> String {
            window.to_string()
        }
        fn attach_command(&self, target: &str) -> repomon_core::agent::backend::AttachCommand {
            repomon_core::agent::backend::AttachCommand {
                program: "tmux".into(),
                args: vec!["attach".into(), "-t".into(), target.into()],
            }
        }
        fn open_byte_stream(
            &self,
            _window: &str,
        ) -> repomon_core::Result<repomon_core::agent::backend::ByteStream> {
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            Ok(repomon_core::agent::backend::ByteStream { tag: 0, rx })
        }
        fn close_byte_stream(&self, _window: &str, _tag: u64) -> repomon_core::Result<()> {
            Ok(())
        }
    }

    struct ScriptedProbeBackend {
        probes:
            std::sync::Mutex<std::collections::VecDeque<Result<Vec<agent::WindowMeta>, String>>>,
    }

    impl repomon_core::SessionBackend for ScriptedProbeBackend {
        fn available(&self) -> bool {
            true
        }
        fn label(&self) -> String {
            "scripted-probe".to_string()
        }
        fn session_exists(&self) -> bool {
            true
        }
        fn claim_or_verify_owner(&self, _me: &str) -> repomon_core::agent::backend::OwnerState {
            repomon_core::agent::backend::OwnerState::Owned
        }
        fn list_windows(&self) -> repomon_core::Result<Vec<String>> {
            Ok(vec![])
        }
        fn list_windows_meta_with_starts(
            &self,
        ) -> repomon_core::Result<(Vec<agent::WindowMeta>, agent::WindowStarts)> {
            let next = self
                .probes
                .lock()
                .unwrap()
                .pop_front()
                .expect("ScriptedProbeBackend ran out of scripted probes");
            match next {
                Ok(wins) => Ok((wins, HashMap::new())),
                Err(msg) => Err(repomon_core::Error::Agent(msg)),
            }
        }
        fn list_windows_with_activity(
            &self,
        ) -> repomon_core::Result<Vec<repomon_core::agent::backend::WindowActivity>> {
            Ok(vec![])
        }
        fn spawn(
            &self,
            _lane: repomon_core::model::LaneId,
            _spec: &repomon_core::agent::backend::SpawnSpec,
        ) -> repomon_core::Result<String> {
            Ok("lane-1".to_string())
        }
        fn spawn_named(
            &self,
            window: &str,
            _spec: &repomon_core::agent::backend::SpawnSpec,
        ) -> repomon_core::Result<String> {
            Ok(window.to_string())
        }
        fn open_named(&self, window: &str, _cwd: &Path) -> repomon_core::Result<String> {
            Ok(window.to_string())
        }
        fn capture_named(
            &self,
            _window: &str,
            _opts: repomon_core::agent::backend::CaptureOpts,
        ) -> repomon_core::Result<String> {
            Ok(String::new())
        }
        fn cursor_named(&self, _window: &str) -> Option<repomon_core::agent::Cursor> {
            None
        }
        fn size_named(&self, _window: &str) -> Option<(u16, u16)> {
            Some((80, 24))
        }
        fn resize_named(&self, _window: &str, _cols: u16, _rows: u16) -> repomon_core::Result<()> {
            Ok(())
        }
        fn follow_client_named(&self, _window: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn alternate_on_named(&self, _window: &str) -> bool {
            false
        }
        fn scroll_wheel_named(
            &self,
            _window: &str,
            _event: repomon_core::agent::backend::ScrollEvent,
        ) -> repomon_core::Result<()> {
            Ok(())
        }
        fn send_literal_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn send_text_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn send_key_named(&self, _window: &str, _key: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn kill_named(&self, _window: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn configure(&self) {}
        fn target_named(&self, window: &str) -> String {
            window.to_string()
        }
        fn exact_target_named(&self, window: &str) -> String {
            window.to_string()
        }
        fn attach_command(&self, target: &str) -> repomon_core::agent::backend::AttachCommand {
            repomon_core::agent::backend::AttachCommand {
                program: "tmux".into(),
                args: vec!["attach".into(), "-t".into(), target.into()],
            }
        }
        fn open_byte_stream(
            &self,
            _window: &str,
        ) -> repomon_core::Result<repomon_core::agent::backend::ByteStream> {
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            Ok(repomon_core::agent::backend::ByteStream { tag: 0, rx })
        }
        fn close_byte_stream(&self, _window: &str, _tag: u64) -> repomon_core::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn consecutive_failed_tmux_probes_never_drop_last_known_windows_or_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let wt_dir = tempfile::tempdir().unwrap();
        let mut base_lane = mail_lane(1, &[]);
        base_lane.repo.path = wt_dir.path().to_path_buf();
        base_lane.worktree.path = wt_dir.path().to_path_buf();

        let win_name = format!("lane-{}", base_lane.id);
        let live_win = agent::WindowMeta {
            name: win_name.clone(),
            wid: 1,
            agent_kind: Some("claude-code".into()),
            session: None,
        };
        let mut probes = std::collections::VecDeque::new();
        probes.push_back(Ok(vec![live_win]));
        for i in 0..10 {
            probes.push_back(Err(format!("tmux probe timed out ({i})")));
        }
        probes.push_back(Ok(vec![]));
        probes.push_back(Ok(vec![]));

        let backend: Arc<dyn repomon_core::SessionBackend> = Arc::new(ScriptedProbeBackend {
            probes: std::sync::Mutex::new(probes),
        });
        let ctx = Ctx::new_with_backend(
            repomon_core::Store::open_in_memory().unwrap(),
            repomon_core::Config::default(),
            None,
            dir.path().join("config"),
            dir.path().join("notes"),
            backend,
        );

        let mut lanes = vec![base_lane];
        overlay_agents(&ctx, &mut lanes).await;
        assert_eq!(lanes[0].agent_sessions.len(), 1);
        assert_eq!(
            lanes[0].agent_sessions[0].tmux_window,
            Some(win_name.clone())
        );
        assert_eq!(ctx.last_good_windows.lock().await.len(), 1);

        for iter in 0..10 {
            lanes[0].agent_sessions.clear();
            overlay_agents(&ctx, &mut lanes).await;
            assert_eq!(
                lanes[0].agent_sessions.len(),
                1,
                "failed probe iteration {iter} dropped agent session"
            );
            assert!(
                !lanes[0].state.last_known,
                "failed probe iteration {iter} marked lane last_known"
            );
            assert_eq!(
                ctx.last_good_windows.lock().await.len(),
                1,
                "failed probe iteration {iter} dropped last_good_windows"
            );
        }

        // First empty probe: still kept (EMPTY_WINDOWS_CONFIRM = 2).
        lanes[0].agent_sessions.clear();
        overlay_agents(&ctx, &mut lanes).await;
        assert_eq!(lanes[0].agent_sessions.len(), 1);
        assert_eq!(ctx.last_good_windows.lock().await.len(), 1);

        // Second empty probe: now confirmed empty and cleared.
        lanes[0].agent_sessions.clear();
        overlay_agents(&ctx, &mut lanes).await;
        assert!(lanes[0].agent_sessions.is_empty());
        assert!(ctx.last_good_windows.lock().await.is_empty());
    }

    #[tokio::test]
    async fn a_recompute_that_misses_the_budget_or_fails_tmux_probe_keeps_healthy_lanes_fresh() {
        // Test A: a slow recompute that misses the read budget keeps healthy cached lanes fresh.
        let (_dir, ctx) = overlay_ctx().await;
        publish_expired(&ctx, vec![mail_lane(1, &[])]).await;
        let round = *ctx.overlay_round.borrow();
        let hung = ctx.overlay_flight.lock().await;
        let lanes = lanes_with_agents_within(&ctx, std::time::Duration::from_millis(50))
            .await
            .unwrap();
        assert!(!lanes[0].state.last_known);
        drop(hung);
        wait_for_round(&ctx, round).await;

        // Test B: a failed tmux probe in overlay_agents keeps healthy lanes fresh.
        let dir_b = tempfile::tempdir().unwrap();
        let wt_dir = tempfile::tempdir().unwrap();
        let mut lane = mail_lane(1, &[]);
        lane.repo.path = wt_dir.path().to_path_buf();
        lane.worktree.path = wt_dir.path().to_path_buf();
        let backend: Arc<dyn repomon_core::SessionBackend> = Arc::new(ToggleProbeBackend {
            window_name: "lane-1".to_string(),
            fail: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        });
        let ctx_b = Ctx::new_with_backend(
            repomon_core::Store::open_in_memory().unwrap(),
            repomon_core::Config::default(),
            None,
            dir_b.path().join("config"),
            dir_b.path().join("notes"),
            backend,
        );
        let mut lanes_b = vec![lane];
        overlay_agents(&ctx_b, &mut lanes_b).await;
        assert!(!lanes_b[0].state.last_known);
    }

    /// A lane folder whose probe has not answered yet, as on a saturated machine, is not shown as
    /// last known and keeps the resolved form it had, so the live agents counted against that form
    /// stay listed. Only a folder found hung marks its lane last known.
    #[test]
    fn a_folder_not_answered_yet_keeps_its_lane_current_and_its_agents_listed() {
        use repomon_core::fs_health::{Health, force_health};
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("lane");
        std::fs::create_dir(&folder).unwrap();
        let resolved = folder.canonicalize().unwrap();
        let mut lane = mail_lane(1, &[]);
        lane.worktree.path = folder.clone();
        // One external agent runs in the folder, idle for longer than counts as fresh.
        let live: HashMap<PathBuf, usize> = [(resolved.clone(), 1)].into_iter().collect();
        let listed = |lanes: &[Lane]| -> usize {
            let to_resolve: Vec<(PathBuf, bool)> = lanes
                .iter()
                .map(|l| (l.worktree.path.clone(), l.state.last_known))
                .collect();
            let canonical = lane_canonical_paths(&to_resolve).remove(0);
            let alive = canonical.and_then(|key| live.get(&key).copied());
            sessions_to_keep(1, alive, 0, 0)
        };

        // An earlier round, folder answering.
        force_health(&folder, Some(Health::Answered));
        let mut lanes = vec![lane.clone()];
        mark_folders_not_answering(&mut lanes);
        assert!(!lanes[0].state.last_known);
        assert_eq!(listed(&lanes), 1);

        // This round the probe has not answered: current, and the agent is still listed.
        force_health(&folder, Some(Health::NotYet));
        let mut lanes = vec![lane.clone()];
        mark_folders_not_answering(&mut lanes);
        assert!(
            !lanes[0].state.last_known,
            "a probe not yet answered is not a hung folder"
        );
        assert_eq!(listed(&lanes), 1, "the idle agent must stay listed");
        // What keeping the earlier resolution saves: with no count at all, an agent that is
        // neither fresh nor in a managed window would not be kept.
        assert_eq!(sessions_to_keep(1, None, 0, 0), 0);

        // Hung: last known, and still listed from the last resolution.
        force_health(&folder, Some(Health::Hung));
        let mut lanes = vec![lane.clone()];
        mark_folders_not_answering(&mut lanes);
        assert!(lanes[0].state.last_known);
        assert_eq!(listed(&lanes), 1);

        force_health(&folder, None);
    }

    #[tokio::test]
    async fn agent_spawn_revokes_controller_credential_on_pre_spawn_and_bind_failures() {
        struct SpawnMockBackend {
            windows: std::sync::Mutex<Vec<String>>,
            panic_on_spawn: std::sync::atomic::AtomicBool,
        }

        impl repomon_core::SessionBackend for SpawnMockBackend {
            fn available(&self) -> bool {
                true
            }
            fn label(&self) -> String {
                "spawn-mock".to_string()
            }
            fn session_exists(&self) -> bool {
                true
            }
            fn claim_or_verify_owner(&self, _me: &str) -> repomon_core::agent::backend::OwnerState {
                repomon_core::agent::backend::OwnerState::Owned
            }
            fn list_windows(&self) -> repomon_core::Result<Vec<String>> {
                Ok(self.windows.lock().unwrap().clone())
            }
            fn list_windows_with_activity(
                &self,
            ) -> repomon_core::Result<Vec<repomon_core::agent::backend::WindowActivity>>
            {
                Ok(vec![])
            }
            fn spawn(
                &self,
                lane: repomon_core::model::LaneId,
                _spec: &repomon_core::agent::backend::SpawnSpec,
            ) -> repomon_core::Result<String> {
                if self
                    .panic_on_spawn
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    panic!("simulated spawn_blocking panic");
                }
                let win = format!("lane-{lane}");
                self.windows.lock().unwrap().push(win.clone());
                Ok(win)
            }
            fn spawn_named(
                &self,
                window: &str,
                _spec: &repomon_core::agent::backend::SpawnSpec,
            ) -> repomon_core::Result<String> {
                self.windows.lock().unwrap().push(window.to_string());
                Ok(window.to_string())
            }
            fn open_named(&self, window: &str, _cwd: &Path) -> repomon_core::Result<String> {
                Ok(window.to_string())
            }
            fn capture_named(
                &self,
                _window: &str,
                _opts: repomon_core::agent::backend::CaptureOpts,
            ) -> repomon_core::Result<String> {
                Ok(String::new())
            }
            fn cursor_named(&self, _window: &str) -> Option<repomon_core::agent::Cursor> {
                None
            }
            fn size_named(&self, _window: &str) -> Option<(u16, u16)> {
                Some((80, 24))
            }
            fn resize_named(
                &self,
                _window: &str,
                _cols: u16,
                _rows: u16,
            ) -> repomon_core::Result<()> {
                Ok(())
            }
            fn follow_client_named(&self, _window: &str) -> repomon_core::Result<()> {
                Ok(())
            }
            fn alternate_on_named(&self, _window: &str) -> bool {
                false
            }
            fn scroll_wheel_named(
                &self,
                _window: &str,
                _event: repomon_core::agent::backend::ScrollEvent,
            ) -> repomon_core::Result<()> {
                Ok(())
            }
            fn send_literal_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
                Ok(())
            }
            fn send_text_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
                Ok(())
            }
            fn send_key_named(&self, _window: &str, _key: &str) -> repomon_core::Result<()> {
                Ok(())
            }
            fn kill_named(&self, window: &str) -> repomon_core::Result<()> {
                self.windows.lock().unwrap().retain(|w| w != window);
                Ok(())
            }
            fn configure(&self) {}
            fn target_named(&self, window: &str) -> String {
                window.to_string()
            }
            fn exact_target_named(&self, window: &str) -> String {
                window.to_string()
            }
            fn attach_command(&self, target: &str) -> repomon_core::agent::backend::AttachCommand {
                repomon_core::agent::backend::AttachCommand {
                    program: "tmux".into(),
                    args: vec!["attach".into(), "-t".into(), target.into()],
                }
            }
            fn open_byte_stream(
                &self,
                _window: &str,
            ) -> repomon_core::Result<repomon_core::agent::backend::ByteStream> {
                let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
                Ok(repomon_core::agent::backend::ByteStream { tag: 0, rx })
            }
            fn close_byte_stream(&self, _window: &str, _tag: u64) -> repomon_core::Result<()> {
                Ok(())
            }
        }

        struct EnvRestore {
            key: &'static str,
            prev: Option<std::ffi::OsString>,
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                match &self.prev {
                    Some(v) => unsafe { std::env::set_var(self.key, v) },
                    None => unsafe { std::env::remove_var(self.key) },
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let _xdg_guard = EnvRestore {
            key: "XDG_CONFIG_HOME",
            prev: std::env::var_os("XDG_CONFIG_HOME"),
        };
        let _agy_guard = EnvRestore {
            key: "REPOMON_ANTIGRAVITY_MCP_CONFIG",
            prev: std::env::var_os("REPOMON_ANTIGRAVITY_MCP_CONFIG"),
        };
        let xdg_dir = dir.path().join("xdg");
        std::fs::create_dir_all(xdg_dir.join("repomon")).unwrap();
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", &xdg_dir);
        }

        let backend_impl = Arc::new(SpawnMockBackend {
            windows: std::sync::Mutex::new(Vec::new()),
            panic_on_spawn: std::sync::atomic::AtomicBool::new(false),
        });
        let backend: Arc<dyn repomon_core::SessionBackend> = backend_impl.clone();
        let mut config = repomon_core::Config::default();
        config.repomind.home = dir.path().join("repomind").to_string_lossy().into_owned();
        let ctx = Ctx::new_with_backend(
            repomon_core::Store::open_in_memory().unwrap(),
            config,
            None,
            dir.path().join("config.toml"),
            dir.path().join("notes"),
            backend,
        );
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;

        let repo_dir = dir.path().join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        git(&repo_dir, &["init", "-b", "main"]);
        git(&repo_dir, &["commit", "--allow-empty", "-m", "init"]);
        let repo = ctx.registry.add(&repo_dir).await.unwrap();
        let lane_val = dispatch(
            &ctx,
            &sess,
            "lane.create",
            Some(json!({
                "repo_id": repo.id,
                "branch": "controller",
                "path": dir.path().join("controller-wt"),
            })),
        )
        .await
        .unwrap();
        let lane_id = lane_val["id"].as_i64().unwrap();
        ctx.store
            .set_lane_role(lane_id, Some("controller".into()))
            .await
            .unwrap();

        // Subcase A (Path 1): write_agent_mcp_config fails early before spawn_blocking.
        let agent_mcp_blocker = xdg_dir.join("repomon").join("agent-mcp");
        std::fs::write(&agent_mcp_blocker, "not-a-directory").unwrap();
        let res_a = dispatch(
            &ctx,
            &sess,
            "agent.spawn",
            Some(json!({ "lane_id": lane_id, "agent": "claude-code" })),
        )
        .await;
        assert!(
            res_a.is_err(),
            "Subcase A: agent.spawn must fail when write_agent_mcp_config fails"
        );
        assert_eq!(
            ctx.store
                .active_controller_credential_count_for_test()
                .await
                .unwrap(),
            0,
            "Subcase A: controller credential must be revoked when write_agent_mcp_config fails"
        );
        assert_eq!(
            ctx.store
                .active_mcp_identity_count_for_test()
                .await
                .unwrap(),
            0,
            "Subcase A: mcp identity must be revoked when write_agent_mcp_config fails"
        );
        std::fs::remove_file(&agent_mcp_blocker).unwrap();

        // Subcase B (Path 2): configure_backend_mcp fails early before spawn_blocking.
        let bad_agy_cfg = dir.path().join("bad-agy.json");
        std::fs::write(&bad_agy_cfg, "{not valid json").unwrap();
        unsafe {
            std::env::set_var("REPOMON_ANTIGRAVITY_MCP_CONFIG", &bad_agy_cfg);
        }
        let res_b = dispatch(
            &ctx,
            &sess,
            "agent.spawn",
            Some(json!({ "lane_id": lane_id, "agent": "antigravity" })),
        )
        .await;
        assert!(
            res_b.is_err(),
            "Subcase B: agent.spawn must fail when configure_backend_mcp fails"
        );
        assert_eq!(
            ctx.store
                .active_controller_credential_count_for_test()
                .await
                .unwrap(),
            0,
            "Subcase B: controller credential must be revoked when configure_backend_mcp fails"
        );
        assert_eq!(
            ctx.store
                .active_mcp_identity_count_for_test()
                .await
                .unwrap(),
            0,
            "Subcase B: mcp identity must be revoked when configure_backend_mcp fails"
        );

        // Subcase C (Path 3): spawn_blocking JoinError (panic inside spawn task).
        backend_impl
            .panic_on_spawn
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let res_c = dispatch(
            &ctx,
            &sess,
            "agent.spawn",
            Some(json!({ "lane_id": lane_id, "agent": "claude-code" })),
        )
        .await;
        backend_impl
            .panic_on_spawn
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(
            res_c.is_err(),
            "Subcase C: agent.spawn must fail on spawn_blocking JoinError"
        );
        assert_eq!(
            ctx.store
                .active_controller_credential_count_for_test()
                .await
                .unwrap(),
            0,
            "Subcase C: controller credential must be revoked on spawn_blocking JoinError"
        );
        assert_eq!(
            ctx.store
                .active_mcp_identity_count_for_test()
                .await
                .unwrap(),
            0,
            "Subcase C: mcp identity must be revoked on spawn_blocking JoinError"
        );
        assert!(
            !xdg_dir
                .join("repomon")
                .join("agent-mcp")
                .join(format!("lane-{lane_id}.json"))
                .exists(),
            "Subcase C: agent-mcp config must be removed on spawn_blocking JoinError"
        );

        // Subcase D (Path 4): set_controller_credential_window fails after spawn succeeds.
        ctx.store
            .execute_sql_for_test(
                "CREATE TEMP TRIGGER fail_controller_window_bind
                 BEFORE UPDATE OF window ON mcp_identities
                 WHEN NEW.role = 'controller'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated bind failure');
                 END;"
                    .into(),
            )
            .await
            .unwrap();
        let res_d = dispatch(
            &ctx,
            &sess,
            "agent.spawn",
            Some(json!({ "lane_id": lane_id, "agent": "claude-code" })),
        )
        .await;
        assert!(
            res_d.is_err(),
            "Subcase D: agent.spawn must return error when set_controller_credential_window fails"
        );
        assert_eq!(
            ctx.store
                .active_controller_credential_count_for_test()
                .await
                .unwrap(),
            0,
            "Subcase D: unbound controller credential must be revoked when bind fails"
        );
        assert_eq!(
            ctx.store
                .active_mcp_identity_count_for_test()
                .await
                .unwrap(),
            0,
            "Subcase D: mcp identity must be revoked when bind fails"
        );
        assert!(
            backend_impl.windows.lock().unwrap().is_empty(),
            "Subcase D: spawned window must be killed when bind fails"
        );
        assert!(
            !xdg_dir
                .join("repomon")
                .join("agent-mcp")
                .join(format!("lane-{lane_id}.json"))
                .exists(),
            "Subcase D: agent-mcp config must be removed when bind fails"
        );
    }
}
