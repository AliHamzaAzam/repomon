//! Materializes repository/worktree joins as lanes and manages their worktree lifecycle; agent
//! sessions are overlaid by the daemon.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::git::{reader, worktree};
use crate::model::{CreateLaneParams, Lane, LaneId, Repo, RepoId, Worktree, WorktreeState};
use crate::process::background_command;
use crate::store::Store;

fn join_err(e: tokio::task::JoinError) -> Error {
    Error::Other(format!("task failed: {e}"))
}

fn null_oid() -> gix::ObjectId {
    gix::ObjectId::null(gix::hash::Kind::Sha1)
}

/// Whether two paths name the same folder. Blocking: never call it on an async worker.
fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    // Resolving a path on a drive that has stopped answering never returns, so a path whose
    // folder has not answered yet is compared as it was last resolved.
    match (
        crate::fs_health::canonical(a),
        crate::fs_health::canonical(b),
    ) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// [`same_path`] on the blocking pool, for async callers.
async fn same_path_off_runtime(a: &Path, b: &Path) -> Result<bool> {
    let (a, b) = (a.to_path_buf(), b.to_path_buf());
    tokio::task::spawn_blocking(move || same_path(&a, &b))
        .await
        .map_err(join_err)
}

/// Refresh clean cached state eventually for changes outside watcher coverage, with per-list caps
/// to avoid synchronized walks.
const STATE_TTL: Duration = Duration::from_secs(180);
/// Debounce watcher bursts longer than the clients’ poll interval to avoid a full status walk on
/// every poll of an active worktree.
const DIRTY_DEBOUNCE: Duration = Duration::from_millis(2500);
/// How long a repo's cached `git worktree list` stays valid. Worktrees change only on lane
/// create/delete (which clear the cache) or external `git worktree` ops; this TTL bounds the
/// latter while sparing a git subprocess per repo on every overlay.
const WORKTREES_TTL: Duration = Duration::from_secs(10);

/// How long a fleet listing waits for one repo's `git worktree list`. The call has its own
/// deadline, but a git stuck reading a hung drive cannot be killed, so the wait is bounded here
/// as well.
const LISTING_WAIT: Duration = Duration::from_secs(12);
/// How long a fleet listing waits for the worktree walks it started. A walk that takes longer
/// keeps running and fills the cache for the next listing.
const WALK_WAIT: Duration = Duration::from_secs(5);

/// Blocking reads still running, by path, with when each started and where its answer will
/// appear. A read that never returns is not started again on every poll, and a caller that
/// arrives while one is running waits for that one rather than going without.
type InFlight<T> = Arc<
    Mutex<
        HashMap<
            PathBuf,
            (
                tokio::time::Instant,
                tokio::sync::watch::Receiver<Option<T>>,
            ),
        >,
    >,
>;

/// A read some caller started: when, and the channel its answer arrives on.
struct Pending<T> {
    started: tokio::time::Instant,
    answer: tokio::sync::watch::Receiver<Option<T>>,
}

impl<T: Clone> Pending<T> {
    /// The answer, if it arrives within `wait` of the read's start. The wait runs from the
    /// start, not from when this caller joined: a read already older than that is stuck, and
    /// waiting on it again would make every listing as slow as the stuck drive.
    async fn within(mut self, wait: Duration) -> Option<T> {
        let seen =
            tokio::time::timeout_at(self.started + wait, self.answer.wait_for(Option::is_some))
                .await
                .ok()?
                // The sender went away without an answer: the read panicked.
                .ok()?;
        seen.clone()
    }
}

/// Start `work` for `path` on the blocking pool, or join the one already running for the same
/// path. The path is released when the work ends, however late that is.
fn start_or_join<T: Clone + Send + Sync + 'static>(
    in_flight: &InFlight<T>,
    path: &Path,
    work: impl FnOnce() -> T + Send + 'static,
) -> Pending<T> {
    let mut running = in_flight.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((started, answer)) = running.get(path) {
        return Pending {
            started: *started,
            answer: answer.clone(),
        };
    }
    let started = tokio::time::Instant::now();
    let (tx, answer) = tokio::sync::watch::channel(None);
    running.insert(path.to_path_buf(), (started, answer.clone()));
    drop(running);

    /// Releases the path however the work ends, a panic included.
    struct Release<T>(InFlight<T>, PathBuf);
    impl<T> Drop for Release<T> {
        fn drop(&mut self) {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.1);
        }
    }
    let release = Release(in_flight.clone(), path.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let out = work();
        drop(release);
        tx.send_replace(Some(out));
    });
    Pending { started, answer }
}

fn no_answer(what: &str, path: &Path) -> Error {
    Error::Other(format!("{what} of {} has not answered", path.display()))
}

/// A cached worktree git-state: when it was last walked, whether the watcher has flagged it dirty
/// since, and the state itself.
struct StateEntry {
    walked_at: Instant,
    dirty: bool,
    state: WorktreeState,
}

/// One repo's `git worktree list` as last read successfully.
#[derive(Clone)]
struct CachedListing {
    at: Instant,
    /// Cleared when a lane was created or deleted elsewhere: the listing must be read again, but
    /// it is still the best answer if that read fails.
    fresh: bool,
    /// A failed re-read is already logged; say it once per outage, not once per poll.
    failing: bool,
    entries: Vec<worktree::WorktreeEntry>,
}

/// Per-repo cache of `git worktree list` results, keyed by repo path.
type WorktreeCache = Arc<Mutex<HashMap<PathBuf, CachedListing>>>;

/// What one repo contributes to a fleet listing.
#[derive(Debug, PartialEq, Eq)]
enum Listing {
    /// Read from git just now, or from the cache inside its TTL. Authoritative.
    Current(Vec<worktree::WorktreeEntry>),
    /// The read failed, so this is the previous listing. Good enough to keep the repo's lanes on
    /// screen, never good enough to delete anything on.
    LastKnown(Vec<worktree::WorktreeEntry>),
    /// The read failed and there is no previous listing.
    Unknown,
}

/// Whether a worktree whose state could not be read is offered for pruning. Only when the lane
/// is current: one shown from memory may sit on a drive that was unplugged, and pruning it would
/// throw away a worktree that is still there.
fn placeholder_is_prunable(shown_from_memory: bool) -> bool {
    !shown_from_memory
}

