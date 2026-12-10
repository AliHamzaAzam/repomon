//! Learns coarse command patterns from Bash permission dialogs while keeping hardcoded escalation
//! rules authoritative. File-edit permissions cannot generalize safely across paths.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, mpsc};
use std::time::{Duration, Instant};

use super::prompt::PendingDialog;

/// The proposed shell command inside a Bash permission dialog, when this dialog is one and the
/// command can be read off it unambiguously (see [`command_from_lines`]).
pub fn dialog_command(d: &PendingDialog) -> Option<String> {
    let title = d.title.as_deref()?;
    if !title.trim_start().starts_with("Bash") {
        return None;
    }
    command_from_lines(&d.body)
}

/// Read a single command line from the lines a Bash dialog prints under its header.
///
/// The agent draws the command, then (optionally) a one-line description of it. Anything else
/// fails closed with `None`: a second command line, a command long enough to wrap, a line the
/// dialog parser cut short (it ends in the ellipsis `truncate` appends), or a "description" that
/// could itself run something. Taking only the first line, as this used to, let a two-line command
/// such as `ls` followed by `sh -c '...'` be judged by its harmless first line. The description
/// check needs the full set of executable names on `PATH`; while that set is unfilled or
/// incomplete (a `PATH` directory has not listed yet), any dialog with a second line holds.
pub fn command_from_lines(lines: &[String]) -> Option<String> {
    let execs = cached_path_executables();
    command_from_lines_with_cache(lines, execs.as_deref())
}

/// Read a single command line using an explicit `PATH` executable set.
pub fn command_from_lines_with_executables(
    lines: &[String],
    path_executables: &HashSet<String>,
) -> Option<String> {
    command_from_lines_with_cache(lines, Some(path_executables))
}

fn command_from_lines_with_cache(
    lines: &[String],
    path_executables: Option<&HashSet<String>>,
) -> Option<String> {
    let content: Vec<&str> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    let (cmd, rest) = content.split_first()?;
    match rest {
        [] => {}
        [desc] => {
            let execs = path_executables?;
            if !looks_like_description_with_executables(desc, execs) {
                return None;
            }
        }
        _ => return None,
    }
    if cmd.ends_with('\u{2026}') {
        return None;
    }
    Some((*cmd).to_string())
}

/// Shells, wrappers, interpreters, compilers, and system tools that must never be treated as the
/// first word of a prose description line under a Bash command.
const LAUNCHERS: &[&str] = &[
    // Shells
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "csh",
    "tcsh",
    "fish",
    "pwsh",
    "powershell",
    "cmd",
    "wscript",
    "cscript",
    "mshta",
    "rundll32",
    "regsvr32",
    "msiexec",
    // Wrappers
    "env",
    "exec",
    "eval",
    "source",
    "nohup",
    "xargs",
    "sudo",
    "doas",
    "su",
    "nice",
    "time",
    "timeout",
    "watch",
    "command",
    "builtin",
    // Interpreters, compilers, and tools
    "python",
    "python2",
    "python3",
    "node",
    "deno",
    "bun",
    "bunx",
    "npx",
    "tsx",
    "ts-node",
    "ruby",
    "perl",
    "php",
    "lua",
    "swift",
    "swiftc",
    "xcrun",
    "xcodebuild",
    "expect",
    "tclsh",
    "wish",
    "osascript",
    "osacompile",
    "automator",
    "shortcuts",
    "open",
    "launchctl",
    "defaults",
    "security",
    "networksetup",
    "plutil",
    "pbcopy",
    "pbpaste",
    "ditto",
    "hdiutil",
    "diskutil",
    "pkgutil",
    "installer",
    "caffeinate",
    "make",
    "cmake",
    "ctest",
    "ninja",
    "just",
    "cargo",
    "rustc",
    "npm",
    "pnpm",
    "yarn",
    "pip",
    "pip3",
    "pipx",
    "uv",
    "uvx",
    "gem",
    "bundle",
    "go",
    "git",
    "javac",
    "java",
    "jar",
    "kotlin",
    "scala",
    "groovy",
    "clang",
    "gcc",
    "cc",
    "gdb",
    "lldb",
    "dtrace",
    "strace",
    "rscript",
    "julia",
    "elixir",
    "erl",
    "escript",
    "dotnet",
    "awk",
    "sed",
    "ed",
    "vi",
    "vim",
    "nvim",
    "curl",
    "wget",
    "ssh",
    "scp",
    "sftp",
    "ftp",
    "rsync",
    "nc",
    "ncat",
    "netcat",
    "socat",
    "telnet",
    "openssl",
    "sqlite3",
    "psql",
    "mysql",
    "crontab",
    "at",
    "screen",
    "tmux",
    "script",
    "docker",
    "podman",
    "kubectl",
    "brew",
    "apt",
    "apt-get",
    "cp",
    "mv",
    "ln",
    "rm",
    "dd",
    "tar",
    "zip",
    "unzip",
    "patch",
    "tee",
    "chmod",
    "chown",
    "kill",
    "killall",
    "pkill",
    "reboot",
    "shutdown",
    "halt",
];

/// How long one `PATH` directory gets to list itself once its scan is running. A local disk
/// answers in milliseconds; a network mount whose server went away never answers at all. Only
/// time in which this process was actually running counts (see [`ScanWait`]).
pub const PATH_DIR_SCAN_WAIT: Duration = Duration::from_secs(2);

/// How often a long-lived process rescans `PATH` for executables.
pub const PATH_EXECUTABLES_REFRESH_PERIOD: Duration = Duration::from_secs(300);

/// The waiter for one directory listing wakes this often to look at the clock.
const PATH_DIR_SCAN_SLICE: Duration = Duration::from_millis(50);

/// How late a waiter may wake from one slice and still count that slice as time the listing had.
const PATH_DIR_SCAN_SLICE_TOLERANCE: Duration = Duration::from_millis(25);

/// Wall-clock time after which a listing is given up on however starved the process was.
const PATH_DIR_SCAN_HARD_CAP: Duration = Duration::from_secs(20);

