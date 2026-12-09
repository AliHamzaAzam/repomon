//! Multiplexes daemon responses by request ID and broadcasts subscription events to listeners.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::protocol::{Notification, Request, Response, read_frame, write_frame};
use crate::transport::{self, Endpoint, IpcStream};

/// Keepalive cadence. Must stay comfortably under the daemon's 120s idle-connection reaper so an
/// otherwise-silent client (e.g. the MCP bridge, which mostly just receives events) is never reaped.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);

/// Per-RPC ceiling. A timeout means the daemon stopped responding mid-call.
const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a failed reconnect answers for the callers behind it. They queue on one lock, so
/// without this ten calls against a busy endpoint wait out ten connect attempts in a row.
const RECONNECT_FAILURE_TTL: Duration = Duration::from_secs(1);

/// Why a call ended without a response. It travels inside the `anyhow::Error` that
/// [`DaemonClient::call`] returns, so a caller that must tell a slow daemon from a missing one
/// can `downcast_ref` instead of reading the message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallFailure {
    /// The request was sent and no answer came within the client's ceiling. The connection is
    /// still up as far as the transport can tell: the daemon is busy or wedged, not gone.
    #[error("request '{method}' timed out")]
    TimedOut { method: String },
    /// The connection closed under the call and a fresh one did not carry it either.
    #[error("daemon connection closed")]
    Disconnected,
}

type Pending = Mutex<HashMap<u64, oneshot::Sender<Response>>>;

/// A connected daemon client. Cheap to clone; all clones share one connection that reconnects
/// transparently underneath them.
#[derive(Clone)]
pub struct DaemonClient {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    pending: Pending,
    next_id: AtomicU64,
    events_tx: broadcast::Sender<Notification>,
    /// Outbound frame channel for the *current* connection; swapped on every (re)connect.
    out_tx: Mutex<mpsc::Sender<Vec<u8>>>,
    /// Cleared by the reader task the moment the socket closes, so `call` knows to reconnect.
    connected: AtomicBool,
    /// Serializes reconnects so a burst of concurrent calls opens exactly one new socket.
    reconnecting: tokio::sync::Mutex<()>,
    /// Params of the last `client.identify`, if any. `reconnect` replays it before anything
    /// else: the daemon keeps a connection's role per connection, and a bridge that came back
    /// unidentified would otherwise be judged as a plain local client.
    identify_params: Mutex<Option<Value>>,
    /// Params of the last successful `subscribe` call, if any. `reconnect` replays it on the new
    /// connection - the daemon only forwards events to connections that asked for them.
    subscribe_params: Mutex<Option<Option<Value>>>,
    /// Active `agent.watch_bytes` params keyed by window. Watches are per connection and die with
    /// the socket, so reconnect replays every open desktop tile. The TUI normally keeps one entry;
    /// the desktop mission-control layouts keep several.
    active_watches: Mutex<HashMap<String, Value>>,
    active_transcript_watches: Mutex<HashMap<String, Value>>,
    /// Bumped every time `spawn_io` starts a new connection. A reader task captures its own
    /// epoch at spawn and only runs disconnect cleanup if it's still current, so a stale reader
    /// from a superseded connection can't clobber a healthy reconnect.
    epoch: AtomicU64,
    /// The last reconnect that failed: when, and the error to repeat (see
    /// [`RECONNECT_FAILURE_TTL`]). Cleared by the next one that succeeds.
    reconnect_failure: Mutex<Option<(Instant, std::io::ErrorKind, String)>>,
    /// Set by [`DaemonClient::shutdown`]. A closed client never reconnects.
    closed: AtomicBool,
    /// Reader, writer and keepalive tasks still running, so `shutdown` can end them. Each holds
    /// this `Inner`, which is why dropping every `DaemonClient` alone closes nothing.
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
}

impl DaemonClient {
    /// Connect to the daemon socket and start the reader/writer + keepalive tasks.
    pub async fn connect(path: &Path) -> Result<Self> {
        Self::connect_inner(path, Some(KEEPALIVE_INTERVAL)).await
    }

    async fn connect_inner(path: &Path, keepalive: Option<Duration>) -> Result<Self> {
        let stream = transport::connect(&Endpoint::from_path(path))
            .await
            .with_context(|| format!("connecting to daemon at {}", path.display()))?;

        let (events_tx, _rx) = broadcast::channel(2048);
        // Placeholder sender, immediately replaced by `spawn_io`.
        let (placeholder, _) = mpsc::channel(1);
        let inner = Arc::new(Inner {
            path: path.to_path_buf(),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            events_tx,
            out_tx: Mutex::new(placeholder),
            connected: AtomicBool::new(false),
            reconnecting: tokio::sync::Mutex::new(()),
            identify_params: Mutex::new(None),
            subscribe_params: Mutex::new(None),
            active_watches: Mutex::new(HashMap::new()),
            active_transcript_watches: Mutex::new(HashMap::new()),
            epoch: AtomicU64::new(0),
            reconnect_failure: Mutex::new(None),
            closed: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
        });
        inner.spawn_io(stream);

        if let Some(interval) = keepalive {
            let task = tokio::spawn(keepalive_loop(Arc::downgrade(&inner), interval));
            inner.tasks.lock().unwrap().push(task.abort_handle());
        }

        Ok(DaemonClient { inner })
    }

