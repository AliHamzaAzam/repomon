use std::sync::OnceLock;

use anyhow::Error;
use repomon_core::protocol::{Notification, RpcError};
use serde::Serialize;
use serde_json::{Value, json};
use tauri::ipc::Channel;
use tauri::{AppHandle, State, Webview};
use tokio::sync::broadcast::error::RecvError;

use crate::state::AppState;

const NOT_CONNECTED: i64 = -32098;
/// The daemon took the request and did not answer within the client's ceiling. Unlike every
/// other host error this one does not mean the request failed: the daemon still holds it and
/// runs it when it gets there. Callers that would otherwise retry (terminal input above all)
/// need to tell the two apart, or a slow daemon gets everything typed twice.
const TIMED_OUT: i64 = -32097;
/// The webview asked for a daemon method the desktop UI has no use for. Its own code, so a caller
/// cannot mistake it for the daemon's "method not found" and quietly carry on.
const METHOD_NOT_ALLOWED: i64 = -32096;
/// Synthetic event delivered in place of the daemon events a slow listener missed.
pub(crate) const CLIENT_LAGGED_EVENT: &str = "event.client.lagged";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RpcFailure {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcFailure {
    pub(crate) fn not_connected() -> Self {
        Self {
            code: NOT_CONNECTED,
            message: "daemon connection is still starting".into(),
            data: None,
        }
    }
}

impl RpcFailure {
    pub(crate) fn method_not_allowed(method: &str) -> Self {
        // The name comes from the webview: bound it and keep it on one line before echoing it.
        let name: String = method
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        Self {
            code: METHOD_NOT_ALLOWED,
            message: format!("the desktop app does not call the daemon method \"{name}\""),
            data: None,
        }
    }
}

impl From<&RpcError> for RpcFailure {
    fn from(error: &RpcError) -> Self {
        Self {
            code: error.code,
            message: error.message.clone(),
            data: error.data.clone(),
        }
    }
}

/// The shared client reports its per-call timeout as a plain message, so this is matched by
/// shape. A message that stops matching degrades to the generic host code, never to a wrong one.
fn is_call_timeout(message: &str) -> bool {
    message.starts_with("request '") && message.ends_with("' timed out")
}

pub(crate) fn map_call_error(error: Error) -> RpcFailure {
    if let Some(rpc) = error.downcast_ref::<RpcError>() {
        return RpcFailure::from(rpc);
    }
    let message = error.to_string();
    RpcFailure {
        code: if is_call_timeout(&message) {
            TIMED_OUT
        } else {
            -32000
        },
        message,
        data: None,
    }
}

/// Whether `REPOMON_ENERGY_TRACE` is set. Read once: the check sits on every daemon call.
pub(crate) fn energy_trace() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("REPOMON_ENERGY_TRACE").is_some())
}

/// The event a listener receives instead of the `skipped` events it was too slow for. Stores
/// treat it as "anything may have changed" and refetch.
pub(crate) fn lagged_event(skipped: u64) -> Notification {
    Notification::new(CLIENT_LAGGED_EVENT, json!({ "skipped": skipped }))
}

#[tauri::command]
pub async fn daemon_call(
    state: State<'_, AppState>,
    method: String,
    params: Option<Value>,
) -> Result<Value, RpcFailure> {
    // Checked before anything else touches the name: only methods the UI is typed to call pass.
    if !crate::daemon_methods::is_allowed(&method) {
        return Err(RpcFailure::method_not_allowed(&method));
    }
    if energy_trace() {
        eprintln!("energy ipc {method}");
    }
    let client = state.client.get().ok_or_else(RpcFailure::not_connected)?;
    client.call(&method, params).await.map_err(map_call_error)
}

/// Forward daemon events to one webview until its channel goes away. Events the forwarder was
/// too slow for are replaced by a single lag notice so listeners can refetch.
async fn forward_ui_events(
    mut events: tokio::sync::broadcast::Receiver<Notification>,
    on_event: Channel<Notification>,
) {
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(skipped)) => lagged_event(skipped),
            Err(RecvError::Closed) => break,
        };
        if on_event.send(event).is_err() {
            break;
        }
    }
}

