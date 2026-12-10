//! Lane worktree roots as the daemon reports them. The webview is not trusted to say which
//! directories are worktrees, so every command that grants, opens or reveals a path checks it
//! against this list instead of taking the caller's word.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::state::AppState;

/// A miss refetches the lane list, because a lane created a moment ago is not in the cache yet.
/// This floor keeps a webview that asks about paths outside every lane from turning each ask into
/// a daemon call.
const MIN_REFETCH_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct LaneRootCache {
    fetched_at: Option<Instant>,
    roots: Vec<PathBuf>,
}

/// The canonical worktree roots in a `lane.list` result. Read loosely on purpose: only
/// `worktree.path` matters here, so a lane that gains or loses other fields still counts.
/// Roots that do not exist, the filesystem root and the home directory are left out; none of
/// them may ever be granted or opened wholesale. A folder whose drive has not answered is taken
/// as it was last resolved, and left out if it never was, so it is never read here.
pub(crate) fn roots_from_lane_list(lanes: &Value, home: Option<&Path>) -> Vec<PathBuf> {
    let home =
        home.map(|h| repomon_core::fs_health::canonical(h).unwrap_or_else(|| h.to_path_buf()));
    let mut roots: Vec<PathBuf> = lanes
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|lane| lane.get("worktree")?.get("path")?.as_str())
        .filter_map(|path| repomon_core::fs_health::canonical(Path::new(path)))
        .filter(|root| is_grantable_root(root, home.as_deref()))
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

/// Whether a canonical directory may stand for a worktree at all. `/` (or a drive root) and the
/// home directory hold far more than one checkout, so they are refused even if a lane names them.
pub(crate) fn is_grantable_root(root: &Path, canonical_home: Option<&Path>) -> bool {
    root.is_absolute() && root.parent().is_some() && Some(root) != canonical_home
}

/// The lane root that `canonical` is, or lies inside. Compared by path component, so
/// `/repo/lane-ab` is not inside `/repo/lane-a`.
pub(crate) fn root_containing<'a>(roots: &'a [PathBuf], canonical: &Path) -> Option<&'a Path> {
    roots
        .iter()
        .map(PathBuf::as_path)
        .find(|root| canonical.starts_with(root))
}

fn cached(state: &AppState) -> (Vec<PathBuf>, Option<Instant>) {
    let cache = state.lane_roots.lock().unwrap();
    (cache.roots.clone(), cache.fetched_at)
}

async fn fetch(state: &AppState) -> Result<Vec<PathBuf>, String> {
    let client = state
        .client
        .get()
        .ok_or_else(|| "The daemon connection is still starting.".to_string())?
        .clone();
    let lanes = client
        .call("lane.list", None)
        .await
        .map_err(|error| format!("Could not read the lane list: {error}"))?;
    let home = repomon_core::config::home();
    let roots = tauri::async_runtime::spawn_blocking(move || {
        roots_from_lane_list(&lanes, Some(home.as_path()))
    })
    .await
    .map_err(|error| format!("Could not read the lane list: {error}"))?;
    let mut cache = state.lane_roots.lock().unwrap();
    cache.roots = roots.clone();
    cache.fetched_at = Some(Instant::now());
    Ok(roots)
}

/// Run `pick` against the known lane roots, asking the daemon again when the cached list has no
/// answer and is old enough to have missed a new lane.
async fn lookup<T>(
    state: &AppState,
    pick: impl Fn(&[PathBuf]) -> Option<T>,
) -> Result<Option<T>, String> {
    let (roots, fetched_at) = cached(state);
    if let Some(found) = pick(&roots) {
        return Ok(Some(found));
    }
    if fetched_at.is_some_and(|at| at.elapsed() < MIN_REFETCH_INTERVAL) {
        return Ok(None);
    }
    Ok(pick(&fetch(state).await?))
}

