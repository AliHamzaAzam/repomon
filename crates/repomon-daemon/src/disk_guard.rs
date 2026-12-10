//! Keeps a request that reads one worktree's files from holding up anything else.
//!
//! A worktree can sit on a drive that has stopped answering. A read of it neither fails nor
//! returns, so the request never completes. Left alone, that request stayed at the head of its
//! connection's ordered chain for good, and every later request on the connection queued behind
//! it: selecting one lane in the desktop app was enough to take git status, new terminals and
//! approvals away from every other lane.
//!
//! Three things here stop that. These requests are ordered per worktree rather than with the
//! fleet ([`scope`]). A folder already known not to answer is refused at once, before any thread
//! is spent on it. And a request that does start is given a deadline: past it the caller gets an
//! explicit error, while the read itself is left to finish, with at most
//! [`MAX_PARKED_PER_FOLDER`] of them parked on one folder at a time.
//!
//! A folder whose health probe has not answered yet, as on a machine whose CPU is saturated, is
//! not refused: that is no evidence against it. A file request goes ahead under its deadline,
//! which is what bounds it if the folder does turn out to be stuck. A request that starts a
//! process, which has no deadline of its own, first waits up to [`DEADLINE`] for the verdict.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use repomon_core::fs_health::Health;
use repomon_core::protocol::RpcError;
use serde_json::Value;

use crate::{ConnSession, Ctx};

/// The folder the request needs is not answering reads. Clients show this instead of a blank
/// pane; nothing is wrong with the lane's record.
pub const FOLDER_UNAVAILABLE: i64 = -32012;

/// How long a file or git request may run before its caller is told the folder is not
/// answering. Below the 15 s after which clients give up on their own, so they hear the reason.
const DEADLINE: Duration = Duration::from_secs(12);
/// How long a request that starts something in a folder waits for the folder check to settle.
/// These requests are ordered with the fleet on their connection, so the wait is kept short: a
/// folder still undecided after it is served, and only one judged stuck is refused.
const SETTLE_WAIT: Duration = Duration::from_secs(3);

/// Requests left running on one folder after their callers were answered. One: a request that
/// outlived its deadline is the evidence that the folder is not answering, and the next is
/// refused at once instead of waiting out a deadline of its own (two used to be allowed, so a
/// second click cost another 12 seconds). The refusals stop when that request ends, which is
/// when the folder answers again, so recovery is as prompt as before. The cost is that a request
/// which is merely slow, past the deadline on a healthy folder, holds off the lane's other file
/// requests until it finishes.
const MAX_PARKED_PER_FOLDER: usize = 1;

/// Requests that read or write files under one worktree (or run git in it), and touch nothing a
/// fleet or store request could observe. Their order matters only against each other.
const TREE_METHODS: [&str; 14] = [
    "file.list",
    "file.read",
    "file.read_raw",
    "file.diff_base",
    "file.write",
    "file.index",
    "file.create",
    "file.rename",
    "file.delete",
    "file.search",
    "lane.diff",
    "commit.show",
    "commit.recent",
    "fs.browse",
];

/// The tree methods that change the worktree, each of which broadcasts `event.file.changed`.
const CHANGES: [&str; 4] = ["file.write", "file.create", "file.rename", "file.delete"];

/// Requests that start a process in the lane's folder. They stay ordered with the fleet, but a
/// shell or agent started in a folder that does not answer never draws a prompt, so they are
/// refused with the reason instead.
const STARTS_IN_FOLDER: [&str; 2] = ["terminal.open", "agent.spawn"];

fn lane_of(params: &Option<Value>) -> Option<i64> {
    params.as_ref()?.get("lane_id")?.as_i64()
}

fn repo_of(params: &Option<Value>) -> Option<i64> {
    params.as_ref()?.get("repo_id")?.as_i64()
}

/// The ordering scope of a worktree request: the lane or repo it names, or the method itself
/// when it names neither. `None` for every other request.
pub fn scope(method: &str, params: &Option<Value>) -> Option<String> {
    if !TREE_METHODS.contains(&method) {
        return None;
    }
    Some(match (lane_of(params), repo_of(params)) {
        (Some(lane), _) => format!("lane-{lane}"),
        (None, Some(repo)) => format!("repo-{repo}"),
        (None, None) => method.to_string(),
    })
}

type Parked = Mutex<HashMap<PathBuf, Vec<tokio::task::JoinHandle<()>>>>;

fn parked() -> &'static Parked {
    static PARKED: OnceLock<Parked> = OnceLock::new();
    PARKED.get_or_init(Default::default)
}

/// How many earlier requests are still running on `folder`, forgetting the ones that ended.
fn still_parked(folder: &Path) -> usize {
    let mut parked = parked().lock().unwrap_or_else(|e| e.into_inner());
    let Some(handles) = parked.get_mut(folder) else {
        return 0;
    };
    handles.retain(|handle| !handle.is_finished());
    let running = handles.len();
    if running == 0 {
        parked.remove(folder);
    }
    running
}

