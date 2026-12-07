//! Destructive actions a controller asks for wait here until a human releases them.
//!
//! The MCP layer used to guard `delete_lane` and `approval_allow` with a two-phase token it
//! handed to the controller and then accepted back from the same controller, so nothing put a
//! human between the two calls, and `merge_lane` had no confirmation at all. Now a controller's
//! `lane.delete`, `lane.merge` and `approval.allow` create a pending approval in the daemon and
//! do nothing else. Only a plain local connection (the TUI, the desktop, the CLI) can approve or
//! reject one, an approval runs the original call with the approver's rights, and an approval
//! left alone expires.
//!
//! Pending approvals live in memory: a daemon restart drops them, and the controller asks again.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use repomon_core::model::LaneId;
use repomon_core::protocol::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Ctx;
use crate::conn::ConnSession;
use crate::roles::FORBIDDEN;

/// How long a human has to answer before a held action is refused.
pub const APPROVAL_TTL: Duration = Duration::from_secs(15 * 60);

/// How long a resolved approval stays readable, so a controller can still learn the outcome.
const RESOLVED_RETENTION: Duration = Duration::from_secs(60 * 60);

/// At most this many approvals are kept, resolved ones dropped oldest first.
const MAX_KEPT: usize = 200;

/// The methods a controller's call is held on, derived from what the MCP layer used to guard
/// (`delete_lane`, `approval_allow`) plus `merge_lane`, which had no guard.
pub const HELD_METHODS: &[&str] = &["lane.delete", "lane.merge", "approval.allow"];

pub mod topic {
    pub const CREATED: &str = "event.pending_approval.created";
    pub const RESOLVED: &str = "event.pending_approval.resolved";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    /// Waiting for a human.
    Pending,
    /// Approved, and the action is running now.
    Running,
    /// Approved and done; `result` holds what the action returned.
    Approved,
    /// Approved, but the action failed; `error` says why.
    Failed,
    Rejected,
    Expired,
}

impl ApprovalStatus {
    fn as_str(self) -> &'static str {
        match self {
            ApprovalStatus::Pending => "pending",
            ApprovalStatus::Running => "running",
            ApprovalStatus::Approved => "approved",
            ApprovalStatus::Failed => "failed",
            ApprovalStatus::Rejected => "rejected",
            ApprovalStatus::Expired => "expired",
        }
    }

    fn is_open(self) -> bool {
        matches!(self, ApprovalStatus::Pending | ApprovalStatus::Running)
    }
}

/// One action held for a human.
#[derive(Debug, Clone, Serialize)]
pub struct PendingApproval {
    pub id: String,
    /// The daemon method that will run on approval.
    pub action: String,
    pub params: Value,
    /// One line a human can decide on.
    pub summary: String,
    pub lane_id: Option<LaneId>,
    pub requested_by: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub status: ApprovalStatus,
    pub resolved_at: Option<DateTime<Utc>>,
    pub result: Option<Value>,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct Approvals {
    items: std::sync::Mutex<Vec<PendingApproval>>,
}

impl Approvals {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<PendingApproval>> {
        self.items.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Mark every pending approval past its deadline expired and return those, so the caller
    /// can announce them. Also drops resolved approvals past retention.
    fn sweep(&self, now: DateTime<Utc>) -> Vec<PendingApproval> {
        let mut items = self.lock();
        let mut expired = Vec::new();
        for item in items.iter_mut() {
            if item.status == ApprovalStatus::Pending && now >= item.expires_at {
                item.status = ApprovalStatus::Expired;
                item.resolved_at = Some(now);
                expired.push(item.clone());
            }
        }
        let retention = chrono::Duration::from_std(RESOLVED_RETENTION).unwrap_or_default();
        items.retain(|item| {
            item.status.is_open() || item.resolved_at.is_none_or(|at| now - at < retention)
        });
        while items.len() > MAX_KEPT {
            match items.iter().position(|item| !item.status.is_open()) {
                Some(index) => {
                    items.remove(index);
                }
                None => break,
            }
        }
        expired
    }

