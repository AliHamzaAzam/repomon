//! Installs the bundled executables in the user’s command path. Unix installs use symlinks except
//! for AppImage bundles; Windows and AppImage installs copy executables and require reinstalling
//! after an upgrade. Windows updates only the user PATH.

use std::path::{Path, PathBuf};

use serde::Serialize;

/// What a terminal needs on unix: the CLI itself, plus the daemon, because `repomon daemon
/// install` writes a launchd plist or systemd unit that names `repomond` by path.
#[cfg_attr(windows, allow(dead_code))]
pub const UNIX_TOOLS: [&str; 2] = ["repomon", "repomond"];

/// Includes the Windows agent host beside the daemon so installed commands can launch agents.
#[cfg_attr(not(windows), allow(dead_code))]
pub const WINDOWS_TOOLS: [&str; 3] = ["repomon.exe", "repomond.exe", "repomon-agent-host.exe"];

/// The PATH entry separator for a platform. Passed in rather than read from a constant so the
/// Windows branch of [`path_lists_dir`] can be exercised anywhere.
pub const UNIX_PATH_SEPARATOR: char = ':';
pub const WINDOWS_PATH_SEPARATOR: char = ';';

/// The tools this platform installs.
pub fn tools() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &WINDOWS_TOOLS
    }
    #[cfg(not(windows))]
    {
        &UNIX_TOOLS
    }
}

/// macOS and Linux: `~/.local/bin`, the XDG-blessed per-user bin directory that most shells
/// already put on PATH.
#[cfg_attr(windows, allow(dead_code))]
pub fn unix_install_dir(home: &Path) -> PathBuf {
    home.join(".local").join("bin")
}

/// Windows: `%LOCALAPPDATA%\repomon\bin`. Local rather than roaming, because these are machine
/// specific binaries, and its own directory so uninstalling can empty it without guessing.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn windows_install_dir(local_app_data: &Path) -> PathBuf {
    local_app_data.join("repomon").join("bin")
}

/// Whether `dir` is already an entry in a PATH-style list. Compares entry by entry rather than by
/// substring, so `~/.local/binaries` is not mistaken for `~/.local/bin`, and tolerates the
/// trailing separators and empty entries real PATH values collect.
pub fn path_lists_dir(path_var: &str, dir: &Path, separator: char) -> bool {
    let target = normalize_entry(&dir.to_string_lossy());
    if target.is_empty() {
        return false;
    }
    path_var
        .split(separator)
        .map(normalize_entry)
        .any(|entry| entry == target)
}

/// Trim quotes and trailing separators so two spellings of the same directory compare equal.
fn normalize_entry(entry: &str) -> String {
    let trimmed = entry.trim().trim_matches('"');
    let trimmed = trimmed.trim_end_matches(['/', '\\']);
    trimmed.to_string()
}

/// The exact line to add to a shell rc file. Quoted so a home directory with a space in it works,
/// and prepended so the installed copy wins over an older one further down PATH.
#[cfg_attr(windows, allow(dead_code))]
pub fn shell_rc_line(dir: &Path) -> String {
    format!("export PATH=\"{}:$PATH\"", dir.display())
}

/// The user PATH with `dir` prepended, or `None` when it is already there. `None` is the signal
/// to leave the registry alone rather than rewrite an identical value.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn path_with_dir(existing: &str, dir: &Path) -> Option<String> {
    if path_lists_dir(existing, dir, WINDOWS_PATH_SEPARATOR) {
        return None;
    }
    let dir = dir.to_string_lossy();
    if existing.trim().is_empty() {
        return Some(dir.into_owned());
    }
    Some(format!("{dir};{existing}"))
}

/// The user PATH with `dir` removed, or `None` when it was not there. Every other entry keeps its
/// original spelling: this rewrites a value the user may have edited by hand, so it removes one
/// entry rather than normalising the rest.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn path_without_dir(existing: &str, dir: &Path) -> Option<String> {
    if !path_lists_dir(existing, dir, WINDOWS_PATH_SEPARATOR) {
        return None;
    }
    let target = normalize_entry(&dir.to_string_lossy());
    let kept: Vec<&str> = existing
        .split(WINDOWS_PATH_SEPARATOR)
        .filter(|entry| !entry.trim().is_empty() && normalize_entry(entry) != target)
        .collect();
    Some(kept.join(";"))
}

