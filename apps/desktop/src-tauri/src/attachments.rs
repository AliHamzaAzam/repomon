//! Keeps pasted attachments outside the worktree and alive after the composer is cleared.
use std::io::Write;
use std::path::{Path, PathBuf};

use tauri::Manager;

use crate::lanes;
use crate::state::AppState;

const MAX_BYTES: usize = 20 * 1024 * 1024;

fn persist(root: &Path, name: &str, bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err("Choose a nonempty attachment smaller than 20 MB.".into());
    }
    // No caller-controlled directories. Keep an extension so the receiving agent recognizes
    // images, and create exclusively so simultaneous pastes cannot overwrite one another.
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(100)
        .collect();
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let mut file = tempfile::Builder::new()
        .prefix("attachment-")
        .suffix(&format!("-{name}"))
        .tempfile_in(root)
        .map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())?;
    let (_, path) = file.keep().map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn save_chat_attachment(
    app: tauri::AppHandle,
    name: String,
    bytes: Vec<u8>,
) -> Result<String, String> {
    let root = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("attachments");
    tauri::async_runtime::spawn_blocking(move || persist(&root, &name, &bytes))
        .await
        .map_err(|e| e.to_string())?
}

/// The image types a transcript thumbnail may be. Mirrors `isImageAttachment` in
/// `AttachmentChip.tsx`; SVG is left out on purpose.
const IMAGE_EXTENSIONS: [&str; 10] = [
    "png", "jpg", "jpeg", "gif", "webp", "heic", "avif", "bmp", "tif", "tiff",
];

fn has_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|image| extension.eq_ignore_ascii_case(image))
        })
}

/// Where the file really is, provided it is a bounded image. The extension is checked on the
/// resolved path, not the name that was asked for: `shot.png` linked to a private key resolves to
/// a file that is not an image and is refused.
fn preview_file(path: &Path) -> Result<PathBuf, String> {
    let canonical = path.canonicalize().map_err(|_| "Attachment unavailable")?;
    let meta = canonical.metadata().map_err(|_| "Attachment unavailable")?;
    if !meta.is_file() || meta.len() > MAX_BYTES as u64 || !has_image_extension(&canonical) {
        return Err("Attachment preview unavailable".into());
    }
    Ok(canonical)
}

/// Whether `canonical` is a file inside the app's own attachments directory.
fn in_attachments_dir(attachments: &Path, canonical: &Path) -> bool {
    attachments
        .canonicalize()
        .is_ok_and(|root| canonical != root && canonical.starts_with(root))
}

