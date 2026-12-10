use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use repomon_core::Config;
use repomon_core::client::{CallFailure, DaemonClient};
use repomon_core::launch::DaemonLaunchError;
use repomon_core::transport::Endpoint;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::control::ServiceStart;
use crate::state::AppState;

pub const CONNECTION_EVENT: &str = "connection-state";

/// How often a healthy daemon is asked for its status.
const PROBE_INTERVAL: Duration = Duration::from_secs(2);

/// Status probes in a row that may go unanswered before a daemon that still holds its
/// connection is reported as unreachable. Each one already waited out the client's call ceiling.
const SLOW_PROBE_LIMIT: u32 = 3;

/// Shown beside the connected state while probes go unanswered.
const SLOW_MESSAGE: &str = "The daemon is slow to answer; still connected.";

/// Delay between attempts while the daemon is unreachable: doubles from the first to the second.
const RETRY_BACKOFF_MIN: Duration = Duration::from_millis(250);
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// An unchanged snapshot is still sent this often. The webview reads the current state and
/// registers its listener as two separate calls, so a change landing between them is only
/// repaired by a later event.
const UNCHANGED_EMIT_INTERVAL: Duration = Duration::from_secs(30);

/// When a snapshot last went to the webview.
static LAST_EMIT: Mutex<Option<Instant>> = Mutex::new(None);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub uptime_secs: u64,
    pub repos: usize,
    pub lanes: usize,
    pub db_size_bytes: u64,
    pub version: String,
    #[serde(default)]
    pub protocol_revision: Option<u32>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConnectionSnapshot {
    pub phase: String,
    pub endpoint: String,
    pub message: Option<String>,
    /// One actionable line for a failure the message alone cannot explain (a missing Visual C++
    /// runtime, a named pipe another session already owns). `None` whenever the message already
    /// says everything there is to say.
    pub hint: Option<String>,
    /// The daemon log to offer behind "Show log", when this failure has one.
    pub log_path: Option<String>,
    pub daemon: Option<DaemonStatus>,
    /// Which daemon connection this is: 0 before the first, then one more for every reconnect.
    /// Everything the daemon keeps per connection (subscriptions, watches, viewport claims)
    /// started over when this changed. Filled in by [`publish`].
    pub epoch: u64,
}

impl ConnectionSnapshot {
    pub fn starting(endpoint: impl Into<String>) -> Self {
        Self::new("starting", endpoint, None, None)
    }

    pub fn connecting(endpoint: impl Into<String>) -> Self {
        Self::new("connecting", endpoint, None, None)
    }

    pub fn connected(endpoint: impl Into<String>, daemon: DaemonStatus) -> Self {
        Self::new("connected", endpoint, None, Some(daemon))
    }

    /// Connected, with the last status the daemon gave, while it is not answering probes. The
    /// phase stays `connected` on purpose: the frontend stops and later restarts every store on
    /// a phase change, which is the last thing a daemon short of CPU needs.
    pub fn slow(endpoint: impl Into<String>, last_known: DaemonStatus) -> Self {
        Self::new(
            "connected",
            endpoint,
            Some(SLOW_MESSAGE.into()),
            Some(last_known),
        )
    }

    pub fn retrying(endpoint: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new("retrying", endpoint, Some(message.into()), None)
    }

    /// The retrying state built from a typed launch failure, so the pill can carry the hint and
    /// the log path instead of a bare sentence the user cannot act on.
    pub fn retrying_from_launch(endpoint: impl Into<String>, error: &DaemonLaunchError) -> Self {
        let mut snapshot = Self::new("retrying", endpoint, Some(error.to_string()), None);
        snapshot.hint = error.hint();
        snapshot.log_path = error
            .log_path()
            .map(|path| path.display().to_string())
            .or_else(|| Some(repomon_core::service::log_file().display().to_string()));
        snapshot
    }

    pub fn stopped(endpoint: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new("stopped", endpoint, Some(message.into()), None)
    }

    fn new(
        phase: &str,
        endpoint: impl Into<String>,
        message: Option<String>,
        daemon: Option<DaemonStatus>,
    ) -> Self {
        Self {
            phase: phase.into(),
            endpoint: endpoint.into(),
            message,
            hint: None,
            log_path: None,
            daemon,
            epoch: 0,
        }
    }
}

/// What a failed status probe says about the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFailure {
    /// The request went out and no answer came back in time: busy or wedged, but there.
    Slow,
    /// The connection is broken or the answer was unusable.
    Gone,
}

fn classify_probe_failure(error: &anyhow::Error) -> ProbeFailure {
    match error.downcast_ref::<CallFailure>() {
        Some(CallFailure::TimedOut { .. }) => ProbeFailure::Slow,
        _ => ProbeFailure::Gone,
    }
}

/// What to tell the webview after a failed probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Keep the connected state. One slow answer must not tear the whole interface down.
    StillConnected,
    /// Report `retrying` and see whether a daemon needs starting.
    Unreachable,
}

/// `failures` counts consecutive failed probes, this one included.
fn judge_failed_probe(kind: ProbeFailure, failures: u32) -> Verdict {
    match kind {
        ProbeFailure::Slow if failures < SLOW_PROBE_LIMIT => Verdict::StillConnected,
        _ => Verdict::Unreachable,
    }
}

fn next_backoff(current: Duration) -> Duration {
    (current * 2).clamp(RETRY_BACKOFF_MIN, RETRY_BACKOFF_MAX)
}

/// Whether two snapshots look the same on screen. Uptime is shown to the minute, so a poll that
/// only moved it by seconds changed nothing the webview would draw.
fn same_for_display(a: &ConnectionSnapshot, b: &ConnectionSnapshot) -> bool {
    let shown = |snapshot: &ConnectionSnapshot| {
        let mut shown = snapshot.clone();
        if let Some(daemon) = shown.daemon.as_mut() {
            daemon.uptime_secs /= 60;
        }
        shown
    };
    shown(a) == shown(b)
}

/// Decides whether this snapshot goes to the webview, and records it when it does.
fn should_emit(changed: bool, last_emit: &mut Option<Instant>, now: Instant) -> bool {
    let due = last_emit.is_none_or(|at| now.duration_since(at) >= UNCHANGED_EMIT_INTERVAL);
    if changed || due {
        *last_emit = Some(now);
    }
    changed || due
}

/// Is a daemon holding the endpoint? A listener that accepts counts, and so does one whose
/// accept queue is full: that daemon is alive and busy, and starting another beside it cannot
/// help. The stream is dropped at once, which closes it; unlike a `DaemonClient`, a bare stream
/// leaves nothing running behind it.
async fn endpoint_is_listening(socket: &Path) -> bool {
    match repomon_core::transport::connect(&Endpoint::from_path(socket)).await {
        Ok(_) => true,
        Err(error) => repomon_core::transport::endpoint_is_busy(&error),
    }
}

pub async fn fetch_daemon_status(client: &DaemonClient) -> Result<DaemonStatus> {
    client.call_typed("daemon.status", None).await
}

/// Shown in the stopped state when the user pressed Stop.
const STOPPED_MESSAGE: &str = "Daemon is stopped";

