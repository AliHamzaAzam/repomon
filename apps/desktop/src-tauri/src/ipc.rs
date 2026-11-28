use anyhow::Error;
use repomon_core::protocol::{Notification, RpcError};
use serde::Serialize;
use serde_json::{Value, json};
use tauri::ipc::Channel;
use tauri::{State, Webview};
use tokio::sync::broadcast::error::RecvError;

use crate::state::AppState;

const NOT_CONNECTED: i64 = -32098;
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

impl From<&RpcError> for RpcFailure {
    fn from(error: &RpcError) -> Self {
        Self {
            code: error.code,
            message: error.message.clone(),
            data: error.data.clone(),
        }
    }
}

pub(crate) fn map_call_error(error: Error) -> RpcFailure {
    error
        .downcast_ref::<RpcError>()
        .map(RpcFailure::from)
        .unwrap_or_else(|| RpcFailure {
            code: -32000,
            message: error.to_string(),
            data: None,
        })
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
    if std::env::var_os("REPOMON_ENERGY_TRACE").is_some() {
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
    webview: Webview,
    state: State<'_, AppState>,
    on_event: Channel<Notification>,
) -> Result<(), RpcFailure> {
    // The demux owns the single daemon subscription; UI listeners get the non-bytes stream
    // it re-broadcasts, so the terminal byte firehose is never cloned into (and dropped by)
    // this channel.
    crate::terminal::ensure_demux(&state).await?;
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

    use super::{CLIENT_LAGGED_EVENT, NOT_CONNECTED, RpcFailure, lagged_event, map_call_error};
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
    fn a_lag_notice_is_an_event_stores_can_match_by_name() {
        let event = lagged_event(42);
        assert_eq!(event.method, "event.client.lagged");
        assert_eq!(event.method, CLIENT_LAGGED_EVENT);
        assert_eq!(event.params, json!({ "skipped": 42 }));
    }
}
