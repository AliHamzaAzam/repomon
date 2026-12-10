//! Tells a directory that answers from one whose filesystem has stopped answering.
//!
//! A worktree can live on a drive that hangs: a USB disk that dropped off the bus, a network
//! share whose server went away. Nothing fails there. Every read simply never returns, and a
//! process stuck in one cannot be interrupted or killed. A fleet read that touches such a path
//! directly therefore never answers, for every lane, not just the one on that drive.
//!
//! [`health`] asks the question on a thread of its own and waits a bounded time for the answer.
//! A path that does not answer costs exactly one parked thread for as long as it stays hung;
//! every later question about it is answered at once, until that thread's read finally returns.
//!
//! The answer has three values, because two different questions are asked of it:
//!
//! - "May I read this path now?" ([`responsive`]): only when a probe's read has returned within
//!   [`TRUST_FOR`] ([`Health::Answered`]). Anything else means the caller must not issue a read
//!   of its own, which could block for good.
//! - "Has this path stopped answering?" ([`unresponsive`], [`Health::Hung`]): only when a probe's
//!   read has been in flight for as long as described below. A probe that has not got that far
//!   ([`Health::NotYet`]) says nothing against the path, and a lane on it is not shown as last
//!   known.
//!
//! A caller told [`Health::NotYet`] uses the path as given, the last known good value (see
//! [`canonical`]), or skips optional work for this round.
//!
//! A probe that has not answered yet is not proof of a hung drive: on a machine whose CPU is
//! saturated the probe thread may simply not be getting time to run. So the deadline is not
//! measured in wall time but in the progress of a heartbeat thread that sleeps in short beats.
//! When the process is starved the heartbeat is starved with it and stops advancing, and no
//! verdict is reached. When the machine has CPU to spare the heartbeat keeps pace with the clock
//! and a hung drive is reported within [`PROBE_WAIT`]. A generous wall-clock limit still reports
//! a hung drive eventually on a machine that stays saturated.
//!
//! A probe moves through three phases, recorded on its own signal and never needing the shared
//! map's lock:
//!
//! - `Queued`: its thread exists but has not run yet. No read was issued: [`Health::NotYet`].
//! - `Running`: its read is in flight. [`Health::NotYet`] until the heartbeat has advanced by
//!   [`HUNG_AFTER`] (or [`STARVED_LIMIT`] of wall time has passed), [`Health::Hung`] after that.
//! - `Answered`: the read returned. The path is trusted for [`TRUST_FOR`], after which the next
//!   question starts a fresh probe.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long a path that answered is trusted to still be answering.
const TRUST_FOR: Duration = Duration::from_secs(5);

/// How long the first question about a path waits for its probe. A healthy disk answers in
/// microseconds; this only has to be longer than a busy machine takes to schedule a thread.
const PROBE_WAIT: Duration = Duration::from_millis(1500);

/// Heartbeat progress a running probe may use before its path counts as not answering. Kept
/// below [`PROBE_WAIT`] so that on a machine with CPU to spare the verdict on a hung drive
/// lands inside the first caller's wait, not just after it.
const HUNG_AFTER: Duration = Duration::from_millis(1200);

/// Wall time after which a running probe counts as hung however little the heartbeat moved, so
/// a dead drive is still reported on a machine that stays saturated.
const STARVED_LIMIT: Duration = Duration::from_secs(20);

/// How long the heartbeat sleeps between beats.
const BEAT: Duration = Duration::from_millis(100);

/// The most one beat may add to the heartbeat's progress. A beat that arrives late because the
/// process got no CPU adds no more than this, however late it is.
const BEAT_CREDIT: Duration = Duration::from_millis(150);

/// How often a parked caller looks again at a probe that has not answered.
const POLL: Duration = Duration::from_millis(25);

/// Remembered answers. Past this the map is cleared: it only saves probes, and a path with a
/// probe still in flight is kept.
const REMEMBERED: usize = 4096;

/// Maximum concurrent callers permitted to park on an in-flight probe during its initial wait.
const MAX_WAITERS_PER_PATH: usize = 8;

/// How long [`settle`] sleeps between questions.
const SETTLE_POLL: Duration = Duration::from_millis(100);

/// The time source a probe is judged by: the wall clock, and how far the heartbeat has got.
trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    /// Total progress the heartbeat has been seen to make. It advances with the wall clock while
    /// this process gets CPU, and stalls while it does not.
    fn progress(&self) -> Duration;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn progress(&self) -> Duration {
        heartbeat().progress(Instant::now())
    }
}

fn system_clock() -> Arc<dyn Clock> {
    static CLOCK: OnceLock<Arc<dyn Clock>> = OnceLock::new();
    Arc::clone(CLOCK.get_or_init(|| Arc::new(SystemClock)))
}

