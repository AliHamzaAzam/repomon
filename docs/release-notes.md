# Release notes draft

## Fixes

- Keep daemon and managed tmux sockets in a per-user runtime directory so temporary-file cleanup cannot
  disconnect an otherwise live fleet. Adopt and recover surviving legacy tmux servers, recreate an unlinked
  daemon listener within ten minutes, and guard agent restoration while resuming saved Claude and Codex sessions.

- Keep agents listed and terminals attached when the machine is busy. A `tmux`, `git` or host call that answers
  late, hangs or fails is now treated as a slow answer and never as a missing agent: every helper process has a
  deadline, the daemon serves the last confirmed lanes and windows while a probe is failing, and the desktop and
  iOS apps keep the fleet they last saw (marked as stale) until the daemon answers again. Terminal streams reopen
  themselves and no longer drop typed input. See "When the machine is busy" in `docs/desktop.md`.
- Run the daemon at a priority that survives a saturated machine: Interactive on macOS (launchd), above normal on
  Windows, with a raised descriptor limit. Run `repomon daemon install` once more to pick up the new service
  settings.
- On Windows, a slow agent host is no longer read as a dead one, the host keeps the agent and its subscribers
  through load, and two spawns can no longer claim the same window slot.
- Wait for a busy daemon instead of starting a second one beside it.
- Retry a refused event subscription in the desktop app instead of silently running without live updates.

## Security

- Refuse agent names that are not registered in spawn and adopt. An unregistered name could previously be run as a
  shell command.
- Verify downloads in `install.sh` and `install.ps1` against the published SHA-256 files, which releases now
  attach. Set `REPOMON_REQUIRE_CHECKSUM=1` to fail when a checksum is unavailable.
- Pin every GitHub Actions step to a commit and give CI read-only repository permissions.

## Efficiency

- Session naming with the local model is admitted one job at a time, paused once when the model is unavailable
  instead of being retried for every session, and can be turned off with `session_naming = false`.
- Poll less and do less per poll: file watching reports a burst of changes as one bulk event, an event storm from
  the watcher reading its own files is gone, and injected input is verified before it is reported as delivered.
- Answer fleet requests within 750 ms even when a `tmux` call hangs: the daemon serves the last known fleet while
  the slow probe finishes in the background, instead of holding the request for the probe's 10 s deadline.
- Cut the cost of a working agent and an open view: Claude transcript summaries read only the appended bytes,
  lanes with no Claude session no longer walk every Claude project directory, the focused pane takes one `tmux`
  process per refresh instead of two, idle chats and the output streamer stop waking every few dozen milliseconds,
  and Windows agent hosts keep 5,000 rows of scrollback instead of 50,000 (about 40 MB instead of 400 MB per wide
  pane).

## Desktop and iOS

- Redesigned desktop shell, sidebar, Settings, Home and Chat, with visible states for a slow or unreachable
  daemon in place of empty lists.
- The iOS app keeps its fleet through a slow connection and received a matching design and security pass.

## Tooling

- `scripts/stress` reproduces a starved machine on demand (slow, hung and failing `tmux` and `git`) and measures
  whether the fleet survives it.
