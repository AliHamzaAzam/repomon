//! Maps compact orchestrator tools to daemon RPCs, enforcing autonomy, capacity, and deduplication
//! policy in code.

use chrono::Utc;
use repomon_core::agent::approval;
use repomon_core::agent::text::strip_ansi;
use repomon_core::client::DaemonClient;
use repomon_core::model::{AgentChoice, AgentSession, Lane, Repo, TranscriptItem};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

use crate::fleet::{self, Attention, Fleet, LaneDigest};
use crate::mcp::{ToolDef, ToolHandler, ToolResult};
use crate::policy::Policy;

pub struct Server {
    client: DaemonClient,
    fleet: Fleet,
    policy: Policy,
    /// Opaque per-process marker on every journal entry; `session_start` rows carrying it
    /// delimit sessions for the cold-start recap.
    session: String,
    /// Appends the `session_start` journal row exactly once, lazily (first journaled action or
    /// first `fleet_status`, whichever comes first).
    session_started: tokio::sync::OnceCell<()>,
    /// The `since_you_last_looked` recap rides only the FIRST `fleet_status` of the process.
    recap_shown: std::sync::atomic::AtomicBool,
}

impl Server {
    pub fn new(client: DaemonClient, fleet: Fleet, policy: Policy) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Server {
            client,
            fleet,
            policy,
            session: format!("{}-{nanos}", std::process::id()),
            session_started: tokio::sync::OnceCell::new(),
            recap_shown: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// Mutating tools whose calls (and failures) land in the orchestration journal. Reads are
/// deliberately not journaled - the journal answers "what did repomind DO", not "what did it
/// look at".
fn journaled_tool(name: &str) -> bool {
    matches!(
        name,
        "message_send"
            | "spawn_agent"
            | "send_to_agent"
            | "approve_agent"
            | "interrupt_agent"
            | "stop_agent"
            | "create_lane"
            | "delete_lane"
            | "merge_lane"
            | "repo_notes_write"
            | "playbook_save"
            | "approval_allow"
    )
}

#[async_trait::async_trait]
impl ToolHandler for Server {
    fn tools(&self) -> Vec<ToolDef> {
        tool_catalog()
    }

    async fn call(&self, name: &str, args: Value) -> ToolResult {
        // Journal mutating tools centrally so coverage can't drift as handlers evolve. The args
        // clone happens only for journaled tools.
        let journal_args = journaled_tool(name).then(|| args.clone());
        let out = match name {
            "fleet_status" => self.fleet_status(args).await,
            "message_send" => self.message_send(args).await,
            "message_inbox" => self.message_inbox(args).await,
            "message_mark_read" => self.message_mark_read(args).await,
            "read_agent" => self.read_agent(args).await,
            "spawn_agent" => self.spawn_agent(args).await,
            "send_to_agent" => self.send_to_agent(args).await,
            "approve_agent" => self.approve_agent(args).await,
            "interrupt_agent" => self.interrupt_agent(args).await,
            "stop_agent" => self.stop_agent(args).await,
            "create_lane" => self.create_lane(args).await,
            "delete_lane" => self.delete_lane(args).await,
            "merge_lane" => self.merge_lane(args).await,
            "lane_diff" => self.lane_diff(args).await,
            "list_repos" => self.list_repos(args).await,
            "wait_for_change" => self.wait_for_change(args).await,
            "repo_notes" => self.repo_notes(args).await,
            "repo_notes_write" => self.repo_notes_write(args).await,
            "fleet_history" => self.fleet_history(args).await,
            "playbook_save" => self.playbook_save(args).await,
            "playbook_search" => self.playbook_search(args).await,
            "approval_allow" => self.approval_allow(args).await,
            "approval_rules" => self.approval_rules(args).await,
            "pending_approval_status" => self.pending_approval_status(args).await,
            other => Err(format!("unknown tool: {other}")),
        };
        if let Some(jargs) = journal_args {
            self.journal(name, &jargs, &out).await;
        }
        match out {
            Ok(v) => ToolResult::ok(v.to_string()),
            Err(e) => ToolResult::error(e),
        }
    }
}

impl Server {
    async fn fleet_status(&self, args: Value) -> Result<Value, String> {
        let a: FleetStatusArgs = parse(args)?;
        let (generation, mut lanes) = self.fleet.current().await;
        if let Some(repo) = &a.repo {
            lanes.retain(|l| &l.repo == repo);
        }
        let counts = tally(&lanes);
        if a.only_attention.unwrap_or(false) {
            lanes.retain(|l| l.attention().needs_you());
        }
        let mut out = json!({ "generation": generation, "counts": counts, "lanes": lanes });
        // Cold-start recap, once per process: what happened since the previous session's start,
        // so the first orient both orients and recaps. Best-effort - a journal hiccup must not
        // fail the status call.
        if !self
            .recap_shown
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            self.ensure_session_started().await;
            if let Ok(res) = self
                .client
                .call(
                    "journal.query",
                    Some(json!({ "since_last_session": true, "limit": 200 })),
                )
                .await
            {
                let entries = res["entries"].as_array().cloned().unwrap_or_default();
                // Exclude session_start markers (incl. this session's own) - they're anchors,
                // not activity.
                let acted: Vec<&Value> = entries
                    .iter()
                    .filter(|e| e["action"] != json!("session_start"))
                    .collect();
                let recent: Vec<Value> = acted
                    .iter()
                    .rev()
                    .take(10)
                    .rev()
                    .map(|e| compact_journal_entry(e))
                    .collect();
                out["since_you_last_looked"] = json!({ "entries": acted.len(), "recent": recent });
            }
        }
        Ok(out)
    }

    async fn message_send(&self, args: Value) -> Result<Value, String> {
        let to = args
            .get("to")
            .filter(|value| value.is_string() || value.is_array())
            .cloned()
            .ok_or_else(|| "missing to".to_string())?;
        let body = args
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing body".to_string())?;
        self.client
            .call(
                "message.send",
                Some(json!({
                    "to": to,
                    "body": body,
                    "reply_to": args.get("reply_to"),
                    "source": "repomind",
                })),
            )
            .await
            .map_err(rpc_err)
    }

    async fn message_inbox(&self, args: Value) -> Result<Value, String> {
        self.client
            .call(
                "message.inbox",
                Some(json!({
                    "unread_only": args.get("unread_only").and_then(Value::as_bool).unwrap_or(false),
                    "limit": args.get("limit"),
                    "before": args.get("before"),
                    "source": "repomind",
                })),
            )
            .await
            .map_err(rpc_err)
    }

    async fn message_mark_read(&self, args: Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing id".to_string())?;
        self.client
            .call(
                "message.mark_read",
                Some(json!({ "id": id, "source": "repomind" })),
            )
            .await
            .map_err(rpc_err)
    }

    async fn read_agent(&self, args: Value) -> Result<Value, String> {
        let a: ReadAgentArgs = parse(args)?;
        let limit = clamp_transcript_limit(a.transcript_limit);
        let max_chars = clamp_max_chars(a.max_chars);
        let lane: Lane = self
            .client
            .call_typed("lane.get", Some(json!({ "lane_id": a.lane_id })))
            .await
            .map_err(rpc_err)?;
        let digest = fleet::project_lane(&lane, Utc::now());
        let primary = fleet::primary_agent(&lane);
        let session_id = primary.and_then(|s| s.session_id.clone());
        let pending_prompt = primary.and_then(|s| s.pending_prompt.clone());

        let transcript: Vec<TranscriptItem> = self
            .client
            .call_typed(
                "agent.transcript",
                Some(json!({ "lane_id": a.lane_id, "limit": limit, "session_id": session_id })),
            )
            .await
            .unwrap_or_default();
        // Truncate each item first, then enforce the total budget by dropping the oldest
        // (transcript items arrive oldest-first) until the remainder fits.
        let truncated: Vec<String> = transcript
            .iter()
            .map(|t| truncate(&t.text, max_chars))
            .collect();
        let lens: Vec<usize> = truncated.iter().map(|s| s.chars().count()).collect();
        let drop = drop_oldest_for_budget(&lens, TRANSCRIPT_BUDGET_CHARS);
        let tail: Vec<Value> = transcript
            .iter()
            .zip(truncated.iter())
            .skip(drop)
            .map(|(t, text)| json!({ "role": t.role, "text": text, "at": t.at }))
            .collect();

        // Capture failure must not discard available transcript and git context when inspecting a
        // crashed window.
        let (pane, pane_error) = if a.include_pane.unwrap_or(false) {
            shape_pane(self.capture_pane(a.lane_id, primary).await)
        } else {
            (None, None)
        };

        Ok(json!({
            "lane_id": a.lane_id,
            "repo": digest.repo,
            "branch": digest.branch,
            "dirty": digest.dirty,
            "ahead": lane.state.ahead,
            "behind": lane.state.behind,
            "upstream": lane.state.upstream,
            "dirty_counts": {
                "staged": lane.state.dirty.staged,
                "unstaged": lane.state.dirty.unstaged,
                "untracked": lane.state.dirty.untracked,
            },
            "agent": digest.agent,
            "pending_prompt": pending_prompt,
            "transcript_tail": tail,
            "pane": pane,
            "pane_error": pane_error,
        }))
    }

    /// Fetch the live terminal pane for `read_agent`'s `include_pane` option. Read-only, so
    /// callers should treat failure as "no pane available", not a reason to fail the response -
    /// see the call site.
    async fn capture_pane(
        &self,
        lane_id: i64,
        primary: Option<&AgentSession>,
    ) -> Result<String, String> {
        let window = target_window(primary, None)?;
        let cap: CaptureResult = self
            .client
            .call_typed(
                "agent.capture",
                Some(json!({ "lane_id": lane_id, "window": window, "lines": 40 })),
            )
            .await
            .map_err(rpc_err)?;
        Ok(last_lines(&strip_ansi(&cap.content), 40, 4000))
    }

    async fn spawn_agent(&self, args: Value) -> Result<Value, String> {
        let a: SpawnAgentArgs = parse(args)?;
        self.policy.check_mutation()?;

        let (_, lanes) = self.fleet.current().await;
        // Count every active managed session, not one per lane: a lane can host several agents at
        // once, and the cap is a hard promise to the user.
        let active: usize = lanes.iter().map(|l| l.active_agents).sum();
        if active >= self.policy.max_concurrent_agents {
            return Err(format!(
                "at the concurrent-agent cap ({} active). Stop or finish an agent before \
                 spawning another, or relaunch with a higher --max-agents.",
                self.policy.max_concurrent_agents
            ));
        }

        // Verb-level duplicate-agent guard: refuse to drop a second agent into a lane that already
        // has a live managed one (a clobber hazard). `force` is honored here only - never forwarded
        // to the daemon, whose agent.spawn intentionally allows the TUI's multi-spawn.
        if !a.force {
            let lane: Lane = self
                .client
                .call_typed("lane.get", Some(json!({ "lane_id": a.lane_id })))
                .await
                .map_err(rpc_err)?;
            if let Some(live) = fleet::live_managed_agent(&lane) {
                let window = live.tmux_window.as_deref().unwrap_or("?");
                return Err(format!(
                    "lane {} already has a live agent (window {window}); spawning another would \
                     put two agents in one worktree. Pass force:true to override, or use \
                     send_to_agent / read_agent to drive the existing one.",
                    a.lane_id
                ));
            }
        }

        let agent = match a.agent {
            Some(name) => {
                self.require_known_agent(&name).await?;
                name
            }
            None => self.default_agent().await,
        };
        let mut res: Value = self
            .client
            .call(
                "agent.spawn",
                Some(json!({
                    "lane_id": a.lane_id,
                    "agent": agent,
                    "task": a.task,
                    "effort": a.effort,
                    "mode": a.mode,
                    "model": a.model,
                })),
            )
            .await
            .map_err(rpc_err)?;
        // Piggyback the repo's notes so the orchestrator can fold them into follow-up
        // instructions without another tool call. Every step is best-effort: the spawn already
        // happened, so a notes failure must not turn this result into an error.
        if let Ok(lane) = self
            .client
            .call_typed::<Lane>("lane.get", Some(json!({ "lane_id": a.lane_id })))
            .await
        {
            if let Some(notes) = self.fetch_repo_notes(lane.repo.id).await {
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("repo_notes".into(), json!(notes));
                }
            }
        }
        Ok(res)
    }

