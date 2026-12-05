//! Socket discovery and recovery. Never interpret an unreachable living server as an empty fleet.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::process::output_with_deadline;

/// Ceiling for tmux commands that only read (`list-windows`, `capture-pane`, ...). Generous for a
/// starved machine, finite so a wedged server cannot pin its caller forever.
const TMUX_READ_DEADLINE: Duration = Duration::from_secs(10);

/// Ceiling for tmux commands that change the server (window creation, input, options, kills).
/// Longer than a read, because the server may still act on a command whose client was killed.
const TMUX_WRITE_DEADLINE: Duration = Duration::from_secs(30);

/// Total time one socket recovery may spend re-probing, on top of the per-probe deadline.
const RECOVERY_BUDGET: Duration = Duration::from_secs(30);

/// Does this command create a window, and so possibly a server? Those stay serialized end to end.
pub(super) fn creates_window(args: &[&str]) -> bool {
    matches!(args.first(), Some(&"new-session") | Some(&"new-window"))
}

/// The deadline a tmux command runs under, by whether it can change the server.
pub(super) fn deadline_for(args: &[&str]) -> Duration {
    match args.first().copied() {
        Some(
            "list-windows" | "list-clients" | "list-panes" | "list-sessions" | "list-keys"
            | "display-message" | "capture-pane" | "show-options" | "has-session",
        ) => TMUX_READ_DEADLINE,
        _ => TMUX_WRITE_DEADLINE,
    }
}

/// Runs one tmux command against `path`. `no_start` forbids tmux from starting a server.
pub(super) fn run_command(
    program: &Path,
    path: &Path,
    args: &[&str],
    locale: Option<(&str, &str)>,
    no_start: bool,
) -> Result<Output> {
    let mut command = Command::new(program);
    if no_start {
        command.arg("-N");
    }
    command.arg("-S").arg(path).args(args);
    if let Some((key, value)) = locale {
        command.env(key, value);
    }
    output_with_deadline(&mut command, deadline_for(args))
}

#[derive(Debug, Default)]
pub(super) struct SocketState {
    path: Option<PathBuf>,
    managed_override: Option<PathBuf>,
    legacy_override: Option<Vec<PathBuf>>,
    #[cfg(any(test, feature = "test-support"))]
    _test_root: Option<tempfile::TempDir>,
    server: Option<(u32, String)>,
    inode: Option<(u64, u64)>,
    touched: Option<Instant>,
}

pub fn managed_socket(session: &str) -> PathBuf {
    crate::config::runtime_dir().join("tmux").join(session)
}

