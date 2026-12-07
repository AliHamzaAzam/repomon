//! The real daemon binary must exit when asked to, whatever is still running inside it.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("run git");
    assert!(done.status.success(), "git {args:?}: {done:?}");
}

/// One request on its own connection, answered or not within `wait`.
fn call(
    sock: &Path,
    method: &str,
    params: serde_json::Value,
    wait: Duration,
) -> Option<serde_json::Value> {
    let mut stream = UnixStream::connect(sock).ok()?;
    stream.set_read_timeout(Some(wait)).ok()?;
    let body = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
    }))
    .unwrap();
    stream.write_all(&(body.len() as u32).to_le_bytes()).ok()?;
    stream.write_all(&body).ok()?;
    loop {
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).ok()?;
        let mut frame = vec![0u8; u32::from_le_bytes(len) as usize];
        stream.read_exact(&mut frame).ok()?;
        let message: serde_json::Value = serde_json::from_slice(&frame).ok()?;
        if message.get("id").and_then(|id| id.as_u64()) == Some(1) {
            return Some(message);
        }
    }
}

/// A worktree on a drive that stopped answering leaves a read inside the daemon that never
/// returns (a named pipe with no writer stands in for the drive). `daemon.shutdown` must still
/// end the process: it used to close the socket and then wait on that read for ever.
#[test]
fn the_daemon_exits_on_shutdown_while_a_read_is_stuck() {
    let root = tempfile::tempdir().unwrap();
    let at = |name: &str| root.path().join(name);
    for dir in ["home", "cfg/repomon", "run", "data", "repo"] {
        std::fs::create_dir_all(at(dir)).unwrap();
    }
    let session = format!("shut{}", std::process::id());
    std::fs::write(
        at("cfg/repomon/config.toml"),
        format!("tmux_session = \"{session}\"\n"),
    )
    .unwrap();

    let repo = at("repo");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a"), "a").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "a"]);
    let hung = at("hung");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "hung",
            hung.to_str().unwrap(),
        ],
    );
    let index = repo.join(".git/worktrees/hung/index");
    std::fs::remove_file(&index).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&index)
            .status()
            .unwrap()
            .success(),
        "mkfifo"
    );

    let sock = at("d.sock");
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_repomond"))
        .arg("--socket")
        .arg(&sock)
        .env("HOME", at("home"))
        .env("XDG_CONFIG_HOME", at("cfg"))
        .env("XDG_RUNTIME_DIR", at("run"))
        .env("REPOMON_DATA_DIR", at("data"))
        .env_remove("XDG_DATA_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start repomond");
    let up = Instant::now();
    while !sock.exists() && up.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
    }

    let wait = Duration::from_secs(40);
    let added = call(&sock, "repo.add", serde_json::json!({ "path": repo }), wait);
    assert!(
        added.as_ref().is_some_and(|a| a.get("error").is_none()),
        "repo.add: {added:?}"
    );
    // Starts the read of the hung worktree.
    assert!(call(&sock, "lane.list", serde_json::Value::Null, wait).is_some());
    // The daemon may close the connection before the answer is written.
    let asked = Instant::now();
    let _ = call(&sock, "daemon.shutdown", serde_json::Value::Null, wait);

    let mut exited = None;
    while asked.elapsed() < Duration::from_secs(15) {
        if let Some(status) = daemon.try_wait().unwrap() {
            exited = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let took = asked.elapsed();
    if exited.is_none() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    let _ = Command::new("tmux")
        .args(["-L", &session, "kill-server"])
        .output();
    // Let the parked read go, so nothing outlives the test.
    let _ = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&index);
    assert!(
        exited.is_some(),
        "the daemon was still running {took:?} after daemon.shutdown"
    );
}
