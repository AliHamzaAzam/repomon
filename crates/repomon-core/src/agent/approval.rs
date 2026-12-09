//! Learns coarse command patterns from Bash permission dialogs while keeping hardcoded escalation
//! rules authoritative. File-edit permissions cannot generalize safely across paths.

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
    let content: Vec<&str> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    let (cmd, rest) = content.split_first()?;
    match rest {
        [] => {}
        [desc] if looks_like_description(desc) => {}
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

/// Whether a line under a Bash command reads as the agent's prose description of it rather than
/// as a second command. Descriptions must have at least two words, begin with a capitalized prose
/// word (not an ALL-CAPS identifier or a known launcher/tool), and contain no flags, paths,
/// assignments, shell quotes, or mid-word colons.
fn looks_like_description(line: &str) -> bool {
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
    if LAUNCHERS.contains(&first_word.to_ascii_lowercase().as_str()) {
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

    #[test]
    fn a_command_with_its_description_reads_as_the_command() {
        assert_eq!(
            command_from_lines(&lines(&["cargo --version", "Check cargo version"])).as_deref(),
            Some("cargo --version")
        );
        assert_eq!(
            command_from_lines(&lines(&["", "git status", ""])).as_deref(),
            Some("git status")
        );
        assert_eq!(
            command_from_lines(&lines(&["cargo build --release", "Build the repomon TUI"]))
                .as_deref(),
            Some("cargo build --release")
        );
    }

    #[test]
    fn ambiguous_command_lines_fail_closed() {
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
            assert_eq!(command_from_lines(&lines(&body)), None, "{body:?}");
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
        let valid_descriptions = [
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
        for desc in valid_descriptions {
            assert_eq!(
                command_from_lines(&lines(&["ls", desc])).as_deref(),
                Some("ls"),
                "expected valid description to pass: {desc:?}"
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
                command_from_lines(&lines(&["ls", attack])),
                None,
                "expected attack second line to fail closed: {attack:?}"
            );
        }
    }
}
