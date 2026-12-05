//! Child-process setup shared by daemon-facing helpers.

use std::ffi::OsStr;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// Creates a utility command without a visible Windows console, using normal process creation on
/// other platforms.
pub fn background_command<S: AsRef<OsStr>>(program: S) -> Command {
    let command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = command;
        command.creation_flags(WINDOWS_CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    command
}

pub const WINDOWS_CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const WINDOWS_CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Ceiling for `ps`/`lsof` style probes. A starved machine can take seconds to fork; a probe
/// that takes longer than this is answering a question nobody is still asking.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// The soft open-file limit before and after [`raise_open_file_limit`], for a log line once
/// logging exists. `None` until it has run, and when the limit could not be read.
static OPEN_FILE_LIMIT: std::sync::OnceLock<Option<(u64, u64)>> = std::sync::OnceLock::new();

/// Raises this process's soft open-file limit toward its hard limit. Call once, before threads.
///
/// A daemon started by launchd or from the Dock inherits a soft limit of 256. A busy fleet
/// (pipes for every helper process, sockets, watchers, transcripts) exhausts that, and each
/// failure then surfaces as some unrelated probe "failing". Children inherit the raised limit.
pub fn raise_open_file_limit() {
    OPEN_FILE_LIMIT.get_or_init(raise_open_file_limit_now);
}

/// What [`raise_open_file_limit`] did: `(before, after)`.
pub fn open_file_limit_change() -> Option<(u64, u64)> {
    OPEN_FILE_LIMIT.get().copied().flatten()
}

// `rlim_t` is `u64` on the targets built today but not on every Unix, so the casts stay.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn raise_open_file_limit_now() -> Option<(u64, u64)> {
    // macOS rejects `RLIM_INFINITY` here; `OPEN_MAX` is the most it accepts. Elsewhere the cap
    // keeps programs that walk every possible descriptor at startup from crawling.
    #[cfg(target_os = "macos")]
    const CEILING: u64 = 10_240;
    #[cfg(not(target_os = "macos"))]
    const CEILING: u64 = 65_536;

    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return None;
    }
    let before = limit.rlim_cur as u64;
    let wanted = (limit.rlim_max as u64).min(CEILING);
    if wanted <= before {
        return Some((before, before));
    }
    limit.rlim_cur = wanted as libc::rlim_t;
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Some((before, before));
    }
    Some((before, wanted))
}

#[cfg(not(unix))]
fn raise_open_file_limit_now() -> Option<(u64, u64)> {
    None
}

/// Runs the calling thread at user-initiated priority on macOS; does nothing elsewhere.
///
/// Compilers started from agent shells run at default quality of service. The daemon answers a
/// person looking at a screen, so its threads must not be scheduled below the work it supervises.
/// Meant for a runtime's `on_thread_start`.
pub fn prefer_interactive_scheduling() {
    #[cfg(target_os = "macos")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0);
    }
}

/// Runs `command` to completion like [`Command::output`], but never waits past `limit`.
///
/// Stdin is null and both output pipes are drained while the child runs, so a child that writes
/// more than a pipe buffer cannot wedge. A child that outlives the limit is killed and reaped
/// through its own handle and reported as [`Error::Timeout`], which is deliberately not an I/O
/// error and not an empty result: the caller did not learn that anything is absent.
pub fn output_with_deadline(command: &mut Command, limit: Duration) -> Result<Output> {
    run_bounded(command, None, limit)
}

/// [`output_with_deadline`] for a child that reads `input` on stdin and then sees end of file.
pub fn output_with_deadline_and_stdin(
    command: &mut Command,
    input: &[u8],
    limit: Duration,
) -> Result<Output> {
    run_bounded(command, Some(input), limit)
}

