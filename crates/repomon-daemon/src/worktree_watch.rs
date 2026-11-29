//! Watches each visible lane's worktree and reports file changes, entirely off the async runtime.
//!
//! A build in a watched lane touches thousands of files a second, on a machine that is already
//! busy. Everything here is shaped by that: build output is dropped by name, ignored directories
//! are learned once and then dropped without asking git again, whatever is left is classified with
//! one `git check-ignore` per debounce batch, and a batch too large to itemise becomes a single
//! refresh. No step runs on a runtime worker, and no queue is unbounded.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use notify::{Config, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{
    DebounceEventResult, DebouncedEvent, Debouncer, NoCache, new_debouncer_opt,
};
use repomon_core::model::LaneId;
use repomon_core::protocol::Notification;
use repomon_core::watch::{in_noise_dir, is_change};
use serde_json::json;
use tokio::sync::Mutex;

use crate::CachedIndex;
use crate::files::{index_worktree, try_check_ignored};
use crate::pubsub::EventTx;

/// How long a change waits for more of its kind. Also the debouncer's tick: the default tick is a
/// quarter of this, which wakes one thread per visible lane sixteen times a second at rest.
const DEBOUNCE: Duration = Duration::from_millis(250);

/// Debounce batches allowed to wait for the worker. Past this, batches are dropped and the next
/// thing the worker publishes is a full refresh.
const QUEUE_BATCHES: usize = 32;

/// A batch that still names more paths than this after filtering is reported as one refresh.
/// Itemising it would put one event per file on the shared event bus, which holds 2048 events for
/// every topic and every client.
pub(crate) const BULK_THRESHOLD: usize = 200;

/// Directories asked about in one call when a batch is too large to ask about its files.
const DIR_PROBE_CAP: usize = 1000;

/// Remembered ignore answers. Cleared whole when full or older than [`IGNORE_CACHE_TTL`].
const IGNORE_CACHE_CAP: usize = 8192;

/// Bounds how long an exclude rule that changed without touching a `.gitignore` here (the global
/// excludes file, `.git/info/exclude`) can go unnoticed.
const IGNORE_CACHE_TTL: Duration = Duration::from_secs(60);

type FileIndices = Arc<Mutex<HashMap<LaneId, CachedIndex>>>;

/// Handle to a live per-lane worktree watcher, or the placeholder that holds a lane's slot while
/// its watcher is being started on the blocking pool.
pub struct WorktreeWatcher {
    running: Option<Running>,
}

struct Running {
    _debouncer: Debouncer<RecommendedWatcher, NoCache>,
    stopped: Arc<AtomicBool>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // The debouncer thread may deliver one more batch after it is told to stop; the worker
        // must not publish it.
        self.stopped.store(true, Ordering::Release);
    }
}

impl WorktreeWatcher {
    /// Reserves a lane's slot so concurrent reconciles do not each start a watcher for it.
    pub fn pending() -> Self {
        WorktreeWatcher { running: None }
    }

    /// True for a slot whose watcher has not finished starting.
    pub fn is_pending(&self) -> bool {
        self.running.is_none()
    }
}

/// Starts a debounced filesystem watcher over `root` for `lane_id`.
///
/// Blocking: it registers a recursive watch and indexes the tree, which is seconds of disk work
/// on a cold or busy machine. Call it from the blocking pool, never from a runtime worker.
pub fn start_lane_watcher(
    events: EventTx,
    file_indices: FileIndices,
    lane_id: LaneId,
    root: PathBuf,
) -> std::io::Result<WorktreeWatcher> {
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
    let (tx, rx) = sync_channel::<Vec<DebouncedEvent>>(QUEUE_BATCHES);
    let overflow = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));

    let overflow_cb = overflow.clone();
    let mut debouncer = new_debouncer_opt::<_, RecommendedWatcher, NoCache>(
        DEBOUNCE,
        Some(DEBOUNCE),
        move |res: DebounceEventResult| {
            let Ok(batch) = res else { return };
            // Never block the debouncer thread on a slow worker: a full queue means the worker
            // is behind, and what it needs to hear is "refresh", not every batch it missed.
            if let Err(TrySendError::Full(_)) = tx.try_send(batch) {
                overflow_cb.store(true, Ordering::Release);
            }
        },
        NoCache::new(),
        Config::default(),
    )
    .map_err(|e| std::io::Error::other(format!("watcher init: {e}")))?;

    debouncer
        .watch(&canonical_root, RecursiveMode::Recursive)
        .map_err(|e| std::io::Error::other(format!("watch {}: {e}", canonical_root.display())))?;

    // Indexed after the watch is registered, so a file that appears from here on is either in
    // this listing or announced by an event, never neither.
    let known = index_worktree(&canonical_root)
        .map(|(paths, _)| paths.into_iter().collect())
        .unwrap_or_default();

    let worker = Worker {
        sink: Sink {
            events,
            file_indices,
            lane_id,
        },
        root,
        canonical_root,
        state: LaneState {
            known,
            known_stale: false,
            ignore: IgnoreCache::default(),
        },
        overflow,
        stopped: stopped.clone(),
    };
    std::thread::Builder::new()
        .name(format!("lane-watch-{lane_id}"))
        .spawn(move || worker.run(rx))?;

    Ok(WorktreeWatcher {
        running: Some(Running {
            _debouncer: debouncer,
            stopped,
        }),
    })
}

