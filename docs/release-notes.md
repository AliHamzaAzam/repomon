# Release notes: 0.11.0

## Fixes

- Keep daemon and managed tmux sockets in a per-user runtime directory so temporary-file cleanup cannot
  disconnect an otherwise live fleet. Adopt and recover surviving legacy tmux servers, recreate an unlinked
  daemon listener within ten minutes, and guard agent restoration while resuming saved Claude and Codex sessions.

- Keep agents listed and terminals attached when the machine is busy. A `tmux`, `git` or host call that answers
  late, hangs or fails is now treated as a slow answer and never as a missing agent: every helper process has a
  deadline, the daemon serves the last confirmed lanes and windows (bounded by a 60 s grace window and marked
  `last_known`) while a probe is failing, and the desktop and updated iOS apps keep the fleet they last saw
  (marked as stale) until the daemon answers again. Terminal streams reopen themselves and no longer drop typed
  input. See "When the machine is busy" in `docs/desktop.md`.
- Run the daemon at a priority that survives a saturated machine: Interactive on macOS (launchd), above normal on
  Windows, with a raised descriptor limit. Run `repomon daemon install` once more to pick up the new service
  settings (on Linux this now also restarts an already-running systemd user service).
- On Windows, a slow agent host is no longer read as a dead one, the host keeps the agent and its subscribers
  through load, and two spawns can no longer claim the same window slot.
- Wait for a busy daemon instead of starting a second one beside it.
- Retry refused event subscriptions in the desktop app (including live file-change updates in the Editor) instead
  of silently running without live updates.

## Security

- Refuse agent names that are not registered in spawn and adopt for remote devices, controllers, and workers. An
  unregistered name could previously be run as a shell command.
- Verify downloads in `install.sh` and `install.ps1` against the published SHA-256 files, which releases now
  attach. Verification is required by default; set `REPOMON_ALLOW_UNVERIFIED=1` only when installing legacy
  pre-0.11.0 releases that did not publish `.sha256` files.
- Pin every GitHub Actions step to a commit and give CI read-only repository permissions.
- Keep the config, database, logs, traces, MCP configs, and daemon socket readable by their owner only, including
  files an older release left looser. The daemon accepts local connections only from the same user, refuses to
  bind in a directory other users can write to, no longer falls back to a socket in `/tmp`, and passes MCP bearer
  tokens via a `0o600` self-unlinking env file instead of `tmux` command-line arguments.
- Run read-only git commands (diffs, logs, worktree listings) so a repository's own config cannot start programs.
- Store only a SHA-256 of each paired device's bridge token, checked in constant time. Existing databases are
  converted on the first start (migration `0036`), so devices you already paired keep connecting. A device token
  is now shown once, at pairing: `repomon remote pair --name <device>` for a device that is already paired issues
  a new token (the old one stops working) instead of showing the old QR again.
- Hold every agent call to the windows of the lane it names, refuse a paired device spawning, adopting, or
  stopping agents in the controller lane, cap unauthenticated bridge connections and message sizes, and require
  push tokens to be hex.
- Supervision no longer trusts what a dialog looks like. A command is auto-approved only when it is a single
  plain line with no variables, redirects, substitutions, globs, or path-carrying short-flag clusters; commands are
  read only from where the dialog draws them; paths are held to the lane's own worktree (with writes to `.git/`,
  `.claude/`, `.codex/`, `.mcp.json`, `.cargo/config.toml`, `.github/workflows/`, and `.env*` held by default);
  and the whole dialog is re-checked before any key is sent. Build, test and package tools that run the
  repository's own code (`cargo`, `npm`, `make`, `pytest`, `git commit` and similar) are a new class,
  `repo_code_exec`, held by default; change it in Settings or `config.toml`, or approve a learned rule. Expect
  more holds than before on a supervised lane.
- Each pending dialog carries a `fingerprint`, and `agent.answer` accepts `expect_fingerprint`, so an answer from
  the desktop app, TUI, MCP `approve_agent`, or updated iOS app is refused if a different dialog has appeared
  since it was shown.
- Fetch the session-naming model and its tokenizer from fixed commits and verify each file's SHA-256 on the open
  file handle before loading it. A file that does not match is refused with a message naming it; delete it to
  download it again.
- Serve the full MCP tool catalog only to a bridge started with `REPOMON_MCP_MODE=orchestrator` and a valid
  daemon-minted `REPOMON_MCP_CONTROLLER_TOKEN`; anything else gets the worker catalog. Hand-written orchestrator
  MCP configs can no longer elevate themselves without a daemon-launched controller credential.
- The daemon now decides what each local connection is, enforcing an explicit RPC allowlist on both workers and
  controllers and checking controller credential revocation on live connections. A controller's MCP bridge
  presents a credential the daemon minted when it launched that controller, and gets the fleet tools only when
  the daemon confirms it; a worker's bridge presents its identity and is refused every fleet change and any mail
  as the operator or repomind; a controller cannot mail as the operator or call administration RPCs such as
  `config.set` or `remote.pair`. A controller started before this upgrade has no credential: stop and restart it
  after upgrading so it picks up a controller credential. A process that presents nothing is still treated as you
  (the TUI and desktop present nothing), so this stops a bridge promoting itself, not every local process.
- repomind can no longer delete or merge a lane, or add a standing auto-approve rule (`approval.allow`), on its
  own say-so. The daemon holds the request for you for 15 minutes: approve or reject it on the desktop Home
  screen ("Waiting for your approval", with a toolbar count from any view), in the TUI with `P`, or with
  `pending_approval.approve` / `pending_approval.reject` on the socket. Only you can release one; repomind sees
  the outcome with the new `pending_approval_status` tool. Merging now needs your approval even in autonomous
  mode; to let an attended repomind merge on its own again, turn off "Ask before the orchestrator merges" in
  Settings (or set `merge_needs_approval = false` under `[repomind]`). Deletes and standing rule changes wait for
  you either way, and a scheduled (unattended) repomind run is refused merges and deletes outright. The old
  `confirm` tokens are gone.