#[tauri::command]
pub async fn daemon_subscribe(
    app: AppHandle,
    webview: Webview,
    state: State<'_, AppState>,
    on_event: Channel<Notification>,
) -> Result<(), RpcFailure> {
    // The demux owns the single daemon subscription; UI listeners get the non-bytes stream
    // it re-broadcasts, so the terminal byte firehose is never cloned into (and dropped by)
    // this channel.
    crate::terminal::ensure_demux(&app, &state).await?;
    let events = state.ui_events.subscribe();
    let forwarder = tauri::async_runtime::spawn(forward_ui_events(events, on_event));
    // One forwarder per webview. The frontend subscribes once and fans out in JS; if a webview
    // subscribes again anyway (it reloaded, say) the previous forwarder would otherwise keep
    // serializing every event into a channel nobody reads, for the life of the app.
    let previous = state
        .ui_forwarders
        .lock()
        .unwrap()
        .insert(webview.label().to_string(), forwarder);
    if let Some(previous) = previous {
        previous.abort();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use serde_json::json;

    use super::{
        CLIENT_LAGGED_EVENT, METHOD_NOT_ALLOWED, NOT_CONNECTED, RpcFailure, TIMED_OUT,
        lagged_event, map_call_error,
    };
    use repomon_core::protocol::RpcError;

    #[test]
    fn rpc_errors_keep_code_message_and_data() {
        let source = RpcError {
            code: -32010,
            message: "dialog changed".into(),
            data: Some(json!({ "dialog": null })),
        };
        let error = map_call_error(source.into());

        assert_eq!(error.code, -32010);
        assert_eq!(error.message, "dialog changed");
        assert_eq!(error.data, Some(json!({ "dialog": null })));
    }

    #[test]
    fn host_errors_use_a_stable_internal_code() {
        let error = map_call_error(anyhow!("socket closed"));
        assert_eq!(error.code, -32000);
        assert_eq!(error.message, "socket closed");
        assert_eq!(RpcFailure::not_connected().code, NOT_CONNECTED);
    }

    #[test]
    fn a_client_timeout_gets_its_own_code_because_the_request_may_still_run() {
        // The exact text the shared client produces when a call outlives its ceiling.
        let error = map_call_error(anyhow!("request 'agent.send_input' timed out"));
        assert_eq!(error.code, TIMED_OUT);
        assert_eq!(error.message, "request 'agent.send_input' timed out");

        // Other transport failures did not reach the daemon and keep the generic host code.
        assert_eq!(
            map_call_error(anyhow!("daemon connection closed")).code,
            -32000
        );
        // A daemon error that merely mentions a timeout is the daemon's own answer.
        let answered = RpcError {
            code: -32000,
            message: "request 'x' timed out".into(),
            data: None,
        };
        assert_eq!(map_call_error(answered.into()).code, -32000);
    }

    #[test]
    fn a_refused_method_gets_its_own_code_and_a_bounded_single_line_name() {
        let error = RpcFailure::method_not_allowed("daemon.shutdown");
        assert_eq!(error.code, METHOD_NOT_ALLOWED);
        assert_eq!(
            error.message,
            "the desktop app does not call the daemon method \"daemon.shutdown\""
        );
        // Not the daemon's "method not found", and not either of the host's transport codes.
        assert!(![-32601, NOT_CONNECTED, TIMED_OUT, -32000].contains(&error.code));

        let hostile = format!("x\n\u{1b}[31m{}", "y".repeat(500));
        let message = RpcFailure::method_not_allowed(&hostile).message;
        assert!(!message.contains('\n') && !message.contains('\u{1b}'));
        assert!(message.len() < 140);
    }

    #[test]
    fn a_lag_notice_is_an_event_stores_can_match_by_name() {
        let event = lagged_event(42);
        assert_eq!(event.method, "event.client.lagged");
        assert_eq!(event.method, CLIENT_LAGGED_EVENT);
        assert_eq!(event.params, json!({ "skipped": 42 }));
    }
}
