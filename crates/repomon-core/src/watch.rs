//! Debounces recursive filesystem changes and classifies useful paths for repository refresh while
//! ignoring irrelevant Git internals.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::event::{AccessKind, AccessMode};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, NoCache, new_debouncer_opt};
use tokio::sync::broadcast;

use crate::error::{Error, Result};

/// How long a change waits for more of its kind before it is delivered.
const DEBOUNCE: Duration = Duration::from_millis(250);

/// Directory names whose contents are build, dependency or tooling output: they churn constantly
/// while agents work and are never what a user means by "the worktree changed".
pub const NOISE_DIRS: &[&str] = &[
    "target",
    "node_modules",
    ".next",
    ".nuxt",
    ".turbo",
    ".venv",
    "__pycache__",
    ".shopify",
    ".pnpm-store",
    ".gradle",
];

/// Whether `path` lies inside one of the [`NOISE_DIRS`]. The directory itself is not noise, only
/// what is under it, so creating or deleting `target` is still reported.
pub fn in_noise_dir(path: &Path) -> bool {
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        if components.peek().is_none() {
            return false;
        }
        if component
            .as_os_str()
            .to_str()
            .is_some_and(|name| NOISE_DIRS.contains(&name))
        {
            return true;
        }
    }
    false
}

/// Whether a filesystem event says that something on disk changed.
///
/// The Linux backend also reports every open of a file or directory, and a read is not a change.
/// Treated as one, the watchers answered their own git calls: git opens `.gitignore`, the index
/// and every directory it walks, each open came back as a change, and each change ran git again,
/// several times a second for as long as the daemon was up. A close after writing is kept: it
/// marks a finished write.
pub fn is_change(kind: &EventKind) -> bool {
    match kind {
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) => false,
        _ => true,
    }
}

/// What kind of change a path represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeKind {
    Head,
    Refs,
    Index,
    Worktree,
}

/// A debounced change within a watched worktree root.
#[derive(Debug, Clone)]
pub struct RepoChange {
    /// The watched root the change belongs to.
    pub path: PathBuf,
    pub kind: ChangeKind,
}

/// A filesystem watcher over a set of worktree roots.
pub struct Watcher {
    // Only changed roots matter here; avoid rename-correlation stat calls with NoCache.
    debouncer: Debouncer<RecommendedWatcher, NoCache>,
    tx: broadcast::Sender<RepoChange>,
    roots: Arc<Mutex<Vec<PathBuf>>>,
}

impl Watcher {
    /// Create a watcher with an internal broadcast channel.
    pub fn new() -> Result<Self> {
        let (tx, _rx) = broadcast::channel(512);
        let roots: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));

        let tx_cb = tx.clone();
        let roots_cb = roots.clone();
        let debouncer = new_debouncer_opt::<_, RecommendedWatcher, NoCache>(
            DEBOUNCE,
            // The debouncer thread wakes once per tick whether or not anything changed. The
            // default is a quarter of the timeout, sixteen wakeups a second at rest; one per
            // timeout delivers a change within two timeouts and lets an idle daemon sleep.
            Some(DEBOUNCE),
            move |res: DebounceEventResult| {
                let Ok(events) = res else { return };
                // A poisoned lock still holds a usable root list. Panicking here would end the
                // debouncer thread and with it every change notification for good.
                let roots = roots_cb.lock().unwrap_or_else(|e| e.into_inner());
                let mut seen = HashSet::new();
                for event in events {
                    if !is_change(&event.event.kind) {
                        continue;
                    }
                    for path in &event.event.paths {
                        if let Some((root, kind)) = classify(&roots, path) {
                            if seen.insert((root.clone(), kind)) {
                                let _ = tx_cb.send(RepoChange { path: root, kind });
                            }
                        }
                    }
                }
            },
            NoCache::new(),
            Config::default(),
        )
        .map_err(|e| Error::Other(format!("watcher init: {e}")))?;

        Ok(Watcher {
            debouncer,
            tx,
            roots,
        })
    }

    /// Subscribe to change events.
    pub fn subscribe(&self) -> broadcast::Receiver<RepoChange> {
        self.tx.subscribe()
    }

    /// Begin watching a worktree root recursively.
    pub fn watch_path(&mut self, root: &Path) -> Result<()> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        self.debouncer
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|e| Error::Other(format!("watch {}: {e}", root.display())))?;
        self.roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(root);
        Ok(())
    }

    /// Stop watching a worktree root.
    pub fn unwatch_path(&mut self, root: &Path) -> Result<()> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let _ = self.debouncer.unwatch(&root);
        self.roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|r| r != &root);
        Ok(())
    }
}

