//! Detects quota holds from managed panes and schedules continuation at the reset deadline. It runs
//! without a desktop connection and never sends keys to external windows.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use repomon_core::TmuxRuntime;
use repomon_core::agent::backend::CaptureOpts;
use repomon_core::agent::{UsageLimit, detect_usage_limit, menu_select_keys};
use repomon_core::model::LaneId;

use crate::{Ctx, pubsub};

const TICK: Duration = Duration::from_secs(20);
const RETRY_MIN: i64 = 5; // retry cadence after a known reset time, or when a send didn't take
const UNKNOWN_RETRY_MIN: i64 = 20; // coarse retry when no reset time is known (don't spam)
const GIVE_UP_AFTER_HOURS: i64 = 6; // stop this long after first detecting the pause (>5h window)
const SEND_COOLDOWN_SECS: i64 = 90; // suppress re-detect of the stale on-screen message
const RESET_BUFFER_SECS: i64 = 60; // Bound each serialized capture so one wedged backend cannot stall continuation for every lane; a
// timed-out blocking capture may still finish later.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
// Require consecutive misses so a transient redraw does not clear a quota hold and re-fire
// notifications.
const CLEAR_AFTER_MISSES: u8 = 2;
// How many listings in a row must leave a tracked window out before its pause is forgotten. One
// empty or partial listing is what a busy backend looks like, and forgetting a pause loses its
// reset time, its give-up horizon and the fact that the menu was already answered.
const FORGET_AFTER_ABSENCES: u8 = 3;

/// The public view of one agent window's rate-limit pause, read by `overlay_agents` for the TUI.
#[derive(Debug, Clone)]
pub struct RateLimit {
    pub reset_at: Option<DateTime<Utc>>,
    /// When this pause was first detected. The overlay compares a session's transcript
    /// activity against this instant to tell a genuinely still-paused agent from one that has
    /// already produced new output since; see `rpc::rate_limit_has_lifted`.
    pub detected_at: DateTime<Utc>,
}

/// The watcher's private scheduling state for one lane.
#[derive(Debug, Clone)]
struct Sched {
    /// When the pause was first detected - gives the wall-clock give-up horizon.
    started: DateTime<Utc>,
    /// The parsed reset time, if any (drives the retry cadence: precise vs coarse).
    reset_at: Option<DateTime<Utc>>,
    next_attempt: DateTime<Utc>,
    gave_up: bool,
    cooldown_until: Option<DateTime<Utc>>,
    /// We've already selected "Stop and wait for limit to reset" on Claude's menu for this
    /// pause, so don't select it again (reset only when the lane clears).
    menu_confirmed: bool,
    /// Consecutive ticks the limit message has been *absent* while still tracking this pause. The
    /// loop bumps it on a missed detection and resets it on a hit; [`decide`] only clears once it
    /// reaches [`CLEAR_AFTER_MISSES`], so a single flaky pane capture can't fake a resume.
    miss_streak: u8,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Start tracking a newly-detected pause.
    Track {
        reset_at: Option<DateTime<Utc>>,
        next_attempt: DateTime<Utc>,
    },
    /// Select "Stop and wait for limit to reset" on the interactive menu. The keys are derived
    /// from the menu as *read from the pane* (the options change position between occurrences,
    /// so a blind Enter could confirm "Upgrade your plan" instead).
    ChooseWait {
        keys: Vec<String>,
    },
    /// Type the continue message now.
    Send,
    /// Waited too long without resuming - stop and surface needs-you.
    GiveUp,
    /// The pause is gone - the agent resumed.
    Clear,
    Nothing,
}

fn schedule(reset_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
    match reset_at {
        Some(r) => r + chrono::Duration::seconds(RESET_BUFFER_SECS),
        None => now + chrono::Duration::minutes(RETRY_MIN),
    }
}

