//! Implements local worktree file operations. Canonical path containment, including symlink
//! resolution, prevents access outside the lane root; new files validate their existing parent
//! path.

use std::collections::HashSet;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use base64::Engine;
use repomon_core::model::{
    FileCreateResult, FileDeleteResult, FileDiffBaseResult, FileEntry, FileListResult,
    FileReadRawResult, FileReadResult, FileRenameResult, FileSearchHit, FileSearchResult,
    FileWriteResult,
};

use crate::ext::canonical_prefix;

/// Cap on entries returned by one `file.list` call. A directory level, not a recursive tree, but
/// still needs a backstop (e.g. a `node_modules` targeted directly).
pub const LIST_CAP: usize = 2000;

/// Cap on `file.read`'s content size. Past this the RPC rejects rather than truncates - see
/// [`ReadError::TooLarge`].
pub const READ_CAP_BYTES: u64 = 8 * 1024 * 1024;

/// Threshold above which a file is flagged as `large` (over 2 MiB) for read-only mode in editor.
pub const LARGE_FILE_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024;

/// How many leading bytes to sniff for a null byte when classifying binary vs. text.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// Resolves a relative worktree path only after rejecting absolute paths and parent traversal and
/// verifying canonical containment, including symlinks and nonexistent tails.
pub fn worktree_path_allowed(root: &Path, rel: &str) -> Option<PathBuf> {
    let candidate = Path::new(rel);
    if candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let joined = root.join(candidate);
    let root_resolved = canonical_prefix(root)?;
    let target_resolved = canonical_prefix(&joined)?;
    if target_resolved.starts_with(&root_resolved) {
        Some(joined)
    } else {
        None
    }
}

/// Lists one validated directory level, excluding .git, flagging ignored entries with one batched
/// probe, and capping results sorted directories-first by name.
pub fn list_dir(root: &Path, dir: &Path) -> io::Result<FileListResult> {
    let mut raw = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue; // skip non-UTF8 names; nothing in FileEntry could represent them anyway
        };
        if name == ".git" {
            continue; // always excluded, independent of gitignore
        }
        let path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let size = if is_dir {
            None
        } else {
            std::fs::metadata(&path).ok().map(|m| m.len())
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        raw.push((name, rel, is_dir, size));
    }
    raw.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then(a.0.to_lowercase().cmp(&b.0.to_lowercase()))
    });
    let truncated = raw.len() > LIST_CAP;
    raw.truncate(LIST_CAP);

    let rel_paths: Vec<String> = raw.iter().map(|(_, rel, ..)| rel.clone()).collect();
    let ignored = check_ignored(root, &rel_paths);
    let entries = raw
        .into_iter()
        .map(|(name, rel, is_dir, size)| FileEntry {
            ignored: ignored.contains(&rel),
            name,
            path: rel,
            is_dir,
            size,
        })
        .collect();
    Ok(FileListResult { entries, truncated })
}

/// How many paths one `git check-ignore` child is asked about.
const CHECK_IGNORE_CHUNK: usize = 1000;

/// Runs one `git check-ignore` over `payload`, which holds NUL-terminated relative paths.
fn run_check_ignore(root: &Path, payload: Vec<u8>) -> io::Result<std::process::Output> {
    use std::io::Write;
    use std::process::Stdio;

    // NOTE(deadline): this child has no ceiling yet. `process::output_with_deadline` nulls stdin,
    // so switching needs either stdin support there or the paths passed another way.
    let mut child = repomon_core::git::read_only_command(root)
        // `-z` on both sides: without it git quotes any path with a non-ASCII byte in its
        // answer, which then never compares equal to the path that was asked about.
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdin = child.stdin.take();
    // Feed stdin from its own thread while this one drains stdout. Writing the whole payload
    // first deadlocks as soon as git has filled the stdout pipe and stopped reading: with a
    // thousand long ignored paths both pipes are full and neither side can move.
    std::thread::scope(|scope| {
        if let Some(mut stdin) = stdin {
            scope.spawn(move || {
                let _ = stdin.write_all(&payload);
                // Dropping `stdin` closes the pipe, which is how git learns the list has ended.
            });
        }
        child.wait_with_output()
    })
}