    async fn send_to_agent(&self, args: Value) -> Result<Value, String> {
        let a: SendToAgentArgs = parse(args)?;
        self.policy.check_mutation()?;
        let submit = a.submit.unwrap_or(true);
        self.policy.check_send_dedupe(a.lane_id, &a.text)?;
        // Target the session the orchestrator reasons about (the primary), not the daemon's default
        // first window - they differ in a multi-agent lane.
        let lane: Lane = self
            .client
            .call_typed("lane.get", Some(json!({ "lane_id": a.lane_id })))
            .await
            .map_err(rpc_err)?;
        let window = target_window(fleet::primary_agent(&lane), a.window)?;
        self.client
            .call(
                "agent.send_input",
                Some(json!({
                    "lane_id": a.lane_id,
                    "text": a.text,
                    "enter": submit,
                    "window": window,
                })),
            )
            .await
            .map_err(rpc_err)?;
        Ok(json!({ "ok": true }))
    }

    async fn approve_agent(&self, args: Value) -> Result<Value, String> {
        let a: ApproveAgentArgs = parse(args)?;
        self.policy.check_mutation()?;

        // Re-read fresh state: only routine permission dialogs may be auto-answered.
        let lane: Lane = self
            .client
            .call_typed("lane.get", Some(json!({ "lane_id": a.lane_id })))
            .await
            .map_err(rpc_err)?;
        let target_session = match a.window.as_deref() {
            Some(w) => lane
                .agent_sessions
                .iter()
                .find(|s| s.tmux_window.as_deref() == Some(w)),
            None => fleet::primary_agent(&lane),
        };
        let attention = target_session
            .map(fleet::agent_attention)
            .unwrap_or(Attention::None);
        match attention {
            Attention::Permission => {}
            Attention::Decision => {
                return Err(
                    "this lane is on a DECISION, not a routine permission. Refusing to \
                     auto-answer: surface the exact question to the human, then relay their \
                     choice with approve_agent {choice: <number>} or send_to_agent."
                        .into(),
                );
            }
            Attention::EndOfTurn | Attention::DoneCandidate => {
                return Err(
                    "the agent ended its turn (no open dialog): use send_to_agent to \
                     give it the next instruction, not approve_agent."
                        .into(),
                );
            }
            Attention::None => {
                return Err(
                    "no pending dialog on this lane to approve. Use read_agent to check \
                     its current state."
                        .into(),
                );
            }
        }

        // Answer the window the dialog is actually on, guarding with the dialog's fingerprint
        // via `agent.answer` whenever a structured dialog is present.
        let window = target_window(target_session, a.window)?;
        let (key, answered) = approve_key(a.choice.as_ref())?;
        let dialog = target_session.and_then(|s| s.pending_dialog.as_ref());
        let choice_idx = if key == "Escape" {
            None
        } else if let Some(d) = dialog {
            if key == "Enter" {
                repomon_core::agent::supervision::approve_option(
                    d,
                    target_session
                        .map(|s| s.agent.clone())
                        .unwrap_or(repomon_core::model::AgentKind::ClaudeCode),
                )
            } else {
                key.parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .filter(|&idx| idx < d.options.len())
            }
        } else {
            None
        };
        if let (Some(d), Some(idx)) = (dialog, choice_idx) {
            let mut answer_params = json!({
                "lane_id": a.lane_id,
                "window": window,
                "choice": idx,
                "expect_summary": d.summary(),
            });
            if !d.fingerprint.is_empty() {
                answer_params["expect_fingerprint"] = json!(d.fingerprint);
            }
            self.client
                .call("agent.answer", Some(answer_params))
                .await
                .map_err(rpc_err)?;
        } else {
            self.client
                .call(
                    "agent.key",
                    Some(json!({ "lane_id": a.lane_id, "key": key, "window": window })),
                )
                .await
                .map_err(rpc_err)?;
        }
        let mut out = json!({
            "ok": true,
            "sent": key,
            "answered": answered,
            "prompt": target_session.and_then(|s| s.pending_prompt.clone()),
        });
        // Approval-policy learning, best-effort: record this verdict for Bash permission
        // dialogs and surface the daemon's allowlist proposal when the streak reaches it.
        if let Some(cmd) = target_session
            .and_then(|s| s.pending_dialog.as_ref())
            .and_then(approval::dialog_command)
        {
            let verdict = if key == "Escape" { "deny" } else { "approve" };
            if let Ok(res) = self
                .client
                .call(
                    "approval.record",
                    Some(json!({ "repo": lane.repo.name, "command": cmd, "verdict": verdict })),
                )
                .await
            {
                if res["propose"] == json!(true) {
                    let pattern = res["pattern"].as_str().unwrap_or_default().to_string();
                    out["proposal"] = json!(format!(
                        "'{pattern}' has now been approved {} times in a row in {}. Ask the \
                         human whether to allowlist it (the daemon would auto-approve matching \
                         permissions from now on); ONLY after they explicitly agree, call \
                         approval_allow {{repo: \"{}\", pattern: \"{pattern}\"}}; Repomon \
                         then holds the rule until the human approves it there.",
                        res["approvals"], lane.repo.name, lane.repo.name
                    ));
                }
            }
        }
        Ok(out)
    }

    async fn interrupt_agent(&self, args: Value) -> Result<Value, String> {
        let a: InterruptAgentArgs = parse(args)?;
        self.policy.check_mutation()?;
        // Approval-policy learning, best-effort: interrupting a pending Bash permission dialog
        // is a deny verdict (denies reset streaks and never generalize). Read the dialog
        // BEFORE the interrupt clears it.
        let mut resolved_window = a.window.clone();
        if let Ok(lane) = self
            .client
            .call_typed::<Lane>("lane.get", Some(json!({ "lane_id": a.lane_id })))
            .await
        {
            let target_session = match a.window.as_deref() {
                Some(w) => lane
                    .agent_sessions
                    .iter()
                    .find(|s| s.tmux_window.as_deref() == Some(w)),
                None => fleet::primary_agent(&lane),
            };
            if resolved_window.is_none() {
                resolved_window = target_session.and_then(|s| s.tmux_window.clone());
            }
            let attention = target_session
                .map(fleet::agent_attention)
                .unwrap_or(Attention::None);
            if attention == Attention::Permission {
                if let Some(cmd) = target_session
                    .and_then(|s| s.pending_dialog.as_ref())
                    .and_then(approval::dialog_command)
                {
                    let _ = self
                        .client
                        .call(
                            "approval.record",
                            Some(json!({
                                "repo": lane.repo.name,
                                "command": cmd,
                                "verdict": "deny",
                            })),
                        )
                        .await;
                }
            }
        }
        if a.hard.unwrap_or(false) {
            let mut params = json!({ "lane_id": a.lane_id, "key": "C-c" });
            if let Some(w) = &resolved_window {
                params["window"] = json!(w);
            }
            self.client
                .call("agent.signal", Some(params))
                .await
                .map_err(rpc_err)?;
        } else {
            let mut params = json!({ "lane_id": a.lane_id, "key": "Escape" });
            if let Some(w) = &resolved_window {
                params["window"] = json!(w);
            }
            self.client
                .call("agent.key", Some(params))
                .await
                .map_err(rpc_err)?;
        }
        Ok(json!({ "ok": true }))
    }

