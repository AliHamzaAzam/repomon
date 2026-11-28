//! Shares one backend byte stream per window across subscribers. Generation checks prevent a stale
//! stream’s EOF from removing its replacement.
//!
//! A backend stream can end while its window is still alive: a tmux control client that fell
//! too far behind, a host that dropped a slow subscriber, a pipe that broke. That is not the
//! window dying, and reporting it as such is how a busy machine turned into "the session
//! disconnected". The forwarder reopens the stream under a new generation instead and only
//! reports `event.agent.stream_closed` once the window is known to be gone or reopening has
//! failed for good.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use repomon_core::model::LaneId;
use repomon_core::protocol::Notification;
use repomon_core::{ByteStreamEvent, SessionBackend};
use tokio::sync::Mutex;

use crate::pubsub::{self, EventTx};

/// One window's single shared byte stream and the connections watching it.
pub struct WatchEntry {
    /// The lane this window belongs to (so `on:false`-without-window can match a session's watched
    /// windows to a lane by field, not by resolving a default window name).
    pub lane: LaneId,
    /// Connection ids sharing this window's single stream. The stream stops when this empties.
    pub refs: HashSet<u64>,
    /// Globally-unique tag for THIS stream instance; guards EOF cleanup against a stop→restart
    /// race (see the module doc).
    pub generation: u64,
    /// Backend stream identity, used to close only the generation this entry owns.
    pub backend_tag: u64,
    /// Last raw PTY chunk accepted from this generation.
    pub sequence: Arc<AtomicU64>,
    /// Last pane grid observed by either a mediated resize or the byte-watch grid probe.
    pub grid: Option<(u16, u16)>,
}

/// The registry of live byte watches, keyed by window. `Arc<Mutex<…>>` so the forwarder task can
/// hold its own handle and remove its entry when the stream closes.
pub type Watches = Arc<Mutex<HashMap<String, WatchEntry>>>;

/// One byte stream's stable identity and current position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamCursor {
    pub generation: u64,
    pub sequence: u64,
}

impl WatchEntry {
    fn cursor(&self) -> StreamCursor {
        StreamCursor {
            generation: self.generation,
            sequence: self.sequence.load(Ordering::Acquire),
        }
    }
}

/// Hands out a fresh generation to every new stream instance. Global and monotonic: uniqueness
/// across all windows is all the EOF guard needs.
///
/// The counter starts at the wall clock in milliseconds rather than at zero. A client that
/// outlives a daemon restart still holds the generation of the stream it was reading, and a
/// counter that restarted at zero would hand the replacement stream that same number, so the
/// client could not tell the two apart. Milliseconds stay well inside what a JSON number
/// carries exactly, and no run allocates a thousand generations a second.
fn next_generation() -> u64 {
    static NEXT: std::sync::OnceLock<AtomicU64> = std::sync::OnceLock::new();
    NEXT.get_or_init(|| {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        AtomicU64::new(millis)
    })
    .fetch_add(1, Ordering::Relaxed)
}

/// Remove one watcher and report whether the last reference was released; unknown connection IDs
/// leave an active entry unchanged.
fn release_ref(entry: &mut WatchEntry, conn_id: u64) -> bool {
    entry.refs.remove(&conn_id);
    entry.refs.is_empty()
}

/// Whether the forwarder that started at `generation` still owns `window`'s entry - the
/// EOF-cleanup guard. False if the entry is gone or has been superseded by a newer stream. Pure.
fn eof_entry_is_current(map: &HashMap<String, WatchEntry>, window: &str, generation: u64) -> bool {
    map.get(window).is_some_and(|e| e.generation == generation)
}

/// Records a grid for the optional watch generation, returning None for an absent watch and
/// Some(false) for an unchanged grid.
pub async fn note_grid(
    watches: &Watches,
    window: &str,
    generation: Option<u64>,
    grid: (u16, u16),
) -> Option<bool> {
    let mut map = watches.lock().await;
    let entry = map.get_mut(window)?;
    if generation.is_some_and(|generation| generation != entry.generation) {
        return None;
    }
    if entry.grid == Some(grid) {
        return Some(false);
    }
    entry.grid = Some(grid);
    Some(true)
}

