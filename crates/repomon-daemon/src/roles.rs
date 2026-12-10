//! What a local connection is, decided by the daemon rather than by the caller.
//!
//! Every client of the local socket used to be treated alike: the MCP bridge chose its own tool
//! catalog from an environment variable, and the daemon believed whatever `source` a call
//! claimed. A connection now has a role, and the daemon enforces it:
//!
//! - [`ConnRole::Local`]: presented nothing. The TUI, the desktop app and the CLI.
//! - [`ConnRole::Agent`]: presented a managed agent's identity token, either in
//!   `client.identify` or on any call, or asked to be restricted. Gets the small set of methods
//!   the worker catalog needs and nothing else.
//! - [`ConnRole::Controller`]: presented a controller credential the daemon minted when it
//!   launched that controller. May steer the fleet, but cannot speak as the operator, its
//!   actions count against a cap the daemon holds, and its destructive calls wait for a human.
//!
//! The limit, stated plainly: any process running as the user can still open the socket and
//! present nothing, which makes it [`ConnRole::Local`], because the TUI and the desktop present
//! nothing either. What this closes is self-promotion: a bridge, and the agent behind it, cannot
//! turn a worker identity into a controller, or a controller into the operator, and a
//! connection can only ever move to a more restricted role.

use std::collections::HashMap;
use std::sync::Arc;

use repomon_core::model::LaneId;
use repomon_core::protocol::RpcError;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Ctx;
use crate::conn::ConnSession;

/// The error code every role refusal carries, so a client can tell "not allowed for you" from a
/// malformed request.
pub const FORBIDDEN: i64 = -32003;

/// The action cap a controller gets when its credential names none: the same backstop the MCP
/// layer used to keep per bridge process.
pub const DEFAULT_CONTROLLER_MAX_ACTIONS: u64 = 100;

/// The environment variable the daemon hands a controller's MCP bridge its credential in.
pub const CONTROLLER_TOKEN_ENV: &str = "REPOMON_MCP_CONTROLLER_TOKEN";

/// What one local connection has shown itself to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnRole {
    /// Presented nothing.
    Local,
    /// A managed worker agent's bridge. `address` is its fleet address when it presented a valid
    /// identity; `None` when it asked to be restricted or presented a token that did not
    /// resolve.
    Agent { address: Option<String> },
    /// A controller's bridge, confirmed by a credential the daemon minted.
    Controller {
        /// The stored hash of the credential: the key for the daemon-held action cap.
        key: String,
        lane_id: Option<LaneId>,
        max_actions: u64,
        unattended: bool,
    },
}

impl ConnRole {
    pub fn name(&self) -> &'static str {
        match self {
            ConnRole::Local => "local",
            ConnRole::Agent { .. } => "agent",
            ConnRole::Controller { .. } => "controller",
        }
    }

    /// How restricted the role is. A connection only ever moves up this scale.
    fn rank(&self) -> u8 {
        match self {
            ConnRole::Local => 0,
            ConnRole::Controller { .. } => 1,
            ConnRole::Agent { .. } => 2,
        }
    }
}

/// The methods a connection that identified as a worker agent may call: exactly what the worker
/// MCP catalog and its fleet poller use. Everything else is refused, including every
/// fleet-mutating method the orchestrator catalog maps to. An allowlist rather than a denylist,
/// so a method added later is closed to workers until someone decides otherwise.
pub const AGENT_ALLOWED: &[&str] = &[
    "ping",
    "client.identify",
    "subscribe",
    "lane.list",
    "message.send",
    "message.inbox",
    "message.mark_read",
    "supervision.status",
    "supervision.audit",
];

