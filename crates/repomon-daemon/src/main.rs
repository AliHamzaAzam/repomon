//! Serves the JSON-RPC API over platform IPC with a persistent store and file watchers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand};
use repomon_core::transport::{self, Endpoint, IpcListener};
use repomon_core::{Config, Store, Watcher, config};
use repomon_daemon::{Ctx, socket::serve_listener};
use serde_json::json;
use tokio::time::{Duration, interval};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "repomond", version, about = "The repomon background daemon")]
struct Args {
    /// Override the socket path.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    /// Override the database path.
    #[arg(long)]
    data: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run as an MCP server over stdio for the repomind orchestrator. Connects to the running
    /// daemon as a client and exposes the fleet as MCP tools; logs go to stderr so stdout stays
    /// a clean protocol channel. Normally launched by `repomon orchestrate`, not by hand. The
    /// bundled `repomond-mcp` executable runs the same thing without the subcommand.
    Mcp,
}

fn main() {
    // Before any thread exists: a Finder/Dock launch (and a launchd service) hands the daemon a
    // stripped PATH, which would hide tmux and every agent binary from the whole process tree.
    // `set_var` is only sound while single-threaded, so this must precede the runtime.
    unsafe { repomon_daemon::path_env::repair_path_before_threads() };
    // Also before threads, and inherited by every agent the daemon starts.
    repomon_core::process::raise_open_file_limit();
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    // The daemon proper keeps its threads ahead of the compilers it supervises. A bridge is a
    // quiet stdio helper inside an agent's process tree and stays at the default. Guessing
    // "bridge" wrongly only costs the daemon this boost, so a plain argument scan is enough.
    let bridge = repomon_core::service::invoked_as_mcp_bridge()
        || std::env::args_os().skip(1).any(|arg| arg == "mcp");
    if !bridge {
        runtime.on_thread_start(repomon_core::process::prefer_interactive_scheduling);
    }
    let runtime = runtime
        .enable_all()
        .build()
        .expect("build the tokio runtime");
    runtime.block_on(run());
    // Dropping the runtime waits for every blocking task, and one reading a drive that stopped
    // answering never ends: the daemon then sat there after `daemon.shutdown`, its socket gone,
    // until it was killed. Everything that must be finished is finished by the time `run`
    // returns, so the rest gets a moment and is then left behind.
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
}

/// How long work still running at shutdown is given to end.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

async fn run() {
    let args = Args::parse();

    // The MCP bridge is a stdio protocol server: keep all logging on stderr and never run the
    // daemon setup below (it connects to the *already-running* daemon as a client). Two ways in:
    // the `mcp` subcommand every config written so far names, and the bundled `repomond-mcp`
    // executable, which exists so a bridge is not another `repomond` row in Activity Monitor.
    if matches!(args.command, Some(Command::Mcp)) || repomon_core::service::invoked_as_mcp_bridge()
    {
        run_mcp(args.socket).await;
        return;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // Windows only, and a no-op elsewhere: one priority class above the agents, so a machine
    // saturated by their builds still schedules the daemon. Children start at normal priority.
    repomon_core::agent::windows::raise_supervisor_priority();

    if let Some((before, after)) = repomon_core::process::open_file_limit_change() {
        tracing::debug!(before, after, "open-file soft limit");
    }

    let mut config = Config::load().unwrap_or_default();
    // Keep derived MCP connection settings aligned with the endpoint this daemon actually binds.
    if let Some(sock) = &args.socket {
        config.socket_path = Some(sock.clone());
    }
    let db = args.data.unwrap_or_else(config::db_path);
    let socket = config::socket_path(&config);

    // A release before this one created the config file, the database and the logs with default
    // modes, readable by every account on the machine. Close them before anything is served.
    repomon_core::private_fs::tighten_existing_state(&db);
    repomon_core::agent::tmux::sweep_secret_env_dir();

    let store = match Store::open(&db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("failed to open store at {}: {e}", db.display());
            std::process::exit(1);
        }
    };

    let ctx = Ctx::new(store, config, Some(db));

    let listener = match bind_before_startup(&socket, start_background_tasks(ctx.clone())).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("serve error: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = serve_listener(ctx, &socket, listener).await {
        eprintln!("serve error: {e}");
        std::process::exit(1);
    }
}

/// Binds before startup can spawn children, preventing listener inheritance before cloexec is set.
async fn bind_before_startup(
    socket: &Path,
    startup: impl std::future::Future<Output = ()>,
) -> std::io::Result<IpcListener> {
    let listener = transport::listen(&Endpoint::from_path(socket)).await?;
    startup.await;
    Ok(listener)
}

