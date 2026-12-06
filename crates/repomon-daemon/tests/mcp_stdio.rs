//! End-to-end: a real `repomond mcp` child process speaking MCP over stdio against a real
//! in-process daemon. This is the orchestrator's actual transport, so it's the one place we
//! exercise the whole chain: daemon socket -> `repomond mcp` -> newline-delimited JSON-RPC.

#[path = "common/runtime.rs"]
mod runtime;
use runtime::TestCtx;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::Duration;

use repomon_core::protocol::{self, Request, Response};
use repomon_core::transport::{self, Endpoint, IpcStream};
use repomon_core::{Config, Store};
use repomon_daemon::serve;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Connect to the daemon's IPC endpoint, retrying while it binds. (A socket-file existence
/// check doesn't port: Windows named pipes have no filesystem presence.)
async fn connect_retry(sock: &std::path::Path) -> IpcStream {
    for _ in 0..100 {
        if let Ok(s) = transport::connect(&Endpoint::from_path(sock)).await {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("daemon endpoint {} never came up", sock.display());
}

/// Every read (daemon socket or MCP child) is guarded by this - a hang must fail the test, not
/// wedge CI.
/// This turns a HUNG daemon into a failure; it must not turn a SLOW one into a failure too. Each
/// test in this file does about twelve seconds of real work, spawning an MCP bridge and driving git,
/// and `cargo test` runs them all at once, so a single call can sit behind the others for far longer
/// than the work itself takes. Ten seconds put every one of them over the line together on CI and
/// read as eleven failures rather than one busy machine.
const READ_TIMEOUT: Duration = Duration::from_secs(120);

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

/// Calls the daemon over framed local IPC to seed fixtures before the MCP child connects.
async fn daemon_call(
    stream: &mut IpcStream,
    id: u64,
    method: &str,
    params: Option<Value>,
) -> Response {
    let req = Request::new(id, method, params);
    protocol::write_message(stream, &req).await.unwrap();
    let frame = tokio::time::timeout(READ_TIMEOUT, protocol::read_frame(stream))
        .await
        .expect("timed out waiting for daemon response")
        .unwrap()
        .expect("response frame");
    serde_json::from_slice(&frame).unwrap()
}

/// Boots an isolated daemon on a short socket path and returns its control stream with the
/// temporary directory that owns its state.
async fn boot_daemon(tag: &str) -> (PathBuf, IpcStream, tempfile::TempDir) {
    boot_daemon_cfg(tag, Config::default()).await
}

/// [`boot_daemon`] with a caller-shaped config (custom tmux session, agents, ...). The worktree
/// template is always redirected into the state tempdir so an MCP `create_lane` (which takes no
/// path) can never land a worktree in the real `~/code`.
/// The controller credential each test daemon minted, by socket, so [`spawn_mcp_child`] can
/// launch its bridge the way the daemon launches a controller.
static CONTROLLER_CREDENTIALS: std::sync::Mutex<Vec<(PathBuf, String)>> =
    std::sync::Mutex::new(Vec::new());

fn controller_credential(sock: &Path) -> Option<String> {
    CONTROLLER_CREDENTIALS
        .lock()
        .unwrap()
        .iter()
        .find(|(path, _)| path == sock)
        .map(|(_, token)| token.clone())
}

async fn boot_daemon_cfg(tag: &str, mut config: Config) -> (PathBuf, IpcStream, tempfile::TempDir) {
    let store = Store::open_in_memory().unwrap();
    let credential = store
        .create_controller_credential(None, None, 100, false)
        .await
        .unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    config.worktree_template = format!("{}/wt/{{repo}}/{{branch}}", state_dir.path().display());
    // Redirect repomind home so fixture notes and playbooks cannot reach the operator’s memory
    // repository.
    config.repomind.home = state_dir
        .path()
        .join("repomind")
        .to_string_lossy()
        .into_owned();
    let ctx = TestCtx::new_with_paths(
        store,
        config,
        None,
        state_dir.path().join("config.toml"),
        state_dir.path().join("repo-notes"),
    );

    let sock =
        std::env::temp_dir().join(format!("repomon-mcpit-{tag}-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    CONTROLLER_CREDENTIALS
        .lock()
        .unwrap()
        .push((sock.clone(), credential));

    let server_sock = sock.clone();
    tokio::spawn(async move { serve(ctx, &server_sock).await });

    let stream = connect_retry(&sock).await;
    (sock, stream, state_dir)
}

/// Register a repo with one commit and return its (tempdir, main lane id).
async fn seed_repo_lane(stream: &mut IpcStream) -> (tempfile::TempDir, i64) {
    let repo_dir = tempfile::tempdir().unwrap();
    git(repo_dir.path(), &["init", "-b", "main"]);
    git(repo_dir.path(), &["commit", "--allow-empty", "-m", "init"]);

    let r = daemon_call(
        stream,
        1,
        "repo.add",
        Some(json!({ "path": repo_dir.path().to_string_lossy() })),
    )
    .await;
    assert!(r.error.is_none(), "repo.add errored: {:?}", r.error);

    let lanes = daemon_call(stream, 2, "lane.list", None)
        .await
        .result
        .unwrap();
    let lane_id = lanes[0]["id"].as_i64().unwrap();
    (repo_dir, lane_id)
}

/// Spawn `repomond mcp` wired for newline-delimited JSON-RPC on its stdio, against `sock`.
fn spawn_mcp_child(sock: &Path, extra_env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_repomond"));
    cmd.args(["--socket", &sock.to_string_lossy(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The full catalog unless a test asks otherwise: it takes an explicit `orchestrator` and a
    // controller credential the daemon confirms, as a controller the daemon launched has.
    cmd.env("REPOMON_MCP_MODE", "orchestrator");
    cmd.env_remove("REPOMON_MCP_IDENTITY_TOKEN");
    match controller_credential(sock) {
        Some(token) => cmd.env("REPOMON_MCP_CONTROLLER_TOKEN", token),
        None => cmd.env_remove("REPOMON_MCP_CONTROLLER_TOKEN"),
    };
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn repomond mcp");

    // Drain stderr in the background instead of leaving it piped-and-unread (which can deadlock
    // the child once its OS pipe buffer fills); surface it on the test's stderr for diagnosis.
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                eprintln!("[repomond mcp stderr] {line}");
            }
        });
    }
    child
}

/// Spawn an arbitrary executable as the MCP bridge, wired exactly like [`spawn_mcp_child`] but
/// with caller-chosen argv - the rename ships a second *executable name*, so the test has to
/// exercise a real differently-named file rather than a rewritten `argv[0]`.
fn spawn_bridge_program(program: &Path, args: &[&str]) -> Child {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd.env_remove("REPOMON_MCP_MODE");
    cmd.env_remove("REPOMON_MCP_IDENTITY_TOKEN");
    cmd.env_remove("REPOMON_MCP_CONTROLLER_TOKEN");
    let mut child = cmd.spawn().expect("spawn the MCP bridge");
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                eprintln!("[bridge stderr] {line}");
            }
        });
    }
    child
}