fn run_bounded(command: &mut Command, input: Option<&[u8]>, limit: Duration) -> Result<Output> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(Error::Io)?;
    let deadline = Instant::now() + limit;
    let stdin = child.stdin.take();
    // The writer is scoped so it can borrow `input`. It cannot outlive a timeout: killing the
    // child closes the read end, which fails the pending write and lets the scope join.
    let (drained, wrote) = std::thread::scope(|scope| {
        let writer = match stdin.zip(input) {
            None => None,
            // `Builder` rather than `scope.spawn`: a machine out of threads is an error to
            // report, not a panic to unwind through the caller.
            Some((mut pipe, bytes)) => {
                let spawned = std::thread::Builder::new().spawn_scoped(scope, move || {
                    use std::io::Write;
                    pipe.write_all(bytes)
                    // `pipe` drops here, which is the child's end of file.
                });
                match spawned {
                    Ok(writer) => Some(writer),
                    Err(error) => {
                        reap_after_kill(&mut child);
                        return (Err(error), Ok(()));
                    }
                }
            }
        };
        let drained = drain_and_wait(&mut child, deadline);
        if !matches!(drained, Ok(Some(_))) {
            reap_after_kill(&mut child);
        }
        let wrote = writer.map_or(Ok(()), |writer| {
            writer
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the stdin writer panicked")))
        });
        (drained, wrote)
    });
    match (drained, wrote) {
        (Ok(Some(output)), Ok(())) => Ok(output),
        // The child finished, but not on the input it was meant to have.
        (Ok(Some(_)), Err(error)) => Err(Error::Io(error)),
        // A timeout stays a timeout even though killing the child also broke the writer's pipe.
        (Ok(None), _) => Err(Error::Timeout(format!(
            "{} did not finish within {limit:?}",
            describe(command)
        ))),
        (Err(error), _) => Err(Error::Io(error)),
    }
}

/// The program and its first argument that is not an option, enough to name the call in a log
/// line without echoing typed text or paths.
fn describe(command: &Command) -> String {
    let program = std::path::Path::new(command.get_program())
        .file_name()
        .unwrap_or(command.get_program())
        .to_string_lossy()
        .into_owned();
    // A subcommand looks like `send-keys` or `worktree`: lowercase words, nothing that could be a
    // path, a pid, an option or typed text.
    let verb = command
        .get_args()
        .map(|arg| arg.to_string_lossy())
        .find(|arg| {
            arg.starts_with(|c: char| c.is_ascii_lowercase())
                && arg.chars().all(|c| c.is_ascii_lowercase() || c == '-')
        });
    match verb {
        Some(verb) => format!("{program} {verb}"),
        None => program,
    }
}

fn reap_after_kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Waits for an exit that both closed pipes say is imminent. The first check almost always
/// succeeds; the yields and short sleeps only cover the instants between a process closing its
/// descriptors and becoming waitable, and a child that closed its output yet keeps running.
fn wait_until(child: &mut Child, deadline: Instant) -> std::io::Result<Option<ExitStatus>> {
    let mut pause = Duration::from_micros(200);
    let mut attempt = 0u32;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        if attempt < 16 {
            attempt += 1;
            std::thread::yield_now();
        } else {
            std::thread::sleep(pause.min(deadline - now));
            pause = (pause * 2).min(Duration::from_millis(10));
        }
    }
}

/// Reads once from a pipe that `poll` reported ready. Returns true when the pipe is finished.
#[cfg(unix)]
fn read_some<R: std::io::Read>(
    pipe: Option<&mut R>,
    chunk: &mut [u8],
    into: &mut Vec<u8>,
) -> std::io::Result<bool> {
    let Some(pipe) = pipe else { return Ok(true) };
    match pipe.read(chunk) {
        Ok(0) => Ok(true),
        Ok(n) => {
            into.extend_from_slice(&chunk[..n]);
            Ok(false)
        }
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => Ok(false),
        Err(error) => Err(error),
    }
}

