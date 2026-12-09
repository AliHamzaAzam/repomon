//! Manages optional login services through launchd, systemd user units, or Windows Task Scheduler
//! independently of daemon wiring.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// The launchd label / service identifier.
pub const LABEL: &str = "com.repomon.daemon";

/// The systemd user unit name (Linux twin of [`LABEL`]).
pub const UNIT_NAME: &str = "repomon.service";

/// Descriptors the launchd job may open. `OPEN_MAX` on macOS, the most a soft limit can request.
pub const LAUNCHD_OPEN_FILES: u32 = 10_240;

/// Descriptors the systemd unit may open; the user manager clamps it to its own hard limit.
pub const SYSTEMD_OPEN_FILES: u32 = 65_536;

/// Where logs are written (`<data_dir>/logs`).
pub fn log_dir() -> PathBuf {
    crate::config::data_dir().join("logs")
}

/// Generate the launchd plist XML for running `program --socket <socket>`.
///
/// `ProcessType` is `Interactive` on purpose. launchd runs a `Background` job in the throttled
/// CPU and I/O band, where it only gets a core nobody else wants: the moment agents saturate the
/// machine, the daemon every client depends on stops answering. The descriptor limit replaces
/// launchd's default of 256, which one busy fleet (pipes, sockets, watchers) can exhaust.
pub fn generate_plist(program: &Path, socket: &Path) -> String {
    let logs = log_dir();
    let out = logs.join("repomond.out.log");
    let err = logs.join("repomond.err.log");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{program}</string>
        <string>--socket</string>
        <string>{socket}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>{open_files}</integer>
    </dict>
    <key>StandardOutPath</key>
    <string>{out}</string>
    <key>StandardErrorPath</key>
    <string>{err}</string>
</dict>
</plist>
"#,
        label = LABEL,
        program = program.display(),
        socket = socket.display(),
        open_files = LAUNCHD_OPEN_FILES,
        out = out.display(),
        err = err.display(),
    )
}

/// Generate the systemd user unit for running `program --socket <socket>`. `append:` logging
/// keeps `repomon daemon logs` and the TUI log view reading the same files launchd writes on
/// macOS (needs systemd ≥ 240; `journalctl --user -u repomon` works regardless).
pub fn generate_unit(program: &Path, socket: &Path) -> String {
    let logs = log_dir();
    let out = logs.join("repomond.out.log");
    let err = logs.join("repomond.err.log");
    format!(
        r#"[Unit]
Description=repomon daemon (repomond)

[Service]
ExecStart="{program}" --socket "{socket}"
Restart=always
RestartSec=2
LimitNOFILE={open_files}
StandardOutput=append:{out}
StandardError=append:{err}

[Install]
WantedBy=default.target
"#,
        program = program.display(),
        socket = socket.display(),
        open_files = SYSTEMD_OPEN_FILES,
        out = out.display(),
        err = err.display(),
    )
}

/// The operations `repomon daemon …` drives through `systemctl --user`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceOp {
    DaemonReload,
    EnableNow,
    DisableNow,
    Stop,
    Restart,
    IsActive,
}

/// The `systemctl` argv for an operation - pure, so the shapes are testable on every platform.
pub fn systemctl_user_args(op: ServiceOp) -> Vec<&'static str> {
    match op {
        ServiceOp::DaemonReload => vec!["--user", "daemon-reload"],
        ServiceOp::EnableNow => vec!["--user", "enable", "--now", UNIT_NAME],
        ServiceOp::DisableNow => vec!["--user", "disable", "--now", UNIT_NAME],
        ServiceOp::Stop => vec!["--user", "stop", UNIT_NAME],
        ServiceOp::Restart => vec!["--user", "restart", UNIT_NAME],
        ServiceOp::IsActive => vec!["--user", "is-active", UNIT_NAME],
    }
}

/// The Task Scheduler task name (Windows twin of [`LABEL`] / [`UNIT_NAME`]).
pub const TASK_NAME: &str = "RepomonDaemon";