/// Pure state-machine step: given the current schedule, the latest detection, whether
/// auto-continue is armed for this lane, and the clock, decide what to do.
fn decide(
    current: Option<&Sched>,
    detection: Option<&UsageLimit>,
    armed: bool,
    now: DateTime<Utc>,
) -> Action {
    if !armed {
        // Disabled (globally or for this lane): never send; revert any tracked pause to its
        // natural status so it shows as needs-you.
        return if current.is_some() {
            Action::Clear
        } else {
            Action::Nothing
        };
    }
    match detection {
        Some(lim) => match current {
            None => Action::Track {
                reset_at: lim.reset_at,
                next_attempt: schedule(lim.reset_at, now),
            },
            Some(s) => {
                if s.gave_up {
                    return Action::Nothing;
                }
                // Give up on a wall-clock horizon, not an attempt count: when no reset time is
                // shown we must keep waiting through the multi-hour window without quitting early.
                if now - s.started > chrono::Duration::hours(GIVE_UP_AFTER_HOURS) {
                    return Action::GiveUp;
                }
                if s.cooldown_until.map(|c| now < c).unwrap_or(false) {
                    return Action::Nothing;
                }
                // Pick "Stop and wait for limit to reset" once, before ever typing `continue` -
                // otherwise the continue text would land in the menu. The pane was captured
                // moments ago, so the parsed positions reflect what's actually on screen.
                if let Some(menu) = lim.menu.as_ref().filter(|_| !s.menu_confirmed) {
                    return Action::ChooseWait {
                        keys: menu_select_keys(menu),
                    };
                }
                if now >= s.next_attempt {
                    Action::Send
                } else {
                    Action::Nothing
                }
            }
        },
        // No limit message on screen - if we were tracking one, the agent *may* have resumed, but
        // the detection flaps, so only believe it once the message has been gone for a couple of
        // consecutive ticks (the loop bumps `miss_streak`). A single miss is treated as noise.
        None => match current {
            Some(s) if s.miss_streak >= CLEAR_AFTER_MISSES => Action::Clear,
            Some(_) => Action::Nothing,
            None => Action::Nothing,
        },
    }
}

/// Capture every managed slot independently because a lane can contain multiple agents with
/// different prompts.
fn managed_windows(names: Vec<String>) -> Vec<(String, LaneId)> {
    let mut windows: Vec<(String, LaneId)> = names
        .into_iter()
        .filter_map(|w| TmuxRuntime::lane_id_of(&w).map(|id| (w, id)))
        .collect();
    windows.sort_unstable();
    windows.dedup();
    windows
}

/// Count one listing against every tracked window and return those whose absence is now
/// confirmed. A window that is listed has its count cleared; one that is not must be missing
/// from [`FORGET_AFTER_ABSENCES`] listings in a row before it is believed gone.
fn confirm_absent(
    absences: &mut HashMap<String, u8>,
    tracked: &HashSet<String>,
    listed: &HashSet<&str>,
) -> Vec<String> {
    absences.retain(|window, _| tracked.contains(window) && !listed.contains(window.as_str()));
    let mut gone = Vec::new();
    for window in tracked {
        if listed.contains(window.as_str()) {
            continue;
        }
        let count = absences.entry(window.clone()).or_insert(0);
        *count = count.saturating_add(1);
        if *count >= FORGET_AFTER_ABSENCES {
            gone.push(window.clone());
        }
    }
    for window in &gone {
        absences.remove(window);
    }
    gone.sort_unstable();
    gone
}

/// A capture as this watcher may read it. A backend answers with zero bytes for a target it
/// could not find, while a live pane always renders at least its rows, so an empty capture says
/// nothing about what is on screen and must not count as "the limit message is gone".
fn readable(pane: String) -> Option<String> {
    (!pane.is_empty()).then_some(pane)
}

