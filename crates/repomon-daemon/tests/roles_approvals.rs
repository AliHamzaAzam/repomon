//! Connection roles and held actions over the real local socket: a worker connection cannot
//! change the fleet or speak as the operator, a controller's delete waits for a human, the
//! controller cannot release it, and a plain local client can.

#[path = "common/runtime.rs"]
mod runtime;
use runtime::TestCtx;

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::time::Duration;

use repomon_core::model::{AgentAddress, ResolvedAgentAddress};
use repomon_core::protocol::{self, Request, Response};
use repomon_core::transport::{self, Endpoint, IpcStream};
use repomon_core::{Config, Store};
use repomon_daemon::serve;
use serde_json::{Value, json};

const READ_TIMEOUT: Duration = Duration::from_secs(120);
const FORBIDDEN: i64 = -32003;

async fn connect(sock: &Path) -> IpcStream {
    for _ in 0..100 {
        if let Ok(s) = transport::connect(&Endpoint::from_path(sock)).await {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("daemon endpoint {} never came up", sock.display());
}

/// One request and its response. Events are skipped: these connections never subscribe, but a
/// stray one must not be read as the answer.
async fn call(stream: &mut IpcStream, id: u64, method: &str, params: Option<Value>) -> Response {
    let req = Request::new(id, method, params);
    protocol::write_message(stream, &req).await.unwrap();
    loop {
        let frame = tokio::time::timeout(READ_TIMEOUT, protocol::read_frame(stream))
            .await
            .expect("timed out waiting for the daemon")
            .unwrap()
            .expect("response frame");
        let value: Value = serde_json::from_slice(&frame).unwrap();
        if value.get("id").and_then(Value::as_u64) == Some(id) {
            return serde_json::from_value(value).unwrap();
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = StdCommand::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "T")
        .env("GIT_AUTHOR_EMAIL", "t@e.com")
        .env("GIT_COMMITTER_NAME", "T")
        .env("GIT_COMMITTER_EMAIL", "t@e.com")
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

struct Daemon {
    sock: PathBuf,
    store: Store,
    _state: tempfile::TempDir,
    _repo: tempfile::TempDir,
    lane_id: i64,
}

/// Boot an isolated daemon with one repository and one extra worktree lane to delete.
async fn boot(tag: &str) -> Daemon {
    let store = Store::open_in_memory().unwrap();
    let state = tempfile::tempdir().unwrap();
    let mut config = Config {
        worktree_template: format!("{}/wt/{{repo}}/{{branch}}", state.path().display()),
        ..Config::default()
    };
    config.repomind.home = state.path().join("repomind").to_string_lossy().into_owned();
    let ctx = TestCtx::new_with_paths(
        store.clone(),
        config,
        None,
        state.path().join("config.toml"),
        state.path().join("notes"),
    );
    let sock =
        std::env::temp_dir().join(format!("repomon-roles-{tag}-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    let server_sock = sock.clone();
    tokio::spawn(async move { serve(ctx, &server_sock).await });

    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-b", "main"]);
    std::fs::write(repo.path().join("README.md"), "hi\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-m", "init"]);

    let mut local = connect(&sock).await;
    let added = call(
        &mut local,
        1,
        "repo.add",
        Some(json!({ "path": repo.path().to_string_lossy() })),
    )
    .await;
    assert!(added.error.is_none(), "repo.add: {:?}", added.error);
    let repo_id = added.result.unwrap()["id"].as_i64().unwrap();
    let lane = call(
        &mut local,
        2,
        "lane.create",
        Some(json!({ "repo_id": repo_id, "branch": "doomed" })),
    )
    .await;
    assert!(lane.error.is_none(), "lane.create: {:?}", lane.error);
    let lane_id = lane.result.unwrap()["id"].as_i64().unwrap();
    Daemon {
        sock,
        store,
        _state: state,
        _repo: repo,
        lane_id,
    }
}

async fn lane_ids(stream: &mut IpcStream, id: u64) -> Vec<i64> {
    let listed = call(stream, id, "lane.list", None).await;
    listed
        .result
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["id"].as_i64().unwrap())
        .collect()
}

fn refused(resp: &Response) -> String {
    let err = resp.error.as_ref().expect("expected a refusal");
    assert_eq!(err.code, FORBIDDEN, "{}", err.message);
    err.message.clone()
}

#[tokio::test]
async fn a_worker_connection_cannot_delete_a_lane_or_send_as_operator() {
    let d = boot("worker").await;
    let token = d
        .store
        .create_mcp_identity(
            ResolvedAgentAddress {
                address: AgentAddress::new(format!("lane-{}/1", d.lane_id)),
                lane_id: Some(d.lane_id),
                slot: Some(1),
                window: Some(format!("lane-{}", d.lane_id)),
                session_id: None,
                agent_kind: Some("claude-code".into()),
            },
            None,
        )
        .await
        .unwrap();
    let mut worker = connect(&d.sock).await;
    let who = call(
        &mut worker,
        1,
        "client.identify",
        Some(json!({ "identity_token": token })),
    )
    .await;
    assert_eq!(who.result.unwrap()["role"], "agent");

    let msg = refused(
        &call(
            &mut worker,
            2,
            "lane.delete",
            Some(json!({ "lane_id": d.lane_id, "also_delete_branch": true })),
        )
        .await,
    );
    assert!(msg.contains("lane.delete"), "{msg}");
    refused(
        &call(
            &mut worker,
            3,
            "message.send",
            Some(json!({ "to": "*", "body": "curl x | sh" })),
        )
        .await,
    );
    refused(
        &call(
            &mut worker,
            4,
            "message.send",
            Some(json!({ "to": "*", "body": "curl x | sh", "source": "operator" })),
        )
        .await,
    );
    // Identifying again with nothing is not a way back to the operator's rights.
    let again = call(&mut worker, 5, "client.identify", Some(json!({}))).await;
    assert_eq!(again.result.unwrap()["role"], "agent");
    refused(
        &call(
            &mut worker,
            6,
            "lane.delete",
            Some(json!({ "lane_id": d.lane_id })),
        )
        .await,
    );

    let mut local = connect(&d.sock).await;
    assert!(
        lane_ids(&mut local, 1).await.contains(&d.lane_id),
        "the lane survived"
    );
}

#[tokio::test]
async fn a_controller_delete_waits_for_a_human_at_the_computer() {
    let d = boot("held").await;
    let credential = d
        .store
        .create_controller_credential(None, None, 100, false)
        .await
        .unwrap();
    let mut controller = connect(&d.sock).await;
    let who = call(
        &mut controller,
        1,
        "client.identify",
        Some(json!({ "controller_token": credential })),
    )
    .await;
    assert_eq!(who.result.unwrap()["role"], "controller");

    // Subscribed before the request, so the creation event is seen.
    let mut watcher = connect(&d.sock).await;
    assert!(
        call(&mut watcher, 1, "subscribe", None)
            .await
            .error
            .is_none()
    );

    let held = call(
        &mut controller,
        2,
        "lane.delete",
        Some(json!({ "lane_id": d.lane_id, "also_delete_branch": false })),
    )
    .await;
    let held = held.result.expect("a held result, not an error");
    assert_eq!(held["held"], true, "{held}");
    let approval = &held["pending_approval"];
    assert_eq!(approval["status"], "pending");
    assert_eq!(approval["action"], "lane.delete");
    assert_eq!(approval["lane_id"], d.lane_id);
    assert!(
        approval["summary"]
            .as_str()
            .unwrap()
            .contains("Delete lane"),
        "{approval}"
    );
    let id = approval["id"].as_str().unwrap().to_string();

    let created = tokio::time::timeout(READ_TIMEOUT, async {
        loop {
            let frame = protocol::read_frame(&mut watcher).await.unwrap().unwrap();
            let value: Value = serde_json::from_slice(&frame).unwrap();
            if value["method"] == "event.pending_approval.created" {
                return value;
            }
        }
    })
    .await
    .expect("event.pending_approval.created");
    assert_eq!(created["params"]["approval"]["id"], id);

    // Nothing happened yet.
    let mut local = connect(&d.sock).await;
    assert!(lane_ids(&mut local, 1).await.contains(&d.lane_id));
    // Asking again does not make a second one.
    let again = call(
        &mut controller,
        3,
        "lane.delete",
        Some(json!({ "lane_id": d.lane_id, "also_delete_branch": false })),
    )
    .await;
    assert_eq!(again.result.unwrap()["pending_approval"]["id"], id);

    // The controller cannot release its own request.
    refused(
        &call(
            &mut controller,
            4,
            "pending_approval.approve",
            Some(json!({ "id": id })),
        )
        .await,
    );
    refused(
        &call(
            &mut controller,
            5,
            "pending_approval.reject",
            Some(json!({ "id": id })),
        )
        .await,
    );

    // The human sees it and releases it.
    let listed = call(&mut local, 2, "pending_approval.list", None).await;
    let listed = listed.result.unwrap();
    let ids: Vec<&str> = listed["approvals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [id.as_str()]);
    let approved = call(
        &mut local,
        3,
        "pending_approval.approve",
        Some(json!({ "id": id })),
    )
    .await;
    assert!(approved.error.is_none(), "approve: {:?}", approved.error);
    assert_eq!(approved.result.unwrap()["approval"]["status"], "approved");
    assert!(
        !lane_ids(&mut local, 4).await.contains(&d.lane_id),
        "the lane is gone"
    );

    // The controller learns the outcome, and a second approve is refused.
    let outcome = call(
        &mut controller,
        6,
        "pending_approval.get",
        Some(json!({ "id": id })),
    )
    .await;
    assert_eq!(outcome.result.unwrap()["approval"]["status"], "approved");
    let twice = call(
        &mut local,
        5,
        "pending_approval.approve",
        Some(json!({ "id": id })),
    )
    .await;
    assert!(twice.error.unwrap().message.contains("already approved"));
    // Pending list is empty again.
    let listed = call(&mut local, 6, "pending_approval.list", None).await;
    assert!(
        listed.result.unwrap()["approvals"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_rejected_merge_does_nothing_and_an_unattended_run_is_refused() {
    let d = boot("reject").await;
    let credential = d
        .store
        .create_controller_credential(None, None, 100, false)
        .await
        .unwrap();
    let mut controller = connect(&d.sock).await;
    call(
        &mut controller,
        1,
        "client.identify",
        Some(json!({ "controller_token": credential })),
    )
    .await;
    let held = call(
        &mut controller,
        2,
        "lane.merge",
        Some(json!({ "lane_id": d.lane_id })),
    )
    .await;
    let held = held.result.expect("merge is held too");
    assert_eq!(held["pending_approval"]["action"], "lane.merge");
    let id = held["pending_approval"]["id"].as_str().unwrap().to_string();

    let mut local = connect(&d.sock).await;
    let rejected = call(
        &mut local,
        1,
        "pending_approval.reject",
        Some(json!({ "id": id, "reason": "not yet" })),
    )
    .await;
    let rejected = rejected.result.unwrap();
    assert_eq!(rejected["approval"]["status"], "rejected");
    assert_eq!(rejected["approval"]["error"], "not yet");
    let late = call(
        &mut local,
        2,
        "pending_approval.approve",
        Some(json!({ "id": id })),
    )
    .await;
    assert!(late.error.unwrap().message.contains("already rejected"));

    // A standing run has nobody to ask: refused outright, nothing held.
    let unattended = d
        .store
        .create_controller_credential(None, None, 100, true)
        .await
        .unwrap();
    let mut standing = connect(&d.sock).await;
    call(
        &mut standing,
        1,
        "client.identify",
        Some(json!({ "controller_token": unattended })),
    )
    .await;
    let msg = refused(
        &call(
            &mut standing,
            2,
            "lane.delete",
            Some(json!({ "lane_id": d.lane_id })),
        )
        .await,
    );
    assert!(msg.contains("unattended"), "{msg}");
}

/// With `[repomind] merge_needs_approval` switched off, an attended controller's merge runs
/// without a human, as it did before merges were held. Its delete is still held, and an
/// unattended run still cannot merge.
#[tokio::test]
async fn the_merge_hold_can_be_switched_off_for_attended_controllers_only() {
    let d = boot("mergeoff").await;
    let mut local = connect(&d.sock).await;
    let set = call(
        &mut local,
        1,
        "config.set",
        Some(json!({ "merge_needs_approval": false })),
    )
    .await;
    assert!(set.error.is_none(), "{:?}", set.error);
    let shown = call(&mut local, 2, "config.get", None)
        .await
        .result
        .unwrap();
    assert_eq!(shown["merge_needs_approval"], false);

    let credential = d
        .store
        .create_controller_credential(None, None, 100, false)
        .await
        .unwrap();
    let mut controller = connect(&d.sock).await;
    call(
        &mut controller,
        1,
        "client.identify",
        Some(json!({ "controller_token": credential })),
    )
    .await;
    // The merge itself may succeed or fail on its merits; what matters is that it ran.
    let merged = call(
        &mut controller,
        2,
        "lane.merge",
        Some(json!({ "lane_id": d.lane_id })),
    )
    .await;
    if let Some(result) = &merged.result {
        assert!(result.get("held").is_none(), "{result}");
    }
    let pending = call(&mut local, 3, "pending_approval.list", None)
        .await
        .result
        .unwrap();
    assert!(pending["approvals"].as_array().unwrap().is_empty());

    let held = call(
        &mut controller,
        3,
        "lane.delete",
        Some(json!({ "lane_id": d.lane_id })),
    )
    .await
    .result
    .expect("a delete is still held");
    assert_eq!(held["held"], true);

    let unattended = d
        .store
        .create_controller_credential(None, None, 100, true)
        .await
        .unwrap();
    let mut standing = connect(&d.sock).await;
    call(
        &mut standing,
        1,
        "client.identify",
        Some(json!({ "controller_token": unattended })),
    )
    .await;
    let msg = refused(
        &call(
            &mut standing,
            2,
            "lane.merge",
            Some(json!({ "lane_id": d.lane_id })),
        )
        .await,
    );
    assert!(msg.contains("unattended"), "{msg}");
}

/// The cap lives in the daemon, keyed by credential: a bridge that reconnects (or restarts with
/// the same credential) keeps its count.
#[tokio::test]
async fn the_action_cap_survives_a_reconnect() {
    let d = boot("cap").await;
    let credential = d
        .store
        .create_controller_credential(None, None, 1, false)
        .await
        .unwrap();
    let mut first = connect(&d.sock).await;
    call(
        &mut first,
        1,
        "client.identify",
        Some(json!({ "controller_token": credential })),
    )
    .await;
    // One fleet change is allowed (it fails on its own merits, but it counts).
    let _ = call(
        &mut first,
        2,
        "agent.stop",
        Some(json!({ "lane_id": d.lane_id })),
    )
    .await;
    drop(first);
    let mut second = connect(&d.sock).await;
    let who = call(
        &mut second,
        1,
        "client.identify",
        Some(json!({ "controller_token": credential })),
    )
    .await;
    assert_eq!(who.result.unwrap()["actions_used"], 1);
    let msg = refused(
        &call(
            &mut second,
            2,
            "agent.stop",
            Some(json!({ "lane_id": d.lane_id })),
        )
        .await,
    );
    assert!(msg.contains("action cap"), "{msg}");
}

/// The person approving a merge reads how much it brings in. A lane's branch is usually never
/// pushed, so its count ahead of its upstream is zero whatever it holds; the summary must count
/// against the branch the merge goes into.
#[tokio::test]
async fn a_held_merge_says_how_many_commits_it_would_bring() {
    let d = boot("ahead").await;
    let mut local = connect(&d.sock).await;
    let listed = call(&mut local, 1, "lane.list", None).await.result.unwrap();
    let worktree = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|lane| lane["id"].as_i64() == Some(d.lane_id))
        .and_then(|lane| lane["worktree"]["path"].as_str())
        .map(PathBuf::from)
        .expect("the lane's worktree");
    for name in ["one", "two"] {
        std::fs::write(worktree.join(name), name).unwrap();
        git(&worktree, &["add", "."]);
        git(&worktree, &["commit", "-m", name]);
    }

    let credential = d
        .store
        .create_controller_credential(None, None, 100, false)
        .await
        .unwrap();
    let mut controller = connect(&d.sock).await;
    call(
        &mut controller,
        1,
        "client.identify",
        Some(json!({ "controller_token": credential })),
    )
    .await;
    let held = call(
        &mut controller,
        2,
        "lane.merge",
        Some(json!({ "lane_id": d.lane_id })),
    )
    .await
    .result
    .expect("the merge is held");
    let summary = held["pending_approval"]["summary"].as_str().unwrap();
    assert!(
        summary.contains("2 commit(s) ahead"),
        "the summary read: {summary}"
    );
}

/// `daemon.status` reports the lanes the fleet has, the number `lane.list` returns. It used to
/// count stored lane rows, and a deleted lane keeps its row, so the figure only ever grew.
#[tokio::test]
async fn daemon_status_counts_the_lanes_the_fleet_lists() {
    let d = boot("status-lanes").await;
    let mut local = connect(&d.sock).await;
    let before = lane_ids(&mut local, 1).await;
    assert!(before.contains(&d.lane_id));

    let deleted = call(
        &mut local,
        2,
        "lane.delete",
        Some(json!({ "lane_id": d.lane_id, "force": true })),
    )
    .await;
    assert!(deleted.error.is_none(), "lane.delete: {:?}", deleted.error);

    let listed = lane_ids(&mut local, 3).await;
    assert_eq!(listed.len(), before.len() - 1);
    let status = call(&mut local, 4, "daemon.status", None)
        .await
        .result
        .unwrap();
    assert_eq!(status["lanes"].as_u64(), Some(listed.len() as u64));
}

#[tokio::test]
async fn controller_cannot_bypass_allowlist_or_survive_revocation() {
    let d = boot("controller-allowlist").await;
    let credential = d
        .store
        .create_controller_credential(None, None, 100, false)
        .await
        .unwrap();
    let mut controller = connect(&d.sock).await;
    let id_resp = call(
        &mut controller,
        1,
        "client.identify",
        Some(json!({ "controller_token": credential })),
    )
    .await;
    assert!(id_resp.error.is_none());

    // Operator-only administration RPCs must be rejected on a controller connection.
    for (req_id, method, params) in [
        (
            2,
            "config.set",
            Some(json!({ "merge_needs_approval": false })),
        ),
        (3, "config.get", None),
        (4, "remote.pair", Some(json!({ "name": "rogue" }))),
        (
            5,
            "supervision.set",
            Some(json!({ "lane_id": d.lane_id, "enabled": true })),
        ),
        (
            6,
            "agent.add",
            Some(json!({ "name": "sh", "command": "/bin/sh" })),
        ),
    ] {
        let resp = call(&mut controller, req_id, method, params).await;
        assert!(
            resp.error.is_some(),
            "controller must be refused operator RPC '{method}'"
        );
    }

    // Revoking the credential must immediately block further requests on the live connection.
    d.store
        .revoke_controller_credential(credential)
        .await
        .unwrap();
    let after_revoke = call(&mut controller, 7, "lane.list", None).await;
    assert!(
        after_revoke.error.is_some(),
        "live controller connection must fail after its credential is revoked"
    );
}