/// Starts or joins the window’s shared byte stream for the connection.
pub async fn watch(
    backend: Arc<dyn SessionBackend>,
    events: EventTx,
    watches: &Watches,
    lane: LaneId,
    window: String,
    conn_id: u64,
) -> Result<StreamCursor, String> {
    // Hold the lock across setup: a concurrent watcher of the SAME window must either join the
    // entry we create or wait and find it - never start a second stream (the backend allows only
    // one per window).
    tracing::debug!(%window, conn_id, "byte watch requested");
    let mut map = watches.lock().await;
    if let Some(entry) = map.get_mut(&window) {
        entry.refs.insert(conn_id);
        return Ok(entry.cursor());
    }

    let generation = next_generation();
    let sequence = Arc::new(AtomicU64::new(0));
    let (stream, initial_grid) = {
        let backend = backend.clone();
        let window = window.clone();
        tokio::task::spawn_blocking(move || {
            let grid = backend.size_named(&window);
            backend
                .open_byte_stream(&window)
                .map(|stream| (stream, grid))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()))?
    };

    map.insert(
        window.clone(),
        WatchEntry {
            lane,
            refs: HashSet::from([conn_id]),
            generation,
            backend_tag: stream.tag,
            sequence: sequence.clone(),
            grid: initial_grid,
        },
    );

    forward(
        backend,
        events,
        watches.clone(),
        lane,
        window,
        Live {
            generation,
            sequence,
            rx: stream.rx,
        },
    );
    Ok(StreamCursor {
        generation,
        sequence: 0,
    })
}

/// One backend stream instance as its forwarder holds it.
struct Live {
    generation: u64,
    sequence: Arc<AtomicU64>,
    rx: tokio::sync::mpsc::UnboundedReceiver<ByteStreamEvent>,
}

/// Pauses before each attempt to reopen a stream that ended. The first attempt is immediate, so
/// a window that really died is reported closed without delay; the rest ride out a backend that
/// is slow to accept a new subscriber, for about ten seconds in all.
#[cfg(not(test))]
const REOPEN_DELAYS: [Duration; 6] = [
    Duration::ZERO,
    Duration::from_millis(300),
    Duration::from_millis(700),
    Duration::from_millis(1500),
    Duration::from_secs(3),
    Duration::from_millis(4500),
];
#[cfg(test)]
const REOPEN_DELAYS: [Duration; 6] = [
    Duration::ZERO,
    Duration::from_millis(5),
    Duration::from_millis(5),
    Duration::from_millis(5),
    Duration::from_millis(5),
    Duration::from_millis(5),
];

fn notify(events: &EventTx, topic: &str, params: serde_json::Value) {
    if let Ok(value) = serde_json::to_value(Notification::new(topic, params)) {
        let _ = events.send(value); // Err = no subscribers; fine
    }
}

/// Forwards one window's stream to its watchers for as long as the window lives, across any
/// number of backend stream instances.
fn forward(
    backend: Arc<dyn SessionBackend>,
    events: EventTx,
    watches: Watches,
    lane: LaneId,
    window: String,
    mut live: Live,
) {
    tokio::spawn(async move {
        loop {
            // Sequence grid changes with bytes so clients resize before decoding new output;
            // generation checks prevent stale EOF from removing a replacement stream.
            while let Some(event) = live.rx.recv().await {
                match event {
                    ByteStreamEvent::Bytes(chunk) => {
                        let sequence = live.sequence.fetch_add(1, Ordering::AcqRel) + 1;
                        let data = base64::engine::general_purpose::STANDARD.encode(&chunk);
                        notify(
                            &events,
                            pubsub::topic::AGENT_BYTES,
                            serde_json::json!({
                                "lane_id": lane,
                                "window": window,
                                "generation": live.generation,
                                "sequence": sequence,
                                "data": data,
                            }),
                        );
                    }
                    ByteStreamEvent::Grid { cols, rows } => {
                        if note_grid(&watches, &window, Some(live.generation), (cols, rows)).await
                            != Some(true)
                        {
                            continue;
                        }
                        let sequence = live.sequence.fetch_add(1, Ordering::AcqRel) + 1;
                        notify(
                            &events,
                            pubsub::topic::AGENT_GRID,
                            serde_json::json!({
                                "lane_id": lane,
                                "window": window,
                                "generation": live.generation,
                                "sequence": sequence,
                                "cols": cols,
                                "rows": rows,
                            }),
                        );
                    }
                }
            }
            tracing::debug!(%window, generation = live.generation, "byte forwarder EOF");
            match reopen(&backend, &events, &watches, lane, &window, live.generation).await {
                Some(next) => live = next,
                None => break,
            }
        }
    });
}

/// What the backend says about a window whose stream just ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Liveness {
    Alive,
    /// Definitely gone: the only answer that closes a watch.
    Gone,
    /// The backend could not say (an error or a timeout). Not knowing is not the window dying.
    Unknown,
}