/// True only for a path that answered and is not there. Blocking.
fn worktree_is_gone(path: &Path) -> bool {
    crate::fs_health::responsive(path) && !path.exists()
}

/// Of the cached worktrees of repos whose listing failed, the ones still to be shown. Blocking.
///
/// A repo whose own folder is gone while its listing fails is far more likely on a drive that was
/// removed than deleted, and the two cannot be told apart. All its lanes stay, shown as last
/// known, so the agents in them do not drop off every screen until the drive is back. Otherwise
/// only a worktree that answered and is not there is dropped.
fn worktrees_still_shown(repos: Vec<(PathBuf, Vec<PathBuf>)>) -> Vec<PathBuf> {
    repos
        .into_iter()
        .flat_map(|(repo, paths)| {
            let repo_gone = worktree_is_gone(&repo);
            paths
                .into_iter()
                .filter(move |p| repo_gone || !worktree_is_gone(p))
        })
        .collect()
}

/// A failed `git worktree list` is not an empty repo. Fall back to the last listing that
/// succeeded, minus worktrees whose directory has since gone, so a removed lane cannot return.
fn listing_after_read(
    read: Result<Vec<worktree::WorktreeEntry>>,
    last_known: Option<&[worktree::WorktreeEntry]>,
    exists: impl Fn(&Path) -> bool,
) -> Listing {
    match (read, last_known) {
        (Ok(entries), _) => Listing::Current(entries),
        (Err(_), Some(entries)) => Listing::LastKnown(
            entries
                .iter()
                .filter(|entry| exists(&entry.path))
                .cloned()
                .collect(),
        ),
        (Err(_), None) => Listing::Unknown,
    }
}

/// Cache the persisted worktree signature to avoid redundant writes during polling.
type WtSig = (RepoId, Option<String>, gix::ObjectId, bool, String);

/// Cached `list` bookkeeping per worktree path: change signature, the persisted row, and lane id.
type WtCache = Arc<Mutex<HashMap<PathBuf, (WtSig, Worktree, LaneId)>>>;

/// Manages lanes across all registered repos.
#[derive(Clone)]
pub struct Lanes {
    store: Store,
    config: Config,
    /// Share cached worktree state across handlers so watcher invalidations reach every clone.
    state_cache: Arc<Mutex<HashMap<PathBuf, StateEntry>>>,
    /// Per-repo `git worktree list` cache (keyed by repo path), so a repo's worktrees aren't
    /// re-enumerated with a git subprocess on every overlay. Cleared by create/delete; otherwise
    /// bounded by [`WORKTREES_TTL`]. Shared across clones via `Arc`.
    worktrees_cache: WorktreeCache,
    /// Cache persisted worktree signatures and lane IDs to avoid redundant writes during polling.
    wt_cache: WtCache,
    /// Last-pruned keep-set per repo, so the store only checks for removed worktrees when
    /// the repo's worktree set changes.
    prune_cache: Arc<Mutex<HashMap<RepoId, Vec<String>>>>,
    /// Repos whose `git worktree list` is still running.
    listing_in_flight: InFlight<std::result::Result<Vec<worktree::WorktreeEntry>, String>>,
    /// Worktrees whose state walk is still running.
    walk_in_flight: InFlight<std::result::Result<WorktreeState, String>>,
}

impl Lanes {
    pub fn new(store: Store, config: Config) -> Self {
        Self {
            store,
            config,
            state_cache: Arc::new(Mutex::new(HashMap::new())),
            worktrees_cache: Arc::new(Mutex::new(HashMap::new())),
            wt_cache: Arc::new(Mutex::new(HashMap::new())),
            prune_cache: Arc::new(Mutex::new(HashMap::new())),
            listing_in_flight: Default::default(),
            walk_in_flight: Default::default(),
        }
    }