    fn get(&self, id: &str) -> Option<PendingApproval> {
        self.lock().iter().find(|item| item.id == id).cloned()
    }
}

/// An id only has to be unique: it grants nothing, since only a plain local connection can
/// act on it.
fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(counter);
    hasher.write_i64(Utc::now().timestamp_nanos_opt().unwrap_or(0));
    format!("pa-{:016x}", hasher.finish())
}

fn announce_expired(ctx: &Ctx, expired: Vec<PendingApproval>) {
    for item in expired {
        ctx.broadcast(topic::RESOLVED, json!({ "approval": item }));
    }
}

fn sweep(ctx: &Ctx) {
    let expired = ctx.approvals.sweep(Utc::now());
    announce_expired(ctx, expired);
}

/// What a human reads to decide, and the lane it is about. Refuses outright what no human may
/// approve here: anything on the controller lane, which holds the fleet's memory.
pub(crate) async fn describe(
    ctx: &Ctx,
    action: &str,
    params: &Value,
) -> Result<(String, Option<LaneId>), RpcError> {
    match action {
        "lane.delete" | "lane.merge" => {
            let lane_id = params
                .get("lane_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::invalid_params("missing lane_id"))?;
            let lane = ctx
                .lanes
                .get(lane_id)
                .await
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            if lane.role.as_deref() == Some(crate::repomind::CONTROLLER_ROLE) {
                return Err(RpcError::new(
                    FORBIDDEN,
                    "that is the controller lane (repomind's own home repo): deleting or merging \
                     it is never allowed through the fleet tools",
                ));
            }
            let branch = lane
                .state
                .branch
                .clone()
                .or_else(|| lane.worktree.branch.clone())
                .unwrap_or_else(|| "(detached)".into());
            let dirty = &lane.state.dirty;
            let changes = dirty.staged + dirty.unstaged + dirty.untracked;
            let summary = if action == "lane.delete" {
                let also_branch = params
                    .get("also_delete_branch")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                format!(
                    "Delete lane {lane_id} ({} on {branch}){}{}",
                    lane.repo.name,
                    if also_branch { ", and its branch" } else { "" },
                    if changes > 0 {
                        format!(", losing {changes} uncommitted change(s)")
                    } else {
                        String::new()
                    }
                )
            } else {
                let into = params.get("into").and_then(Value::as_str);
                let ahead = commits_to_merge(&lane, into).await;
                merge_summary(lane_id, &lane.repo.name, &branch, into, ahead)
            };
            Ok((summary, Some(lane_id)))
        }
        "approval.allow" => {
            let repo = params.get("repo").and_then(Value::as_str).unwrap_or("?");
            let pattern = params.get("pattern").and_then(Value::as_str).unwrap_or("?");
            Ok((
                format!(
                    "Always approve Bash permission dialogs matching '{pattern}' in {repo}, \
                     attended or not"
                ),
                None,
            ))
        }
        other => Err(RpcError::internal(format!("{other} is not a held action"))),
    }
}

/// How many commits merging `lane` would bring into its target: `into` when given, else the
/// branch the repo's main checkout is on, which is where `lane.merge` merges. `None` when git
/// cannot say (a detached main checkout, a drive that is not answering).
async fn commits_to_merge(lane: &repomon_core::model::Lane, into: Option<&str>) -> Option<u32> {
    let repo_path = lane.repo.path.clone();
    let worktree = lane.worktree.path.clone();
    let into = into.map(str::to_string);
    let count = tokio::task::spawn_blocking(move || {
        use repomon_core::git::{diff, reader};
        let target = match into {
            Some(target) => target,
            None => {
                reader::head_info(&reader::open(&repo_path).ok()?)
                    .ok()?
                    .branch?
            }
        };
        diff::commits_ahead_of(&worktree, &target).ok()
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), count)
        .await
        .ok()?
        .ok()?
}

/// The line a human reads before approving a merge. The count is of commits the target does not
/// have. It used to be the lane's count ahead of its upstream, which reads "0 commit(s) ahead"
/// for any branch that was never pushed, however much it would merge.
fn merge_summary(
    lane_id: LaneId,
    repo: &str,
    branch: &str,
    into: Option<&str>,
    ahead: Option<u32>,
) -> String {
    let into = into.map(|b| format!(" into {b}")).unwrap_or_default();
    match ahead {
        Some(n) => format!("Merge lane {lane_id} ({repo} on {branch}){into}, {n} commit(s) ahead"),
        None => format!("Merge lane {lane_id} ({repo} on {branch}){into}, commit count unknown"),
    }
}

/// Hold a controller's destructive call for a human. Returns the RPC result the controller gets
/// in place of the action's own, `{ held: true, pending_approval }`, and whether it is new: an
/// identical call already waiting is returned rather than doubled.
pub async fn hold(
    ctx: &Arc<Ctx>,
    action: &str,
    params: Option<Value>,
    unattended: bool,
) -> Result<(Value, bool), RpcError> {
    if unattended {
        return Err(RpcError::new(
            FORBIDDEN,
            format!(
                "{action} is never allowed in an unattended run: nobody is watching to approve \
                 it. Report the state and recommend the action to the human instead."
            ),
        ));
    }
    let params = params.unwrap_or_else(|| json!({}));
    sweep(ctx);
    let existing = ctx
        .approvals
        .lock()
        .iter()
        .find(|item| {
            item.status == ApprovalStatus::Pending && item.action == action && item.params == params
        })
        .cloned();
    if let Some(item) = existing {
        return Ok((held_value(&item), false));
    }
    let (summary, lane_id) = describe(ctx, action, &params).await?;
    let now = Utc::now();
    let item = PendingApproval {
        id: new_id(),
        action: action.to_string(),
        params,
        summary,
        lane_id,
        requested_by: "repomind".into(),
        created_at: now,
        expires_at: now + chrono::Duration::from_std(APPROVAL_TTL).unwrap_or_default(),
        status: ApprovalStatus::Pending,
        resolved_at: None,
        result: None,
        error: None,
    };
    ctx.approvals.lock().push(item.clone());
    ctx.broadcast(topic::CREATED, json!({ "approval": item }));
    notify(ctx, &item).await;
    expire_later(ctx.clone(), APPROVAL_TTL);
    Ok((held_value(&item), true))
}

fn held_value(item: &PendingApproval) -> Value {
    json!({ "held": true, "pending_approval": item })
}

/// Tell the human through the same path standing runs use: a native notification when no
/// Repomon window is watching. A client that is watching shows the held action itself.
async fn notify(ctx: &Ctx, item: &PendingApproval) {
    let watching = (*ctx.local_watcher_seen.lock().await)
        .is_some_and(|seen| seen.elapsed() < Duration::from_secs(3));
    if !watching {
        let sound = ctx.config.read().await.notify_sound;
        repomon_core::notify::send_native(
            "repomind is waiting for your approval",
            &item.summary,
            sound,
            false,
        );
    }
}

/// Announce the expiry when it falls due. Every read sweeps by the clock as well, so a timer
/// that a starved runtime wakes late never lets an expired approval be released.
fn expire_later(ctx: Arc<Ctx>, after: Duration) {
    tokio::spawn(async move {
        tokio::time::sleep(after + Duration::from_secs(1)).await;
        sweep(&ctx);
    });
}

#[derive(Deserialize, Default)]
struct ListParams {
    #[serde(default)]
    include_resolved: bool,
}

#[derive(Deserialize)]
struct IdParams {
    id: String,
    #[serde(default)]
    reason: Option<String>,
}

fn parse<T: serde::de::DeserializeOwned + Default>(params: Option<Value>) -> Result<T, RpcError> {
    match params {
        None | Some(Value::Null) => Ok(T::default()),
        Some(value) => serde_json::from_value(value)
            .map_err(|e| RpcError::invalid_params(format!("bad params: {e}"))),
    }
}

fn parse_id(params: Option<Value>) -> Result<IdParams, RpcError> {
    serde_json::from_value(params.unwrap_or(Value::Null))
        .map_err(|e| RpcError::invalid_params(format!("bad params: {e}")))
}

/// `pending_approval.list`: waiting approvals, oldest first; with `include_resolved`, the
/// recently resolved ones too.
pub fn list(ctx: &Ctx, params: Option<Value>) -> Result<Value, RpcError> {
    let p: ListParams = parse(params)?;
    sweep(ctx);
    let items: Vec<PendingApproval> = ctx
        .approvals
        .lock()
        .iter()
        .filter(|item| p.include_resolved || item.status.is_open())
        .cloned()
        .collect();
    Ok(json!({ "approvals": items }))
}

/// `pending_approval.get`: one approval by id, resolved or not, so a controller can learn the
/// outcome of what it asked for.
pub fn get(ctx: &Ctx, params: Option<Value>) -> Result<Value, RpcError> {
    let p = parse_id(params)?;
    sweep(ctx);
    ctx.approvals
        .get(&p.id)
        .map(|item| json!({ "approval": item }))
        .ok_or_else(|| {
            RpcError::invalid_params(format!(
                "no approval {} (approvals are kept for an hour after they resolve, and not \
                 across a daemon restart)",
                p.id
            ))
        })
}

/// Take a pending approval for resolution, refusing one that is gone, already resolved or past
/// its deadline.
fn take(ctx: &Ctx, id: &str, to: ApprovalStatus) -> Result<PendingApproval, RpcError> {
    sweep(ctx);
    let mut items = ctx.approvals.lock();
    let item = items
        .iter_mut()
        .find(|item| item.id == id)
        .ok_or_else(|| RpcError::invalid_params(format!("no approval {id}")))?;
    if item.status == ApprovalStatus::Pending && Utc::now() >= item.expires_at {
        item.status = ApprovalStatus::Expired;
        item.resolved_at = Some(Utc::now());
    }
    match item.status {
        ApprovalStatus::Pending => {
            item.status = to;
            if to != ApprovalStatus::Running {
                item.resolved_at = Some(Utc::now());
            }
            Ok(item.clone())
        }
        ApprovalStatus::Expired => Err(RpcError::invalid_params(format!(
            "approval {id} expired at {}: nothing was done. The controller has to ask again.",
            item.expires_at.to_rfc3339()
        ))),
        other => Err(RpcError::invalid_params(format!(
            "approval {id} is already {}",
            other.as_str()
        ))),
    }
}

fn finish(ctx: &Ctx, id: &str, outcome: &Result<Value, RpcError>) -> Option<PendingApproval> {
    let mut items = ctx.approvals.lock();
    let item = items.iter_mut().find(|item| item.id == id)?;
    item.resolved_at = Some(Utc::now());
    match outcome {
        Ok(value) => {
            item.status = ApprovalStatus::Approved;
            item.result = Some(value.clone());
        }
        Err(error) => {
            item.status = ApprovalStatus::Failed;
            item.error = Some(error.message.clone());
        }
    }
    Some(item.clone())
}

/// `pending_approval.approve`: run the held call with the approver's rights. The role gate has
/// already limited this to plain local connections.
pub async fn approve(
    ctx: &Arc<Ctx>,
    sess: &Arc<ConnSession>,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let p = parse_id(params)?;
    let item = take(ctx, &p.id, ApprovalStatus::Running)?;
    let outcome = Box::pin(crate::rpc::dispatch(
        ctx,
        sess,
        &item.action,
        Some(item.params.clone()),
    ))
    .await;
    let resolved = finish(ctx, &p.id, &outcome).unwrap_or(item);
    ctx.broadcast(topic::RESOLVED, json!({ "approval": resolved }));
    outcome.map(|_| json!({ "approval": resolved }))
}

/// `pending_approval.reject`: refuse a held call; nothing runs.
pub fn reject(ctx: &Ctx, params: Option<Value>) -> Result<Value, RpcError> {
    let p = parse_id(params)?;
    let mut item = take(ctx, &p.id, ApprovalStatus::Rejected)?;
    if let Some(reason) = p.reason.filter(|r| !r.trim().is_empty()) {
        let mut items = ctx.approvals.lock();
        if let Some(stored) = items.iter_mut().find(|i| i.id == p.id) {
            stored.error = Some(reason);
            item = stored.clone();
        }
    }
    ctx.broadcast(topic::RESOLVED, json!({ "approval": item }));
    Ok(json!({ "approval": item }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, status: ApprovalStatus, expires_in: i64) -> PendingApproval {
        let now = Utc::now();
        PendingApproval {
            id: id.into(),
            action: "lane.delete".into(),
            params: json!({ "lane_id": 1 }),
            summary: "Delete lane 1".into(),
            lane_id: Some(1),
            requested_by: "repomind".into(),
            created_at: now,
            expires_at: now + chrono::Duration::seconds(expires_in),
            status,
            resolved_at: None,
            result: None,
            error: None,
        }
    }

    #[test]
    fn sweep_expires_only_pending_items_past_their_deadline() {
        let approvals = Approvals::default();
        approvals.lock().extend([
            item("a", ApprovalStatus::Pending, -1),
            item("b", ApprovalStatus::Pending, 600),
            item("c", ApprovalStatus::Running, -1),
        ]);
        let expired = approvals.sweep(Utc::now());
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, "a");
        assert_eq!(approvals.get("a").unwrap().status, ApprovalStatus::Expired);
        assert_eq!(approvals.get("b").unwrap().status, ApprovalStatus::Pending);
        // A running action is never expired out from under itself.
        assert_eq!(approvals.get("c").unwrap().status, ApprovalStatus::Running);
    }

    #[test]
    fn resolved_items_are_dropped_after_retention() {
        let approvals = Approvals::default();
        let mut old = item("old", ApprovalStatus::Rejected, 600);
        old.resolved_at = Some(Utc::now() - chrono::Duration::hours(2));
        let mut recent = item("recent", ApprovalStatus::Approved, 600);
        recent.resolved_at = Some(Utc::now());
        approvals.lock().extend([old, recent]);
        approvals.sweep(Utc::now());
        assert!(approvals.get("old").is_none());
        assert!(approvals.get("recent").is_some());
    }

    #[test]
    fn statuses_serialize_in_snake_case() {
        assert_eq!(
            serde_json::to_value(ApprovalStatus::Pending).unwrap(),
            json!("pending")
        );
        assert_eq!(
            serde_json::to_value(ApprovalStatus::Expired).unwrap(),
            json!("expired")
        );
    }

    #[tokio::test]
    async fn an_expired_approval_is_refused_and_nothing_runs() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let ctx = Ctx::new(store, repomon_core::Config::default(), None);
        let mut stale = item("pa-stale", ApprovalStatus::Pending, -5);
        stale.action = "approval.allow".into();
        stale.params = json!({ "repo": "r", "pattern": "ls" });
        ctx.approvals.lock().push(stale);
        let local = ctx.open_session(crate::conn::ConnKind::Local).await;
        let err = crate::rpc::dispatch(
            &ctx,
            &local,
            "pending_approval.approve",
            Some(json!({ "id": "pa-stale" })),
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("expired"), "{}", err.message);
        assert_eq!(
            ctx.approvals.get("pa-stale").unwrap().status,
            ApprovalStatus::Expired
        );
        // Still refused on a second try, and not listed as waiting.
        let again = crate::rpc::dispatch(
            &ctx,
            &local,
            "pending_approval.approve",
            Some(json!({ "id": "pa-stale" })),
        )
        .await
        .unwrap_err();
        assert!(again.message.contains("expired"), "{}", again.message);
        let listed = list(&ctx, None).unwrap();
        assert!(listed["approvals"].as_array().unwrap().is_empty());
        assert!(
            ctx.store
                .list_approval_rules()
                .await
                .map(|rules| rules.is_empty())
                .unwrap_or(true),
            "the held rule was never written"
        );
    }

    /// A controller's `approval.allow` is held like a delete, and a human can release it.
    #[tokio::test]
    async fn a_controller_rule_change_is_held_until_a_local_client_approves() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let ctx = Ctx::new(store, repomon_core::Config::default(), None);
        let token = ctx
            .store
            .create_controller_credential(None, None, 100, false)
            .await
            .unwrap();
        let controller = ctx.open_session(crate::conn::ConnKind::Local).await;
        crate::roles::identify(
            &ctx,
            &controller,
            Some(json!({ "controller_token": token })),
        )
        .await
        .unwrap();
        let held = crate::rpc::dispatch(
            &ctx,
            &controller,
            "approval.allow",
            Some(json!({ "repo": "r", "pattern": "ls" })),
        )
        .await
        .unwrap();
        assert_eq!(held["held"], true);
        let id = held["pending_approval"]["id"].as_str().unwrap().to_string();
        let err = crate::rpc::dispatch(
            &ctx,
            &controller,
            "pending_approval.approve",
            Some(json!({ "id": id })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, FORBIDDEN);
        let remote = ctx
            .open_session(crate::conn::ConnKind::Remote { device: None })
            .await;
        let err = crate::rpc::dispatch(
            &ctx,
            &remote,
            "pending_approval.approve",
            Some(json!({ "id": id })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, FORBIDDEN);
        assert_eq!(
            ctx.approvals.get(&id).unwrap().status,
            ApprovalStatus::Pending
        );
    }
}