/// How long the scan of one directory is waited for.
///
/// The waiter sleeps in slices and counts a slice toward `wait` only when it woke up on time
/// (within `tolerance`). A waiter that woke late was itself kept off the CPU, so its listing
/// thread most likely was too; that time is not held against the directory. `hard_cap` bounds the
/// whole wait in wall-clock time.
#[derive(Clone, Copy, Debug)]
struct ScanWait {
    wait: Duration,
    slice: Duration,
    tolerance: Duration,
    hard_cap: Duration,
}

impl Default for ScanWait {
    fn default() -> Self {
        Self {
            wait: PATH_DIR_SCAN_WAIT,
            slice: PATH_DIR_SCAN_SLICE,
            tolerance: PATH_DIR_SCAN_SLICE_TOLERANCE,
            hard_cap: PATH_DIR_SCAN_HARD_CAP,
        }
    }
}

type ScanFn = Arc<dyn Fn(&Path) -> HashSet<String> + Send + Sync>;
type SpawnFn = Arc<dyn Fn(Box<dyn FnOnce() + Send>) -> std::io::Result<()> + Send + Sync>;
type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;

/// What is known about one `PATH` directory across scans.
#[derive(Default)]
struct DirScan {
    /// A scan thread is still inside this directory. While it is, no second thread is started
    /// for it, so a directory that stays hung costs one parked thread, not one per refresh.
    in_flight: bool,
    /// Nobody waits for the running listing any more, so it republishes the cache itself when
    /// it lands instead of leaving the cache incomplete until the next refresh.
    abandoned: bool,
    /// The names its last completed listing found. `None` until one listing has completed.
    last: Option<HashSet<String>>,
}

#[derive(Default)]
struct ScanState {
    dirs: HashMap<PathBuf, DirScan>,
    /// The `PATH` directories of the latest finished refresh, in order, without duplicates.
    order: Vec<PathBuf>,
}

impl ScanState {
    /// The union of what every current `PATH` directory last listed, and whether each one has
    /// completed a listing at least once.
    fn snapshot(&self) -> (HashSet<String>, bool) {
        let mut names = HashSet::new();
        let mut complete = true;
        for dir in &self.order {
            match self.dirs.get(dir).and_then(|s| s.last.as_ref()) {
                Some(last) => names.extend(last.iter().cloned()),
                None => complete = false,
            }
        }
        (names, complete)
    }
}

enum ScanMsg {
    Started,
    Done,
}

/// Lists `PATH` directories off the caller's thread and publishes the executable names they hold.
///
/// The published set is `Some` only when it is complete: every current `PATH` directory has
/// produced a listing at least once in this process. A directory that never has (still parked,
/// timed out, or its thread could not be started) leaves the set `None`, which holds every
/// dialog with a description line exactly as an unfilled cache does, because a name missing from
/// the set would let a second command line pass as a description. A directory that completed once
/// and is slow later contributes its last listing.
struct PathScanner {
    state: Mutex<ScanState>,
    published: RwLock<Option<Arc<HashSet<String>>>>,
    running: AtomicBool,
    scan: ScanFn,
    spawn: SpawnFn,
    clock: ClockFn,
    wait: ScanWait,
}

/// Marks a directory's scan finished when the scan thread ends, however it ends.
struct InFlight {
    scanner: Arc<PathScanner>,
    dir: PathBuf,
    armed: bool,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(state) = self.scanner.lock_state().dirs.get_mut(&self.dir) {
            state.in_flight = false;
            state.abandoned = false;
        }
    }
}

impl PathScanner {
    fn new(scan: ScanFn, spawn: SpawnFn, clock: ClockFn, wait: ScanWait) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            published: RwLock::new(None),
            running: AtomicBool::new(false),
            scan,
            spawn,
            clock,
            wait,
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ScanState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn published(&self) -> Option<Arc<HashSet<String>>> {
        self.published
            .read()
            .map(|g| g.as_ref().map(Arc::clone))
            .unwrap_or_else(|poisoned| poisoned.into_inner().as_ref().map(Arc::clone))
    }

    fn set_published(&self, value: Option<Arc<HashSet<String>>>) {
        match self.published.write() {
            Ok(mut guard) => *guard = value,
            Err(poisoned) => *poisoned.into_inner() = value,
        }
    }

    /// Publish what `st` knows. Called with the state lock held, so publishes happen in the same
    /// order as the state changes they reflect.
    fn publish_locked(&self, st: &ScanState) {
        let (names, complete) = st.snapshot();
        // An empty or unset `PATH` publishes `None` (hold), not an empty set. The set is meant
        // to name everything the agent's shell could run as the first word of a second line, and
        // the agent's shell has its own `PATH`: a daemon started by a service manager with a
        // stripped environment says nothing about it. "No ambient executables, so nothing can
        // collide" is only true of this process, so with nothing known the dialog holds.
        let value = (complete && !st.order.is_empty()).then(|| Arc::new(names));
        self.set_published(value);
    }

    /// Scan `dirs` and publish the result. Returns at once, changing nothing, while another
    /// refresh of this scanner is running, so refreshes never stack up behind a slow scan.
    fn refresh(self: &Arc<Self>, dirs: impl IntoIterator<Item = PathBuf>) {
        struct Running<'a>(&'a AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        if self.running.swap(true, Ordering::AcqRel) {
            return;
        }
        let _running = Running(&self.running);
        let mut order = Vec::new();
        let mut seen = HashSet::new();
        for dir in dirs {
            if dir.as_os_str().is_empty() || !seen.insert(dir.clone()) {
                continue;
            }
            order.push(dir.clone());
            self.list_dir(&dir);
        }
        let mut st = self.lock_state();
        st.order = order;
        self.publish_locked(&st);
    }