/// One change as the filesystem reported it, before anything is known about ignore rules.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Raw {
    Path {
        rel: String,
        abs: PathBuf,
        removed: bool,
    },
    Rename {
        from: String,
        to: String,
    },
}

/// One change as clients are told about it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    Created(String),
    Modified(String),
    Removed(String),
    Renamed { from: String, to: String },
}

/// What one debounce batch amounts to.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Nothing,
    Files(Vec<Change>),
    /// Too much changed to itemise: clients should treat the whole lane as changed.
    Bulk {
        changed: usize,
    },
}

/// Relative path under the worktree, or `None` for paths nobody should hear about: git's own
/// files and anything inside a build or dependency directory.
fn rel_for_path(root: &Path, canonical_root: &Path, path: &Path) -> Option<String> {
    let rel = path
        .strip_prefix(canonical_root)
        .or_else(|_| path.strip_prefix(root))
        .ok()?;
    let s = rel.to_string_lossy().replace('\\', "/");
    if is_git_internal(&s) || in_noise_dir(Path::new(&s)) {
        None
    } else {
        Some(s)
    }
}

fn is_git_internal(rel: &str) -> bool {
    // Any depth: a submodule or a nested checkout keeps its own `.git` below the root.
    rel.is_empty() || rel.split('/').any(|component| component == ".git")
}

/// Flattens a debounce batch into the changes worth judging. Nothing here touches the disk.
fn raw_changes(root: &Path, canonical_root: &Path, batch: Vec<DebouncedEvent>) -> Vec<Raw> {
    let mut out = Vec::new();
    for debounced in batch {
        let event = debounced.event;
        // A file that was only opened has not changed. Without this, the `git check-ignore`
        // below was its own trigger: it opens `.gitignore`, which arrived here as an event.
        if !is_change(&event.kind) {
            continue;
        }
        let rel = |path: &Path| rel_for_path(root, canonical_root, path);
        let renamed = matches!(
            event.kind,
            notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
        );
        if renamed && event.paths.len() >= 2 {
            match (rel(&event.paths[0]), rel(&event.paths[1])) {
                (Some(from), Some(to)) => out.push(Raw::Rename { from, to }),
                // Moved somewhere nobody is told about: for a client it is gone.
                (Some(from), None) => out.push(Raw::Path {
                    rel: from,
                    abs: event.paths[0].clone(),
                    removed: true,
                }),
                (None, Some(to)) => out.push(Raw::Path {
                    rel: to,
                    abs: event.paths[1].clone(),
                    removed: false,
                }),
                (None, None) => {}
            }
            continue;
        }
        let removed = matches!(event.kind, notify::EventKind::Remove(_));
        for path in &event.paths {
            if let Some(rel) = rel(path) {
                out.push(Raw::Path {
                    rel,
                    abs: path.clone(),
                    removed,
                });
            }
        }
    }
    out
}

/// The directories above `rel`, shallowest first, each with its trailing slash: `a/`, `a/b/`
/// for `a/b/c.rs`.
fn ancestors(rel: &str) -> impl Iterator<Item = &str> {
    rel.match_indices('/').map(move |(index, _)| &rel[..=index])
}

fn touches_gitignore(rel: &str) -> bool {
    rel == ".gitignore" || rel.ends_with("/.gitignore")
}

/// What git has already said about paths in this worktree. Directories are keyed with a trailing
/// slash. Only answers git actually gave are stored: a failed call teaches nothing.
#[derive(Default)]
struct IgnoreCache {
    classes: HashMap<String, bool>,
    since: Option<Instant>,
}

impl IgnoreCache {
    fn clear(&mut self) {
        self.classes.clear();
        self.since = None;
    }