async fn start_background_tasks(ctx: Arc<Ctx>) {
    // Make the repomind home exist, be registered, and carry its controller lane. In a background
    // task for the same reason as the watcher below: a first run creates directories and runs
    // `git init`, and the socket should bind before any of that.
    {
        let ctx_r = ctx.clone();
        tokio::spawn(async move { repomon_daemon::repomind::start(&ctx_r).await });
    }

    // Bind the socket while recursive watcher setup runs in the background.
    {
        let ctx_w = ctx.clone();
        tokio::spawn(async move {
            let mut watcher = match Watcher::new() {
                Ok(w) => w,
                Err(e) => {
                    tracing::warn!("watcher init failed: {e}");
                    return;
                }
            };
            if let Ok(repos) = ctx_w.registry.list().await {
                for repo in repos {
                    if let Err(e) = watcher.watch_path(&repo.path) {
                        tracing::warn!("watch {}: {e}", repo.path.display());
                    }
                }
            }
            // Watch Claude Code transcripts so agent status (and "needs you") refreshes live.
            let projects = repomon_core::agent::claude::projects_root();
            if projects.exists() {
                let _ = watcher.watch_path(&projects);
            }
            let mut rx = watcher.subscribe();
            // Hand the watcher to the shared context so repo.add / repo.remove can watch / unwatch
            // a tree at runtime - otherwise the watch set only reflects startup, and a removed repo
            // keeps churning fsevents until the next restart.
            *ctx_w.watcher.lock().await = Some(watcher);
            loop {
                match forwarded(rx.recv().await) {
                    Forward::Change(change) => {
                        // Drop this worktree's cached git state so it re-walks (rate-limited) on
                        // the next list - the only thing that should trigger a fresh gix status
                        // walk. Off the runtime: it resolves every cached worktree path, and a
                        // slow disk here is what makes this task fall behind in the first place.
                        let lanes = ctx_w.lanes.clone();
                        let path = change.path.clone();
                        let _ = tokio::task::spawn_blocking(move || lanes.invalidate_state(&path))
                            .await;
                        ctx_w.broadcast(
                            "event.repo.changed",
                            json!({ "path": change.path.to_string_lossy(), "kind": format!("{:?}", change.kind) }),
                        );
                    }
                    Forward::Everything(missed) => {
                        tracing::warn!(
                            missed,
                            "repo watcher fell behind; treating every worktree as changed"
                        );
                        // Which trees the dropped changes named is not known, so every worktree
                        // on record has its cached state marked for a fresh walk.
                        if let Ok(metas) = ctx_w.store.list_lane_meta().await {
                            let lanes = ctx_w.lanes.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                for meta in metas {
                                    lanes.invalidate_state(&meta.worktree_path);
                                }
                            })
                            .await;
                        }
                        ctx_w.broadcast("event.repo.changed", json!({ "path": null }));
                    }
                    Forward::Stop => break,
                }
            }
        });
    }

    // Safety-net refresh hint, in case a filesystem event is ever missed.
    {
        let ctx_t = ctx.clone();
        tokio::spawn(async move {
            let mut tick = interval(Duration::from_secs(60));
            // After a stall, one hint: the default policy fires every tick that was missed in a
            // burst, and each one makes every client refetch the fleet.
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tick.tick().await;
                ctx_t.broadcast("event.repo.changed", json!({ "path": null }));
            }
        });
    }

    start_path_executables_cache(repomon_core::agent::approval::refresh_path_executables_cache);

    tokio::spawn(repomon_daemon::stream_output(ctx.clone()));

    // Clear unread pipe-panes so tmux cannot buffer their output indefinitely.
    // Legacy pipe cleanup cannot close control streams and does not gate RPC accept.
    tokio::spawn(repomon_daemon::bytes_stream::sweep(ctx.backend.clone()));

    // Stream the repomind orchestrator's pane to a watching command-center view (self-gates on a
    // running session + a watcher, so it's free until the orchestrator is opened).
    tokio::spawn(repomon_daemon::stream_orchestrator(ctx.clone()));

    // Remote-access bridge (companion apps over Tailscale) - only when explicitly enabled
    // and a token exists; without both, no network listener is ever opened.
    {
        let remote = ctx.config.read().await.remote.clone();
        if remote.enabled {
            match remote.bind {
                Some(bind) => {
                    if let Some(warning) =
                        repomon_core::config::remote_bind_exposure(&bind).warning(&bind)
                    {
                        tracing::warn!("{warning}");
                    }
                    // Seed authentication before accepting clients, under the mutation lock to
                    // avoid publishing stale state.
                    {
                        let _guard = ctx.remote_mutate_lock.lock().await;
                        if let Err(e) = repomon_daemon::rpc::refresh_remote_tokens(&ctx).await {
                            tracing::error!("failed to seed remote tokens: {e:?}");
                        }
                    }
                    let ctx_r = ctx.clone();
                    tokio::spawn(async move {
                        // Retry binding because the tailnet interface may become available after
                        // daemon startup or wake.
                        loop {
                            match repomon_daemon::remote::serve_remote(ctx_r.clone(), &bind).await {
                                Ok(()) => break,
                                Err(e) => {
                                    tracing::warn!("remote bridge failed (retrying in 15s): {e}");
                                }
                            }
                            tokio::select! {
                                _ = ctx_r.shutdown.notified() => break,
                                _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {}
                            }
                        }
                    });
                }
                None => {
                    tracing::warn!("[remote] enabled but bind missing: run `repomon remote enable`")
                }
            }
        }
    }

    // Auto-continue agents paused on a usage limit (resume at the reset time).
    tokio::spawn(repomon_daemon::auto_continue::auto_continue_watcher(
        ctx.clone(),
    ));

    // Daemon-side notification engine for subscribed clients (event.notification + optional push). Spawned
    // unconditionally - it self-gates per tick on `[remote] enabled`, so flipping the config
    // live (config.set) starts/stops it without a restart.
    tokio::spawn(repomon_daemon::notify_watch::notify_watch(ctx.clone()));

    // Supervision watcher: policy-driven dialog answering and hold recording for supervised lanes.
    tokio::spawn(repomon_daemon::supervision::supervision_watch(ctx.clone()));

    // Deliver queued fleet mail only when the resolved managed recipient is safe to interrupt.
    tokio::spawn(repomon_daemon::mail::delivery_worker(ctx.clone()));

    // Standing orchestrations: fire due schedules as bounded headless repomind runs. Costs
    // nothing until a schedule exists.
    tokio::spawn(repomon_daemon::standing::standing_watch(ctx.clone()));

    // Debounced one-way export of the journal, schedules, and approval rules into the repomind
    // home, plus the commit that records each batch there.
    tokio::spawn(repomon_daemon::repomind::export::export_watch(ctx.clone()));

    // Once a day, roll journal day files past the 90-day horizon into their month's archive.
    // The start-of-day pass is part of `repomind::start`; this only covers a daemon that stays
    // up across midnights.
    tokio::spawn(repomon_daemon::repomind::export::archive_watch(ctx.clone()));

    // Probe Claude's `/usage` for local UIs' account-usage display. Self-gates per tick on
    // `[usage_probe]` and a local UI being active, so it costs nothing until enabled and watched.
    tokio::spawn(repomon_daemon::usage_watch::usage_watcher(ctx.clone()));

    // Ingest agent transcripts into the usage ledger. Self-gates per pass on `[usage] enabled`,
    // reads only files that already exist, and bounds its work per tick.
    repomon_daemon::chat_open_trace::install();
    tokio::spawn(repomon_daemon::usage_ingest::ingest_watch(ctx.clone()));

    // Daily LiteLLM price refresh. Self-gates on `[usage] refresh_prices` (on by default); the
    // cache starts stale, so this also covers "fetch at daemon start when older than 24h".
    repomon_daemon::usage_rates::spawn_daily_task(ctx.clone());

    tokio::spawn(repomon_daemon::reap::reap_watcher(ctx.clone()));

    // Index commit history in the background (timeline / sessions / search).
    {
        let indexer = repomon_core::Indexer::new(ctx.store.clone(), ctx.registry.clone());
        tokio::spawn(async move {
            let _ = indexer.sync_all().await;
        });
    }

    {
        let ctx_s = ctx.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("shutdown requested");
            ctx_s.request_shutdown();
        });
    }
}