/// One chunk's ignored paths, and whether git answered normally (exit 0 or 1; 1 only means
/// nothing matched).
fn ignored_in_chunk(root: &Path, chunk: &[String]) -> io::Result<(HashSet<String>, bool)> {
    let mut payload = Vec::with_capacity(chunk.iter().map(|p| p.len() + 1).sum());
    for path in chunk {
        payload.extend_from_slice(path.as_bytes());
        payload.push(0);
    }
    let out = run_check_ignore(root, payload)?;
    let ignored = out
        .stdout
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    Ok((ignored, matches!(out.status.code(), Some(0 | 1))))
}

/// Batch-classifies ignored paths, returning no ignored entries on failure because this display
/// hint does not enforce path containment.
pub(crate) fn check_ignored(root: &Path, rel_paths: &[String]) -> HashSet<String> {
    let mut result = HashSet::new();
    for chunk in rel_paths.chunks(CHECK_IGNORE_CHUNK) {
        // A failed spawn skips the chunk. A failing exit code is a real error too, but whatever
        // it did print is still safe to use, for the same fail-open reasoning as above.
        if let Ok((ignored, _)) = ignored_in_chunk(root, chunk) {
            result.extend(ignored);
        }
    }
    result
}

/// [`check_ignored`] for a caller that remembers the answer: an error here means git did not
/// answer, which must never be remembered as "none of these are ignored".
pub(crate) fn try_check_ignored(root: &Path, rel_paths: &[String]) -> io::Result<HashSet<String>> {
    let mut result = HashSet::new();
    for chunk in rel_paths.chunks(CHECK_IGNORE_CHUNK) {
        let (ignored, answered) = ignored_in_chunk(root, chunk)?;
        if !answered {
            return Err(io::Error::other("git check-ignore did not answer"));
        }
        result.extend(ignored);
    }
    Ok(result)
}

/// Cap on recursive file indexing for `file.index`. Past this the walk stops and sets truncated.
pub const INDEX_CAP: usize = 50_000;

/// Recursively index non-ignored files within `root` (relative paths with `/` separator).
/// Skips `.git` and gitignored directories (e.g. `node_modules`, `target`) without descending into them.
pub fn index_worktree(root: &Path) -> io::Result<(Vec<String>, bool)> {
    let mut files: Vec<String> = Vec::new();
    let mut current_dirs = vec![root.to_path_buf()];
    let mut truncated = false;

    while !current_dirs.is_empty() && !truncated {
        let mut next_dirs = Vec::new();
        let mut next_dir_rels = Vec::new();

        for dir in current_dirs {
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => continue,
            };

            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if name == ".git" {
                    continue;
                }
                let path = entry.path();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                let rel = match path.strip_prefix(root) {
                    Ok(p) => p.to_string_lossy().replace('\\', "/"),
                    Err(_) => continue,
                };

                if is_dir {
                    let dir_rel = format!("{rel}/");
                    next_dirs.push(path);
                    next_dir_rels.push(dir_rel);
                } else {
                    files.push(rel);
                    if files.len() >= INDEX_CAP {
                        truncated = true;
                        break;
                    }
                }
            }
            if truncated {
                break;
            }
        }

        if truncated || next_dirs.is_empty() {
            break;
        }

        // Batch-prune ignored directories so we never descend into them.
        let ignored_dirs = check_ignored(root, &next_dir_rels);
        current_dirs = next_dirs
            .into_iter()
            .zip(next_dir_rels)
            .filter_map(|(d, rel)| {
                if ignored_dirs.contains(&rel) {
                    None
                } else {
                    Some(d)
                }
            })
            .collect();
    }

    // Filter collected files for gitignored files (e.g. *.log, secret files)
    let ignored_files = check_ignored(root, &files);
    let mut valid_paths: Vec<String> = files
        .into_iter()
        .filter(|rel| !ignored_files.contains(rel))
        .collect();

    valid_paths.sort();
    Ok((valid_paths, truncated))
}

/// Why `read_file` refused to hand back a file's content.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// A null byte in the first [`BINARY_SNIFF_BYTES`], or content that isn't valid UTF-8.
    Binary,
    /// Larger than [`READ_CAP_BYTES`]. Carries the actual size for the error message.
    TooLarge(u64),
}
impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        ReadError::Io(e)
    }
}

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico"];

pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("pdf"))
        .unwrap_or(false)
}

pub fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("bmp") => "image/bmp",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}

/// Read a worktree file for the editor. Detects text, binary, and image files.
/// Deliberately does NOT truncate on oversized file: oversized files are hard rejections.
pub fn read_file(path: &Path) -> Result<FileReadResult, ReadError> {
    let meta = std::fs::metadata(path)?;
    let size = meta.len();
    if size > READ_CAP_BYTES {
        return Err(ReadError::TooLarge(size));
    }
    let mtime_ms = mtime_ms_of(&meta)?;
    let large = size > LARGE_FILE_THRESHOLD_BYTES;

    if is_image_path(path) {
        return Ok(FileReadResult {
            content: String::new(),
            mtime_ms,
            size,
            truncated: false,
            kind: "image".to_string(),
            large,
        });
    }

    if is_pdf_path(path) {
        return Ok(FileReadResult {
            content: String::new(),
            mtime_ms,
            size,
            truncated: false,
            kind: "pdf".to_string(),
            large,
        });
    }

    let bytes = std::fs::read(path)?;
    let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
    if bytes[..sniff_len].contains(&0u8) {
        return Ok(FileReadResult {
            content: String::new(),
            mtime_ms,
            size,
            truncated: false,
            kind: "binary".to_string(),
            large,
        });
    }

    match String::from_utf8(bytes) {
        Ok(content) => Ok(FileReadResult {
            content,
            mtime_ms,
            size,
            truncated: false,
            kind: "text".to_string(),
            large,
        }),
        Err(_) => Ok(FileReadResult {
            content: String::new(),
            mtime_ms,
            size,
            truncated: false,
            kind: "binary".to_string(),
            large,
        }),
    }
}

/// Read raw file bytes, returning base64 payload and MIME type under the same 8 MiB cap.
pub fn read_file_raw(path: &Path) -> Result<FileReadRawResult, ReadError> {
    let meta = std::fs::metadata(path)?;
    let size = meta.len();
    if size > READ_CAP_BYTES {
        return Err(ReadError::TooLarge(size));
    }
    let data = std::fs::read(path)?;
    let mime = mime_for_path(path).to_string();
    let base64 = base64::engine::general_purpose::STANDARD.encode(&data);
    Ok(FileReadRawResult { base64, mime, size })
}

/// Returns the bounded HEAD version of a file with its content classification.
pub fn diff_base(root: &Path, rel: &str) -> Result<FileDiffBaseResult, ReadError> {
    diff_base_capped(root, rel, READ_CAP_BYTES)
}

/// Implements [`diff_base`] with the size cap threaded through explicitly, so a test can shrink
/// it instead of committing an 8 MiB blob just to exercise the too-large path.
fn diff_base_capped(root: &Path, rel: &str, cap: u64) -> Result<FileDiffBaseResult, ReadError> {
    let norm_rel = rel.trim_start_matches("./").trim_start_matches('/');
    if is_image_path(Path::new(norm_rel)) {
        return Ok(FileDiffBaseResult {
            content: None,
            kind: "binary".to_string(),
        });
    }

    let arg = format!("HEAD:{norm_rel}");

    // Check blob size before materializing content; a missing blob is handled by the read path.
    // Read-only invocations: the repository's configuration must not get to run anything.
    let size_child = repomon_core::git::read_only_command(root)
        .args(["cat-file", "-s", &arg])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let size_out = size_child.wait_with_output()?;
    if !size_out.status.success() {
        return Ok(FileDiffBaseResult {
            content: None,
            kind: "missing".to_string(),
        });
    }
    let size: u64 = String::from_utf8_lossy(&size_out.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    if size > cap {
        return Err(ReadError::TooLarge(size));
    }

    let child = repomon_core::git::read_only_command(root)
        .args(repomon_core::git::read_only_args(&["show", &arg]))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;

    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Ok(FileDiffBaseResult {
            content: None,
            kind: "missing".to_string(),
        });
    }

    let bytes = out.stdout;
    let size = bytes.len() as u64;
    if size > cap {
        return Err(ReadError::TooLarge(size));
    }

    let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
    if bytes[..sniff_len].contains(&0u8) {
        return Ok(FileDiffBaseResult {
            content: None,
            kind: "binary".to_string(),
        });
    }

    match String::from_utf8(bytes) {
        Ok(content) => Ok(FileDiffBaseResult {
            content: Some(content),
            kind: "text".to_string(),
        }),
        Err(_) => Ok(FileDiffBaseResult {
            content: None,
            kind: "binary".to_string(),
        }),
    }
}