    /// Which connection this client is on: 1 after the first connect, one more after every
    /// reconnect. Per-connection state on the daemon (subscriptions, watches, viewport claims)
    /// started over whenever this changes.
    pub fn connection_epoch(&self) -> u64 {
        self.inner.epoch.load(Ordering::SeqCst)
    }

    /// Closes the connection and ends this client's background tasks, for every clone.
    ///
    /// Dropping the handle is not enough: the reader task owns the shared state, and the
    /// keepalive keeps the daemon from reaping an idle socket, so a client that is merely
    /// dropped stays connected for as long as the daemon runs. Call this on a client that is
    /// being discarded while the daemon lives on. Calls made afterwards fail as disconnected.
    pub fn shutdown(&self) {
        self.inner.shutdown();
    }

    /// Call a method and return the raw result value. Reconnects once if the connection was reaped.
    pub async fn call(&self, method: &str, params: Option<Value>) -> Result<Value> {
        self.call_within(method, params, CALL_TIMEOUT).await
    }

    async fn call_within(
        &self,
        method: &str,
        params: Option<Value>,
        limit: Duration,
    ) -> Result<Value> {
        self.inner.call_within(method, params, limit).await
    }

    /// Tell the daemon what this connection is (`client.identify`) and return its answer. The
    /// params are kept and replayed first on every reconnect, so the role outlives the socket.
    pub async fn identify(&self, params: Value) -> Result<Value> {
        *self.inner.identify_params.lock().unwrap() = Some(params.clone());
        self.call("client.identify", Some(params)).await
    }

    /// Call a method and deserialize the result.
    pub async fn call_typed<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<T> {
        let value = self.call(method, params).await?;
        serde_json::from_value(value).map_err(|e| anyhow!("decoding {method} result: {e}"))
    }

    /// Subscribe to the daemon's event stream (after sending a `subscribe` request). The
    /// subscription survives reconnects: a new reader task feeds the same broadcast channel.
    pub fn subscribe(&self) -> broadcast::Receiver<Notification> {
        self.inner.events_tx.subscribe()
    }
}

impl Inner {
    /// One request and its response. Reconnects once if the connection was reaped.
    async fn call_within(
        self: &Arc<Self>,
        method: &str,
        params: Option<Value>,
        limit: Duration,
    ) -> Result<Value> {
        // Two attempts: the second runs only after a reconnect, so a reaped connection heals
        // instead of failing the caller.
        for _attempt in 0..2 {
            if self.closed.load(Ordering::SeqCst) {
                break;
            }
            if !self.connected.load(Ordering::SeqCst) {
                self.reconnect().await?;
            }

            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            self.pending.lock().unwrap().insert(id, tx);

            let req = Request::new(id, method, params.clone());
            let bytes = serde_json::to_vec(&req)?;

            // Clone the sender out of the lock so we never hold a sync mutex across `.await`.
            let out = self.out_tx.lock().unwrap().clone();
            if out.send(bytes).await.is_err() {
                self.pending.lock().unwrap().remove(&id);
                self.connected.store(false, Ordering::SeqCst);
                continue; // attempt == 1 falls through to the error below
            }

            match tokio::time::timeout(limit, rx).await {
                Ok(Ok(resp)) => {
                    if let Some(err) = resp.error {
                        return Err(err.into());
                    }
                    if method == "subscribe" {
                        *self.subscribe_params.lock().unwrap() = Some(params.clone());
                    }
                    if matches!(method, "agent.watch_bytes" | "agent.transcript_watch") {
                        // Track the live watch so `reconnect` can re-assert it. `on:true` records
                        // the params; `on:false` (the stop path) clears them.
                        let on = params
                            .as_ref()
                            .and_then(|p| p.get("on"))
                            .and_then(Value::as_bool)
                            .unwrap_or(method == "agent.transcript_watch");
                        if let Some(params) = params.as_ref() {
                            let mut watches = if method == "agent.transcript_watch" {
                                self.active_transcript_watches.lock().unwrap()
                            } else {
                                self.active_watches.lock().unwrap()
                            };
                            let lane_id = params.get("lane_id").and_then(Value::as_i64);
                            if on {
                                watches.insert(watch_key(params), params.clone());
                            } else if let Some(window) =
                                params.get("window").and_then(Value::as_str)
                            {
                                watches.remove(window);
                            } else if let Some(lane_id) = lane_id {
                                watches.retain(|_, value| {
                                    value.get("lane_id").and_then(Value::as_i64) != Some(lane_id)
                                });
                            }
                        }
                    }
                    return Ok(resp.result.unwrap_or(Value::Null));
                }
                // Sender dropped: the reader cleared pending because the socket closed.
                Ok(Err(_)) => {
                    self.connected.store(false, Ordering::SeqCst);
                    continue;
                }
                Err(_) => {
                    self.pending.lock().unwrap().remove(&id);
                    tracing::warn!("RPC {method} timed out after {limit:?}");
                    return Err(CallFailure::TimedOut {
                        method: method.to_string(),
                    }
                    .into());
                }
            }
        }
        Err(CallFailure::Disconnected.into())
    }