/// Fill the PATH executable cache, and refresh it every few minutes, from a detached task off
/// the async runtime. Never awaited on the startup path: a PATH directory on a mount that stopped
/// answering, or a saturated CPU, must not keep the daemon from answering RPCs. Until the first
/// pass lands, Bash dialogs with a description line hold, which is the safe answer.
fn start_path_executables_cache<F>(refresh: F) -> tokio::task::JoinHandle<()>
where
    F: Fn() + Send + Sync + 'static,
{
    repomon_core::agent::approval::spawn_path_executables_refresher(
        refresh,
        repomon_core::agent::approval::PATH_EXECUTABLES_REFRESH_PERIOD,
    )
}

/// What the watcher forwarding loop does with one receive.
#[derive(Debug)]
enum Forward {
    /// One watched tree changed.
    Change(repomon_core::RepoChange),
    /// This many changes were dropped before they could be read, so anything may have changed.
    Everything(u64),
    /// The watcher is gone.
    Stop,
}

/// A receiver that fell behind has lost changes, not its subscription. Ending the loop there, as
/// a plain `while let Ok(..)` does, silently stops every repo-change notification and every
/// git-state invalidation for the life of the daemon, the first time the machine is busy enough
/// to starve this task for a few seconds.
fn forwarded(
    received: Result<repomon_core::RepoChange, tokio::sync::broadcast::error::RecvError>,
) -> Forward {
    use tokio::sync::broadcast::error::RecvError;
    match received {
        Ok(change) => Forward::Change(change),
        Err(RecvError::Lagged(missed)) => Forward::Everything(missed),
        Err(RecvError::Closed) => Forward::Stop,
    }
}