/// Why `write_file` refused to write.
#[derive(Debug)]
pub enum WriteError {
    Io(io::Error),
    /// The expected modification time differs from disk, including a file deleted since the caller
    /// read it.
    Conflict {
        expected_ms: u64,
        actual_ms: Option<u64>,
    },
    /// The parent directory doesn't exist. v1 doesn't `mkdir -p`.
    NoParentDir,
}
impl From<io::Error> for WriteError {
    fn from(e: io::Error) -> Self {
        WriteError::Io(e)
    }
}

/// Write a worktree file atomically (sibling temp file + rename - the same pattern
/// `ensure_antigravity_mcp_registration` uses for config saves), optionally guarded by an
/// optimistic-concurrency check against the mtime the editor last read.
pub fn write_file(
    path: &Path,
    content: &str,
    expected_mtime_ms: Option<u64>,
) -> Result<FileWriteResult, WriteError> {
    if let Some(expected) = expected_mtime_ms {
        match std::fs::metadata(path) {
            Ok(meta) => {
                let actual = mtime_ms_of(&meta)?;
                if actual != expected {
                    return Err(WriteError::Conflict {
                        expected_ms: expected,
                        actual_ms: Some(actual),
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(WriteError::Conflict {
                    expected_ms: expected,
                    actual_ms: None,
                });
            }
            Err(e) => return Err(e.into()),
        }
    }
    let parent = path.parent().ok_or(WriteError::NoParentDir)?;
    if !parent.is_dir() {
        return Err(WriteError::NoParentDir);
    }
    let file_name = path.file_name().ok_or(WriteError::NoParentDir)?;
    // The temporary file gets a name nobody could have prepared, and is created exclusively
    // without following a symlink. A repository that ships `<name>.repomon-tmp` as a link to a
    // file outside the worktree (a fixed name was used before) would otherwise have the save
    // written through the link, and the link then renamed over the file being saved.
    let tmp_path = parent.join(format!(
        ".{}.{}.repomon-tmp",
        file_name.to_string_lossy(),
        repomon_core::private_fs::random_hex(8)
    ));
    // An ordinary file in a worktree, not a secret: the umask decides, as for any new file, and
    // a file being replaced keeps its own mode (an executable script stays executable).
    let existing = std::fs::metadata(path).ok().map(|meta| meta.permissions());
    let written = (|| -> io::Result<()> {
        let mut file = repomon_core::private_fs::create_new_with_mode(&tmp_path, 0o666)?;
        if let Some(permissions) = existing {
            file.set_permissions(permissions)?;
        }
        io::Write::write_all(&mut file, content.as_bytes())?;
        drop(file);
        std::fs::rename(&tmp_path, path)
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error.into());
    }
    let meta = std::fs::metadata(path)?;
    Ok(FileWriteResult {
        mtime_ms: mtime_ms_of(&meta)?,
        size: meta.len(),
    })
}

fn mtime_ms_of(meta: &std::fs::Metadata) -> io::Result<u64> {
    let modified = meta.modified()?;
    let dur = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    Ok(dur.as_millis() as u64)
}

/// Check whether the given byte buffer appears to be binary by sniffing the first
/// [`BINARY_SNIFF_BYTES`] bytes for null bytes.
pub fn is_binary_buffer(bytes: &[u8]) -> bool {
    let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
    bytes[..sniff_len].contains(&0u8)
}

/// Error returned when creating a file or directory.
#[derive(Debug)]
pub enum CreateError {
    AlreadyExists,
    Escape,
    Io(io::Error),
}

impl From<io::Error> for CreateError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::AlreadyExists {
            CreateError::AlreadyExists
        } else {
            CreateError::Io(e)
        }
    }
}

/// Create a new empty file or directory inside `root`.
/// Parent directories are automatically created if they do not exist.
pub fn create_file_or_dir(
    root: &Path,
    rel: &str,
    is_dir: bool,
) -> Result<FileCreateResult, CreateError> {
    let clean_rel = rel.trim_matches('/').replace('\\', "/");
    if clean_rel.is_empty() || clean_rel == "." {
        return Err(CreateError::Escape);
    }
    let Some(path) = worktree_path_allowed(root, &clean_rel) else {
        return Err(CreateError::Escape);
    };
    if path.exists() || std::fs::symlink_metadata(&path).is_ok() {
        return Err(CreateError::AlreadyExists);
    }
    if is_dir {
        std::fs::create_dir_all(&path)?;
    } else {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
    }
    Ok(FileCreateResult {
        path: clean_rel,
        is_dir,
    })
}

/// Error returned when renaming a file or directory.
#[derive(Debug)]
pub enum RenameError {
    NotFound,
    AlreadyExists,
    Escape,
    Io(io::Error),
}

impl From<io::Error> for RenameError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => RenameError::NotFound,
            io::ErrorKind::AlreadyExists => RenameError::AlreadyExists,
            _ => RenameError::Io(e),
        }
    }
}

