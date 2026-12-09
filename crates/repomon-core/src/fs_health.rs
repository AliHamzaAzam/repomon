//! Tells a directory that answers from one whose filesystem has stopped answering.
//!
//! A worktree can live on a drive that hangs: a USB disk that dropped off the bus, a network
//! share whose server went away. Nothing fails there. Every read simply never returns, and a
//! process stuck in one cannot be interrupted or killed. A fleet read that touches such a path
//! directly therefore never answers, for every lane, not just the one on that drive.
//!
//! [`responsive`] asks the question on a thread of its own and waits a bounded time for the
//! answer. A path that does not answer costs exactly one parked thread for as long as it stays
//! hung; every later question about it is answered "no" at once, until that thread's read
//! finally returns.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long a path that answered is trusted to still be answering.
const TRUST_FOR: Duration = Duration::from_secs(5);

/// How long the first question about a path waits for its probe. A healthy disk answers in
/// microseconds; this only has to be longer than a busy machine takes to schedule a thread.
const PROBE_WAIT: Duration = Duration::from_millis(1500);

/// Remembered answers. Past this the map is cleared: it only saves probes, and a path with a
/// probe still in flight is kept.
const REMEMBERED: usize = 4096;

/// Maximum concurrent callers permitted to park on an in-flight probe during its initial wait.
const MAX_WAITERS_PER_PATH: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProbePhase {
    /// Thread spawned, not yet scheduled on CPU to enter `probe()`.
    Queued,
    /// Thread started `probe()` at this instant.
    Running(Instant),
    /// `probe()` finished and recorded `Health::Answered`.
    Answered,
}

type ProbeSignal = Arc<(Mutex<ProbePhase>, Condvar)>;

struct WaiterGuard(Arc<AtomicUsize>);

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
enum Health {
    /// Answered at this instant.
    Answered(Instant),
    /// A probe queued at `queued_at` with initial wait budget `probe_wait`. Concurrent callers
    /// share the same signal up to `MAX_WAITERS_PER_PATH` while the probe is in flight.
    Probing {
        queued_at: Instant,
        probe_wait: Duration,
        signal: ProbeSignal,
        waiters: Arc<AtomicUsize>,
    },
}

type Paths = Arc<Mutex<HashMap<PathBuf, Health>>>;

fn paths() -> &'static Paths {
    static PATHS: OnceLock<Paths> = OnceLock::new();
    PATHS.get_or_init(Default::default)
}

/// Read something small that must come from the device: listing metadata alone can be answered
/// from the kernel's cache long after the drive stopped. A worktree's `.git` is a file, a main
/// checkout's is a directory holding `HEAD`, and anything else is just listed.
fn touch(path: &Path) {
    use std::io::Read;
    let mut byte = [0u8; 1];
    let git = path.join(".git");
    if let Ok(mut file) = std::fs::File::open(&git) {
        if file.read(&mut byte).is_ok() {
            return;
        }
        if let Ok(mut head) = std::fs::File::open(git.join("HEAD")) {
            let _ = head.read(&mut byte);
        }
        return;
    }
    if let Ok(mut entries) = std::fs::read_dir(path) {
        let _ = entries.next();
    }
}

/// Whether `path` currently answers reads. A missing path answers (with an error) and so counts
/// as responsive: this is about hanging, not about existing.
///
/// Blocks for at most [`PROBE_WAIT`], and only on the first question about a path that turns out
/// to be hung. Safe to call from anywhere that may block that long.
pub fn responsive(path: &Path) -> bool {
    responsive_within(path, PROBE_WAIT, touch)
}