/// Background loop: scan managed agents and auto-continue any paused on a usage limit.
pub async fn auto_continue_watcher(ctx: Arc<Ctx>) {
    // Keyed by WINDOW, not lane: each slot pauses and resumes independently.
    let mut sched: HashMap<String, Sched> = HashMap::new();
    // Consecutive listings each tracked window has been missing from.
    let mut absences: HashMap<String, u8> = HashMap::new();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;

        let (global_on, message) = {
            let cfg = ctx.config.read().await;
            (cfg.auto_continue, cfg.auto_continue_message.clone())
        };
        let now = Utc::now();

        if !global_on {
            // Switched off: nothing may be sent, so there is nothing to look for. Release any
            // pause still tracked (it shows as its natural status again) and probe nothing.
            let tracked: Vec<String> = sched.keys().cloned().collect();
            for window in tracked {
                if let Some(lane) = TmuxRuntime::lane_id_of(&window) {
                    apply(
                        &ctx,
                        &mut sched,
                        &window,
                        lane,
                        Action::Clear,
                        &message,
                        now,
                    )
                    .await;
                }
            }
            sched.clear();
            absences.clear();
            ctx.rate_limits.lock().await.clear();
            continue;
        }

        let tmux = ctx.backend.clone();
        let names = match tokio::task::spawn_blocking(move || tmux.list_windows()).await {
            Ok(Ok(v)) => v,
            // A failed listing says nothing about which windows exist. Keep every pause.
            _ => continue,
        };
        let windows = managed_windows(names);
        {
            let mut rl = ctx.rate_limits.lock().await;
            let tracked: HashSet<String> = sched.keys().chain(rl.keys()).cloned().collect();
            let listed: HashSet<&str> = windows.iter().map(|(w, _)| w.as_str()).collect();
            for window in confirm_absent(&mut absences, &tracked, &listed) {
                sched.remove(&window);
                rl.remove(&window);
            }
        }
        if windows.is_empty() {
            continue;
        }

        let off = ctx.auto_continue_off.lock().await.clone();

        for (window, lane) in windows {
            let tmuxc = ctx.backend.clone();
            let win = window.clone();
            let capture = tokio::task::spawn_blocking(move || {
                tmuxc.capture_named(&win, CaptureOpts::last(120))
            });
            // Bound the capture so one wedged pane can't freeze the serialized per-window scan
            // and stall auto-continue for every other agent. On timeout (or any error) skip this
            // window this tick and try again next time.
            let pane = match tokio::time::timeout(CAPTURE_TIMEOUT, capture).await {
                Ok(Ok(Ok(p))) => p,
                Err(_) => {
                    tracing::warn!("auto-continue capture for {window} timed out; skipping");
                    continue;
                }
                _ => continue,
            };
            // Nothing was read, so nothing was learned: neither a hit nor a miss.
            let Some(pane) = readable(pane) else {
                continue;
            };
            let detection = detect_usage_limit(&pane);
            // The C toggle stays lane-scoped: disarming a lane disarms every slot in it.
            let armed = global_on && !off.contains(&lane);
            // Track the absent-message streak so a single flaky capture doesn't read as a resume:
            // bump on a miss, reset on a hit. `decide` clears only once it reaches the threshold.
            if let Some(s) = sched.get_mut(&window) {
                if detection.is_some() {
                    s.miss_streak = 0;
                } else {
                    s.miss_streak = s.miss_streak.saturating_add(1);
                }
            }
            let action = decide(sched.get(&window), detection.as_ref(), armed, now);
            apply(&ctx, &mut sched, &window, lane, action, &message, now).await;
        }
    }
}

