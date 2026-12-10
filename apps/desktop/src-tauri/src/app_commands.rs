// The commands the webview may invoke. `build.rs` includes this file to generate one permission
// per command, and `capabilities/default.json` grants them to the main window only. Because the
// app declares these permissions, Tauri checks every app command against the capability: a page
// from any other origin, or any other window, is refused. A command missing from this list is
// refused too, so tests in `lib.rs` keep it in step with `generate_handler!` and the capability.
pub const APP_COMMANDS: &[&str] = &[
    "connection_status",
    "save_chat_attachment",
    "allow_chat_attachment_preview",
    "allow_worktree_assets",
    "daemon_boot_check",
    "daemon_diagnostics",
    "open_daemon_log",
    "cli_install",
    "cli_status",
    "cli_uninstall",
    "daemon_service_info",
    "daemon_stop",
    "daemon_start",
    "daemon_restart",
    "record_chat_latency_event",
    "open_worktree_file",
    "reveal_worktree_path",
    "daemon_call",
    "daemon_subscribe",
    "load_remote_image",
    "term_watch",
    "term_unwatch",
    "mark_daemon_update",
    "clear_daemon_update",
];