/// Delay between looks at a service-managed daemon that is down: doubles to its ceiling, so
/// neither the status command nor the start request runs more than every few seconds.
const SERVICE_RETRY_MIN: Duration = Duration::from_millis(500);
const SERVICE_RETRY_MAX: Duration = Duration::from_secs(8);

/// Start requests sent to the service manager before the app gives up and shows the stopped
/// state with the reason. Reset by a connection or by the user pressing Start.
const SERVICE_START_LIMIT: u32 = 3;

/// Starts and restarts the user asked for. The supervisor compares it with the count it last
/// saw, so a Start pressed after the app gave up clears that state and counts afresh.
static USER_STARTS: AtomicU64 = AtomicU64::new(0);

/// Records a Start or Restart from the user.
pub(crate) fn note_user_start() {
    USER_STARTS.fetch_add(1, Ordering::SeqCst);
}

fn user_starts() -> u64 {
    USER_STARTS.load(Ordering::SeqCst)
}

/// Whether this build has a service manager at all. Elsewhere a failed status query only means
/// "no service", as it did before the app learned about services.
const SERVICE_PLATFORM: bool = cfg!(any(target_os = "macos", target_os = "linux", windows));

fn next_service_delay(current: Duration) -> Duration {
    (current * 2).clamp(SERVICE_RETRY_MIN, SERVICE_RETRY_MAX)
}

/// What the service manager says about the daemon's job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceHealth {
    /// No service: the app starts and owns the daemon itself.
    NotInstalled,
    /// The manager reports a live process (booting, busy or about to stop). Never restarted
    /// from here: a daemon short of CPU looks exactly like this.
    Running,
    /// Installed and not running: stopped, inactive, failed, a Windows task that is only Ready,
    /// a launchd job that is loaded without a process.
    ///
    /// This includes a service stopped from the command line (`repomon daemon stop` boots the
    /// launchd job out, `systemctl --user stop` leaves it inactive) while the app never saw a
    /// Stop: the app starts it again. That is a decision, and the one the app made before it
    /// knew about services, when `ensure_daemon` started a daemon whenever none answered. Only
    /// the app's own Stop keeps it down.
    Down,
    /// Installed, but the status could not be read (the query failed or said nothing usable).
    /// Treated like `Down`, but only ever with a start that leaves a running daemon alone, and
    /// never with a daemon of the app's own.
    Unknown,
}

fn classify_service(info: &crate::control::DaemonServiceInfo) -> ServiceHealth {
    let status = info.status.trim();
    let lower = status.to_lowercase();
    if !info.service_managed {
        // `service_info` reports a status command that could not run as unmanaged. Where a
        // service manager exists that is not proof there is no service (a systemd unit file
        // is present whenever the query runs at all), so it is never read as "start your own".
        return if SERVICE_PLATFORM && lower.starts_with("error:") {
            ServiceHealth::Unknown
        } else {
            ServiceHealth::NotInstalled
        };
    }
    // `launchctl list <label>` prints the job's properties; a process shows as its PID.
    if lower.contains("\"label\"") || lower.contains("lastexitstatus") {
        return if lower.contains("\"pid\"") {
            ServiceHealth::Running
        } else {
            ServiceHealth::Down
        };
    }
    match lower.as_str() {
        // systemd `is-active`, and Task Scheduler.
        "active" | "activating" | "reloading" | "deactivating" | "refreshing" | "running"
        | "queued" => ServiceHealth::Running,
        "stopped" | "inactive" | "failed" | "dead" | "ready" | "disabled" | "could not start" => {
            ServiceHealth::Down
        }
        _ => ServiceHealth::Unknown,
    }
}

/// Backoff and attempt count for bringing a service-managed daemon back.
#[derive(Debug)]
struct ManagedRecovery {
    delay: Duration,
    starts: u32,
    /// Set once [`SERVICE_START_LIMIT`] starts came to nothing: why the app stopped asking the
    /// service manager. While set, the daemon is only probed (cheaply, with the capped backoff)
    /// and nothing is started; a daemon that answers again, or a Start from the user, clears
    /// it. Unlike `manual_stop`, this never stops the probes, so a daemon brought back by
    /// launchd, systemd or the command line is picked up by itself.
    gave_up: Option<String>,
    /// The [`USER_STARTS`] count last seen.
    user_starts_seen: u64,
}

impl ManagedRecovery {
    fn new() -> Self {
        Self {
            delay: SERVICE_RETRY_MIN,
            starts: 0,
            gave_up: None,
            user_starts_seen: 0,
        }
    }

    fn reset(&mut self) {
        self.delay = SERVICE_RETRY_MIN;
        self.starts = 0;
        self.gave_up = None;
    }

    /// Starts afresh when the user pressed Start or Restart since the last look.
    fn observe_user_starts(&mut self, seen: u64) {
        if seen != self.user_starts_seen {
            self.user_starts_seen = seen;
            self.reset();
        }
    }

    /// Records the reason for giving up and hands it back.
    fn give_up(&mut self, reason: String) -> String {
        self.gave_up = Some(reason.clone());
        reason
    }

    /// How long to wait before the next look, growing the wait after this one.
    fn next_delay(&mut self) -> Duration {
        let delay = self.delay;
        self.delay = next_service_delay(delay);
        delay
    }
}

/// What a look at an unreachable daemon came to.
#[derive(Debug)]
enum Recovery<T> {
    /// A client: connected at once, or to the daemon the app started itself.
    Ready(T),
    /// A service-managed daemon is not answering yet; say why and look again later.
    Waiting(String),
    /// The service manager could not bring the daemon up: show the stopped state with why,
    /// start nothing more, and keep probing.
    GaveUp(String),
    /// Starting an unmanaged daemon failed.
    LaunchFailed(DaemonLaunchError),
    /// The user pressed Stop: nothing was started.
    Stopped,
}

