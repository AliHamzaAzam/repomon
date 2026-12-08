//! Keeps Repomon's own state readable by its owner only.
//!
//! The config file can hold the shared bridge token, the database holds paired devices' tokens,
//! and the logs hold whatever the daemon said about the fleet. On a machine with other accounts
//! those must not be created with the ordinary "everyone may read" modes. Unix only: on Windows
//! the per-user profile directories already carry that restriction and these calls do nothing
//! beyond creating what they are asked to create.

use std::fs::File;
use std::io;
use std::path::Path;

/// Directory mode for Repomon's config and data directories.
#[cfg(unix)]
const PRIVATE_DIR: u32 = 0o700;
/// File mode for the config file, the database and its companions, and logs.
#[cfg(unix)]
const PRIVATE_FILE: u32 = 0o600;

/// `create_dir_all`, with every directory it has to create made owner only. Directories that
/// already exist are left as they are: see [`restrict_dir`].
pub fn create_dir_all(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(PRIVATE_DIR)
            .create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Open `path` for appending, creating it owner only. An existing file keeps its mode.
pub fn open_append(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(PRIVATE_FILE);
    }
    options.open(path)
}

/// Replace the contents of `path`, creating it owner only. An existing file is also brought down
/// to owner only, since it may have been created by a release that did not do this.
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(PRIVATE_FILE);
    }
    let mut file = options.open(path)?;
    restrict_file(path)?;
    io::Write::write_all(&mut file, contents)
}

/// Create `path` owner only, failing if anything is already there. The final component is never
/// followed, so a symlink planted at the name cannot redirect the write.
pub fn create_new(path: &Path) -> io::Result<File> {
    create_new_with_mode(path, 0o600)
}

/// As [`create_new`], with an explicit Unix mode (still subject to the umask) for files that are
/// not secrets, such as a file an editor is about to move into a worktree.
pub fn create_new_with_mode(path: &Path, mode: u32) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path)
}

/// Make sure `path` exists as a file created owner only, without touching its contents. Used
/// before handing a path to a library that would create it with default modes.
pub fn ensure_private_file(path: &Path) -> io::Result<()> {
    match open_append(path) {
        Ok(_) => restrict_file(path),
        Err(error) => Err(error),
    }
}

/// An unguessable lowercase hex string of `bytes` random bytes, for temporary file names.
pub fn random_hex(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    if getrandom::fill(&mut raw).is_err() {
        // No entropy source is not a reason to fail a save: the name only has to be one nobody
        // prepared in advance, and exclusive creation still refuses a name that exists.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seed = nanos ^ ((std::process::id() as u128) << 64);
        for (index, byte) in raw.iter_mut().enumerate() {
            *byte = (seed >> ((index % 16) * 8)) as u8;
        }
    }
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

/// Take group and other access away from a file this user owns. Anything else is left alone: a
/// missing path, a directory, or a file that belongs to someone else.
pub fn restrict_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 != 0
        {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(PRIVATE_FILE))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Take group and other access away from a directory this user owns.
///
/// A sticky directory is never touched: that bit marks a directory meant to be shared, like the
/// system temporary directory, and an override that points Repomon's data there must not lock
/// everyone else out of it.
pub fn restrict_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        const STICKY: u32 = 0o1000;
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if metadata.is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & STICKY == 0
            && metadata.mode() & 0o077 != 0
        {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(PRIVATE_DIR))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// The database file and the companions SQLite keeps beside it in WAL mode.
pub fn database_files(db: &Path) -> [std::path::PathBuf; 3] {
    let beside = |suffix: &str| {
        let mut name = db.as_os_str().to_os_string();
        name.push(suffix);
        std::path::PathBuf::from(name)
    };
    [db.to_path_buf(), beside("-wal"), beside("-shm")]
}

/// Tighten state left behind by a release that created it with default modes: the config
/// directory and file, the data directory, the database, and the logs. Run at daemon start.
/// Every step is best effort and reported, never fatal: a daemon that cannot chmod a file must
/// still start.
pub fn tighten_existing_state(db: &Path) {
    let report = |what: &Path, result: io::Result<()>| {
        if let Err(error) = result {
            tracing::warn!(path = %what.display(), %error, "could not restrict permissions");
        }
    };
    let config_dir = crate::config::config_dir();
    report(&config_dir, restrict_dir(&config_dir));
    let config_file = crate::config::config_path();
    report(&config_file, restrict_file(&config_file));
    // Also tighten legacy MCP JSON files (`repomind-mcp.json`, `repomind-standing-mcp.json`, and
    // `agent-mcp/*.json`) left behind by older releases.
    restrict_files_in(&config_dir, &report);
    let agent_mcp_dir = config_dir.join("agent-mcp");
    report(&agent_mcp_dir, restrict_dir(&agent_mcp_dir));
    restrict_files_in(&agent_mcp_dir, &report);

    let data_dir = crate::config::data_dir();
    report(&data_dir, restrict_dir(&data_dir));
    for file in database_files(db) {
        report(&file, restrict_file(&file));
    }
    // The data directory also holds trace files written beside the logs directory.
    restrict_files_in(&data_dir, &report);
    let logs = crate::service::log_dir();
    report(&logs, restrict_dir(&logs));
    restrict_files_in(&logs, &report);
}

/// Whether `dir` is this user's and closed to everyone else, which is what makes it Repomon's
/// own rather than a directory an override happens to point at.
fn is_private_dir(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(dir).is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0
        })
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        false
    }
}