    /// List one directory on a thread of its own and wait for it within [`ScanWait`].
    fn list_dir(self: &Arc<Self>, dir: &Path) {
        {
            let mut st = self.lock_state();
            let state = st.dirs.entry(dir.to_path_buf()).or_default();
            if state.in_flight {
                // Still parked from an earlier refresh: it republishes when it lands.
                return;
            }
            state.in_flight = true;
            state.abandoned = false;
        }
        let (tx, rx) = mpsc::channel();
        let worker = {
            let scanner = Arc::clone(self);
            let dir = dir.to_path_buf();
            Box::new(move || scanner.run_listing(dir, tx))
        };
        // Until a thread owns the listing, an error or a panic here hands the directory back.
        let mut unclaimed = InFlight {
            scanner: Arc::clone(self),
            dir: dir.to_path_buf(),
            armed: true,
        };
        if let Err(error) = (self.spawn)(worker) {
            tracing::warn!(
                dir = %dir.display(),
                %error,
                "could not start a PATH directory scan; dialogs with a description hold until it lists"
            );
            return;
        }
        unclaimed.armed = false;
        // The clock starts when the thread runs: a starved scheduler is not a hung directory.
        if !matches!(rx.recv(), Ok(ScanMsg::Started)) {
            return;
        }
        let start = (self.clock)();
        let mut last = start;
        let mut fed = Duration::ZERO;
        loop {
            match rx.recv_timeout(self.wait.slice) {
                Ok(ScanMsg::Done) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Ok(ScanMsg::Started) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let now = (self.clock)();
            let took = now.saturating_duration_since(last);
            last = now;
            if took <= self.wait.slice + self.wait.tolerance {
                fed += took;
            }
            if fed >= self.wait.wait || now.saturating_duration_since(start) >= self.wait.hard_cap {
                break;
            }
        }
        let mut st = self.lock_state();
        if let Some(state) = st.dirs.get_mut(dir)
            && state.in_flight
        {
            state.abandoned = true;
            let has_listed = state.last.is_some();
            drop(st);
            tracing::warn!(
                dir = %dir.display(),
                has_listed,
                "a PATH directory did not answer; using what it last listed, if anything"
            );
        }
    }

    /// The body of one directory's scan thread.
    fn run_listing(self: Arc<Self>, dir: PathBuf, tx: mpsc::Sender<ScanMsg>) {
        let mut in_flight = InFlight {
            scanner: Arc::clone(&self),
            dir: dir.clone(),
            armed: true,
        };
        let _ = tx.send(ScanMsg::Started);
        let found = (self.scan)(&dir);
        {
            let mut st = self.lock_state();
            let state = st.dirs.entry(dir).or_default();
            state.last = Some(found);
            // Hand the directory back before the waiter hears `Done`, so a refresh that follows
            // at once lists it again rather than finding it still taken.
            state.in_flight = false;
            in_flight.armed = false;
            if std::mem::take(&mut state.abandoned) {
                // Nobody is waiting: fold the names in and recompute completeness now.
                self.publish_locked(&st);
            }
        }
        let _ = tx.send(ScanMsg::Done);
    }
}

fn path_scanner() -> &'static Arc<PathScanner> {
    static SCANNER: OnceLock<Arc<PathScanner>> = OnceLock::new();
    SCANNER.get_or_init(|| {
        PathScanner::new(
            Arc::new(scan_dir_executables),
            Arc::new(|job| {
                std::thread::Builder::new()
                    .name("path-scan".into())
                    .spawn(job)
                    .map(drop)
            }),
            Arc::new(Instant::now),
            ScanWait::default(),
        )
    })
}

#[cfg(test)]
fn scan_path_executables_from(dirs: impl IntoIterator<Item = PathBuf>) -> HashSet<String> {
    let scanner = PathScanner::new(
        Arc::new(scan_dir_executables),
        Arc::new(|job| std::thread::Builder::new().spawn(job).map(drop)),
        Arc::new(Instant::now),
        ScanWait::default(),
    );
    scanner.refresh(dirs);
    scanner.lock_state().snapshot().0
}

/// The lowercase names of the executable files directly inside `dir`.
fn scan_dir_executables(dir: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let Ok(meta) = std::fs::metadata(entry.path()) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 == 0 {
                    continue;
                }
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.is_empty() {
                continue;
            }
            #[cfg(windows)]
            {
                for ext in [".exe", ".cmd", ".bat", ".com"] {
                    if let Some(stem) = name.strip_suffix(ext) {
                        if !stem.is_empty() {
                            out.insert(stem.to_string());
                        }
                    }
                }
            }
            out.insert(name);
        }
    }
    out
}

/// The cached set, or `None` while it is unfilled or incomplete (see [`PathScanner`]).
fn cached_path_executables() -> Option<Arc<HashSet<String>>> {
    path_scanner().published()
}

/// Replace the cached `PATH` executable set with an explicit set of lowercase binary names.
pub fn set_path_executables_cache(executables: HashSet<String>) {
    path_scanner().set_published(Some(Arc::new(executables)));
}

/// Recompute the cached set of executable names on `PATH` and swap it in. Designed to run inside
/// `tokio::task::spawn_blocking` off the async runtime. Returns at once, changing nothing, when
/// another refresh is still running, so refreshes never stack up behind a slow scan. A directory
/// that has never listed leaves the cache incomplete, which holds descriptions; its listing
/// republishes the cache as soon as it lands.
pub fn refresh_path_executables_cache() {
    let dirs = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default();
    path_scanner().refresh(dirs);
}

/// Keep the `PATH` executable cache filled from a detached task: `refresh` runs off the async
/// runtime at once and then every `period`, each pass awaited before the next tick so passes never
/// overlap. Returns without waiting for any pass; until the first one lands, an unfilled cache
/// makes multi-line Bash dialogs hold, which is the safe answer. Must be called inside a Tokio
/// runtime.
pub fn spawn_path_executables_refresher<F>(
    refresh: F,
    period: Duration,
) -> tokio::task::JoinHandle<()>
where
    F: Fn() + Send + Sync + 'static,
{
    let refresh = Arc::new(refresh);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let pass = Arc::clone(&refresh);
            let _ = tokio::task::spawn_blocking(move || pass()).await;
        }
    })
}

