//! Learns coarse command patterns from Bash permission dialogs while keeping hardcoded escalation
//! rules authoritative. File-edit permissions cannot generalize safely across paths.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, mpsc};
use std::time::Duration;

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
/// such as `ls` followed by `sh -c '...'` be judged by its harmless first line.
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

static PATH_EXECUTABLES: RwLock<Option<Arc<HashSet<String>>>> = RwLock::new(None);

/// How long one `PATH` directory gets to list itself once its scan is running. A local disk
/// answers in milliseconds; a network mount whose server went away never answers at all.
pub const PATH_DIR_SCAN_WAIT: Duration = Duration::from_secs(2);

/// How often a long-lived process rescans `PATH` for executables.
pub const PATH_EXECUTABLES_REFRESH_PERIOD: Duration = Duration::from_secs(300);

/// What is known about one `PATH` directory across scans.
#[derive(Default)]
struct DirScan {
    /// A scan thread is still inside this directory. While it is, no second thread is started
    /// for it, so a directory that stays hung costs one parked thread, not one per refresh.
    in_flight: bool,
    /// The names its last completed listing found, used while a later listing is stuck.
    last: Option<HashSet<String>>,
}

fn dir_scans() -> &'static Mutex<HashMap<PathBuf, DirScan>> {
    static DIRS: OnceLock<Mutex<HashMap<PathBuf, DirScan>>> = OnceLock::new();
    DIRS.get_or_init(Default::default)
}

/// Marks a directory's scan finished when the scan thread ends, however it ends.
struct InFlight(PathBuf);

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some(state) = dir_scans()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&self.0)
        {
            state.in_flight = false;
        }
    }
}

enum ScanMsg {
    Started,
    Done(HashSet<String>),
}

fn scan_path_executables_from(dirs: impl IntoIterator<Item = PathBuf>) -> HashSet<String> {
    scan_dirs_bounded(dirs, PATH_DIR_SCAN_WAIT, scan_dir_executables)
}

/// Union of the executables `scan` finds in each directory, where each directory is listed on a
/// thread of its own and given `wait` once that thread runs. A directory that does not answer in
/// time contributes what its last completed listing found (nothing, if it never completed) and is
/// skipped by later scans until its parked thread returns.
fn scan_dirs_bounded<S>(
    dirs: impl IntoIterator<Item = PathBuf>,
    wait: Duration,
    scan: S,
) -> HashSet<String>
where
    S: Fn(&Path) -> HashSet<String> + Send + Sync + 'static,
{
    let scan = Arc::new(scan);
    let mut out = HashSet::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        if !seen.insert(dir.clone()) {
            continue;
        }
        {
            let mut known = dir_scans().lock().unwrap_or_else(|e| e.into_inner());
            let state = known.entry(dir.clone()).or_default();
            if state.in_flight {
                if let Some(last) = &state.last {
                    out.extend(last.iter().cloned());
                }
                continue;
            }
            state.in_flight = true;
        }
        let (tx, rx) = mpsc::channel();
        let worker_scan = Arc::clone(&scan);
        let worker_dir = dir.clone();
        let spawned = std::thread::Builder::new()
            .name("path-scan".into())
            .spawn(move || {
                let _in_flight = InFlight(worker_dir.clone());
                let _ = tx.send(ScanMsg::Started);
                let found = worker_scan(&worker_dir);
                if let Some(state) = dir_scans()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(&worker_dir)
                {
                    state.last = Some(found.clone());
                }
                let _ = tx.send(ScanMsg::Done(found));
            });
        if spawned.is_err() {
            if let Some(state) = dir_scans()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&dir)
            {
                state.in_flight = false;
            }
            continue;
        }
        // The clock starts when the thread runs: a starved scheduler is not a hung directory.
        if !matches!(rx.recv(), Ok(ScanMsg::Started)) {
            continue;
        }
        match rx.recv_timeout(wait) {
            Ok(ScanMsg::Done(found)) => out.extend(found),
            Ok(ScanMsg::Started) | Err(_) => {
                tracing::warn!(
                    dir = %dir.display(),
                    "a PATH directory did not answer; using what it last listed"
                );
                let known = dir_scans().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(last) = known.get(&dir).and_then(|s| s.last.as_ref()) {
                    out.extend(last.iter().cloned());
                }
            }
        }
    }
    out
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

