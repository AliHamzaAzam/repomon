//! The named-pipe control server (Windows only): accept loop, per-connection
//! request/response handling, and `subscribe_bytes` streaming (PROTOCOL.md §5).

use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::broadcast;

use crate::codec::{FrameDecoder, encode_frame};
use crate::dacl::PipeSecurity;
use crate::dispatch::{Dispatcher, Effect};
use crate::protocol::StreamFrame;

/// Shared server context: the dispatcher, the PTY byte fan-out, and what to clean up on
/// `kill`.
pub struct ServerCtx {
    pub dispatcher: Mutex<Dispatcher>,
    pub bytes_tx: broadcast::Sender<Vec<u8>>,
    pub registry_path: std::path::PathBuf,
}

impl ServerCtx {
    /// The dispatcher, whether or not an earlier holder panicked.
    ///
    /// A poisoned lock must not take the host down with it. If it did, the PTY reader thread
    /// would stop draining ConPTY, the agent would block on its next write for good, every
    /// `hello` would fail, and the window could no longer be closed through `kill`. The
    /// dispatcher's state after a panic is at worst one garbled frame; the agent matters more.
    pub fn dispatcher(&self) -> std::sync::MutexGuard<'_, Dispatcher> {
        self.dispatcher.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Runs one dispatcher operation, turning a panic inside it into `None` instead of unwinding
/// through the caller. The host ends when its child exits or on `kill`, never because a single
/// request or output chunk could not be handled.
pub fn guarded<T>(what: &str, operation: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)) {
        Ok(value) => Some(value),
        Err(_) => {
            eprintln!("repomon-agent-host: recovered from a panic while {what}");
            None
        }
    }
}

/// Creates a pipe with a per-user DACL, claiming the first instance exclusively to reject a
/// pre-bound name.
pub fn create_instance(
    pipe: &str,
    security: &PipeSecurity,
    first: bool,
) -> std::io::Result<NamedPipeServer> {
    let mut attrs = security.attributes();
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            // Local clients only, as on the daemon's own pipe: the DACL limits who, and this
            // limits from where, so the pipe is never reachable over SMB.
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(pipe, &mut attrs as *mut _ as *mut c_void)
    }
}

/// How many pipe instances listen at once. One was enough for a host that always gets the CPU;
/// a starved host is slow to come back around its accept loop, and with a single instance every
/// client arriving in that gap saw `ERROR_PIPE_BUSY`. The daemon's control connection, its byte
/// subscriber, a registry scan and an attach client can all arrive together.
pub const LISTENING_INSTANCES: usize = 4;

/// Longest pause between attempts to recreate a pipe instance that could not be created or
/// accepted on.
const ACCEPT_RETRY_CEILING: std::time::Duration = std::time::Duration::from_secs(1);

/// Serves the pipe until the process exits, keeping [`LISTENING_INSTANCES`] instances
/// connectable, beginning with the instance already registered by the caller.
///
/// This future never resolves on its own: the host ends when its child exits or a `kill` is
/// served, both of which leave through `process::exit`. An accept or create error must not end
/// it, because returning from here ends the host and the agent with it.
pub async fn serve(
    pipe: String,
    security: PipeSecurity,
    first_instance: NamedPipeServer,
    ctx: Arc<ServerCtx>,
) -> anyhow::Result<()> {
    let security = Arc::new(security);
    let mut loops = tokio::task::JoinSet::new();
    let mut first = Some(first_instance);
    for _ in 0..LISTENING_INSTANCES {
        loops.spawn(accept_loop(
            pipe.clone(),
            security.clone(),
            first.take(),
            ctx.clone(),
        ));
    }
    // An accept loop only ends by panicking. Replace it so the host keeps its full set of
    // listeners rather than quietly degrading toward none.
    while let Some(ended) = loops.join_next().await {
        if let Err(error) = ended {
            eprintln!("repomon-agent-host: accept loop ended ({error}); restarting it");
        }
        // Never spin if a replacement loop were to end at once.
        tokio::time::sleep(ACCEPT_RETRY_CEILING).await;
        loops.spawn(accept_loop(
            pipe.clone(),
            security.clone(),
            None,
            ctx.clone(),
        ));
    }
    Ok(())
}

