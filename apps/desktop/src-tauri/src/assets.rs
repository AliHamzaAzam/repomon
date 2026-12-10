//! Grants worktree access to Tauri’s asset protocol so large binary viewers can stream files
//! without the capped base64 RPC.

use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager, State};

use crate::lanes;
use crate::state::AppState;

/// Rejects anything that isn't an existing directory - a file, a symlink to a file, or a path
/// that doesn't exist yet - since the whole point of scoping to a worktree *root* is that callers
/// only ever grant a directory, never a caller-chosen file. Returns where the directory really
/// is, so a symlink is judged by its target.
fn validate_directory(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Err(format!("{} is not an existing directory", path.display()));
    }
    path.canonicalize()
        .map_err(|_| format!("{} is not an existing directory", path.display()))
}

/// Idempotently grants recursive asset-protocol access to a worktree root for streamed file
/// previews. The directory has to be a lane worktree the daemon knows: the webview names it, but
/// does not get to decide that `/`, the home directory or any other folder is one.
#[tauri::command]
pub async fn allow_worktree_assets(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<(), String> {
    let canonical =
        tauri::async_runtime::spawn_blocking(move || validate_directory(Path::new(&path)))
            .await
            .map_err(|error| error.to_string())??;
    if !lanes::is_root(&state, &canonical).await? {
        return Err(format!(
            "{} is not a lane worktree",
            canonical.to_string_lossy()
        ));
    }
    app.asset_protocol_scope()
        .allow_directory(&canonical, true)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lanes::LaneRootCache;

    #[test]
    fn rejects_a_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        assert!(validate_directory(&missing).is_err());
    }

    #[test]
    fn rejects_a_path_that_is_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("worktree.txt");
        std::fs::write(&file_path, "not a directory").unwrap();
        assert!(validate_directory(&file_path).is_err());
    }

    #[test]
    fn allows_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            validate_directory(dir.path()).unwrap(),
            dir.path().canonicalize().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_is_judged_by_where_it_points() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            validate_directory(&link).unwrap(),
            real.canonicalize().unwrap()
        );
    }

    #[tokio::test]
    async fn only_a_known_lane_root_counts_as_a_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let lane = dir.path().canonicalize().unwrap().join("lane");
        std::fs::create_dir_all(lane.join("src")).unwrap();
        let state = AppState::new(dir.path().join("unused.sock"));
        *state.lane_roots.lock().unwrap() = LaneRootCache::primed(vec![lane.clone()]);

        assert!(lanes::is_root(&state, &lane).await.unwrap());
        // Not the lane's parent, not a folder inside it, not the filesystem root. The cache was
        // filled a moment ago, so none of these reaches for the daemon.
        for other in [dir.path().canonicalize().unwrap(), lane.join("src")] {
            assert!(!lanes::is_root(&state, &other).await.unwrap());
        }
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        assert!(!lanes::is_root(&state, Path::new(root)).await.unwrap());
    }

    #[tokio::test]
    async fn an_unknown_directory_is_refused_while_the_daemon_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(dir.path().join("unused.sock"));
        // Nothing cached and no client: the check fails closed instead of granting.
        assert!(lanes::is_root(&state, dir.path()).await.is_err());
    }
}