    fn expire(&mut self, now: Instant) {
        let old = self
            .since
            .is_some_and(|since| now.duration_since(since) >= IGNORE_CACHE_TTL);
        if old || self.classes.len() >= IGNORE_CACHE_CAP {
            self.clear();
        }
    }

    fn under_ignored_dir(&self, rel: &str) -> bool {
        ancestors(rel).any(|dir| self.classes.get(dir) == Some(&true))
    }

    /// The shallowest directory above `rel` that git has not been asked about.
    fn first_unknown_dir<'a>(&self, rel: &'a str) -> Option<&'a str> {
        ancestors(rel).find(|dir| !self.classes.contains_key(*dir))
    }

    fn is_ignored(&self, rel: &str) -> bool {
        self.under_ignored_dir(rel) || self.classes.get(rel) == Some(&true)
    }

    fn record(&mut self, asked: &[String], ignored: &HashSet<String>, now: Instant) {
        self.since.get_or_insert(now);
        for path in asked {
            self.classes.insert(path.clone(), ignored.contains(path));
        }
    }
}

/// What the worker remembers about one lane between batches.
struct LaneState {
    /// Every non-ignored file last known to exist, which is what tells a create from a modify.
    known: HashSet<String>,
    /// Set after a refresh that was not itemised: `known` no longer matches the disk and is
    /// rebuilt before the next itemised batch.
    known_stale: bool,
    ignore: IgnoreCache,
}

/// The disk and git, as the planner needs them. A trait object so tests can count the calls.
trait Probe {
    /// One `git check-ignore` over `paths`; `None` when git did not answer.
    fn ignored(&mut self, paths: &[String]) -> Option<HashSet<String>>;
    fn exists(&mut self, rel: &str, abs: &Path) -> bool;
    /// A fresh listing of every non-ignored file; `None` when the walk failed.
    fn reindex(&mut self) -> Option<HashSet<String>>;
}

impl LaneState {
    /// Decides what one batch amounts to. At most two `git check-ignore` calls, and usually one
    /// or none, however many paths the batch names.
    fn plan(&mut self, raws: Vec<Raw>, now: Instant, probe: &mut dyn Probe) -> Outcome {
        self.ignore.expire(now);
        let rule_change = raws.iter().any(|raw| match raw {
            Raw::Path { rel, .. } => touches_gitignore(rel),
            Raw::Rename { from, to } => touches_gitignore(from) || touches_gitignore(to),
        });
        if rule_change {
            self.ignore.clear();
        }

        // Drop what is already known to be ignored and fold repeats, with no fork at all.
        let mut kept: Vec<Raw> = Vec::new();
        let mut position: HashMap<String, usize> = HashMap::new();
        for raw in raws {
            match raw {
                Raw::Path { rel, abs, removed } => {
                    if self.ignore.under_ignored_dir(&rel) {
                        continue;
                    }
                    match position.get(&rel) {
                        Some(&index) => {
                            if let Raw::Path { removed: last, .. } = &mut kept[index] {
                                *last = removed;
                            }
                        }
                        None => {
                            position.insert(rel.clone(), kept.len());
                            kept.push(Raw::Path { rel, abs, removed });
                        }
                    }
                }
                Raw::Rename { from, to } => {
                    if self.ignore.under_ignored_dir(&from) && self.ignore.under_ignored_dir(&to) {
                        continue;
                    }
                    kept.push(Raw::Rename { from, to });
                }
            }
        }
        if kept.is_empty() {
            return Outcome::Nothing;
        }

        if named_paths(&kept).len() > BULK_THRESHOLD {
            // Too many to ask about one by one. Ask only about the directories above them: a
            // build writing into a directory git ignores is learned here and costs nothing from
            // the next batch on.
            let mut dirs: Vec<String> = Vec::new();
            let mut asked: HashSet<&str> = HashSet::new();
            for rel in named_paths(&kept) {
                if let Some(dir) = self.ignore.first_unknown_dir(rel)
                    && asked.insert(dir)
                {
                    dirs.push(dir.to_string());
                    if dirs.len() >= DIR_PROBE_CAP {
                        break;
                    }
                }
            }
            if !dirs.is_empty()
                && let Some(ignored) = probe.ignored(&dirs)
            {
                self.ignore.record(&dirs, &ignored, now);
            }
            kept.retain(|raw| match raw {
                Raw::Path { rel, .. } => !self.ignore.under_ignored_dir(rel),
                Raw::Rename { from, to } => {
                    !(self.ignore.under_ignored_dir(from) && self.ignore.under_ignored_dir(to))
                }
            });
            if kept.is_empty() {
                return Outcome::Nothing;
            }
            let changed = named_paths(&kept).len();
            if changed > BULK_THRESHOLD {
                self.known_stale = true;
                return Outcome::Bulk { changed };
            }
        }

        // Few enough to itemise: one call covers every file not yet judged, plus the next
        // unjudged directory above each so repeat offenders stop costing a call.
        let mut ask: Vec<String> = Vec::new();
        let mut asked: HashSet<&str> = HashSet::new();
        for rel in named_paths(&kept) {
            if !self.ignore.classes.contains_key(rel) && asked.insert(rel) {
                ask.push(rel.to_string());
            }
            if let Some(dir) = self.ignore.first_unknown_dir(rel)
                && asked.insert(dir)
            {
                ask.push(dir.to_string());
            }
        }
        if !ask.is_empty()
            && let Some(ignored) = probe.ignored(&ask)
        {
            self.ignore.record(&ask, &ignored, now);
        }

        // A listing rebuilt now already contains whatever this batch created, so it cannot tell
        // a create from a modify. What was known before the refresh can: a file it does not
        // name is new, either in this batch or in the refresh clients were already told about.
        let known_before: Option<HashSet<String>> = self.known_stale.then(|| {
            named_paths(&kept)
                .into_iter()
                .filter(|rel| self.known.contains(*rel))
                .map(str::to_string)
                .collect()
        });
        if self.known_stale
            && let Some(known) = probe.reindex()
        {
            self.known = known;
            self.known_stale = false;
        }

        let mut changes = Vec::new();
        for raw in kept {
            match raw {
                Raw::Rename { from, to } => {
                    let from_ignored = self.ignore.is_ignored(&from);
                    if self.ignore.is_ignored(&to) {
                        if !from_ignored {
                            self.known.remove(&from);
                            changes.push(Change::Removed(from));
                        }
                        continue;
                    }
                    self.known.remove(&from);
                    self.known.insert(to.clone());
                    changes.push(Change::Renamed { from, to });
                }
                Raw::Path { rel, abs, removed } => {
                    if self.ignore.is_ignored(&rel) {
                        continue;
                    }
                    let was_known = match &known_before {
                        Some(before) => before.contains(&rel),
                        None => self.known.contains(&rel),
                    };
                    if removed || !probe.exists(&rel, &abs) {
                        self.known.remove(&rel);
                        changes.push(Change::Removed(rel));
                    } else if was_known {
                        changes.push(Change::Modified(rel));
                    } else {
                        self.known.insert(rel.clone());
                        changes.push(Change::Created(rel));
                    }
                }
            }
        }
        if changes.is_empty() {
            Outcome::Nothing
        } else {
            Outcome::Files(changes)
        }
    }
}

