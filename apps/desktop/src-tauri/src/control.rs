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

pub fn is_service_managed() -> bool {
    service::status()
        .map(|status| service_is_installed(&status))
        .unwrap_or(false)
}

/// Build the service summary from one status query. The status command is a child process
/// (`launchctl`, `systemctl`, `sc`), so it is run once and both fields are read from its output.
fn service_info(status: Result<String, String>) -> DaemonServiceInfo {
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

/// Reports whether a system service manages the daemon. Async and on the blocking pool: as a
/// synchronous command it ran the status child process, twice, on the main thread.
#[tauri::command]
pub async fn daemon_service_info() -> DaemonServiceInfo {
    tauri::async_runtime::spawn_blocking(|| {
        service_info(service::status().map_err(|error| error.to_string()))
    })
    .await
    .unwrap_or_else(|error| service_info(Err(error.to_string())))
}

#[tauri::command]
pub async fn daemon_stop(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.manual_stop.store(true, Ordering::SeqCst);
    let endpoint = state.endpoint().to_string();
    let service_managed = is_service_managed();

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
        let _ = service::stop();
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
    state.manual_stop.store(false, Ordering::SeqCst);
    let endpoint = state.endpoint().to_string();
    let service_managed = is_service_managed();

    if service_managed {
        service::start().map_err(|e| e.to_string())?;
    } else {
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

struct ManualStopResetGuard<'a>(&'a AtomicBool);

impl Drop for ManualStopResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

async fn run_managed_service_restart<S, W, WF, T, SL, SLF>(
    manual_stop: &AtomicBool,
    stop: S,
    wait_unreachable: W,
    mut start: T,
    mut sleep: SL,
) -> Result<(), String>
where
    S: FnOnce(),
    W: FnOnce() -> WF,
    WF: std::future::Future<Output = ()>,
    T: FnMut() -> Result<(), String>,
    SL: FnMut(Duration) -> SLF,
    SLF: std::future::Future<Output = ()>,
{
    let _reset_manual_stop = ManualStopResetGuard(manual_stop);
    stop();
    wait_unreachable().await;
    if start().is_err() {
        sleep(Duration::from_millis(500)).await;
        start()?;
    }
    Ok(())
}

#[tauri::command]
pub async fn daemon_restart(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.manual_stop.store(true, Ordering::SeqCst);
    let reset_manual_stop = ManualStopResetGuard(&state.manual_stop);
    let endpoint = state.endpoint().to_string();
    let service_managed = is_service_managed();

    // Wait for the listener to release its endpoint before launching a replacement.
    let socket = PathBuf::from(&endpoint);
    if let Ok(client) = DaemonClient::connect(&socket).await {
        send_shutdown(&client).await;
        wait_until_unreachable(&socket, Duration::from_secs(3)).await;
    } else if let Some(client) = state.client.get() {
        send_shutdown(client).await;
        wait_until_unreachable(&socket, Duration::from_secs(3)).await;
    }

    let result = if service_managed {
        run_managed_service_restart(
            &state.manual_stop,
            || {
                let _ = service::stop();
            },
            || wait_until_unreachable(&socket, Duration::from_secs(3)),
            || service::start().map_err(|e| e.to_string()),
            tokio::time::sleep,
        )
        .await
    } else {
        let _ = repomon_core::launch::spawn_and_watch_boot(&socket, BOOT_WATCH_WINDOW).await;
        Ok(())
    };

    drop(reset_manual_stop);
    publish(&app, ConnectionSnapshot::connecting(&endpoint)).await;
    result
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
        let status = repomon_core::service::launchd_status_from_probe(None, true);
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
    async fn daemon_restart_retries_start_and_clears_manual_stop_on_failure() {
        // Case A: stop runs, start fails once then succeeds on retry -> Ok(()) and manual_stop=false.
        let manual_stop_a = AtomicBool::new(true);
        let mut stop_calls_a = 0usize;
        let mut start_calls_a = 0usize;
        let mut sleeps_a = Vec::new();
        let res_a = run_managed_service_restart(
            &manual_stop_a,
            || stop_calls_a += 1,
            || std::future::ready(()),
            || {
                start_calls_a += 1;
                if start_calls_a == 1 {
                    Err("transient bootout error".into())
                } else {
                    Ok(())
                }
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

        // Case B: stop runs, start fails on all attempts -> Err(...) and manual_stop=false.
        let manual_stop_b = AtomicBool::new(true);
        let mut stop_calls_b = 0usize;
        let mut start_calls_b = 0usize;
        let mut sleeps_b = Vec::new();
        let res_b = run_managed_service_restart(
            &manual_stop_b,
            || stop_calls_b += 1,
            || std::future::ready(()),
            || {
                start_calls_b += 1;
                Err(format!("start attempt {start_calls_b} failed"))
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
            !manual_stop_b.load(Ordering::SeqCst),
            "manual_stop must be cleared even when restart fails so the health loop can reconnect"
        );
    }
}
