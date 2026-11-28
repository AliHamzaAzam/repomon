//! Process priority for the processes that supervise agents (Windows only).
//!
//! The host and the daemon are small and mostly idle, while the agents they supervise run
//! compilers and test suites that take every core. At equal priority a supervisor waits its turn
//! behind that work, and a late answer is what makes an agent look gone. Running the supervisors
//! one class up means they are scheduled ahead of normal-priority work whenever they have
//! something to do, which costs the agents next to nothing.

use windows_sys::Win32::System::Threading::{
    ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
};

/// Moves the calling process to `ABOVE_NORMAL_PRIORITY_CLASS`.
///
/// Children are unaffected. `CreateProcess` gives a child `NORMAL_PRIORITY_CLASS` unless the
/// caller passes a priority flag or is itself `IDLE` or `BELOW_NORMAL` (only those two are
/// inherited), and neither `portable-pty` nor this crate passes one. So a ConPTY child spawned
/// *after* this call starts at normal priority, including when the host itself was started below
/// normal, which is what Task Scheduler does to a task registered without an explicit priority.
///
/// Raising to this class needs no privilege. A failure is returned for logging and must never be
/// treated as fatal.
pub fn raise_above_normal() -> std::io::Result<()> {
    // SAFETY: `GetCurrentProcess` returns a pseudo handle that is always valid and needs no close.
    let ok = unsafe { SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS) };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}
