//! Chat-mode first-open latency breakdown (round 9). Always on, no flag: cheap, bounded to a
//! handful of entries per chat open, and written to disk so it survives past the moment it
//! happens - the operator will not have devtools open when the 30-second delay recurs. Sits
//! beside the daemon's own logs (`repomon_core::service::log_dir()`) so the two halves can be
//! lined up on their shared wall-clock timestamps; nothing here depends on the daemon's file or
//! its format.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use repomon_core::service;
use serde::Serialize;

/// Caps the file at a handful of chat-opens' worth of history (roughly 6-7 lines each), not an
/// unbounded trace - this runs forever in the background, so it must never grow without limit.
/// The cap is applied when the file is trimmed (see `TRIM_AT_BYTES`), not on every line.
const MAX_LINES: usize = 500;

fn log_path() -> PathBuf {
    service::log_dir().join("desktop-chat-latency.jsonl")
}

fn now_unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[derive(Serialize)]
struct Entry {
    /// Unix epoch milliseconds, the same clock the daemon's own log uses - the only thing the two
    /// files need to agree on.
    at_ms: u128,
    label: String,
    lane_id: Option<i64>,
    window: Option<String>,
    duration_ms: Option<f64>,
}

/// The file is trimmed back to `MAX_LINES` once it has grown past this many bytes. A line is
/// roughly 120 bytes, so that is about every 500 marks: between trims a mark costs one append,
/// where it used to read and rewrite the whole file.
const TRIM_AT_BYTES: u64 = 128 * 1024;

/// Appends happen on blocking-pool threads; this keeps two of them from interleaving a trim.
static LOG_LOCK: Mutex<()> = Mutex::new(());

/// Appends one bounded diagnostic line for the chat-mode first-open latency breakdown. Never
/// blocks or fails the caller: a diagnostic that can break the thing it measures is worse than no
/// diagnostic, so every error here is swallowed. The file work runs off the main thread, which
/// is where a synchronous command would have held up every other IPC call behind a slow disk.
#[tauri::command]
pub async fn record_chat_latency_event(
    label: String,
    lane_id: Option<i64>,
    window: Option<String>,
    duration_ms: Option<f64>,
) {
    // Stamped here, before the hop to the blocking pool, so the time is the mark's and not the
    // write's.
    let entry = Entry {
        at_ms: now_unix_ms(),
        label,
        lane_id,
        window,
        duration_ms,
    };
    let Ok(line) = serde_json::to_string(&entry) else {
        return;
    };
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let _guard = LOG_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        append_bounded(&log_path(), &line, MAX_LINES, TRIM_AT_BYTES);
    })
    .await;
}

/// Append `line` to the log at `path`. Only when the file has outgrown `trim_at_bytes` is it read
/// back and cut down to its newest `max_lines`, so the log stays bounded without a rewrite per
/// mark.
fn append_bounded(path: &Path, line: &str, max_lines: usize, trim_at_bytes: u64) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let size = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    if size >= trim_at_bytes {
        let existing = fs::read_to_string(path).unwrap_or_default();
        let _ = fs::write(path, bounded_lines(&existing, line, max_lines));
        return;
    }
    let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let _ = file.write_all(format!("{line}\n").as_bytes());
}

/// Appends `new_line` to `existing`'s lines, dropping the oldest as needed to keep at most `max`
/// lines total - a ring buffer, not an unbounded trace.
fn bounded_lines(existing: &str, new_line: &str, max: usize) -> String {
    let mut lines: Vec<&str> = existing.lines().collect();
    lines.push(new_line);
    if lines.len() > max {
        lines.drain(0..lines.len() - max);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn entry_serializes_with_only_the_fields_it_has() {
        let entry = Entry {
            at_ms: 12345,
            label: "chat_clicked".into(),
            lane_id: Some(7),
            window: Some("lane-7".into()),
            duration_ms: None,
        };
        let json: Value = serde_json::from_str(&serde_json::to_string(&entry).unwrap()).unwrap();
        assert_eq!(json["at_ms"], 12345);
        assert_eq!(json["label"], "chat_clicked");
        assert_eq!(json["lane_id"], 7);
        assert_eq!(json["window"], "lane-7");
        assert!(json["duration_ms"].is_null());
    }

    #[test]
    fn bounded_lines_keeps_at_most_max_dropping_the_oldest_first() {
        let existing = (0..5)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let result = bounded_lines(&existing, "line5", 3);
        assert_eq!(result, "line3\nline4\nline5\n");
    }

    #[test]
    fn bounded_lines_appends_without_dropping_when_under_the_cap() {
        let result = bounded_lines("line0\nline1\n", "line2", 10);
        assert_eq!(result, "line0\nline1\nline2\n");
    }

    #[test]
    fn bounded_lines_handles_an_empty_starting_file() {
        let result = bounded_lines("", "first", 500);
        assert_eq!(result, "first\n");
    }

    #[test]
    fn a_mark_is_appended_without_rewriting_what_is_already_there() {
        let dir = tempfile::tempdir().unwrap();
        // The directory does not exist yet on a fresh install.
        let path = dir.path().join("logs").join("latency.jsonl");
        append_bounded(&path, "first", 3, 1024);
        append_bounded(&path, "second", 3, 1024);
        append_bounded(&path, "third", 3, 1024);
        // Under the size threshold nothing is trimmed, even past the line cap.
        append_bounded(&path, "fourth", 3, 1024);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "first\nsecond\nthird\nfourth\n"
        );
    }

    #[test]
    fn the_log_is_cut_back_to_its_newest_lines_once_it_outgrows_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("latency.jsonl");
        for index in 0..10 {
            append_bounded(&path, &format!("line{index}"), 3, 40);
        }
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        // Never more than the threshold plus the lines kept by a trim, and always the newest.
        assert!(lines.len() <= 3 + 40 / "line0\n".len());
        assert_eq!(lines.last(), Some(&"line9"));
        assert!(!lines.contains(&"line0"));
        assert!(content.ends_with('\n'));
    }
}