/// Rename or move a path within `root`.
pub fn rename_path(
    root: &Path,
    from_rel: &str,
    to_rel: &str,
) -> Result<FileRenameResult, RenameError> {
    let clean_from = from_rel.trim_matches('/').replace('\\', "/");
    let clean_to = to_rel.trim_matches('/').replace('\\', "/");
    if clean_from.is_empty() || clean_from == "." || clean_to.is_empty() || clean_to == "." {
        return Err(RenameError::Escape);
    }
    let Some(from_path) = worktree_path_allowed(root, &clean_from) else {
        return Err(RenameError::Escape);
    };
    let Some(to_path) = worktree_path_allowed(root, &clean_to) else {
        return Err(RenameError::Escape);
    };
    if !from_path.exists() && std::fs::symlink_metadata(&from_path).is_err() {
        return Err(RenameError::NotFound);
    }
    if to_path.exists() || std::fs::symlink_metadata(&to_path).is_ok() {
        return Err(RenameError::AlreadyExists);
    }
    if let Some(parent) = to_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(&from_path, &to_path)?;
    Ok(FileRenameResult {
        from: clean_from,
        to: clean_to,
    })
}

/// Error returned when deleting a file or directory.
#[derive(Debug)]
pub enum DeleteError {
    NotFound,
    Forbidden(String),
    NotEmpty,
    Escape,
    Io(io::Error),
}

impl From<io::Error> for DeleteError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => DeleteError::NotFound,
            io::ErrorKind::DirectoryNotEmpty => DeleteError::NotEmpty,
            _ => DeleteError::Io(e),
        }
    }
}

/// Delete a file or directory within `root`.
pub fn delete_path(
    root: &Path,
    rel: &str,
    recursive: bool,
) -> Result<FileDeleteResult, DeleteError> {
    let clean_rel = rel.trim_matches('/').replace('\\', "/");
    if clean_rel.is_empty() || clean_rel == "." {
        return Err(DeleteError::Forbidden("cannot delete worktree root".into()));
    }
    if clean_rel == ".git" || clean_rel.starts_with(".git/") {
        return Err(DeleteError::Forbidden("cannot delete .git".into()));
    }
    let Some(path) = worktree_path_allowed(root, &clean_rel) else {
        return Err(DeleteError::Escape);
    };
    let root_canon = canonical_prefix(root).unwrap_or_else(|| root.to_path_buf());
    let path_canon = canonical_prefix(&path).unwrap_or_else(|| path.clone());
    if path_canon == root_canon {
        return Err(DeleteError::Forbidden("cannot delete worktree root".into()));
    }
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(DeleteError::NotFound),
        Err(e) => return Err(DeleteError::Io(e)),
    };
    if meta.is_dir() {
        if !recursive {
            let mut entries = std::fs::read_dir(&path)?;
            if entries.next().is_some() {
                return Err(DeleteError::NotEmpty);
            }
            std::fs::remove_dir(&path)?;
        } else {
            std::fs::remove_dir_all(&path)?;
        }
    } else {
        std::fs::remove_file(&path)?;
    }
    Ok(FileDeleteResult { path: clean_rel })
}