/// Whether a request on `folder` is still waiting for it to answer.
pub fn not_answering(folder: &Path) -> bool {
    still_parked(folder) > 0
}

/// A lane's folder has just been found not to answer. The fleet is told now: its next read marks
/// the lane as shown from memory, where the lane's own cached state would not have been looked at
/// again for minutes.
async fn fleet_should_know(ctx: &Ctx, lane: Option<i64>) {
    ctx.invalidate_overlay().await;
    if let Some(lane_id) = lane {
        ctx.broadcast(
            "event.lane.changed",
            serde_json::json!({ "lane_id": lane_id }),
        );
    }
}

fn unavailable(folder: &Path) -> RpcError {
    RpcError::new(
        FOLDER_UNAVAILABLE,
        unavailable_message(folder, cfg!(target_os = "macos")),
    )
}

/// What the person is told. On a Mac a read of a removable drive, Downloads, Documents or the
/// Desktop waits for as long as a privacy prompt goes unanswered, which looks exactly like a dead
/// drive from here, so the message names that too. The daemon says it, not the client: it is the
/// daemon's machine the folder is on.
fn unavailable_message(folder: &Path, macos: bool) -> String {
    let mut message = format!(
        "{} is not answering. The drive it is on may be disconnected or asleep.",
        folder.display()
    );
    if macos {
        message.push_str(
            " macOS may also be waiting for you to allow access: look for a prompt, or check \
             System Settings > Privacy & Security > Files and Folders.",
        );
    }
    message
}

/// The folder a request works in, from the store alone: nothing here may touch the folder.
async fn folder_of(ctx: &Ctx, params: &Option<Value>) -> Option<PathBuf> {
    if let Some(lane) = lane_of(params) {
        return ctx.lanes.focus(lane).await.ok();
    }
    if let Some(repo) = repo_of(params) {
        return ctx.store.get_repo(repo).await.ok().map(|repo| repo.path);
    }
    // `fs.browse` names a directory outright.
    let path = params.as_ref()?.get("path")?.as_str()?;
    Some(PathBuf::from(path))
}

struct ParkOnCancel<T: Send + 'static> {
    folder: PathBuf,
    handle: Option<tokio::task::JoinHandle<T>>,
}

impl<T: Send + 'static> Drop for ParkOnCancel<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            if !handle.is_finished() {
                let task = tokio::spawn(async move {
                    let _ = handle.await;
                });
                parked()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(self.folder.clone())
                    .or_default()
                    .push(task);
            }
        }
    }
}

/// Run blocking work for `folder` on the blocking pool, parking the handle in [`parked`] if the
/// caller's future is dropped before completion (for example, when [`dispatch`] times out).
pub async fn run_blocking_in_folder<T: Send + 'static>(
    folder: PathBuf,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let mut guard = ParkOnCancel {
        folder,
        handle: Some(tokio::task::spawn_blocking(f)),
    };
    let res = guard.handle.as_mut().expect("handle present").await;
    guard.handle = None;
    res
}

/// Whether a request is refused at once for what the folder's probe says. Only a folder found
/// hung is: one not answered yet is no evidence against it.
fn refuses(health: Health) -> bool {
    health == Health::Hung
}