/// Drive the MCP handshake and return the server name the child reported. A child that is not
/// running the bridge never answers, so the read timeout is the failure.
async fn bridge_server_name(child: &mut Child) -> (String, ChildStdin) {
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();
    mcp_request(
        &mut stdin,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "repomon-it", "version": "0.0.0" } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    (
        resp["result"]["serverInfo"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        stdin,
    )
}

/// The bundled second name for the daemon binary. A hard link keeps it byte-identical to the
/// daemon; the point is only that the kernel records a different executable for the process.
fn link_bridge_executable(dir: &Path) -> PathBuf {
    let bridge = dir.join(format!(
        "{}{}",
        repomon_core::service::MCP_BRIDGE_BIN,
        std::env::consts::EXE_SUFFIX
    ));
    let daemon = Path::new(env!("CARGO_BIN_EXE_repomond"));
    if std::fs::hard_link(daemon, &bridge).is_err() {
        std::fs::copy(daemon, &bridge).expect("stage the bridge executable");
    }
    bridge
}

/// A process invoked as `repomond-mcp` must run the bridge with no subcommand, and must report
/// that name as its executable - `comm` is what Activity Monitor shows, and it is the whole
/// reason the bridge ships under a second name instead of a rewritten process title.
#[tokio::test]
async fn bridge_executable_name_runs_the_bridge_and_is_the_process_name() {
    let (sock, _control, _state_dir) = boot_daemon("bridge-name").await;
    let staging = tempfile::tempdir().unwrap();
    let bridge = link_bridge_executable(staging.path());

    let mut child = spawn_bridge_program(&bridge, &["--socket", &sock.to_string_lossy()]);
    let (server_name, stdin) = bridge_server_name(&mut child).await;
    assert_eq!(
        server_name,
        "repomon",
        "a process invoked as {} must run the MCP bridge",
        repomon_core::service::MCP_BRIDGE_BIN
    );

    #[cfg(unix)]
    {
        let pid = child.id().expect("bridge pid");
        let comm = StdCommand::new("ps")
            .args(["-o", "comm=", "-p", &pid.to_string()])
            .output()
            .expect("ps -o comm=");
        let comm = String::from_utf8_lossy(&comm.stdout).trim().to_string();
        assert!(
            Path::new(&comm).file_stem().and_then(|s| s.to_str())
                == Some(repomon_core::service::MCP_BRIDGE_BIN),
            "ps -o comm= reported {comm:?}, which is what Activity Monitor would show"
        );
    }

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

/// Every MCP config already on disk names the daemon plus an `mcp` argument. The rename must not
/// orphan them, so the subcommand keeps running the same bridge.
#[tokio::test]
async fn mcp_subcommand_still_runs_the_bridge_after_the_rename() {
    let (sock, _control, _state_dir) = boot_daemon("bridge-subcmd").await;
    let mut child = spawn_bridge_program(
        Path::new(env!("CARGO_BIN_EXE_repomond")),
        &["--socket", &sock.to_string_lossy(), "mcp"],
    );
    let (server_name, stdin) = bridge_server_name(&mut child).await;
    assert_eq!(server_name, "repomon");
    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

async fn mcp_send(stdin: &mut ChildStdin, msg: &Value) {
    let mut line = msg.to_string();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.unwrap();
    stdin.flush().await.unwrap();
}

async fn mcp_request(stdin: &mut ChildStdin, id: u64, method: &str, params: Value) {
    mcp_send(
        stdin,
        &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
    )
    .await;
}

async fn mcp_notify(stdin: &mut ChildStdin, method: &str) {
    mcp_send(stdin, &json!({ "jsonrpc": "2.0", "method": method })).await;
}

async fn mcp_read(lines: &mut tokio::io::Lines<BufReader<ChildStdout>>) -> Value {
    let line = tokio::time::timeout(READ_TIMEOUT, lines.next_line())
        .await
        .expect("timed out waiting for an MCP response")
        .unwrap()
        .expect("MCP child closed stdout unexpectedly");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad MCP JSON ({e}): {line}"))
}

/// Pull `(text, isError)` out of a `tools/call` response's single text content item.
fn tool_result(resp: &Value) -> (String, bool) {
    let content = &resp["result"]["content"];
    let text = content[0]["text"].as_str().unwrap_or_default().to_string();
    let is_error = resp["result"]["isError"].as_bool().unwrap_or(false);
    (text, is_error)
}

/// Close stdin (EOF, the documented clean-shutdown path - see mcp.rs's `run_stdio`) and wait for
/// the child to exit; fall back to a hard kill if it doesn't.
async fn shutdown_mcp_child(mut child: Child, stdin: ChildStdin) {
    drop(stdin);
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
    }
}

#[tokio::test]
async fn mcp_stdio_agent_mode_is_restricted_and_requires_identity_for_mail() {
    let (sock, _control, _state_dir) = boot_daemon("am").await;
    let mut child = spawn_mcp_child(
        &sock,
        &[
            ("REPOMON_MCP_MODE", "agent"),
            ("REPOMON_MCP_IDENTITY_TOKEN", "not-a-valid-token"),
        ],
    );
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();
    mcp_request(
        &mut stdin,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18" }),
    )
    .await;
    let _ = mcp_read(&mut lines).await;
    mcp_request(&mut stdin, 2, "tools/list", json!({})).await;
    let response = mcp_read(&mut lines).await;
    let names: Vec<&str> = response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "fleet_status",
            "message_send",
            "message_inbox",
            "message_mark_read",
            "supervision_status",
            "supervision_audit"
        ]
    );
    assert!(!names.contains(&"spawn_agent"));
    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({
            "name": "message_inbox",
            "arguments": { "unread_only": true }
        }),
    )
    .await;
    let response = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&response);
    assert!(is_error);
    assert!(text.contains("invalid or revoked MCP identity"), "{text}");

    // The two new supervision tools are reachable but still gated on a valid identity, same as
    // the message tools above.
    let mut next_id = 4u64;
    for name in ["supervision_status", "supervision_audit"] {
        mcp_request(
            &mut stdin,
            next_id,
            "tools/call",
            json!({ "name": name, "arguments": {} }),
        )
        .await;
        next_id += 1;
        let response = mcp_read(&mut lines).await;
        let (text, is_error) = tool_result(&response);
        assert!(is_error, "{name} should require a valid identity");
        assert!(text.contains("invalid or revoked MCP identity"), "{text}");
    }

    // No approval/nudge/set power is reachable from the restricted worker catalog: these tool
    // names have no arm in `AgentServer::call` and fall through to its `unknown tool` case,
    // regardless of identity.
    for name in ["supervision_set", "supervision_nudge"] {
        mcp_request(
            &mut stdin,
            next_id,
            "tools/call",
            json!({ "name": name, "arguments": {} }),
        )
        .await;
        next_id += 1;
        let response = mcp_read(&mut lines).await;
        let (text, is_error) = tool_result(&response);
        assert!(is_error, "{name} should not be callable");
        assert!(text.contains(&format!("unknown tool: {name}")), "{text}");
    }

    shutdown_mcp_child(child, stdin).await;
}

