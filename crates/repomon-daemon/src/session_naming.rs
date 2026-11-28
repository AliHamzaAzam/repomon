//! Decides when the local model may be asked to name a session.
//!
//! Naming is housekeeping, so it has to stay out of the way: one inference at a time, never
//! while the machine is already saturated, and a session whose naming failed is not asked about
//! again on the next fleet refresh. Without that last rule every refresh re-queued every
//! unnamed session, so a machine that could not fetch the model (or a model that answered with
//! something unusable) re-ran the attempt about once a second for as long as the app was open.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long to wait before asking again about one session, by how many attempts have failed.
/// After the last entry the session is left unnamed for the life of the daemon.
const RETRY_AFTER: [Duration; 3] = [
    Duration::from_secs(2 * 60),
    Duration::from_secs(15 * 60),
    Duration::from_secs(60 * 60),
];

/// How long every session waits after the model files could not be obtained. One failed
/// download says the same thing for every session, so they must not each try it.
const MODEL_UNAVAILABLE_PAUSE: Duration = Duration::from_secs(15 * 60);

/// How long a session waits when it was turned away because the machine was busy. Short, and
/// not counted as a failure: nothing was wrong, it was just a bad moment.
const BUSY_DEFER: Duration = Duration::from_secs(60);

/// Bound on remembered failures. Entries past their retry time are dropped first; the map only
/// reaches this on a daemon that has seen thousands of sessions fail.
const MAX_REMEMBERED: usize = 2048;

/// How one naming attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A label was produced and stored.
    Named,
    /// The model ran and produced nothing usable, or the label could not be stored.
    Failed,
    /// The model files could not be obtained (offline, blocked, cache unwritable).
    ModelUnavailable,
    /// The attempt was skipped because the machine was busy.
    Deferred,
}

#[derive(Debug, Clone, Copy)]
struct Failure {
    attempts: usize,
    /// `None` once the retries are used up.
    retry_at: Option<Instant>,
}

#[derive(Default)]
struct State {
    in_flight: HashSet<String>,
    failures: HashMap<String, Failure>,
    paused_until: Option<Instant>,
}

/// Admission control for session naming. Cheap to consult from the fleet refresh path: one
/// uncontended mutex, no allocation unless a session is admitted.
pub struct NamingGate {
    state: Mutex<State>,
    /// Serializes the inferences themselves; admitted sessions queue here.
    slot: tokio::sync::Semaphore,
}

impl Default for NamingGate {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
            slot: tokio::sync::Semaphore::new(1),
        }
    }
}

impl NamingGate {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `key` may be named now. Admitting it marks it in flight, so the caller must
    /// report back through [`NamingGate::finish`].
    pub fn admit(&self, key: &str, now: Instant) -> bool {
        let mut state = self.state();
        if state.paused_until.is_some_and(|until| now < until) {
            return false;
        }
        if state.in_flight.contains(key) {
            return false;
        }
        match state.failures.get(key) {
            Some(Failure { retry_at: None, .. }) => return false,
            Some(Failure {
                retry_at: Some(at), ..
            }) if now < *at => return false,
            _ => {}
        }
        state.in_flight.insert(key.to_string());
        true
    }

    /// Records how the attempt for `key` ended and releases it.
    pub fn finish(&self, key: &str, outcome: Outcome, now: Instant) {
        let mut state = self.state();
        state.in_flight.remove(key);
        match outcome {
            Outcome::Named => {
                state.failures.remove(key);
            }
            Outcome::Deferred => {
                let attempts = state.failures.get(key).map_or(0, |f| f.attempts);
                state.failures.insert(
                    key.to_string(),
                    Failure {
                        attempts,
                        retry_at: Some(now + BUSY_DEFER),
                    },
                );
            }
            Outcome::ModelUnavailable => {
                state.paused_until = Some(now + MODEL_UNAVAILABLE_PAUSE);
            }
            Outcome::Failed => {
                let attempts = state.failures.get(key).map_or(0, |f| f.attempts) + 1;
                let retry_at = RETRY_AFTER.get(attempts - 1).map(|wait| now + *wait);
                state
                    .failures
                    .insert(key.to_string(), Failure { attempts, retry_at });
            }
        }
        if state.failures.len() > MAX_REMEMBERED {
            state
                .failures
                .retain(|_, failure| failure.retry_at.is_none_or(|at| now < at));
        }
    }

    /// Clears what is remembered about `key`. A window name is reused when a new agent is
    /// spawned into it, and that agent's session must not inherit the previous one's backoff.
    pub fn forget(&self, key: &str) {
        self.state().failures.remove(key);
    }

    /// Waits for the single inference slot. The permit is released when dropped.
    pub async fn slot(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        self.slot.acquire().await.ok()
    }
}