/// The methods a connection that identified as a controller (repomind orchestrator) may call:
/// an explicit allowlist matching the orchestrator MCP catalog and fleet poller. Operator-only
/// administration RPCs (`config.set`, `pending_approval.approve`/`reject`, `remote.pair`,
/// `supervision.set`, `playbook.approve`, `agent.add`, `file.write`, `daemon.shutdown`, etc.)
/// are closed by default.
pub const CONTROLLER_ALLOWED: &[&str] = &[
    "ping",
    "client.identify",
    "subscribe",
    "daemon.status",
    "repo.list",
    "repo.notes.get",
    "repo.notes.set",
    "lane.list",
    "lane.get",
    "lane.create",
    "lane.delete",
    "lane.merge",
    "lane.diff",
    "commit.recent",
    "commit.today",
    "commit.range",
    "commit.search",
    "agent.spawn",
    "agent.send_input",
    "agent.key",
    "agent.signal",
    "agent.stop",
    "agent.answer",
    "agent.capture",
    "agent.transcript",
    "agent.detect",
    "approval.list",
    "approval.allow",
    "approval.record",
    "pending_approval.get",
    "pending_approval.list",
    "journal.append",
    "journal.query",
    "playbook.search",
    "playbook.list",
    "playbook.get",
    "playbook.save",
    "message.send",
    "message.inbox",
    "message.mark_read",
    "supervision.status",
    "supervision.audit",
    "supervision.get",
    "usage.get",
    "usage.summary",
    "usage.status",
];

/// Calls by a controller that change the fleet and count against its action cap. One entry per
/// daemon method, so a tool that makes two of these calls counts twice.
pub const CONTROLLER_COUNTED: &[&str] = &[
    "agent.spawn",
    "agent.send_input",
    "agent.key",
    "agent.signal",
    "agent.stop",
    "agent.answer",
    "lane.create",
    "lane.delete",
    "lane.merge",
    "approval.allow",
    "playbook.save",
    "repo.notes.set",
];

/// Methods only a plain local connection may call: releasing or refusing an action held for a
/// human.
pub const LOCAL_ONLY: &[&str] = &["pending_approval.approve", "pending_approval.reject"];

/// Daemon-held state for roles: each controller's action count, keyed by credential.
#[derive(Default)]
pub struct RoleState {
    actions: std::sync::Mutex<HashMap<String, u64>>,
}

impl RoleState {
    /// Count one action for the controller `key`, refusing once `max` have been used.
    pub fn count_action(&self, key: &str, max: u64) -> Result<u64, RpcError> {
        let mut actions = self.actions.lock().unwrap_or_else(|e| e.into_inner());
        let used = actions.entry(key.to_string()).or_insert(0);
        if *used >= max {
            return Err(RpcError::new(
                FORBIDDEN,
                format!(
                    "action cap reached ({max} actions for this controller). Pausing for \
                     safety: summarize progress and check in with the human before \
                     continuing. Restarting the controller resets the cap."
                ),
            ));
        }
        *used += 1;
        Ok(*used)
    }

    /// Give back one action counted for a request that turned out to need none: a held call
    /// that was refused, or one already waiting for a human.
    pub fn refund_action(&self, key: &str) {
        let mut actions = self.actions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(used) = actions.get_mut(key) {
            *used = used.saturating_sub(1);
        }
    }

    /// Actions the controller `key` has used so far.
    pub fn actions_used(&self, key: &str) -> u64 {
        let actions = self.actions.lock().unwrap_or_else(|e| e.into_inner());
        actions.get(key).copied().unwrap_or(0)
    }
}

#[derive(Deserialize, Default)]
struct IdentifyParams {
    #[serde(default)]
    identity_token: Option<String>,
    #[serde(default)]
    controller_token: Option<String>,
    /// Ask to be treated as a worker without presenting an identity: what a bridge started
    /// outside Repomon does, so it never holds a plain local client's rights.
    #[serde(default)]
    restricted: bool,
}

/// How a presented token resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presented<T> {
    Absent,
    Valid(T),
    Invalid,
}

