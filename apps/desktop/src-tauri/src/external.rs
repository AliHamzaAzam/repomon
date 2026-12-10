//! Hands a worktree file to the system's own apps: the default viewer, or the file manager.
//!
//! The opener plugin's webview commands are not granted. Its path scope is fixed at build time
//! and cannot name worktrees, which live wherever the user keeps their repositories, and its
//! reveal command has no scope at all. These commands do the same two jobs after checking the
//! path against the daemon's lane list.

use std::path::{Path, PathBuf};

use tauri::State;

use crate::lanes;
use crate::state::AppState;

/// What the image and PDF viewers show, and so all that "Open in system viewer" may hand over.
/// Anything else in a worktree (scripts, app bundles, shortcuts) is not opened from here.
const VIEWER_EXTENSIONS: [&str; 8] = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "pdf"];

/// Where the file really is, provided it is a regular file of a type the viewers show. Checked
/// on the resolved path, so a link named `chart.png` that points at a program is refused.
pub(crate) fn openable_file(path: &Path) -> Result<PathBuf, String> {
    let canonical = path
        .canonicalize()
        .map_err(|_| "This file is no longer there.".to_string())?;
    let viewable = canonical
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            VIEWER_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
    if !canonical.is_file() || !viewable {
        return Err("Only images and PDFs can be opened in the system viewer.".into());
    }
    Ok(canonical)
}

/// The item to select in the file manager: the entry itself inside its real directory. A link is
/// revealed where it sits rather than where it points.
pub(crate) fn revealable_path(path: &Path) -> Result<PathBuf, String> {
    let gone = || "This item is no longer there.".to_string();
    std::fs::symlink_metadata(path).map_err(|_| gone())?;
    let name = path.file_name().ok_or_else(gone)?;
    let parent = path
        .parent()
        .ok_or_else(gone)?
        .canonicalize()
        .map_err(|_| gone())?;
    Ok(parent.join(name))
}

/// The spelling the system shell understands. Windows canonical paths carry a `\\?\` prefix that
/// some file handlers reject.
fn shell_path(canonical: &Path) -> String {
    let text = canonical.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => text.into_owned(),
    }
}

async fn inside_a_lane(state: &AppState, target: &Path) -> Result<(), String> {
    match lanes::containing_root(state, target).await? {
        Some(_) => Ok(()),
        None => Err("This path is not inside a lane worktree.".into()),
    }
}

/// Open an image or PDF from a lane worktree in the system's default viewer.
#[tauri::command]
pub async fn open_worktree_file(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let target = tauri::async_runtime::spawn_blocking(move || openable_file(Path::new(&path)))
        .await
        .map_err(|error| error.to_string())??;
    inside_a_lane(&state, &target).await?;
    tauri_plugin_opener::open_path(shell_path(&target), None::<&str>)
        .map_err(|error| error.to_string())
}

/// Select a file or folder from a lane worktree in the system file manager.
#[tauri::command]
pub async fn reveal_worktree_path(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let target = tauri::async_runtime::spawn_blocking(move || revealable_path(Path::new(&path)))
        .await
        .map_err(|error| error.to_string())??;
    inside_a_lane(&state, &target).await?;
    tauri_plugin_opener::reveal_item_in_dir(shell_path(&target)).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lanes::LaneRootCache;

    #[test]
    fn only_viewer_file_types_are_opened() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["chart.png", "Report.PDF", "photo.jpeg", "icon.ico"] {
            let file = dir.path().join(name);
            std::fs::write(&file, "bytes").unwrap();
            assert_eq!(openable_file(&file).unwrap(), file.canonicalize().unwrap());
        }
        for name in [
            "run.sh",
            "setup.command",
            "tool.exe",
            "page.html",
            "drawing.svg",
            "noext",
        ] {
            let file = dir.path().join(name);
            std::fs::write(&file, "bytes").unwrap();
            assert!(openable_file(&file).is_err(), "{name} should be refused");
        }
        assert!(openable_file(&dir.path().join("missing.png")).is_err());
        let folder = dir.path().join("folder.png");
        std::fs::create_dir(&folder).unwrap();
        assert!(openable_file(&folder).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_opened_as_what_it_points_at() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("payload.sh");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        let disguised = dir.path().join("chart.png");
        std::os::unix::fs::symlink(&program, &disguised).unwrap();
        assert!(openable_file(&disguised).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_revealed_where_it_sits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "x").unwrap();
        let lane = root.join("lane");
        std::fs::create_dir(&lane).unwrap();
        let link = lane.join("link.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert_eq!(revealable_path(&link).unwrap(), link);
        // A trailing separator still names the folder itself.
        let spelled = format!("{}/", lane.display());
        assert_eq!(revealable_path(Path::new(&spelled)).unwrap(), lane);
        assert!(revealable_path(&lane.join("missing")).is_err());
    }

    #[test]
    fn windows_verbatim_drive_paths_lose_their_prefix_and_nothing_else_changes() {
        assert_eq!(
            shell_path(Path::new(r"\\?\C:\repo\a.png")),
            r"C:\repo\a.png"
        );
        assert_eq!(
            shell_path(Path::new(r"\\?\UNC\server\share\a.png")),
            r"\\?\UNC\server\share\a.png"
        );
        assert_eq!(
            shell_path(Path::new("/repo/lane/a.png")),
            "/repo/lane/a.png"
        );
    }

    #[tokio::test]
    async fn a_path_outside_every_lane_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let lane = root.join("lane");
        std::fs::create_dir(&lane).unwrap();
        let state = AppState::new(root.join("unused.sock"));
        *state.lane_roots.lock().unwrap() = LaneRootCache::primed(vec![lane.clone()]);

        assert!(
            inside_a_lane(&state, &lane.join("docs/report.pdf"))
                .await
                .is_ok()
        );
        assert!(inside_a_lane(&state, &lane).await.is_ok());
        assert!(
            inside_a_lane(&state, &root.join("report.pdf"))
                .await
                .is_err()
        );
        assert!(
            inside_a_lane(&state, Path::new("/etc/passwd"))
                .await
                .is_err()
        );
    }
}