/// Decides what to do about a daemon that did not answer, and does it. An unmanaged install
/// gets `ensure_unmanaged`, as it always has. A managed one is never given a daemon of the app's
/// own: two would fight over the endpoint and leave the service manager restarting its job on
/// AddrInUse. Instead, while nothing holds the endpoint and the manager reports the job down or
/// unreadable, the manager is asked to start it, at most [`SERVICE_START_LIMIT`] times, and only
/// ever with [`ServiceStart::IfNotRunning`]: the app's view of "down" can be wrong about a
/// daemon short of CPU, and that start leaves a running daemon alone.
/// Nothing is started while `manual_stop` is set; it is read again after the status query, which
/// can take a while, so a Stop pressed meanwhile is not undone, and again after the start
/// request: a Stop pressed while it was in flight gets `stop_service`, so the Stop wins.
#[allow(clippy::too_many_arguments)]
async fn recover<T, S, SF, L, LF, ST, STF, SP, SPF, E, EF>(
    socket_override_is_none: bool,
    manual_stop: &AtomicBool,
    connect_error: &str,
    recovery: &mut ManagedRecovery,
    service_info: S,
    endpoint_occupied: L,
    start_service: ST,
    stop_service: SP,
    ensure_unmanaged: E,
) -> Recovery<T>
where
    S: FnOnce() -> SF,
    SF: std::future::Future<Output = crate::control::DaemonServiceInfo>,
    L: FnOnce() -> LF,
    LF: std::future::Future<Output = bool>,
    ST: FnOnce(ServiceStart) -> STF,
    STF: std::future::Future<Output = std::result::Result<(), String>>,
    SP: FnOnce() -> SPF,
    SPF: std::future::Future<Output = std::result::Result<(), String>>,
    E: FnOnce() -> EF,
    EF: std::future::Future<Output = std::result::Result<T, DaemonLaunchError>>,
{
    let stopped = || manual_stop.load(Ordering::SeqCst);
    if stopped() {
        return Recovery::Stopped;
    }
    // Gave up: the caller's probe already failed; ask nothing and start nothing.
    if let Some(reason) = &recovery.gave_up {
        return Recovery::GaveUp(reason.clone());
    }
    // A socket given on the command line is never the service's.
    let info = if socket_override_is_none {
        service_info().await
    } else {
        crate::control::DaemonServiceInfo {
            service_managed: false,
            status: String::new(),
        }
    };
    let health = classify_service(&info);
    if stopped() {
        return Recovery::Stopped;
    }
    if health == ServiceHealth::NotInstalled {
        return match ensure_unmanaged().await {
            Ok(client) => Recovery::Ready(client),
            Err(error) => Recovery::LaunchFailed(error),
        };
    }

    let status = info.status.trim();
    let shown_status = if status.is_empty() { "unknown" } else { status };
    if health == ServiceHealth::Running {
        return Recovery::Waiting(format!(
            "{connect_error} (service status: {shown_status}); waiting for the service"
        ));
    }
    if endpoint_occupied().await {
        return Recovery::Waiting(format!(
            "{connect_error}; a daemon holds the endpoint and has not answered yet"
        ));
    }
    if stopped() {
        return Recovery::Stopped;
    }
    if recovery.starts >= SERVICE_START_LIMIT {
        return Recovery::GaveUp(recovery.give_up(format!(
            "The daemon service was started {SERVICE_START_LIMIT} times and the daemon never answered ({connect_error}). Press Start to try again, or check the daemon log."
        )));
    }

    recovery.starts += 1;
    let started = start_service(ServiceStart::IfNotRunning).await;
    if stopped() {
        // Stop was pressed while the start request was in flight, and its own stop may have
        // run before the start landed. Stop the service again so the user's Stop wins.
        let _ = stop_service().await;
        return Recovery::Stopped;
    }
    match started {
        Ok(()) => Recovery::Waiting(format!(
            "Starting the daemon service (service status was: {shown_status})"
        )),
        Err(error) if recovery.starts >= SERVICE_START_LIMIT => Recovery::GaveUp(
            recovery.give_up(format!("Could not start the daemon service: {error}")),
        ),
        Err(error) => Recovery::Waiting(format!(
            "Could not start the daemon service: {error}; trying again"
        )),
    }
}

/// One attempt of the first connection: connect, and recover when that fails.
#[allow(clippy::too_many_arguments)]
/// After giving up, the connect is the cheap probe: a daemon that answers clears the state.
async fn initial_connect_step<T, C, CF, S, SF, L, LF, ST, STF, SP, SPF, E, EF>(
    socket_override_is_none: bool,
    manual_stop: &AtomicBool,
    recovery: &mut ManagedRecovery,
    connect: C,
    service_info: S,
    endpoint_occupied: L,
    start_service: ST,
    stop_service: SP,
    ensure_unmanaged: E,
) -> Recovery<T>
where
    C: FnOnce() -> CF,
    CF: std::future::Future<Output = anyhow::Result<T>>,
    S: FnOnce() -> SF,
    SF: std::future::Future<Output = crate::control::DaemonServiceInfo>,
    L: FnOnce() -> LF,
    LF: std::future::Future<Output = bool>,
    ST: FnOnce(ServiceStart) -> STF,
    STF: std::future::Future<Output = std::result::Result<(), String>>,
    SP: FnOnce() -> SPF,
    SPF: std::future::Future<Output = std::result::Result<(), String>>,
    E: FnOnce() -> EF,
    EF: std::future::Future<Output = std::result::Result<T, DaemonLaunchError>>,
{
    let connect_error = match connect().await {
        Ok(client) => {
            recovery.reset();
            return Recovery::Ready(client);
        }
        Err(error) => error.to_string(),
    };
    recover(
        socket_override_is_none,
        manual_stop,
        &connect_error,
        recovery,
        service_info,
        endpoint_occupied,
        start_service,
        stop_service,
        ensure_unmanaged,
    )
    .await
}

fn manually_stopped(app: &AppHandle) -> bool {
    app.state::<AppState>().manual_stop.load(Ordering::SeqCst)
}