    /// Spawn the reader + writer tasks for `stream`, install its outbound channel, and mark the
    /// connection live. Reused for the initial connect and tests.
    fn spawn_io(self: &Arc<Self>, stream: IpcStream) {
        let io = self.spawn_io_unpublished(stream);
        let _ = io.publish(self);
    }

    /// Spawn the reader + writer tasks for `stream` without yet exposing `out_tx`, registering
    /// their handles in `tasks`, or marking `connected = true`. Dropping the returned guard without
    /// calling [`UnpublishedIo::publish`] aborts both tasks immediately so a failed handshake
    /// never leaks an open socket or background tasks.
    fn spawn_io_unpublished(self: &Arc<Self>, stream: IpcStream) -> UnpublishedIo {
        let (mut rd, mut wr) = tokio::io::split(stream);
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(128);
        // Each (re)connect bumps the epoch; the reader task below captures it so it can tell
        // whether it's still the current connection by the time its loop exits.
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;

        let writer = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if write_frame(&mut wr, &frame).await.is_err() {
                    break;
                }
            }
        });

        // Reader: demuxes responses and events; on close, marks disconnected and fails in-flight
        // calls so they retry/reconnect instead of hanging to the timeout.
        let inner = self.clone();
        let reader = tokio::spawn(async move {
            while let Ok(Some(frame)) = read_frame(&mut rd).await {
                // Parse once because frequent byte notifications carry large base64 payloads.
                let Ok(value) = serde_json::from_slice::<Value>(&frame) else {
                    continue;
                };
                if value.get("id").is_some_and(|id| !id.is_null()) {
                    if let Ok(resp) = serde_json::from_value::<Response>(value) {
                        if let Some(id) = resp.id {
                            if let Some(tx) = inner.pending.lock().unwrap().remove(&id) {
                                let _ = tx.send(resp);
                            }
                        }
                    }
                } else if let Ok(note) = serde_json::from_value::<Notification>(value) {
                    if note.method.starts_with("event.") {
                        let _ = inner.events_tx.send(note);
                    }
                }
            }
            // Only run disconnect cleanup if no reconnect has since installed a newer connection;
            // otherwise a stale reader from a superseded socket would mark a healthy one dead.
            if inner.epoch.load(Ordering::SeqCst) == epoch {
                let (closed_tx, _) = mpsc::channel(1);
                *inner.out_tx.lock().unwrap() = closed_tx;
                inner.connected.store(false, Ordering::SeqCst);
                inner.pending.lock().unwrap().clear();
            }
        });

        UnpublishedIo {
            out_tx,
            handles: [writer.abort_handle(), reader.abort_handle()],
            published: false,
        }
    }

    /// See [`DaemonClient::shutdown`]. Idempotent.
    fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
        // Ending both tasks drops both halves of the stream, which closes the socket. It also
        // releases their hold on this state, so it is freed once the last handle is gone.
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        // In-flight calls see their sender dropped and fail as disconnected instead of waiting
        // out the full timeout for a response that can no longer arrive.
        self.pending.lock().unwrap().clear();
    }

    /// Re-establish the connection. Serialized so concurrent callers open one socket; a no-op if
    /// another caller already reconnected.
    async fn reconnect(self: &Arc<Self>) -> Result<()> {
        let _guard = self.reconnecting.lock().await;
        if self.closed.load(Ordering::SeqCst) {
            return Err(CallFailure::Disconnected.into());
        }
        if self.connected.load(Ordering::SeqCst) {
            return Ok(());
        }
        let context = || format!("reconnecting to daemon at {}", self.path.display());
        // The attempt this caller queued behind just failed. Its answer still stands; another
        // connect right now would only make everyone behind this caller wait as well.
        let recent = self.reconnect_failure.lock().unwrap().clone();
        if let Some((at, kind, message)) = recent {
            if at.elapsed() < RECONNECT_FAILURE_TTL {
                return Err(std::io::Error::new(kind, message)).with_context(context);
            }
        }
        let stream = match transport::connect(&Endpoint::from_path(&self.path)).await {
            Ok(stream) => stream,
            Err(error) => {
                *self.reconnect_failure.lock().unwrap() =
                    Some((Instant::now(), error.kind(), error.to_string()));
                return Err(error).with_context(context);
            }
        };
        *self.reconnect_failure.lock().unwrap() = None;
        let io = self.spawn_io_unpublished(stream);

        // Complete `client.identify` BEFORE publishing `out_tx` and flipping `connected = true` so
        // concurrent callers cannot race ahead of identification and execute as `ConnRole::Local`.
        let identify = self.identify_params.lock().unwrap().clone();
        if let Some(params) = identify {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            self.pending.lock().unwrap().insert(id, tx);
            let req = Request::new(id, "client.identify", Some(params));
            let bytes = serde_json::to_vec(&req)?;
            if io.out_tx.send(bytes).await.is_err() {
                self.pending.lock().unwrap().remove(&id);
                return Err(CallFailure::Disconnected.into());
            }
            match tokio::time::timeout(CALL_TIMEOUT, rx).await {
                Ok(Ok(resp)) => {
                    if let Some(err) = resp.error {
                        return Err(err.into());
                    }
                }
                Ok(Err(_)) => return Err(CallFailure::Disconnected.into()),
                Err(_) => {
                    self.pending.lock().unwrap().remove(&id);
                    return Err(CallFailure::TimedOut {
                        method: "client.identify".into(),
                    }
                    .into());
                }
            }
        }
        let out = io.publish(self);
        if self.closed.load(Ordering::SeqCst) {
            return Err(CallFailure::Disconnected.into());
        }

        // Replay subscriptions directly on the new channel: calling self.call while holding the
        // reconnect lock could recursively reconnect and deadlock.
        let recorded = self.subscribe_params.lock().unwrap().clone();
        if let Some(params) = recorded {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let req = Request::new(id, "subscribe", params);
            if let Ok(bytes) = serde_json::to_vec(&req) {
                let _ = out.send(bytes).await;
            }
        }

        // Both watch types are per connection and must be restored after reconnecting.
        for (method, registry) in [
            ("agent.watch_bytes", &self.active_watches),
            ("agent.transcript_watch", &self.active_transcript_watches),
        ] {
            let watches: Vec<Value> = registry.lock().unwrap().values().cloned().collect();
            for params in watches {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let req = Request::new(id, method, Some(params));
                if let Ok(bytes) = serde_json::to_vec(&req) {
                    let _ = out.send(bytes).await;
                }
            }
        }
        Ok(())
    }
}

