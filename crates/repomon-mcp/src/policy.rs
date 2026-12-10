//! Guardrails the MCP layer enforces in code, not merely requests in the persona prompt:
//! autonomy, the unattended refusal of merges and deletes, and send dedupe. Configured from the
//! environment by the launcher.
//!
//! Two guardrails moved to the daemon, keyed by the controller's credential so restarting the
//! bridge resets neither: the action cap, and confirmation of destructive actions, which a human
//! now gives in Repomon itself rather than by a token this layer handed to the controller.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The `Lane::role` value marking the repomind home lane. Mirrors the daemon's
/// `repomon_daemon::repomind::CONTROLLER_ROLE`; the two are joined by the wire, not by a shared
/// type, so they are asserted equal in the daemon's tests.
pub const CONTROLLER_ROLE: &str = "controller";

/// How much the orchestrator may do without a human in the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Autonomy {
    /// Observe only: no mutating tools.
    ReadOnly,
    /// May steer existing agents, but proposes lane creation for human confirmation.
    Supervised,
    /// Default: may also create lanes and run goals end-to-end, within the hard caps.
    Autonomous,
}

impl Autonomy {
    pub fn parse(s: &str) -> Autonomy {
        match s.trim().to_lowercase().as_str() {
            "read-only" | "readonly" | "read_only" | "observe" => Autonomy::ReadOnly,
            "supervised" | "suggest" => Autonomy::Supervised,
            _ => Autonomy::Autonomous,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Autonomy::ReadOnly => "read-only",
            Autonomy::Supervised => "supervised",
            Autonomy::Autonomous => "autonomous",
        }
    }
    /// Whether any state-changing tool is permitted at all.
    pub fn allows_mutation(self) -> bool {
        !matches!(self, Autonomy::ReadOnly)
    }
    /// Whether the orchestrator may make structural changes to a repo's lanes itself - create,
    /// merge, or delete one - vs. asking the human first.
    pub fn allows_structural(self) -> bool {
        matches!(self, Autonomy::Autonomous)
    }
}

/// The runtime guardrails: a fixed configuration plus mutable counters.
pub struct Policy {
    pub autonomy: Autonomy,
    /// Set for headless standing/triage runs (`REPOMON_MCP_UNATTENDED=1`): merge_lane and
    /// delete_lane are refused outright regardless of autonomy - an unattended orchestrator
    /// reports and recommends, never lands or destroys work.
    pub unattended: bool,
    pub max_concurrent_agents: usize,
    last_send: Mutex<HashMap<i64, (String, Instant)>>,
}

impl Policy {
    /// Read configuration from the environment (set by the launcher), with safe defaults.
    pub fn from_env() -> Policy {
        let autonomy = std::env::var("REPOMON_MCP_AUTONOMY")
            .map(|s| Autonomy::parse(&s))
            .unwrap_or(Autonomy::Autonomous);
        let max_concurrent_agents = env_usize("REPOMON_MCP_MAX_AGENTS", 4);
        let unattended = std::env::var("REPOMON_MCP_UNATTENDED")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
            .unwrap_or(false);
        Policy {
            autonomy,
            unattended,
            max_concurrent_agents,
            last_send: Mutex::new(HashMap::new()),
        }
    }

    /// Gate a mutating action: refuse in read-only mode. The action cap is the daemon's, held
    /// per controller credential, so its refusal arrives as the daemon call's error.
    pub fn check_mutation(&self) -> Result<(), String> {
        if !self.autonomy.allows_mutation() {
            return Err("autonomy is read-only: this tool only observes. \
                 Report what you see and let the human decide."
                .into());
        }
        Ok(())
    }

    /// Rejects destructive controller-lane operations at every autonomy level before confirmation
    /// because that lane holds fleet memory.
    pub fn refuse_controller_lane(&self, role: Option<&str>, verb: &str) -> Result<(), String> {
        if role == Some(CONTROLLER_ROLE) {
            return Err(format!(
                "that is the controller lane (repomind's own home repo): {verb} it is never \
                 allowed. It holds the fleet's memory and the lane you are running in. If the \
                 human wants it gone, they remove it themselves outside the fleet tools."
            ));
        }
        Ok(())
    }

    /// Suppress an identical `send_to_agent` to the same lane within a short window - the
    /// cheapest defense against an infinite re-prompt / handoff loop.
    pub fn check_send_dedupe(&self, lane: i64, text: &str) -> Result<(), String> {
        let mut m = self
            .last_send
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((prev, when)) = m.get(&lane) {
            if prev == text && when.elapsed() < Duration::from_secs(15) {
                return Err("duplicate message suppressed (identical text to this lane within 15s). \
                     Don't resend: use wait_for_change to let it work, or read_agent to see where it's stuck."
                    .into());
            }
        }
        m.insert(lane, (text.to_string(), Instant::now()));
        Ok(())
    }
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(autonomy: Autonomy) -> Policy {
        Policy {
            autonomy,
            unattended: false,
            max_concurrent_agents: 4,
            last_send: Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn autonomy_parsing() {
        assert_eq!(Autonomy::parse("read-only"), Autonomy::ReadOnly);
        assert_eq!(Autonomy::parse("supervised"), Autonomy::Supervised);
        assert_eq!(Autonomy::parse("autonomous"), Autonomy::Autonomous);
        assert_eq!(Autonomy::parse("anything-else"), Autonomy::Autonomous);
        assert!(Autonomy::Autonomous.allows_structural());
        assert!(!Autonomy::Supervised.allows_structural());
        assert!(!Autonomy::ReadOnly.allows_mutation());
    }

    #[test]
    fn unattended_flag_defaults_off_in_test_policies() {
        assert!(!policy(Autonomy::Autonomous).unattended);
    }

    #[test]
    fn read_only_refuses_mutations() {
        assert!(policy(Autonomy::ReadOnly).check_mutation().is_err());
    }

    /// All structural operations must share the same autonomy gate.
    #[test]
    fn structural_gate_covers_create_merge_and_delete_lane() {
        assert!(!Autonomy::ReadOnly.allows_structural());
        assert!(!Autonomy::Supervised.allows_structural());
        assert!(Autonomy::Autonomous.allows_structural());
    }

    /// The controller lane is repomind's own home. Deleting or merging it would destroy the
    /// fleet's memory, so both are refused outright - before the two-phase confirm, and at every
    /// autonomy level.
    #[test]
    fn controller_lane_refuses_destructive_actions_outright() {
        let p = policy(Autonomy::Autonomous);
        let err = p
            .refuse_controller_lane(Some("controller"), "deleting")
            .unwrap_err();
        assert!(err.contains("controller lane"), "unexpected message: {err}");
        assert!(err.contains("deleting"), "unexpected message: {err}");
        assert!(
            p.refuse_controller_lane(Some("controller"), "merging")
                .is_err()
        );
    }

    #[test]
    fn an_ordinary_lane_is_not_refused() {
        let p = policy(Autonomy::Autonomous);
        assert!(p.refuse_controller_lane(None, "deleting").is_ok());
        assert!(p.refuse_controller_lane(Some("worker"), "merging").is_ok());
    }

    #[test]
    fn duplicate_sends_are_suppressed() {
        let p = policy(Autonomy::Autonomous);
        assert!(p.check_send_dedupe(1, "go").is_ok());
        assert!(p.check_send_dedupe(1, "go").is_err());
        assert!(p.check_send_dedupe(1, "different").is_ok());
        assert!(p.check_send_dedupe(2, "go").is_ok());
    }
}
