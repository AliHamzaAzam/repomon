//! The daemon methods the webview may call through `daemon_call`.
//!
//! This is the typed method map in `src/ipc/rpc.ts`, and nothing else. The daemon serves more
//! than the UI needs (shutdown, push registration, raw byte streams, signals); a page that got
//! script running in the webview should not be able to reach those through the passthrough. The
//! host's own calls (`daemon.status`, `daemon.shutdown`, the terminal stream) do not go through
//! `daemon_call` and are unaffected.
//!
//! Adding a method to `RpcMap` in `rpc.ts` means adding it here too. A test below reads
//! `rpc.ts` and fails when the two lists differ in either direction.

/// Sorted, so membership is a binary search and a missing entry is easy to see in review.
pub(crate) const DAEMON_METHODS: &[&str] = &[
    "agent.add",
    "agent.adopt",
    "agent.answer",
    "agent.auto_continue",
    "agent.capture",
    "agent.command_catalog",
    "agent.detect",
    "agent.fit",
    "agent.input_history",
    "agent.key",
    "agent.pin",
    "agent.prompt",
    "agent.remove",
    "agent.resize",
    "agent.scroll",
    "agent.send_input",
    "agent.set_default",
    "agent.set_tab_order",
    "agent.spawn",
    "agent.stop",
    "agent.transcript_page",
    "agent.transcript_watch",
    "approval.allow",
    "approval.list",
    "approval.record",
    "approval.remove",
    "commit.recent",
    "commit.search",
    "commit.show",
    "config.get",
    "config.set",
    "ext.list",
    "file.create",
    "file.delete",
    "file.diff_base",
    "file.index",
    "file.list",
    "file.read",
    "file.read_raw",
    "file.rename",
    "file.search",
    "file.write",
    "fs.browse",
    "journal.append",
    "journal.query",
    "lane.create",
    "lane.delete",
    "lane.diff",
    "lane.focus",
    "lane.headline",
    "lane.list",
    "lane.merge",
    "lane.set_view",
    "marketplace.add",
    "marketplace.refresh",
    "marketplace.remove",
    "message.delete",
    "message.force_send",
    "message.inbox",
    "message.list",
    "message.mark_read",
    "message.send",
    "orchestrator.key",
    "orchestrator.resize",
    "orchestrator.send_input",
    "orchestrator.start",
    "orchestrator.status",
    "orchestrator.stop",
    "orchestrator.transcript",
    "orchestrator.watch",
    "pending_approval.approve",
    "pending_approval.get",
    "pending_approval.list",
    "pending_approval.reject",
    "playbook.approve",
    "playbook.delete",
    "playbook.list",
    "playbook.reject",
    "playbook.save",
    "playbook.search",
    "plugin.details",
    "plugin.disable",
    "plugin.enable",
    "plugin.install",
    "plugin.remove",
    "plugin.update",
    "remote.devices",
    "remote.pair",
    "remote.revoke",
    "repo.add",
    "repo.discover",
    "repo.list",
    "repo.notes.get",
    "repo.notes.set",
    "repo.pull_requests",
    "repo.remove",
    "repo.rename",
    "repo.reorder",
    "repo.set_hidden",
    "repomind.boot",
    "repomind.export",
    "repomind.instruct",
    "repomind.status",
    "schedule.add",
    "schedule.list",
    "schedule.remove",
    "session.rename",
    "sessions",
    "skill.create",
    "skill.delete",
    "skill.read",
    "skill.write",
    "supervision.audit",
    "supervision.get",
    "supervision.nudge",
    "supervision.set",
    "supervision.status",
    "system.doctor",
    "terminal.close",
    "terminal.list",
    "terminal.list_all",
    "terminal.open",
    "timeline",
    "usage.export",
    "usage.findings",
    "usage.get",
    "usage.ingest_now",
    "usage.models",
    "usage.rates",
    "usage.refresh",
    "usage.refresh_rates",
    "usage.sessions",
    "usage.status",
    "usage.summary",
    "usage.timeline",
    "viewport.set",
];

pub(crate) fn is_allowed(method: &str) -> bool {
    DAEMON_METHODS.binary_search(&method).is_ok()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{DAEMON_METHODS, is_allowed};

    /// The keys of `interface RpcMap { ... }`. Entries sit at two spaces of indentation, quoted
    /// (`"lane.list": ...`) or bare (`timeline: ...`); anything deeper belongs to an entry.
    fn rpc_map_methods(source: &str) -> BTreeSet<String> {
        let mut methods = BTreeSet::new();
        let mut inside = false;
        for line in source.lines() {
            if !inside {
                inside = line.trim_end().ends_with("interface RpcMap {");
                continue;
            }
            if line.starts_with('}') {
                break;
            }
            let Some(entry) = line.strip_prefix("  ") else {
                continue;
            };
            if entry.starts_with([' ', '/', '*', '}']) {
                continue;
            }
            let Some((key, _)) = entry.split_once(": ") else {
                continue;
            };
            let key = key.trim_end_matches('?').trim_matches(['"', '\'']);
            assert!(
                !key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._".contains(c)),
                "unexpected RpcMap entry: {line}"
            );
            methods.insert(key.to_string());
        }
        methods
    }

    #[test]
    fn the_allow_list_is_exactly_the_typed_method_map_in_rpc_ts() {
        let typed = rpc_map_methods(include_str!("../../src/ipc/rpc.ts"));
        // Guards the reader itself: if rpc.ts is reshaped so that nothing is found, say so
        // instead of comparing against an empty set.
        assert!(
            typed.len() > 100,
            "could not read RpcMap from rpc.ts, found {} methods",
            typed.len()
        );
        let allowed: BTreeSet<String> = DAEMON_METHODS.iter().map(|m| m.to_string()).collect();
        let missing: Vec<&String> = typed.difference(&allowed).collect();
        let stale: Vec<&String> = allowed.difference(&typed).collect();
        assert!(
            missing.is_empty(),
            "rpc.ts has methods the daemon_call allow-list lacks; add them to DAEMON_METHODS: {missing:?}"
        );
        assert!(
            stale.is_empty(),
            "DAEMON_METHODS allows methods rpc.ts no longer has; remove them: {stale:?}"
        );
    }

    #[test]
    fn the_list_is_sorted_and_free_of_duplicates() {
        assert!(DAEMON_METHODS.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn the_reader_sees_quoted_bare_and_optional_entries_and_skips_nested_lines() {
        let source = r#"interface Other {
  "not.this": 1;
}
export interface RpcMap {
  "repo.list": { params: undefined; result: Repo[] };
  "agent.set_tab_order": {
    params: { lane_id: number };
    result: null;
  };
  // a comment: with a colon
  timeline: { params: { from_iso: string }; result: TimelineData };
  "later.maybe"?: { params: undefined; result: null };
}
"after.map": 1
"#;
        let methods: Vec<String> = rpc_map_methods(source).into_iter().collect();
        assert_eq!(
            methods,
            [
                "agent.set_tab_order",
                "later.maybe",
                "repo.list",
                "timeline"
            ]
        );
    }

    #[test]
    fn ui_methods_pass_and_everything_else_is_refused() {
        for method in ["lane.list", "agent.send_input", "file.read_raw", "timeline"] {
            assert!(is_allowed(method), "{method} should be allowed");
        }
        for method in [
            "daemon.shutdown",
            "push.register",
            "agent.signal",
            "agent.watch_bytes",
            "subscribe",
            "",
            "lane.list ",
            "LANE.LIST",
            "lane.list\0",
        ] {
            assert!(!is_allowed(method), "{method:?} should be refused");
        }
    }
}