- The per-run action cap on repomind is now kept by the daemon for each controller credential, so restarting the
  bridge no longer resets it.
- Desktop: a content security policy with no inline script, remote images that load only on click, links and
  terminal hyperlinks limited to web addresses with the real destination shown, new windows and stray file drops
  refused, thumbnails and "open" limited to lanes and attachments, and no web inspector in release builds.
  Programs in a terminal can write to the clipboard only after a new Settings switch is turned on, and can never
  read it.

## Upgrade notes

- **Back up `db.sqlite` before upgrading.** Migration `0036` hashes paired-device tokens and drops the legacy
  plaintext `token` column; downgrading to 0.10.1 after migrating will break paired-device queries.
- **Restart running `repomind` sessions and pre-0.11.0 `repomon-mcp` processes** after upgrading `repomond` so
  every bridge connects with a 0.11.0 controller or worker credential.
- **Protocol revision bumped to `3`.** Upgrade CLI/TUI, desktop, and iOS clients together for full support of
  `last_known`, `expect_fingerprint`, and `repo_code_exec`.

## Efficiency

- Session naming with the local model is admitted one job at a time, paused once when the model is unavailable
  instead of being retried for every session, and can be turned off with `session_naming = false`.
- Poll less and do less per poll: file watching reports a burst of changes as one bulk event, an event storm from
  the watcher reading its own files is gone, and injected input is verified before it is reported as delivered.
- Answer fleet requests within 750 ms even when a `tmux` call hangs: the daemon serves the last known fleet
  (marked `last_known`) while the slow probe finishes in the background, instead of holding the request for the
  probe's 10 s deadline.
- Cut the cost of a working agent and an open view: Claude transcript summaries read only the appended bytes,
  lanes with no Claude session no longer walk every Claude project directory, the focused pane takes one `tmux`
  process per refresh instead of two, idle chats and the output streamer stop waking every few dozen milliseconds
  (with one viewer attached and six idle agents, daemon CPU over a minute fell from 760 ms to 470 ms), and
  Windows agent hosts keep 5,000 rows of scrollback instead of 50,000 (about 40 MB instead of 400 MB per wide
  pane).

## Desktop and iOS

- Redesigned desktop shell, sidebar, Settings, Home and Chat, with visible states for a slow or unreachable
  daemon in place of empty lists and reachable "System health" / "Start daemon" controls even when the daemon is
  stopped or retrying.
- Companion iOS updates preserve last-known fleet lists across transient errors, surface `last_known` indicators,
  and send `expect_fingerprint` when answering dialogs.
- A worktree on a drive that has stopped answering (a USB disk that dropped out, a dead network share) no
  longer hangs the whole fleet. Reads of each repo and worktree are bounded and never started twice for the
  same path, so the first fleet read waits a few seconds at most, later ones are immediate, and the affected
  lane is shown from its last known state instead of being reported as removed.
- Adding or removing a repository shows up in the next fleet read instead of after the cached one expires.
- A file request on a folder that is not answering (opening a file, listing a folder, a diff) no longer blocks
  every other request on the same connection. It is answered within 12 seconds with a "folder unavailable" error
  (`-32012`), requests for other lanes go ahead meanwhile, and the desktop app shows the error with a Retry
  button in the file tree and the Editor in place of an empty pane. A lane shown from memory carries `last_known`
  on its state, and the desktop, TUI, and iOS apps mark it.
- The desktop app no longer freezes about 30 seconds after launch when publishing connection state or reconnecting
  after a daemon restart.
- A lane is marked as last known within seconds of its folder not answering, where it used to take about three
  minutes, and the second request on such a folder is refused at once. On macOS the error also says that the
  system may be waiting for access to be allowed in a privacy prompt.
- The Git rail no longer shows the previous lane's branch and history under a lane that failed to load.
- After Stop Daemon (or while retrying a dead daemon), the connection strip and Settings > System health offer
  Start daemon.
- Looking up a lane no longer consumes a lane id on every fleet read (new databases keep sequential IDs;
  upgraded databases stop advancing `sqlite_sequence` on reads).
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
- Faster cold-start fleet reads on large `~/.claude` histories: the first `lane.list` returns lanes and live
  windows within about a second while the initial transcript scan finishes in parallel across worker threads
  (reading only transcript heads to match project folders; on 6 GB of transcripts and 42 lanes, the full scan
  fell from ~40 s to 5-8 s on a debug build).
- A merge waiting for approval says how many commits it would bring into the target branch. It used to count
  commits ahead of the lane's upstream, which is zero for a branch that was never pushed.
- Scanning agent history no longer reads folders that are not lanes, such as `~/Downloads` on a Mac.
- The desktop status bar's daemon figures stay current, and the Editor lists a lane's files only once it is
  shown.
- `bun run tauri:build` works on a machine without the updater signing key, and the sidecar script finds the
  cargo target directory by asking cargo.

## Tooling

- Integration tests run with isolated `HOME` and `REPOMON_DATA_DIR`, so they no longer read the developer's real
  `~/.claude` or write into their real data directory.
- The frontend tests pass on Node 25 and later, and the tmux tests pass on tmux 3.8. The macOS app bundles
  tmux 3.8.
- `scripts/stress` reproduces a starved machine on demand (slow, hung and failing `tmux` and `git`) and verifies
  that the fleet survives and recovers from it.