/// Grant only the requested file, never its parent directory, and only when it is somewhere a
/// transcript thumbnail can legitimately come from: the app's attachments directory, a lane
/// worktree the daemon knows, or a file the asset protocol may already read (one the user chose
/// in the native file picker this session). A path that merely appears in transcript text earns
/// nothing. The asset protocol streams image bytes without embedding filesystem paths into
/// transcript prose.
#[tauri::command]
pub async fn allow_chat_attachment_preview(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    path: String,
) -> Result<String, String> {
    let attachments = app
        .path()
        .app_data_dir()
        .map_err(|_| "Attachment unavailable")?
        .join("attachments");
    let (path, ours) = tauri::async_runtime::spawn_blocking(move || {
        let canonical = preview_file(Path::new(&path))?;
        let ours = in_attachments_dir(&attachments, &canonical);
        Ok::<_, String>((canonical, ours))
    })
    .await
    .map_err(|_| "Attachment unavailable")??;
    let scope = app.asset_protocol_scope();
    if scope.is_allowed(&path) {
        return Ok(path.to_string_lossy().into_owned());
    }
    if !ours
        && lanes::containing_root(&state, &path)
            .await
            .map_err(|_| "Attachment preview unavailable")?
            .is_none()
    {
        return Err("Attachment preview unavailable".into());
    }
    scope
        .allow_file(&path)
        .map_err(|_| "Attachment unavailable")?;
    Ok(path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_bytes_and_extension_without_traversal_or_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let first = persist(dir.path(), "../../image.png", b"image bytes").unwrap();
        let second = persist(dir.path(), "../../image.png", b"other image").unwrap();
        assert_ne!(first, second);
        assert_eq!(Path::new(&first).parent(), Some(dir.path()));
        assert!(first.ends_with(".png"));
        assert_eq!(std::fs::read(first).unwrap(), b"image bytes");
    }
    #[test]
    fn preview_requires_an_existing_bounded_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = persist(dir.path(), "image.png", b"image bytes").unwrap();
        assert_eq!(
            preview_file(Path::new(&file)).unwrap(),
            Path::new(&file).canonicalize().unwrap()
        );
        assert!(preview_file(dir.path()).is_err());
        assert!(preview_file(&dir.path().join("missing.png")).is_err());
        let large = dir.path().join("large.png");
        std::fs::File::create(&large)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        assert!(preview_file(&large).is_err());
    }
    #[test]
    fn the_image_types_are_the_ones_the_transcript_treats_as_images() {
        // `isImageAttachment` decides which attachments ask for a thumbnail at all. If its list
        // changes, this one has to change with it.
        let chip = include_str!("../../src/components/controls/AttachmentChip.tsx");
        assert!(
            chip.contains(r"/\.(png|jpe?g|gif|webp|heic|avif|bmp|tiff?)$/i"),
            "AttachmentChip.tsx changed its image types; update IMAGE_EXTENSIONS to match"
        );
        let mut ours = IMAGE_EXTENSIONS.to_vec();
        ours.sort_unstable();
        assert_eq!(
            ours,
            [
                "avif", "bmp", "gif", "heic", "jpeg", "jpg", "png", "tif", "tiff", "webp"
            ]
        );
    }
    #[test]
    fn preview_refuses_a_file_that_is_not_an_image_once_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("notes.txt");
        std::fs::write(&note, "not an image").unwrap();
        assert!(preview_file(&note).is_err());
        let upper = dir.path().join("SHOT.PNG");
        std::fs::write(&upper, "image bytes").unwrap();
        assert!(preview_file(&upper).is_ok());
        let vector = dir.path().join("drawing.svg");
        std::fs::write(&vector, "<svg/>").unwrap();
        assert!(preview_file(&vector).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn preview_judges_a_symlink_by_its_target_not_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("id_ed25519");
        std::fs::write(&secret, "private key").unwrap();
        let disguised = dir.path().join("a.png");
        std::os::unix::fs::symlink(&secret, &disguised).unwrap();
        assert!(preview_file(&disguised).is_err());

        let image = dir.path().join("real.png");
        std::fs::write(&image, "image bytes").unwrap();
        let alias = dir.path().join("alias.png");
        std::os::unix::fs::symlink(&image, &alias).unwrap();
        assert_eq!(preview_file(&alias).unwrap(), image.canonicalize().unwrap());
    }
    #[test]
    fn only_files_inside_the_attachments_directory_are_ours() {
        let dir = tempfile::tempdir().unwrap();
        let attachments = dir.path().join("attachments");
        let saved = persist(&attachments, "image.png", b"image bytes").unwrap();
        let saved = Path::new(&saved).canonicalize().unwrap();
        assert!(in_attachments_dir(&attachments, &saved));

        let outside = dir.path().join("elsewhere.png");
        std::fs::write(&outside, "image bytes").unwrap();
        assert!(!in_attachments_dir(
            &attachments,
            &outside.canonicalize().unwrap()
        ));
        // A sibling whose name merely starts the same way is not inside.
        let sibling = dir.path().join("attachments-old");
        std::fs::create_dir(&sibling).unwrap();
        let stray = sibling.join("image.png");
        std::fs::write(&stray, "image bytes").unwrap();
        assert!(!in_attachments_dir(
            &attachments,
            &stray.canonicalize().unwrap()
        ));
        // The directory itself is not a file in it, and a missing directory holds nothing.
        assert!(!in_attachments_dir(
            &attachments,
            &attachments.canonicalize().unwrap()
        ));
        assert!(!in_attachments_dir(&dir.path().join("missing"), &saved));
    }
    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_attachments_directory_is_not_ours() {
        let dir = tempfile::tempdir().unwrap();
        let attachments = dir.path().join("attachments");
        std::fs::create_dir(&attachments).unwrap();
        let outside = dir.path().join("private.png");
        std::fs::write(&outside, "image bytes").unwrap();
        let link = attachments.join("attachment-link.png");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let resolved = preview_file(&link).unwrap();
        assert!(!in_attachments_dir(&attachments, &resolved));
    }
    #[tokio::test]
    async fn a_path_outside_every_lane_is_not_in_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let lane = root.join("lane");
        std::fs::create_dir(&lane).unwrap();
        let state = AppState::new(root.join("unused.sock"));
        *state.lane_roots.lock().unwrap() = lanes::LaneRootCache::primed(vec![lane.clone()]);
        assert_eq!(
            lanes::containing_root(&state, &lane.join("shot.png"))
                .await
                .unwrap(),
            Some(lane)
        );
        assert_eq!(
            lanes::containing_root(&state, &root.join("shot.png"))
                .await
                .unwrap(),
            None
        );
    }
    #[test]
    fn rejects_empty_and_oversized_attachments() {
        let dir = tempfile::tempdir().unwrap();
        assert!(persist(dir.path(), "empty.png", &[]).is_err());
        assert!(persist(dir.path(), "big.png", &vec![0; MAX_BYTES + 1]).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