/// Whether the machine is already running more work than it has cores for. Naming is deferred
/// then, because a supervisor must not add load at the moment its agents are fighting for CPU.
pub fn machine_is_busy() -> bool {
    #[cfg(unix)]
    {
        let mut load = [0f64; 1];
        // SAFETY: `load` is a valid buffer of one double, and one sample is requested.
        let samples = unsafe { libc_getloadavg(load.as_mut_ptr(), 1) };
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        samples == 1 && load_says_busy(load[0], cores)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "getloadavg"]
    fn libc_getloadavg(loadavg: *mut f64, nelem: std::ffi::c_int) -> std::ffi::c_int;
}

/// A one-minute load above the core count means runnable work is already queueing.
#[cfg(any(unix, test))]
fn load_says_busy(one_minute_load: f64, cores: usize) -> bool {
    one_minute_load > cores as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_named_at_most_once_at_a_time() {
        let gate = NamingGate::default();
        let now = Instant::now();
        assert!(gate.admit("win:lane-1", now));
        assert!(!gate.admit("win:lane-1", now), "already in flight");
        assert!(
            gate.admit("win:lane-2", now),
            "other sessions are independent"
        );
        gate.finish("win:lane-1", Outcome::Named, now);
        assert!(
            gate.admit("win:lane-1", now),
            "a named key carries no penalty"
        );
    }

    #[test]
    fn a_failure_is_not_retried_on_the_next_refresh() {
        let gate = NamingGate::default();
        let start = Instant::now();
        assert!(gate.admit("k", start));
        gate.finish("k", Outcome::Failed, start);
        // The fleet refresh runs about once a second; none of those may re-admit the key.
        for second in 1..(RETRY_AFTER[0].as_secs()) {
            assert!(!gate.admit("k", start + Duration::from_secs(second)));
        }
        assert!(gate.admit("k", start + RETRY_AFTER[0]));
    }

    #[test]
    fn a_reused_window_starts_clean() {
        let gate = NamingGate::default();
        let now = Instant::now();
        assert!(gate.admit("win:lane-1", now));
        gate.finish("win:lane-1", Outcome::Failed, now);
        assert!(!gate.admit("win:lane-1", now));
        gate.forget("win:lane-1");
        assert!(gate.admit("win:lane-1", now));
    }

    #[test]
    fn retries_back_off_and_then_stop() {
        let gate = NamingGate::default();
        let mut now = Instant::now();
        for wait in RETRY_AFTER {
            assert!(gate.admit("k", now));
            gate.finish("k", Outcome::Failed, now);
            assert!(!gate.admit("k", now + wait - Duration::from_secs(1)));
            now += wait;
        }
        // One more failure uses up the last retry: the key is never admitted again.
        assert!(gate.admit("k", now));
        gate.finish("k", Outcome::Failed, now);
        assert!(!gate.admit("k", now + Duration::from_secs(24 * 60 * 60)));
    }

    #[test]
    fn a_missing_model_pauses_every_session_without_penalizing_any() {
        let gate = NamingGate::default();
        let now = Instant::now();
        assert!(gate.admit("a", now));
        gate.finish("a", Outcome::ModelUnavailable, now);
        assert!(!gate.admit("a", now + Duration::from_secs(1)));
        assert!(
            !gate.admit("b", now + Duration::from_secs(1)),
            "other sessions wait too"
        );
        let later = now + MODEL_UNAVAILABLE_PAUSE;
        assert!(
            gate.admit("a", later),
            "no per-session penalty was recorded"
        );
        assert!(gate.admit("b", later));
    }

    #[test]
    fn a_busy_machine_defers_without_using_up_a_retry() {
        let gate = NamingGate::default();
        let now = Instant::now();
        for round in 0..10u32 {
            let at = now + BUSY_DEFER * round;
            assert!(gate.admit("k", at));
            gate.finish("k", Outcome::Deferred, at);
            assert!(!gate.admit("k", at + Duration::from_secs(1)));
        }
        // Ten deferrals later the key is still eligible: deferring is not failing.
        assert!(gate.admit("k", now + BUSY_DEFER * 10));
    }

    #[test]
    fn load_above_the_core_count_is_busy() {
        assert!(!load_says_busy(0.4, 8));
        assert!(!load_says_busy(8.0, 8));
        assert!(load_says_busy(8.1, 8));
        assert!(load_says_busy(1.5, 1));
    }

    #[tokio::test]
    async fn inferences_take_turns() {
        let gate = NamingGate::default();
        let first = gate.slot().await.expect("slot");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gate.slot())
                .await
                .is_err(),
            "a second inference waits for the first"
        );
        drop(first);
        assert!(gate.slot().await.is_some());
    }
}