/// One listener: wait for a client on an instance, hand the connection to its own task, and
/// listen again on a fresh instance. Errors are logged and retried with a short backoff.
async fn accept_loop(
    pipe: String,
    security: Arc<PipeSecurity>,
    mut instance: Option<NamedPipeServer>,
    ctx: Arc<ServerCtx>,
) {
    let floor = std::time::Duration::from_millis(10);
    let mut pause = floor;
    loop {
        let listening = match instance.take() {
            Some(listening) => listening,
            None => match create_instance(&pipe, &security, false) {
                Ok(listening) => listening,
                Err(error) => {
                    eprintln!("repomon-agent-host: could not create a pipe instance: {error}");
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(ACCEPT_RETRY_CEILING);
                    continue;
                }
            },
        };
        match listening.connect().await {
            Ok(()) => {
                pause = floor;
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    handle_conn(listening, ctx).await;
                });
            }
            Err(error) => {
                // The instance is unusable; drop it and listen on a new one.
                eprintln!("repomon-agent-host: accept failed: {error}");
                drop(listening);
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(ACCEPT_RETRY_CEILING);
            }
        }
    }
}

/// One client connection: request/response until disconnect, a corrupt frame, `kill`, or
/// an upgrade to stream mode.
async fn handle_conn(mut conn: NamedPipeServer, ctx: Arc<ServerCtx>) {
    let mut decoder = FrameDecoder::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match conn.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        decoder.extend(&buf[..n]);
        loop {
            let payload = match decoder.next_frame() {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(_) => return, // corrupt peer: disconnect (PROTOCOL.md §4)
            };
            let handled = guarded("handling a request", || {
                ctx.dispatcher().handle(&payload, epoch_now())
            });
            let (response, effect) = handled.unwrap_or_else(|| {
                let id = serde_json::from_slice::<serde_json::Value>(&payload)
                    .ok()
                    .and_then(|request| request.get("id").and_then(serde_json::Value::as_u64))
                    .unwrap_or(0);
                let response =
                    crate::protocol::Response::err(id, "the host failed to handle the request");
                (
                    serde_json::to_vec(&response).expect("error response serializes"),
                    Effect::None,
                )
            });
            if conn.write_all(&encode_frame(&response)).await.is_err() {
                return;
            }
            match effect {
                Effect::None => {}
                Effect::Shutdown => {
                    // kill: ok is on the wire; tear the window down like tmux kill-window.
                    let _ = conn.flush().await;
                    let _ = crate::registry::remove(&ctx.registry_path);
                    std::process::exit(0);
                }
                Effect::StartStream => {
                    stream_bytes(conn, ctx).await;
                    return;
                }
            }
        }
    }
}

/// Streams replay then live bytes, subscribing under the dispatcher lock so no output falls between
/// the snapshot and tail.
///
/// A subscriber that falls more than the fan-out buffer behind has lost chunks, and applying the
/// rest would corrupt its emulator. It used to be disconnected, which a busy machine turned into
/// a session that dropped whenever the reader was slow. It is resynchronised in band instead:
/// under the same lock, take a frame that redraws the current screen over stale state and a new
/// subscription that starts exactly after it.
async fn stream_bytes(mut conn: NamedPipeServer, ctx: Arc<ServerCtx>) {
    let (replay, mut rx) = {
        let dispatcher = ctx.dispatcher();
        (dispatcher.replay(), ctx.bytes_tx.subscribe())
    };
    if send_stream_frame(&mut conn, &replay).await.is_err() {
        return;
    }
    loop {
        match rx.recv().await {
            Ok(chunk) => {
                if send_stream_frame(&mut conn, &chunk).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                let (resync, fresh) = {
                    let dispatcher = ctx.dispatcher();
                    (dispatcher.resync(), ctx.bytes_tx.subscribe())
                };
                rx = fresh;
                if send_stream_frame(&mut conn, &resync).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

async fn send_stream_frame(conn: &mut NamedPipeServer, data: &[u8]) -> std::io::Result<()> {
    let frame = serde_json::to_vec(&StreamFrame::bytes(data)).expect("stream frame serializes");
    conn.write_all(&encode_frame(&frame)).await
}

/// Unix epoch seconds (`#{window_activity}` parity).
pub fn epoch_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