/// Asks the backend whether `window` still exists. Blocking: call from `spawn_blocking`.
///
/// "Alive" is believed only when the window is also listed by name. tmux answers a query aimed
/// at a window that no longer exists with a surviving sibling's pane instead of an error, so its
/// liveness check alone says yes for a dead window, and reopening on that answer would feed the
/// watchers of the dead window another pane's output.
fn liveness(backend: &dyn SessionBackend, window: &str) -> Liveness {
    match backend.window_is_alive(window) {
        Ok(false) => return Liveness::Gone,
        Err(_) => return Liveness::Unknown,
        Ok(true) => {}
    }
    match backend.list_windows() {
        Ok(names) if names.iter().any(|name| name == window) => Liveness::Alive,
        Ok(_) => Liveness::Gone,
        Err(_) => Liveness::Unknown,
    }
}

/// Whether the forwarder that owns `generation` still has watchers to serve.
async fn still_watched(watches: &Watches, window: &str, generation: u64) -> bool {
    let map = watches.lock().await;
    eof_entry_is_current(&map, window, generation)
}

/// A backend stream ended. Reopen it if its window is still there, otherwise close the watch.
///
/// Returns the replacement stream, or `None` when this forwarder is finished: the watch was
/// released or replaced (nobody is told, exactly as before), or the window is gone or would not
/// reopen (its watchers get `event.agent.stream_closed` for the generation they were following).
async fn reopen(
    backend: &Arc<dyn SessionBackend>,
    events: &EventTx,
    watches: &Watches,
    lane: LaneId,
    window: &str,
    generation: u64,
) -> Option<Live> {
    for delay in REOPEN_DELAYS {
        // Explicit unwatch removes the entry before closing the backend stream, and a
        // replacement watch carries another generation. Either way this stream is simply over.
        if !still_watched(watches, window, generation).await {
            return None;
        }
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let before = {
            let backend = backend.clone();
            let window = window.to_string();
            tokio::task::spawn_blocking(move || liveness(backend.as_ref(), &window)).await
        };
        // Only a definite "no" ends the watch.
        if matches!(before, Ok(Liveness::Gone)) {
            break;
        }

        // Hold the registry lock across the reopen for the reason `watch` does: the backend
        // allows one stream per window, so a concurrent watcher must either join this entry or
        // wait for it, never open a second stream beside it.
        let mut map = watches.lock().await;
        if !eof_entry_is_current(&map, window, generation) {
            return None;
        }
        let opened = {
            let backend = backend.clone();
            let window = window.to_string();
            tokio::task::spawn_blocking(move || {
                let grid = backend.size_named(&window);
                let stream = backend.open_byte_stream(&window)?;
                // The window can die between the check above and the open, and a backend may
                // then hand back a stream for something else (see `liveness`). Keep the stream
                // only if the window is confirmed to be there now.
                let after = liveness(backend.as_ref(), &window);
                if after != Liveness::Alive {
                    let _ = backend.close_byte_stream(&window, stream.tag);
                }
                Ok::<_, repomon_core::Error>((stream, grid, after))
            })
            .await
        };
        let (stream, grid) = match opened {
            Ok(Ok((stream, grid, Liveness::Alive))) => (stream, grid),
            Ok(Ok((_, _, Liveness::Gone))) => break,
            Ok(Ok((_, _, Liveness::Unknown))) => continue,
            Ok(Err(error)) => {
                tracing::debug!(%window, generation, %error, "byte stream reopen failed");
                continue;
            }
            Err(_) => continue,
        };
        let next = next_generation();
        let sequence = Arc::new(AtomicU64::new(0));
        let entry = map
            .get_mut(window)
            .expect("entry checked under the same lock");
        entry.generation = next;
        entry.backend_tag = stream.tag;
        entry.sequence = sequence.clone();
        if grid.is_some() {
            entry.grid = grid;
        }
        let announced = entry.grid;
        drop(map);
        tracing::info!(%window, old = generation, new = next, "byte stream reopened");
        // Output produced while the stream was down is lost to it, so every watcher has to
        // repaint. A client that tracks stream position does that as soon as it sees an event
        // from a generation it was not following; announce the grid under the new generation
        // so it sees one now, rather than whenever the pane next prints.
        if let Some((cols, rows)) = announced {
            let first = sequence.fetch_add(1, Ordering::AcqRel) + 1;
            notify(
                events,
                pubsub::topic::AGENT_GRID,
                serde_json::json!({
                    "lane_id": lane,
                    "window": window,
                    "generation": next,
                    "sequence": first,
                    "cols": cols,
                    "rows": rows,
                }),
            );
        }
        return Some(Live {
            generation: next,
            sequence,
            rx: stream.rx,
        });
    }

    let closed_current = {
        let mut map = watches.lock().await;
        if eof_entry_is_current(&map, window, generation) {
            map.remove(window);
            true
        } else {
            false
        }
    };
    // Explicit unwatch removes the entry before closing the backend, so only an unexpected
    // backend EOF reaches clients. The generation prevents a delayed close from stopping a
    // replacement watch.
    if closed_current {
        notify(
            events,
            pubsub::topic::AGENT_STREAM_CLOSED,
            serde_json::json!({
                "lane_id": lane,
                "window": window,
                "generation": generation,
            }),
        );
    }
    None
}

