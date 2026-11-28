//! A terminal byte stream that ends while its window is still alive is reopened, not reported as
//! the window dying. Runs against a real tmux server on an isolated socket.

#![cfg(unix)]

#[path = "common/runtime.rs"]
mod runtime;
use runtime::TestCtx;

use std::time::Duration;

use repomon_core::agent::backend::SpawnSpec;
use repomon_core::{Config, Store, TmuxRuntime};
use repomon_daemon::conn::ConnKind;
use repomon_daemon::{pubsub, rpc};
use serde_json::{Value, json};

fn tmux(socket: &str, args: &[&str]) -> String {
    let out = std::process::Command::new(repomon_core::agent::tmux_program())
        .arg("-S")
        .arg(socket)
        .args(args)
        .output()
        .expect("run tmux");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

async fn next_matching(
    events: &mut tokio::sync::broadcast::Receiver<Value>,
    wanted: impl Fn(&Value) -> bool,
    what: &str,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.expect("event bus remains open");
            if wanted(&event) {
                break event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} within 10s"))
}

#[tokio::test]
async fn a_dropped_control_client_is_replaced_while_the_window_lives() {
    if !TmuxRuntime::available_for_test() {
        return;
    }
    let session = format!("repomon-bytes-reopen-it-{}", std::process::id());
    let config = Config {
        tmux_session: session.clone(),
        ..Default::default()
    };
    let ctx = TestCtx::create(Store::open_in_memory().unwrap(), config, None);
    let cwd = std::env::temp_dir();
    // `cat` echoes what is typed at it, so the pane has output on demand.
    ctx.backend
        .spawn_named("lane-1", &SpawnSpec::new("cat", &cwd))
        .expect("spawn window");
    let socket = ctx.backend.attach_command("").args[1].clone();

    let sess = ctx.open_session(ConnKind::Local).await;
    let mut events = ctx.events.subscribe();
    let ack = rpc::dispatch(
        &ctx,
        &sess,
        "agent.watch_bytes",
        Some(json!({ "lane_id": 1, "window": "lane-1", "on": true })),
    )
    .await
    .expect("start byte watch");
    let first = ack["generation"].as_u64().expect("stream generation");

    // Drop the stream out from under the watch, the way tmux drops a control client that fell
    // too far behind. The window itself is untouched.
    let clients = tmux(&socket, &["list-clients", "-F", "#{client_name}"]);
    let clients: Vec<&str> = clients.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(clients.len(), 1, "one control client serves the watch");
    tmux(&socket, &["detach-client", "-t", clients[0]]);

    // No close is reported. The watch comes back under a new generation instead.
    let announced = next_matching(
        &mut events,
        |event| {
            assert_ne!(
                event["method"],
                json!(pubsub::topic::AGENT_STREAM_CLOSED),
                "a live window's stream must not be reported closed"
            );
            event["method"] == json!(pubsub::topic::AGENT_GRID)
                && event["params"]["generation"] != json!(first)
        },
        "a grid announcement under a new generation",
    )
    .await;
    let reopened = announced["params"]["generation"]
        .as_u64()
        .expect("new generation");
    assert_eq!(announced["params"]["window"], json!("lane-1"));
    assert_eq!(announced["params"]["sequence"], json!(1));
    {
        let watches = ctx.bytes_watches.lock().await;
        let entry = watches.get("lane-1").expect("the watch survived");
        assert_eq!(entry.generation, reopened);
        assert!(entry.refs.contains(&sess.id));
    }

    // Output flows again on the replacement stream.
    ctx.backend
        .send_text_named("lane-1", "after-reopen")
        .expect("type into the pane");
    let bytes = next_matching(
        &mut events,
        |event| event["method"] == json!(pubsub::topic::AGENT_BYTES),
        "bytes on the reopened stream",
    )
    .await;
    assert_eq!(bytes["params"]["generation"], json!(reopened));

    rpc::dispatch(
        &ctx,
        &sess,
        "agent.watch_bytes",
        Some(json!({ "lane_id": 1, "window": "lane-1", "on": false })),
    )
    .await
    .expect("release the watch");
    assert!(!ctx.bytes_watches.lock().await.contains_key("lane-1"));
    let _ = ctx.backend.kill_named("lane-1");
}
