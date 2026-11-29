//! Bounded startup input delivery. A missing ready composer never permits a write.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use repomon_core::agent::backend::{CaptureOpts, SessionBackend, SpawnSpec};
use repomon_core::agent::detect_usage_limit;
use repomon_core::agent::prompt::{detect_active_spinner, detect_dialog};
use repomon_core::agent::text::strip_ansi;
use repomon_core::model::AgentKind;

pub(crate) fn task_spec(spec: SpawnSpec, kind: &AgentKind, task: Option<&str>) -> SpawnSpec {
    match (kind, task) {
        (AgentKind::Hermes, _) | (_, None) => spec,
        // Claude's trailing --allowedTools is variadic. Without this separator it consumes
        // the prompt as another allowed tool, leaving the spawned composer empty.
        (AgentKind::ClaudeCode | AgentKind::Codex, Some(task)) => spec.arg("--").arg(task),
        (AgentKind::OpenCode, Some(task)) => spec.arg("--prompt").arg(task),
        (AgentKind::Antigravity, Some(task)) => spec.arg("--prompt-interactive").arg(task),
        (_, Some(task)) => spec.arg(task),
    }
}

fn normalized(text: &str) -> String {
    strip_ansi(text)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

pub(crate) fn contains_head(pane: &str, text: &str) -> bool {
    let head: String = text.trim().chars().take(40).collect();
    !head.is_empty() && normalized(pane).contains(&normalized(&head))
}

fn ready(pane: &str) -> bool {
    let pane = strip_ansi(pane);
    detect_dialog(&pane).is_none()
        && detect_usage_limit(&pane).is_none()
        && detect_active_spinner(&pane).is_none()
        && pane
            .lines()
            .rev()
            .take(6)
            .map(str::trim)
            .find(|line| line.starts_with(['❯', '>', '›']))
            .is_some_and(|line| matches!(line, "❯" | ">" | "›"))
}

trait Input {
    fn check_alive(&self) -> Result<(), String>;
    fn capture(&self, visible: bool) -> Result<String, String>;
    fn paste(&self, text: &str) -> Result<(), String>;
    fn enter(&self) -> Result<(), String>;
}

struct Pane<'a> {
    backend: &'a dyn SessionBackend,
    window: &'a str,
    last_output: RefCell<String>,
}

/// How many probes in a row must say the window is gone before a launch is failed for it.
const DEAD_CONFIRMATIONS: u32 = 3;
/// The pause between those probes: long enough that the next one is not answered from the same
/// short-lived window listing as the last.
#[cfg(not(test))]
const DEAD_RECHECK: Duration = Duration::from_millis(450);
#[cfg(test)]
const DEAD_RECHECK: Duration = Duration::ZERO;

/// Whether the window is alive, believing "gone" only when it is said [`DEAD_CONFIRMATIONS`]
/// times in a row.
///
/// A launch that fails this check has its window killed, and one listing that leaves a live
/// window out is what a busy backend produces: the agent that had just started was being killed
/// for it. A probe that errors answers nothing: it is returned at once as "unknown", so the
/// caller's own polling decides how long to keep asking and a slow backend is not asked three
/// times per poll.
fn confirmed_alive(
    mut probe: impl FnMut() -> repomon_core::Result<bool>,
    pause: Duration,
) -> repomon_core::Result<bool> {
    for attempt in 0..DEAD_CONFIRMATIONS {
        if probe()? {
            return Ok(true);
        }
        if attempt + 1 < DEAD_CONFIRMATIONS {
            std::thread::sleep(pause);
        }
    }
    Ok(false)
}

impl Input for Pane<'_> {
    fn check_alive(&self) -> Result<(), String> {
        match confirmed_alive(|| self.backend.window_is_alive(self.window), DEAD_RECHECK) {
            Ok(true) => Ok(()),
            Ok(false) => {
                let _ = self.capture(false);
                let output = self.last_output.borrow();
                let output = strip_ansi(&output);
                let output = output.trim();
                Err(format!(
                    "Agent launch failed in {}: process exited or window disappeared. {}",
                    self.window,
                    if output.is_empty() {
                        "No pane output was available."
                    } else {
                        output
                    }
                ))
            }
            // Unknown: a busy or timed-out backend could not say. That is not a failed launch,
            // and failing it here ends in the caller killing a healthy new agent and revoking
            // its identity. The caller keeps waiting within its own budget; only a confirmed
            // "gone" fails the launch.
            Err(error) => {
                tracing::warn!(
                    window = self.window,
                    %error,
                    "could not verify the launched window; leaving it running"
                );
                Ok(())
            }
        }
    }
    fn capture(&self, visible: bool) -> Result<String, String> {
        let output = self
            .backend
            .capture_named(
                self.window,
                if visible {
                    CaptureOpts::visible()
                } else {
                    CaptureOpts::last(2000)
                },
            )
            .map_err(|e| e.to_string())?;
        if !output.trim().is_empty() {
            self.last_output.replace(output.clone());
        }
        Ok(output)
    }
    fn paste(&self, text: &str) -> Result<(), String> {
        self.backend
            .paste_text_named(self.window, text)
            .map_err(|e| e.to_string())
    }
    fn enter(&self) -> Result<(), String> {
        self.backend
            .send_key_named(self.window, "Enter")
            .map_err(|e| e.to_string())
    }
}

