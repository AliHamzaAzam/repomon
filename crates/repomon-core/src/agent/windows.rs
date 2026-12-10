//! Controls detached ConPTY hosts through the pipe and registry protocol. Hosts survive daemon
//! restarts; adoption must verify the live host’s hello response before trusting a registry entry.

use crate::error::{Error, Result};
use crate::process::{WINDOWS_CREATE_NEW_PROCESS_GROUP, WINDOWS_CREATE_NO_WINDOW};

use super::backend::AttachCommand;

/// Environment overrides parsed out of a spawn program string (`KEY=VALUE` prefixes).
pub type EnvPairs = Vec<(String, String)>;

/// Process flags for background Windows helpers. `CREATE_NO_WINDOW` must not be combined with
/// `DETACHED_PROCESS`, because Windows ignores it in that combination.
pub const WINDOWS_BACKGROUND_PROCESS_FLAGS: u32 =
    WINDOWS_CREATE_NO_WINDOW | WINDOWS_CREATE_NEW_PROCESS_GROUP;

/// Splits a configured program into leading environment assignments and quoted argv, treating
/// backslashes as path characters and rejecting an empty program.
pub fn split_spawn_program(program: &str) -> Result<(EnvPairs, Vec<String>)> {
    let mut tokens = tokenize(program).into_iter().peekable();
    let mut env: Vec<(String, String)> = Vec::new();
    // Translate Unix env prefixes for the host: an empty override removes a variable, including
    // CLAUDE_CONFIG_DIR for the default account.
    if tokens.peek().map(String::as_str) == Some("env") {
        tokens.next();
        while let Some(tok) = tokens.peek() {
            if tok == "-u" {
                tokens.next();
                if let Some(name) = tokens.next() {
                    env.push((name, String::new()));
                }
            } else if tok.starts_with('-') {
                tokens.next();
            } else {
                break;
            }
        }
    }
    let mut argv: Vec<String> = Vec::new();
    for tok in tokens {
        if argv.is_empty()
            && let Some((key, value)) = tok.split_once('=')
            && is_env_key(key)
        {
            env.push((key.to_string(), value.to_string()));
            continue;
        }
        argv.push(tok);
    }
    if argv.is_empty() {
        return Err(Error::Agent(format!(
            "agent command {program:?} has no program to run"
        )));
    }
    Ok((env, argv))
}

/// A shell-ish environment-assignment key: `[A-Za-z_][A-Za-z0-9_]*`.
fn is_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whitespace-split honoring single/double quotes (quotes group and are stripped; backslash is
/// a plain character - these are Windows paths, not shell escapes).
fn tokenize(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                c => {
                    cur.push(c);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        tokens.push(cur);
    }
    tokens
}

/// The full argument vector for `repomon-agent-host.exe`, per the PROTOCOL.md §1 spawn
/// contract: `--session S --window W --cwd DIR --owner TOK [--env K=V]... -- PROGRAM ARGS...`.
/// `--cols`/`--rows` are omitted - the host defaults to 220×50 (tmux parity).
pub fn host_spawn_args(
    session: &str,
    window: &str,
    cwd: &str,
    owner: &str,
    env: &[(String, String)],
    argv: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--session".into(),
        session.into(),
        "--window".into(),
        window.into(),
        "--cwd".into(),
        cwd.into(),
        "--owner".into(),
        owner.into(),
    ];
    for (k, v) in env {
        args.push("--env".into());
        args.push(format!("{k}={v}"));
    }
    args.push("--".into());
    args.extend(argv.iter().cloned());
    args
}

/// `session:window` - same shape as the tmux target so clients treat both opaquely.
pub fn target_of(session: &str, window: &str) -> String {
    format!("{session}:{window}")
}

/// `session:=window` - the exact-match form (tmux parity; the `=` is inert here but keeps the
/// format identical across backends).
pub fn exact_target_of(session: &str, window: &str) -> String {
    format!("{session}:={window}")
}

/// Recover the window name from a target produced by [`target_of`]/[`exact_target_of`]; a
/// bare window name passes through unchanged.
pub fn window_from_target(session: &str, target: &str) -> String {
    let rest = target
        .strip_prefix(&format!("{session}:"))
        .unwrap_or(target);
    rest.strip_prefix('=').unwrap_or(rest).to_string()
}

/// How a registry-scan connect attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectOutcome {
    /// Pipe connected (hello may or may not have succeeded).
    Connected,
    /// Pipe absent: not found / connection refused - the host is gone.
    Absent,
    /// Pipe exists but every instance was momentarily busy.
    Busy,
}

/// What the scanner does with one registry entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanAction {
    /// Live host owned by us and verified this pass: adopt (list it, drive it).
    Adopt,
    /// Could not be verified this pass, but it was verified before and its pipe still exists:
    /// keep listing it from what it last said.
    Carry,
    /// Leave it alone and do not list it (foreign owner, or never verified and not answering).
    Skip,
    /// Stale registry entry: delete the JSON file (PROTOCOL.md §8).
    Gc,
}

/// Decides what one scan pass does with a registry entry.
///
/// Only a pipe that is definitely gone removes a window. A pipe that exists but is busy, or a
/// `hello` that failed, timed out or made no sense, says nothing about whether the host is
/// alive: on a starved machine that is simply what a healthy host looks like. Treating it as
/// "not there this pass" made agents vanish from the fleet whenever the CPU was saturated, so a
/// host that was verified before is carried forward instead. A host never verified (the first
/// scan after a daemon start) has nothing to carry and stays skipped until it answers.
pub fn scan_action(
    connect: ConnectOutcome,
    hello_owner: Option<&str>,
    me: &str,
    previously_verified: bool,
) -> ScanAction {
    let unverified = if previously_verified {
        ScanAction::Carry
    } else {
        ScanAction::Skip
    };
    match connect {
        ConnectOutcome::Absent => ScanAction::Gc,
        ConnectOutcome::Busy => unverified,
        ConnectOutcome::Connected => match hello_owner {
            Some(owner) if owner == me => ScanAction::Adopt,
            // It answered, and it is someone else's: back off (PROTOCOL.md §6).
            Some(_) => ScanAction::Skip,
            None => unverified,
        },
    }
}

/// Applies a scan decision to the remembered set and returns what the scan lists for `window`.
///
/// `known` holds the last verified answer per window. `fresh` is this pass's verified answer and
/// is only consulted for [`ScanAction::Adopt`].
pub fn resolve_scan_entry<T: Clone>(
    known: &mut std::collections::HashMap<String, T>,
    window: &str,
    action: ScanAction,
    fresh: Option<T>,
) -> Option<T> {
    match action {
        ScanAction::Adopt => {
            let fresh = fresh?;
            known.insert(window.to_string(), fresh.clone());
            Some(fresh)
        }
        ScanAction::Carry => known.get(window).cloned(),
        ScanAction::Skip | ScanAction::Gc => {
            known.remove(window);
            None
        }
    }
}

/// Forgets remembered windows whose registry file is gone: a host removes its own file when it
/// exits, so there is nothing left to carry.
///
/// Only windows in `known_before`, the set remembered when the scan listed the directory, are
/// candidates. A window remembered while the scan was running (a host spawned in the meantime,
/// whose file the listing may have missed) is not this scan's to forget.
pub fn forget_unregistered<T>(
    known: &mut std::collections::HashMap<String, T>,
    known_before: &std::collections::HashSet<String>,
    registered: &std::collections::HashSet<String>,
) {
    known.retain(|window, _| registered.contains(window) || !known_before.contains(window));
}

/// A host did not answer within its deadline. The request may or may not have been carried out,
/// so this is never "the window is absent" and must never be retried blindly.
pub fn host_timeout(window: &str, limit: std::time::Duration) -> Error {
    Error::Timeout(format!(
        "host for window {window} did not answer within {}s",
        limit.as_secs()
    ))
}

/// Whether `e` is a deadline that passed, from a host or from any bounded helper process.
pub fn is_host_timeout(e: &Error) -> bool {
    matches!(e, Error::Timeout(_))
}

/// Shares one in-flight computation among concurrent callers, and serves the previous result
/// while a new one is being computed.
///
/// The registry scan connects to every host. Several daemon loops ask for it at once, and when
/// each ran its own scan they raced for every host's pipe instances and multiplied the load at
/// exactly the moment the machine was slowest. Here one caller scans; the rest take the last
/// completed result rather than queueing behind a slow scan, unless that result was explicitly
/// invalidated, in which case they wait for a scan that started afterwards.
pub struct ScanGate<T> {
    state: std::sync::Mutex<GateState<T>>,
    finished: std::sync::Condvar,
}

struct GateState<T> {
    last: Option<(std::time::Instant, T)>,
    /// Bumped by `invalidate`. A computation only publishes its result if this did not move
    /// while it ran.
    epoch: u64,
    running: bool,
}

impl<T: Clone> Default for ScanGate<T> {
    fn default() -> Self {
        Self {
            state: std::sync::Mutex::new(GateState {
                last: None,
                epoch: 0,
                running: false,
            }),
            finished: std::sync::Condvar::new(),
        }
    }
}

