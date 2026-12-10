//! Exposes daemon operations as provider-independent MCP tools over stdio.

pub mod agent;
pub mod fleet;
pub mod mcp;
pub mod policy;
pub mod server;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};

/// The orchestrator persona / system prompt shipped with repomind, passed to `claude` via
/// `--append-system-prompt` by the launcher.
pub const PERSONA: &str = include_str!("../assets/repomind.md");

/// Appended to [`PERSONA`] for headless standing/triage runs. The server enforces the hard
/// rules (merge_lane/delete_lane refuse in unattended mode); this addendum sets expectations
/// so the model plans within them instead of bumping into refusals.
pub const UNATTENDED_ADDENDUM: &str = "\n\n## Unattended run\n\nThis is a bounded, unattended \
standing run: no human is watching, and your final message is delivered as a notification \
(phone lock screen sized). Rules:\n\n\
- You cannot merge_lane or delete_lane here (the server refuses them). Verify merge-ready \
work with lane_diff and RECOMMEND the action instead.\n\
- Prefer observing and reporting over acting; act only when the goal explicitly asks for it \
and stay well inside the action cap.\n\
- Never wait on wait_for_change for long stretches; do the task, then stop.\n\
- End with a compact briefing (2-6 short lines): what you saw, what you did, what needs the \
human and your recommendation.";

/// The env value that selects the restricted worker catalog.
pub const MCP_MODE_AGENT: &str = "agent";
/// The env value controllers are launched with. Explicit rather than implied by absence, so a
/// controller window that inherits a stray `REPOMON_MCP_MODE` from its parent still gets the
/// catalog it was launched for.
pub const MCP_MODE_ORCHESTRATOR: &str = "orchestrator";

/// Which tool catalog a server process serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogMode {
    /// The restricted worker surface (`agent::agent_tool_catalog`).
    Worker,
    /// The full fleet catalog, with the policy layer in front of it.
    Full,
}

impl CatalogMode {
    /// Resolve the catalog from a raw `REPOMON_MCP_MODE` value. Only an explicit `orchestrator`
    /// opens the full fleet catalog; `agent`, an unset variable and anything else get the worker
    /// surface.
    ///
    /// Failing closed matters because the bridge is also registered in user-global config files
    /// (Cursor's and Antigravity's) with no environment of its own, so a session the user starts
    /// in any repository, outside Repomon, reaches it with nothing set. Every controller Repomon
    /// launches names `orchestrator` explicitly.
    pub fn from_env_value(raw: Option<&str>) -> CatalogMode {
        match raw.map(|v| v.trim().to_ascii_lowercase()) {
            Some(v) if v == MCP_MODE_ORCHESTRATOR => CatalogMode::Full,
            _ => CatalogMode::Worker,
        }
    }
}

/// The variable a controller's bridge finds its daemon-minted credential in. Mirrors the
/// daemon's `roles::CONTROLLER_TOKEN_ENV`.
pub const CONTROLLER_TOKEN_ENV: &str = "REPOMON_MCP_CONTROLLER_TOKEN";

/// What a controller launched without a credential is told: by an older Repomon, or by hand.
pub const NO_CREDENTIAL_NOTICE: &str = "Repomon: this controller was launched without a \
controller credential (it was probably started by an older version of Repomon), so it has only \
the worker tools: it can read the fleet but not steer it. Ask the human to restart the \
controller (stop repomind and start it again) to get the fleet tools back.";

/// How to run the server.
pub struct Options {
    /// The daemon socket to connect to.
    pub socket: PathBuf,
}