/// Restrict every regular file directly inside `dir`, when `dir` is Repomon's own. A directory
/// that is shared with others is not swept: the files in it are not all ours to change.
/// Subdirectories are not descended into.
fn restrict_files_in(dir: &Path, report: &impl Fn(&Path, io::Result<()>)) {
    if !is_private_dir(dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // `file_type` does not follow symlinks, so a link out of the directory is skipped.
        if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let path = entry.path();
            report(&path, restrict_file(&path));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    #[test]
    fn created_directories_and_files_are_owner_only() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("a/b/c");
        create_dir_all(&nested).unwrap();
        assert_eq!(mode(&root.path().join("a")), 0o700);
        assert_eq!(mode(&nested), 0o700);

        let log = nested.join("daemon.log");
        drop(open_append(&log).unwrap());
        assert_eq!(mode(&log), 0o600);

        let panic_log = nested.join("repomon-panic.log");
        std::fs::write(&panic_log, "old").unwrap();
        std::fs::set_permissions(&panic_log, std::fs::Permissions::from_mode(0o644)).unwrap();
        write(&panic_log, b"new").unwrap();
        assert_eq!(mode(&panic_log), 0o600);
        assert_eq!(std::fs::read_to_string(&panic_log).unwrap(), "new");
        write(&nested.join("brand-new"), b"x").unwrap();
        assert_eq!(mode(&nested.join("brand-new")), 0o600);

        let fresh = nested.join("fresh");
        drop(create_new(&fresh).unwrap());
        assert_eq!(mode(&fresh), 0o600);
        assert_eq!(
            create_new(&fresh).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn exclusive_creation_never_writes_through_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let victim = root.path().join("victim");
        std::fs::write(&victim, "untouched").unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(create_new(&link).is_err());
        // A dangling link is refused as well rather than created through.
        let dangling = root.path().join("dangling");
        std::os::unix::fs::symlink(root.path().join("nowhere"), &dangling).unwrap();
        assert!(create_new(&dangling).is_err());
        assert!(!root.path().join("nowhere").exists());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
    }

    #[test]
    fn existing_loose_files_and_directories_are_tightened() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("data");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = dir.join("repomon.db");
        std::fs::write(&file, "x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        restrict_dir(&dir).unwrap();
        restrict_file(&file).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&file), 0o600);

        // Missing paths are not an error: the WAL file only exists while the database is open.
        restrict_file(&dir.join("repomon.db-wal")).unwrap();
        restrict_dir(&dir.join("absent")).unwrap();
    }

    #[test]
    fn a_shared_sticky_directory_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("tmp");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        restrict_dir(&shared).unwrap();
        assert_eq!(mode(&shared), 0o1777);
    }

    #[test]
    fn every_regular_file_in_the_logs_directory_is_tightened() {
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("logs");
        std::fs::create_dir(&logs).unwrap();
        for name in ["repomond.out.log", "repomond.err.log"] {
            let path = logs.join(name);
            std::fs::write(&path, "line").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let sub = logs.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();

        // A directory other users can enter is not swept: it may not be Repomon's alone.
        std::fs::set_permissions(&logs, std::fs::Permissions::from_mode(0o755)).unwrap();
        restrict_files_in(&logs, &|_, result| result.unwrap());
        assert_eq!(mode(&logs.join("repomond.out.log")), 0o644);

        restrict_dir(&logs).unwrap();
        restrict_files_in(&logs, &|_, result| result.unwrap());
        assert_eq!(mode(&logs.join("repomond.out.log")), 0o600);
        assert_eq!(mode(&logs.join("repomond.err.log")), 0o600);
        assert_eq!(mode(&sub), 0o755, "subdirectories are not this function's");
    }

    #[test]
    fn database_companions_are_named_beside_the_database() {
        let [db, wal, shm] = database_files(Path::new("/data/repomon.db"));
        assert_eq!(db, Path::new("/data/repomon.db"));
        assert_eq!(wal, Path::new("/data/repomon.db-wal"));
        assert_eq!(shm, Path::new("/data/repomon.db-shm"));
    }

    #[test]
    fn random_names_are_hex_and_differ() {
        let a = random_hex(16);
        let b = random_hex(16);
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