/// Serve the MCP protocol over stdio for the repomind orchestrator and its workers, reached
/// either as `repomond mcp` or as the `repomond-mcp` executable.
async fn run_mcp(socket_override: Option<PathBuf>) {
    // Logs to stderr only: stdout carries the newline-delimited MCP JSON-RPC stream.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .init();

    let config = Config::load().unwrap_or_default();
    let socket = socket_override
        .or_else(|| std::env::var("REPOMON_MCP_SOCKET").ok().map(PathBuf::from))
        .unwrap_or_else(|| config::socket_path(&config));

    if let Err(e) = repomon_mcp::serve_stdio(repomon_mcp::Options { socket }).await {
        eprintln!("repomond mcp: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_lagging_watcher_receiver_means_everything_changed_and_keeps_running() {
        use repomon_core::watch::ChangeKind;
        let (tx, mut rx) = tokio::sync::broadcast::channel::<repomon_core::RepoChange>(2);
        let change = |path: &str| repomon_core::RepoChange {
            path: PathBuf::from(path),
            kind: ChangeKind::Worktree,
        };
        for path in ["/a", "/b", "/c", "/d"] {
            tx.send(change(path)).unwrap();
        }

        // Two of the four were overwritten before this receiver ran.
        assert!(matches!(forwarded(rx.recv().await), Forward::Everything(2)));
        // The subscription survives: the retained changes and later ones still arrive.
        assert!(
            matches!(forwarded(rx.recv().await), Forward::Change(c) if c.path == Path::new("/c"))
        );
        assert!(
            matches!(forwarded(rx.recv().await), Forward::Change(c) if c.path == Path::new("/d"))
        );
        tx.send(change("/e")).unwrap();
        assert!(
            matches!(forwarded(rx.recv().await), Forward::Change(c) if c.path == Path::new("/e"))
        );

        drop(tx);
        assert!(matches!(forwarded(rx.recv().await), Forward::Stop));
    }

    #[tokio::test]
    async fn ipc_is_bound_before_startup_can_spawn_children() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("startup.sock");
        let endpoint = Endpoint::from_path(&socket);
        let mut startup_ran = false;

        let _listener = bind_before_startup(&socket, async {
            transport::connect(&endpoint)
                .await
                .expect("IPC must be bound before the startup future is polled");
            startup_ran = true;
        })
        .await
        .unwrap();

        assert!(startup_ran);
    }

    /// The startup future must finish, and so let `serve_listener` answer RPCs, while the PATH
    /// scan is still stuck; the scan itself must still have been started.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_completes_without_waiting_for_the_path_scan() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("scan.sock");
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let scan = move || {
            let _ = started_tx.send(());
            // Stands in for a scan stuck on a dead mount: returns only when the test says so.
            let _ = release_rx.lock().unwrap().recv();
        };

        let mut refresher = None;
        let bound = tokio::time::timeout(
            Duration::from_secs(10),
            bind_before_startup(&socket, async {
                refresher = Some(start_path_executables_cache(scan));
            }),
        )
        .await;
        let listener = bound
            .expect("startup must not wait for the PATH scan")
            .unwrap();

        tokio::time::timeout(Duration::from_secs(10), started_rx.recv())
            .await
            .expect("the first scan starts at once, detached")
            .expect("scan signalled");

        // Released before the runtime shuts down, which waits for blocking tasks.
        release_tx.send(()).unwrap();
        refresher.unwrap().abort();
        drop(listener);
    }

    #[tokio::test]
    async fn bind_failure_does_not_start_background_work() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("occupied.sock");
        let endpoint = Endpoint::from_path(&socket);
        let _owner = transport::listen(&endpoint).await.unwrap();
        let mut startup_ran = false;

        let result = bind_before_startup(&socket, async { startup_ran = true }).await;

        assert!(result.is_err());
        assert!(!startup_ran);
    }
}