/// The `/TR` command line for the logon task: `"program" --socket "socket"`. Both sides are
/// quoted so `C:\Program Files\…` paths and pipe names survive Task Scheduler's re-parse.
pub fn task_run_command(program: &Path, socket: &Path) -> String {
    format!(
        r#""{program}" --socket "{socket}""#,
        program = program.display(),
        socket = socket.display(),
    )
}

/// The operations `repomon daemon …` drives through `schtasks` (Windows twin of [`ServiceOp`]).
pub enum TaskOp {
    Delete,
    Run,
    End,
    Query,
}

/// The `schtasks` argv for an operation - pure, so the shapes are testable on every platform.
/// Query uses `/FO CSV /NH` because the status field's *position* is locale-independent even
/// where `/FO LIST`'s labels are not.
pub fn schtasks_args(op: TaskOp) -> Vec<&'static str> {
    match op {
        TaskOp::Delete => vec!["/Delete", "/TN", TASK_NAME, "/F"],
        TaskOp::Run => vec!["/Run", "/TN", TASK_NAME],
        TaskOp::End => vec!["/End", "/TN", TASK_NAME],
        TaskOp::Query => vec!["/Query", "/TN", TASK_NAME, "/FO", "CSV", "/NH"],
    }
}

/// The `schtasks /Create` argv registering the logon task (`/SC ONLOGON`; `/F` overwrites a
/// stale registration, the parity of the launchd bootout-before-bootstrap dance).
pub fn schtasks_create_args(task_run: &str) -> Vec<String> {
    [
        "/Create", "/TN", TASK_NAME, "/SC", "ONLOGON", "/TR", task_run, "/F",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// The PowerShell that lifts three Task Scheduler defaults from the logon task once it is
/// registered. `schtasks /Create` gives every task priority 7 (below-normal CPU, low I/O and
/// memory priority, inherited by everything the daemon starts), refuses to start it on battery
/// and stops it when the machine unplugs, and ends it after 72 hours. A daemon that supervises
/// agents needs none of those. Run best effort: the task works without it, only worse.
pub fn task_tuning_script() -> String {
    format!(
        "$t = Get-ScheduledTask -TaskName '{TASK_NAME}' -ErrorAction Stop; \
         $t.Settings.Priority = 4; \
         $t.Settings.DisallowStartIfOnBatteries = $false; \
         $t.Settings.StopIfGoingOnBatteries = $false; \
         $t.Settings.ExecutionTimeLimit = 'PT0S'; \
         Set-ScheduledTask -InputObject $t | Out-Null"
    )
}

/// Extract the status field ("Ready", "Running", …) from `schtasks /Query /FO CSV /NH` output:
/// the last field of the first row (`"TaskName","Next Run Time","Status"`).
pub fn parse_query_status(csv: &str) -> Option<String> {
    let row = csv.lines().find(|l| !l.trim().is_empty())?;
    let status = row.rsplit(',').next()?.trim().trim_matches('"').trim();
    if status.is_empty() {
        None
    } else {
        Some(status.to_string())
    }
}

pub fn launchd_status_from_probe(list_output: Option<String>, plist_exists: bool) -> String {
    match list_output {
        Some(out) => out,
        None if plist_exists => "stopped".to_string(),
        None => "not installed".to_string(),
    }
}

pub fn drive_launchd_start(
    domain: &str,
    plist: &Path,
    plist_exists: bool,
    run: impl FnMut(&[&str]) -> Result<String>,
) -> Result<()> {
    drive_launchd_start_with_retry(domain, plist, plist_exists, run, std::thread::sleep)
}

pub fn drive_launchd_start_with_retry(
    domain: &str,
    plist: &Path,
    plist_exists: bool,
    mut run: impl FnMut(&[&str]) -> Result<String>,
    mut sleep: impl FnMut(std::time::Duration),
) -> Result<()> {
    // `launchctl bootout` returns before launchd finishes tearing down the job slot, so an
    // immediate `bootstrap` can fail transiently with EIO ("5: Input/output error"). Retry across
    // a 3.0s total window before surfacing an error.
    const BOOTSTRAP_RETRY_DELAYS_MS: [u64; 5] = [250, 500, 500, 750, 1000];
    let target = format!("{domain}/{LABEL}");
    match run(&["kickstart", "-k", &target]) {
        Ok(_) => Ok(()),
        Err(err) => {
            if !plist_exists {
                return Err(err);
            }
            let plist_str = plist.to_string_lossy();
            let mut attempt = 0usize;
            loop {
                match run(&["bootstrap", domain, plist_str.as_ref()]) {
                    Ok(_) => {
                        // Do not pass `-k` on a freshly bootstrapped `RunAtLoad` job, which would
                        // kill the process launchd just started.
                        let _ = run(&["kickstart", &target]);
                        return Ok(());
                    }
                    Err(err) => {
                        if let Some(&delay_ms) = BOOTSTRAP_RETRY_DELAYS_MS.get(attempt) {
                            attempt += 1;
                            sleep(std::time::Duration::from_millis(delay_ms));
                        } else {
                            return Err(err);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::process::Command;

    pub fn service_file_path() -> PathBuf {
        dirs_home()
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    }

    fn dirs_home() -> PathBuf {
        directories::BaseDirs::new()
            .map(|b| b.home_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn uid() -> Result<String> {
        let out = Command::new("id").arg("-u").output().map_err(Error::Io)?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn launchctl(args: &[&str]) -> Result<String> {
        let out = Command::new("launchctl")
            .args(args)
            .output()
            .map_err(Error::Io)?;
        if !out.status.success() {
            return Err(Error::Other(format!(
                "launchctl {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn install(program: &Path, socket: &Path) -> Result<()> {
        crate::private_fs::create_dir_all(&log_dir())?;
        let plist = service_file_path();
        if let Some(parent) = plist.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&plist, generate_plist(program, socket))?;
        let domain = format!("gui/{}", uid()?);
        // bootout first in case a stale instance is registered (ignore failure).
        let _ = launchctl(&["bootout", &domain, &plist.to_string_lossy()]);
        launchctl(&["bootstrap", &domain, &plist.to_string_lossy()])?;
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        let plist = service_file_path();
        let domain = format!("gui/{}", uid()?);
        let _ = launchctl(&["bootout", &domain, &plist.to_string_lossy()]);
        if plist.exists() {
            std::fs::remove_file(&plist)?;
        }
        Ok(())
    }

    pub fn start() -> Result<()> {
        let plist = service_file_path();
        let domain = format!("gui/{}", uid()?);
        drive_launchd_start(&domain, &plist, plist.exists(), launchctl)
    }

    pub fn stop() -> Result<()> {
        // The plist sets `KeepAlive = true`, so `launchctl kill TERM` causes launchd to respawn
        // `repomond` immediately. `bootout` cleanly stops the job without removing the plist.
        let domain = format!("gui/{}", uid()?);
        let target = format!("{domain}/{LABEL}");
        match launchctl(&["bootout", &target]) {
            Ok(_) => Ok(()),
            Err(_) if launchctl(&["list", LABEL]).is_err() => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub fn status() -> Result<String> {
        Ok(launchd_status_from_probe(
            launchctl(&["list", LABEL]).ok(),
            service_file_path().exists(),
        ))
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::process::Command;

    /// `$XDG_CONFIG_HOME/systemd/user/repomon.service` (`~/.config/…` by default).
    pub fn service_file_path() -> PathBuf {
        let base = match std::env::var("XDG_CONFIG_HOME") {
            Ok(x) if !x.is_empty() => PathBuf::from(x),
            _ => dirs_home().join(".config"),
        };
        base.join("systemd").join("user").join(UNIT_NAME)
    }

    fn dirs_home() -> PathBuf {
        directories::BaseDirs::new()
            .map(|b| b.home_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// `Err(reason)` when systemd user services can't work here. The daemon still runs without
    /// one - the TUI auto-spawns `repomond` - so callers surface this as advice, not a wall.
    fn systemd_available() -> std::result::Result<(), String> {
        const HINT: &str = "the TUI auto-starts repomond, so a service is optional";
        // The documented probe for "is systemd PID 1 here" - absent in containers and on
        // non-systemd inits.
        if !Path::new("/run/systemd/system").exists() {
            return Err(format!(
                "systemd is not managing this system (e.g. a container); {HINT}"
            ));
        }
        match Command::new("systemctl")
            .args(["--user", "is-system-running"])
            .output()
        {
            Err(_) => Err(format!("systemctl not found; {HINT}")),
            Ok(out) => {
                let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
                // Any live user manager will do; "offline" or a DBus connection error mean
                // there is no user session for `--user` units (common over bare SSH).
                if matches!(
                    state.as_str(),
                    "running" | "degraded" | "starting" | "initializing" | "maintenance"
                ) {
                    Ok(())
                } else {
                    let state = if state.is_empty() {
                        "unreachable".to_string()
                    } else {
                        state
                    };
                    Err(format!(
                        "no systemd user session (state: {state}); try `loginctl enable-linger $USER`; {HINT}"
                    ))
                }
            }
        }
    }

    fn systemctl(op: ServiceOp) -> Result<String> {
        let args = systemctl_user_args(op);
        let out = Command::new("systemctl")
            .args(&args)
            .output()
            .map_err(Error::Io)?;
        if !out.status.success() {
            return Err(Error::Other(format!(
                "systemctl {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn install(program: &Path, socket: &Path) -> Result<()> {
        systemd_available().map_err(Error::Other)?;
        crate::private_fs::create_dir_all(&log_dir())?;
        let unit = service_file_path();
        if let Some(parent) = unit.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&unit, generate_unit(program, socket))?;
        for &op in &[ServiceOp::DaemonReload, ServiceOp::EnableNow] {
            systemctl(op)?;
        }
        Ok(())
    }

    pub fn uninstall() -> Result<()> {
        let _ = systemctl(ServiceOp::DisableNow);
        let unit = service_file_path();
        if unit.exists() {
            std::fs::remove_file(&unit)?;
        }
        let _ = systemctl(ServiceOp::DaemonReload);
        Ok(())
    }

    pub fn start() -> Result<()> {
        // restart = start-or-restart, the parity of `launchctl kickstart -k`.
        systemctl(ServiceOp::Restart).map(|_| ())
    }

    pub fn stop() -> Result<()> {
        systemctl(ServiceOp::Stop).map(|_| ())
    }

    pub fn status() -> Result<String> {
        if !service_file_path().exists() {
            return Ok("not installed".to_string());
        }
        // `is-active` exits non-zero for inactive/failed, but stdout still carries the state.
        let out = Command::new("systemctl")
            .args(systemctl_user_args(ServiceOp::IsActive))
            .output()
            .map_err(Error::Io)?;
        let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok(if state.is_empty() {
            "unknown".to_string()
        } else {
            state
        })
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use crate::process::background_command;

    /// The task's path in the Task Scheduler library - no file on disk, but callers print it
    /// after install the way the Unix arms print the plist/unit path.
    pub fn service_file_path() -> PathBuf {
        PathBuf::from(format!(r"\{TASK_NAME}"))
    }

    fn schtasks(args: &[&str]) -> Result<String> {
        let out = background_command("schtasks")
            .args(args)
            .output()
            .map_err(Error::Io)?;
        if !out.status.success() {
            return Err(Error::Other(format!(
                "schtasks {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn schtasks_op(op: TaskOp) -> Result<String> {
        schtasks(&schtasks_args(op))
    }

    pub fn install(program: &Path, socket: &Path) -> Result<()> {
        crate::private_fs::create_dir_all(&log_dir())?;
        let run = task_run_command(program, socket);
        let args = schtasks_create_args(&run);
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        schtasks(&argv)?;
        tune_task();
        // Start it now too - parity with launchd bootstrap and `systemctl enable --now`.
        schtasks_op(TaskOp::Run)?;
        Ok(())
    }

    /// Applies [`task_tuning_script`]. A failure is logged and otherwise ignored: the task is
    /// registered either way, and an install must not fail over a setting.
    fn tune_task() {
        let script = task_tuning_script();
        match background_command("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => tracing::warn!(
                "could not lift the scheduled task's default limits: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(error) => {
                tracing::warn!("could not lift the scheduled task's default limits: {error}")
            }
        }
    }

    pub fn uninstall() -> Result<()> {
        if schtasks_op(TaskOp::Query).is_err() {
            return Ok(());
        }
        let _ = schtasks_op(TaskOp::End);
        schtasks_op(TaskOp::Delete)?;
        Ok(())
    }

    pub fn start() -> Result<()> {
        // End-then-run = start-or-restart, the parity of `launchctl kickstart -k`.
        let _ = schtasks_op(TaskOp::End);
        schtasks_op(TaskOp::Run).map(|_| ())
    }

    pub fn stop() -> Result<()> {
        schtasks_op(TaskOp::End).map(|_| ())
    }

    pub fn status() -> Result<String> {
        match schtasks_op(TaskOp::Query) {
            Err(_) => Ok("not installed".to_string()),
            Ok(out) => Ok(parse_query_status(&out).unwrap_or_else(|| "unknown".to_string())),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod platform {
    use super::*;

    fn unsupported() -> Error {
        Error::Other(
            "service management is supported on macOS (launchd), Linux (systemd user units), and Windows (Task Scheduler)"
                .into(),
        )
    }

    pub fn service_file_path() -> PathBuf {
        PathBuf::new()
    }
    pub fn install(_program: &Path, _socket: &Path) -> Result<()> {
        Err(unsupported())
    }
    pub fn uninstall() -> Result<()> {
        Err(unsupported())
    }
    pub fn start() -> Result<()> {
        Err(unsupported())
    }
    pub fn stop() -> Result<()> {
        Err(unsupported())
    }
    pub fn status() -> Result<String> {
        Err(unsupported())
    }
}

pub use platform::{install, service_file_path, start, status, stop, uninstall};

/// Path to the daemon log file (stdout).
pub fn log_file() -> PathBuf {
    log_dir().join("repomond.out.log")
}

/// Best-effort guess at the `repomond` binary path (sibling of the current exe).
pub fn repomond_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join(format!("repomond{}", std::env::consts::EXE_SUFFIX));
            if cand.exists() {
                return cand;
            }
        }
    }
    PathBuf::from("repomond")
}

/// The bundled executable that runs the MCP bridge. It is a second name for the daemon binary,
/// not a second program: macOS reports a process by its executable (`comm`), so a bridge invoked
/// as `repomond` reads as another daemon in Activity Monitor no matter what `argv[0]` says.
pub const MCP_BRIDGE_BIN: &str = "repomond-mcp";

/// Whether `path` names the MCP bridge executable, ignoring any directory and `.exe` suffix.
pub fn is_mcp_bridge_name(path: &Path) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case(MCP_BRIDGE_BIN))
}

/// Whether this process was started under the bridge name. `argv[0]` and the executable are both
/// consulted so neither a rewritten argv nor a launcher that passes a bare name can hide it.
pub fn invoked_as_mcp_bridge() -> bool {
    let argv0 = std::env::args_os().next().map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    [argv0, exe]
        .into_iter()
        .flatten()
        .any(|path| is_mcp_bridge_name(&path))
}

/// How to launch the MCP bridge next to `daemon`: the dedicated executable when the install ships
/// one, otherwise the daemon and its `mcp` subcommand. Installs without the bridge (a plain
/// `cargo install`, or any config written before the rename) keep working unchanged.
pub fn mcp_bridge_argv_beside(daemon: &Path) -> (PathBuf, &'static [&'static str]) {
    let bridge = daemon
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(format!("{MCP_BRIDGE_BIN}{}", std::env::consts::EXE_SUFFIX)));
    match bridge.filter(|path| path.is_file()) {
        Some(bridge) => (bridge, &[]),
        None => (daemon.to_path_buf(), &["mcp"]),
    }
}

/// [`mcp_bridge_argv_beside`] for the daemon this install actually ships.
pub fn mcp_bridge_argv() -> (PathBuf, &'static [&'static str]) {
    mcp_bridge_argv_beside(&repomond_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_contains_program_and_socket() {
        let xml = generate_plist(
            Path::new("/usr/local/bin/repomond"),
            Path::new("/tmp/r.sock"),
        );
        assert!(xml.contains("com.repomon.daemon"));
        assert!(xml.contains("/usr/local/bin/repomond"));
        assert!(xml.contains("/tmp/r.sock"));
        assert!(xml.contains("<key>RunAtLoad</key>"));
    }

    #[test]
    fn plist_keeps_the_daemon_out_of_the_throttled_band_and_lifts_the_descriptor_limit() {
        let xml = generate_plist(
            Path::new("/usr/local/bin/repomond"),
            Path::new("/tmp/r.sock"),
        );
        // A Background job is starved exactly when the machine is busy; see `generate_plist`.
        assert!(
            xml.contains("<key>ProcessType</key>\n    <string>Interactive</string>"),
            "{xml}"
        );
        assert!(!xml.contains("Background"));
        assert!(
            xml.contains(
                "<key>SoftResourceLimits</key>\n    <dict>\n        <key>NumberOfFiles</key>\n        <integer>10240</integer>\n    </dict>"
            ),
            "{xml}"
        );
        // Still one well-formed dictionary: every opened key section is closed.
        assert_eq!(
            xml.matches("<dict>").count(),
            xml.matches("</dict>").count()
        );
        assert!(xml.trim_end().ends_with("</plist>"));
    }

    #[test]
    fn unit_contains_exec_socket_and_logs() {
        let unit = generate_unit(
            Path::new("/usr/local/bin/repomond"),
            Path::new("/tmp/r.sock"),
        );
        assert!(unit.contains(r#"ExecStart="/usr/local/bin/repomond" --socket "/tmp/r.sock""#));
        assert!(unit.contains("Restart=always"));
        assert!(unit.contains("WantedBy=default.target"));
        assert!(unit.contains("StandardOutput=append:"));
        assert!(unit.contains("repomond.err.log"));
    }

    #[test]
    fn unit_lifts_the_descriptor_limit_inside_the_service_section() {
        let unit = generate_unit(
            Path::new("/usr/local/bin/repomond"),
            Path::new("/tmp/r.sock"),
        );
        let service = unit
            .split("[Service]")
            .nth(1)
            .and_then(|rest| rest.split("[Install]").next())
            .expect("a [Service] section before [Install]");
        assert!(
            service.lines().any(|line| line == "LimitNOFILE=65536"),
            "{unit}"
        );
    }

    #[test]
    fn systemctl_argv_shapes() {
        assert_eq!(
            systemctl_user_args(ServiceOp::EnableNow),
            ["--user", "enable", "--now", "repomon.service"]
        );
        assert_eq!(
            systemctl_user_args(ServiceOp::DaemonReload),
            ["--user", "daemon-reload"]
        );
        assert_eq!(
            systemctl_user_args(ServiceOp::IsActive),
            ["--user", "is-active", "repomon.service"]
        );
        assert_eq!(
            systemctl_user_args(ServiceOp::Stop),
            ["--user", "stop", "repomon.service"]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn service_file_is_the_user_unit() {
        assert!(service_file_path().ends_with("systemd/user/repomon.service"));
    }

    #[test]
    fn schtasks_create_argv_is_a_logon_task() {
        let run = task_run_command(
            Path::new(r"C:\Users\u\.cargo\bin\repomond.exe"),
            Path::new(r"\\.\pipe\repomon-u"),
        );
        assert_eq!(
            run,
            r#""C:\Users\u\.cargo\bin\repomond.exe" --socket "\\.\pipe\repomon-u""#
        );
        let args = schtasks_create_args(&run);
        assert_eq!(
            args,
            [
                "/Create",
                "/TN",
                "RepomonDaemon",
                "/SC",
                "ONLOGON",
                "/TR",
                run.as_str(),
                "/F"
            ]
        );
    }

    #[test]
    fn task_tuning_lifts_priority_battery_and_time_limits() {
        let script = task_tuning_script();
        assert!(script.contains("Get-ScheduledTask -TaskName 'RepomonDaemon'"));
        assert!(script.contains("$t.Settings.Priority = 4"));
        assert!(script.contains("$t.Settings.DisallowStartIfOnBatteries = $false"));
        assert!(script.contains("$t.Settings.StopIfGoingOnBatteries = $false"));
        assert!(script.contains("$t.Settings.ExecutionTimeLimit = 'PT0S'"));
        assert!(script.contains("Set-ScheduledTask -InputObject $t"));
        // One line: it is passed as a single -Command argument.
        assert!(!script.contains('\n'));
    }

    #[test]
    fn schtasks_argv_shapes() {
        assert_eq!(
            schtasks_args(TaskOp::Delete),
            ["/Delete", "/TN", "RepomonDaemon", "/F"]
        );
        assert_eq!(schtasks_args(TaskOp::Run), ["/Run", "/TN", "RepomonDaemon"]);
        assert_eq!(schtasks_args(TaskOp::End), ["/End", "/TN", "RepomonDaemon"]);
        assert_eq!(
            schtasks_args(TaskOp::Query),
            ["/Query", "/TN", "RepomonDaemon", "/FO", "CSV", "/NH"]
        );
    }

    #[test]
    fn query_status_parses_csv_row() {
        let csv = "\"RepomonDaemon\",\"7/19/2026 9:00:00 AM\",\"Ready\"\r\n";
        assert_eq!(parse_query_status(csv).as_deref(), Some("Ready"));
        assert_eq!(parse_query_status(""), None);
        assert_eq!(parse_query_status("\r\n"), None);
    }

    #[test]
    fn only_the_bridge_executable_answers_to_the_bridge_name() {
        assert!(is_mcp_bridge_name(Path::new(
            "/Applications/Repomon.app/Contents/MacOS/repomond-mcp"
        )));
        assert!(is_mcp_bridge_name(Path::new(
            "/Program Files/Repomon/repomond-mcp.exe"
        )));
        assert!(!is_mcp_bridge_name(Path::new("/usr/local/bin/repomond")));
        assert!(!is_mcp_bridge_name(Path::new("/usr/local/bin/repomon")));
        assert!(!is_mcp_bridge_name(Path::new(
            "/usr/local/bin/repomond-mcp-backup"
        )));
        assert!(!is_mcp_bridge_name(Path::new("")));
    }

    #[test]
    fn bridge_argv_prefers_the_dedicated_executable_over_the_subcommand() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = dir
            .path()
            .join(format!("repomond{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&daemon, b"").unwrap();

        // An install with no bridge beside the daemon keeps naming the subcommand, which is what
        // every config written before the rename already says.
        let (program, args) = mcp_bridge_argv_beside(&daemon);
        assert_eq!(program, daemon);
        assert_eq!(args, ["mcp"]);

        let bridge = dir
            .path()
            .join(format!("{MCP_BRIDGE_BIN}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&bridge, b"").unwrap();
        let (program, args) = mcp_bridge_argv_beside(&daemon);
        assert_eq!(program, bridge);
        assert!(args.is_empty(), "the bridge needs no subcommand: {args:?}");
    }

    #[test]
    fn bridge_argv_tolerates_a_bare_daemon_name_with_no_directory() {
        let (program, args) = mcp_bridge_argv_beside(Path::new("repomond"));
        assert_eq!(program, Path::new("repomond"));
        assert_eq!(args, ["mcp"]);
    }

    #[test]
    fn launchd_stop_keeps_service_installed_and_start_bootstraps_it_back() {
        assert_eq!(
            launchd_status_from_probe(Some("1234\t0\tcom.repomon.daemon".into()), true),
            "1234\t0\tcom.repomon.daemon"
        );
        assert_eq!(launchd_status_from_probe(None, true), "stopped");
        assert_eq!(launchd_status_from_probe(None, false), "not installed");

        let plist = Path::new("/Users/u/Library/LaunchAgents/com.repomon.daemon.plist");
        let mut calls: Vec<Vec<String>> = Vec::new();
        drive_launchd_start("gui/501", plist, true, |args| {
            calls.push(args.iter().map(|s| (*s).to_string()).collect());
            if args.first().copied() == Some("kickstart") && args.contains(&"-k") {
                Err(Error::Other("Could not find service".into()))
            } else {
                Ok(String::new())
            }
        })
        .expect("start should bootstrap a stopped plist");

        assert_eq!(
            calls,
            vec![
                vec!["kickstart", "-k", "gui/501/com.repomon.daemon"],
                vec![
                    "bootstrap",
                    "gui/501",
                    "/Users/u/Library/LaunchAgents/com.repomon.daemon.plist"
                ],
                vec!["kickstart", "gui/501/com.repomon.daemon"],
            ]
        );

        let err = drive_launchd_start("gui/501", plist, false, |_| {
            Err(Error::Other("Could not find service".into()))
        })
        .unwrap_err();
        assert!(err.to_string().contains("Could not find service"));
    }

    #[test]
    fn drive_launchd_start_retries_bootstrap_after_recent_bootout() {
        let plist = Path::new("/Users/u/Library/LaunchAgents/com.repomon.daemon.plist");
        let mut calls: Vec<Vec<String>> = Vec::new();
        let mut sleeps: Vec<std::time::Duration> = Vec::new();
        let mut bootstrap_attempts = 0usize;

        drive_launchd_start_with_retry(
            "gui/501",
            plist,
            true,
            |args| {
                calls.push(args.iter().map(|s| (*s).to_string()).collect());
                if args.first().copied() == Some("kickstart") && args.contains(&"-k") {
                    Err(Error::Other("Could not find service".into()))
                } else if args.first().copied() == Some("bootstrap") {
                    bootstrap_attempts += 1;
                    if bootstrap_attempts <= 2 {
                        Err(Error::Other(
                            "launchctl bootstrap failed: 5: Input/output error".into(),
                        ))
                    } else {
                        Ok(String::new())
                    }
                } else {
                    Ok(String::new())
                }
            },
            |delay| sleeps.push(delay),
        )
        .expect("bootstrap should succeed on the 3rd attempt after transient bootout errors");

        assert_eq!(
            sleeps,
            vec![
                std::time::Duration::from_millis(250),
                std::time::Duration::from_millis(500),
            ]
        );
        assert_eq!(
            calls,
            vec![
                vec!["kickstart", "-k", "gui/501/com.repomon.daemon"],
                vec![
                    "bootstrap",
                    "gui/501",
                    "/Users/u/Library/LaunchAgents/com.repomon.daemon.plist",
                ],
                vec![
                    "bootstrap",
                    "gui/501",
                    "/Users/u/Library/LaunchAgents/com.repomon.daemon.plist",
                ],
                vec![
                    "bootstrap",
                    "gui/501",
                    "/Users/u/Library/LaunchAgents/com.repomon.daemon.plist",
                ],
                vec!["kickstart", "gui/501/com.repomon.daemon"],
            ]
        );

        let mut fail_sleeps: Vec<std::time::Duration> = Vec::new();
        let mut fail_bootstraps = 0usize;
        let err = drive_launchd_start_with_retry(
            "gui/501",
            plist,
            true,
            |args| {
                if args.first().copied() == Some("bootstrap") {
                    fail_bootstraps += 1;
                    Err(Error::Other(format!("bootstrap failed #{fail_bootstraps}")))
                } else {
                    Err(Error::Other("Could not find service".into()))
                }
            },
            |delay| fail_sleeps.push(delay),
        )
        .unwrap_err();
        assert_eq!(fail_bootstraps, 6);
        assert!(err.to_string().contains("bootstrap failed #6"));
        assert_eq!(
            fail_sleeps,
            vec![
                std::time::Duration::from_millis(250),
                std::time::Duration::from_millis(500),
                std::time::Duration::from_millis(500),
                std::time::Duration::from_millis(750),
                std::time::Duration::from_millis(1000),
            ]
        );
    }
}