    async fn stop_agent(&self, args: Value) -> Result<Value, String> {
        let a: StopAgentArgs = parse(args)?;
        self.policy.check_mutation()?;
        // Target the session the orchestrator reasons about (the primary), same as
        // send_to_agent - killing the daemon's default (first) window in a multi-agent lane
        // could end the wrong session.
        let lane: Lane = self
            .client
            .call_typed("lane.get", Some(json!({ "lane_id": a.lane_id })))
            .await
            .map_err(rpc_err)?;
        let window = target_window(fleet::primary_agent(&lane), a.window)?;
        self.client
            .call(
                "agent.stop",
                Some(json!({ "lane_id": a.lane_id, "window": window })),
            )
            .await
            .map_err(rpc_err)?;
        Ok(json!({ "ok": true }))
    }

    async fn create_lane(&self, args: Value) -> Result<Value, String> {
        let a: CreateLaneArgs = parse(args)?;
        self.policy.check_mutation()?;
        if !self.policy.autonomy.allows_structural() {
            return Err(
                "creating a lane needs the human's go-ahead at this autonomy level. Ask \
                 them to confirm the repo + branch, then proceed (or relaunch with \
                 --autonomy autonomous)."
                    .into(),
            );
        }
        let repo = self.resolve_repo(&a.repo).await?;
        let lane: Lane = self
            .client
            .call_typed(
                "lane.create",
                Some(json!({
                    "repo_id": repo.id,
                    "branch": a.branch,
                    "source_branch": a.source_branch,
                    "copy_files": [],
                })),
            )
            .await
            .map_err(rpc_err)?;
        let mut out = json!({
            "lane_id": lane.id,
            "path": lane.worktree.path,
            "branch": a.branch,
            "repo": repo.name,
        });
        // Piggyback the repo's notes (best-effort) so the orchestrator writes the worker's task
        // with them already in hand.
        if let Some(notes) = self.fetch_repo_notes(repo.id).await {
            out["repo_notes"] = json!(notes);
        }
        Ok(out)
    }

    /// Destructive: the daemon holds the delete for a human. The tool result says an approval is
    /// pending and how to learn its outcome; nothing is deleted until someone at the computer
    /// running Repomon approves it.
    async fn delete_lane(&self, args: Value) -> Result<Value, String> {
        let a: DeleteLaneArgs = parse(args)?;
        let lane: Lane = self
            .client
            .call_typed("lane.get", Some(json!({ "lane_id": a.lane_id })))
            .await
            .map_err(rpc_err)?;
        self.policy
            .refuse_controller_lane(lane.role.as_deref(), "deleting")?;
        // Unattended runs never destroy work, regardless of autonomy (locked design decision:
        // an unattended orchestrator must be MORE conservative than an attended one).
        if self.policy.unattended {
            return Err(
                "this is an unattended standing run: deleting a lane is never allowed here. \
                 Report the lane's state and recommend the delete to the human instead."
                    .into(),
            );
        }
        if !self.policy.autonomy.allows_structural() {
            return Err(
                "deleting a lane needs the human's go-ahead at this autonomy level. Ask them \
                 to delete it themselves (or relaunch with --autonomy autonomous)."
                    .into(),
            );
        }
        self.policy.check_mutation()?;
        let delete_branch = a.delete_branch.unwrap_or(false);
        let res: Value = self
            .client
            .call(
                "lane.delete",
                Some(json!({
                    "lane_id": a.lane_id,
                    "also_delete_branch": delete_branch,
                })),
            )
            .await
            .map_err(rpc_err)?;
        Ok(held_result(&res, "deleted").unwrap_or_else(
            || json!({ "ok": true, "lane_id": a.lane_id, "delete_branch": delete_branch }),
        ))
    }

    /// Destructive: held for a human exactly like [`Server::delete_lane`].
    async fn merge_lane(&self, args: Value) -> Result<Value, String> {
        let a: MergeLaneArgs = parse(args)?;
        let lane: Lane = self
            .client
            .call_typed("lane.get", Some(json!({ "lane_id": a.lane_id })))
            .await
            .map_err(rpc_err)?;
        self.policy
            .refuse_controller_lane(lane.role.as_deref(), "merging")?;
        // Unattended runs never land work, regardless of autonomy (locked design decision).
        if self.policy.unattended {
            return Err(
                "this is an unattended standing run: merging is never allowed here. Verify \
                 with lane_diff, then report the lane as merge-ready and recommend the merge \
                 to the human instead."
                    .into(),
            );
        }
        self.policy.check_mutation()?;
        if !self.policy.autonomy.allows_structural() {
            return Err(
                "merging a lane needs the human's go-ahead at this autonomy level. Ask them \
                 to merge it themselves (or relaunch with --autonomy autonomous)."
                    .into(),
            );
        }
        if !lane.state.dirty.is_clean() {
            return Err(
                "the worker has uncommitted changes that would NOT be merged: have it commit \
                 first (send_to_agent), then merge."
                    .into(),
            );
        }
        let res: Value = self
            .client
            .call(
                "lane.merge",
                Some(json!({ "lane_id": a.lane_id, "into": a.into })),
            )
            .await
            .map_err(rpc_err)?;
        Ok(held_result(&res, "merged").unwrap_or(res))
    }

    /// Read-only: the outcome of an action the daemon held for a human.
    async fn pending_approval_status(&self, args: Value) -> Result<Value, String> {
        let a: PendingApprovalStatusArgs = parse(args)?;
        let res: Value = self
            .client
            .call("pending_approval.get", Some(json!({ "id": a.id })))
            .await
            .map_err(rpc_err)?;
        let approval = &res["approval"];
        let status = approval["status"].as_str().unwrap_or("unknown");
        let next = match status {
            "pending" => {
                "still waiting for the human; do not ask again. Carry on with other work and check back later."
            }
            "running" => "approved; the action is running now.",
            "approved" => "approved and done.",
            "failed" => "approved, but the action failed: see error. Tell the human.",
            "rejected" => "the human said no. Do not ask again unless they bring it up.",
            "expired" => {
                "nobody answered in time, so nothing was done. Ask again only if it still matters, and tell the human first."
            }
            _ => "unknown status.",
        };
        Ok(json!({
            "approval_id": approval["id"],
            "action": approval["action"],
            "summary": approval["summary"],
            "status": status,
            "expires_at": approval["expires_at"],
            "result": approval["result"],
            "error": approval["error"],
            "next": next,
        }))
    }

    /// Read-only: no `record_mutation()` - this only inspects the lane, it changes nothing.
    async fn lane_diff(&self, args: Value) -> Result<Value, String> {
        let a: LaneDiffArgs = parse(args)?;
        let res: Value = self
            .client
            .call(
                "lane.diff",
                Some(json!({
                    "lane_id": a.lane_id,
                    "include_patch": a.include_patch,
                    "max_patch_chars": a.max_patch_chars,
                })),
            )
            .await
            .map_err(rpc_err)?;
        Ok(res)
    }

    async fn list_repos(&self, _args: Value) -> Result<Value, String> {
        let repos: Vec<Repo> = self
            .client
            .call_typed("repo.list", None)
            .await
            .map_err(rpc_err)?;
        let out: Vec<Value> = repos
            .iter()
            .map(|r| json!({ "repo_id": r.id, "name": r.name, "path": r.path }))
            .collect();
        Ok(json!({ "repos": out }))
    }

    async fn wait_for_change(&self, args: Value) -> Result<Value, String> {
        let a: WaitForChangeArgs = parse(args)?;
        let timeout = Duration::from_secs(a.timeout_secs.unwrap_or(60).clamp(1, 120));
        let until_needs_you = a.until.as_deref() == Some("needs_you");
        let filter = a.lanes.as_deref();

        let started = Instant::now();
        // Mark the current generation seen first, so `changed()` only reports genuinely new
        // edges (a freshly cloned receiver otherwise treats all past changes as unseen).
        let mut rx = self.fleet.watch();
        let mut seen_gen = *rx.borrow_and_update();
        let (_, baseline) = self.fleet.current().await;

        loop {
            // Evaluate whenever the generation has advanced past what we last looked at.
            let cur_gen = *rx.borrow();
            if cur_gen != seen_gen {
                let (_, current) = self.fleet.current().await;
                let deltas = diff(&baseline, &current, filter);
                let relevant = if until_needs_you {
                    deltas.iter().any(|d| d.needs_you)
                } else {
                    !deltas.is_empty()
                };
                if relevant {
                    return Ok(json!({
                        "changed": true,
                        "deltas": deltas,
                        "elapsed_secs": started.elapsed().as_secs(),
                    }));
                }
                seen_gen = cur_gen; // accumulate further changes against the original baseline
            }

            let remaining = match timeout.checked_sub(started.elapsed()) {
                Some(r) if !r.is_zero() => r,
                _ => {
                    let (_, current) = self.fleet.current().await;
                    let deltas = diff(&baseline, &current, filter);
                    return Ok(json!({
                        "changed": false,
                        "deltas": deltas,
                        "elapsed_secs": started.elapsed().as_secs(),
                    }));
                }
            };

            tokio::select! {
                res = rx.changed() => {
                    if res.is_err() {
                        return Err("fleet watch closed (daemon connection lost)".into());
                    }
                }
                _ = tokio::time::sleep(remaining) => {}
            }
        }
    }

