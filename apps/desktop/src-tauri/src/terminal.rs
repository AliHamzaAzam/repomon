use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use repomon_core::client::DaemonClient;
use repomon_core::protocol::{Notification, RpcError};
use serde::Serialize;
use serde_json::{Value, json};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Listener, State};
use tokio::sync::{broadcast, oneshot};
use tokio::time::Instant;

use crate::connection::CONNECTION_EVENT;
use crate::ipc::{RpcFailure, energy_trace, lagged_event, map_call_error};
use crate::state::{AppState, TerminalRoutes, TerminalWatches};

const FLUSH_INTERVAL: Duration = Duration::from_millis(16);
const FLUSH_BYTES: usize = 32 * 1024;
const MAX_PENDING: usize = 1024 * 1024;
/// Largest output buffer kept between bursts. A bigger one goes back to the allocator.
const RETAINED_CAPACITY: usize = 4 * FLUSH_BYTES;
const CHANNEL_BYTES: u8 = 0;
const CHANNEL_GRID: u8 = 1;
const CHANNEL_STATE: u8 = 2;

/// How long `term_watch` waits for the first repaint before it returns anyway. The watch keeps
/// trying in the background and the pane opens in the stalled state.
const ATTACH_WAIT: Duration = Duration::from_millis(2500);
/// How long one resync attempt keeps polling for a capture that no output crossed. Past this the
/// best frame seen so far is painted.
const RESYNC_SETTLE: Duration = Duration::from_millis(2500);
/// Ceiling for one resync attempt. Above the client's own per-call timeout, so a starved daemon's
/// late answer is used instead of being abandoned and asked for again.
const RESYNC_ATTEMPT_DEADLINE: Duration = Duration::from_secs(20);
/// Backoff between capture polls inside one attempt: fast for the common already-stable case,
/// slower for a pane that is still repainting.
const RESYNC_POLL_START: Duration = Duration::from_millis(20);
const RESYNC_POLL_MAX: Duration = Duration::from_millis(200);
/// Capture errors tolerated inside one attempt before it yields to the slower retry backoff.
const RESYNC_ERROR_BUDGET: u32 = 3;
/// Backoff between resync attempts. The first value also spaces successful captures, to avoid
/// repeatedly locking the host for scrollback while the pane is still repainting.
const RESYNC_RETRY_START: Duration = Duration::from_millis(100);
const RESYNC_RETRY_MAX: Duration = Duration::from_secs(5);
/// A resync pending this long is reported to the pane as stalled.
const STALL_NOTICE_AFTER: Duration = Duration::from_secs(1);
/// Silence on a watched window before the watch is re-asserted, and the cap the interval grows to
/// while the window stays silent.
const IDLE_PROBE_START: Duration = Duration::from_secs(5);
const IDLE_PROBE_MAX: Duration = Duration::from_secs(60);
/// Time allowed for chunks already in flight to arrive after a probe reports a different cursor.
const PROBE_GRACE: Duration = Duration::from_millis(400);
/// Consecutive refusals to reopen a window's stream before it is treated as closed without a
/// close notice from the daemon.
const REWATCH_REFUSALS_BEFORE_CLOSED: u32 = 3;

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TermWatchAck {
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub generation: Option<u64>,
    pub sequence: Option<u64>,
}