/// Every relative path a set of raw changes names, repeats included only for renames.
fn named_paths(raws: &[Raw]) -> Vec<&str> {
    let mut paths = Vec::with_capacity(raws.len());
    for raw in raws {
        match raw {
            Raw::Path { rel, .. } => paths.push(rel.as_str()),
            Raw::Rename { from, to } => {
                paths.push(from.as_str());
                paths.push(to.as_str());
            }
        }
    }
    paths
}

/// Where a lane's changes go: the shared event bus and the lane's cached file index.
struct Sink {
    events: EventTx,
    file_indices: FileIndices,
    lane_id: LaneId,
}

impl Sink {
    /// Publishes one batch: a single index invalidation, then its events. Must run off the
    /// runtime, because it takes the index lock without yielding.
    fn publish(&self, outcome: Outcome) {
        match outcome {
            Outcome::Nothing => {}
            Outcome::Files(changes) => {
                self.invalidate_file_index();
                for change in changes {
                    self.broadcast(match change {
                        Change::Created(path) => {
                            json!({ "lane_id": self.lane_id, "path": path, "op": "created" })
                        }
                        Change::Modified(path) => {
                            json!({ "lane_id": self.lane_id, "path": path, "op": "modified" })
                        }
                        Change::Removed(path) => {
                            json!({ "lane_id": self.lane_id, "path": path, "op": "removed" })
                        }
                        Change::Renamed { from, to } => json!({
                            "lane_id": self.lane_id,
                            "path": to,
                            "op": "renamed",
                            "from": from,
                        }),
                    });
                }
            }
            Outcome::Bulk { changed } => {
                self.invalidate_file_index();
                // The ordinary event shape, so a client that knows nothing of `bulk` still
                // reloads the worktree root; one that does should reload everything it shows.
                self.broadcast(json!({
                    "lane_id": self.lane_id,
                    "path": "",
                    "op": "modified",
                    "bulk": true,
                    "changed": changed,
                }));
            }
        }
    }