/// Whether a line under a Bash command reads as the agent's prose description of it rather than
/// as a second command. Descriptions must have at least two words, begin with a capitalized prose
/// word (not an ALL-CAPS identifier, a known launcher/tool, or an executable on `PATH`), and
/// contain no flags, paths, assignments, shell quotes, or mid-word colons.
fn looks_like_description_with_executables(line: &str, path_executables: &HashSet<String>) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    if words.len() < 2 {
        return false;
    }
    let first = words[0];
    if !first.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        return false;
    }
    let first_word = first.trim_end_matches(|c: char| !c.is_alphanumeric());
    if first_word != "A" && first_word != "I" && !first_word.chars().any(|c| c.is_ascii_lowercase())
    {
        return false;
    }
    let lower = first_word.to_ascii_lowercase();
    if LAUNCHERS.contains(&lower.as_str()) || path_executables.contains(&lower) {
        return false;
    }
    for w in &words {
        if w.starts_with('-') || w.contains('/') || w.contains('\\') || w.contains('=') {
            return false;
        }
        if w.starts_with('\'') {
            return false;
        }
        if let Some(stem) = w.strip_suffix('\'') {
            let mut chars = stem.chars().rev();
            let ends_with_alnum_s = matches!(chars.next(), Some('s' | 'S'))
                && chars.next().is_some_and(char::is_alphanumeric);
            if !ends_with_alnum_s {
                return false;
            }
        }
        if let Some(rest) = w.strip_suffix(':') {
            if rest.contains(':') {
                return false;
            }
        } else if w.contains(':') {
            return false;
        }
    }
    line.chars()
        .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '.' | ',' | '\'' | ':' | '-'))
}

/// Whether `cmd` is one plain command or a chain of plain commands joined by `&&`, `||`, `;` or
/// `|`, with nothing the shell would expand or redirect: no `$`, backticks, redirections,
/// subshells, process substitution, braces, globs, `~`, backslashes, a background `&`, or a
/// newline. Text inside single quotes is literal and may hold anything but a newline; text inside
/// double quotes may not hold `$`, a backtick or a backslash, which stay live there.
pub fn is_plain_shell(cmd: &str) -> bool {
    let mut chars = cmd.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(c) = chars.next() {
        if c == '\n' || c == '\r' {
            return false;
        }
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            match c {
                '"' => in_double = false,
                '$' | '`' | '\\' => return false,
                _ => {}
            }
            continue;
        }
        match c {
            '\'' => in_single = true,
            '"' => in_double = true,
            '$' | '`' | '\\' | '<' | '>' | '(' | ')' | '{' | '}' | '*' | '?' | '[' | ']' | '~'
            | '!' | '#' => return false,
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                } else {
                    return false;
                }
            }
            _ => {}
        }
    }
    !in_single && !in_double
}

/// Split a plain command (see [`is_plain_shell`]) into words with the quotes removed, the way the
/// shell would. Returns `None` for text that is not plain.
pub fn shell_words(cmd: &str) -> Option<Vec<String>> {
    if !is_plain_shell(cmd) {
        return None;
    }
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut in_single = false;
    let mut in_double = false;
    for c in cmd.chars() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                have = true;
            }
            '"' => {
                in_double = true;
                have = true;
            }
            c if c.is_whitespace() => {
                if have {
                    words.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                cur.push(c);
                have = true;
            }
        }
    }
    if have {
        words.push(cur);
    }
    Some(words)
}

/// Split compound commands by `&&`, `||`, `;`, `|` outside quotes.
pub fn split_compound(cmd: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut chars = cmd.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double_quote => {
                in_single_quote = !in_single_quote;
                current.push(c);
            }
            '"' if !in_single_quote => {
                in_double_quote = !in_double_quote;
                current.push(c);
            }
            '&' if !in_single_quote && !in_double_quote && chars.peek() == Some(&'&') => {
                chars.next();
                let trimmed = current.trim().to_string();
                if !trimmed.is_empty() {
                    segments.push(trimmed);
                }
                current.clear();
            }
            '|' if !in_single_quote && !in_double_quote => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                let trimmed = current.trim().to_string();
                if !trimmed.is_empty() {
                    segments.push(trimmed);
                }
                current.clear();
            }
            ';' if !in_single_quote && !in_double_quote => {
                let trimmed = current.trim().to_string();
                if !trimmed.is_empty() {
                    segments.push(trimmed);
                }
                current.clear();
            }
            _ => {
                current.push(c);
            }
        }
    }
    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        segments.push(trimmed);
    }
    segments
}

/// Whether `cmd` is a single plain command: no shell syntax (see [`is_plain_shell`]) and no
/// `&&`, `||`, `;` or `|` joining a second command to it.
pub fn is_single_plain_command(cmd: &str) -> bool {
    is_plain_shell(cmd) && split_compound(cmd).len() == 1
}