/// Drains both pipes with `poll(2)` so one thread serves them without sleeping between reads.
#[cfg(unix)]
fn drain_and_wait(child: &mut Child, deadline: Instant) -> std::io::Result<Option<Output>> {
    use std::os::fd::AsRawFd;

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut chunk = [0u8; 16 * 1024];

    while stdout.is_some() || stderr.is_some() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let mut fds = [
            libc::pollfd {
                fd: stdout.as_ref().map_or(-1, |pipe| pipe.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stderr.as_ref().map_or(-1, |pipe| pipe.as_raw_fd()),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // Round up so a sub-millisecond remainder cannot turn into a busy loop of zero timeouts.
        let wait_ms = remaining
            .as_millis()
            .saturating_add(1)
            .min(i32::MAX as u128) as libc::c_int;
        // A negative descriptor is skipped by poll, which is how a finished pipe drops out.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait_ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            continue; // the loop head decides whether the deadline has passed
        }
        // Hang-up and error are reported in `revents` unasked, and a read is how each resolves:
        // it returns what is left, then zero.
        if fds[0].revents != 0 && read_some(stdout.as_mut(), &mut chunk, &mut out)? {
            stdout = None;
        }
        if fds[1].revents != 0 && read_some(stderr.as_mut(), &mut chunk, &mut err)? {
            stderr = None;
        }
    }

    Ok(wait_until(child, deadline)?.map(|status| Output {
        status,
        stdout: out,
        stderr: err,
    }))
}

/// Platforms without `poll(2)` over pipes: one reader thread per pipe, joined through channels
/// that honor the deadline. Compiled under test everywhere so the logic is exercised off Windows.
#[cfg(any(not(unix), test))]
fn drain_and_wait_threaded(
    child: &mut Child,
    deadline: Instant,
) -> std::io::Result<Option<Output>> {
    use std::io::Read;
    use std::sync::mpsc;

    type Drained = mpsc::Receiver<std::io::Result<Vec<u8>>>;

    fn reader<R: Read + Send + 'static>(pipe: Option<R>) -> std::io::Result<Drained> {
        let (tx, rx) = mpsc::channel();
        match pipe {
            Some(mut pipe) => {
                // Detached on purpose: after a timeout the pipe closes when the child dies, and
                // a grandchild holding it open must not hold the caller as well. `Builder` so
                // that a machine out of threads is an error here and not a panic.
                std::thread::Builder::new().spawn(move || {
                    let mut bytes = Vec::new();
                    let read = pipe.read_to_end(&mut bytes).map(|_| bytes);
                    let _ = tx.send(read);
                })?;
            }
            None => {
                let _ = tx.send(Ok(Vec::new()));
            }
        }
        Ok(rx)
    }

    let out_rx = reader(child.stdout.take())?;
    let err_rx = reader(child.stderr.take())?;
    let mut collected = Vec::with_capacity(2);
    for rx in [out_rx, err_rx] {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(Ok(bytes)) => collected.push(bytes),
            Ok(Err(error)) => return Err(error),
            Err(_) => return Ok(None),
        }
    }
    let stderr = collected.pop().unwrap_or_default();
    let stdout = collected.pop().unwrap_or_default();
    Ok(wait_until(child, deadline)?.map(|status| Output {
        status,
        stdout,
        stderr,
    }))
}

