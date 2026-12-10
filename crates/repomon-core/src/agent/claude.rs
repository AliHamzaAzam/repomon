//! Reads Claude transcripts to derive session activity and turn status. Project-directory encoding
//! is lossy, so discovery also checks the recorded working directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

use crate::model::{AgentKind, AgentSession, AgentStatus, RepoId, WorktreeId};

/// How long with no transcript activity before we consider a session idle.
const IDLE_AFTER: Duration = Duration::minutes(2);

/// A digest of an agent session (transcript- or activity-derived).
#[derive(Debug, Clone)]
pub struct TranscriptSummary {
    pub kind: AgentKind,
    pub manifest_path: PathBuf,
    pub cwd: Option<PathBuf>,
    pub last_activity: DateTime<Utc>,
    pub tool_call_count: u32,
    pub status: AgentStatus,
    pub title: Option<String>,
    /// The agent's most recent message text - what it said (or asked) when it last ended a
    /// turn. This is the "why" behind a needs-you notification.
    pub last_message: Option<String>,
    /// The Claude config dir this session belongs to, when it isn't the default `~/.claude`
    /// (e.g. a work account run with `CLAUDE_CONFIG_DIR=~/.claude-work`). Drives adopt.
    pub config_dir: Option<PathBuf>,
    /// The session id (transcript filename stem) - lets adopt resume *this* exact session
    /// (`claude --resume <id>`) when several run in one worktree.
    pub session_id: Option<String>,
    /// Whether the last entry is the agent speaking with no tool call - it finished its turn.
    /// Unlike `status` (whose `Waiting` decays to `Idle` after [`IDLE_AFTER`]), this fact
    /// survives the decay: the stall detector needs "did it end its turn?" long after 10 min.
    pub ended_turn: bool,
}

impl TranscriptSummary {
    /// Build an [`AgentSession`] for a lane from this summary.
    pub fn into_session(self, repo_id: RepoId, worktree_id: WorktreeId) -> AgentSession {
        AgentSession {
            id: 0,
            agent: self.kind,
            repo_id,
            worktree_id: Some(worktree_id),
            started_at: self.last_activity,
            last_activity_at: self.last_activity,
            ended_at: None,
            manifest_path: self.manifest_path,
            tool_call_count: self.tool_call_count,
            title: self.title,
            last_message: self.last_message,
            pending_prompt: None, // set by the overlay's pane sniffer
            pending_dialog: None,
            status: self.status,
            external: false, // overlay flips this based on tmux ownership
            session_id: self.session_id,
            tmux_window: None, // overlay pairs managed sessions with their windows
            resume_at: None,
            inferred: false,
            stale: false, // overlaid by the daemon's stall detector
            stalled_since: None,
            subagent_running: None,
            status_reason: None,
            attention_kind: None,
            ended_turn: self.ended_turn,
            gate: None,
            config_dir: self.config_dir,
            custom_label: None,
            generated_label: None, // overlay sets this from the session_generated_labels store
        }
    }
}

