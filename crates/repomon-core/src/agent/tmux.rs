//! Owns durable agent windows through tmux so agents outlive the daemon and clients; synchronous
//! operations belong on blocking threads.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};
use crate::model::LaneId;
use crate::process::{PROBE_DEADLINE, output_with_deadline, output_with_deadline_and_stdin};

use super::backend::{
    AttachCommand, ByteStream, ByteStreamEvent, CaptureOpts, Cursor, OwnerState, ScrollEvent,
    SessionBackend, SpawnSpec, WindowActivity,
};

/// A handle to a managed tmux session. Cheap to clone.
#[derive(Clone, Debug)]
pub struct TmuxRuntime {
    session: String,
    socket_state: Arc<Mutex<super::tmux_socket::SocketState>>,
    streams: Arc<Mutex<std::collections::HashMap<String, ActiveControlStream>>>,
}

#[derive(Debug)]
struct ActiveControlStream {
    tag: u64,
    input: ChildStdin,
}

/// One window as the overlay probes it ([`TmuxRuntime::list_windows_meta`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowMeta {
    pub name: String,
    /// Parsed from `#{window_id}` (`@12` → 12). tmux never reuses window ids within a server,
    /// so ordering by id is true creation order even when slot NAMES are recycled after an
    /// exit (`spawn` fills the first free slot). `u64::MAX` when unparsable (sorts last).
    pub wid: u64,
    /// The transcript session id bound to this window via the `@repomon_session` window
    /// option ([`TmuxRuntime::set_window_session`]), if any. tmux destroys window options
    /// with the window, so a binding can never outlive its agent.
    pub session: Option<String>,
    /// The agent kind bound to this window via the `@repomon_agent_kind` window option
    /// ([`TmuxRuntime::set_window_agent_kind`]), if any.
    pub agent_kind: Option<String>,
}

/// Window creation times keyed by [`WindowMeta::wid`]. A window with no entry has unknown age.
pub type WindowStarts = std::collections::HashMap<u64, chrono::DateTime<chrono::Utc>>;

/// A printable sentinel survives tmux vis-sanitization in the C/POSIX locale, unlike tabs; probe
/// fields do not contain this sequence.
const PROBE_FIELD_SEP: &str = "%#%";

/// Chained onto every `new-session` that may start the server. tmux exits when its last session
/// ends, and a first command that fails at once ends the only session there is: sent as a
/// separate command, `exit-empty off` arrives after the server has already gone, and whatever
/// was about to report the failed launch finds no server to ask. In one invocation the server
/// runs both before it looks at the pane again.
const KEEP_SERVER: [&str; 5] = [";", "set-option", "-g", "exit-empty", "off"];

/// Field separator for `display-message`, which also runs its text through `strftime`: a `%`
/// there is a conversion, so [`PROBE_FIELD_SEP`] does not survive it. Printable for the same
/// vis-sanitization reason, and absent from every window name repomon creates.
const DISPLAY_FIELD_SEP: &str = "|~|";

/// The roomy grid every agent pane gets at spawn (and a brand-new session via `-x/-y`). Agents
/// render their TUIs for wide terminals; a fresh pane must never inherit whatever small size the
/// session happens to be in.
pub const DEFAULT_PANE_COLS: u16 = 220;
pub const DEFAULT_PANE_ROWS: u16 = 50;

/// The smallest usable mediated-view grid. Below this an agent's TUI is unreadable and some
/// (observed with opencode) misbehave outright, so `agent.resize` / `agent.fit` clamps to here
/// rather than letting a momentary tiny client layout shrink a real agent to nothing.
pub const MIN_PANE_COLS: u16 = 80;
pub const MIN_PANE_ROWS: u16 = 24;

/// Clamp a requested pane grid to the sane floor ([`MIN_PANE_COLS`] × [`MIN_PANE_ROWS`]). Pure
/// so the floor is unit-testable without a tmux server.
pub fn clamp_pane_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.max(MIN_PANE_COLS), rows.max(MIN_PANE_ROWS))
}

/// Where a resolved tmux binary originates and what path was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTmux {
    pub path: PathBuf,
    pub source: crate::model::TmuxDoctorSource,
}

/// Resolve the tmux binary path and its source against a custom environment, custom PATH, and candidate directories.
pub fn resolve_tmux_from(
    env_override: Option<&str>,
    path_var: Option<&std::ffi::OsStr>,
    sibling_dirs: &[PathBuf],
) -> Option<ResolvedTmux> {
    if let Some(val) = env_override {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(ResolvedTmux {
                path: PathBuf::from(trimmed),
                source: crate::model::TmuxDoctorSource::System,
            });
        }
    }

    let path_candidate = match path_var {
        Some(p) => crate::exec::find_in(p, "tmux"),
        None => crate::exec::find_in_path("tmux"),
    };
    if let Some(p) = path_candidate {
        return Some(ResolvedTmux {
            path: p,
            source: crate::model::TmuxDoctorSource::System,
        });
    }

    // 3. Bundled sidecar tmux binary next to running executable or repomond
    for dir in sibling_dirs {
        let cand = dir.join(format!("tmux{}", std::env::consts::EXE_SUFFIX));
        if cand.is_file() {
            return Some(ResolvedTmux {
                path: cand,
                source: crate::model::TmuxDoctorSource::Bundled,
            });
        }
    }

    None
}

/// Resolves tmux without caching, preferring REPOMON_TMUX, then PATH, then bundled candidates.
pub fn resolve_tmux_uncached() -> Option<ResolvedTmux> {
    let env_override = std::env::var("REPOMON_TMUX").ok();
    let mut sibling_dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            sibling_dirs.push(dir.to_path_buf());
        }
    }
    let repomond_cand = crate::service::repomond_path();
    if let Some(dir) = repomond_cand.parent() {
        sibling_dirs.push(dir.to_path_buf());
    }
    resolve_tmux_from(env_override.as_deref(), None, &sibling_dirs)
}

/// The cached or freshly resolved tmux binary and source.
pub fn resolved_tmux() -> Option<ResolvedTmux> {
    // If REPOMON_TMUX is set, don't lock on static cache so test environment overrides work dynamically
    if let Ok(val) = std::env::var("REPOMON_TMUX") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(ResolvedTmux {
                path: PathBuf::from(trimmed),
                source: crate::model::TmuxDoctorSource::System,
            });
        }
    }
    static CACHE: std::sync::OnceLock<Option<ResolvedTmux>> = std::sync::OnceLock::new();
    CACHE.get_or_init(resolve_tmux_uncached).clone()
}

/// `send-keys` arguments that type `text` literally. The `--` ends option parsing: without it
/// text that begins with a dash is read as flags, so `-R` reset the pane's terminal state and
/// ordinary input such as `-v` failed outright.
fn send_literal_args<'a>(target: &'a str, text: &'a str) -> [&'a str; 6] {
    ["send-keys", "-t", target, "-l", "--", text]
}

/// `send-keys` arguments that press one named key, with the same `--` guard: a key name is
/// caller supplied and must never be taken for an option.
fn send_key_args<'a>(target: &'a str, key: &'a str) -> [&'a str; 5] {
    ["send-keys", "-t", target, "--", key]
}

/// The program path to invoke for tmux commands.
pub fn tmux_program() -> PathBuf {
    resolved_tmux()
        .map(|r| r.path)
        .unwrap_or_else(|| PathBuf::from("tmux"))
}

/// Supply a UTF-8 locale only when no locale variable is set, preventing tmux from sanitizing
/// captured output while respecting explicit user choices.
fn locale_override(
    lc_all: Option<&str>,
    lc_ctype: Option<&str>,
    lang: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    if lc_all.is_none() && lc_ctype.is_none() && lang.is_none() {
        Some(("LC_ALL", "en_US.UTF-8"))
    } else {
        None
    }
}

/// [`locale_override`] applied to the daemon's actual environment - the value `run`/
/// `run_allow_absent` add to the tmux client's `Command` when set.
fn locale_env() -> Option<(&'static str, &'static str)> {
    locale_override(
        std::env::var("LC_ALL").ok().as_deref(),
        std::env::var("LC_CTYPE").ok().as_deref(),
        std::env::var("LANG").ok().as_deref(),
    )
}