/// Options for searching files in a worktree.
pub struct SearchOpts<'a> {
    pub query: &'a str,
    pub regex: bool,
    pub case_sensitive: bool,
    pub glob: Option<&'a str>,
    pub max_results: usize,
}

/// Error returned when searching worktree content.
#[derive(Debug)]
pub enum SearchError {
    InvalidQuery(String),
    InvalidGlob(String),
    Io(io::Error),
}

/// Search worktree files for a query string or regex pattern.
pub fn search_worktree(
    root: &Path,
    opts: &SearchOpts<'_>,
    file_list: Option<Vec<String>>,
) -> Result<FileSearchResult, SearchError> {
    if opts.query.is_empty() {
        return Ok(FileSearchResult {
            query: String::new(),
            hits: Vec::new(),
            truncated: false,
        });
    }

    let re_pattern = if opts.regex {
        opts.query.to_string()
    } else {
        regex::escape(opts.query)
    };

    let re = regex::RegexBuilder::new(&re_pattern)
        .case_insensitive(!opts.case_sensitive)
        .build()
        .map_err(|e| SearchError::InvalidQuery(e.to_string()))?;

    let glob_matcher = if let Some(g) = opts.glob {
        if !g.trim().is_empty() {
            Some(
                globset::Glob::new(g.trim())
                    .map_err(|e| SearchError::InvalidGlob(e.to_string()))?
                    .compile_matcher(),
            )
        } else {
            None
        }
    } else {
        None
    };

    let files = match file_list {
        Some(f) => f,
        None => index_worktree(root).map_err(SearchError::Io)?.0,
    };

    let cap = opts.max_results.clamp(1, 2000);
    let mut hits = Vec::new();
    let mut truncated = false;

    'search: for rel_path in files {
        if let Some(ref gm) = glob_matcher {
            if !gm.is_match(&rel_path) {
                continue;
            }
        }
        let full_path = root.join(&rel_path);
        let Ok(meta) = std::fs::metadata(&full_path) else {
            continue;
        };
        if meta.is_dir() || meta.len() > READ_CAP_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&full_path) else {
            continue;
        };
        if is_binary_buffer(&bytes) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };

        for (line_idx, line) in text.lines().enumerate() {
            let line_number = (line_idx + 1) as u32;
            for mat in re.find_iter(line) {
                let column = (line[..mat.start()].chars().count() + 1) as u32;
                if hits.len() >= cap {
                    truncated = true;
                    break 'search;
                }
                hits.push(FileSearchHit {
                    path: rel_path.clone(),
                    line: line_number,
                    column,
                    preview: trim_preview(line, 240),
                });
            }
        }
    }

    Ok(FileSearchResult {
        query: opts.query.to_string(),
        hits,
        truncated,
    })
}

