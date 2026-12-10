use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use repomon_core::client::DaemonClient;
use repomon_core::launch::BOOT_WATCH_WINDOW;
use repomon_core::service;
use repomon_core::transport::{self, Endpoint};
use serde::Serialize;
use tauri::{AppHandle, State};

use crate::connection::{ConnectionSnapshot, publish};
use crate::state::AppState;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DaemonServiceInfo {
    pub service_managed: bool,
    pub status: String,
}

/// Bound both request queuing and response waiting so a stalled writer cannot leave daemon controls
/// busy indefinitely.
async fn send_shutdown(client: &DaemonClient) {
    let _ =
        tokio::time::timeout(Duration::from_secs(3), client.call("daemon.shutdown", None)).await;
}

/// Wait for the listener to close before replacement, using bare transport probes to avoid spawning
/// client background tasks during teardown.
async fn wait_until_unreachable(socket: &Path, timeout: Duration) {
    let endpoint = Endpoint::from_path(socket);
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if transport::connect(&endpoint).await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub fn service_is_installed(status: &str) -> bool {
    let normalized = status.trim().to_lowercase();
    !normalized.is_empty() && !normalized.contains("not installed")
}

pub(crate) async fn run_blocking<T, F>(op: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|error| error.to_string())
}

pub async fn is_service_managed_async() -> bool {
    run_blocking(|| {
        service::status()
            .map(|status| service_is_installed(&status))
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

/// Build the service summary from one status query. The status command is a child process
/// (`launchctl`, `systemctl`, `sc`), so it is run once and both fields are read from its output.
pub(crate) fn service_info(status: Result<String, String>) -> DaemonServiceInfo {
    match status {
        Ok(status) => DaemonServiceInfo {
            service_managed: service_is_installed(&status),
            status,
        },
        Err(error) => DaemonServiceInfo {
            service_managed: false,
            status: format!("error: {error}"),
        },
    }
}

pub async fn service_info_async() -> DaemonServiceInfo {
    run_blocking(|| service_info(service::status().map_err(|error| error.to_string())))
        .await
        .unwrap_or_else(|error| service_info(Err(error)))
}

/// How a start request treats a daemon that is already running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStart {
    /// Start the job only if it has no process (`launchctl kickstart` without `-k`, `systemctl
    /// start`, `schtasks /Run`). A running daemon, however slow, is left alone. The only kind
    /// automatic recovery may send: a daemon short of CPU can look down from outside.
    IfNotRunning,
    /// Start or restart (`kickstart -k`, `systemctl restart`, `/End` then `/Run`): kills a
    /// running daemon. Only for an explicit user action.
    Restart,
}

/// Asks the service manager to start the daemon, off the async workers: the start command is a
/// child process (`launchctl`, `systemctl`, `schtasks`) and launchd's may retry with sleeps.
pub(crate) async fn service_start_kind_blocking(kind: ServiceStart) -> Result<(), String> {
    run_blocking(move || {
        match kind {
            ServiceStart::IfNotRunning => service::ensure_running(),
            ServiceStart::Restart => service::start(),
        }
        .map_err(|error| error.to_string())
    })
    .await?
}

/// [`service_start_kind_blocking`] with restart semantics, for the Restart button and for Start
/// after a manual Stop.
pub(crate) async fn service_start_blocking() -> Result<(), String> {
    service_start_kind_blocking(ServiceStart::Restart).await
}

pub(crate) async fn service_stop_blocking() -> Result<(), String> {
    run_blocking(|| service::stop().map_err(|error| error.to_string())).await?
}

/// Reports whether a system service manages the daemon. Async and on the blocking pool: as a
/// synchronous command it ran the status child process, twice, on the main thread.
#[tauri::command]
pub async fn daemon_service_info() -> DaemonServiceInfo {
    service_info_async().await
}

#[tauri::command]
pub async fn daemon_stop(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.manual_stop.store(true, Ordering::SeqCst);
    let endpoint = state.endpoint().to_string();
    let service_managed = is_service_managed_async().await;

    // 1. Call daemon.shutdown RPC and wait for the listener to actually go away, not just a
    // fixed delay (see `wait_until_unreachable`).
    let socket = PathBuf::from(&endpoint);
    if let Ok(client) = DaemonClient::connect(&socket).await {
        send_shutdown(&client).await;
        wait_until_unreachable(&socket, Duration::from_secs(3)).await;
    } else if let Some(client) = state.client.get() {
        send_shutdown(client).await;
        wait_until_unreachable(&socket, Duration::from_secs(3)).await;
    }

    // 2. If service-managed, stop service so launchd/systemd KeepAlive doesn't revive it
    if service_managed {
        let _ = service_stop_blocking().await;
    }

    publish(
        &app,
        ConnectionSnapshot::stopped(&endpoint, "Daemon is stopped"),
    )
    .await;
    Ok(())
}

#[tauri::command]
pub async fn daemon_start(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let endpoint = state.endpoint().to_string();
    let service_managed = is_service_managed_async().await;

    if service_managed {
        // After a manual Stop the job was booted out and a restart is what the button always
        // did. Otherwise (the app gave up on automatic starts) the daemon may be running and
        // only slow, so ask for a start that cannot kill it.
        let kind = if state.manual_stop.load(Ordering::SeqCst) {
            ServiceStart::Restart
        } else {
            ServiceStart::IfNotRunning
        };
        service_start_kind_blocking(kind).await?;
        state.manual_stop.store(false, Ordering::SeqCst);
    } else {
        state.manual_stop.store(false, Ordering::SeqCst);
        let socket = PathBuf::from(&endpoint);
        // Observe early child exits so a loader failure is reported as a failed start.
        if let Err(error) =
            repomon_core::launch::spawn_and_watch_boot(&socket, BOOT_WATCH_WINDOW).await
        {
            publish(
                &app,
                ConnectionSnapshot::retrying_from_launch(&endpoint, &error),
            )
            .await;
            return Err(launch_message(&error));
        }
    }

    crate::connection::note_user_start();
    publish(&app, ConnectionSnapshot::connecting(&endpoint)).await;
    Ok(())
}

/// The error plus its hint on one line, which is all a toast in the frontend can show.
pub fn launch_message(error: &repomon_core::launch::DaemonLaunchError) -> String {
    match error.hint() {
        Some(hint) => format!("{error} {hint}"),
        None => error.to_string(),
    }
}

struct ManualStopResetGuard<'a> {
    manual_stop: &'a AtomicBool,
    clear_on_drop: bool,
}

impl<'a> ManualStopResetGuard<'a> {
    fn new(manual_stop: &'a AtomicBool) -> Self {
        Self {
            manual_stop,
            clear_on_drop: true,
        }
    }

    fn keep_stopped(&mut self) {
        self.clear_on_drop = false;
    }
}

impl Drop for ManualStopResetGuard<'_> {
    fn drop(&mut self) {
        if self.clear_on_drop {
            self.manual_stop.store(false, Ordering::SeqCst);
        }
    }
}