/// Perform the IO for a decided action and update both the private schedule and the public
/// rate-limit view (which the TUI reads via `overlay_agents`). All keys and text go to the
/// specific slot `window` the pause was detected in - never the lane's first slot.
async fn apply(
    ctx: &Arc<Ctx>,
    sched: &mut HashMap<String, Sched>,
    window: &str,
    lane: LaneId,
    action: Action,
    message: &str,
    now: DateTime<Utc>,
) {
    match action {
        Action::Track {
            reset_at,
            next_attempt,
        } => {
            sched.insert(
                window.to_string(),
                Sched {
                    started: now,
                    reset_at,
                    next_attempt,
                    gave_up: false,
                    cooldown_until: None,
                    menu_confirmed: false,
                    miss_streak: 0,
                },
            );
            ctx.rate_limits.lock().await.insert(
                window.to_string(),
                RateLimit {
                    reset_at,
                    detected_at: now,
                },
            );
            ctx.broadcast(
                pubsub::topic::AGENT_STATUS,
                serde_json::json!({ "lane_id": lane, "window": window, "status": "rate-limited" }),
            );
        }
        Action::ChooseWait { keys } => {
            // Walk the cursor to "Stop and wait …" and confirm - the exact keys were derived
            // from the menu's on-screen positions. A short gap between keys lets the menu's
            // renderer keep up with repeated arrows.
            let tmux = ctx.backend.clone();
            let win = window.to_string();
            let _ = tokio::task::spawn_blocking(move || {
                for (i, key) in keys.iter().enumerate() {
                    if i > 0 {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let _ = tmux.send_key_named(&win, key);
                }
            })
            .await;
            if let Some(s) = sched.get_mut(window) {
                s.menu_confirmed = true;
                s.cooldown_until = Some(now + chrono::Duration::seconds(SEND_COOLDOWN_SECS));
            }
        }
        Action::Send => {
            let tmux = ctx.backend.clone();
            let msg = message.to_string();
            let win = window.to_string();
            let _ = tokio::task::spawn_blocking(move || tmux.send_text_named(&win, &msg)).await;
            if let Some(s) = sched.get_mut(window) {
                // Retry sooner when we know the reset time; coarsely when we're guessing.
                let cadence = if s.reset_at.is_some() {
                    RETRY_MIN
                } else {
                    UNKNOWN_RETRY_MIN
                };
                s.cooldown_until = Some(now + chrono::Duration::seconds(SEND_COOLDOWN_SECS));
                s.next_attempt = now + chrono::Duration::minutes(cadence);
            }
        }
        Action::GiveUp => {
            if let Some(s) = sched.get_mut(window) {
                s.gave_up = true;
            }
            // Drop the public pause so the agent shows its natural needs-you for a human.
            ctx.rate_limits.lock().await.remove(window);
            ctx.broadcast(
                pubsub::topic::AGENT_STATUS,
                serde_json::json!({ "lane_id": lane, "window": window, "status": "waiting" }),
            );
        }
        Action::Clear => {
            sched.remove(window);
            ctx.rate_limits.lock().await.remove(window);
            ctx.broadcast(
                pubsub::topic::AGENT_STATUS,
                serde_json::json!({ "lane_id": lane, "window": window, "status": "running" }),
            );
        }
        Action::Nothing => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use repomon_core::agent::LimitMenu;

    fn now() -> DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000, 0).unwrap()
    }

    fn sched(next_in_secs: i64, gave_up: bool, cooldown_in: Option<i64>) -> Sched {
        let n = now();
        Sched {
            started: n,
            reset_at: None,
            next_attempt: n + chrono::Duration::seconds(next_in_secs),
            gave_up,
            cooldown_until: cooldown_in.map(|s| n + chrono::Duration::seconds(s)),
            menu_confirmed: true, // default: menu already handled, so tests reach the Send path
            miss_streak: 0,
        }
    }

    fn lim(reset_at: Option<DateTime<Utc>>, menu: Option<LimitMenu>) -> UsageLimit {
        UsageLimit { reset_at, menu }
    }

    /// A parsed menu with the cursor on row 0 and the wait option at `wait_idx`.
    fn menu_at(wait_idx: usize) -> LimitMenu {
        LimitMenu {
            selected: Some(0),
            wait_idx,
            wait_number: Some(wait_idx as u32 + 1),
        }
    }

    #[test]
    fn disabled_lane_never_tracks_or_sends() {
        assert_eq!(
            decide(None, Some(&lim(None, None)), false, now()),
            Action::Nothing
        );
    }

    #[test]
    fn disabled_mid_pause_reverts() {
        let s = sched(-10, false, None);
        assert_eq!(decide(Some(&s), None, false, now()), Action::Clear);
    }

    #[test]
    fn new_detection_tracks_with_reset_buffer() {
        let reset = now() + chrono::Duration::hours(2);
        let action = decide(None, Some(&lim(Some(reset), None)), true, now());
        assert_eq!(
            action,
            Action::Track {
                reset_at: Some(reset),
                next_attempt: reset + chrono::Duration::seconds(RESET_BUFFER_SECS),
            }
        );
    }

    #[test]
    fn new_detection_without_time_uses_periodic_retry() {
        let action = decide(None, Some(&lim(None, None)), true, now());
        assert_eq!(
            action,
            Action::Track {
                reset_at: None,
                next_attempt: now() + chrono::Duration::minutes(RETRY_MIN),
            }
        );
    }

    #[test]
    fn waits_until_next_attempt() {
        let s = sched(120, false, None);
        assert_eq!(
            decide(Some(&s), Some(&lim(None, None)), true, now()),
            Action::Nothing
        );
    }

    #[test]
    fn sends_when_due() {
        let s = sched(-1, false, None);
        assert_eq!(
            decide(Some(&s), Some(&lim(None, None)), true, now()),
            Action::Send
        );
    }

    #[test]
    fn cooldown_suppresses_send() {
        let s = sched(-1, false, Some(60));
        assert_eq!(
            decide(Some(&s), Some(&lim(None, None)), true, now()),
            Action::Nothing
        );
    }

    #[test]
    fn gives_up_after_long_wait() {
        let mut s = sched(-1, false, None);
        s.started = now() - chrono::Duration::hours(GIVE_UP_AFTER_HOURS + 1);
        assert_eq!(
            decide(Some(&s), Some(&lim(None, None)), true, now()),
            Action::GiveUp
        );
    }

    #[test]
    fn gave_up_stays_quiet() {
        let s = sched(-1, true, None);
        assert_eq!(
            decide(Some(&s), Some(&lim(None, None)), true, now()),
            Action::Nothing
        );
    }

    #[test]
    fn single_missed_detection_does_not_clear() {
        // One tick with the limit message absent (miss_streak just bumped to 1) is treated as a
        // flaky capture, not a resume - clearing here is what re-fired RateLimited/Resumed in a
        // loop across the pause.
        let mut s = sched(-1, false, None);
        s.miss_streak = 1;
        assert_eq!(decide(Some(&s), None, true, now()), Action::Nothing);
    }

    #[test]
    fn clears_after_consecutive_missed_detections() {
        // The message has been gone for CLEAR_AFTER_MISSES consecutive ticks: believe the resume.
        let mut s = sched(-1, false, None);
        s.miss_streak = CLEAR_AFTER_MISSES;
        assert_eq!(decide(Some(&s), None, true, now()), Action::Clear);
    }

    #[test]
    fn confirms_menu_before_continue() {
        // Choose the parsed wait option before continuing; menu positions are not fixed.
        let mut s = sched(-1, false, None);
        s.menu_confirmed = false;
        assert_eq!(
            decide(Some(&s), Some(&lim(None, Some(menu_at(2)))), true, now()),
            Action::ChooseWait {
                keys: vec!["Down".into(), "Down".into(), "Enter".into()]
            }
        );
    }

    #[test]
    fn confirms_preselected_wait_with_enter_only() {
        // Cursor already on the wait option → just Enter (the classic layout).
        let mut s = sched(-1, false, None);
        s.menu_confirmed = false;
        assert_eq!(
            decide(Some(&s), Some(&lim(None, Some(menu_at(0)))), true, now()),
            Action::ChooseWait {
                keys: vec!["Enter".into()]
            }
        );
    }

    #[test]
    fn does_not_reconfirm_menu_once_chosen() {
        // Menu text still on screen but already confirmed → proceed to send `continue`.
        let s = sched(-1, false, None);
        assert_eq!(
            decide(Some(&s), Some(&lim(None, Some(menu_at(0)))), true, now()),
            Action::Send
        );
    }

    /// Managed-lane extraction must include numbered slot windows.
    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn one_empty_listing_does_not_forget_a_tracked_pause() {
        let tracked = set(&["lane-7", "lane-9"]);
        let mut absences = HashMap::new();

        // A listing that came back empty: nobody is forgotten yet.
        assert!(confirm_absent(&mut absences, &tracked, &HashSet::new()).is_empty());
        assert!(confirm_absent(&mut absences, &tracked, &HashSet::new()).is_empty());
        // Only the third in a row is believed.
        assert_eq!(
            confirm_absent(&mut absences, &tracked, &HashSet::new()),
            vec!["lane-7".to_string(), "lane-9".to_string()]
        );
        assert!(absences.is_empty());
    }

    #[test]
    fn a_window_that_reappears_starts_its_absence_count_again() {
        let tracked = set(&["lane-7"]);
        let mut absences = HashMap::new();
        let here: HashSet<&str> = ["lane-7"].into_iter().collect();

        assert!(confirm_absent(&mut absences, &tracked, &HashSet::new()).is_empty());
        assert!(confirm_absent(&mut absences, &tracked, &HashSet::new()).is_empty());
        // Listed again: the two misses were a busy backend, not an exit.
        assert!(confirm_absent(&mut absences, &tracked, &here).is_empty());
        assert!(absences.is_empty());
        assert!(confirm_absent(&mut absences, &tracked, &HashSet::new()).is_empty());
        assert!(confirm_absent(&mut absences, &tracked, &HashSet::new()).is_empty());
        assert_eq!(
            confirm_absent(&mut absences, &tracked, &HashSet::new()),
            vec!["lane-7".to_string()]
        );
    }

    #[test]
    fn a_partial_listing_only_counts_against_the_windows_it_left_out() {
        let tracked = set(&["lane-7", "lane-9"]);
        let mut absences = HashMap::new();
        let partial: HashSet<&str> = ["lane-9"].into_iter().collect();
        for _ in 0..FORGET_AFTER_ABSENCES - 1 {
            assert!(confirm_absent(&mut absences, &tracked, &partial).is_empty());
        }
        assert_eq!(
            confirm_absent(&mut absences, &tracked, &partial),
            vec!["lane-7".to_string()]
        );
    }

    #[test]
    fn an_empty_capture_is_unknown_not_a_missing_limit_message() {
        // What a backend returns for a window it could not find.
        assert_eq!(readable(String::new()), None);
        // A live pane with nothing on it still renders its rows.
        assert_eq!(readable("\n\n\n".to_string()), Some("\n\n\n".to_string()));
        assert!(readable("5-hour limit reached".to_string()).is_some());
    }

    #[test]
    fn managed_windows_scans_every_slot_window() {
        let names = [
            "lane-3",
            "lane-3-2",
            "lane-7-2",
            "term-1",
            "usage-probe-work",
            "lane-",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            managed_windows(names),
            vec![
                ("lane-3".to_string(), 3),
                ("lane-3-2".to_string(), 3),
                ("lane-7-2".to_string(), 7),
            ]
        );
    }
}