/// The lane worktree that contains `canonical`, if the daemon knows one.
pub(crate) async fn containing_root(
    state: &AppState,
    canonical: &Path,
) -> Result<Option<PathBuf>, String> {
    lookup(state, |roots| {
        root_containing(roots, canonical).map(Path::to_path_buf)
    })
    .await
}

/// Whether `canonical` is exactly a lane's worktree root.
pub(crate) async fn is_root(state: &AppState, canonical: &Path) -> Result<bool, String> {
    lookup(state, |roots| {
        roots.iter().any(|root| root == canonical).then_some(())
    })
    .await
    .map(|found| found.is_some())
}

#[cfg(test)]
impl LaneRootCache {
    /// A cache that already holds `roots`, as if the daemon had just answered.
    pub(crate) fn primed(roots: Vec<PathBuf>) -> Self {
        Self {
            fetched_at: Some(Instant::now()),
            roots,
        }
    }
}

/// Keeps `Mutex<LaneRootCache>` nameable from `state.rs` without exposing the fields.
pub type SharedLaneRoots = Mutex<LaneRootCache>;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_only_existing_worktree_paths_and_ignores_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let lane = dir.path().join("lane-a");
        std::fs::create_dir(&lane).unwrap();
        let lanes = json!([
            { "id": 1, "worktree": { "path": lane.to_string_lossy(), "branch": "main" } },
            { "id": 2, "worktree": { "path": dir.path().join("gone").to_string_lossy() } },
            { "id": 3 },
            "not a lane",
            { "id": 4, "worktree": { "path": lane.to_string_lossy() } }
        ]);
        assert_eq!(
            roots_from_lane_list(&lanes, None),
            vec![lane.canonicalize().unwrap()]
        );
        assert!(roots_from_lane_list(&json!({ "lanes": [] }), None).is_empty());
        assert!(roots_from_lane_list(&Value::Null, None).is_empty());
    }

    #[test]
    fn never_treats_the_filesystem_root_or_home_as_a_worktree() {
        let home = tempfile::tempdir().unwrap();
        let lane = home.path().join("code").join("lane");
        std::fs::create_dir_all(&lane).unwrap();
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let lanes = json!([
            { "worktree": { "path": root } },
            { "worktree": { "path": home.path().to_string_lossy() } },
            { "worktree": { "path": lane.to_string_lossy() } }
        ]);
        assert_eq!(
            roots_from_lane_list(&lanes, Some(home.path())),
            vec![lane.canonicalize().unwrap()]
        );
        assert!(!is_grantable_root(Path::new(root), None));
        assert!(!is_grantable_root(Path::new("relative/lane"), None));
    }

    #[test]
    fn containment_is_by_component_not_by_prefix() {
        let roots = vec![PathBuf::from("/repo/lane-a"), PathBuf::from("/repo/lane-b")];
        assert_eq!(
            root_containing(&roots, Path::new("/repo/lane-a/src/main.rs")),
            Some(Path::new("/repo/lane-a"))
        );
        assert_eq!(
            root_containing(&roots, Path::new("/repo/lane-b")),
            Some(Path::new("/repo/lane-b"))
        );
        assert_eq!(root_containing(&roots, Path::new("/repo/lane-ab/x")), None);
        assert_eq!(root_containing(&roots, Path::new("/repo")), None);
        assert_eq!(root_containing(&roots, Path::new("/etc/passwd")), None);
    }

    #[test]
    fn last_known_lanes_remain_grantable_when_their_folder_answers() {
        let dir = tempfile::tempdir().unwrap();
        let lane = dir.path().join("lane-a");
        std::fs::create_dir(&lane).unwrap();
        let lanes = json!([
            {
                "id": 1,
                "worktree": { "path": lane.to_string_lossy() },
                "state": { "last_known": true }
            }
        ]);
        assert_eq!(
            roots_from_lane_list(&lanes, None),
            vec![lane.canonicalize().unwrap()]
        );
    }
}