/// The current stream position for `window`, if a byte watch is active.
pub async fn cursor(watches: &Watches, window: &str) -> Option<StreamCursor> {
    watches.lock().await.get(window).map(WatchEntry::cursor)
}

/// Release `conn_id` from `window`'s watch. When the last watcher leaves, close the window's
/// stream (which EOFs the forwarder) and remove the entry. Idempotent: releasing an unwatched
/// window, or a conn that wasn't a watcher, is a no-op.
pub async fn unwatch(
    backend: &Arc<dyn SessionBackend>,
    watches: &Watches,
    window: &str,
    conn_id: u64,
) {
    let entry = {
        let mut map = watches.lock().await;
        let Some(entry) = map.get_mut(window) else {
            return;
        };
        if !release_ref(entry, conn_id) {
            return; // other connections still share this window's stream
        }
        map.remove(window)
            .expect("entry present under the same lock")
    };
    tracing::debug!(window, conn_id, "byte watch last subscriber left");
    let backend = backend.clone();
    let win = window.to_string();
    let _ = tokio::task::spawn_blocking(move || backend.close_byte_stream(&win, entry.backend_tag))
        .await;
}

/// Release `conn_id` from EVERY window it watches, closing the streams that thereby empty. Called
/// from `Ctx::close_session` so a connection's byte watches die with it, whatever it was watching.
pub async fn unwatch_all(backend: &Arc<dyn SessionBackend>, watches: &Watches, conn_id: u64) {
    let mut stopped = Vec::new();
    {
        let mut map = watches.lock().await;
        map.retain(|window, entry| {
            if release_ref(entry, conn_id) {
                stopped.push((window.clone(), entry.backend_tag));
                false
            } else {
                true
            }
        });
    }
    let mut closes = tokio::task::JoinSet::new();
    for (window, tag) in stopped {
        let backend = backend.clone();
        closes.spawn_blocking(move || backend.close_byte_stream(&window, tag));
    }
    while closes.join_next().await.is_some() {}
}