/// What Settings shows about the command line tools, and what Install and Remove return.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CliStatus {
    /// Every tool for this platform is present in the install directory.
    pub installed: bool,
    /// The install directory, shown whether or not anything is in it yet.
    pub dir: String,
    /// Whether a terminal would find that directory. On unix this is the login shell's PATH, not
    /// the app's, because an app launched from the Dock has a stripped one.
    pub on_path: Option<bool>,
    /// `repomon --version` from the installed copy. The verification that it works, not just that
    /// a file of the right name exists.
    pub version: Option<String>,
    /// The tools found in the install directory.
    pub tools: Vec<String>,
    /// The tools that should be there and are not.
    pub missing: Vec<String>,
    /// The exact line to add to a shell rc, or the note about signing out on Windows. `None` when
    /// the directory is already on PATH.
    pub path_hint: Option<String>,
    /// Warnings and changes to existing tools reported by the card.
    pub notes: Vec<String>,
}

/// Where the bundled executables live: next to the running app binary. Tauri drops the target
/// triple from a sidecar's name when it bundles, so these are plain `repomond`/`repomon`.
fn bundled_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("could not resolve this app: {e}"))?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "this app has no containing directory".to_string())
}

/// Why tools must not be linked from where the app is running, if there is a reason.
///
/// A link in `~/.local/bin` outlives the place it points at. From a mounted disk image or a
/// Gatekeeper-translocated path it points into `/Volumes/...` or a temporary folder: once that is
/// gone, whatever is mounted under the same name later is what `repomon` runs. So on macOS the
/// app has to be installed in an Applications folder before its tools can be linked.
pub fn link_source_problem(macos: bool, bundled: &Path, home: Option<&Path>) -> Option<String> {
    use std::path::Component;

    const NEXT: &str = "open it from there, then install the tools again.";
    if bundled.starts_with("/Volumes") {
        return Some(format!(
            "Repomon is running from a disk image or an external volume. Move it to the Applications folder, {NEXT}"
        ));
    }
    let translocated = bundled
        .components()
        .any(|part| matches!(part, Component::Normal(name) if name == "AppTranslocation"));
    if translocated {
        return Some(format!(
            "macOS is running Repomon from a temporary location. Move it to the Applications folder, {NEXT}"
        ));
    }
    let installed = bundled.starts_with("/Applications")
        || home.is_some_and(|home| bundled.starts_with(home.join("Applications")));
    if macos && !installed {
        return Some(format!(
            "Repomon is not in the Applications folder. Move it there, {NEXT}"
        ));
    }
    None
}

/// The install directory for this platform.
pub fn install_dir() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| "LOCALAPPDATA is not set for this session".to_string())?;
        Ok(windows_install_dir(Path::new(&local)))
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| "HOME is not set for this session".to_string())?;
        Ok(unix_install_dir(Path::new(&home)))
    }
}

/// Bound the login-shell PATH probe so a shell startup script cannot stall installation status
/// indefinitely.
const SHELL_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(not(windows))]
fn probe_shell_path(shell: &std::ffi::OsStr) -> Option<String> {
    let mut command = std::process::Command::new(shell);
    command.args(["-ilc", "printf %s \"$PATH\""]);
    let output = probe_output(&mut command)?;
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !path.is_empty()).then_some(path)
}

fn user_path() -> (String, bool) {
    #[cfg(not(windows))]
    {
        if let Some(path) = std::env::var_os("SHELL").and_then(|shell| probe_shell_path(&shell)) {
            return (path, true);
        }
        (std::env::var("PATH").unwrap_or_default(), false)
    }
    #[cfg(windows)]
    {
        (std::env::var("PATH").unwrap_or_default(), true)
    }
}

fn path_separator() -> char {
    if cfg!(windows) {
        WINDOWS_PATH_SEPARATOR
    } else {
        UNIX_PATH_SEPARATOR
    }
}

/// `repomon --version` from the installed copy, or `None` when it is not there or will not run.
fn installed_version(dir: &Path) -> Option<String> {
    let exe = dir.join(tools()[0]);
    if !exe.exists() {
        return None;
    }
    let mut command = repomon_core::process::background_command(&exe);
    command.arg("--version");
    let output = probe_output(&mut command)?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!version.is_empty()).then_some(version)
}