pub async fn supervise(app: AppHandle, config: Config, socket_override: Option<PathBuf>) {
    let endpoint = app.state::<AppState>().endpoint().to_string();
    let socket = socket_override
        .clone()
        .unwrap_or_else(|| repomon_core::config::socket_path(&config));
    publish(&app, ConnectionSnapshot::connecting(&endpoint)).await;

    let manual_stop = app.state::<AppState>().manual_stop.clone();
    let mut recovery = ManagedRecovery::new();

    let client = loop {
        recovery.observe_user_starts(user_starts());
        if manually_stopped(&app) {
            // A Stop from the user: no probes and no starts until Start is pressed.
            recovery.reset();
            publish(
                &app,
                ConnectionSnapshot::stopped(&endpoint, STOPPED_MESSAGE),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        let step = initial_connect_step(
            socket_override.is_none(),
            &manual_stop,
            &mut recovery,
            || DaemonClient::connect(&socket),
            crate::control::service_info_async,
            || endpoint_is_listening(&socket),
            crate::control::service_start_kind_blocking,
            crate::control::service_stop_blocking,
            || repomon_core::launch::ensure_daemon(&config, socket_override.clone()),
        )
        .await;
        let step = match step {
            Recovery::Ready(client) => break client,
            other => other,
        };
        if manually_stopped(&app) {
            continue;
        }
        match step {
            Recovery::Ready(_) | Recovery::Stopped => {}
            Recovery::Waiting(detail) => {
                publish(&app, ConnectionSnapshot::retrying(&endpoint, detail)).await;
                tokio::time::sleep(recovery.next_delay()).await;
                publish(&app, ConnectionSnapshot::connecting(&endpoint)).await;
            }
            Recovery::GaveUp(reason) => {
                publish(&app, ConnectionSnapshot::stopped(&endpoint, reason)).await;
                tokio::time::sleep(recovery.next_delay()).await;
            }
            Recovery::LaunchFailed(error) => {
                publish(
                    &app,
                    ConnectionSnapshot::retrying_from_launch(&endpoint, &error),
                )
                .await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                publish(&app, ConnectionSnapshot::connecting(&endpoint)).await;
            }
        }
    };

    let state = app.state::<AppState>();
    let _ = state.client.set(client);

    let mut failures: u32 = 0;
    let mut last_status: Option<DaemonStatus> = None;
    let mut backoff = RETRY_BACKOFF_MIN;
    recovery.reset();

    loop {
        recovery.observe_user_starts(user_starts());
        if manually_stopped(&app) {
            // Whatever starts next is a different daemon: forget what the old one last said.
            failures = 0;
            last_status = None;
            backoff = RETRY_BACKOFF_MIN;
            recovery.reset();
            publish(
                &app,
                ConnectionSnapshot::stopped(&endpoint, STOPPED_MESSAGE),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        let client = app
            .state::<AppState>()
            .client
            .get()
            .expect("connection supervisor initialized the daemon client")
            .clone();

        match fetch_daemon_status(&client).await {
            Ok(status) => {
                failures = 0;
                backoff = RETRY_BACKOFF_MIN;
                // Clears a give-up too: the daemon came back, whoever brought it.
                recovery.reset();
                last_status = Some(status.clone());
                if !manually_stopped(&app) {
                    publish(&app, ConnectionSnapshot::connected(&endpoint, status)).await;
                }
                tokio::time::sleep(PROBE_INTERVAL).await;
            }
            Err(error) => {
                if manually_stopped(&app) {
                    continue;
                }

                failures = failures.saturating_add(1);
                if judge_failed_probe(classify_probe_failure(&error), failures)
                    == Verdict::StillConnected
                {
                    // Slow is not gone. Say so beside the connected state and ask again; no
                    // launch attempt, and no phase change for the frontend to react to.
                    if let Some(status) = last_status.clone() {
                        publish(&app, ConnectionSnapshot::slow(&endpoint, status)).await;
                    }
                    tokio::time::sleep(PROBE_INTERVAL).await;
                    continue;
                }

                let mut delay = backoff;
                if let Some(reason) = recovery.gave_up.clone() {
                    // Gave up on starting: the failed status call was the probe. Keep showing
                    // why, and look again later.
                    publish(&app, ConnectionSnapshot::stopped(&endpoint, reason)).await;
                    tokio::time::sleep(delay.max(recovery.next_delay())).await;
                    backoff = next_backoff(backoff);
                    continue;
                }

                publish(
                    &app,
                    ConnectionSnapshot::retrying(&endpoint, error.to_string()),
                )
                .await;

                // Only try to bring a daemon up when none holds the endpoint. The shared client
                // reconnects by itself on its next call, so a client handed back here is spare:
                // close it, or its connection and keepalive outlive this loop iteration for as
                // long as the daemon runs.
                if !endpoint_is_listening(&socket).await {
                    let step = recover(
                        socket_override.is_none(),
                        &manual_stop,
                        &error.to_string(),
                        &mut recovery,
                        crate::control::service_info_async,
                        || endpoint_is_listening(&socket),
                        crate::control::service_start_kind_blocking,
                        crate::control::service_stop_blocking,
                        || repomon_core::launch::ensure_daemon(&config, socket_override.clone()),
                    )
                    .await;
                    if manually_stopped(&app) {
                        continue;
                    }
                    match step {
                        Recovery::Ready(spare) => spare.shutdown(),
                        Recovery::Stopped => continue,
                        Recovery::Waiting(detail) => {
                            publish(&app, ConnectionSnapshot::retrying(&endpoint, detail)).await;
                            delay = delay.max(recovery.next_delay());
                        }
                        Recovery::GaveUp(reason) => {
                            publish(&app, ConnectionSnapshot::stopped(&endpoint, reason)).await;
                            delay = delay.max(recovery.next_delay());
                        }
                        // Prefer a relaunch failure over the less specific socket error.
                        Recovery::LaunchFailed(launch_error) => {
                            publish(
                                &app,
                                ConnectionSnapshot::retrying_from_launch(&endpoint, &launch_error),
                            )
                            .await;
                        }
                    }
                }
                tokio::time::sleep(delay).await;
                backoff = next_backoff(backoff);
            }
        }
    }
}

/// Records `snapshot` as the current state and tells the webview when it has something new to
/// draw. The poll runs every two seconds; most of the time nothing changed.
pub async fn publish<R: tauri::Runtime>(app: &AppHandle<R>, mut snapshot: ConnectionSnapshot) {
    let state = app.state::<AppState>();
    snapshot.epoch = state.client.get().map_or(0, DaemonClient::connection_epoch);
    // Stored and sent under `PUBLISHING`, so two publishers cannot store in one order and reach
    // the webview in the other. With no periodic re-send, the last event has to be the true one.
    //
    // Never under `state.connection` itself. `emit` runs the Rust listeners before it returns,
    // on this thread, and one that reads the snapshot would wait on the write lock its own
    // caller holds. That worker then never returns, the lock is never released, and the next
    // `connection_status` call parks the main thread for good: the app froze about 30 seconds
    // after every launch. `PUBLISHING` is private to this function, so nothing a listener or a
    // command does can reach it.
    static PUBLISHING: Mutex<()> = Mutex::new(());
    let _publishing = PUBLISHING.lock().unwrap_or_else(|e| e.into_inner());
    let changed = {
        let mut current = state.connection.write().unwrap_or_else(|e| e.into_inner());
        let changed = !same_for_display(&current, &snapshot);
        *current = snapshot.clone();
        changed
    };
    let emit = should_emit(
        changed,
        &mut LAST_EMIT.lock().unwrap_or_else(|e| e.into_inner()),
        Instant::now(),
    );
    if emit {
        let _ = app.emit(CONNECTION_EVENT, snapshot);
    }
}

#[cfg(test)]
mod tests {
    /// A Rust listener that reads the connection state while it is being published. `emit` runs
    /// listeners on the publishing thread, so if `publish` still held the state's write lock the
    /// listener would wait on it for ever. That froze the app about 30 seconds after launch.
    #[test]
    fn a_listener_that_reads_the_connection_does_not_deadlock_publish() {
        use tauri::{Listener, Manager};
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let app = tauri::test::mock_app();
            app.manage(crate::state::AppState::new(PathBuf::from("/tmp/none.sock")));
            let handle = app.handle().clone();
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (listener_app, counted) = (handle.clone(), reads.clone());
            handle.listen(super::CONNECTION_EVENT, move |_event| {
                let state = listener_app.state::<crate::state::AppState>();
                let _phase = state.connection.read().unwrap().phase.clone();
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                // Two states that differ on screen, so both are sent.
                super::publish(
                    &handle,
                    super::ConnectionSnapshot::retrying("/tmp/none.sock", "first"),
                )
                .await;
                super::publish(
                    &handle,
                    super::ConnectionSnapshot::retrying("/tmp/none.sock", "second"),
                )
                .await;
            });
            // A command reading the state afterwards, as `connection_status` does.
            let state = handle.state::<crate::state::AppState>();
            let message = state.connection.read().unwrap().message.clone();
            let _ = done.send((reads.load(std::sync::atomic::Ordering::SeqCst), message));
        });
        let (reads, message) = finished
            .recv_timeout(Duration::from_secs(20))
            .expect("publish never returned: a listener is waiting on a lock publish holds");
        assert!(reads >= 1, "the listener ran");
        assert_eq!(message.as_deref(), Some("second"));
    }

    // The framed-socket test binds a real Unix socket; on Windows the daemon transport is a
    // named pipe and the equivalent end-to-end path is covered by the daemon's own tests.
    #[cfg(unix)]
    use repomon_core::client::DaemonClient;
    #[cfg(unix)]
    use repomon_core::protocol::{Request, Response, read_frame, write_message};
    #[cfg(unix)]
    use serde_json::json;
    #[cfg(unix)]
    use tokio::net::UnixListener;

    #[cfg(unix)]
    use super::fetch_daemon_status;
    use std::path::PathBuf;

    use std::time::{Duration, Instant};

    use repomon_core::client::CallFailure;
    use repomon_core::launch::DaemonLaunchError;

    use super::{
        ConnectionSnapshot, DaemonStatus, ProbeFailure, RETRY_BACKOFF_MAX, RETRY_BACKOFF_MIN,
        SLOW_PROBE_LIMIT, UNCHANGED_EMIT_INTERVAL, Verdict, classify_probe_failure,
        judge_failed_probe, next_backoff, same_for_display, should_emit,
    };

    fn status(uptime_secs: u64) -> DaemonStatus {
        DaemonStatus {
            uptime_secs,
            repos: 4,
            lanes: 7,
            db_size_bytes: 8192,
            version: "0.5.0".into(),
            protocol_revision: Some(2),
            capabilities: vec!["terminal.checkpoint.v1".into()],
        }
    }

    #[test]
    fn only_an_unanswered_request_counts_as_slow() {
        let timed_out: anyhow::Error = CallFailure::TimedOut {
            method: "daemon.status".into(),
        }
        .into();
        assert_eq!(classify_probe_failure(&timed_out), ProbeFailure::Slow);
        // The type survives the context a caller may wrap around it.
        assert_eq!(
            classify_probe_failure(&timed_out.context("probing the daemon")),
            ProbeFailure::Slow
        );

        let closed: anyhow::Error = CallFailure::Disconnected.into();
        assert_eq!(classify_probe_failure(&closed), ProbeFailure::Gone);
        let refused =
            anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
                .context("reconnecting to daemon at /tmp/repomon.sock");
        assert_eq!(classify_probe_failure(&refused), ProbeFailure::Gone);
        // A message that merely says "timed out" is not the typed timeout.
        let lookalike = anyhow::anyhow!("request 'daemon.status' timed out");
        assert_eq!(classify_probe_failure(&lookalike), ProbeFailure::Gone);
    }

    #[test]
    fn a_slow_daemon_stays_connected_until_the_limit_and_a_broken_one_never_does() {
        assert_eq!(SLOW_PROBE_LIMIT, 3);
        assert_eq!(
            judge_failed_probe(ProbeFailure::Slow, 1),
            Verdict::StillConnected
        );
        assert_eq!(
            judge_failed_probe(ProbeFailure::Slow, 2),
            Verdict::StillConnected
        );
        assert_eq!(
            judge_failed_probe(ProbeFailure::Slow, 3),
            Verdict::Unreachable
        );
        assert_eq!(
            judge_failed_probe(ProbeFailure::Slow, 40),
            Verdict::Unreachable
        );
        assert_eq!(
            judge_failed_probe(ProbeFailure::Gone, 1),
            Verdict::Unreachable
        );
    }

    #[test]
    fn a_slow_snapshot_keeps_the_connected_phase_and_the_last_status() {
        let slow = ConnectionSnapshot::slow("/tmp/repomon-test.sock", status(75));
        assert_eq!(slow.phase, "connected");
        assert_eq!(slow.daemon, Some(status(75)));
        assert!(
            slow.message
                .as_deref()
                .is_some_and(|m| m.contains("still connected"))
        );
        // It differs from the healthy snapshot, so the webview is told once when it starts
        // and once when it clears.
        let healthy = ConnectionSnapshot::connected("/tmp/repomon-test.sock", status(75));
        assert!(!same_for_display(&healthy, &slow));
    }

    #[test]
    fn retry_backoff_doubles_to_its_ceiling() {
        let mut delay = RETRY_BACKOFF_MIN;
        let mut seen = vec![delay];
        for _ in 0..8 {
            delay = next_backoff(delay);
            seen.push(delay);
        }
        assert_eq!(
            &seen[..6],
            &[250, 500, 1000, 2000, 4000, 5000].map(Duration::from_millis)
        );
        assert!(seen.iter().all(|d| *d <= RETRY_BACKOFF_MAX));
        assert_eq!(*seen.last().unwrap(), RETRY_BACKOFF_MAX);
    }

    #[test]
    fn uptime_only_counts_as_a_change_when_the_displayed_minute_moves() {
        let endpoint = "/tmp/repomon-test.sock";
        let at = |uptime| ConnectionSnapshot::connected(endpoint, status(uptime));
        assert!(same_for_display(&at(61), &at(63)));
        assert!(same_for_display(&at(61), &at(119)));
        assert!(!same_for_display(&at(119), &at(120)));

        // Everything else is a change: counts, phase, message, and a reconnect.
        let mut more_lanes = at(61);
        more_lanes.daemon.as_mut().unwrap().lanes = 8;
        assert!(!same_for_display(&at(61), &more_lanes));
        assert!(!same_for_display(
            &at(61),
            &ConnectionSnapshot::retrying(endpoint, "socket closed")
        ));
        let mut reconnected = at(61);
        reconnected.epoch = 2;
        assert!(!same_for_display(&at(61), &reconnected));
        let stopped = ConnectionSnapshot::stopped(endpoint, "Daemon is stopped");
        assert!(same_for_display(&stopped, &stopped.clone()));
    }

    #[test]
    fn unchanged_snapshots_are_sent_once_and_then_only_as_a_slow_heartbeat() {
        let start = Instant::now();
        let mut last = None;
        // The first snapshot always goes out.
        assert!(should_emit(false, &mut last, start));
        // The two-second poll with nothing new stays quiet.
        for seconds in [2, 4, 28] {
            assert!(!should_emit(
                false,
                &mut last,
                start + Duration::from_secs(seconds)
            ));
        }
        // A change goes out at once and restarts the heartbeat clock.
        let changed_at = start + Duration::from_secs(29);
        assert!(should_emit(true, &mut last, changed_at));
        assert!(!should_emit(
            false,
            &mut last,
            changed_at + UNCHANGED_EMIT_INTERVAL - Duration::from_secs(1)
        ));
        // The heartbeat repairs a webview that missed an event.
        assert!(should_emit(
            false,
            &mut last,
            changed_at + UNCHANGED_EMIT_INTERVAL
        ));
    }

    #[test]
    fn snapshots_keep_phase_endpoint_and_status_together() {
        let endpoint = "/tmp/repomon-test.sock";
        let status = DaemonStatus {
            uptime_secs: 75,
            repos: 4,
            lanes: 7,
            db_size_bytes: 8192,
            version: "0.5.0".into(),
            protocol_revision: Some(2),
            capabilities: vec!["terminal.checkpoint.v1".into()],
        };

        let connecting = ConnectionSnapshot::connecting(endpoint);
        assert_eq!(connecting.phase, "connecting");
        assert_eq!(connecting.endpoint, endpoint);
        assert!(connecting.daemon.is_none());
        // No connection yet; `publish` fills in the client's epoch once there is one.
        assert_eq!(connecting.epoch, 0);
        assert_eq!(
            serde_json::to_value(&connecting).unwrap()["epoch"],
            serde_json::json!(0)
        );

        let connected = ConnectionSnapshot::connected(endpoint, status.clone());
        assert_eq!(connected.phase, "connected");
        assert_eq!(connected.daemon, Some(status));

        let retrying = ConnectionSnapshot::retrying(endpoint, "socket closed");
        assert_eq!(retrying.phase, "retrying");
        assert_eq!(retrying.message.as_deref(), Some("socket closed"));
        assert!(retrying.hint.is_none());
        assert!(retrying.log_path.is_none());
    }

    #[test]
    fn a_launch_failure_reaches_the_pill_with_its_hint_and_log() {
        let error = DaemonLaunchError::DaemonExited {
            code: "exit code -1073741515 / 0xC0000135".into(),
            log_tail: "[launch] failed to connect".into(),
            log_path: PathBuf::from("/tmp/logs/repomond.out.log"),
        };
        let snapshot = ConnectionSnapshot::retrying_from_launch(r"\\.\pipe\repomon-azama", &error);

        assert_eq!(snapshot.phase, "retrying");
        assert!(snapshot.message.unwrap().contains("exited immediately"));
        assert!(snapshot.hint.unwrap().contains("Visual C++"));
        assert_eq!(
            snapshot.log_path.as_deref(),
            Some("/tmp/logs/repomond.out.log")
        );
    }

    #[test]
    fn a_launch_failure_without_a_log_still_offers_the_daemon_log() {
        let error = DaemonLaunchError::DaemonMissing {
            path: PathBuf::from("/Applications/Repomon.app/Contents/MacOS/repomond"),
        };
        let snapshot = ConnectionSnapshot::retrying_from_launch("/tmp/repomon-test.sock", &error);

        assert!(snapshot.hint.unwrap().contains("Reinstall Repomon"));
        assert!(
            snapshot
                .log_path
                .expect("a fallback log path")
                .contains("repomond.out.log")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn maps_daemon_status_from_a_framed_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("desktop-status.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (mut read, mut write) = stream.into_split();
            let frame = read_frame(&mut read).await.unwrap().unwrap();
            let request: Request = serde_json::from_slice(&frame).unwrap();
            assert_eq!(request.method, "daemon.status");
            write_message(
                &mut write,
                &Response::ok(
                    request.id,
                    json!({
                        "uptime_secs": 61,
                        "repos": 3,
                        "lanes": 5,
                        "db_size_bytes": 4096,
                        "version": "0.5.0",
                        "protocol_revision": 2,
                        "capabilities": ["terminal.checkpoint.v1"]
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let client = DaemonClient::connect(&socket).await.unwrap();
        let status = fetch_daemon_status(&client).await.unwrap();

        assert_eq!(status.uptime_secs, 61);
        assert_eq!(status.repos, 3);
        assert_eq!(status.lanes, 5);
        assert_eq!(status.version, "0.5.0");
        assert_eq!(status.protocol_revision, Some(2));
        assert_eq!(status.capabilities, vec!["terminal.checkpoint.v1"]);
    }

    mod managed {
        use std::cell::{Cell, RefCell};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        use repomon_core::launch::DaemonLaunchError;

        use super::super::{
            ManagedRecovery, Recovery, SERVICE_RETRY_MAX, SERVICE_RETRY_MIN, SERVICE_START_LIMIT,
            ServiceHealth, classify_service, initial_connect_step, next_service_delay, recover,
        };
        use crate::control::{DaemonServiceInfo, ServiceStart};

        fn info(service_managed: bool, status: &str) -> DaemonServiceInfo {
            DaemonServiceInfo {
                service_managed,
                status: status.into(),
            }
        }

        /// Every side effect one recovery step had.
        #[derive(Default)]
        struct Calls {
            status: Cell<usize>,
            /// The kind of every start request, in order.
            starts: RefCell<Vec<ServiceStart>>,
            stops: Cell<usize>,
            ensures: Cell<usize>,
        }

        impl Calls {
            fn start_count(&self) -> usize {
                self.starts.borrow().len()
            }

            /// Automatic recovery never sent a start that could kill a running daemon.
            fn assert_only_non_killing_starts(&self, context: &str) {
                assert!(
                    self.starts
                        .borrow()
                        .iter()
                        .all(|kind| *kind == ServiceStart::IfNotRunning),
                    "{context}: {:?}",
                    self.starts.borrow()
                );
            }
        }

        /// One first-connection attempt. `connects` says whether the daemon answers; the service
        /// reports `status`, the endpoint is `occupied` or free, and `start` is the service
        /// manager's answer to a start request. `on_start` runs while the start is in flight.
        #[allow(clippy::too_many_arguments)]
        async fn step_with(
            calls: &Calls,
            recovery: &mut ManagedRecovery,
            manual_stop: &AtomicBool,
            connects: bool,
            status: DaemonServiceInfo,
            occupied: bool,
            start: Result<(), String>,
            on_start: impl FnOnce(),
        ) -> Recovery<()> {
            initial_connect_step(
                true,
                manual_stop,
                recovery,
                || async move {
                    if connects {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("connection refused"))
                    }
                },
                || {
                    calls.status.set(calls.status.get() + 1);
                    async move { status }
                },
                || async move { occupied },
                |kind| {
                    calls.starts.borrow_mut().push(kind);
                    on_start();
                    async move { start }
                },
                || {
                    calls.stops.set(calls.stops.get() + 1);
                    async { Ok(()) }
                },
                || {
                    calls.ensures.set(calls.ensures.get() + 1);
                    async { Ok::<(), DaemonLaunchError>(()) }
                },
            )
            .await
        }

        /// One attempt against a daemon that never answers.
        async fn step(
            calls: &Calls,
            recovery: &mut ManagedRecovery,
            status: DaemonServiceInfo,
            occupied: bool,
            start: Result<(), String>,
        ) -> Recovery<()> {
            step_with(
                calls,
                recovery,
                &AtomicBool::new(false),
                false,
                status,
                occupied,
                start,
                || {},
            )
            .await
        }

        #[test]
        fn statuses_from_every_service_manager_are_classified() {
            let health = |managed, status| classify_service(&info(managed, status));
            assert_eq!(health(false, "not installed"), ServiceHealth::NotInstalled);
            assert_eq!(health(true, "active"), ServiceHealth::Running);
            assert_eq!(health(true, "activating"), ServiceHealth::Running);
            assert_eq!(health(true, "Running"), ServiceHealth::Running);
            assert_eq!(health(true, "stopped"), ServiceHealth::Down);
            assert_eq!(health(true, "inactive"), ServiceHealth::Down);
            assert_eq!(health(true, "failed"), ServiceHealth::Down);
            assert_eq!(health(true, "Ready"), ServiceHealth::Down);
            assert_eq!(health(true, "unknown"), ServiceHealth::Unknown);
            let loaded = "{\n\t\"Label\" = \"com.repomon.daemon\";\n\t\"LastExitStatus\" = 256;\n";
            assert_eq!(health(true, loaded), ServiceHealth::Down);
            let running = format!("{loaded}\t\"PID\" = 4321;\n}};");
            assert_eq!(health(true, &running), ServiceHealth::Running);
            // A status command that failed is not read as "no service" where one can exist.
            let failed_query = health(false, "error: systemctl not found");
            if super::super::SERVICE_PLATFORM {
                assert_eq!(failed_query, ServiceHealth::Unknown);
            } else {
                assert_eq!(failed_query, ServiceHealth::NotInstalled);
            }
        }

        #[test]
        fn a_status_query_that_failed_or_said_nothing_usable_is_unknown() {
            // What `service::status` now reports for a launchctl or systemctl query that could
            // not run or failed, instead of "stopped".
            assert_eq!(
                classify_service(&info(true, "unknown")),
                ServiceHealth::Unknown
            );
            assert_eq!(classify_service(&info(true, "")), ServiceHealth::Unknown);
            assert_eq!(
                classify_service(&info(true, "Could not connect to bus")),
                ServiceHealth::Unknown
            );
            let launchd_failed = repomon_core::service::launchd_status_from_list(
                repomon_core::service::LaunchdListProbe::Failed,
                true,
            );
            assert_eq!(
                classify_service(&crate::control::service_info(Ok(launchd_failed))),
                ServiceHealth::Unknown
            );
        }

        #[tokio::test]
        async fn automatic_recovery_only_ever_sends_the_start_that_cannot_kill() {
            let loaded = "{\n\t\"Label\" = \"com.repomon.daemon\";\n\t\"LastExitStatus\" = 256;\n";
            for status in [
                "Ready",
                "failed",
                "unknown",
                "stopped",
                "inactive",
                "dead",
                "disabled",
                "could not start",
                "",
                loaded,
            ] {
                let calls = Calls::default();
                let mut recovery = ManagedRecovery::new();
                let result = step(&calls, &mut recovery, info(true, status), false, Ok(())).await;
                assert!(
                    matches!(result, Recovery::Waiting(_)),
                    "{status}: {result:?}"
                );
                assert_eq!(calls.start_count(), 1, "{status}: one start request");
                calls.assert_only_non_killing_starts(status);
                assert_eq!(
                    calls.ensures.get(),
                    0,
                    "{status}: no daemon of the app's own"
                );
                assert_eq!(calls.stops.get(), 0, "{status}: nothing stopped");
            }

            // Through every retry up to the give-up, too.
            let calls = Calls::default();
            let mut recovery = ManagedRecovery::new();
            for attempt in 0..10 {
                let start = if attempt % 2 == 0 {
                    Err("refused".to_string())
                } else {
                    Ok(())
                };
                step(&calls, &mut recovery, info(true, "unknown"), false, start).await;
            }
            assert_eq!(calls.start_count(), SERVICE_START_LIMIT as usize);
            calls.assert_only_non_killing_starts("retries");
        }

        #[tokio::test]
        async fn a_status_that_could_not_be_read_never_spawns_an_unmanaged_daemon() {
            if !super::super::SERVICE_PLATFORM {
                return;
            }
            for status in [
                info(false, "error: systemctl not found"),
                info(true, "unknown"),
            ] {
                let calls = Calls::default();
                let mut recovery = ManagedRecovery::new();
                let shown = status.status.clone();
                let result = step(&calls, &mut recovery, status, false, Ok(())).await;
                assert!(
                    matches!(result, Recovery::Waiting(_)),
                    "{shown}: {result:?}"
                );
                assert_eq!(calls.ensures.get(), 0, "{shown}");
                assert_eq!(calls.start_count(), 1, "{shown}");
                calls.assert_only_non_killing_starts(&shown);
            }
        }

        #[tokio::test]
        async fn a_running_service_or_an_occupied_endpoint_is_left_alone() {
            // The manager says the job has a process: booting or short of CPU, not gone.
            let calls = Calls::default();
            let mut recovery = ManagedRecovery::new();
            let result = step(&calls, &mut recovery, info(true, "active"), false, Ok(())).await;
            assert!(matches!(result, Recovery::Waiting(_)), "{result:?}");
            assert_eq!(calls.start_count(), 0);
            assert_eq!(calls.ensures.get(), 0);

            // Down by its status, but something holds the endpoint: a start would restart it.
            let result = step(&calls, &mut recovery, info(true, "Ready"), true, Ok(())).await;
            assert!(matches!(result, Recovery::Waiting(_)), "{result:?}");
            assert_eq!(calls.start_count(), 0);
            assert_eq!(calls.ensures.get(), 0);
        }

        #[tokio::test]
        async fn manual_stop_prevents_any_automatic_start() {
            let calls = Calls::default();
            let mut recovery = ManagedRecovery::new();

            // Stopped before the look: not even the status command runs.
            for status in ["stopped", "Ready", "failed", "unknown", "not installed"] {
                let managed = status != "not installed";
                let result = step_with(
                    &calls,
                    &mut recovery,
                    &AtomicBool::new(true),
                    false,
                    info(managed, status),
                    false,
                    Ok(()),
                    || {},
                )
                .await;
                assert!(matches!(result, Recovery::Stopped), "{status}: {result:?}");
            }
            assert_eq!(calls.status.get(), 0);

            // Stop pressed while the status query ran: the start is not sent.
            let manual_stop = AtomicBool::new(false);
            let starts = Cell::new(0);
            let ensures = Cell::new(0);
            let result: Recovery<()> = recover(
                true,
                &manual_stop,
                "connection refused",
                &mut recovery,
                || {
                    manual_stop.store(true, Ordering::SeqCst);
                    async { info(true, "stopped") }
                },
                || async { false },
                |_| {
                    starts.set(starts.get() + 1);
                    async { Ok(()) }
                },
                || async { Ok(()) },
                || {
                    ensures.set(ensures.get() + 1);
                    async { Ok(()) }
                },
            )
            .await;
            assert!(matches!(result, Recovery::Stopped), "{result:?}");
            assert_eq!(starts.get(), 0);
            assert_eq!(ensures.get(), 0);
            assert_eq!(recovery.starts, 0);
        }

        #[tokio::test]
        async fn stop_pressed_during_an_in_flight_start_stops_the_service_again() {
            for start in [Ok(()), Err("refused".to_string())] {
                let calls = Calls::default();
                let mut recovery = ManagedRecovery::new();
                let manual_stop = AtomicBool::new(false);
                let result = step_with(
                    &calls,
                    &mut recovery,
                    &manual_stop,
                    false,
                    info(true, "stopped"),
                    false,
                    start.clone(),
                    || manual_stop.store(true, Ordering::SeqCst),
                )
                .await;
                assert!(matches!(result, Recovery::Stopped), "{start:?}: {result:?}");
                assert_eq!(calls.start_count(), 1);
                assert_eq!(calls.stops.get(), 1, "{start:?}: the Stop wins");

                // And nothing comes back: later looks neither query, start nor reconnect.
                for _ in 0..3 {
                    let result = step_with(
                        &calls,
                        &mut recovery,
                        &manual_stop,
                        false,
                        info(true, "stopped"),
                        false,
                        Ok(()),
                        || {},
                    )
                    .await;
                    assert!(matches!(result, Recovery::Stopped), "{result:?}");
                }
                assert_eq!(calls.status.get(), 1);
                assert_eq!(calls.start_count(), 1);
                assert_eq!(calls.stops.get(), 1);
                assert_eq!(calls.ensures.get(), 0);
            }

            // Without a Stop, a start that returns stops nothing.
            let calls = Calls::default();
            let mut recovery = ManagedRecovery::new();
            step(&calls, &mut recovery, info(true, "stopped"), false, Ok(())).await;
            assert_eq!(calls.stops.get(), 0);
        }

        #[tokio::test]
        async fn repeated_start_failures_end_in_stopped_with_the_error() {
            let calls = Calls::default();
            let mut recovery = ManagedRecovery::new();
            let mut outcomes = Vec::new();
            for attempt in 1..=10 {
                let result = step(
                    &calls,
                    &mut recovery,
                    info(true, "failed"),
                    false,
                    Err(format!("start request {attempt} refused")),
                )
                .await;
                let gave_up = matches!(result, Recovery::GaveUp(_));
                outcomes.push(result);
                if gave_up {
                    break;
                }
            }
            assert_eq!(outcomes.len(), SERVICE_START_LIMIT as usize);
            assert_eq!(calls.start_count(), SERVICE_START_LIMIT as usize);
            assert_eq!(calls.ensures.get(), 0);
            match outcomes.last().unwrap() {
                Recovery::GaveUp(reason) => {
                    assert!(reason.contains("start request 3 refused"), "{reason}");
                    assert_eq!(recovery.gave_up.as_deref(), Some(reason.as_str()));
                }
                other => panic!("expected to give up, got {other:?}"),
            }

            // Starts that succeed but never produce a daemon are bounded the same way.
            let calls = Calls::default();
            let mut recovery = ManagedRecovery::new();
            let mut last = None;
            for _ in 0..10 {
                let result = step(&calls, &mut recovery, info(true, "failed"), false, Ok(())).await;
                let gave_up = matches!(result, Recovery::GaveUp(_));
                last = Some(result);
                if gave_up {
                    break;
                }
            }
            assert!(matches!(last, Some(Recovery::GaveUp(_))), "{last:?}");
            assert_eq!(calls.start_count(), SERVICE_START_LIMIT as usize);

            // The user pressing Start resets the count. That used to be `reset` alone; it is now
            // the Start counter the supervisor watches, which clears the give-up as well.
            recovery.observe_user_starts(recovery.user_starts_seen + 1);
            assert!(recovery.gave_up.is_none());
            step(&calls, &mut recovery, info(true, "failed"), false, Ok(())).await;
            assert_eq!(calls.start_count(), SERVICE_START_LIMIT as usize + 1);
            calls.assert_only_non_killing_starts("after Start");
        }

        #[tokio::test]
        async fn after_giving_up_only_probes_run_and_an_answer_clears_the_state() {
            let calls = Calls::default();
            let mut recovery = ManagedRecovery::new();
            for _ in 0..10 {
                let result = step(&calls, &mut recovery, info(true, "failed"), false, Ok(())).await;
                if matches!(result, Recovery::GaveUp(_)) {
                    break;
                }
            }
            assert!(recovery.gave_up.is_some());
            let (queries, starts) = (calls.status.get(), calls.start_count());

            // Still down: the connect was the probe, and nothing else happens.
            for _ in 0..5 {
                let result = step(&calls, &mut recovery, info(true, "failed"), false, Ok(())).await;
                assert!(matches!(result, Recovery::GaveUp(_)), "{result:?}");
            }
            assert_eq!(calls.status.get(), queries, "no status queries");
            assert_eq!(calls.start_count(), starts, "no starts");
            assert_eq!(calls.ensures.get(), 0);

            // launchd's KeepAlive, or the command line, brought the daemon back.
            let result = step_with(
                &calls,
                &mut recovery,
                &AtomicBool::new(false),
                true,
                info(true, "failed"),
                false,
                Ok(()),
                || {},
            )
            .await;
            assert!(matches!(result, Recovery::Ready(())), "{result:?}");
            assert!(recovery.gave_up.is_none(), "the answer clears the give-up");
            assert_eq!(recovery.starts, 0, "and the count");
            assert_eq!(calls.start_count(), starts, "without any start");
            assert_eq!(calls.stops.get(), 0);
        }

        #[tokio::test]
        async fn an_unmanaged_install_still_ensures_its_own_daemon() {
            let calls = Calls::default();
            let mut recovery = ManagedRecovery::new();
            let result = step(
                &calls,
                &mut recovery,
                info(false, "not installed"),
                false,
                Ok(()),
            )
            .await;
            assert!(matches!(result, Recovery::Ready(())));
            assert_eq!(calls.ensures.get(), 1);
            assert_eq!(calls.start_count(), 0);

            // A socket given on the command line never asks the service at all.
            let status_calls = Cell::new(0);
            let ensures = Cell::new(0);
            let result = recover(
                false,
                &AtomicBool::new(false),
                "connection refused",
                &mut recovery,
                || {
                    status_calls.set(status_calls.get() + 1);
                    async { info(true, "stopped") }
                },
                || async { false },
                |_| async { Ok(()) },
                || async { Ok(()) },
                || {
                    ensures.set(ensures.get() + 1);
                    async { Ok::<(), DaemonLaunchError>(()) }
                },
            )
            .await;
            assert!(matches!(result, Recovery::Ready(())));
            assert_eq!(status_calls.get(), 0);
            assert_eq!(ensures.get(), 1);

            // A launch failure is handed back as one.
            let result: Recovery<()> = recover(
                true,
                &AtomicBool::new(false),
                "connection refused",
                &mut recovery,
                || async { info(false, "not installed") },
                || async { false },
                |_| async { Ok(()) },
                || async { Ok(()) },
                || async {
                    Err(DaemonLaunchError::DaemonMissing {
                        path: "/nowhere/repomond".into(),
                    })
                },
            )
            .await;
            assert!(matches!(result, Recovery::LaunchFailed(_)));
        }

        #[tokio::test]
        async fn a_daemon_that_answers_needs_no_recovery() {
            let calls = Calls::default();
            let mut recovery = ManagedRecovery::new();
            let result: Recovery<u8> = initial_connect_step(
                true,
                &AtomicBool::new(false),
                &mut recovery,
                || async { Ok(7u8) },
                || {
                    calls.status.set(1);
                    async { info(true, "stopped") }
                },
                || async { false },
                |_| async { Ok(()) },
                || async { Ok(()) },
                || async { Ok(0u8) },
            )
            .await;
            assert!(matches!(result, Recovery::Ready(7)));
            assert_eq!(calls.status.get(), 0);
        }

        #[test]
        fn service_backoff_grows_and_is_capped() {
            let mut recovery = ManagedRecovery::new();
            let delays: Vec<Duration> = (0..8).map(|_| recovery.next_delay()).collect();
            assert_eq!(
                &delays[..6],
                &[500, 1000, 2000, 4000, 8000, 8000].map(Duration::from_millis)
            );
            assert!(delays.windows(2).all(|pair| pair[0] <= pair[1]));
            assert!(delays.iter().all(|delay| *delay <= SERVICE_RETRY_MAX));
            assert_eq!(next_service_delay(SERVICE_RETRY_MAX), SERVICE_RETRY_MAX);
            recovery.reset();
            assert_eq!(recovery.next_delay(), SERVICE_RETRY_MIN);
        }

        #[test]
        fn a_user_start_is_seen_once() {
            let mut recovery = ManagedRecovery::new();
            recovery.gave_up = Some("gave up".into());
            recovery.starts = SERVICE_START_LIMIT;
            recovery.observe_user_starts(0);
            assert!(recovery.gave_up.is_some(), "no Start pressed yet");
            recovery.observe_user_starts(1);
            assert!(recovery.gave_up.is_none());
            assert_eq!(recovery.starts, 0);
            recovery.gave_up = Some("gave up again".into());
            recovery.observe_user_starts(1);
            assert!(recovery.gave_up.is_some(), "the same Start counts once");
        }
    }
}
