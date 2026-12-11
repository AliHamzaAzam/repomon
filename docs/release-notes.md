# Release notes: 0.11.1

## Fixes

- Stop the desktop window's memory from growing without limit while an agent is busy. When a single terminal
  frame or daemon event failed to reach the window, the window held every message after it, waiting for the
  missing one, and stopped updating that pane. It could reach tens of gigabytes overnight. The window now waits
  at most a second (or 256 messages) for a missing message, then carries on: a terminal pane reopens its stream
  and repaints, and live fleet updates resync. Agents, the daemon and the CLI are unchanged.

# Release notes: 0.11.0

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
  settings. On Linux, `service::install` runs `daemon-reload` and `enable --now` without forcing an immediate
  restart.
- On Windows, a slow agent host is no longer read as a dead one, the host keeps the agent and its subscribers
  through load, and two spawns can no longer claim the same window slot.
- Wait for a busy daemon instead of starting a second one beside it.
- Retry a refused event subscription in the desktop app instead of silently running without live updates.
- Retry refused event subscriptions for live Editor file-change updates, clean up secret env files on spawn
  failure, window mismatch, and daemon startup, guard natural terminal watch exits by generation while pruning
  idle watch locks, abort unpublished client I/O tasks if `client.identify` fails on reconnect, cap concurrent
  waiters per path during initial hang detection, and keep healthy lanes fresh and grantable when a slow read
  or failed `tmux` probe misses its deadline.
- A folder check that gets no CPU is no longer read as a folder that stopped answering. The check now has three
  answers: a folder that answered is read, a folder judged stuck marks its lanes as last known, and one that has
  not answered yet is neither read nor called stuck, so its lanes stay current and its agents stay listed. The
  deadline counts time the daemon was actually running, with a 20 second ceiling so a dead drive is still found
  on a saturated machine.
- A repository on a drive that was removed keeps all its lanes, shown as last known, until the drive is back.
  The main lane used to drop off the list within a second. A lane shown as last known is not offered for
  pruning. A repository you delete from disk also stays listed as last known until you remove it in Repomon.
- The daemon answers as soon as it starts. It used to wait for a scan of every `PATH` directory first, so a dead
  network folder on `PATH` could keep it silent.
- Opening a terminal or spawning an agent waits at most 3 seconds for an undecided folder check, then goes ahead
  unless the folder was judged stuck.

## Security

- Refuse agent names that are not registered in spawn and adopt. An unregistered name could previously be run as a
  shell command.
- Verify downloads in `install.sh` and `install.ps1` against the published SHA-256 files, which releases now
  attach. Set `REPOMON_REQUIRE_CHECKSUM=1` to fail when a checksum is unavailable. Verification is now required
  by default; set `REPOMON_ALLOW_UNVERIFIED=1` only when installing legacy pre-0.11.0 releases without published
  checksums (unless `REPOMON_REQUIRE_CHECKSUM=1` is set).
- Pin every GitHub Actions step to a commit and give CI read-only repository permissions.
- Keep the config, database, logs, traces and daemon socket readable by their owner only, including files an
  older release left looser. The daemon accepts local connections only from the same user, refuses to bind in a
  directory other users can write to, and no longer falls back to a socket in `/tmp`.
- Run read-only git commands (diffs, logs, worktree listings) so a repository's own config cannot start programs.
- Store only a SHA-256 of each paired device's bridge token, checked in constant time. Existing databases are
  converted on the first start, so devices you already paired keep connecting. A device token is now shown once,
  at pairing: `repomon remote pair --name <device>` for a device that is already paired issues a new token (the
  old one stops working) instead of showing the old QR again.
- Hold every agent call to the windows of the lane it names, refuse a paired device spawning into the controller
  lane, cap unauthenticated bridge connections and message sizes, and require push tokens to be hex.
- Supervision no longer trusts what a dialog looks like. A command is auto-approved only when it is a single
  plain line with no variables, redirects, substitutions or globs; commands are read only from where the dialog
  draws them; paths are held to the lane's own worktree; and the whole dialog is re-checked before any key is
  sent. Build, test and package tools that run the repository's own code (`cargo`, `npm`, `make`, `pytest`,
  `git commit` and similar) are a new class, `repo_code_exec`, held by default; change it in Settings or
  `config.toml`, or approve a learned rule. Expect more holds than before on a supervised lane.
- Supervision hardening follow-ups: `command_from_lines` blocks smuggled launcher lines while preserving real
  multi-line descriptions; URL checks parse schemes case-insensitively and reject upload, proxy, redirect, and
  bare-host tricks; `is_protected_write_path` additionally holds writes to `opencode.json`, `opencode.jsonc`,
  `.opencode/`, `.cursor/`, `.gemini/settings.json`, `rust-toolchain`, and `rust-toolchain.toml`; and
  unsupervised legacy learned rules keep matching explicit repo rules for single plain commands
  (`!is_always_escalate` and `is_single_plain_command`).