impl<T: Clone> ScanGate<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, GateState<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drops the remembered result. No caller is served anything computed before this call.
    pub fn invalidate(&self) {
        let mut state = self.lock();
        state.last = None;
        state.epoch += 1;
    }

    /// The result, computed by this caller or shared from another.
    pub fn get(&self, ttl: std::time::Duration, compute: impl FnOnce() -> T) -> T {
        let epoch = {
            let mut state = self.lock();
            loop {
                // Fresh, or stale while someone is already refreshing it.
                if let Some((at, value)) = &state.last
                    && (at.elapsed() < ttl || state.running)
                {
                    return value.clone();
                }
                if !state.running {
                    break;
                }
                state = self.finished.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.running = true;
            state.epoch
        };
        // Clears `running` and wakes waiters even if `compute` panics.
        let mut flight = Flight {
            gate: self,
            epoch,
            result: None,
        };
        let value = compute();
        flight.result = Some(value.clone());
        value
    }
}

struct Flight<'a, T: Clone> {
    gate: &'a ScanGate<T>,
    epoch: u64,
    result: Option<T>,
}

impl<T: Clone> Drop for Flight<'_, T> {
    fn drop(&mut self) {
        let mut state = self.gate.lock();
        state.running = false;
        if let Some(value) = self.result.take()
            && state.epoch == self.epoch
        {
            state.last = Some((std::time::Instant::now(), value));
        }
        drop(state);
        self.gate.finished.notify_all();
    }
}

/// Runs the calling process one priority class above the agents it supervises. Windows only;
/// elsewhere this does nothing. See `repomon_host::priority` for why and for what children get.
pub fn raise_supervisor_priority() {
    #[cfg(windows)]
    if let Err(error) = repomon_host::priority::raise_above_normal() {
        tracing::warn!(%error, "could not raise the process priority class");
    }
}

/// Pick the user's interactive shell for plain terminals (`terminal.open`): PowerShell 7
/// (`pwsh`) when installed, else `%COMSPEC%`, else `cmd.exe`.
pub fn user_shell_from(pwsh: Option<std::path::PathBuf>, comspec: Option<String>) -> String {
    if let Some(p) = pwsh {
        return p.to_string_lossy().into_owned();
    }
    comspec
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "cmd.exe".to_string())
}

/// Returns the raw byte-proxy command a client runs in a real terminal to attach to the window.
pub fn attach_command_for(window: &str) -> AttachCommand {
    AttachCommand {
        program: "repomon".to_string(),
        args: vec!["attach-host".to_string(), window.to_string()],
    }
}

/// Whether a host's `program` is the Claude Code CLI, for the liveness probe's per-cwd claude
/// count: basename, extension stripped (`claude`, `claude.cmd`, `C:\…\claude.exe` all match),
/// case-insensitive (Windows filenames).
#[cfg(windows)]
pub use host_backend::WindowsBackend;

/// Resolves the agent host from an explicit override, bundled sibling directories, then PATH.
pub fn resolve_agent_host_from(
    env_override: Option<&str>,
    sibling_dirs: &[std::path::PathBuf],
    path_var: Option<&std::ffi::OsStr>,
) -> Option<(std::path::PathBuf, crate::model::AgentHostSource)> {
    if let Some(val) = env_override {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some((
                std::path::PathBuf::from(trimmed),
                crate::model::AgentHostSource::Path,
            ));
        }
    }
    for dir in sibling_dirs {
        let cand = dir.join("repomon-agent-host.exe");
        if cand.is_file() {
            return Some((cand, crate::model::AgentHostSource::Bundled));
        }
    }
    let on_path = match path_var {
        Some(p) => crate::exec::find_in(p, "repomon-agent-host"),
        None => crate::exec::find_in_path("repomon-agent-host"),
    };
    on_path.map(|p| (p, crate::model::AgentHostSource::Path))
}

/// The real `system.doctor` probe for the agent host: gathers the actual env var, executable-
/// relative candidate directories, and `PATH`, then applies [`resolve_agent_host_from`]. No
/// version is reported - the host protocol (PROTOCOL.md) has no `--version` query.
pub fn agent_host_doctor() -> crate::model::AgentHostDoctorInfo {
    let env_override = std::env::var("REPOMON_HOST_BIN").ok();
    let mut sibling_dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        sibling_dirs.push(dir.to_path_buf());
        if let Some(parent) = dir.parent() {
            sibling_dirs.push(parent.to_path_buf());
        }
    }
    if let Some(dir) = crate::service::repomond_path().parent() {
        sibling_dirs.push(dir.to_path_buf());
    }
    match resolve_agent_host_from(
        env_override.as_deref(),
        &sibling_dirs,
        std::env::var_os("PATH").as_deref(),
    ) {
        Some((path, source)) => crate::model::AgentHostDoctorInfo {
            available: true,
            version: None,
            path: Some(path.to_string_lossy().into_owned()),
            source,
        },
        None => crate::model::AgentHostDoctorInfo {
            available: false,
            version: None,
            path: None,
            source: crate::model::AgentHostSource::Missing,
        },
    }
}

#[cfg(windows)]
mod host_backend {
    use std::collections::HashMap;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use base64::Engine as _;
    use repomon_host::codec::{FrameDecoder, encode_frame};
    use repomon_host::protocol::{HelloInfo, Op, Request, StreamFrame};
    use repomon_host::registry::{self, RegistryEntry};

    use super::super::backend::{
        AttachCommand, ByteStream, ByteStreamEvent, CaptureOpts, Cursor, OwnerState, ScrollEvent,
        SessionBackend, SpawnSpec, WindowActivity,
    };
    use super::super::tmux::TmuxRuntime;
    use super::{
        ConnectOutcome, ScanAction, ScanGate, WINDOWS_BACKGROUND_PROCESS_FLAGS, attach_command_for,
        exact_target_of, forget_unregistered, host_spawn_args, host_timeout, is_host_timeout,
        is_supported_agent_program, resolve_scan_entry, scan_action, split_spawn_program,
        target_of, user_shell_from, window_from_target,
    };
    use crate::error::{Error, Result};
    use crate::model::LaneId;

    /// How long a spawn waits for the fresh host's pipe to answer `hello`. The host creates its
    /// ConPTY and starts the agent before it listens, which takes far longer than usual when the
    /// machine is saturated; giving up early reported a failed spawn for an agent that then came
    /// up anyway.
    const SPAWN_HELLO_TIMEOUT: Duration = Duration::from_secs(30);
    /// Busy-retry ceiling for ordinary control connects. Busy means the host is alive and slow
    /// to listen again, so waiting is right; the ceiling only bounds a host that never returns.
    const BUSY_CEILING: Duration = Duration::from_secs(5);
    /// Busy-retry ceiling for registry scans, which touch every host per call. It can stay
    /// short: a host that is still busy when it runs out is carried forward from its last
    /// verified answer rather than dropped, so a longer wait would buy nothing and one stuck
    /// host would stall the scan for everyone.
    const SCAN_BUSY_CEILING: Duration = Duration::from_millis(500);
    /// How long a control request (capture, send, resize, ...) may take before the host is
    /// treated as not answering. Generous for a starved machine, yet finite, so a stuck host
    /// cannot pin a daemon thread and its window's slot for good. Matches the tmux side.
    const CONTROL_DEADLINE: Duration = Duration::from_secs(10);
    /// Deadline for a scan's `hello`. Shorter than [`CONTROL_DEADLINE`] for the same reason the
    /// busy ceiling is short: a miss costs nothing, because the host is carried forward.
    const SCAN_HELLO_DEADLINE: Duration = Duration::from_secs(2);