/// A regular temporary file avoids pipe backpressure and EOF waits on background rc children.
/// Reading at most 64 KiB also bounds unexpected shell startup chatter.
fn probe_output(command: &mut std::process::Command) -> Option<std::process::Output> {
    use std::io::{Read, Seek, SeekFrom};
    let mut stdout = tempfile::tempfile().ok()?;
    let child = command
        .stdin(std::process::Stdio::null())
        .stdout(stdout.try_clone().ok()?)
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut output = crate::boot::wait_with_timeout(child, SHELL_PROBE_TIMEOUT).ok()?;
    stdout.seek(SeekFrom::Start(0)).ok()?;
    stdout
        .take(64 * 1024)
        .read_to_end(&mut output.stdout)
        .ok()?;
    Some(output)
}

/// Read the install directory and report what is there, without changing anything.
fn read_status(dir: &Path) -> CliStatus {
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for tool in tools() {
        if dir.join(tool).exists() {
            present.push((*tool).to_string());
        } else {
            missing.push((*tool).to_string());
        }
    }
    let installed = missing.is_empty();
    let mut notes = Vec::new();
    let copied = copy_install();
    #[cfg(unix)]
    let copied = copied || tools().iter().any(|tool| is_managed_copy(&dir.join(tool)));
    if copied {
        notes.push(COPY_NOTE.into());
    }
    let (path, known) = user_path();
    let on_path = known.then(|| path_lists_dir(&path, dir, path_separator()));
    if !known {
        notes.push("could not read your shell PATH".into());
    }
    CliStatus {
        installed,
        dir: dir.display().to_string(),
        on_path,
        version: installed.then(|| installed_version(dir)).flatten(),
        tools: present,
        missing,
        path_hint: (on_path != Some(true)).then(|| path_hint(dir)),
        notes,
    }
}

/// What to tell a user whose shell cannot see the install directory yet.
fn path_hint(dir: &Path) -> String {
    #[cfg(windows)]
    {
        let _ = dir;
        WINDOWS_PATH_HINT.to_string()
    }
    #[cfg(not(windows))]
    {
        format!(
            "Add this line to your shell rc (~/.zshrc or ~/.bashrc): {}",
            shell_rc_line(dir)
        )
    }
}

/// Windows updates the user PATH in the registry and broadcasts the change, but a console that is
/// already open keeps the environment it was started with.
#[cfg_attr(not(windows), allow(dead_code))]
pub const WINDOWS_PATH_HINT: &str = "Open a new terminal to pick up the updated PATH. Windows keeps the old environment in windows that were already open.";

#[tauri::command]
pub async fn cli_status() -> Result<CliStatus, String> {
    tauri::async_runtime::spawn_blocking(|| Ok(read_status(&install_dir()?)))
        .await
        .map_err(|e| format!("could not check command-line tools: {e}"))?
}

#[tauri::command]
pub async fn cli_install() -> Result<CliStatus, String> {
    tauri::async_runtime::spawn_blocking(install_tools)
        .await
        .map_err(|e| format!("could not install command-line tools: {e}"))?
}

fn install_tools() -> Result<CliStatus, String> {
    let dir = install_dir()?;
    let source = bundled_dir()?;

    // Copies stand on their own. Links do not, so where they would point has to be somewhere
    // that stays put.
    if !copy_install() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if let Some(problem) =
            link_source_problem(cfg!(target_os = "macos"), &source, home.as_deref())
        {
            return Err(problem);
        }
    }

    let absent: Vec<String> = tools()
        .iter()
        .filter(|tool| !source.join(tool).exists())
        .map(|tool| (*tool).to_string())
        .collect();
    if !absent.is_empty() {
        return Err(format!(
            "this build does not carry {} next to the app at {}",
            absent.join(", "),
            source.display()
        ));
    }

    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;

    let mut notes = Vec::new();
    for tool in tools() {
        if let Some(note) = install_tool(&source.join(tool), &dir.join(tool), copy_install())? {
            notes.push(note);
        }
    }

    #[cfg(windows)]
    windows_path::add_to_user_path(&dir)?;

    let mut status = read_status(&dir);
    status.notes.extend(notes);
    Ok(status)
}

#[tauri::command]
pub async fn cli_uninstall() -> Result<CliStatus, String> {
    tauri::async_runtime::spawn_blocking(uninstall_tools)
        .await
        .map_err(|e| format!("could not uninstall command-line tools: {e}"))?
}