fn scan_path_executables() -> HashSet<String> {
    let Some(path_var) = std::env::var_os("PATH") else {
        return HashSet::new();
    };
    scan_path_executables_from(std::env::split_paths(&path_var))
}

fn cached_path_executables() -> Option<Arc<HashSet<String>>> {
    PATH_EXECUTABLES
        .read()
        .map(|g| g.as_ref().map(Arc::clone))
        .unwrap_or_else(|poisoned| poisoned.into_inner().as_ref().map(Arc::clone))
}

/// Replace the cached `PATH` executable set with an explicit set of lowercase binary names.
pub fn set_path_executables_cache(executables: HashSet<String>) {
    let fresh = Arc::new(executables);
    match PATH_EXECUTABLES.write() {
        Ok(mut guard) => *guard = Some(fresh),
        Err(poisoned) => *poisoned.into_inner() = Some(fresh),
    }
}

/// Recompute the cached set of executable names on `PATH` and swap it in. Designed to run inside
/// `tokio::task::spawn_blocking` off the async runtime. Returns at once, changing nothing, when
/// another refresh is still running, so refreshes never stack up behind a slow scan.
pub fn refresh_path_executables_cache() {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    struct Running;
    impl Drop for Running {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::Release);
        }
    }
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let _running = Running;
    set_path_executables_cache(scan_path_executables());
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

    /// A `PATH` directory whose listing never returns (a network mount whose server went away)
    /// must not keep the cache from filling from the other directories, and must cost one parked
    /// thread in all rather than one per refresh.
    #[test]
    fn a_path_directory_that_never_answers_does_not_block_the_fill() {
        use std::sync::Condvar;
        use std::sync::atomic::AtomicUsize;
        use std::time::Instant;

        let root = tempfile::tempdir().unwrap();
        let hung = root.path().join("dead-mount");
        let good = root.path().join("bin");
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let hung_scans = Arc::new(AtomicUsize::new(0));
        let scan = {
            let gate = Arc::clone(&gate);
            let hung_scans = Arc::clone(&hung_scans);
            let hung = hung.clone();
            move |dir: &Path| -> HashSet<String> {
                if dir == hung {
                    hung_scans.fetch_add(1, Ordering::SeqCst);
                    let (lock, cvar) = &*gate;
                    let open = lock.lock().unwrap();
                    drop(cvar.wait_while(open, |open| !*open).unwrap());
                    return HashSet::from(["mountedtool".to_string()]);
                }
                HashSet::from(["goodtool".to_string()])
            }
        };
        let scan = Arc::new(scan);
        let run = |wait: Duration| {
            let scan = Arc::clone(&scan);
            scan_dirs_bounded([hung.clone(), good.clone()], wait, move |d: &Path| scan(d))
        };

        let started = Instant::now();
        let first = run(Duration::from_millis(200));
        assert!(first.contains("goodtool"), "the answering directory fills");
        assert!(!first.contains("mountedtool"));
        assert!(started.elapsed() < Duration::from_secs(5));

        // While the directory stays hung, later refreshes skip it at once and start no thread.
        let started = Instant::now();
        for _ in 0..20 {
            assert!(run(Duration::from_secs(5)).contains("goodtool"));
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(hung_scans.load(Ordering::SeqCst), 1);

        // The mount comes back: its parked listing lands and is used from then on.
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let names = run(Duration::from_secs(5));
            if names.contains("mountedtool") && names.contains("goodtool") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the recovered directory never filled"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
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
