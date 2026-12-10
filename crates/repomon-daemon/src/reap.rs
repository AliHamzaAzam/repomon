//! Reaps managed windows whose lane or working directory no longer matches registration, and
//! detects loss of the backend session.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use repomon_core::agent::backend::OwnerState;
use repomon_core::agent::tmux::TmuxRuntime;
use repomon_core::model::{LaneId, RepoId};
use repomon_core::notify::send_native;

use crate::Ctx;

/// How often the reaper sweeps. The first sweep runs immediately (tokio interval fires at once),
/// so a daemon that just started against a tmux server full of stale windows self-heals on boot;
/// the slow cadence after that catches runtime churn without racing freshly-spawned windows.
const TICK: Duration = Duration::from_secs(60);

/// A managed tmux window as the reaper sees it: name, pane cwd in comparable form, and whether
/// its agent is currently active (pane produced output within [`RUNNING_GRACE`]).
struct Win {
    name: String,
    /// `None` when the cwd could not be resolved this sweep. That is not evidence of anything.
    cwd: Option<PathBuf>,
    active: bool,
}

/// Allow output silence long enough to protect brief pauses in a running agent.
const RUNNING_GRACE: Duration = Duration::from_secs(300);

/// What one sweep knows about a lane that some window may claim to belong to. A lane with no
/// entry at all is known to be gone: it left the store, or its repository listed without it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LaneFact {
    /// Listed this sweep, with its worktree in the same comparable form as a window's cwd.
    At(PathBuf),
    /// Listed, but its worktree path could not be resolved right now.
    Unresolved,
    /// On record, but its repository did not list this sweep, so whether the lane still exists
    /// is not known.
    Unlisted,
}

/// Identify inactive managed windows whose lane is known to be gone, or known to live somewhere
/// other than where the window sits. Anything this sweep could not establish is left alone:
/// killing a window ends an agent's session, and an unanswered question is not a reason to.
///
/// This is only a candidate set, and the caller must require consecutive sightings before
/// destructive teardown.
fn orphan_lane_windows(windows: &[Win], lanes: &HashMap<LaneId, LaneFact>) -> Vec<String> {
    windows
        .iter()
        .filter_map(|w| {
            if w.active {
                return None; // a running agent is spared regardless of orphan status
            }
            let id = TmuxRuntime::lane_id_of(&w.name)?;
            match (lanes.get(&id), &w.cwd) {
                (None, _) => Some(w.name.clone()),
                (Some(LaneFact::At(path)), Some(cwd)) if path != cwd => Some(w.name.clone()),
                _ => None,
            }
        })
        .collect()
}

/// The one form both sides of the comparison are put in. `None` when the path cannot be resolved
/// right now. Falling back to the path as written made a failure on one side alone read as "the
/// window is somewhere else": the two spellings differ whenever a symlink is involved, and
/// always on Windows, where git writes `C:/x` and the resolved form is `\\?\C:\x`.
fn comparable(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok()
}

/// [`comparable`], but only for a folder a probe has just found answering. One that has not
/// answered yet, on a busy machine, or that has stopped answering, is not read: `None`, which
/// spares every window it could concern.
fn comparable_if_answering(path: &Path) -> Option<PathBuf> {
    if repomon_core::fs_health::responsive(path) {
        comparable(path)
    } else {
        None
    }
}