    /// Append the `session_start` journal row exactly once per process, best-effort. Anchors
    /// the NEXT session's cold-start recap, so it must run for read-heavy sessions too (hence
    /// the `fleet_status` call site as well as `journal`'s).
    async fn ensure_session_started(&self) {
        self.session_started
            .get_or_init(|| async {
                let params = json!({
                    "autonomy": self.policy.autonomy.as_str(),
                    "max_agents": self.policy.max_concurrent_agents,
                })
                .to_string();
                let res = self
                    .client
                    .call(
                        "journal.append",
                        Some(json!({
                            "session": self.session,
                            "action": "session_start",
                            "params": params,
                        })),
                    )
                    .await;
                if let Err(e) = res {
                    tracing::debug!("journal session_start failed: {e}");
                }
            })
            .await;
    }

    /// Record one mutating tool call in the orchestration journal, best-effort: a journal
    /// hiccup must never fail the action it records.
    async fn journal(&self, tool: &str, args: &Value, out: &Result<Value, String>) {
        self.ensure_session_started().await;
        let (outcome, detail) = match out {
            Ok(v) => ("ok", truncate(&v.to_string(), 200)),
            Err(e) => ("error", truncate(e, 300)),
        };
        let res = self
            .client
            .call(
                "journal.append",
                Some(json!({
                    "session": self.session,
                    "action": tool,
                    "lane_id": args.get("lane_id").and_then(Value::as_i64),
                    "repo": args.get("repo").and_then(Value::as_str),
                    "params": truncate(&args.to_string(), 300),
                    "outcome": outcome,
                    "detail": detail,
                })),
            )
            .await;
        if let Err(e) = res {
            tracing::debug!("journal.append for {tool} failed: {e}");
        }
    }

    async fn fleet_history(&self, args: Value) -> Result<Value, String> {
        let a: FleetHistoryArgs = parse(args)?;
        let limit = a.limit.unwrap_or(50).min(200);
        let res: Value = self
            .client
            .call(
                "journal.query",
                Some(json!({
                    "query": a.query,
                    "since_last_session": a.since_last_session.unwrap_or(false),
                    "limit": limit,
                })),
            )
            .await
            .map_err(rpc_err)?;
        let entries: Vec<Value> = res["entries"]
            .as_array()
            .map(|v| v.iter().map(compact_journal_entry).collect())
            .unwrap_or_default();
        Ok(json!({ "entries": entries }))
    }

    async fn playbook_save(&self, args: Value) -> Result<Value, String> {
        let a: PlaybookSaveArgs = parse(args)?;
        self.policy.check_mutation()?;
        let book: Value = self
            .client
            .call(
                "playbook.save",
                Some(json!({ "name": a.name, "content": a.content })),
            )
            .await
            .map_err(rpc_err)?;
        let status = book["status"].as_str().unwrap_or("draft").to_string();
        let name = book["name"].as_str().unwrap_or_default().to_string();
        let hint = if status == "approved" {
            format!(
                "saved as a pending revision of the approved playbook; the human must \
                 re-approve it (repomon playbooks approve {name}) before it goes live"
            )
        } else {
            format!(
                "saved as a DRAFT; it is inert until the human runs: repomon playbooks \
                 approve {name}"
            )
        };
        Ok(json!({ "ok": true, "name": name, "status": status, "hint": hint }))
    }