- A dialog with a second line is held when that line starts with the name of a program on the daemon's `PATH`,
  so a second command cannot pass as a description. Until every `PATH` directory has been listed once, every
  dialog with a second line is held. Descriptions that begin with a program name, such as "Install dependencies",
  "Test the build" or "Open the config", are held for the same reason; approve them by hand.
- Each pending dialog carries a `fingerprint`, and `agent.answer` accepts `expect_fingerprint`, so an answer from
  the desktop or iOS app is refused if a different dialog has appeared since it was shown.
- Fetch the session-naming model and its tokenizer from fixed commits and check each file's SHA-256 before
  loading it. A file that does not match is refused with a message naming it; delete it to download it again.
  Verification reads and caches open file descriptors by descriptor identity `(dev, ino, size, mtime)`.
- Serve the full MCP tool catalog only to a bridge started with `REPOMON_MCP_MODE=orchestrator`; anything else
  gets the worker catalog. A hand-written MCP config that relied on the old default needs that variable set.
  Orchestrator bridges also require a daemon-minted `REPOMON_MCP_CONTROLLER_TOKEN` in addition to
  `REPOMON_MCP_MODE=orchestrator` so hand-written configs cannot elevate themselves.
- The daemon now decides what each local connection is. A controller's MCP bridge presents a credential the daemon
  minted when it launched that controller, and gets the fleet tools only when the daemon confirms it; a worker's
  bridge presents its identity and is then refused every fleet change and any mail as the operator or repomind; a
  controller cannot mail as the operator. A controller started before this upgrade has no credential: it falls
  back to the worker tools and asks you to restart it. A process that presents nothing is still treated as you
  (the TUI and desktop present nothing), so this stops a bridge promoting itself, not every local process.
- Local connections also enforce explicit worker and controller RPC allowlists (blocking operator-only
  administration RPCs such as `config.set`, `remote.pair`, `pending_approval.approve`, and `daemon.shutdown`
  for controllers), check live controller credential revocation, snapshot controller credentials before `tmux`
  probes in the reaper so newly spawned controllers are not revoked mid-probe, pass MCP bearer tokens through
  `0o600` self-unlinking env files, and refuse paired devices stopping agents in the controller lane.