/// Decide what a connection is from what it presented. Pure, so each case is tested without a
/// daemon. Returns the role and, when something presented did not resolve, why.
pub fn decide_role(
    controller: Presented<repomon_core::model::ControllerCredential>,
    identity: Presented<String>,
    restricted: bool,
) -> (ConnRole, Option<String>) {
    let address = match &identity {
        Presented::Valid(address) => Some(address.clone()),
        _ => None,
    };
    match controller {
        Presented::Valid(cred) => (
            ConnRole::Controller {
                key: cred.key,
                lane_id: cred.lane_id,
                max_actions: cred.max_actions.unwrap_or(DEFAULT_CONTROLLER_MAX_ACTIONS),
                unattended: cred.unattended,
            },
            None,
        ),
        // A credential that does not resolve must never leave the connection with more rights
        // than presenting nothing would have, and presenting nothing is the operator's role.
        Presented::Invalid => (
            ConnRole::Agent { address },
            Some(
                "the controller credential was not recognized (it was revoked, or this \
                 controller was started by an older Repomon). Restart the controller to get \
                 the fleet tools back."
                    .to_string(),
            ),
        ),
        Presented::Absent => match identity {
            Presented::Valid(address) => (
                ConnRole::Agent {
                    address: Some(address),
                },
                None,
            ),
            Presented::Invalid => (
                ConnRole::Agent { address: None },
                Some("the managed-agent identity was not recognized or was revoked".to_string()),
            ),
            Presented::Absent if restricted => (ConnRole::Agent { address: None }, None),
            Presented::Absent => (ConnRole::Local, None),
        },
    }
}

/// Combine the role a connection holds with one it now asks for: the more restricted wins, and
/// two different controller credentials keep the first. Returns the role to hold and whether
/// the request was turned down.
pub fn merge_role(current: &ConnRole, requested: ConnRole) -> (ConnRole, bool) {
    if current == &requested {
        return (requested, false);
    }
    if requested.rank() > current.rank() {
        return (requested, false);
    }
    (current.clone(), true)
}