/// A thread that does nothing but sleep for [`BEAT`] and note that it woke. Its progress is the
/// sum of its beats, each capped at [`BEAT_CREDIT`], plus the time since the last beat under
/// the same cap.
struct Heartbeat {
    origin: Instant,
    /// Wall time from `origin` to the last beat, in microseconds.
    last_beat: AtomicU64,
    /// Progress credited up to the last beat, in microseconds.
    credited: AtomicU64,
    /// Set when the beating thread could not be started; progress then follows the wall clock.
    stopped: AtomicBool,
}

impl Heartbeat {
    fn new(origin: Instant) -> Self {
        Self {
            origin,
            last_beat: AtomicU64::new(0),
            credited: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
        }
    }

    fn micros(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.origin).as_micros()).unwrap_or(u64::MAX)
    }

    fn beat(&self, at: Instant) {
        let now = self.micros(at);
        let last = self.last_beat.load(Ordering::SeqCst);
        let step = now.saturating_sub(last).min(BEAT_CREDIT.as_micros() as u64);
        // The beat time is stored before the credit, so a reader racing a beat can only miss
        // that beat's credit (and see too little progress), never count it twice.
        self.last_beat.store(now, Ordering::SeqCst);
        self.credited.fetch_add(step, Ordering::SeqCst);
    }

    fn progress(&self, at: Instant) -> Duration {
        if self.stopped.load(Ordering::SeqCst) {
            return at.saturating_duration_since(self.origin);
        }
        let credited = self.credited.load(Ordering::SeqCst);
        let last = self.last_beat.load(Ordering::SeqCst);
        let partial = self
            .micros(at)
            .saturating_sub(last)
            .min(BEAT_CREDIT.as_micros() as u64);
        Duration::from_micros(credited.saturating_add(partial))
    }
}

fn heartbeat() -> &'static Arc<Heartbeat> {
    static HEARTBEAT: OnceLock<Arc<Heartbeat>> = OnceLock::new();
    HEARTBEAT.get_or_init(|| {
        let beating = Arc::new(Heartbeat::new(Instant::now()));
        let thread = Arc::clone(&beating);
        let started = std::thread::Builder::new()
            .name("fs-health-heartbeat".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(BEAT);
                    thread.beat(Instant::now());
                }
            });
        if started.is_err() {
            beating.stopped.store(true, Ordering::SeqCst);
        }
        beating
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ProbePhase {
    /// Thread spawned, not yet scheduled on CPU to enter `probe()`.
    Queued,
    /// Thread started `probe()` at this instant, when the heartbeat stood at `progress`.
    Running { at: Instant, progress: Duration },
    /// `probe()` returned at this instant.
    Answered(Instant),
}

/// What is known about whether a path answers reads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Health {
    /// A probe's read of the path returned within [`TRUST_FOR`]: the path may be read.
    Answered,
    /// No probe has answered yet, and none has been in flight long enough to call the path hung:
    /// usually a busy machine that has not scheduled the probe. The path must not be read now,
    /// and must not be reported as not answering either.
    NotYet,
    /// A probe's read has been in flight for [`HUNG_AFTER`] of heartbeat progress, or for
    /// [`STARVED_LIMIT`] of wall time: the path has stopped answering.
    Hung,
}

fn verdict(phase: ProbePhase, now: Instant, progress: Duration) -> Health {
    match phase {
        ProbePhase::Answered(_) => Health::Answered,
        ProbePhase::Queued => Health::NotYet,
        ProbePhase::Running { at, progress: from } => {
            if progress.saturating_sub(from) >= HUNG_AFTER
                || now.saturating_duration_since(at) >= STARVED_LIMIT
            {
                Health::Hung
            } else {
                Health::NotYet
            }
        }
    }
}

/// One probe of one path, shared by its thread and the callers asking about it.
struct Probe {
    phase: Mutex<ProbePhase>,
    changed: Condvar,
    /// Callers other than the first may park on this probe until this instant.
    park_until: Instant,
    waiters: AtomicUsize,
}

impl Probe {
    fn phase(&self) -> ProbePhase {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, phase: ProbePhase) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = phase;
        self.changed.notify_all();
    }

    /// Take one of the parking places, if one is free.
    fn join(&self) -> Option<WaiterGuard<'_>> {
        let mut current = self.waiters.load(Ordering::Acquire);
        loop {
            if current >= MAX_WAITERS_PER_PATH {
                return None;
            }
            match self.waiters.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(WaiterGuard(&self.waiters)),
                Err(observed) => current = observed,
            }
        }
    }

    /// Wait until the probe answers or is judged hung, or until `until`, when it is
    /// [`Health::NotYet`].
    fn await_verdict(&self, clock: &dyn Clock, until: Instant) -> Health {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let health = verdict(*phase, clock.now(), clock.progress());
            if health != Health::NotYet {
                return health;
            }
            let now = Instant::now();
            if now >= until {
                return Health::NotYet;
            }
            phase = self
                .changed
                .wait_timeout(phase, (until - now).min(POLL))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

struct WaiterGuard<'a>(&'a AtomicUsize);

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