fn uninstall_tools() -> Result<CliStatus, String> {
    let dir = install_dir()?;
    for tool in tools() {
        uninstall_tool(&dir.join(tool))?;
    }

    #[cfg(windows)]
    windows_path::remove_from_user_path(&dir)?;

    Ok(read_status(&dir))
}

#[cfg(unix)]
fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bak");
    PathBuf::from(name)
}

fn install_tool(from: &Path, to: &Path, copy: bool) -> Result<Option<String>, String> {
    // Also catch two spellings of the same location before moving or deleting anything.
    if from == to
        || std::fs::canonicalize(from)
            .ok()
            .zip(std::fs::canonicalize(to).ok())
            .is_some_and(|(from, to)| from == to)
    {
        return Ok(None);
    }
    let mut note = None;
    if let Ok(meta) = std::fs::symlink_metadata(to) {
        if meta.is_dir() {
            return Err(format!("refusing to replace directory {}", to.display()));
        }
        #[cfg(unix)]
        if meta.file_type().is_symlink() || is_managed_copy(to) {
            std::fs::remove_file(to)
                .map_err(|e| format!("could not replace {}: {e}", to.display()))?;
        } else {
            let backup = backup_path(to);
            if std::fs::symlink_metadata(&backup).is_ok() {
                return Err(format!(
                    "preserving existing backup {}; move it before installing",
                    backup.display()
                ));
            }
            std::fs::rename(to, &backup)
                .map_err(|e| format!("could not back up {}: {e}", to.display()))?;
            note = Some(format!(
                "moved your existing {} to {}",
                to.file_name().unwrap().to_string_lossy(),
                backup.file_name().unwrap().to_string_lossy()
            ));
        }
        #[cfg(windows)]
        {
            note = retire_copy(to)?;
        }
    }
    if let Err(error) = link_or_copy(from, to, copy) {
        restore_backup(to, note.is_some());
        return Err(error);
    }
    Ok(note)
}

/// Windows permits renaming an executing image even when deletion is deferred until exit.
/// Unique retired names allow another reinstall while an earlier daemon still runs.
#[cfg_attr(not(windows), allow(dead_code))]
fn retire_copy(path: &Path) -> Result<Option<String>, String> {
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let retired = path.with_extension(format!("old-{}-{id}", std::process::id()));
    std::fs::rename(path, &retired)
        .map_err(|e| format!("could not move {}: {e}", path.display()))?;
    match std::fs::remove_file(&retired) {
        Ok(()) => Ok(None),
        Err(_) => Ok(Some(format!(
            "old running copy remains at {}; remove it after it exits",
            retired.display()
        ))),
    }
}

/// Copy where symlinks are unavailable or the bundle path is temporary; links otherwise follow app
/// upgrades automatically.
/// Put a `.bak` back after a failed link or copy. Windows renames the old copy aside instead of
/// backing it up, so there is nothing to restore there.
fn restore_backup(to: &Path, had_backup: bool) {
    #[cfg(unix)]
    if had_backup {
        let _ = std::fs::rename(backup_path(to), to);
    }
    #[cfg(not(unix))]
    let _ = (to, had_backup);
}

fn link_or_copy(from: &Path, to: &Path, copy: bool) -> Result<(), String> {
    if copy {
        std::fs::copy(from, to)
            .map_err(|e| format!("could not copy {} to {}: {e}", from.display(), to.display()))?;
        #[cfg(unix)]
        std::fs::write(copy_marker(to), copy_identity(to)?)
            .map_err(|e| format!("could not record installed copy {}: {e}", to.display()))?;
        return Ok(());
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(from, to)
        .map_err(|e| format!("could not link {} to {}: {e}", to.display(), from.display()))?;
    Ok(())
}

const COPY_NOTE: &str = "These tools are copies and will not follow app updates. Remove and install them again after updating the app.";

/// APPIMAGE names the original image; APPDIR names its extracted temporary mount.
fn needs_copy(
    windows: bool,
    linux: bool,
    appimage: Option<&std::ffi::OsStr>,
    appdir: Option<&std::ffi::OsStr>,
) -> bool {
    windows
        || (linux
            && [appimage, appdir]
                .into_iter()
                .flatten()
                .any(|value| !value.is_empty()))
}

fn copy_install() -> bool {
    needs_copy(
        cfg!(windows),
        cfg!(target_os = "linux"),
        std::env::var_os("APPIMAGE").as_deref(),
        std::env::var_os("APPDIR").as_deref(),
    )
}

#[cfg(unix)]
fn copy_marker(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        ".{}.repomon-copy",
        path.file_name().unwrap().to_string_lossy()
    ))
}