impl TmuxRuntime {
    pub fn new(session: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            socket_state: Arc::new(Mutex::new(Default::default())),
            streams: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Skip optional live tests, but fail if CI requires tmux coverage.
    #[cfg(any(test, feature = "test-support"))]
    #[track_caller]
    pub fn available_for_test() -> bool {
        if Self::available() {
            return true;
        }
        assert!(
            std::env::var_os("REPOMON_REQUIRE_TMUX").as_deref() != Some(std::ffi::OsStr::new("1")),
            "tmux not available, but REPOMON_REQUIRE_TMUX=1 requires live tmux tests to run"
        );
        eprintln!(
            "tmux not available; skipping live tmux test (set REPOMON_REQUIRE_TMUX=1 to require it)"
        );
        false
    }

    /// Disposable backend for tests. Owns private temporary sockets and terminates only verified
    /// server PIDs at final drop, including during unwinding and after socket loss.
    #[cfg(any(test, feature = "test-support"))]
    pub fn isolated(session: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            socket_state: Arc::new(Mutex::new(super::tmux_socket::SocketState::isolated())),
            streams: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_legacy_socket_path(&self) -> PathBuf {
        self.state().legacy(&self.session)[0].clone()
    }

    /// Return the resolved tmux program path.
    pub fn tmux_program() -> PathBuf {
        tmux_program()
    }

    /// Probe tmux availability, version, source, and path.
    pub fn probe() -> crate::model::TmuxDoctorInfo {
        match resolve_tmux_uncached() {
            Some(resolved) => {
                match output_with_deadline(Command::new(&resolved.path).arg("-V"), PROBE_DEADLINE) {
                    Ok(out) if out.status.success() => {
                        let version_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        crate::model::TmuxDoctorInfo {
                            available: true,
                            version: if version_str.is_empty() {
                                None
                            } else {
                                Some(version_str)
                            },
                            source: Some(resolved.source),
                            path: Some(resolved.path.to_string_lossy().into_owned()),
                            not_applicable: false,
                        }
                    }
                    _ => crate::model::TmuxDoctorInfo {
                        available: false,
                        version: None,
                        source: None,
                        path: Some(resolved.path.to_string_lossy().into_owned()),
                        not_applicable: false,
                    },
                }
            }
            None => crate::model::TmuxDoctorInfo {
                available: false,
                version: None,
                source: None,
                path: None,
                not_applicable: false,
            },
        }
    }

    /// Is tmux installed and runnable?
    pub fn available() -> bool {
        Self::probe().available
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    /// The tmux window name for a lane's first agent slot.
    pub fn window_name(lane: LaneId) -> String {
        format!("lane-{lane}")
    }

    /// The window name for a lane's `slot`-th agent (1-based): `lane-7`, `lane-7-2`, `lane-7-3`…
    /// Several agents can run side by side in one lane, one window each.
    pub fn slot_name(lane: LaneId, slot: usize) -> String {
        if slot <= 1 {
            Self::window_name(lane)
        } else {
            format!("lane-{lane}-{slot}")
        }
    }

    /// Parses an exact managed lane-window name into its lane and slot, returning `None` for
    /// terminal, probe, and malformed names.
    pub fn parse_lane_window(name: &str) -> Option<(LaneId, usize)> {
        let rest = name.strip_prefix("lane-")?;
        match rest.split_once('-') {
            None => rest.parse::<LaneId>().ok().map(|id| (id, 1)),
            Some((id, slot)) => {
                let id = id.parse::<LaneId>().ok()?;
                let slot = slot.parse::<usize>().ok().filter(|&s| s >= 2)?;
                Some((id, slot))
            }
        }
    }

    /// The lane a managed window belongs to, or `None` if it isn't a lane window.
    pub fn lane_id_of(name: &str) -> Option<LaneId> {
        Self::parse_lane_window(name).map(|(id, _)| id)
    }

    /// Parse a plain-terminal window name (`term-{lane}-{n}`, as `terminal.open` mints them)
    /// into its lane. `None` for anything else - agent windows, the usage probe, malformed
    /// names - so terminal scans and agent scans stay mutually blind.
    pub fn parse_term_window(name: &str) -> Option<LaneId> {
        let rest = name.strip_prefix("term-")?;
        let (id, seq) = rest.split_once('-')?;
        seq.parse::<u32>().ok()?;
        id.parse::<LaneId>().ok()
    }

    /// The 1-based agent slot a managed window occupies, or `None` if it isn't a lane window.
    pub fn slot_of_window(name: &str) -> Option<usize> {
        Self::parse_lane_window(name).map(|(_, slot)| slot)
    }

    /// Filter `names` down to `lane`'s agent windows, in slot order (= spawn order). Exact
    /// matching, so `lane-1` never claims `lane-12`'s windows.
    pub fn lane_windows_in(names: &[String], lane: LaneId) -> Vec<String> {
        let base = Self::window_name(lane);
        let prefix = format!("{base}-");
        let mut slots: Vec<(usize, String)> = names
            .iter()
            .filter_map(|n| {
                if *n == base {
                    Some((1, n.clone()))
                } else {
                    let rest = n.strip_prefix(&prefix)?;
                    let slot: usize = rest.parse().ok().filter(|&s| s >= 2)?;
                    Some((slot, n.clone()))
                }
            })
            .collect();
        slots.sort_by_key(|(s, _)| *s);
        slots.into_iter().map(|(_, n)| n).collect()
    }

    /// `lane`'s live agent windows, in slot order.
    pub fn windows_for(&self, lane: LaneId) -> Result<Vec<String>> {
        Ok(Self::lane_windows_in(&self.list_windows()?, lane))
    }

    /// The `session:window` target for a lane's first agent slot.
    pub fn target(&self, lane: LaneId) -> String {
        format!("{}:{}", self.session, Self::window_name(lane))
    }

    /// An *exact* `session:=window` target - tmux otherwise prefix-matches window names, which
    /// would let `lane-1` resolve to `lane-1-2` once the first slot is gone.
    fn exact_target(&self, name: &str) -> String {
        format!("{}:={}", self.session, name)
    }

    /// repomon runs its tmux on a dedicated socket (named after the session) so its windows
    /// never collide with - or share a server with - the user's own tmux.
    fn full_args(&self, args: &[&str]) -> Vec<String> {
        let mut full = vec![
            "-S".into(),
            self.socket_path().to_string_lossy().into_owned(),
        ];
        full.extend(args.iter().map(|s| (*s).to_string()));
        full
    }

    pub fn socket_path(&self) -> PathBuf {
        self.state().path(&self.session)
    }

    /// The socket bookkeeping. A panic in one tmux caller must not take tmux away from every
    /// other caller for the life of the daemon, so a poisoned lock is still used.
    fn state(&self) -> std::sync::MutexGuard<'_, super::tmux_socket::SocketState> {
        self.socket_state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn execute(&self, args: &[&str]) -> Result<std::process::Output> {
        use super::tmux_socket::{creates_window, missing_server, run_command};

        let program = tmux_program();
        if creates_window(args) {
            // Creation is check-then-act against the socket state (discovery, `-N`, `record`),
            // so it stays serialized from its first check to its last record.
            return self
                .state()
                .execute(&program, &self.session, args, locale_env());
        }
        // Everything else needs the lock only to resolve the socket. The child then runs
        // unlocked, so one slow capture cannot stall every other tmux caller behind it.
        let path = self.state().ensure(&program, &self.session, false)?;
        let out = run_command(&program, &path, args, locale_env(), false)?;
        if out.status.success() || !missing_server(&out) {
            return Ok(out);
        }
        // The server looked missing. With none on record that is simply the answer. With one on
        // record the serialized path decides: it resolves the socket again, recovers a living
        // server and retries, or refuses to report an empty fleet. The command did not reach a
        // server above, so running it again there cannot deliver it twice.
        let mut state = self.state();
        if !state.knows_server() {
            return Ok(out);
        }
        state.execute(&program, &self.session, args, locale_env())
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let out = self.execute(args)?;
        if !out.status.success() {
            return Err(Error::Agent(format!(
                "tmux {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Treat missing targets as empty output without a separate preflight process, while
    /// propagating other backend failures.
    fn run_allow_absent(&self, args: &[&str]) -> Result<String> {
        let out = self.execute(args)?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Target disappearance is benign, including "no current target" when the last pane exits
        // before explicit teardown.
        let absent = stderr.contains("can't find ")
            || stderr.contains("no server running")
            || stderr.contains("error connecting")
            || stderr.contains("no such window")
            || stderr.contains("no such session")
            || stderr.contains("no current target");
        if absent {
            Ok(String::new())
        } else {
            Err(Error::Agent(format!(
                "tmux {} failed: {}",
                args.join(" "),
                stderr.trim()
            )))
        }
    }

    fn ok(&self, args: &[&str]) -> bool {
        self.execute(args)
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    /// Legacy socket label, retained for callers that display it. Use `socket_path` or the
    /// backend attach command for managed invocations.
    pub fn socket(&self) -> &str {
        &self.session
    }

    pub fn session_exists(&self) -> bool {
        self.ok(&["has-session", "-t", &self.session])
    }

    /// Claims this tmux server for the database identity or verifies existing ownership, preventing
    /// another daemon’s orphan sweep from deleting its windows.
    pub fn claim_or_verify_owner(&self, me: &str) -> bool {
        match self.server_owner() {
            Some(owner) => owner == me,
            None => {
                // Claim it, then re-read: if another daemon set it concurrently we lose and back off.
                let _ = self.ok(&["set-option", "-s", "@repomon-owner", me]);
                self.server_owner().as_deref() == Some(me)
            }
        }
    }

    /// The identity the owning daemon stamped on this server, if any (unset/empty → `None`).
    fn server_owner(&self) -> Option<String> {
        let out = self.run(&["show-options", "-sv", "@repomon-owner"]).ok()?;
        let s = out.trim();
        (!s.is_empty()).then(|| s.to_string())
    }

    /// Window names currently in the session.
    pub fn list_windows(&self) -> Result<Vec<String>> {
        // No `has-session` preflight - `run_allow_absent` turns "no server / can't find session"
        // into an empty list, saving a fork on every call (overlay_agents, auto_continue, …).
        let out =
            self.run_allow_absent(&["list-windows", "-t", &self.session, "-F", "#{window_name}"])?;
        Ok(out.lines().map(str::to_string).collect())
    }

    /// Expands `format` for `window`'s pane, or `None` when there is no such window.
    ///
    /// `display-message` is allowed to fall back when its target does not exist: asked about a
    /// window that is gone, it answers for some other pane and exits zero. Every per-window
    /// question therefore goes through here, which has tmux print the window's name first and
    /// discards an answer that is about a different window.
    fn display_for_window(&self, window: &str, format: &str) -> Result<Option<String>> {
        let target = self.exact_target(window);
        let asked = format!("#{{window_name}}{DISPLAY_FIELD_SEP}{format}");
        let out = self.run_allow_absent(&["display-message", "-p", "-t", &target, &asked])?;
        Ok(Self::answer_for_window(&out, window))
    }

    /// The part of a [`Self::display_for_window`] reply after the name, if the name is `window`.
    fn answer_for_window(reply: &str, window: &str) -> Option<String> {
        let (name, answer) = reply
            .trim_end_matches(['\n', '\r'])
            .split_once(DISPLAY_FIELD_SEP)?;
        (name == window).then(|| answer.to_string())
    }

    /// Fingerprint the pane's root process. The tmux pane PID survives a repomond restart, while
    /// the start time prevents a recycled PID from looking like the same agent.
    pub fn window_process_fingerprint(&self, window: &str) -> Result<Option<String>> {
        let Some(pid) = self
            .display_for_window(window, "#{pane_pid}")?
            .and_then(|pid| pid.trim().parse::<u32>().ok())
        else {
            return Ok(None);
        };
        Ok(process_fingerprint(pid).map(|start| format!("{pid}:{start}")))
    }

    /// Returns window names, working directories, and activity timestamps for orphan detection and
    /// active-window protection.
    pub fn list_windows_with_activity(&self) -> Result<Vec<(String, PathBuf, i64)>> {
        let fmt = format!(
            "#{{window_name}}{sep}#{{pane_current_path}}{sep}#{{window_activity}}",
            sep = PROBE_FIELD_SEP
        );
        let out = self.run_allow_absent(&["list-windows", "-t", &self.session, "-F", &fmt])?;
        Ok(Self::parse_windows_activity(&out))
    }

    /// Parse `list_windows_with_activity` probe lines (`name%#%cwd%#%activity`).
    fn parse_windows_activity(out: &str) -> Vec<(String, PathBuf, i64)> {
        out.lines()
            .filter_map(|l| {
                let mut it = l.splitn(3, PROBE_FIELD_SEP);
                let name = it.next()?.to_string();
                let path = PathBuf::from(it.next()?);
                let activity = it
                    .next()
                    .and_then(|s| s.trim().parse::<i64>().ok())
                    .unwrap_or(0);
                Some((name, path, activity))
            })
            .collect()
    }

    /// One window as the overlay probes it: name, tmux's window id, the transcript
    /// session id stuck to it via the `@repomon_session` window option, and the agent kind
    /// option `@repomon_agent_kind`, if bound.
    pub fn list_windows_meta(&self) -> Result<Vec<WindowMeta>> {
        // Same single fork the overlay already pays for `list_windows`, richer format string.
        let fmt = format!(
            "#{{window_name}}{sep}#{{window_id}}{sep}#{{@repomon_session}}{sep}#{{@repomon_agent_kind}}",
            sep = PROBE_FIELD_SEP
        );
        let out = self.run_allow_absent(&["list-windows", "-t", &self.session, "-F", &fmt])?;
        Ok(Self::parse_windows_meta(&out))
    }

    /// Parse `list_windows_meta` probe lines (`name%#%@id%#%session?%#%agent_kind?`).
    fn parse_windows_meta(out: &str) -> Vec<WindowMeta> {
        out.lines()
            .filter_map(|l| {
                let mut it = l.splitn(4, PROBE_FIELD_SEP);
                let name = it.next()?.to_string();
                let wid = it
                    .next()
                    .and_then(|w| w.strip_prefix('@'))
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(u64::MAX);
                let session = it
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let agent_kind = it
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                Some(WindowMeta {
                    name,
                    wid,
                    session,
                    agent_kind,
                })
            })
            .collect()
    }

    /// [`Self::list_windows_meta`] plus each window's creation time keyed by window id, from the
    /// same single fork. Asking per window instead costs one or two tmux forks each (and a `ps`
    /// fork where the process table is not a file), on every overlay refresh.
    pub fn list_windows_meta_with_starts(&self) -> Result<(Vec<WindowMeta>, WindowStarts)> {
        let fmt = format!(
            "#{{window_name}}{sep}#{{window_id}}{sep}#{{@repomon_session}}{sep}#{{@repomon_agent_kind}}{sep}#{{@repomon_started_at}}{sep}#{{pane_pid}}",
            sep = PROBE_FIELD_SEP
        );
        let out = self.run_allow_absent(&["list-windows", "-t", &self.session, "-F", &fmt])?;
        Ok(Self::parse_windows_meta_with_starts(
            &out,
            process_start_time,
        ))
    }

    /// Parse `list_windows_meta_with_starts` probe lines
    /// (`name%#%@id%#%session?%#%agent_kind?%#%started_at?%#%pane_pid`). The creation stamp wins;
    /// a window from before the stamp existed falls back to its pane process, exactly as
    /// `window_started_at` does.
    fn parse_windows_meta_with_starts(
        out: &str,
        start_of_pid: impl Fn(u32) -> Option<chrono::DateTime<chrono::Utc>>,
    ) -> (Vec<WindowMeta>, WindowStarts) {
        let mut metas = Vec::new();
        let mut starts = WindowStarts::new();
        for line in out.lines() {
            let mut it = line.splitn(6, PROBE_FIELD_SEP);
            let Some(name) = it.next() else { continue };
            let wid = it
                .next()
                .and_then(|w| w.strip_prefix('@'))
                .and_then(|n| n.parse().ok())
                .unwrap_or(u64::MAX);
            let mut option = || {
                it.next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            };
            let session = option();
            let agent_kind = option();
            let stamp = option();
            let pane_pid = option();
            let started = stamp
                .as_deref()
                .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
                .map(|at| at.with_timezone(&chrono::Utc))
                .or_else(|| {
                    pane_pid
                        .and_then(|pid| pid.parse().ok())
                        .and_then(&start_of_pid)
                });
            if let Some(started) = started {
                starts.insert(wid, started);
            }
            metas.push(WindowMeta {
                name: name.to_string(),
                wid,
                session,
                agent_kind,
            });
        }
        (metas, starts)
    }

    /// Stamps a known new window’s transcript identity by name, treating disappearance as a benign
    /// no-op.
    pub fn set_window_session(&self, window: &str, session_id: &str) -> Result<()> {
        let target = self.exact_target(window);
        self.run_allow_absent(&[
            "set-option",
            "-w",
            "-t",
            &target,
            "@repomon_session",
            session_id,
        ])?;
        Ok(())
    }

    /// Stamps transcript identity by non-recycled window ID so a reused slot name cannot inherit
    /// another session’s binding.
    pub fn set_window_session_by_id(&self, wid: u64, session_id: &str) -> Result<()> {
        let target = format!("@{wid}");
        self.run_allow_absent(&[
            "set-option",
            "-w",
            "-t",
            &target,
            "@repomon_session",
            session_id,
        ])?;
        Ok(())
    }

    /// Stamp `@repomon_agent_kind` on `window` by NAME - for callers that just created the
    /// window and know which agent kind runs in it (`agent.spawn`, `agent.adopt`).
    pub fn set_window_agent_kind(&self, window: &str, kind: &str) -> Result<()> {
        let target = self.exact_target(window);
        self.run_allow_absent(&[
            "set-option",
            "-w",
            "-t",
            &target,
            "@repomon_agent_kind",
            kind,
        ])?;
        Ok(())
    }

    /// Stamp `@repomon_agent_kind` by window ID (`@N`) - the overlay binder's write-back.
    pub fn set_window_agent_kind_by_id(&self, wid: u64, kind: &str) -> Result<()> {
        let target = format!("@{wid}");
        self.run_allow_absent(&[
            "set-option",
            "-w",
            "-t",
            &target,
            "@repomon_agent_kind",
            kind,
        ])?;
        Ok(())
    }

    /// [`lane_windows_in`] for metas: `lane`'s agent windows, in slot order.
    pub fn lane_windows_meta(metas: &[WindowMeta], lane: LaneId) -> Vec<WindowMeta> {
        let mut slots: Vec<(usize, WindowMeta)> = metas
            .iter()
            .filter_map(|m| {
                let (id, slot) = Self::parse_lane_window(&m.name)?;
                (id == lane).then(|| (slot, m.clone()))
            })
            .collect();
        slots.sort_by_key(|(s, _)| *s);
        slots.into_iter().map(|(_, m)| m).collect()
    }

    /// A convenience that reads a failed listing as "no". Anything that acts on the answer
    /// must use [`Self::has_named`], which keeps "could not tell" apart from "not there".
    pub fn has_window(&self, lane: LaneId) -> bool {
        self.has_named(&Self::window_name(lane)).unwrap_or(false)
    }

    /// Launch `command` for `lane` in `cwd` in the lane's first *free* agent slot - a running
    /// agent is never killed, so spawning again runs a second agent side by side. Returns the
    /// bare window name accepted by the named-window operations.
    pub fn spawn(&self, lane: LaneId, cwd: &Path, command: &str) -> Result<String> {
        let taken = self.windows_for(lane)?;
        // Allocate above the highest live slot to preserve spawn order across gaps, matching the
        // Windows allocator.
        let next = taken
            .last()
            .and_then(|name| Self::slot_of_window(name))
            .unwrap_or(0)
            + 1;
        let window = Self::slot_name(lane, next);
        let cwd = cwd.to_string_lossy();
        if self.session_exists() {
            // Detached creation preserves an attached human’s focused window.
            self.run(&[
                "new-window",
                "-d",
                "-t",
                &self.session,
                "-n",
                &window,
                "-c",
                &cwd,
                command,
            ])?;
        } else {
            // A roomy detached size so the agent renders wide (vs the 80×24 default).
            let cols = DEFAULT_PANE_COLS.to_string();
            let rows = DEFAULT_PANE_ROWS.to_string();
            self.run(&[
                "new-session",
                "-d",
                "-x",
                &cols,
                "-y",
                &rows,
                "-s",
                &self.session,
                "-n",
                &window,
                "-c",
                &cwd,
                command,
                KEEP_SERVER[0],
                KEEP_SERVER[1],
                KEEP_SERVER[2],
                KEEP_SERVER[3],
                KEEP_SERVER[4],
            ])?;
        }
        self.stamp_window_started(&window, chrono::Utc::now())?;
        self.configure();
        // A fresh window can inherit a tiny session grid; set a usable initial size before the
        // agent’s first paint.
        let _ = self.resize_named(&window, DEFAULT_PANE_COLS, DEFAULT_PANE_ROWS);
        Ok(window)
    }

    // Record a conservative creation boundary after tmux acknowledges the new window.
    // Pre-existing windows without this stamp keep unknown age across daemon upgrades.
    fn stamp_window_started(
        &self,
        window: &str,
        started: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        self.run_allow_absent(&[
            "set-option",
            "-w",
            "-t",
            &self.exact_target(window),
            "@repomon_started_at",
            &started.to_rfc3339(),
        ])?;
        Ok(())
    }

    /// Capture the pane's text, including ANSI color escapes (`-e`).
    pub fn capture(&self, lane: LaneId, lines: Option<u32>) -> Result<String> {
        self.capture_named(&Self::window_name(lane), lines)
    }

    /// Capture a specific agent window's pane text.
    pub fn capture_named(&self, window: &str, lines: Option<u32>) -> Result<String> {
        // No `has_named` preflight (which itself forked `has-session` + `list-windows`): capture
        // directly and let `run_allow_absent` map a vanished window to empty output. Each capture
        // is now ONE fork instead of three - the dominant streamer hot path.
        let target = self.exact_target(window);
        let start = lines.map(|n| format!("-{n}")).unwrap_or_default();
        let mut args = vec!["capture-pane", "-e", "-p", "-t", &target];
        if lines.is_some() {
            args.push("-S");
            args.push(&start);
        }
        self.run_allow_absent(&args)
    }

    /// The agent pane's cursor position `(col, row)`, 0-based from the top-left of the visible
    /// pane, when the app is actually showing a cursor (`cursor_flag`). `None` if the window is
    /// gone or the cursor is hidden. Used to draw the cursor in the mediated focus/insert view.
    pub fn cursor_named(&self, window: &str) -> Option<(u16, u16)> {
        let out = self
            .display_for_window(window, "#{cursor_x} #{cursor_y} #{cursor_flag}")
            .ok()??;
        let mut it = out.split_whitespace();
        let x: u16 = it.next()?.parse().ok()?;
        let y: u16 = it.next()?.parse().ok()?;
        let visible = it.next() == Some("1");
        visible.then_some((x, y))
    }

    /// [`Self::capture_named`] (visible pane) and [`Self::cursor_named`] from one tmux process
    /// instead of two: `capture-pane` then `display-message`, chained with `;`. The cursor line
    /// is the last line of the output and is checked against the window's name exactly as
    /// [`Self::display_for_window`] checks it, so a fallback answer about another pane is
    /// discarded. A vanished window reads as empty output and no cursor, as each half would.
    pub fn capture_with_cursor_named(&self, window: &str) -> Result<(String, Option<(u16, u16)>)> {
        let target = self.exact_target(window);
        let asked = format!(
            "#{{window_name}}{DISPLAY_FIELD_SEP}#{{cursor_x}} #{{cursor_y}} #{{cursor_flag}}"
        );
        let out = self.run_allow_absent(&[
            "capture-pane",
            "-e",
            "-p",
            "-t",
            &target,
            ";",
            "display-message",
            "-p",
            "-t",
            &target,
            &asked,
        ])?;
        Ok(Self::split_capture_and_cursor(&out, window))
    }

    /// Split a [`Self::capture_with_cursor_named`] reply into the capture, byte for byte as
    /// `capture-pane` printed it, and the cursor parsed from the final line.
    fn split_capture_and_cursor(out: &str, window: &str) -> (String, Option<(u16, u16)>) {
        let body = out.strip_suffix('\n').unwrap_or(out);
        let (capture, last) = match body.rsplit_once('\n') {
            Some((capture, last)) => (format!("{capture}\n"), last),
            None => (String::new(), body),
        };
        let cursor = Self::answer_for_window(last, window).and_then(|answer| {
            let mut it = answer.split_whitespace();
            let x: u16 = it.next()?.parse().ok()?;
            let y: u16 = it.next()?.parse().ok()?;
            (it.next() == Some("1")).then_some((x, y))
        });
        (capture, cursor)
    }

    /// The pane's current grid `(cols, rows)`, or `None` when the window is gone. Remote
    /// clients render their emulator at exactly this grid instead of resizing the real pane
    /// (which would squeeze a simultaneously attached TUI's view).
    pub fn size_named(&self, window: &str) -> Option<(u16, u16)> {
        let out = self
            .display_for_window(window, "#{pane_width} #{pane_height}")
            .ok()??;
        let mut it = out.split_whitespace();
        let cols: u16 = it.next()?.parse().ok()?;
        let rows: u16 = it.next()?.parse().ok()?;
        Some((cols, rows))
    }

    /// Resize a window to `cols × rows` so the mediated view's pane reflows to exactly the visible
    /// width (no right-edge clipping). `resize-window` sets the window's `window-size` to `manual`;
    /// [`follow_client_named`](Self::follow_client_named) restores client-follow before an attach.
    pub fn resize_named(&self, window: &str, cols: u16, rows: u16) -> Result<()> {
        let target = self.exact_target(window);
        let (cols, rows) = (cols.to_string(), rows.to_string());
        self.run_allow_absent(&["resize-window", "-t", &target, "-x", &cols, "-y", &rows])?;
        Ok(())
    }

    /// Let `window` follow the attaching client's size again (undoing `resize_named`'s manual
    /// size), so `tmux attach` renders the agent at the real terminal's full size.
    pub fn follow_client_named(&self, window: &str) -> Result<()> {
        let target = self.exact_target(window);
        self.run_allow_absent(&["set-window-option", "-t", &target, "window-size", "latest"])?;
        Ok(())
    }

    /// The pid of `window`'s pane process while that process is running.
    ///
    /// `None` for a pane whose process has exited: tmux still reports the old pid, and by the
    /// time a retained window is torn down that number may belong to an unrelated process,
    /// which must never be signalled in its place. The name check (see
    /// [`Self::display_for_window`]) keeps a missing window from resolving to another one.
    #[cfg(unix)]
    fn pane_pid(&self, window: &str) -> Option<u32> {
        let out = self
            .display_for_window(window, "#{pane_dead} #{pane_pid}")
            .ok()??;
        let (dead, pid) = out.trim().split_once(' ')?;
        if dead != "0" {
            return None;
        }
        pid.parse().ok()
    }

    /// Collect a process and all descendants using the platform's process table.
    #[cfg(unix)]
    fn process_tree(root: u32) -> Vec<u32> {
        fn children_of(pid: u32, out: &mut Vec<u32>) {
            let pid_arg = pid.to_string();
            let Ok(output) =
                output_with_deadline(Command::new("pgrep").args(["-P", &pid_arg]), PROBE_DEADLINE)
            else {
                return;
            };
            for child in String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| line.trim().parse::<u32>().ok())
            {
                out.push(child);
                children_of(child, out);
            }
        }

        let mut pids = vec![root];
        children_of(root, &mut pids);
        pids
    }

    /// Signal descendants while the pane tree is still discoverable because killing its shell alone
    /// can leave surviving CLI children.
    fn terminate_pane_processes(&self, window: &str) {
        #[cfg(unix)]
        {
            if let Some(root) = self.pane_pid(window) {
                // Children first: the pane shell should not disappear before its descendants have
                // received the explicit termination signal.
                for pid in Self::process_tree(root).into_iter().rev() {
                    // The system call directly: forking `kill` once per process only to make
                    // the same call is a fork a busy machine may not have to spare.
                    // Never 0 or 1: to `kill`, 0 is this daemon's own process group.
                    if let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 1) {
                        unsafe { libc::kill(pid, libc::SIGTERM) };
                    }
                }
            }
        }

        #[cfg(not(unix))]
        let _ = window;
    }

    /// Whether `window`'s app is on the *alternate screen* - i.e. a full-screen TUI (Claude, vim, …)
    /// that owns its own scrollback. `false` for a plain shell (whose scrollback lives in tmux).
    pub fn alternate_on_named(&self, window: &str) -> bool {
        self.display_for_window(window, "#{alternate_on}")
            .ok()
            .flatten()
            .is_some_and(|s| s.trim() == "1")
    }

    /// Forward `ticks` mouse-wheel scroll events to `window`'s app, so a full-screen agent scrolls
    /// its own history (the mediated pane can't otherwise - alternate-screen apps keep no tmux
    /// scrollback). Sends SGR wheel sequences (button 64 = up, 65 = down) at the pointer cell.
    pub fn scroll_wheel_named(&self, window: &str, event: ScrollEvent) -> Result<()> {
        self.scroll_if_active_named(window, event).map(|_| ())
    }

    /// Snapshot the actual pane, alternate-screen state and mouse encoding in one probe.
    /// A window's active pane or the application's modes may change between gestures.
    pub fn scroll_if_active_named(&self, window: &str, mut event: ScrollEvent) -> Result<bool> {
        if event.ticks == 0 {
            return Ok(false);
        }
        // A wheel event meant for a window that is gone must not be typed into another pane.
        let Some(state) = self.display_for_window(
            window,
            "#{pane_id}|#{alternate_on}|#{mouse_standard_flag}|#{mouse_button_flag}|#{mouse_any_flag}|#{mouse_sgr_flag}|#{mouse_utf8_flag}|#{pane_width}|#{pane_height}|#{pane_in_mode}",
        )?
        else {
            return Ok(false);
        };
        let fields: Vec<_> = state.trim().split('|').collect();
        if fields.len() != 10
            || fields[1] != "1"
            || fields[9] != "0"
            || !fields[2..5].contains(&"1")
        {
            return Ok(false);
        }
        let pane = fields[0];
        if pane
            .strip_prefix('%')
            .is_none_or(|id| id.parse::<u64>().is_err())
        {
            return Ok(false);
        }
        let cols: u16 = fields[7].parse().unwrap_or(1);
        let rows: u16 = fields[8].parse().unwrap_or(1);
        event.col = event.col.clamp(1, cols.max(1));
        event.row = event.row.clamp(1, rows.max(1));
        let button = if event.up { 64u16 } else { 65 };
        let sequence = if fields[5] == "1" {
            format!("\x1b[<{button};{};{}M", event.col, event.row).into_bytes()
        } else if fields[6] == "1" {
            let mut sequence = String::from("\x1b[M");
            for value in [
                button + 32,
                event.col.min(2015) + 32,
                event.row.min(2015) + 32,
            ] {
                sequence.push(char::from_u32(value.into()).expect("bounded mouse coordinate"));
            }
            sequence.into_bytes()
        } else {
            vec![
                27,
                b'[',
                b'M',
                (button + 32) as u8,
                (event.col.min(223) + 32) as u8,
                (event.row.min(223) + 32) as u8,
            ]
        };
        // Hex input preserves legacy non-UTF8 coordinate bytes. Pin to the probed pane id,
        // not the window's possibly changed active pane. Target loss is an error, not success.
        let hex: Vec<_> = sequence
            .repeat(event.ticks.min(40) as usize)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut args = vec!["send-keys", "-t", pane, "-H"];
        args.extend(hex.iter().map(String::as_str));
        self.run(&args)?;
        Ok(true)
    }

    /// Streams raw pane output to an existing FIFO, replacing any previous pipe; open the reader
    /// first because a blocked FIFO open stalls pane output.
    pub fn pipe_pane_named(&self, window: &str, fifo: &Path) -> Result<()> {
        let target = self.exact_target(window);
        let cmd = format!("cat > {}", shell_quote(&fifo.to_string_lossy()));
        self.run(&["pipe-pane", "-t", &target, &cmd])?;
        Ok(())
    }

    /// Stop streaming `window`'s output (tmux's no-command `pipe-pane` form). Benign when the
    /// window - or the whole server - is already gone.
    pub fn pipe_pane_off_named(&self, window: &str) -> Result<()> {
        let target = self.exact_target(window);
        self.run_allow_absent(&["pipe-pane", "-t", &target])?;
        Ok(())
    }

    /// Send a literal string (no trailing Enter) - one keystroke's worth of input.
    pub fn send_literal(&self, lane: LaneId, text: &str) -> Result<()> {
        self.send_literal_named(&Self::window_name(lane), text)
    }

    pub fn send_literal_named(&self, window: &str, text: &str) -> Result<()> {
        tracing::debug!(target: "repomon::tmuxwrite", window = %window, op = "send-literal", text = %text.chars().take(60).collect::<String>(), "tmux write");
        if text.len() >= 1024 || text.contains('\n') {
            return self.paste_text_named(window, text);
        }
        self.run(&send_literal_args(&self.exact_target(window), text))?;
        Ok(())
    }

    /// Deliver a single bracketed paste without Enter. Unique buffers avoid concurrent sends
    /// sharing or overwriting tmux's default clipboard buffer.
    pub fn paste_text_named(&self, window: &str, text: &str) -> Result<()> {
        static NEXT_PASTE: AtomicU64 = AtomicU64::new(0);
        let buffer = format!(
            "repomon-{}-{}",
            std::process::id(),
            NEXT_PASTE.fetch_add(1, Ordering::Relaxed)
        );
        self.state().ensure(&tmux_program(), &self.session, false)?;
        let args = ["load-buffer", "-b", &buffer, "-"];
        let mut cmd = Command::new(tmux_program());
        cmd.args(self.full_args(&args));
        // Bounded like every other tmux write: a server that never reads the buffer must not
        // hold this sender, and the window's whole input queue behind it, forever.
        let loaded = output_with_deadline_and_stdin(
            &mut cmd,
            text.as_bytes(),
            super::tmux_socket::deadline_for(&args),
        );
        let result = loaded.and_then(|output| {
            if !output.status.success() {
                return Err(Error::Agent(format!(
                    "tmux load-buffer failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
            self.run(&[
                "paste-buffer",
                "-p",
                "-d",
                "-r",
                "-b",
                &buffer,
                "-t",
                &self.exact_target(window),
            ])
            .map(|_| ())
        });
        if result.is_err() {
            let _ = self.run(&["delete-buffer", "-b", &buffer]);
        }
        result
    }

    /// Type `text` into the agent and press Enter.
    pub fn send_text(&self, lane: LaneId, text: &str) -> Result<()> {
        self.send_text_named(&Self::window_name(lane), text)
    }

    pub fn send_text_named(&self, window: &str, text: &str) -> Result<()> {
        tracing::debug!(target: "repomon::tmuxwrite", window = %window, op = "send-text", text = %text.chars().take(60).collect::<String>(), "tmux write");
        let target = self.exact_target(window);
        if super::conversation::is_slash_command(text) {
            // Paste mode can turn a CLI command into literal prompt text. Commands must take
            // the same key path as typing them in the native composer.
            self.send_literal_named(window, text.trim())?;
        } else {
            self.paste_text_named(window, text)?;
        }
        // Allow the paste-burst detector to settle before Enter so the agent treats it as
        // submission rather than pasted text.
        std::thread::sleep(std::time::Duration::from_millis(80));
        self.run(&["send-keys", "-t", &target, "Enter"])?;
        Ok(())
    }

    /// Send a raw key (e.g. `C-c`) to the agent.
    pub fn send_key(&self, lane: LaneId, key: &str) -> Result<()> {
        self.send_key_named(&Self::window_name(lane), key)
    }

    pub fn send_key_named(&self, window: &str, key: &str) -> Result<()> {
        tracing::debug!(target: "repomon::tmuxwrite", window = %window, op = "send-key", key = %key, "tmux write");
        self.run(&send_key_args(&self.exact_target(window), key))?;
        Ok(())
    }

    /// Terminate the agent's first-slot window.
    pub fn kill(&self, lane: LaneId) -> Result<()> {
        self.kill_named(&Self::window_name(lane))
    }

    /// Make the attached experience feel like a native terminal: mouse on (wheel scroll +
    /// drag-select), system-clipboard passthrough, and drag-select copies to the clipboard.
    /// Server-global, so calling it once per session creation is enough (idempotent).
    pub fn configure(&self) {
        let commands = Self::configure_commands(crate::clipboard::copy_pipe_command().as_deref());
        // One tmux process for the whole list instead of one per option: this runs on every
        // spawn, and each process is a fork the machine may be too busy to give.
        let mut chained: Vec<&str> = Vec::new();
        for (index, command) in commands.iter().enumerate() {
            if index > 0 {
                chained.push(";");
            }
            chained.extend(command.iter().map(String::as_str));
        }
        if self.run(&chained).is_ok() {
            return;
        }
        // tmux abandons a sequence at its first failing command. Apply them one at a time so a
        // single rejected option cannot cost the rest.
        for command in &commands {
            let args: Vec<&str> = command.iter().map(String::as_str).collect();
            let _ = self.run(&args);
        }
    }

    /// The server-wide options and key bindings [`Self::configure`] applies, one command each.
    fn configure_commands(copy_pipe: Option<&str>) -> Vec<Vec<String>> {
        let mut commands: Vec<Vec<&str>> = vec![
            // Keep the server alive through transient periods with no windows, including probe
            // teardown.
            vec!["set", "-g", "exit-empty", "off"],
            vec!["set", "-g", "mouse", "on"],
            vec!["set", "-g", "set-clipboard", "on"],
            // History deep enough to scroll back through a long plan.
            vec!["set", "-g", "history-limit", "50000"],
        ];
        // Drag-select pipes into the platform clipboard tool when one exists; otherwise fall
        // back to tmux's own buffer, which `set-clipboard on` above still forwards to the
        // terminal's clipboard via OSC52 on modern emulators.
        for table in ["copy-mode", "copy-mode-vi"] {
            let mut bind = vec!["bind", "-T", table, "MouseDragEnd1Pane", "send", "-X"];
            match copy_pipe {
                Some(pipe) => bind.extend(["copy-pipe-and-cancel", pipe]),
                None => bind.push("copy-selection-and-cancel"),
            }
            commands.push(bind);
        }
        commands.extend([
            // A thin status bar that always shows the way back, so detaching is discoverable.
            vec!["set", "-g", "status", "on"],
            vec!["set", "-g", "status-interval", "0"], // static → no idle redraw
            vec!["set", "-g", "status-style", "bg=colour236,fg=colour250"],
            vec!["set", "-g", "status-left", "#[bold] repomon #[nobold]"],
            vec!["set", "-g", "status-left-length", "20"],
            vec![
                "set",
                "-g",
                "status-right",
                "#[reverse] F12 #[noreverse] or #[reverse] ^B d #[noreverse] back to repomon ",
            ],
            vec!["set", "-g", "status-right-length", "60"],
            // Detach keys: F12 leaves with one press (root table); prefix-d is the tmux default;
            // prefix-q is an easy mnemonic. Detach leaves the agent running in the background.
            vec!["bind", "-n", "F12", "detach-client"],
            vec!["bind", "q", "detach-client"],
        ]);
        commands
            .into_iter()
            .map(|command| command.into_iter().map(String::from).collect())
            .collect()
    }

    /// The `session:window` target for an arbitrary named window (e.g. a terminal).
    pub fn target_named(&self, name: &str) -> String {
        format!("{}:{}", self.session, name)
    }

    /// Is there a window with this exact name? `Err` means the listing failed or timed out,
    /// which says nothing about the window.
    pub fn has_named(&self, name: &str) -> Result<bool> {
        Ok(self.list_windows()?.iter().any(|x| x == name))
    }

    /// Open a plain interactive shell in `cwd` as a named window (no agent); returns its
    /// target. tmux runs the user's default shell when no command is given.
    pub fn open_named(&self, name: &str, cwd: &Path) -> Result<String> {
        let cwd = cwd.to_string_lossy();
        if self.session_exists() {
            // `-d`: spawn out of the way so opening a terminal never steals an attached client's
            // active window (see `spawn`).
            self.run(&[
                "new-window",
                "-d",
                "-t",
                &self.session,
                "-n",
                name,
                "-c",
                &cwd,
            ])?;
        } else {
            self.run(&[
                "new-session",
                "-d",
                "-x",
                "220",
                "-y",
                "50",
                "-s",
                &self.session,
                "-n",
                name,
                "-c",
                &cwd,
                KEEP_SERVER[0],
                KEEP_SERVER[1],
                KEEP_SERVER[2],
                KEEP_SERVER[3],
                KEEP_SERVER[4],
            ])?;
        }
        self.stamp_window_started(name, chrono::Utc::now())?;
        self.configure();
        Ok(self.target_named(name))
    }

    /// Launches a caller-named window and returns its exact target, allowing probes outside the
    /// managed lane namespace.
    pub fn spawn_named(&self, name: &str, cwd: &Path, command: &str) -> Result<String> {
        let cwd = cwd.to_string_lossy();
        if self.session_exists() {
            // Spawn probes detached so creation and teardown cannot change an attached client’s
            // focus.
            self.run(&[
                "new-window",
                "-d",
                "-t",
                &self.session,
                "-n",
                name,
                "-c",
                &cwd,
                command,
            ])?;
        } else {
            self.run(&[
                "new-session",
                "-d",
                "-x",
                "220",
                "-y",
                "50",
                "-s",
                &self.session,
                "-n",
                name,
                "-c",
                &cwd,
                command,
                KEEP_SERVER[0],
                KEEP_SERVER[1],
                KEEP_SERVER[2],
                KEEP_SERVER[3],
                KEEP_SERVER[4],
            ])?;
        }
        self.stamp_window_started(name, chrono::Utc::now())?;
        self.configure();
        Ok(self.exact_target(name))
    }

    /// Terminate a named window (an agent slot or a terminal). Exact-match target, so killing
    /// `lane-1` can't take out `lane-1-2`. Signal the pane process tree first so a CLI child
    /// cannot survive the window and become an orphan reparented to PID 1.
    pub fn kill_named(&self, name: &str) -> Result<()> {
        self.terminate_pane_processes(name);
        tracing::debug!(target: "repomon::tmuxwrite", window = %name, op = "kill-window", "tmux write");
        // Signalling the pane root can make the shell exit before tmux processes this command;
        // that is already a successful teardown, so treat a vanished window as benign here.
        self.run_allow_absent(&["kill-window", "-t", &self.exact_target(name)])?;
        Ok(())
    }
}

/// Single-quote a string for safe inclusion in a shell command.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Marks tmux inapplicable on Windows, where the bundled ConPTY host provides the agent runtime.
pub fn tmux_doctor_for_platform(
    platform: crate::model::DoctorPlatform,
    mut raw: crate::model::TmuxDoctorInfo,
) -> crate::model::TmuxDoctorInfo {
    raw.not_applicable = platform == crate::model::DoctorPlatform::Windows;
    raw
}

/// Environment variables that carry bearer credentials and should not appear in `ps` / `argv`
/// or tmux's `pane_start_command`.
fn is_secret_env(key: &str) -> bool {
    matches!(
        key,
        "REPOMON_MCP_CONTROLLER_TOKEN" | "REPOMON_MCP_IDENTITY_TOKEN"
    )
}

/// Runtime directory holding short-lived `0o600` secret env files for spawned panes.
#[cfg(unix)]
fn secret_env_dir() -> PathBuf {
    crate::config::data_dir().join("run").join("env")
}

#[cfg(unix)]
fn secret_env_pairs(spec: &SpawnSpec) -> Vec<(&str, &str)> {
    spec.env
        .iter()
        .filter(|(k, v)| is_secret_env(k) && !v.is_empty())
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect()
}

#[cfg(unix)]
fn secret_env_path_in(dir: &Path, secrets: &[(&str, &str)]) -> PathBuf {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    for (k, v) in secrets {
        hasher.update((k.len() as u64).to_le_bytes());
        hasher.update(k.as_bytes());
        hasher.update((v.len() as u64).to_le_bytes());
        hasher.update(v.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(24);
    for b in &digest[..12] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    dir.join(format!("env-{hex}.sh"))
}

/// Write secret environment assignments to an owner-only (`0o600`) temporary shell snippet that
/// the pane sources and unlinks immediately, keeping credentials out of process command lines.
#[cfg(unix)]
fn write_secret_env_file(secrets: &[(&str, &str)]) -> std::io::Result<std::path::PathBuf> {
    let dir = secret_env_dir();
    crate::private_fs::create_dir_all(&dir)?;
    let _ = crate::private_fs::restrict_dir(&dir);
    let path = secret_env_path_in(&dir, secrets);
    let mut body = String::new();
    for (k, v) in secrets {
        body.push_str("export ");
        body.push_str(k);
        body.push('=');
        body.push_str(&shell_quote(v));
        body.push('\n');
    }
    // Remove any leftover file at the deterministic path so retries do not hit AlreadyExists,
    // while still creating exclusively with O_NOFOLLOW and mode 0o600.
    let _ = std::fs::remove_file(&path);
    let mut file = crate::private_fs::create_new(&path)?;
    use std::io::Write;
    file.write_all(body.as_bytes())?;
    Ok(path)
}

fn remove_secret_env_file(path: Option<&Path>) {
    #[cfg(unix)]
    if let Some(path) = path {
        let _ = std::fs::remove_file(path);
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Render the configured shell fragment with quoted arguments and environment assignments,
/// returning any secret env file created so callers can unlink it if spawn fails before launch.
fn render_spawn_command_with_secret_file(spec: &SpawnSpec) -> (String, Option<PathBuf>) {
    let mut inline_env = Vec::new();
    let mut secret_env = Vec::new();
    for (k, v) in &spec.env {
        if cfg!(unix) && is_secret_env(k) && !v.is_empty() {
            secret_env.push((k.as_str(), v.as_str()));
        } else {
            inline_env.push((k.as_str(), v.as_str()));
        }
    }

    let mut cmd = String::new();
    #[allow(unused_mut)]
    let mut secret_file = None;
    #[cfg(unix)]
    if !secret_env.is_empty() {
        match write_secret_env_file(&secret_env) {
            Ok(env_file) => {
                let quoted = shell_quote(&env_file.to_string_lossy());
                cmd.push_str(&format!(". {quoted}; rm -f {quoted}; exec "));
                secret_file = Some(env_file);
            }
            Err(_) => {
                // Fallback if the runtime directory cannot be written (e.g., restricted tests).
                inline_env.extend(secret_env);
            }
        }
    }
    cmd.push_str("env -u NO_COLOR ");
    for (k, v) in inline_env {
        cmd.push_str(k);
        cmd.push('=');
        cmd.push_str(&shell_quote(v));
        cmd.push(' ');
    }
    cmd.push_str(&spec.program);
    for a in &spec.args {
        cmd.push(' ');
        cmd.push_str(&shell_quote(a));
    }
    (cmd, secret_file)
}

/// Render the configured shell fragment with quoted arguments and environment assignments,
/// unsetting ambient NO_COLOR so spawned agents retain color unless explicitly overridden.
#[cfg(test)]
fn render_spawn_command(spec: &SpawnSpec) -> String {
    render_spawn_command_with_secret_file(spec).0
}

/// Remove any deterministic secret env file created for `spec`.
pub fn cleanup_secret_env_for_spec(spec: &SpawnSpec) {
    #[cfg(unix)]
    {
        let secrets = secret_env_pairs(spec);
        if !secrets.is_empty() {
            let path = secret_env_path_in(&secret_env_dir(), &secrets);
            let _ = std::fs::remove_file(path);
        }
    }
    #[cfg(not(unix))]
    let _ = spec;
}

#[cfg(unix)]
const SECRET_ENV_SWEEP_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(300);

#[cfg(unix)]
fn sweep_secret_env_dir_in(dir: &Path, min_age: std::time::Duration, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(name.starts_with("env-") && name.ends_with(".sh")) {
            continue;
        }
        let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if now.duration_since(mtime).is_ok_and(|age| age >= min_age) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Remove stale `env-*.sh` secret files left in the runtime env directory by crashed spawns.
pub fn sweep_secret_env_dir() {
    #[cfg(unix)]
    sweep_secret_env_dir_in(
        &secret_env_dir(),
        SECRET_ENV_SWEEP_MIN_AGE,
        std::time::SystemTime::now(),
    );
}

/// Monotonic identity for control clients, guarding an old reader's EOF cleanup from removing a
/// replacement stream for the same window.
static NEXT_STREAM_TAG: AtomicU64 = AtomicU64::new(0);

fn decode_control_output(value: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut index = 0;
    while index < value.len() {
        if value[index] != b'\\' {
            decoded.push(value[index]);
            index += 1;
            continue;
        }
        let digits = value.get(index + 1..index + 4)?;
        if !digits.iter().all(|byte| (b'0'..=b'7').contains(byte)) {
            return None;
        }
        let value = u16::from(digits[0] - b'0') * 64
            + u16::from(digits[1] - b'0') * 8
            + u16::from(digits[2] - b'0');
        decoded.push(u8::try_from(value).ok()?);
        index += 4;
    }
    Some(decoded)
}

fn control_layout_grid(layout: &str) -> Option<(u16, u16)> {
    let dimensions = layout.split(',').nth(1)?;
    let (cols, rows) = dimensions.split_once('x')?;
    Some((cols.parse().ok()?, rows.parse().ok()?))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ControlEvent {
    Stream(ByteStreamEvent),
    Closed,
}

fn parse_control_event(line: &[u8], window_id: &str, pane_id: &str) -> Option<ControlEvent> {
    if let Some(rest) = line.strip_prefix(b"%output ") {
        let split = rest.iter().position(|byte| *byte == b' ')?;
        if &rest[..split] != pane_id.as_bytes() {
            return None;
        }
        return decode_control_output(&rest[split + 1..])
            .map(ByteStreamEvent::Bytes)
            .map(ControlEvent::Stream);
    }
    let text = std::str::from_utf8(line).ok()?;
    if ["%unlinked-window-close ", "%window-close "]
        .iter()
        .any(|prefix| {
            text.strip_prefix(prefix)
                .and_then(|rest| rest.split_whitespace().next())
                == Some(window_id)
        })
    {
        return Some(ControlEvent::Closed);
    }
    let rest = text.strip_prefix("%layout-change ")?;
    let mut fields = rest.split_whitespace();
    if fields.next()? != window_id {
        return None;
    }
    let (cols, rows) = control_layout_grid(fields.next()?)?;
    Some(ControlEvent::Stream(ByteStreamEvent::Grid { cols, rows }))
}

pub(super) fn process_fingerprint(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = stat.rsplit_once(") ")?.1;
        // `/proc/<pid>/stat` field 22 is starttime; after the comm field, field 3 is index 0.
        after_comm.split_whitespace().nth(19).map(str::to_string)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let output = output_with_deadline(
            Command::new("ps").args(["-p", &pid.to_string(), "-o", "lstart="]),
            PROBE_DEADLINE,
        )
        .ok()?;
        String::from_utf8(output.stdout)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// [`process_fingerprint`] for a process that is still running, and whether it is running.
///
/// An exited tmux server that nothing has reaped (a container with no reaping init) keeps its
/// pid and its start time for good, so the plain fingerprint calls it alive. Socket recovery
/// then waits forever on a server that will never answer and refuses to start another. Linux
/// reports the state beside the start time; elsewhere init reaps and the question does not arise.
pub(super) fn running_process_fingerprint(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut fields = stat.rsplit_once(") ")?.1.split_whitespace();
        // Field 3 (the first after the comm) is the state; field 22 is the start time.
        if fields.next()?.starts_with('Z') {
            return None;
        }
        fields.nth(18).map(str::to_string)
    }
    #[cfg(not(target_os = "linux"))]
    {
        process_fingerprint(pid)
    }
}

/// The scheduler state of `pid` (`R`, `S`, `Z`, …), or `None` when there is no such process.
#[cfg(all(unix, test))]
pub(super) fn process_state(pid: u32) -> Option<String> {
    probe_process_state(pid).ok().flatten()
}

/// [`process_state`] that keeps "the probe failed" apart from "there is no such process".
#[cfg(unix)]
fn probe_process_state(pid: u32) -> Result<Option<String>> {
    #[cfg(target_os = "linux")]
    {
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::Io(error)),
        };
        // `/proc/<pid>/stat` field 3 is the state, the first field after the parenthesised comm.
        Ok(stat
            .rsplit_once(") ")
            .and_then(|(_, after_comm)| after_comm.split_whitespace().next().map(str::to_string)))
    }

    #[cfg(not(target_os = "linux"))]
    {
        let output = output_with_deadline(
            Command::new("ps").args(["-p", &pid.to_string(), "-o", "stat="]),
            PROBE_DEADLINE,
        )?;
        Ok(String::from_utf8(output.stdout)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()))
    }
}

/// Is `pid` a running process, as opposed to absent or a zombie waiting to be reaped?
///
/// `kill -0` and [`process_fingerprint`] both answer yes for a zombie: the pid is still in the
/// table, and on Linux `/proc/<pid>/stat` survives the exit with its starttime unchanged.
///
/// A probe that could not run (no process slot, or past its deadline on a starved machine) is
/// not evidence of death, so that case falls back to whether the pid exists at all.
#[cfg(unix)]
pub(super) fn process_is_alive(pid: u32) -> bool {
    match probe_process_state(pid) {
        Ok(state) => state.is_some_and(|state| !state.starts_with('Z')),
        Err(_) => {
            (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }
}

/// Has the process fingerprinted as `(pid, start)` finished?
///
/// There are two ways to finish, and a fixture that waits on only the first waits forever. The
/// pid may be gone, or reused by something else, which the fingerprint catches. Or the process
/// exited and nothing reaped it: only PID 1 reaps an orphaned daemon such as a tmux server, so
/// under an init-less container it keeps its pid and its starttime for the rest of the run.
#[cfg(all(unix, any(test, feature = "test-support")))]
pub(super) fn process_finished(pid: u32, start: &str) -> bool {
    process_fingerprint(pid).as_deref() != Some(start) || !process_is_alive(pid)
}

/// Return the OS process start time used as a conservative lower bound for window age.
/// A pane replacement produces a new PID and therefore a new boundary.
pub(super) fn process_start_time(pid: u32) -> Option<chrono::DateTime<chrono::Utc>> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let ticks: u64 = stat
            .rsplit_once(") ")?
            .1
            .split_whitespace()
            .nth(19)?
            .parse()
            .ok()?;
        // Linux exposes process start ticks in USER_HZ; query it instead of assuming the
        // kernel's common 100 Hz default.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let hz = u64::try_from(hz).ok().filter(|hz| *hz > 0)?;
        let boot = std::fs::read_to_string("/proc/stat")
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("btime ")?.trim().parse::<i64>().ok())?;
        chrono::DateTime::from_timestamp(boot, 0).and_then(|at| {
            at.checked_add_signed(chrono::Duration::milliseconds((ticks * 1000 / hz) as i64))
        })
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use chrono::{Local, NaiveDateTime, TimeZone};

        let output = output_with_deadline(
            Command::new("ps").args(["-p", &pid.to_string(), "-o", "lstart="]),
            PROBE_DEADLINE,
        )
        .ok()?;
        let raw = String::from_utf8(output.stdout).ok()?.trim().to_string();
        let naive = NaiveDateTime::parse_from_str(&raw, "%a %b %e %H:%M:%S %Y").ok()?;
        Local
            .from_local_datetime(&naive)
            .single()
            .map(|at| at.with_timezone(&chrono::Utc))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

impl SessionBackend for TmuxRuntime {
    fn maintain_socket(&self) -> Result<()> {
        self.state().ensure(&tmux_program(), &self.session, false)?;
        Ok(())
    }

    fn paste_text_named(&self, window: &str, text: &str) -> Result<()> {
        TmuxRuntime::paste_text_named(self, window, text)
    }

    fn available(&self) -> bool {
        TmuxRuntime::available()
    }

    fn label(&self) -> String {
        self.session.clone()
    }

    fn session_exists(&self) -> bool {
        TmuxRuntime::session_exists(self)
    }

    fn claim_or_verify_owner(&self, me: &str) -> OwnerState {
        if TmuxRuntime::claim_or_verify_owner(self, me) {
            OwnerState::Owned
        } else {
            OwnerState::OwnedByOther
        }
    }

    fn list_windows(&self) -> Result<Vec<String>> {
        TmuxRuntime::list_windows(self)
    }

    fn window_process_fingerprint(&self, window: &str) -> Result<Option<String>> {
        TmuxRuntime::window_process_fingerprint(self, window)
    }

    fn window_started_at(&self, window: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        // The stamp and the pane pid in one question, about this window and no other.
        let answer = self
            .display_for_window(
                window,
                &format!("#{{@repomon_started_at}}{DISPLAY_FIELD_SEP}#{{pane_pid}}"),
            )
            .ok()??;
        let (stamp, pid) = answer.split_once(DISPLAY_FIELD_SEP)?;
        if let Ok(at) = chrono::DateTime::parse_from_rfc3339(stamp.trim()) {
            return Some(at.with_timezone(&chrono::Utc));
        }
        process_start_time(pid.trim().parse().ok()?)
    }

    fn list_windows_meta(&self) -> Result<Vec<WindowMeta>> {
        TmuxRuntime::list_windows_meta(self)
    }

    fn list_windows_meta_with_starts(&self) -> Result<(Vec<WindowMeta>, WindowStarts)> {
        TmuxRuntime::list_windows_meta_with_starts(self)
    }

    fn set_window_session(&self, window: &str, session_id: &str) -> Result<()> {
        TmuxRuntime::set_window_session(self, window, session_id)
    }

    fn set_window_session_by_id(&self, wid: u64, session_id: &str) -> Result<()> {
        TmuxRuntime::set_window_session_by_id(self, wid, session_id)
    }

    fn set_window_agent_kind(&self, window: &str, kind: &str) -> Result<()> {
        TmuxRuntime::set_window_agent_kind(self, window, kind)
    }

    fn set_window_agent_kind_by_id(&self, wid: u64, kind: &str) -> Result<()> {
        TmuxRuntime::set_window_agent_kind_by_id(self, wid, kind)
    }

    fn list_windows_with_activity(&self) -> Result<Vec<WindowActivity>> {
        Ok(TmuxRuntime::list_windows_with_activity(self)?
            .into_iter()
            .map(|(name, cwd, last_activity)| WindowActivity {
                name,
                cwd,
                last_activity,
            })
            .collect())
    }

    fn spawn(&self, lane: LaneId, spec: &SpawnSpec) -> Result<String> {
        let (cmd, secret_file) = render_spawn_command_with_secret_file(spec);
        let result = TmuxRuntime::spawn(self, lane, &spec.cwd, &cmd);
        if result.is_err() {
            remove_secret_env_file(secret_file.as_deref());
        }
        result
    }

    fn spawn_for_launch(&self, lane: LaneId, spec: &SpawnSpec) -> Result<String> {
        // Hold the pane until output retention is enabled, before the agent can exit.
        let window = TmuxRuntime::spawn(self, lane, &spec.cwd, "exec sleep 86400")?;
        let target = self.exact_target(&window);
        let mut secret_file = None;
        let result = self
            .run(&["set-option", "-p", "-t", &target, "remain-on-exit", "on"])
            .and_then(|_| {
                let (cmd, file) = render_spawn_command_with_secret_file(spec);
                secret_file = file;
                self.run(&[
                    "respawn-pane",
                    "-k",
                    "-t",
                    &target,
                    "-c",
                    &spec.cwd.to_string_lossy(),
                    &cmd,
                ])
            });
        if let Err(error) = result {
            remove_secret_env_file(secret_file.as_deref());
            let _ = self.kill_named(&window);
            return Err(error);
        }
        Ok(window)
    }

    fn finish_launch(&self, window: &str) -> Result<()> {
        self.run(&[
            "set-option",
            "-pu",
            "-t",
            &self.exact_target(window),
            "remain-on-exit",
        ])?;
        Ok(())
    }

    fn window_is_alive(&self, window: &str) -> Result<bool> {
        // No such window is a real answer (not alive). An answer about another window is not.
        let Some(out) = self.display_for_window(window, "#{pane_dead} #{pane_pid}")? else {
            return Ok(false);
        };
        let mut fields = out.split_whitespace();
        if fields.next() != Some("0") {
            return Ok(false);
        }
        let Some(pid) = fields.next().and_then(|pid| pid.parse::<u32>().ok()) else {
            return Ok(false);
        };
        #[cfg(unix)]
        return Ok(process_is_alive(pid));
        #[cfg(not(unix))]
        Ok(pid > 0)
    }

    fn spawn_named(&self, window: &str, spec: &SpawnSpec) -> Result<String> {
        let (cmd, secret_file) = render_spawn_command_with_secret_file(spec);
        let result = TmuxRuntime::spawn_named(self, window, &spec.cwd, &cmd);
        if result.is_err() {
            remove_secret_env_file(secret_file.as_deref());
        }
        result
    }

    fn open_named(&self, window: &str, cwd: &Path) -> Result<String> {
        TmuxRuntime::open_named(self, window, cwd)
    }

    fn capture_named(&self, window: &str, opts: CaptureOpts) -> Result<String> {
        TmuxRuntime::capture_named(self, window, opts.last_lines)
    }

    fn cursor_named(&self, window: &str) -> Option<Cursor> {
        TmuxRuntime::cursor_named(self, window).map(|(col, row)| Cursor { col, row })
    }

    fn capture_with_cursor_named(
        &self,
        window: &str,
        opts: CaptureOpts,
    ) -> Result<(String, Option<Cursor>)> {
        if opts.last_lines.is_some() {
            let content = TmuxRuntime::capture_named(self, window, opts.last_lines)?;
            return Ok((content, SessionBackend::cursor_named(self, window)));
        }
        let (content, cursor) = TmuxRuntime::capture_with_cursor_named(self, window)?;
        Ok((content, cursor.map(|(col, row)| Cursor { col, row })))
    }

    fn size_named(&self, window: &str) -> Option<(u16, u16)> {
        TmuxRuntime::size_named(self, window)
    }

    fn resize_named(&self, window: &str, cols: u16, rows: u16) -> Result<()> {
        TmuxRuntime::resize_named(self, window, cols, rows)
    }

    fn follow_client_named(&self, window: &str) -> Result<()> {
        TmuxRuntime::follow_client_named(self, window)
    }

    fn alternate_on_named(&self, window: &str) -> bool {
        TmuxRuntime::alternate_on_named(self, window)
    }

    fn scroll_wheel_named(&self, window: &str, event: ScrollEvent) -> Result<()> {
        TmuxRuntime::scroll_wheel_named(self, window, event)
    }
    fn scroll_if_active_named(&self, window: &str, event: ScrollEvent) -> Result<bool> {
        TmuxRuntime::scroll_if_active_named(self, window, event)
    }

    fn send_literal_named(&self, window: &str, text: &str) -> Result<()> {
        TmuxRuntime::send_literal_named(self, window, text)
    }

    fn send_text_named(&self, window: &str, text: &str) -> Result<()> {
        TmuxRuntime::send_text_named(self, window, text)
    }

    fn send_key_named(&self, window: &str, key: &str) -> Result<()> {
        TmuxRuntime::send_key_named(self, window, key)
    }

    fn kill_named(&self, window: &str) -> Result<()> {
        TmuxRuntime::kill_named(self, window)
    }

    fn configure(&self) {
        TmuxRuntime::configure(self)
    }

    fn target_named(&self, window: &str) -> String {
        TmuxRuntime::target_named(self, window)
    }

    fn exact_target_named(&self, window: &str) -> String {
        self.exact_target(window)
    }

    fn attach_command(&self, target: &str) -> AttachCommand {
        AttachCommand {
            program: tmux_program().to_string_lossy().into_owned(),
            args: vec![
                "-S".to_string(),
                self.socket_path().to_string_lossy().into_owned(),
                "attach".to_string(),
                "-t".to_string(),
                target.to_string(),
            ],
        }
    }

    /// Observe grid and output changes on one ordered control stream without participating in
    /// pane-size arbitration.
    fn open_byte_stream(&self, window: &str) -> Result<ByteStream> {
        let tag = NEXT_STREAM_TAG.fetch_add(1, Ordering::Relaxed);
        let target = self.exact_target(window);
        // The ids must be this window's: a stream opened on a fallback pane would show one
        // agent's output under another agent's name.
        let ids = self
            .display_for_window(window, "#{window_id} #{pane_id}")?
            .ok_or_else(|| Error::Agent(format!("no window named {window}")))?;
        let mut ids = ids.split_whitespace();
        let window_id = ids
            .next()
            .ok_or_else(|| Error::Agent(format!("window id unavailable for {window}")))?
            .to_string();
        let pane_id = ids
            .next()
            .ok_or_else(|| Error::Agent(format!("pane id unavailable for {window}")))?
            .to_string();

        // Clear an existing pipe-pane before control mode so an unread pipe cannot accumulate
        // output.
        let _ = self.pipe_pane_off_named(window);
        let mut command = Command::new(tmux_program());
        command
            .args(self.full_args(&[
                "-C",
                "attach-session",
                "-f",
                "ignore-size",
                "-t",
                target.as_str(),
            ]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some((key, value)) = locale_env() {
            command.env(key, value);
        }
        let mut child = command.spawn().map_err(Error::Io)?;
        tracing::debug!(window, tag, pid = child.id(), "control stream opened");
        let input = child
            .stdin
            .take()
            .ok_or_else(|| Error::Agent("tmux control stdin unavailable".into()))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| Error::Agent("tmux control stdout unavailable".into()))?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let mut streams = self.streams.lock().expect("control streams lock");
        if let Some(mut old) = streams.remove(window) {
            let _ = old.input.write_all(b"detach-client\n");
            let _ = old.input.flush();
        }
        streams.insert(window.to_string(), ActiveControlStream { tag, input });
        drop(streams);

        let streams = self.streams.clone();
        let stream_window = window.to_string();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(output);
            let mut line = Vec::new();
            let reason = loop {
                line.clear();
                let read = match reader.read_until(b'\n', &mut line) {
                    Ok(read) => read,
                    Err(error) => break format!("read error: {error}"),
                };
                if read == 0 {
                    break "stdout EOF".to_string();
                }
                while matches!(line.last(), Some(b'\n' | b'\r')) {
                    line.pop();
                }
                match parse_control_event(&line, &window_id, &pane_id) {
                    Some(ControlEvent::Stream(event)) => match tx.send(event) {
                        Ok(()) => {}
                        Err(_) => break "receiver dropped".to_string(),
                    },
                    Some(ControlEvent::Closed) => break "target window closed".to_string(),
                    _ => {}
                }
            };
            let status = child.try_wait().ok().flatten();
            tracing::debug!(window = %stream_window, tag, %reason, ?status, "control stream ended");
            let _ = child.kill();
            let _ = child.wait();
            let mut streams = streams.lock().expect("control streams lock");
            if streams
                .get(&stream_window)
                .is_some_and(|stream| stream.tag == tag)
            {
                streams.remove(&stream_window);
            }
        });
        Ok(ByteStream { tag, rx })
    }

    fn close_byte_stream(&self, window: &str, tag: u64) -> Result<()> {
        let stream = {
            let mut streams = self.streams.lock().expect("control streams lock");
            if streams.get(window).is_some_and(|stream| stream.tag == tag) {
                streams.remove(window)
            } else {
                None
            }
        };
        // No registry lock or tmux subprocess during teardown. This input belongs only to the
        // removed generation, so a concurrent replacement cannot be detached by this close.
        if let Some(mut stream) = stream {
            let _ = stream.input.write_all(b"detach-client\n");
            let _ = stream.input.flush();
        }
        Ok(())
    }

    fn sweep_legacy_byte_streams(&self) -> Result<()> {
        // pipe-pane is independent of control-mode clients. Never close by window name here:
        // subscriptions may already have opened their own control stream during startup.
        for window in self.list_windows()? {
            let _ = self.pipe_pane_off_named(&window);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_for_shell() {
        assert_eq!(shell_quote("hello"), "'hello'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn control_output_decodes_octal_without_touching_utf8() {
        assert_eq!(
            decode_control_output(b"ready\\015\\012\\033[32m \xe2\x98\x83 \\134").unwrap(),
            b"ready\r\n\x1b[32m \xe2\x98\x83 \\"
        );
        assert!(decode_control_output(br"bad\12").is_none());
        assert!(decode_control_output(br"bad\400").is_none());
    }

    #[test]
    fn control_events_filter_identity_and_preserve_layout_order() {
        assert_eq!(
            parse_control_event(br"%layout-change @7 a87d,100x30,0,0,4 *", "@7", "%4"),
            Some(ControlEvent::Stream(ByteStreamEvent::Grid {
                cols: 100,
                rows: 30
            }))
        );
        assert_eq!(
            parse_control_event(br"%output %4 \033[2;1Hready", "@7", "%4"),
            Some(ControlEvent::Stream(ByteStreamEvent::Bytes(
                b"\x1b[2;1Hready".to_vec()
            )))
        );
        assert!(parse_control_event(br"%output %9 nope", "@7", "%4").is_none());
        assert!(
            parse_control_event(br"%layout-change @8 a87d,100x30,0,0,4 *", "@7", "%4").is_none()
        );
        assert_eq!(
            parse_control_event(br"%unlinked-window-close @7", "@7", "%4"),
            Some(ControlEvent::Closed)
        );
        assert_eq!(
            parse_control_event(br"%window-close @7", "@7", "%4"),
            Some(ControlEvent::Closed)
        );
        assert!(parse_control_event(br"%unlinked-window-close @8", "@7", "%4").is_none());
    }

    #[test]
    fn pane_size_floor_clamps_tiny_grids_and_keeps_healthy_ones() {
        // A mediated viewer reporting a momentary tiny layout must not shrink a real agent;
        // each dimension is floored independently (103x18 keeps its width, gains rows).
        assert_eq!(clamp_pane_size(20, 4), (MIN_PANE_COLS, MIN_PANE_ROWS));
        assert_eq!(clamp_pane_size(103, 18), (103, MIN_PANE_ROWS));

        assert_eq!(clamp_pane_size(211, 60), (211, 60));
        assert_eq!(clamp_pane_size(120, 40), (120, 40));
    }

    #[test]
    fn renders_spawn_specs_to_sh_command_strings() {
        // Program alone passes through verbatim (it may be a user-configured shell fragment),
        // behind the unconditional `env -u NO_COLOR` prefix.
        let bare = SpawnSpec::new("env -u CLAUDE_CONFIG_DIR claude", "/tmp");
        assert_eq!(
            render_spawn_command(&bare),
            "env -u NO_COLOR env -u CLAUDE_CONFIG_DIR claude"
        );
        // Args are single-quoted and appended - byte-identical to the old
        // `format!("{command} {}", shell_quote(task))` assembly.
        let with_task = SpawnSpec::new("claude", "/tmp").arg("fix the bug");
        assert_eq!(
            render_spawn_command(&with_task),
            "env -u NO_COLOR claude 'fix the bug'"
        );
        let quoted = SpawnSpec::new("claude", "/tmp").arg("it's tricky");
        assert_eq!(
            render_spawn_command(&quoted),
            r"env -u NO_COLOR claude 'it'\''s tricky'"
        );
        // Env pairs become leading KEY='value' assignments, after the NO_COLOR unset.
        let mut with_env = SpawnSpec::new("claude", "/tmp");
        with_env.env.push(("FOO".into(), "a b".into()));
        assert_eq!(
            render_spawn_command(&with_env),
            "env -u NO_COLOR FOO='a b' claude"
        );
    }

    #[test]
    fn render_spawn_command_always_unsets_no_color() {
        // Ambient NO_COLOR must not silently disable spawned agents’ color.
        let spec = SpawnSpec::new("agy", "/tmp");
        assert!(render_spawn_command(&spec).starts_with("env -u NO_COLOR "));
    }

    #[test]
    fn backend_attach_command_matches_the_tmux_invocation() {
        let rt = TmuxRuntime::isolated("repomon");
        let cmd = SessionBackend::attach_command(&rt, "repomon:=lane-7");
        assert_eq!(cmd.program, tmux_program().to_string_lossy().as_ref());
        assert_eq!(cmd.args, rt.full_args(&["attach", "-t", "repomon:=lane-7"]));
    }

    #[test]
    fn backend_targets_match_the_inherent_formats() {
        let rt = TmuxRuntime::isolated("repomon");
        assert_eq!(
            SessionBackend::target_named(&rt, "term-1-1"),
            "repomon:term-1-1"
        );
        assert_eq!(rt.exact_target_named("lane-7"), "repomon:=lane-7");
        assert_eq!(SessionBackend::label(&rt), "repomon");
    }

    #[test]
    fn target_format() {
        let rt = TmuxRuntime::isolated("repomon");
        assert_eq!(rt.target(7), "repomon:lane-7");
    }

    #[test]
    fn slot_names_and_lane_window_filtering() {
        assert_eq!(TmuxRuntime::slot_name(7, 1), "lane-7");
        assert_eq!(TmuxRuntime::slot_name(7, 2), "lane-7-2");

        // Exact matching: lane 1 must not claim lane 12's (or a terminal's) windows, and the
        // result comes back in slot order regardless of input order.
        let names: Vec<String> = [
            "lane-12", "lane-1-3", "term-1", "lane-1", "lane-1-2", "lane-1-x",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            TmuxRuntime::lane_windows_in(&names, 1),
            vec!["lane-1", "lane-1-2", "lane-1-3"]
        );
        assert_eq!(TmuxRuntime::lane_windows_in(&names, 12), vec!["lane-12"]);
        assert!(TmuxRuntime::lane_windows_in(&names, 3).is_empty());
    }

    #[test]
    fn parses_windows_meta_lines() {
        // `name%#%@id%#%session?%#%agent_kind?` - fields 3 and 4 are empty when options are
        // unset. `%#%` (not tab) is the separator so the probe survives tmux's C/POSIX-locale
        // vis-sanitization of control characters - see `PROBE_FIELD_SEP`.
        let sep = PROBE_FIELD_SEP;
        let out = format!(
            "lane-1{sep}@3{sep}abc-123{sep}claude-code\nlane-1-2{sep}@7{sep}{sep}antigravity\norchestrator{sep}@1{sep}{sep}\n"
        );
        assert_eq!(
            TmuxRuntime::parse_windows_meta(&out),
            vec![
                WindowMeta {
                    name: "lane-1".into(),
                    wid: 3,
                    session: Some("abc-123".into()),
                    agent_kind: Some("claude-code".into()),
                },
                WindowMeta {
                    name: "lane-1-2".into(),
                    wid: 7,
                    session: None,
                    agent_kind: Some("antigravity".into()),
                },
                WindowMeta {
                    name: "orchestrator".into(),
                    wid: 1,
                    session: None,
                    agent_kind: None,
                },
            ]
        );

        assert_eq!(
            TmuxRuntime::parse_windows_meta(&format!("w{sep}bogus{sep}{sep}\n"))[0].wid,
            u64::MAX
        );

        assert!(TmuxRuntime::parse_windows_meta("").is_empty());
    }

    #[test]
    fn parse_windows_meta_survives_locale_sanitized_output() {
        // The new sentinel-separated probe line - exactly what tmux now emits regardless of the
        // tmux CLIENT's locale, because `%#%` (unlike a bare tab) is never vis-sanitized away.
        let out = format!(
            "lane-81{sep}@5{sep}sid-123{sep}claude-code\n",
            sep = PROBE_FIELD_SEP
        );
        let metas = TmuxRuntime::parse_windows_meta(&out);
        assert_eq!(
            metas,
            vec![WindowMeta {
                name: "lane-81".into(),
                wid: 5,
                session: Some("sid-123".into()),
                agent_kind: Some("claude-code".into()),
            }]
        );
        assert_eq!(
            TmuxRuntime::lane_windows_meta(&metas, 81).len(),
            1,
            "sentinel-separated probe line must parse as a lane-81 window"
        );

        // A sanitized tab-delimited row must not be mistaken for a valid lane window.
        let garbled_old_style = "lane-81_@0_sid_claude-code\n";
        let garbled = TmuxRuntime::parse_windows_meta(garbled_old_style);
        assert_eq!(garbled.len(), 1);
        assert_eq!(garbled[0].name, "lane-81_@0_sid_claude-code");
        assert!(
            TmuxRuntime::parse_lane_window(&garbled[0].name).is_none(),
            "a fully garbled old-style line must NOT parse as a lane window"
        );
    }

    #[test]
    fn parses_windows_meta_with_starts_from_one_probe() {
        let sep = PROBE_FIELD_SEP;
        let stamp = "2026-03-04T05:06:07+00:00";
        let from_pid = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let out = [
            format!("lane-1{sep}@3{sep}abc-123{sep}claude-code{sep}{stamp}{sep}4242"),
            format!("lane-1-2{sep}@7{sep}{sep}antigravity{sep}{sep}5151"),
            format!("lane-2{sep}@9{sep}{sep}{sep}not-a-date{sep}6161"),
            format!("orchestrator{sep}@1{sep}{sep}{sep}{sep}"),
        ]
        .join("\n");
        let asked = std::cell::RefCell::new(Vec::new());
        let (metas, starts) = TmuxRuntime::parse_windows_meta_with_starts(&out, |pid| {
            asked.borrow_mut().push(pid);
            (pid == 5151).then_some(from_pid)
        });
        // The meta half is exactly what the four-field probe yields for the same windows.
        assert_eq!(
            metas,
            TmuxRuntime::parse_windows_meta(
                &[
                    format!("lane-1{sep}@3{sep}abc-123{sep}claude-code"),
                    format!("lane-1-2{sep}@7{sep}{sep}antigravity"),
                    format!("lane-2{sep}@9{sep}{sep}"),
                    format!("orchestrator{sep}@1{sep}{sep}"),
                ]
                .join("\n")
            )
        );
        // A stamped window never costs a process lookup; an unstamped or unreadable one falls
        // back to its pane process; no stamp and no answer means unknown age, not "now".
        assert_eq!(
            starts.get(&3),
            Some(
                &chrono::DateTime::parse_from_rfc3339(stamp)
                    .unwrap()
                    .with_timezone(&chrono::Utc)
            )
        );
        assert_eq!(starts.get(&7), Some(&from_pid));
        assert_eq!(starts.get(&9), None);
        assert_eq!(starts.get(&1), None);
        assert_eq!(*asked.borrow(), vec![5151, 6161]);

        let (metas, starts) = TmuxRuntime::parse_windows_meta_with_starts("", |_| None);
        assert!(metas.is_empty() && starts.is_empty());
    }

    #[test]
    fn windows_meta_with_starts_survives_locale_sanitized_output() {
        // The sentinel-separated line parses whatever the tmux client's locale is.
        let sep = PROBE_FIELD_SEP;
        let out = format!("lane-81{sep}@5{sep}sid-123{sep}claude-code{sep}{sep}77\n");
        let (metas, starts) = TmuxRuntime::parse_windows_meta_with_starts(&out, |_| None);
        assert_eq!(TmuxRuntime::lane_windows_meta(&metas, 81).len(), 1);
        assert!(starts.is_empty());

        // A row whose separators were sanitized away must not become a lane window, and must
        // not invent a start time.
        let (garbled, starts) =
            TmuxRuntime::parse_windows_meta_with_starts("lane-81_@0_sid_claude-code__77\n", |_| {
                chrono::DateTime::from_timestamp(1, 0)
            });
        assert_eq!(garbled.len(), 1);
        assert!(TmuxRuntime::parse_lane_window(&garbled[0].name).is_none());
        assert!(starts.is_empty());
    }

    #[test]
    fn live_windows_meta_with_starts_matches_the_per_window_probe() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-starts-{}", std::process::id()));
        let cwd = std::env::temp_dir();
        rt.spawn_named("lane-1", &cwd, "sleep 60").unwrap();
        rt.spawn_named("lane-2", &cwd, "sleep 60").unwrap();
        let (metas, starts) = rt.list_windows_meta_with_starts().unwrap();
        assert_eq!(metas, rt.list_windows_meta().unwrap());
        assert_eq!(metas.len(), 2);
        for meta in &metas {
            assert_eq!(
                starts.get(&meta.wid).copied(),
                SessionBackend::window_started_at(&rt, &meta.name),
                "{} must report the same start either way",
                meta.name
            );
            assert!(starts.contains_key(&meta.wid));
        }
    }

    #[test]
    fn a_chained_capture_splits_into_the_exact_capture_and_its_cursor() {
        let sep = DISPLAY_FIELD_SEP;
        let out = format!("one\n\u{1b}[1mtwo\u{1b}[0m\n\nlane-3{sep}4 1 1\n");
        assert_eq!(
            TmuxRuntime::split_capture_and_cursor(&out, "lane-3"),
            ("one\n\u{1b}[1mtwo\u{1b}[0m\n\n".to_string(), Some((4, 1)))
        );
        // A hidden cursor, and an answer about some other window, are no cursor.
        let hidden = format!("x\nlane-3{sep}4 1 0\n");
        assert_eq!(
            TmuxRuntime::split_capture_and_cursor(&hidden, "lane-3"),
            ("x\n".to_string(), None)
        );
        let other = format!("x\nlane-30{sep}4 1 1\n");
        assert_eq!(
            TmuxRuntime::split_capture_and_cursor(&other, "lane-3"),
            ("x\n".to_string(), None)
        );
        // An absent window: nothing at all.
        assert_eq!(
            TmuxRuntime::split_capture_and_cursor("", "lane-3"),
            (String::new(), None)
        );
    }

    #[test]
    fn live_chained_capture_matches_the_two_separate_probes() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-capcursor-{}", std::process::id()));
        let cwd = std::env::temp_dir();
        rt.spawn_named("lane-1", &cwd, "printf 'hello\\nworld'; sleep 60")
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !rt.capture_named("lane-1", None).unwrap().contains("world")
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let separate = (
            rt.capture_named("lane-1", None).unwrap(),
            rt.cursor_named("lane-1"),
        );
        assert_eq!(rt.capture_with_cursor_named("lane-1").unwrap(), separate);
        assert!(separate.0.contains("hello"));
        assert!(separate.1.is_some());
        let _ = rt.kill_named("lane-1");
    }

    #[test]
    fn configure_commands_are_safe_to_chain_into_one_tmux_call() {
        for pipe in [None, Some("pbcopy"), Some("xclip -selection clipboard -in")] {
            let commands = TmuxRuntime::configure_commands(pipe);
            assert_eq!(commands.len(), 15);
            for command in &commands {
                assert!(matches!(command[0].as_str(), "set" | "bind"), "{command:?}");
                // tmux reads an argument ending in `;` as a command separator, so no argument
                // of a chained command may end with one.
                assert!(command.iter().all(|arg| !arg.ends_with(';')), "{command:?}");
            }
            let copy_mode = &commands[4];
            assert_eq!(
                copy_mode.last().map(String::as_str),
                Some(pipe.unwrap_or("copy-selection-and-cancel"))
            );
        }
    }

    #[test]
    fn configure_applies_every_option_and_binding_in_one_pass() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-configure-{}", std::process::id()));
        // `spawn_named` calls `configure` once the server exists.
        rt.spawn_named("lane-1", &std::env::temp_dir(), "sleep 60")
            .unwrap();
        let global = |name: &str| rt.run(&["show-options", "-gv", name]).unwrap();
        assert_eq!(global("exit-empty").trim(), "off");
        assert_eq!(global("mouse").trim(), "on");
        assert_eq!(global("history-limit").trim(), "50000");
        assert_eq!(global("status-interval").trim(), "0");
        // The last option in the list proves the sequence ran to its end.
        assert_eq!(global("status-right-length").trim(), "60");
        assert!(global("status-right").contains("back to repomon"));
        let root_keys = rt.run(&["list-keys", "-T", "root"]).unwrap();
        assert!(
            root_keys
                .lines()
                .any(|line| line.contains("F12") && line.contains("detach-client")),
            "{root_keys}"
        );
        let copy_keys = rt.run(&["list-keys", "-T", "copy-mode-vi"]).unwrap();
        assert!(
            copy_keys
                .lines()
                .any(|line| { line.contains("MouseDragEnd1Pane") && line.contains("-and-cancel") }),
            "{copy_keys}"
        );
    }

    #[test]
    fn a_blocked_tmux_command_does_not_stall_other_callers() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-unlocked-{}", std::process::id()));
        rt.spawn_named("lane-1", &std::env::temp_dir(), "sleep 60")
            .unwrap();

        // `wait-for` parks its client until another client signals the channel: a stand-in for
        // any tmux call that is slow to return.
        let blocked = {
            let rt = rt.clone();
            std::thread::spawn(move || rt.run(&["wait-for", "repomon-test-gate"]))
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!blocked.is_finished(), "the gate must still be closed");

        // While that call is parked, every other caller still gets served. Holding the socket
        // lock across the child, as before, would make these wait out its whole deadline.
        let started = std::time::Instant::now();
        assert_eq!(rt.list_windows().unwrap(), ["lane-1"]);
        assert!(rt.has_named("lane-1").unwrap());
        rt.capture_named("lane-1", None).unwrap();
        rt.spawn_named("lane-2", &std::env::temp_dir(), "sleep 60")
            .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(8),
            "other tmux calls were held up for {:?}",
            started.elapsed()
        );

        rt.run(&["wait-for", "-S", "repomon-test-gate"]).unwrap();
        blocked.join().unwrap().unwrap();
    }

    #[test]
    fn a_failed_listing_is_an_error_and_never_an_absent_window() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-unknown-{}", std::process::id()));
        // No server at all: genuinely nothing there, and that is an answer.
        assert!(!rt.has_named("lane-1").unwrap());
        rt.spawn_named("lane-1", &std::env::temp_dir(), "sleep 60")
            .unwrap();
        assert!(rt.has_named("lane-1").unwrap());
        assert!(!rt.has_named("lane-9").unwrap());
        assert!(SessionBackend::has_named(&rt, "lane-1").unwrap());

        // A command tmux rejects outright is an error to the caller, not an empty listing.
        let rejected = rt.run_allow_absent(&["list-windows", "-t", rt.session(), "--no-such-flag"]);
        assert!(rejected.is_err(), "{rejected:?}");
    }

    #[test]
    fn a_reply_about_another_window_is_not_an_answer() {
        let sep = DISPLAY_FIELD_SEP;
        assert_eq!(
            TmuxRuntime::answer_for_window(&format!("lane-1{sep}0 4242\n"), "lane-1").as_deref(),
            Some("0 4242")
        );
        // tmux fell back to a sibling: the reply is well formed and about the wrong window.
        assert_eq!(
            TmuxRuntime::answer_for_window(&format!("lane-2{sep}0 5151\n"), "lane-1"),
            None
        );
        // A name that merely starts with the one asked for is still another window.
        assert_eq!(
            TmuxRuntime::answer_for_window(&format!("lane-1-2{sep}0 5151\n"), "lane-1"),
            None
        );
        // An empty answer for the right window is an answer; no reply at all is not.
        assert_eq!(
            TmuxRuntime::answer_for_window(&format!("lane-1{sep}\n"), "lane-1").as_deref(),
            Some("")
        );
        assert_eq!(TmuxRuntime::answer_for_window("", "lane-1"), None);
    }

    // tmux, and the pane pid these assert on, exist only on Unix.
    #[cfg(unix)]
    #[test]
    fn a_dead_windows_name_never_answers_for_its_live_sibling() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-sibling-{}", std::process::id()));
        let cwd = std::env::temp_dir();
        rt.spawn_named("lane-1", &cwd, "sleep 60").unwrap();
        rt.spawn_named("lane-2", &cwd, "sleep 60").unwrap();
        assert!(SessionBackend::window_is_alive(&rt, "lane-2").unwrap());
        rt.kill_named("lane-2").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while rt.has_named("lane-2").unwrap() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(rt.list_windows().unwrap(), ["lane-1"]);

        // tmux 3.4 itself still answers `display-message -t <session>:=lane-2`, about lane-1 and
        // with exit status zero. That is the trap; nothing below may fall into it.

        // Every per-window question about the dead name reports absence, not the sibling.
        assert_eq!(
            rt.display_for_window("lane-2", "#{pane_pid}").unwrap(),
            None
        );
        assert!(!SessionBackend::window_is_alive(&rt, "lane-2").unwrap());
        assert_eq!(SessionBackend::window_started_at(&rt, "lane-2"), None);
        assert_eq!(rt.window_process_fingerprint("lane-2").unwrap(), None);
        assert_eq!(rt.cursor_named("lane-2"), None);
        assert_eq!(rt.capture_with_cursor_named("lane-2").unwrap().1, None);
        assert_eq!(rt.size_named("lane-2"), None);
        assert!(!rt.alternate_on_named("lane-2"));
        assert_eq!(rt.pane_pid("lane-2"), None);
        let scroll = ScrollEvent {
            up: true,
            ticks: 1,
            col: 1,
            row: 1,
        };
        assert!(!rt.scroll_if_active_named("lane-2", scroll).unwrap());
        let stream = SessionBackend::open_byte_stream(&rt, "lane-2");
        assert!(stream.is_err(), "a stream must not open on a fallback pane");

        // The same questions about the live window still get real answers.
        assert!(SessionBackend::window_is_alive(&rt, "lane-1").unwrap());
        assert!(SessionBackend::window_started_at(&rt, "lane-1").is_some());
        assert!(rt.window_process_fingerprint("lane-1").unwrap().is_some());
        assert!(rt.size_named("lane-1").is_some());
        assert!(rt.pane_pid("lane-1").is_some());
    }

    // tmux, and the pane pid these assert on, exist only on Unix.
    #[cfg(unix)]
    #[test]
    fn a_dead_panes_stale_pid_is_never_offered_for_signalling() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-deadpid-{}", std::process::id()));
        let cwd = std::env::temp_dir();
        rt.spawn_named("lane-1", &cwd, "sleep 60").unwrap();
        // A retained pane's process is gone. Older tmux (3.4) keeps reporting its pid; newer
        // tmux (3.8) reports none. Either way no pid may be offered.
        let target = rt.exact_target("lane-1");
        rt.run(&["set-option", "-p", "-t", &target, "remain-on-exit", "on"])
            .unwrap();
        rt.run(&["respawn-pane", "-k", "-t", &target, "true"])
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while rt
            .display_for_window("lane-1", "#{pane_dead}")
            .unwrap()
            .as_deref()
            != Some("1")
        {
            assert!(std::time::Instant::now() < deadline, "the pane never died");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(rt.pane_pid("lane-1"), None);
        assert!(!SessionBackend::window_is_alive(&rt, "lane-1").unwrap());
        // Teardown of the dead window still works; it just signals nothing.
        rt.kill_named("lane-1").unwrap();
    }

    #[test]
    fn parses_windows_activity_lines() {
        let sep = PROBE_FIELD_SEP;
        let out = format!(
            "lane-1{sep}/repo/worktree{sep}1700000000\nlane-1-2{sep}/repo/wt2{sep}1700000005\n"
        );
        assert_eq!(
            TmuxRuntime::parse_windows_activity(&out),
            vec![
                (
                    "lane-1".to_string(),
                    PathBuf::from("/repo/worktree"),
                    1700000000
                ),
                (
                    "lane-1-2".to_string(),
                    PathBuf::from("/repo/wt2"),
                    1700000005
                ),
            ]
        );

        assert!(TmuxRuntime::parse_windows_activity("").is_empty());
    }

    #[test]
    fn locale_override_decision() {
        // No locale vars set at all - the GUI/launchd context that triggers the bug - hands the
        // tmux client a real UTF-8 locale.
        assert_eq!(
            locale_override(None, None, None),
            Some(("LC_ALL", "en_US.UTF-8"))
        );
        // Any one of the three already set means a real locale choice exists (the user's shell,
        // or ours from an earlier call) - never override it.
        assert_eq!(locale_override(Some("en_US.UTF-8"), None, None), None);
        assert_eq!(locale_override(None, Some("C"), None), None);
        assert_eq!(locale_override(None, None, Some("en_GB.UTF-8")), None);
        assert_eq!(
            locale_override(Some("en_US.UTF-8"), Some("C"), Some("en_GB.UTF-8")),
            None
        );
    }

    #[test]
    fn lane_windows_meta_filters_and_slot_orders() {
        let wm = |name: &str, wid: u64| WindowMeta {
            name: name.into(),
            wid,
            session: None,
            agent_kind: None,
        };
        // Exact lane matching (`lane-1` never claims `lane-12`), slot order regardless of
        // probe order or window id.
        let metas = vec![
            wm("lane-1-2", 9),
            wm("lane-12", 4),
            wm("lane-1", 2),
            wm("term-1-1", 5),
            wm("orchestrator", 1),
        ];
        let lane1 = TmuxRuntime::lane_windows_meta(&metas, 1);
        let names: Vec<&str> = lane1.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["lane-1", "lane-1-2"]);
        assert_eq!(
            TmuxRuntime::lane_windows_meta(&metas, 12)
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>(),
            vec!["lane-12"]
        );
        assert!(TmuxRuntime::lane_windows_meta(&metas, 3).is_empty());
    }

    #[test]
    fn parses_lane_windows_back_to_id_and_slot() {
        // Base window is slot 1; `-N` suffix is slot N (N >= 2).
        assert_eq!(TmuxRuntime::parse_lane_window("lane-7"), Some((7, 1)));
        assert_eq!(TmuxRuntime::parse_lane_window("lane-7-2"), Some((7, 2)));
        assert_eq!(TmuxRuntime::parse_lane_window("lane-81-3"), Some((81, 3)));
        // Non-lane windows and malformed names are not agent windows.
        assert_eq!(TmuxRuntime::parse_lane_window("term-1"), None);
        assert_eq!(TmuxRuntime::parse_lane_window("usage-probe-work"), None);
        assert_eq!(TmuxRuntime::parse_lane_window("lane-"), None);
        assert_eq!(TmuxRuntime::parse_lane_window("lane-1-x"), None);
        // Slot 1 is only ever spelled `lane-7`, never `lane-7-1`.
        assert_eq!(TmuxRuntime::parse_lane_window("lane-7-1"), None);
    }

    #[test]
    fn lane_id_and_slot_accessors() {
        assert_eq!(TmuxRuntime::lane_id_of("lane-42-2"), Some(42));
        assert_eq!(TmuxRuntime::lane_id_of("lane-42"), Some(42));
        assert_eq!(TmuxRuntime::lane_id_of("term-1"), None);
        assert_eq!(TmuxRuntime::slot_of_window("lane-42"), Some(1));
        assert_eq!(TmuxRuntime::slot_of_window("lane-42-3"), Some(3));
        assert_eq!(TmuxRuntime::slot_of_window("term-1"), None);
    }

    #[test]
    fn parses_terminal_windows_back_to_lane() {
        // `terminal.open` mints `term-{lane}-{n}`; the parse is its inverse.
        assert_eq!(TmuxRuntime::parse_term_window("term-7-1"), Some(7));
        assert_eq!(TmuxRuntime::parse_term_window("term-81-12"), Some(81));
        // Agent windows, sequence-less/malformed names, and strangers are not terminals.
        assert_eq!(TmuxRuntime::parse_term_window("lane-7"), None);
        assert_eq!(TmuxRuntime::parse_term_window("term-7"), None);
        assert_eq!(TmuxRuntime::parse_term_window("term-x-1"), None);
        assert_eq!(TmuxRuntime::parse_term_window("term-7-x"), None);
        assert_eq!(TmuxRuntime::parse_term_window("orchestrator"), None);
    }

    /// Poll until a live pane shows what we are waiting for, or give up after a budget.
    ///
    /// A fixed sleep asserts a guess about how fast the machine is. These tests drive a real shell
    /// through a real tmux, beside every other test in the workspace, so the guess is wrong exactly
    /// when the machine is busiest: the capture comes back blank and reads as a product failure.
    /// Waiting for the condition costs nothing when it is already true.
    fn capture_eventually(rt: &TmuxRuntime, window: &str, needle: &str) -> String {
        let budget = std::time::Duration::from_secs(20);
        let started = std::time::Instant::now();
        let mut last = String::new();
        loop {
            last = rt.capture_named(window, None).unwrap_or(last);
            if last.contains(needle) {
                return last;
            }
            if started.elapsed() >= budget {
                panic!(
                    "{window} never showed {needle:?} in {:?}; capture was: {last:?}",
                    started.elapsed()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_unreaped_corpse_reads_as_finished_though_its_pid_and_starttime_survive() {
        // The fixtures that wait for a tmux server to go used to compare fingerprints only. On
        // Linux that never ends for a process nobody reaps: `/proc/<pid>/stat` outlives the exit
        // with field 22 unchanged, so the corpse keeps answering with the fingerprint of the
        // process it used to be. `Child` does not wait on drop, so this child is exactly that
        // case, and only PID 1 reaps the orphaned tmux servers the real fixtures leave behind.
        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn a child to outlive its own exit");
        let pid = child.id();
        let start = super::process_fingerprint(pid).expect("a running child has a fingerprint");
        assert!(
            super::process_is_alive(pid),
            "the child has not been killed yet"
        );
        assert!(
            !super::process_finished(pid, &start),
            "a running child must not read as finished"
        );

        child.kill().expect("kill the child");
        // Wait for the exit rather than guessing how long it takes on a loaded machine.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while super::process_is_alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            super::process_finished(pid, &start),
            "an unreaped corpse must read as finished, not as the process it used to be: \
             state {:?}, fingerprint {:?} against {start:?}",
            super::process_state(pid),
            super::process_fingerprint(pid)
        );
        child.wait().expect("reap the child");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unreaped_server_has_no_running_fingerprint() {
        // Socket recovery asks "is the server I recorded still alive?" with this. A corpse that
        // answered yes made it wait on a server that could never reply, and refuse to start
        // another, for as long as the daemon ran.
        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn a child to outlive its own exit");
        let pid = child.id();
        let start = super::process_fingerprint(pid).expect("a running child has a fingerprint");
        assert_eq!(
            super::running_process_fingerprint(pid).as_deref(),
            Some(start.as_str()),
            "while it runs, both fingerprints agree"
        );

        child.kill().expect("kill the child");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while super::process_is_alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Unreaped: the plain fingerprint is unchanged, which is exactly the trap.
        assert_eq!(
            super::process_fingerprint(pid).as_deref(),
            Some(start.as_str())
        );
        assert_eq!(super::running_process_fingerprint(pid), None);
        child.wait().expect("reap the child");
        assert_eq!(super::running_process_fingerprint(pid), None);
    }

    #[test]
    fn a_first_command_that_exits_at_once_does_not_take_the_server_down() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        // tmux exits with its last session unless told otherwise. Told in a second command, it
        // had already exited about half the time here, and the caller got "server exited
        // unexpectedly" instead of a window it could inspect for the launch error.
        for round in 0..8 {
            let rt = TmuxRuntime::isolated(format!("repomon-keep-{}-{round}", std::process::id()));
            rt.spawn_named("lane-1", &std::env::temp_dir(), "exit 3")
                .unwrap_or_else(|error| panic!("round {round}: {error}"));
            assert_eq!(
                rt.run(&["show-options", "-gv", "exit-empty"])
                    .unwrap()
                    .trim(),
                "off",
                "round {round}: the server must outlive its first, failed command"
            );
            // The window itself is gone, and that is reported as absence, not as an error.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while rt.has_named("lane-1").unwrap() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(!rt.has_named("lane-1").unwrap());
            // And the next launch reuses the server instead of racing a new one into place.
            rt.spawn(1, &std::env::temp_dir(), "sleep 60").unwrap();
            assert!(rt.has_named("lane-1").unwrap());
        }
    }

    #[cfg(unix)]
    #[test]
    fn kill_named_terminates_pane_process_tree() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-killtree-{}", std::process::id()));
        let cwd = std::env::temp_dir();
        rt.spawn_named("orchestrator", &cwd, "sh -c 'sleep 30'")
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(200));
        let root = rt.pane_pid("orchestrator").expect("pane root pid");
        let tree = TmuxRuntime::process_tree(root);
        assert!(
            !tree.is_empty(),
            "test command should have a pane process: {tree:?}"
        );

        rt.kill_named("orchestrator").unwrap();

        // A DEADLINE, not an iteration count: this runs beside every other test in the workspace,
        // and the budget has to be what we are willing to wait rather than what 200 sleeps happened
        // to add up to. The cost is only paid when the kill genuinely did not work.
        let budget = std::time::Duration::from_secs(30);
        let started = std::time::Instant::now();
        loop {
            let alive: Vec<u32> = tree
                .iter()
                .copied()
                .filter(|pid| super::process_is_alive(*pid))
                .collect();
            if alive.is_empty() {
                return;
            }
            if started.elapsed() >= budget {
                // Say WHY, so a failure here does not cost an investigation to find out whether
                // the process is running, unreaped, or stopped.
                let states: Vec<String> = alive
                    .iter()
                    .map(|pid| format!("{pid}={:?}", super::process_state(*pid)))
                    .collect();
                panic!(
                    "pane process tree survived kill_named after {:?}: {}",
                    started.elapsed(),
                    states.join(" ")
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    #[test]
    #[cfg(unix)]
    fn long_spawn_argument_survives_shell_quoting() {
        let task = format!(
            "FIRST LINE\n\n{}\nFINAL LINE",
            "quote ' \" $value $(literal) `literal` 🦀\n".repeat(70)
        );
        for command in ["claude", "codex"] {
            // printf stands in for the CLI and prints exactly its positional prompt.
            let spec = SpawnSpec::new("printf '%s'", std::env::temp_dir()).arg(&task);
            let output = Command::new("sh")
                .args(["-c", &render_spawn_command(&spec)])
                .output()
                .unwrap();
            assert!(output.status.success(), "{command}");
            assert_eq!(output.stdout, task.as_bytes(), "{command}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn scroll_wheel_respects_current_mouse_protocol() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-c1-scroll-{}", std::process::id()));
        let dir = tempfile::tempdir().unwrap();
        for (index, (sgr, utf8)) in [(false, false), (true, false), (false, true)]
            .into_iter()
            .enumerate()
        {
            let window = format!("lane-1-{}", index + 1);
            let output = dir.path().join(&window);
            let expected = if sgr {
                b"\x1b[<64;200;4M".to_vec()
            } else if utf8 {
                vec![27, b'[', b'M', 96, 195, 168, 36]
            } else {
                vec![27, b'[', b'M', 96, 232, 36]
            };
            let script = "import os,sys,tty,time; tty.setraw(0); print('\\x1b[?1049h\\x1b[?1000h\\x1b[?1006'+sys.argv[3]+'\\x1b[?1005'+sys.argv[4]+'READY',flush=True); data=b''\nwhile len(data)<int(sys.argv[2]): data+=os.read(0,65536)\nopen(sys.argv[1],'wb').write(data)\ntime.sleep(30)";
            let spec = SpawnSpec::new("python3", dir.path())
                .arg("-c")
                .arg(script)
                .arg(output.to_string_lossy())
                .arg(expected.len().to_string())
                .arg(if sgr { "h" } else { "l" })
                .arg(if utf8 { "h" } else { "l" });
            SessionBackend::spawn_named(&rt, &window, &spec).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !rt.capture_named(&window, None).unwrap().contains("READY") {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(rt.alternate_on_named(&window));
            println!("SCROLL_MODE sgr={sgr} utf8={utf8} flags={}",rt.run(&["display-message","-p","-t",&rt.exact_target(&window),"#{alternate_on}|#{mouse_standard_flag}|#{mouse_button_flag}|#{mouse_any_flag}|#{mouse_sgr_flag}|#{mouse_utf8_flag}"]).unwrap().trim());
            rt.scroll_wheel_named(
                &window,
                ScrollEvent {
                    up: true,
                    ticks: 1,
                    col: 200,
                    row: 4,
                },
            )
            .unwrap();
            while std::fs::metadata(&output).map_or(true, |m| m.len() < expected.len() as u64) {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let actual = std::fs::read(output).unwrap();
            println!("SCROLL_BYTES sgr={sgr} utf8={utf8} actual={actual:?} expected={expected:?}");
            assert_eq!(
                actual, expected,
                "alternate screen alone does not imply SGR mouse encoding"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn scrolling_rechecks_modes_and_does_not_claim_a_missing_target() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-c1-scroll-modes-{}", std::process::id()));
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("bytes");
        let script = r#"import os,sys,tty

tty.setraw(0)
def mode(m):
 print('\x1b[?1049'+('l' if m=='O' else 'h')+'\x1b[?1000'+('l' if m=='N' else 'h')+'\x1b[?1006'+('h' if m=='S' else 'l')+'MODE_'+m,flush=True)
mode('S')
while True:
 data=os.read(0,4096)
 if data in [b'S',b'L',b'O',b'N']: mode(data.decode())
 else:
  with open(sys.argv[1],'ab') as f: f.write(data)
"#;
        let spec = SpawnSpec::new("python3", dir.path())
            .arg("-c")
            .arg(script)
            .arg(output.to_string_lossy());
        SessionBackend::spawn_named(&rt, "lane-1", &spec).unwrap();
        let event = ScrollEvent {
            up: false,
            ticks: 1,
            col: 3,
            row: 4,
        };
        let mut expected = Vec::new();
        for mode in ['S', 'L', 'N', 'O'] {
            if mode != 'S' {
                rt.send_literal_named("lane-1", &mode.to_string()).unwrap();
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !rt
                .capture_named("lane-1", None)
                .unwrap()
                .contains(&format!("MODE_{mode}"))
            {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let forwarded = rt.scroll_if_active_named("lane-1", event).unwrap();
            assert_eq!(forwarded, matches!(mode, 'S' | 'L'));
            match mode {
                'S' => expected.extend_from_slice(b"\x1b[<65;3;4M"),
                'L' => expected.extend_from_slice(&[27, b'[', b'M', 97, 35, 36]),
                _ => {}
            }
            while std::fs::read(&output).unwrap_or_default() != expected {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        assert!(!rt.scroll_if_active_named("lane-1-2", event).unwrap());
        rt.kill_named("lane-1").unwrap();
        assert!(!rt.scroll_if_active_named("lane-1", event).unwrap());
    }

    #[test]
    #[cfg(unix)]
    fn long_send_text_respects_each_composers_bracketed_paste_mode() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-f1-paste-{}", std::process::id()));
        let dir = tempfile::tempdir().unwrap();
        let task = format!(
            "FIRST LINE\n\n{}\nFINAL LINE",
            "quote ' \" $value 🦀\n".repeat(1000)
        );
        // Fixtures exercise both advertised modes for each runtime: tmux must send wrappers
        // only when the current app enabled them, without guessing from its agent kind.
        let ugly = format!("FIRST LINE{}FINAL LINE", "x".repeat(2101 - 20));
        assert_eq!(ugly.len(), 2101);
        for task in [ugly, task] {
            for kind in ["claude", "codex", "antigravity"] {
                for bracketed in [false, true] {
                    let window = format!("{kind}-{bracketed}-{}", task.len());
                    let received = dir.path().join(&window);
                    let expected = if bracketed {
                        format!("\x1b[200~{task}\x1b[201~")
                    } else {
                        task.clone()
                    };
                    let script = "import os,sys,tty,time; tty.setraw(0); print('\\x1b[?2004'+sys.argv[3]+'READY',flush=True); data=b''; n=int(sys.argv[2])\nwhile len(data)<n:\n data+=os.read(0,65536)\nopen(sys.argv[1],'wb').write(data[:n])\ntime.sleep(30)";
                    let spec = SpawnSpec::new("python3", dir.path())
                        .arg("-c")
                        .arg(script)
                        .arg(received.to_string_lossy())
                        .arg(expected.len().to_string())
                        .arg(if bracketed { "h" } else { "l" });
                    SessionBackend::spawn_named(&rt, &window, &spec).unwrap();
                    // A budget PER wait, not one shared between them: a slow reader start used to
                    // eat the paste's whole allowance and fail the next loop immediately.
                    let ready_by = std::time::Instant::now() + std::time::Duration::from_secs(20);
                    while !rt.capture_named(&window, None).unwrap().contains("READY") {
                        assert!(
                            std::time::Instant::now() < ready_by,
                            "reader did not start: {window}"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    rt.send_text_named(&window, &task).unwrap();
                    // Wait for the file to be COMPLETE, not to exist. The reader opens it before
                    // it writes, so `exists()` is true while the file is still empty, and the
                    // comparison below then reads zero bytes and reports it as a paste that lost
                    // its content.
                    let written_by = std::time::Instant::now() + std::time::Duration::from_secs(20);
                    loop {
                        let len = std::fs::metadata(&received).map(|m| m.len()).unwrap_or(0);
                        if len as usize >= expected.len() {
                            break;
                        }
                        assert!(
                            std::time::Instant::now() < written_by,
                            "paste did not finish: {window}, {len} of {} bytes",
                            expected.len()
                        );
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    assert_eq!(
                        std::fs::read(received).unwrap(),
                        expected.as_bytes(),
                        "{window}"
                    );
                }
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn successful_launch_releases_exit_retention() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated("launch-retention");
        let dir = tempfile::tempdir().unwrap();
        let window = SessionBackend::spawn_for_launch(
            &rt,
            1,
            &SpawnSpec::new("sh -c 'read line'", dir.path()),
        )
        .unwrap();
        assert!(SessionBackend::window_is_alive(&rt, &window).unwrap());
        SessionBackend::finish_launch(&rt, &window).unwrap();
        rt.send_key_named(&window, "Enter").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while rt.has_named(&window).unwrap() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            !rt.has_named(&window).unwrap(),
            "successful launches must not retain dead panes"
        );
    }

    #[test]
    #[cfg(unix)]
    fn spawning_beside_an_idle_window_does_not_adopt_it() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-f1-existing-{}", std::process::id()));
        let dir = tempfile::tempdir().unwrap();
        let original = rt
            .spawn(1, dir.path(), "printf 'EXISTING_IDLE\\n❯ '; sleep 30")
            .unwrap();
        let fingerprint = SessionBackend::window_process_fingerprint(&rt, &original).unwrap();
        let spec = SpawnSpec::new("python3", dir.path())
            .arg("-c")
            .arg("import sys,time;print(sys.argv[1],flush=True);time.sleep(30)")
            .arg("FIRST LINE: new task");
        let spawned = SessionBackend::spawn(&rt, 1, &spec).unwrap();
        assert_eq!(original, "lane-1");
        assert_eq!(spawned, "lane-1-2");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rt
            .capture_named(&spawned, None)
            .unwrap()
            .contains("FIRST LINE: new task")
        {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            rt.capture_named(&original, None)
                .unwrap()
                .contains("EXISTING_IDLE")
        );
        assert_eq!(
            SessionBackend::window_process_fingerprint(&rt, &original).unwrap(),
            fingerprint
        );
    }

    #[test]
    fn spawn_capture_send_kill_roundtrip() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-test-{}", std::process::id()));
        let cwd = std::env::temp_dir();
        let lane: LaneId = 1;

        let before = chrono::Utc::now();
        rt.spawn(lane, &cwd, "sh -c 'echo HELLO_REPOMON; sleep 30'")
            .unwrap();
        let started =
            SessionBackend::window_started_at(&rt, &TmuxRuntime::window_name(lane)).unwrap();
        assert!(started >= before && started <= chrono::Utc::now());
        assert!(rt.has_window(lane));

        capture_eventually(&rt, "lane-1", "HELLO_REPOMON");

        rt.send_text(lane, "echo SECOND_LINE").unwrap();
        capture_eventually(&rt, "lane-1", "SECOND_LINE");

        // A second spawn runs side by side in the next slot (the first agent survives), and
        // per-window ops hit the right pane even after the first slot goes away.
        rt.spawn(lane, &cwd, "sh -c 'echo SLOT_TWO; sleep 30'")
            .unwrap();
        assert_eq!(rt.windows_for(lane).unwrap(), vec!["lane-1", "lane-1-2"]);
        capture_eventually(&rt, "lane-1-2", "SLOT_TWO");
        // The first slot must still hold its own output, not the second's.
        capture_eventually(&rt, "lane-1", "HELLO_REPOMON");

        rt.kill(lane).unwrap();
        assert_eq!(rt.windows_for(lane).unwrap(), vec!["lane-1-2"]);
        // Exact targeting: the primary name must not resolve onto the surviving slot.
        assert_eq!(rt.capture(lane, None).unwrap(), "");
        rt.kill_named("lane-1-2").unwrap();
        assert!(!rt.has_window(lane));
    }

    #[test]
    fn window_started_at_uses_live_pane_pid_when_stamp_is_absent() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-pane-age-{}", std::process::id()));
        let window = rt.spawn(1, &std::env::temp_dir(), "sleep 30").unwrap();
        rt.run_allow_absent(&[
            "set-option",
            "-w",
            "-u",
            "-t",
            &rt.exact_target(&window),
            "@repomon_started_at",
        ])
        .unwrap();
        let started = SessionBackend::window_started_at(&rt, &window);
        assert!(started.is_some(), "the live pane pid supplies the boundary");
        assert!(started.unwrap() <= chrono::Utc::now());
        rt.kill_named(&window).unwrap();
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn process_start_time_reads_host_process_on_macos() {
        let started = process_start_time(std::process::id()).expect("host process start time");
        assert!(started <= chrono::Utc::now());
    }

    #[cfg(windows)]
    #[test]
    fn process_start_time_returns_none_on_windows() {
        assert_eq!(process_start_time(std::process::id()), None);
    }

    #[test]
    fn pipe_pane_streams_raw_bytes_to_a_fifo() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-pipetest-{}", std::process::id()));
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("bytes.fifo");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .output()
                .unwrap()
                .status
                .success(),
            "mkfifo"
        );

        rt.spawn(1, dir.path(), "sh -c 'sleep 30'").unwrap();

        // Reader FIRST (cat's open blocks until one appears), then the pipe, then output.
        let reader = {
            let fifo = fifo.clone();
            std::thread::spawn(move || {
                use std::io::Read;
                let mut f = std::fs::File::open(fifo).unwrap();
                let mut buf = [0u8; 4096];
                let mut got = String::new();
                // Read until the marker shows up (bounded by the test timeout).
                while !got.contains("PIPE_BYTES_MARKER") {
                    let n = f.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    got.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                got
            })
        };
        rt.pipe_pane_named("lane-1", &fifo).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        rt.send_text_named("lane-1", "echo PIPE_BYTES_MARKER")
            .unwrap();

        let got = reader.join().unwrap();
        // The stream is the raw PTY byte flow: the echoed command AND its output pass through.
        assert!(got.contains("PIPE_BYTES_MARKER"), "stream was: {got:?}");

        rt.pipe_pane_off_named("lane-1").unwrap();
        rt.kill_named("lane-1").unwrap();
    }

    // Reuse the control-stream test's runtime so this regression inherits the fixture's socket
    // selection and cleanup, including isolated sockets.
    fn assert_stale_close_and_legacy_sweep_preserve_replacement(backend: &TmuxRuntime) {
        let first = backend.open_byte_stream("lane-1").unwrap();
        let mut replacement = backend.open_byte_stream("lane-1").unwrap();
        assert_ne!(first.tag, replacement.tag);
        backend.close_byte_stream("lane-1", first.tag).unwrap();
        backend.sweep_legacy_byte_streams().unwrap();
        assert_eq!(
            backend.streams.lock().unwrap()["lane-1"].tag,
            replacement.tag
        );
        backend
            .send_text_named("lane-1", "printf TAG_SURVIVED")
            .unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let survived = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while let Some(event) = replacement.rx.recv().await {
                    if let ByteStreamEvent::Bytes(bytes) = event
                        && bytes
                            .windows(b"TAG_SURVIVED".len())
                            .any(|part| part == b"TAG_SURVIVED")
                    {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false)
        });
        backend
            .close_byte_stream("lane-1", replacement.tag)
            .unwrap();
        assert!(
            survived,
            "stale teardown or legacy sweep closed the replacement"
        );
    }

    #[test]
    fn control_stream_orders_grid_before_new_size_output_and_ignores_client_size() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let backend = TmuxRuntime::isolated(format!("repomon-controltest-{}", std::process::id()));
        let dir = tempfile::tempdir().unwrap();
        backend.spawn(1, dir.path(), "sh").unwrap();
        assert_stale_close_and_legacy_sweep_preserve_replacement(&backend);
        backend.resize_named("lane-1", 100, 30).unwrap();
        let before = backend.size_named("lane-1");

        let mut stream = backend.open_byte_stream("lane-1").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(backend.size_named("lane-1"), before);

        backend.resize_named("lane-1", 120, 40).unwrap();
        backend
            .send_text_named("lane-1", "printf CONTROL_AFTER_RESIZE")
            .unwrap();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut saw_grid = false;
        let ordered = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while let Some(event) = stream.rx.recv().await {
                    match event {
                        ByteStreamEvent::Grid { cols, rows } => {
                            if (cols, rows) == (120, 40) {
                                saw_grid = true;
                            }
                        }
                        ByteStreamEvent::Bytes(bytes)
                            if bytes
                                .windows(b"CONTROL_AFTER_RESIZE".len())
                                .any(|window| window == b"CONTROL_AFTER_RESIZE") =>
                        {
                            return saw_grid;
                        }
                        ByteStreamEvent::Bytes(_) => {}
                    }
                }
                false
            })
            .await
            .unwrap_or(false)
        });
        assert!(ordered, "new-grid output arrived before its layout change");

        backend.close_byte_stream("lane-1", stream.tag).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let clients = backend
            .run_allow_absent(&["list-clients", "-F", "#{client_control_mode}"])
            .unwrap();
        assert!(
            clients.trim().is_empty(),
            "control client leaked: {clients:?}"
        );
        backend.kill_named("lane-1").unwrap();
    }

    #[test]
    fn control_stream_closes_when_its_window_dies_but_session_survives() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let backend =
            TmuxRuntime::isolated(format!("repomon-control-close-{}", std::process::id()));
        let dir = tempfile::tempdir().unwrap();
        backend.spawn(1, dir.path(), "sh").unwrap();
        backend.spawn(2, dir.path(), "sh").unwrap();

        let mut stream = backend.open_byte_stream("lane-2").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        backend.kill_named("lane-2").unwrap();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let closed = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while stream.rx.recv().await.is_some() {}
            })
            .await
            .is_ok()
        });
        assert!(closed, "target window death did not close its byte stream");
        assert!(
            backend
                .list_windows()
                .unwrap()
                .iter()
                .any(|w| w == "lane-1"),
            "the sibling window should keep the tmux session alive"
        );
        let clients = backend
            .run_allow_absent(&["list-clients", "-F", "#{client_control_mode}"])
            .unwrap();
        assert!(
            clients.trim().is_empty(),
            "target window death leaked a control client: {clients:?}"
        );

        backend.kill_named("lane-1").unwrap();
    }

    #[test]
    fn single_owner_guard_claims_then_blocks_others() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-ownertest-{}", std::process::id()));
        // A server must exist before server options can be set - spawn a throwaway window.
        rt.spawn(1, &std::env::temp_dir(), "sh -c 'sleep 30'")
            .unwrap();

        // First caller claims the server and keeps verifying true on re-check (restart-safe).
        assert!(
            rt.claim_or_verify_owner("daemon-A"),
            "first claim should win"
        );
        assert!(
            rt.claim_or_verify_owner("daemon-A"),
            "owner re-verifies true"
        );
        // A different daemon sharing the server (a stray test instance) is locked out of reaping.
        assert!(
            !rt.claim_or_verify_owner("daemon-B"),
            "non-owner must back off"
        );

        assert!(
            rt.claim_or_verify_owner("daemon-A"),
            "owner still owns after B's attempt"
        );
    }

    /// The session's currently-active window name (the one an attached `tmux attach` client
    /// displays). `None` if the server is gone.
    fn active_window(rt: &TmuxRuntime) -> Option<String> {
        // Use the runtime's own helper (same dedicated `-L` socket + benign-absence handling as
        // production) rather than shelling out to tmux directly.
        rt.run_allow_absent(&[
            "list-windows",
            "-t",
            rt.session(),
            "-F",
            "#{window_active} #{window_name}",
        ])
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("1 ").map(str::to_string))
    }

    #[test]
    fn spawning_a_window_does_not_steal_the_active_window() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-activetest-{}", std::process::id()));
        let cwd = std::env::temp_dir();

        rt.spawn(1, &cwd, "sh -c 'sleep 30'").unwrap();
        assert_eq!(active_window(&rt).as_deref(), Some("lane-1"));

        // Spawning a side-by-side lane agent must leave lane-1 active, so an attached client is
        // not yanked to the new window.
        rt.spawn(2, &cwd, "sh -c 'sleep 30'").unwrap();
        assert_eq!(
            active_window(&rt).as_deref(),
            Some("lane-1"),
            "a freshly spawned lane window stole the session's active window"
        );

        // The usage-probe path (`spawn_named`) is the real flap trigger: it spawns then kills a
        // throwaway window every few minutes. Neither the spawn nor the kill may move the active
        // window, or the attached client replays the probe's pane (the fullscreen flip-book).
        rt.spawn_named("usage-probe-work", &cwd, "sh -c 'sleep 30'")
            .unwrap();
        assert_eq!(
            active_window(&rt).as_deref(),
            Some("lane-1"),
            "a usage-probe window stole the session's active window"
        );
        rt.kill_named("usage-probe-work").unwrap();
        assert_eq!(
            active_window(&rt).as_deref(),
            Some("lane-1"),
            "killing the usage-probe window moved the active window"
        );

        // A plain terminal window (`open_named`) must also spawn out of the way.
        rt.open_named("term-1", &cwd).unwrap();
        assert_eq!(
            active_window(&rt).as_deref(),
            Some("lane-1"),
            "a terminal window stole the session's active window"
        );
    }

    #[test]
    fn send_keys_payloads_follow_an_option_terminator() {
        assert_eq!(
            send_literal_args("s:=lane-1", "-R"),
            ["send-keys", "-t", "s:=lane-1", "-l", "--", "-R"]
        );
        assert_eq!(
            send_key_args("s:=lane-1", "-X"),
            ["send-keys", "-t", "s:=lane-1", "--", "-X"]
        );
    }

    /// Input that begins with a dash is input. Before the terminator, tmux read `-R` as its own
    /// reset flag and rejected `--version` as an unknown option, so neither reached the agent.
    #[test]
    #[cfg(unix)]
    fn text_that_starts_with_a_dash_reaches_the_pane_as_typed() {
        if !TmuxRuntime::available_for_test() {
            return;
        }
        let rt = TmuxRuntime::isolated(format!("repomon-dash-input-{}", std::process::id()));
        let dir = tempfile::tempdir().unwrap();
        rt.spawn_named("lane-1", dir.path(), "cat").unwrap();
        rt.send_literal_named("lane-1", "-R").unwrap();
        rt.send_literal_named("lane-1", " --version ").unwrap();
        // The key path is guarded the same way: a name tmux does not know is typed as text,
        // never taken for one of its own flags.
        rt.send_key_named("lane-1", "-R").unwrap();
        rt.send_key_named("lane-1", "Enter").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let pane = rt.capture_named("lane-1", None).unwrap();
            if pane.contains("-R --version -R") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the dashed text never arrived: {pane:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        rt.kill_named("lane-1").unwrap();
    }

    #[test]
    fn tmux_probe_reports_expected_shape() {
        let probe = TmuxRuntime::probe();
        if probe.available {
            assert!(probe.version.is_some());
            assert!(probe.source.is_some());
            assert!(probe.path.is_some());
            assert!(probe.version.unwrap().starts_with("tmux"));
        } else {
            assert!(probe.version.is_none());
            assert!(probe.source.is_none());
        }
    }

    #[test]
    fn resolution_order_prefers_env_override() {
        let dir = tempfile::tempdir().unwrap();
        let fake_env_tmux = dir.path().join("fake-env-tmux");
        std::fs::write(&fake_env_tmux, b"fake").unwrap();

        let sibling_dir = dir.path().join("bundle");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let sibling_tmux = sibling_dir.join(format!("tmux{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&sibling_tmux, b"sibling").unwrap();

        let resolved =
            resolve_tmux_from(Some(fake_env_tmux.to_str().unwrap()), None, &[sibling_dir]);
        assert_eq!(
            resolved,
            Some(ResolvedTmux {
                path: fake_env_tmux,
                source: crate::model::TmuxDoctorSource::System,
            })
        );
    }

    #[test]
    fn resolution_order_falls_back_to_sibling_when_path_missing() {
        let dir = tempfile::tempdir().unwrap();
        let sibling_dir = dir.path().join("bundle");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let sibling_tmux = sibling_dir.join(format!("tmux{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&sibling_tmux, b"sibling-tmux").unwrap();

        let empty_path = std::ffi::OsStr::new("");
        let resolved = resolve_tmux_from(None, Some(empty_path), &[sibling_dir]);
        assert_eq!(
            resolved,
            Some(ResolvedTmux {
                path: sibling_tmux,
                source: crate::model::TmuxDoctorSource::Bundled,
            })
        );
    }

    #[test]
    fn resolution_returns_none_when_no_source_available() {
        let dir = tempfile::tempdir().unwrap();
        let empty_path = std::ffi::OsStr::new("");
        let empty_sibling_dir = dir.path().join("empty");
        std::fs::create_dir_all(&empty_sibling_dir).unwrap();

        let resolved = resolve_tmux_from(None, Some(empty_path), &[empty_sibling_dir]);
        assert_eq!(resolved, None);
    }

    fn sample_tmux_doctor(available: bool) -> crate::model::TmuxDoctorInfo {
        crate::model::TmuxDoctorInfo {
            available,
            version: available.then(|| "tmux 3.4".to_string()),
            source: available.then_some(crate::model::TmuxDoctorSource::System),
            path: available.then(|| "/usr/bin/tmux".to_string()),
            not_applicable: false,
        }
    }

    #[test]
    fn tmux_not_applicable_on_windows_regardless_of_probe() {
        for available in [true, false] {
            let doc = tmux_doctor_for_platform(
                crate::model::DoctorPlatform::Windows,
                sample_tmux_doctor(available),
            );
            assert!(
                doc.not_applicable,
                "windows tmux must be marked not_applicable"
            );
        }
    }

    #[test]
    fn tmux_stays_applicable_off_windows() {
        for platform in [
            crate::model::DoctorPlatform::Macos,
            crate::model::DoctorPlatform::Linux,
        ] {
            let raw = sample_tmux_doctor(true);
            let doc = tmux_doctor_for_platform(platform, raw.clone());
            assert_eq!(
                doc, raw,
                "non-windows platforms must pass the probe through unchanged"
            );
        }
    }

    #[cfg(unix)]
    static SECRET_ENV_DATA_DIR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    #[cfg(unix)]
    fn secret_env_file_is_removed_on_spawn_failure_window_mismatch_and_startup_sweep() {
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(prev) => unsafe { std::env::set_var("REPOMON_DATA_DIR", prev) },
                    None => unsafe { std::env::remove_var("REPOMON_DATA_DIR") },
                }
            }
        }

        let _lock = SECRET_ENV_DATA_DIR_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard(std::env::var_os("REPOMON_DATA_DIR"));
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("REPOMON_DATA_DIR", dir.path()) };

        let env_dir = dir.path().join("run").join("env");
        let list_env_sh = || -> Vec<PathBuf> {
            let Ok(entries) = std::fs::read_dir(&env_dir) else {
                return Vec::new();
            };
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("env-") && n.ends_with(".sh"))
                })
                .collect()
        };

        // 1. Spawn failure: SessionBackend::spawn must clean up the secret env file it wrote.
        if TmuxRuntime::available_for_test() {
            // A runtime whose socket folder is a plain file cannot start a server on any tmux
            // version. An empty session name is not enough: tmux 3.8 accepts one.
            let bad_rt = TmuxRuntime::isolated("spawn-must-fail");
            let socket_root = bad_rt
                .test_legacy_socket_path()
                .parent()
                .expect("socket folder")
                .to_path_buf();
            std::fs::remove_dir_all(&socket_root).unwrap();
            std::fs::write(&socket_root, b"").unwrap();
            let mut fail_spec = SpawnSpec::new("true", dir.path());
            fail_spec.env.push((
                "REPOMON_MCP_CONTROLLER_TOKEN".into(),
                "spawn-fail-secret-token".into(),
            ));
            let err = SessionBackend::spawn(&bad_rt, 1, &fail_spec);
            let _ = std::fs::remove_file(&socket_root);
            assert!(
                err.is_err(),
                "a spawn with no usable socket folder must fail"
            );
            assert!(
                list_env_sh().is_empty(),
                "failed spawn left secret env file behind: {:?}",
                list_env_sh()
            );
        }

        // 2. Window mismatch / rpc-level cleanup: cleanup_secret_env_for_spec removes the spec's
        // deterministic secret env file without disturbing unrelated stale files.
        std::fs::create_dir_all(&env_dir).unwrap();
        let stale_path = env_dir.join("env-stale00000000000000000000.sh");
        std::fs::write(&stale_path, b"export REPOMON_MCP_IDENTITY_TOKEN='stale'\n").unwrap();

        let mut mismatch_spec = SpawnSpec::new("true", dir.path());
        mismatch_spec.env.push((
            "REPOMON_MCP_IDENTITY_TOKEN".into(),
            "mismatch-secret-token".into(),
        ));
        let rendered = render_spawn_command(&mismatch_spec);
        assert!(
            rendered.contains("env-"),
            "expected secret env file indirection in {rendered}"
        );
        assert_eq!(list_env_sh().len(), 2);

        cleanup_secret_env_for_spec(&mismatch_spec);
        assert_eq!(
            list_env_sh(),
            vec![stale_path.clone()],
            "cleanup_secret_env_for_spec must remove only the matching secret env file"
        );

        // 3. Startup sweep: sweep_secret_env_dir deletes stale leftover env-*.sh files.
        let stale_mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stale_path)
            .unwrap()
            .set_modified(stale_mtime)
            .unwrap();
        sweep_secret_env_dir();
        assert!(
            list_env_sh().is_empty(),
            "sweep_secret_env_dir must remove stale env-*.sh files: {:?}",
            list_env_sh()
        );
    }

    #[test]
    #[cfg(unix)]
    fn sweep_secret_env_dir_preserves_recent_files_and_deletes_stale_ones() {
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(prev) => unsafe { std::env::set_var("REPOMON_DATA_DIR", prev) },
                    None => unsafe { std::env::remove_var("REPOMON_DATA_DIR") },
                }
            }
        }

        let _lock = SECRET_ENV_DATA_DIR_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard(std::env::var_os("REPOMON_DATA_DIR"));
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("REPOMON_DATA_DIR", dir.path()) };

        let env_dir = secret_env_dir();
        std::fs::create_dir_all(&env_dir).unwrap();

        let fresh = env_dir.join("env-fresh.sh");
        let stale = env_dir.join("env-stale.sh");
        let other = env_dir.join("keep-other.txt");
        std::fs::write(&fresh, b"export TOKEN='fresh'\n").unwrap();
        std::fs::write(&stale, b"export TOKEN='stale'\n").unwrap();
        std::fs::write(&other, b"keep\n").unwrap();

        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(old_time)
            .unwrap();

        sweep_secret_env_dir();

        assert!(!stale.exists(), "stale env-*.sh file must be deleted");
        assert!(fresh.exists(), "recent env-*.sh file must be preserved");
        assert!(other.exists(), "non env-*.sh file must be preserved");
    }
}