fn present(raw: Option<String>) -> Option<String> {
    raw.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// What the bridge tells the daemon it is. A controller presents its credential; a worker its
/// identity; anything else asks to be restricted, so a bridge never holds the rights of a plain
/// local client (the TUI and desktop), whatever launched it.
pub fn identify_params(
    requested: CatalogMode,
    identity: Option<&str>,
    controller: Option<&str>,
) -> serde_json::Value {
    let mut params = serde_json::Map::new();
    if requested == CatalogMode::Full {
        if let Some(token) = controller {
            params.insert("controller_token".into(), token.into());
        }
    }
    if let Some(token) = identity {
        params.insert("identity_token".into(), token.into());
    }
    if params.is_empty() {
        params.insert("restricted".into(), true.into());
    }
    serde_json::Value::Object(params)
}

/// How many times `client.identify` is tried when the daemon gives no answer at all.
const IDENTIFY_ATTEMPTS: u32 = 14;

/// Which catalog to serve once the daemon has answered `client.identify`. The full catalog
/// needs both the request (`REPOMON_MCP_MODE=orchestrator`) and the daemon's confirmation that
/// the credential is a live controller's; anything short of that is the worker surface, with a
/// notice saying why.
pub fn catalog_after_identify(
    requested: CatalogMode,
    had_credential: bool,
    answer: Result<&serde_json::Value, String>,
) -> (CatalogMode, Option<String>) {
    let daemon_notice = |v: &serde_json::Value| {
        v.get("notice")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    match requested {
        CatalogMode::Worker => (CatalogMode::Worker, answer.ok().and_then(daemon_notice)),
        CatalogMode::Full if !had_credential => {
            (CatalogMode::Worker, Some(NO_CREDENTIAL_NOTICE.to_string()))
        }
        CatalogMode::Full => match answer {
            Ok(v) if v.get("role").and_then(serde_json::Value::as_str) == Some("controller") => {
                (CatalogMode::Full, None)
            }
            Ok(v) => (
                CatalogMode::Worker,
                Some(format!(
                    "Repomon: the daemon did not confirm this controller ({}), so it has only \
                     the worker tools. Ask the human to restart the controller (stop repomind \
                     and start it again) to get the fleet tools back.",
                    daemon_notice(v).unwrap_or_else(|| "no reason given".to_string())
                )),
            ),
            Err(error) => (
                CatalogMode::Worker,
                Some(format!(
                    "Repomon: the daemon could not confirm this controller ({error}), so it has \
                     only the worker tools. Ask the human to restart the controller once the \
                     daemon is up to date."
                )),
            ),
        },
    }
}

/// Fill this process's PATH executable cache at once and then periodically, from a detached task
/// whose scans run off the async runtime. Returns without waiting for any scan, so a PATH
/// directory that stopped answering never delays the server.
fn start_path_executables_cache<F>(refresh: F) -> tokio::task::JoinHandle<()>
where
    F: Fn() + Send + Sync + 'static,
{
    repomon_core::agent::approval::spawn_path_executables_refresher(
        refresh,
        repomon_core::agent::approval::PATH_EXECUTABLES_REFRESH_PERIOD,
    )
}

/// Connect to the daemon (retrying briefly, since the launcher may have just started it), bring
/// up the fleet poller, and serve MCP over stdio until the client closes stdin.
pub async fn serve_stdio(opts: Options) -> Result<()> {
    // Approval learning reads Bash dialogs with `approval::dialog_command`, which holds any
    // dialog with a description line until this process's PATH executable cache is filled.
    // Fill it here too, detached and off the runtime, before connecting.
    start_path_executables_cache(repomon_core::agent::approval::refresh_path_executables_cache);
    let client = repomon_core::launch::connect_with_backoff(
        &opts.socket,
        repomon_core::launch::DEFAULT_DAEMON_CONNECT_TIMEOUT,
    )
    .await
    .with_context(|| format!("connecting to repomon daemon at {}", opts.socket.display()))?;
    let requested = CatalogMode::from_env_value(std::env::var("REPOMON_MCP_MODE").ok().as_deref());
    let identity = present(std::env::var("REPOMON_MCP_IDENTITY_TOKEN").ok());
    let controller = present(std::env::var(CONTROLLER_TOKEN_ENV).ok());
    // Identify before anything else uses the connection, the fleet poller included: the
    // daemon judges every later call on it by the role this settles.
    let params = identify_params(requested, identity.as_deref(), controller.as_deref());
    // A failed call is not an answer: on a starved machine it may only be a slow daemon, and
    // giving up would leave a live controller on the worker tools for the life of this process.
    // An answer from the daemon settles it at once, a refusal included (an older daemon has no
    // such method). A timeout or a dropped socket is retried with a growing pause, for about a
    // minute in all, since the client's tools are not usable without the daemon anyway.
    let mut answer = Err(String::new());
    let mut pause = std::time::Duration::from_millis(500);
    for attempt in 0..IDENTIFY_ATTEMPTS {
        match client.identify(params.clone()).await {
            Ok(value) => {
                answer = Ok(value);
                break;
            }
            Err(error) => {
                let refused = error
                    .downcast_ref::<repomon_core::protocol::RpcError>()
                    .is_some();
                answer = Err(format!("{error:#}"));
                if refused || attempt + 1 == IDENTIFY_ATTEMPTS {
                    break;
                }
                tracing::warn!(attempt, "client.identify got no answer; retrying");
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(std::time::Duration::from_secs(5));
            }
        }
    }
    let (mode, notice) = catalog_after_identify(
        requested,
        requested == CatalogMode::Full && controller.is_some(),
        answer.as_ref().map_err(Clone::clone),
    );
    if let Some(notice) = &notice {
        tracing::warn!("{notice}");
    }
    let fleet = fleet::Fleet::start(client.clone(), opts.socket.clone()).await;
    if mode == CatalogMode::Worker {
        tracing::info!("managed-agent mcp server ready");
        let server = Arc::new(agent::AgentServer::with_notice(
            client,
            fleet,
            identity.unwrap_or_default(),
            notice,
        ));
        return mcp::run_stdio(server, "repomon", env!("CARGO_PKG_VERSION")).await;
    }
    let policy = policy::Policy::from_env();
    tracing::info!(
        autonomy = policy.autonomy.as_str(),
        max_agents = policy.max_concurrent_agents,
        "repomind mcp server ready"
    );
    let server = Arc::new(server::Server::new(client, fleet, policy));
    mcp::run_stdio(server, "repomon", env!("CARGO_PKG_VERSION")).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only an explicit `orchestrator` opens the full catalog. Unset, empty, misspelled or
    /// `agent` all get the worker surface: a bridge started outside Repomon must not be handed
    /// the fleet.
    #[test]
    fn catalog_mode_is_full_only_for_an_explicit_orchestrator() {
        for full in ["orchestrator", "Orchestrator", " orchestrator "] {
            assert_eq!(
                CatalogMode::from_env_value(Some(full)),
                CatalogMode::Full,
                "{full:?}"
            );
        }
        assert_eq!(CatalogMode::from_env_value(None), CatalogMode::Worker);
        for worker in ["", "agent", "Agent", " agent ", "whatever", "orchestrate"] {
            assert_eq!(
                CatalogMode::from_env_value(Some(worker)),
                CatalogMode::Worker,
                "{worker:?}"
            );
        }
    }

    #[test]
    fn a_controller_presents_its_credential_and_identity() {
        let p = identify_params(CatalogMode::Full, Some("id"), Some("cred"));
        assert_eq!(p["controller_token"], "cred");
        assert_eq!(p["identity_token"], "id");
        assert!(p.get("restricted").is_none());
    }

    /// A worker never forwards a controller credential, even one it inherited.
    #[test]
    fn a_worker_presents_only_its_identity() {
        let p = identify_params(CatalogMode::Worker, Some("id"), Some("cred"));
        assert!(p.get("controller_token").is_none());
        assert_eq!(p["identity_token"], "id");
    }

    /// A bridge with nothing to present (Cursor's global entry, a controller from an older
    /// daemon) asks to be restricted rather than looking like the TUI.
    #[test]
    fn a_bridge_with_nothing_asks_to_be_restricted() {
        for mode in [CatalogMode::Worker, CatalogMode::Full] {
            let p = identify_params(mode, None, None);
            assert_eq!(p, serde_json::json!({ "restricted": true }));
        }
    }

    #[test]
    fn the_full_catalog_needs_the_daemon_to_confirm_the_controller() {
        let confirmed = serde_json::json!({ "role": "controller" });
        assert_eq!(
            catalog_after_identify(CatalogMode::Full, true, Ok(&confirmed)),
            (CatalogMode::Full, None)
        );
        // The variable alone is not enough.
        let demoted = serde_json::json!({ "role": "agent", "notice": "credential revoked" });
        let (mode, notice) = catalog_after_identify(CatalogMode::Full, true, Ok(&demoted));
        assert_eq!(mode, CatalogMode::Worker);
        let notice = notice.unwrap();
        assert!(notice.contains("credential revoked"), "{notice}");
        assert!(notice.contains("restart the controller"), "{notice}");
        let (mode, notice) =
            catalog_after_identify(CatalogMode::Full, true, Err("method not found".into()));
        assert_eq!(mode, CatalogMode::Worker);
        assert!(notice.unwrap().contains("method not found"));
        // A worker is never promoted by whatever the daemon answers.
        assert_eq!(
            catalog_after_identify(CatalogMode::Worker, true, Ok(&confirmed)).0,
            CatalogMode::Worker
        );
    }

    /// A controller window from before the upgrade has no credential: worker tools, and a notice
    /// telling the human what to do, rather than a crash or a hang.
    #[test]
    fn a_controller_without_a_credential_degrades_with_a_notice() {
        let (mode, notice) = catalog_after_identify(
            CatalogMode::Full,
            false,
            Ok(&serde_json::json!({ "role": "agent" })),
        );
        assert_eq!(mode, CatalogMode::Worker);
        assert_eq!(notice.as_deref(), Some(NO_CREDENTIAL_NOTICE));
    }

    /// Approval learning in this process needs its own PATH executable cache: without one,
    /// every Bash dialog with a description line reads as no command and its verdict is never
    /// recorded. Starting the fill must not wait for the scan, and once the scan lands the
    /// dialog's command is read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn path_cache_fill_is_detached_and_enables_dialog_commands() {
        use repomon_core::agent::approval;
        use repomon_core::agent::prompt::PendingDialog;
        use std::time::{Duration, Instant};

        let dialog: PendingDialog = serde_json::from_value(serde_json::json!({
            "title": "Bash command",
            "question": "Do you want to proceed?",
            "body": ["cargo build", "Build the workspace"],
            "options": [],
        }))
        .unwrap();
        assert_eq!(
            approval::dialog_command(&dialog),
            None,
            "unfilled cache holds"
        );

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let started = Instant::now();
        let refresher = start_path_executables_cache(move || {
            // A scan that has not answered yet.
            let _ = release_rx.lock().unwrap().recv();
            approval::set_path_executables_cache(["cargo".to_string()].into_iter().collect());
        });
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(approval::dialog_command(&dialog), None);

        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while approval::dialog_command(&dialog).is_none() {
            assert!(Instant::now() < deadline, "the cache was never filled");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            approval::dialog_command(&dialog).as_deref(),
            Some("cargo build")
        );
        refresher.abort();
    }
}