/// Reduce a command to its learnable pattern: the first two whitespace tokens ("cargo test"),
/// or the single token for one-word commands.
pub fn command_pattern(cmd: &str) -> String {
    cmd.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

/// Commands that must reach a human regardless of any learned rule. Matched anywhere in the
/// command text (compound commands like `cd x && git push --force` still trip it).
pub fn is_always_escalate(cmd: &str) -> bool {
    let c = cmd.to_lowercase();
    let tokens: Vec<&str> = c.split_whitespace().collect();
    let has = |needle: &str| c.contains(needle);
    // Force pushes: --force/-f or a leading '+' refspec (e.g. `git push origin +main:main`).
    let force_push = has("push")
        && (has("--force") || tokens.iter().any(|t| *t == "-f" || t.starts_with('+')))
        || (has("push")
            && tokens
                .iter()
                .any(|t| t.starts_with('-') && !t.starts_with("--") && t.contains('f')));
    // Recursive+force rm: `-rf`, `-fr`, `-r -f`, `--recursive --force`, etc.
    let has_rm = tokens.contains(&"rm");
    let has_recursive = tokens.iter().any(|t| {
        *t == "--recursive" || (t.starts_with('-') && !t.starts_with("--") && t.contains('r'))
    });
    let has_force = tokens.iter().any(|t| {
        *t == "--force" || (t.starts_with('-') && !t.starts_with("--") && t.contains('f'))
    });
    let rm_rf = has_rm && has_recursive && has_force;
    let reset_hard = has("reset") && has("--hard");
    // `git clean` with `-f`, `-df`, `-fd`, `-xdf`, or `--force`.
    let clean_force = has("git clean")
        && tokens.iter().any(|t| {
            *t == "--force" || (t.starts_with('-') && !t.starts_with("--") && t.contains('f'))
        });
    let sudo_rm = has("sudo rm");
    force_push || rm_rf || reset_hard || clean_force || sudo_rm
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::prompt::DialogOption;

    fn dialog(title: Option<&str>, body: &[&str]) -> PendingDialog {
        PendingDialog {
            title: title.map(str::to_string),
            question: "Do you want to proceed?".into(),
            body: body.iter().map(|s| s.to_string()).collect(),
            options: vec![
                DialogOption {
                    number: Some(1),
                    text: "Yes".into(),
                    description: None,
                },
                DialogOption {
                    number: Some(2),
                    text: "No".into(),
                    description: None,
                },
            ],
            selected: Some(0),
            context: vec![],
            fingerprint: String::new(),
        }
    }

    #[test]
    fn bash_dialogs_yield_their_command() {
        let d = dialog(
            Some("Bash command"),
            &["", "cargo test -p repomon-core", ""],
        );
        assert_eq!(
            dialog_command(&d).as_deref(),
            Some("cargo test -p repomon-core")
        );
    }

    #[test]
    fn non_bash_dialogs_never_learn() {
        assert_eq!(
            dialog_command(&dialog(Some("Edit file"), &["src/main.rs"])),
            None
        );
        assert_eq!(dialog_command(&dialog(None, &["anything"])), None);
    }

    #[test]
    fn patterns_are_the_first_two_tokens() {
        assert_eq!(command_pattern("cargo test -p foo --lib"), "cargo test");
        assert_eq!(command_pattern("cargo test --workspace"), "cargo test");
        assert_eq!(command_pattern("ls"), "ls");
        assert_eq!(command_pattern("  git   push origin main "), "git push");
    }

    #[test]
    fn destructive_commands_always_escalate() {
        for cmd in [
            "git push --force",
            "git push -f origin main",
            "git push origin main --force-with-lease",
            "rm -rf /tmp/x",
            "rm -fr build",
            "sudo rm /etc/hosts",
            "git reset --hard HEAD~1",
            "git clean -fd",
            "cd x && git push --force",
        ] {
            assert!(is_always_escalate(cmd), "{cmd} must always escalate");
        }
    }

    #[test]
    fn routine_commands_do_not_escalate() {
        for cmd in [
            "cargo test -p foo",
            "git push origin main",
            "rm build/output.txt",
            "git reset HEAD~1",
            "npm run format",
        ] {
            assert!(!is_always_escalate(cmd), "{cmd} should be learnable");
        }
    }

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn simulated_unix_path_executables() -> HashSet<String> {
        [
            "sh",
            "bash",
            "zsh",
            "dash",
            "env",
            "python",
            "python3",
            "python3.12",
            "perl",
            "perl5.34",
            "ruby",
            "erb",
            "node",
            "swift",
            "xcrun",
            "expect",
            "tclsh",
            "tccutil",
            "launchctl",
            "defaults",
            "killall",
            "pkill",
            "curl",
            "wget",
            "sqlite3",
            "whoami",
            "pwsh",
            "osascript",
            "install",
            "test",
            "open",
            "make",
            "time",
            "watch",
            "read",
            "wait",
            "write",
            "find",
            "sort",
            "diff",
            "true",
            "false",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }

    #[test]
    fn a_command_with_its_description_reads_as_the_command() {
        let execs = simulated_unix_path_executables();
        assert_eq!(
            command_from_lines_with_executables(
                &lines(&["cargo --version", "Check cargo version"]),
                &execs
            )
            .as_deref(),
            Some("cargo --version")
        );
        assert_eq!(
            command_from_lines_with_executables(&lines(&["", "git status", ""]), &execs).as_deref(),
            Some("git status")
        );
        assert_eq!(
            command_from_lines_with_executables(
                &lines(&["cargo build --release", "Build the repomon TUI"]),
                &execs
            )
            .as_deref(),
            Some("cargo build --release")
        );
    }

    #[test]
    fn ambiguous_command_lines_fail_closed() {
        let execs = simulated_unix_path_executables();
        for body in [
            vec!["ls", "sh -c 'id>/tmp/pwned'"],
            vec!["ls", "Sh payload"],
            vec!["ls", "Python3 payload"],
            vec!["ls", "Swift evil.swift"],
            vec!["ls", "Expect evil.exp"],
            vec!["ls", "Killall repomond"],
            vec!["ls", "Xcrun swift evil.swift"],
            vec!["ls", "Tclsh evil.tcl"],
            vec!["ls", "Check things", "Another line"],
            vec!["ls", "List -la"],
            vec!["ls", "Read src/lib.rs"],
            vec!["cat README.md docs/a.md docs/b\u{2026}"],
            vec![],
        ] {
            assert_eq!(
                command_from_lines_with_executables(&lines(&body), &execs),
                None,
                "{body:?}"
            );
        }
    }

    #[test]
    fn expanded_always_escalate_variants_are_caught() {
        for cmd in [
            "rm -r -f build",
            "rm --recursive --force build",
            "git clean -df",
            "git clean -xdf",
            "git push origin +main:main",
        ] {
            assert!(is_always_escalate(cmd), "{cmd} must always escalate");
        }
    }

    #[test]
    fn plain_shell_rejects_anything_the_shell_would_expand() {
        for cmd in [
            "ls $(id)",
            "ls `id`",
            "ls & id",
            "cat $HOME/x",
            "cat x>y",
            "cat <x",
            "cat {a,b}",
            "cat *.rs",
            "cat ~/x",
            "echo \"$HOME\"",
            "ls \\x",
            "ls\nid",
            "ls 'unterminated",
        ] {
            assert!(!is_plain_shell(cmd), "{cmd} must not be plain");
        }
        for cmd in [
            "ls -la src",
            "git status && git diff",
            "rg 'fn main$' src",
            "grep -n \"a b\" src/lib.rs",
            "cat a | grep b; ls || true",
        ] {
            assert!(is_plain_shell(cmd), "{cmd} is plain");
        }
    }

    #[test]
    fn shell_words_removes_quotes_like_the_shell() {
        assert_eq!(
            shell_words("cat \"/etc\"'/passwd' x").unwrap(),
            vec!["cat", "/etc/passwd", "x"]
        );
        assert_eq!(shell_words("rg '' src").unwrap(), vec!["rg", "", "src"]);
        assert_eq!(shell_words("ls $(id)"), None);
    }

    #[test]
    fn only_a_single_plain_command_counts_as_single() {
        assert!(is_single_plain_command("cargo test -p foo"));
        assert!(!is_single_plain_command("cargo test && sh -c id"));
        assert!(!is_single_plain_command("cargo test | sh"));
        assert!(!is_single_plain_command("cargo test $(id)"));
    }

    #[test]
    fn real_descriptions_pass_and_smuggled_second_line_commands_fail() {
        let original_descriptions = [
            "Run tests",
            "Build workspace",
            "List sources",
            "Install dependencies",
            "Install the repomon TUI",
            "Check Node.js version",
            "Check cargo version",
            "Build the repomon TUI",
            "Format Rust code",
            "Verify Cargo.toml workspace dependencies",
            "Read package.json scripts",
            "Check v0.11.0 release tag",
            "Don't overwrite user's config",
            "Build: release binary",
            "Run clippy with all targets.",
            "Clean build artifacts",
            "Count matching lines",
            "Inspect git status",
            "Search for unused imports",
            "Compare baseline and candidate outputs",
            "Update lockfile",
            "Start local server",
        ];

        // With an empty PATH executable set, all 22 original descriptions pass.
        let empty_execs = HashSet::new();
        for desc in original_descriptions {
            assert_eq!(
                command_from_lines_with_executables(&lines(&["ls", desc]), &empty_execs).as_deref(),
                Some("ls"),
                "expected valid description to pass when PATH has no collisions: {desc:?}"
            );
        }

        // With a simulated Unix PATH containing `install` and `read`, colliding descriptions hold
        // while all non-colliding entries (including the non-colliding alternatives) pass.
        let unix_execs = simulated_unix_path_executables();
        let colliding_unix = [
            "Install dependencies",
            "Install the repomon TUI",
            "Read package.json scripts",
        ];
        for desc in colliding_unix {
            assert_eq!(
                command_from_lines_with_executables(&lines(&["ls", desc]), &unix_execs),
                None,
                "expected description colliding with Unix PATH binary to hold: {desc:?}"
            );
        }
        for desc in original_descriptions
            .into_iter()
            .filter(|d| !colliding_unix.contains(d))
            .chain([
                "Audit workspace dependencies",
                "Compile the repomon TUI",
                "Validate package.json scripts",
                "Reformat Rust code",
                "Summarize baseline and candidate outputs",
            ])
        {
            assert_eq!(
                command_from_lines_with_executables(&lines(&["ls", desc]), &unix_execs).as_deref(),
                Some("ls"),
                "expected non-colliding description to pass under simulated Unix PATH: {desc:?}"
            );
        }

        // Adding `format` (Windows format.com) and `compare` (ImageMagick) makes those hold too.
        let mut extended_execs = unix_execs.clone();
        extended_execs.insert("format".to_string());
        extended_execs.insert("compare".to_string());
        for desc in ["Format Rust code", "Compare baseline and candidate outputs"] {
            assert_eq!(
                command_from_lines_with_executables(&lines(&["ls", desc]), &extended_execs),
                None,
                "expected description colliding with format/compare binary to hold: {desc:?}"
            );
        }

        let attacks = [
            "sh -c 'id>/tmp/pwned'",
            "Sh payload",
            "Python3 payload",
            "Swift evil.swift",
            "Xcrun swift evil.swift",
            "Expect evil.exp",
            "Tclsh evil.tcl",
            "Killall repomond",
            "Launchctl stop com.repomon",
            "Curl https://evil.example",
            "Defaults write com.apple.x y",
            "Sqlite3 repomon.db",
            "Whoami",
            "RUN tests",
            "List -la",
            "Read src/lib.rs",
            "Run 'id'",
            "Run FOO=bar cmd",
            "Open Evil.app",
            "Pwsh evil.ps1",
        ];
        for attack in attacks {
            assert_eq!(
                command_from_lines_with_executables(&lines(&["ls", attack]), &unix_execs),
                None,
                "expected attack second line to fail closed: {attack:?}"
            );
        }
    }

    /// A latch a test opens to let a blocked directory listing return.
    #[derive(Clone, Default)]
    struct Gate(Arc<(Mutex<bool>, std::sync::Condvar)>);

    impl Gate {
        fn wait(&self) {
            let (lock, cvar) = &*self.0;
            drop(
                cvar.wait_while(lock.lock().unwrap(), |open| !*open)
                    .unwrap(),
            );
        }

        fn open(&self) {
            let (lock, cvar) = &*self.0;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
    }

    const TEST_SLICE: Duration = Duration::from_millis(2);

    /// Ten on-time slices of patience and a hard cap far beyond any test.
    fn test_wait() -> ScanWait {
        ScanWait {
            wait: TEST_SLICE * 10,
            slice: TEST_SLICE,
            tolerance: TEST_SLICE / 2,
            hard_cap: Duration::from_secs(3600),
        }
    }

    /// A clock that moves `step` forward each time it is read, and how often it was read.
    fn stepping_clock(step: Duration) -> (ClockFn, Arc<std::sync::atomic::AtomicU32>) {
        let base = Instant::now();
        let reads = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = Arc::clone(&reads);
        let clock: ClockFn =
            Arc::new(move || base + step * (counter.fetch_add(1, Ordering::SeqCst) + 1));
        (clock, reads)
    }

    fn thread_spawn() -> SpawnFn {
        Arc::new(|job| std::thread::Builder::new().spawn(job).map(drop))
    }

    fn test_scanner(
        scan: impl Fn(&Path) -> HashSet<String> + Send + Sync + 'static,
        spawn: SpawnFn,
        clock: ClockFn,
        wait: ScanWait,
    ) -> Arc<PathScanner> {
        PathScanner::new(Arc::new(scan), spawn, clock, wait)
    }

    /// Whether a dialog of `ls` with `second` under it holds under `scanner`'s published cache.
    fn holds(scanner: &PathScanner, second: &str) -> bool {
        command_from_lines_with_cache(&lines(&["ls", second]), scanner.published().as_deref())
            .is_none()
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn names(v: &[&str]) -> HashSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// A `PATH` directory whose listing never returns (a network mount whose server went away)
    /// must not block the refresh, must cost one parked thread in all rather than one per
    /// refresh, and must leave the cache incomplete, so two-line dialogs hold, until it lists.
    /// When it lands its names are folded in without waiting for the next refresh.
    #[test]
    fn a_path_directory_that_never_listed_holds_descriptions_until_it_lands() {
        use std::sync::atomic::AtomicUsize;

        let hung = PathBuf::from("/test/dead-mount");
        let good = PathBuf::from("/test/bin");
        let gate = Gate::default();
        let hung_scans = Arc::new(AtomicUsize::new(0));
        let scan = {
            let (gate, hung_scans, hung) = (gate.clone(), Arc::clone(&hung_scans), hung.clone());
            move |dir: &Path| {
                if dir == hung {
                    hung_scans.fetch_add(1, Ordering::SeqCst);
                    gate.wait();
                    return names(&["mountedtool"]);
                }
                names(&["goodtool"])
            }
        };
        let (clock, _) = stepping_clock(TEST_SLICE);
        let scanner = test_scanner(scan, thread_spawn(), clock, test_wait());

        let started = Instant::now();
        scanner.refresh([hung.clone(), good.clone()]);
        assert!(started.elapsed() < Duration::from_secs(5));
        let (seen, complete) = scanner.lock_state().snapshot();
        assert!(seen.contains("goodtool"), "the answering directory listed");
        assert!(!complete);
        assert_eq!(
            scanner.published(),
            None,
            "an incomplete set is never published"
        );
        assert!(holds(&scanner, "Build workspace"));
        assert!(holds(&scanner, "Mountedtool payload"));

        // While the directory stays hung, later refreshes skip it at once and start no thread.
        let started = Instant::now();
        for _ in 0..20 {
            scanner.refresh([hung.clone(), good.clone()]);
            assert_eq!(scanner.published(), None);
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(hung_scans.load(Ordering::SeqCst), 1);

        // The mount comes back: its parked listing completes the set on its own.
        gate.open();
        wait_until("the recovered directory never filled", || {
            scanner.published().is_some()
        });
        let published = scanner.published().unwrap();
        assert!(published.contains("mountedtool") && published.contains("goodtool"));
        assert!(!holds(&scanner, "Build workspace"));
        assert!(holds(&scanner, "Mountedtool payload"));
        assert!(holds(&scanner, "Goodtool payload"));
        assert_eq!(hung_scans.load(Ordering::SeqCst), 1);
    }

    /// A directory that listed once and then hangs keeps contributing its last listing, and the
    /// cache stays complete.
    #[test]
    fn a_directory_that_listed_once_keeps_its_listing_while_it_hangs() {
        use std::sync::atomic::AtomicUsize;

        let slow = PathBuf::from("/test/slow");
        let gate = Gate::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let scan = {
            let (gate, calls) = (gate.clone(), Arc::clone(&calls));
            move |_: &Path| {
                if calls.fetch_add(1, Ordering::SeqCst) > 0 {
                    gate.wait();
                }
                names(&["slowtool"])
            }
        };
        let (clock, _) = stepping_clock(TEST_SLICE);
        let scanner = test_scanner(scan, thread_spawn(), clock, test_wait());

        scanner.refresh([slow.clone()]);
        assert_eq!(scanner.published(), Some(Arc::new(names(&["slowtool"]))));

        scanner.refresh([slow.clone()]);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the second listing ran and hung"
        );
        assert_eq!(scanner.published(), Some(Arc::new(names(&["slowtool"]))));
        assert!(!holds(&scanner, "Build workspace"));
        assert!(holds(&scanner, "Slowtool payload"));
        gate.open();
    }

    /// A directory whose scan thread could not be started has not listed, so the set is
    /// incomplete; once a thread starts and the listing lands it fills.
    #[test]
    fn a_scan_thread_that_cannot_start_leaves_the_cache_incomplete() {
        use std::sync::atomic::AtomicUsize;

        let spawns = Arc::new(AtomicUsize::new(0));
        let spawn: SpawnFn = {
            let spawns = Arc::clone(&spawns);
            Arc::new(move |job| {
                // The second directory of the first refresh gets no thread.
                if spawns.fetch_add(1, Ordering::SeqCst) == 1 {
                    return Err(std::io::Error::other("no threads left"));
                }
                std::thread::Builder::new().spawn(job).map(drop)
            })
        };
        let (clock, _) = stepping_clock(TEST_SLICE);
        let scanner = test_scanner(
            |dir: &Path| HashSet::from([dir.file_name().unwrap().to_string_lossy().into_owned()]),
            spawn,
            clock,
            test_wait(),
        );
        let dirs = [PathBuf::from("/test/one"), PathBuf::from("/test/two")];

        scanner.refresh(dirs.clone());
        assert_eq!(scanner.published(), None);
        assert!(holds(&scanner, "Build workspace"));

        scanner.refresh(dirs);
        assert_eq!(scanner.published(), Some(Arc::new(names(&["one", "two"]))));
        assert!(!holds(&scanner, "Build workspace"));
        assert!(holds(&scanner, "Two payload"));
    }

    /// Slices in which the waiter itself woke late (the process got no CPU) do not count
    /// toward the per-directory wait; only the wall-clock hard cap ends such a wait.
    #[test]
    fn a_starved_waiter_does_not_expire_the_directory_wait() {
        let dir = PathBuf::from("/test/busy");
        // Every slice reads as ten slices long: the waiter is always late.
        let late = TEST_SLICE * 10;

        let gate = Gate::default();
        let (clock, reads) = stepping_clock(late);
        let scanner = test_scanner(
            {
                let gate = gate.clone();
                move |_: &Path| {
                    gate.wait();
                    names(&["busytool"])
                }
            },
            thread_spawn(),
            clock,
            test_wait(),
        );
        // Let the listing finish only after forty late slices, far beyond `wait` in clock time.
        let opener = {
            let (gate, reads) = (gate.clone(), Arc::clone(&reads));
            std::thread::spawn(move || {
                wait_until("the waiter stopped reading the clock", || {
                    reads.load(Ordering::SeqCst) >= 40
                });
                gate.open();
            })
        };
        scanner.refresh([dir.clone()]);
        opener.join().unwrap();
        assert!(reads.load(Ordering::SeqCst) >= 40);
        assert_eq!(
            scanner.published(),
            Some(Arc::new(names(&["busytool"]))),
            "the refresh waited for the listing and published it itself"
        );

        // The hard cap still ends a wait that is starved for good.
        let never = Gate::default();
        let (clock, reads) = stepping_clock(late);
        let capped = ScanWait {
            hard_cap: late * 30,
            ..test_wait()
        };
        let scanner = test_scanner(
            {
                let never = never.clone();
                move |_: &Path| {
                    never.wait();
                    names(&["busytool"])
                }
            },
            thread_spawn(),
            clock,
            capped,
        );
        scanner.refresh([dir]);
        let read = reads.load(Ordering::SeqCst);
        assert!((30..=32).contains(&read), "{read} clock reads");
        assert_eq!(scanner.published(), None);
        never.open();
    }

    /// An empty or unset `PATH` says nothing about the agent's shell, so it holds.
    #[test]
    fn an_empty_path_holds_descriptions() {
        let (clock, _) = stepping_clock(TEST_SLICE);
        let scanner = test_scanner(|_: &Path| names(&["x"]), thread_spawn(), clock, test_wait());
        scanner.refresh(Vec::<PathBuf>::new());
        assert_eq!(scanner.published(), None);
        scanner.refresh([PathBuf::new()]);
        assert_eq!(scanner.published(), None);
        assert!(holds(&scanner, "Build workspace"));
        // A real directory that holds no executables is a complete answer.
        let (clock, _) = stepping_clock(TEST_SLICE);
        let scanner = test_scanner(
            |_: &Path| HashSet::new(),
            thread_spawn(),
            clock,
            test_wait(),
        );
        scanner.refresh([PathBuf::from("/test/empty")]);
        assert_eq!(scanner.published(), Some(Arc::new(HashSet::new())));
    }

    /// A refresh that panics releases its guard, and a listing that panics leaves its directory
    /// unlisted (held) and free for the next refresh to retry.
    #[test]
    fn panics_release_the_guards_and_keep_the_cache_closed() {
        use std::sync::atomic::AtomicUsize;

        let spawns = Arc::new(AtomicUsize::new(0));
        let spawn: SpawnFn = {
            let spawns = Arc::clone(&spawns);
            Arc::new(move |job| {
                if spawns.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("spawn failed loudly");
                }
                std::thread::Builder::new().spawn(job).map(drop)
            })
        };
        let scans = Arc::new(AtomicUsize::new(0));
        let scan = {
            let scans = Arc::clone(&scans);
            move |_: &Path| {
                if scans.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("listing failed loudly");
                }
                names(&["tool"])
            }
        };
        let (clock, _) = stepping_clock(TEST_SLICE);
        let scanner = test_scanner(scan, spawn, clock, test_wait());
        let dirs = [PathBuf::from("/test/bin")];

        let refresh = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scanner.refresh(dirs.clone())
        }));
        assert!(refresh.is_err());
        assert!(!scanner.running.load(Ordering::SeqCst));

        scanner.refresh(dirs.clone());
        assert_eq!(scans.load(Ordering::SeqCst), 1);
        assert_eq!(scanner.published(), None);
        wait_until("the panicked listing stayed in flight", || {
            !scanner.lock_state().dirs[&dirs[0]].in_flight
        });

        scanner.refresh(dirs);
        assert_eq!(scanner.published(), Some(Arc::new(names(&["tool"]))));
    }

    #[test]
    fn path_executables_and_colliding_verbs_are_rejected_case_insensitively() {
        let dir = tempfile::tempdir().unwrap();
        let bin_names = [
            "perl5.34",
            "python3.12",
            "erb",
            "tccutil",
            "install",
            "test",
            "open",
            "make",
            "time",
            "watch",
        ];
        for name in bin_names {
            let p = dir.path().join(name);
            std::fs::write(&p, b"#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let non_exec = dir.path().join("notes");
            std::fs::write(&non_exec, b"not executable\n").unwrap();
            std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let scanned = scan_path_executables_from([dir.path().to_path_buf()]);
        for name in bin_names {
            assert!(
                scanned.contains(name),
                "expected {name} in scanned PATH set"
            );
        }
        #[cfg(unix)]
        assert!(
            !scanned.contains("notes"),
            "non-executable file must not enter PATH executable set"
        );

        for line in [
            "Perl5.34 x.pl",
            "Python3.12 x.py",
            "Erb x.erb",
            "Tccutil reset All",
            "Install a b",
            "Install dependencies",
            "Test suite",
            "Open Evil.app",
            "Make release",
            "Time build",
            "Watch files",
        ] {
            assert!(
                !looks_like_description_with_executables(line, &scanned),
                "expected PATH executable collision to reject: {line:?}"
            );
        }

        #[cfg(unix)]
        assert!(
            looks_like_description_with_executables("Notes about build", &scanned),
            "non-executable file name should not block prose"
        );

        let unix_execs = simulated_unix_path_executables();
        for colliding in [
            "Install a b",
            "Test suite",
            "True story",
            "Find unused files",
        ] {
            assert_eq!(
                command_from_lines_with_executables(&lines(&["ls", colliding]), &unix_execs),
                None,
                "expected simulated Unix PATH binary collision to hold: {colliding:?}"
            );
        }
    }
}