    static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);
    static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(0);

    /// The result of trying to reach a host's pipe once (with busy retry).
    enum Connect {
        Ok(File),
        /// `ERROR_FILE_NOT_FOUND`: no live pipe - the host is gone.
        Absent,
        /// The pipe exists but couldn't be opened right now (all instances busy, or an
        /// unexpected open error). Alive as far as we know - never GC'd.
        Busy,
    }

    /// Open `\\.\pipe\…` as a synchronous byte-mode duplex file, retrying `ERROR_PIPE_BUSY`
    /// briefly (the host pre-creates a spare instance, so busy is a tiny race window).
    fn connect_pipe(name: &str, busy_ceiling: Duration) -> Connect {
        const ERROR_PIPE_BUSY: i32 = 231;
        let mut delay = Duration::from_millis(10);
        let mut waited = Duration::ZERO;
        loop {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(name)
            {
                Ok(f) => return Connect::Ok(f),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Connect::Absent,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && waited < busy_ceiling => {
                    std::thread::sleep(delay);
                    waited += delay;
                    delay = (delay * 2).min(Duration::from_millis(100));
                }
                Err(_) => return Connect::Busy,
            }
        }
    }

    fn write_request(f: &mut File, id: u64, op: Op) -> Result<()> {
        let payload = serde_json::to_vec(&Request { id, op })
            .map_err(|e| Error::Agent(format!("encode host request: {e}")))?;
        f.write_all(&encode_frame(&payload)).map_err(Error::Io)?;
        Ok(())
    }

    /// Read frames until one arrives; `Ok(None)` on EOF.
    fn read_frame(f: &mut File, dec: &mut FrameDecoder) -> Result<Option<Vec<u8>>> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            match dec.next_frame() {
                Ok(Some(p)) => return Ok(Some(p)),
                Ok(None) => {}
                Err(e) => return Err(Error::Agent(format!("host frame: {e}"))),
            }
            let n = f.read(&mut buf).map_err(Error::Io)?;
            if n == 0 {
                return Ok(None);
            }
            dec.extend(&buf[..n]);
        }
    }

    /// One request/response exchange on an open control connection: returns the `ok` body.
    fn roundtrip(f: &mut File, dec: &mut FrameDecoder, op: Op) -> Result<serde_json::Value> {
        let id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        write_request(f, id, op)?;
        // EOF here is a transport-level death (the host only closes on kill or a corrupt
        // frame), surfaced as `Error::Io` so the pooled-request path can classify it as a
        // reconnect-and-retry rather than a host-answered failure.
        let payload = read_frame(f, dec)?.ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "host closed the pipe mid-request",
            ))
        })?;
        let v: serde_json::Value = serde_json::from_slice(&payload)
            .map_err(|e| Error::Agent(format!("host response: {e}")))?;
        if let Some(err) = v.get("err").and_then(|e| e.as_str()) {
            return Err(Error::Agent(format!("host: {err}")));
        }
        Ok(v.get("ok").cloned().unwrap_or(serde_json::Value::Null))
    }

    /// [`roundtrip`] that gives up at `limit`.
    ///
    /// A synchronous pipe read has no timeout of its own, so the deadline cancels the pending
    /// I/O from a watchdog thread. The result is [`host_timeout`], deliberately not an
    /// `Error::Io`: the host may have received the request and may still carry it out, so the
    /// caller must drop the connection (its framing is now unknown) and must not send the
    /// request again. Only the pooled-request retry acts on `Error::Io`.
    fn roundtrip_within(
        f: &mut File,
        dec: &mut FrameDecoder,
        op: Op,
        limit: Duration,
        window: &str,
    ) -> Result<serde_json::Value> {
        // `f` is borrowed for this whole call, so its handle outlives the armed deadline.
        let deadline = io_deadline::Deadline::arm(f, limit);
        let result = roundtrip(f, dec, op);
        let fired = deadline.disarm();
        match result {
            Err(Error::Io(_)) if fired => Err(host_timeout(window, limit)),
            other => other,
        }
    }

    /// Deadlines for synchronous pipe I/O: one shared watchdog thread that cancels the pending
    /// operation on a handle once its time is up.
    mod io_deadline {
        use std::collections::HashMap;
        use std::fs::File;
        use std::os::windows::io::AsRawHandle;
        use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
        use std::time::{Duration, Instant};

        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::IO::CancelIoEx;

        /// A cancel only reaches I/O that is already pending. The owner may be between its write
        /// and its read when the deadline passes, so once fired the watchdog keeps cancelling at
        /// this interval until the owner disarms.
        const RECANCEL_EVERY: Duration = Duration::from_millis(50);

        struct Armed {
            due: Instant,
            /// The pipe handle, as an integer so the registry is `Send`.
            handle: usize,
            fired: bool,
        }

        #[derive(Default)]
        struct Registry {
            next_id: u64,
            armed: HashMap<u64, Armed>,
        }

        struct Shared {
            registry: Mutex<Registry>,
            changed: Condvar,
        }

        impl Shared {
            fn lock(&self) -> MutexGuard<'_, Registry> {
                self.registry.lock().unwrap_or_else(|e| e.into_inner())
            }
        }

        fn shared() -> &'static Shared {
            static SHARED: OnceLock<&'static Shared> = OnceLock::new();
            SHARED.get_or_init(|| {
                let shared: &'static Shared = Box::leak(Box::new(Shared {
                    registry: Mutex::new(Registry::default()),
                    changed: Condvar::new(),
                }));
                // If the thread cannot be created nothing is ever cancelled, which is the
                // unbounded wait this module replaces: degraded, not broken.
                let _ = std::thread::Builder::new()
                    .name("repomon-host-io-deadline".into())
                    .spawn(move || watch(shared));
                shared
            })
        }

        fn watch(shared: &'static Shared) {
            let mut registry = shared.lock();
            loop {
                let now = Instant::now();
                let mut next: Option<Instant> = None;
                for armed in registry.armed.values_mut() {
                    if armed.due <= now {
                        // Cancelled while holding the registry lock. `Deadline::take` needs the
                        // same lock to disarm, so a handle that has been disarmed (and may since
                        // have been closed) is never passed to `CancelIoEx`.
                        //
                        // SAFETY: the handle is open for as long as its entry is armed (the
                        // contract of `Deadline::arm`). Cancelling when nothing is pending is a
                        // harmless failure.
                        unsafe { CancelIoEx(armed.handle as HANDLE, std::ptr::null()) };
                        armed.fired = true;
                        armed.due = now + RECANCEL_EVERY;
                    }
                    next = Some(next.map_or(armed.due, |soonest| soonest.min(armed.due)));
                }
                registry = match next {
                    Some(due) => {
                        let wait = due.saturating_duration_since(Instant::now());
                        shared
                            .changed
                            .wait_timeout(registry, wait)
                            .unwrap_or_else(|e| e.into_inner())
                            .0
                    }
                    None => shared
                        .changed
                        .wait(registry)
                        .unwrap_or_else(|e| e.into_inner()),
                };
            }
        }

        /// An armed deadline on one handle. Dropping it disarms.
        pub(super) struct Deadline {
            id: u64,
        }

        impl Deadline {
            /// Arms a deadline `limit` from now on `file`'s handle.
            ///
            /// The caller must keep `file` open until the returned value is disarmed or dropped.
            /// Every caller arms and disarms inside one function that borrows the file for its
            /// whole body.
            pub(super) fn arm(file: &File, limit: Duration) -> Deadline {
                let shared = shared();
                let mut registry = shared.lock();
                let id = registry.next_id;
                registry.next_id += 1;
                registry.armed.insert(
                    id,
                    Armed {
                        due: Instant::now() + limit,
                        handle: file.as_raw_handle() as usize,
                        fired: false,
                    },
                );
                drop(registry);
                shared.changed.notify_one();
                Deadline { id }
            }

            /// Disarms, reporting whether the deadline passed while armed.
            pub(super) fn disarm(self) -> bool {
                self.take()
            }

            fn take(&self) -> bool {
                shared()
                    .lock()
                    .armed
                    .remove(&self.id)
                    .is_some_and(|armed| armed.fired)
            }
        }

        impl Drop for Deadline {
            fn drop(&mut self) {
                self.take();
            }
        }
    }

    /// One live, adopted host as a registry scan sees it.
    #[derive(Clone)]
    struct LiveHost {
        hello: HelloInfo,
        /// Whether `hello` was read on this pass. When false the host is carried forward from
        /// its last verified answer, so everything in `hello` that changes over time is stale.
        verified: bool,
    }

    /// A pooled control connection to one window's host: the open pipe plus its frame
    /// decoder (responses are exactly one frame, but the decoder travels with the connection
    /// so a torn read can never bleed into a later request).
    struct ControlConn {
        file: File,
        dec: FrameDecoder,
    }

    /// A running byte-stream reader for one window.
    struct ActiveStream {
        id: u64,
        stop: Arc<AtomicBool>,
        thread: std::thread::JoinHandle<()>,
    }

    /// Ask a possibly-blocked synchronous reader thread to stop: set its flag, then cancel its
    /// in-flight pipe read until the thread finishes (a missed cancel while it processes a
    /// frame just means the next blocking read gets cancelled on the following attempt).
    fn stop_stream(s: ActiveStream) {
        s.stop.store(true, Ordering::Relaxed);
        std::thread::spawn(move || {
            for _ in 0..40 {
                if s.thread.is_finished() {
                    return;
                }
                unsafe {
                    windows_sys::Win32::System::IO::CancelSynchronousIo(
                        s.thread.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }

    /// The last verified `hello` per window, kept so a host that cannot be verified on one pass
    /// (busy pipe, slow or failed `hello`) is still listed. See [`scan_action`].
    type KnownHosts = Arc<Mutex<HashMap<String, HelloInfo>>>;

    /// One pooled control connection slot per window. The outer lock guards the map, the inner
    /// one serializes requests to a single window without blocking the others.
    type ControlPool = Arc<Mutex<HashMap<String, Arc<Mutex<Option<ControlConn>>>>>>;

    /// The Windows [`SessionBackend`]: drives per-window `repomon-agent-host.exe` processes
    /// over their control pipes. Cheap to construct; all state is on disk (registry) or in the
    /// hosts themselves, so a new daemon re-adopts everything by scanning.
    pub struct WindowsBackend {
        session: String,
        /// This daemon's owner identity (its db path): stamped on every spawned host
        /// (`--owner`) and compared against `hello.owner` before adopting (PROTOCOL.md §6).
        owner: String,
        /// repomon's data dir; the host registry lives at `<data_dir>\hosts\<session>\`.
        data_dir: PathBuf,
        /// Live byte-stream readers, one per window at most (trait contract).
        streams: Arc<Mutex<HashMap<String, ActiveStream>>>,
        /// Reuse a brief registry snapshot so one overlay’s callers do not each reconnect to every
        /// host, and let concurrent callers share one scan.
        scan_gate: Arc<ScanGate<Vec<LiveHost>>>,
        /// What each host last said about itself, for carrying an unverifiable host forward.
        known: KnownHosts,
        /// Pooled control connections, one slot per window. Requests to one window serialize
        /// on the slot (roundtrips are sub-ms on a local pipe); different windows don't block
        /// each other.
        control: ControlPool,
    }

    /// How long a cached registry scan stays valid. Long enough to collapse the calls within
    /// one overlay pass / fleet refresh into a single real scan; short enough that a host
    /// dying externally is noticed within half a tick. Spawn/kill paths invalidate explicitly.
    const SCAN_CACHE_TTL: Duration = Duration::from_millis(400);

    impl WindowsBackend {
        pub fn new(
            session: impl Into<String>,
            owner: impl Into<String>,
            data_dir: impl Into<PathBuf>,
        ) -> Self {
            Self {
                session: session.into(),
                owner: owner.into(),
                data_dir: data_dir.into(),
                streams: Arc::new(Mutex::new(HashMap::new())),
                scan_gate: Arc::new(ScanGate::default()),
                known: Arc::new(Mutex::new(HashMap::new())),
                control: Arc::new(Mutex::new(HashMap::new())),
            }
        }

        fn known(&self) -> std::sync::MutexGuard<'_, HashMap<String, HelloInfo>> {
            self.known.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// The pooled control slot for `window`, created on first use.
        fn slot(&self, window: &str) -> Arc<Mutex<Option<ControlConn>>> {
            let mut pool = self.control.lock().unwrap_or_else(|e| e.into_inner());
            pool.entry(window.to_string()).or_default().clone()
        }

        fn forget_slot(&self, window: &str) {
            self.control
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(window);
        }

        /// Drop the cached scan so the next `scan()` re-reads reality. Called whenever this
        /// daemon changes the set of hosts (spawn/kill) - external changes are covered by the
        /// TTL.
        fn invalidate_scan(&self) {
            self.scan_gate.invalidate();
        }

        fn hosts_dir(&self) -> PathBuf {
            self.data_dir.join("hosts").join(&self.session)
        }

        fn pipe_name(&self, window: &str) -> String {
            registry::pipe_name(&self.session, window)
        }

        /// Locate `repomon-agent-host.exe`: env override, beside the current executable, one
        /// directory up (`target\debug\deps\…` test binaries), then `PATH`.
        fn host_binary() -> Option<PathBuf> {
            if let Ok(p) = std::env::var("REPOMON_HOST_BIN")
                && !p.is_empty()
            {
                return Some(PathBuf::from(p));
            }
            const NAME: &str = "repomon-agent-host.exe";
            if let Ok(exe) = std::env::current_exe()
                && let Some(dir) = exe.parent()
            {
                let beside = dir.join(NAME);
                if beside.exists() {
                    return Some(beside);
                }
                if let Some(parent) = dir.parent() {
                    let above = parent.join(NAME);
                    if above.exists() {
                        return Some(above);
                    }
                }
            }
            crate::exec::find_in_path("repomon-agent-host")
        }

        /// Reuse the control connection and reconnect once on transport failure; never retry a
        /// host-answered error because its operation has already executed, and never retry a
        /// timeout because its operation may have.
        fn request(&self, window: &str, op: Op) -> Result<serde_json::Value> {
            self.request_within(window, op, CONTROL_DEADLINE)
        }

        /// [`request`](Self::request) with an explicit deadline for each exchange.
        fn request_within(
            &self,
            window: &str,
            op: Op,
            limit: Duration,
        ) -> Result<serde_json::Value> {
            let slot = self.slot(window);
            let mut conn = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = conn.as_mut() {
                match roundtrip_within(&mut c.file, &mut c.dec, op.clone(), limit, window) {
                    Ok(v) => return Ok(v),
                    // The pooled connection was dead before the host saw anything usable.
                    Err(Error::Io(_)) => *conn = None,
                    // Host-answered errors and timeouts: the connection is finished either way,
                    // and the request is not sent again.
                    Err(e) => {
                        *conn = None;
                        return Err(e);
                    }
                }
            }
            match connect_pipe(&self.pipe_name(window), BUSY_CEILING) {
                Connect::Ok(file) => {
                    let mut c = ControlConn {
                        file,
                        dec: FrameDecoder::new(),
                    };
                    let v = roundtrip_within(&mut c.file, &mut c.dec, op, limit, window)?;
                    *conn = Some(c);
                    Ok(v)
                }
                Connect::Absent => Err(absent(window)),
                Connect::Busy => Err(Error::Agent(format!(
                    "host pipe for window {window} is busy"
                ))),
            }
        }

        /// Like [`request`], but a vanished window is benign (`Ok(None)`) - the analogue of
        /// the tmux impl's `run_allow_absent`.
        fn request_allow_absent(&self, window: &str, op: Op) -> Result<Option<serde_json::Value>> {
            match self.request(window, op) {
                Ok(v) => Ok(Some(v)),
                Err(e) if is_absent(&e) => Ok(None),
                Err(e) => Err(e),
            }
        }

        /// Return owned live hosts and remove disconnected registry entries. Concurrent callers
        /// share one scan, and a caller arriving while a scan runs is served the previous result.
        fn scan(&self) -> Vec<LiveHost> {
            self.scan_gate.get(SCAN_CACHE_TTL, || self.scan_fresh())
        }

        /// Every window name that is taken: the listed windows plus every name with a registry
        /// file. A registry file that survives a scan belongs to a host whose pipe exists, even
        /// when that host could not be verified (busy, or not yet seen by this daemon), so its
        /// name must not be handed out again.
        pub fn occupied_windows(&self) -> Vec<String> {
            let mut names: Vec<String> = self.scan().into_iter().map(|h| h.hello.window).collect();
            names.extend(self.registered_windows());
            names.sort();
            names.dedup();
            names
        }

        /// Window names with a registry file in this session, whether or not their host answers.
        fn registered_windows(&self) -> Vec<String> {
            let Ok(entries) = std::fs::read_dir(self.hosts_dir()) else {
                return Vec::new();
            };
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
                .filter_map(|path| path.file_stem()?.to_str().map(str::to_string))
                .collect()
        }

        /// Ask one registered host who it is.
        ///
        /// The pooled control connection is preferred: it needs no new pipe instance, so a
        /// routine scan no longer competes for the host's spare listeners. A fresh connection is
        /// made only when there is none, and is then kept in the pool.
        fn probe(&self, reg: &RegistryEntry) -> (ConnectOutcome, Option<HelloInfo>) {
            let hello_of = |ok: serde_json::Value| serde_json::from_value::<HelloInfo>(ok).ok();
            if reg.pipe != self.pipe_name(&reg.window) {
                // Not a pipe the pool could reach by window name: probe it on its own.
                return match connect_pipe(&reg.pipe, SCAN_BUSY_CEILING) {
                    Connect::Ok(mut f) => {
                        let hello = roundtrip_within(
                            &mut f,
                            &mut FrameDecoder::new(),
                            Op::Hello,
                            SCAN_HELLO_DEADLINE,
                            &reg.window,
                        )
                        .ok()
                        .and_then(hello_of);
                        (ConnectOutcome::Connected, hello)
                    }
                    Connect::Absent => (ConnectOutcome::Absent, None),
                    Connect::Busy => (ConnectOutcome::Busy, None),
                };
            }
            let slot = self.slot(&reg.window);
            let mut conn = match slot.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                // A request is in flight on this window. Do not queue behind it: nothing was
                // learned this pass.
                Err(std::sync::TryLockError::WouldBlock) => return (ConnectOutcome::Busy, None),
            };
            if let Some(c) = conn.as_mut() {
                match roundtrip_within(
                    &mut c.file,
                    &mut c.dec,
                    Op::Hello,
                    SCAN_HELLO_DEADLINE,
                    &reg.window,
                ) {
                    Ok(ok) => return (ConnectOutcome::Connected, hello_of(ok)),
                    Err(e) => {
                        *conn = None;
                        if is_host_timeout(&e) {
                            // The pipe is there and the host is slow: alive, unverified.
                            return (ConnectOutcome::Connected, None);
                        }
                        // The connection died. Only a fresh connect can tell a host that is
                        // gone from one that merely dropped this connection.
                    }
                }
            }
            match connect_pipe(&reg.pipe, SCAN_BUSY_CEILING) {
                Connect::Ok(file) => {
                    let mut c = ControlConn {
                        file,
                        dec: FrameDecoder::new(),
                    };
                    match roundtrip_within(
                        &mut c.file,
                        &mut c.dec,
                        Op::Hello,
                        SCAN_HELLO_DEADLINE,
                        &reg.window,
                    ) {
                        Ok(ok) => {
                            *conn = Some(c);
                            (ConnectOutcome::Connected, hello_of(ok))
                        }
                        Err(_) => (ConnectOutcome::Connected, None),
                    }
                }
                Connect::Absent => (ConnectOutcome::Absent, None),
                Connect::Busy => (ConnectOutcome::Busy, None),
            }
        }

        fn scan_fresh(&self) -> Vec<LiveHost> {
            let dir = self.hosts_dir();
            let known_before: std::collections::HashSet<String> =
                self.known().keys().cloned().collect();
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // No registry directory, so no hosts.
                    forget_unregistered(
                        &mut self.known(),
                        &known_before,
                        &std::collections::HashSet::new(),
                    );
                    return Vec::new();
                }
                // The directory could not be read this once. That says nothing about the hosts.
                Err(_) => {
                    let mut live: Vec<LiveHost> = self
                        .known()
                        .values()
                        .cloned()
                        .map(|hello| LiveHost {
                            hello,
                            verified: false,
                        })
                        .collect();
                    live.sort_by_key(|a| a.hello.started_at);
                    return live;
                }
            };
            let mut live = Vec::new();
            let mut registered = std::collections::HashSet::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let parsed = std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<RegistryEntry>(&bytes).ok());
                let Some(reg) = parsed else {
                    // Unreadable right now (a scanner holding the file) or not ours to judge. If
                    // the file is named for a window we have verified, keep listing that window.
                    let carried = path.file_stem().and_then(|s| s.to_str()).and_then(|stem| {
                        Some((stem.to_string(), self.known().get(stem).cloned()?))
                    });
                    if let Some((window, hello)) = carried {
                        registered.insert(window);
                        live.push(LiveHost {
                            hello,
                            verified: false,
                        });
                    }
                    continue;
                };
                if reg.session != self.session {
                    continue;
                }
                registered.insert(reg.window.clone());
                let (outcome, hello) = self.probe(&reg);
                // Decide and record under one lock. A host that `spawn_host` verified while this
                // probe was running must count as verified here, not be dropped as unknown.
                let (action, listed) = {
                    let mut known = self.known();
                    let owner = hello.as_ref().map(|h| h.owner.as_str());
                    let action =
                        scan_action(outcome, owner, &self.owner, known.contains_key(&reg.window));
                    (
                        action,
                        resolve_scan_entry(&mut known, &reg.window, action, hello),
                    )
                };
                if action == ScanAction::Gc {
                    let _ = std::fs::remove_file(&path);
                    self.forget_slot(&reg.window);
                }
                if let Some(hello) = listed {
                    live.push(LiveHost {
                        hello,
                        verified: action == ScanAction::Adopt,
                    });
                }
            }
            forget_unregistered(&mut self.known(), &known_before, &registered);
            live.sort_by_key(|a| a.hello.started_at);
            live
        }

        /// Spawn a detached host per the PROTOCOL.md §1 contract and wait for its pipe to
        /// answer `hello` (the registry entry is written once the pipe is connectable).
        fn spawn_host(
            &self,
            window: &str,
            cwd: &Path,
            env: &[(String, String)],
            argv: &[String],
        ) -> Result<()> {
            let host = Self::host_binary().ok_or_else(|| {
                Error::Agent("repomon-agent-host.exe not found (beside repomond or on PATH)".into())
            })?;
            let pipe = self.pipe_name(window);
            self.wait_until_free(window, &pipe)?;
            let args = host_spawn_args(
                &self.session,
                window,
                &cwd.to_string_lossy(),
                &self.owner,
                env,
                argv,
            );
            let mut child = std::process::Command::new(&host)
                .args(&args)
                .env("REPOMON_DATA_DIR", &self.data_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(WINDOWS_BACKGROUND_PROCESS_FLAGS)
                .spawn()
                .map_err(Error::Io)?;
            let deadline = Instant::now() + SPAWN_HELLO_TIMEOUT;
            loop {
                if let Connect::Ok(file) = connect_pipe(&pipe, SCAN_BUSY_CEILING) {
                    let mut conn = ControlConn {
                        file,
                        dec: FrameDecoder::new(),
                    };
                    if let Ok(ok) = roundtrip_within(
                        &mut conn.file,
                        &mut conn.dec,
                        Op::Hello,
                        SCAN_HELLO_DEADLINE,
                        window,
                    ) {
                        self.remember_spawned(window, ok, conn);
                        self.invalidate_scan();
                        return Ok(());
                    }
                }
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(Error::Agent(format!(
                        "repomon-agent-host for window {window} exited at startup ({status})"
                    )));
                }
                if Instant::now() >= deadline {
                    // The caller is about to be told this spawn failed. A host left running
                    // would come up later as an agent nobody tracks, already holding its task,
                    // and a retry would put a second agent on the same work. Stop it: ending the
                    // host closes its ConPTY, which ends the agent. Its registry file, if it got
                    // as far as writing one, is collected by the next scan once the pipe is gone.
                    let _ = child.kill();
                    let _ = child.wait();
                    self.known().remove(window);
                    self.forget_slot(window);
                    self.invalidate_scan();
                    return Err(Error::Agent(format!(
                        "repomon-agent-host for window {window} did not come up in {}s and was stopped",
                        SPAWN_HELLO_TIMEOUT.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// Refuse to start a host on a name that already has one.
        ///
        /// A second host for the same window cannot create the pipe and exits, but only after it
        /// has started its agent, and the `hello` that then answers comes from the *first* host,
        /// so the spawn used to report success for a window it never started. A pipe that exists
        /// means a host is there, answering or not. Callers that replace a window kill it first,
        /// so a pipe that is still winding down gets a moment to go away.
        fn wait_until_free(&self, window: &str, pipe: &str) -> Result<()> {
            const WINDING_DOWN: Duration = Duration::from_secs(1);
            let deadline = Instant::now() + WINDING_DOWN;
            loop {
                if matches!(connect_pipe(pipe, Duration::ZERO), Connect::Absent) {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(Error::Agent(format!(
                        "window {window} already has a running host; not starting a second one"
                    )));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// Record a host this daemon just started as verified, and keep the connection.
        ///
        /// Without this a brand-new host that is busy on the first scan after its spawn (it is
        /// still starting its agent) has no verified answer to be carried from and would drop
        /// out of the window list a moment after appearing in it.
        fn remember_spawned(&self, window: &str, hello: serde_json::Value, conn: ControlConn) {
            let Ok(hello) = serde_json::from_value::<HelloInfo>(hello) else {
                return;
            };
            if hello.owner != self.owner || hello.window != window {
                return;
            }
            self.known().insert(window.to_string(), hello);
            let slot = self.slot(window);
            if let Ok(mut pooled) = slot.try_lock()
                && pooled.is_none()
            {
                *pooled = Some(conn);
            }
        }

        /// Launch the parsed program with merged arguments and environment, clearing ambient
        /// NO_COLOR unless the spec explicitly overrides it.
        fn spawn_spec(&self, window: &str, spec: &SpawnSpec) -> Result<()> {
            let (mut env, mut argv) = split_spawn_program(&spec.program)?;
            let mut all_env = vec![("NO_COLOR".to_string(), String::new())];
            all_env.extend(spec.env.iter().cloned());
            all_env.append(&mut env);
            argv.extend(spec.args.iter().cloned());
            self.spawn_host(window, &spec.cwd, &all_env, &argv)
        }
    }

    fn absent(window: &str) -> Error {
        Error::Agent(format!("can't find window {window}"))
    }

    fn is_absent(e: &Error) -> bool {
        matches!(e, Error::Agent(msg) if msg.starts_with("can't find window "))
    }

    impl SessionBackend for WindowsBackend {
        fn available(&self) -> bool {
            Self::host_binary().is_some()
        }

        fn label(&self) -> String {
            self.session.clone()
        }

        fn session_exists(&self) -> bool {
            !self.scan().is_empty()
        }

        /// Cooperative single-owner guard: an `owner` stamp file in the session's registry
        /// directory (the durable analogue of the tmux server option `@repomon-owner`).
        /// First writer wins; later daemons with a different identity must back off.
        fn claim_or_verify_owner(&self, me: &str) -> OwnerState {
            let path = self.hosts_dir().join("owner");
            let verify = |content: String| {
                if content.trim() == me {
                    OwnerState::Owned
                } else {
                    OwnerState::OwnedByOther
                }
            };
            if let Ok(existing) = std::fs::read_to_string(&path) {
                return verify(existing);
            }
            let _ = std::fs::create_dir_all(self.hosts_dir());
            // create_new: if a concurrent claimer got there first, re-read and compare.
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                && f.write_all(me.as_bytes()).is_err()
            {
                return OwnerState::OwnedByOther;
            }
            match std::fs::read_to_string(&path) {
                Ok(content) => verify(content),
                Err(_) => OwnerState::OwnedByOther,
            }
        }

        fn list_windows(&self) -> Result<Vec<String>> {
            Ok(self.scan().into_iter().map(|h| h.hello.window).collect())
        }

        fn occupied_windows(&self) -> Result<Vec<String>> {
            Ok(WindowsBackend::occupied_windows(self))
        }

        fn window_started_at(&self, window: &str) -> Option<chrono::DateTime<chrono::Utc>> {
            let host = self.scan().into_iter().find(|h| h.hello.window == window)?;
            chrono::DateTime::from_timestamp(host.hello.started_at, 0)
        }

        fn list_windows_with_activity(&self) -> Result<Vec<WindowActivity>> {
            // The orphan reaper spares a window with recent activity. A host that could not be
            // verified this pass is most likely busy, and its remembered activity time only gets
            // older while it stays that way, so report it as active now: the reaper must not
            // kill a window on the strength of an answer the host never gave.
            let now = chrono::Utc::now().timestamp();
            Ok(self
                .scan()
                .into_iter()
                .map(|h| WindowActivity {
                    name: h.hello.window,
                    cwd: PathBuf::from(h.hello.cwd),
                    last_activity: if h.verified {
                        h.hello.last_activity
                    } else {
                        now
                    },
                })
                .collect())
        }

        fn live_agent_cwds(&self) -> Option<HashMap<PathBuf, usize>> {
            let mut counts: HashMap<PathBuf, usize> = HashMap::new();
            for h in self.scan() {
                if !is_supported_agent_program(&h.hello.program) {
                    continue;
                }
                let p = PathBuf::from(&h.hello.cwd);
                let key = p.canonicalize().unwrap_or(p);
                *counts.entry(key).or_insert(0) += 1;
            }
            Some(counts)
        }

        /// Ask the host itself, over the pooled control connection, instead of reading a scan.
        ///
        /// Only a pipe that does not exist means the window is gone. A busy pipe, a late answer
        /// or a broken connection to a pipe that is still there is `Err`: unknown, which a
        /// caller must not read as dead. A scan can legitimately omit a host it has never
        /// verified, and a launch check that polled the scan killed healthy new agents on a busy
        /// machine.
        fn window_is_alive(&self, window: &str) -> Result<bool> {
            let window = window_from_target(&self.session, window);
            match self.request_within(&window, Op::Hello, SCAN_HELLO_DEADLINE) {
                Ok(ok) => {
                    if let Ok(hello) = serde_json::from_value::<HelloInfo>(ok)
                        && hello.owner == self.owner
                        && hello.window == window
                    {
                        let newly_verified = self.known().insert(window, hello).is_none();
                        // A caller that reads "alive" here and then lists the windows must find
                        // it listed, not a cached scan from before it was verified.
                        if newly_verified {
                            self.invalidate_scan();
                        }
                    }
                    Ok(true)
                }
                Err(e) if is_absent(&e) => Ok(false),
                Err(e) => Err(e),
            }
        }

        fn spawn(&self, lane: LaneId, spec: &SpawnSpec) -> Result<String> {
            // Slot allocation must see reality, not a ≤400ms-old cache: a stale window list
            // here could hand out a just-taken slot.
            self.invalidate_scan();
            let taken = TmuxRuntime::lane_windows_in(&self.occupied_windows(), lane);
            // Allocate above the highest live slot to preserve spawn order across gaps.
            let next = taken
                .last()
                .and_then(|name| TmuxRuntime::slot_of_window(name))
                .unwrap_or(0)
                + 1;
            let window = TmuxRuntime::slot_name(lane, next);
            self.spawn_spec(&window, spec)?;
            Ok(exact_target_of(&self.session, &window))
        }

        fn spawn_named(&self, window: &str, spec: &SpawnSpec) -> Result<String> {
            self.spawn_spec(window, spec)?;
            Ok(exact_target_of(&self.session, window))
        }

        fn open_named(&self, window: &str, cwd: &Path) -> Result<String> {
            let shell = user_shell_from(
                crate::exec::find_in_path("pwsh"),
                std::env::var("COMSPEC").ok(),
            );
            self.spawn_host(window, cwd, &[], &[shell])?;
            Ok(target_of(&self.session, window))
        }

        fn capture_named(&self, window: &str, opts: CaptureOpts) -> Result<String> {
            let ok = self.request_allow_absent(
                window,
                Op::Capture {
                    lines: opts.last_lines,
                },
            )?;
            Ok(ok
                .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_string))
                .unwrap_or_default())
        }

        fn cursor_named(&self, window: &str) -> Option<Cursor> {
            let v = self.request(window, Op::Cursor).ok()?;
            let visible = v.get("visible")?.as_bool()?;
            if !visible {
                return None;
            }
            Some(Cursor {
                col: v.get("col")?.as_u64()? as u16,
                row: v.get("row")?.as_u64()? as u16,
            })
        }

        fn size_named(&self, window: &str) -> Option<(u16, u16)> {
            let v = self.request(window, Op::Size).ok()?;
            Some((
                v.get("cols")?.as_u64()? as u16,
                v.get("rows")?.as_u64()? as u16,
            ))
        }

        fn resize_named(&self, window: &str, cols: u16, rows: u16) -> Result<()> {
            self.request_allow_absent(window, Op::Resize { cols, rows })?;
            Ok(())
        }

        /// No pinned-size concept: the host's ConPTY is always last-client-wins.
        fn follow_client_named(&self, _window: &str) -> Result<()> {
            Ok(())
        }

        fn alternate_on_named(&self, window: &str) -> bool {
            self.request(window, Op::AlternateOn)
                .ok()
                .and_then(|v| v.get("on").and_then(|o| o.as_bool()))
                .unwrap_or(false)
        }

        fn scroll_wheel_named(&self, window: &str, event: ScrollEvent) -> Result<()> {
            if event.ticks == 0 {
                return Ok(());
            }
            self.request_allow_absent(
                window,
                Op::ScrollWheel {
                    up: event.up,
                    ticks: event.ticks,
                    col: event.col,
                    row: event.row,
                },
            )?;
            Ok(())
        }

        fn send_literal_named(&self, window: &str, text: &str) -> Result<()> {
            self.request(
                window,
                Op::SendLiteral {
                    text: text.to_string(),
                },
            )?;
            Ok(())
        }

        fn send_text_named(&self, window: &str, text: &str) -> Result<()> {
            self.request(
                window,
                Op::SendText {
                    text: text.to_string(),
                },
            )?;
            Ok(())
        }

        fn send_key_named(&self, window: &str, key: &str) -> Result<()> {
            self.request(
                window,
                Op::SendKey {
                    key: key.to_string(),
                },
            )?;
            Ok(())
        }

        fn kill_named(&self, window: &str) -> Result<()> {
            // The host answers `ok` then exits, removing its own registry entry.
            self.request(window, Op::Kill)?;
            // Deliberately gone: it must not be carried forward while its pipe winds down.
            self.known().remove(window);
            self.invalidate_scan();
            self.forget_slot(window);
            Ok(())
        }

        /// Nothing to configure: capture/scrollback/mouse behavior live in the hosts.
        fn configure(&self) {}

        fn target_named(&self, window: &str) -> String {
            target_of(&self.session, window)
        }

        fn exact_target_named(&self, window: &str) -> String {
            exact_target_of(&self.session, window)
        }

        fn attach_command(&self, target: &str) -> AttachCommand {
            attach_command_for(&window_from_target(&self.session, target))
        }

        /// Subscribe on a dedicated stream-only connection, forwarding the initial screen replay
        /// and subsequent bytes until closure cancels the reader.
        fn open_byte_stream(&self, window: &str) -> Result<ByteStream> {
            let mut file = match connect_pipe(&self.pipe_name(window), BUSY_CEILING) {
                Connect::Ok(f) => f,
                Connect::Absent => return Err(absent(window)),
                Connect::Busy => {
                    return Err(Error::Agent(format!(
                        "host pipe for window {window} is busy"
                    )));
                }
            };
            let mut dec = FrameDecoder::new();
            // The subscribe response arrives on the same connection; the same decoder may
            // already hold the first stream frames behind it - hand both to the pump. Only this
            // handshake is bounded: the pump's reads wait for output by design.
            roundtrip_within(
                &mut file,
                &mut dec,
                Op::SubscribeBytes,
                CONTROL_DEADLINE,
                window,
            )?;

            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let stop = Arc::new(AtomicBool::new(false));
            let id = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
            let mut map = self.streams.lock().expect("streams lock");
            // At most one stream per window: a fresh open supersedes a lingering reader.
            if let Some(old) = map.remove(window) {
                stop_stream(old);
            }
            let thread = {
                let stop = stop.clone();
                let streams = self.streams.clone();
                let window = window.to_string();
                std::thread::spawn(move || {
                    pump(file, dec, tx, &stop);
                    let mut map = streams.lock().expect("streams lock");
                    if map.get(&window).is_some_and(|e| e.id == id) {
                        map.remove(&window);
                    }
                })
            };
            map.insert(window.to_string(), ActiveStream { id, stop, thread });
            Ok(ByteStream { tag: id, rx })
        }

        fn close_byte_stream(&self, window: &str, tag: u64) -> Result<()> {
            let entry = {
                let mut streams = self.streams.lock().expect("streams lock");
                if streams.get(window).is_some_and(|entry| entry.id == tag) {
                    streams.remove(window)
                } else {
                    None
                }
            };
            if let Some(entry) = entry {
                stop_stream(entry);
            }
            Ok(())
        }
    }

    /// Drain stream frames from the subscribed connection into the channel until EOF, error,
    /// stop-flag, or the consumer hanging up. Disconnecting is the protocol's only
    /// unsubscribe (PROTOCOL.md §7.11) - dropping `file` on return is the unsubscribe.
    fn pump(
        mut file: File,
        mut dec: FrameDecoder,
        // External ConPTY size changes do not currently emit ordered Grid events.
        tx: tokio::sync::mpsc::UnboundedSender<ByteStreamEvent>,
        stop: &AtomicBool,
    ) {
        let mut buf = [0u8; 64 * 1024];
        loop {
            loop {
                match dec.next_frame() {
                    Ok(Some(payload)) => {
                        let Ok(frame) = serde_json::from_slice::<StreamFrame>(&payload) else {
                            continue;
                        };
                        if frame.stream != "bytes" {
                            continue;
                        }
                        let Ok(bytes) =
                            base64::engine::general_purpose::STANDARD.decode(&frame.data)
                        else {
                            continue;
                        };
                        if tx.send(ByteStreamEvent::Bytes(bytes)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => return,
                }
            }
            if stop.load(Ordering::Relaxed) {
                return;
            }
            match file.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => dec.extend(&buf[..n]),
            }
        }
    }
}

pub fn is_supported_agent_program(program: &str) -> bool {
    let base = program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    let stem = base
        .rsplit_once('.')
        .map(|(stem, _ext)| stem)
        .unwrap_or(&base);
    matches!(stem, "claude" | "codex" | "hermes" | "opencode" | "agy")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_bare_program() {
        let (env, argv) = split_spawn_program("claude").unwrap();
        assert!(env.is_empty());
        assert_eq!(argv, vec!["claude"]);
    }

    #[test]
    fn splits_program_with_args_and_quotes() {
        let (env, argv) =
            split_spawn_program(r#"claude --permission-mode plan --title "my agent""#).unwrap();
        assert!(env.is_empty());
        assert_eq!(
            argv,
            vec!["claude", "--permission-mode", "plan", "--title", "my agent"]
        );
    }

    #[test]
    fn splits_leading_env_assignments_into_env() {
        // The autodetected Claude-variant shape: `CLAUDE_CONFIG_DIR='…' claude`.
        let (env, argv) =
            split_spawn_program(r"CLAUDE_CONFIG_DIR='C:\Users\me\.claude-work' claude").unwrap();
        assert_eq!(
            env,
            vec![(
                "CLAUDE_CONFIG_DIR".to_string(),
                r"C:\Users\me\.claude-work".to_string()
            )]
        );
        assert_eq!(argv, vec!["claude"]);
    }

    #[test]
    fn env_dash_u_prefix_becomes_empty_override() {
        // The default Claude account's launch shape: `env -u CLAUDE_CONFIG_DIR claude`.
        let (env, argv) = split_spawn_program("env -u CLAUDE_CONFIG_DIR claude").unwrap();
        assert_eq!(env, vec![("CLAUDE_CONFIG_DIR".to_string(), String::new())]);
        assert_eq!(argv, vec!["claude"]);
        // Assignments after the `env` prefix fold into env; `env` alone runs nothing.
        let (env, argv) = split_spawn_program("env FOO=bar aider --model x").unwrap();
        assert_eq!(env, vec![("FOO".to_string(), "bar".to_string())]);
        assert_eq!(argv, vec!["aider", "--model", "x"]);
        assert!(split_spawn_program("env -u CLAUDE_CONFIG_DIR").is_err());
    }

    #[test]
    fn env_assignment_after_the_program_is_an_argument() {
        let (env, argv) = split_spawn_program("cmd.exe FOO=bar").unwrap();
        assert!(env.is_empty());
        assert_eq!(argv, vec!["cmd.exe", "FOO=bar"]);
    }

    #[test]
    fn backslashes_are_plain_characters() {
        // Windows paths must survive: no shell-style backslash escaping.
        let (_, argv) = split_spawn_program(r"C:\tools\claude.exe --fast").unwrap();
        assert_eq!(argv, vec![r"C:\tools\claude.exe", "--fast"]);
    }

    #[test]
    fn empty_program_is_an_error() {
        assert!(split_spawn_program("").is_err());
        assert!(split_spawn_program("   ").is_err());

        assert!(split_spawn_program("FOO=bar").is_err());
    }

    #[test]
    fn host_spawn_args_follow_the_protocol_contract() {
        let args = host_spawn_args(
            "repomon",
            "lane-3-1",
            r"C:\work",
            "tok",
            &[("FOO".to_string(), "bar".to_string())],
            &[
                "claude".to_string(),
                "--permission-mode".to_string(),
                "plan".to_string(),
            ],
        );
        assert_eq!(
            args,
            vec![
                "--session",
                "repomon",
                "--window",
                "lane-3-1",
                "--cwd",
                r"C:\work",
                "--owner",
                "tok",
                "--env",
                "FOO=bar",
                "--",
                "claude",
                "--permission-mode",
                "plan",
            ]
        );
    }

    #[test]
    fn background_process_flags_suppress_console_windows() {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        assert_ne!(WINDOWS_BACKGROUND_PROCESS_FLAGS & CREATE_NO_WINDOW, 0);
        assert_ne!(
            WINDOWS_BACKGROUND_PROCESS_FLAGS & CREATE_NEW_PROCESS_GROUP,
            0
        );
        assert_eq!(WINDOWS_BACKGROUND_PROCESS_FLAGS & DETACHED_PROCESS, 0);
    }

    #[test]
    fn targets_match_the_tmux_shapes_and_round_trip() {
        assert_eq!(target_of("repomon", "lane-7"), "repomon:lane-7");
        assert_eq!(exact_target_of("repomon", "lane-7"), "repomon:=lane-7");
        assert_eq!(window_from_target("repomon", "repomon:lane-7"), "lane-7");
        assert_eq!(window_from_target("repomon", "repomon:=lane-7"), "lane-7");

        assert_eq!(window_from_target("repomon", "lane-7"), "lane-7");
    }

    #[test]
    fn scan_adopts_own_live_hosts_only() {
        for known in [false, true] {
            assert_eq!(
                scan_action(ConnectOutcome::Connected, Some("me"), "me", known),
                ScanAction::Adopt
            );
            // Foreign owner: back off - never adopt, reap, or kill (PROTOCOL.md §6). It answered,
            // so there is nothing unverified to carry.
            assert_eq!(
                scan_action(ConnectOutcome::Connected, Some("other"), "me", known),
                ScanAction::Skip
            );
        }
        // Live pipe but hello failed, on a host never verified: leave it alone, never GC a
        // connectable pipe.
        assert_eq!(
            scan_action(ConnectOutcome::Connected, None, "me", false),
            ScanAction::Skip
        );
    }

    #[test]
    fn scan_gcs_only_dead_pipes() {
        // A pipe that is gone is the only thing that removes a window, verified before or not.
        for known in [false, true] {
            assert_eq!(
                scan_action(ConnectOutcome::Absent, None, "me", known),
                ScanAction::Gc
            );
        }
        // Busy = alive: never GC, and never adopt a host that has not been verified.
        assert_eq!(
            scan_action(ConnectOutcome::Busy, None, "me", false),
            ScanAction::Skip
        );
    }

    #[test]
    fn scan_carries_a_verified_host_it_cannot_verify_this_pass() {
        // A starved host: its pipe is busy, or it connects and the hello is late or broken.
        assert_eq!(
            scan_action(ConnectOutcome::Busy, None, "me", true),
            ScanAction::Carry
        );
        assert_eq!(
            scan_action(ConnectOutcome::Connected, None, "me", true),
            ScanAction::Carry
        );
    }

    #[test]
    fn a_busy_host_stays_listed_until_its_pipe_is_gone() {
        use std::collections::{HashMap, HashSet};
        let mut known: HashMap<String, &str> = HashMap::new();
        let pass = |known: &mut HashMap<String, &'static str>,
                    connect: ConnectOutcome,
                    hello: Option<&'static str>| {
            let action = scan_action(
                connect,
                hello.map(|_| "me"),
                "me",
                known.contains_key("lane-3"),
            );
            resolve_scan_entry(known, "lane-3", action, hello)
        };

        // Never verified and busy: nothing to list yet.
        assert_eq!(pass(&mut known, ConnectOutcome::Busy, None), None);
        // Verified: listed and remembered.
        assert_eq!(
            pass(&mut known, ConnectOutcome::Connected, Some("hello-1")),
            Some("hello-1")
        );
        // Starved for several passes: still listed, from its last verified answer.
        for outcome in [
            ConnectOutcome::Busy,
            ConnectOutcome::Connected,
            ConnectOutcome::Busy,
        ] {
            assert_eq!(pass(&mut known, outcome, None), Some("hello-1"));
        }
        // Answers again: the fresh answer replaces the carried one.
        assert_eq!(
            pass(&mut known, ConnectOutcome::Connected, Some("hello-2")),
            Some("hello-2")
        );
        // The pipe is gone: removed at once, and not resurrected by a later busy reading of a
        // reused name.
        assert_eq!(pass(&mut known, ConnectOutcome::Absent, None), None);
        assert!(known.is_empty());
        assert_eq!(pass(&mut known, ConnectOutcome::Busy, None), None);

        // A host that exited cleanly removed its own registry file: forget it too.
        known.insert("lane-3".into(), "hello-3");
        known.insert("lane-4".into(), "hello-4");
        let before: HashSet<String> = known.keys().cloned().collect();
        // A host spawned while the scan was running, whose file the listing missed, is kept.
        known.insert("lane-5".into(), "hello-5");
        forget_unregistered(&mut known, &before, &HashSet::from(["lane-4".to_string()]));
        let mut left: Vec<_> = known.keys().cloned().collect();
        left.sort();
        assert_eq!(left, vec!["lane-4", "lane-5"]);
    }

    #[test]
    fn a_host_claimed_by_another_owner_is_forgotten() {
        let mut known = std::collections::HashMap::from([("lane-1".to_string(), "mine")]);
        let action = scan_action(ConnectOutcome::Connected, Some("other"), "me", true);
        assert_eq!(resolve_scan_entry(&mut known, "lane-1", action, None), None);
        assert!(known.is_empty());
    }

    #[test]
    fn host_timeouts_are_neither_absent_nor_anything_else() {
        let timeout = host_timeout("lane-7", std::time::Duration::from_secs(10));
        assert!(is_host_timeout(&timeout));
        assert!(
            timeout
                .to_string()
                .ends_with("host for window lane-7 did not answer within 10s")
        );
        assert!(!is_host_timeout(&Error::Agent(
            "can't find window lane-7".into()
        )));
        assert!(!is_host_timeout(&Error::Agent(
            "host pipe for window lane-7 is busy".into()
        )));
    }

    #[test]
    fn scan_gate_shares_one_scan_and_serves_the_last_result_meanwhile() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        let gate = Arc::new(ScanGate::<usize>::default());
        let scans = Arc::new(AtomicUsize::new(0));
        let ttl = Duration::from_secs(60);

        // First caller computes; a second within the TTL shares the result.
        let count = |scans: &AtomicUsize| scans.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(gate.get(ttl, || count(&scans)), 1);
        assert_eq!(gate.get(ttl, || count(&scans)), 1);

        // Expired, with a slow scan in flight: other callers get the previous result at once
        // instead of starting scans of their own.
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let slow = {
            let (gate, scans, entered, release) = (
                gate.clone(),
                scans.clone(),
                entered.clone(),
                release.clone(),
            );
            std::thread::spawn(move || {
                gate.get(Duration::ZERO, || {
                    entered.wait();
                    release.wait();
                    count(&scans)
                })
            })
        };
        entered.wait();
        assert_eq!(
            gate.get(Duration::ZERO, || unreachable!("a scan is already running")),
            1
        );
        release.wait();
        assert_eq!(slow.join().unwrap(), 2);
        assert_eq!(scans.load(Ordering::SeqCst), 2);
        assert_eq!(gate.get(ttl, || count(&scans)), 2);
    }

    #[test]
    fn scan_gate_never_serves_a_result_from_before_an_invalidation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        let gate = Arc::new(ScanGate::<usize>::default());
        let scans = Arc::new(AtomicUsize::new(0));
        let ttl = Duration::from_secs(60);
        let count = |scans: &AtomicUsize| scans.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(gate.get(ttl, || count(&scans)), 1);

        // Invalidated: the cached result is not served, even though it is within the TTL.
        gate.invalidate();
        assert_eq!(gate.get(ttl, || count(&scans)), 2);

        // Invalidated while a scan runs: that scan's result predates the change, so a waiting
        // caller scans again rather than taking it, and it is not cached.
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let stale = {
            let (gate, scans, entered, release) = (
                gate.clone(),
                scans.clone(),
                entered.clone(),
                release.clone(),
            );
            std::thread::spawn(move || {
                gate.get(Duration::ZERO, || {
                    entered.wait();
                    release.wait();
                    count(&scans)
                })
            })
        };
        entered.wait();
        gate.invalidate();
        let waiter = {
            let (gate, scans) = (gate.clone(), scans.clone());
            std::thread::spawn(move || gate.get(ttl, || count(&scans)))
        };
        // The waiter has no result it may be served, so it must block until the scan ends.
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiter.is_finished());
        release.wait();
        assert_eq!(stale.join().unwrap(), 3);
        assert_eq!(waiter.join().unwrap(), 4);
        assert_eq!(
            gate.get(ttl, || unreachable!("the fresh scan is cached")),
            4
        );
    }

    #[test]
    fn scan_gate_recovers_when_a_scan_panics() {
        let gate = std::sync::Arc::new(ScanGate::<usize>::default());
        let crashed = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.get(std::time::Duration::ZERO, || panic!("scan died")))
        };
        assert!(crashed.join().is_err());
        // The gate is not left marked as running: the next caller scans.
        assert_eq!(gate.get(std::time::Duration::ZERO, || 7), 7);
    }

    #[test]
    fn shell_prefers_pwsh_then_comspec_then_cmd() {
        assert_eq!(
            user_shell_from(
                Some(std::path::PathBuf::from(
                    r"C:\Program Files\PowerShell\7\pwsh.exe"
                )),
                Some(r"C:\Windows\system32\cmd.exe".to_string()),
            ),
            r"C:\Program Files\PowerShell\7\pwsh.exe"
        );
        assert_eq!(
            user_shell_from(None, Some(r"C:\Windows\system32\cmd.exe".to_string())),
            r"C:\Windows\system32\cmd.exe"
        );
        assert_eq!(user_shell_from(None, None), "cmd.exe");
    }

    #[test]
    fn attach_command_runs_the_attach_host_client() {
        let cmd = attach_command_for("lane-7");
        assert_eq!(cmd.program, "repomon");
        assert_eq!(cmd.args, vec!["attach-host", "lane-7"]);
    }

    #[test]
    fn supported_agent_matching_handles_paths_and_extensions() {
        assert!(is_supported_agent_program("claude"));
        assert!(is_supported_agent_program("claude.cmd"));
        assert!(is_supported_agent_program("CLAUDE.EXE"));
        assert!(is_supported_agent_program(
            r"C:\Users\me\AppData\Roaming\npm\claude.cmd"
        ));
        assert!(is_supported_agent_program("codex"));
        assert!(is_supported_agent_program("hermes.exe"));
        assert!(is_supported_agent_program("opencode.exe"));
        assert!(is_supported_agent_program("agy.cmd"));
        assert!(!is_supported_agent_program("claude-helper.exe"));
        assert!(!is_supported_agent_program(""));
    }

    #[test]
    fn agent_host_resolution_prefers_env_override() {
        let dir = tempfile::tempdir().unwrap();
        let fake_env_host = dir.path().join("fake-env-host.exe");
        std::fs::write(&fake_env_host, b"fake").unwrap();

        let sibling_dir = dir.path().join("bundle");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        std::fs::write(sibling_dir.join("repomon-agent-host.exe"), b"sibling").unwrap();

        let resolved =
            resolve_agent_host_from(Some(fake_env_host.to_str().unwrap()), &[sibling_dir], None);
        assert_eq!(
            resolved,
            Some((fake_env_host, crate::model::AgentHostSource::Path))
        );
    }

    #[test]
    fn agent_host_resolution_falls_back_to_bundled_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let sibling_dir = dir.path().join("bundle");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let sibling_host = sibling_dir.join("repomon-agent-host.exe");
        std::fs::write(&sibling_host, b"sibling-host").unwrap();

        let empty_path = std::ffi::OsStr::new("");
        let resolved = resolve_agent_host_from(None, &[sibling_dir], Some(empty_path));
        assert_eq!(
            resolved,
            Some((sibling_host, crate::model::AgentHostSource::Bundled))
        );
    }

    #[test]
    fn agent_host_resolution_falls_back_to_path_when_not_bundled() {
        let dir = tempfile::tempdir().unwrap();
        let on_path = dir.path().join("repomon-agent-host");
        std::fs::write(&on_path, b"fake").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&on_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_var = std::env::join_paths([dir.path()]).unwrap();

        let empty_sibling_dir = dir.path().join("empty");
        std::fs::create_dir_all(&empty_sibling_dir).unwrap();

        let resolved =
            resolve_agent_host_from(None, &[empty_sibling_dir], Some(path_var.as_os_str()));
        assert_eq!(
            resolved,
            Some((on_path, crate::model::AgentHostSource::Path))
        );
    }

    #[test]
    fn agent_host_resolution_returns_none_when_nowhere_to_find_it() {
        let dir = tempfile::tempdir().unwrap();
        let empty_sibling_dir = dir.path().join("empty");
        std::fs::create_dir_all(&empty_sibling_dir).unwrap();
        let empty_path = std::ffi::OsStr::new("");

        let resolved = resolve_agent_host_from(None, &[empty_sibling_dir], Some(empty_path));
        assert_eq!(resolved, None);
    }
}