/// A bridge started with no mode at all, as a Cursor or Antigravity session outside Repomon
/// starts the globally registered one, gets the worker catalog and never the fleet tools.
#[tokio::test]
async fn mcp_stdio_without_a_mode_serves_the_worker_catalog() {
    let (sock, _control, _state_dir) = boot_daemon("nomode").await;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_repomond"));
    cmd.args(["--socket", &sock.to_string_lossy(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env_remove("REPOMON_MCP_MODE")
        .env_remove("REPOMON_MCP_IDENTITY_TOKEN")
        .env_remove("REPOMON_MCP_CONTROLLER_TOKEN");
    let mut child = cmd.spawn().expect("spawn repomond mcp");
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();
    mcp_request(
        &mut stdin,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18" }),
    )
    .await;
    let _ = mcp_read(&mut lines).await;
    mcp_request(&mut stdin, 2, "tools/list", json!({})).await;
    let response = mcp_read(&mut lines).await;
    let names: Vec<&str> = response["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"fleet_status"), "{names:?}");
    for fleet_tool in ["spawn_agent", "send_to_agent", "stop_agent", "merge_lane"] {
        assert!(
            !names.contains(&fleet_tool),
            "{fleet_tool} offered: {names:?}"
        );
    }
    shutdown_mcp_child(child, stdin).await;
}

/// `initialize`, then `tools/list`: the instructions the server sent and the tool names.
async fn handshake_and_list(child: &mut Child) -> (Option<String>, Vec<String>, ChildStdin) {
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();
    mcp_request(
        &mut stdin,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18" }),
    )
    .await;
    let init = mcp_read(&mut lines).await;
    mcp_request(&mut stdin, 2, "tools/list", json!({})).await;
    let listed = mcp_read(&mut lines).await;
    let names = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect();
    (
        init["result"]["instructions"].as_str().map(str::to_string),
        names,
        stdin,
    )
}

/// A controller window started by an older daemon has `REPOMON_MCP_MODE=orchestrator` but no
/// credential. After the upgrade it gets the worker tools and is told to restart, rather than
/// the fleet tools, a crash or a hang.
#[tokio::test]
async fn mcp_stdio_controller_without_a_credential_degrades_with_a_notice() {
    let (sock, _control, _state_dir) = boot_daemon("nocred").await;
    let mut child = spawn_mcp_child(&sock, &[("REPOMON_MCP_CONTROLLER_TOKEN", "")]);
    let (instructions, names, stdin) = handshake_and_list(&mut child).await;
    assert!(names.contains(&"fleet_status".to_string()), "{names:?}");
    for fleet_tool in ["spawn_agent", "delete_lane", "merge_lane", "send_to_agent"] {
        assert!(
            !names.iter().any(|n| n == fleet_tool),
            "{fleet_tool} offered"
        );
    }
    let instructions = instructions.expect("a notice in the initialize instructions");
    assert!(
        instructions.contains("restart the controller"),
        "{instructions}"
    );
    shutdown_mcp_child(child, stdin).await;
}

/// The environment variable alone opens nothing: a credential the daemon does not recognize
/// is the worker catalog, with the daemon's reason.
#[tokio::test]
async fn mcp_stdio_unconfirmed_credential_gets_the_worker_catalog() {
    let (sock, _control, _state_dir) = boot_daemon("badcred").await;
    let mut child = spawn_mcp_child(&sock, &[("REPOMON_MCP_CONTROLLER_TOKEN", "forged")]);
    let (instructions, names, stdin) = handshake_and_list(&mut child).await;
    assert!(!names.iter().any(|n| n == "spawn_agent"), "{names:?}");
    let instructions = instructions.expect("a notice");
    assert!(instructions.contains("not recognized"), "{instructions}");
    shutdown_mcp_child(child, stdin).await;
}

#[tokio::test]
async fn mcp_stdio_end_to_end() {
    let (sock, mut control, _state_dir) = boot_daemon("e2e").await;
    let (repo_dir, lane_id) = seed_repo_lane(&mut control).await;

    let mut child = spawn_mcp_child(&sock, &[]);
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();

    mcp_request(
        &mut stdin,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "repomon-it", "version": "0.0.0" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    assert_eq!(resp["id"], json!(1));
    assert_eq!(resp["result"]["serverInfo"]["name"], json!("repomon"));

    mcp_notify(&mut stdin, "notifications/initialized").await;

    // 2. tools/list -> the orchestrator catalog, including durable fleet mail.
    mcp_request(&mut stdin, 2, "tools/list", json!({})).await;
    let resp = mcp_read(&mut lines).await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24, "tools/list returned: {tools:?}");
    let names: BTreeSet<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    let expected: BTreeSet<&str> = [
        "fleet_status",
        "message_send",
        "message_inbox",
        "message_mark_read",
        "read_agent",
        "spawn_agent",
        "send_to_agent",
        "approve_agent",
        "interrupt_agent",
        "stop_agent",
        "create_lane",
        "delete_lane",
        "merge_lane",
        "lane_diff",
        "list_repos",
        "wait_for_change",
        "repo_notes",
        "repo_notes_write",
        "fleet_history",
        "playbook_save",
        "playbook_search",
        "approval_allow",
        "approval_rules",
        "pending_approval_status",
    ]
    .into_iter()
    .collect();
    assert_eq!(names, expected);

    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({ "name": "list_repos", "arguments": {} }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "list_repos errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    let repos = parsed["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 1, "list_repos result: {parsed}");
    let repo_dir_name = repo_dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        repos[0]["path"]
            .as_str()
            .unwrap_or_default()
            .contains(&repo_dir_name),
        "expected the registered repo's path to contain {repo_dir_name:?}, got: {parsed}"
    );

    // 4. tools/call fleet_status -> one lane (the repo's main lane) present.
    mcp_request(
        &mut stdin,
        4,
        "tools/call",
        json!({ "name": "fleet_status", "arguments": {} }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "fleet_status errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    let lanes = parsed["lanes"].as_array().unwrap();
    assert_eq!(lanes.len(), 1, "fleet_status result: {parsed}");
    assert_eq!(lanes[0]["lane_id"], json!(lane_id));

    mcp_request(
        &mut stdin,
        5,
        "tools/call",
        json!({ "name": "read_agent", "arguments": { "lane_id": 999_999_999 } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        is_error,
        "expected read_agent on a bogus lane to be a tool error, got: {text}"
    );
    assert!(
        text.to_lowercase().contains("not found"),
        "unexpected error text: {text}"
    );

    // 6. Concurrency: wait_for_change (2s) must not block a concurrent ping behind it - each
    // tools/call runs in its own task (see mcp.rs), so the cheap request answers first.
    mcp_request(
        &mut stdin,
        6,
        "tools/call",
        json!({ "name": "wait_for_change", "arguments": { "timeout_secs": 2 } }),
    )
    .await;
    mcp_request(&mut stdin, 7, "ping", json!({})).await;

    let first = mcp_read(&mut lines).await;
    assert_eq!(
        first["id"],
        json!(7),
        "ping should answer before wait_for_change resolves: {first}"
    );
    assert_eq!(first["result"], json!({}));

    let second = mcp_read(&mut lines).await;
    assert_eq!(second["id"], json!(6));

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mcp_stdio_read_only_denies_spawn_agent() {
    let (sock, mut control, _state_dir) = boot_daemon("readonly").await;
    let (_repo_dir, lane_id) = seed_repo_lane(&mut control).await;

    let mut child = spawn_mcp_child(&sock, &[("REPOMON_MCP_AUTONOMY", "read-only")]);
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();

    mcp_request(
        &mut stdin,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "repomon-it", "version": "0.0.0" } }),
    )
    .await;
    let _ = mcp_read(&mut lines).await;

    // 7. Read-only policy: spawn_agent must be refused with the read-only message.
    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({
            "name": "spawn_agent",
            "arguments": { "lane_id": lane_id, "task": "do the thing" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        is_error,
        "spawn_agent should be refused under read-only autonomy, got: {text}"
    );
    assert!(
        text.contains("read-only") && text.contains("this tool only observes"),
        "unexpected error text: {text}"
    );

    // repo_notes_write is a mutation: refused. The repo_notes read stays available.
    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({
            "name": "repo_notes_write",
            "arguments": { "repo": "whatever", "content": "x" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        is_error && text.contains("read-only"),
        "repo_notes_write should be refused under read-only autonomy, got: {text}"
    );

    let repo_name = _repo_dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    mcp_request(
        &mut stdin,
        4,
        "tools/call",
        json!({ "name": "repo_notes", "arguments": { "repo": repo_name } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        !is_error,
        "repo_notes (read) must work under read-only autonomy, got: {text}"
    );

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mcp_stdio_repo_notes_round_trip() {
    let (sock, mut control, state_dir) = boot_daemon("notes").await;
    let (repo_dir, _lane_id) = seed_repo_lane(&mut control).await;
    let repo_name = repo_dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let mut child = spawn_mcp_child(&sock, &[]);
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();

    mcp_request(
        &mut stdin,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "repomon-it", "version": "0.0.0" } }),
    )
    .await;
    let _ = mcp_read(&mut lines).await;

    // Empty notes: not an error, and a hint tells the orchestrator how to seed them.
    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({ "name": "repo_notes", "arguments": { "repo": repo_name } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "repo_notes on empty errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["content"], json!(""));
    assert!(parsed["hint"].is_string(), "expected a hint, got: {parsed}");

    // Write by repo *name* (the orchestrator's handle), then read back.
    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({
            "name": "repo_notes_write",
            "arguments": { "repo": repo_name, "content": "use `pnpm test`, never `npm test`" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "repo_notes_write errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["ok"], json!(true));

    let path = PathBuf::from(parsed["path"].as_str().unwrap());
    assert!(
        path.starts_with(state_dir.path().join("repomind").join("fleet")),
        "notes path {path:?} escaped the injected home"
    );

    mcp_request(
        &mut stdin,
        4,
        "tools/call",
        json!({ "name": "repo_notes", "arguments": { "repo": repo_name } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "repo_notes errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        parsed["content"],
        json!("use `pnpm test`, never `npm test`")
    );
    assert!(
        parsed["hint"].is_null(),
        "no hint once notes exist: {parsed}"
    );

    mcp_request(
        &mut stdin,
        5,
        "tools/call",
        json!({ "name": "repo_notes", "arguments": { "repo": "no-such-repo" } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(is_error, "unknown repo should error, got: {text}");
    assert!(text.contains("list_repos"), "unhelpful error: {text}");

    mcp_request(
        &mut stdin,
        6,
        "tools/call",
        json!({
            "name": "repo_notes_write",
            "arguments": { "repo": repo_name, "content": "x".repeat(8193) },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(is_error, "oversized write should error, got: {text}");
    assert!(text.contains("8192"), "unhelpful error: {text}");

    // create_lane embeds the repo's notes in its own result - the orchestrator gets them with
    // no extra tool call, ready to fold into the worker's task.
    mcp_request(
        &mut stdin,
        7,
        "tools/call",
        json!({
            "name": "create_lane",
            "arguments": { "repo": repo_name, "branch": "feat/notes-embed" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "create_lane errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        parsed["repo_notes"],
        json!("use `pnpm test`, never `npm test`"),
        "create_lane result must embed the notes: {parsed}"
    );

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mcp_stdio_spawn_agent_embeds_repo_notes() {
    if !repomon_core::TmuxRuntime::available_for_test() {
        return;
    }
    // A distinct session name for diagnostics; TestCtx owns private temporary socket paths.
    let session = format!("repomon-notes-embed-it-{}", std::process::id());
    let mut config = Config {
        tmux_session: session.clone(),
        ..Default::default()
    };
    // Echo the initial task and stay alive so the launch can be verified without a real agent.
    config.agents.insert(
        "noop".to_string(),
        "sh -c 'printf \"%s\\n\" \"$@\"; exec sleep 600' agent".to_string(),
    );

    let (sock, mut control, _state_dir) = boot_daemon_cfg("spawn-embed", config).await;
    let (repo_dir, lane_id) = seed_repo_lane(&mut control).await;
    let repo_name = repo_dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let mut child = spawn_mcp_child(&sock, &[]);
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();

    mcp_request(
        &mut stdin,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "repomon-it", "version": "0.0.0" } }),
    )
    .await;
    let _ = mcp_read(&mut lines).await;

    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({
            "name": "repo_notes_write",
            "arguments": { "repo": repo_name, "content": "use `pnpm test`, never `npm test`" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "repo_notes_write errored: {text}");

    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({
            "name": "spawn_agent",
            "arguments": { "lane_id": lane_id, "agent": "noop", "task": "run the tests" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "spawn_agent errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        parsed["repo_notes"],
        json!("use `pnpm test`, never `npm test`"),
        "spawn_agent result must embed the notes: {parsed}"
    );

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

/// Spawn an MCP child, initialize it, and return (child, stdin, stdout-lines).
async fn init_mcp_child(
    sock: &Path,
    extra_env: &[(&str, &str)],
) -> (Child, ChildStdin, tokio::io::Lines<BufReader<ChildStdout>>) {
    let mut child = spawn_mcp_child(sock, extra_env);
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("child stdout")).lines();
    mcp_request(
        &mut stdin,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "repomon-it", "version": "0.0.0" } }),
    )
    .await;
    let _ = mcp_read(&mut lines).await;
    (child, stdin, lines)
}

#[tokio::test]
async fn mcp_stdio_journal_and_cold_start_recap() {
    let (sock, mut control, _state_dir) = boot_daemon("journal").await;
    let (repo_dir, _lane_id) = seed_repo_lane(&mut control).await;
    let repo_name = repo_dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let (child, mut stdin, mut lines) = init_mcp_child(&sock, &[]).await;
    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({
            "name": "repo_notes_write",
            "arguments": { "repo": repo_name, "content": "use `pnpm test`" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "repo_notes_write errored: {text}");
    shutdown_mcp_child(child, stdin).await;

    // Session 2 (the cold start): the FIRST fleet_status carries the recap...
    let (child, mut stdin, mut lines) = init_mcp_child(&sock, &[]).await;
    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({ "name": "fleet_status", "arguments": {} }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "fleet_status errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    let recap = &parsed["since_you_last_looked"];
    assert!(
        recap.is_object(),
        "first fleet_status must carry since_you_last_looked: {parsed}"
    );
    assert!(
        recap.to_string().contains("repo_notes_write"),
        "recap should mention the previous session's action: {recap}"
    );

    // ...and the second omits it (it's a cold-start block, not a per-call one).
    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({ "name": "fleet_status", "arguments": {} }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, _) = tool_result(&resp);
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert!(
        parsed.get("since_you_last_looked").is_none(),
        "recap must appear only on the first call: {parsed}"
    );

    mcp_request(
        &mut stdin,
        4,
        "tools/call",
        json!({ "name": "fleet_history", "arguments": { "query": "repo_notes_write" } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "fleet_history errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    let entries = parsed["entries"].as_array().unwrap();
    assert!(!entries.is_empty(), "fleet_history found nothing: {parsed}");
    assert_eq!(entries[0]["action"], json!("repo_notes_write"));
    assert_eq!(entries[0]["outcome"], json!("ok"));

    mcp_request(
        &mut stdin,
        5,
        "tools/call",
        json!({
            "name": "repo_notes_write",
            "arguments": { "repo": "no-such-repo", "content": "x" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (_, is_error) = tool_result(&resp);
    assert!(is_error);
    mcp_request(
        &mut stdin,
        6,
        "tools/call",
        json!({ "name": "fleet_history", "arguments": { "query": "no-such-repo" } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, _) = tool_result(&resp);
    let parsed: Value = serde_json::from_str(&text).unwrap();
    let entries = parsed["entries"].as_array().unwrap();
    assert!(
        entries.iter().any(|e| e["outcome"] == json!("error")),
        "failed mutation should be journaled with outcome=error: {parsed}"
    );

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mcp_stdio_read_only_allows_fleet_history() {
    let (sock, mut control, _state_dir) = boot_daemon("journal-ro").await;
    let (_repo_dir, _lane_id) = seed_repo_lane(&mut control).await;

    let (child, mut stdin, mut lines) =
        init_mcp_child(&sock, &[("REPOMON_MCP_AUTONOMY", "read-only")]).await;
    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({ "name": "fleet_history", "arguments": {} }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        !is_error,
        "fleet_history (read) must work under read-only autonomy, got: {text}"
    );
    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mcp_stdio_playbook_draft_approval_flow() {
    let (sock, mut control, _state_dir) = boot_daemon("playbook").await;
    let (_repo_dir, _lane_id) = seed_repo_lane(&mut control).await;

    let (child, mut stdin, mut lines) = init_mcp_child(&sock, &[]).await;

    // Draft a playbook; the result must say it is a draft awaiting human approval.
    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({
            "name": "playbook_save",
            "arguments": { "name": "release-all", "content": "1. lane per repo\n2. verify\n3. merge" },
        }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "playbook_save errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["status"], json!("draft"));
    assert!(
        parsed["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("approve"),
        "save result must explain the approval step: {parsed}"
    );

    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({ "name": "playbook_search", "arguments": { "query": "release" } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "playbook_search errored: {text}");
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["playbooks"], json!([]));
    assert!(
        parsed["hint"].is_string(),
        "empty search should hint: {parsed}"
    );

    // Human approves out-of-band (the CLI path drives this same RPC).
    let r = daemon_call(
        &mut control,
        50,
        "playbook.approve",
        Some(json!({ "name": "release-all" })),
    )
    .await;
    assert!(r.error.is_none(), "approve errored: {:?}", r.error);

    mcp_request(
        &mut stdin,
        4,
        "tools/call",
        json!({ "name": "playbook_search", "arguments": { "query": "release" } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, _) = tool_result(&resp);
    let parsed: Value = serde_json::from_str(&text).unwrap();
    let books = parsed["playbooks"].as_array().unwrap();
    assert_eq!(books.len(), 1);
    assert!(
        books[0]["content"]
            .as_str()
            .unwrap()
            .contains("lane per repo")
    );

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mcp_stdio_read_only_playbooks() {
    let (sock, mut control, _state_dir) = boot_daemon("playbook-ro").await;
    let (_repo_dir, _lane_id) = seed_repo_lane(&mut control).await;

    let (child, mut stdin, mut lines) =
        init_mcp_child(&sock, &[("REPOMON_MCP_AUTONOMY", "read-only")]).await;
    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({ "name": "playbook_save", "arguments": { "name": "x", "content": "y" } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        is_error && text.contains("read-only"),
        "playbook_save should be refused under read-only autonomy, got: {text}"
    );
    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({ "name": "playbook_search", "arguments": { "query": "x" } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        !is_error,
        "playbook_search (read) must work under read-only autonomy, got: {text}"
    );
    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mcp_stdio_unattended_refuses_merge_and_delete() {
    let (sock, mut control, _state_dir) = boot_daemon("unattended").await;
    let (_repo_dir, lane_id) = seed_repo_lane(&mut control).await;

    // Unattended + fully autonomous: structural autonomy is NOT the gate here.
    let (child, mut stdin, mut lines) = init_mcp_child(
        &sock,
        &[
            ("REPOMON_MCP_UNATTENDED", "1"),
            ("REPOMON_MCP_AUTONOMY", "autonomous"),
        ],
    )
    .await;

    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({ "name": "merge_lane", "arguments": { "lane_id": lane_id } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        is_error && text.contains("unattended"),
        "merge_lane must be refused in unattended mode, got: {text}"
    );

    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({ "name": "delete_lane", "arguments": { "lane_id": lane_id } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        is_error && text.contains("unattended"),
        "delete_lane must be refused in unattended mode, got: {text}"
    );

    // Reads and non-structural mutations stay available (only caps bound them).
    mcp_request(
        &mut stdin,
        4,
        "tools/call",
        json!({ "name": "fleet_status", "arguments": {} }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(!is_error, "fleet_status must work unattended: {text}");

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

/// One tool call, parsed: the result JSON (or the error text as a string) and whether it is an
/// error.
async fn tool(
    stdin: &mut ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    id: u64,
    name: &str,
    arguments: Value,
) -> (Value, bool) {
    mcp_request(
        stdin,
        id,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
    .await;
    let resp = mcp_read(lines).await;
    let (text, is_error) = tool_result(&resp);
    (
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
        is_error,
    )
}

/// `approval_allow` no longer hands the controller a token to pass back: the daemon holds the
/// rule until a plain local client approves it, and the controller can only watch the outcome.
#[tokio::test]
async fn mcp_stdio_approval_allow_waits_for_a_human() {
    let (sock, mut control, _state_dir) = boot_daemon("approval").await;
    let (_repo_dir, _lane_id) = seed_repo_lane(&mut control).await;

    let (child, mut stdin, mut lines) = init_mcp_child(&sock, &[]).await;
    let (rules, is_error) = tool(&mut stdin, &mut lines, 2, "approval_rules", json!({})).await;
    assert!(!is_error, "approval_rules errored: {rules}");
    assert_eq!(rules["rules"], json!([]));

    let (held, is_error) = tool(
        &mut stdin,
        &mut lines,
        3,
        "approval_allow",
        json!({ "repo": "api", "pattern": "cargo test" }),
    )
    .await;
    assert!(!is_error, "approval_allow errored: {held}");
    assert_eq!(held["pending_approval"], true, "{held}");
    assert_eq!(held["status"], "pending");
    assert!(held.get("confirm_token").is_none() && held.get("token").is_none());
    assert!(
        held["summary"].as_str().unwrap().contains("cargo test"),
        "{held}"
    );
    let instructions = held["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("pending_approval_status"),
        "{instructions}"
    );
    let id = held["approval_id"].as_str().unwrap().to_string();

    let (rules, _) = tool(&mut stdin, &mut lines, 4, "approval_rules", json!({})).await;
    assert_eq!(rules["rules"], json!([]), "holding must not store the rule");
    let (status, _) = tool(
        &mut stdin,
        &mut lines,
        5,
        "pending_approval_status",
        json!({ "id": id }),
    )
    .await;
    assert_eq!(status["status"], "pending", "{status}");

    // A human at the computer approves it on a plain local connection.
    let approved = daemon_call(
        &mut control,
        50,
        "pending_approval.approve",
        Some(json!({ "id": id })),
    )
    .await;
    assert!(approved.error.is_none(), "{:?}", approved.error);

    let (rules, _) = tool(&mut stdin, &mut lines, 6, "approval_rules", json!({})).await;
    let rules = rules["rules"].as_array().unwrap().clone();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["pattern"], json!("cargo test"));
    let (status, _) = tool(
        &mut stdin,
        &mut lines,
        7,
        "pending_approval_status",
        json!({ "id": id }),
    )
    .await;
    assert_eq!(status["status"], "approved", "{status}");

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

/// `delete_lane` and `merge_lane` are held the same way; nothing changes until a human approves.
#[tokio::test]
async fn mcp_stdio_delete_and_merge_wait_for_a_human() {
    let (sock, mut control, _state_dir) = boot_daemon("held").await;
    let (_repo_dir, main_lane) = seed_repo_lane(&mut control).await;
    let lanes = daemon_call(&mut control, 10, "lane.list", None).await;
    let repo_id = lanes.result.unwrap()[0]["repo"]["id"].as_i64().unwrap();
    let created = daemon_call(
        &mut control,
        11,
        "lane.create",
        Some(json!({ "repo_id": repo_id, "branch": "to-delete" })),
    )
    .await;
    let lane_id = created.result.expect("lane.create")["id"].as_i64().unwrap();

    let (child, mut stdin, mut lines) = init_mcp_child(&sock, &[]).await;
    let (held, is_error) = tool(
        &mut stdin,
        &mut lines,
        2,
        "delete_lane",
        json!({ "lane_id": lane_id }),
    )
    .await;
    assert!(!is_error, "delete_lane errored: {held}");
    assert_eq!(held["pending_approval"], true, "{held}");
    let id = held["approval_id"].as_str().unwrap().to_string();
    assert!(
        held["instructions"]
            .as_str()
            .unwrap()
            .contains("Nothing has been deleted"),
        "{held}"
    );
    // Asking again returns the same approval rather than a second one.
    let (again, _) = tool(
        &mut stdin,
        &mut lines,
        3,
        "delete_lane",
        json!({ "lane_id": lane_id }),
    )
    .await;
    assert_eq!(again["approval_id"], json!(id));

    let lane_ids = |v: &Value| -> Vec<i64> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|l| l["id"].as_i64().unwrap())
            .collect()
    };
    let lanes = daemon_call(&mut control, 12, "lane.list", None).await;
    assert!(lane_ids(&lanes.result.unwrap()).contains(&lane_id));

    let (merge, is_error) = tool(
        &mut stdin,
        &mut lines,
        4,
        "merge_lane",
        json!({ "lane_id": main_lane }),
    )
    .await;
    assert!(!is_error, "merge_lane errored: {merge}");
    assert_eq!(merge["pending_approval"], true, "{merge}");

    let approved = daemon_call(
        &mut control,
        13,
        "pending_approval.approve",
        Some(json!({ "id": id })),
    )
    .await;
    assert!(approved.error.is_none(), "{:?}", approved.error);
    let lanes = daemon_call(&mut control, 14, "lane.list", None).await;
    assert!(!lane_ids(&lanes.result.unwrap()).contains(&lane_id));

    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn mcp_stdio_read_only_approvals() {
    let (sock, mut control, _state_dir) = boot_daemon("approval-ro").await;
    let (_repo_dir, _lane_id) = seed_repo_lane(&mut control).await;

    let (child, mut stdin, mut lines) =
        init_mcp_child(&sock, &[("REPOMON_MCP_AUTONOMY", "read-only")]).await;
    mcp_request(
        &mut stdin,
        2,
        "tools/call",
        json!({ "name": "approval_allow", "arguments": { "repo": "a", "pattern": "x y" } }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        is_error && text.contains("read-only"),
        "approval_allow must be refused read-only, got: {text}"
    );
    mcp_request(
        &mut stdin,
        3,
        "tools/call",
        json!({ "name": "approval_rules", "arguments": {} }),
    )
    .await;
    let resp = mcp_read(&mut lines).await;
    let (text, is_error) = tool_result(&resp);
    assert!(
        !is_error,
        "approval_rules (read) must work read-only: {text}"
    );
    shutdown_mcp_child(child, stdin).await;
    let _ = std::fs::remove_file(&sock);
}
