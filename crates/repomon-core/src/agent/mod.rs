//! Provides platform session runtimes and agent monitors, combining transcript evidence with
//! managed-window liveness.

pub mod antigravity;
pub mod approval;
pub mod attention;
pub mod backend;
pub mod claude;
pub mod codex_content;
pub mod conversation;
pub mod conversation_activity;
pub mod gate;
pub mod limit;
pub mod opencode;
pub mod prompt;
pub mod repomail;
pub mod supervision;
pub mod text;
pub mod tmux;
pub mod tmux_socket;
pub mod usage;
pub mod windows;

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::model::{AgentKind, AgentStatus};

pub use backend::{
    AttachCommand, ByteStream, ByteStreamEvent, CaptureOpts, Cursor, OwnerState, ScrollEvent,
    SessionBackend, SpawnSpec, WindowActivity,
};
pub use claude::TranscriptSummary;
pub use limit::{LimitMenu, UsageLimit, detect_usage_limit, menu_select_keys};
pub use tmux::{
    ResolvedTmux, TmuxRuntime, WindowMeta, WindowStarts, resolve_tmux_from, resolve_tmux_uncached,
    resolved_tmux, shell_quote, tmux_doctor_for_platform, tmux_program,
};
pub use usage::{
    AccountUsage, UsageRefreshReason, UsageRefreshResult, UsageRefreshed, UsageRefreshedReason,
    UsageReport, UsageWindow, parse_antigravity_usage, parse_codex_status, parse_usage,
};
#[cfg(windows)]
pub use windows::WindowsBackend;

/// How recently a file must have changed for its agent to count as "running".
const ACTIVE_WINDOW: Duration = Duration::from_secs(120);

/// A read-only monitor that summarizes an agent's session for a given worktree.
pub trait AgentMonitor: Send + Sync {
    /// Which agent kind this monitor observes.
    fn kind(&self) -> AgentKind;
    /// Summarize the agent's session running in `cwd`, if any.
    fn summary_for(&self, cwd: &Path) -> Option<TranscriptSummary>;
}

/// The monitors the daemon consults, in priority order.
pub fn default_monitors() -> Vec<Box<dyn AgentMonitor>> {
    vec![
        Box::new(ClaudeMonitor),
        Box::new(AiderMonitor),
        Box::new(CodexMonitor),
        Box::new(HermesMonitor),
        Box::new(OpenCodeMonitor),
        Box::new(AntigravityMonitor),
    ]
}

/// Whether `recorded`, a working directory an agent wrote down, is the lane folder `lane`.
///
/// An agent's records name every folder it was ever run in. Resolving each one to compare it
/// reads folders that have nothing to do with the fleet: `~/Downloads` and its permission prompt
/// on a Mac, or a drive that is not answering. A symlink can spell the same folder differently,
/// but then the last component is still the same, so only those are resolved.
pub(crate) fn same_folder(recorded: &Path, lane: &Path) -> bool {
    if recorded == lane {
        return true;
    }
    let resolve = |p: &Path| {
        if crate::fs_health::responsive(p) {
            p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
        } else {
            p.to_path_buf()
        }
    };
    let wanted = resolve(lane);
    if recorded == wanted {
        return true;
    }
    let name = recorded.file_name();
    (name == lane.file_name() || name == wanted.file_name()) && resolve(recorded) == wanted
}

/// Summarize a worktree's agent by trying each monitor in turn.
pub fn summary_for(cwd: &Path) -> Option<TranscriptSummary> {
    default_monitors()
        .into_iter()
        .find_map(|m| m.summary_for(cwd))
}

/// Monitors Claude Code sessions (rich status from transcripts).
#[derive(Debug, Clone, Default)]
pub struct ClaudeMonitor;

impl AgentMonitor for ClaudeMonitor {
    fn kind(&self) -> AgentKind {
        AgentKind::ClaudeCode
    }
    fn summary_for(&self, cwd: &Path) -> Option<TranscriptSummary> {
        claude::summary_for(cwd)
    }
}

/// Monitors Aider via its repo-local chat history file.
#[derive(Debug, Clone, Default)]
pub struct AiderMonitor;

impl AgentMonitor for AiderMonitor {
    fn kind(&self) -> AgentKind {
        AgentKind::Aider
    }
    fn summary_for(&self, cwd: &Path) -> Option<TranscriptSummary> {
        // Aider records the conversation to `.aider.chat.history.md` in the working dir.
        let history = cwd.join(".aider.chat.history.md");
        activity_summary(AgentKind::Aider, &history)
    }
}

/// Best-effort Codex monitor. Codex's on-disk session format isn't stable enough to parse
/// reliably yet, so this returns `None` and the daemon relies on the tmux-alive fallback for
/// repomon-spawned Codex agents. See `docs/agents.md`.
#[derive(Debug, Clone, Default)]
pub struct CodexMonitor;

