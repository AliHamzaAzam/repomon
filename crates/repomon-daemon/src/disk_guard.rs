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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use repomon_core::protocol::RpcError;
use serde_json::Value;

use crate::{ConnSession, Ctx};

/// The folder the request needs is not answering reads. Clients show this instead of a blank
/// pane; nothing is wrong with the lane's record.
pub const FOLDER_UNAVAILABLE: i64 = -32012;

/// How long a file or git request may run before its caller is told the folder is not
/// answering. Below the 15 s after which clients give up on their own, so they hear the reason.
const DEADLINE: Duration = Duration::from_secs(12);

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

/// How often every lane's folder is asked whether it still answers.
const FOLDER_CHECK: Duration = Duration::from_secs(10);

/// Of `folders`, the ones that do not answer right now. A folder already known to be stuck is
/// answered from memory, and each newly stuck one costs one bounded wait.
async fn not_answering_among(folders: Vec<PathBuf>) -> Vec<PathBuf> {
    tokio::task::spawn_blocking(move || {
        folders
            .into_iter()
            .filter(|folder| !repomon_core::fs_health::responsive(folder))
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// The lanes whose folder stopped answering, or started again, between two checks.
fn lanes_that_changed(lanes: &[(i64, PathBuf)], before: &[PathBuf], now: &[PathBuf]) -> Vec<i64> {
    lanes
        .iter()
        .filter(|(_, folder)| before.contains(folder) != now.contains(folder))
        .map(|(lane, _)| *lane)
        .collect()
}

/// Ask every lane's folder, on a timer, whether it still answers. Without this a folder nobody
/// opens a file in is only found stuck when its cached state runs out, minutes later, and a
/// client that only reads the fleet shows it as current until then.
pub async fn folder_watch(ctx: Arc<Ctx>) {
    let mut tick = tokio::time::interval(FOLDER_CHECK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stuck: Vec<PathBuf> = Vec::new();
    loop {
        tick.tick().await;
        let lanes: Vec<(i64, PathBuf)> = ctx
            .overlay_cache
            .lock()
            .await
            .last_known()
            .map(|(_, lanes)| {
                lanes
                    .iter()
                    .map(|lane| (lane.id, lane.worktree.path.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let now =
            not_answering_among(lanes.iter().map(|(_, folder)| folder.clone()).collect()).await;
        for lane in lanes_that_changed(&lanes, &stuck, &now) {
            fleet_should_know(&ctx, Some(lane)).await;
        }
        stuck = now;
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
        let answers =
            tokio::task::spawn_blocking(move || repomon_core::fs_health::responsive(&probe))
                .await
                .unwrap_or(true);
        if !answers || still_parked(folder) >= MAX_PARKED_PER_FOLDER {
            if !answers {
                fleet_should_know(ctx, lane).await;
            }
            return Err(unavailable(folder));
        }
    }
    if !tree {
        return crate::rpc::dispatch(ctx, sess, method, params).await;
    }

    // A change announces itself with an event, and its caller must hear the answer first: a
    // client that sees "this file changed" before its own save is confirmed takes it for someone
    // else's edit. The answer is only written ahead of the event when the handler runs here, so
    // changes are bounded in place and reads, which announce nothing, are moved off below.
    if CHANGES.contains(&method) {
        return match tokio::time::timeout(DEADLINE, crate::rpc::dispatch(ctx, sess, method, params))
            .await
        {
            Ok(result) => result,
            Err(_) => {
                let folder = folder.unwrap_or_else(|| PathBuf::from(method));
                tracing::warn!(
                    method,
                    folder = %folder.display(),
                    "a file change did not finish in time; its caller was told the folder is not answering"
                );
                fleet_should_know(ctx, lane).await;
                Err(unavailable(&folder))
            }
        };
    }

    // Run where a deadline can leave it: dropping the request would not stop a read that is
    // stuck in the kernel, only lose track of it.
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

    /// A lane nobody opens a file in is still found stuck by the timed check, and found
    /// answering again once it is. A `.git` that is a named pipe with no writer blocks whoever
    /// opens it, which is how a drive that stopped answering behaves.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_folder_that_stops_answering_is_found_by_the_timed_check() {
        let dir = tempfile::tempdir().unwrap();
        let fine = dir.path().join("fine");
        let hung = dir.path().join("hung");
        std::fs::create_dir_all(&fine).unwrap();
        std::fs::create_dir_all(&hung).unwrap();
        let pipe = hung.join(".git");
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());

        let lanes = vec![(1, fine.clone()), (2, hung.clone())];
        let folders = || vec![fine.clone(), hung.clone()];
        let stuck = not_answering_among(folders()).await;
        assert_eq!(stuck, vec![hung.clone()]);
        assert_eq!(lanes_that_changed(&lanes, &[], &stuck), vec![2]);
        assert!(lanes_that_changed(&lanes, &stuck, &stuck).is_empty());

        // Release the parked read, as the drive coming back would.
        let writer = std::fs::OpenOptions::new().write(true).open(&pipe).unwrap();
        drop(writer);
        let mut now = stuck.clone();
        for _ in 0..50 {
            now = not_answering_among(folders()).await;
            if now.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(now.is_empty(), "still stuck after release: {now:?}");
        assert_eq!(lanes_that_changed(&lanes, &stuck, &now), vec![2]);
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
}
