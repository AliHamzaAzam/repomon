//! Daemon discovery, launch, and startup retry shared by local UI clients.

use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

#[cfg(windows)]
use crate::process::{WINDOWS_CREATE_NEW_PROCESS_GROUP, WINDOWS_CREATE_NO_WINDOW};
use crate::{Config, client::DaemonClient, config, service};

/// Default connection timeout for starting/reconnecting to a newly launched daemon process (25s).
/// Long enough to ride out cold VM boot, slow disk I/O, initial SQLite migrations, and Defender
/// on-access scanning overhead, while keeping the fast path instantaneous via tiered backoff.
pub const DEFAULT_DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_secs(25);

/// Watch immediate child exits briefly so startup failures are reported before ordinary connection
/// backoff.
pub const BOOT_WATCH_WINDOW: Duration = Duration::from_secs(3);

/// How many trailing lines of the daemon log a boot failure carries to the UI.
pub const LOG_TAIL_LINES: usize = 20;

/// At most this many bytes are read off the end of the daemon log to build a tail. The log is
/// append-only across every run, so it can be arbitrarily large.
const LOG_TAIL_MAX_BYTES: u64 = 64 * 1024;

/// The x64 Visual C++ redistributable. Offered as the fix when a Windows daemon dies with
/// `STATUS_DLL_NOT_FOUND` because it was built against a dynamic CRT (pre-0.8.2 bundles; newer
/// ones link the CRT statically, see `.cargo/config.toml`).
pub const VC_REDIST_URL: &str = "https://aka.ms/vs/17/release/vc_redist.x64.exe";

/// Describes an actionable failure to start or reach a detached daemon.
#[derive(Debug, thiserror::Error)]
pub enum DaemonLaunchError {
    /// The resolved `repomond` path does not exist. A broken or partial install.
    #[error("no daemon binary at {path}")]
    DaemonMissing { path: PathBuf },

    /// The OS refused to create the process at all.
    #[error("could not start the daemon at {path}: {source}")]
    SpawnFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// The process started and then exited before it bound its endpoint.
    #[error("the daemon started and exited immediately ({code})")]
    DaemonExited {
        code: String,
        log_tail: String,
        log_path: PathBuf,
    },

    /// The process is alive but nothing answers on the endpoint within the connect timeout.
    /// `detail` is already a full, actionable sentence (see [`connect_with_backoff`]).
    #[error("{detail}")]
    NotReachable {
        endpoint: String,
        detail: String,
        log_path: PathBuf,
    },
}

impl DaemonLaunchError {
    /// One actionable line for the failures a user cannot reasonably diagnose, or `None` when the
    /// error message already says everything there is to say.
    pub fn hint(&self) -> Option<String> {
        match self {
            Self::DaemonMissing { path } => Some(format!(
                "Reinstall Repomon: the daemon should sit next to the app at {}.",
                path.display()
            )),
            Self::SpawnFailed { source, .. } => launch_hint(&source.to_string()),
            Self::DaemonExited { code, log_tail, .. } => {
                launch_hint(&format!("{code}\n{log_tail}"))
            }
            Self::NotReachable {
                endpoint, detail, ..
            } => connect_hint(endpoint, detail),
        }
    }

    /// The daemon log to offer as "Show log", when this failure has one.
    pub fn log_path(&self) -> Option<&Path> {
        match self {
            Self::DaemonExited { log_path, .. } | Self::NotReachable { log_path, .. } => {
                Some(log_path.as_path())
            }
            _ => None,
        }
    }

    /// The captured tail of the daemon log, when this failure carries one.
    pub fn log_tail(&self) -> Option<&str> {
        match self {
            Self::DaemonExited { log_tail, .. } => Some(log_tail.as_str()),
            _ => None,
        }
    }
}