/// Startup cleanup for legacy plumbing only. It cannot close any current stream generation and
/// runs independently of RPC accept, so an unresponsive backend cannot gate daemon startup.
pub async fn sweep(backend: Arc<dyn SessionBackend>) {
    let _ = tokio::task::spawn_blocking(move || backend.sweep_legacy_byte_streams()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generations_are_unique_and_do_not_restart_at_zero() {
        let first = next_generation();
        let second = next_generation();
        assert!(second > first);
        // Far above anything a previous daemon run could have counted up to from zero, and
        // exactly representable as a JSON number.
        assert!(first > 1_000_000_000_000);
        assert!(second < (1u64 << 53));
    }

    use repomon_core::agent::backend::{
        AttachCommand, ByteStream, CaptureOpts, OwnerState, ScrollEvent, SpawnSpec, WindowActivity,
    };
    use std::sync::{Condvar, Mutex as StdMutex};
    use std::time::Duration;

    #[derive(Default)]
    struct ScriptedBackend {
        /// Windows the backend reports as live. Empty by default: an ended stream then means
        /// its window died.
        alive: StdMutex<HashSet<String>>,
        /// Answer `window_is_alive` with yes for any window, as tmux does for a window that is
        /// gone while a sibling survives.
        always_claims_alive: std::sync::atomic::AtomicBool,
        /// Drop the window from `alive` while its stream is being opened.
        dies_during_open: std::sync::atomic::AtomicBool,
        /// How many upcoming `open_byte_stream` calls fail, as a busy backend would.
        refuse_opens: AtomicU64,
        /// Every `open_byte_stream` call, refused or not.
        open_attempts: AtomicU64,
        opens: AtomicU64,
        senders:
            StdMutex<HashMap<String, (u64, tokio::sync::mpsc::UnboundedSender<ByteStreamEvent>)>>,
        closing: tokio::sync::Notify,
        block_close: StdMutex<bool>,
        close_gate: Condvar,
    }
    impl SessionBackend for ScriptedBackend {
        fn available(&self) -> bool {
            true
        }
        fn label(&self) -> String {
            "scripted".to_string()
        }
        fn session_exists(&self) -> bool {
            true
        }
        fn claim_or_verify_owner(&self, _me: &str) -> OwnerState {
            OwnerState::Owned
        }
        fn list_windows(&self) -> repomon_core::Result<Vec<String>> {
            Ok(self.alive.lock().unwrap().iter().cloned().collect())
        }
        fn window_is_alive(&self, window: &str) -> repomon_core::Result<bool> {
            if self.always_claims_alive.load(Ordering::SeqCst) {
                return Ok(true);
            }
            Ok(self.alive.lock().unwrap().contains(window))
        }
        fn list_windows_with_activity(&self) -> repomon_core::Result<Vec<WindowActivity>> {
            Ok(vec![])
        }
        fn spawn(&self, _lane: LaneId, _spec: &SpawnSpec) -> repomon_core::Result<String> {
            Ok("target".into())
        }
        fn spawn_named(&self, _window: &str, _spec: &SpawnSpec) -> repomon_core::Result<String> {
            Ok("target".into())
        }
        fn open_named(
            &self,
            _window: &str,
            _cwd: &std::path::Path,
        ) -> repomon_core::Result<String> {
            Ok("target".into())
        }
        fn capture_named(&self, _window: &str, _opts: CaptureOpts) -> repomon_core::Result<String> {
            Ok(String::new())
        }
        fn cursor_named(&self, _window: &str) -> Option<repomon_core::agent::Cursor> {
            Some(repomon_core::agent::Cursor { col: 0, row: 0 })
        }
        fn size_named(&self, _window: &str) -> Option<(u16, u16)> {
            Some((80, 24))
        }
        fn resize_named(&self, _window: &str, _cols: u16, _rows: u16) -> repomon_core::Result<()> {
            Ok(())
        }
        fn follow_client_named(&self, _window: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn alternate_on_named(&self, _window: &str) -> bool {
            false
        }
        fn scroll_wheel_named(
            &self,
            _window: &str,
            _event: ScrollEvent,
        ) -> repomon_core::Result<()> {
            Ok(())
        }
        fn send_literal_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn send_text_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn send_key_named(&self, _window: &str, _key: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn kill_named(&self, _window: &str) -> repomon_core::Result<()> {
            Ok(())
        }
        fn configure(&self) {}
        fn target_named(&self, window: &str) -> String {
            window.to_string()
        }
        fn exact_target_named(&self, window: &str) -> String {
            window.to_string()
        }
        fn attach_command(&self, target: &str) -> AttachCommand {
            AttachCommand {
                program: "tmux".into(),
                args: vec!["attach".into(), "-t".into(), target.into()],
            }
        }
        fn open_byte_stream(&self, window: &str) -> repomon_core::Result<ByteStream> {
            self.open_attempts.fetch_add(1, Ordering::SeqCst);
            let refused = self
                .refuse_opens
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
            if refused {
                return Err(repomon_core::Error::Agent(format!(
                    "host pipe for window {window} is busy"
                )));
            }
            if self.dies_during_open.load(Ordering::SeqCst) {
                self.alive.lock().unwrap().remove(window);
            }
            let tag = self.opens.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            self.senders
                .lock()
                .unwrap()
                .insert(window.to_string(), (tag, tx));
            Ok(ByteStream { tag, rx })
        }
        fn close_byte_stream(&self, window: &str, tag: u64) -> repomon_core::Result<()> {
            self.closing.notify_one();
            let mut blocked = self.block_close.lock().unwrap();
            while *blocked && window == "A" {
                blocked = self.close_gate.wait(blocked).unwrap();
            }
            let mut senders = self.senders.lock().unwrap();
            if senders
                .get(window)
                .is_some_and(|(current, _)| *current == tag)
            {
                senders.remove(window);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn idle_subscribers_share_one_long_lived_stream_per_window() {
        let scripted = Arc::new(ScriptedBackend::default());
        let backend: Arc<dyn SessionBackend> = scripted.clone();
        let watches = Watches::default();
        let (events, mut rx) = tokio::sync::broadcast::channel(16);
        let first = watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 1)
            .await
            .unwrap();
        for _ in 0..10 {
            let joined = watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 2)
                .await
                .unwrap();
            assert_eq!(joined, first);
            tokio::task::yield_now().await;
        }
        watch(backend.clone(), events.clone(), &watches, 1, "B".into(), 1)
            .await
            .unwrap();
        assert_eq!(scripted.opens.load(Ordering::SeqCst), 2);
        unwatch(&backend, &watches, "A", 1).await;
        scripted.senders.lock().unwrap()["A"]
            .1
            .send(ByteStreamEvent::Bytes(b"still live".to_vec()))
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event["params"]["generation"], first.generation);
        assert_eq!(event["params"]["sequence"], 1);
        assert_eq!(scripted.opens.load(Ordering::SeqCst), 2);
        unwatch_all(&backend, &watches, 1).await;
        assert!(cursor(&watches, "A").await.is_some());
        unwatch_all(&backend, &watches, 2).await;
        assert!(watches.lock().await.is_empty());
    }

    /// Ends window `window`'s current backend stream the way a backend does: its sender goes
    /// away and the forwarder reads EOF.
    fn end_stream(scripted: &ScriptedBackend, window: &str) {
        scripted.senders.lock().unwrap().remove(window);
    }

    async fn next_event(rx: &mut tokio::sync::broadcast::Receiver<serde_json::Value>) -> Value {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("an event within the deadline")
            .expect("the event channel stays open")
    }

    type Value = serde_json::Value;

    #[tokio::test]
    async fn a_stream_that_ends_while_its_window_lives_is_reopened() {
        let scripted = Arc::new(ScriptedBackend::default());
        scripted.alive.lock().unwrap().insert("A".into());
        let backend: Arc<dyn SessionBackend> = scripted.clone();
        let watches = Watches::default();
        let (events, mut rx) = tokio::sync::broadcast::channel(16);
        let first = watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 1)
            .await
            .unwrap();

        end_stream(&scripted, "A");

        // The watchers are not told the stream closed. They are told, under a new generation,
        // that there is something to repaint against.
        let announced = next_event(&mut rx).await;
        assert_eq!(announced["method"], pubsub::topic::AGENT_GRID);
        let reopened = announced["params"]["generation"].as_u64().unwrap();
        assert_ne!(reopened, first.generation);
        assert_eq!(announced["params"]["sequence"], 1);
        assert_eq!(announced["params"]["cols"], 80);
        assert_eq!(announced["params"]["rows"], 24);
        assert_eq!(scripted.opens.load(Ordering::SeqCst), 2);

        // The same watch entry now follows the new stream, with its watcher intact.
        assert_eq!(
            cursor(&watches, "A").await,
            Some(StreamCursor {
                generation: reopened,
                sequence: 1,
            })
        );
        assert!(watches.lock().await["A"].refs.contains(&1));

        // Bytes flow again, contiguous with the announcement.
        scripted.senders.lock().unwrap()["A"]
            .1
            .send(ByteStreamEvent::Bytes(b"back".to_vec()))
            .unwrap();
        let bytes = next_event(&mut rx).await;
        assert_eq!(bytes["method"], pubsub::topic::AGENT_BYTES);
        assert_eq!(bytes["params"]["generation"], reopened);
        assert_eq!(bytes["params"]["sequence"], 2);

        // Releasing the watch closes the reopened stream, not a stale tag.
        unwatch(&backend, &watches, "A", 1).await;
        assert!(!scripted.senders.lock().unwrap().contains_key("A"));
        assert!(watches.lock().await.is_empty());
    }

    #[tokio::test]
    async fn a_stream_that_ends_because_its_window_died_is_reported_closed() {
        let scripted = Arc::new(ScriptedBackend::default());
        let backend: Arc<dyn SessionBackend> = scripted.clone();
        let watches = Watches::default();
        let (events, mut rx) = tokio::sync::broadcast::channel(16);
        let first = watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 1)
            .await
            .unwrap();

        end_stream(&scripted, "A");

        let closed = next_event(&mut rx).await;
        assert_eq!(closed["method"], pubsub::topic::AGENT_STREAM_CLOSED);
        assert_eq!(closed["params"]["generation"], first.generation);
        assert!(watches.lock().await.is_empty());
        // A dead window is not reopened.
        assert_eq!(scripted.open_attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_backend_that_claims_a_missing_window_is_alive_is_not_believed() {
        // tmux answers a liveness query about a window that is gone with a sibling's pane.
        // Reopening on that answer would stream the sibling to this window's watchers.
        let scripted = Arc::new(ScriptedBackend::default());
        scripted.alive.lock().unwrap().insert("A".into());
        let backend: Arc<dyn SessionBackend> = scripted.clone();
        let watches = Watches::default();
        let (events, mut rx) = tokio::sync::broadcast::channel(16);
        let first = watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 1)
            .await
            .unwrap();

        scripted.always_claims_alive.store(true, Ordering::SeqCst);
        scripted.alive.lock().unwrap().remove("A");
        end_stream(&scripted, "A");

        let closed = next_event(&mut rx).await;
        assert_eq!(closed["method"], pubsub::topic::AGENT_STREAM_CLOSED);
        assert_eq!(closed["params"]["generation"], first.generation);
        assert_eq!(scripted.open_attempts.load(Ordering::SeqCst), 1);
        assert!(watches.lock().await.is_empty());
    }

    #[tokio::test]
    async fn a_window_that_dies_while_its_stream_reopens_is_closed_not_followed() {
        let scripted = Arc::new(ScriptedBackend::default());
        scripted.alive.lock().unwrap().insert("A".into());
        let backend: Arc<dyn SessionBackend> = scripted.clone();
        let watches = Watches::default();
        let (events, mut rx) = tokio::sync::broadcast::channel(16);
        let first = watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 1)
            .await
            .unwrap();

        scripted.dies_during_open.store(true, Ordering::SeqCst);
        end_stream(&scripted, "A");

        let closed = next_event(&mut rx).await;
        assert_eq!(closed["method"], pubsub::topic::AGENT_STREAM_CLOSED);
        assert_eq!(closed["params"]["generation"], first.generation);
        // The stream that was opened for a window that turned out to be gone was closed again.
        assert_eq!(scripted.open_attempts.load(Ordering::SeqCst), 2);
        assert!(!scripted.senders.lock().unwrap().contains_key("A"));
        assert!(watches.lock().await.is_empty());
    }

    #[tokio::test]
    async fn reopening_rides_out_a_backend_that_is_busy_at_first() {
        let scripted = Arc::new(ScriptedBackend::default());
        scripted.alive.lock().unwrap().insert("A".into());
        let backend: Arc<dyn SessionBackend> = scripted.clone();
        let watches = Watches::default();
        let (events, mut rx) = tokio::sync::broadcast::channel(16);
        let first = watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 1)
            .await
            .unwrap();

        scripted.refuse_opens.store(3, Ordering::SeqCst);
        end_stream(&scripted, "A");

        let announced = next_event(&mut rx).await;
        assert_eq!(announced["method"], pubsub::topic::AGENT_GRID);
        assert_ne!(announced["params"]["generation"], first.generation);
        // One open for the watch, three refused, one that worked.
        assert_eq!(scripted.open_attempts.load(Ordering::SeqCst), 5);
        unwatch_all(&backend, &watches, 1).await;
    }

    #[tokio::test]
    async fn a_stream_that_will_not_reopen_is_reported_closed_in_the_end() {
        let scripted = Arc::new(ScriptedBackend::default());
        scripted.alive.lock().unwrap().insert("A".into());
        let backend: Arc<dyn SessionBackend> = scripted.clone();
        let watches = Watches::default();
        let (events, mut rx) = tokio::sync::broadcast::channel(16);
        let first = watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 1)
            .await
            .unwrap();

        scripted.refuse_opens.store(u64::MAX, Ordering::SeqCst);
        end_stream(&scripted, "A");

        let closed = next_event(&mut rx).await;
        assert_eq!(closed["method"], pubsub::topic::AGENT_STREAM_CLOSED);
        assert_eq!(closed["params"]["generation"], first.generation);
        assert!(watches.lock().await.is_empty());
        assert_eq!(
            scripted.open_attempts.load(Ordering::SeqCst),
            1 + REOPEN_DELAYS.len() as u64
        );
    }

    #[tokio::test]
    async fn a_released_watch_is_neither_reopened_nor_reported() {
        let scripted = Arc::new(ScriptedBackend::default());
        scripted.alive.lock().unwrap().insert("A".into());
        let backend: Arc<dyn SessionBackend> = scripted.clone();
        let watches = Watches::default();
        let (events, mut rx) = tokio::sync::broadcast::channel(16);
        watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 1)
            .await
            .unwrap();

        // The last watcher leaves: the backend stream is closed on purpose.
        unwatch(&backend, &watches, "A", 1).await;
        tokio::time::sleep(Duration::from_millis(60)).await;

        assert!(rx.try_recv().is_err(), "no event for a deliberate close");
        assert_eq!(scripted.open_attempts.load(Ordering::SeqCst), 1);
        assert!(watches.lock().await.is_empty());
    }

    async fn teardown_cannot_close_replacement(disconnect: bool) {
        let scripted = Arc::new(ScriptedBackend::default());
        let backend: Arc<dyn SessionBackend> = scripted.clone();
        let watches = Watches::default();
        let (events, _rx) = tokio::sync::broadcast::channel(16);
        watch(backend.clone(), events.clone(), &watches, 1, "A".into(), 1)
            .await
            .unwrap();
        *scripted.block_close.lock().unwrap() = true;
        let closer = {
            let backend = backend.clone();
            let watches = watches.clone();
            tokio::spawn(async move {
                if disconnect {
                    unwatch_all(&backend, &watches, 1).await;
                } else {
                    unwatch(&backend, &watches, "A", 1).await;
                }
            })
        };
        scripted.closing.notified().await;
        // The close-entered handshake above proves teardown is blocked. Require positive
        // completion of unrelated registry operations and the replacement before releasing it;
        // a task that never gets scheduled cannot make this test pass.
        let raced = tokio::time::timeout(Duration::from_secs(2), async {
            watch(backend.clone(), events.clone(), &watches, 1, "B".into(), 3)
                .await
                .unwrap();
            assert_eq!(note_grid(&watches, "B", None, (100, 30)).await, Some(true));
            unwatch(&backend, &watches, "B", 3).await;
            watch(backend.clone(), events, &watches, 1, "A".into(), 2).await
        })
        .await;
        *scripted.block_close.lock().unwrap() = false;
        scripted.close_gate.notify_all();
        closer.await.unwrap();
        let replacement = raced
            .expect("blocked close stalled registry operations")
            .unwrap();
        assert!(scripted.senders.lock().unwrap().contains_key("A"));
        assert_eq!(cursor(&watches, "A").await, Some(replacement));
        unwatch_all(&backend, &watches, 2).await;
    }

    #[tokio::test]
    async fn last_unwatch_cannot_close_a_concurrent_replacement() {
        teardown_cannot_close_replacement(false).await;
    }

    #[tokio::test]
    async fn disconnect_cannot_close_a_concurrent_replacement() {
        teardown_cannot_close_replacement(true).await;
    }

    fn entry(refs: &[u64], generation: u64) -> WatchEntry {
        WatchEntry {
            lane: 1,
            refs: refs.iter().copied().collect(),
            generation,
            backend_tag: generation,
            sequence: Arc::new(AtomicU64::new(0)),
            grid: Some((80, 24)),
        }
    }

    #[test]
    fn release_ref_reports_empty_only_when_last_watcher_leaves() {
        let mut e = entry(&[1, 2], 0);

        assert!(!release_ref(&mut e, 1));
        assert_eq!(e.refs.iter().copied().collect::<Vec<_>>(), vec![2]);
        // Removing the last watcher empties it - the caller must stop the stream.
        assert!(release_ref(&mut e, 2));
        assert!(e.refs.is_empty());
    }

    #[test]
    fn release_ref_of_non_watcher_never_empties_a_live_entry() {
        let mut e = entry(&[7], 0);
        // Conn 99 never watched this window: no-op, still one watcher.
        assert!(!release_ref(&mut e, 99));
        assert!(e.refs.contains(&7));
    }

    #[test]
    fn joining_watcher_shares_the_single_stream() {
        // Modelling `watch`'s "entry exists" branch: a second conn just joins the readership.
        let mut e = entry(&[1], 5);
        e.refs.insert(2);
        assert_eq!(e.refs.len(), 2);
        // The generation is untouched - the same stream, not a new one.
        assert_eq!(e.generation, 5);
    }

    #[test]
    fn cursor_tracks_sequence_within_one_generation() {
        let e = entry(&[1], 9);
        assert_eq!(
            e.cursor(),
            StreamCursor {
                generation: 9,
                sequence: 0,
            }
        );
        e.sequence.store(4, Ordering::Release);
        assert_eq!(
            e.cursor(),
            StreamCursor {
                generation: 9,
                sequence: 4,
            }
        );
    }

    #[test]
    fn eof_guard_removes_only_the_current_generation() {
        let mut map = HashMap::new();
        map.insert("lane-1".to_string(), entry(&[1], 3));

        assert!(eof_entry_is_current(&map, "lane-1", 3));
        // A stale forwarder (gen 2) from a superseded stream must NOT delete the live entry.
        assert!(!eof_entry_is_current(&map, "lane-1", 2));

        assert!(!eof_entry_is_current(&map, "lane-9", 3));
    }

    #[tokio::test]
    async fn grid_tracking_deduplicates_and_rejects_stale_streams() {
        let watches = Arc::new(Mutex::new(HashMap::from([(
            "lane-1".to_string(),
            entry(&[1], 3),
        )])));
        assert_eq!(
            note_grid(&watches, "lane-1", Some(3), (80, 24)).await,
            Some(false)
        );
        assert_eq!(
            note_grid(&watches, "lane-1", Some(2), (100, 30)).await,
            None
        );
        assert_eq!(
            note_grid(&watches, "lane-1", Some(3), (100, 30)).await,
            Some(true)
        );
        assert_eq!(
            note_grid(&watches, "lane-1", None, (100, 30)).await,
            Some(false)
        );
    }

    #[test]
    fn unwatch_all_stops_only_the_windows_that_empty() {
        // Conn 1 watches window A alone and shares window B with conn 2. Releasing conn 1 should
        // stop A (its last watcher) but keep B (conn 2 still watches it).
        let mut map = HashMap::new();
        map.insert("A".to_string(), entry(&[1], 0));
        map.insert("B".to_string(), entry(&[1, 2], 1));
        let mut stopped: Vec<String> = Vec::new();
        map.retain(|window, e| {
            if release_ref(e, 1) {
                stopped.push(window.clone());
                false
            } else {
                true
            }
        });
        assert_eq!(stopped, vec!["A".to_string()]);
        assert!(!map.contains_key("A"));
        assert!(map.contains_key("B"));
        assert_eq!(
            map["B"].refs.iter().copied().collect::<Vec<_>>(),
            vec![2],
            "conn 1 was released from the shared window too"
        );
    }
}