#[cfg(unix)]
fn legacy_socket(session: &str) -> PathBuf {
    let root = std::env::var_os("TMUX_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    root.join(format!("tmux-{}", unsafe { libc::getuid() }))
        .join(session)
}

pub(super) fn inode(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let m = std::fs::symlink_metadata(path).ok()?;
        m.file_type().is_socket().then(|| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Refresh socket timestamps without opening a stream or following a substituted symlink.
pub fn touch_socket(path: &Path) -> std::io::Result<()> {
    if inode(path).is_some() {
        let now = filetime::FileTime::now();
        filetime::set_symlink_file_times(path, now, now)?;
    }
    Ok(())
}

fn query(program: &Path, path: &Path) -> Option<u32> {
    let mut command = Command::new(program);
    command
        .arg("-S")
        .arg(path)
        .args(["display-message", "-p", "#{pid}"]);
    let out = output_with_deadline(&mut command, TMUX_READ_DEADLINE).ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().parse().ok())
        .flatten()
}

/// Whether a tmux socket found on disk can only be this user's server: the socket is theirs,
/// and so is the directory holding it, with no access for anyone else.
///
/// The managed directory is created that way and tmux creates `/tmp/tmux-<uid>` that way too,
/// but nothing stops another account from creating `/tmp/tmux-<uid>` first and running a server
/// inside it. A server found there would otherwise be adopted as the fleet's, and every agent
/// then started by, and every prompt and identity token sent to, somebody else's tmux.
/// A socket that is missing is not trusted either, which costs nothing: there is no server to
/// ask.
#[cfg(unix)]
pub(super) fn socket_is_trusted(path: &Path) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let uid = unsafe { libc::getuid() };
    let Some(parent) = path.parent() else {
        return false;
    };
    // The directory is examined as it is, not through a symlink: a link in a shared directory
    // can be repointed between this check and tmux's connect.
    let Ok(directory) = std::fs::symlink_metadata(parent) else {
        return false;
    };
    if !directory.is_dir() || directory.uid() != uid || directory.mode() & 0o077 != 0 {
        return false;
    }
    std::fs::symlink_metadata(path)
        .is_ok_and(|socket| socket.file_type().is_socket() && socket.uid() == uid)
}

#[cfg(not(unix))]
pub(super) fn socket_is_trusted(_path: &Path) -> bool {
    true
}

#[cfg(unix)]
fn prepare_parent(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let parent = path
        .parent()
        .ok_or_else(|| Error::Agent("tmux socket has no parent".into()))?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let metadata = std::fs::symlink_metadata(parent)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::getuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(Error::Agent(format!(
            "tmux socket directory must be owned by this user with mode 0700: {}",
            parent.display()
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn prepare_parent(_path: &Path) -> Result<()> {
    Ok(())
}

/// Discover unlinked sockets through open descriptors, not process-name guesses. lsof retains
/// Unix socket names on macOS; Linux exposes the same association through /proc/net/unix.
#[cfg(target_os = "linux")]
fn discover(path: &Path) -> Result<Vec<u32>> {
    let output = output_with_deadline(
        Command::new("ps").args(["-axo", "pid=,uid=,comm="]),
        crate::process::PROBE_DEADLINE,
    )?;
    if !output.status.success() {
        return Err(Error::Agent("cannot inspect tmux server processes".into()));
    }
    let uid = unsafe { libc::getuid() }.to_string();
    let mut found = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if fields.next() != Some(uid.as_str()) {
            continue;
        }
        let command = fields.collect::<Vec<_>>().join(" ");
        if !command.contains("tmux") {
            continue;
        }
        if process_has_socket(pid, path)? {
            found.push(pid);
        }
    }
    Ok(found)
}

#[cfg(target_os = "linux")]
fn process_has_socket(pid: u32, path: &Path) -> Result<bool> {
    let table = std::fs::read_to_string("/proc/net/unix")?;
    let inodes: Vec<_> = table
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            (fields.len() >= 8 && Path::new(fields[7]) == path)
                .then(|| format!("socket:[{}]", fields[6]))
        })
        .collect();
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return Ok(false);
    };
    Ok(entries.flatten().any(|entry| {
        std::fs::read_link(entry.path()).is_ok_and(|p| inodes.iter().any(|i| p == Path::new(i)))
    }))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn discover(path: &Path) -> Result<Vec<u32>> {
    let output = output_with_deadline(
        Command::new("/usr/sbin/lsof").args([
            "-a",
            "-u",
            &unsafe { libc::getuid() }.to_string(),
            "-U",
            "-Fpcn",
        ]),
        crate::process::PROBE_DEADLINE,
    )?;
    if !output.status.success() && !output.stderr.is_empty() {
        return Err(Error::Agent(format!(
            "cannot discover tmux sockets: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(socket_owners(
        &String::from_utf8_lossy(&output.stdout),
        path,
    ))
}

#[cfg(any(all(test, unix), all(unix, not(target_os = "linux"))))]
fn socket_owners(output: &str, path: &Path) -> Vec<u32> {
    let normalize = |p: &str| {
        p.strip_prefix("/private/tmp/")
            .map(|rest| format!("/tmp/{rest}"))
            .unwrap_or_else(|| p.to_string())
    };
    let expected = normalize(&path.to_string_lossy());
    let (mut pid, mut tmux) = (None, false);
    let mut found = Vec::new();
    for line in output.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse().ok();
            tmux = false;
        }
        if let Some(command) = line.strip_prefix('c') {
            tmux = command == "tmux" || command.starts_with("tmux:");
        }
        if let Some(name) = line.strip_prefix('n') {
            if tmux && normalize(name.strip_suffix(" (deleted)").unwrap_or(name)) == expected {
                if let Some(pid) = pid {
                    found.push(pid);
                }
            }
        }
    }
    found.sort_unstable();
    found.dedup();
    found
}

#[cfg(not(unix))]
fn discover(_path: &Path) -> Result<Vec<u32>> {
    Ok(Vec::new())
}

trait SocketOps {
    fn query(&self, path: &Path) -> Option<u32>;
    fn has_session(&self, path: &Path, session: &str) -> bool;
    fn discover(&self, path: &Path) -> Result<Vec<u32>>;
    fn fingerprint(&self, pid: u32) -> Option<String>;
    fn running(&self, pid: u32) -> bool;
    fn inode(&self, path: &Path) -> Option<(u64, u64)>;
    fn prepare(&self, path: &Path) -> Result<()>;
    fn signal(&self, pid: u32) -> Result<()>;
    fn pause(&self);
    fn touch(&self, path: &Path) -> Result<()>;
}

struct SystemOps<'a>(&'a Path);
impl SocketOps for SystemOps<'_> {
    /// Asks only a socket that can be this user's own server. Every adoption and every
    /// reachability check goes through here, so a server behind an untrusted socket is never
    /// spoken to, let alone taken over.
    fn query(&self, path: &Path) -> Option<u32> {
        if !socket_is_trusted(path) {
            return None;
        }
        query(self.0, path)
    }
    fn has_session(&self, path: &Path, session: &str) -> bool {
        let mut command = Command::new(self.0);
        command
            .arg("-N")
            .arg("-S")
            .arg(path)
            .args(["has-session", "-t", &format!("={session}")]);
        output_with_deadline(&mut command, TMUX_READ_DEADLINE).is_ok_and(|out| out.status.success())
    }
    fn discover(&self, path: &Path) -> Result<Vec<u32>> {
        discover(path)
    }
    fn fingerprint(&self, pid: u32) -> Option<String> {
        // Not the plain fingerprint: an exited server nobody reaped still has one.
        super::tmux::running_process_fingerprint(pid)
    }
    fn running(&self, pid: u32) -> bool {
        // A zombie still answers signal 0 and is not running anything. Only Linux can leave a
        // server unreaped (see `running_process_fingerprint`), and only there is the state a
        // file read away; elsewhere the signal stays the whole question.
        #[cfg(target_os = "linux")]
        {
            super::tmux::process_is_alive(pid)
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            false
        }
    }
    fn inode(&self, path: &Path) -> Option<(u64, u64)> {
        inode(path)
    }
    fn prepare(&self, path: &Path) -> Result<()> {
        prepare_parent(path)
    }
    fn signal(&self, pid: u32) -> Result<()> {
        #[cfg(unix)]
        if unsafe { libc::kill(pid as libc::pid_t, libc::SIGUSR1) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        #[cfg(not(unix))]
        let _ = pid;
        Ok(())
    }
    fn pause(&self) {
        std::thread::sleep(Duration::from_millis(50));
    }
    fn touch(&self, path: &Path) -> Result<()> {
        Ok(touch_socket(path)?)
    }
}

fn alive(ops: &impl SocketOps, server: &(u32, String)) -> Result<bool> {
    match ops.fingerprint(server.0) {
        Some(start) => Ok(start == server.1),
        None if ops.running(server.0) => Err(Error::Agent(format!(
            "cannot verify living tmux process {}; refusing recovery or fleet replacement",
            server.0
        ))),
        None => Ok(false),
    }
}

fn recover(ops: &impl SocketOps, path: &Path, server: &(u32, String)) -> Result<()> {
    if !alive(ops, server)? {
        return Err(Error::Agent("tmux process changed before recovery".into()));
    }
    ops.prepare(path)?;
    ops.signal(server.0)?;
    let started = Instant::now();
    for _ in 0..20 {
        if ops.query(path) == Some(server.0) {
            tracing::warn!(pid = server.0, path = %path.display(), "recovered tmux socket with SIGUSR1; adopting existing fleet");
            return Ok(());
        }
        // Each probe is bounded on its own; this bounds the sum, since callers wait on the lock.
        if started.elapsed() >= RECOVERY_BUDGET {
            break;
        }
        ops.pause();
    }
    Err(Error::Agent(format!(
        "tmux server {} is alive but unreachable; refusing to replace its fleet",
        server.0
    )))
}

pub(super) fn missing_server(out: &Output) -> bool {
    let error = String::from_utf8_lossy(&out.stderr);
    error.contains("no server running") || error.contains("error connecting")
}

impl SocketState {
    fn managed(&self, session: &str) -> PathBuf {
        self.managed_override
            .clone()
            .unwrap_or_else(|| managed_socket(session))
    }

    pub(super) fn legacy(&self, session: &str) -> Vec<PathBuf> {
        if let Some(paths) = &self.legacy_override {
            return paths.clone();
        }
        #[cfg(unix)]
        {
            vec![legacy_socket(session)]
        }
        #[cfg(not(unix))]
        {
            let _ = session;
            Vec::new()
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn isolated() -> Self {
        #[cfg(unix)]
        let root = tempfile::Builder::new()
            .prefix("repomon-test-")
            .tempdir_in("/tmp")
            .expect("temporary tmux directory");
        #[cfg(not(unix))]
        let root = tempfile::tempdir().expect("temporary tmux directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private temporary tmux directory");
        }
        Self {
            managed_override: Some(root.path().join("managed.sock")),
            legacy_override: Some(vec![root.path().join("legacy.sock")]),
            _test_root: Some(root),
            path: None,
            server: None,
            inode: None,
            touched: None,
        }
    }

    pub(super) fn path(&self, session: &str) -> PathBuf {
        self.path.clone().unwrap_or_else(|| self.managed(session))
    }

    /// Is a server on record? Only then can a "no server" answer be a lie worth recovering from.
    pub(super) fn knows_server(&self) -> bool {
        self.server.is_some()
    }

    pub(super) fn ensure(
        &mut self,
        program: &Path,
        session: &str,
        creating: bool,
    ) -> Result<PathBuf> {
        self.ensure_with(&SystemOps(program), session, creating)
    }

    fn ensure_with(
        &mut self,
        ops: &impl SocketOps,
        session: &str,
        creating: bool,
    ) -> Result<PathBuf> {
        let managed = self.managed(session);
        if self.path.is_none() {
            let mut candidates = vec![managed.clone()];
            candidates.extend(self.legacy(session));
            let mut servers = Vec::new();
            for path in candidates {
                let mut pids = ops.discover(&path)?;
                if let Some(pid) = ops.query(&path) {
                    pids.push(pid);
                }
                pids.sort_unstable();
                pids.dedup();
                for pid in pids {
                    match ops.fingerprint(pid) {
                        Some(start) => servers.push((path.clone(), (pid, start))),
                        None if ops.running(pid) => {
                            return Err(Error::Agent(format!(
                                "cannot verify living tmux process {pid}; refusing fleet replacement"
                            )));
                        }
                        None => {}
                    }
                }
            }
            if servers.len() > 1 {
                let reachable: Vec<_> = servers
                    .iter()
                    .enumerate()
                    .filter(|(_, (path, (pid, _)))| {
                        ops.query(path) == Some(*pid) && ops.has_session(path, session)
                    })
                    .map(|(index, _)| index)
                    .collect();
                if reachable.len() != 1 {
                    let candidates: Vec<_> = servers
                        .iter()
                        .map(|(path, (pid, _))| format!("{pid}@{}", path.display()))
                        .collect();
                    let message = format!(
                        "multiple tmux servers own session {session}; no unique reachable session owner; refusing recovery and fleet replacement; candidates: {}",
                        candidates.join(", ")
                    );
                    tracing::error!("{message}");
                    return Err(Error::Agent(message));
                }
                let selected = servers.remove(reachable[0]);
                let preserved: Vec<_> = servers.iter().map(|(_, (pid, _))| *pid).collect();
                tracing::warn!(session, pid = selected.1.0, path = %selected.0.display(), ?preserved,
                    "adopting unique reachable tmux session owner; leaving other surviving servers untouched; replacement server creation remains guarded");
                servers = vec![selected];
            }
            if let Some((path, server)) = servers.pop() {
                if ops.query(&path) != Some(server.0) {
                    recover(ops, &path, &server)?;
                }
                if path != managed {
                    tracing::warn!(pid = server.0, path = %path.display(), "adopting legacy tmux fleet; runtime socket takes effect after this server exits");
                }
                self.inode = ops.inode(&path);
                self.path = Some(path);
                self.server = Some(server);
            } else {
                self.path = Some(managed.clone());
            }
        }
        let mut path = self.path(session);
        if let Some(server) = &self.server {
            if ops.inode(&path) != self.inode || self.inode.is_none() {
                if alive(ops, server)? {
                    if let Some(other) = ops.query(&path) {
                        if other != server.0 {
                            return Err(Error::Agent("tmux socket was replaced while the prior server is alive; refusing fleet replacement".into()));
                        }
                    }
                    recover(ops, &path, server)?;
                    self.inode = ops.inode(&path);
                } else {
                    self.server = None;
                    self.inode = None;
                    self.path = Some(managed);
                    path = self.path(session);
                }
            }
        }
        if creating {
            if let Some(server) = &self.server {
                if !alive(ops, server)? {
                    self.server = None;
                    self.inode = None;
                }
            }
        }
        if creating && self.server.is_none() {
            // A fresh handle or another daemon may have discovered a surviving fleet since our
            // last empty probe. Recheck before any command capable of starting a server.
            self.path = None;
            path = self.ensure_with(ops, session, false)?;
            ops.prepare(&path)?;
        }
        if self
            .touched
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(86400))
        {
            ops.touch(&path)?;
            self.touched = Some(Instant::now());
        }
        Ok(path)
    }

    pub(super) fn record(&mut self, program: &Path, path: &Path) {
        self.path = None;
        self.server = None;
        self.inode = None;
        if let Some(pid) = query(program, path) {
            if let Some(start) = super::tmux::process_fingerprint(pid) {
                self.path = Some(path.to_path_buf());
                self.server = Some((pid, start));
                self.inode = inode(path);
            }
        }
    }

    pub(super) fn execute(
        &mut self,
        program: &Path,
        session: &str,
        args: &[&str],
        locale: Option<(&str, &str)>,
    ) -> Result<Output> {
        let creating = creates_window(args);
        let path = self.ensure(program, session, creating)?;
        // Close the check-to-command race: tmux itself must refuse to start a second server if
        // the known server's socket is removed between ensure() and command execution.
        let no_start = creating && self.server.is_some();
        let out = run_command(program, &path, args, locale, no_start)?;
        if creating && out.status.success() {
            self.record(program, &path);
        }
        // A failed query must not be turned into an empty fleet while its server still lives.
        if !out.status.success() && missing_server(&out) {
            if let Some(server) = &self.server {
                if alive(&SystemOps(program), server)? {
                    recover(&SystemOps(program), &path, server)?;
                    self.inode = inode(&path);
                    let retried = run_command(program, &path, args, locale, no_start)?;
                    if !retried.status.success() && missing_server(&retried) {
                        return Err(Error::Agent(format!(
                            "tmux server {} remains alive but unreachable after recovery; refusing fleet replacement",
                            server.0
                        )));
                    }
                    return Ok(retried);
                }
            }
        }
        Ok(out)
    }
}

/// SIGTERM a tmux server this fixture owns, then wait for it to finish.
///
/// Waiting on the fingerprint alone never ends when nothing reaps the server: see
/// [`super::tmux::process_finished`]. The budget is a ceiling, not a sleep.
#[cfg(all(unix, any(test, feature = "test-support")))]
fn terminate_fixture_server(pid: u32, start: &str) {
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !super::tmux::process_finished(pid, start) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(all(unix, any(test, feature = "test-support")))]
impl Drop for SocketState {
    fn drop(&mut self) {
        let Some(root) = self._test_root.as_ref() else {
            return;
        };
        for path in [
            root.path().join("managed.sock"),
            root.path().join("legacy.sock"),
        ] {
            // A discovery failure used to be indistinguishable from "nothing to clean up here",
            // so a fixture that leaked a tmux server looked exactly like one that owned none.
            // Drop runs during unwinding, so this reports and carries on rather than panicking.
            let pids = match discover(&path) {
                Ok(pids) => pids,
                Err(error) => {
                    eprintln!(
                        "tmux fixture cleanup cannot discover the owners of {}: {error}",
                        path.display()
                    );
                    Vec::new()
                }
            };
            for pid in pids {
                let Some(start) = super::tmux::process_fingerprint(pid) else {
                    continue;
                };
                // Re-probe between discovery and the signal: a pid recycled in that window
                // belongs to a stranger and must not be signalled.
                if discover(&path).is_ok_and(|owners| owners.contains(&pid))
                    && super::tmux::process_fingerprint(pid).as_ref() == Some(&start)
                {
                    terminate_fixture_server(pid, &start);
                }
            }
        }
        // A fixture may unlink the socket before the handle drops, and an unlinked socket hides
        // its server from discovery on some platforms. The server this handle adopted is still
        // ours to terminate, and the fingerprint recorded with it is the same recycled-pid guard
        // discovery gives us above.
        if let Some((pid, start)) = self.server.clone() {
            if super::tmux::process_fingerprint(pid).as_ref() == Some(&start) {
                terminate_fixture_server(pid, &start);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    #[derive(Default)]
    struct Scripted {
        servers: RefCell<HashMap<PathBuf, u32>>,
        reachable: RefCell<HashMap<PathBuf, u32>>,
        starts: RefCell<HashMap<u32, String>>,
        signals: RefCell<Vec<u32>>,
        refuse_recovery: Cell<bool>,
        unreadable_start: Cell<bool>,
    }
    impl Scripted {
        fn add(&self, path: PathBuf, pid: u32, reachable: bool) {
            self.servers.borrow_mut().insert(path.clone(), pid);
            self.starts.borrow_mut().insert(pid, format!("start-{pid}"));
            if reachable {
                self.reachable.borrow_mut().insert(path, pid);
            }
        }
    }
    impl SocketOps for Scripted {
        fn query(&self, path: &Path) -> Option<u32> {
            self.reachable.borrow().get(path).copied()
        }
        fn has_session(&self, path: &Path, _session: &str) -> bool {
            self.query(path).is_some()
        }
        fn discover(&self, path: &Path) -> Result<Vec<u32>> {
            Ok(self
                .servers
                .borrow()
                .get(path)
                .copied()
                .into_iter()
                .collect())
        }
        fn fingerprint(&self, pid: u32) -> Option<String> {
            if self.unreadable_start.get() {
                None
            } else {
                self.starts.borrow().get(&pid).cloned()
            }
        }
        fn running(&self, pid: u32) -> bool {
            self.starts.borrow().contains_key(&pid)
        }
        fn inode(&self, path: &Path) -> Option<(u64, u64)> {
            self.query(path).map(|pid| (1, pid as u64))
        }
        fn prepare(&self, _path: &Path) -> Result<()> {
            Ok(())
        }
        fn touch(&self, _path: &Path) -> Result<()> {
            Ok(())
        }
        fn pause(&self) {}
        fn signal(&self, pid: u32) -> Result<()> {
            self.signals.borrow_mut().push(pid);
            if !self.refuse_recovery.get() {
                for (path, owner) in self.servers.borrow().iter() {
                    if *owner == pid {
                        self.reachable.borrow_mut().insert(path.clone(), pid);
                    }
                }
            }
            Ok(())
        }
    }

    #[test]
    fn adopts_live_legacy_and_recovers_unlinked_legacy_without_new_server() {
        for reachable in [true, false] {
            let ops = Scripted::default();
            let legacy = legacy_socket("i1-scripted");
            ops.add(legacy.clone(), 42, reachable);
            let mut state = SocketState::default();
            assert_eq!(
                state.ensure_with(&ops, "i1-scripted", true).unwrap(),
                legacy
            );
            assert_eq!(state.server.as_ref().map(|s| s.0), Some(42));
            assert_eq!(
                *ops.signals.borrow(),
                if reachable { vec![] } else { vec![42] }
            );
        }
    }

    #[test]
    fn missing_known_socket_recovers_or_blocks_every_create_attempt() {
        let ops = Scripted::default();
        let path = managed_socket("i1-scripted");
        ops.add(path.clone(), 42, true);
        let mut state = SocketState::default();
        state.ensure_with(&ops, "i1-scripted", false).unwrap();
        ops.reachable.borrow_mut().clear();
        ops.refuse_recovery.set(true);
        for _ in 0..2 {
            assert!(state.ensure_with(&ops, "i1-scripted", true).is_err());
        }
        assert_eq!(state.server.as_ref().map(|s| s.0), Some(42));
        ops.refuse_recovery.set(false);
        assert_eq!(state.ensure_with(&ops, "i1-scripted", true).unwrap(), path);
    }

    #[test]
    fn unreadable_start_time_never_turns_a_living_server_into_an_empty_fleet() {
        let ops = Scripted::default();
        ops.add(managed_socket("i1-scripted"), 42, true);
        let mut state = SocketState::default();
        state.ensure_with(&ops, "i1-scripted", false).unwrap();
        ops.reachable.borrow_mut().clear();
        ops.unreadable_start.set(true);
        assert!(state.ensure_with(&ops, "i1-scripted", true).is_err());
        assert!(
            SocketState::default()
                .ensure_with(&ops, "i1-scripted", true)
                .is_err()
        );
        assert!(ops.signals.borrow().is_empty());
    }

    #[test]
    fn second_server_and_replaced_socket_block_restore() {
        let ops = Scripted::default();
        let path = managed_socket("i1-scripted");
        ops.add(path.clone(), 42, true);
        let mut state = SocketState::default();
        state.ensure_with(&ops, "i1-scripted", false).unwrap();
        ops.reachable.borrow_mut().insert(path, 99);
        assert!(state.ensure_with(&ops, "i1-scripted", true).is_err());
        assert!(ops.signals.borrow().is_empty());
        ops.add(legacy_socket("i1-scripted"), 77, false);
        assert!(
            SocketState::default()
                .ensure_with(&ops, "i1-scripted", true)
                .is_err()
        );
    }

    #[test]
    fn unique_reachable_session_is_adopted_but_two_reachable_owners_are_ambiguous() {
        let ops = Scripted::default();
        let path = managed_socket("i1-scripted");
        let legacy = legacy_socket("i1-scripted");
        ops.add(path.clone(), 42, true);
        ops.add(legacy.clone(), 77, false);
        let mut state = SocketState::default();
        assert_eq!(state.ensure_with(&ops, "i1-scripted", true).unwrap(), path);
        assert_eq!(state.server.as_ref().map(|s| s.0), Some(42));
        assert!(ops.signals.borrow().is_empty());
        ops.reachable.borrow_mut().insert(legacy, 77);
        assert!(
            SocketState::default()
                .ensure_with(&ops, "i1-scripted", true)
                .is_err()
        );
        ops.reachable.borrow_mut().clear();
        assert!(
            SocketState::default()
                .ensure_with(&ops, "i1-scripted", true)
                .is_err()
        );
        assert!(ops.signals.borrow().is_empty());
    }

    /// Is this server still the running process we started, rather than gone, reaped, or a
    /// zombie that kept its pid and its starttime because nothing reaped it?
    fn still_running(server: &(u32, String)) -> bool {
        !super::super::tmux::process_finished(server.0, &server.1)
    }

    /// A tmux socket is only ever asked for its server when it and its directory are this
    /// user's alone. `/tmp/tmux-<uid>` is a name any account can create first.
    #[cfg(unix)]
    #[test]
    fn only_a_private_socket_owned_by_this_user_is_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("tmux-1000");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.join("repomon");

        assert!(!socket_is_trusted(&socket), "a missing socket");
        std::fs::write(&socket, "").unwrap();
        assert!(!socket_is_trusted(&socket), "a regular file at the name");
        std::fs::remove_file(&socket).unwrap();

        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(socket_is_trusted(&socket));

        // A directory that anyone else can enter or write to is not this user's alone.
        for mode in [0o755, 0o770, 0o777, 0o1777] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(!socket_is_trusted(&socket), "directory mode {mode:o}");
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(socket_is_trusted(&socket));

        // A directory reached through a symlink is refused: the link can be repointed.
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(!socket_is_trusted(&link.join("repomon")));

        // Another account's socket, or directory. Only root can arrange that in a test.
        if unsafe { libc::getuid() } == 0 {
            let chown = |path: &Path, uid: u32| {
                let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
                assert_eq!(unsafe { libc::chown(c.as_ptr(), uid, u32::MAX) }, 0);
            };
            chown(&socket, 12345);
            assert!(!socket_is_trusted(&socket), "another user's socket");
            chown(&socket, 0);
            assert!(socket_is_trusted(&socket));
            chown(&dir, 12345);
            assert!(!socket_is_trusted(&socket), "another user's directory");
            chown(&dir, 0);
        }
    }

    /// The system probe never runs tmux against a socket that fails the ownership check, so a
    /// server planted at the legacy path is invisible to adoption.
    #[cfg(unix)]
    #[test]
    fn an_untrusted_socket_is_never_queried() {
        use crate::agent::TmuxRuntime;
        use std::os::unix::fs::PermissionsExt;
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let root = tempfile::Builder::new()
            .prefix("repomon-test-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = root.path().join("planted.sock");
        let server = start_test_server(&path, "planted", "w");
        let program = super::super::tmux::tmux_program();
        let ops = SystemOps(&program);
        let private = ops.query(&path);
        // The same live server behind a directory others can reach is not asked.
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let exposed = ops.query(&path);
        // Stop the server before asserting, so a failure here does not leave it running.
        terminate_fixture_server(server.0, &server.1);

        assert_eq!(private, Some(server.0), "a private socket answers");
        assert_eq!(exposed, None);
    }

    fn start_test_server(path: &Path, session: &str, window: &str) -> (u32, String) {
        let program = super::super::tmux::tmux_program();
        let out = Command::new(&program)
            .arg("-S")
            .arg(path)
            .args(["new-session", "-d", "-s", session, "-n", window, "sleep 60"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let pid = query(&program, path).unwrap();
        (pid, super::super::tmux::process_fingerprint(pid).unwrap())
    }

    #[test]
    fn duplicate_legacy_servers_adopt_reachable_owner_and_cleanup_both_verified_pids() {
        use crate::agent::TmuxRuntime;
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let runtime = TmuxRuntime::isolated("repomon");
        let path = runtime.test_legacy_socket_path();
        let root = path.parent().unwrap().to_path_buf();
        let old = start_test_server(&path, "repomon", "preserved");
        std::fs::remove_file(&path).unwrap();
        let active = start_test_server(&path, "repomon", "active");
        assert_ne!(old.0, active.0);
        assert_eq!(runtime.list_windows().unwrap(), ["active"]);
        assert!(
            still_running(&old),
            "adoption must not disturb the older server"
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(runtime.list_windows().unwrap(), ["active"]);
        assert_eq!(
            query(&super::super::tmux::tmux_program(), &path),
            Some(active.0)
        );
        assert!(
            still_running(&old),
            "an unlinked socket must not make us signal the older server early"
        );
        drop(runtime);
        assert!(!root.exists());
        assert!(
            !still_running(&old),
            "cleanup must terminate the older server"
        );
        assert!(
            !still_running(&active),
            "cleanup must terminate the adopted server"
        );
    }

    #[test]
    fn panic_cleanup_terminates_owned_pid_even_when_socket_is_unlinked() {
        use crate::agent::TmuxRuntime;
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let runtime = TmuxRuntime::isolated("panic-cleanup");
        let path = runtime.socket_path();
        let root = path.parent().unwrap().to_path_buf();
        let server = start_test_server(&path, "panic-cleanup", "test");
        std::fs::remove_file(&path).unwrap();
        let caught = std::panic::catch_unwind(move || {
            let _runtime = runtime;
            panic!("exercise fixture unwinding");
        });
        assert!(caught.is_err());
        assert!(!root.exists());
        assert!(
            !still_running(&server),
            "unwinding must terminate the owned server even with its socket unlinked"
        );
    }

    #[test]
    fn dead_legacy_server_migrates_and_reused_pid_is_not_signalled() {
        let ops = Scripted::default();
        let path = legacy_socket("i1-scripted");
        ops.add(path, 42, true);
        let mut state = SocketState::default();
        state.ensure_with(&ops, "i1-scripted", false).unwrap();
        ops.servers.borrow_mut().clear();
        ops.reachable.borrow_mut().clear();
        ops.starts
            .borrow_mut()
            .insert(42, "different-process".into());
        assert_eq!(
            state.ensure_with(&ops, "i1-scripted", true).unwrap(),
            managed_socket("i1-scripted")
        );
        assert!(ops.signals.borrow().is_empty());
    }

    #[test]
    fn real_legacy_server_survives_socket_unlink_and_runtime_adoption() {
        use crate::agent::TmuxRuntime;
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let session = format!("i1-legacy-{}", std::process::id());
        let runtime = TmuxRuntime::isolated(&session);
        let path = runtime.test_legacy_socket_path();
        let managed = runtime.socket_path();
        let program = super::super::tmux::tmux_program();
        let output = Command::new(&program)
            .arg("-S")
            .arg(&path)
            .args([
                "new-session",
                "-d",
                "-s",
                &session,
                "-n",
                "lane-1",
                "sleep 60",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pid = query(&program, &path).expect("isolated legacy pid");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(runtime.list_windows().unwrap(), ["lane-1"]);
        assert_eq!(runtime.socket_path(), path);
        assert_eq!(query(&program, &path), Some(pid));
        assert!(!managed.exists());
        // The adopted runtime remembers the same PID for subsequent socket loss.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(runtime.list_windows().unwrap(), ["lane-1"]);
        assert_eq!(query(&program, &path), Some(pid));
    }

    #[test]
    fn lsof_owners_require_exact_socket_path_and_tmux_command() {
        let output = "p42\nctmux\nf6\nn/private/tmp/tmux-501/i1 (deleted)\np43\ncother\nn/tmp/tmux-501/i1\np44\nctmux\nn/tmp/tmux-501/i1-extra\n";
        assert_eq!(socket_owners(output, Path::new("/tmp/tmux-501/i1")), [42]);
    }
}