- repomind can no longer delete or merge a lane, or allow an agent's permission request, on its own say-so. The
  daemon holds the request for you for 15 minutes: approve or reject it on the desktop Home screen ("Waiting for
  your approval", with a toolbar count from any view), in the TUI with `P`, or with `pending_approval.approve` /
  `pending_approval.reject` on the socket. Only you can release one; repomind sees the outcome with the new
  `pending_approval_status` tool. Merging now needs your approval even in autonomous mode; to let an attended
  repomind merge on its own again, turn off "Ask before the orchestrator merges" in Settings (or set
  `merge_needs_approval = false` under `[repomind]`). Deletes and rule changes wait for you either way, and a
  scheduled (unattended) repomind run is refused merges and deletes outright. The old `confirm` tokens are gone.
- The per-run action cap on repomind is now kept by the daemon for each controller credential, so restarting the
  bridge no longer resets it.
- Desktop: a content security policy with no inline script, remote images that load only on click, links and
  terminal hyperlinks limited to web addresses with the real destination shown, new windows and stray file drops
  refused, thumbnails and "open" limited to lanes and attachments, and no web inspector in release builds.
  Programs in a terminal can write to the clipboard only after a new Settings switch is turned on, and can never
  read it.

- The MCP configuration files the daemon writes for agents and the orchestrator (`agent-mcp/` and
  `repomind-mcp.json`) are now owner only, like the rest of its files.

## Upgrade notes

- Back up `db.sqlite` before upgrading. Migration `0036` hashes paired-device tokens and drops the legacy
  plaintext `token` column, so downgrading to 0.10.1 after migrating will break paired-device queries.
- Restart running `repomind` sessions and pre-0.11.0 `repomon-mcp` bridges after upgrading `repomond` so they
  connect with 0.11.0 controller or worker credentials. Protocol revision remains `2`.

## Efficiency

- Session naming with the local model is admitted one job at a time, paused once when the model is unavailable
  instead of being retried for every session, and can be turned off with `session_naming = false`.
- Poll less and do less per poll: file watching reports a burst of changes as one bulk event, an event storm from
  the watcher reading its own files is gone, and injected input is verified before it is reported as delivered.
- Fleet reads answer within 750 ms from the last known state while a slow recompute finishes in the background,
  so a hung `tmux` call no longer freezes the view for ten seconds.
- Read only the new bytes of a transcript, skip the project-folder walk for lanes with no session, sleep the
  streamer until a pane is due, and slow a quiet chat to one tick a second. With one viewer attached and six idle
  agents, daemon CPU over a minute fell from 760 ms to 470 ms.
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
- Desktop connection and service controls: `System health` stays reachable from Settings and the sidebar when
  disconnected, `Settings > System` keeps detecting service state after `stop` (including stopped `launchd` plists
  on macOS), and `Start daemon` is offered when the daemon is stopped while the trouble strip stays hidden during
  `starting` or `connecting`.
- When the daemon is installed as a service (launchd, a systemd user unit or a Windows scheduled task) and is
  down, the desktop app asks the service manager to start it and never starts a second daemon beside it. The
  automatic start cannot stop a daemon that is running, retries with a growing delay, and after three failed
  attempts shows the daemon as stopped with the error and a Start button. A daemon you stopped in the app stays
  stopped, and the app reconnects by itself if the daemon comes back. Restart and Stop no longer freeze the
  window while the service manager works.
- Companion iOS updates (protocol alignment) surface `Last known` badges for `WorktreeState.lastKnown`, gate
  controller lane actions via `Lane.role`, and send `expect_fingerprint` when answering dialogs.

- A worktree on a drive that has stopped answering (a USB disk that dropped out, a dead network share) no
  longer hangs the whole fleet. Reads of each repo and worktree are bounded and never started twice for the
  same path, so the first fleet read waits a few seconds at most, later ones are immediate, and the affected
  lane is shown from its last known state instead of being reported as removed.
- Adding or removing a repository shows up in the next fleet read instead of after the cached one expires.
- A file request on a folder that is not answering (opening a file, listing a folder, a diff) no longer blocks
  every other request on the same connection. It is answered within 12 seconds with a "folder unavailable" error
  (`-32012`), requests for other lanes go ahead meanwhile, and the desktop app shows the error with a Retry in
  the file tree and the Editor in place of an empty pane. A lane shown from memory carries `last_known` on its
  state, and the desktop marks it.
- The desktop app no longer freezes about 30 seconds after launch. Publishing the connection state could wait on
  a lock it already held, which then stopped the main thread; a daemon restart triggered it sooner, so the app
  never reconnected. Not present in 0.10.1.
- A lane is marked as last known within seconds of its folder not answering, where it used to take about three
  minutes, and the second request on such a folder is refused at once. On macOS the error also says that the
  system may be waiting for access to be allowed in a privacy prompt.
- The Git rail no longer shows the previous lane's branch and history under a lane that failed to load.
- After Stop Daemon, the stopped strip offers Start daemon. It used to leave no way back short of relaunching
  the app.
- Looking up a lane no longer uses up a lane id. New lanes get the next number instead of one in the millions.
- Copied diagnostics carry the daemon log as plain text, without terminal color codes.
- The Git rail says "History unavailable." when it could not read a lane, not that the lane has no commits.
- The daemon no longer logs a refusal warning each time the desktop app checks whether its socket is up.
- `daemon.status` reports the number of lanes the fleet lists; it used to count deleted lanes too.
- Usage ingest no longer logs a warning for each `.DS_Store` it meets.
- `daemon.shutdown` now ends the process while a drive is not answering. It used to close the socket and then
  wait on the stuck reads until it was killed.
- The fleet no longer reads as empty for the first 20 seconds or so after a start. Startup jobs that asked for
  the lanes at the same moment could be told a repo had none; they now wait for the one listing in progress.
  This also removes the bursts of "git worktree list failed" warnings.
- The first fleet read no longer waits for the first scan of agent transcripts. It answers with the lanes and the
  live agent windows after about a second, and the sessions join when the scan is in.
- A merge waiting for approval says how many commits it would bring into the target branch. It used to count
  commits ahead of the lane's upstream, which is zero for a branch that was never pushed.
- Scanning agent history no longer reads folders that are not lanes, such as `~/Downloads` on a Mac.
- The desktop status bar's daemon figures stay current, and the Editor lists a lane's files only once it is
  shown.
- `bun run tauri:build` works on a machine without the updater signing key, and the sidecar script finds the
  cargo target directory by asking cargo.
- The first fleet read after the daemon starts no longer costs the size of the user's whole Claude transcript
  history. Working out which project folder belongs to which lane reads only the head of each transcript, and
  the first scan of every lane's sessions is spread over a few threads. With 6 GB of transcripts and 42 lanes
  the first `lane.list` went from about 40 s to 5 to 8 s on a debug build; later reads were already milliseconds.

## Tooling

- Integration tests run with a home directory of their own, so they no longer read the developer's real
  `~/.claude` or write into their real data directory. Ten tests that timed out on a machine with a large
  transcript history now pass there. Integration isolation also honors `REPOMON_DATA_DIR`.
- The frontend tests pass on Node 25 and later, and the tmux tests pass on tmux 3.8. The macOS app bundles
  tmux 3.8.
- The desktop release workflow runs only via `workflow_dispatch` on `macos-15` with `includeUpdaterJson: true`
  and `releaseDraft: true`.

- `scripts/stress` reproduces a starved machine on demand (slow, hung and failing `tmux` and `git`) and measures
  whether the fleet survives it. It also verifies that healthy lanes remain fresh and grantable during slow or
  failed probes.
