use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, RwLock};

use repomon_core::client::DaemonClient;
use repomon_core::protocol::Notification;
use tokio::sync::OnceCell;
use tokio::sync::{broadcast, oneshot};

use crate::connection::ConnectionSnapshot;
use crate::lanes::SharedLaneRoots;
use crate::terminal::RouteFrame;

/// Per-window byte routes fed by the demux task, tagged with the watch generation that owns them.
pub type TerminalRoutes = Arc<Mutex<HashMap<String, (u64, broadcast::Sender<Arc<RouteFrame>>)>>>;
/// Active terminal watch cancel handle tagged with its monotonic generation id.
pub type TerminalWatches = Arc<Mutex<HashMap<String, (u64, oneshot::Sender<oneshot::Sender<()>>)>>>;

/// Room for a burst of UI events while the webview's forwarder is busy. A forwarder that still
/// falls behind tells its listeners so (`event.client.lagged`) instead of dropping silently.
const UI_EVENT_CAPACITY: usize = 1024;

pub struct AppState {
    pub client: OnceCell<DaemonClient>,
    pub connection: RwLock<ConnectionSnapshot>,
    pub manual_stop: Arc<AtomicBool>,
    pub terminal_watches: TerminalWatches,
    /// Serializes `term_watch` / `term_unwatch` transitions per window so overlapping calls never
    /// tear down a replacement watch's route or daemon subscription.
    pub terminal_watch_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    pub terminal_watch_gen: AtomicU64,
    /// Per-window byte routes fed by the demux task: each `event.agent.bytes` chunk is
    /// matched, decoded, and routed exactly once instead of being cloned into every mounted
    /// pane's own subscription and filtered N-1 times.
    pub terminal_routes: TerminalRoutes,
    /// Non-bytes daemon events, re-broadcast by the demux for `daemon_subscribe` - so UI
    /// event listeners never receive (and drop) the byte firehose.
    pub ui_events: broadcast::Sender<Notification>,
    /// The one task per webview that forwards `ui_events` to it, keyed by webview label. A new
    /// `daemon_subscribe` from the same webview (a reload, for instance) replaces the old task
    /// rather than adding to it.
    pub ui_forwarders: Mutex<HashMap<String, tauri::async_runtime::JoinHandle<()>>>,
    /// Spawns the demux task exactly once per app run (both `daemon_subscribe` and
    /// `term_watch` race to be first).
    pub demux_started: OnceCell<()>,
    /// Worktree roots from the daemon's lane list, kept briefly so path checks do not each cost a
    /// daemon call.
    pub lane_roots: SharedLaneRoots,
    endpoint: String,
}

impl AppState {
    pub fn new(endpoint: PathBuf) -> Self {
        let endpoint = endpoint.to_string_lossy().into_owned();
        Self {
            client: OnceCell::new(),
            connection: RwLock::new(ConnectionSnapshot::starting(&endpoint)),
            manual_stop: Arc::new(AtomicBool::new(false)),
            terminal_watches: Arc::new(Mutex::new(HashMap::new())),
            terminal_watch_locks: Arc::new(Mutex::new(HashMap::new())),
            terminal_watch_gen: AtomicU64::new(1),
            terminal_routes: Arc::new(Mutex::new(HashMap::new())),
            ui_events: broadcast::channel(UI_EVENT_CAPACITY).0,
            ui_forwarders: Mutex::new(HashMap::new()),
            demux_started: OnceCell::new(),
            lane_roots: SharedLaneRoots::default(),
            endpoint,
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}