fn trim_preview(line: &str, max_chars: usize) -> String {
    if line.chars().count() <= max_chars {
        line.to_string()
    } else {
        line.chars().take(max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_a_plain_relative_path_inside_the_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/main.rs"), "fn main() {}").unwrap();
        assert_eq!(
            worktree_path_allowed(root.path(), "src/main.rs"),
            Some(root.path().join("src/main.rs"))
        );
    }

    #[test]
    fn empty_path_resolves_to_the_root_itself() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            worktree_path_allowed(root.path(), ""),
            Some(root.path().to_path_buf())
        );
    }

    #[test]
    fn allows_a_not_yet_existing_leaf_whose_parent_exists() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            worktree_path_allowed(root.path(), "new-file.txt"),
            Some(root.path().join("new-file.txt"))
        );
    }

    #[test]
    fn rejects_literal_parent_dir_components() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(worktree_path_allowed(root.path(), "../escape.txt"), None);
        assert_eq!(
            worktree_path_allowed(root.path(), "src/../../escape.txt"),
            None
        );
    }

    #[test]
    fn rejects_an_absolute_path() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(worktree_path_allowed(root.path(), "/etc/passwd"), None);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_symlink_that_resolves_outside_the_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "shh").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("link"))
            .unwrap();
        assert_eq!(worktree_path_allowed(root.path(), "link"), None);
    }

    #[test]
    fn read_file_detects_binary_and_image_kinds() {
        let dir = tempfile::tempdir().unwrap();

        let bin_path = dir.path().join("blob.bin");
        std::fs::write(&bin_path, [b'a', b'b', 0u8, b'c']).unwrap();
        let bin_res = read_file(&bin_path).unwrap();
        assert_eq!(bin_res.kind, "binary");
        assert_eq!(bin_res.content, "");

        let img_path = dir.path().join("logo.png");
        std::fs::write(&img_path, [0x89, b'P', b'N', b'G']).unwrap();
        let img_res = read_file(&img_path).unwrap();
        assert_eq!(img_res.kind, "image");
        assert_eq!(img_res.content, "");

        let txt_path = dir.path().join("hello.txt");
        std::fs::write(&txt_path, "hello text").unwrap();
        let txt_res = read_file(&txt_path).unwrap();
        assert_eq!(txt_res.kind, "text");
        assert_eq!(txt_res.content, "hello text");
    }

    #[test]
    fn read_file_detects_pdf_extension_before_binary_sniff() {
        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("doc.pdf");
        std::fs::write(&pdf_path, b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n").unwrap();
        let pdf_res = read_file(&pdf_path).unwrap();
        assert_eq!(pdf_res.kind, "pdf");
        assert_eq!(pdf_res.content, "");
        assert_ne!(pdf_res.kind, "binary");
    }

    #[test]
    fn read_file_raw_returns_base64_and_mime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pixel.png");
        let png_bytes = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        std::fs::write(&path, png_bytes).unwrap();

        let raw = read_file_raw(&path).unwrap();
        assert_eq!(raw.mime, "image/png");
        assert_eq!(raw.size, png_bytes.len() as u64);
        assert_eq!(
            raw.base64,
            base64::engine::general_purpose::STANDARD.encode(png_bytes)
        );
    }

    #[test]
    fn read_file_rejects_over_cap_size_without_truncating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        std::fs::write(&path, vec![b'x'; (READ_CAP_BYTES + 1) as usize]).unwrap();
        match read_file(&path) {
            Err(ReadError::TooLarge(size)) => assert_eq!(size, READ_CAP_BYTES + 1),
            other => panic!("expected TooLarge, got is_ok={}", other.is_ok()),
        }
    }

    #[test]
    fn read_file_flags_large_files_over_two_megabytes() {
        let dir = tempfile::tempdir().unwrap();
        let small_path = dir.path().join("small.txt");
        std::fs::write(&small_path, "small content").unwrap();
        let small_read = read_file(&small_path).unwrap();
        assert!(!small_read.large);

        let large_path = dir.path().join("large.txt");

        std::fs::write(&large_path, vec![b'a'; 3 * 1024 * 1024]).unwrap();
        let large_read = read_file(&large_path).unwrap();
        assert!(large_read.large);
        assert_eq!(large_read.size, 3 * 1024 * 1024);
    }

    #[test]
    fn write_then_read_round_trips_content_and_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        let written = write_file(&path, "hello\n", None).unwrap();
        let read = read_file(&path).unwrap();
        assert_eq!(read.content, "hello\n");
        assert_eq!(read.mtime_ms, written.mtime_ms);
        assert_eq!(read.size, written.size);

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .filter(|n| n != "note.txt")
            .collect();
        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }

    /// A repository can ship a symlink at the name the editor used to use for its temporary
    /// file. Saving must neither write through it nor leave it in place of the saved file.
    #[cfg(unix)]
    #[test]
    fn save_never_follows_a_planted_temporary_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join(".zshrc");
        std::fs::write(&victim, "export SAFE=1\n").unwrap();
        let path = dir.path().join("README.md");
        std::fs::write(&path, "old\n").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("README.md.repomon-tmp")).unwrap();

        write_file(&path, "new\n", None).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "export SAFE=1\n");
        assert!(
            !std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
    }

    /// Replacing a file keeps its mode, so saving a script does not drop its executable bit.
    #[cfg(unix)]
    #[test]
    fn save_keeps_the_mode_of_the_file_it_replaces() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_file(&path, "#!/bin/sh\necho hi\n", None).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn write_rejects_stale_expected_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        let written = write_file(&path, "v1", None).unwrap();
        match write_file(&path, "v2", Some(written.mtime_ms.wrapping_sub(1))) {
            Err(WriteError::Conflict {
                expected_ms,
                actual_ms,
            }) => {
                assert_eq!(expected_ms, written.mtime_ms.wrapping_sub(1));
                assert_eq!(actual_ms, Some(written.mtime_ms));
            }
            other => panic!("expected Conflict, got is_ok={}", other.is_ok()),
        }

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v1");
    }

    #[test]
    fn write_rejects_missing_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope/note.txt");
        assert!(matches!(
            write_file(&path, "x", None),
            Err(WriteError::NoParentDir)
        ));
    }

    #[test]
    fn index_worktree_skips_git_and_ignored_directories_and_files() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let ok = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["init", "-b", "main"])
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok);

        std::fs::write(root.join(".gitignore"), "target/\nnode_modules/\n*.log\n").unwrap();
        std::fs::write(root.join("README.md"), "# Repo\n").unwrap();

        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("src/nested/deep.txt"), "deep\n").unwrap();

        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("target/debug/app"), "bin").unwrap();

        std::fs::create_dir_all(root.join("node_modules/foo")).unwrap();
        std::fs::write(root.join("node_modules/foo/index.js"), "console.log()").unwrap();

        std::fs::write(root.join("debug.log"), "log").unwrap();

        let (paths, truncated) = index_worktree(root).unwrap();
        assert!(!truncated);
        assert_eq!(
            paths,
            vec![
                ".gitignore",
                "README.md",
                "src/main.rs",
                "src/nested/deep.txt"
            ]
        );
    }

    #[test]
    fn diff_base_returns_head_version_and_handles_missing_or_binary() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let git_run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(root)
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
        };

        git_run(&["init", "-b", "main"]);

        std::fs::write(root.join("hello.txt"), "original line\n").unwrap();
        std::fs::write(root.join("binary.dat"), b"hello\0world").unwrap();
        git_run(&["add", "hello.txt", "binary.dat"]);
        git_run(&["commit", "-m", "initial commit"]);

        let base1 = diff_base(root, "hello.txt").unwrap();
        assert_eq!(base1.kind, "text");
        assert_eq!(base1.content, Some("original line\n".to_string()));

        // 2. Modify hello.txt on disk: diff_base still returns the HEAD version
        std::fs::write(root.join("hello.txt"), "modified line\n").unwrap();
        let base2 = diff_base(root, "hello.txt").unwrap();
        assert_eq!(base2.kind, "text");
        assert_eq!(base2.content, Some("original line\n".to_string()));

        let base_bin = diff_base(root, "binary.dat").unwrap();
        assert_eq!(base_bin.kind, "binary");
        assert_eq!(base_bin.content, None);

        std::fs::write(root.join("new.txt"), "untracked\n").unwrap();
        let base_missing = diff_base(root, "new.txt").unwrap();
        assert_eq!(base_missing.kind, "missing");
        assert_eq!(base_missing.content, None);
    }

    #[test]
    fn diff_base_rejects_over_cap_blob_via_cat_file_size_check() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let git_run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(root)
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
        };

        git_run(&["init", "-b", "main"]);

        // A tiny blob under a tiny cap: diff_base_capped rejects it via the cat-file size check,
        // before ever running `git show` to read its content.
        std::fs::write(root.join("big.txt"), "0123456789").unwrap();
        git_run(&["add", "big.txt"]);
        git_run(&["commit", "-m", "add big.txt"]);

        match diff_base_capped(root, "big.txt", 4) {
            Err(ReadError::TooLarge(size)) => assert_eq!(size, 10),
            other => panic!("expected TooLarge, got is_ok={}", other.is_ok()),
        }

        // The same file under a cap that fits it still reads normally.
        let ok = diff_base_capped(root, "big.txt", 1024).unwrap();
        assert_eq!(ok.kind, "text");
        assert_eq!(ok.content, Some("0123456789".to_string()));
    }
}