fn home() -> PathBuf {
    directories::BaseDirs::new()
        .map(|b| b.home_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Where Claude Code stores its per-project session transcripts (the default account).
pub fn projects_root() -> PathBuf {
    if let Ok(p) = std::env::var("REPOMON_CLAUDE_PROJECTS") {
        return PathBuf::from(p);
    }
    home().join(".claude").join("projects")
}

/// The default Claude config dir (`~/.claude`).
pub fn default_config_base() -> PathBuf {
    home().join(".claude")
}

/// Returns the default, variant, and explicitly configured Claude config directories, cached
/// briefly to avoid scanning the home directory on every lane refresh.
pub fn config_bases() -> Vec<PathBuf> {
    use std::time::{Duration, Instant};
    // Tests mutate env / home and expect immediate results - never cache there.
    if cfg!(test) {
        return config_bases_uncached();
    }
    type Cache = Mutex<Option<(Instant, Vec<PathBuf>)>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    const TTL: Duration = Duration::from_secs(45);
    let cell = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(g) = cell.lock() {
        if let Some((t, bases)) = &*g {
            if t.elapsed() < TTL {
                return bases.clone();
            }
        }
    }
    let fresh = config_bases_uncached();
    if let Ok(mut g) = cell.lock() {
        *g = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

fn config_bases_uncached() -> Vec<PathBuf> {
    let mut bases = vec![default_config_base()];
    if let Ok(rd) = std::fs::read_dir(home()) {
        for e in rd.flatten() {
            let p = e.path();
            let is_variant = p
                .file_name()
                .and_then(|s| s.to_str())
                .map(|n| n.starts_with(".claude-"))
                .unwrap_or(false);
            if is_variant && p.join("projects").is_dir() && !bases.contains(&p) {
                bases.push(p);
            }
        }
    }
    if let Ok(d) = std::env::var("CLAUDE_CONFIG_DIR") {
        let p = PathBuf::from(d);
        if !bases.contains(&p) {
            bases.push(p);
        }
    }
    bases
}

/// Builds an account-specific launch command, unsetting inherited `CLAUDE_CONFIG_DIR` for the
/// default account because explicitly setting `~/.claude` selects a different profile location.
pub fn launch_command(base: &Path) -> String {
    if canonical(base) == canonical(&default_config_base()) {
        "env -u CLAUDE_CONFIG_DIR claude".to_string()
    } else {
        format!(
            "CLAUDE_CONFIG_DIR={} claude",
            super::shell_quote(&base.display().to_string())
        )
    }
}

/// Lists detected Claude accounts with launch commands insulated from inherited account
/// configuration.
pub fn agent_variants() -> Vec<(String, String)> {
    let default = default_config_base();
    config_bases()
        .into_iter()
        .map(|base| {
            let name = if base == default {
                "claude-code".to_string()
            } else {
                base.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.trim_start_matches('.').to_string())
                    .unwrap_or_else(|| "claude".to_string())
            };
            (name, launch_command(&base))
        })
        .collect()
}

/// Identifies a Claude account by its config-directory path, using default when no variant is set.
pub fn account_key(config_dir: Option<&Path>) -> String {
    config_dir
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "default".to_string())
}

/// A short human label for a Claude account: `"main"` for the default `~/.claude`, otherwise the
/// dir's distinguishing suffix (`~/.claude-work` → `"work"`).
pub fn account_label(config_dir: Option<&Path>) -> String {
    match config_dir {
        None => "main".to_string(),
        Some(p) => p
            .file_name()
            .and_then(|s| s.to_str())
            .map(|n| {
                n.trim_start_matches('.')
                    .trim_start_matches("claude-")
                    .to_string()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "claude".to_string()),
    }
}

/// Encodes a working directory into Claude’s project-directory name, replacing separators, dots,
/// and Windows drive colons with dashes.
pub fn encode_project_dir(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| match c {
            '/' | '.' | '\\' | ':' => '-',
            c => c,
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    /// Directories this thread has listed, so tests can assert what a lookup cost.
    static DIRS_LISTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Count one directory listing. Compiled out outside tests.
fn note_dir_listed() {
    #[cfg(test)]
    DIRS_LISTED.with(|total| total.set(total.get() + 1));
}

/// The newest `*.jsonl` transcript in a directory, by modification time.
pub fn newest_transcript_in(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    note_dir_listed();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let mtime = entry.metadata().and_then(|m| m.modified()).ok();
        if let Some(mtime) = mtime {
            if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                best = Some((mtime, path));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// One transcript's memoised summary, and the fold state needed to extend it.
///
/// Invalidation, in the order [`parse_transcript`] applies it:
///
/// 1. Served with no read at all only when `key` (mtime and length) and `identity` are unchanged
///    and the stamp had settled when the entry was built (`servable`).
/// 2. Otherwise extended from `offset`, reading the appended bytes only, when the file is still
///    the same file (`identity`), has not shrunk, and its first and last [`EDGE_BYTES`] before
///    `offset` still hash to `edges`.
/// 3. The whole folded prefix is re-read and compared against `folded` before extending when
///    metadata says this was not an ordinary append (the stamp moved backwards, or moved without
///    the file growing), and otherwise once per [`FULL_PROOF_EVERY`].
/// 4. Anything else (truncated, replaced, an edge or the prefix no longer matching) discards the
///    entry and folds the file from byte zero.
#[derive(Clone)]
struct CacheEntry {
    key: (SystemTime, u64),
    /// Whether `key`'s stamp had settled when this entry was built. An entry built while the stamp
    /// could still absorb a same-length rewrite is never served as a finished summary. It may still
    /// seed an incremental parse, but only after its edges have been re-read.
    servable: bool,
    summary: TranscriptSummary,
    state: SummaryState,
    /// End of the last complete record folded into `state`.
    offset: u64,
    identity: FileIdentity,
    /// [`edge_hash`] of the `offset` folded bytes, or `None` if they could not be read back, in
    /// which case the entry never seeds a resume.
    edges: Option<u64>,
    /// Running hash of every folded byte, carried forward so a full proof costs one read of the
    /// prefix and extending never costs any.
    folded: PrefixHasher,
    /// When the whole prefix must next be re-read and compared against `folded`.
    proof_due: std::time::Instant,
}

type PrefixHasher = std::collections::hash_map::DefaultHasher;

#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(not(unix))]
type FileIdentity = Option<SystemTime>;

fn file_identity(metadata: &std::fs::Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    {
        metadata.created().ok()
    }
}

/// One path's cache cell. The entry has its own lock so a long parse of one transcript never
/// makes another lane's transcript wait; the map lock is held only to find or evict a cell.
struct Slot {
    /// Access stamp for LRU eviction, readable without taking `entry`.
    seq: std::sync::atomic::AtomicU64,
    entry: Mutex<Option<CacheEntry>>,
}

/// Process-global memo for [`parse_transcript`], keyed by path. See [`CacheEntry`] for when an
/// entry is served, extended or discarded.
fn cache() -> &'static Mutex<HashMap<PathBuf, std::sync::Arc<Slot>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, std::sync::Arc<Slot>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Monotonic counter handing out the `seq` access stamps for LRU eviction.
fn cache_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// The cache's soft capacity. Past this we evict the least-recently-used entry on each insert
/// rather than clearing everything - so a fleet with more than this many transcripts doesn't
/// re-parse the whole set on every refresh.
const CACHE_CAP: usize = 1024;

/// The cell for `path`, created on first use. A cell evicted while a parse still holds it is
/// simply rebuilt by the next caller. Neither lock here can stay poisoned: a panic mid-parse
/// leaves the previous entry in place, which is still a consistent one.
fn slot_for(path: &Path) -> std::sync::Arc<Slot> {
    use std::sync::atomic::{AtomicU64, Ordering};
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = map.get(path) {
        slot.seq.store(cache_seq(), Ordering::Relaxed);
        return slot.clone();
    }
    if map.len() >= CACHE_CAP {
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, slot)| slot.seq.load(Ordering::Relaxed))
            .map(|(p, _)| p.clone())
        {
            map.remove(&oldest);
        }
    }
    let slot = std::sync::Arc::new(Slot {
        seq: AtomicU64::new(cache_seq()),
        entry: Mutex::new(None),
    });
    map.insert(path.into(), slot.clone());
    slot
}

/// How much of each end of the folded prefix is re-read before every resume. Small enough that
/// an unchanged or appended-to transcript costs two short reads however large it has grown, and
/// larger than the records at either end usually are, so a file whose head or tail was replaced
/// is caught at once.
const EDGE_BYTES: u64 = 8 * 1024;

/// How often an entry that keeps being extended re-reads its whole folded prefix. The edges prove
/// that a transcript was not truncated, replaced or shifted; they cannot see bytes rewritten in
/// place strictly between them. Nothing that writes transcripts does that, so this is a backstop
/// that bounds how long such a rewrite could go unnoticed, at an amortised cost of the file size
/// once per interval instead of twice per parse.
const FULL_PROOF_EVERY: std::time::Duration = std::time::Duration::from_secs(300);

#[cfg(test)]
thread_local! {
    /// Bytes this thread asked the filesystem for, so tests can assert what a parse cost.
    static BYTES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Count `n` bytes read on behalf of [`parse_transcript`]. Compiled out outside tests.
fn note_read(n: usize) {
    #[cfg(test)]
    BYTES_READ.with(|total| total.set(total.get() + n as u64));
    #[cfg(not(test))]
    let _ = n;
}

fn read_exact_at(file: &mut std::fs::File, at: u64, buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(at))?;
    file.read_exact(buf)?;
    note_read(buf.len());
    Ok(())
}

/// Hash of the first and the last [`EDGE_BYTES`] of the `upto`-byte prefix (the whole prefix when
/// it is shorter than that), or `None` if they cannot all be read.
fn edge_hash(file: &mut std::fs::File, upto: u64) -> Option<u64> {
    use std::hash::Hasher;
    let mut hasher = PrefixHasher::new();
    let mut buf = vec![0u8; upto.min(EDGE_BYTES) as usize];
    read_exact_at(file, 0, &mut buf).ok()?;
    hasher.write(&buf);
    if upto > EDGE_BYTES {
        read_exact_at(file, upto - EDGE_BYTES, &mut buf).ok()?;
        hasher.write(&buf);
    }
    Some(hasher.finish())
}

/// Hash the first `upto` bytes of `file`, or `None` if they cannot all be read. This is the full
/// proof that the folded prefix is unchanged; see [`FULL_PROOF_EVERY`] for when it is paid.
fn prefix_hash(file: &mut std::fs::File, upto: u64) -> Option<u64> {
    use std::hash::Hasher;
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut hasher = PrefixHasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut remaining = upto;
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        match file.read(&mut buf[..want]) {
            // A file that ended early is shorter than what we folded, so it is not an extension.
            Ok(0) => return None,
            Ok(read) => {
                note_read(read);
                hasher.write(&buf[..read]);
                remaining -= read as u64;
            }
            Err(_) => return None,
        }
    }
    Some(hasher.finish())
}

/// Fold the complete records in `[from, end)` into `state` and `folded`, returning the offset just
/// past the last one. A trailing record with no newline yet is left for the next call, and a line
/// that is not JSON is skipped, as the ledger scanner does.
fn fold_records(
    file: &mut std::fs::File,
    from: u64,
    end: u64,
    state: &mut SummaryState,
    folded: &mut PrefixHasher,
) -> std::io::Result<u64> {
    use std::hash::Hasher;
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
    let from = from.min(end);
    file.seek(SeekFrom::Start(from))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file.by_ref().take(end - from));
    let mut line = Vec::new();
    let mut consumed = from;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        note_read(read);
        if read == 0 || line.last() != Some(&b'\n') {
            break;
        }
        folded.write(&line);
        if let Ok(v) = serde_json::from_slice::<Value>(&line) {
            state.observe(&v);
        }
        consumed += read as u64;
    }
    Ok(consumed)
}

/// Fold state to continue from, with the offset it covers and when its next full proof is due.
type Resume = (SummaryState, PrefixHasher, u64, std::time::Instant);

impl CacheEntry {
    /// The state to extend, if `file` is provably this entry's file with more on the end. A longer
    /// file is not necessarily that, and no combination of mtime, length and identity can say so:
    /// the answer comes from re-reading bytes, the edges always and the whole prefix when the
    /// metadata looks unlike an append or the last full proof is old. See [`CacheEntry`].
    fn resume(
        &self,
        file: &mut std::fs::File,
        key: (SystemTime, u64),
        identity: FileIdentity,
    ) -> Option<Resume> {
        use std::hash::Hasher;
        if self.identity != identity || key.1 < self.key.1 {
            return None;
        }
        if edge_hash(file, self.offset)? != self.edges? {
            return None;
        }
        let mut proof_due = self.proof_due;
        // An append moves the stamp forwards and the length up. A stamp that went backwards (the
        // clock was stepped, or the file was restored) or moved with no growth is something else.
        let unlike_an_append = key.0 < self.key.0 || (key.1 == self.key.1 && key.0 != self.key.0);
        if unlike_an_append || std::time::Instant::now() >= proof_due {
            if prefix_hash(file, self.offset)? != self.folded.clone().finish() {
                return None;
            }
            proof_due = std::time::Instant::now() + FULL_PROOF_EVERY;
        }
        Some((
            self.state.clone(),
            self.folded.clone(),
            self.offset,
            proof_due,
        ))
    }
}

/// Summarize complete JSONL records once, then fold appends from the saved offset, so a parse
/// costs the appended bytes plus two short edge reads rather than the size of the transcript.
/// Replacement, truncation, and rewrites reset the aggregate; [`CacheEntry`] states the rule.
pub fn parse_transcript(path: &Path) -> Option<TranscriptSummary> {
    let metadata = std::fs::metadata(path).ok()?;
    let slot = slot_for(path);
    let mut cached = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = cached.as_ref() {
        if entry.servable
            && entry.key == (metadata.modified().ok()?, metadata.len())
            && entry.identity == file_identity(&metadata)
        {
            let mut summary = entry.summary.clone();
            if Utc::now() - summary.last_activity > IDLE_AFTER {
                summary.status = AgentStatus::Idle;
            }
            return Some(summary);
        }
    }
    // Read before the scan below, never after: a rewrite landing during the scan would otherwise be
    // excused by an instant that has already made its stamp look settled.
    let observed_at = SystemTime::now();
    // Everything from here describes the opened file, so a path swapped mid-parse cannot pair one
    // file's stamp with another's bytes.
    let mut file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let key = (metadata.modified().ok()?, metadata.len());
    let identity = file_identity(&metadata);
    let (mut state, mut folded, offset, proof_due) = cached
        .as_ref()
        .and_then(|entry| entry.resume(&mut file, key, identity))
        // Folding from zero reads every byte, which is itself the full proof.
        .unwrap_or_else(|| {
            (
                SummaryState::default(),
                PrefixHasher::new(),
                0,
                std::time::Instant::now() + FULL_PROOF_EVERY,
            )
        });
    let offset = fold_records(&mut file, offset, key.1, &mut state, &mut folded).ok()?;
    let summary = state.summary(path, key.0.into());
    *cached = Some(CacheEntry {
        key,
        servable: crate::fs_stamp::is_settled(key.0, observed_at),
        summary: summary.clone(),
        state,
        offset,
        identity,
        edges: edge_hash(&mut file, offset),
        folded,
        proof_due,
    });
    Some(summary)
}

/// Last timestamped conversation activity, excluding filesystem-only edits and trailers.
pub fn transcript_activity(path: &Path) -> Option<DateTime<Utc>> {
    parse_transcript(path)?;
    let slot = cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)?
        .clone();
    let entry = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
    entry.as_ref()?.state.last_msg_activity
}

#[derive(Clone, Default)]
struct SummaryState {
    tool_call_count: u32,
    last_type: Option<&'static str>,
    last_assistant_has_tool: bool,
    title: Option<String>,
    last_message: Option<String>,
    cwd: Option<PathBuf>,
    last_msg_activity: Option<DateTime<Utc>>,
}

impl SummaryState {
    fn observe(&mut self, v: &Value) {
        if self.cwd.is_none() {
            if let Some(c) = v.get("cwd").and_then(Value::as_str) {
                self.cwd = Some(PathBuf::from(c));
            }
        }
        let entry_type = v.get("type").and_then(Value::as_str);
        // Count only real conversation turns as activity - not the untimestamped trailer
        // (last-prompt/ai-title/…) or a pr-link refresh, which bump mtime without new work.
        if matches!(entry_type, Some("assistant") | Some("user")) {
            if let Some(ts) = v
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc))
            {
                self.last_msg_activity = Some(self.last_msg_activity.map_or(ts, |p| p.max(ts)));
            }
        }
        match entry_type {
            Some("assistant") => {
                let mut has_tool = false;
                if let Some(arr) = v
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for block in arr {
                        match block.get("type").and_then(Value::as_str) {
                            Some("tool_use") => {
                                self.tool_call_count += 1;
                                has_tool = true;
                            }
                            Some("text") => {
                                if let Some(t) = block.get("text").and_then(Value::as_str) {
                                    let t = t.trim();
                                    if !t.is_empty() {
                                        self.last_message = Some(truncate(t, 200));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                self.last_type = Some("assistant");
                self.last_assistant_has_tool = has_tool;
            }
            Some("user") => {
                self.last_type = Some("user");
                // Title from the first *real* prompt - skip Claude Code's injected scaffolding
                // (the local-command caveat, slash-command invocations, local-command stdout),
                // which would otherwise show up as "<local-command-caveat>Caveat: …".
                if self.title.is_none() {
                    if let Some(t) = user_text(v) {
                        let t = t.trim();
                        if !t.is_empty() && !is_synthetic_user_text(t) {
                            self.title = Some(truncate(t, 60));
                        }
                    }
                }
            }
            Some("summary") => {
                if let Some(s) = v.get("summary").and_then(Value::as_str) {
                    self.title = Some(truncate(s, 60));
                }
            }
            _ => {}
        }
    }
    fn summary(&self, path: &Path, mtime: DateTime<Utc>) -> TranscriptSummary {
        let last_activity = self.last_msg_activity.unwrap_or(mtime);
        let status = if Utc::now() - last_activity > IDLE_AFTER {
            AgentStatus::Idle
        } else if self.last_type == Some("assistant") && !self.last_assistant_has_tool {
            // The agent spoke and issued no tool call - it's waiting on you.
            AgentStatus::Waiting
        } else {
            AgentStatus::Running
        };

        TranscriptSummary {
            kind: AgentKind::ClaudeCode,
            manifest_path: path.to_path_buf(),
            cwd: self.cwd.clone(),
            last_activity,
            tool_call_count: self.tool_call_count,
            status,
            title: self.title.clone(),
            last_message: self.last_message.clone(),
            config_dir: None, // set by the caller based on which config dir it came from
            session_id: path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string()),
            ended_turn: self.last_type == Some("assistant") && !self.last_assistant_has_tool,
        }
    }
}

/// Find and summarize the Claude session for `cwd` under `root`.
pub fn summary_for_root(root: &Path, cwd: &Path) -> Option<TranscriptSummary> {
    let encoded = root.join(encode_project_dir(cwd));
    if encoded.is_dir() {
        if let Some(t) = newest_transcript_in(&encoded) {
            if let Some(s) = parse_transcript(&t) {
                return Some(s);
            }
        }
    }

    rescan_by_cwd(root, cwd)
}

/// How much of a transcript's head is searched for the working directory it records.
const CWD_HEAD_BYTES: u64 = 1024 * 1024;

/// The working directory a transcript records: the first `cwd` any of its records carries, which
/// is what [`parse_transcript`] reports too.
///
/// Nearly every record names it, so it is read from the head of the file alone. Indexing a
/// projects root asks this of the newest transcript in every project directory, and folding each
/// of those whole made the first fleet read after a start cost the size of the user's entire
/// transcript history. Only a transcript whose first [`CWD_HEAD_BYTES`] name no cwd at all is
/// folded in full.
fn recorded_cwd(path: &Path) -> Option<PathBuf> {
    use std::io::Read;
    let mut head = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.take(CWD_HEAD_BYTES).read_to_end(&mut head).ok()?;
    note_read(head.len());
    #[derive(serde::Deserialize)]
    struct Record {
        cwd: Option<PathBuf>,
    }
    let mut rest = head.as_slice();
    while let Some(end) = rest.iter().position(|b| *b == b'\n') {
        let (line, tail) = rest.split_at(end + 1);
        rest = tail;
        if let Some(cwd) = serde_json::from_slice::<Record>(line)
            .ok()
            .and_then(|record| record.cwd)
        {
            return Some(cwd);
        }
    }
    if len <= CWD_HEAD_BYTES {
        return None;
    }
    parse_transcript(path)?.cwd
}

/// How long an index goes between sweeps of its root when the root's own stamp has not moved.
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(2);
/// How long an index goes between re-examining every project directory regardless of stamps.
const REBUILD_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// What one project directory was last seen to record.
struct ProjectDir {
    /// The directory's own stamp when it was examined, and whether that stamp had settled. A new
    /// transcript file moves it; an append to an existing one does not.
    stamp: Option<SystemTime>,
    settled: bool,
    /// The working directory recorded by the newest transcript, once it records one, exactly as
    /// written. Indexing must not touch it: it is any folder Claude was ever run in, a lane or
    /// not, and reading `~/Downloads` or a drive that is not mounted is not this index's business.
    cwd: Option<PathBuf>,
    /// `cwd` with symlinks resolved, worked out the first time a lookup might match it.
    resolved: Option<PathBuf>,
    /// The newest transcript and its stamp and length while it records no working directory yet.
    /// A session's first lines can precede the one that names its cwd, and that arrival moves
    /// only this file, so it is checked on every sweep until it resolves.
    pending: Option<(PathBuf, Option<SystemTime>, u64)>,
}

/// Which project directories under one projects root record which working directory.
///
/// A lane whose encoded directory is missing used to list every project directory, and stat and
/// summarise the newest transcript in each, on every fleet refresh. This remembers the answer per
/// directory instead, so a lookup costs one `stat` of the root between sweeps and a lane with no
/// session costs nothing more. It is a cache of *where to look* only: a matching directory is
/// listed and its transcript summarised afresh on every lookup, so status is never served from
/// here.
///
/// Invalidation, from fastest to slowest:
///
/// - The root is re-listed on the next lookup whenever its own stamp differs from the one
///   recorded, or was too fresh to trust when recorded ([`crate::fs_stamp`]). Creating, removing
///   or renaming a project directory moves that stamp, so a new project is seen at once. The
///   comparison is for equality, so a clock stepped backwards also re-lists.
/// - Otherwise the root is re-listed every [`SWEEP_EVERY`]. A listing re-examines a directory
///   only if it is new, its stamp moved or was unsettled (a transcript was created in it), or its
///   newest transcript had no cwd yet and has since changed.
/// - Every [`REBUILD_EVERY`] each directory is re-examined regardless. This bounds the one change
///   no stamp above reveals: a directory shared by two working directories (the encoding is
///   lossy) whose older transcript is appended to and so becomes its newest.
/// - A directory that vanished from the listing is dropped, and an unreadable root empties the
///   index so the next lookup starts over.
#[derive(Default)]
struct CwdIndex {
    root_stamp: Option<(SystemTime, bool)>,
    swept_at: Option<std::time::Instant>,
    rebuilt_at: Option<std::time::Instant>,
    dirs: HashMap<PathBuf, ProjectDir>,
}

impl CwdIndex {
    fn examine(dir: &Path, stamp: Option<SystemTime>, observed_at: SystemTime) -> ProjectDir {
        let newest = newest_transcript_in(dir);
        let cwd = newest.as_deref().and_then(recorded_cwd);
        let pending = newest.filter(|_| cwd.is_none()).map(|path| {
            let meta = std::fs::metadata(&path).ok();
            let modified = meta.as_ref().and_then(|m| m.modified().ok());
            (path, modified, meta.map_or(0, |m| m.len()))
        });
        ProjectDir {
            stamp,
            settled: stamp.is_some_and(|stamp| crate::fs_stamp::is_settled(stamp, observed_at)),
            cwd,
            resolved: None,
            pending,
        }
    }

    /// Bring the index up to date with `root` if any of the rules on [`CwdIndex`] say it may not
    /// be, and otherwise do nothing beyond one `stat`.
    fn refresh(&mut self, root: &Path) {
        let now = std::time::Instant::now();
        // Read before the listing below, never after; see `fs_stamp::is_settled`.
        let observed_at = SystemTime::now();
        let root_stamp = std::fs::metadata(root).and_then(|m| m.modified()).ok();
        let root_moved = match (self.root_stamp, root_stamp) {
            (Some((recorded, settled)), Some(current)) => recorded != current || !settled,
            _ => true,
        };
        let due = |last: Option<std::time::Instant>, every| {
            last.is_none_or(|last| now.saturating_duration_since(last) >= every)
        };
        let rebuild = due(self.rebuilt_at, REBUILD_EVERY);
        if !(root_moved || rebuild || due(self.swept_at, SWEEP_EVERY)) {
            return;
        }
        note_dir_listed();
        let Ok(listing) = std::fs::read_dir(root) else {
            *self = Self::default();
            return;
        };
        let mut present = std::collections::HashSet::new();
        for entry in listing.flatten() {
            let path = entry.path();
            // Follows symlinks, as the directory test here always has.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let stamp = meta.modified().ok();
            let current = self.dirs.get(&path).is_some_and(|known| {
                known.stamp == stamp
                    && known.settled
                    && known.pending.as_ref().is_none_or(|(file, modified, len)| {
                        std::fs::metadata(file)
                            .is_ok_and(|m| m.modified().ok() == *modified && m.len() == *len)
                    })
            });
            if rebuild || !current {
                self.dirs
                    .insert(path.clone(), Self::examine(&path, stamp, observed_at));
            }
            present.insert(path);
        }
        self.dirs.retain(|path, _| present.contains(path));
        self.root_stamp =
            root_stamp.map(|stamp| (stamp, crate::fs_stamp::is_settled(stamp, observed_at)));
        self.swept_at = Some(now);
        if rebuild {
            self.rebuilt_at = Some(now);
        }
    }

    /// The project directories whose newest transcript records the folder `asked` names, `want`
    /// being `asked` with symlinks resolved.
    ///
    /// A recorded folder spelled like either matches as it stands. One spelled differently can
    /// still be the same folder through a symlink, but only if its last component is the same, so
    /// only those are resolved: folders that are plainly some other project are never touched.
    fn dirs_for(&mut self, asked: &Path, want: &Path) -> Vec<PathBuf> {
        let names = [asked.file_name(), want.file_name()];
        self.dirs
            .iter_mut()
            .filter_map(|(path, dir)| {
                let cwd = dir.cwd.as_deref()?;
                let same = cwd == want
                    || cwd == asked
                    || (names.contains(&cwd.file_name())
                        && dir.resolved.get_or_insert_with(|| canonical(cwd)) == want);
                same.then(|| path.clone())
            })
            .collect()
    }
}

/// The index for `root`, created on first use. Each root has its own lock, held while that root
/// is listed but never while a lookup reads the transcripts it was pointed at.
fn cwd_index(root: &Path) -> std::sync::Arc<Mutex<CwdIndex>> {
    type Indexes = Mutex<HashMap<PathBuf, std::sync::Arc<Mutex<CwdIndex>>>>;
    static INDEXES: OnceLock<Indexes> = OnceLock::new();
    let mut indexes = INDEXES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Roots are the handful of Claude config directories; this only bounds a pathological caller.
    if indexes.len() >= 64 && !indexes.contains_key(root) {
        indexes.clear();
    }
    indexes.entry(root.to_path_buf()).or_default().clone()
}

/// Find the session whose transcript records `cwd` when the lossy encoded path lookup cannot
/// identify it. [`CwdIndex`] remembers which project directories to look in; the transcript
/// itself is read on every call.
fn rescan_by_cwd(root: &Path, cwd: &Path) -> Option<TranscriptSummary> {
    let want = canonical(cwd);
    let candidates = {
        let index = cwd_index(root);
        let mut index = index.lock().unwrap_or_else(|e| e.into_inner());
        index.refresh(root);
        index.dirs_for(cwd, &want)
    };
    let mut best: Option<TranscriptSummary> = None;
    for dir in candidates {
        let Some(t) = newest_transcript_in(&dir) else {
            continue;
        };
        if let Some(s) = parse_transcript(&t) {
            // Checked again: the directory's newest transcript may no longer be the one indexed.
            if s.cwd.as_deref().map(canonical).as_deref() == Some(want.as_path())
                && best
                    .as_ref()
                    .map(|b| s.last_activity > b.last_activity)
                    .unwrap_or(true)
            {
                best = Some(s);
            }
        }
    }
    best
}

/// Summarizes the Claude session for `cwd`, falling back to recorded working directories when the
/// lossy encoded directory lookup finds no transcript.
pub fn summary_for(cwd: &Path) -> Option<TranscriptSummary> {
    let encoded = encode_project_dir(cwd);

    // Test override: a single projects dir, treated as the default account.
    if let Ok(p) = std::env::var("REPOMON_CLAUDE_PROJECTS") {
        let root = PathBuf::from(p);
        let dir = root.join(&encoded);
        if let Some(s) = newest_transcript_in(&dir).and_then(|t| parse_transcript(&t)) {
            return Some(s);
        }
        // Encoding drift: the encoded dir is absent/empty - match by recorded cwd instead.
        return rescan_by_cwd(&root, cwd);
    }

    // Scan every config dir's encoded project subdir (usually 1-2), keeping the most recent -
    // so a work-account session in `~/.claude-work` is detected alongside the default account.
    let default = default_config_base();
    let mut best: Option<TranscriptSummary> = None;
    for base in config_bases() {
        let root = base.join("projects");
        let dir = root.join(&encoded);
        // The encoded dir might be missing (encoding drift) or present-but-empty; either way fall
        // through to the recorded-cwd rescan under this base so a live session is still found.
        let s = newest_transcript_in(&dir)
            .and_then(|t| parse_transcript(&t))
            .or_else(|| rescan_by_cwd(&root, cwd));
        if let Some(mut s) = s {
            s.config_dir = (base != default).then(|| base.clone());
            if best
                .as_ref()
                .map(|b| s.last_activity > b.last_activity)
                .unwrap_or(true)
            {
                best = Some(s);
            }
        }
    }
    best
}

/// Returns recent Claude summaries across config directories newest-first, capped at max and
/// filtered by transcript modification age.
pub fn summaries_for(cwd: &Path, within: Duration, max: usize) -> Vec<TranscriptSummary> {
    let encoded = encode_project_dir(cwd);
    let cutoff = Utc::now() - within;

    // (config_dir for that base, the encoded project dir under it)
    let dirs: Vec<(Option<PathBuf>, PathBuf)> =
        if let Ok(p) = std::env::var("REPOMON_CLAUDE_PROJECTS") {
            vec![(None, PathBuf::from(p).join(&encoded))]
        } else {
            let default = default_config_base();
            config_bases()
                .into_iter()
                .map(|base| {
                    let cfg = (base != default).then(|| base.clone());
                    (cfg, base.join("projects").join(&encoded))
                })
                .collect()
        };

    let mut out: Vec<TranscriptSummary> = Vec::new();
    for (config_dir, dir) in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            // Cheap mtime gate before parsing the whole transcript.
            let recent = entry
                .metadata()
                .and_then(|m| m.modified())
                .map(|t| DateTime::<Utc>::from(t) >= cutoff)
                .unwrap_or(false);
            if !recent {
                continue;
            }
            if let Some(mut s) = parse_transcript(&path) {
                s.config_dir = config_dir.clone();
                out.push(s);
            }
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.last_activity));
    out.truncate(max);
    out
}

/// Which config dir holds `session_id`'s transcript for `cwd` (so adopt can resume it against
/// the right account). `Some(None)` = the default `~/.claude`; `Some(Some(dir))` = a variant.
pub fn config_base_for_session(cwd: &Path, session_id: &str) -> Option<Option<PathBuf>> {
    transcript_location(cwd, session_id).map(|(_, config_dir)| config_dir)
}

fn transcript_location(cwd: &Path, session_id: &str) -> Option<(PathBuf, Option<PathBuf>)> {
    if !valid_session_id(session_id) {
        return None;
    }
    let encoded = encode_project_dir(cwd);
    let file = format!("{session_id}.jsonl");

    // Test override: a single projects dir, treated as the default account.
    if let Ok(projects) = std::env::var("REPOMON_CLAUDE_PROJECTS") {
        let path = PathBuf::from(projects).join(&encoded).join(&file);
        return path.is_file().then_some((path, None));
    }

    let default = default_config_base();
    for base in config_bases() {
        let path = base.join("projects").join(&encoded).join(&file);
        if path.is_file() {
            let config_dir = (base != default).then_some(base);
            return Some((path, config_dir));
        }
    }
    None
}

/// Locate a known session's JSONL file without parsing the whole transcript.
pub fn transcript_path_for_session(cwd: &Path, session_id: &str) -> Option<PathBuf> {
    transcript_location(cwd, session_id).map(|(path, _)| path)
}

/// Looks up a specific session by ID without substituting a more recently active session.
pub fn transcript_for_session(cwd: &Path, session_id: &str) -> Option<TranscriptSummary> {
    let (path, config_dir) = transcript_location(cwd, session_id)?;
    let mut summary = parse_transcript(&path)?;
    summary.config_dir = config_dir;
    Some(summary)
}

fn valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id != "."
        && session_id != ".."
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn canonical(p: &Path) -> PathBuf {
    // Resolving a path on a drive that has stopped answering never returns, and this runs for
    // every lane on every fleet read. A folder that has not answered is taken as it was last
    // resolved, so its transcripts are still found while the machine is busy.
    crate::fs_health::canonical(p).unwrap_or_else(|| p.to_path_buf())
}

/// Whether a user message is Claude Code's injected scaffolding rather than a real prompt - the
/// local-command caveat, a slash-command invocation, or local-command stdout. Such messages must
/// not become the session title/summary.
fn is_synthetic_user_text(t: &str) -> bool {
    let t = t.trim_start();
    t.starts_with("Caveat:")
        || t.starts_with("<local-command-caveat>")
        || t.starts_with("<command-name>")
        || t.starts_with("<command-message>")
        || t.starts_with("<command-args>")
        || t.starts_with("<local-command-stdout>")
}

fn user_text(v: &Value) -> Option<String> {
    let content = v.get("message")?.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = content.as_array() {
        for block in arr {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

fn truncate(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

/// How much of a transcript's tail to read for the chat view - bounds the cost of polling a
/// long session (this file can be many MB).
const TAIL_BYTES: u64 = 512 * 1024;
/// Cap per-item text so payloads stay bounded (full messages, not titles).
const ITEM_TEXT_MAX: usize = 4000;
/// One backwards history page. A partial JSONL line at the front is deferred to the next page.
const TRANSCRIPT_PAGE_BYTES: u64 = 128 * 1024;

fn transcript_items<'a>(
    lines: impl Iterator<Item = &'a str>,
    text_limit: Option<usize>,
) -> Vec<crate::model::TranscriptItem> {
    use crate::model::TranscriptItem;

    let mut items: Vec<TranscriptItem> = Vec::new();
    // Tool calls accumulated since the last message, in first-use order.
    let mut tools: Vec<(String, u32)> = Vec::new();
    let mut tools_at: Option<DateTime<Utc>> = None;

    fn flush_tools(
        items: &mut Vec<crate::model::TranscriptItem>,
        tools: &mut Vec<(String, u32)>,
        at: &mut Option<DateTime<Utc>>,
    ) {
        if tools.is_empty() {
            return;
        }
        let text = tools
            .iter()
            .map(|(name, n)| {
                if *n > 1 {
                    format!("{name} ×{n}")
                } else {
                    name.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" · ");
        items.push(crate::model::TranscriptItem {
            role: "tools".into(),
            text,
            at: at.take(),
            ..Default::default()
        });
        tools.clear();
    }

    for line in lines {
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let at = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc));
        match v.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let Some(arr) = v
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                else {
                    continue;
                };
                // Blocks in order: a text block flushes pending tools first (they happened
                // before it), tool_use blocks accumulate.
                for block in arr {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                let t = t.trim();
                                if !t.is_empty() {
                                    flush_tools(&mut items, &mut tools, &mut tools_at);
                                    items.push(TranscriptItem {
                                        role: "assistant".into(),
                                        text: text_limit
                                            .map(|limit| truncate(t, limit))
                                            .unwrap_or_else(|| t.to_string()),
                                        at,
                                        ..Default::default()
                                    });
                                }
                            }
                        }
                        Some("tool_use") => {
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            match tools.iter_mut().find(|(n, _)| *n == name) {
                                Some((_, n)) => *n += 1,
                                None => tools.push((name, 1)),
                            }
                            tools_at = at;
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                // Real user text only - tool_result carriers return None here.
                if let Some(t) = user_text(&v) {
                    let t = t.trim().to_string();
                    if !t.is_empty() {
                        flush_tools(&mut items, &mut tools, &mut tools_at);
                        items.push(TranscriptItem {
                            role: "user".into(),
                            text: text_limit.map(|limit| truncate(&t, limit)).unwrap_or(t),
                            at,
                            ..Default::default()
                        });
                    }
                }
            }
            _ => {}
        }
    }
    flush_tools(&mut items, &mut tools, &mut tools_at);
    items
}

/// Reads the final conversation items from a transcript tail, preserving message text and
/// aggregating intervening tool calls.
pub fn transcript_tail(path: &Path, max_items: usize) -> Vec<crate::model::TranscriptItem> {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(TAIL_BYTES);
    if start > 0 && f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if f.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if start > 0 {
        lines.next();
    }
    let mut items = transcript_items(lines, Some(ITEM_TEXT_MAX));

    if items.len() > max_items {
        items.drain(..items.len() - max_items);
    }
    items
}

/// One bounded, backwards-readable page of a Claude transcript.
pub struct TranscriptPage {
    pub items: Vec<crate::model::TranscriptItem>,
    pub next_before: Option<u64>,
}

fn transcript_page_with_bytes(path: &Path, before: Option<u64>, page_bytes: u64) -> TranscriptPage {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(mut file) = std::fs::File::open(path) else {
        return TranscriptPage {
            items: Vec::new(),
            next_before: None,
        };
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let end = before.unwrap_or(len).min(len);
    if end == 0 {
        return TranscriptPage {
            items: Vec::new(),
            next_before: None,
        };
    }

    let mut requested = page_bytes.max(1).min(end);
    loop {
        let start = end.saturating_sub(requested);
        let read_start = start.saturating_sub(1);
        if file.seek(SeekFrom::Start(read_start)).is_err() {
            return TranscriptPage {
                items: Vec::new(),
                next_before: None,
            };
        }
        let mut bytes = vec![0; (end - read_start) as usize];
        if file.read_exact(&mut bytes).is_err() {
            return TranscriptPage {
                items: Vec::new(),
                next_before: None,
            };
        }

        let (actual_start, body) = if start == 0 {
            (0, bytes.as_slice())
        } else if bytes.first() == Some(&b'\n') {
            (start, &bytes[1..])
        } else if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            (read_start + newline as u64 + 1, &bytes[newline + 1..])
        } else {
            requested = requested.saturating_mul(2).min(end);
            continue;
        };

        let text = String::from_utf8_lossy(body);
        return TranscriptPage {
            items: transcript_items(text.lines(), None),
            next_before: (actual_start > 0).then_some(actual_start),
        };
    }
}

/// Read the newest page when `before` is `None`, then progressively older pages by passing the
/// returned `next_before`. Pages meet on JSONL line boundaries, so no message is skipped.
pub fn transcript_page(path: &Path, before: Option<u64>) -> TranscriptPage {
    transcript_page_with_bytes(path, before, TRANSCRIPT_PAGE_BYTES)
}

/// Run `f` on `path`'s cached entry, which must exist.
#[cfg(test)]
fn with_entry<R>(path: &Path, f: impl FnOnce(&mut CacheEntry) -> R) -> R {
    let slot = cache().lock().unwrap().get(path).unwrap().clone();
    let mut entry = slot.entry.lock().unwrap_or_else(|e| e.into_inner());
    f(entry.as_mut().unwrap())
}

/// Bytes [`parse_transcript`] has read on this thread so far.
#[cfg(test)]
fn bytes_read() -> u64 {
    BYTES_READ.with(|total| total.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_variant_unsets_config_dir_against_env_leak() {
        // The default profile requires an unset CLAUDE_CONFIG_DIR; setting ~/.claude selects a
        // different profile file.
        let variants = agent_variants();
        let (_, cmd) = variants
            .iter()
            .find(|(n, _)| n == "claude-code")
            .expect("default claude-code variant is always present");
        assert_ne!(
            cmd, "claude",
            "bare `claude` would inherit a leaked CLAUDE_CONFIG_DIR"
        );
        assert!(
            !cmd.contains("CLAUDE_CONFIG_DIR="),
            "default must not PIN a config dir (that reads the ~/.claude stub), got: {cmd}"
        );
        assert!(
            cmd.contains("env -u CLAUDE_CONFIG_DIR"),
            "default must UNSET CLAUDE_CONFIG_DIR so it reads ~/.claude.json, got: {cmd}"
        );
        assert!(cmd.ends_with("claude"), "still launches claude, got: {cmd}");
    }

    #[test]
    fn encodes_cwd_like_claude_code() {
        assert_eq!(
            encode_project_dir(Path::new("/Users/azaleas/Developer/Claude/repomon")),
            "-Users-azaleas-Developer-Claude-repomon"
        );

        assert_eq!(
            encode_project_dir(Path::new("/Users/x/.config/app")),
            "-Users-x--config-app"
        );
        // Windows: the drive colon and backslashes map to dashes (verified against a real
        // Claude Code projects dir: C:\Users\me\Documents\Dev → C--Users-me-Documents-Dev).
        assert_eq!(
            encode_project_dir(Path::new(r"C:\Users\me\Documents\Dev")),
            "C--Users-me-Documents-Dev"
        );
    }

    fn write_transcript(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, lines.join("\n")).unwrap();
        path
    }

    fn write_complete_transcript(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
        let path = write_transcript(dir, name, lines);
        // Incremental summaries commit only newline-terminated records, like the ledger scanner.
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        path
    }

    #[test]
    fn parse_transcript_memoises_by_mtime() {
        let root = tempfile::tempdir().unwrap();
        let line = r#"{"type":"user","cwd":"/code/x","message":{"content":"hello"}}"#;
        let path = write_complete_transcript(root.path(), "sess.jsonl", &[line]);

        let s1 = parse_transcript(&path).expect("parses");

        // Poison the cached summary, then parse again with the file unchanged: a cache hit must
        // return the poisoned value (proving it did not re-read the file). The entry is marked
        // servable because the transcript here was written microseconds ago; a real transcript
        // reaches that state on its own once its stamp settles.
        with_entry(&path, |entry| {
            entry.summary.title = Some("SENTINEL".into());
            entry.servable = true;
        });
        let s2 = parse_transcript(&path).expect("parses");
        assert_eq!(
            s2.title.as_deref(),
            Some("SENTINEL"),
            "should be a cache hit"
        );

        // Staling the stored mtime forces a miss: the real content (not the sentinel) comes back.
        with_entry(&path, |entry| entry.key.0 = SystemTime::UNIX_EPOCH);
        let s3 = parse_transcript(&path).expect("parses");
        assert_ne!(
            s3.title.as_deref(),
            Some("SENTINEL"),
            "stale mtime re-parses"
        );
        assert_eq!(s3.title, s1.title);
    }

    #[test]
    fn cache_hit_still_decays_to_idle() {
        let root = tempfile::tempdir().unwrap();
        // An assistant turn with no tool call → Waiting (needs you); freshly written → not idle.
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#;
        let path = write_complete_transcript(root.path(), "idle.jsonl", &[line]);
        assert_eq!(
            parse_transcript(&path).unwrap().status,
            AgentStatus::Waiting
        );

        // Backdate the cached summary's last_activity past IDLE_AFTER *without* touching the file
        // (so its mtime - our cache key - is unchanged). The next call is a cache hit that must
        // still report Idle: status decays by the clock, not by a file change.
        with_entry(&path, |entry| {
            entry.summary.last_activity = Utc::now() - Duration::minutes(20);
            entry.servable = true;
        });
        assert_eq!(
            parse_transcript(&path).unwrap().status,
            AgentStatus::Idle,
            "a frozen transcript still decays to Idle on a cache hit"
        );
    }

    /// Resuming an incremental parse asserts that the bytes already folded are unchanged. A rewrite
    /// of those bytes followed by an append leaves exactly the `(mtime, len)` a plain append would,
    /// so metadata cannot tell the two apart and the aggregate must be rebuilt from zero.
    #[test]
    fn a_rewritten_prefix_is_not_extended_by_a_later_append() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rewrite.jsonl");
        // Two records of identical byte length, so only their content differs.
        let record = |cwd: &str, text: &str| {
            format!(r#"{{"type":"user","cwd":"{cwd}","message":{{"content":"{text}"}}}}"#) + "\n"
        };
        let first = record("/code/aaa", "hello one");
        let rewritten = record("/code/bbb", "hello two");
        assert_eq!(
            first.len(),
            rewritten.len(),
            "the rewrite must not change the length, or length alone would catch it"
        );

        std::fs::write(&path, &first).unwrap();
        assert_eq!(
            parse_transcript(&path).unwrap().cwd,
            Some(PathBuf::from("/code/aaa"))
        );

        // Rewrite what was already folded, then append, with no read in between. The cached entry
        // is a shorter prefix of a now-longer file, which is exactly what a plain append looks like.
        std::fs::write(&path, rewritten + &record("/code/ccc", "hello two")).unwrap();
        assert_eq!(
            parse_transcript(&path).unwrap().cwd,
            Some(PathBuf::from("/code/bbb")),
            "the rewritten prefix must be re-read, not skipped by resuming from the stale offset"
        );
    }

    /// Length catches appends and truncations, but a rewrite to the same length inside one
    /// timestamp tick moves neither length nor stamp. Until the stamp settles the summary is
    /// checked against the file's edges rather than served, so such a rewrite of a short
    /// transcript, or of either end of a long one, can never be masked.
    #[test]
    fn a_transcript_written_this_instant_is_not_served_from_cache() {
        let root = tempfile::tempdir().unwrap();
        let line = r#"{"type":"user","cwd":"/code/x","message":{"content":"hello"}}"#;
        let path = write_complete_transcript(root.path(), "hot.jsonl", &[line]);

        parse_transcript(&path).expect("parses");
        let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(
            !crate::fs_stamp::is_settled(stamp, SystemTime::now()),
            "a transcript written microseconds ago cannot be settled"
        );
        assert!(
            !with_entry(&path, |entry| entry.servable),
            "an entry built while the stamp is unsettled must never be served"
        );

        // Poisoning the cached summary now changes nothing: the summary is rebuilt from the fold
        // state once the file's edges, which here are the whole file, have been re-read.
        with_entry(&path, |entry| entry.summary.title = Some("SENTINEL".into()));
        let before = bytes_read();
        assert_ne!(
            parse_transcript(&path).expect("parses").title.as_deref(),
            Some("SENTINEL"),
            "an unsettled stamp must force a re-read"
        );
        assert!(
            bytes_read() > before,
            "an unsettled entry is checked against the file, not trusted"
        );

        // And the re-read is what decides: a rewrite to the same length inside the same tick,
        // which moves neither stamp nor length, is seen.
        let stamp = std::fs::metadata(&path).unwrap().modified().unwrap();
        let rewritten = r#"{"type":"user","cwd":"/code/y","message":{"content":"hello"}}"#;
        assert_eq!(rewritten.len(), line.len());
        std::fs::write(&path, format!("{rewritten}\n")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert_eq!(
            parse_transcript(&path).expect("parses").cwd,
            Some(PathBuf::from("/code/y")),
            "a same-length rewrite under an unsettled stamp must not be masked"
        );
    }

    /// A record of about 1 KiB with one tool call, unique per `i` like a real transcript line.
    fn tool_record(i: usize) -> String {
        format!(
            r#"{{"type":"assistant","uuid":"u-{i:08}","cwd":"/code/x","message":{{"content":[{{"type":"tool_use","name":"Bash"}},{{"type":"text","text":"{}"}}]}}}}"#,
            "x".repeat(900)
        ) + "\n"
    }

    fn write_records(path: &Path, range: std::ops::Range<usize>) {
        let body: String = range.map(tool_record).collect();
        std::fs::write(path, body).unwrap();
    }

    fn append_record(path: &Path, i: usize) {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(tool_record(i).as_bytes())
            .unwrap();
    }

    /// Overwrite record `i` in place with one of the same length that carries no tool call, so
    /// every byte offset, the length and both edges of a large file stay exactly as they were.
    fn rewrite_record_in_place(path: &Path, i: usize) {
        use std::io::{Seek, SeekFrom, Write};
        let len = tool_record(0).len();
        let replacement = tool_record(i).replace("tool_use", "tool_usx");
        assert_eq!(replacement.len(), len);
        let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.seek(SeekFrom::Start((i * len) as u64)).unwrap();
        file.write_all(replacement.as_bytes()).unwrap();
    }

    fn set_mtime(path: &Path, to: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(to)
            .unwrap();
    }

    /// The steady state while an agent works: each refresh pays for what was appended plus the two
    /// edge checks, never for the transcript's size, and an unchanged transcript pays less still.
    #[test]
    fn an_append_costs_the_appended_bytes_not_the_size_of_the_transcript() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("big.jsonl");
        write_records(&path, 0..2000);
        let size = std::fs::metadata(&path).unwrap().len();
        let record = tool_record(0).len() as u64;
        assert!(size > 100 * EDGE_BYTES, "the fixture must dwarf the edges");

        let start = bytes_read();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 2000);
        let cold = bytes_read() - start;
        assert!(cold >= size, "the first parse reads everything: {cold}");

        append_record(&path, 2000);
        let start = bytes_read();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 2001);
        let appended = bytes_read() - start;
        assert!(
            appended <= record + 4 * EDGE_BYTES,
            "an append read {appended} bytes of a {size} byte transcript"
        );

        // Unchanged but too freshly written to trust the stamp: the edges are re-read, no more.
        let start = bytes_read();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 2001);
        let unsettled = bytes_read() - start;
        assert!(
            unsettled > 0 && unsettled <= 4 * EDGE_BYTES,
            "an unsettled, unchanged transcript read {unsettled} bytes"
        );

        // Unchanged with a settled stamp: served without touching the file.
        with_entry(&path, |entry| entry.servable = true);
        let start = bytes_read();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 2001);
        assert_eq!(bytes_read() - start, 0);
    }

    /// The carried hash is compared against a single read of the prefix, so the two must agree
    /// however the bytes were fed. If they ever did not, every full proof would fail and force a
    /// rebuild, which is safe but would silently bring the old cost back.
    #[test]
    fn the_carried_hash_matches_one_read_of_the_folded_prefix() {
        use std::hash::Hasher;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("hash.jsonl");
        write_records(&path, 0..300);
        parse_transcript(&path).unwrap();
        append_record(&path, 300);
        parse_transcript(&path).unwrap();
        let (offset, carried) =
            with_entry(&path, |entry| (entry.offset, entry.folded.clone().finish()));
        assert_eq!(offset, std::fs::metadata(&path).unwrap().len());
        let mut file = std::fs::File::open(&path).unwrap();
        assert_eq!(prefix_hash(&mut file, offset), Some(carried));
    }

    #[test]
    fn a_truncated_transcript_is_rebuilt_from_zero() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("truncated.jsonl");
        write_records(&path, 0..40);
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 40);
        // A resume would keep this; only a rebuild restores the real count.
        with_entry(&path, |entry| entry.state.tool_call_count = 1000);

        let keep = (tool_record(0).len() * 25) as u64;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(keep)
            .unwrap();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 25);

        // Truncated and then grown past its old length before anyone looked: longer than what
        // was folded, on the same inode, and still not an extension of it.
        with_entry(&path, |entry| entry.state.tool_call_count = 1000);
        write_records(&path, 500..560);
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 60);
    }

    /// A new file at the same path is never extended, even when it starts with the very bytes
    /// that were folded and so passes every content check.
    #[cfg(unix)]
    #[test]
    fn a_replaced_transcript_is_rebuilt_even_when_it_extends_the_old_bytes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("replaced.jsonl");
        write_records(&path, 0..40);
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 40);
        with_entry(&path, |entry| entry.state.tool_call_count = 1000);

        let replacement = root.path().join("replacement");
        write_records(&replacement, 0..41);
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 41);
    }

    /// The one change the edges cannot see: bytes rewritten in place strictly between them, with
    /// an append afterwards. It is bounded by the periodic full proof rather than caught at once.
    #[test]
    fn a_rewrite_between_the_edges_is_caught_when_the_full_proof_falls_due() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("middle.jsonl");
        write_records(&path, 0..200);
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 200);

        rewrite_record_in_place(&path, 100);
        append_record(&path, 200);
        assert_eq!(
            parse_transcript(&path).unwrap().tool_call_count,
            201,
            "between proofs the rewritten record is still counted as it was first read"
        );

        with_entry(&path, |entry| entry.proof_due = std::time::Instant::now());
        assert_eq!(
            parse_transcript(&path).unwrap().tool_call_count,
            200,
            "the full proof must notice the rewritten record and rebuild"
        );
    }

    /// A stamp that moves without the file growing, or moves backwards (a stepped clock, a
    /// restored file), is not what an append looks like, so the whole prefix is proved first.
    #[test]
    fn a_stamp_unlike_an_append_forces_the_full_proof() {
        let root = tempfile::tempdir().unwrap();
        let hour = std::time::Duration::from_secs(3600);

        // Rewritten in place with no growth: same length, new stamp.
        let touched = root.path().join("touched.jsonl");
        write_records(&touched, 0..200);
        let written = std::fs::metadata(&touched).unwrap().modified().unwrap();
        assert_eq!(parse_transcript(&touched).unwrap().tool_call_count, 200);
        rewrite_record_in_place(&touched, 100);
        set_mtime(&touched, written + std::time::Duration::from_secs(5));
        assert_eq!(parse_transcript(&touched).unwrap().tool_call_count, 199);

        // Rewritten, appended to, and stamped earlier than before: the clock went backwards.
        let backwards = root.path().join("backwards.jsonl");
        write_records(&backwards, 0..200);
        let written = std::fs::metadata(&backwards).unwrap().modified().unwrap();
        assert_eq!(parse_transcript(&backwards).unwrap().tool_call_count, 200);
        rewrite_record_in_place(&backwards, 100);
        append_record(&backwards, 200);
        set_mtime(&backwards, written - hour);
        assert_eq!(parse_transcript(&backwards).unwrap().tool_call_count, 200);
    }

    /// When the clock is stepped back after a write, the stamp sits in the future and never
    /// settles. Such a transcript is never served blind, yet still costs only its edges.
    #[test]
    fn a_stamp_from_the_future_is_rechecked_cheaply_and_never_served_blind() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("future.jsonl");
        write_records(&path, 0..2000);
        set_mtime(
            &path,
            SystemTime::now() + std::time::Duration::from_secs(3600),
        );
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 2000);
        assert!(!with_entry(&path, |entry| entry.servable));

        let start = bytes_read();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 2000);
        let read = bytes_read() - start;
        assert!(read > 0 && read <= 4 * EDGE_BYTES, "read {read} bytes");
        assert!(!with_entry(&path, |entry| entry.servable));
    }

    /// Each transcript has its own lock: one being parsed, however slowly, holds up no other.
    #[test]
    fn a_parse_in_progress_does_not_block_another_transcript() {
        let root = tempfile::tempdir().unwrap();
        let slow = root.path().join("slow.jsonl");
        let other = root.path().join("other.jsonl");
        write_records(&slow, 0..3);
        write_records(&other, 0..5);
        parse_transcript(&slow).unwrap();

        let slot = cache().lock().unwrap().get(&slow).unwrap().clone();
        let held = slot.entry.lock().unwrap();
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(parse_transcript(&other).map(|s| s.tool_call_count));
        });
        assert_eq!(
            result.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(Some(5)),
            "a second transcript waited on the first one's lock"
        );
        drop(held);
    }

    /// A panic while one transcript's lock is held must not make that transcript unreadable for
    /// the rest of the process.
    #[test]
    fn a_transcript_survives_a_panic_under_its_lock() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("poisoned.jsonl");
        write_records(&path, 0..4);
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 4);

        let slot = cache().lock().unwrap().get(&path).unwrap().clone();
        let poisoner = slot.clone();
        let _ = std::thread::spawn(move || {
            let _held = poisoner.entry.lock().unwrap();
            panic!("poison the transcript cell");
        })
        .join();
        assert!(slot.entry.is_poisoned());

        append_record(&path, 4);
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 5);
        assert_eq!(with_entry(&path, |entry| entry.state.tool_call_count), 5);
    }

    #[cfg(unix)]
    fn dirs_listed() -> u64 {
        DIRS_LISTED.with(|total| total.get())
    }

    /// Backdate a directory's stamp so it reads as settled, as any long-lived one does.
    #[cfg(unix)]
    fn settle(dir: &Path) {
        std::fs::File::open(dir)
            .unwrap()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
    }

    /// A projects root with `count` settled project directories, none recording `/code/absent`.
    #[cfg(unix)]
    fn projects_root(count: usize) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for i in 0..count {
            let dir = root.path().join(format!("project-{i}"));
            let line =
                format!(r#"{{"type":"user","cwd":"/code/other-{i}","message":{{"content":"x"}}}}"#);
            write_complete_transcript(&dir, "sess.jsonl", &[&line]);
            settle(&dir);
        }
        settle(root.path());
        root
    }

    #[cfg(unix)]
    fn with_index<R>(root: &Path, f: impl FnOnce(&mut CwdIndex) -> R) -> R {
        f(&mut cwd_index(root).lock().unwrap())
    }

    /// The steady state for a lane with no Claude session: after the first lookup has indexed
    /// the root, further lookups list no directory at all, however many projects there are.
    #[cfg(unix)]
    #[test]
    fn a_lane_with_no_session_stops_walking_every_project_directory() {
        let root = projects_root(40);
        let absent = Path::new("/code/absent");

        let start = dirs_listed();
        assert!(summary_for_root(root.path(), absent).is_none());
        // The root, and each project once.
        assert_eq!(dirs_listed() - start, 41);

        let start = dirs_listed();
        for _ in 0..10 {
            assert!(summary_for_root(root.path(), absent).is_none());
        }
        assert_eq!(
            dirs_listed() - start,
            0,
            "the index answers from one stat of the root"
        );
    }

    /// Indexing a root must not cost the size of the transcripts under it: the working directory
    /// is on the first records, so a long transcript is read at its head only.
    #[cfg(unix)]
    #[test]
    fn indexing_reads_only_the_head_of_each_transcript() {
        let root = tempfile::tempdir().unwrap();
        let line = format!(
            r#"{{"type":"user","cwd":"/code/long","message":{{"content":"{}"}}}}"#,
            "x".repeat(4000)
        );
        let lines = vec![line.as_str(); 2000];
        for i in 0..3 {
            let dir = root.path().join(format!("project-{i}"));
            write_complete_transcript(&dir, "sess.jsonl", &lines);
            settle(&dir);
        }
        settle(root.path());

        let start = bytes_read();
        assert!(summary_for_root(root.path(), Path::new("/code/absent")).is_none());
        assert!(
            bytes_read() - start <= 3 * CWD_HEAD_BYTES,
            "read {} bytes to index three 8 MB transcripts",
            bytes_read() - start
        );
    }

    /// A transcript whose head names no working directory is still resolved, by folding it whole.
    #[cfg(unix)]
    #[test]
    fn a_cwd_past_the_head_of_a_transcript_is_still_found() {
        let root = tempfile::tempdir().unwrap();
        let filler = format!(r#"{{"type":"summary","summary":"{}"}}"#, "y".repeat(4000));
        let mut lines = vec![filler.as_str(); 400];
        lines.push(r#"{"type":"user","cwd":"/code/late","message":{"content":"x"}}"#);
        let dir = root.path().join("project");
        write_complete_transcript(&dir, "sess.jsonl", &lines);
        settle(&dir);
        settle(root.path());

        assert!(summary_for_root(root.path(), Path::new("/code/late")).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_new_project_directory_is_noticed_on_the_very_next_lookup() {
        let root = projects_root(5);
        let cwd = Path::new("/code/new-project");
        assert!(summary_for_root(root.path(), cwd).is_none());

        write_complete_transcript(
            &root.path().join("named-unlike-the-encoding"),
            "sess.jsonl",
            &[r#"{"type":"user","cwd":"/code/new-project","message":{"content":"x"}}"#],
        );
        assert!(
            summary_for_root(root.path(), cwd).is_some(),
            "creating a project directory moves the root's stamp, which every lookup checks"
        );
    }

    /// A root whose stamp went backwards (a stepped clock) is as changed as one that went forwards.
    #[cfg(unix)]
    #[test]
    fn a_root_stamp_that_moves_backwards_still_invalidates_the_index() {
        let root = projects_root(5);
        let cwd = Path::new("/code/back-in-time");
        assert!(summary_for_root(root.path(), cwd).is_none());

        let dir = root.path().join("named-unlike-the-encoding");
        write_complete_transcript(
            &dir,
            "sess.jsonl",
            &[r#"{"type":"user","cwd":"/code/back-in-time","message":{"content":"x"}}"#],
        );
        std::fs::File::open(root.path())
            .unwrap()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(86_400))
            .unwrap();
        assert!(summary_for_root(root.path(), cwd).is_some());
    }

    /// A stamp from the future never settles, so such a root is listed on every lookup rather
    /// than trusted. It is slower, never stale.
    #[cfg(unix)]
    #[test]
    fn a_root_stamped_in_the_future_is_listed_on_every_lookup() {
        let root = projects_root(3);
        std::fs::File::open(root.path())
            .unwrap()
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
        let absent = Path::new("/code/absent");
        assert!(summary_for_root(root.path(), absent).is_none());
        let start = dirs_listed();
        assert!(summary_for_root(root.path(), absent).is_none());
        assert_eq!(
            dirs_listed() - start,
            1,
            "the root, but no settled project directory"
        );
    }

    /// A transcript created inside a directory the index already knows moves that directory's
    /// stamp but not the root's, so it is found at the next sweep rather than at once.
    #[cfg(unix)]
    #[test]
    fn a_transcript_in_a_known_directory_is_noticed_at_the_next_sweep() {
        let root = projects_root(5);
        let cwd = Path::new("/code/shared-directory");
        assert!(summary_for_root(root.path(), cwd).is_none());

        write_complete_transcript(
            &root.path().join("project-3"),
            "newer.jsonl",
            &[r#"{"type":"user","cwd":"/code/shared-directory","message":{"content":"x"}}"#],
        );
        // Creating the file must not move the root, or this would test the wrong rule.
        assert!(with_index(root.path(), |index| {
            index.root_stamp.map(|(stamp, _)| stamp)
                == std::fs::metadata(root.path()).unwrap().modified().ok()
        }));
        assert!(
            summary_for_root(root.path(), cwd).is_none(),
            "between sweeps the index is not consulted again"
        );
        with_index(root.path(), |index| index.swept_at = None);
        assert!(summary_for_root(root.path(), cwd).is_some());
    }

    /// A session whose first lines carry no cwd is indexed as pending and rechecked by its own
    /// stamp, since the line that names the cwd moves the file and nothing above it.
    #[cfg(unix)]
    #[test]
    fn a_session_is_found_once_its_transcript_first_records_a_cwd() {
        use std::io::Write;
        let root = projects_root(3);
        let cwd = Path::new("/code/late-cwd");
        let dir = root.path().join("named-unlike-the-encoding");
        let path = write_complete_transcript(
            &dir,
            "sess.jsonl",
            &[r#"{"type":"summary","summary":"resumed"}"#],
        );
        settle(&dir);
        settle(root.path());
        assert!(summary_for_root(root.path(), cwd).is_none());
        assert!(with_index(root.path(), |index| index.dirs[&dir]
            .pending
            .is_some()));

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(
                b"{\"type\":\"user\",\"cwd\":\"/code/late-cwd\",\"message\":{\"content\":\"x\"}}\n",
            )
            .unwrap();
        with_index(root.path(), |index| index.swept_at = None);
        assert!(summary_for_root(root.path(), cwd).is_some());
    }

    /// The one change no stamp reveals: in a directory two working directories share, the older
    /// transcript is appended to and becomes the newest. The periodic rebuild bounds it.
    #[cfg(unix)]
    #[test]
    fn a_resumed_older_transcript_is_found_at_the_rebuild() {
        use std::io::Write;
        let root = projects_root(2);
        let dir = root.path().join("shared");
        let older = write_complete_transcript(
            &dir,
            "older.jsonl",
            &[r#"{"type":"user","cwd":"/code/first","message":{"content":"x"}}"#],
        );
        set_mtime(
            &older,
            SystemTime::now() - std::time::Duration::from_secs(600),
        );
        write_complete_transcript(
            &dir,
            "newer.jsonl",
            &[r#"{"type":"user","cwd":"/code/second","message":{"content":"x"}}"#],
        );
        settle(&dir);
        settle(root.path());
        let first = Path::new("/code/first");
        assert!(summary_for_root(root.path(), first).is_none());

        std::fs::OpenOptions::new()
            .append(true)
            .open(&older)
            .unwrap()
            .write_all(b"{\"type\":\"user\",\"message\":{\"content\":\"again\"}}\n")
            .unwrap();
        set_mtime(
            &older,
            SystemTime::now() + std::time::Duration::from_secs(5),
        );
        with_index(root.path(), |index| index.swept_at = None);
        assert!(
            summary_for_root(root.path(), first).is_none(),
            "a sweep sees no stamp move, so this waits for the rebuild"
        );
        with_index(root.path(), |index| index.rebuilt_at = None);
        assert!(summary_for_root(root.path(), first).is_some());
    }

    /// The index says where to look, never what is there: a matched session's transcript is
    /// read on every lookup, so its status is as fresh as it was before the index existed.
    #[cfg(unix)]
    #[test]
    fn a_matched_session_is_read_afresh_on_every_lookup() {
        use std::io::Write;
        let root = projects_root(20);
        let cwd = Path::new("/code/drifted");
        let dir = root.path().join("named-unlike-the-encoding");
        let path = write_complete_transcript(
            &dir,
            "sess.jsonl",
            &[r#"{"type":"user","cwd":"/code/drifted","message":{"content":"go"}}"#],
        );
        settle(&dir);
        settle(root.path());
        assert_eq!(
            summary_for_root(root.path(), cwd).unwrap().status,
            AgentStatus::Running
        );

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(
                b"{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n",
            )
            .unwrap();
        let start = dirs_listed();
        assert_eq!(
            summary_for_root(root.path(), cwd).unwrap().status,
            AgentStatus::Waiting,
            "the new record must show at once, with no sweep in between"
        );
        assert_eq!(
            dirs_listed() - start,
            1,
            "the one matched directory, not the root and all twenty-one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_removed_project_directory_or_root_leaves_nothing_behind() {
        let root = projects_root(3);
        let cwd = Path::new("/code/other-1");
        assert!(summary_for_root(root.path(), cwd).is_some());

        std::fs::remove_dir_all(root.path().join("project-1")).unwrap();
        assert!(summary_for_root(root.path(), cwd).is_none());

        let gone = root.path().to_path_buf();
        drop(root);
        assert!(summary_for_root(&gone, Path::new("/code/other-0")).is_none());
        assert!(with_index(&gone, |index| index.dirs.is_empty()));
    }

    #[test]
    fn synthetic_user_text_detected() {
        assert!(is_synthetic_user_text(
            "Caveat: The messages below were generated while running local commands"
        ));
        assert!(is_synthetic_user_text("<local-command-caveat>Caveat: …"));
        assert!(is_synthetic_user_text("<command-name>/foo</command-name>"));
        assert!(is_synthetic_user_text("  <local-command-stdout>out"));
        assert!(!is_synthetic_user_text("Refactor the parser to stream"));
    }

    #[test]
    fn title_skips_local_command_scaffolding() {
        // The first user message is Claude Code's injected caveat; the title must be the next,
        // real prompt - not "<local-command-caveat>Caveat: …".
        let root = tempfile::tempdir().unwrap();
        let caveat = r#"{"type":"user","message":{"content":"<local-command-caveat>Caveat: generated while running local commands"}}"#;
        let real = r#"{"type":"user","message":{"content":"Refactor the parser to stream"}}"#;
        let path = write_complete_transcript(root.path(), "caveat.jsonl", &[caveat, real]);
        assert_eq!(
            parse_transcript(&path).unwrap().title.as_deref(),
            Some("Refactor the parser to stream")
        );
    }

    /// The index covers every folder Claude was ever run in. Looking up a lane must not read the
    /// unrelated ones: on a Mac that is `~/Downloads` and its permission prompt, or a drive that
    /// is not answering. A folder that is the lane under another spelling is still found.
    #[cfg(unix)]
    #[test]
    fn a_lookup_resolves_only_folders_that_could_be_the_lane() {
        let root = tempfile::tempdir().unwrap();
        let places = tempfile::tempdir().unwrap();
        let real = places.path().join("real");
        std::fs::create_dir_all(real.join("repo")).unwrap();
        std::os::unix::fs::symlink(&real, places.path().join("link")).unwrap();
        let other = places.path().join("elsewhere");
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&other, places.path().join("Downloads")).unwrap();

        let by_link = places.path().join("link/repo");
        let downloads = places.path().join("Downloads");
        let record = |dir: &str, cwd: &Path| {
            let line = format!(
                r#"{{"type":"user","cwd":"{}","message":{{"content":"hi"}}}}"#,
                cwd.display()
            );
            write_complete_transcript(&root.path().join(dir), "s.jsonl", &[&line]);
        };
        record("lossy-a", &by_link);
        record("lossy-b", &downloads);

        let lane = real.join("repo").canonicalize().unwrap();
        let found = rescan_by_cwd(root.path(), &lane).expect("the lane's session is found");
        assert_eq!(found.cwd.as_deref(), Some(by_link.as_path()));

        let index = cwd_index(root.path());
        let index = index.lock().unwrap();
        let unrelated = &index.dirs[&root.path().join("lossy-b")];
        assert_eq!(
            unrelated.cwd.as_deref(),
            Some(downloads.as_path()),
            "an unrelated folder is kept as written, not resolved"
        );
        assert!(unrelated.resolved.is_none(), "and a lookup leaves it alone");
    }

    #[test]
    fn summaries_for_lists_every_recent_session() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/code/multi");
        let dir = root.path().join(encode_project_dir(cwd));
        let line = r#"{"type":"user","cwd":"/code/multi","message":{"content":"hi"}}"#;
        for id in ["aaaa1111", "bbbb2222", "cccc3333"] {
            write_complete_transcript(&dir, &format!("{id}.jsonl"), &[line]);
        }

        // SAFETY: single-threaded test; nothing else reads the environment here.
        unsafe { std::env::set_var("REPOMON_CLAUDE_PROJECTS", root.path()) };
        let all = summaries_for(cwd, Duration::hours(6), 8);
        let capped = summaries_for(cwd, Duration::hours(6), 2);
        let single = summary_for(cwd);
        // SAFETY: single-threaded test; nothing else reads the environment here.
        unsafe { std::env::remove_var("REPOMON_CLAUDE_PROJECTS") };

        // Each concurrent session surfaces as its own entry, keyed by session id.
        assert_eq!(all.len(), 3, "all three sessions surface");
        let ids: std::collections::HashSet<String> =
            all.iter().filter_map(|s| s.session_id.clone()).collect();
        assert!(ids.contains("aaaa1111"));
        assert!(ids.contains("bbbb2222"));
        assert!(ids.contains("cccc3333"));
        // The cap is honored, and the single-session helper still works.
        assert_eq!(capped.len(), 2);
        assert!(single.is_some());
    }

    #[test]
    fn transcript_for_session_finds_its_file_regardless_of_recency() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/code/pinned");
        let dir = root.path().join(encode_project_dir(cwd));
        let line = r#"{"type":"user","cwd":"/code/pinned","message":{"content":"hi"}}"#;
        // Write the "pinned" session first (older mtime), then an unrelated one that touches its
        // transcript later (newer mtime) - the scenario that misattributes under a
        // newest-transcript heuristic but must not under a direct id lookup.
        write_complete_transcript(&dir, "pinned-session-id.jsonl", &[line]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_complete_transcript(&dir, "unrelated-newer.jsonl", &[line]);

        // SAFETY: single-threaded test; nothing else reads the environment here.
        unsafe { std::env::set_var("REPOMON_CLAUDE_PROJECTS", root.path()) };
        let found = transcript_for_session(cwd, "pinned-session-id");
        let missing = transcript_for_session(cwd, "no-such-session");
        // SAFETY: single-threaded test; nothing else reads the environment here.
        unsafe { std::env::remove_var("REPOMON_CLAUDE_PROJECTS") };

        let found = found.expect("the pinned session's transcript is found by id");
        assert_eq!(found.session_id.as_deref(), Some("pinned-session-id"));
        assert!(
            missing.is_none(),
            "an id with no matching file must not fall back to some other transcript"
        );
    }

    #[test]
    fn transcript_session_lookup_rejects_path_components() {
        let cwd = Path::new("/code/pinned");
        for invalid in ["", ".", "..", "../secret", r"..\secret", "/tmp/secret"] {
            assert!(transcript_for_session(cwd, invalid).is_none());
            assert!(config_base_for_session(cwd, invalid).is_none());
        }
    }

    #[test]
    fn waiting_when_last_entry_is_assistant_text() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = "/code/proj";
        let lines = [
            r#"{"type":"user","cwd":"/code/proj","message":{"content":"add tests"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done — want me to also..."}]}}"#,
        ];
        let path = write_complete_transcript(dir.path(), "s.jsonl", &lines);
        let s = parse_transcript(&path).unwrap();
        assert_eq!(s.tool_call_count, 1);
        assert_eq!(s.status, AgentStatus::Waiting);
        assert!(s.status.needs_you());
        assert_eq!(s.cwd.as_deref(), Some(Path::new(cwd)));
        assert_eq!(s.title.as_deref(), Some("add tests"));
        // The "why" behind a needs-you alert: the agent's final message text.
        assert_eq!(s.last_message.as_deref(), Some("Done — want me to also..."));
    }

    #[test]
    fn stale_message_decays_to_idle_despite_fresh_mtime() {
        // Metadata rewrites must not make an old message look freshly active.
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            r#"{"type":"user","timestamp":"2020-01-01T00:00:00Z","message":{"content":"go"}}"#,
            r#"{"type":"assistant","timestamp":"2020-01-01T00:00:05Z","message":{"content":[{"type":"text","text":"Done — need you."}]}}"#,
        ];
        // write_transcript creates the file now, so its mtime is fresh (the "metadata touch").
        let path = write_complete_transcript(dir.path(), "s.jsonl", &lines);
        let s = parse_transcript(&path).unwrap();
        assert_eq!(
            s.status,
            AgentStatus::Idle,
            "an old last message with a freshly-touched mtime must read Idle, not Waiting"
        );
    }

    #[test]
    fn transcript_tail_builds_chat_items() {
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            r#"{"type":"user","timestamp":"2026-06-12T10:00:00Z","message":{"content":"add tests"}}"#,
            // Text before tools within one entry keeps its position.
            r#"{"type":"assistant","timestamp":"2026-06-12T10:00:05Z","message":{"content":[{"type":"text","text":"On it."},{"type":"tool_use","name":"Bash"}]}}"#,
            // Tool-result carrier - not a user message.
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-06-12T10:00:10Z","message":{"content":[{"type":"tool_use","name":"Bash"},{"type":"tool_use","name":"Edit"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-06-12T10:01:00Z","message":{"content":[{"type":"text","text":"Done — tests pass."}]}}"#,
        ];
        let path = write_transcript(dir.path(), "s.jsonl", &lines);
        let items = transcript_tail(&path, 50);
        let view: Vec<(&str, &str)> = items
            .iter()
            .map(|i| (i.role.as_str(), i.text.as_str()))
            .collect();
        assert_eq!(
            view,
            vec![
                ("user", "add tests"),
                ("assistant", "On it."),
                ("tools", "Bash ×2 · Edit"),
                ("assistant", "Done — tests pass."),
            ]
        );
        assert!(items[0].at.is_some());
        assert!(
            items[2].at.is_some(),
            "tools item carries the last tool's timestamp"
        );

        let last_two = transcript_tail(&path, 2);
        assert_eq!(last_two.len(), 2);
        assert_eq!(last_two[1].text, "Done — tests pass.");

        assert!(transcript_tail(&dir.path().join("nope.jsonl"), 10).is_empty());
    }

    #[test]
    fn transcript_pages_walk_to_the_first_message_without_truncating() {
        let dir = tempfile::tempdir().unwrap();
        let long = "x".repeat(5000);
        let lines = [
            r#"{"type":"user","message":{"content":"first"}}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"second"}]}}"#
                .to_string(),
            r#"{"type":"user","message":{"content":"third"}}"#.to_string(),
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{long}"}}]}}}}"#
            ),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let path = write_transcript(dir.path(), "paged.jsonl", &refs);

        let mut before = None;
        let mut collected = Vec::new();
        loop {
            let page = transcript_page_with_bytes(&path, before, 96);
            let mut items = page.items;
            items.append(&mut collected);
            collected = items;
            match page.next_before {
                Some(next) => {
                    if let Some(previous) = before {
                        assert!(next < previous, "the history cursor always moves backwards");
                    }
                    before = Some(next);
                }
                None => break,
            }
        }

        assert_eq!(collected.len(), 4);
        assert_eq!(collected[0].text, "first");
        assert_eq!(collected[1].text, "second");
        assert_eq!(collected[2].text, "third");
        assert_eq!(collected[3].text, long);
    }

    #[test]
    fn transcript_page_keeps_a_line_when_the_window_starts_at_its_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            r#"{"type":"user","message":{"content":"first"}}"#,
            r#"{"type":"user","message":{"content":"second"}}"#,
            r#"{"type":"user","message":{"content":"third"}}"#,
        ];
        let path = write_transcript(dir.path(), "boundary.jsonl", &lines);
        let boundary = (lines[0].len() + 1) as u64;
        let page = transcript_page_with_bytes(
            &path,
            None,
            std::fs::metadata(&path).unwrap().len() - boundary,
        );

        assert_eq!(
            page.items
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            ["second", "third"]
        );
        assert_eq!(page.next_before, Some(boundary));
    }

    #[test]
    fn last_message_is_truncated_and_survives_tool_turns() {
        let dir = tempfile::tempdir().unwrap();
        let long = "x".repeat(300);
        let lines = [
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{long}"}}]}}}}"#
            ),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#
                .to_string(),
        ];
        let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
        let path = write_complete_transcript(dir.path(), "s.jsonl", &refs);
        let s = parse_transcript(&path).unwrap();
        let msg = s.last_message.unwrap();
        assert_eq!(msg.chars().count(), 201);
        assert!(msg.starts_with("xxx") && msg.ends_with('…'));
    }

    #[test]
    fn running_when_mid_tool_loop() {
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            r#"{"type":"user","cwd":"/code/proj","message":{"content":"go"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
        ];
        let path = write_complete_transcript(dir.path(), "s.jsonl", &lines);
        let s = parse_transcript(&path).unwrap();
        assert_eq!(s.status, AgentStatus::Running);
        assert!(!s.status.needs_you());
    }

    #[test]
    fn ended_turn_survives_the_idle_decay() {
        // The stall detector must distinguish "Idle because the turn ended long ago" (fine)
        // from "Idle because it froze mid-work" (stale) - `status` alone can't, since both
        // decay to Idle after IDLE_AFTER. `ended_turn` carries the fact through the decay.
        let dir = tempfile::tempdir().unwrap();

        // Old turn that ENDED (assistant text, no tool): Idle + ended_turn.
        let ended = [
            r#"{"type":"user","timestamp":"2020-01-01T00:00:00Z","message":{"content":"go"}}"#,
            r#"{"type":"assistant","timestamp":"2020-01-01T00:00:05Z","message":{"content":[{"type":"text","text":"All done."}]}}"#,
        ];
        let s =
            parse_transcript(&write_complete_transcript(dir.path(), "a.jsonl", &ended)).unwrap();
        assert_eq!(s.status, AgentStatus::Idle);
        assert!(s.ended_turn, "a finished turn must survive the Idle decay");

        // Old transcript frozen MID-TOOL-CALL: Idle + NOT ended_turn (the stale shape).
        let frozen = [
            r#"{"type":"user","timestamp":"2020-01-01T00:00:00Z","message":{"content":"go"}}"#,
            r#"{"type":"assistant","timestamp":"2020-01-01T00:00:05Z","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
        ];
        let s =
            parse_transcript(&write_complete_transcript(dir.path(), "b.jsonl", &frozen)).unwrap();
        assert_eq!(s.status, AgentStatus::Idle);
        assert!(!s.ended_turn, "frozen mid-tool is not a finished turn");

        let fresh = [
            r#"{"type":"user","message":{"content":"go"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}}"#,
        ];
        let s =
            parse_transcript(&write_complete_transcript(dir.path(), "c.jsonl", &fresh)).unwrap();
        assert_eq!(s.status, AgentStatus::Waiting);
        assert!(s.ended_turn);
    }

    #[test]
    fn summary_for_root_finds_encoded_dir() {
        let root = tempfile::tempdir().unwrap();
        let cwd = Path::new("/code/pos-saas");
        let enc = root.path().join(encode_project_dir(cwd));
        write_complete_transcript(
            &enc,
            "sess.jsonl",
            &[r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#],
        );
        let s = summary_for_root(root.path(), cwd).unwrap();
        assert_eq!(s.status, AgentStatus::Waiting);
    }

    #[test]
    fn summary_for_root_falls_back_to_cwd_match() {
        let root = tempfile::tempdir().unwrap();
        // A dir name that does NOT match our encoding, but whose transcript records the cwd.
        write_complete_transcript(
            &root.path().join("weird-legacy-name"),
            "sess.jsonl",
            &[r#"{"type":"user","cwd":"/code/montage","message":{"content":"x"}}"#],
        );
        let s = summary_for_root(root.path(), Path::new("/code/montage"));
        assert!(
            s.is_some(),
            "should match by recorded cwd when the dir name differs"
        );
    }
}

#[cfg(test)]
mod incremental_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn append_resumes_after_complete_prefix_and_defers_partial_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let first = "{\"type\":\"assistant\",\"timestamp\":\"2026-09-01T00:00:00Z\",\"message\":{\"content\":[{\"type\":\"tool_use\"}]}}\n";
        std::fs::write(&path, first).unwrap();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 1);
        // Poison the aggregate rather than modifying the file: a full reread would restore 1.
        with_entry(&path, |entry| entry.state.tool_call_count = 100);
        let partial =
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\"}]}}";
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(partial.as_bytes()).unwrap();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 100);
        assert_eq!(with_entry(&path, |entry| entry.offset), first.len() as u64);
        file.write_all(b"\n").unwrap();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 101);
        assert_eq!(
            transcript_activity(&path).unwrap().to_rfc3339(),
            "2026-09-01T00:00:00+00:00"
        );
        std::fs::write(&path, first).unwrap();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 1);
        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, format!("{first}{first}")).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(parse_transcript(&path).unwrap().tool_call_count, 2);
    }
}