type Paths = Arc<Mutex<HashMap<PathBuf, Arc<Probe>>>>;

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

/// Whether `path` may be read right now: true only when a probe has answered within
/// [`TRUST_FOR`]. False says only that this caller must not read it now, not that the path has
/// stopped answering; for that, see [`health`] and [`unresponsive`]. A missing path answers
/// (with an error) and so counts as responsive: this is about hanging, not about existing.
///
/// Blocks for at most [`PROBE_WAIT`], and only while a probe of the path is in flight. Safe to
/// call from anywhere that may block that long, never from an async worker.
pub fn responsive(path: &Path) -> bool {
    health(path) == Health::Answered
}

/// What is known about `path`, after waiting at most [`PROBE_WAIT`] for a probe in flight.
pub fn health(path: &Path) -> Health {
    health_with(path, PROBE_WAIT, touch, &system_clock(), spawn_thread)
}

/// [`health`], asked again until it is no longer [`Health::NotYet`] or `wait` has passed. For a
/// caller that would rather wait for a busy machine to schedule the probe than refuse a folder
/// that may well be healthy. Blocks for at most `wait` plus [`PROBE_WAIT`].
pub fn settle(path: &Path, wait: Duration) -> Health {
    let clock = system_clock();
    settle_with(wait, &*clock, || {
        health_with(path, PROBE_WAIT, touch, &clock, spawn_thread)
    })
}

fn settle_with(wait: Duration, clock: &dyn Clock, mut ask: impl FnMut() -> Health) -> Health {
    let until = clock.now() + wait;
    loop {
        let health = ask();
        if health != Health::NotYet || clock.now() >= until {
            return health;
        }
        std::thread::sleep(SETTLE_POLL);
    }
}

/// The paths currently known not to answer ([`Health::Hung`]), for reporting. A path whose
/// probe has not answered yet is not among them.
pub fn unresponsive() -> Vec<PathBuf> {
    unresponsive_with(&*system_clock())
}

/// `path` resolved, when that can be done without risking a read that never returns: resolved
/// now if the path answers, otherwise as it was last resolved, if ever. `None` when the path is
/// missing, or has never been resolved and cannot be now.
///
/// Blocks for at most [`PROBE_WAIT`] (plus the resolution itself on a path that answered).
pub fn canonical(path: &Path) -> Option<PathBuf> {
    if !responsive(path) {
        return last_canonical(path);
    }
    match path.canonicalize() {
        Ok(resolved) => {
            let mut known = resolved_paths().lock().unwrap_or_else(|e| e.into_inner());
            if known.len() >= REMEMBERED && !known.contains_key(path) {
                known.clear();
            }
            known.insert(path.to_path_buf(), resolved.clone());
            Some(resolved)
        }
        Err(e) => {
            if e.kind() == std::io::ErrorKind::NotFound {
                resolved_paths()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(path);
                return None;
            }
            last_canonical(path)
        }
    }
}

/// `path` as [`canonical`] last resolved it. Never touches the filesystem.
pub fn last_canonical(path: &Path) -> Option<PathBuf> {
    resolved_paths()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .cloned()
}

fn resolved_paths() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
    static RESOLVED: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();
    RESOLVED.get_or_init(Default::default)
}

/// Whether any answer has ever been forced, so the common path skips the lock.
static ANY_FORCED: AtomicBool = AtomicBool::new(false);

fn forced() -> &'static Mutex<HashMap<PathBuf, Health>> {
    static FORCED: OnceLock<Mutex<HashMap<PathBuf, Health>>> = OnceLock::new();
    FORCED.get_or_init(Default::default)
}

fn forced_health(path: &Path) -> Option<Health> {
    if !ANY_FORCED.load(Ordering::Acquire) {
        return None;
    }
    forced()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .copied()
}

/// For tests in other crates: make every question about `path` answer `health` without probing,
/// or, with `None`, probe it again. Use a path no other test asks about.
#[doc(hidden)]
pub fn force_health(path: &Path, health: Option<Health>) {
    let mut forced = forced().lock().unwrap_or_else(|e| e.into_inner());
    match health {
        Some(health) => {
            forced.insert(path.to_path_buf(), health);
            ANY_FORCED.store(true, Ordering::Release);
        }
        None => {
            forced.remove(path);
        }
    }
}