/// Sort every lane a window might name into what this sweep knows about it.
///
/// `listed` is the fleet listing: the lanes of every repository whose worktrees were enumerated.
/// `recorded` is every lane the store has, and `registered` every repository it has. A recorded
/// lane missing from the listing is gone only if its repository did list; otherwise the listing
/// failed for that repository and its lanes are unknown, not deleted.
fn lane_facts(
    listed: &[(LaneId, RepoId, Option<PathBuf>)],
    recorded: &[(LaneId, RepoId)],
    registered: &HashSet<RepoId>,
) -> HashMap<LaneId, LaneFact> {
    let mut facts: HashMap<LaneId, LaneFact> = listed
        .iter()
        .map(|(id, _, path)| {
            let fact = match path {
                Some(path) => LaneFact::At(path.clone()),
                None => LaneFact::Unresolved,
            };
            (*id, fact)
        })
        .collect();
    let listed_repos: HashSet<RepoId> = listed.iter().map(|(_, repo, _)| *repo).collect();
    for (id, repo) in recorded {
        if !facts.contains_key(id) && registered.contains(repo) && !listed_repos.contains(repo) {
            facts.insert(*id, LaneFact::Unlisted);
        }
    }
    facts
}

/// Require consecutive orphan observations so a single bad probe cannot kill a live window.
const ORPHAN_CONFIRM: u32 = 2;

/// Alert once when consecutive sweeps confirm live lanes with no backend windows; reset when
/// windows reappear.
const SESSION_LOSS_CONFIRM: u32 = 2;

/// Advance the consecutive-loss counter, resetting on a healthy sweep and firing only when the
/// threshold is first reached.
fn advance_session_loss(count: u32, lanes_but_no_windows: bool) -> (u32, bool) {
    if !lanes_but_no_windows {
        return (0, false);
    }
    let count = count + 1;
    let fire = count == SESSION_LOSS_CONFIRM;
    (count, fire)
}

/// Debounce and report possible total-session loss when lanes remain but the backend has no
/// windows.
async fn note_possible_session_loss(ctx: &Ctx, lane_count: usize) {
    let mut count = ctx.session_loss_confirm.lock().await;
    let (new_count, fire) = advance_session_loss(*count, lane_count > 0);
    *count = new_count;
    drop(count);
    if !fire {
        return;
    }

    tracing::error!(
        lane_count,
        session = %ctx.backend.label(),
        "tmux has zero reachable windows but the store lists live lanes; socket recovery \
         must rule out a surviving server before agents can be restored"
    );

    let title = "Repomon lost its agent session";
    let body = format!(
        "The agent windows for {lane_count} lane{} are unreachable. Repomon will recover a \
         surviving tmux server before allowing replacement. If the server has exited, use \
         Restore agents to resume saved sessions.",
        if lane_count == 1 { "" } else { "s" }
    );
    ctx.broadcast(
        "event.notification",
        serde_json::json!({
            "kind": "SessionLost",
            "title": title,
            "body": body,
            "lane_count": lane_count,
        }),
    );

    let cfg = ctx.config.read().await.clone();
    if cfg.notify_enabled {
        send_native(title, &body, cfg.notify_sound, cfg.notify_click_focus);
    }
}

/// Confirm only consecutive orphan sightings; any healthy or active observation immediately clears
/// that window’s count.
fn confirm_orphans(
    mut state: HashMap<String, u32>,
    orphans: &[String],
) -> (HashMap<String, u32>, Vec<String>) {
    state.retain(|name, _| orphans.iter().any(|o| o == name));

    let mut to_kill = Vec::new();
    for name in orphans {
        let count = state.entry(name.clone()).or_insert(0);
        *count += 1;
        if *count >= ORPHAN_CONFIRM {
            to_kill.push(name.clone());
        }
    }
    // A window about to be killed won't reappear next sweep to have its counter cleared by the
    // `retain` above; drop it now so a future window that reuses the same name starts at zero.
    state.retain(|name, _| !to_kill.iter().any(|k| k == name));

    (state, to_kill)
}