fn wait_for(
    input: &impl Input,
    deadline: Instant,
    visible: bool,
    predicate: impl Fn(&str) -> bool,
) -> Result<(), String> {
    loop {
        input.check_alive()?;
        if Instant::now() >= deadline {
            return Err("timed out waiting for the composer or task confirmation".into());
        }
        let pane = input.capture(visible)?;
        input.check_alive()?;
        if predicate(&pane) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for the composer or task confirmation".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn deliver(
    input: &impl Input,
    text: &str,
    deadline: Instant,
    attempts: usize,
) -> Result<(), String> {
    // Verify before Enter as well as after it. If a paste vanished entirely, retry once, but
    // never concatenate another task onto a partially filled composer or a running turn.
    for attempt in 0..attempts {
        if Instant::now() >= deadline {
            return Err("composer readiness deadline expired; input was not sent".into());
        }
        wait_for(input, deadline, true, ready)?;
        input.paste(text)?;
        let verification_deadline = deadline.min(Instant::now() + Duration::from_millis(500));
        if wait_for(input, verification_deadline, false, |pane| {
            contains_head(pane, text)
        })
        .is_ok()
        {
            input.enter()?;
            return wait_for(input, deadline, false, |pane| contains_head(pane, text));
        }
        if attempt + 1 == attempts || !ready(&input.capture(true)?) {
            return Err("task opening was not visible after paste; input was not submitted".into());
        }
    }
    unreachable!()
}

/// Keep the entire startup check below the client's 15-second RPC timeout. An uncertain
/// launch-argument delivery is retried only at an empty, idle composer, never over a busy turn.
pub(crate) fn finish(
    backend: &dyn SessionBackend,
    window: &str,
    kind: &AgentKind,
    task: Option<&str>,
    effort: Option<&str>,
) -> repomon_core::Result<Vec<String>> {
    let input = Pane {
        backend,
        window,
        last_output: RefCell::new(String::new()),
    };
    let warnings = finish_input(
        &input,
        kind,
        task,
        effort,
        Instant::now() + Duration::from_secs(8),
    )
    .map_err(repomon_core::Error::Agent)?;
    backend.finish_launch(window)?;
    input.check_alive().map_err(repomon_core::Error::Agent)?;
    Ok(warnings)
}

fn finish_input(
    input: &impl Input,
    kind: &AgentKind,
    task: Option<&str>,
    effort: Option<&str>,
    deadline: Instant,
) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    input.check_alive()?;
    if task.is_none() && effort.is_none() {
        if let Err(error) = wait_for(input, deadline, true, ready) {
            input.check_alive()?;
            warnings.push(format!(
                "Agent started, but composer readiness could not be verified: {error}."
            ));
        }
    }
    if let Some(task) = task {
        let result = if matches!(kind, AgentKind::Hermes) {
            deliver(input, task, deadline, 2)
        } else {
            let verification_deadline = deadline.min(Instant::now() + Duration::from_secs(3));
            wait_for(input, verification_deadline, false, |pane| {
                contains_head(pane, task)
            })
            .or_else(|_| {
                // One recovery attempt, using the same readiness and paste verification rules.
                deliver(input, task, deadline, 1)
            })
        };
        if let Err(error) = result {
            input.check_alive()?;
            warnings.push(format!("Agent started, but initial task delivery could not be verified: {error}. Inspect the agent before resending the task."));
        }
    }
    if let Some(effort) = effort {
        if !warnings.is_empty() {
            warnings.push(format!(
                "{effort} was not sent because task delivery is uncertain."
            ));
            input.check_alive()?;
            return Ok(warnings);
        }
        if let Err(error) = deliver(input, effort, deadline, 2) {
            input.check_alive()?;
            warnings.push(format!("Agent started, but {effort} was not confirmed: {error}. The initial task uses the launch effort; apply this setting when the agent is idle."));
        }
    }
    input.check_alive()?;
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// A backend that answers the liveness probe as scripted and has no pane output. Any call
    /// the launch check has no business making panics.
    struct ProbeOnly(fn() -> repomon_core::Result<bool>);

    fn busy() -> repomon_core::Result<bool> {
        Err(repomon_core::Error::Agent("pipe busy".into()))
    }

    impl SessionBackend for ProbeOnly {
        fn window_is_alive(&self, _window: &str) -> repomon_core::Result<bool> {
            (self.0)()
        }
        fn available(&self) -> bool {
            unreachable!("unexpected backend call from the launch check")
        }
        fn label(&self) -> String {
            unreachable!("unexpected backend call from the launch check")
        }
        fn session_exists(&self) -> bool {
            unreachable!("unexpected backend call from the launch check")
        }
        fn claim_or_verify_owner(&self, _me: &str) -> repomon_core::agent::backend::OwnerState {
            unreachable!("unexpected backend call from the launch check")
        }
        fn list_windows(&self) -> repomon_core::Result<Vec<String>> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn list_windows_with_activity(
            &self,
        ) -> repomon_core::Result<Vec<repomon_core::agent::backend::WindowActivity>> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn spawn(
            &self,
            _lane: repomon_core::LaneId,
            _spec: &SpawnSpec,
        ) -> repomon_core::Result<String> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn spawn_named(&self, _window: &str, _spec: &SpawnSpec) -> repomon_core::Result<String> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn open_named(
            &self,
            _window: &str,
            _cwd: &std::path::Path,
        ) -> repomon_core::Result<String> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn capture_named(&self, _window: &str, _opts: CaptureOpts) -> repomon_core::Result<String> {
            Ok(String::new())
        }
        fn cursor_named(&self, _window: &str) -> Option<repomon_core::agent::backend::Cursor> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn size_named(&self, _window: &str) -> Option<(u16, u16)> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn resize_named(&self, _window: &str, _cols: u16, _rows: u16) -> repomon_core::Result<()> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn follow_client_named(&self, _window: &str) -> repomon_core::Result<()> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn alternate_on_named(&self, _window: &str) -> bool {
            unreachable!("unexpected backend call from the launch check")
        }
        fn scroll_wheel_named(
            &self,
            _window: &str,
            _event: repomon_core::agent::backend::ScrollEvent,
        ) -> repomon_core::Result<()> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn send_literal_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn send_text_named(&self, _window: &str, _text: &str) -> repomon_core::Result<()> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn send_key_named(&self, _window: &str, _key: &str) -> repomon_core::Result<()> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn kill_named(&self, _window: &str) -> repomon_core::Result<()> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn configure(&self) {
            unreachable!("unexpected backend call from the launch check")
        }
        fn target_named(&self, _window: &str) -> String {
            unreachable!("unexpected backend call from the launch check")
        }
        fn exact_target_named(&self, _window: &str) -> String {
            unreachable!("unexpected backend call from the launch check")
        }
        fn attach_command(&self, _target: &str) -> repomon_core::agent::backend::AttachCommand {
            unreachable!("unexpected backend call from the launch check")
        }
        fn open_byte_stream(
            &self,
            _window: &str,
        ) -> repomon_core::Result<repomon_core::agent::backend::ByteStream> {
            unreachable!("unexpected backend call from the launch check")
        }
        fn close_byte_stream(&self, _window: &str, _tag: u64) -> repomon_core::Result<()> {
            unreachable!("unexpected backend call from the launch check")
        }
    }

    #[test]
    fn vanished_window_is_a_launch_error_even_without_a_task() {
        let backend = ProbeOnly(|| Ok(false));
        let error = finish(&backend, "lane-1", &AgentKind::Codex, None, None).unwrap_err();
        assert!(error.to_string().contains("window disappeared"));
        assert!(error.to_string().contains("No pane output was available"));
    }

    fn pane(backend: &ProbeOnly) -> Pane<'_> {
        Pane {
            backend,
            window: "lane-1",
            last_output: RefCell::new(String::new()),
        }
    }

    #[test]
    fn only_a_window_seen_to_be_gone_fails_the_launch_check() {
        // Alive.
        assert_eq!(pane(&ProbeOnly(|| Ok(true))).check_alive(), Ok(()));

        // Dead: the backend says the window does not exist.
        let error = pane(&ProbeOnly(|| Ok(false))).check_alive().unwrap_err();
        assert!(error.contains("window disappeared"), "{error}");

        // Unknown: a busy pipe, a timeout or transport trouble is not a verdict.
        assert_eq!(pane(&ProbeOnly(busy)).check_alive(), Ok(()));
    }

    #[test]
    fn an_unknown_probe_keeps_the_launch_waiting_within_its_budget() {
        // The wait ends on its own deadline, as an unverified composer, and never as a dead
        // window: that is the difference between a warning and a killed agent.
        let backend = ProbeOnly(busy);
        let input = pane(&backend);
        let error = wait_for(
            &input,
            Instant::now() + Duration::from_millis(10),
            true,
            ready,
        )
        .unwrap_err();
        assert!(error.contains("timed out waiting"), "{error}");

        let warnings = finish_input(
            &input,
            &AgentKind::Codex,
            None,
            None,
            Instant::now() + Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("could not be verified"));
    }

    #[test]
    fn one_listing_without_the_window_does_not_fail_a_launch() {
        // Gone, gone, alive: a window left out of two listings in a row by a busy backend.
        let mut answers = vec![Ok(false), Ok(false), Ok(true)].into_iter();
        assert!(confirmed_alive(|| answers.next().unwrap(), Duration::ZERO).unwrap());

        // Only the same answer every time is believed.
        let mut probes = 0;
        let dead = confirmed_alive(
            || {
                probes += 1;
                Ok(false)
            },
            Duration::ZERO,
        );
        assert!(!dead.unwrap());
        assert_eq!(probes, DEAD_CONFIRMATIONS);
    }

    #[test]
    fn a_probe_that_errors_is_unknown_at_once_and_never_a_dead_window() {
        // Unknown is reported after one probe: the caller polls again on its own cadence, so
        // a backend that is slow to fail is not asked three times per poll.
        let mut probes = 0;
        let unknown = confirmed_alive(
            || {
                probes += 1;
                busy()
            },
            Duration::ZERO,
        );
        assert!(unknown.is_err());
        assert_eq!(probes, 1);

        // An error among "gone" answers leaves the verdict short of confirmed.
        let mut answers = vec![Ok(false), busy(), Ok(false)].into_iter();
        assert!(confirmed_alive(|| answers.next().unwrap(), Duration::ZERO).is_err());
    }

    #[test]
    fn live_slow_launch_without_task_returns_a_warning() {
        let input = Scripted::new(Duration::from_secs(60), 0);
        let warnings = finish_input(
            &input,
            &AgentKind::Codex,
            None,
            None,
            Instant::now() + Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("composer readiness could not be verified"));
        assert_eq!(input.pastes.get(), 0);
    }

    #[test]
    fn process_death_during_confirmation_prevents_submission() {
        struct Exiting {
            alive: Cell<bool>,
        }
        impl Input for Exiting {
            fn check_alive(&self) -> Result<(), String> {
                if self.alive.get() {
                    Ok(())
                } else {
                    Err("process exited: startup error".into())
                }
            }
            fn capture(&self, _: bool) -> Result<String, String> {
                self.alive.set(false);
                Ok("❯".into())
            }
            fn paste(&self, _: &str) -> Result<(), String> {
                panic!("must not paste into a dead process")
            }
            fn enter(&self) -> Result<(), String> {
                panic!("must not submit to a dead process")
            }
        }
        for (task, effort) in [(Some("task"), None), (None, Some("/effort high"))] {
            let input = Exiting {
                alive: Cell::new(true),
            };
            let error = finish_input(
                &input,
                &AgentKind::Codex,
                task,
                effort,
                Instant::now() + Duration::from_secs(1),
            )
            .unwrap_err();
            assert!(error.contains("startup error"));
        }
    }

    struct Scripted {
        ready_at: Instant,
        text: RefCell<String>,
        pastes: Cell<usize>,
        enters: Cell<usize>,
        drop_pastes: usize,
    }
    impl Scripted {
        fn new(delay: Duration, drop_pastes: usize) -> Self {
            Self {
                ready_at: Instant::now() + delay,
                text: RefCell::new(String::new()),
                pastes: Cell::new(0),
                enters: Cell::new(0),
                drop_pastes,
            }
        }
    }
    impl Input for Scripted {
        fn check_alive(&self) -> Result<(), String> {
            Ok(())
        }
        fn capture(&self, _: bool) -> Result<String, String> {
            if Instant::now() < self.ready_at {
                return Ok("Loading tools".into());
            }
            Ok(format!("❯ {}", self.text.borrow()))
        }
        fn paste(&self, text: &str) -> Result<(), String> {
            self.pastes.set(self.pastes.get() + 1);
            if Instant::now() < self.ready_at {
                // A startup reader consumes the opening bytes instead of the composer.
                self.text.replace(text.chars().skip(1000).collect());
            } else if self.pastes.get() > self.drop_pastes {
                self.text.replace(text.into());
            }
            Ok(())
        }
        fn enter(&self) -> Result<(), String> {
            self.enters.set(self.enters.get() + 1);
            Ok(())
        }
    }
    fn task() -> String {
        format!(
            "FIRST LINE: preserve the complete task.\n\n{}\nFINAL LINE",
            "Quoted 'task' $value `literal` 🦀\n".repeat(70)
        )
    }

    #[test]
    fn slow_startup_reproduces_missing_head_and_readiness_wait_preserves_it() {
        let task = task();
        assert!(task.len() > 2048);
        let legacy = Scripted::new(Duration::from_millis(50), 0);
        legacy.paste(&task).unwrap();
        assert!(!legacy.text.borrow().starts_with("FIRST LINE"));
        assert!(legacy.text.borrow().ends_with("FINAL LINE"));
        let fixed = Scripted::new(Duration::from_millis(50), 0);
        deliver(&fixed, &task, Instant::now() + Duration::from_secs(1), 2).unwrap();
        assert_eq!(*fixed.text.borrow(), task);
        assert_eq!(fixed.pastes.get(), 1);
        assert_eq!(fixed.enters.get(), 1);
    }

    #[test]
    fn readiness_timeout_never_sends() {
        let input = Scripted::new(Duration::from_secs(60), 0);
        assert!(
            deliver(
                &input,
                &task(),
                Instant::now() + Duration::from_millis(10),
                2
            )
            .is_err()
        );
        assert_eq!(input.pastes.get(), 0);
        assert_eq!(input.enters.get(), 0);
    }

    #[test]
    fn lost_paste_is_retried_once_and_verified_before_submit() {
        let input = Scripted::new(Duration::ZERO, 1);
        deliver(&input, &task(), Instant::now() + Duration::from_secs(2), 2).unwrap();
        assert_eq!(input.pastes.get(), 2);
        assert_eq!(input.enters.get(), 1);
        assert_eq!(*input.text.borrow(), task());
    }

    #[test]
    fn persistent_verification_failure_does_not_submit() {
        let input = Scripted::new(Duration::ZERO, 2);
        let error =
            deliver(&input, &task(), Instant::now() + Duration::from_secs(2), 2).unwrap_err();
        assert!(error.contains("not visible"));
        assert_eq!(input.pastes.get(), 2);
        assert_eq!(input.enters.get(), 0);
    }

    #[test]
    fn failed_delivery_returns_a_spawn_warning_and_skips_effort() {
        let input = Scripted::new(Duration::from_secs(60), 0);
        let warnings = finish_input(
            &input,
            &AgentKind::Hermes,
            Some(&task()),
            Some("/effort ultracode"),
            Instant::now() + Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("initial task delivery could not be verified"));
        assert!(warnings[1].contains("was not sent"));
        assert_eq!(input.pastes.get(), 0);
    }

    #[test]
    fn confirmed_argument_delivery_is_not_pasted_again() {
        let input = Scripted::new(Duration::ZERO, 0);
        input.text.replace(task());
        assert!(
            finish_input(
                &input,
                &AgentKind::ClaudeCode,
                Some(&task()),
                None,
                Instant::now() + Duration::from_secs(1)
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(input.pastes.get(), 0);
    }

    #[test]
    fn readiness_rejects_busy_or_nonempty_composers() {
        assert!(ready("Hermes\n─ ready │ model\n❯ "));
        assert!(ready("Claude Code\n❯ \n? for shortcuts"));
        assert!(!ready("❯ unfinished task"));
        assert!(!ready("Loading tools"));
        assert!(!ready("❯\nesc to interrupt"));
    }

    #[test]
    fn verification_handles_unicode_ansi_and_wrapping() {
        assert!(contains_head(
            "\x1b[32mFIRST LINE: preserve\n the complete task.\x1b[0m",
            &task()
        ));
        assert!(!contains_head("only the tail arrived", &task()));
    }

    #[test]
    fn long_launch_arguments_are_preserved_for_claude_and_codex() {
        for kind in [AgentKind::ClaudeCode, AgentKind::Codex] {
            let spec = task_spec(SpawnSpec::new("agent", "/tmp"), &kind, Some(&task()));
            assert_eq!(spec.args, vec!["--".to_string(), task()]);
        }
        assert!(
            task_spec(
                SpawnSpec::new("hermes", "/tmp"),
                &AgentKind::Hermes,
                Some(&task())
            )
            .args
            .is_empty()
        );
    }
}