    /// Enumerate every lane across all repos, with live worktree state.
    pub async fn list(&self) -> Result<Vec<Lane>> {
        let repos = self.store.list_repos().await?;
        let metas = self.store.list_lane_meta().await?;

        // Cache worktree listings to avoid forking git for every overlay; run cache misses in
        // parallel. The flag says whether the listing is authoritative (see `Listing`).
        let mut repo_entries: Vec<(Repo, Vec<worktree::WorktreeEntry>, bool)> = Vec::new();
        let mut wt_misses: Vec<Repo> = Vec::new();
        {
            let cache = self
                .worktrees_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for repo in repos {
                match cache.get(&repo.path) {
                    Some(cached) if cached.fresh && cached.at.elapsed() < WORKTREES_TTL => {
                        repo_entries.push((repo, cached.entries.clone(), true));
                    }
                    _ => wt_misses.push(repo),
                }
            }
        }
        let wt_handles: Vec<_> = wt_misses
            .iter()
            .map(|repo| {
                let rp = repo.path.clone();
                let cache = self.worktrees_cache.clone();
                start_or_join(&self.listing_in_flight, &repo.path, move || {
                    let read = worktree::list(&rp);
                    // Recorded here as well, so a listing that answers after this call stopped
                    // waiting is still there for the next one.
                    if let Ok(entries) = &read {
                        cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
                            rp,
                            CachedListing {
                                at: Instant::now(),
                                fresh: true,
                                failing: false,
                                entries: entries.clone(),
                            },
                        );
                    }
                    read.map_err(|e| e.to_string())
                })
            })
            .collect();
        // One repo on a drive that stopped answering must not hold up every other repo's lanes:
        // past the deadline it is treated like any other failed read.
        let mut wt_fresh = Vec::with_capacity(wt_handles.len());
        for (repo, pending) in wt_misses.iter().zip(wt_handles) {
            wt_fresh.push(match pending.within(LISTING_WAIT).await {
                Some(read) => read.map_err(Error::Other),
                None => Err(no_answer("the worktree listing", &repo.path)),
            });
        }
        // Pre-probe existence for failed reads off the async runtime and outside `worktrees_cache`
        // so a hung drive never blocks a Tokio worker or holds the cache mutex across a 1.5 s probe.
        let probe_paths: Vec<(PathBuf, Vec<PathBuf>)> = {
            let cache = self
                .worktrees_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            wt_misses
                .iter()
                .zip(wt_fresh.iter())
                .filter_map(|(repo, read)| {
                    if read.is_err() {
                        cache.get(&repo.path).map(|c| {
                            (
                                repo.path.clone(),
                                c.entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>(),
                            )
                        })
                    } else {
                        None
                    }
                })
                .collect()
        };
        let alive_paths: std::collections::HashSet<PathBuf> = if probe_paths.is_empty() {
            std::collections::HashSet::new()
        } else {
            tokio::task::spawn_blocking(move || {
                // Only a path that answered may be looked at; one that has not answered yet, or
                // has stopped answering, is not known to be gone.
                worktrees_still_shown(probe_paths).into_iter().collect()
            })
            .await
            .unwrap_or_default()
        };
        {
            let mut cache = self
                .worktrees_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (repo, read) in wt_misses.into_iter().zip(wt_fresh) {
                let failure = read.as_ref().err().map(ToString::to_string);
                let cached = cache.get(&repo.path);
                let already_reported = cached.is_some_and(|c| c.failing);
                // A worktree on a drive that stopped answering is not known to be gone.
                let listing = listing_after_read(read, cached.map(|c| c.entries.as_slice()), |p| {
                    alive_paths.contains(p)
                });
                match listing {
                    Listing::Current(entries) => {
                        cache.insert(
                            repo.path.clone(),
                            CachedListing {
                                at: Instant::now(),
                                fresh: true,
                                failing: false,
                                entries: entries.clone(),
                            },
                        );
                        repo_entries.push((repo, entries, true));
                    }
                    // One failed git call (a timeout on a starved machine, no process slot) must
                    // not take the repo's lanes, and every agent in them, off the screen. The
                    // cache entry keeps its age, so the next call reads again.
                    Listing::LastKnown(entries) => {
                        if !already_reported {
                            tracing::warn!(
                                repo = %repo.path.display(),
                                error = failure.as_deref().unwrap_or_default(),
                                "git worktree list failed; showing this repo's last known lanes"
                            );
                        }
                        if let Some(cached) = cache.get_mut(&repo.path) {
                            cached.failing = true;
                        }
                        repo_entries.push((repo, entries, false));
                    }
                    // A repo that's gone missing on disk shouldn't sink the whole fleet view.
                    Listing::Unknown => {
                        tracing::debug!(
                            repo = %repo.path.display(),
                            error = failure.as_deref().unwrap_or_default(),
                            "git worktree list failed and no earlier listing exists"
                        );
                    }
                }
            }
        }

        // Pre-compute `is_main` (`same_path`) off the async runtime because it calls
        // `fs_health::responsive` and `canonicalize()`.
        let main_pairs: Vec<(PathBuf, PathBuf)> = repo_entries
            .iter()
            .flat_map(|(repo, entries, _)| {
                entries
                    .iter()
                    .filter(|e| !e.bare)
                    .map(|e| (e.path.clone(), repo.path.clone()))
            })
            .collect();
        let is_main_map: std::collections::HashMap<(PathBuf, PathBuf), bool> =
            tokio::task::spawn_blocking(move || {
                main_pairs
                    .into_iter()
                    .map(|(entry_path, repo_path)| {
                        let same = same_path(&entry_path, &repo_path);
                        ((entry_path, repo_path), same)
                    })
                    .collect()
            })
            .await
            .unwrap_or_default();

        let mut pending = Vec::new();
        // Repos whose lanes come from an earlier listing because this one failed.
        let mut not_current = std::collections::HashSet::new();
        for (repo, entries, authoritative) in repo_entries {
            if !authoritative {
                not_current.insert(repo.id);
            }
            let mut keep = Vec::new();
            for entry in entries {
                if entry.bare {
                    continue;
                }
                keep.push(entry.path.to_string_lossy().into_owned());

                let is_main = is_main_map
                    .get(&(entry.path.clone(), repo.path.clone()))
                    .copied()
                    .unwrap_or_else(|| entry.path == repo.path);
                let name = entry
                    .path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "?".to_string());
                let head = entry.head.unwrap_or_else(null_oid);

                // Skip the DB writes (worktree upsert + lane get-or-create) when this worktree is
                // unchanged since the last list - both commit a WAL frame even when nothing changes.
                let sig: WtSig = (repo.id, entry.branch.clone(), head, is_main, name.clone());
                let cached = {
                    let cache = self.wt_cache.lock().unwrap_or_else(|e| e.into_inner());
                    cache
                        .get(&entry.path)
                        .filter(|(s, _, _)| *s == sig)
                        .map(|(_, w, lid)| (w.clone(), *lid))
                };
                let (wt, lane_id) = match cached {
                    Some(pair) => pair,
                    None => {
                        let w = self
                            .store
                            .upsert_worktree(
                                repo.id,
                                entry.path.clone(),
                                entry.branch.clone(),
                                head,
                                is_main,
                                name,
                            )
                            .await?;
                        let lid = self
                            .store
                            .get_or_create_lane(repo.id, entry.path.to_string_lossy().into_owned())
                            .await?;
                        self.wt_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(entry.path.clone(), (sig, w.clone(), lid));
                        (w, lid)
                    }
                };

                pending.push((repo.clone(), entry, wt, lane_id, head));
            }