    fn invalidate_file_index(&self) {
        let mut indices = self.file_indices.blocking_lock();
        let entry = indices.entry(self.lane_id).or_insert_with(|| CachedIndex {
            generation: 0,
            paths: Vec::new(),
            truncated: false,
            valid: false,
        });
        entry.generation = entry.generation.wrapping_add(1);
        entry.valid = false;
        entry.paths.clear();
        entry.truncated = false;
    }

    fn broadcast(&self, payload: serde_json::Value) {
        let note = Notification::new("event.file.changed", payload);
        if let Ok(value) = serde_json::to_value(&note) {
            let _ = self.events.send(value);
        }
    }
}

/// The disk and git for a real worktree.
struct DiskProbe<'a> {
    root: &'a Path,
    canonical_root: &'a Path,
}

impl Probe for DiskProbe<'_> {
    fn ignored(&mut self, paths: &[String]) -> Option<HashSet<String>> {
        try_check_ignored(self.root, paths).ok()
    }

    fn exists(&mut self, rel: &str, abs: &Path) -> bool {
        abs.exists() || self.root.join(rel).exists()
    }

    fn reindex(&mut self) -> Option<HashSet<String>> {
        index_worktree(self.canonical_root)
            .ok()
            .map(|(paths, _)| paths.into_iter().collect())
    }
}

/// The per-lane thread that turns debounce batches into published changes.
struct Worker {
    sink: Sink,
    root: PathBuf,
    canonical_root: PathBuf,
    state: LaneState,
    overflow: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
}