impl AgentMonitor for CodexMonitor {
    fn kind(&self) -> AgentKind {
        AgentKind::Codex
    }
    fn summary_for(&self, _cwd: &Path) -> Option<TranscriptSummary> {
        None
    }
}

/// Hermes keeps its durable conversation state in a private SQLite schema. Repomon relies on
/// managed-window liveness until that schema exposes a stable read API.
#[derive(Debug, Clone, Default)]
pub struct HermesMonitor;

impl AgentMonitor for HermesMonitor {
    fn kind(&self) -> AgentKind {
        AgentKind::Hermes
    }

    fn summary_for(&self, _cwd: &Path) -> Option<TranscriptSummary> {
        None
    }
}

/// Monitors OpenCode through its read-only SQLite session store.
#[derive(Debug, Clone, Default)]
pub struct OpenCodeMonitor;

impl AgentMonitor for OpenCodeMonitor {
    fn kind(&self) -> AgentKind {
        AgentKind::OpenCode
    }

    fn summary_for(&self, cwd: &Path) -> Option<TranscriptSummary> {
        opencode::summary_for(cwd)
    }
}

/// Monitors Antigravity through its stable cwd-to-conversation cache.
#[derive(Debug, Clone, Default)]
pub struct AntigravityMonitor;

impl AgentMonitor for AntigravityMonitor {
    fn kind(&self) -> AgentKind {
        AgentKind::Antigravity
    }

    fn summary_for(&self, cwd: &Path) -> Option<TranscriptSummary> {
        antigravity::summary_for(cwd)
    }
}

/// Build a coarse summary from a file's modification time: Running if it changed recently,
/// otherwise Idle. Used for agents whose detailed state we can't (yet) parse.
fn activity_summary(kind: AgentKind, manifest: &Path) -> Option<TranscriptSummary> {
    let mtime: DateTime<Utc> = std::fs::metadata(manifest)
        .and_then(|m| m.modified())
        .ok()?
        .into();
    let status = if Utc::now()
        .signed_duration_since(mtime)
        .to_std()
        .map(|d| d < ACTIVE_WINDOW)
        .unwrap_or(false)
    {
        AgentStatus::Running
    } else {
        AgentStatus::Idle
    };
    Some(TranscriptSummary {
        kind,
        manifest_path: manifest.to_path_buf(),
        cwd: None,
        last_activity: mtime,
        tool_call_count: 0,
        status,
        title: None,
        last_message: None,
        config_dir: None,
        session_id: None,
        ended_turn: true, // mtime-only monitors can't see turn boundaries; treat as finished turn to prevent false stalls
    })
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn same_folder_sees_through_a_symlink_and_leaves_other_folders_alone() {
        use super::same_folder;
        let places = tempfile::tempdir().unwrap();
        let real = places.path().join("real");
        std::fs::create_dir_all(real.join("repo")).unwrap();
        std::os::unix::fs::symlink(&real, places.path().join("link")).unwrap();
        let lane = real.join("repo").canonicalize().unwrap();

        assert!(same_folder(&lane, &lane));
        assert!(same_folder(&places.path().join("link/repo"), &lane));
        assert!(!same_folder(&real.join("other"), &lane));
        // A different last component is never the lane, and is not opened to find out: this
        // one is a named pipe with no writer, which would hang a read for ever.
        let pipe = places.path().join("Downloads");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        assert!(!same_folder(&pipe, &lane));
    }

    use super::*;

    #[test]
    fn aider_monitor_detects_recent_history() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".aider.chat.history.md"), "# chat\n").unwrap();
        let s = AiderMonitor.summary_for(dir.path()).expect("aider session");
        assert_eq!(s.kind, AgentKind::Aider);
        assert_eq!(s.status, AgentStatus::Running);
    }

    /// An mtime-only monitor must mark the turn finished even while reporting recent activity,
    /// allowing pane evidence to distinguish background writes from an active turn.
    #[test]
    fn mtime_only_running_always_reports_a_finished_turn() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join(".aider.chat.history.md");
        std::fs::write(&history, "# chat\n").unwrap();
        let s = activity_summary(AgentKind::Aider, &history).expect("summary");
        assert_eq!(s.status, AgentStatus::Running);
        assert!(
            s.ended_turn,
            "an mtime-only monitor cannot see turn boundaries and must say so"
        );
    }

    #[test]
    fn aider_monitor_none_without_history() {
        let dir = tempfile::tempdir().unwrap();
        assert!(AiderMonitor.summary_for(dir.path()).is_none());
    }
}

pub mod conversation_queue;