/// Stops one managed window and clears its liveness, prompt, and process caches immediately so
/// deliberate teardown cannot be mistaken for a transient probe failure.
pub(crate) async fn kill_and_forget(ctx: &Ctx, window: &str) {
    let tmux = ctx.backend.clone();
    let w = window.to_string();
    let _ = tokio::task::spawn_blocking(move || tmux.kill_named(&w)).await;
    ctx.last_good_windows
        .lock()
        .await
        .retain(|w| w.name != window);
    ctx.last_managed_windows.lock().await.remove(window);
    ctx.prompt_cache.lock().await.remove(window);
    *ctx.live_cwds.lock().await = None;
    ctx.cwds_sticky.lock().await.clear();
    // An empty backend right after a window was closed on purpose is the expected result, not a
    // lost session. The next sweep that sees a window arms the alert again.
    *ctx.saw_managed_windows.lock().await = false;
    *ctx.session_loss_confirm.lock().await = 0;
    ctx.invalidate_overlay().await;
}

async fn snapshot_controller_creds(store: &repomon_core::Store) -> Vec<(String, String)> {
    store
        .active_window_bound_controller_credentials()
        .await
        .unwrap_or_default()
}

async fn revoke_stale_controller_credentials(
    store: &repomon_core::Store,
    pre_probe_creds: Vec<(String, String)>,
    windows: &[Win],
) {
    let live_window_names: HashSet<&str> = windows.iter().map(|w| w.name.as_str()).collect();
    let stale_hashes: Vec<String> = pre_probe_creds
        .into_iter()
        .filter_map(|(token_hash, win)| {
            if live_window_names.contains(win.as_str()) {
                None
            } else {
                Some(token_hash)
            }
        })
        .collect();
    let _ = store
        .revoke_controller_credential_hashes(stale_hashes)
        .await;
}

/// Confirms orphan candidates, kills their windows, and invalidates liveness caches.
pub async fn reap_orphan_windows(ctx: &Ctx) {
    // Any of these failing leaves the sweep without the facts it needs. Skip it: the next one
    // is a minute away, and a window killed on a failed read does not come back.
    let Ok(lanes) = ctx.lanes.list().await else {
        return;
    };
    let Ok(recorded) = ctx.store.list_lane_meta().await else {
        return;
    };
    let Ok(repos) = ctx.store.list_repos().await else {
        return;
    };
    let lane_count = lanes.len();
    let recorded: Vec<(LaneId, RepoId)> = recorded.iter().map(|m| (m.id, m.repo_id)).collect();
    let registered: HashSet<RepoId> = repos.iter().map(|r| r.id).collect();
    let pre_probe_creds = snapshot_controller_creds(&ctx.store).await;

    let tmux = ctx.backend.clone();
    // Path resolution touches the disk for every lane and every window, so it shares the
    // blocking task with the window probe instead of running on a runtime worker. Paths whose
    // folder has not answered are not resolved, so one bad mount cannot wedge reaping.
    let probed = tokio::task::spawn_blocking(move || {
        let raw = tmux.list_windows_with_activity().ok()?;
        let listed: Vec<(LaneId, RepoId, Option<PathBuf>)> = lanes
            .iter()
            .map(|l| (l.id, l.repo.id, comparable_if_answering(&l.worktree.path)))
            .collect();
        let now = chrono::Utc::now().timestamp();
        let windows: Vec<Win> = raw
            .into_iter()
            .map(|w| Win {
                name: w.name,
                cwd: comparable_if_answering(&w.cwd),
                active: now.saturating_sub(w.last_activity) < RUNNING_GRACE.as_secs() as i64,
            })
            .collect();
        Some((listed, windows))
    })
    .await;
    let Ok(Some((listed, windows))) = probed else {
        return;
    };
    let lane_facts = lane_facts(&listed, &recorded, &registered);

    // Only treat an empty backend as loss after this daemon has observed managed windows; a fresh
    // unpopulated boot is healthy.
    if windows.is_empty() {
        if *ctx.saw_managed_windows.lock().await {
            note_possible_session_loss(ctx, lane_count).await;
        }
        return;
    }
    *ctx.saw_managed_windows.lock().await = true;
    *ctx.session_loss_confirm.lock().await = 0;
    // Revoke any window-bound controller credentials whose tmux window exited naturally.
    revoke_stale_controller_credentials(&ctx.store, pre_probe_creds, &windows).await;

    // Verify database-based ownership before every destructive sweep so another daemon cannot reap
    // this server’s windows.
    let me = owner_token(ctx);
    let tmux_g = ctx.backend.clone();
    let me_g = me.clone();
    let owns = tokio::task::spawn_blocking(move || tmux_g.claim_or_verify_owner(&me_g))
        .await
        .map(|state| state == OwnerState::Owned)
        .unwrap_or(false);

    let orphans = orphan_lane_windows(&windows, &lane_facts);

    // Update even an empty orphan set so a healthy observation immediately clears prior suspicion.
    let mut confirm = ctx.orphan_confirm.lock().await;
    let (new_state, to_kill) = confirm_orphans(std::mem::take(&mut *confirm), &orphans);
    *confirm = new_state;
    drop(confirm);

    if to_kill.is_empty() {
        return;
    }
    if !owns {
        tracing::warn!(
            ?to_kill,
            owner = %me,
            session = %ctx.backend.label(),
            "another repomond owns this tmux server; skipping reap (would kill its windows)"
        );
        return;
    }

    tracing::info!(?to_kill, "reaping orphaned agent windows");

    for w in &to_kill {
        kill_and_forget(ctx, w).await;
    }
}