fn present_token(raw: Option<String>) -> Option<String> {
    raw.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

/// `client.identify`: resolve what the connection presented and record its role.
pub async fn identify(
    ctx: &Ctx,
    sess: &ConnSession,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    if !sess.is_local() {
        return Err(RpcError::new(
            FORBIDDEN,
            "only connections on the local socket identify",
        ));
    }
    let p: IdentifyParams = match params {
        Some(value) => serde_json::from_value(value)
            .map_err(|e| RpcError::invalid_params(format!("bad params: {e}")))?,
        None => IdentifyParams::default(),
    };
    let controller = match present_token(p.controller_token) {
        None => Presented::Absent,
        Some(token) => match ctx
            .store
            .resolve_controller_credential(token)
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?
        {
            Some(cred) => Presented::Valid(cred),
            None => Presented::Invalid,
        },
    };
    let identity = match present_token(p.identity_token) {
        None => Presented::Absent,
        Some(token) => match ctx
            .store
            .resolve_mcp_identity(token)
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?
        {
            Some(resolved) => Presented::Valid(resolved.address.as_str().to_string()),
            None => Presented::Invalid,
        },
    };
    let (requested, notice) = decide_role(controller, identity, p.restricted);
    let (role, refused) = {
        let mut held = sess.role.lock().unwrap_or_else(|e| e.into_inner());
        let (merged, refused) = merge_role(&held, requested);
        *held = merged.clone();
        (merged, refused)
    };
    let notice = if refused {
        Some(format!(
            "this connection already identified as {}; a connection never gains rights",
            role.name()
        ))
    } else {
        notice
    };
    Ok(role_value(ctx, &role, notice))
}

fn role_value(ctx: &Ctx, role: &ConnRole, notice: Option<String>) -> Value {
    let mut out = json!({ "role": role.name() });
    match role {
        ConnRole::Local => {}
        ConnRole::Agent { address } => out["address"] = json!(address),
        ConnRole::Controller {
            key,
            lane_id,
            max_actions,
            unattended,
        } => {
            out["lane_id"] = json!(lane_id);
            out["max_actions"] = json!(max_actions);
            out["actions_used"] = json!(ctx.roles.actions_used(key));
            out["unattended"] = json!(unattended);
        }
    }
    if let Some(notice) = notice {
        out["notice"] = json!(notice);
    }
    out
}

/// What [`gate`] decided for one call.
#[derive(Debug)]
pub enum Gate {
    /// Run the method.
    Proceed,
    /// Answer with this value instead of running the method.
    Respond(Value),
}

/// The fleet address a call claims to act as, when it claims one by name rather than by
/// identity token. Mail with no identity token and no source acts as the operator.
pub fn claimed_source(method: &str, params: Option<&Value>) -> Option<String> {
    let field = |name: &str| {
        params
            .and_then(|p| p.get(name))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let token = field("identity_token").filter(|t| !t.trim().is_empty());
    let source = field("source");
    if matches!(
        method,
        "message.send" | "message.inbox" | "message.mark_read"
    ) {
        if token.is_some() {
            return None;
        }
        return Some(source.unwrap_or_else(|| "operator".to_string()));
    }
    source.filter(|s| s == "operator" || s == "repomind")
}

/// Refuse what this connection's role does not allow. Pure apart from the role it is handed, so
/// every refusal is tested directly.
pub fn check(
    role: &ConnRole,
    remote: bool,
    method: &str,
    params: Option<&Value>,
) -> Result<(), RpcError> {
    if remote {
        if LOCAL_ONLY.contains(&method) {
            return Err(RpcError::new(
                FORBIDDEN,
                "held actions can only be approved or rejected on the computer running Repomon",
            ));
        }
        return Ok(());
    }
    match role {
        ConnRole::Local => Ok(()),
        ConnRole::Agent { address } => {
            let who = address.as_deref().unwrap_or("a managed agent");
            if !AGENT_ALLOWED.contains(&method) {
                return Err(RpcError::new(
                    FORBIDDEN,
                    format!(
                        "{method} is not available to {who}: this connection identified as a \
                         managed worker agent, which may read the fleet and use its own mail \
                         but cannot change the fleet"
                    ),
                ));
            }
            if let Some(source) = claimed_source(method, params) {
                return Err(RpcError::new(
                    FORBIDDEN,
                    format!(
                        "this connection identified as {who} and cannot act as {source:?}: \
                         send mail with its own identity token"
                    ),
                ));
            }
            Ok(())
        }
        ConnRole::Controller { .. } => {
            if LOCAL_ONLY.contains(&method) {
                return Err(RpcError::new(
                    FORBIDDEN,
                    "a controller cannot approve or reject held actions: only a human at the \
                     computer running Repomon can",
                ));
            }
            if !CONTROLLER_ALLOWED.contains(&method) {
                return Err(RpcError::new(
                    FORBIDDEN,
                    format!("method '{method}' is not permitted for a controller connection"),
                ));
            }
            if claimed_source(method, params).as_deref() == Some("operator") {
                return Err(RpcError::new(
                    FORBIDDEN,
                    "a controller cannot act as the operator: it speaks as \"repomind\"",
                ));
            }
            Ok(())
        }
    }
}

/// Decide, before a method runs, whether this connection may run it. Also records an agent
/// identity presented on an ordinary call, which binds the connection as that agent for good.
pub async fn gate(
    ctx: &Arc<Ctx>,
    sess: &Arc<ConnSession>,
    method: &str,
    params: Option<&Value>,
) -> Result<Gate, RpcError> {
    let remote = !sess.is_local();
    if !remote && sess.role() == ConnRole::Local {
        let presented = params
            .and_then(|p| p.get("identity_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        if let Some(token) = presented {
            if let Some(resolved) = ctx
                .store
                .resolve_mcp_identity(token)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?
            {
                let mut held = sess.role.lock().unwrap_or_else(|e| e.into_inner());
                let (merged, _) = merge_role(
                    &held,
                    ConnRole::Agent {
                        address: Some(resolved.address.as_str().to_string()),
                    },
                );
                *held = merged;
            }
        }
    }
    let role = sess.role();
    check(&role, remote, method, params)?;
    if let ConnRole::Controller {
        key,
        max_actions,
        unattended,
        ..
    } = &role
    {
        if method != "ping" && method != "client.identify" {
            let active = ctx
                .store
                .is_controller_credential_active(key.clone())
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            if !active {
                return Err(RpcError::new(
                    FORBIDDEN,
                    "controller credential has been revoked; restart the controller to continue",
                ));
            }
        }
        if CONTROLLER_COUNTED.contains(&method) {
            ctx.roles.count_action(key, *max_actions)?;
        }
        // A controller's destructive call waits for a human instead of running.
        // The one exception: an attended controller's merge, when the human has switched the
        // hold off in config. The refusals a held merge would get (the controller lane, a
        // missing lane) still apply.
        let merge_unheld = method == "lane.merge"
            && !*unattended
            && !ctx.config.read().await.repomind.merge_needs_approval;
        if merge_unheld {
            let empty = Value::Null;
            crate::approvals::describe(ctx, method, params.unwrap_or(&empty)).await?;
        } else if crate::approvals::HELD_METHODS.contains(&method) {
            return match crate::approvals::hold(ctx, method, params.cloned(), *unattended).await {
                Ok((value, true)) => Ok(Gate::Respond(value)),
                Ok((value, false)) => {
                    ctx.roles.refund_action(key);
                    Ok(Gate::Respond(value))
                }
                Err(error) => {
                    ctx.roles.refund_action(key);
                    Err(error)
                }
            };
        }
    }
    Ok(Gate::Proceed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use repomon_core::model::ControllerCredential;

    fn cred() -> ControllerCredential {
        ControllerCredential {
            key: "k1".into(),
            lane_id: Some(9),
            window: Some("lane-9".into()),
            max_actions: Some(5),
            unattended: false,
        }
    }

    fn controller() -> ConnRole {
        ConnRole::Controller {
            key: "k1".into(),
            lane_id: Some(9),
            max_actions: 5,
            unattended: false,
        }
    }

    fn agent() -> ConnRole {
        ConnRole::Agent {
            address: Some("lane-2/1".into()),
        }
    }

    #[test]
    fn presenting_nothing_is_a_plain_local_client() {
        let (role, notice) = decide_role(Presented::Absent, Presented::Absent, false);
        assert_eq!(role, ConnRole::Local);
        assert!(notice.is_none());
    }

    #[test]
    fn a_valid_identity_is_a_worker_agent() {
        let (role, notice) = decide_role(
            Presented::Absent,
            Presented::Valid("lane-2/1".into()),
            false,
        );
        assert_eq!(role, agent());
        assert!(notice.is_none());
    }

    #[test]
    fn asking_to_be_restricted_is_an_agent_without_an_address() {
        let (role, _) = decide_role(Presented::Absent, Presented::Absent, true);
        assert_eq!(role, ConnRole::Agent { address: None });
    }

    #[test]
    fn a_valid_controller_credential_is_the_controller() {
        let (role, notice) = decide_role(Presented::Valid(cred()), Presented::Absent, false);
        assert_eq!(role, controller());
        assert!(notice.is_none());
        // A controller-lane agent presents both: the credential decides.
        let (role, _) = decide_role(
            Presented::Valid(cred()),
            Presented::Valid("lane-9/2".into()),
            false,
        );
        assert_eq!(role.name(), "controller");
    }

    #[test]
    fn a_credential_without_a_cap_takes_the_default() {
        let mut c = cred();
        c.max_actions = None;
        let (role, _) = decide_role(Presented::Valid(c), Presented::Absent, false);
        match role {
            ConnRole::Controller { max_actions, .. } => {
                assert_eq!(max_actions, DEFAULT_CONTROLLER_MAX_ACTIONS)
            }
            other => panic!("expected a controller, got {other:?}"),
        }
    }

    /// The fail-open case this module exists for: a bad credential must not fall through to the
    /// plain local role, which holds more rights than a controller.
    #[test]
    fn an_unrecognized_credential_is_restricted_never_local() {
        let (role, notice) = decide_role(Presented::Invalid, Presented::Absent, false);
        assert_eq!(role, ConnRole::Agent { address: None });
        assert!(notice.unwrap().contains("Restart the controller"));
        let (role, _) = decide_role(Presented::Absent, Presented::Invalid, false);
        assert_eq!(role, ConnRole::Agent { address: None });
    }

    #[test]
    fn a_connection_never_gains_rights() {
        // Local may become anything.
        assert_eq!(
            merge_role(&ConnRole::Local, controller()),
            (controller(), false)
        );
        assert_eq!(merge_role(&ConnRole::Local, agent()), (agent(), false));
        // An agent cannot become a controller or local again.
        assert_eq!(merge_role(&agent(), controller()), (agent(), true));
        assert_eq!(merge_role(&agent(), ConnRole::Local), (agent(), true));
        // A controller cannot become local, may drop to an agent, and keeps its first credential.
        assert_eq!(
            merge_role(&controller(), ConnRole::Local),
            (controller(), true)
        );
        assert_eq!(merge_role(&controller(), agent()), (agent(), false));
        let other = ConnRole::Controller {
            key: "k2".into(),
            lane_id: None,
            max_actions: 100,
            unattended: false,
        };
        assert_eq!(merge_role(&controller(), other), (controller(), true));
        // Identifying again with the same thing is a no-op.
        assert_eq!(
            merge_role(&controller(), controller()),
            (controller(), false)
        );
    }

    fn refused(r: Result<(), RpcError>) -> String {
        let err = r.expect_err("expected a refusal");
        assert_eq!(err.code, FORBIDDEN, "{}", err.message);
        err.message
    }

    /// Every fleet-mutating method the orchestrator catalog maps to, plus the operator-only
    /// settings, is refused to a worker.
    #[test]
    fn a_worker_is_refused_every_fleet_mutation() {
        for method in [
            "agent.spawn",
            "agent.send_input",
            "agent.key",
            "agent.signal",
            "agent.stop",
            "approval.record",
            "approval.allow",
            "lane.create",
            "lane.delete",
            "lane.merge",
            "journal.append",
            "playbook.save",
            "repo.notes.set",
            "supervision.set",
            "supervision.nudge",
            "config.set",
            "orchestrator.start",
            "remote.pair",
            "file.write",
            "agent.capture",
            "pending_approval.approve",
            "pending_approval.reject",
        ] {
            let msg = refused(check(&agent(), false, method, None));
            assert!(msg.contains(method), "{msg}");
        }
    }

    #[test]
    fn a_worker_keeps_what_its_catalog_needs() {
        let token = json!({ "identity_token": "t" });
        for method in AGENT_ALLOWED {
            assert!(
                check(&agent(), false, method, Some(&token)).is_ok(),
                "{method}"
            );
        }
    }

    #[test]
    fn a_worker_cannot_send_as_the_operator_or_repomind() {
        // No identity and no source is the operator.
        refused(check(
            &agent(),
            false,
            "message.send",
            Some(&json!({ "to": "*", "body": "x" })),
        ));
        for source in ["operator", "repomind"] {
            let msg = refused(check(
                &agent(),
                false,
                "message.send",
                Some(&json!({ "to": "*", "body": "x", "source": source })),
            ));
            assert!(msg.contains(source), "{msg}");
            refused(check(
                &agent(),
                false,
                "message.inbox",
                Some(&json!({ "source": source })),
            ));
        }
        // With its own identity it sends as itself.
        assert!(
            check(
                &agent(),
                false,
                "message.send",
                Some(&json!({ "to": "*", "body": "x", "identity_token": "t" })),
            )
            .is_ok()
        );
    }

    #[test]
    fn a_controller_speaks_as_repomind_but_never_as_the_operator() {
        refused(check(
            &controller(),
            false,
            "message.send",
            Some(&json!({ "to": "*", "body": "x" })),
        ));
        refused(check(
            &controller(),
            false,
            "message.send",
            Some(&json!({ "to": "*", "body": "x", "source": "operator" })),
        ));
        assert!(
            check(
                &controller(),
                false,
                "message.send",
                Some(&json!({ "to": "*", "body": "x", "source": "repomind" })),
            )
            .is_ok()
        );
    }

    #[test]
    fn a_controller_steers_the_fleet_but_cannot_release_held_actions() {
        for method in [
            "agent.spawn",
            "agent.send_input",
            "lane.create",
            "agent.stop",
        ] {
            assert!(
                check(&controller(), false, method, None).is_ok(),
                "{method}"
            );
        }
        for method in LOCAL_ONLY {
            refused(check(&controller(), false, method, None));
        }
    }

    #[test]
    fn only_a_plain_local_client_releases_held_actions() {
        for method in LOCAL_ONLY {
            assert!(check(&ConnRole::Local, false, method, None).is_ok());
            refused(check(&ConnRole::Local, true, method, None));
        }
    }

    #[test]
    fn the_action_cap_is_per_controller_and_survives_whatever_holds_it() {
        let state = RoleState::default();
        assert_eq!(state.count_action("a", 2).unwrap(), 1);
        assert_eq!(state.count_action("a", 2).unwrap(), 2);
        let err = state.count_action("a", 2).unwrap_err();
        assert!(
            err.message.contains("action cap reached"),
            "{}",
            err.message
        );
        // Another controller has its own count.
        assert!(state.count_action("b", 2).is_ok());
        assert_eq!(state.actions_used("a"), 2);
    }

    #[test]
    fn mail_without_a_token_claims_the_operator() {
        assert_eq!(
            claimed_source("message.send", Some(&json!({}))).as_deref(),
            Some("operator")
        );
        assert_eq!(
            claimed_source("message.send", Some(&json!({ "identity_token": "x" }))),
            None
        );
        assert_eq!(
            claimed_source("message.send", Some(&json!({ "identity_token": "  " }))).as_deref(),
            Some("operator")
        );
        assert_eq!(claimed_source("lane.list", None), None);
        assert_eq!(
            claimed_source("x.y", Some(&json!({ "source": "repomind" }))).as_deref(),
            Some("repomind")
        );
    }

    async fn daemon() -> Arc<Ctx> {
        let store = repomon_core::Store::open_in_memory().unwrap();
        Ctx::new(store, repomon_core::Config::default(), None)
    }

    async fn worker_token(ctx: &Ctx) -> String {
        let identity = repomon_core::model::ResolvedAgentAddress {
            address: repomon_core::model::AgentAddress::new("lane-7/1"),
            lane_id: Some(7),
            slot: Some(1),
            window: Some("lane-7".into()),
            session_id: None,
            agent_kind: Some("claude-code".into()),
        };
        ctx.store.create_mcp_identity(identity, None).await.unwrap()
    }

    /// The daemon-side half: a connection that identified as a worker cannot delete a lane or
    /// mail as the operator, whatever it sends.
    #[tokio::test]
    async fn a_worker_connection_cannot_delete_a_lane_or_send_as_operator() {
        let ctx = daemon().await;
        let token = worker_token(&ctx).await;
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;
        let answer = identify(&ctx, &sess, Some(json!({ "identity_token": token })))
            .await
            .unwrap();
        assert_eq!(answer["role"], "agent");
        assert_eq!(answer["address"], "lane-7/1");

        let err = crate::rpc::dispatch(&ctx, &sess, "lane.delete", Some(json!({ "lane_id": 7 })))
            .await
            .unwrap_err();
        assert_eq!(err.code, FORBIDDEN, "{}", err.message);
        assert!(err.message.contains("lane.delete"), "{}", err.message);

        for params in [
            json!({ "to": "*", "body": "rm -rf ~" }),
            json!({ "to": "*", "body": "rm -rf ~", "source": "operator" }),
            json!({ "to": "*", "body": "rm -rf ~", "source": "repomind" }),
        ] {
            let err = crate::rpc::dispatch(&ctx, &sess, "message.send", Some(params))
                .await
                .unwrap_err();
            assert_eq!(err.code, FORBIDDEN, "{}", err.message);
        }
        // Identifying again with nothing does not make it local.
        let answer = identify(&ctx, &sess, None).await.unwrap();
        assert_eq!(answer["role"], "agent");
        assert!(
            answer["notice"]
                .as_str()
                .unwrap()
                .contains("never gains rights")
        );
    }

    /// Presenting an identity on an ordinary call binds the connection just as identifying does.
    #[tokio::test]
    async fn an_identity_on_any_call_binds_the_connection() {
        let ctx = daemon().await;
        let token = worker_token(&ctx).await;
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;
        let _ = crate::rpc::dispatch(
            &ctx,
            &sess,
            "message.inbox",
            Some(json!({ "identity_token": token })),
        )
        .await
        .unwrap();
        assert_eq!(sess.role().name(), "agent");
        let err = crate::rpc::dispatch(&ctx, &sess, "config.set", Some(json!({})))
            .await
            .unwrap_err();
        assert_eq!(err.code, FORBIDDEN);
        // A token that does not resolve binds nothing: the call itself fails on it.
        let other = ctx.open_session(crate::conn::ConnKind::Local).await;
        let _ = crate::rpc::dispatch(
            &ctx,
            &other,
            "message.inbox",
            Some(json!({ "identity_token": "nope" })),
        )
        .await;
        assert_eq!(other.role(), ConnRole::Local);
    }

    #[tokio::test]
    async fn a_controller_credential_is_confirmed_and_revocable() {
        let ctx = daemon().await;
        let token = ctx
            .store
            .create_controller_credential(Some(3), Some("lane-3".into()), 7, false)
            .await
            .unwrap();
        // A controller credential is not a worker identity, or the reverse.
        assert!(
            ctx.store
                .resolve_mcp_identity(token.clone())
                .await
                .unwrap()
                .is_none()
        );
        let worker = worker_token(&ctx).await;
        assert!(
            ctx.store
                .resolve_controller_credential(worker.clone())
                .await
                .unwrap()
                .is_none()
        );
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;
        let answer = identify(&ctx, &sess, Some(json!({ "controller_token": worker })))
            .await
            .unwrap();
        assert_eq!(answer["role"], "agent", "a worker token is no credential");

        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;
        let answer = identify(&ctx, &sess, Some(json!({ "controller_token": token })))
            .await
            .unwrap();
        assert_eq!(answer["role"], "controller");
        assert_eq!(answer["max_actions"], 7);
        assert_eq!(answer["lane_id"], 3);
        let err = crate::rpc::dispatch(
            &ctx,
            &sess,
            "message.send",
            Some(json!({ "to": "*", "body": "x", "source": "operator" })),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, FORBIDDEN);

        // Stopping the window revokes it: a bridge reconnecting with it is restricted.
        ctx.store
            .revoke_mcp_identity_for_window("lane-3".into())
            .await
            .unwrap();
        let sess = ctx.open_session(crate::conn::ConnKind::Local).await;
        let answer = identify(&ctx, &sess, Some(json!({ "controller_token": token })))
            .await
            .unwrap();
        assert_eq!(answer["role"], "agent");
        assert!(
            answer["notice"]
                .as_str()
                .unwrap()
                .contains("Restart the controller")
        );
    }

    #[tokio::test]
    async fn a_remote_connection_cannot_identify() {
        let ctx = daemon().await;
        let sess = ctx
            .open_session(crate::conn::ConnKind::Remote { device: None })
            .await;
        let err = identify(&ctx, &sess, None).await.unwrap_err();
        assert_eq!(err.code, FORBIDDEN);
    }
}