/// [`crate::rpc::dispatch`], with worktree requests bounded as the module describes. Every other
/// request passes straight through.
pub async fn dispatch(
    ctx: &Arc<Ctx>,
    sess: &Arc<ConnSession>,
    method: &str,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let tree = TREE_METHODS.contains(&method);
    if !tree && !STARTS_IN_FOLDER.contains(&method) {
        return crate::rpc::dispatch(ctx, sess, method, params).await;
    }
    let lane = lane_of(&params);
    let folder = folder_of(ctx, &params).await;
    if let Some(folder) = &folder {
        let probe = folder.clone();
        let health = tokio::task::spawn_blocking(move || {
            if tree {
                repomon_core::fs_health::health(&probe)
            } else {
                repomon_core::fs_health::settle(&probe, SETTLE_WAIT)
            }
        })
        .await
        .unwrap_or(Health::NotYet);
        if refuses(health) || still_parked(folder) >= MAX_PARKED_PER_FOLDER {
            if refuses(health) {
                fleet_should_know(ctx, lane).await;
            }
            return Err(unavailable(folder));
        }
    }
    if !tree {
        return crate::rpc::dispatch(ctx, sess, method, params).await;
    }

    // Changes run inline on the connection task so the RPC response always precedes
    // `event.file.changed`. Their blocking file I/O uses `run_blocking_in_folder`, which parks
    // an unfinished handle in `parked()` if `timeout` drops the future.
    if CHANGES.contains(&method) {
        let folder = folder.unwrap_or_else(|| PathBuf::from(method));
        return match tokio::time::timeout(DEADLINE, crate::rpc::dispatch(ctx, sess, method, params))
            .await
        {
            Ok(result) => result,
            Err(_) => {
                tracing::warn!(
                    method,
                    folder = %folder.display(),
                    is_change = true,
                    "a file request did not finish in time; its caller was told the folder is not answering"
                );
                fleet_should_know(ctx, lane).await;
                let mut err = unavailable(&folder);
                err.message.push_str(
                    " The write may still finish if the drive recovers; reload before retrying.",
                );
                Err(err)
            }
        };
    }

    // Run reads where a deadline can leave them: dropping a future does not stop a read stuck in
    // the kernel, only loses track of it. Recording timed-out tasks in `parked()` caps blocked
    // threads per folder.
    let (answer, answered) = tokio::sync::oneshot::channel();
    let task = {
        let ctx = ctx.clone();
        let sess = sess.clone();
        let method = method.to_string();
        tokio::spawn(async move {
            let _ = answer.send(crate::rpc::dispatch(&ctx, &sess, &method, params).await);
        })
    };
    match tokio::time::timeout(DEADLINE, answered).await {
        Ok(Ok(result)) => result,
        // The handler panicked; the task is gone and holds nothing.
        Ok(Err(_)) => Err(RpcError::internal(format!("{method} failed"))),
        Err(_) => {
            let folder = folder.unwrap_or_else(|| PathBuf::from(method));
            tracing::warn!(
                method,
                folder = %folder.display(),
                is_change = false,
                "a file request did not finish in time; its caller was told the folder is not answering"
            );
            parked()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(folder.clone())
                .or_default()
                .push(task);
            fleet_should_know(ctx, lane).await;
            Err(unavailable(&folder))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_privacy_prompt_hint_is_for_macos_only() {
        let folder = Path::new("/Volumes/Epoch/repo");
        let elsewhere = unavailable_message(folder, false);
        assert!(elsewhere.starts_with("/Volumes/Epoch/repo is not answering."));
        assert!(!elsewhere.contains("macOS"));
        let on_a_mac = unavailable_message(folder, true);
        assert!(on_a_mac.starts_with(&elsewhere));
        assert!(on_a_mac.contains("Privacy & Security > Files and Folders"));
    }

    #[test]
    fn worktree_requests_are_scoped_to_what_they_name() {
        assert_eq!(
            scope("file.list", &Some(json!({ "lane_id": 7 }))).as_deref(),
            Some("lane-7")
        );
        assert_eq!(
            scope("commit.recent", &Some(json!({ "repo_id": 3 }))).as_deref(),
            Some("repo-3")
        );
        assert_eq!(scope("fs.browse", &None).as_deref(), Some("fs.browse"));
        // Fleet and store requests keep the fleet chain, and so do the two that only start a
        // process in the folder.
        for method in ["lane.create", "config.set", "terminal.open", "agent.spawn"] {
            assert_eq!(scope(method, &Some(json!({ "lane_id": 7 }))), None);
        }
    }

    /// A folder whose probe has not answered yet is served; one found hung is refused with
    /// [`FOLDER_UNAVAILABLE`].
    #[tokio::test]
    async fn only_a_hung_folder_is_refused() {
        use repomon_core::fs_health::force_health;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("lane");
        std::fs::create_dir(&folder).unwrap();
        let ctx = Ctx::new_with_paths(
            repomon_core::Store::open_in_memory().unwrap(),
            repomon_core::Config::default(),
            None,
            dir.path().join("config"),
            dir.path().join("notes"),
        );
        let sess = ctx.open_session(crate::ConnKind::Local).await;
        let browse = || Some(json!({ "path": folder.to_string_lossy() }));

        assert!(!refuses(Health::Answered));
        assert!(!refuses(Health::NotYet));
        assert!(refuses(Health::Hung));

        for health in [Health::Answered, Health::NotYet] {
            force_health(&folder, Some(health));
            let answer = dispatch(&ctx, &sess, "fs.browse", browse()).await;
            assert!(answer.is_ok(), "{health:?} was refused: {answer:?}");
        }

        force_health(&folder, Some(Health::Hung));
        let refused = dispatch(&ctx, &sess, "fs.browse", browse())
            .await
            .expect_err("a hung folder was served");
        assert_eq!(refused.code, FOLDER_UNAVAILABLE);
        force_health(&folder, None);
    }

    #[tokio::test]
    async fn timed_out_blocking_change_is_counted_as_parked_until_it_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let fut = run_blocking_in_folder(folder.clone(), move || {
            let _ = started_tx.send(());
            let _ = rx.recv();
        });
        let timed_out = tokio::time::timeout(Duration::from_millis(50), fut).await;
        assert!(timed_out.is_err());
        let _ = started_rx.await;
        assert!(not_answering(&folder));
        assert_eq!(still_parked(&folder), 1);

        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while still_parked(&folder) > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("parked task never drained");
        assert_eq!(still_parked(&folder), 0);
        assert!(!not_answering(&folder));
    }
}