/// Recognizes actionable startup failures from their diagnostic text.
pub fn launch_hint(detail: &str) -> Option<String> {
    let lowered = detail.to_lowercase();
    // 0xC0000135 STATUS_DLL_NOT_FOUND: a dependency of the image is not on the loader's search
    // path. The operator's VM hit exactly this: the launcher's own retry lines were the only
    // thing in repomond.out.log, because the child died in the loader before any Rust ran.
    let dll_not_found = lowered.contains("vcruntime140")
        || lowered.contains("msvcp140")
        || lowered.contains("0xc0000135")
        || lowered.contains("c0000135")
        || lowered.contains("3221225781")
        || lowered.contains("status_dll_not_found");
    // 0xC000007B STATUS_INVALID_IMAGE_FORMAT: the loader found a dependency but of the wrong
    // architecture. The same redistributable fixes it (an x86 runtime against an x64 daemon).
    let bad_image = lowered.contains("0xc000007b")
        || lowered.contains("c000007b")
        || lowered.contains("3221225595")
        || lowered.contains("status_invalid_image_format");
    if dll_not_found || bad_image {
        return Some(format!(
            "The Visual C++ runtime is missing or is the wrong architecture, so the daemon dies before it starts. Install the x64 redistributable from {VC_REDIST_URL}, then start the daemon again."
        ));
    }
    None
}

/// Explain a connect failure against a Windows named pipe that exists but would not take us.
/// Returns `None` for a unix socket endpoint, and for the ordinary "nothing is listening yet"
/// shapes, which are not a user's problem to solve.
///
/// The two cases need opposite advice. Access denied means a *different* owner holds the name:
/// another session, or a daemon left over from one. All instances busy means our own daemon is
/// alive and has not come back to listen yet, which is what a saturated machine looks like;
/// telling the user to end it would kill the healthy daemon their agents are running under.
pub fn connect_hint(endpoint: &str, detail: &str) -> Option<String> {
    if !endpoint.to_lowercase().starts_with(r"\\.\pipe\") {
        return None;
    }
    let lowered = detail.to_lowercase();
    if lowered.contains("access is denied") || lowered.contains("os error 5") {
        return Some(format!(
            "{endpoint} is already owned by another session or a stale daemon. End repomond.exe on the Details tab of Task Manager, then start the daemon again."
        ));
    }
    if lowered.contains("all pipe instances are busy") || lowered.contains("os error 231") {
        return Some(format!(
            "The daemon at {endpoint} is running but too busy to accept a connection right now, usually because the machine is under heavy load. Repomon keeps retrying and your agents keep running. Leave repomond.exe alone."
        ));
    }
    None
}

/// Whether a failed [`DaemonClient::connect`] shows a live daemon that could not take the
/// connection, rather than no daemon at all.
fn connect_error_is_busy(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(crate::transport::endpoint_is_busy)
    })
}