struct UnpublishedIo {
    out_tx: mpsc::Sender<Vec<u8>>,
    handles: [tokio::task::AbortHandle; 2],
    published: bool,
}

impl UnpublishedIo {
    fn publish(mut self, inner: &Inner) -> mpsc::Sender<Vec<u8>> {
        self.published = true;
        let mut tasks = inner.tasks.lock().unwrap();
        tasks.retain(|task| !task.is_finished());
        tasks.extend(self.handles.iter().cloned());
        drop(tasks);
        let out_tx = self.out_tx.clone();
        *inner.out_tx.lock().unwrap() = self.out_tx.clone();
        inner.connected.store(true, Ordering::SeqCst);
        // `shutdown` may have run between a reconnect's check and this connection going live.
        if inner.closed.load(Ordering::SeqCst) {
            inner.shutdown();
        }
        out_tx
    }
}

impl Drop for UnpublishedIo {
    fn drop(&mut self) {
        if !self.published {
            for h in &self.handles {
                h.abort();
            }
        }
    }
}

fn watch_key(params: &Value) -> String {
    params
        .get("window")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let lane = params.get("lane_id").and_then(Value::as_i64).unwrap_or(-1);
            format!("lane-{lane}")
        })
}

/// Keepalive: ping under the daemon's idle reaper so a quiet client is never dropped. Exits when
/// the last `DaemonClient` is dropped (the `Weak` stops upgrading).
async fn keepalive_loop(weak: Weak<Inner>, interval: Duration) {
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await; // consume the immediate first tick
    loop {
        tick.tick().await;
        let Some(inner) = weak.upgrade() else { return };
        // Result ignored: a failure just means the next real call (or tick) will reconnect.
        let _ = inner.call_within("ping", None, CALL_TIMEOUT).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::write_message;
    use std::sync::atomic::AtomicUsize;

    /// A keepalive client must ping an idle connection on its own, so the daemon never reaps it.
    #[tokio::test]
    async fn keepalive_pings_idle_connection() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&sock))
            .await
            .unwrap();

        let pings = Arc::new(AtomicUsize::new(0));
        let pings_srv = pings.clone();
        tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let (mut rd, mut wr) = tokio::io::split(stream);
            while let Ok(Some(frame)) = read_frame(&mut rd).await {
                if let Ok(req) = serde_json::from_slice::<Request>(&frame) {
                    if req.method == "ping" {
                        pings_srv.fetch_add(1, Ordering::SeqCst);
                    }
                    let _ = write_message(&mut wr, &Response::ok(req.id, Value::Null)).await;
                }
            }
        });

        // 80ms keepalive; stay idle for ~300ms -> at least a couple of pings with no `call`.
        let _client = DaemonClient::connect_inner(&sock, Some(Duration::from_millis(80)))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(320)).await;
        assert!(
            pings.load(Ordering::SeqCst) >= 2,
            "expected the keepalive to ping an idle connection, got {}",
            pings.load(Ordering::SeqCst)
        );
    }

    /// A caller deciding between "slow" and "gone" must not have to read message text.
    #[tokio::test]
    async fn an_unanswered_call_and_a_dropped_connection_fail_as_different_types() {
        let dir = tempfile::tempdir().unwrap();

        // A daemon that accepts the request and never answers it.
        let silent = dir.path().join("silent.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&silent))
            .await
            .unwrap();
        let held = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            let (mut rd, _wr) = tokio::io::split(stream);
            while let Ok(Some(_)) = read_frame(&mut rd).await {}
        });
        let client = DaemonClient::connect_inner(&silent, None).await.unwrap();
        let error = client
            .call_within("daemon.status", None, Duration::from_millis(150))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<CallFailure>(),
            Some(&CallFailure::TimedOut {
                method: "daemon.status".into()
            })
        );
        assert_eq!(error.to_string(), "request 'daemon.status' timed out");
        held.abort();

        // A daemon that hangs up on every connection, including the retry's fresh one.
        let closing = dir.path().join("closing.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&closing))
            .await
            .unwrap();
        let hangup = tokio::spawn(async move {
            loop {
                let stream = listener.accept().await.unwrap();
                let (mut rd, _wr) = tokio::io::split(stream);
                let _ = read_frame(&mut rd).await;
            }
        });
        let client = DaemonClient::connect_inner(&closing, None).await.unwrap();
        let error = client
            .call_within("daemon.status", None, Duration::from_secs(10))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<CallFailure>(),
            Some(&CallFailure::Disconnected)
        );
        assert_eq!(error.to_string(), "daemon connection closed");
        hangup.abort();
    }

    /// Answers every request with `null` until the peer hangs up, then reports the hang-up.
    async fn answer_until_eof(stream: IpcStream, hung_up: Option<oneshot::Sender<()>>) {
        let (mut rd, mut wr) = tokio::io::split(stream);
        while let Ok(Some(frame)) = read_frame(&mut rd).await {
            if let Ok(req) = serde_json::from_slice::<Request>(&frame) {
                let _ = write_message(&mut wr, &Response::ok(req.id, Value::Null)).await;
            }
        }
        if let Some(hung_up) = hung_up {
            let _ = hung_up.send(());
        }
    }

    /// Dropping a client leaves its reader and keepalive running, so a discarded client has to
    /// be shut down or it stays connected for as long as the daemon lives.
    #[tokio::test]
    async fn shutdown_closes_the_socket_ends_the_tasks_and_fails_later_calls() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&sock))
            .await
            .unwrap();
        let (hung_up_tx, hung_up_rx) = oneshot::channel();
        tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            answer_until_eof(stream, Some(hung_up_tx)).await;
        });

        let client = DaemonClient::connect_inner(&sock, Some(Duration::from_millis(50)))
            .await
            .unwrap();
        client.call("ping", None).await.unwrap();
        // A clone shares the connection, so shutting one down ends it for both.
        let clone = client.clone();
        let state = Arc::downgrade(&client.inner);

        client.shutdown();
        tokio::time::timeout(Duration::from_secs(5), hung_up_rx)
            .await
            .expect("the daemon side must see the connection close")
            .unwrap();
        assert!(client.inner.tasks.lock().unwrap().is_empty());

        let error = clone.call("ping", None).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<CallFailure>(),
            Some(&CallFailure::Disconnected),
            "a closed client must not reconnect behind the caller's back"
        );
        assert_eq!(client.connection_epoch(), 1);

        // With the tasks gone nothing but the handles holds the shared state any more.
        drop(client);
        drop(clone);
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.strong_count() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(state.strong_count(), 0, "the client state must be freed");
    }

    #[tokio::test]
    async fn the_connection_epoch_counts_each_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&sock))
            .await
            .unwrap();
        tokio::spawn(async move {
            // The first connection answers one request and hangs up; later ones stay.
            let first = listener.accept().await.unwrap();
            {
                let (mut rd, mut wr) = tokio::io::split(first);
                if let Ok(Some(frame)) = read_frame(&mut rd).await {
                    let req: Request = serde_json::from_slice(&frame).unwrap();
                    let _ = write_message(&mut wr, &Response::ok(req.id, Value::Null)).await;
                }
            }
            loop {
                let stream = listener.accept().await.unwrap();
                tokio::spawn(answer_until_eof(stream, None));
            }
        });

        let client = DaemonClient::connect_inner(&sock, None).await.unwrap();
        assert_eq!(client.connection_epoch(), 1);
        client.call("ping", None).await.unwrap();
        // Whether the hang-up is noticed before or during the next call, that call reconnects.
        client.call("ping", None).await.unwrap();
        assert_eq!(client.connection_epoch(), 2);
        client.call("ping", None).await.unwrap();
        assert_eq!(client.connection_epoch(), 2, "a healthy connection is kept");
    }

    #[tokio::test]
    async fn callers_behind_a_failed_reconnect_fail_fast_then_retry_for_real() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&sock))
            .await
            .unwrap();
        let first = tokio::spawn(async move {
            // Serve one connection, then take the endpoint away entirely.
            let stream = listener.accept().await.unwrap();
            let (mut rd, mut wr) = tokio::io::split(stream);
            if let Ok(Some(frame)) = read_frame(&mut rd).await {
                let req: Request = serde_json::from_slice(&frame).unwrap();
                let _ = write_message(&mut wr, &Response::ok(req.id, Value::Null)).await;
            }
        });
        let client = DaemonClient::connect_inner(&sock, None).await.unwrap();
        client.call("ping", None).await.unwrap();
        first.await.unwrap();
        let _ = std::fs::remove_file(&sock);

        // Nothing is listening: the reconnect fails and says why.
        let failed = client.call("ping", None).await.unwrap_err();
        assert!(
            format!("{failed:#}").contains("reconnecting to daemon"),
            "{failed:#}"
        );
        assert!(failed.downcast_ref::<CallFailure>().is_none());

        // The endpoint comes back at once, but a caller inside the window repeats the recorded
        // failure instead of dialing: with ten callers queued, that is ten dials saved.
        let mut listener = transport::listen(&Endpoint::from_path(&sock))
            .await
            .unwrap();
        tokio::spawn(async move {
            loop {
                let stream = listener.accept().await.unwrap();
                tokio::spawn(answer_until_eof(stream, None));
            }
        });
        let fast = Instant::now();
        let repeated = client.call("ping", None).await.unwrap_err();
        assert_eq!(format!("{repeated:#}"), format!("{failed:#}"));
        assert!(fast.elapsed() < RECONNECT_FAILURE_TTL);
        assert_eq!(client.connection_epoch(), 1, "no connection was opened");

        // Once the window passes, the next caller dials for real and gets through.
        tokio::time::sleep(RECONNECT_FAILURE_TTL + Duration::from_millis(100)).await;
        client.call("ping", None).await.unwrap();
        assert_eq!(client.connection_epoch(), 2);
    }

    /// Reconnect must replay subscriptions and active byte watches before the triggering call.
    #[tokio::test]
    async fn reconnect_replays_subscribe_and_all_active_watches() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&sock))
            .await
            .unwrap();

        // Methods seen on the LATEST server-side connection (reset on each accept).
        let latest: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let accepts = Arc::new(AtomicUsize::new(0));
        {
            let latest = latest.clone();
            let accepts = accepts.clone();
            tokio::spawn(async move {
                loop {
                    let stream = listener.accept().await.unwrap();
                    accepts.fetch_add(1, Ordering::SeqCst);
                    latest.lock().unwrap().clear();
                    let latest = latest.clone();
                    tokio::spawn(async move {
                        let (mut rd, mut wr) = tokio::io::split(stream);
                        while let Ok(Some(frame)) = read_frame(&mut rd).await {
                            if let Ok(req) = serde_json::from_slice::<Request>(&frame) {
                                latest.lock().unwrap().push(req.method.clone());
                                let _ = write_message(&mut wr, &Response::ok(req.id, Value::Null))
                                    .await;
                            }
                        }
                    });
                }
            });
        }

        let client = DaemonClient::connect_inner(&sock, None).await.unwrap();
        client
            .call("subscribe", Some(serde_json::json!({ "topics": ["*"] })))
            .await
            .unwrap();
        client
            .call(
                "agent.watch_bytes",
                Some(serde_json::json!({ "lane_id": 1, "window": "lane-1", "on": true })),
            )
            .await
            .unwrap();
        client
            .call(
                "agent.watch_bytes",
                Some(serde_json::json!({ "lane_id": 2, "window": "lane-2", "on": true })),
            )
            .await
            .unwrap();

        client
            .call(
                "agent.transcript_watch",
                Some(serde_json::json!({"lane_id": 1, "window": "lane-1", "on": true})),
            )
            .await
            .unwrap();
        // Mark the connection dead to exercise replay before the next call.
        client.inner.connected.store(false, Ordering::SeqCst);
        client.call("ping", None).await.unwrap();

        let mut ok = false;
        for _ in 0..100 {
            {
                let seen = latest.lock().unwrap();
                if seen.iter().any(|m| m == "subscribe")
                    && seen.iter().filter(|m| *m == "agent.watch_bytes").count() >= 2
                    && seen.iter().any(|m| m == "agent.transcript_watch")
                {
                    ok = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            accepts.load(Ordering::SeqCst) >= 2,
            "the reconnect opened a second connection"
        );
        assert!(
            ok,
            "the reconnect replayed subscribe and every active byte watch, got {:?}",
            latest.lock().unwrap()
        );
    }

    /// A bridge's role lives on its connection, so a reconnect must identify again, and before
    /// anything else it replays.
    #[tokio::test]
    async fn reconnect_replays_identify_first() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&sock))
            .await
            .unwrap();
        let latest: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let latest = latest.clone();
            tokio::spawn(async move {
                loop {
                    let stream = listener.accept().await.unwrap();
                    latest.lock().unwrap().clear();
                    let latest = latest.clone();
                    tokio::spawn(async move {
                        let (mut rd, mut wr) = tokio::io::split(stream);
                        while let Ok(Some(frame)) = read_frame(&mut rd).await {
                            if let Ok(req) = serde_json::from_slice::<Request>(&frame) {
                                latest.lock().unwrap().push(req.method.clone());
                                let _ = write_message(&mut wr, &Response::ok(req.id, Value::Null))
                                    .await;
                            }
                        }
                    });
                }
            });
        }
        let client = DaemonClient::connect_inner(&sock, None).await.unwrap();
        client
            .call("subscribe", Some(serde_json::json!({})))
            .await
            .unwrap();
        client
            .identify(serde_json::json!({ "identity_token": "t" }))
            .await
            .unwrap();
        client.inner.connected.store(false, Ordering::SeqCst);
        client.call("ping", None).await.unwrap();
        let mut seen = Vec::new();
        for _ in 0..100 {
            seen = latest.lock().unwrap().clone();
            if seen.len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            seen.first().map(String::as_str),
            Some("client.identify"),
            "identify must be the first frame on the new connection, got {seen:?}"
        );
        assert!(seen.iter().any(|m| m == "subscribe"), "{seen:?}");
    }

    /// A watch turned off (`on:false`) must NOT be replayed on reconnect.
    #[tokio::test]
    async fn reconnect_does_not_replay_a_stopped_watch() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&sock))
            .await
            .unwrap();

        let latest: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let latest = latest.clone();
            tokio::spawn(async move {
                loop {
                    let stream = listener.accept().await.unwrap();
                    latest.lock().unwrap().clear();
                    let latest = latest.clone();
                    tokio::spawn(async move {
                        let (mut rd, mut wr) = tokio::io::split(stream);
                        while let Ok(Some(frame)) = read_frame(&mut rd).await {
                            if let Ok(req) = serde_json::from_slice::<Request>(&frame) {
                                latest.lock().unwrap().push(req.method.clone());
                                let _ = write_message(&mut wr, &Response::ok(req.id, Value::Null))
                                    .await;
                            }
                        }
                    });
                }
            });
        }

        let client = DaemonClient::connect_inner(&sock, None).await.unwrap();
        client
            .call(
                "agent.watch_bytes",
                Some(serde_json::json!({ "lane_id": 1, "window": "lane-1", "on": true })),
            )
            .await
            .unwrap();

        client
            .call(
                "agent.watch_bytes",
                Some(serde_json::json!({ "lane_id": 1, "on": false })),
            )
            .await
            .unwrap();

        client.inner.connected.store(false, Ordering::SeqCst);
        client.call("ping", None).await.unwrap();

        // Give any (erroneous) replay time to arrive, then assert none did.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let seen = latest.lock().unwrap();
        assert!(
            !seen.iter().any(|m| m == "agent.watch_bytes"),
            "a stopped watch must not be replayed, got {seen:?}"
        );
    }

    /// A superseded reader’s delayed EOF must not disconnect the replacement connection.
    #[tokio::test]
    async fn stale_reader_does_not_clobber_new_connection() {
        let (a_client, a_server) = IpcStream::pair();
        let (b_client, _b_server) = IpcStream::pair();

        let (events_tx, _rx) = broadcast::channel(8);
        let (placeholder, _) = mpsc::channel(1);
        let inner = Arc::new(Inner {
            path: PathBuf::from("/dev/null"),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            events_tx,
            out_tx: Mutex::new(placeholder),
            connected: AtomicBool::new(false),
            reconnecting: tokio::sync::Mutex::new(()),
            identify_params: Mutex::new(None),
            subscribe_params: Mutex::new(None),
            active_watches: Mutex::new(HashMap::new()),
            active_transcript_watches: Mutex::new(HashMap::new()),
            epoch: AtomicU64::new(0),
            reconnect_failure: Mutex::new(None),
            closed: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
        });

        // "Connection A" goes live, then a reconnect installs "connection B" while A's reader
        // hasn't yet noticed its socket closed.
        inner.spawn_io(a_client);
        inner.spawn_io(b_client);
        assert!(inner.connected.load(Ordering::SeqCst));

        // Seed a pending call as if it's in flight on the healthy new connection.
        let (tx, _rx) = oneshot::channel();
        inner.pending.lock().unwrap().insert(42, tx);

        // Close A's peer -> A's reader observes EOF and runs its (now-stale) cleanup.
        drop(a_server);
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            inner.connected.load(Ordering::SeqCst),
            "a stale reader from a superseded connection must not mark the client disconnected"
        );
        assert!(
            inner.pending.lock().unwrap().contains_key(&42),
            "a stale reader must not clear in-flight calls belonging to the new connection"
        );
    }

    #[tokio::test]
    async fn failed_identify_on_reconnect_closes_unpublished_socket_and_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("d.sock");
        let mut listener = transport::listen(&Endpoint::from_path(&sock))
            .await
            .unwrap();

        let (eof_tx, eof_rx) = oneshot::channel();
        tokio::spawn(async move {
            // First connection: accept `client.identify`, answer ok, then drop the socket.
            let first = listener.accept().await.unwrap();
            let (mut rd1, mut wr1) = tokio::io::split(first);
            let frame1 = read_frame(&mut rd1).await.unwrap().unwrap();
            let req1: Request = serde_json::from_slice(&frame1).unwrap();
            assert_eq!(req1.method, "client.identify");
            write_message(&mut wr1, &Response::ok(req1.id, Value::Null))
                .await
                .unwrap();
            drop(rd1);
            drop(wr1);

            // Second connection (reconnect): reject `client.identify` with a JSON-RPC error, then
            // wait for the client side to close the unpublished socket.
            let second = listener.accept().await.unwrap();
            let (mut rd2, mut wr2) = tokio::io::split(second);
            let frame2 = read_frame(&mut rd2).await.unwrap().unwrap();
            let req2: Request = serde_json::from_slice(&frame2).unwrap();
            assert_eq!(req2.method, "client.identify");
            let err_json = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req2.id,
                "error": { "code": -32602, "message": "bad token" }
            });
            write_frame(&mut wr2, &serde_json::to_vec(&err_json).unwrap())
                .await
                .unwrap();

            let eof = read_frame(&mut rd2).await;
            let _ = eof_tx.send(eof.map(|f| f.is_none()).unwrap_or(false));
        });

        let client = DaemonClient::connect_inner(&sock, None).await.unwrap();
        client
            .identify(serde_json::json!({ "identity_token": "t" }))
            .await
            .unwrap();

        // Wait until the first reader observes EOF and marks the client disconnected.
        for _ in 0..100 {
            if !client.inner.connected.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!client.inner.connected.load(Ordering::SeqCst));

        // Now trigger reconnect via a normal call; identify fails and must tear down the
        // unpublished socket and abort both reader and writer tasks.
        let err = client.call("ping", None).await;
        assert!(err.is_err(), "expected call to fail when identify fails");

        let reached_eof = tokio::time::timeout(Duration::from_millis(500), eof_rx)
            .await
            .expect("server stream must reach EOF promptly rather than leaking an open socket")
            .unwrap();
        assert!(
            reached_eof,
            "expected clean EOF (Ok(None)) on server stream"
        );

        // Give aborted tasks a brief tick to settle to finished state.
        for _ in 0..20 {
            if client
                .inner
                .tasks
                .lock()
                .unwrap()
                .iter()
                .filter(|t| !t.is_finished())
                .count()
                == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            client
                .inner
                .tasks
                .lock()
                .unwrap()
                .iter()
                .filter(|t| !t.is_finished())
                .count(),
            0,
            "failed identify must not leave live reader/writer tasks"
        );
    }
}