fn unresponsive_with(clock: &dyn Clock) -> Vec<PathBuf> {
    // Copy the probes out first: no probe's lock is ever taken while the map is held here.
    let probes: Vec<(PathBuf, Arc<Probe>)> = paths()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(path, probe)| (path.clone(), Arc::clone(probe)))
        .collect();
    let now = clock.now();
    let progress = clock.progress();
    let mut hung: Vec<PathBuf> = probes
        .into_iter()
        .filter(|(path, probe)| {
            forced_health(path).is_none() && verdict(probe.phase(), now, progress) == Health::Hung
        })
        .map(|(path, _)| path)
        .collect();
    if ANY_FORCED.load(Ordering::Acquire) {
        hung.extend(
            forced()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(_, health)| **health == Health::Hung)
                .map(|(path, _)| path.clone()),
        );
    }
    hung
}

fn spawn_thread(task: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("fs-health".into())
        .spawn(task)
        .map(|_| ())
}

fn health_with<P, S>(
    path: &Path,
    wait: Duration,
    probe: P,
    clock: &Arc<dyn Clock>,
    spawn: S,
) -> Health
where
    P: FnOnce(&Path) + Send + 'static,
    S: FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
{
    if let Some(health) = forced_health(path) {
        return health;
    }
    let until = Instant::now() + wait;
    let (state, fresh) = {
        let mut known = paths().lock().unwrap_or_else(|e| e.into_inner());
        let existing = match known.get(path) {
            Some(state) => match state.phase() {
                ProbePhase::Answered(at)
                    if clock.now().saturating_duration_since(at) < TRUST_FOR =>
                {
                    return Health::Answered;
                }
                ProbePhase::Answered(_) => None,
                // One probe thread per path, never one per question.
                _ => Some(Arc::clone(state)),
            },
            None => None,
        };
        match existing {
            Some(state) => (state, false),
            None => {
                if known.len() >= REMEMBERED {
                    known.retain(|_, state| !matches!(state.phase(), ProbePhase::Answered(_)));
                }
                let state = Arc::new(Probe {
                    phase: Mutex::new(ProbePhase::Queued),
                    changed: Condvar::new(),
                    park_until: until,
                    waiters: AtomicUsize::new(0),
                });
                known.insert(path.to_path_buf(), Arc::clone(&state));
                (state, true)
            }
        }
    };

    if !fresh {
        return match verdict(state.phase(), clock.now(), clock.progress()) {
            Health::NotYet => {
                // Callers arriving inside the first caller's wait share that probe, up to
                // `MAX_WAITERS_PER_PATH` of them; the rest, and anyone later, are told there is
                // no answer yet.
                let until = until.min(state.park_until);
                if Instant::now() >= until {
                    return Health::NotYet;
                }
                match state.join() {
                    Some(_waiter) => state.await_verdict(&**clock, until),
                    None => Health::NotYet,
                }
            }
            decided => decided,
        };
    }

    let owned = path.to_path_buf();
    let task_state = Arc::clone(&state);
    let task_clock = Arc::clone(clock);
    let spawned = spawn(Box::new(move || {
        task_state.set(ProbePhase::Running {
            at: task_clock.now(),
            progress: task_clock.progress(),
        });
        probe(&owned);
        // Recorded on the probe's own signal only: nothing holding the map can delay it.
        task_state.set(ProbePhase::Answered(task_clock.now()));
    }));
    if spawned.is_err() {
        // No thread to ask on. Nothing shows the path is stuck, so no lane is hidden, but
        // nothing shows it answers either. The next question tries again.
        let mut known = paths().lock().unwrap_or_else(|e| e.into_inner());
        if known.get(path).is_some_and(|s| Arc::ptr_eq(s, &state)) {
            known.remove(path);
        }
        return Health::NotYet;
    }
    let health = state.await_verdict(&**clock, until);
    if health == Health::Hung {
        tracing::warn!(
            path = %path.display(),
            "this path has stopped answering reads; its lane is shown from what was last known"
        );
    }
    health
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    type Task = Box<dyn FnOnce() + Send>;

    /// A clock the test moves by hand: wall time and heartbeat progress, separately.
    struct FakeClock {
        base: Instant,
        wall: AtomicU64,
        progress: AtomicU64,
    }

    impl FakeClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                base: Instant::now(),
                wall: AtomicU64::new(0),
                progress: AtomicU64::new(0),
            })
        }

        fn advance(&self, wall: Duration, progress: Duration) {
            self.wall
                .fetch_add(wall.as_micros() as u64, Ordering::SeqCst);
            self.progress
                .fetch_add(progress.as_micros() as u64, Ordering::SeqCst);
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.base + Duration::from_micros(self.wall.load(Ordering::SeqCst))
        }

        fn progress(&self) -> Duration {
            Duration::from_micros(self.progress.load(Ordering::SeqCst))
        }
    }

    /// A probe that blocks until the test opens it, like a read on a drive that went away.
    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        changed: Condvar,
    }

    impl Gate {
        fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.changed.notify_all();
        }

        fn wait(&self) {
            let guard = self.open.lock().unwrap();
            drop(self.changed.wait_while(guard, |open| !*open).unwrap());
        }
    }

    /// Generous: only reached when something is broken, never a statement about latency.
    const PATIENCE: Duration = Duration::from_secs(60);

    fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn state_of(path: &Path) -> Option<Arc<Probe>> {
        paths().lock().unwrap().get(path).cloned()
    }

    fn is_running(path: &Path) -> bool {
        state_of(path).is_some_and(|s| matches!(s.phase(), ProbePhase::Running { .. }))
    }

    /// Counts spawns and keeps the task instead of running it: a thread that never got CPU.
    fn holding_spawner(
        spawns: &Arc<AtomicUsize>,
        held: &Arc<Mutex<Vec<Task>>>,
    ) -> impl FnOnce(Task) -> std::io::Result<()> + use<> {
        let spawns = Arc::clone(spawns);
        let held = Arc::clone(held);
        move |task| {
            spawns.fetch_add(1, Ordering::SeqCst);
            held.lock().unwrap().push(task);
            Ok(())
        }
    }

    /// Counts spawns and runs the task on a real thread.
    fn counting_spawner(
        spawns: &Arc<AtomicUsize>,
    ) -> impl FnOnce(Task) -> std::io::Result<()> + use<> {
        let spawns = Arc::clone(spawns);
        move |task| {
            spawns.fetch_add(1, Ordering::SeqCst);
            spawn_thread(task)
        }
    }

    fn ask(
        path: &Path,
        wait: Duration,
        clock: &Arc<dyn Clock>,
        spawns: &Arc<AtomicUsize>,
    ) -> Health {
        health_with(path, wait, |_: &Path| {}, clock, counting_spawner(spawns))
    }

    use Health::{Answered, Hung, NotYet};

    /// A probe of `path` whose thread is running inside a read that does not return until the
    /// returned gate opens.
    fn running_hung_probe(
        path: &Path,
        clock: &Arc<dyn Clock>,
        spawns: &Arc<AtomicUsize>,
    ) -> (Arc<Gate>, std::thread::JoinHandle<()>) {
        let gate = Arc::new(Gate::default());
        let held = Arc::new(Mutex::new(Vec::new()));
        let probe_gate = Arc::clone(&gate);
        assert_eq!(
            health_with(
                path,
                Duration::ZERO,
                move |_: &Path| probe_gate.wait(),
                clock,
                holding_spawner(spawns, &held),
            ),
            NotYet
        );
        let task = held.lock().unwrap().pop().expect("probe task");
        let thread = std::thread::spawn(task);
        eventually("the probe is running", || is_running(path));
        (gate, thread)
    }

    #[test]
    fn an_ordinary_and_a_missing_directory_both_answer() {
        let dir = tempfile::tempdir().unwrap();
        let clock: Arc<dyn Clock> = FakeClock::new();
        for path in [dir.path().to_path_buf(), dir.path().join("not-here")] {
            assert_eq!(
                health_with(&path, PATIENCE, touch, &clock, spawn_thread),
                Answered
            );
            assert!(matches!(
                state_of(&path).unwrap().phase(),
                ProbePhase::Answered(_)
            ));
        }
    }

    #[test]
    fn concurrent_probes_of_a_healthy_path_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let clock: Arc<dyn Clock> = FakeClock::new();
        let spawns = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let p = path.clone();
                let clock = Arc::clone(&clock);
                let spawns = Arc::clone(&spawns);
                std::thread::spawn(move || {
                    health_with(
                        &p,
                        PATIENCE,
                        |_: &Path| std::thread::sleep(Duration::from_millis(5)),
                        &clock,
                        counting_spawner(&spawns),
                    )
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(
                handle.join().unwrap(),
                Answered,
                "a concurrent caller did not see the answer of the probe in flight"
            );
        }
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    /// A named pipe with no writer blocks whoever opens it, which is how a read on a hung drive
    /// behaves: no error, no return.
    #[cfg(unix)]
    #[test]
    fn a_path_that_never_answers_is_reported_once_and_then_at_no_cost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let fifo = path.join(".git");
        let c_path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let fake = FakeClock::new();
        let clock: Arc<dyn Clock> = fake.clone();
        let spawns = Arc::new(AtomicUsize::new(0));

        // Until the heartbeat shows the read has had its time, it is not called hung, and not
        // called safe to read either.
        assert_eq!(
            health_with(
                &path,
                Duration::ZERO,
                touch,
                &clock,
                counting_spawner(&spawns)
            ),
            NotYet
        );
        eventually("the probe is running", || is_running(&path));
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), NotYet);
        assert!(!unresponsive_with(&*clock).contains(&path));

        fake.advance(HUNG_AFTER, HUNG_AFTER);
        assert!(unresponsive_with(&*clock).contains(&path));
        // While that probe is parked, the answer is "hung" and starts no second thread.
        for _ in 0..100 {
            assert_eq!(ask(&path, PATIENCE, &clock, &spawns), Hung);
        }
        assert_eq!(spawns.load(Ordering::SeqCst), 1);

        // The drive comes back: the parked read returns and the path is trusted again.
        drop(std::fs::OpenOptions::new().write(true).open(&fifo).unwrap());
        eventually("the path recovers", || {
            ask(&path, Duration::ZERO, &clock, &spawns) == Answered
        });
        assert!(!unresponsive_with(&*clock).contains(&path));
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_running_probe_on_a_starved_machine_is_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let fake = FakeClock::new();
        let clock: Arc<dyn Clock> = fake.clone();
        let spawns = Arc::new(AtomicUsize::new(0));
        let (gate, thread) = running_hung_probe(&path, &clock, &spawns);

        // Far more wall time than PROBE_WAIT, with the heartbeat stalled just short of the mark.
        fake.advance(PROBE_WAIT * 10, HUNG_AFTER - Duration::from_millis(1));
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), NotYet);
        assert!(!unresponsive_with(&*clock).contains(&path));

        gate.open();
        thread.join().unwrap();
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), Answered);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_running_probe_is_reported_once_the_heartbeat_moves_past_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let fake = FakeClock::new();
        let clock: Arc<dyn Clock> = fake.clone();
        let spawns = Arc::new(AtomicUsize::new(0));
        let (gate, thread) = running_hung_probe(&path, &clock, &spawns);

        let short = HUNG_AFTER - Duration::from_millis(1);
        fake.advance(short, short);
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), NotYet);
        assert!(!unresponsive_with(&*clock).contains(&path));

        let tick = Duration::from_millis(1);
        fake.advance(tick, tick);
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), Hung);
        assert!(unresponsive_with(&*clock).contains(&path));

        gate.open();
        thread.join().unwrap();
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), Answered);
        assert!(!unresponsive_with(&*clock).contains(&path));
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_hung_probe_is_reported_after_the_wall_clock_limit_even_with_no_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let fake = FakeClock::new();
        let clock: Arc<dyn Clock> = fake.clone();
        let spawns = Arc::new(AtomicUsize::new(0));
        let (gate, thread) = running_hung_probe(&path, &clock, &spawns);

        fake.advance(STARVED_LIMIT - Duration::from_millis(1), Duration::ZERO);
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), NotYet);
        assert!(!unresponsive_with(&*clock).contains(&path));

        fake.advance(Duration::from_millis(1), Duration::ZERO);
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), Hung);
        assert!(unresponsive_with(&*clock).contains(&path));

        gate.open();
        thread.join().unwrap();
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), Answered);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    /// Many callers across a probe's whole life: queued, running, hung, answered. Only one probe
    /// thread ever exists, at most `MAX_WAITERS_PER_PATH` callers park, the rest return at once.
    #[test]
    fn one_probe_thread_per_path_across_queued_running_and_hung() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let fake = FakeClock::new();
        let clock: Arc<dyn Clock> = fake.clone();
        let spawns = Arc::new(AtomicUsize::new(0));
        let held = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Gate::default());

        let first = {
            let (p, clock, gate) = (path.clone(), Arc::clone(&clock), Arc::clone(&gate));
            let spawner = holding_spawner(&spawns, &held);
            std::thread::spawn(move || {
                health_with(&p, PATIENCE, move |_: &Path| gate.wait(), &clock, spawner)
            })
        };
        eventually("the probe is queued", || !held.lock().unwrap().is_empty());

        let (done_tx, done_rx) = mpsc::channel();
        let callers = |count: usize| -> Vec<std::thread::JoinHandle<()>> {
            (0..count)
                .map(|_| {
                    let (p, clock, spawns) =
                        (path.clone(), Arc::clone(&clock), Arc::clone(&spawns));
                    let tx = done_tx.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(ask(&p, PATIENCE, &clock, &spawns));
                    })
                })
                .collect()
        };
        let waiters = || state_of(&path).unwrap().waiters.load(Ordering::SeqCst);

        // Queued: the excess callers return "not yet" without parking.
        let total = 24;
        let mut handles = callers(total);
        eventually("the parking places fill", || {
            waiters() == MAX_WAITERS_PER_PATH
        });
        for _ in 0..(total - MAX_WAITERS_PER_PATH) {
            assert_eq!(done_rx.recv_timeout(PATIENCE).unwrap(), NotYet);
        }
        assert!(
            done_rx.try_recv().is_err(),
            "a parked caller returned early"
        );

        // Running: still undecided, the excess still return at once, nothing new is spawned.
        let task = held.lock().unwrap().pop().expect("probe task");
        let probe_thread = std::thread::spawn(task);
        eventually("the probe is running", || is_running(&path));
        handles.extend(callers(10));
        for _ in 0..10 {
            assert_eq!(done_rx.recv_timeout(PATIENCE).unwrap(), NotYet);
        }
        assert!(
            done_rx.try_recv().is_err(),
            "a parked caller returned early"
        );
        assert_eq!(waiters(), MAX_WAITERS_PER_PATH);

        // Hung: every parked caller, the first included, is told so.
        fake.advance(HUNG_AFTER, HUNG_AFTER);
        for _ in 0..MAX_WAITERS_PER_PATH {
            assert_eq!(done_rx.recv_timeout(PATIENCE).unwrap(), Hung);
        }
        assert_eq!(first.join().unwrap(), Hung);
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(waiters(), 0);
        for _ in 0..50 {
            assert_eq!(ask(&path, PATIENCE, &clock, &spawns), Hung);
        }
        assert_eq!(spawns.load(Ordering::SeqCst), 1);

        // Recovery: the read returns and the path answers again, still on that one thread.
        gate.open();
        probe_thread.join().unwrap();
        assert_eq!(ask(&path, Duration::ZERO, &clock, &spawns), Answered);
        assert!(!unresponsive_with(&*clock).contains(&path));
        assert_eq!(spawns.load(Ordering::SeqCst), 1);

        // Once the answer is no longer trusted, the next question probes again.
        fake.advance(TRUST_FOR, Duration::ZERO);
        assert_eq!(ask(&path, PATIENCE, &clock, &spawns), Answered);
        assert_eq!(spawns.load(Ordering::SeqCst), 2);
    }

    /// A probe thread that never got CPU: the path may not be read, and is not hung either.
    #[test]
    fn an_unscheduled_probe_thread_does_not_mark_a_healthy_path_unresponsive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let fake = FakeClock::new();
        let clock: Arc<dyn Clock> = fake.clone();
        let spawns = Arc::new(AtomicUsize::new(0));
        let held = Arc::new(Mutex::new(Vec::new()));

        let health = health_with(
            &path,
            Duration::from_millis(30),
            |_: &Path| {},
            &clock,
            holding_spawner(&spawns, &held),
        );
        assert_eq!(health, NotYet);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(!unresponsive_with(&*clock).contains(&path));

        // Long after, still queued: not yet, never hung, and no second thread.
        fake.advance(STARVED_LIMIT * 10, STARVED_LIMIT * 10);
        assert_eq!(
            ask(&path, Duration::from_millis(30), &clock, &spawns),
            NotYet
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(!unresponsive_with(&*clock).contains(&path));

        // Once the queued worker finally gets scheduled, it completes and records the answer.
        let task = held.lock().unwrap().pop().expect("queued probe task");
        task();
        assert!(matches!(
            state_of(&path).unwrap().phase(),
            ProbePhase::Answered(_)
        ));
        assert_eq!(
            ask(&path, Duration::from_millis(30), &clock, &spawns),
            Answered
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    /// No thread to probe on: not safe to read, not hung, and nothing is left behind.
    #[test]
    fn a_failed_spawn_is_not_yet_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let clock: Arc<dyn Clock> = FakeClock::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let failing = |attempts: &Arc<AtomicUsize>| {
            let attempts = Arc::clone(attempts);
            move |_: Task| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(std::io::Error::other("no threads left"))
            }
        };

        for expected in 1..=3 {
            assert_eq!(
                health_with(&path, PATIENCE, |_: &Path| {}, &clock, failing(&attempts)),
                NotYet
            );
            assert_eq!(attempts.load(Ordering::SeqCst), expected);
            assert!(state_of(&path).is_none());
            assert!(!unresponsive_with(&*clock).contains(&path));
        }

        // Threads are available again: one probe, and its answer is kept.
        let spawns = Arc::new(AtomicUsize::new(0));
        assert_eq!(ask(&path, PATIENCE, &clock, &spawns), Answered);
        assert_eq!(ask(&path, PATIENCE, &clock, &spawns), Answered);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    /// `settle` waits through "not yet" for a verdict, returns a verdict at once, and gives up
    /// with "not yet" when its time runs out.
    #[test]
    fn settle_waits_through_not_yet_and_stops_at_its_limit() {
        let fake = FakeClock::new();
        let asked = AtomicUsize::new(0);
        let health = settle_with(PATIENCE, &*fake, || {
            fake.advance(Duration::from_millis(10), Duration::ZERO);
            if asked.fetch_add(1, Ordering::SeqCst) < 2 {
                NotYet
            } else {
                Answered
            }
        });
        assert_eq!(health, Answered);
        assert_eq!(asked.load(Ordering::SeqCst), 3);

        let asked = AtomicUsize::new(0);
        let health = settle_with(PATIENCE, &*fake, || {
            asked.fetch_add(1, Ordering::SeqCst);
            Hung
        });
        assert_eq!(health, Hung);
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        let asked = AtomicUsize::new(0);
        let health = settle_with(Duration::from_secs(1), &*fake, || {
            asked.fetch_add(1, Ordering::SeqCst);
            fake.advance(Duration::from_millis(600), Duration::ZERO);
            NotYet
        });
        assert_eq!(health, NotYet);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// A forced answer stands in for a probe, and only `Hung` is reported as not answering.
    #[test]
    fn a_forced_answer_is_reported_by_kind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forced");
        let clock: Arc<dyn Clock> = FakeClock::new();
        let spawns = Arc::new(AtomicUsize::new(0));

        force_health(&path, Some(NotYet));
        assert_eq!(ask(&path, PATIENCE, &clock, &spawns), NotYet);
        assert!(!responsive(&path));
        assert!(!unresponsive_with(&*clock).contains(&path));

        force_health(&path, Some(Hung));
        assert_eq!(health(&path), Hung);
        assert!(!responsive(&path));
        assert!(unresponsive_with(&*clock).contains(&path));
        assert_eq!(spawns.load(Ordering::SeqCst), 0);

        force_health(&path, None);
        assert!(!unresponsive_with(&*clock).contains(&path));
    }

    /// A path that has not answered keeps its last resolved form and is not read for a new one;
    /// one that answers is resolved again, and one found missing is forgotten.
    #[test]
    fn canonical_keeps_the_last_resolution_while_a_path_has_not_answered() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let path = dir.path().join("real").join("..").join("real");
        let resolved = real.canonicalize().unwrap();

        force_health(&path, Some(NotYet));
        assert_eq!(
            canonical(&path),
            None,
            "never resolved, and must not be read now"
        );

        force_health(&path, Some(Answered));
        assert_eq!(canonical(&path), Some(resolved.clone()));

        // Gone from disk, but not answering: the last resolution stands and nothing is read.
        std::fs::remove_dir(&real).unwrap();
        for health in [NotYet, Hung] {
            force_health(&path, Some(health));
            assert_eq!(canonical(&path), Some(resolved.clone()));
        }

        // Answering again, and missing: forgotten.
        force_health(&path, Some(Answered));
        assert_eq!(canonical(&path), None);
        force_health(&path, Some(NotYet));
        assert_eq!(canonical(&path), None);
        assert_eq!(last_canonical(&path), None);
        force_health(&path, None);
    }

    #[test]
    fn heartbeat_progress_follows_beats_and_caps_late_ones() {
        let origin = Instant::now();
        let heart = Heartbeat::new(origin);
        let at = |ms: u64| origin + Duration::from_millis(ms);

        // On time: progress keeps pace with the clock, between beats too.
        for beat in 1..=10 {
            heart.beat(at(beat * 100));
        }
        assert_eq!(heart.progress(at(1000)), Duration::from_millis(1000));
        assert_eq!(heart.progress(at(1050)), Duration::from_millis(1050));

        // Starved: a long silence counts for one capped beat at most.
        assert_eq!(
            heart.progress(at(6000)),
            Duration::from_millis(1000) + BEAT_CREDIT
        );
        heart.beat(at(6000));
        assert_eq!(
            heart.progress(at(6000)),
            Duration::from_millis(1000) + BEAT_CREDIT
        );

        // Without a beating thread it falls back to the wall clock.
        heart.stopped.store(true, Ordering::SeqCst);
        assert_eq!(heart.progress(at(7000)), Duration::from_millis(7000));
    }

    #[test]
    fn the_real_heartbeat_advances() {
        let start = SystemClock.progress();
        eventually("the heartbeat beats", || {
            heartbeat().credited.load(Ordering::SeqCst) > 0 && SystemClock.progress() > start
        });
    }
}