/// The paths currently known not to answer, for reporting.
pub fn unresponsive() -> Vec<PathBuf> {
    let now = Instant::now();
    paths()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|(path, health)| match health {
            Health::Probing {
                probe_wait, signal, ..
            } => {
                let phase = *signal.0.lock().unwrap_or_else(|e| e.into_inner());
                match phase {
                    ProbePhase::Running(started_at)
                        if now.saturating_duration_since(started_at)
                            >= PROBE_WAIT.max(*probe_wait) =>
                    {
                        Some(path.clone())
                    }
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

fn wait_for_probe(signal: &ProbeSignal, wait: Duration) -> bool {
    let (lock, cvar) = &**signal;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, _) = cvar
        .wait_timeout_while(guard, wait, |phase| *phase != ProbePhase::Answered)
        .unwrap_or_else(|e| e.into_inner());
    match *guard {
        ProbePhase::Answered => true,
        // Thread never got scheduled to enter `probe()` within `wait`: CPU starvation, not a hung drive.
        ProbePhase::Queued => true,
        ProbePhase::Running(started_at) => {
            let elapsed = Instant::now().saturating_duration_since(started_at);
            if elapsed >= wait {
                return false;
            }
            let extra = (wait - elapsed).min(Duration::from_millis(50));
            let (guard, _) = cvar
                .wait_timeout_while(guard, extra, |phase| *phase != ProbePhase::Answered)
                .unwrap_or_else(|e| e.into_inner());
            match *guard {
                ProbePhase::Answered | ProbePhase::Queued => true,
                ProbePhase::Running(s) => Instant::now().saturating_duration_since(s) < wait,
            }
        }
    }
}

fn responsive_within(path: &Path, wait: Duration, probe: fn(&Path)) -> bool {
    responsive_with_spawner(path, wait, probe, |f| {
        std::thread::Builder::new()
            .name("fs-health".into())
            .spawn(f)
            .map(|_| ())
    })
}

fn responsive_with_spawner<S>(path: &Path, wait: Duration, probe: fn(&Path), spawn: S) -> bool
where
    S: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
{
    let now = Instant::now();
    let signal = {
        let mut known = paths().lock().unwrap_or_else(|e| e.into_inner());
        match known.get(path) {
            Some(Health::Answered(at)) if now.duration_since(*at) < TRUST_FOR => return true,
            // One parked thread per hung path, never one per question. Callers arriving while the
            // probe is still inside its initial wait share that probe up to `MAX_WAITERS_PER_PATH`
            // instead of failing falsely, while excess callers return without parking.
            Some(Health::Probing {
                queued_at,
                probe_wait,
                signal,
                waiters,
            }) => {
                let phase = *signal.0.lock().unwrap_or_else(|e| e.into_inner());
                match phase {
                    ProbePhase::Answered => return true,
                    ProbePhase::Queued => {
                        let elapsed = now.saturating_duration_since(*queued_at);
                        if elapsed >= *probe_wait {
                            return true;
                        }
                        let remaining = *probe_wait - elapsed;
                        let mut current = waiters.load(Ordering::Acquire);
                        loop {
                            if current >= MAX_WAITERS_PER_PATH {
                                return true;
                            }
                            match waiters.compare_exchange_weak(
                                current,
                                current + 1,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ) {
                                Ok(_) => break,
                                Err(observed) => current = observed,
                            }
                        }
                        let _waiter = WaiterGuard(Arc::clone(waiters));
                        let shared = Arc::clone(signal);
                        drop(known);
                        return wait_for_probe(&shared, remaining.min(wait));
                    }
                    ProbePhase::Running(started_at) => {
                        let remaining = (started_at + *probe_wait).saturating_duration_since(now);
                        if remaining.is_zero() {
                            return false;
                        }
                        let mut current = waiters.load(Ordering::Acquire);
                        loop {
                            if current >= MAX_WAITERS_PER_PATH {
                                return false;
                            }
                            match waiters.compare_exchange_weak(
                                current,
                                current + 1,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ) {
                                Ok(_) => break,
                                Err(observed) => current = observed,
                            }
                        }
                        let _waiter = WaiterGuard(Arc::clone(waiters));
                        let shared = Arc::clone(signal);
                        drop(known);
                        return wait_for_probe(&shared, remaining.min(wait));
                    }
                }
            }
            _ => {}
        }
        if known.len() >= REMEMBERED {
            known.retain(|_, health| matches!(health, Health::Probing { .. }));
        }
        let signal = Arc::new((Mutex::new(ProbePhase::Queued), Condvar::new()));
        known.insert(
            path.to_path_buf(),
            Health::Probing {
                queued_at: now,
                probe_wait: wait,
                signal: Arc::clone(&signal),
                waiters: Arc::new(AtomicUsize::new(0)),
            },
        );
        signal
    };
    let owned = path.to_path_buf();
    let probe_signal = Arc::clone(&signal);
    let spawned = spawn(Box::new(move || {
        *probe_signal.0.lock().unwrap_or_else(|e| e.into_inner()) =
            ProbePhase::Running(Instant::now());
        probe(&owned);
        paths()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(owned, Health::Answered(Instant::now()));
        let (lock, cvar) = &*probe_signal;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = ProbePhase::Answered;
        cvar.notify_all();
    }));
    if spawned.is_err() {
        // No thread to ask on. Say nothing is wrong rather than hide every lane.
        paths()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
        let (lock, cvar) = &*signal;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = ProbePhase::Answered;
        cvar.notify_all();
        return true;
    }
    if wait_for_probe(&signal, wait) {
        return true;
    }
    tracing::warn!(
        path = %path.display(),
        "this path has stopped answering reads; its lane is shown from what was last known"
    );
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ordinary_and_a_missing_directory_both_answer() {
        let dir = tempfile::tempdir().unwrap();
        assert!(responsive(dir.path()));
        assert!(responsive(&dir.path().join("not-here")));
    }

    #[test]
    fn concurrent_probes_of_a_healthy_path_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        fn slow_healthy_probe(_: &Path) {
            std::thread::sleep(Duration::from_millis(80));
        }
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let p = path.clone();
                std::thread::spawn(move || {
                    responsive_within(&p, Duration::from_millis(1000), slow_healthy_probe)
                })
            })
            .collect();
        for handle in handles {
            assert!(
                handle.join().unwrap(),
                "concurrent caller falsely saw false while probe was in flight"
            );
        }
    }

    /// A named pipe with no writer blocks whoever opens it, which is how a read on a hung drive
    /// behaves: no error, no return.
    #[cfg(unix)]
    #[test]
    fn a_path_that_never_answers_is_reported_once_and_then_at_no_cost() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join(".git");
        let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        let started = Instant::now();
        assert!(!responsive_within(
            dir.path(),
            Duration::from_millis(200),
            touch
        ));
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(unresponsive().is_empty() || !unresponsive().contains(&dir.path().to_path_buf()));

        // While that probe is parked, the answer is immediate and starts no second thread.
        let started = Instant::now();
        for _ in 0..100 {
            assert!(!responsive_within(
                dir.path(),
                Duration::from_secs(5),
                touch
            ));
        }
        assert!(started.elapsed() < Duration::from_secs(1));

        // The drive comes back: the parked read returns and the path is trusted again.
        let writer = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        drop(writer);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !responsive_within(dir.path(), Duration::from_millis(200), |_| {}) {
            assert!(Instant::now() < deadline, "the path never recovered");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn excess_concurrent_callers_during_initial_hang_window_do_not_park() {
        static GATE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
        static ENTERED: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
        fn gated_probe(_: &Path) {
            {
                let (lock, cvar) = ENTERED.get_or_init(|| (Mutex::new(false), Condvar::new()));
                *lock.lock().unwrap() = true;
                cvar.notify_all();
            }
            let (lock, cvar) = GATE.get_or_init(|| (Mutex::new(false), Condvar::new()));
            let guard = lock.lock().unwrap();
            drop(cvar.wait_while(guard, |released| !*released).unwrap());
        }
        // Reset gate and entered flag before starting.
        {
            let (lock, _) = GATE.get_or_init(|| (Mutex::new(false), Condvar::new()));
            *lock.lock().unwrap() = false;
            let (lock, _) = ENTERED.get_or_init(|| (Mutex::new(false), Condvar::new()));
            *lock.lock().unwrap() = false;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let total = 24usize;
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        // Start the initial probe and wait until it is actively running inside `gated_probe`
        // so concurrent callers test the initial hang window (`ProbePhase::Running`).
        let mut handles = Vec::with_capacity(total);
        handles.push({
            let p = path.clone();
            let tx = done_tx.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                let ok = responsive_within(&p, Duration::from_secs(5), gated_probe);
                let elapsed = started.elapsed();
                let _ = tx.send((ok, elapsed));
                (ok, elapsed)
            })
        });
        {
            let (lock, cvar) = ENTERED.get_or_init(|| (Mutex::new(false), Condvar::new()));
            let guard = lock.lock().unwrap();
            drop(cvar.wait_while(guard, |entered| !*entered).unwrap());
        }

        let barrier = Arc::new(std::sync::Barrier::new(total - 1));
        for _ in 0..(total - 1) {
            let p = path.clone();
            let b = Arc::clone(&barrier);
            let tx = done_tx.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let started = Instant::now();
                let ok = responsive_within(&p, Duration::from_secs(5), gated_probe);
                let elapsed = started.elapsed();
                let _ = tx.send((ok, elapsed));
                (ok, elapsed)
            }));
        }
        drop(done_tx);

        // Wait 300ms while the probe is gated so fast-failing excess callers complete immediately
        // while parked callers stay blocked on the probe.
        std::thread::sleep(Duration::from_millis(300));
        let mut fast_false = 0usize;
        while let Ok((ok, elapsed)) = done_rx.try_recv() {
            if !ok && elapsed < Duration::from_millis(50) {
                fast_false += 1;
            }
        }

        // Release the gated probe so the remaining parked callers unblock cleanly.
        {
            let (lock, cvar) = GATE.get_or_init(|| (Mutex::new(false), Condvar::new()));
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        for handle in handles {
            let _ = handle.join().unwrap();
        }

        let min_fast_false = total - 1 - MAX_WAITERS_PER_PATH;
        assert!(
            fast_false >= min_fast_false,
            "expected at least {min_fast_false} excess callers to return false in <50ms, got {fast_false}"
        );
    }

    #[test]
    fn an_unscheduled_probe_thread_does_not_mark_a_healthy_path_unresponsive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        type QueuedProbe = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;
        let queued: QueuedProbe = Arc::new(Mutex::new(None));
        let spawns = Arc::new(AtomicUsize::new(0));

        let ok = responsive_with_spawner(&path, Duration::from_millis(30), |_| {}, {
            let queued = Arc::clone(&queued);
            let spawns = Arc::clone(&spawns);
            move |task| {
                spawns.fetch_add(1, Ordering::SeqCst);
                *queued.lock().unwrap() = Some(task);
                Ok(())
            }
        });
        assert!(
            ok,
            "unscheduled probe thread must not mark path unresponsive"
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(!unresponsive().contains(&path));

        // Subsequent calls while still Queued return true without spawning a second thread.
        let started = Instant::now();
        let ok_again = responsive_with_spawner(&path, Duration::from_millis(30), |_| {}, {
            let spawns = Arc::clone(&spawns);
            move |_| {
                spawns.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });
        assert!(ok_again);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_millis(20));
        assert!(!unresponsive().contains(&path));

        // Once the queued worker finally gets scheduled, it completes and records Answered.
        let task = queued.lock().unwrap().take().expect("queued probe task");
        task();
        let is_answered = matches!(
            paths().lock().unwrap().get(&path),
            Some(Health::Answered(_))
        );
        assert!(
            is_answered,
            "completed probe should record Health::Answered"
        );
        assert!(responsive_with_spawner(
            &path,
            Duration::from_millis(30),
            |_| {},
            {
                let spawns = Arc::clone(&spawns);
                move |_| {
                    spawns.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }
        ));
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }
}