fn dimensions(value: &Value) -> TermWatchAck {
    TermWatchAck {
        cols: value.get("cols").and_then(Value::as_u64).map(|n| n as u16),
        rows: value.get("rows").and_then(Value::as_u64).map(|n| n as u16),
        generation: value.get("generation").and_then(Value::as_u64),
        sequence: value.get("sequence").and_then(Value::as_u64),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamCursor {
    generation: u64,
    sequence: u64,
}

fn stream_cursor(value: &Value) -> Option<StreamCursor> {
    Some(StreamCursor {
        generation: value.get("generation").and_then(Value::as_u64)?,
        sequence: value.get("sequence").and_then(Value::as_u64)?,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct ByteChunk {
    cursor: StreamCursor,
    bytes: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GridChange {
    cursor: StreamCursor,
    cols: u16,
    rows: u16,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StreamClosed {
    generation: u64,
}

impl StreamClosed {
    fn matches(&self, cursor: StreamCursor) -> bool {
        self.generation == cursor.generation
    }
}

/// One routed item on a window's terminal channel: ordered bytes/grid, target closure, notice
/// that the upstream daemon subscription lagged (every receiver must resync - chunks were
/// dropped), or a request to confirm the watch is still registered with the daemon.
#[derive(Debug, PartialEq, Eq)]
pub enum RouteFrame {
    Chunk(ByteChunk),
    Grid(GridChange),
    Closed(StreamClosed),
    Lagged,
    Verify,
}

/// What the webview is told about the stream behind a pane, sent as `[CHANNEL_STATE, code]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum StreamState {
    /// What is on screen is current.
    Live = 0,
    /// Sync was lost and the repaint that restores it has not arrived yet.
    Stalled = 1,
    /// The daemon closed the stream. No more frames follow on this channel.
    Closed = 2,
}

/// Match and decode one `event.agent.bytes` notification into `(window, chunk)`. Base64 is
/// decoded exactly once, in the demux - panes receive ready bytes instead of each scanning
/// and decoding every event on the connection.
fn event_chunk(event: &Notification) -> Option<(String, ByteChunk)> {
    if event.method != "event.agent.bytes" {
        return None;
    }
    let window = event.params.get("window").and_then(Value::as_str)?;
    let generation = event.params.get("generation").and_then(Value::as_u64)?;
    let sequence = event.params.get("sequence").and_then(Value::as_u64)?;
    let encoded = event.params.get("data").and_then(Value::as_str)?;
    let bytes = STANDARD.decode(encoded).ok()?;
    log_term_trace("DAEMON_CHUNK", window, Some(sequence), &bytes);
    Some((
        window.to_string(),
        ByteChunk {
            cursor: StreamCursor {
                generation,
                sequence,
            },
            bytes,
        },
    ))
}

fn event_grid(event: &Notification) -> Option<(String, GridChange)> {
    if event.method != "event.agent.grid" {
        return None;
    }
    let window = event.params.get("window").and_then(Value::as_str)?;
    let generation = event.params.get("generation").and_then(Value::as_u64)?;
    let sequence = event.params.get("sequence").and_then(Value::as_u64)?;
    let cols = event.params.get("cols").and_then(Value::as_u64)? as u16;
    let rows = event.params.get("rows").and_then(Value::as_u64)? as u16;
    Some((
        window.to_string(),
        GridChange {
            cursor: StreamCursor {
                generation,
                sequence,
            },
            cols,
            rows,
        },
    ))
}

fn event_stream_closed(event: &Notification) -> Option<(String, StreamClosed)> {
    if event.method != "event.agent.stream_closed" {
        return None;
    }
    let window = event.params.get("window").and_then(Value::as_str)?;
    let generation = event.params.get("generation").and_then(Value::as_u64)?;
    Some((window.to_string(), StreamClosed { generation }))
}

fn route_to(routes: &TerminalRoutes, window: &str, frame: RouteFrame) {
    let tx = routes.lock().unwrap().get(window).map(|(_, tx)| tx.clone());
    if let Some(tx) = tx {
        let _ = tx.send(Arc::new(frame));
    }
}

fn route_to_all(routes: &TerminalRoutes, frame: fn() -> RouteFrame) {
    let senders: Vec<_> = routes
        .lock()
        .unwrap()
        .values()
        .map(|(_, tx)| tx.clone())
        .collect();
    for tx in senders {
        let _ = tx.send(Arc::new(frame()));
    }
}

/// The part of a connection snapshot that says whether byte watches may have been lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConnectionMark {
    connected: bool,
    uptime_secs: Option<u64>,
}

impl ConnectionMark {
    /// The mark carried by a connection event's JSON payload.
    fn from_payload(payload: &str) -> Option<Self> {
        let snapshot: serde_json::Value = serde_json::from_str(payload).ok()?;
        Some(Self {
            connected: snapshot.get("phase")?.as_str()? == "connected",
            uptime_secs: snapshot
                .get("daemon")
                .and_then(|daemon| daemon.get("uptime_secs"))
                .and_then(serde_json::Value::as_u64),
        })
    }
}

/// Notices the moments a daemon connection comes back: after it was unreachable, or when a
/// different daemon process answers (its uptime went backwards). Byte watches are per connection
/// and per daemon process, and the shared client replays them without reading the reply, so each
/// pane has to confirm its own.
#[derive(Debug, Default)]
struct ConnectionWatch {
    was_connected: bool,
    was_down: bool,
    uptime_secs: Option<u64>,
}

impl ConnectionWatch {
    fn observe(&mut self, mark: ConnectionMark) -> bool {
        if !mark.connected {
            self.was_down = self.was_connected;
            return false;
        }
        let restarted = matches!(
            (self.uptime_secs, mark.uptime_secs),
            (Some(before), Some(now)) if now < before
        );
        let disrupted = self.was_down || restarted;
        self.was_connected = true;
        self.was_down = false;
        self.uptime_secs = mark.uptime_secs;
        disrupted
    }
}

/// Asks every watched pane to confirm its stream when the connection supervisor reports the
/// daemon back. Event driven: an undisturbed connection costs one comparison per status poll.
fn watch_connection(app: &AppHandle, routes: TerminalRoutes) {
    let seen = Mutex::new(ConnectionWatch::default());
    app.listen(CONNECTION_EVENT, move |event| {
        // Read from the event, not from `AppState`: a listener runs inside `emit`, on the
        // publisher's thread, and must not take a lock the publisher may hold.
        let Some(mark) = ConnectionMark::from_payload(event.payload()) else {
            return;
        };
        let disrupted = seen.lock().unwrap().observe(mark);
        if disrupted {
            route_to_all(&routes, || RouteFrame::Verify);
        }
    });
}

/// Starts one subscription demultiplexer, decoding byte chunks once for their window channels and
/// forwarding other events to UI subscribers.
pub(crate) async fn ensure_demux(
    app: &AppHandle,
    state: &State<'_, AppState>,
) -> Result<(), RpcFailure> {
    let client = state
        .client
        .get()
        .ok_or_else(RpcFailure::not_connected)?
        .clone();
    let routes = state.terminal_routes.clone();
    let ui_events = state.ui_events.clone();
    let app = app.clone();
    state
        .demux_started
        .get_or_try_init(|| async move {
            let mut events = client.subscribe();
            client
                .call("subscribe", None)
                .await
                .map_err(map_call_error)?;
            watch_connection(&app, routes.clone());
            tauri::async_runtime::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(event) => {
                            if let Some((window, chunk)) = event_chunk(&event) {
                                route_to(&routes, &window, RouteFrame::Chunk(chunk));
                            } else if let Some((window, grid)) = event_grid(&event) {
                                route_to(&routes, &window, RouteFrame::Grid(grid));
                                // Non-terminal consumers still receive the additive grid event.
                                let _ = ui_events.send(event);
                            } else if let Some((window, closed)) = event_stream_closed(&event) {
                                route_to(&routes, &window, RouteFrame::Closed(closed));
                                let _ = ui_events.send(event);
                            } else {
                                let _ = ui_events.send(event);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            // Events were dropped upstream. Every routed pane must resync, and
                            // UI listeners are told so they can refetch what they may have missed.
                            route_to_all(&routes, || RouteFrame::Lagged);
                            let _ = ui_events.send(lagged_event(skipped));
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            Ok(())
        })
        .await
        .map(|_: &()| ())
}

/// Output waiting for the webview, kept as a ready-to-send frame: the channel tag sits at index 0
/// so a flush never copies the payload a second time just to prefix it.
struct OutBuffer {
    frame: Vec<u8>,
}

impl OutBuffer {
    fn new() -> Self {
        let mut frame = Vec::with_capacity(FLUSH_BYTES + 1);
        frame.push(CHANNEL_BYTES);
        Self { frame }
    }

    fn len(&self) -> usize {
        self.frame.len() - 1
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn clear(&mut self) {
        self.frame.truncate(1);
    }

    /// Queue `bytes`. On overflow everything pending is dropped and `false` is returned: the
    /// caller must resync, because the webview can no longer be brought up to date by replay.
    fn append(&mut self, bytes: &[u8]) -> bool {
        if self.len().saturating_add(bytes.len()) > MAX_PENDING {
            self.clear();
            return false;
        }
        self.frame.extend_from_slice(bytes);
        true
    }

    /// Hand out the pending bytes as one tagged frame and keep this buffer's allocation for the
    /// next burst. The copy is exactly as large as the payload, so a keystroke echo costs a few
    /// bytes rather than a fresh 32 KiB buffer.
    fn take_frame(&mut self) -> Option<Vec<u8>> {
        if self.is_empty() {
            return None;
        }
        let frame = self.frame.clone();
        self.clear();
        if self.frame.capacity() > RETAINED_CAPACITY {
            self.frame.shrink_to(FLUSH_BYTES + 1);
        }
        Some(frame)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlushDecision {
    Now,
    Defer,
}

/// Whether pending output goes to the webview now or waits for the flush deadline. A pane that
/// has been quiet for a full interval paints at once, so a keystroke echo is never held back. A
/// pane that flushed less than an interval ago lets further chunks pile up, which caps the IPC
/// rate at one message per interval however fast the daemon sends.
fn flush_decision(pending: usize, since_last_flush: Duration) -> FlushDecision {
    if pending >= FLUSH_BYTES || since_last_flush >= FLUSH_INTERVAL {
        FlushDecision::Now
    } else {
        FlushDecision::Defer
    }
}

fn trace_path() -> Option<&'static PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| std::env::var_os("REPOMON_TERMINAL_TRACE").map(PathBuf::from))
        .as_ref()
}

fn log_term_trace(tag: &str, window: &str, seq: Option<u64>, bytes: &[u8]) {
    use std::io::Write;
    // Read once: this runs for every chunk, and an environment lookup takes a process-wide lock.
    let Some(path) = trace_path() else {
        return;
    };
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let preview: String = bytes
        .iter()
        .take(128)
        .map(|&b| match b {
            0x1b => "\\e".to_string(),
            b'\r' => "\\r".to_string(),
            b'\n' => "\\n".to_string(),
            b'\t' => "\\t".to_string(),
            32..=126 => (b as char).to_string(),
            _ => format!("\\x{:02x}", b),
        })
        .collect();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let _ = writeln!(
        file,
        "[{ts}] [{tag}] win={window} seq={seq:?} len={} preview={preview}",
        bytes.len()
    );
}

fn flush(channel: &Channel<InvokeResponseBody>, out: &mut OutBuffer) -> bool {
    let Some(frame) = out.take_frame() else {
        return true;
    };
    log_term_trace("FLUSH_TO_TAURI", "term", None, &frame[1..]);
    channel.send(InvokeResponseBody::Raw(frame)).is_ok()
}

fn send_bytes(channel: &Channel<InvokeResponseBody>, mut bytes: Vec<u8>) -> bool {
    bytes.insert(0, CHANNEL_BYTES);
    channel.send(InvokeResponseBody::Raw(bytes)).is_ok()
}

fn send_grid(channel: &Channel<InvokeResponseBody>, cols: u16, rows: u16) -> bool {
    let mut frame = Vec::with_capacity(5);
    frame.push(CHANNEL_GRID);
    frame.extend_from_slice(&cols.to_be_bytes());
    frame.extend_from_slice(&rows.to_be_bytes());
    channel.send(InvokeResponseBody::Raw(frame)).is_ok()
}

fn state_frame(state: StreamState) -> Vec<u8> {
    vec![CHANNEL_STATE, state as u8]
}

fn send_state(channel: &Channel<InvokeResponseBody>, state: StreamState) -> bool {
    channel
        .send(InvokeResponseBody::Raw(state_frame(state)))
        .is_ok()
}

/// Assemble a resync repaint: clear the visible screen and position each captured row explicitly.
/// Explicit row positioning ensures that wrapped lines or grid-edge newlines never shift the
/// viewport or desynchronize cursor coordinates.
fn resync_frame(content: &str, alternate: bool, cursor: Option<(u16, u16)>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(content.len() + 64);
    bytes.extend_from_slice(if alternate {
        b"\x1b[?1049h"
    } else {
        b"\x1b[?1049l"
    });
    bytes.extend_from_slice(b"\x1b[?25l\x1b[?7h\x1b[H\x1b[2J");
    for (row, line) in content.lines().enumerate() {
        bytes.extend_from_slice(format!("\x1b[{};1H\x1b[2K", row + 1).as_bytes());
        bytes.extend_from_slice(line.as_bytes());
    }
    if let Some((col, row)) = cursor {
        bytes.extend_from_slice(format!("\x1b[{};{}H\x1b[?25h", row + 1, col + 1).as_bytes());
    }
    bytes
}

#[derive(Debug)]
struct ParsedResync {
    cols: u16,
    rows: u16,
    frame_bytes: Vec<u8>,
    cursor: StreamCursor,
}

/// Parse one `agent.capture` response into repaint-ready fields, whether or not it reported
/// `stable`. Pure and channel-free so it is unit-testable without a live Tauri IPC channel.
fn parse_resync(value: &Value) -> Option<ParsedResync> {
    let content = value.get("content").and_then(Value::as_str)?;
    let alternate = value.get("alternate").and_then(Value::as_bool)?;
    let cols = value.get("cols").and_then(Value::as_u64)? as u16;
    let rows = value.get("rows").and_then(Value::as_u64)? as u16;
    let cursor = value.get("cursor").and_then(|cursor| {
        Some((
            cursor.get("col")?.as_u64()? as u16,
            cursor.get("row")?.as_u64()? as u16,
        ))
    });
    let repaint_cursor = stream_cursor(value)?;
    let frame_bytes = resync_frame(content, alternate, cursor);
    Some(ParsedResync {
        cols,
        rows,
        frame_bytes,
        cursor: repaint_cursor,
    })
}

/// The bounds of one resync attempt.
#[derive(Clone, Copy, Debug)]
struct PollPlan {
    /// Polling window. No new capture starts after it, and the best frame seen so far is used.
    settle: Duration,
    /// Ceiling for the whole attempt, including a capture that is still in flight.
    deadline: Duration,
    poll_start: Duration,
    poll_max: Duration,
    /// Capture errors tolerated before the attempt ends early.
    max_errors: u32,
}

const RESYNC_PLAN: PollPlan = PollPlan {
    settle: RESYNC_SETTLE,
    deadline: RESYNC_ATTEMPT_DEADLINE,
    poll_start: RESYNC_POLL_START,
    poll_max: RESYNC_POLL_MAX,
    max_errors: RESYNC_ERROR_BUDGET,
};

/// Poll with backoff for a stable capture and retain the best available fallback. The first
/// stable answer returns at once, so the common case costs one call. A capture already in flight
/// when the polling window ends is still waited for, up to the plan's deadline: a starved daemon
/// that needs several seconds for one capture gets to deliver it.
async fn poll_capture<F, Fut>(mut capture: F, plan: PollPlan) -> Option<Value>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<Value>>,
{
    let started = Instant::now();
    let settle_at = started + plan.settle;
    let expires_at = started + plan.deadline.max(plan.settle);
    let mut poll_delay = plan.poll_start;
    let mut last_unstable: Option<Value> = None;
    let mut errors = 0u32;
    loop {
        let remaining = expires_at.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return last_unstable;
        }
        match tokio::time::timeout(remaining, capture()).await {
            Ok(Ok(value)) if value.get("stable").and_then(Value::as_bool) == Some(true) => {
                return Some(value);
            }
            Ok(Ok(value)) => last_unstable = Some(value),
            // A transient RPC error is retried a few times inside the attempt. Past the budget
            // the attempt ends and the watch's own, slower backoff takes over.
            Ok(Err(_)) => {
                errors += 1;
                if errors >= plan.max_errors {
                    return last_unstable;
                }
            }
            // The remaining budget ran out mid-attempt.
            Err(_) => return last_unstable,
        }
        let remaining = settle_at.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return last_unstable;
        }
        tokio::time::sleep(poll_delay.min(remaining)).await;
        poll_delay = (poll_delay * 2).min(plan.poll_max);
    }
}

/// The answer to re-issuing `agent.watch_bytes` for a window this client already watches. The
/// daemon treats the call as idempotent and returns the stream's current cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rewatch {
    Cursor(StreamCursor),
    /// The daemon answered and would not open a stream: the window is most likely gone.
    Refused,
    /// No answer (timeout, connection down). Says nothing about the window.
    Unreachable,
}

fn classify_rewatch(result: &anyhow::Result<Value>) -> Rewatch {
    match result {
        Ok(value) => stream_cursor(value).map_or(Rewatch::Unreachable, Rewatch::Cursor),
        Err(error) if error.downcast_ref::<RpcError>().is_some() => Rewatch::Refused,
        Err(_) => Rewatch::Unreachable,
    }
}

async fn rewatch(client: DaemonClient, lane_id: i64, window: String) -> Rewatch {
    let result = client
        .call(
            "agent.watch_bytes",
            Some(json!({ "lane_id": lane_id, "window": window, "on": true })),
        )
        .await;
    classify_rewatch(&result)
}

/// What one capture round of a resync attempt leads to.
#[derive(Debug)]
enum ResyncStep {
    Paint(ParsedResync),
    /// The daemon holds no byte watch for the window (the capture carries no stream cursor) or
    /// refused the capture outright. Re-assert the watch before capturing again.
    Rewatch,
    Retry,
}

fn resync_step(value: Option<&Value>, refused: bool) -> ResyncStep {
    match value {
        Some(value) => match parse_resync(value) {
            Some(parsed) => ResyncStep::Paint(parsed),
            None if stream_cursor(value).is_none() => ResyncStep::Rewatch,
            None => ResyncStep::Retry,
        },
        None if refused => ResyncStep::Rewatch,
        None => ResyncStep::Retry,
    }
}

#[derive(Debug)]
enum ResyncOutcome {
    Repaint(ParsedResync),
    /// Nothing to paint yet. The watch stays alive and tries again after its backoff.
    Retry,
    /// The daemon would not reopen the window's stream.
    Refused,
}

/// One attempt at an authoritative repaint. Owns clones of everything it needs so the watch task
/// can keep it in flight across its select loop and drop it the moment the pane is unwatched.
async fn resync_attempt(client: DaemonClient, lane_id: i64, window: String) -> ResyncOutcome {
    let refused = AtomicBool::new(false);
    for round in 0..2 {
        // Best-effort: an unstable-but-parseable capture beats a dead pane. Its cursor still
        // carries a valid generation/sequence, so the live stream picks up from it correctly.
        let value = poll_capture(
            || async {
                let result = client
                    .call(
                        "agent.capture",
                        Some(json!({
                            "lane_id": lane_id,
                            "window": window,
                            "include_state": true
                        })),
                    )
                    .await;
                let answered_with_error =
                    matches!(&result, Err(error) if error.downcast_ref::<RpcError>().is_some());
                refused.store(answered_with_error, Ordering::Relaxed);
                result
            },
            RESYNC_PLAN,
        )
        .await;
        match resync_step(value.as_ref(), refused.load(Ordering::Relaxed)) {
            ResyncStep::Paint(parsed) => return ResyncOutcome::Repaint(parsed),
            ResyncStep::Rewatch if round == 0 => {
                match rewatch(client.clone(), lane_id, window.clone()).await {
                    Rewatch::Cursor(_) => continue,
                    Rewatch::Refused => return ResyncOutcome::Refused,
                    Rewatch::Unreachable => return ResyncOutcome::Retry,
                }
            }
            ResyncStep::Rewatch | ResyncStep::Retry => return ResyncOutcome::Retry,
        }
    }
    ResyncOutcome::Retry
}

fn backoff(step: u32, start: Duration, max: Duration) -> Duration {
    start.saturating_mul(1u32 << step.min(16)).min(max)
}

/// Where an incoming frame sits relative to the last one applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Continuity {
    /// Already represented by the last repaint.
    Stale,
    Next,
    /// A sequence gap or another generation: terminal-relative state is unsafe until a repaint.
    Gap,
}

fn continuity(held: StreamCursor, incoming: StreamCursor) -> Continuity {
    if incoming.generation != held.generation {
        Continuity::Gap
    } else if incoming.sequence <= held.sequence {
        Continuity::Stale
    } else if incoming.sequence == held.sequence + 1 {
        Continuity::Next
    } else {
        Continuity::Gap
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncState {
    Live,
    /// A lag notice arrived. Nothing is known to be missing yet: the next contiguous frame clears
    /// it, otherwise it becomes a resync.
    Suspect,
    /// Output was lost. Only an authoritative repaint restores the pane.
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkAction {
    Apply,
    Drop,
    /// Drop it and discard pending output: a repaint replaces both.
    Resync,
}

/// Resync bookkeeping for one watch. Free of I/O, so the rule that matters most is testable: a
/// resync that fails stays pending and is retried with growing backoff. It never ends the watch.
#[derive(Debug)]
struct Tracker {
    cursor: StreamCursor,
    sync: SyncState,
    /// When sync was lost, for the stalled notice.
    since: Option<Instant>,
    /// Failed attempts since sync was lost.
    failures: u32,
    /// When the next attempt may start. `None` while live or while an attempt is in flight.
    due: Option<Instant>,
    in_flight: bool,
    last_attempt: Option<Instant>,
}

impl Tracker {
    /// A new watch has painted nothing yet: its first repaint is a resync like any other.
    fn new(cursor: StreamCursor, now: Instant) -> Self {
        Self {
            cursor,
            sync: SyncState::Lost,
            since: Some(now),
            failures: 0,
            due: Some(now),
            in_flight: false,
            last_attempt: None,
        }
    }

    fn in_sync(&self) -> bool {
        self.sync == SyncState::Live
    }

    fn spaced(&self, earliest: Instant) -> Instant {
        self.last_attempt
            .map_or(earliest, |at| earliest.max(at + RESYNC_RETRY_START))
    }

    /// The upstream subscription dropped events, possibly none of this window's.
    fn lagged(&mut self, now: Instant) {
        if self.sync == SyncState::Live {
            self.sync = SyncState::Suspect;
            self.since = Some(now);
            self.due = Some(self.spaced(now + FLUSH_INTERVAL));
        }
    }

    /// Output is known to be missing.
    fn lost(&mut self, now: Instant) {
        self.sync = SyncState::Lost;
        self.since.get_or_insert(now);
        // A retry already backing off keeps its slot: new evidence of the same loss must not
        // turn the backoff into a tight loop.
        if !self.in_flight && self.failures == 0 {
            let at = self.spaced(now);
            self.due = Some(self.due.map_or(at, |due| due.min(at)));
        }
    }

    fn resume(&mut self) {
        if self.sync == SyncState::Suspect {
            self.sync = SyncState::Live;
            self.since = None;
            self.due = None;
        }
    }

    fn chunk(&mut self, incoming: StreamCursor, now: Instant) -> ChunkAction {
        match continuity(self.cursor, incoming) {
            // Events queued before a repaint are already visible in it.
            Continuity::Stale => ChunkAction::Drop,
            Continuity::Gap => {
                self.lost(now);
                ChunkAction::Resync
            }
            Continuity::Next if self.sync == SyncState::Lost => ChunkAction::Drop,
            Continuity::Next => {
                self.cursor = incoming;
                self.resume();
                ChunkAction::Apply
            }
        }
    }

    /// Whether a grid change applies. Anything but the next frame in sequence forces a repaint,
    /// which carries the authoritative grid.
    fn grid(&mut self, incoming: StreamCursor, now: Instant) -> bool {
        if continuity(self.cursor, incoming) == Continuity::Next && self.sync != SyncState::Lost {
            self.cursor = incoming;
            self.resume();
            true
        } else {
            self.lost(now);
            false
        }
    }

    fn attempt_due(&self, now: Instant) -> bool {
        !self.in_flight && self.due.is_some_and(|due| now >= due)
    }

    fn attempt_started(&mut self, now: Instant) {
        self.sync = SyncState::Lost;
        self.since.get_or_insert(now);
        self.due = None;
        self.in_flight = true;
        self.last_attempt = Some(now);
    }

    fn attempt_failed(&mut self, now: Instant) {
        self.in_flight = false;
        self.due = Some(now + backoff(self.failures, RESYNC_RETRY_START, RESYNC_RETRY_MAX));
        self.failures = self.failures.saturating_add(1);
    }

    fn repainted(&mut self, cursor: StreamCursor) {
        self.cursor = cursor;
        self.sync = SyncState::Live;
        self.since = None;
        self.failures = 0;
        self.due = None;
        self.in_flight = false;
    }

    fn stall_notice_at(&self) -> Option<Instant> {
        match self.sync {
            SyncState::Live => None,
            SyncState::Suspect | SyncState::Lost => {
                self.since.map(|since| since + STALL_NOTICE_AFTER)
            }
        }
    }
}

/// When to re-assert a watch on a silent window. The shared client replays watches after a
/// reconnect without reading the reply, so a rejected replay leaves a pane that never receives
/// another byte. A genuinely idle agent is silent too, so the probe is one cheap call and its
/// interval grows while the silence lasts.
#[derive(Debug)]
struct IdleProbe {
    due: Instant,
    step: u32,
    /// A disruption was reported: probe as soon as the pane is in sync, whatever arrives first.
    urgent: bool,
}

impl IdleProbe {
    fn new(now: Instant) -> Self {
        Self {
            due: now + IDLE_PROBE_START,
            step: 0,
            urgent: false,
        }
    }

    /// Output arrived: the stream is demonstrably alive.
    fn heard(&mut self, now: Instant) {
        self.step = 0;
        if !self.urgent {
            self.due = now + IDLE_PROBE_START;
        }
    }

    fn verify(&mut self, now: Instant) {
        self.urgent = true;
        self.step = 0;
        self.due = now;
    }

    fn started(&mut self) {
        self.urgent = false;
    }

    fn answered(&mut self, now: Instant) {
        self.step = self.step.saturating_add(1);
        if !self.urgent {
            self.due = now + backoff(self.step, IDLE_PROBE_START, IDLE_PROBE_MAX);
        }
    }
}

/// Whether a probe's answer means output was missed. Anything applied since the probe was sent
/// proves the stream reaches this pane, and its own continuity checks cover the rest.
fn probe_needs_resync(held: StreamCursor, reported: StreamCursor, applied_since: bool) -> bool {
    !applied_since && reported != held
}

/// Whether a refusal to reopen the stream ends the watch. With a close notice from the daemon
/// one refusal settles it. Without one (the notice can be lost to lag) a few in a row do.
fn refusal_closes(closed_notice: bool, refusals: u32) -> bool {
    closed_notice || refusals >= REWATCH_REFUSALS_BEFORE_CLOSED
}

fn earliest(current: Option<Instant>, candidate: Option<Instant>) -> Option<Instant> {
    match (current, candidate) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// What one watch needs to drive its pane.
struct Watch {
    client: DaemonClient,
    channel: Channel<InvokeResponseBody>,
    lane_id: i64,
    window: String,
    /// The stream position `agent.watch_bytes` answered with.
    cursor: StreamCursor,
}

/// Drive one pane's stream: paint the first checkpoint, forward ordered output, and repaint
/// whenever sync is lost. Nothing short of an unwatch, a closed stream or a gone webview ends it.
/// A capture that fails or is slow is retried for as long as the pane is watched, and the pane is
/// told when it is waiting. Returns the acknowledgement owed to the unwatch that ended it, if one
/// did.
async fn run_watch(
    watch: Watch,
    mut route_rx: broadcast::Receiver<Arc<RouteFrame>>,
    mut cancel_rx: oneshot::Receiver<oneshot::Sender<()>>,
    first_paint: oneshot::Sender<()>,
) -> Option<oneshot::Sender<()>> {
    let started = Instant::now();
    let mut tracker = Tracker::new(watch.cursor, started);
    let mut out = OutBuffer::new();
    let mut last_flush = started.checked_sub(FLUSH_INTERVAL).unwrap_or(started);
    let mut last_applied = started;
    let mut announced = StreamState::Live;
    let mut first_paint = Some(first_paint);
    let mut resync: Option<BoxFuture<ResyncOutcome>> = None;
    let mut probe = IdleProbe::new(started);
    let mut probing: Option<(Instant, BoxFuture<Rewatch>)> = None;
    // A probe answer that disagrees with the held cursor: (verdict time, probe time, cursor).
    let mut probe_grace: Option<(Instant, Instant, StreamCursor)> = None;
    let mut closed_notice = false;
    let mut refusals = 0u32;

    loop {
        // Timers first, on every pass: frames are taken before the sleep below, so a busy
        // stream must not be able to starve a due flush or a stalled notice.
        let now = Instant::now();
        if !out.is_empty()
            && flush_decision(out.len(), now.saturating_duration_since(last_flush))
                == FlushDecision::Now
        {
            if !flush(&watch.channel, &mut out) {
                break;
            }
            last_flush = now;
        }
        if announced == StreamState::Live && tracker.stall_notice_at().is_some_and(|at| now >= at) {
            if !send_state(&watch.channel, StreamState::Stalled) {
                break;
            }
            announced = StreamState::Stalled;
        }
        if announced == StreamState::Stalled && tracker.in_sync() {
            if !send_state(&watch.channel, StreamState::Live) {
                break;
            }
            announced = StreamState::Live;
        }
        if let Some((verdict_at, probed_at, reported)) = probe_grace {
            if now >= verdict_at {
                probe_grace = None;
                if tracker.in_sync()
                    && probe_needs_resync(tracker.cursor, reported, last_applied > probed_at)
                {
                    tracker.lost(now);
                }
            }
        }
        if resync.is_none() && tracker.attempt_due(now) {
            tracker.attempt_started(now);
            out.clear();
            probing = None;
            probe_grace = None;
            resync = Some(Box::pin(resync_attempt(
                watch.client.clone(),
                watch.lane_id,
                watch.window.clone(),
            )));
        }
        if tracker.in_sync() && probing.is_none() && probe_grace.is_none() && now >= probe.due {
            probe.started();
            probing = Some((
                now,
                Box::pin(rewatch(
                    watch.client.clone(),
                    watch.lane_id,
                    watch.window.clone(),
                )),
            ));
        }

        let mut wake = None;
        if !out.is_empty() {
            wake = earliest(wake, Some(last_flush + FLUSH_INTERVAL));
        }
        if announced == StreamState::Live {
            wake = earliest(wake, tracker.stall_notice_at());
        }
        if resync.is_none() {
            wake = earliest(wake, tracker.due);
        }
        wake = earliest(wake, probe_grace.map(|(verdict_at, _, _)| verdict_at));
        if tracker.in_sync() && probing.is_none() && probe_grace.is_none() {
            wake = earliest(wake, Some(probe.due));
        }

        tokio::select! {
            biased;
            ack = &mut cancel_rx => return ack.ok(),
            outcome = async { resync.as_mut().expect("guarded by the branch condition").await },
                if resync.is_some() =>
            {
                resync = None;
                let now = Instant::now();
                match outcome {
                    ResyncOutcome::Repaint(parsed) => {
                        log_term_trace(
                            "RESYNC_FRAME",
                            &watch.window,
                            Some(parsed.cursor.sequence),
                            &parsed.frame_bytes,
                        );
                        if !send_grid(&watch.channel, parsed.cols, parsed.rows)
                            || !send_bytes(&watch.channel, parsed.frame_bytes)
                        {
                            break;
                        }
                        tracker.repainted(parsed.cursor);
                        refusals = 0;
                        closed_notice = false;
                        last_flush = now;
                        last_applied = now;
                        probe.heard(now);
                        if let Some(painted) = first_paint.take() {
                            let _ = painted.send(());
                        }
                    }
                    ResyncOutcome::Retry => tracker.attempt_failed(now),
                    ResyncOutcome::Refused => {
                        refusals += 1;
                        if refusal_closes(closed_notice, refusals) {
                            let _ = send_state(&watch.channel, StreamState::Closed);
                            break;
                        }
                        tracker.attempt_failed(now);
                    }
                }
            }
            outcome = async {
                probing.as_mut().expect("guarded by the branch condition").1.as_mut().await
            }, if probing.is_some() => {
                let probed_at = probing.take().map_or(started, |(at, _)| at);
                let now = Instant::now();
                probe.answered(now);
                match outcome {
                    Rewatch::Cursor(reported) => {
                        refusals = 0;
                        closed_notice = false;
                        if tracker.in_sync()
                            && probe_needs_resync(
                                tracker.cursor,
                                reported,
                                last_applied > probed_at,
                            )
                        {
                            probe_grace = Some((now + PROBE_GRACE, probed_at, reported));
                        }
                    }
                    Rewatch::Refused => {
                        refusals += 1;
                        if refusal_closes(closed_notice, refusals) {
                            let _ = send_state(&watch.channel, StreamState::Closed);
                            break;
                        }
                        // No stream behind the pane: what is on screen can only go stale.
                        tracker.lost(now);
                    }
                    Rewatch::Unreachable => {}
                }
            }
            // Frames wait in the route while a capture is in flight. The repaint's cursor
            // then sorts them: already included, or next in line.
            frame = route_rx.recv(), if resync.is_none() => {
                let now = Instant::now();
                match frame {
                    Ok(frame) => match frame.as_ref() {
                        RouteFrame::Lagged => tracker.lagged(now),
                        RouteFrame::Verify => probe.verify(now),
                        RouteFrame::Closed(closed) => {
                            if closed.matches(tracker.cursor) {
                                let _ = send_state(&watch.channel, StreamState::Closed);
                                break;
                            }
                            // A close for a generation this pane does not hold is either a
                            // stale notice or the end of a replacement stream it never saw
                            // output from. Ask the daemon which.
                            closed_notice = true;
                            probe.verify(now);
                        }
                        RouteFrame::Grid(grid) => {
                            if tracker.grid(grid.cursor, now) {
                                if !flush(&watch.channel, &mut out)
                                    || !send_grid(&watch.channel, grid.cols, grid.rows)
                                {
                                    break;
                                }
                                last_flush = now;
                                last_applied = now;
                                probe.heard(now);
                            } else {
                                out.clear();
                            }
                        }
                        RouteFrame::Chunk(chunk) => match tracker.chunk(chunk.cursor, now) {
                            ChunkAction::Drop => log_term_trace(
                                "DROPPED_CHUNK",
                                &watch.window,
                                Some(chunk.cursor.sequence),
                                &chunk.bytes,
                            ),
                            ChunkAction::Resync => out.clear(),
                            ChunkAction::Apply => {
                                last_applied = now;
                                probe.heard(now);
                                if !out.append(&chunk.bytes) {
                                    tracker.lost(now);
                                }
                            }
                        },
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) => tracker.lagged(now),
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = async {
                match wake {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
    }
    None
}

#[tauri::command]
pub async fn term_watch(
    app: AppHandle,
    state: State<'_, AppState>,
    lane_id: i64,
    window: String,
    on_bytes: Channel<InvokeResponseBody>,
) -> Result<TermWatchAck, RpcFailure> {
    if energy_trace() {
        eprintln!("energy agent.watch_bytes on {window}");
    }
    let window_lock = {
        let mut locks = state.terminal_watch_locks.lock().unwrap();
        locks
            .entry(window.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    let _window_guard = window_lock.lock().await;

    // Complete stale-watch teardown before joining again so delayed cleanup cannot deregister the
    // replacement watch.
    let stale = state.terminal_watches.lock().unwrap().remove(&window);
    if let Some((_, cancel)) = stale {
        let (ack_tx, ack_rx) = oneshot::channel();
        if cancel.send(ack_tx).is_ok() {
            let _ = ack_rx.await;
        }
    }

    let outcome = async {
        ensure_demux(&app, &state).await?;
        let client = state
            .client
            .get()
            .ok_or_else(RpcFailure::not_connected)?
            .clone();
        let generation = state
            .terminal_watch_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Register this window's byte route (after the stale-watch teardown above, whose ack
        // guarantees the old watch's cleanup - including its route removal - already ran).
        let route_rx = {
            let mut routes = state.terminal_routes.lock().unwrap();
            let (tx, rx) = broadcast::channel(512);
            routes.insert(window.clone(), (generation, tx));
            rx
        };
        let value = match client
            .call(
                "agent.watch_bytes",
                Some(json!({ "lane_id": lane_id, "window": window, "on": true })),
            )
            .await
        {
            Ok(value) => value,
            Err(error) => {
                let mut routes = state.terminal_routes.lock().unwrap();
                if routes.get(&window).is_some_and(|(g, _)| *g == generation) {
                    routes.remove(&window);
                }
                return Err(map_call_error(error));
            }
        };
        let ack = dimensions(&value);
        let Some(initial_cursor) = stream_cursor(&value) else {
            let _ = client
                .call(
                    "agent.watch_bytes",
                    Some(json!({ "lane_id": lane_id, "window": window, "on": false })),
                )
                .await;
            let mut routes = state.terminal_routes.lock().unwrap();
            if routes.get(&window).is_some_and(|(g, _)| *g == generation) {
                routes.remove(&window);
            }
            return Err(RpcFailure {
                code: -32012,
                message: "The running daemon is too old for reliable terminal rendering. Restart the Repomon daemon, then reopen this agent.".into(),
                data: None,
            });
        };

        let (cancel_tx, cancel_rx) = oneshot::channel::<oneshot::Sender<()>>();
        state
            .terminal_watches
            .lock()
            .unwrap()
            .insert(window.clone(), (generation, cancel_tx));
        let watch_locks = state.terminal_watch_locks.clone();
        let watches = state.terminal_watches.clone();
        let routes = state.terminal_routes.clone();
        let (first_paint_tx, first_paint_rx) = oneshot::channel::<()>();

        // The stream is started first. The task then captures a sequenced checkpoint and ignores every
        // queued chunk already represented by that repaint. Unix needs this because control-mode
        // output is future-only; Windows uses the same contract so a raced first replay frame cannot
        // leave the pane blank.
        let watch = Watch {
            client: client.clone(),
            channel: on_bytes,
            lane_id,
            window: window.clone(),
            cursor: initial_cursor,
        };
        let task_lock = window_lock.clone();
        let task_window = window.clone();
        tauri::async_runtime::spawn(async move {
            let cancelled = run_watch(watch, route_rx, cancel_rx, first_paint_tx).await;
            finish_watch_generation(
                &client,
                &task_lock,
                &watch_locks,
                &watches,
                &routes,
                lane_id,
                &task_window,
                generation,
                cancelled,
            )
            .await;
            drop(task_lock);
            prune_idle_watch_lock(&watch_locks, &watches, &task_window);
        });

        Ok::<_, RpcFailure>((ack, first_paint_rx))
    }
    .await;

    drop(_window_guard);
    drop(window_lock);
    prune_idle_watch_lock(
        &state.terminal_watch_locks,
        &state.terminal_watches,
        &window,
    );
    let (ack, first_paint_rx) = outcome?;

    // The repaint normally lands well inside this window and is then already queued on the channel
    // when the ack arrives. A starved daemon gets the pane opened without it instead of an error:
    // the task above keeps going and reports the pane as stalled until the repaint is in.
    let _ = tokio::time::timeout(ATTACH_WAIT, first_paint_rx).await;

    Ok(ack)
}

fn prune_idle_watch_lock(
    watch_locks: &Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    watches: &TerminalWatches,
    window: &str,
) {
    let mut locks = watch_locks.lock().unwrap();
    let watches = watches.lock().unwrap();
    if !watches.contains_key(window)
        && locks
            .get(window)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
    {
        locks.remove(window);
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_watch_generation(
    client: &DaemonClient,
    window_lock: &Arc<tokio::sync::Mutex<()>>,
    watch_locks: &Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    watches: &TerminalWatches,
    routes: &TerminalRoutes,
    lane_id: i64,
    window: &str,
    generation: u64,
    cancelled: Option<oneshot::Sender<()>>,
) {
    // On a natural exit, synchronize with `term_watch` / `term_unwatch` before checking
    // ownership so a retiring generation cannot observe a mid-transition map and tear down a
    // replacement watch. Explicit cancellation runs while the caller already holds `window_lock`.
    let _guard = if cancelled.is_none() {
        Some(window_lock.lock().await)
    } else {
        None
    };
    let still_owner = cancelled.is_some()
        || watches
            .lock()
            .unwrap()
            .get(window)
            .is_some_and(|(gen_id, _)| *gen_id == generation);
    if still_owner {
        let _ = client
            .call(
                "agent.watch_bytes",
                Some(json!({ "lane_id": lane_id, "window": window, "on": false })),
            )
            .await;
        {
            let mut routes_guard = routes.lock().unwrap();
            if routes_guard
                .get(window)
                .is_some_and(|(g, _)| *g == generation)
            {
                routes_guard.remove(window);
            }
        }
        let mut guard = watches.lock().unwrap();
        if guard
            .get(window)
            .is_some_and(|(gen_id, _)| *gen_id == generation)
        {
            guard.remove(window);
        }
    }
    if let Some(ack) = cancelled {
        let _ = ack.send(());
    }
    drop(_guard);
    prune_idle_watch_lock(watch_locks, watches, window);
}

#[tauri::command]
pub async fn term_unwatch(state: State<'_, AppState>, window: String) -> Result<(), RpcFailure> {
    let window_lock = {
        let mut locks = state.terminal_watch_locks.lock().unwrap();
        locks
            .entry(window.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    let _window_guard = window_lock.lock().await;
    let cancel = state.terminal_watches.lock().unwrap().remove(&window);
    if let Some((_, cancel)) = cancel {
        let (ack_tx, ack_rx) = oneshot::channel();
        if cancel.send(ack_tx).is_ok() {
            let _ = ack_rx.await;
        }
    }
    drop(_window_guard);
    drop(window_lock);
    prune_idle_watch_lock(
        &state.terminal_watch_locks,
        &state.terminal_watches,
        &window,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::time::Duration;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use repomon_core::protocol::Notification;
    use serde_json::{Value, json};

    use repomon_core::protocol::RpcError;
    use tokio::time::Instant;

    use super::{
        CHANNEL_BYTES, CHANNEL_GRID, CHANNEL_STATE, ChunkAction, ConnectionMark, ConnectionWatch,
        Continuity, FLUSH_BYTES, FLUSH_INTERVAL, FlushDecision, IDLE_PROBE_MAX, IDLE_PROBE_START,
        IdleProbe, MAX_PENDING, OutBuffer, PollPlan, RESYNC_RETRY_MAX, RESYNC_RETRY_START,
        ResyncStep, Rewatch, STALL_NOTICE_AFTER, StreamClosed, StreamCursor, StreamState,
        SyncState, Tracker, backoff, classify_rewatch, continuity, dimensions, event_chunk,
        event_grid, event_stream_closed, flush_decision, parse_resync, poll_capture,
        probe_needs_resync, refusal_closes, resync_frame, resync_step, state_frame,
    };

    /// A plan whose polling window and overall ceiling coincide, as before the two were split.
    fn plan(deadline_ms: u64, poll_start_ms: u64, poll_max_ms: u64) -> PollPlan {
        PollPlan {
            settle: Duration::from_millis(deadline_ms),
            deadline: Duration::from_millis(deadline_ms),
            poll_start: Duration::from_millis(poll_start_ms),
            poll_max: Duration::from_millis(poll_max_ms),
            max_errors: u32::MAX,
        }
    }

    fn at(generation: u64, sequence: u64) -> StreamCursor {
        StreamCursor {
            generation,
            sequence,
        }
    }

    /// A tracker that has painted once and is live at `cursor`.
    fn live(cursor: StreamCursor, now: Instant) -> Tracker {
        let mut tracker = Tracker::new(cursor, now);
        tracker.attempt_started(now);
        tracker.repainted(cursor);
        tracker
    }

    fn capture_value(stable: bool, sequence: u64) -> Value {
        json!({
            "stable": stable,
            "content": format!("frame-{sequence}"),
            "alternate": false,
            "cols": 80,
            "rows": 24,
            "cursor": { "col": 0, "row": 0 },
            "generation": 1,
            "sequence": sequence,
        })
    }

    #[tokio::test]
    async fn poll_capture_returns_the_first_stable_result_without_retrying() {
        let mut calls = 0;
        let value = poll_capture(
            || {
                calls += 1;
                std::future::ready(Ok(capture_value(true, 1)))
            },
            plan(1000, 20, 200),
        )
        .await
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(value["sequence"], 1);
    }

    #[tokio::test]
    async fn poll_capture_retries_transient_errors_and_unstable_frames() {
        let mut responses = VecDeque::from([
            Err(anyhow::anyhow!("transient")),
            Ok(capture_value(false, 2)),
            Err(anyhow::anyhow!("transient")),
            Ok(capture_value(true, 5)),
        ]);
        let value = poll_capture(
            || std::future::ready(responses.pop_front().unwrap()),
            plan(200, 1, 2),
        )
        .await
        .unwrap();
        assert!(responses.is_empty());
        assert_eq!(value["stable"], true);
        assert_eq!(value["sequence"], 5);
    }

    #[tokio::test]
    async fn poll_capture_falls_back_to_the_latest_unstable_frame_at_the_deadline() {
        // A pane that never settles within the deadline (still `stable: false` on every attempt)
        // must yield its last-seen capture rather than None, so the watch stays alive with a
        // slightly torn frame instead of dying outright.
        let mut sequence = 0u64;
        let value = poll_capture(
            || {
                sequence += 1;
                std::future::ready(Ok(capture_value(false, sequence)))
            },
            plan(15, 2, 4),
        )
        .await
        .unwrap();
        assert_eq!(value["stable"], false);
        assert_eq!(value["sequence"], sequence);
    }

    #[tokio::test]
    async fn poll_capture_returns_none_when_every_attempt_errors() {
        let value = poll_capture(
            || std::future::ready(Err::<Value, _>(anyhow::anyhow!("down"))),
            plan(10, 2, 4),
        )
        .await;
        assert!(value.is_none());
    }

    #[tokio::test]
    async fn poll_capture_bounds_a_single_hanging_attempt_to_the_deadline() {
        // A hung capture must still return within the resync deadline.
        let start = tokio::time::Instant::now();
        let value = poll_capture(
            std::future::pending::<anyhow::Result<Value>>,
            plan(30, 5, 5),
        )
        .await;
        assert!(value.is_none());
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn parse_resync_accepts_an_unstable_capture() {
        // The best-effort fallback path: a capture that never reported `stable: true` must still
        // parse into a paintable frame with a valid cursor, since it's the only data a booting
        // agent's pane has given us before the resync deadline runs out.
        let value = json!({
            "stable": false,
            "content": "booting…",
            "alternate": false,
            "cols": 80,
            "rows": 24,
            "cursor": { "col": 2, "row": 0 },
            "generation": 5,
            "sequence": 12,
        });
        let parsed = parse_resync(&value).expect("unstable capture should still parse");
        assert_eq!(parsed.cols, 80);
        assert_eq!(parsed.rows, 24);
        assert_eq!(
            parsed.cursor,
            StreamCursor {
                generation: 5,
                sequence: 12,
            }
        );
        assert!(!parsed.frame_bytes.is_empty());
    }

    #[test]
    fn parse_resync_rejects_a_capture_missing_the_repaint_cursor() {
        // Without generation/sequence there is nothing for the live byte stream to reconcile
        // against, so this must stay None rather than emit an unroutable frame.
        let value = json!({
            "stable": false,
            "content": "line",
            "alternate": false,
            "cols": 80,
            "rows": 24,
        });
        assert!(parse_resync(&value).is_none());
    }

    #[test]
    fn resync_frame_positions_rows_explicitly() {
        let frame = resync_frame("line1\nline2", true, Some((3, 4)));
        let text = String::from_utf8(frame).unwrap();
        assert!(text.starts_with("\x1b[?1049h\x1b[?25l\x1b[?7h\x1b[H\x1b[2J"));
        assert!(text.contains("\x1b[1;1H\x1b[2Kline1\x1b[2;1H\x1b[2Kline2"));
        assert!(text.ends_with("\x1b[5;4H\x1b[?25h"));
    }

    #[test]
    fn resync_frame_restores_normal_screen_mode() {
        let frame = String::from_utf8(resync_frame("shell\nprompt", false, None)).unwrap();
        assert!(frame.starts_with("\x1b[?1049l\x1b[?25l\x1b[?7h\x1b[H\x1b[2J"));
        assert!(frame.contains("\x1b[1;1H\x1b[2Kshell\x1b[2;1H\x1b[2Kprompt"));
    }

    #[test]
    fn event_chunk_decodes_and_names_the_window() {
        let bytes = b"\x1b[32mready\x1b[0m";
        // Missing generation/sequence: not routable.
        let event = Notification::new(
            "event.agent.bytes",
            json!({ "window": "lane-7", "data": STANDARD.encode(bytes) }),
        );
        assert!(event_chunk(&event).is_none());
        let event = Notification::new(
            "event.agent.bytes",
            json!({
                "window": "lane-7",
                "generation": 3,
                "sequence": 8,
                "data": STANDARD.encode(bytes)
            }),
        );
        let (window, chunk) = event_chunk(&event).unwrap();
        assert_eq!(window, "lane-7");
        assert_eq!(chunk.bytes, bytes);
        assert_eq!(
            chunk.cursor,
            StreamCursor {
                generation: 3,
                sequence: 8,
            }
        );
        // Non-bytes events route to the UI event channel, not a pane.
        let other = Notification::new("event.notification", json!({ "window": "lane-7" }));
        assert!(event_chunk(&other).is_none());
    }

    #[test]
    fn event_grid_requires_an_ordered_stream_cursor() {
        let ordered = Notification::new(
            "event.agent.grid",
            json!({
                "window": "lane-7",
                "generation": 3,
                "sequence": 9,
                "cols": 120,
                "rows": 40
            }),
        );
        let (window, grid) = event_grid(&ordered).unwrap();
        assert_eq!(window, "lane-7");
        assert_eq!(
            grid.cursor,
            StreamCursor {
                generation: 3,
                sequence: 9
            }
        );
        assert_eq!((grid.cols, grid.rows), (120, 40));

        let unsequenced = Notification::new(
            "event.agent.grid",
            json!({ "window": "lane-7", "cols": 120, "rows": 40 }),
        );
        assert!(event_grid(&unsequenced).is_none());
    }

    #[test]
    fn stream_close_names_the_window_and_generation() {
        let closed = Notification::new(
            "event.agent.stream_closed",
            json!({ "window": "lane-7", "generation": 3 }),
        );
        let (window, closed) = event_stream_closed(&closed).unwrap();
        assert_eq!(window, "lane-7");
        assert_eq!(closed.generation, 3);
        assert!(closed.matches(StreamCursor {
            generation: 3,
            sequence: 99,
        }));
        assert!(!closed.matches(StreamCursor {
            generation: 4,
            sequence: 0,
        }));

        let missing_generation =
            Notification::new("event.agent.stream_closed", json!({ "window": "lane-7" }));
        assert!(event_stream_closed(&missing_generation).is_none());
    }

    #[test]
    fn overflow_drops_pending_and_requests_resync() {
        let mut pending = OutBuffer::new();
        assert!(pending.append(&vec![0; MAX_PENDING]));
        assert!(!pending.append(b"x"));
        assert!(pending.is_empty());
    }

    #[test]
    fn watch_dimensions_allow_missing_pane_size() {
        assert_eq!(
            dimensions(&json!({ "cols": 120, "rows": 40 })).cols,
            Some(120)
        );
        assert_eq!(
            dimensions(&json!({ "cols": null, "rows": null })).rows,
            None
        );
        let ack = dimensions(&json!({
            "cols": 120,
            "rows": 40,
            "generation": 7,
            "sequence": 11
        }));
        assert_eq!(ack.generation, Some(7));
        assert_eq!(ack.sequence, Some(11));
    }

    #[tokio::test]
    async fn poll_capture_waits_out_a_slow_capture_past_the_polling_window() {
        // A starved daemon can need longer for one capture than the window in which new captures
        // are started. Its answer must be used, not abandoned and asked for again.
        let mut calls = 0;
        let value = poll_capture(
            || {
                calls += 1;
                async {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Ok(capture_value(false, 7))
                }
            },
            PollPlan {
                settle: Duration::from_millis(10),
                deadline: Duration::from_secs(5),
                poll_start: Duration::from_millis(1),
                poll_max: Duration::from_millis(2),
                max_errors: 3,
            },
        )
        .await
        .expect("the slow capture is still painted");
        assert_eq!(calls, 1);
        assert_eq!(value["sequence"], 7);
    }

    #[tokio::test]
    async fn poll_capture_stops_hammering_a_failing_daemon_after_its_error_budget() {
        let mut calls = 0;
        let value = poll_capture(
            || {
                calls += 1;
                std::future::ready(Err::<Value, _>(anyhow::anyhow!("down")))
            },
            PollPlan {
                settle: Duration::from_secs(5),
                deadline: Duration::from_secs(5),
                poll_start: Duration::from_millis(1),
                poll_max: Duration::from_millis(2),
                max_errors: 3,
            },
        )
        .await;
        assert!(value.is_none());
        assert_eq!(calls, 3);
    }

    #[test]
    fn a_quiet_pane_flushes_at_once_and_a_busy_one_coalesces() {
        // Keystroke echo on an idle pane: nothing was flushed for a long time, so it paints now.
        assert_eq!(
            flush_decision(1, Duration::from_secs(3)),
            FlushDecision::Now
        );
        assert_eq!(flush_decision(1, FLUSH_INTERVAL), FlushDecision::Now);
        // A chunk right behind a flush waits for the deadline instead of becoming its own
        // IPC message.
        assert_eq!(flush_decision(1, Duration::ZERO), FlushDecision::Defer);
        assert_eq!(
            flush_decision(FLUSH_BYTES - 1, FLUSH_INTERVAL - Duration::from_millis(1)),
            FlushDecision::Defer
        );
        // Unless enough has piled up to be worth a message of its own.
        assert_eq!(
            flush_decision(FLUSH_BYTES, Duration::ZERO),
            FlushDecision::Now
        );
    }

    #[test]
    fn the_output_buffer_hands_out_tagged_frames_and_keeps_its_allocation() {
        let mut out = OutBuffer::new();
        assert!(out.take_frame().is_none());
        let capacity = out.frame.capacity();
        let storage = out.frame.as_ptr();

        assert!(out.append(b"ab"));
        assert!(out.append(b"c"));
        assert_eq!(out.len(), 3);
        let frame = out.take_frame().unwrap();
        assert_eq!(frame, [CHANNEL_BYTES, b'a', b'b', b'c']);
        // Sized to the payload, not to the buffer.
        assert_eq!(frame.capacity(), 4);

        assert!(out.is_empty());
        assert_eq!(out.frame.capacity(), capacity);
        assert_eq!(out.frame.as_ptr(), storage);
        assert!(out.append(b"d"));
        assert_eq!(out.take_frame().unwrap(), [CHANNEL_BYTES, b'd']);
    }

    #[test]
    fn a_burst_sized_buffer_is_released_after_its_flush() {
        let mut out = OutBuffer::new();
        assert!(out.append(&vec![7; MAX_PENDING]));
        assert_eq!(out.take_frame().unwrap().len(), MAX_PENDING + 1);
        assert!(out.frame.capacity() < MAX_PENDING);
        assert!(out.is_empty());
    }

    #[test]
    fn state_frames_extend_the_channel_without_moving_the_old_tags() {
        assert_eq!(CHANNEL_BYTES, 0);
        assert_eq!(CHANNEL_GRID, 1);
        assert_eq!(CHANNEL_STATE, 2);
        assert_eq!(state_frame(StreamState::Live), [2, 0]);
        assert_eq!(state_frame(StreamState::Stalled), [2, 1]);
        assert_eq!(state_frame(StreamState::Closed), [2, 2]);
    }

    #[test]
    fn backoff_doubles_up_to_its_cap() {
        let steps: Vec<u64> = (0..8)
            .map(|step| backoff(step, RESYNC_RETRY_START, RESYNC_RETRY_MAX).as_millis() as u64)
            .collect();
        assert_eq!(steps, [100, 200, 400, 800, 1600, 3200, 5000, 5000]);
        assert_eq!(
            backoff(u32::MAX, RESYNC_RETRY_START, RESYNC_RETRY_MAX),
            RESYNC_RETRY_MAX
        );
    }

    #[test]
    fn continuity_separates_replayed_next_and_missing_frames() {
        assert_eq!(continuity(at(3, 10), at(3, 9)), Continuity::Stale);
        assert_eq!(continuity(at(3, 10), at(3, 10)), Continuity::Stale);
        assert_eq!(continuity(at(3, 10), at(3, 11)), Continuity::Next);
        assert_eq!(continuity(at(3, 10), at(3, 12)), Continuity::Gap);
        // Another generation is never contiguous, whatever its sequence says.
        assert_eq!(continuity(at(3, 10), at(4, 11)), Continuity::Gap);
        assert_eq!(continuity(at(3, 10), at(2, 5)), Continuity::Gap);
    }

    #[test]
    fn a_failed_resync_stays_pending_and_backs_off_instead_of_ending_the_watch() {
        let start = Instant::now();
        let mut tracker = Tracker::new(at(1, 0), start);
        // The first repaint of a new watch is due at once.
        assert!(tracker.attempt_due(start));

        let mut now = start;
        let mut waits = Vec::new();
        for _ in 0..9 {
            tracker.attempt_started(now);
            assert!(!tracker.attempt_due(now + Duration::from_secs(60)));
            // The capture failed or ran out of time.
            tracker.attempt_failed(now);
            let due = tracker.due.expect("a failed resync is always rescheduled");
            waits.push(due.duration_since(now).as_millis() as u64);
            assert!(!tracker.attempt_due(due - Duration::from_millis(1)));
            assert!(tracker.attempt_due(due));
            assert_eq!(tracker.sync, SyncState::Lost);
            now = due;
        }
        assert_eq!(waits, [100, 200, 400, 800, 1600, 3200, 5000, 5000, 5000]);

        // However long it took, the first capture that lands brings the pane back.
        tracker.attempt_started(now);
        tracker.repainted(at(1, 40));
        assert!(tracker.in_sync());
        assert_eq!(tracker.failures, 0);
        assert!(tracker.due.is_none());
        assert_eq!(tracker.chunk(at(1, 41), now), ChunkAction::Apply);
    }

    #[test]
    fn a_pending_resync_is_reported_as_stalled_only_after_a_short_wait() {
        let start = Instant::now();
        let mut tracker = live(at(1, 5), start);
        assert!(tracker.stall_notice_at().is_none());

        assert_eq!(tracker.chunk(at(1, 9), start), ChunkAction::Resync);
        assert_eq!(tracker.stall_notice_at(), Some(start + STALL_NOTICE_AFTER));
        // Later failures do not move the moment the stall began.
        tracker.attempt_started(start);
        tracker.attempt_failed(start + Duration::from_millis(300));
        assert_eq!(tracker.stall_notice_at(), Some(start + STALL_NOTICE_AFTER));

        tracker.attempt_started(start + Duration::from_secs(2));
        tracker.repainted(at(1, 12));
        assert!(tracker.stall_notice_at().is_none());
    }

    #[test]
    fn retry_backoff_is_not_shortened_by_more_evidence_of_the_same_loss() {
        let start = Instant::now();
        let mut tracker = live(at(1, 5), start);
        assert_eq!(tracker.chunk(at(1, 9), start), ChunkAction::Resync);
        tracker.attempt_started(start);
        tracker.attempt_failed(start);
        tracker.attempt_started(start + Duration::from_millis(100));
        tracker.attempt_failed(start + Duration::from_millis(100));
        let due = tracker.due.unwrap();
        assert_eq!(due, start + Duration::from_millis(300));

        // Output keeps arriving while the daemon cannot serve a capture.
        assert_eq!(
            tracker.chunk(at(1, 10), start + Duration::from_millis(150)),
            ChunkAction::Resync
        );
        tracker.lagged(start + Duration::from_millis(160));
        tracker.lost(start + Duration::from_millis(170));
        assert_eq!(tracker.due, Some(due));
    }

    #[test]
    fn a_generation_change_mid_stream_resyncs_and_continues() {
        let start = Instant::now();
        let mut tracker = live(at(3, 10), start);
        assert_eq!(tracker.chunk(at(3, 11), start), ChunkAction::Apply);

        // The daemon reopened the window's stream under a new generation. That is a reason to
        // repaint, not an error: the watch asks for a capture straight away.
        let reopened = start + Duration::from_secs(1);
        assert_eq!(tracker.chunk(at(4, 1), reopened), ChunkAction::Resync);
        assert_eq!(tracker.sync, SyncState::Lost);
        assert!(tracker.attempt_due(reopened));
        // Until the repaint lands nothing from either generation is applied.
        assert_eq!(tracker.chunk(at(4, 2), reopened), ChunkAction::Resync);
        assert_eq!(tracker.chunk(at(3, 12), reopened), ChunkAction::Drop);
        assert!(!tracker.grid(at(4, 3), reopened));

        tracker.attempt_started(reopened);
        tracker.repainted(at(4, 3));
        assert!(tracker.in_sync());
        // Frames the repaint already covers are skipped, the next one continues the stream.
        assert_eq!(tracker.chunk(at(4, 3), reopened), ChunkAction::Drop);
        assert_eq!(tracker.chunk(at(4, 4), reopened), ChunkAction::Apply);
        assert!(tracker.grid(at(4, 5), reopened));
        assert_eq!(tracker.cursor, at(4, 5));

        // A late close notice for the stream that was replaced does not end the new one.
        assert!(!StreamClosed { generation: 3 }.matches(tracker.cursor));
        assert!(StreamClosed { generation: 4 }.matches(tracker.cursor));
    }

    #[test]
    fn a_lag_notice_is_cleared_by_the_next_contiguous_frame() {
        let start = Instant::now();
        let mut tracker = live(at(1, 5), start);
        tracker.lagged(start);
        assert_eq!(tracker.sync, SyncState::Suspect);
        assert!(!tracker.attempt_due(start));

        // Nothing of this window's was dropped after all.
        assert_eq!(tracker.chunk(at(1, 6), start), ChunkAction::Apply);
        assert!(tracker.in_sync());
        assert!(tracker.due.is_none());
        assert!(tracker.stall_notice_at().is_none());
    }

    #[test]
    fn a_lag_notice_that_nothing_disproves_becomes_a_resync() {
        let start = Instant::now();
        let mut tracker = live(at(1, 5), start);
        let lagged = start + Duration::from_secs(1);
        tracker.lagged(lagged);
        // Replays do not prove anything.
        assert_eq!(tracker.chunk(at(1, 5), lagged), ChunkAction::Drop);
        assert_eq!(tracker.sync, SyncState::Suspect);
        assert!(!tracker.attempt_due(lagged));
        assert!(tracker.attempt_due(lagged + FLUSH_INTERVAL));
    }

    #[test]
    fn lost_output_is_not_papered_over_by_a_contiguous_chunk() {
        let start = Instant::now();
        let mut tracker = live(at(1, 5), start);
        assert_eq!(tracker.chunk(at(1, 6), start), ChunkAction::Apply);
        // The webview buffer overflowed: chunk 6 was accepted and then thrown away.
        tracker.lost(start);
        // Chunk 7 follows 6 in sequence, but painting it would skip what was dropped.
        assert_eq!(tracker.chunk(at(1, 7), start), ChunkAction::Drop);
        assert!(!tracker.grid(at(1, 7), start));
        assert_eq!(tracker.sync, SyncState::Lost);
        assert!(tracker.attempt_due(start + RESYNC_RETRY_START));
    }

    #[test]
    fn captures_are_spaced_even_when_every_one_succeeds() {
        let start = Instant::now();
        let mut tracker = live(at(1, 5), start);
        // Sync is lost again right after a repaint (the pane is still repainting).
        let again = start + Duration::from_millis(10);
        assert_eq!(tracker.chunk(at(1, 9), again), ChunkAction::Resync);
        assert!(!tracker.attempt_due(again));
        assert!(tracker.attempt_due(start + RESYNC_RETRY_START));
    }

    #[test]
    fn a_rewatch_answer_is_a_cursor_a_refusal_or_no_answer() {
        let answered = Ok(json!({ "cols": 80, "rows": 24, "generation": 7, "sequence": 11 }));
        assert_eq!(classify_rewatch(&answered), Rewatch::Cursor(at(7, 11)));

        let refused: anyhow::Result<Value> = Err(RpcError::internal("no such window").into());
        assert_eq!(classify_rewatch(&refused), Rewatch::Refused);

        let timed_out: anyhow::Result<Value> =
            Err(anyhow::anyhow!("request 'agent.watch_bytes' timed out"));
        assert_eq!(classify_rewatch(&timed_out), Rewatch::Unreachable);
        // A reply without a cursor proves nothing about the stream.
        assert_eq!(classify_rewatch(&Ok(Value::Null)), Rewatch::Unreachable);
    }

    #[test]
    fn a_capture_without_a_stream_cursor_asks_for_the_watch_to_be_reasserted() {
        // The daemon answers a capture for a window it holds no byte watch on with null cursor
        // fields. That is what a watch lost in a reconnect looks like from here.
        let unwatched = json!({
            "stable": true,
            "content": "prompt",
            "alternate": false,
            "cols": 80,
            "rows": 24,
            "cursor": { "col": 0, "row": 0 },
            "generation": null,
            "sequence": null,
        });
        assert!(matches!(
            resync_step(Some(&unwatched), false),
            ResyncStep::Rewatch
        ));
        // So is a capture the daemon refuses outright.
        assert!(matches!(resync_step(None, true), ResyncStep::Rewatch));
        // No answer at all only means: try again later.
        assert!(matches!(resync_step(None, false), ResyncStep::Retry));
        // A watched window whose size is not known yet cannot be painted, and is not unwatched.
        let sizeless = json!({
            "stable": true,
            "content": "prompt",
            "alternate": false,
            "cols": null,
            "rows": null,
            "generation": 2,
            "sequence": 3,
        });
        assert!(matches!(
            resync_step(Some(&sizeless), false),
            ResyncStep::Retry
        ));
        match resync_step(Some(&capture_value(false, 9)), false) {
            ResyncStep::Paint(parsed) => assert_eq!(parsed.cursor, at(1, 9)),
            other => panic!("expected a repaint, got {other:?}"),
        }
    }

    #[test]
    fn a_refused_stream_closes_at_once_after_a_close_notice_and_otherwise_after_a_few() {
        assert!(refusal_closes(true, 1));
        assert!(!refusal_closes(false, 1));
        assert!(!refusal_closes(false, 2));
        assert!(refusal_closes(false, 3));
    }

    #[test]
    fn an_idle_window_is_probed_rarely_and_a_disrupted_one_at_once() {
        let start = Instant::now();
        let mut probe = IdleProbe::new(start);
        assert_eq!(probe.due, start + IDLE_PROBE_START);

        // Silence: each unanswered-for interval is longer than the last, up to the cap.
        let mut now = start;
        let mut waits = Vec::new();
        for _ in 0..6 {
            now = probe.due;
            probe.started();
            probe.answered(now);
            waits.push(probe.due.duration_since(now).as_secs());
        }
        assert_eq!(waits, [10, 20, 40, 60, 60, 60]);
        assert_eq!(IDLE_PROBE_MAX.as_secs(), 60);

        // Output proves the stream alive and restarts the schedule.
        probe.heard(now);
        assert_eq!(probe.due, now + IDLE_PROBE_START);

        // A reported disruption is checked at once, and output arriving first does not defer it.
        probe.verify(now);
        probe.heard(now + Duration::from_millis(5));
        assert_eq!(probe.due, now);
        probe.started();
        probe.answered(now + Duration::from_millis(50));
        assert!(probe.due > now + Duration::from_secs(1));
    }

    #[test]
    fn a_probe_only_forces_a_repaint_when_the_daemon_is_somewhere_else() {
        // An idle agent: same cursor, nothing to do, nothing repainted.
        assert!(!probe_needs_resync(at(3, 10), at(3, 10), false));
        // Output this pane never received.
        assert!(probe_needs_resync(at(3, 10), at(3, 14), false));
        // A stream the daemon started over (generations restart with the daemon, so the same
        // number with an earlier sequence is a different stream too).
        assert!(probe_needs_resync(at(3, 10), at(4, 0), false));
        assert!(probe_needs_resync(at(3, 10), at(3, 2), false));
        // Anything applied since the probe was sent shows the stream reaches this pane; the
        // difference is just output that crossed the probe on the wire.
        assert!(!probe_needs_resync(at(3, 12), at(3, 11), true));
    }

    #[test]
    fn panes_reconfirm_their_streams_when_the_daemon_comes_back() {
        let connected = |uptime_secs| ConnectionMark {
            connected: true,
            uptime_secs: Some(uptime_secs),
        };
        let down = ConnectionMark {
            connected: false,
            uptime_secs: None,
        };
        let mut watch = ConnectionWatch::default();
        // Starting up is not a disruption: nothing was watched before.
        assert!(!watch.observe(down));
        assert!(!watch.observe(connected(4)));
        assert!(!watch.observe(connected(6)));

        // Unreachable for a while, then back.
        assert!(!watch.observe(down));
        assert!(watch.observe(connected(8)));
        assert!(!watch.observe(connected(10)));

        // A different daemon process answered between two polls: its uptime went backwards.
        assert!(watch.observe(connected(1)));
        assert!(!watch.observe(connected(3)));
    }

    /// The watch loop itself, driven against a scripted daemon on a real socket and a channel
    /// that records what the webview would receive. The daemon transport in these tests is a
    /// Unix socket; on Windows it is a named pipe and the loop is the same code.
    #[cfg(unix)]
    mod stream {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use repomon_core::client::DaemonClient;
        use repomon_core::protocol::{Request, Response, RpcError, read_frame, write_message};
        use serde_json::{Value, json};
        use tauri::ipc::{Channel, InvokeResponseBody};
        use tokio::net::UnixListener;
        use tokio::sync::{broadcast, oneshot};
        use tokio::task::JoinHandle;

        use super::super::{
            ByteChunk, CHANNEL_BYTES, CHANNEL_GRID, CHANNEL_STATE, PROBE_GRACE, RouteFrame,
            STALL_NOTICE_AFTER, StreamClosed, StreamCursor, Watch, run_watch,
        };

        type Script = Arc<dyn Fn(&Request) -> Result<Value, RpcError> + Send + Sync>;

        /// A daemon that answers every request from a script and remembers what it was asked.
        struct FakeDaemon {
            _dir: tempfile::TempDir,
            client: DaemonClient,
            asked: Arc<Mutex<Vec<String>>>,
        }

        impl FakeDaemon {
            async fn start(script: Script) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let socket = dir.path().join("daemon.sock");
                let listener = UnixListener::bind(&socket).unwrap();
                let asked = Arc::new(Mutex::new(Vec::new()));
                let seen = asked.clone();
                tokio::spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (mut read, mut write) = stream.into_split();
                    while let Ok(Some(frame)) = read_frame(&mut read).await {
                        let request: Request = serde_json::from_slice(&frame).unwrap();
                        seen.lock().unwrap().push(request.method.clone());
                        let response = match script(&request) {
                            Ok(value) => Response::ok(request.id, value),
                            Err(error) => Response::err(request.id, error),
                        };
                        if write_message(&mut write, &response).await.is_err() {
                            break;
                        }
                    }
                });
                let client = DaemonClient::connect(&socket).await.unwrap();
                Self {
                    _dir: dir,
                    client,
                    asked,
                }
            }

            fn asked(&self, method: &str) -> usize {
                let asked = self.asked.lock().unwrap();
                asked.iter().filter(|seen| *seen == method).count()
            }
        }

        fn capture(generation: u64, sequence: u64, content: &str) -> Value {
            json!({
                "stable": true,
                "content": content,
                "alternate": false,
                "cols": 80,
                "rows": 24,
                "cursor": { "col": 0, "row": 0 },
                "generation": generation,
                "sequence": sequence,
            })
        }

        fn cursor_reply(generation: u64, sequence: u64) -> Value {
            json!({ "cols": 80, "rows": 24, "generation": generation, "sequence": sequence })
        }

        fn chunk(generation: u64, sequence: u64, text: &str) -> Arc<RouteFrame> {
            Arc::new(RouteFrame::Chunk(ByteChunk {
                cursor: StreamCursor {
                    generation,
                    sequence,
                },
                bytes: text.as_bytes().to_vec(),
            }))
        }

        /// One frame as the webview would decode it. A repaint is named by the screen it carries.
        fn describe(frame: &[u8]) -> String {
            match frame[0] {
                CHANNEL_BYTES => {
                    let text = String::from_utf8_lossy(&frame[1..]).into_owned();
                    match text.find("screen-") {
                        Some(at) if text.contains("\x1b[2J") => {
                            let screen = &text[at..];
                            let end = screen.find('\x1b').unwrap_or(screen.len());
                            format!("repaint:{}", &screen[..end])
                        }
                        _ => format!("bytes:{text}"),
                    }
                }
                CHANNEL_GRID => format!(
                    "grid:{}x{}",
                    u16::from_be_bytes([frame[1], frame[2]]),
                    u16::from_be_bytes([frame[3], frame[4]])
                ),
                CHANNEL_STATE => match frame[1] {
                    0 => "live".into(),
                    1 => "stalled".into(),
                    2 => "closed".into(),
                    other => format!("state:{other}"),
                },
                other => format!("unknown:{other}"),
            }
        }

        /// A watch running against a fake daemon, with the handles a test drives it through.
        struct Running {
            frames: Arc<Mutex<Vec<Vec<u8>>>>,
            route: broadcast::Sender<Arc<RouteFrame>>,
            cancel: oneshot::Sender<oneshot::Sender<()>>,
            painted: Option<oneshot::Receiver<()>>,
            task: JoinHandle<Option<oneshot::Sender<()>>>,
        }

        impl Running {
            /// Start watching at `generation`/`sequence`, with `queued` already waiting in the
            /// route the way output produced during the first capture would be.
            fn start(
                daemon: &FakeDaemon,
                generation: u64,
                sequence: u64,
                queued: Vec<Arc<RouteFrame>>,
            ) -> Self {
                let frames = Arc::new(Mutex::new(Vec::new()));
                let sink = frames.clone();
                let channel = Channel::new(move |body| {
                    if let InvokeResponseBody::Raw(bytes) = body {
                        sink.lock().unwrap().push(bytes);
                    }
                    Ok(())
                });
                let (route, route_rx) = broadcast::channel(512);
                for frame in queued {
                    route.send(frame).unwrap();
                }
                let (cancel, cancel_rx) = oneshot::channel();
                let (painted_tx, painted) = oneshot::channel();
                let watch = Watch {
                    client: daemon.client.clone(),
                    channel,
                    lane_id: 7,
                    window: "lane-7".into(),
                    cursor: StreamCursor {
                        generation,
                        sequence,
                    },
                };
                let task = tokio::spawn(run_watch(watch, route_rx, cancel_rx, painted_tx));
                Self {
                    frames,
                    route,
                    cancel,
                    painted: Some(painted),
                    task,
                }
            }

            fn seen(&self) -> Vec<String> {
                let frames = self.frames.lock().unwrap();
                frames.iter().map(|frame| describe(frame)).collect()
            }

            async fn first_paint(&mut self) {
                let painted = self.painted.take().expect("awaited once");
                tokio::time::timeout(Duration::from_secs(30), painted)
                    .await
                    .expect("the first repaint lands")
                    .expect("the watch is still running");
            }
        }

        /// Poll for a condition. Generous, because these tests share a machine with compilers.
        async fn until(what: &str, check: impl Fn() -> bool) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !check() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        #[tokio::test]
        async fn a_watch_outlives_failing_captures_and_says_when_it_is_stalled() {
            // The daemon cannot serve a capture for a while: longer than the old 2.5 s deadline
            // would have been if scaled, and long enough here for the stalled notice.
            let healthy_from =
                std::time::Instant::now() + STALL_NOTICE_AFTER + Duration::from_millis(200);
            let daemon =
                FakeDaemon::start(Arc::new(move |request| match request.method.as_str() {
                    "agent.capture" if std::time::Instant::now() < healthy_from => {
                        Err(RpcError::internal("tmux is not answering"))
                    }
                    "agent.capture" => Ok(capture(1, 4, "screen-a")),
                    "agent.watch_bytes" => Ok(cursor_reply(1, 4)),
                    _ => Ok(Value::Null),
                }))
                .await;
            let mut watch = Running::start(&daemon, 1, 4, Vec::new());

            watch.first_paint().await;
            until("the live notice", || watch.seen().len() == 4).await;
            // Told it was waiting, then painted, then told it is current again. The watch never
            // ended and nobody had to reopen it.
            assert_eq!(
                watch.seen(),
                ["stalled", "grid:80x24", "repaint:screen-a", "live"]
            );
            assert!(daemon.asked("agent.capture") > 3);
            assert!(!watch.task.is_finished());

            // It is an ordinary live stream from here.
            watch.route.send(chunk(1, 5, "hello")).unwrap();
            until("the next chunk", || watch.seen().len() == 5).await;
            assert_eq!(watch.seen()[4], "bytes:hello");

            // Unwatching ends it and hands back the acknowledgement to answer.
            let (ack, _acked) = oneshot::channel();
            watch.cancel.send(ack).unwrap();
            assert!(watch.task.await.unwrap().is_some());
        }

        #[tokio::test]
        async fn output_is_coalesced_and_a_closed_stream_is_announced() {
            let daemon = FakeDaemon::start(Arc::new(|request| match request.method.as_str() {
                "agent.capture" => Ok(capture(1, 4, "screen-a")),
                _ => Ok(Value::Null),
            }))
            .await;
            // A burst produced while the first capture was in flight: two chunks the capture
            // already shows, then two hundred it does not.
            let mut queued = vec![chunk(1, 3, "old"), chunk(1, 4, "old")];
            let mut expected = String::new();
            for index in 0..200u64 {
                let text = format!("<{index}>");
                expected.push_str(&text);
                queued.push(chunk(1, 5 + index, &text));
            }
            let mut watch = Running::start(&daemon, 1, 2, queued);

            watch.first_paint().await;
            let output = |seen: &[String]| -> String {
                seen.iter()
                    .filter_map(|frame| frame.strip_prefix("bytes:"))
                    .collect()
            };
            until("the burst", || output(&watch.seen()) == expected).await;
            let seen = watch.seen();
            // A prompt repaint is never reported as stalled.
            assert_eq!(&seen[..2], ["grid:80x24", "repaint:screen-a"]);
            // Every chunk used to be its own message. A burst is now a handful.
            let messages = seen.len() - 2;
            assert!(messages <= 20, "200 chunks became {messages} messages");

            // A quiet pane still paints a lone chunk (a keystroke echo) by itself.
            tokio::time::sleep(Duration::from_millis(60)).await;
            let before = watch.seen().len();
            watch.route.send(chunk(1, 205, "x")).unwrap();
            until("the echo", || watch.seen().len() == before + 1).await;
            assert_eq!(watch.seen()[before], "bytes:x");

            // The daemon reports the stream closed: the pane is told before the watch ends.
            watch
                .route
                .send(Arc::new(RouteFrame::Closed(StreamClosed { generation: 1 })))
                .unwrap();
            assert!((&mut watch.task).await.unwrap().is_none());
            assert_eq!(watch.seen().last().map(String::as_str), Some("closed"));
        }

        #[tokio::test]
        async fn a_stream_reopened_under_a_new_generation_is_repainted_and_followed() {
            let generation = Arc::new(AtomicU64::new(1));
            let current = generation.clone();
            let daemon = FakeDaemon::start(Arc::new(move |request| {
                let generation = current.load(Ordering::SeqCst);
                match request.method.as_str() {
                    "agent.capture" => Ok(capture(generation, 3, &format!("screen-g{generation}"))),
                    "agent.watch_bytes" => Ok(cursor_reply(generation, 3)),
                    _ => Ok(Value::Null),
                }
            }))
            .await;
            let mut watch = Running::start(&daemon, 1, 3, Vec::new());
            watch.first_paint().await;

            // The daemon reopened the window's stream. The first chunk of the new generation
            // cannot be applied, but it is not an error either.
            generation.store(2, Ordering::SeqCst);
            watch.route.send(chunk(2, 1, "skipped")).unwrap();
            until("the second repaint", || watch.seen().len() == 4).await;
            assert_eq!(
                watch.seen(),
                [
                    "grid:80x24",
                    "repaint:screen-g1",
                    "grid:80x24",
                    "repaint:screen-g2"
                ]
            );

            // A late close notice for the replaced generation is checked, not obeyed, and the
            // new generation's output keeps flowing.
            watch
                .route
                .send(Arc::new(RouteFrame::Closed(StreamClosed { generation: 1 })))
                .unwrap();
            watch.route.send(chunk(2, 4, "next")).unwrap();
            until("the new stream's output", || watch.seen().len() == 5).await;
            assert_eq!(watch.seen()[4], "bytes:next");
            until("the check with the daemon", || {
                daemon.asked("agent.watch_bytes") == 1
            })
            .await;
            tokio::time::sleep(PROBE_GRACE + Duration::from_millis(200)).await;
            assert!(!watch.task.is_finished());
            assert_eq!(watch.seen().len(), 5);
        }

        #[tokio::test]
        async fn a_watch_confirms_itself_and_repaints_only_if_it_missed_output() {
            let position = Arc::new(AtomicU64::new(4));
            let current = position.clone();
            let daemon = FakeDaemon::start(Arc::new(move |request| {
                let sequence = current.load(Ordering::SeqCst);
                match request.method.as_str() {
                    "agent.capture" => Ok(capture(1, sequence, &format!("screen-{sequence}"))),
                    "agent.watch_bytes" => Ok(cursor_reply(1, sequence)),
                    _ => Ok(Value::Null),
                }
            }))
            .await;
            let mut watch = Running::start(&daemon, 1, 4, Vec::new());
            watch.first_paint().await;
            assert_eq!(daemon.asked("agent.capture"), 1);

            // The connection came back and the agent was simply idle: one cheap call, the same
            // cursor, and nothing is repainted.
            watch.route.send(Arc::new(RouteFrame::Verify)).unwrap();
            until("the first check", || daemon.asked("agent.watch_bytes") == 1).await;
            tokio::time::sleep(PROBE_GRACE + Duration::from_millis(200)).await;
            assert_eq!(daemon.asked("agent.capture"), 1);
            assert_eq!(watch.seen(), ["grid:80x24", "repaint:screen-4"]);

            // This time the daemon is five chunks further and none of them reached the pane:
            // its watch was lost. The re-issued watch restores it, and the pane repaints.
            position.store(9, Ordering::SeqCst);
            watch.route.send(Arc::new(RouteFrame::Verify)).unwrap();
            until("the repaint", || watch.seen().len() == 4).await;
            assert_eq!(&watch.seen()[2..], ["grid:80x24", "repaint:screen-9"]);
            assert_eq!(daemon.asked("agent.watch_bytes"), 2);

            // And it continues from the repaint's cursor.
            watch.route.send(chunk(1, 10, "resumed")).unwrap();
            until("the resumed output", || watch.seen().len() == 5).await;
            assert_eq!(watch.seen()[4], "bytes:resumed");
        }

        #[tokio::test]
        async fn a_window_the_daemon_will_not_reopen_ends_as_closed_without_a_notice() {
            let gone = Arc::new(AtomicBool::new(false));
            let is_gone = gone.clone();
            let daemon = FakeDaemon::start(Arc::new(move |request| {
                let gone = is_gone.load(Ordering::SeqCst);
                match request.method.as_str() {
                    "agent.capture" | "agent.watch_bytes" if gone => {
                        Err(RpcError::internal("can't find window: lane-7"))
                    }
                    "agent.capture" => Ok(capture(1, 4, "screen-a")),
                    "agent.watch_bytes" => Ok(cursor_reply(1, 4)),
                    _ => Ok(Value::Null),
                }
            }))
            .await;
            let mut watch = Running::start(&daemon, 1, 4, Vec::new());
            watch.first_paint().await;

            // The window died and its close notice was lost to lag. The next check finds a
            // daemon that refuses to reopen the stream, repeatedly.
            gone.store(true, Ordering::SeqCst);
            watch.route.send(Arc::new(RouteFrame::Verify)).unwrap();
            assert!((&mut watch.task).await.unwrap().is_none());
            assert_eq!(watch.seen().last().map(String::as_str), Some("closed"));
            assert_eq!(daemon.asked("agent.watch_bytes"), 3);
        }

        #[tokio::test]
        async fn natural_watch_exit_never_tears_down_newer_generation_and_prunes_idle_locks() {
            let off_calls = Arc::new(AtomicU64::new(0));
            let off_seen = off_calls.clone();
            let daemon = FakeDaemon::start(Arc::new(move |request| {
                if request.method == "agent.watch_bytes"
                    && request
                        .params
                        .as_ref()
                        .and_then(|p| p.get("on"))
                        .and_then(Value::as_bool)
                        == Some(false)
                {
                    off_seen.fetch_add(1, Ordering::SeqCst);
                }
                Ok(Value::Null)
            }))
            .await;

            let window = "lane-7";
            let watch_locks: Arc<
                Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
            > = Arc::new(Mutex::new(std::collections::HashMap::new()));
            let watches: super::super::TerminalWatches =
                Arc::new(Mutex::new(std::collections::HashMap::new()));
            let routes: super::super::TerminalRoutes =
                Arc::new(Mutex::new(std::collections::HashMap::new()));

            let lock_for_gen1 = {
                let mut locks = watch_locks.lock().unwrap();
                locks
                    .entry(window.to_string())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                    .clone()
            };

            // Hold `window_lock` as `term_watch` for gen 2 does while replacing gen 1:
            // gen 1's natural exit must wait for the lock instead of reading `watches` mid-swap.
            let guard = lock_for_gen1.lock().await;
            let gen1_task = tokio::spawn({
                let client = daemon.client.clone();
                let lock_for_gen1 = lock_for_gen1.clone();
                let watch_locks = watch_locks.clone();
                let watches = watches.clone();
                let routes = routes.clone();
                async move {
                    super::super::finish_watch_generation(
                        &client,
                        &lock_for_gen1,
                        &watch_locks,
                        &watches,
                        &routes,
                        7,
                        window,
                        1,
                        None,
                    )
                    .await;
                }
            });

            // Yield to let gen 1 reach `finish_watch_generation` while `guard` is held.
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(
                off_calls.load(Ordering::SeqCst),
                0,
                "gen 1 natural exit must wait on window_lock before running teardown"
            );

            // Gen 2 installs its route and watch handle, then releases `guard`.
            let (route_tx2, _) = broadcast::channel(8);
            routes
                .lock()
                .unwrap()
                .insert(window.to_string(), (2, route_tx2));
            let (cancel_tx2, _cancel_rx2) = oneshot::channel();
            watches
                .lock()
                .unwrap()
                .insert(window.to_string(), (2, cancel_tx2));
            drop(guard);
            drop(lock_for_gen1);

            gen1_task.await.unwrap();

            assert_eq!(
                off_calls.load(Ordering::SeqCst),
                0,
                "gen 1 teardown must not send on:false when gen 2 owns the window"
            );
            assert!(
                routes
                    .lock()
                    .unwrap()
                    .get(window)
                    .is_some_and(|(g, _)| *g == 2),
                "gen 1 teardown must not remove gen 2 route"
            );
            assert!(
                watches
                    .lock()
                    .unwrap()
                    .get(window)
                    .is_some_and(|(g, _)| *g == 2),
                "gen 1 teardown must not remove gen 2 watch"
            );

            // Now gen 2 finishes naturally and releases its lock clone; the idle lock must be pruned.
            let lock_for_gen2 = watch_locks.lock().unwrap().get(window).unwrap().clone();
            super::super::finish_watch_generation(
                &daemon.client,
                &lock_for_gen2,
                &watch_locks,
                &watches,
                &routes,
                7,
                window,
                2,
                None,
            )
            .await;
            drop(lock_for_gen2);
            super::super::prune_idle_watch_lock(&watch_locks, &watches, window);

            assert_eq!(off_calls.load(Ordering::SeqCst), 1);
            assert!(routes.lock().unwrap().is_empty());
            assert!(watches.lock().unwrap().is_empty());
            assert!(
                watch_locks.lock().unwrap().is_empty(),
                "idle watch lock must be pruned after gen 2 finishes"
            );
        }
    }
}