/// This daemon's identity for the tmux-server single-owner guard: its db path - stable across
/// restarts (so the real daemon reclaims its own stamp) and distinct per instance (so a stray
/// test daemon's path never matches). Falls back to the pid when storeless (embedded / tests).
fn owner_token(ctx: &Ctx) -> String {
    ctx.db_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("pid:{}", std::process::id()))
}

/// Periodic reaper task; the first sweep runs immediately (covers daemon startup).
pub async fn reap_watcher(ctx: Arc<Ctx>) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        reap_orphan_windows(&ctx).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// An idle managed window (the common reaper input).
    fn idle(name: &str, cwd: &str) -> Win {
        Win {
            name: name.to_string(),
            cwd: Some(p(cwd)),
            active: false,
        }
    }

    /// Lanes that listed this sweep, each at a resolved path.
    fn at(lanes: &[(LaneId, &str)]) -> HashMap<LaneId, LaneFact> {
        lanes
            .iter()
            .map(|(id, path)| (*id, LaneFact::At(p(path))))
            .collect()
    }

    #[test]
    fn flags_renumbered_and_unknown_lane_windows() {
        // Only current lane IDs with matching working directories survive orphan classification.
        let lanes = at(&[(1, "/repo"), (35, "/aaa"), (42, "/sxx")]);

        let windows = vec![
            idle("lane-81", "/aaa"),
            idle("lane-81-2", "/aaa"),
            idle("lane-42", "/aaa"),
            idle("lane-1", "/repo"),
            idle("lane-35", "/aaa"),
            idle("term-1", "/anywhere"),
            idle("usage-probe-work", "/anywhere"),
        ];

        assert_eq!(
            orphan_lane_windows(&windows, &lanes),
            vec!["lane-81", "lane-81-2", "lane-42"]
        );
    }

    #[test]
    fn keeps_everything_when_all_windows_match() {
        let lanes = at(&[(1, "/repo"), (2, "/other")]);
        let windows = vec![
            idle("lane-1", "/repo"),
            idle("lane-1-2", "/repo"),
            idle("lane-2", "/other"),
        ];
        assert!(orphan_lane_windows(&windows, &lanes).is_empty());
    }

    #[test]
    fn spares_orphans_with_a_running_agent() {
        // An orphan whose agent is actively producing output is left alone (the user's
        // "don't reap a running agent" rule); the idle orphan beside it is still reaped.
        let lanes = HashMap::new(); // no current lanes -> all orphan
        let windows = vec![
            Win {
                name: "lane-2".to_string(),
                cwd: Some(p("/Users/x/Developer/Work/SAAS")),
                active: true,
            },
            idle("lane-13", "/Users/x/Developer/Aven/flick"),
        ];
        assert_eq!(orphan_lane_windows(&windows, &lanes), vec!["lane-13"]);
    }

    #[test]
    fn a_window_whose_cwd_could_not_be_resolved_is_not_an_orphan() {
        // The pane's directory did not resolve this sweep (a full file table, a network mount
        // that is slow to answer, tmux returning no path at all). Where the window sits is then
        // unknown, which is not the same as "somewhere else".
        let lanes = at(&[(7, "/repo/wt/feat")]);
        let unknown = Win {
            name: "lane-7".to_string(),
            cwd: None,
            active: false,
        };
        assert!(orphan_lane_windows(&[unknown], &lanes).is_empty());
    }

    #[test]
    fn a_lane_whose_worktree_could_not_be_resolved_keeps_its_windows() {
        let lanes: HashMap<LaneId, LaneFact> = [(7, LaneFact::Unresolved)].into_iter().collect();
        assert!(orphan_lane_windows(&[idle("lane-7", "/repo/wt/feat")], &lanes).is_empty());
    }

    #[test]
    fn a_lane_whose_repository_did_not_list_keeps_its_windows() {
        let lanes: HashMap<LaneId, LaneFact> = [(7, LaneFact::Unlisted)].into_iter().collect();
        assert!(orphan_lane_windows(&[idle("lane-7", "/anywhere")], &lanes).is_empty());
    }

    #[test]
    fn a_resolution_failure_never_compares_a_raw_path_against_a_resolved_one() {
        // The path as written and the path as resolved differ whenever a symlink is involved,
        // and always on Windows. A side that fails to resolve yields nothing to compare.
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        assert_eq!(comparable(&real), Some(real.canonicalize().unwrap()));
        assert_eq!(comparable(&dir.path().join("missing")), None);
        assert_eq!(comparable(Path::new("")), None);

        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            // Both spellings of one directory compare equal once both are resolved.
            assert_eq!(comparable(&link), comparable(&real));
            let lanes: HashMap<LaneId, LaneFact> = [(3, LaneFact::At(comparable(&link).unwrap()))]
                .into_iter()
                .collect();
            let window = Win {
                name: "lane-3".to_string(),
                cwd: comparable(&real),
                active: false,
            };
            assert!(orphan_lane_windows(&[window], &lanes).is_empty());
        }
    }

    #[test]
    fn lane_facts_tell_a_deleted_lane_from_a_repository_that_did_not_list() {
        // Repo 1 listed (lanes 10 and 11). Repo 2 is registered but did not list this sweep.
        // Lane 12 is on record under repo 1 but absent from its listing: genuinely gone.
        // Lane 20 is on record under repo 2: unknown. Lane 30's repo is no longer registered.
        let listed = vec![(10, 1, Some(p("/r1"))), (11, 1, None)];
        let recorded = vec![(10, 1), (11, 1), (12, 1), (20, 2), (30, 3)];
        let registered: HashSet<RepoId> = [1, 2].into_iter().collect();

        let facts = lane_facts(&listed, &recorded, &registered);

        assert_eq!(facts.get(&10), Some(&LaneFact::At(p("/r1"))));
        assert_eq!(facts.get(&11), Some(&LaneFact::Unresolved));
        assert_eq!(facts.get(&12), None, "its repository listed without it");
        assert_eq!(facts.get(&20), Some(&LaneFact::Unlisted));
        assert_eq!(facts.get(&30), None, "its repository was removed");

        let windows = vec![
            idle("lane-10", "/r1"),
            idle("lane-11", "/r1/wt"),
            idle("lane-12", "/r1/old"),
            idle("lane-20", "/r2"),
            idle("lane-30", "/r3"),
            idle("lane-99", "/nowhere"),
        ];
        assert_eq!(
            orphan_lane_windows(&windows, &facts),
            vec!["lane-12", "lane-30", "lane-99"]
        );
    }

    /// A lane folder and a window folder in different places, both idle: answering, that window
    /// is an orphan. Not answered yet (a busy machine) or stopped answering, neither is read and
    /// the window is spared, on every sweep, so it is never confirmed and never killed.
    #[test]
    fn a_folder_that_has_not_answered_never_leads_to_a_reap() {
        use repomon_core::fs_health::{Health, force_health};
        let dir = tempfile::tempdir().unwrap();
        let lane_dir = dir.path().join("lane");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&lane_dir).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        let sweep = || {
            let listed = vec![(7, 1, comparable_if_answering(&lane_dir))];
            let facts = lane_facts(&listed, &[(7, 1)], &[1].into_iter().collect());
            let window = Win {
                name: "lane-7".to_string(),
                cwd: comparable_if_answering(&elsewhere),
                active: false,
            };
            orphan_lane_windows(&[window], &facts)
        };

        force_health(&lane_dir, Some(Health::Answered));
        force_health(&elsewhere, Some(Health::Answered));
        assert_eq!(sweep(), vec!["lane-7"], "the control case is an orphan");

        for (lane, window) in [
            (Health::NotYet, Health::Answered),
            (Health::Answered, Health::NotYet),
            (Health::NotYet, Health::NotYet),
            (Health::Hung, Health::Answered),
            (Health::Answered, Health::Hung),
        ] {
            force_health(&lane_dir, Some(lane));
            force_health(&elsewhere, Some(window));
            let mut confirm = HashMap::new();
            for _ in 0..(ORPHAN_CONFIRM * 3) {
                let orphans = sweep();
                assert!(
                    orphans.is_empty(),
                    "{lane:?}/{window:?} flagged {orphans:?}"
                );
                let (next, to_kill) = confirm_orphans(confirm, &orphans);
                assert!(to_kill.is_empty());
                confirm = next;
            }
        }
        force_health(&lane_dir, None);
        force_health(&elsewhere, None);
    }

    #[test]
    fn orphaned_once_is_not_killed_yet() {
        // A single sweep's orphan reading must not be trusted outright - see `confirm_orphans`.
        let (state, to_kill) = confirm_orphans(HashMap::new(), &["lane-81".to_string()]);
        assert!(to_kill.is_empty());
        assert_eq!(state.get("lane-81"), Some(&1));
    }

    #[test]
    fn orphaned_on_two_consecutive_sweeps_is_killed() {
        let (state, to_kill) = confirm_orphans(HashMap::new(), &["lane-81".to_string()]);
        assert!(to_kill.is_empty());
        let (state, to_kill) = confirm_orphans(state, &["lane-81".to_string()]);
        assert_eq!(to_kill, vec!["lane-81".to_string()]);
        // Killed windows drop out of the tracked state so a reused name starts at zero.
        assert!(!state.contains_key("lane-81"));
    }

    #[test]
    fn a_clean_sweep_between_two_orphan_sightings_resets_confirmation() {
        // A healthy observation must reset the consecutive-orphan count.
        let (state, to_kill) = confirm_orphans(HashMap::new(), &["lane-81".to_string()]);
        assert!(to_kill.is_empty());
        assert_eq!(state.get("lane-81"), Some(&1));

        // Looked fine this sweep -> counter cleared immediately, not merely left to expire.
        let (state, to_kill) = confirm_orphans(state, &[]);
        assert!(to_kill.is_empty());
        assert!(!state.contains_key("lane-81"));

        // Orphaned again: this is sighting #1 of a fresh streak, so still not killed.
        let (state, to_kill) = confirm_orphans(state, &["lane-81".to_string()]);
        assert!(to_kill.is_empty());
        assert_eq!(state.get("lane-81"), Some(&1));
    }

    #[test]
    fn unrelated_windows_confirm_independently() {
        // Two windows orphaned on the same sweep confirm on their own schedules; one going clean
        // doesn't disturb the other's count.
        let (state, to_kill) = confirm_orphans(
            HashMap::new(),
            &["lane-1".to_string(), "lane-2".to_string()],
        );
        assert!(to_kill.is_empty());

        let (state, to_kill) = confirm_orphans(state, &["lane-2".to_string()]);
        assert_eq!(to_kill, vec!["lane-2".to_string()]);
        assert!(!state.contains_key("lane-1"));
        assert!(!state.contains_key("lane-2"));
    }

    #[test]
    fn session_loss_does_not_fire_on_a_single_bad_sweep() {
        let (count, fire) = advance_session_loss(0, true);
        assert!(!fire);
        assert_eq!(count, 1);
    }

    #[test]
    fn session_loss_fires_on_the_second_consecutive_sweep() {
        let (count, fire) = advance_session_loss(0, true);
        assert!(!fire);
        let (count, fire) = advance_session_loss(count, true);
        assert!(fire);
        assert_eq!(count, SESSION_LOSS_CONFIRM);
    }

    #[test]
    fn session_loss_fires_only_once_per_incident() {
        // A sweep that already crossed the threshold keeps counting, but must not re-fire -
        // otherwise a still-empty server would alert the user again every 60s forever.
        let (count, fire) = advance_session_loss(SESSION_LOSS_CONFIRM, true);
        assert!(!fire);
        assert_eq!(count, SESSION_LOSS_CONFIRM + 1);
    }

    #[test]
    fn session_loss_resets_the_moment_windows_reappear() {
        let (count, _) = advance_session_loss(0, true);
        assert_eq!(count, 1);
        let (count, fire) = advance_session_loss(count, false);
        assert!(!fire);
        assert_eq!(count, 0);
    }

    #[test]
    fn session_loss_never_fires_with_no_lanes_to_lose() {
        // An empty server with an empty store is the healthy steady state (first boot, or every
        // lane deliberately deleted) - not an incident.
        let (count, fire) = advance_session_loss(0, false);
        assert!(!fire);
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn controller_spawned_between_reap_snapshot_and_revocation_survives() {
        let store = repomon_core::Store::open_in_memory().unwrap();
        let c1_stale = store
            .create_controller_credential(Some(1), Some("lane-stale".into()), 10, false)
            .await
            .unwrap();
        let c2_unbound = store
            .create_controller_credential(Some(2), None, 10, false)
            .await
            .unwrap();
        let c4_live = store
            .create_controller_credential(Some(4), Some("lane-live".into()), 10, false)
            .await
            .unwrap();

        let pre_probe_creds = snapshot_controller_creds(&store).await;

        // Simulate agent.spawn / orchestrator.start minting and binding a new controller window
        // while the reaper's blocking tmux probe is in flight.
        let c3_new = store
            .create_controller_credential(Some(3), Some("lane-new".into()), 10, false)
            .await
            .unwrap();

        let windows = vec![idle("lane-live", "/repo")];
        revoke_stale_controller_credentials(&store, pre_probe_creds, &windows).await;

        assert!(
            store
                .resolve_controller_credential(c1_stale)
                .await
                .unwrap()
                .is_none(),
            "stale window-bound credential present before probe must be revoked"
        );
        assert!(
            store
                .resolve_controller_credential(c2_unbound)
                .await
                .unwrap()
                .is_some(),
            "unbound controller credential must survive"
        );
        assert!(
            store
                .resolve_controller_credential(c4_live)
                .await
                .unwrap()
                .is_some(),
            "live window-bound controller credential must survive"
        );
        assert!(
            store
                .resolve_controller_credential(c3_new)
                .await
                .unwrap()
                .is_some(),
            "controller credential minted between probe snapshot and revocation must survive"
        );
    }
}