/// A replaced or modified user binary must not be removed because an old marker survived.
#[cfg(unix)]
fn copy_identity(path: &Path) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    Ok(format!(
        "{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

#[cfg(unix)]
fn is_managed_copy(path: &Path) -> bool {
    copy_identity(path)
        .ok()
        .zip(std::fs::read_to_string(copy_marker(path)).ok())
        .is_some_and(|(actual, recorded)| actual == recorded)
}

fn uninstall_tool(path: &Path) -> Result<(), String> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    #[cfg(unix)]
    {
        if !meta.file_type().is_symlink() && !is_managed_copy(path) {
            return Ok(());
        }
        std::fs::remove_file(path)
            .map_err(|e| format!("could not remove {}: {e}", path.display()))?;
        let _ = std::fs::remove_file(copy_marker(path));
        let backup = backup_path(path);
        if backup.exists() {
            std::fs::rename(&backup, path)
                .map_err(|e| format!("could not restore {}: {e}", backup.display()))?;
        }
    }
    #[cfg(windows)]
    {
        let _ = meta;
        retire_copy(path)?;
    }
    Ok(())
}

/// Only a missing registry value is an empty PATH. Other read failures must stop writes.
#[cfg_attr(not(windows), allow(dead_code))]
fn registry_path_or_empty<T>(read: std::io::Result<T>) -> Result<Option<T>, String> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read HKCU\\Environment\\Path: {error}")),
    }
}