            // Never prune on a last-known listing: a failed probe is not evidence that a worktree
            // was removed, and a pruned row is gone from the store for good.
            if !authoritative {
                continue;
            }
            // Only prune when this repo's worktree set changed; an unchanged DELETE still commits.
            let prune_needed = {
                let mut cache = self.prune_cache.lock().unwrap_or_else(|e| e.into_inner());
                match cache.get(&repo.id) {
                    Some(prev) if *prev == keep => false,
                    _ => {
                        cache.insert(repo.id, keep.clone());
                        true
                    }
                }
            };
            if prune_needed {
                self.store.prune_worktrees(repo.id, keep).await?;
            }
        }

        // Cap expired-state refreshes to avoid synchronized full-worktree walks; watcher
        // invalidations refresh changed worktrees independently of transcript activity.
        const WALK_CAP: usize = 2;
        let mut states: Vec<Option<Result<WorktreeState>>> = std::iter::repeat_with(|| None)
            .take(pending.len())
            .collect();
        let mut must_walk: Vec<usize> = Vec::new(); // first-seen or watcher-invalidated
        let mut stale: Vec<(usize, Instant)> = Vec::new(); // clean but past the TTL (reusable)
        {
            let cache = self.state_cache.lock().unwrap_or_else(|e| e.into_inner());
            for (i, (_, entry, _, _, _)) in pending.iter().enumerate() {
                match cache.get(&entry.path) {
                    None => must_walk.push(i),

                    Some(e) if e.dirty && e.walked_at.elapsed() >= DIRTY_DEBOUNCE => {
                        must_walk.push(i)
                    }
                    // Dirty but walked very recently → reuse and refresh via the capped stale path,
                    // so an fsevents firehose can't force a fresh walk on every single event.
                    Some(e) if e.dirty => {
                        states[i] = Some(Ok(e.state.clone()));
                        stale.push((i, e.walked_at));
                    }
                    Some(e) if e.walked_at.elapsed() < STATE_TTL => {
                        states[i] = Some(Ok(e.state.clone()));
                    }
                    Some(e) => {
                        states[i] = Some(Ok(e.state.clone())); // reuse for now…
                        stale.push((i, e.walked_at)); // …but eligible to refresh (oldest first)
                    }
                }
            }
        }
        stale.sort_by_key(|(_, t)| *t);
        let walk: Vec<usize> = must_walk
            .iter()
            .copied()
            .chain(stale.iter().take(WALK_CAP).map(|(i, _)| *i))
            .collect();
        let handles: Vec<_> = walk
            .iter()
            .map(|&i| {
                let (_, entry, wt, _, _) = &pending[i];
                let p = entry.path.clone();
                let wid = wt.id;
                let cache = self.state_cache.clone();
                // The walk records its own result, so one that outlives this listing's patience
                // still lands in the cache for the next.
                start_or_join(&self.walk_in_flight, &entry.path, move || {
                    let state = reader::read_state(&p, wid);
                    if let Ok(s) = &state {
                        cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
                            p,
                            StateEntry {
                                walked_at: Instant::now(),
                                dirty: false,
                                state: s.clone(),
                            },
                        );
                    }
                    state.map_err(|e| e.to_string())
                })
            })
            .collect();
        // Worktrees whose walk has not answered: on a drive that hangs, or just slow. They keep
        // their last known state, and are never mistaken for worktrees that were removed.
        let mut unanswered = std::collections::HashSet::new();
        for (&i, walking) in walk.iter().zip(handles) {
            match walking.within(WALK_WAIT).await {
                Some(st) => states[i] = Some(st.map_err(Error::Other)),
                None => {
                    unanswered.insert(i);
                }
            }
        }

        let mut lanes = Vec::with_capacity(pending.len());
        for (i, ((repo, entry, wt, lane_id, head), st)) in
            pending.into_iter().zip(states).enumerate()
        {
            // Fall back to a prunable placeholder if the worktree dir is gone. A lane shown from
            // memory is not offered for pruning: its folder may only be on a drive that is away.
            let waiting = unanswered.contains(&i);
            let from_memory = waiting || not_current.contains(&repo.id);
            let mut state = match st {
                Some(Ok(s)) => s,
                _ => WorktreeState {
                    worktree_id: wt.id,
                    head,
                    branch: entry.branch.clone(),
                    upstream: None,
                    ahead: 0,
                    behind: 0,
                    dirty: Default::default(),
                    last_commit_at: None,
                    locked: entry.locked.is_some(),
                    prunable: placeholder_is_prunable(from_memory),
                    last_change_at: None,
                    merged: false,
                    last_known: false,
                },
            };
            state.locked = entry.locked.is_some();
            // Told to clients, so a lane shown from memory is not read as the lane's state now.
            state.last_known = from_memory;
            if entry.prunable.is_some() {
                state.prunable = true;
            }

            let meta = metas.iter().find(|m| m.id == lane_id);
            let pinned = meta.map(|m| m.pinned).unwrap_or(false);
            let role = meta.and_then(|m| m.role.clone());
            let view_mode = meta.and_then(|m| m.view_mode.clone());
            let last_activity_at = state.last_commit_at.unwrap_or(repo.added_at);

            lanes.push(Lane {
                id: lane_id,
                repo,
                worktree: wt,
                state,
                agent_sessions: Vec::new(),
                last_activity_at,
                pinned,
                role,
                view_mode,
            });
        }

        sort_lanes(&mut lanes);
        Ok(lanes)
    }

    /// Invalidates the single worktree whose canonical path is the longest prefix of the changed
    /// path.
    pub fn invalidate_state(&self, root: &Path) {
        // Resolving a path on a drive that has stopped answering never returns, so a path that
        // has not answered yet is taken as it was last resolved, or as given.
        let resolve = |p: &Path| crate::fs_health::canonical(p).unwrap_or_else(|| p.to_path_buf());
        let root = resolve(root);
        let mut cache = self.state_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = cache
            .iter_mut()
            .filter(|(p, _)| {
                // Canonicalize both sides so Windows verbatim prefixes and short paths do not break
                // worktree ownership checks.
                let key = resolve(p);
                root.starts_with(key)
            })
            .max_by_key(|(p, _)| p.as_os_str().len())
            .map(|(_, e)| e)
        {
            e.dirty = true;
        }
    }

    /// Forces every repo's worktrees to be read again. The repo that changed loses its listing
    /// outright, because the old one is now known to be wrong; the others keep theirs as a
    /// fallback in case that read fails.
    fn expire_worktree_listings(&self, changed_repo: &Path) {
        let mut cache = self
            .worktrees_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.remove(changed_repo);
        for cached in cache.values_mut() {
            cached.fresh = false;
        }
    }

    pub async fn get(&self, id: LaneId) -> Result<Lane> {
        self.list()
            .await?
            .into_iter()
            .find(|l| l.id == id)
            .ok_or_else(|| Error::NotFound(format!("lane {id}")))
    }

    /// Create a new lane: add a worktree (with `-b` for a new branch), honor the path
    /// template, and copy any requested files into the new worktree.
    pub async fn create(&self, params: CreateLaneParams) -> Result<Lane> {
        let repo = self.store.get_repo(params.repo_id).await?;
        let branch = params.branch.clone();
        let path = match &params.path {
            Some(p) => p.clone(),
            None => self.template_path(&repo, &branch),
        };

        let repo_path = repo.path.clone();
        let b = branch.clone();
        let exists = tokio::task::spawn_blocking(move || branch_exists(&repo_path, &b))
            .await
            .map_err(join_err)?;
        let create_branch = !exists;

        let rp = repo.path.clone();
        let np = path.clone();
        let src = params.source_branch.clone();
        let b2 = branch.clone();
        tokio::task::spawn_blocking(move || {
            worktree::add(&rp, &np, &b2, src.as_deref(), create_branch)
        })
        .await
        .map_err(join_err)??;

        if !params.copy_files.is_empty() {
            let rp = repo.path.clone();
            let np = path.clone();
            let pats = params.copy_files.clone();
            tokio::task::spawn_blocking(move || copy_matching(&rp, &np, &pats))
                .await
                .map_err(join_err)??;
        }

        self.store
            .get_or_create_lane(repo.id, path.to_string_lossy().into_owned())
            .await?;

        // A worktree was added - drop the cached enumeration so list() picks it up at once.
        self.expire_worktree_listings(&repo.path);
        self.wt_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.prune_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        let lanes = self.list().await?;
        let candidates: Vec<PathBuf> = lanes.iter().map(|l| l.worktree.path.clone()).collect();
        let found = tokio::task::spawn_blocking(move || {
            // A folder just written to answers at once on a machine with CPU to spare; on a busy
            // one, give its probe the time to run rather than miss the lane just made.
            crate::fs_health::settle(&path, WALK_WAIT);
            candidates.iter().position(|p| same_path(p, &path))
        })
        .await
        .map_err(join_err)?;
        found
            .and_then(|i| lanes.into_iter().nth(i))
            .ok_or_else(|| Error::Other("created lane not found after worktree add".into()))
    }

    /// Remove a lane's worktree (refuses the main worktree), optionally deleting its branch.
    pub async fn delete(&self, id: LaneId, also_delete_branch: bool) -> Result<()> {
        let meta = self
            .store
            .list_lane_meta()
            .await?
            .into_iter()
            .find(|m| m.id == id)
            .ok_or_else(|| Error::NotFound(format!("lane {id}")))?;
        let repo = self.store.get_repo(meta.repo_id).await?;
        let wt_path = meta.worktree_path.clone();

        if same_path_off_runtime(&wt_path, &repo.path).await? {
            return Err(Error::Other("cannot delete the main worktree".into()));
        }

        let branch = if also_delete_branch {
            let rp = repo.path.clone();
            let wp = wt_path.clone();
            tokio::task::spawn_blocking(move || worktree_branch(&rp, &wp))
                .await
                .map_err(join_err)?
        } else {
            None
        };

        let rp = repo.path.clone();
        let wp = wt_path.clone();
        tokio::task::spawn_blocking(move || worktree::remove(&rp, &wp, false))
            .await
            .map_err(join_err)??;

        if let Some(b) = branch {
            let rp = repo.path.clone();
            tokio::task::spawn_blocking(move || delete_branch(&rp, &b))
                .await
                .map_err(join_err)??;
        }
        // A worktree was removed - drop the cached enumeration and its stale state entry.
        self.expire_worktree_listings(&repo.path);
        self.state_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&wt_path);
        self.wt_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&wt_path);
        self.prune_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }

    /// Merges a lane into the clean main worktree on the requested target branch, returning
    /// conflicts as errors.
    pub async fn merge(&self, id: LaneId, into: Option<String>) -> Result<String> {
        let meta = self
            .store
            .list_lane_meta()
            .await?
            .into_iter()
            .find(|m| m.id == id)
            .ok_or_else(|| Error::NotFound(format!("lane {id}")))?;
        let repo = self.store.get_repo(meta.repo_id).await?;
        let wt_path = meta.worktree_path.clone();

        if same_path_off_runtime(&wt_path, &repo.path).await? {
            return Err(Error::Other("this lane is the main worktree".into()));
        }
        let branch = {
            let rp = repo.path.clone();
            let wp = wt_path.clone();
            tokio::task::spawn_blocking(move || worktree_branch(&rp, &wp))
                .await
                .map_err(join_err)?
        }
        .ok_or_else(|| Error::Other("lane has no branch to merge (detached HEAD)".into()))?;

        let rp = repo.path.clone();
        let b = branch.clone();
        tokio::task::spawn_blocking(move || merge_branch(&rp, &b, into.as_deref()))
            .await
            .map_err(join_err)?
    }

    /// The filesystem path to cd into for a lane.
    pub async fn focus(&self, id: LaneId) -> Result<PathBuf> {
        self.store
            .list_lane_meta()
            .await?
            .into_iter()
            .find(|m| m.id == id)
            .map(|m| m.worktree_path)
            .ok_or_else(|| Error::NotFound(format!("lane {id}")))
    }

    fn template_path(&self, repo: &Repo, branch: &str) -> PathBuf {
        let configured = self.config.worktree_template_for(&repo.name);
        let template = crate::config::worktree_template_for_repo(
            repo.worktree_root_template.as_deref(),
            configured,
        );
        let rendered = crate::config::render_worktree_template(template, &repo.name, branch);
        crate::config::expand_tilde(&rendered)
    }
}