    async fn playbook_search(&self, args: Value) -> Result<Value, String> {
        let a: PlaybookSearchArgs = parse(args)?;
        let res: Value = self
            .client
            .call("playbook.search", Some(json!({ "query": a.query })))
            .await
            .map_err(rpc_err)?;
        let books: Vec<Value> = res["playbooks"]
            .as_array()
            .map(|v| {
                v.iter()
                    .map(|b| {
                        json!({
                            "name": b["name"],
                            "content": b["content"],
                            "approved_at": b["approved_at"],
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut out = json!({ "playbooks": books });
        if out["playbooks"].as_array().is_some_and(Vec::is_empty) {
            out["hint"] = json!(
                "no approved playbook matches. Plan from scratch; when the goal completes, \
                 draft what worked with playbook_save so next time starts here."
            );
        }
        Ok(out)
    }

    /// Allowlisting bypasses standing permissions, so the daemon holds it for a human.
    async fn approval_allow(&self, args: Value) -> Result<Value, String> {
        let a: ApprovalAllowArgs = parse(args)?;
        self.policy.check_mutation()?;
        let res: Value = self
            .client
            .call(
                "approval.allow",
                Some(json!({ "repo": a.repo, "pattern": a.pattern })),
            )
            .await
            .map_err(rpc_err)?;
        Ok(held_result(&res, "allowlisted")
            .unwrap_or_else(|| json!({ "ok": true, "repo": a.repo, "pattern": a.pattern })))
    }

    async fn approval_rules(&self, _args: Value) -> Result<Value, String> {
        let res: Value = self
            .client
            .call("approval.list", None)
            .await
            .map_err(rpc_err)?;
        Ok(json!({ "rules": res["rules"] }))
    }

    /// The repo's notes for embedding into a tool result, best-effort: `None` on any failure
    /// or when the notes are empty, so callers can unconditionally `if let Some` - a notes
    /// hiccup must never fail the spawn/create it piggybacks on.
    async fn fetch_repo_notes(&self, repo_id: i64) -> Option<String> {
        let res: Value = match self
            .client
            .call("repo.notes.get", Some(json!({ "repo_id": repo_id })))
            .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("repo.notes.get failed for repo {repo_id}: {e}");
                return None;
            }
        };
        res["content"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Resolve a repo by the orchestrator's handle: registered name, or id as a string.
    async fn resolve_repo(&self, name_or_id: &str) -> Result<Repo, String> {
        let repos: Vec<Repo> = self
            .client
            .call_typed("repo.list", None)
            .await
            .map_err(rpc_err)?;
        repos
            .into_iter()
            .find(|r| r.name == name_or_id || r.id.to_string() == name_or_id)
            .ok_or_else(|| format!("no registered repo matching '{name_or_id}'. Try list_repos."))
    }

    async fn repo_notes(&self, args: Value) -> Result<Value, String> {
        let a: RepoNotesArgs = parse(args)?;
        let repo = self.resolve_repo(&a.repo).await?;
        let res: Value = self
            .client
            .call("repo.notes.get", Some(json!({ "repo_id": repo.id })))
            .await
            .map_err(rpc_err)?;
        let mut out = json!({
            "repo": repo.name,
            "content": res["content"],
            "path": res["path"],
        });
        if res["content"].as_str().unwrap_or_default().is_empty() {
            out["hint"] = json!(
                "no notes yet. When you learn something durable about this repo (build/test \
                 commands, conventions, gotchas), record it with repo_notes_write."
            );
        }
        Ok(out)
    }

    async fn repo_notes_write(&self, args: Value) -> Result<Value, String> {
        let a: RepoNotesWriteArgs = parse(args)?;
        self.policy.check_mutation()?;
        let repo = self.resolve_repo(&a.repo).await?;
        let res: Value = self
            .client
            .call(
                "repo.notes.set",
                Some(json!({ "repo_id": repo.id, "content": a.content })),
            )
            .await
            .map_err(rpc_err)?;
        Ok(json!({
            "ok": true,
            "repo": repo.name,
            "bytes": res["bytes"],
            "path": res["path"],
        }))
    }

    /// Refuses an agent name the daemon does not offer. The name comes from the model, and the
    /// daemon would run an unregistered one as a program, so a prompt-injected controller must
    /// not be able to choose what gets executed: only a built-in kind or an agent registered on
    /// this machine is accepted.
    async fn require_known_agent(&self, name: &str) -> Result<(), String> {
        use repomon_core::model::AgentKind;
        if !matches!(AgentKind::from_kind_str(name), AgentKind::Other(_)) {
            return Ok(());
        }
        let choices = self
            .client
            .call_typed::<Vec<AgentChoice>>("agent.detect", None)
            .await
            .map_err(rpc_err)?;
        if known_agent_name(name, &choices) {
            return Ok(());
        }
        let mut names: Vec<&str> = choices.iter().map(|c| c.name.as_str()).collect();
        names.sort_unstable();
        Err(format!(
            "unknown agent '{name}'. Available agents: {}. A new agent has to be registered by \
             the operator before it can be spawned.",
            names.join(", ")
        ))
    }

    async fn default_agent(&self) -> String {
        match self
            .client
            .call_typed::<Vec<AgentChoice>>("agent.detect", None)
            .await
        {
            Ok(choices) => choices
                .into_iter()
                .find(|c| c.default)
                .map(|c| c.name)
                .unwrap_or_else(|| "claude-code".into()),
            Err(_) => "claude-code".into(),
        }
    }
}

#[derive(Deserialize)]
struct FleetStatusArgs {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    only_attention: Option<bool>,
}
#[derive(Deserialize)]
struct ReadAgentArgs {
    lane_id: i64,
    #[serde(default)]
    transcript_limit: Option<usize>,
    /// Per-item truncation in chars. Defaults to 500, clamped to 100-2000.
    #[serde(default)]
    max_chars: Option<usize>,
    /// Include the last ~40 lines of the live terminal pane (default false).
    #[serde(default)]
    include_pane: Option<bool>,
}
#[derive(Deserialize)]
struct SpawnAgentArgs {
    lane_id: i64,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    task: Option<String>,
    /// Reasoning-effort hint, translated daemon-side per agent kind. Optional.
    #[serde(default)]
    effort: Option<String>,
    /// Launch mode: "default" (nothing), "auto", or "plan". Optional.
    #[serde(default)]
    mode: Option<String>,
    /// Model override (e.g. "opus"). Optional.
    #[serde(default)]
    model: Option<String>,
    /// Spawn even if the lane already has a live managed agent. Verb-level only (never forwarded
    /// to the daemon). Optional.
    #[serde(default)]
    force: bool,
}
#[derive(Deserialize)]
struct SendToAgentArgs {
    lane_id: i64,
    text: String,
    #[serde(default)]
    submit: Option<bool>,
    /// Target a specific agent window in a multi-agent lane. Defaults to the lane's primary
    /// (most-attention-worthy) managed session.
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct ApproveAgentArgs {
    lane_id: i64,
    #[serde(default)]
    choice: Option<Value>,
    /// Target a specific agent window in a multi-agent lane. Defaults to the lane's primary
    /// (most-attention-worthy) managed session.
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct InterruptAgentArgs {
    lane_id: i64,
    #[serde(default)]
    hard: Option<bool>,
    /// Target a specific agent window in a multi-agent lane. Defaults to the lane's primary
    /// managed session.
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct StopAgentArgs {
    lane_id: i64,
    /// Target a specific agent window in a multi-agent lane. Defaults to the lane's primary
    /// (most-attention-worthy) managed session.
    #[serde(default)]
    window: Option<String>,
}
#[derive(Deserialize)]
struct CreateLaneArgs {
    repo: String,
    branch: String,
    #[serde(default)]
    source_branch: Option<String>,
}
#[derive(Deserialize)]
struct DeleteLaneArgs {
    lane_id: i64,
    #[serde(default)]
    delete_branch: Option<bool>,
}
#[derive(Deserialize)]
struct MergeLaneArgs {
    lane_id: i64,
    #[serde(default)]
    into: Option<String>,
}
#[derive(Deserialize)]
struct LaneDiffArgs {
    lane_id: i64,
    #[serde(default)]
    include_patch: bool,
    #[serde(default = "default_max_patch_chars")]
    max_patch_chars: usize,
}
fn default_max_patch_chars() -> usize {
    8000
}
#[derive(Deserialize)]
struct FleetHistoryArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    since_last_session: Option<bool>,
    #[serde(default)]
    limit: Option<usize>,
}
#[derive(Deserialize)]
struct ApprovalAllowArgs {
    repo: String,
    pattern: String,
}
#[derive(Deserialize)]
struct PendingApprovalStatusArgs {
    id: String,
}
#[derive(Deserialize)]
struct PlaybookSaveArgs {
    name: String,
    content: String,
}
#[derive(Deserialize)]
struct PlaybookSearchArgs {
    query: String,
}
#[derive(Deserialize)]
struct RepoNotesArgs {
    repo: String,
}
#[derive(Deserialize)]
struct RepoNotesWriteArgs {
    repo: String,
    content: String,
}
#[derive(Deserialize)]
struct WaitForChangeArgs {
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    lanes: Option<Vec<i64>>,
}

/// The daemon's `agent.capture` response.
#[derive(Deserialize)]
struct CaptureResult {
    content: String,
}

#[derive(Serialize)]
struct Delta {
    lane_id: i64,
    repo: String,
    from: String,
    to: String,
    attention: Attention,
    needs_you: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    headline: Option<String>,
}

fn diff(baseline: &[LaneDigest], current: &[LaneDigest], filter: Option<&[i64]>) -> Vec<Delta> {
    use std::collections::HashMap;
    let want = |id: i64| filter.is_none_or(|f| f.contains(&id));
    let base: HashMap<i64, &LaneDigest> = baseline.iter().map(|d| (d.lane_id, d)).collect();
    let cur: HashMap<i64, &LaneDigest> = current.iter().map(|d| (d.lane_id, d)).collect();
    let mut deltas = Vec::new();

    for d in current.iter().filter(|d| want(d.lane_id)) {
        let to_att = d.attention();
        match base.get(&d.lane_id) {
            Some(b) if b.status() == d.status() && b.attention() == to_att => {}
            Some(b) => deltas.push(Delta {
                lane_id: d.lane_id,
                repo: d.repo.clone(),
                from: b.status().to_string(),
                to: d.status().to_string(),
                attention: to_att,
                needs_you: to_att.needs_you(),
                headline: d.headline().map(str::to_string),
            }),
            None => deltas.push(Delta {
                lane_id: d.lane_id,
                repo: d.repo.clone(),
                from: "absent".into(),
                to: d.status().to_string(),
                attention: to_att,
                needs_you: to_att.needs_you(),
                headline: d.headline().map(str::to_string),
            }),
        }
    }
    for b in baseline.iter().filter(|b| want(b.lane_id)) {
        if !cur.contains_key(&b.lane_id) {
            deltas.push(Delta {
                lane_id: b.lane_id,
                repo: b.repo.clone(),
                from: b.status().to_string(),
                to: "gone".into(),
                attention: Attention::None,
                needs_you: false,
                headline: None,
            });
        }
    }
    deltas
}

fn tally(lanes: &[LaneDigest]) -> Value {
    let (mut running, mut waiting, mut permission, mut decision) = (0, 0, 0, 0);
    let (mut end_of_turn, mut done_candidate, mut stalled) = (0, 0, 0);
    let (mut rate_limited, mut idle, mut no_agent) = (0, 0, 0);
    for l in lanes {
        if l.agent.as_ref().is_some_and(|a| a.stalled) {
            stalled += 1;
        }
        match l.attention() {
            Attention::Permission => {
                permission += 1;
                waiting += 1;
            }
            Attention::Decision => {
                decision += 1;
                waiting += 1;
            }
            Attention::DoneCandidate => {
                done_candidate += 1;
                waiting += 1;
            }
            Attention::EndOfTurn => {
                end_of_turn += 1;
                waiting += 1;
            }
            Attention::None => match l.status() {
                "running" => running += 1,
                "rate-limited" => rate_limited += 1,
                "idle" => idle += 1,
                "no-agent" => no_agent += 1,
                _ => {}
            },
        }
    }
    json!({
        "running": running,
        "needs_you": waiting,
        "permission": permission,
        "decision": decision,
        "done_candidate": done_candidate,
        "end_of_turn": end_of_turn,
        "stalled": stalled,
        "rate_limited": rate_limited,
        "idle": idle,
        "no_agent": no_agent,
    })
}

/// Maps an approval choice to confirmation, cancellation, or a numbered-option key with a readable
/// summary.
pub fn approve_key(choice: Option<&Value>) -> Result<(String, String), String> {
    match choice {
        None => Ok(("Enter".into(), "yes (default)".into())),
        Some(Value::String(s)) => {
            let l = s.trim().to_lowercase();
            match l.as_str() {
                "" | "yes" | "y" | "approve" | "accept" => Ok(("Enter".into(), "yes".into())),
                "no" | "n" | "reject" | "deny" | "cancel" => {
                    Ok(("Escape".into(), "no (cancelled)".into()))
                }
                digits if digits.chars().all(|c| c.is_ascii_digit()) && !digits.is_empty() => {
                    Ok((digits.to_string(), format!("option {digits}")))
                }
                other => Err(format!(
                    "choice must be \"yes\", \"no\", or an option number, got '{other}'"
                )),
            }
        }
        Some(Value::Number(n)) => {
            let i = n
                .as_u64()
                .ok_or("option number must be a positive integer")?;
            Ok((i.to_string(), format!("option {i}")))
        }
        Some(_) => Err("choice must be a string (\"yes\"/\"no\") or an option number".into()),
    }
}

/// Resolves an explicit or primary managed window, rejecting external or windowless sessions
/// instead of blind-sending to a different default window.
pub fn target_window(
    primary: Option<&AgentSession>,
    explicit: Option<String>,
) -> Result<String, String> {
    if let Some(w) = explicit {
        return Ok(w);
    }
    let p = primary.ok_or("no agent session on this lane to target")?;
    if p.external {
        return Err(
            "the lane's active session is external (not managed by repomon); refusing to \
             act on it automatically. Surface it to the human instead."
                .into(),
        );
    }
    p.tmux_window
        .clone()
        .ok_or_else(|| "the lane's active session has no tmux window to target".into())
}

/// What the controller is told when the daemon held its call for a human, or `None` when the
/// daemon ran it. Replaces the old self-redeemed confirmation token: there is nothing for the
/// controller to pass back, only an outcome to check.
pub fn held_result(resp: &Value, done: &str) -> Option<Value> {
    if resp.get("held") != Some(&Value::Bool(true)) {
        return None;
    }
    let approval = &resp["pending_approval"];
    Some(json!({
        "pending_approval": true,
        "approval_id": approval["id"],
        "status": approval["status"],
        "summary": approval["summary"],
        "expires_at": approval["expires_at"],
        "instructions": format!(
            "Nothing has been {done} yet: this needs a human's approval in Repomon itself (the \
             desktop Home screen, or the TUI). Tell the human it is waiting and what it does. \
             Check the outcome with pending_approval_status {{ \"id\": \"{}\" }}. Unanswered, \
             it expires at {} and nothing happens. Asking again while it waits returns the \
             same approval.",
            approval["id"].as_str().unwrap_or_default(),
            approval["expires_at"].as_str().unwrap_or("its deadline"),
        ),
    }))
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, String> {
    serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))
}

/// Whether `name` is one of the agents the daemon offers (built-in kinds it detected and the
/// operator's registered ones).
fn known_agent_name(name: &str, choices: &[AgentChoice]) -> bool {
    choices.iter().any(|choice| choice.name == name)
}

fn rpc_err(e: anyhow::Error) -> String {
    format!("daemon error: {e}")
}

/// Project a journal row to the compact shape `fleet_history` and the recap share.
fn compact_journal_entry(e: &Value) -> Value {
    json!({
        "at": e["at"],
        "action": e["action"],
        "repo": e["repo"],
        "lane_id": e["lane_id"],
        "outcome": e["outcome"],
        "params": e["params"],
    })
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The default transcript item count, clamped to a sane range so a caller can't ask for zero
/// items or a pathologically deep (and expensive) history.
fn clamp_transcript_limit(n: Option<usize>) -> usize {
    n.unwrap_or(12).clamp(1, 50)
}

/// The default per-item truncation, clamped so `max_chars` can't be set so low it mangles
/// output or so high it defeats the point of truncating at all.
fn clamp_max_chars(n: Option<usize>) -> usize {
    n.unwrap_or(500).clamp(100, 2000)
}

/// Server-side ceiling on the total transcript payload `read_agent` returns, regardless of how
/// many items/chars-per-item the caller asked for.
const TRANSCRIPT_BUDGET_CHARS: usize = 24_000;

/// Given each (already per-item-truncated) transcript item's char length, oldest first, return
/// how many of the oldest items must be dropped so the remaining total fits within `budget`.
/// Never drops past the end of the slice, even if every item is individually over budget.
fn drop_oldest_for_budget(lens: &[usize], budget: usize) -> usize {
    let mut total: usize = lens.iter().sum();
    let mut drop = 0;
    while total > budget && drop < lens.len() {
        total -= lens[drop];
        drop += 1;
    }
    drop
}

/// The last `max_lines` lines of (already ANSI-stripped) pane text, further capped to
/// `max_chars` - keeping the *end* of the text when it must be trimmed, since a pane capture is
/// read for its most recent state.
fn last_lines(s: &str, max_lines: usize, max_chars: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let joined = lines[start..].join("\n");
    if joined.chars().count() <= max_chars {
        return joined;
    }
    let skip = joined.chars().count() - max_chars;
    joined.chars().skip(skip).collect()
}

/// Shape a best-effort pane-fetch outcome into the two fields `read_agent` returns: on success,
/// the pane text with no error; on any failure (unresolvable window, capture RPC error), no
/// pane text plus the one-line reason, so the caller still gets the rest of the response.
fn shape_pane(result: Result<String, String>) -> (Option<String>, Option<String>) {
    match result {
        Ok(text) => (Some(text), None),
        Err(e) => (None, Some(e)),
    }
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

fn tool_catalog() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "fleet_status",
            description: "Primary situational-awareness call: a compact digest of every lane \
                (repo, branch, dirty, and its agent's status + attention + one-line headline). \
                Read this first to orient. attention is one of none/end_of_turn/permission/decision; \
                'needs_you' in counts = waiting agents that want you.",
            input_schema: obj(
                json!({
                    "repo": { "type": "string", "description": "Only this repo's lanes." },
                    "only_attention": { "type": "boolean", "description": "Only lanes whose agent needs you." }
                }),
                &[],
            ),
        },
        ToolDef {
            name: "message_send",
            description: "Send durable fleet mail to an agent, repomind, or the human operator. \
                `to` accepts a single canonical address (\"lane-2/1\", \"operator\", \"@label\"), \
                a JSON array of addresses to fan the same message out to each one, \"lane-2/*\" \
                for every active agent in that lane, or \"*\" for every active agent in the \
                fleet. Wildcard/list sends never mail repomind's own session; an explicit \
                self-address still delivers. A single plain address returns the sent message; a \
                list or wildcard returns a per-recipient summary (sent / no_such_session / \
                delivery_error).",
            input_schema: obj(
                json!({
                    "to": {
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" }, "minItems": 1 }
                        ],
                        "description": "\"lane-2/1\" | \"operator\" | \"@label\" | \"lane-2/*\" | \"*\" | an array of any of those."
                    },
                    "body": { "type": "string", "maxLength": 8192 },
                    "reply_to": { "type": "string" }
                }),
                &["to", "body"],
            ),
        },
        ToolDef {
            name: "message_inbox",
            description: "Read repomind's durable inbox. Polling marks returned mail delivered.",
            input_schema: obj(
                json!({
                    "unread_only": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "before": { "type": "string" }
                }),
                &[],
            ),
        },
        ToolDef {
            name: "message_mark_read",
            description: "Mark one message in repomind's inbox read.",
            input_schema: obj(json!({ "id": { "type": "string" } }), &["id"]),
        },
        ToolDef {
            name: "read_agent",
            description: "Deep-dive one lane: fresh status, attention, the open dialog \
                (pending_prompt), the agent's last message, dirty state, and a capped transcript \
                tail. Use before answering a permission (to see the proposed command) or when an \
                agent is stuck. Defaults are cheap. When debugging a stuck worker, raise \
                transcript_limit/max_chars, or set include_pane to see the live terminal.",
            input_schema: obj(
                json!({
                    "lane_id": { "type": "integer", "description": "The lane to inspect." },
                    "transcript_limit": { "type": "integer", "description": "Transcript items to include, 1-50 (default 12)." },
                    "max_chars": { "type": "integer", "description": "Per-item truncation in chars, 100-2000 (default 500)." },
                    "include_pane": { "type": "boolean", "description": "Best-effort: include the last ~40 lines of the live terminal pane (default false). If the window can't be resolved or captured (e.g. it crashed or closed), the rest of the response is still returned with pane: null and a pane_error explaining why." }
                }),
                &["lane_id"],
            ),
        },
        ToolDef {
            name: "spawn_agent",
            description: "Start a coding agent working on a lane with a concrete task. Fold the \
                repo's notes (from create_lane/repo_notes) into the task text. Counts against \
                the concurrent-agent cap. Omit 'agent' to use the configured default (usually \
                claude-code). Optional mode/model/effort tune the launch. The result embeds \
                repo_notes (the repo's durable notes) when any exist; use them in follow-up \
                instructions too. Check spawn_warnings in the result: the agent may have started \
                without confirmed task delivery or effort input. Inspect it before resending.",
            input_schema: obj(
                json!({
                    "lane_id": { "type": "integer", "description": "The lane (worktree) to work in." },
                    "agent": { "type": "string", "description": "Agent kind/name, e.g. claude-code or codex. Optional." },
                    "task": { "type": "string", "description": "The task prompt to start the agent with." },
                    "mode": { "type": "string", "enum": ["default", "auto", "plan"], "description": "Launch mode: default (no flag), auto (accept edits / full-auto), or plan. Per-kind; ignored for unknown agents." },
                    "model": { "type": "string", "description": "Model override (e.g. opus). Optional." },
                    "effort": { "type": "string", "description": "Reasoning effort, translated per agent kind. Claude: low|medium|high|xhigh|max|ultracode; codex: low|medium|high. Optional." },
                    "force": { "type": "boolean", "description": "Spawn even if the lane already has a live agent (otherwise refused, to avoid two agents in one worktree)." }
                }),
                &["lane_id"],
            ),
        },
        ToolDef {
            name: "send_to_agent",
            description: "Type an instruction or reply into a running/waiting agent and submit \
                it. Use to steer, answer an end-of-turn agent, or give a relayed human decision.",
            input_schema: obj(
                json!({
                    "lane_id": { "type": "integer" },
                    "text": { "type": "string", "description": "What to send." },
                    "submit": { "type": "boolean", "description": "Press Enter after (default true)." },
                    "window": { "type": "string", "description": "Target a specific agent window in a multi-agent lane (default: the lane's primary session)." }
                }),
                &["lane_id", "text"],
            ),
        },
        ToolDef {
            name: "approve_agent",
            description: "Answer a pending PERMISSION dialog (attention=permission). Default/'yes' \
                accepts; 'no' cancels; a number picks that option. Refuses on a decision-class \
                prompt: those must be escalated to the human. Read the proposed action first if \
                it could be destructive.",
            input_schema: obj(
                json!({
                    "lane_id": { "type": "integer" },
                    "choice": { "description": "\"yes\" (default), \"no\", or an option number." },
                    "window": { "type": "string", "description": "Target a specific agent window in a multi-agent lane (default: the lane's primary session)." }
                }),
                &["lane_id"],
            ),
        },
        ToolDef {
            name: "interrupt_agent",
            description: "Stop what an agent is currently doing: soft (Escape) by default, or \
                hard=true to send Ctrl-C. Use to redirect a misfiring agent.",
            input_schema: obj(
                json!({
                    "lane_id": { "type": "integer" },
                    "hard": { "type": "boolean", "description": "Ctrl-C instead of Escape." }
                }),
                &["lane_id"],
            ),
        },
        ToolDef {
            name: "stop_agent",
            description: "End an agent's session by closing its terminal window. Use for a \
                finished or hung agent. The lane, its worktree files, and the conversation \
                transcript all survive. Only the live process ends. If the lane is dirty (see \
                fleet_status/read_agent), mention the uncommitted work when you report.",
            input_schema: obj(
                json!({
                    "lane_id": { "type": "integer" },
                    "window": { "type": "string", "description": "Target a specific agent window in a multi-agent lane (default: the lane's primary session)." }
                }),
                &["lane_id"],
            ),
        },
        ToolDef {
            name: "create_lane",
            description: "Create a new branch + worktree (a lane) in a repo, ready to spawn an \
                agent into. In supervised mode this asks for human confirmation first. The \
                result embeds repo_notes (the repo's durable notes) when any exist: fold them \
                into the task you give the worker you spawn here.",
            input_schema: obj(
                json!({
                    "repo": { "type": "string", "description": "Repo name or id (see list_repos)." },
                    "branch": { "type": "string", "description": "New branch name." },
                    "source_branch": { "type": "string", "description": "Branch to fork from (optional)." }
                }),
                &["repo", "branch"],
            ),
        },
        ToolDef {
            name: "delete_lane",
            description: "Delete a lane (its worktree; with delete_branch also its branch, a \
                force delete). DESTRUCTIVE: nothing is deleted when you call this. Repomon holds \
                the request until a human approves it in Repomon itself; the result carries an \
                approval_id to check with pending_approval_status. Refuses dirty worktrees.",
            input_schema: obj(
                json!({
                    "lane_id": { "type": "integer", "description": "The lane to delete." },
                    "delete_branch": { "type": "boolean", "description": "Also force-delete the lane's branch (default false)." }
                }),
                &["lane_id"],
            ),
        },
        ToolDef {
            name: "merge_lane",
            description: "Merge a lane's branch into the repo's main checkout (a normal, \
                no-force git merge; conflicts abort cleanly and are reported as an error). The \
                main checkout must be clean and already on the target branch. Verify the work \
                first (read_agent, lane_diff) and make sure the worker committed everything. \
                Like delete_lane, the merge is held until a human approves it in Repomon; the \
                result carries an approval_id to check with pending_approval_status. On \
                conflict, stop and tell the human.",
            input_schema: obj(
                json!({
                    "lane_id": { "type": "integer", "description": "The lane whose branch to merge." },
                    "into": { "type": "string", "description": "Target branch the main checkout must already be on (optional)." }
                }),
                &["lane_id"],
            ),
        },
        ToolDef {
            name: "lane_diff",
            description: "See what a lane actually produced: commits ahead of the repo's base \
                branch (with diffstat, via commits/committed_stat), plus uncommitted changes \
                (uncommitted_stat). Use to verify a worker's claim of 'done' before merge_lane, \
                or to check for work worth keeping before stop_agent/delete_lane. Set \
                include_patch for the actual diff text, capped, but that patch covers \
                uncommitted changes only ('git diff HEAD'); committed work is visible via \
                commits/committed_stat, not in the patch text.",
            input_schema: obj(
                json!({
                    "lane_id": { "type": "integer", "description": "The lane to inspect." },
                    "include_patch": { "type": "boolean", "description": "Include the diff text for uncommitted changes only ('git diff HEAD'), capped at max_patch_chars (default false). Committed work is NOT in this text: see commits/committed_stat." },
                    "max_patch_chars": { "type": "integer", "description": "Cap on the patch text in characters, up to 20000 (default 8000)." }
                }),
                &["lane_id"],
            ),
        },
        ToolDef {
            name: "list_repos",
            description: "List the repositories registered with repomon (id, name, path).",
            input_schema: obj(json!({}), &[]),
        },
        ToolDef {
            name: "repo_notes",
            description: "Read a repo's durable notes (the fleet's per-repo memory): build/test \
                commands, conventions, gotchas, standing instructions, recorded across sessions \
                and hand-editable by the human. Check them before planning work in a repo, and \
                fold them into every worker task. Also embedded automatically in \
                create_lane/spawn_agent results as repo_notes.",
            input_schema: obj(
                json!({
                    "repo": { "type": "string", "description": "Repo name or id (see list_repos)." }
                }),
                &["repo"],
            ),
        },
        ToolDef {
            name: "repo_notes_write",
            description: "Replace a repo's durable notes wholesale (full replace, max 8192 \
                bytes). Read repo_notes first, integrate the new lesson, and rewrite concisely: \
                edit, don't append forever. Record durable lessons here after a merge, a \
                corrected mistake, or a human-stated preference; don't store live fleet state \
                (that comes from fleet_status).",
            input_schema: obj(
                json!({
                    "repo": { "type": "string", "description": "Repo name or id (see list_repos)." },
                    "content": { "type": "string", "description": "The complete new notes (markdown). Replaces the previous notes entirely." }
                }),
                &["repo", "content"],
            ),
        },
        ToolDef {
            name: "fleet_history",
            description: "Search the orchestration journal: every past mutating action (spawns, \
                sends, merges, notes writes) with parameters and outcome, across all sessions. \
                Use it to answer 'what happened with X' or to explain fleet state you can't \
                account for. since_last_session=true returns the cold-start recap window (also \
                embedded in your first fleet_status as since_you_last_looked).",
            input_schema: obj(
                json!({
                    "query": { "type": "string", "description": "Substring to search (action names, repos, parameters, outcomes)." },
                    "since_last_session": { "type": "boolean", "description": "Return everything since the previous session began instead of searching." },
                    "limit": { "type": "integer", "description": "Max entries, up to 200 (default 50)." }
                }),
                &[],
            ),
        },
        ToolDef {
            name: "playbook_save",
            description: "Draft a playbook after a goal completes: the goal pattern, per-repo \
                steps, worker prompts that worked, verification steps, and failure modes hit. \
                Saved as a DRAFT that is inert until the human approves it (repomon playbooks \
                approve <name>); saving over an approved playbook stashes a pending revision \
                and the approved text stays live. Max 16 KB; kebab-case names.",
            input_schema: obj(
                json!({
                    "name": { "type": "string", "description": "Stable kebab-case name, e.g. release-all-changed-repos (1-64 chars of [A-Za-z0-9._-])." },
                    "content": { "type": "string", "description": "The playbook markdown: pattern, steps, prompts, verification, failure modes." }
                }),
                &["name", "content"],
            ),
        },
        ToolDef {
            name: "playbook_search",
            description: "Search APPROVED playbooks (drafts never appear). Call before planning \
                any multi-lane or multi-step goal; when one matches, follow it and tell the \
                human which playbook you're using. If reality deviates, save a revised draft \
                with playbook_save rather than silently diverging.",
            input_schema: obj(
                json!({
                    "query": { "type": "string", "description": "Substring over names and content, e.g. 'release' or 'fix CI'." }
                }),
                &["query"],
            ),
        },
        ToolDef {
            name: "approval_allow",
            description: "Allowlist a routine Bash command pattern for a repo, after explicit \
                human agreement: the daemon will then auto-approve matching permission dialogs \
                (they stop reaching anyone). The rule is held until a human approves it in \
                Repomon; the result carries an approval_id to check with \
                pending_approval_status. Force-push / rm -rf / reset --hard always escalate \
                regardless.",
            input_schema: obj(
                json!({
                    "repo": { "type": "string", "description": "Repo name the rule applies to." },
                    "pattern": { "type": "string", "description": "The command pattern from approve_agent's proposal (first two tokens, e.g. 'cargo test')." }
                }),
                &["repo", "pattern"],
            ),
        },
        ToolDef {
            name: "pending_approval_status",
            description: "Check an action Repomon is holding for the human (from delete_lane, \
                merge_lane or approval_allow): pending, approved (with the result), failed, \
                rejected or expired. Read-only.",
            input_schema: obj(
                json!({
                    "id": { "type": "string", "description": "The approval_id a held tool result gave you." }
                }),
                &["id"],
            ),
        },
        ToolDef {
            name: "approval_rules",
            description: "List the confirmed per-repo approval rules (patterns the daemon \
                auto-approves). Use to answer 'what gets auto-approved?' or before proposing a \
                new rule.",
            input_schema: obj(json!({}), &[]),
        },
        ToolDef {
            name: "wait_for_change",
            description: "Block until the fleet meaningfully changes (a status/attention edge) or \
                the timeout elapses, then return the deltas. This is how you watch agents without \
                busy-polling: announce you'll watch, call this, report what changed. until: \
                'any' (default) or 'needs_you' to wake only when an agent needs you.",
            input_schema: obj(
                json!({
                    "timeout_secs": { "type": "integer", "description": "Max wait, 1-120 (default 60)." },
                    "until": { "type": "string", "enum": ["any", "needs_you"], "description": "Wake condition (default any)." },
                    "lanes": { "type": "array", "items": { "type": "integer" }, "description": "Only watch these lane ids (optional)." }
                }),
                &[],
            ),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::AgentDigest;

    /// The model picks the agent name; only names the daemon offers may be forwarded.
    #[test]
    fn only_offered_agents_count_as_known() {
        let choice = |name: &str| AgentChoice {
            name: name.into(),
            command: name.into(),
            detected: true,
            custom: false,
            default: false,
        };
        let choices = [choice("claude-code"), choice("codex"), choice("my-wrapper")];
        assert!(known_agent_name("my-wrapper", &choices));
        assert!(known_agent_name("codex", &choices));
        assert!(!known_agent_name("touch /tmp/pwned; exec sh", &choices));
        assert!(!known_agent_name("/tmp/evil", &choices));
        assert!(!known_agent_name("", &choices));
    }

    /// The persona must describe repository notes and journal tools as the fleet memory workflow.
    #[test]
    fn persona_documents_fleet_history() {
        assert!(
            crate::PERSONA.contains("fleet_history"),
            "persona never mentions fleet_history"
        );
        assert!(
            crate::PERSONA.contains("since_you_last_looked"),
            "persona never mentions the recap block"
        );
    }

    /// The persona must teach the playbook cycle: search before multi-lane goals, draft after
    /// completed ones, human approval gates everything.
    #[test]
    fn persona_documents_playbooks() {
        assert!(
            crate::PERSONA.contains("playbook_search"),
            "persona never mentions playbook_search"
        );
        assert!(
            crate::PERSONA.contains("playbook_save"),
            "persona never mentions playbook_save"
        );
    }

    /// The unattended addendum must set the report-and-recommend posture and name the
    /// refused tools, since the server hard-refuses them.
    #[test]
    fn unattended_addendum_documents_the_bounds() {
        assert!(crate::UNATTENDED_ADDENDUM.contains("merge_lane"));
        assert!(crate::UNATTENDED_ADDENDUM.contains("RECOMMEND"));
        assert!(crate::UNATTENDED_ADDENDUM.contains("briefing"));
    }

    /// The persona must teach the approval-policy loop and its hard limits.
    #[test]
    fn persona_documents_approval_policy() {
        assert!(
            crate::PERSONA.contains("approval_allow"),
            "persona never mentions approval_allow"
        );
        assert!(
            crate::PERSONA.contains("always escalate"),
            "persona must state the always-escalate guarantee"
        );
    }

    #[test]
    fn persona_documents_repo_notes() {
        assert!(
            crate::PERSONA.contains("repo_notes"),
            "persona never mentions repo_notes"
        );
        assert!(
            crate::PERSONA.contains("repo_notes_write"),
            "persona never mentions repo_notes_write"
        );
        assert!(
            !crate::PERSONA.contains("treat them as the team's long-term memory"),
            "mnemind must be secondary to repo notes now"
        );
    }

    fn lane(id: i64, repo: &str, status: &str, attention: Attention) -> LaneDigest {
        LaneDigest {
            lane_id: id,
            repo: repo.into(),
            branch: "b".into(),
            dirty: "clean".into(),
            pinned: false,
            role: None,
            agent: Some(AgentDigest {
                kind: "claude".into(),
                status: status.into(),
                attention,
                headline: None,
                idle_secs: 0,
                external: false,
                inferred: false,
                stalled: false,
                gate: None,
                window: Some("lane-1".into()),
                pending_prompt: None,
            }),
            extra_agents: 0,
            active_agents: 1,
        }
    }

    fn agent_sess(external: bool, window: Option<&str>) -> AgentSession {
        AgentSession {
            id: 1,
            agent: repomon_core::model::AgentKind::ClaudeCode,
            repo_id: 1,
            worktree_id: Some(1),
            started_at: Utc::now(),
            last_activity_at: Utc::now(),
            ended_at: None,
            manifest_path: std::path::PathBuf::from("/tmp/x.jsonl"),
            tool_call_count: 0,
            title: None,
            status: repomon_core::model::AgentStatus::Waiting,
            external,
            session_id: None,
            resume_at: None,
            inferred: false,
            tmux_window: window.map(str::to_string),
            last_message: None,
            pending_prompt: None,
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

    #[test]
    fn target_window_picks_primary_and_refuses_unmanaged() {
        assert_eq!(
            target_window(None, Some("lane-2-3".into())).unwrap(),
            "lane-2-3"
        );

        let managed = agent_sess(false, Some("lane-7-2"));
        assert_eq!(target_window(Some(&managed), None).unwrap(), "lane-7-2");
        // Refuse an external session (do not auto-act on the user's own claude).
        assert!(target_window(Some(&agent_sess(true, Some("lane-7"))), None).is_err());
        // Refuse a windowless session, and a lane with no session at all.
        assert!(target_window(Some(&agent_sess(false, None)), None).is_err());
        assert!(target_window(None, None).is_err());
    }

    #[test]
    fn diff_detects_a_needs_you_transition() {
        let base = vec![lane(1, "r", "running", Attention::None)];
        let cur = vec![lane(1, "r", "waiting", Attention::Permission)];
        let d = diff(&base, &cur, None);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].from, "running");
        assert_eq!(d[0].to, "waiting");
        assert_eq!(d[0].attention, Attention::Permission);
        assert!(d[0].needs_you);
    }

    #[test]
    fn diff_reports_added_and_removed_lanes() {
        let base = vec![lane(1, "r", "running", Attention::None)];
        let cur = vec![lane(2, "r", "running", Attention::None)];
        let d = diff(&base, &cur, None);
        assert!(d.iter().any(|x| x.lane_id == 2 && x.from == "absent"));
        assert!(d.iter().any(|x| x.lane_id == 1 && x.to == "gone"));
    }

    #[test]
    fn diff_honors_the_lane_filter() {
        let base = vec![lane(1, "r", "running", Attention::None)];
        let cur = vec![lane(1, "r", "waiting", Attention::Decision)];
        assert!(diff(&base, &cur, Some(&[2])).is_empty());
        assert_eq!(diff(&base, &cur, Some(&[1])).len(), 1);
    }

    /// A held call tells the controller that a human approval is pending and how to check it,
    /// with nothing to pass back: the old token is gone.
    #[test]
    fn a_held_call_reports_a_pending_approval_and_how_to_check_it() {
        let resp = json!({
            "held": true,
            "pending_approval": {
                "id": "pa-1",
                "status": "pending",
                "summary": "Delete lane 7 (api on feat)",
                "expires_at": "2026-12-06T12:15:00Z",
            }
        });
        let out = held_result(&resp, "deleted").unwrap();
        assert_eq!(out["pending_approval"], true);
        assert_eq!(out["approval_id"], "pa-1");
        assert_eq!(out["status"], "pending");
        assert_eq!(out["summary"], "Delete lane 7 (api on feat)");
        let instructions = out["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("Nothing has been deleted"),
            "{instructions}"
        );
        assert!(
            instructions.contains("pending_approval_status"),
            "{instructions}"
        );
        assert!(instructions.contains("pa-1"), "{instructions}");
        assert!(
            instructions.contains("2026-12-06T12:15:00Z"),
            "{instructions}"
        );
        assert!(out.get("token").is_none() && out.get("confirm_token").is_none());
    }

    #[test]
    fn a_call_the_daemon_ran_is_not_reported_as_held() {
        assert!(held_result(&json!({ "message": "merged" }), "merged").is_none());
        assert!(held_result(&json!(null), "deleted").is_none());
        assert!(held_result(&json!({ "held": "yes" }), "deleted").is_none());
    }

    #[test]
    fn the_catalog_offers_the_status_check_and_no_confirm_tokens() {
        let catalog = tool_catalog();
        assert!(catalog.iter().any(|t| t.name == "pending_approval_status"));
        for name in ["delete_lane", "merge_lane", "approval_allow"] {
            let tool = catalog.iter().find(|t| t.name == name).unwrap();
            assert!(
                tool.input_schema["properties"].get("confirm").is_none(),
                "{name} still takes a confirm token"
            );
            assert!(
                tool.description.contains("pending_approval_status"),
                "{name} does not say how to check the outcome"
            );
        }
    }

    #[test]
    fn approve_key_decoding() {
        assert_eq!(approve_key(None).unwrap().0, "Enter");
        assert_eq!(approve_key(Some(&json!("yes"))).unwrap().0, "Enter");
        assert_eq!(approve_key(Some(&json!("no"))).unwrap().0, "Escape");
        assert_eq!(approve_key(Some(&json!(2))).unwrap().0, "2");
        assert_eq!(approve_key(Some(&json!("3"))).unwrap().0, "3");
        assert!(approve_key(Some(&json!("maybe"))).is_err());
    }

    #[test]
    fn tally_counts_by_attention() {
        let lanes = vec![
            lane(1, "r", "running", Attention::None),
            lane(2, "r", "waiting", Attention::Permission),
            lane(3, "r", "waiting", Attention::Decision),
        ];
        let t = tally(&lanes);
        assert_eq!(t["running"], 1);
        assert_eq!(t["needs_you"], 2);
        assert_eq!(t["permission"], 1);
        assert_eq!(t["decision"], 1);
    }

    #[test]
    fn transcript_limit_clamps_to_1_and_50() {
        assert_eq!(clamp_transcript_limit(None), 12);
        assert_eq!(clamp_transcript_limit(Some(0)), 1);
        assert_eq!(clamp_transcript_limit(Some(999)), 50);
        assert_eq!(clamp_transcript_limit(Some(30)), 30);
    }

    #[test]
    fn max_chars_clamps_to_100_and_2000() {
        assert_eq!(clamp_max_chars(None), 500);
        assert_eq!(clamp_max_chars(Some(1)), 100);
        assert_eq!(clamp_max_chars(Some(50_000)), 2000);
        assert_eq!(clamp_max_chars(Some(750)), 750);
    }

    #[test]
    fn budget_drop_keeps_everything_under_budget() {
        assert_eq!(drop_oldest_for_budget(&[100, 200, 300], 24_000), 0);
        assert_eq!(drop_oldest_for_budget(&[], 24_000), 0);
    }

    #[test]
    fn budget_drop_removes_oldest_items_first() {
        // Three 10_000-char items (oldest first) exceed a 24_000 budget; the oldest one item
        // must go, leaving the two newest (20_000 <= 24_000).
        let lens = [10_000, 10_000, 10_000];
        assert_eq!(drop_oldest_for_budget(&lens, 24_000), 1);
    }

    #[test]
    fn budget_drop_never_underflows_past_the_last_item() {
        // Even if every item is oversized, we stop once nothing is left to drop rather than
        // underflowing the running total.
        let lens = [50_000, 50_000];
        assert_eq!(drop_oldest_for_budget(&lens, 24_000), 2);
    }

    #[test]
    fn last_lines_keeps_only_the_tail() {
        let s = "1\n2\n3\n4\n5";
        assert_eq!(last_lines(s, 3, 100), "3\n4\n5");

        assert_eq!(last_lines(s, 100, 100), s);
    }

    #[test]
    fn last_lines_caps_chars_keeping_the_most_recent_tail() {
        let s = "aaaa\nbbbb\ncccc";
        let capped = last_lines(s, 10, 5);
        assert_eq!(capped.chars().count(), 5);
        assert!(capped.ends_with("cccc"));
    }

    #[test]
    fn shape_pane_returns_text_with_no_error_on_success() {
        let (pane, pane_error) = shape_pane(Ok("last 40 lines".into()));
        assert_eq!(pane, Some("last 40 lines".into()));
        assert_eq!(pane_error, None);
    }

    #[test]
    fn shape_pane_degrades_to_null_pane_and_a_reason_on_failure() {
        // The crash-debugging case this finding is about: the window is gone, but the caller
        // should still get pane: null + why, not lose the whole read_agent response over it.
        let (pane, pane_error) = shape_pane(Err(
            "the lane's active session has no tmux window to target".into(),
        ));
        assert_eq!(pane, None);
        assert_eq!(
            pane_error,
            Some("the lane's active session has no tmux window to target".into())
        );
    }
}