/// Reads the requested trailing log lines within LOG_TAIL_MAX_BYTES, returning an empty string when
/// nothing is readable.
pub fn log_tail(path: &Path, lines: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(LOG_TAIL_MAX_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let tail: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(lines)
        .collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// A human-readable label for how a child process ended. Windows status codes are shown in hex
/// as well, because that is the form every search result and every Microsoft page uses.
pub fn exit_code_label(status: &ExitStatus) -> String {
    match status.code() {
        Some(code) => {
            let unsigned = code as u32;
            if unsigned > 0xFFFF {
                format!("exit code {code} / 0x{unsigned:08X}")
            } else {
                format!("exit code {code}")
            }
        }
        None => format!("terminated without an exit code: {status}"),
    }
}

/// The endpoint as the platform actually names it: the socket path on unix, the pipe name on
/// Windows. What the user has to look for in Task Manager or `Get-ChildItem \\.\pipe\`.
pub fn endpoint_label(socket: &Path) -> String {
    #[cfg(windows)]
    {
        crate::transport::pipe_name_from_path(socket)
    }
    #[cfg(not(windows))]
    {
        socket.display().to_string()
    }
}

/// Connects to a running daemon or launches one, returning a typed failure that an embedding caller
/// can use to select its fallback.
pub async fn ensure_daemon(
    config: &Config,
    socket_override: Option<PathBuf>,
) -> std::result::Result<DaemonClient, DaemonLaunchError> {
    let socket = socket_override.unwrap_or_else(|| config::socket_path(config));
    let refused = match DaemonClient::connect(&socket).await {
        Ok(client) => return Ok(client),
        Err(error) => error,
    };
    if connect_error_is_busy(&refused) {
        // A daemon owns the endpoint and is slow to accept. Starting another cannot help: it
        // cannot bind the name, it exits, and the user is shown a launch failure for a daemon
        // that is in fact running. Its startup work also lands on a machine that is already
        // struggling. Wait for the one that is there.
        append_daemon_log(&format!(
            "daemon at {} is busy ({refused:#}); waiting for it instead of starting another",
            socket.display()
        ));
        return connect_with_backoff(&socket, DEFAULT_DAEMON_CONNECT_TIMEOUT)
            .await
            .map_err(|_| DaemonLaunchError::NotReachable {
                endpoint: endpoint_label(&socket),
                // Not the generic "check the log or run repomond by hand": the daemon is up.
                detail: format!(
                    "the daemon at {} is running but has not accepted a connection for {}s: {refused:#}",
                    endpoint_label(&socket),
                    DEFAULT_DAEMON_CONNECT_TIMEOUT.as_secs()
                ),
                log_path: service::log_file(),
            });
    }
    spawn_and_watch_boot(&socket, BOOT_WATCH_WINDOW).await?;
    // A first start may run SQLite migrations or require AV scan passes before binding the socket.
    connect_with_backoff(&socket, DEFAULT_DAEMON_CONNECT_TIMEOUT)
        .await
        .map_err(|error| DaemonLaunchError::NotReachable {
            endpoint: endpoint_label(&socket),
            detail: error.to_string(),
            log_path: service::log_file(),
        })
}

/// Watches a new daemon until it answers or exits, allowing a still-live child to continue booting
/// beyond the observation window.
pub async fn spawn_and_watch_boot(
    socket: &Path,
    window: Duration,
) -> std::result::Result<(), DaemonLaunchError> {
    watch_boot(spawn_daemon(socket)?, socket, window).await
}

async fn watch_boot(
    mut child: Child,
    socket: &Path,
    window: Duration,
) -> std::result::Result<(), DaemonLaunchError> {
    let endpoint = crate::transport::Endpoint::from_path(socket);
    let deadline = Instant::now() + window;

    loop {
        // Anything but a real exit (still running, or a child that can no longer be observed
        // because something else reaped it) falls through to the endpoint probe below, which is
        // the authority on whether the daemon came up.
        if let Ok(Some(status)) = child.try_wait() {
            // A competing launch may have won the bind race while this child exited.
            // The endpoint remains authoritative even when our own child lost, and an endpoint
            // that is busy is owned just as surely as one that answers: our child exited
            // because a daemon is already there, which is not a launch failure.
            match crate::transport::connect(&endpoint).await {
                Ok(_) => return Ok(()),
                Err(error) if crate::transport::endpoint_is_busy(&error) => return Ok(()),
                Err(_) => {}
            }
            let log_path = service::log_file();
            let code = exit_code_label(&status);
            append_daemon_log(&format!(
                "daemon exited immediately after launch ({code}); see the tail above"
            ));
            return Err(DaemonLaunchError::DaemonExited {
                code,
                log_tail: log_tail(&log_path, LOG_TAIL_LINES),
                log_path,
            });
        }
        if crate::transport::connect(&endpoint).await.is_ok() {
            let _ = child.try_wait();
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.try_wait();
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Launches a detached daemon with log redirection, returning a child handle whose drop does not
/// terminate it.
pub fn spawn_daemon(socket: &Path) -> std::result::Result<Child, DaemonLaunchError> {
    use std::process::{Command, Stdio};

    let program = service::repomond_path();
    // `repomond_path` falls back to the bare name `repomond`, which is still resolvable through
    // PATH; only a resolved absolute path that is not there means a broken install.
    if program.is_absolute() && !program.exists() {
        return Err(DaemonLaunchError::DaemonMissing { path: program });
    }
    // Owner only: the log carries the daemon's own account of the fleet.
    let _ = crate::private_fs::create_dir_all(&service::log_dir());
    let log = crate::private_fs::open_append(&service::log_file()).ok();

    let mut cmd = Command::new(&program);
    cmd.arg("--socket").arg(socket).stdin(Stdio::null());
    match log {
        Some(out) => {
            let err = out.try_clone().ok();
            cmd.stdout(Stdio::from(out));
            if let Some(err) = err {
                cmd.stderr(Stdio::from(err));
            }
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }

    // Detach from the launching process group so the daemon survives its UI closing.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    // Windows twin: start without a console window and in a new Ctrl-C group so the daemon
    // survives its UI closing without flashing a console during launch.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(WINDOWS_CREATE_NO_WINDOW | WINDOWS_CREATE_NEW_PROCESS_GROUP);
    }

    cmd.spawn()
        .map_err(|source| DaemonLaunchError::SpawnFailed {
            path: program,
            source,
        })
}

fn append_daemon_log(msg: &str) {
    // This crate's own tests exercise the launch retries; they must not write to the real log.
    if cfg!(test) {
        return;
    }
    let _ = crate::private_fs::create_dir_all(&service::log_dir());
    if let Ok(mut f) = crate::private_fs::open_append(&service::log_file()) {
        use std::io::Write;
        let ts = chrono::Utc::now().to_rfc3339();
        let _ = writeln!(f, "[{ts}] [launch] {msg}");
    }
}

/// Retries daemon connections with tiered backoff until the timeout.
pub async fn connect_with_backoff(socket: &Path, timeout: Duration) -> Result<DaemonClient> {
    let start = Instant::now();
    let mut attempt = 0usize;
    let mut current_tier = 1u8;

    let last_error = loop {
        attempt += 1;
        match DaemonClient::connect(socket).await {
            Ok(client) => {
                let elapsed = start.elapsed();
                if attempt > 1 || elapsed > Duration::from_millis(200) {
                    let msg = format!(
                        "connected to daemon at {} in {:.2}s (attempt {})",
                        socket.display(),
                        elapsed.as_secs_f64(),
                        attempt
                    );
                    append_daemon_log(&msg);
                    tracing::info!(
                        socket = %socket.display(),
                        elapsed_secs = elapsed.as_secs_f64(),
                        attempts = attempt,
                        "connected to daemon"
                    );
                }
                return Ok(client);
            }
            Err(error) => {
                let elapsed = start.elapsed();
                let is_timeout = elapsed >= timeout;

                let (tier, delay) = if elapsed < Duration::from_secs(2) {
                    (1, Duration::from_millis(40))
                } else if elapsed < Duration::from_secs(6) {
                    (2, Duration::from_millis(100))
                } else if elapsed < Duration::from_secs(12) {
                    (3, Duration::from_millis(250))
                } else {
                    (4, Duration::from_millis(500))
                };

                if !is_timeout && tier > current_tier {
                    current_tier = tier;
                    let msg = format!(
                        "daemon at {} not ready after {:.1}s (attempt {}, last error: {error}); entering tier {} retry (delay: {:?})",
                        socket.display(),
                        elapsed.as_secs_f64(),
                        attempt,
                        tier,
                        delay
                    );
                    append_daemon_log(&msg);
                    tracing::warn!(
                        socket = %socket.display(),
                        elapsed_secs = elapsed.as_secs_f64(),
                        attempts = attempt,
                        tier = tier,
                        last_error = %error,
                        "daemon connection retry tier transitioned"
                    );
                }

                if is_timeout {
                    break error;
                }
                tokio::time::sleep(delay).await;
            }
        }
    };

    let elapsed = start.elapsed();
    let log_path = service::log_file();
    let err_detail = last_error.to_string();

    let fail_log = format!(
        "failed to connect to daemon at {} after {:.2}s ({} attempts); last error: {err_detail}",
        socket.display(),
        elapsed.as_secs_f64(),
        attempt
    );
    append_daemon_log(&fail_log);
    tracing::error!(
        socket = %socket.display(),
        elapsed_secs = elapsed.as_secs_f64(),
        attempts = attempt,
        last_error = %err_detail,
        "failed to connect to daemon"
    );

    Err(anyhow!(
        "could not connect to daemon at {} after {:.1}s ({} attempts): {}\n\
         Check the daemon log at {} or run `repomond --socket {}` manually to inspect startup errors.",
        socket.display(),
        elapsed.as_secs_f64(),
        attempt,
        err_detail,
        log_path.display(),
        socket.display()
    ))
}

/// Retries a fixed number of connections at 40 ms intervals, with connect_with_backoff preferred
/// for cold starts.
pub async fn connect_with_retry(socket: &Path, tries: usize) -> Result<DaemonClient> {
    let start = Instant::now();
    let mut last = None;
    for attempt in 1..=tries {
        match DaemonClient::connect(socket).await {
            Ok(client) => return Ok(client),
            Err(error) => {
                last = Some(error);
                if attempt < tries {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            }
        }
    }

    let elapsed = start.elapsed();
    let log_path = service::log_file();
    let err_detail = last
        .map(|e| e.to_string())
        .unwrap_or_else(|| "no response from daemon endpoint".to_string());

    Err(anyhow!(
        "could not connect to daemon at {} after {:.1}s ({} attempts): {}\n\
         Check the daemon log at {} or run `repomond --socket {}` manually.",
        socket.display(),
        elapsed.as_secs_f64(),
        tries,
        err_detail,
        log_path.display(),
        socket.display()
    ))
}

// Platform-independent: every helper below is pure string/file logic, so the Windows failure
// shapes are covered on macOS and Linux CI too.
#[cfg(test)]
mod diagnostics_tests {
    use std::path::{Path, PathBuf};

    use super::{
        DaemonLaunchError, LOG_TAIL_LINES, VC_REDIST_URL, connect_hint, launch_hint, log_tail,
    };

    const PIPE: &str = r"\\.\pipe\repomon-azaleas";

    #[test]
    fn missing_vc_runtime_is_named_from_a_spawn_error() {
        let hint = launch_hint(
            "The code execution cannot proceed because VCRUNTIME140.dll was not found.",
        )
        .expect("a VCRUNTIME140 failure should be recognised");
        assert!(hint.contains(VC_REDIST_URL));
    }

    #[test]
    fn missing_vc_runtime_is_named_from_an_exit_status() {
        for detail in [
            "exit code -1073741515 / 0xC0000135",
            "STATUS_DLL_NOT_FOUND",
            "3221225781",
            "msvcp140.dll is missing",
            "exit code -1073741701 / 0xC000007B",
            "STATUS_INVALID_IMAGE_FORMAT",
        ] {
            assert!(
                launch_hint(detail).is_some(),
                "expected a hint for {detail:?}"
            );
        }
    }

    #[test]
    fn an_ordinary_failure_gets_no_invented_hint() {
        assert!(launch_hint("No such file or directory (os error 2)").is_none());
        assert!(launch_hint("").is_none());
    }

    #[test]
    fn a_pipe_owned_elsewhere_points_at_the_stale_daemon() {
        let hint = connect_hint(PIPE, "Access is denied. (os error 5)")
            .expect("expected a stale-pipe hint");
        assert!(hint.contains(PIPE));
        assert!(hint.contains("End repomond.exe"));
        assert!(hint.contains("Task Manager"));
    }

    #[test]
    fn a_busy_pipe_is_a_live_daemon_and_must_not_be_ended() {
        for detail in [
            "All pipe instances are busy. (os error 231)",
            "could not connect to daemon at x after 25.0s (140 attempts): os error 231",
        ] {
            let hint = connect_hint(PIPE, detail).expect("expected a busy-daemon hint");
            assert!(hint.contains(PIPE));
            assert!(hint.contains("running"), "{hint}");
            assert!(hint.contains("keeps retrying"), "{hint}");
            // Busy proves the daemon is alive. Never send the user to kill it.
            assert!(!hint.contains("Task Manager"), "{hint}");
            assert!(!hint.contains("End repomond.exe"), "{hint}");
        }
    }

    #[test]
    fn only_a_busy_endpoint_stops_a_second_daemon_being_launched() {
        use anyhow::Context as _;
        let wrap = |error: std::io::Error| {
            Err::<(), _>(error)
                .context("connecting to daemon at somewhere")
                .unwrap_err()
        };
        #[cfg(windows)]
        let busy = std::io::Error::from_raw_os_error(crate::transport::WINDOWS_ERROR_PIPE_BUSY);
        #[cfg(not(windows))]
        let busy = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        assert!(super::connect_error_is_busy(&wrap(busy)));
        // Nothing listening: launching a daemon is the right answer.
        for absent in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::ConnectionRefused,
        ] {
            assert!(!super::connect_error_is_busy(&wrap(absent.into())));
        }
        assert!(!super::connect_error_is_busy(&anyhow::anyhow!(
            "request timed out"
        )));
    }

    #[test]
    fn a_pipe_that_is_merely_not_up_yet_gets_no_hint() {
        assert!(
            connect_hint(
                PIPE,
                "The system cannot find the file specified. (os error 2)"
            )
            .is_none()
        );
    }

    #[test]
    fn a_unix_socket_endpoint_never_gets_a_pipe_hint() {
        assert!(connect_hint("/tmp/repomon-test.sock", "Access is denied. (os error 5)").is_none());
    }

    #[test]
    fn log_tail_reads_the_last_lines_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repomond.out.log");
        let body: String = (1..=60).map(|n| format!("line {n}\n")).collect();
        std::fs::write(&path, body).unwrap();

        let tail = log_tail(&path, LOG_TAIL_LINES);
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), LOG_TAIL_LINES);
        assert_eq!(lines.first().copied(), Some("line 41"));
        assert_eq!(lines.last().copied(), Some("line 60"));
    }

    #[test]
    fn log_tail_of_a_missing_file_is_empty() {
        assert_eq!(log_tail(Path::new("/nonexistent/repomond.out.log"), 5), "");
    }

    #[test]
    fn a_missing_binary_error_names_the_path_and_offers_a_reinstall() {
        let error = DaemonLaunchError::DaemonMissing {
            path: PathBuf::from("/Applications/Repomon.app/Contents/MacOS/repomond"),
        };
        assert!(error.to_string().contains("repomond"));
        assert!(error.hint().unwrap().contains("Reinstall Repomon"));
        assert!(error.log_path().is_none());
    }

    #[test]
    fn an_immediate_exit_carries_the_log_tail_and_its_path() {
        let error = DaemonLaunchError::DaemonExited {
            code: "exit code -1073741515 / 0xC0000135".into(),
            log_tail: "[launch] starting".into(),
            log_path: PathBuf::from("/tmp/logs/repomond.out.log"),
        };
        assert!(error.to_string().contains("exited immediately"));
        assert_eq!(error.log_tail(), Some("[launch] starting"));
        assert_eq!(
            error.log_path(),
            Some(Path::new("/tmp/logs/repomond.out.log"))
        );
        assert!(error.hint().unwrap().contains(VC_REDIST_URL));
    }

    #[test]
    fn an_unreachable_endpoint_keeps_its_own_actionable_sentence() {
        let error = DaemonLaunchError::NotReachable {
            endpoint: PIPE.into(),
            detail: "could not connect to daemon at ... : Access is denied. (os error 5)".into(),
            log_path: PathBuf::from("/tmp/logs/repomond.out.log"),
        };
        assert!(error.to_string().starts_with("could not connect to daemon"));
        assert!(error.hint().unwrap().contains("Task Manager"));
    }

    #[test]
    fn a_launch_error_converts_into_anyhow_for_cli_callers() {
        let error: anyhow::Error = DaemonLaunchError::DaemonMissing {
            path: PathBuf::from("/nowhere/repomond"),
        }
        .into();
        assert!(error.to_string().contains("/nowhere/repomond"));
    }
}

// Unix-only: the delayed server binds a real Unix socket (Windows named-pipe servers need a
// different setup and connect_with_retry is transport-agnostic either way).
#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use tokio::net::UnixListener;

    use super::{connect_with_backoff, connect_with_retry};

    #[tokio::test]
    async fn exited_duplicate_is_healthy_when_endpoint_becomes_reachable() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("bind-race.sock");
        let endpoint = crate::transport::Endpoint::from_path(&socket);
        assert!(crate::transport::connect(&endpoint).await.is_err());
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 1"])
            .spawn()
            .unwrap();
        assert!(!child.wait().unwrap().success());
        let _winner = UnixListener::bind(&socket).unwrap();
        assert!(
            super::watch_boot(child, &socket, Duration::from_secs(1))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn connects_after_startup_gap() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("delayed.sock");
        let server_socket = socket.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let listener = UnixListener::bind(server_socket).unwrap();
            let _ = listener.accept().await;
        });

        let client = connect_with_retry(&socket, 10).await.unwrap();
        drop(client);
    }

    #[tokio::test]
    async fn backoff_connects_after_startup_gap() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("delayed_backoff.sock");
        let server_socket = socket.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let listener = UnixListener::bind(server_socket).unwrap();
            let _ = listener.accept().await;
        });

        let client = connect_with_backoff(&socket, Duration::from_secs(2))
            .await
            .unwrap();
        drop(client);
    }

    #[tokio::test]
    async fn backoff_timeout_surfaces_actionable_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("nonexistent.sock");

        let err = match connect_with_backoff(&socket, Duration::from_millis(150)).await {
            Ok(_) => panic!("expected connect_with_backoff to fail on nonexistent socket"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(msg.contains("could not connect to daemon at"));
        assert!(msg.contains("nonexistent.sock"));
        assert!(msg.contains("Check the daemon log at"));
    }
}