fn sort_lanes(lanes: &mut [Lane]) {
    use std::collections::HashMap;
    // Most-recent activity per repo, so repos sort by their liveliest lane.
    let mut repo_activity: HashMap<RepoId, chrono::DateTime<chrono::Utc>> = HashMap::new();
    for l in lanes.iter() {
        let e = repo_activity.entry(l.repo.id).or_insert(l.last_activity_at);
        if l.last_activity_at > *e {
            *e = l.last_activity_at;
        }
    }
    lanes.sort_by(|a, b| {
        let ra = repo_activity[&a.repo.id];
        let rb = repo_activity[&b.repo.id];
        rb.cmp(&ra)
            .then(a.repo.id.cmp(&b.repo.id))
            .then(b.worktree.is_main.cmp(&a.worktree.is_main))
            .then(b.last_activity_at.cmp(&a.last_activity_at))
    });
}

fn branch_exists(repo_path: &Path, branch: &str) -> bool {
    match gix::open(repo_path) {
        Ok(r) => r.find_reference(&format!("refs/heads/{branch}")).is_ok(),
        Err(_) => false,
    }
}

fn worktree_branch(repo_path: &Path, wt_path: &Path) -> Option<String> {
    worktree::list(repo_path)
        .ok()?
        .into_iter()
        .find(|e| same_path(&e.path, wt_path))
        .and_then(|e| e.branch)
}