#[cfg(not(unix))]
fn drain_and_wait(child: &mut Child, deadline: Instant) -> std::io::Result<Option<Output>> {
    drain_and_wait_threaded(child, deadline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_flags_match_winbase_contract() {
        assert_eq!(WINDOWS_CREATE_NO_WINDOW, 0x0800_0000);
        assert_eq!(WINDOWS_CREATE_NEW_PROCESS_GROUP, 0x0000_0200);
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    #[cfg(unix)]
    #[test]
    fn a_child_past_its_deadline_is_killed_reaped_and_reported_as_a_timeout() {
        let started = Instant::now();
        let mut command = sh("exec sleep 5");
        let error = output_with_deadline(&mut command, Duration::from_millis(200)).unwrap_err();
        assert!(matches!(error, Error::Timeout(_)), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the deadline must bound the wait, took {:?}",
            started.elapsed()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_timed_out_child_leaves_no_zombie() {
        // The helper owns the only handle to its child, so the pid has to come from the child
        // itself: it writes it to a file before it starts waiting. A loaded machine may kill the
        // shell before it gets that far, so a longer deadline gets a second chance.
        for limit in [Duration::from_millis(400), Duration::from_secs(5)] {
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("pid");
            let mut command = sh(&format!(
                "echo $$ > '{}'; exec sleep 30",
                pid_file.display()
            ));
            let error = output_with_deadline(&mut command, limit).unwrap_err();
            assert!(matches!(error, Error::Timeout(_)), "{error}");
            let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
            else {
                continue;
            };
            // A reaped process has no /proc entry at all; a zombie would still have one.
            assert!(
                !std::path::Path::new(&format!("/proc/{pid}")).exists(),
                "pid {pid} survived as a zombie or a live process"
            );
            return;
        }
        panic!("the child never recorded its pid, so nothing was verified");
    }

    #[cfg(unix)]
    #[test]
    fn output_larger_than_a_pipe_buffer_is_captured_in_full_on_both_streams() {
        let mut command = sh("head -c 300000 /dev/zero | tr '\\0' 'a'; \
             head -c 250000 /dev/zero | tr '\\0' 'b' 1>&2");
        let output = output_with_deadline(&mut command, Duration::from_secs(30)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 300_000);
        assert!(output.stdout.iter().all(|b| *b == b'a'));
        assert_eq!(output.stderr.len(), 250_000);
        assert!(output.stderr.iter().all(|b| *b == b'b'));
    }

    #[cfg(unix)]
    #[test]
    fn a_nonzero_exit_is_an_ordinary_output_not_an_error() {
        let mut command = sh("echo out; echo err 1>&2; exit 3");
        let output = output_with_deadline(&mut command, Duration::from_secs(30)).unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }

    #[cfg(unix)]
    #[test]
    fn stdin_input_larger_than_a_pipe_buffer_reaches_the_child_and_ends() {
        let input = vec![b'z'; 400_000];
        let mut command = sh("wc -c");
        let output =
            output_with_deadline_and_stdin(&mut command, &input, Duration::from_secs(30)).unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "400000");
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_never_reads_its_stdin_still_times_out() {
        let input = vec![b'z'; 400_000];
        let started = Instant::now();
        let mut command = sh("exec sleep 30");
        let error =
            output_with_deadline_and_stdin(&mut command, &input, Duration::from_millis(300))
                .unwrap_err();
        assert!(matches!(error, Error::Timeout(_)), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn raising_the_open_file_limit_never_lowers_it_and_is_reported() {
        #[allow(clippy::unnecessary_cast)] // see `raise_open_file_limit_now`
        let read = || {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                0
            );
            (limit.rlim_cur as u64, limit.rlim_max as u64)
        };
        let (soft_before, hard) = read();
        raise_open_file_limit();
        let (soft_after, hard_after) = read();
        assert_eq!(hard_after, hard, "the hard limit is never touched");
        assert!(soft_after >= soft_before);
        assert!(soft_after <= hard);
        let (before, after) = open_file_limit_change().expect("the limit was readable");
        assert!(after >= before);
        assert_eq!(after, soft_after);
        // A second call is a no-op and keeps the first report.
        raise_open_file_limit();
        assert_eq!(open_file_limit_change(), Some((before, after)));
        prefer_interactive_scheduling(); // must be callable on every platform
    }

    #[test]
    fn a_missing_program_is_an_io_error_not_a_timeout() {
        let mut command = Command::new("repomon-no-such-program-for-tests");
        let error = output_with_deadline(&mut command, Duration::from_secs(5)).unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn the_threaded_drain_matches_the_poll_drain() {
        let spawn = |script: &str| {
            sh(script)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut child = spawn("head -c 200000 /dev/zero | tr '\\0' 'x'; echo done 1>&2; exit 4");
        let output = drain_and_wait_threaded(&mut child, Instant::now() + Duration::from_secs(30))
            .unwrap()
            .expect("finishes inside the deadline");
        assert_eq!(output.status.code(), Some(4));
        assert_eq!(output.stdout.len(), 200_000);
        assert_eq!(output.stderr, b"done\n");

        let mut slow = spawn("exec sleep 5");
        let started = Instant::now();
        let timed_out =
            drain_and_wait_threaded(&mut slow, Instant::now() + Duration::from_millis(200))
                .unwrap();
        assert!(timed_out.is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
        reap_after_kill(&mut slow);
    }

    #[test]
    fn timeout_messages_name_the_call_without_its_arguments() {
        let mut command = Command::new("/usr/bin/tmux");
        command.args([
            "-S",
            "/run/user/1/tmux/repomon",
            "send-keys",
            "-l",
            "secret text",
        ]);
        assert_eq!(describe(&command), "tmux send-keys");
        assert_eq!(describe(&Command::new("ps")), "ps");
    }
}