async fn run_managed_service_restart<S, SF, W, WF, T, TF, SL, SLF>(
    manual_stop: &AtomicBool,
    stop: S,
    wait_unreachable: W,
    mut start: T,
    mut sleep: SL,
) -> Result<(), String>
where
    S: FnOnce() -> SF,
    SF: std::future::Future<Output = ()>,
    W: FnOnce() -> WF,
    WF: std::future::Future<Output = ()>,
    T: FnMut() -> TF,
    TF: std::future::Future<Output = Result<(), String>>,
    SL: FnMut(Duration) -> SLF,
    SLF: std::future::Future<Output = ()>,
{
    let mut reset_guard = ManualStopResetGuard::new(manual_stop);
    stop().await;
    wait_unreachable().await;
    if start().await.is_err() {
        sleep(Duration::from_millis(500)).await;
        if let Err(err) = start().await {
            reset_guard.keep_stopped();
            return Err(err);
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn daemon_restart(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.manual_stop.store(true, Ordering::SeqCst);
    let mut reset_manual_stop = ManualStopResetGuard::new(&state.manual_stop);
    let endpoint = state.endpoint().to_string();
    let service_managed = is_service_managed_async().await;

    // Wait for the listener to release its endpoint before launching a replacement.
    let socket = PathBuf::from(&endpoint);
    if let Ok(client) = DaemonClient::connect(&socket).await {
        send_shutdown(&client).await;
        wait_until_unreachable(&socket, Duration::from_secs(3)).await;
    } else if let Some(client) = state.client.get() {
        send_shutdown(client).await;
        wait_until_unreachable(&socket, Duration::from_secs(3)).await;
    }

    if service_managed {
        if let Err(err) = run_managed_service_restart(
            &state.manual_stop,
            || async {
                let _ = service_stop_blocking().await;
            },
            || wait_until_unreachable(&socket, Duration::from_secs(3)),
            service_start_blocking,
            tokio::time::sleep,
        )
        .await
        {
            reset_manual_stop.keep_stopped();
            publish(
                &app,
                ConnectionSnapshot::stopped(&endpoint, "Daemon is stopped"),
            )
            .await;
            return Err(err);
        }
    } else {
        let _ = repomon_core::launch::spawn_and_watch_boot(&socket, BOOT_WATCH_WINDOW).await;
    }

    drop(reset_manual_stop);
    crate::connection::note_user_start();
    publish(&app, ConnectionSnapshot::connecting(&endpoint)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_message_appends_the_hint_when_there_is_one() {
        let with_hint = repomon_core::launch::DaemonLaunchError::DaemonExited {
            code: "exit code -1073741515 / 0xC0000135".into(),
            log_tail: String::new(),
            log_path: PathBuf::from("/tmp/logs/repomond.out.log"),
        };
        let message = launch_message(&with_hint);
        assert!(message.contains("exited immediately"));
        assert!(message.contains("Visual C++"));

        let without_hint = repomon_core::launch::DaemonLaunchError::NotReachable {
            endpoint: "/tmp/repomon-test.sock".into(),
            detail: "could not connect to daemon at /tmp/repomon-test.sock".into(),
            log_path: PathBuf::from("/tmp/logs/repomond.out.log"),
        };
        assert_eq!(
            launch_message(&without_hint),
            "could not connect to daemon at /tmp/repomon-test.sock"
        );
    }

    #[test]
    fn service_is_installed_classifies_correctly() {
        assert!(!service_is_installed("not installed"));
        assert!(!service_is_installed("  NOT INSTALLED \n"));
        assert!(!service_is_installed(""));
        assert!(service_is_installed("active"));
        assert!(service_is_installed("Running"));
        assert!(service_is_installed("com.repomon.daemon = 1234"));
    }

    #[test]
    fn service_info_reads_both_fields_from_one_status() {
        assert_eq!(
            service_info(Ok("active".into())),
            DaemonServiceInfo {
                service_managed: true,
                status: "active".into(),
            }
        );
        assert_eq!(
            service_info(Ok("not installed".into())),
            DaemonServiceInfo {
                service_managed: false,
                status: "not installed".into(),
            }
        );
        // A status command that could not run is reported, and never counts as managed.
        assert_eq!(
            service_info(Err("systemctl not found".into())),
            DaemonServiceInfo {
                service_managed: false,
                status: "error: systemctl not found".into(),
            }
        );
    }

    #[test]
    fn launchd_stopped_plist_still_reports_service_managed() {
        let status = repomon_core::service::launchd_status_from_list(
            repomon_core::service::LaunchdListProbe::NotLoaded,
            true,
        );
        assert_eq!(status, "stopped");
        assert!(service_is_installed(&status));
        assert_eq!(
            service_info(Ok(status)),
            DaemonServiceInfo {
                service_managed: true,
                status: "stopped".into(),
            }
        );
    }

    #[tokio::test]
    async fn daemon_restart_retries_start_and_keeps_manual_stop_true_on_managed_failure() {
        // Case A: stop runs, start fails once then succeeds on retry -> Ok(()) and manual_stop=false.
        let manual_stop_a = AtomicBool::new(true);
        let mut stop_calls_a = 0usize;
        let mut start_calls_a = 0usize;
        let mut sleeps_a = Vec::new();
        let res_a = run_managed_service_restart(
            &manual_stop_a,
            || {
                stop_calls_a += 1;
                std::future::ready(())
            },
            || std::future::ready(()),
            || {
                start_calls_a += 1;
                let res = if start_calls_a == 1 {
                    Err("transient bootout error".into())
                } else {
                    Ok(())
                };
                std::future::ready(res)
            },
            |d| {
                sleeps_a.push(d);
                std::future::ready(())
            },
        )
        .await;
        assert_eq!(res_a, Ok(()));
        assert_eq!(stop_calls_a, 1);
        assert_eq!(start_calls_a, 2);
        assert_eq!(sleeps_a, vec![Duration::from_millis(500)]);
        assert!(!manual_stop_a.load(Ordering::SeqCst));

        // Case B: stop runs, start fails on all attempts -> Err(...) and manual_stop=true.
        let manual_stop_b = AtomicBool::new(true);
        let mut stop_calls_b = 0usize;
        let mut start_calls_b = 0usize;
        let mut sleeps_b = Vec::new();
        let res_b = run_managed_service_restart(
            &manual_stop_b,
            || {
                stop_calls_b += 1;
                std::future::ready(())
            },
            || std::future::ready(()),
            || {
                start_calls_b += 1;
                std::future::ready(Err(format!("start attempt {start_calls_b} failed")))
            },
            |d| {
                sleeps_b.push(d);
                std::future::ready(())
            },
        )
        .await;
        assert_eq!(res_b, Err("start attempt 2 failed".into()));
        assert_eq!(stop_calls_b, 1);
        assert_eq!(start_calls_b, 2);
        assert_eq!(sleeps_b, vec![Duration::from_millis(500)]);
        assert!(
            manual_stop_b.load(Ordering::SeqCst),
            "manual_stop must stay true when managed restart fails so supervise does not spawn an unmanaged daemon"
        );
    }

    #[tokio::test]
    async fn blocking_service_calls_do_not_stall_async_worker() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        let ticks = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hb_ticks = Arc::clone(&ticks);
        let hb_stop = Arc::clone(&stop);
        let heartbeat = tokio::spawn(async move {
            while !hb_stop.load(Ordering::Acquire) {
                hb_ticks.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });

        tokio::task::yield_now().await;
        let before = ticks.load(Ordering::SeqCst);
        run_blocking(|| std::thread::sleep(Duration::from_millis(120)))
            .await
            .unwrap();
        let during = ticks.load(Ordering::SeqCst).saturating_sub(before);

        stop.store(true, Ordering::Release);
        let _ = heartbeat.await;
        assert!(
            during >= 3,
            "expected heartbeat to advance >= 3 ticks during blocking call, got {during}"
        );
    }
}