/// The user PATH in `HKEY_CURRENT_USER\Environment`. Never `HKEY_LOCAL_MACHINE`: this install is
/// for one user, needs no elevation, and must not change what other accounts on the machine see.
#[cfg(windows)]
mod windows_path {
    use std::path::Path;

    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, RegType};

    use super::{path_with_dir, path_without_dir, registry_path_or_empty};

    const ENVIRONMENT: &str = "Environment";
    const PATH_VALUE: &str = "Path";

    fn open() -> Result<RegKey, String> {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(ENVIRONMENT, KEY_READ | KEY_SET_VALUE)
            .map_err(|e| format!("could not open HKCU\\{ENVIRONMENT}: {e}"))
    }

    /// The current user PATH and the registry type to write it back as. The value is normally
    /// `REG_EXPAND_SZ` (it can contain `%USERPROFILE%`), and rewriting it as a plain `REG_SZ`
    /// would silently stop those references from expanding.
    fn read(key: &RegKey) -> Result<(String, RegType), String> {
        match registry_path_or_empty(key.get_raw_value(PATH_VALUE))? {
            Some(value) => {
                let text = String::from_utf16_lossy(&to_u16(&value.bytes))
                    .trim_end_matches('\0')
                    .to_string();
                Ok((text, value.vtype))
            }
            None => Ok((String::new(), RegType::REG_EXPAND_SZ)),
        }
    }

    fn to_u16(bytes: &[u8]) -> Vec<u16> {
        bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect()
    }

    fn write(key: &RegKey, value: &str, vtype: RegType) -> Result<(), String> {
        let bytes: Vec<u8> = value
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        key.set_raw_value(PATH_VALUE, &winreg::RegValue { bytes, vtype })
            .map_err(|e| format!("could not write the user PATH: {e}"))?;
        broadcast_environment_change();
        Ok(())
    }

    pub fn add_to_user_path(dir: &Path) -> Result<(), String> {
        let key = open()?;
        let (current, vtype) = read(&key)?;
        match path_with_dir(&current, dir) {
            Some(updated) => write(&key, &updated, vtype),
            None => Ok(()),
        }
    }

    pub fn remove_from_user_path(dir: &Path) -> Result<(), String> {
        let key = open()?;
        let (current, vtype) = read(&key)?;
        match path_without_dir(&current, dir) {
            Some(updated) => write(&key, &updated, vtype),
            None => Ok(()),
        }
    }

    /// Notify Explorer of the changed user PATH without waiting indefinitely for hung windows;
    /// existing terminals retain their inherited environment.
    fn broadcast_environment_change() {
        use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
        };

        let target: Vec<u16> = ENVIRONMENT
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0 as WPARAM,
                target.as_ptr() as LPARAM,
                SMTO_ABORTIFHUNG,
                5_000,
                std::ptr::null_mut(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn reinstall_replaces_an_executing_windows_copy() {
        let dir = tempfile::tempdir().unwrap();
        let source = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe");
        let installed = dir.path().join("repomond.exe");
        std::fs::copy(&source, &installed).unwrap();
        let mut child = std::process::Command::new(&installed)
            .args(["/D", "/Q", "/C", "set /p repomon_wait="])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let was_running = child.try_wait().unwrap().is_none();
        let result = super::install_tool(&source, &installed, true);
        let _ = child.kill();
        let _ = child.wait();
        assert!(was_running);
        result.unwrap();
        assert_eq!(
            std::fs::read(source).unwrap(),
            std::fs::read(installed).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_restores_binary_and_install_never_overwrites_backup() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("bundled");
        let to = dir.path().join("repomon");
        std::fs::write(&source, "new").unwrap();
        std::fs::write(&to, "original").unwrap();
        super::install_tool(&source, &to, false).unwrap();
        super::uninstall_tool(&to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "original");
        std::fs::write(super::backup_path(&to), "older backup").unwrap();
        assert!(super::install_tool(&source, &to, false).is_err());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "original");
        assert_eq!(
            std::fs::read_to_string(super::backup_path(&to)).unwrap(),
            "older backup"
        );
    }

    #[cfg(unix)]
    #[test]
    fn shell_background_stdout_does_not_extend_probe_deadline() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("shell");
        std::fs::write(&shell, "#!/bin/sh\nsleep 2 &\nprintf /usr/bin\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = std::time::Instant::now();
        assert_eq!(
            super::probe_shell_path(shell.as_os_str()).as_deref(),
            Some("/usr/bin")
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn tools_are_not_linked_from_a_disk_image_a_translocated_app_or_outside_applications() {
        use std::path::Path;

        let home = Path::new("/Users/me");
        let problem = |macos: bool, bundled: &str| {
            super::link_source_problem(macos, Path::new(bundled), Some(home))
        };

        // Installed where macOS apps live, system wide or for one user.
        assert_eq!(
            problem(true, "/Applications/Repomon.app/Contents/MacOS"),
            None
        );
        assert_eq!(
            problem(true, "/Users/me/Applications/Repomon.app/Contents/MacOS"),
            None
        );

        // Opened straight from the mounted disk image.
        let image = problem(true, "/Volumes/Repomon/Repomon.app/Contents/MacOS").unwrap();
        assert!(image.contains("disk image"), "{image}");
        // A volume that copies the Applications layout is still a volume.
        assert!(
            problem(
                true,
                "/Volumes/Backup/Applications/Repomon.app/Contents/MacOS"
            )
            .unwrap()
            .contains("disk image")
        );

        // Run by Gatekeeper from a randomized read-only copy.
        let translocated = problem(
            true,
            "/private/var/folders/zz/abc/T/AppTranslocation/9F1C/d/Repomon.app/Contents/MacOS",
        )
        .unwrap();
        assert!(
            translocated.contains("temporary location"),
            "{translocated}"
        );

        // Anywhere else on a Mac: Downloads, the Desktop, a build directory.
        for elsewhere in [
            "/Users/me/Downloads/Repomon.app/Contents/MacOS",
            "/Users/me/Desktop/Repomon.app/Contents/MacOS",
            "/Users/me/src/repomon/target/release",
            "/Users/other/Applications/Repomon.app/Contents/MacOS",
            "/Applications-old/Repomon.app/Contents/MacOS",
            "/Users/me/ApplicationsBackup/Repomon.app/Contents/MacOS",
        ] {
            let message = problem(true, elsewhere).unwrap();
            assert!(
                message.contains("not in the Applications folder"),
                "{elsewhere}: {message}"
            );
        }
        // Without a home directory only the system folder counts.
        assert!(
            super::link_source_problem(
                true,
                Path::new("/Users/me/Applications/Repomon.app/Contents/MacOS"),
                None
            )
            .is_some()
        );

        // Linux packages install outside any Applications folder; that rule is macOS only.
        assert_eq!(problem(false, "/usr/bin"), None);
        assert_eq!(problem(false, "/opt/repomon/bin"), None);
        assert_eq!(problem(false, "/home/me/src/repomon/target/debug"), None);

        // Every refusal says what to do next.
        for message in [image, translocated] {
            assert!(message.ends_with("install the tools again."), "{message}");
        }
    }

    #[test]
    fn registry_path_read_only_treats_not_found_as_empty() {
        use std::io::{Error, ErrorKind};
        assert_eq!(
            super::registry_path_or_empty(Ok("preserved PATH")).unwrap(),
            Some("preserved PATH")
        );
        assert_eq!(
            super::registry_path_or_empty::<String>(Err(ErrorKind::NotFound.into())).unwrap(),
            None
        );
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidData,
            ErrorKind::Other,
        ] {
            let error =
                super::registry_path_or_empty::<String>(Err(Error::from(kind))).unwrap_err();
            assert!(error.contains("could not read HKCU"));
        }
    }

    #[test]
    fn appimage_paths_copy_but_native_linux_packages_link() {
        use std::ffi::OsStr;
        assert!(super::needs_copy(
            false,
            true,
            Some(OsStr::new("/opt/Repomon.AppImage")),
            None
        ));
        assert!(super::needs_copy(
            false,
            true,
            None,
            Some(OsStr::new("/tmp/.mount_repomon"))
        ));
        assert!(!super::needs_copy(false, true, None, None));
        assert!(!super::needs_copy(false, true, Some(OsStr::new("")), None));
        assert!(!super::needs_copy(
            false,
            false,
            Some(OsStr::new("ignored")),
            None
        ));
        assert!(super::needs_copy(true, false, None, None));
    }

    #[cfg(unix)]
    #[test]
    fn appimage_copy_survives_mount_removal_and_uninstall_restores_backup() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("mount-tool");
        let to = dir.path().join("repomon");
        std::fs::write(&from, "bundled").unwrap();
        std::fs::write(&to, "original").unwrap();
        super::install_tool(&from, &to, true).unwrap();
        super::install_tool(&from, &to, true).unwrap();
        std::fs::remove_file(&from).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "bundled");
        assert!(
            !std::fs::symlink_metadata(&to)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        super::uninstall_tool(&to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "original");
        assert!(!super::copy_marker(&to).exists());
    }

    #[cfg(unix)]
    #[test]
    fn stale_copy_marker_does_not_remove_a_user_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("source");
        let to = dir.path().join("repomon");
        std::fs::write(&from, "bundled").unwrap();
        super::install_tool(&from, &to, true).unwrap();
        std::fs::write(&to, "user replacement").unwrap();
        super::uninstall_tool(&to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "user replacement");
    }

    #[cfg(unix)]
    #[test]
    fn install_preserves_existing_binary_and_backup() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("bundled");
        let to = dir.path().join("repomon");
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "original").unwrap();
        assert_eq!(
            super::install_tool(&from, &to, false).unwrap().unwrap(),
            "moved your existing repomon to repomon.bak"
        );
        assert_eq!(
            std::fs::read_to_string(super::backup_path(&to)).unwrap(),
            "original"
        );
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
        super::install_tool(&from, &to, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(super::backup_path(&to)).unwrap(),
            "original"
        );
    }

    #[test]
    fn installing_onto_itself_preserves_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("repomon");
        std::fs::write(&exe, "source").unwrap();
        super::install_tool(&exe, &exe, false).unwrap();
        assert_eq!(std::fs::read_to_string(exe).unwrap(), "source");
    }

    #[test]
    fn copy_replacement_retires_the_old_path_before_copying() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("repomond.exe");
        std::fs::write(&to, "old").unwrap();
        super::retire_copy(&to).unwrap();
        assert!(!to.exists());
        std::fs::write(&to, "new").unwrap();
        assert_eq!(std::fs::read_to_string(to).unwrap(), "new");
    }

    #[cfg(unix)]
    #[test]
    fn sleeping_shell_path_probe_is_bounded() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("shell");
        std::fs::write(&shell, "#!/bin/sh\nexec sleep 10\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = std::time::Instant::now();
        assert!(super::probe_shell_path(shell.as_os_str()).is_none());
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
    }
    use super::*;

    #[test]
    fn unix_installs_into_the_xdg_user_bin() {
        assert_eq!(
            unix_install_dir(Path::new("/Users/pat")),
            PathBuf::from("/Users/pat/.local/bin")
        );
    }

    #[test]
    fn windows_installs_into_its_own_local_appdata_directory() {
        // Compared by components, not by spelling: the separator this test runs on is the host's,
        // and what matters is that the two segments hang off LOCALAPPDATA in that order.
        let root = Path::new(r"C:\Users\azama\AppData\Local");
        let dir = windows_install_dir(root);
        assert!(dir.ends_with("repomon/bin"), "got {}", dir.display());
        assert_eq!(dir.parent().and_then(Path::parent), Some(root));
    }

    #[test]
    fn unix_publishes_the_cli_and_the_daemon() {
        // `repomon daemon install` writes a service file naming repomond by path, so the daemon
        // has to be published alongside the CLI or that command installs a broken unit.
        assert_eq!(UNIX_TOOLS, ["repomon", "repomond"]);
    }

    #[test]
    fn windows_publishes_the_agent_host_too() {
        // The daemon spawns the host by looking next to itself.
        assert_eq!(
            WINDOWS_TOOLS,
            ["repomon.exe", "repomond.exe", "repomon-agent-host.exe"]
        );
    }

    #[test]
    fn path_membership_is_by_entry_not_substring() {
        let dir = Path::new("/Users/pat/.local/bin");
        assert!(path_lists_dir(
            "/usr/bin:/Users/pat/.local/bin:/bin",
            dir,
            UNIX_PATH_SEPARATOR
        ));
        assert!(!path_lists_dir(
            "/usr/bin:/Users/pat/.local/binaries:/bin",
            dir,
            UNIX_PATH_SEPARATOR
        ));
        assert!(!path_lists_dir("", dir, UNIX_PATH_SEPARATOR));
    }

    #[test]
    fn path_membership_tolerates_trailing_separators_and_quotes() {
        let dir = Path::new(r"C:\Users\azama\AppData\Local\repomon\bin");
        assert!(path_lists_dir(
            r"C:\Windows;C:\Users\azama\AppData\Local\repomon\bin\;",
            dir,
            WINDOWS_PATH_SEPARATOR
        ));
        assert!(path_lists_dir(
            "\"C:\\Users\\azama\\AppData\\Local\\repomon\\bin\";C:\\Windows",
            dir,
            WINDOWS_PATH_SEPARATOR
        ));
    }

    #[test]
    fn the_rc_line_quotes_the_directory_and_wins_over_older_copies() {
        assert_eq!(
            shell_rc_line(Path::new("/Users/pat with space/.local/bin")),
            "export PATH=\"/Users/pat with space/.local/bin:$PATH\""
        );
    }

    #[test]
    fn the_user_path_gains_the_directory_once() {
        let dir = Path::new(r"C:\Users\azama\AppData\Local\repomon\bin");
        let updated = path_with_dir(r"C:\Windows;C:\Windows\System32", dir).unwrap();
        assert_eq!(
            updated,
            r"C:\Users\azama\AppData\Local\repomon\bin;C:\Windows;C:\Windows\System32"
        );
        // Already there: leave the registry alone rather than rewrite an identical value.
        assert!(path_with_dir(&updated, dir).is_none());
    }

    #[test]
    fn an_empty_user_path_becomes_just_the_directory() {
        let dir = Path::new(r"C:\Users\azama\AppData\Local\repomon\bin");
        assert_eq!(
            path_with_dir("   ", dir).unwrap(),
            r"C:\Users\azama\AppData\Local\repomon\bin"
        );
    }

    #[test]
    fn removal_takes_one_entry_and_leaves_the_others_spelled_as_they_were() {
        let dir = Path::new(r"C:\Users\azama\AppData\Local\repomon\bin");
        let existing =
            r"C:\Windows;C:\Users\azama\AppData\Local\repomon\bin\;%USERPROFILE%\.cargo\bin";
        assert_eq!(
            path_without_dir(existing, dir).unwrap(),
            r"C:\Windows;%USERPROFILE%\.cargo\bin"
        );
        assert!(path_without_dir(r"C:\Windows", dir).is_none());
    }

    #[test]
    fn the_windows_hint_explains_why_an_open_terminal_still_cannot_see_it() {
        assert!(WINDOWS_PATH_HINT.contains("new terminal"));
    }
}