/// Map a changed path to its owning root and a coarse change kind, or `None` to drop it.
fn classify(roots: &[PathBuf], path: &Path) -> Option<(PathBuf, ChangeKind)> {
    let root = roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.as_os_str().len())?
        .clone();

    let s = path.to_string_lossy();
    if s.contains("/.git/objects/") {
        return None;
    }
    // Build / dependency / tooling output churns constantly and is gitignored, so it never moves
    // the tracked git status we surface - don't wake a re-sync (and a gix status walk) for it.
    // Judged below the watched root: a repository that itself lives under a directory called
    // `target` is not noise.
    if in_noise_dir(path.strip_prefix(&root).unwrap_or(path)) {
        return None;
    }
    let in_git = s.contains("/.git/") || s.ends_with("/.git");
    let kind = if !in_git {
        ChangeKind::Worktree
    } else if s.ends_with("/HEAD") {
        ChangeKind::Head
    } else if s.contains("/refs/") {
        ChangeKind::Refs
    } else if s.ends_with("/index") {
        ChangeKind::Index
    } else {
        return None;
    };
    Some((root, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify_str(roots: &[&str], p: &str) -> Option<ChangeKind> {
        let roots: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
        classify(&roots, Path::new(p)).map(|(_, k)| k)
    }

    #[test]
    fn classifies_git_internals() {
        let r = &["/repo"];
        assert_eq!(classify_str(r, "/repo/.git/HEAD"), Some(ChangeKind::Head));
        assert_eq!(
            classify_str(r, "/repo/.git/refs/heads/main"),
            Some(ChangeKind::Refs)
        );
        assert_eq!(classify_str(r, "/repo/.git/index"), Some(ChangeKind::Index));
        // Linked-worktree HEAD lives under .git/worktrees/<name>/HEAD.
        assert_eq!(
            classify_str(r, "/repo/.git/worktrees/x/HEAD"),
            Some(ChangeKind::Head)
        );

        assert_eq!(classify_str(r, "/repo/.git/objects/ab/cdef"), None);

        assert_eq!(classify_str(r, "/repo/.git/config"), None);
    }

    #[test]
    fn opening_or_reading_a_file_is_not_a_change() {
        use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind};
        for read in [
            EventKind::Access(AccessKind::Open(AccessMode::Any)),
            EventKind::Access(AccessKind::Open(AccessMode::Read)),
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
            EventKind::Access(AccessKind::Any),
        ] {
            assert!(!is_change(&read), "{read:?}");
        }
        for change in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Remove(RemoveKind::File),
            // A rescan request and anything the backend could not name must not be dropped.
            EventKind::Other,
            EventKind::Any,
        ] {
            assert!(is_change(&change), "{change:?}");
        }
    }

    #[test]
    fn noise_is_what_lies_under_a_noise_directory_and_not_the_directory_itself() {
        for inside in [
            "/repo/target/debug/build.rs",
            "/repo/web/node_modules/pkg/index.js",
            "target/debug/deps/x.o",
            "a/__pycache__/m.pyc",
        ] {
            assert!(in_noise_dir(Path::new(inside)), "{inside}");
            assert_eq!(classify_str(&["/repo"], inside), None, "{inside}");
        }
        for outside in [
            "/repo/target",
            "/repo/src/target.rs",
            "node_modules",
            "/repo/src/main.rs",
        ] {
            assert!(!in_noise_dir(Path::new(outside)), "{outside}");
        }
    }

    #[test]
    fn a_repository_under_a_noise_named_directory_still_reports_its_changes() {
        assert_eq!(
            classify_str(&["/work/target/repo"], "/work/target/repo/src/main.rs"),
            Some(ChangeKind::Worktree)
        );
        assert_eq!(
            classify_str(&["/work/target/repo"], "/work/target/repo/target/debug/x.o"),
            None
        );
    }

    #[test]
    fn classifies_worktree_files() {
        assert_eq!(
            classify_str(&["/repo"], "/repo/src/main.rs"),
            Some(ChangeKind::Worktree)
        );
    }

    #[test]
    fn unknown_root_is_dropped() {
        assert_eq!(classify_str(&["/repo"], "/elsewhere/file"), None);
    }

    #[test]
    fn longest_root_wins_for_nested_worktrees() {
        // A worktree nested under another repo's tree should attribute to the closer root.
        let roots = &["/repo", "/repo/wt/feat"];
        let got = {
            let roots: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
            classify(&roots, Path::new("/repo/wt/feat/src/x.rs")).map(|(r, _)| r)
        };
        assert_eq!(got, Some(PathBuf::from("/repo/wt/feat")));
    }
}