impl Worker {
    /// Runs until the debouncer, and with it the sending half of `rx`, is dropped.
    fn run(mut self, rx: Receiver<Vec<DebouncedEvent>>) {
        while let Ok(batch) = rx.recv() {
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            let outcome = if self.overflow.swap(false, Ordering::AcqRel) {
                // Batches were dropped while this thread was behind. Whatever is still queued
                // describes a state that is already out of date, so it goes too.
                while rx.try_recv().is_ok() {}
                self.state.known_stale = true;
                Outcome::Bulk { changed: 0 }
            } else {
                let raws = raw_changes(&self.root, &self.canonical_root, batch);
                self.state.plan(
                    raws,
                    Instant::now(),
                    &mut DiskProbe {
                        root: &self.root,
                        canonical_root: &self.canonical_root,
                    },
                )
            };
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            self.sink.publish(outcome);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scripted disk: which paths git ignores, which exist, and every question asked of it.
    #[derive(Default)]
    struct Scripted {
        ignored: HashSet<String>,
        missing: HashSet<String>,
        git_down: bool,
        asks: Vec<Vec<String>>,
        reindexes: usize,
        listing: HashSet<String>,
    }

    impl Scripted {
        fn ignoring(paths: &[&str]) -> Self {
            Scripted {
                ignored: paths.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            }
        }
    }

    impl Probe for Scripted {
        fn ignored(&mut self, paths: &[String]) -> Option<HashSet<String>> {
            self.asks.push(paths.to_vec());
            if self.git_down {
                return None;
            }
            Some(
                paths
                    .iter()
                    .filter(|p| {
                        self.ignored.contains(*p)
                            || ancestors(p).any(|dir| self.ignored.contains(dir))
                    })
                    .cloned()
                    .collect(),
            )
        }

        fn exists(&mut self, rel: &str, _abs: &Path) -> bool {
            !self.missing.contains(rel)
        }

        fn reindex(&mut self) -> Option<HashSet<String>> {
            self.reindexes += 1;
            Some(self.listing.clone())
        }
    }

    fn state(known: &[&str]) -> LaneState {
        LaneState {
            known: known.iter().map(|p| p.to_string()).collect(),
            known_stale: false,
            ignore: IgnoreCache::default(),
        }
    }

    fn touched(rel: &str) -> Raw {
        Raw::Path {
            rel: rel.to_string(),
            abs: PathBuf::from("/wt").join(rel),
            removed: false,
        }
    }

    fn removed(rel: &str) -> Raw {
        Raw::Path {
            rel: rel.to_string(),
            abs: PathBuf::from("/wt").join(rel),
            removed: true,
        }
    }

    fn event(kind: notify::EventKind, paths: &[&str]) -> DebouncedEvent {
        let mut event = notify::Event::new(kind);
        for path in paths {
            event = event.add_path(PathBuf::from(path));
        }
        DebouncedEvent::new(event, Instant::now())
    }

    fn modify() -> notify::EventKind {
        notify::EventKind::Modify(notify::event::ModifyKind::Data(
            notify::event::DataChange::Content,
        ))
    }

    #[test]
    fn a_file_that_was_only_opened_is_not_a_change() {
        use notify::event::{AccessKind, AccessMode};
        let root = Path::new("/wt");
        // What git leaves behind when it answers a `check-ignore`: it opened the ignore file and
        // the directories on the way. None of it may come back as a batch to ask git about.
        let opened = notify::EventKind::Access(AccessKind::Open(AccessMode::Any));
        let batch = vec![
            event(opened, &["/wt/.gitignore"]),
            event(opened, &["/wt/src"]),
            event(opened, &["/wt/src/main.rs"]),
        ];
        assert!(raw_changes(root, root, batch).is_empty());

        // A write that finished is still a change.
        let written = notify::EventKind::Access(AccessKind::Close(AccessMode::Write));
        let raws = raw_changes(root, root, vec![event(written, &["/wt/src/main.rs"])]);
        assert_eq!(raws, vec![touched("src/main.rs")]);
    }

    #[test]
    fn build_output_and_git_internals_are_dropped_before_git_is_ever_asked() {
        let root = Path::new("/wt");
        let batch = vec![
            event(modify(), &["/wt/target/debug/deps/libx.rlib"]),
            event(modify(), &["/wt/web/node_modules/pkg/index.js"]),
            event(modify(), &["/wt/.git/index"]),
            event(modify(), &["/wt/vendor/sub/.git/HEAD"]),
            event(modify(), &["/elsewhere/file"]),
        ];
        let raws = raw_changes(root, root, batch);
        assert!(raws.is_empty(), "{raws:?}");

        let mut probe = Scripted::default();
        let outcome = state(&[]).plan(raws, Instant::now(), &mut probe);
        assert_eq!(outcome, Outcome::Nothing);
        assert!(probe.asks.is_empty(), "nothing left to ask git about");
    }

    #[test]
    fn a_small_batch_costs_one_git_call_and_keeps_per_file_events() {
        let mut lane = state(&["src/lib.rs", "old.txt"]);
        let mut probe = Scripted::ignoring(&["debug.log"]);
        probe.missing.insert("old.txt".into());

        let outcome = lane.plan(
            vec![
                touched("src/new.rs"),
                touched("src/lib.rs"),
                touched("old.txt"),
                touched("debug.log"),
                // The same file twice in one window is one change.
                touched("src/new.rs"),
            ],
            Instant::now(),
            &mut probe,
        );

        assert_eq!(
            outcome,
            Outcome::Files(vec![
                Change::Created("src/new.rs".into()),
                Change::Modified("src/lib.rs".into()),
                Change::Removed("old.txt".into()),
            ])
        );
        assert_eq!(probe.asks.len(), 1, "one call for the whole batch");
        assert!(lane.known.contains("src/new.rs"));
        assert!(!lane.known.contains("old.txt"));
    }

    #[test]
    fn an_ignored_directory_is_learned_once_and_never_asked_about_again() {
        let mut lane = state(&[]);
        let mut probe = Scripted::ignoring(&["dist/"]);
        let now = Instant::now();

        let first = lane.plan(vec![touched("dist/app.js")], now, &mut probe);
        assert_eq!(first, Outcome::Nothing);
        assert_eq!(probe.asks.len(), 1);
        assert!(probe.asks[0].contains(&"dist/".to_string()));

        for round in 0..50 {
            let raws = (0..20)
                .map(|i| touched(&format!("dist/chunk-{round}-{i}.js")))
                .collect();
            assert_eq!(lane.plan(raws, now, &mut probe), Outcome::Nothing);
        }
        assert_eq!(
            probe.asks.len(),
            1,
            "a thousand ignored writes, no more forks"
        );
    }

    #[test]
    fn a_repeatedly_modified_file_is_judged_once() {
        let mut lane = state(&["notes.md"]);
        let mut probe = Scripted::default();
        let now = Instant::now();
        for _ in 0..10 {
            assert_eq!(
                lane.plan(vec![touched("notes.md")], now, &mut probe),
                Outcome::Files(vec![Change::Modified("notes.md".into())])
            );
        }
        assert_eq!(probe.asks.len(), 1);
    }

    #[test]
    fn a_large_batch_becomes_one_refresh_with_at_most_one_git_call() {
        let mut lane = state(&[]);
        let mut probe = Scripted::default();
        let raws: Vec<Raw> = (0..BULK_THRESHOLD + 50)
            .map(|i| touched(&format!("src/gen/file_{i}.rs")))
            .collect();

        let outcome = lane.plan(raws, Instant::now(), &mut probe);

        assert_eq!(
            outcome,
            Outcome::Bulk {
                changed: BULK_THRESHOLD + 50
            }
        );
        assert_eq!(probe.asks.len(), 1, "directories only, in one call");
        assert_eq!(probe.asks[0], vec!["src/".to_string()]);
        assert!(lane.known_stale, "the next itemised batch must re-list");
    }

    #[test]
    fn a_large_batch_inside_an_ignored_directory_is_nothing_at_all() {
        let mut lane = state(&[]);
        let mut probe = Scripted::ignoring(&["out/"]);
        let raws: Vec<Raw> = (0..5000)
            .map(|i| touched(&format!("out/obj/{i}.o")))
            .collect();
        assert_eq!(
            lane.plan(raws, Instant::now(), &mut probe),
            Outcome::Nothing
        );
        assert_eq!(probe.asks.len(), 1);
        assert!(!lane.known_stale);
    }

    #[test]
    fn the_file_listing_is_rebuilt_once_after_a_refresh() {
        let mut lane = state(&["a.rs"]);
        lane.known_stale = true;
        let mut probe = Scripted {
            listing: ["a.rs".to_string(), "new.rs".to_string()]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let now = Instant::now();
        // The rebuilt listing already holds `new.rs`, which this very batch created. What was
        // known before the refresh is what tells the two apart.
        assert_eq!(
            lane.plan(vec![touched("a.rs"), touched("new.rs")], now, &mut probe),
            Outcome::Files(vec![
                Change::Modified("a.rs".into()),
                Change::Created("new.rs".into()),
            ])
        );
        assert_eq!(
            lane.plan(vec![touched("new.rs")], now, &mut probe),
            Outcome::Files(vec![Change::Modified("new.rs".into())])
        );
        assert_eq!(probe.reindexes, 1);
    }

    #[test]
    fn a_gitignore_change_forgets_every_remembered_answer() {
        let mut lane = state(&[]);
        let mut probe = Scripted::default();
        let now = Instant::now();
        assert_eq!(
            lane.plan(vec![touched("build/a.o")], now, &mut probe),
            Outcome::Files(vec![Change::Created("build/a.o".into())])
        );

        // The rule lands in the same window as the next write under it.
        probe.ignored.insert("build/".into());
        let outcome = lane.plan(
            vec![touched(".gitignore"), touched("build/b.o")],
            now,
            &mut probe,
        );
        assert_eq!(
            outcome,
            Outcome::Files(vec![Change::Created(".gitignore".into())])
        );
        assert_eq!(
            lane.plan(vec![touched("build/c.o")], now, &mut probe),
            Outcome::Nothing
        );
    }

    #[test]
    fn a_git_failure_is_never_remembered_as_not_ignored() {
        let mut lane = state(&[]);
        let mut probe = Scripted::ignoring(&["cache/"]);
        probe.git_down = true;
        let now = Instant::now();

        // Fail open, as before: the display hint must not hide a real file.
        assert_eq!(
            lane.plan(vec![touched("cache/x")], now, &mut probe),
            Outcome::Files(vec![Change::Created("cache/x".into())])
        );
        assert!(lane.ignore.classes.is_empty());

        probe.git_down = false;
        assert_eq!(
            lane.plan(vec![touched("cache/y")], now, &mut probe),
            Outcome::Nothing
        );
    }

    #[test]
    fn remembered_answers_expire() {
        let mut lane = state(&[]);
        let mut probe = Scripted::default();
        let start = Instant::now();
        lane.plan(vec![touched("a/b.txt")], start, &mut probe);
        lane.plan(vec![touched("a/b.txt")], start, &mut probe);
        assert_eq!(probe.asks.len(), 1);
        lane.plan(
            vec![touched("a/b.txt")],
            start + IGNORE_CACHE_TTL,
            &mut probe,
        );
        assert_eq!(probe.asks.len(), 2);
    }

    #[test]
    fn renames_keep_their_rules() {
        let mut lane = state(&["a.rs", "b.rs"]);
        let mut probe = Scripted::ignoring(&["b.tmp"]);
        let outcome = lane.plan(
            vec![
                Raw::Rename {
                    from: "a.rs".into(),
                    to: "c.rs".into(),
                },
                // Renamed onto an ignored name: for a client the file is gone.
                Raw::Rename {
                    from: "b.rs".into(),
                    to: "b.tmp".into(),
                },
                removed("gone.rs"),
            ],
            Instant::now(),
            &mut probe,
        );
        assert_eq!(
            outcome,
            Outcome::Files(vec![
                Change::Renamed {
                    from: "a.rs".into(),
                    to: "c.rs".into()
                },
                Change::Removed("b.rs".into()),
                Change::Removed("gone.rs".into()),
            ])
        );
        assert_eq!(probe.asks.len(), 1);
        assert!(lane.known.contains("c.rs") && !lane.known.contains("a.rs"));
    }

    #[test]
    fn a_rename_into_build_output_reads_as_a_removal() {
        let root = Path::new("/wt");
        let rename = notify::EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::Both,
        ));
        let raws = raw_changes(
            root,
            root,
            vec![event(rename, &["/wt/app.js", "/wt/node_modules/app.js"])],
        );
        assert_eq!(raws, vec![removed("app.js")]);
    }

    fn sink() -> (Sink, tokio::sync::broadcast::Receiver<serde_json::Value>) {
        let (events, rx) = tokio::sync::broadcast::channel(4096);
        (
            Sink {
                events,
                file_indices: Arc::new(Mutex::new(HashMap::new())),
                lane_id: 7,
            },
            rx,
        )
    }

    fn generation(sink: &Sink) -> u64 {
        sink.file_indices
            .blocking_lock()
            .get(&7)
            .map_or(0, |index| index.generation)
    }

    #[test]
    fn a_batch_invalidates_the_index_once_however_many_files_it_names() {
        let (sink, mut rx) = sink();
        sink.publish(Outcome::Files(vec![
            Change::Created("a".into()),
            Change::Modified("b".into()),
            Change::Removed("c".into()),
            Change::Renamed {
                from: "d".into(),
                to: "e".into(),
            },
        ]));
        assert_eq!(generation(&sink), 1);

        let ops: Vec<(String, String)> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|v| {
                (
                    v["params"]["op"].as_str().unwrap().to_string(),
                    v["params"]["path"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            ops,
            vec![
                ("created".to_string(), "a".to_string()),
                ("modified".to_string(), "b".to_string()),
                ("removed".to_string(), "c".to_string()),
                ("renamed".to_string(), "e".to_string()),
            ]
        );
    }

    #[test]
    fn a_refresh_is_one_event_in_the_ordinary_shape() {
        let (sink, mut rx) = sink();
        sink.publish(Outcome::Bulk { changed: 4321 });
        assert_eq!(generation(&sink), 1);

        let event = rx.try_recv().expect("one event");
        assert!(rx.try_recv().is_err(), "and only one");
        assert_eq!(event["method"], json!("event.file.changed"));
        // The fields every client already requires, so the event is not discarded unread.
        assert_eq!(event["params"]["lane_id"], json!(7));
        assert_eq!(event["params"]["path"], json!(""));
        assert_eq!(event["params"]["op"], json!("modified"));
        assert_eq!(event["params"]["bulk"], json!(true));
        assert_eq!(event["params"]["changed"], json!(4321));
    }

    #[test]
    fn a_worker_that_fell_behind_publishes_one_refresh_and_drops_the_backlog() {
        let (sink, mut events) = sink();
        let (tx, rx) = sync_channel::<Vec<DebouncedEvent>>(QUEUE_BATCHES);
        let overflow = Arc::new(AtomicBool::new(true));
        for i in 0..QUEUE_BATCHES {
            tx.try_send(vec![event(modify(), &[&format!("/wt/file-{i}.rs")])])
                .unwrap();
        }
        drop(tx);

        let worker = Worker {
            sink,
            root: PathBuf::from("/wt"),
            canonical_root: PathBuf::from("/wt"),
            state: state(&[]),
            overflow,
            stopped: Arc::new(AtomicBool::new(false)),
        };
        std::thread::spawn(move || worker.run(rx)).join().unwrap();

        let first = events.try_recv().expect("the refresh");
        assert_eq!(first["params"]["bulk"], json!(true));
        assert!(
            events.try_recv().is_err(),
            "the backlog is superseded by the refresh, not replayed after it"
        );
    }

    #[test]
    fn a_stopped_watcher_publishes_nothing_more() {
        let (sink, mut events) = sink();
        let (tx, rx) = sync_channel::<Vec<DebouncedEvent>>(QUEUE_BATCHES);
        tx.try_send(vec![event(modify(), &["/wt/late.rs"])])
            .unwrap();
        drop(tx);
        let worker = Worker {
            sink,
            root: PathBuf::from("/wt"),
            canonical_root: PathBuf::from("/wt"),
            state: state(&[]),
            overflow: Arc::new(AtomicBool::new(false)),
            stopped: Arc::new(AtomicBool::new(true)),
        };
        std::thread::spawn(move || worker.run(rx)).join().unwrap();
        assert!(events.try_recv().is_err());
    }
}