/// Merge `branch` into the main worktree (which must already be on the target branch).
fn merge_branch(repo_path: &Path, branch: &str, into: Option<&str>) -> Result<String> {
    if let Some(target) = into {
        // Best-effort: ensure the main worktree is on the requested target branch.
        let out = crate::git::read_only_command(repo_path)
            .args(["symbolic-ref", "--short", "HEAD"])
            .output()
            .map_err(Error::Io)?;
        let current = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if current != target {
            return Err(Error::Other(format!(
                "main worktree is on '{current}', not '{target}'; switch it first"
            )));
        }
    }
    let out = background_command("git")
        .arg("-C")
        .arg(repo_path)
        .args(["merge", "--no-edit", branch])
        .output()
        .map_err(Error::Io)?;
    if !out.status.success() {
        // Abort the failed merge attempt to avoid leaving the checkout in conflict, while returning
        // the original failure if abort also fails.
        let _ = background_command("git")
            .arg("-C")
            .arg(repo_path)
            .args(["merge", "--abort"])
            .output();
        return Err(Error::Git(format!(
            "merge {branch}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(format!(
        "merged {branch} ({})",
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("ok")
            .trim()
    ))
}

fn delete_branch(repo_path: &Path, branch: &str) -> Result<()> {
    let out = background_command("git")
        .arg("-C")
        .arg(repo_path)
        .args(["branch", "-D", branch])
        .output()
        .map_err(Error::Io)?;
    if !out.status.success() {
        return Err(Error::Git(format!(
            "git branch -D {branch}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Copy files matching `patterns` (gitignore-style globs) from `repo_root` into
/// `dest_root`, preserving relative paths.
fn copy_matching(repo_root: &Path, dest_root: &Path, patterns: &[String]) -> Result<()> {
    let mut builder = globset::GlobSetBuilder::new();
    for p in patterns {
        if let Ok(g) = globset::Glob::new(p) {
            builder.add(g);
        }
    }
    let set = builder.build().map_err(|e| Error::Other(e.to_string()))?;

    let mut stack = vec![repo_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if p.is_dir() {
                if !matches!(fname, ".git" | "node_modules" | "target") {
                    stack.push(p);
                }
                continue;
            }
            let rel = p.strip_prefix(repo_root).unwrap_or(&p);
            if set.is_match(rel) || set.is_match(Path::new(fname)) {
                let dest = dest_root.join(rel);
                if let Some(parent) = dest.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::copy(&p, &dest);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lane_shown_from_memory_is_not_offered_for_pruning() {
        assert!(placeholder_is_prunable(false));
        assert!(!placeholder_is_prunable(true));
    }

    #[test]
    fn a_repo_whose_folder_vanished_keeps_all_its_lanes() {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("here");
        std::fs::create_dir_all(here.join("kept")).unwrap();
        let removed_drive = dir.path().join("removed-drive");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();

        let shown = worktrees_still_shown(vec![
            // The repo folder is still there: only the worktree that is gone is dropped.
            (here.clone(), vec![here.join("kept"), here.join("deleted")]),
            // The repo folder itself is gone, as after a drive is removed: every lane stays,
            // the main one on the drive and one that lives elsewhere.
            (
                removed_drive.clone(),
                vec![
                    removed_drive.clone(),
                    removed_drive.join("wt"),
                    elsewhere.clone(),
                ],
            ),
        ]);

        assert_eq!(
            shown,
            vec![
                here.join("kept"),
                removed_drive.clone(),
                removed_drive.join("wt"),
                elsewhere,
            ]
        );
    }
    use crate::registry::Registry;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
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

    async fn repo_with_commit() -> (tempfile::TempDir, Store, Config) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git(p, &["init", "-b", "main"]);
        std::fs::write(p.join("README.md"), "hi\n").unwrap();
        git(p, &["add", "."]);
        git(p, &["commit", "-m", "init"]);
        let store = Store::open_in_memory().unwrap();
        (dir, store, Config::default())
    }

    fn repo_named(name: &str, template: Option<&str>) -> Repo {
        Repo {
            id: 1,
            path: PathBuf::from("/tmp/x"),
            name: name.to_string(),
            added_at: chrono::Utc::now(),
            worktree_root_template: template.map(str::to_string),
            hidden: false,
            position: None,
            label: None,
            accent: None,
            description: None,
        }
    }

    /// The daemon's path must come from the shared template rule, not from a second copy of it.
    /// Without this, `template_path` could stop calling `render_worktree_template` and every other
    /// test would stay green.
    #[test]
    fn template_path_resolves_through_the_shared_template_rule() {
        let lanes = Lanes::new(Store::open_in_memory().unwrap(), Config::default());

        let declared = repo_named("repomon", Some("~/wt/{repo}/{branch}"));
        assert_eq!(
            lanes.template_path(&declared, "feat/a/b"),
            crate::config::expand_tilde("~/wt/repomon/feat-a-b")
        );

        let falls_back = repo_named("repomon", None);
        assert_eq!(
            lanes.template_path(&falls_back, "main"),
            crate::config::expand_tilde(&crate::config::render_worktree_template(
                crate::config::DEFAULT_WORKTREE_TEMPLATE,
                "repomon",
                "main"
            ))
        );
    }

    fn entry(path: &str) -> worktree::WorktreeEntry {
        worktree::WorktreeEntry {
            path: PathBuf::from(path),
            head: None,
            branch: Some("main".into()),
            detached: false,
            bare: false,
            locked: None,
            prunable: None,
        }
    }

    #[test]
    fn a_failed_read_falls_back_to_the_last_known_listing_and_never_to_empty() {
        let known = vec![entry("/repo"), entry("/repo-wt/a"), entry("/repo-wt/gone")];
        let failed = || Err(Error::Timeout("git worktree did not finish".into()));
        let all_exist = |_: &Path| true;

        // A successful read always wins, including a genuinely empty one.
        assert_eq!(
            listing_after_read(Ok(vec![entry("/repo")]), Some(&known), all_exist),
            Listing::Current(vec![entry("/repo")])
        );
        assert_eq!(
            listing_after_read(Ok(vec![]), Some(&known), all_exist),
            Listing::Current(vec![])
        );
        // A failed read keeps what was last seen.
        assert_eq!(
            listing_after_read(failed(), Some(&known), all_exist),
            Listing::LastKnown(known.clone())
        );
        // A worktree whose directory has gone since is not brought back.
        assert_eq!(
            listing_after_read(failed(), Some(&known), |p: &Path| !p.ends_with("gone")),
            Listing::LastKnown(vec![entry("/repo"), entry("/repo-wt/a")])
        );
        // With nothing to fall back on, the answer is unknown rather than a guess.
        assert_eq!(
            listing_after_read(failed(), None, all_exist),
            Listing::Unknown
        );
    }

    #[tokio::test]
    async fn a_repo_keeps_its_lanes_while_git_worktree_list_is_failing() {
        let (dir, store, cfg) = repo_with_commit().await;
        let reg = Registry::new(store.clone());
        reg.add(dir.path()).await.unwrap();
        let lanes = Lanes::new(store.clone(), cfg);
        let before = lanes.list().await.unwrap();
        assert_eq!(before.len(), 1);

        // Break git for this repo, then force a re-read the way a lane change elsewhere does.
        let git_dir = dir.path().join(".git");
        let hidden = dir.path().join(".git-hidden");
        std::fs::rename(&git_dir, &hidden).unwrap();
        assert!(worktree::list(dir.path()).is_err());
        lanes.expire_worktree_listings(Path::new("/some/other/repo"));

        let during = lanes.list().await.unwrap();
        assert_eq!(
            during.iter().map(|l| l.id).collect::<Vec<_>>(),
            before.iter().map(|l| l.id).collect::<Vec<_>>(),
            "a failed listing must not take the repo's lanes off the fleet"
        );
        // The failed probe deleted nothing from the store either.
        assert_eq!(store.list_lane_meta().await.unwrap().len(), 1);

        // Once git answers again the listing is authoritative again.
        std::fs::rename(&hidden, &git_dir).unwrap();
        let after = lanes.list().await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, before[0].id);
    }

    /// A daemon start has several jobs asking for the fleet at once. Each must get the lanes: one
    /// that arrives while another's `git worktree list` is running waits for it. It used to get
    /// no lanes at all, which the daemon then showed as an empty fleet.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn listings_asked_for_at_once_all_see_the_lanes() {
        let (dir, store, cfg) = repo_with_commit().await;
        let reg = Registry::new(store.clone());
        reg.add(dir.path()).await.unwrap();
        for round in 0..5 {
            let lanes = Lanes::new(store.clone(), cfg.clone());
            let asks: Vec<_> = (0..16)
                .map(|_| {
                    let lanes = lanes.clone();
                    tokio::spawn(async move { lanes.list().await.unwrap().len() })
                })
                .collect();
            for ask in asks {
                assert_eq!(
                    ask.await.unwrap(),
                    1,
                    "round {round}: a listing saw no lanes"
                );
            }
        }
    }

    /// A worktree on a drive that has stopped answering: reads of it never return. A named pipe
    /// with no writer stands in for the drive, since opening one blocks the same way.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worktree_that_never_answers_does_not_hang_the_fleet() {
        let (dir, store, cfg) = repo_with_commit().await;
        let reg = Registry::new(store.clone());
        reg.add(dir.path()).await.unwrap();
        let wt_parent = tempfile::tempdir().unwrap();
        let wt_path = wt_parent.path().join("hung");
        let added = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["worktree", "add", "-q", "-b", "hung"])
            .arg(&wt_path)
            .status()
            .unwrap();
        assert!(added.success());
        // The linked worktree's index lives under the repo's git directory. Reading the
        // worktree's state opens it; listing worktrees does not.
        let index = dir.path().join(".git/worktrees/hung/index");
        let contents = std::fs::read(&index).unwrap();
        std::fs::remove_file(&index).unwrap();
        let c_path = std::ffi::CString::new(index.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        let lanes = Lanes::new(store, cfg);
        let started = Instant::now();
        let listed = lanes.list().await.unwrap();
        assert!(
            started.elapsed() < WALK_WAIT + Duration::from_secs(10),
            "the listing waited {:?} on a worktree that never answers",
            started.elapsed()
        );
        assert_eq!(listed.len(), 2, "both lanes are listed");
        let hung = listed.iter().find(|l| !l.worktree.is_main).unwrap();
        assert!(
            !hung.state.prunable,
            "a worktree that has not answered is not one that was removed"
        );
        assert_eq!(
            listed
                .iter()
                .find(|l| l.worktree.is_main)
                .unwrap()
                .state
                .branch
                .as_deref(),
            Some("main"),
            "the healthy lane is read as usual"
        );
        assert!(
            hung.state.last_known,
            "the lane that has not answered says so"
        );
        assert!(
            !listed
                .iter()
                .find(|l| l.worktree.is_main)
                .unwrap()
                .state
                .last_known,
            "a lane that was just read is current"
        );

        // Later listings do not wait again, and start no second read of the hung worktree.
        let started = Instant::now();
        for _ in 0..5 {
            lanes.expire_worktree_listings(Path::new("/some/other/repo"));
            assert_eq!(lanes.list().await.unwrap().len(), 2);
        }
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "later listings took {:?}",
            started.elapsed()
        );

        // The drive comes back: every parked read returns, and the lane reads normally again.
        let writer = std::thread::spawn(move || {
            for _ in 0..200 {
                use std::os::unix::fs::OpenOptionsExt;
                if let Ok(mut pipe) = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&index)
                {
                    use std::io::Write;
                    let _ = pipe.write_all(&contents);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let _ = tokio::task::spawn_blocking(move || writer.join()).await;
    }

    #[tokio::test]
    async fn a_repo_that_never_listed_is_left_out_without_sinking_the_fleet() {
        let (dir, store, cfg) = repo_with_commit().await;
        let reg = Registry::new(store.clone());
        reg.add(dir.path()).await.unwrap();
        std::fs::rename(dir.path().join(".git"), dir.path().join(".git-hidden")).unwrap();
        assert!(Lanes::new(store, cfg).list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn lists_main_worktree_as_a_lane() {
        let (dir, store, cfg) = repo_with_commit().await;
        let reg = Registry::new(store.clone());
        reg.add(dir.path()).await.unwrap();
        let lanes = Lanes::new(store, cfg).list().await.unwrap();
        assert_eq!(lanes.len(), 1);
        assert!(lanes[0].worktree.is_main);
        assert_eq!(lanes[0].state.branch.as_deref(), Some("main"));
    }

    #[tokio::test]
    async fn create_then_delete_lane() {
        let (dir, store, cfg) = repo_with_commit().await;
        let reg = Registry::new(store.clone());
        let repo = reg.add(dir.path()).await.unwrap();
        let lanes = Lanes::new(store.clone(), cfg.clone());

        let wt_parent = tempfile::tempdir().unwrap();
        let wt_path = wt_parent.path().join("feat");
        let lane = lanes
            .create(CreateLaneParams {
                repo_id: repo.id,
                branch: "feat/thing".into(),
                source_branch: Some("main".into()),
                path: Some(wt_path.clone()),
                copy_files: vec![],
            })
            .await
            .unwrap();
        assert_eq!(lane.state.branch.as_deref(), Some("feat/thing"));
        assert!(!lane.worktree.is_main);
        assert_eq!(lanes.list().await.unwrap().len(), 2);

        lanes.delete(lane.id, true).await.unwrap();
        let after = lanes.list().await.unwrap();
        assert_eq!(after.len(), 1);
        assert!(after[0].worktree.is_main);
    }

    #[tokio::test]
    async fn worktree_file_activity_is_detected() {
        use chrono::Utc;
        let (dir, store, cfg) = repo_with_commit().await;
        let reg = Registry::new(store.clone());
        reg.add(dir.path()).await.unwrap();
        let lanes = Lanes::new(store, cfg);

        let before = lanes.list().await.unwrap();
        assert!(before[0].state.last_change_at.is_none());

        // Writing an untracked file makes the worktree show recent activity (the "file activity"
        // signal the daemon uses to surface agents that leave no transcript).
        std::fs::write(dir.path().join("scratch.txt"), "work\n").unwrap();
        // The file watcher flags the worktree on this write; do so explicitly so the cached clean
        // state is re-walked (back-to-back list calls otherwise reuse the per-worktree cache).
        lanes.invalidate_state(dir.path());
        let after = lanes.list().await.unwrap();
        let changed = after[0]
            .state
            .last_change_at
            .expect("a dirty worktree should report a change time");
        assert!((Utc::now() - changed).num_seconds().abs() < 60);
    }

    #[tokio::test]
    async fn invalidate_marks_only_the_longest_matching_worktree() {
        // A nested-worktree change must invalidate only the longest matching cached path.
        let base = tempfile::tempdir().unwrap();
        // Canonicalize so the manually-seeded keys match what `invalidate_state` canonicalizes to.
        let parent = base.path().canonicalize().unwrap();
        let nested = parent.join("nested");
        std::fs::create_dir(&nested).unwrap();

        let store = Store::open_in_memory().unwrap();
        let lanes = Lanes::new(store, Config::default());

        let entry = || StateEntry {
            walked_at: Instant::now(),
            dirty: false,
            state: WorktreeState {
                worktree_id: 1,
                head: null_oid(),
                branch: None,
                upstream: None,
                ahead: 0,
                behind: 0,
                dirty: Default::default(),
                last_commit_at: None,
                locked: false,
                prunable: false,
                last_change_at: None,
                merged: false,
                last_known: false,
            },
        };
        {
            let mut cache = lanes.state_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(parent.clone(), entry());
            cache.insert(nested.clone(), entry());
        }

        lanes.invalidate_state(&nested.join("file.txt"));

        let cache = lanes.state_cache.lock().unwrap_or_else(|e| e.into_inner());
        assert!(cache[&nested].dirty, "nested worktree should be flagged");
        assert!(
            !cache[&parent].dirty,
            "parent worktree must not be flagged by a nested change"
        );
    }

    #[tokio::test]
    async fn refuses_to_delete_main_worktree() {
        let (dir, store, cfg) = repo_with_commit().await;
        let reg = Registry::new(store.clone());
        reg.add(dir.path()).await.unwrap();
        let lanes = Lanes::new(store, cfg);
        let main = lanes.list().await.unwrap().into_iter().next().unwrap();
        assert!(lanes.delete(main.id, false).await.is_err());
    }

    #[tokio::test]
    async fn merge_conflict_leaves_no_stranded_merge_state() {
        let (dir, store, cfg) = repo_with_commit().await;
        let reg = Registry::new(store.clone());
        let repo = reg.add(dir.path()).await.unwrap();
        let lanes = Lanes::new(store.clone(), cfg.clone());

        let wt_parent = tempfile::tempdir().unwrap();
        let wt_path = wt_parent.path().join("feat");
        let lane = lanes
            .create(CreateLaneParams {
                repo_id: repo.id,
                branch: "feat/conflict".into(),
                source_branch: Some("main".into()),
                path: Some(wt_path.clone()),
                copy_files: vec![],
            })
            .await
            .unwrap();

        // Diverge the same line of the same file on both sides so the merge conflicts.
        std::fs::write(lane.worktree.path.join("README.md"), "lane change\n").unwrap();
        git(&lane.worktree.path, &["add", "."]);
        git(&lane.worktree.path, &["commit", "-m", "lane edit"]);

        std::fs::write(dir.path().join("README.md"), "main change\n").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-m", "main edit"]);

        let result = lanes.merge(lane.id, None).await;
        assert!(
            result.is_err(),
            "a conflicting merge must surface as an error, not silently succeed"
        );
        assert!(
            !dir.path().join(".git").join("MERGE_HEAD").exists(),
            "a failed merge must not strand the main checkout mid-merge (MERGE_HEAD left behind)"
        );
    }
}
