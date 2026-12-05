//! Detect live pane dialogs and work indicators that transcripts cannot represent, while excluding
//! answered prompts left in scrollback.

use serde::{Deserialize, Serialize};

use super::limit::parse_option_line;
use super::text::strip_ansi;

/// How far above the option menu the question line may sit.
const QUESTION_REACH: usize = 5;
/// How far above the question to look for the dialog's top border (the `╭` line).
const HEADER_REACH: usize = 20;
/// How far below the option menu the confirmation footer ("Enter to confirm · Esc to cancel")
/// may sit - used only as corroborating evidence for the folder-trust dialog, which (unlike
/// every other dialog this module recognizes) can appear with no question line in view at all.
const FOOTER_REACH: usize = 3;

/// Summarize a live interactive prompt, excluding ordinary lists and quota menus handled by the
/// rate-limit detector.
pub fn detect_pending_prompt(pane: &str) -> Option<String> {
    detect_dialog(pane).map(|d| d.summary())
}

/// How many content lines of the dialog's body (the command being approved, the edit summary)
/// [`detect_dialog`] keeps - enough for a peek popup, small enough to ride in `lane.list`.
const BODY_MAX_LINES: usize = 8;
/// Maximum number of non-empty context lines collected above a question.
const CONTEXT_MAX_LINES: usize = 12;

/// A fully parsed interactive dialog: what the agent is asking and the choices it offers.
/// [`detect_dialog`] extracts it from pane text; [`detect_pending_prompt`] remains the
/// compact one-line view for callers that only need the "why".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct PendingDialog {
    /// The dialog's box header naming the tool ("Bash command", "Edit file"); `None` for
    /// boxless dialogs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The question line ("Do you want to proceed?"). For the folder-trust dialog whose
    /// question can scroll out of the capture window, the synthetic "Do you trust this
    /// folder?" stands in.
    pub question: String,
    /// Content lines between the header and the question, capped at [`BODY_MAX_LINES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<String>,
    /// The selectable options, in screen order.
    pub options: Vec<DialogOption>,
    /// Index into `options` of the row the selection cursor sits on, if visible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<usize>,
    /// Context lines above the question (for boxless or boxed dialogs), capped at [`CONTEXT_MAX_LINES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<String>,
    /// A stable short hash of what the dialog asks (see [`PendingDialog::compute_fingerprint`]):
    /// 32 lowercase hex characters. A client sends it back as `expect_fingerprint` so the daemon
    /// answers only the dialog the user actually saw. Empty only for a dialog built by hand and
    /// never sealed; [`detect_dialog`] always fills it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fingerprint: String,
}

/// One selectable dialog row: its printed number (if any) and its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct DialogOption {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u32>,
    /// The choice's own label, short enough to read at a glance ("Leave it").
    pub text: String,
    /// The explanation a structured question prints beside its label, absent when the prompt
    /// offers none. Never an empty string: a choice either has an explanation or it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub description: Option<String>,
}

/// A structured menu prints a choice as a short label, a run of spaces holding the column, then
/// the explanation. One space never separates them, so ordinary prose stays a single label.
const LABEL_GAP: usize = 2;

impl DialogOption {
    /// Split a menu row into its label and explanation on the column gap between them.
    fn parse(number: Option<u32>, text: &str) -> Self {
        let text = text.trim();
        let mut run = 0usize;
        for (at, c) in text.char_indices() {
            if c == ' ' {
                run += 1;
                continue;
            }
            if run >= LABEL_GAP {
                let label = text[..at - run].trim();
                let rest = text[at..].trim();
                if !label.is_empty() && !rest.is_empty() {
                    return DialogOption {
                        number,
                        text: label.to_string(),
                        description: Some(rest.to_string()),
                    };
                }
            }
            run = 0;
        }
        DialogOption {
            number,
            text: text.to_string(),
            description: None,
        }
    }

    /// A wrapped row resumes at column zero; it continues whichever part was last being written.
    fn continue_wrapped(&mut self, rest: &str) {
        let target = self.description.as_mut().unwrap_or(&mut self.text);
        target.push(' ');
        target.push_str(rest);
    }
}

impl PendingDialog {
    /// The compact one-line summary - exactly what [`detect_pending_prompt`] returns.
    pub fn summary(&self) -> String {
        let s = match &self.title {
            Some(t) => format!("{t}: {}", self.question),
            None => self.question.clone(),
        };
        truncate(&s, 120)
    }
    /// Classify this dialog as a routine permission ask or a real decision.
    pub fn class(&self) -> PromptClass {
        classify_prompt(&self.summary())
    }

    /// Hash the dialog's classified content: title, question, body, options and context. The
    /// cursor position is left out on purpose, because moving the selection does not change what
    /// is being asked. SHA-256 truncated to 128 bits, so an agent that controls part of the text
    /// cannot cheaply make two different dialogs share a fingerprint. Every field is length
    /// prefixed, so moving text from one field to another changes the hash.
    pub fn compute_fingerprint(&self) -> String {
        use sha2::{Digest, Sha256};
        fn put(h: &mut Sha256, tag: u8, s: &str) {
            h.update([tag]);
            h.update((s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        let mut h = Sha256::new();
        h.update(b"repomon-dialog-v1");
        match &self.title {
            Some(t) => put(&mut h, b'T', t),
            None => h.update([b'N']),
        }
        put(&mut h, b'Q', &self.question);
        h.update((self.body.len() as u64).to_le_bytes());
        for line in &self.body {
            put(&mut h, b'B', line);
        }
        h.update((self.options.len() as u64).to_le_bytes());
        for o in &self.options {
            match o.number {
                Some(n) => {
                    h.update([b'#']);
                    h.update(n.to_le_bytes());
                }
                None => h.update([b'-']),
            }
            put(&mut h, b'O', &o.text);
            match &o.description {
                Some(d) => put(&mut h, b'D', d),
                None => h.update([b'n']),
            }
        }
        h.update((self.context.len() as u64).to_le_bytes());
        for line in &self.context {
            put(&mut h, b'C', line);
        }
        h.finalize()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Fill [`PendingDialog::fingerprint`] from the current content.
    pub fn sealed(mut self) -> Self {
        self.fingerprint = self.compute_fingerprint();
        self
    }
}

/// Parse dialog content, options, and cursor position using boxed-menu and footer-anchored boxless
/// recognizers.
pub fn detect_dialog(pane: &str) -> Option<PendingDialog> {
    let stripped: Vec<String> = pane.lines().map(strip_ansi).collect();
    let cleaned: Vec<String> = stripped.iter().map(|l| content(l).to_string()).collect();
    detect_boxed_dialog(&stripped, &cleaned)
        .or_else(|| detect_antigravity_dialog(&stripped, &cleaned))
        .map(PendingDialog::sealed)
}

/// The box-drawing recognizer: a contiguous run of option rows under a question, as Claude Code
/// and its lookalikes draw it.
fn detect_boxed_dialog(stripped: &[String], cleaned: &[String]) -> Option<PendingDialog> {
    // Claude draws dialogs inside a box; ANSI and the `│` borders are already stripped, so
    // option/question lines parse the same whether boxed or bare.
    let options: Vec<Option<(bool, Option<u32>, String)>> =
        cleaned.iter().map(|l| parse_option_line(l)).collect();

    // The active dialog is the last thing on screen - find the bottom-most option block that
    // really looks like a selection menu: ≥2 numbered rows plus a visible `U+276F` cursor.
    let mut end = options.len();
    while end > 0 {
        let block_end = options[..end].iter().rposition(|p| p.is_some())?;
        let mut start = block_end;
        while start > 0 && options[start - 1].is_some() {
            start -= 1;
        }
        let block: Vec<&(bool, Option<u32>, String)> =
            options[start..=block_end].iter().flatten().collect();
        let numbered = block.iter().filter(|(_, n, _)| n.is_some()).count();
        let has_cursor = block.iter().any(|(c, _, _)| *c);
        if numbered >= 2 && has_cursor {
            // If there is subsequent content below this option block (e.g. the dialog was answered
            // and the agent proceeded or finished), this dialog is dead scrollback, not an active prompt.
            if has_trailing_content(cleaned, block_end) {
                return None;
            }

            // The usage-limit menu is handled by the auto-continue watcher, not as a prompt.
            if block
                .iter()
                .any(|(_, _, t)| is_limit_option(&t.to_lowercase()))
            {
                return None;
            }
            let opts: Vec<DialogOption> = block
                .iter()
                .map(|(_, n, t)| DialogOption::parse(*n, t))
                .collect();
            let selected = block.iter().position(|(c, _, _)| *c);
            if let Some((title, question, body, context)) = describe(stripped, cleaned, start) {
                return Some(PendingDialog {
                    title,
                    question,
                    body,
                    options: opts,
                    selected,
                    context,
                    fingerprint: String::new(),
                });
            }
            // Hermes 0.19's dangerous-command panel has a title, command and numbered choices,
            // but deliberately no question sentence. Recognize that exact branded layout instead
            // of weakening the generic question requirement for arbitrary numbered menus.
            if let Some((title, question, body, context)) =
                describe_hermes_approval(stripped, cleaned, start)
            {
                return Some(PendingDialog {
                    title,
                    question,
                    body,
                    options: opts,
                    selected,
                    context,
                    fingerprint: String::new(),
                });
            }
            // Recognize trust prompts by their distinctive option and confirmation footer when the
            // question has scrolled outside the capture.
            if is_trust_dialog(&block) && has_confirm_footer(cleaned, block_end) {
                return Some(PendingDialog {
                    title: None,
                    question: "Do you trust this folder?".to_string(),
                    body: Vec::new(),
                    options: opts,
                    selected,
                    context: Vec::new(),
                    fingerprint: String::new(),
                });
            }
            return None;
        }
        end = start; // not a menu - keep scanning the lines above
    }
    None
}

/// Require an in-flight footer to distinguish live boxless dialogs from answered scrollback.
fn is_antigravity_live_footer(line: &str) -> bool {
    let t = line.trim();
    let lower = t.to_lowercase();
    if lower.starts_with("esc to cancel") {
        return true;
    }
    // A key-hint row: the word "Navigate" alongside the arrow keys or a hint separator. Requiring
    // both keeps an agent's own sentence about navigating out of the footer set.
    lower.contains("navigate")
        && (t.contains('\u{2191}') || t.contains('\u{2193}') || t.contains('\u{b7}'))
}

/// The key hints Antigravity prints under a menu that is actually waiting for a choice:
/// "↑/↓ Navigate · enter Confirm" under the trust dialog, "↑/↓ Navigate · tab Amend · ..." under
/// the permission menu. Deliberately NOT satisfied by "esc to cancel", which Antigravity draws
/// under every running turn and which therefore cannot tell a menu from ordinary output. A menu
/// that stops printing its hints will be missed rather than invented, which is the safer error:
/// a wrong dialog disables the composer.
fn is_antigravity_menu_hint(line: &str) -> bool {
    let t = line.trim();
    t.to_lowercase().contains("navigate") && (t.contains('↑') || t.contains('↓'))
}

/// Lines that may sit between an Antigravity menu's last option and the bottom of the pane
/// without meaning the dialog is dead scrollback: its own footers, the empty composer, rules,
/// and the right-aligned model status bar.
fn is_antigravity_tail_furniture(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t == ">" || t == "\u{276f}" {
        return true;
    }
    if is_antigravity_live_footer(t) {
        return true;
    }
    if t.chars().all(|c| "\u{2570}\u{256f}\u{2500}\u{2501}\u{2502}\u{250c}\u{2510}\u{2514}\u{2518}\u{251c}\u{2524}\u{253c}_\u{256d}\u{256e}\u{b7}| ".contains(c)) {
        return true;
    }
    // The status bar Antigravity right-aligns on its own line ("Gemini 3.8 Flash · high",
    // "accept-edits · Gemini 3.8 Flash · high"): dot-separated fragments, no sentence.
    t.contains('\u{b7}') && !t.ends_with('?') && t.split_whitespace().count() <= 10
}

/// How far above the pane's bottom an Antigravity question may sit and still be the live one.
const ANTIGRAVITY_TAIL_REACH: usize = 40;
/// How many lines of the dialog's own explanation may sit between its question and its first
/// option row (the folder-trust dialog prints one).
const PREAMBLE_MAX_LINES: usize = 3;
/// The longest an unnumbered, uncursored row may be and still read as a menu choice rather than
/// as prose that landed under the menu.
const OPTION_MAX_CHARS: usize = 120;

/// Anchor boxless menus on their question and live footer, absorbing wrapped options and accepting
/// unnumbered trust choices.
fn detect_antigravity_dialog(stripped: &[String], cleaned: &[String]) -> Option<PendingDialog> {
    // Measure the tail from the last line with content, not from the bottom of the capture: tmux
    // pads a short pane with blank rows, and counting those pushed the dialog out of reach.
    let last_content = cleaned.iter().rposition(|l| !l.trim().is_empty())?;
    let first = (last_content + 1).saturating_sub(ANTIGRAVITY_TAIL_REACH);
    // The bottom-most question in the tail is the live one.
    let question_at = cleaned[first..]
        .iter()
        .rposition(|l| {
            let t = l.trim();
            t.ends_with('?') && t.split_whitespace().count() >= 3 && !t.starts_with('#')
        })
        .map(|i| i + first);
    // A trust question can scroll above the capture, so recover it from distinctive option wording.
    let (q, synthetic) = match question_at {
        Some(q) => (q, None),
        None => {
            let row = cleaned[first..]
                .iter()
                .position(|l| {
                    parse_option_line(l).is_some_and(|(_, _, text)| is_trust_option(text.trim()))
                })
                .map(|i| i + first)?;
            (
                row.saturating_sub(1),
                Some("Do you trust this folder?".to_string()),
            )
        }
    };

    let mut options: Vec<DialogOption> = Vec::new();
    let mut selected: Option<usize> = None;
    let mut saw_footer = false;
    let mut saw_menu_hint = false;
    let mut preamble = 0usize;
    let synthetic_question = synthetic.is_some();
    let scan_from = if synthetic_question { q } else { q + 1 };
    for (line, raw) in cleaned[scan_from..].iter().zip(&stripped[scan_from..]) {
        if let Some((cursor, number, text)) = parse_option_line(line) {
            if cursor && number.is_none() && text.is_empty() {
                continue;
            }
            if cursor {
                selected = Some(options.len());
            }
            options.push(DialogOption::parse(number, &text));
            continue;
        }
        if is_antigravity_live_footer(line) {
            saw_footer = true;
            saw_menu_hint |= is_antigravity_menu_hint(line);
            continue;
        }
        if is_antigravity_tail_furniture(line) {
            continue;
        }
        if options.is_empty() {
            // Above the first option this is the dialog's own body -- the trust dialog explains
            // itself between its question and its choices. Allow a short preamble, no more.
            if preamble < PREAMBLE_MAX_LINES {
                preamble += 1;
                continue;
            }
            return None;
        }
        if saw_footer {
            // Content under the key hints means the dialog was answered and the agent moved on.
            return None;
        }
        // A row that carries neither the cursor nor a number (the trust dialog's "No, exit") is
        // still an option when the terminal indented it to align under its siblings. A hard wrap
        // resumes at column zero instead, so column zero is the remainder of the option above.
        if raw.starts_with(char::is_whitespace) && line.chars().count() <= OPTION_MAX_CHARS {
            options.push(DialogOption::parse(None, line));
            continue;
        }
        options.last_mut()?.continue_wrapped(line.trim());
    }
    // `saw_footer` alone is not evidence of a menu: it is also true of the "esc to cancel" row
    // drawn under a running turn, which is how a prompt echo plus the first lines of an answer
    // came to render as answerable chips and disable the composer mid-turn.
    if options.len() < 2 || !saw_menu_hint {
        return None;
    }
    let _ = saw_footer;
    // The usage-limit menu is the auto-continue watcher's, not a permission ask.
    if options
        .iter()
        .any(|o| is_limit_option(&o.text.to_lowercase()))
    {
        return None;
    }
    let question = match synthetic {
        Some(q) => q,
        None => cleaned[q].trim().to_string(),
    };
    let context: Vec<String> = cleaned[first..q]
        .iter()
        .rev()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .take(CONTEXT_MAX_LINES)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let body: Vec<String> = context
        .iter()
        .rev()
        .take(BODY_MAX_LINES)
        .rev()
        .cloned()
        .collect();
    Some(PendingDialog {
        title: None,
        question,
        body,
        options,
        selected,
        context,
        fingerprint: String::new(),
    })
}

/// Report an Antigravity model quota wall and optional reset window without matching Claude's
/// separate quota-menu contract.
pub fn detect_quota_exhausted(pane: &str) -> Option<String> {
    let lines: Vec<String> = pane.lines().map(strip_ansi).collect();
    let hit = lines.iter().rposition(|l| {
        let t = l.trim();
        let lower = t.to_lowercase();
        // A wall is stated, not introduced: a trailing colon is the agent talking about quotas.
        !t.ends_with(':')
            && (lower.contains("quota reached")
                || lower.contains("quota exceeded")
                || lower.contains("out of quota"))
    })?;
    let mut reason = "quota exhausted".to_string();
    // The reset window is printed on the wall line or just below it.
    let window = lines[hit..(hit + 3).min(lines.len())]
        .iter()
        .find_map(|l| parse_reset_window(l));
    if let Some(w) = window {
        reason = format!("quota exhausted, resets in {w}");
    }
    Some(reason)
}

/// Pull "2h 15m" out of a "Resets in 2h 15m." line.
fn parse_reset_window(line: &str) -> Option<String> {
    let lower = line.to_lowercase();
    let at = lower
        .find("resets in ")
        .or_else(|| lower.find("reset in "))?;
    let rest = line[at..].split_once(" in ").map(|(_, r)| r)?;
    let window: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || c.is_ascii_alphabetic() || *c == ' ')
        .collect();
    let window = window.trim();
    if window.is_empty() {
        return None;
    }
    // Keep only the duration tokens ("2h", "15m"); stop at the first word that is not one.
    let tokens: Vec<&str> = window
        .split_whitespace()
        .take_while(|w| {
            let mut cs = w.chars();
            cs.next().is_some_and(|c| c.is_ascii_digit())
                && w.chars().all(|c| c.is_ascii_digit() || "hms".contains(c))
        })
        .collect();
    if tokens.is_empty() {
        return None;
    }
    Some(tokens.join(" "))
}

/// Parse a reset duration so callers can anchor a deadline once instead of repeatedly extending it
/// from stale pane text.
pub fn parse_reset_duration(reason: &str) -> Option<chrono::Duration> {
    let window = parse_reset_window(reason)?;
    let mut total = chrono::Duration::zero();
    let mut found = false;
    for tok in window.split_whitespace() {
        let digits: String = tok.chars().take_while(|c| c.is_ascii_digit()).collect();
        let unit = &tok[digits.len()..];
        let n: i64 = digits.parse().ok()?;
        total += match unit {
            "h" => chrono::Duration::hours(n),
            "m" => chrono::Duration::minutes(n),
            "s" => chrono::Duration::seconds(n),
            _ => return None,
        };
        found = true;
    }
    found.then_some(total)
}

/// Select an option by cursor movement and Enter, falling back to its printed number when no cursor
/// is visible.
pub fn dialog_select_keys(dialog: &PendingDialog, target: usize) -> Vec<String> {
    match dialog.selected {
        Some(cur) => {
            let (from, to) = (cur as i64, target as i64);
            let arrow = if to > from { "Down" } else { "Up" };
            let mut keys = vec![arrow.to_string(); (to - from).unsigned_abs() as usize];
            keys.push("Enter".into());
            keys
        }
        None => match dialog.options.get(target).and_then(|o| o.number) {
            Some(n) => vec![n.to_string(), "Enter".into()],
            None => vec!["Enter".into()],
        },
    }
}

type DialogDescription = (Option<String>, String, Vec<String>, Vec<String>);

fn describe_hermes_approval(
    stripped: &[String],
    cleaned: &[String],
    menu_start: usize,
) -> Option<DialogDescription> {
    let border = (menu_start.saturating_sub(HEADER_REACH)..menu_start)
        .rev()
        .find(|&i| stripped[i].trim_start().starts_with('╭'))?;
    let title_idx = (border + 1..menu_start).find(|&i| !cleaned[i].trim().is_empty())?;
    let title = cleaned[title_idx].trim();
    if !title.contains("Dangerous Command") {
        return None;
    }
    let body = (title_idx + 1..menu_start)
        .map(|i| cleaned[i].trim())
        .filter(|line| !line.is_empty())
        .take(BODY_MAX_LINES)
        .map(|line| truncate(line, 120))
        .collect();
    Some((
        Some("Dangerous Command".into()),
        "Do you want to allow this command?".into(),
        body,
        Vec::new(),
    ))
}

/// Extract bounded dialog context around the option menu for display and classification.
fn describe(
    stripped: &[String],
    cleaned: &[String],
    menu_start: usize,
) -> Option<DialogDescription> {
    let q_idx = (menu_start.saturating_sub(QUESTION_REACH)..menu_start)
        .rev()
        .find(|&i| is_question(&cleaned[i]))?;
    // Claude marks its own lines with a bullet. It is decoration on the pane, not part of the
    // question, and it read as one once the question became a heading.
    let raw_question = cleaned[q_idx].trim();
    // A bulleted question is a line of the agent's own message. Whatever sits above it belongs
    // to that message, not to the prompt, so such a prompt has no preamble to collect.
    let bulleted = raw_question.starts_with(['⏺', '●', '○', '•']);
    let question = raw_question
        .trim_start_matches(['⏺', '●', '○', '•'])
        .trim()
        .to_string();

    // Walk up to the dialog's top border; the first content line below it names the tool
    // ("Bash command", "Edit file", …). Boxless dialogs simply get no header.
    let header_idx = (q_idx.saturating_sub(HEADER_REACH)..q_idx)
        .rev()
        .find(|&i| stripped[i].trim_start().starts_with('╭'))
        .and_then(|b| (b + 1..q_idx).find(|&i| !cleaned[i].trim().is_empty()))
        .filter(|&i| cleaned[i].trim() != question);
    let title = header_idx.map(|i| cleaned[i].trim().to_string());

    let body = match header_idx {
        Some(h) => (h + 1..q_idx)
            .map(|i| cleaned[i].trim())
            .filter(|l| !l.is_empty())
            .take(BODY_MAX_LINES)
            .map(|l| truncate(l, 120))
            .collect(),
        None => Vec::new(),
    };

    // Walk up from the question in blocks separated by blank lines. A prompt's own preamble is
    // compact (Antigravity prints "Requesting permission for:" and the command); the message
    // that happened to precede the prompt on the pane is not, and including it buried the
    // question under a wall of unrelated text.
    // A prompt's own preamble is whatever sits between its frame and its question. The frame
    // is a box border for a boxed dialog and a horizontal rule for a boxless one; without
    // one, a bulleted question is a line of the agent's own message and has no preamble at
    // all, which is what stopped the whole preceding message being collected as the body.
    let mut raw_context = Vec::new();
    let mut blank_run = 0;
    if q_idx > 0 && !bulleted {
        for i in (0..q_idx).rev() {
            let line = stripped[i].trim();
            if line.starts_with('╭')
                || line.starts_with('╰')
                || stripped[i].contains('╭')
                || stripped[i].contains('╰')
            {
                break;
            }
            if line.chars().count() > 8 && line.chars().all(|c| matches!(c, '─' | '━' | '▔'))
            {
                break;
            }
            let c = cleaned[i].trim();
            if c.is_empty() {
                blank_run += 1;
                if blank_run >= 2 {
                    break;
                }
            } else {
                blank_run = 0;
                raw_context.push(truncate(c, 120));
                if raw_context.len() >= CONTEXT_MAX_LINES {
                    break;
                }
            }
        }
    }
    raw_context.reverse();
    let context = raw_context;

    Some((title, question, body, context))
}

/// A line that reads as the dialog's question: the explicit ask phrasings, or any line ending
/// in `?` (covers arbitrary question dialogs). Requiring an adjacent `U+276F` menu keeps quoted
/// questions in ordinary output from matching.
fn is_question(cleaned: &str) -> bool {
    let t = cleaned.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_lowercase();
    lower.contains("do you want") || lower.contains("would you like") || t.ends_with('?')
}

/// Whether an option row belongs to the usage-limit menu.
fn is_limit_option(lower_text: &str) -> bool {
    lower_text.contains("stop and wait") || lower_text.contains("wait for limit")
}

/// Whether an options block is Claude's folder-trust dialog, recognized by its first option's
/// exact wording alone - the dialog carries no question line to anchor on when the pane tail is
/// captured mid-scroll (see [`detect_pending_prompt`]).
fn is_trust_dialog(block: &[&(bool, Option<u32>, String)]) -> bool {
    block
        .first()
        .is_some_and(|(_, _, text)| is_trust_option(text.trim()))
}

/// The affirmative row every folder-trust dialog offers, Claude's and Antigravity's alike.
fn is_trust_option(text: &str) -> bool {
    text.eq_ignore_ascii_case("Yes, I trust this folder")
}

/// Require a nearby confirmation footer so quoted trust-option text cannot masquerade as a live
/// dialog.
fn has_confirm_footer(cleaned: &[String], block_end: usize) -> bool {
    let end = (block_end + 1 + FOOTER_REACH).min(cleaned.len());
    cleaned[block_end + 1..end]
        .iter()
        .any(|l| l.to_lowercase().contains("enter to confirm"))
}

/// Whether content exists below `block_end` indicating this dialog is historical scrollback
/// rather than the active prompt at the tail of the pane.
fn has_trailing_content(cleaned: &[String], block_end: usize) -> bool {
    let is_footer_or_border = |line: &str| {
        let t = line.trim();
        if t.is_empty() {
            return true;
        }
        let lower = t.to_lowercase();
        if lower.contains("enter to confirm")
            || lower.contains("enter to submit")
            || lower.contains("esc to cancel")
            || lower.contains("type a number")
            || lower.contains("use arrow keys")
            || lower.contains("for shortcuts")
            || t == "❯"
            || t == ">"
            || t.chars().all(|c| "╰╯─━│┌┐└┘├┤┼_╭╮·| ".contains(c))
        {
            return true;
        }
        false
    };

    cleaned[block_end + 1..]
        .iter()
        .any(|l| !is_footer_or_border(l))
}

/// Distinguish permissions that autonomous orchestration may answer from decisions that always
/// require human escalation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptClass {
    /// The agent is asking to go ahead with an action it already proposed (yes/no/allow).
    Permission,
    /// The agent is asking the human to make a real choice between substantive options.
    Decision,
}

/// Classify only recognized permission wording as automatable, escalating all uncertain prompts as
/// decisions.
pub fn classify_prompt(summary: &str) -> PromptClass {
    let l = summary.to_lowercase();
    // The phrasings Claude uses when asking to run its own proposed tool call. These are the
    // only cases an autonomous orchestrator may answer without a human.
    const PERMISSION_MARKERS: &[&str] = &[
        "do you want to proceed",
        "do you want to make this edit",
        "do you want to make these edits",
        "do you want to create",
        "do you want to run",
        "do you want to apply",
        "do you want to allow",
        // Folder-trust dialogs: lane windows only ever run inside worktrees of repos the human
        // has already explicitly registered with repomon, so trusting the folder is routine
        // housekeeping, not a decision-class ask - safe for an orchestrator to auto-answer.
        "do you trust",
        // Codex's MCP tool-call approval ("Allow the repomon MCP server to run tool
        // \"fleet_status\"?" - live fixture in the tests below): the same routine
        // own-next-tool-call ask as Claude's "do you want to run".
        "mcp server to run tool",
    ];
    if PERMISSION_MARKERS.iter().any(|m| l.contains(m)) {
        PromptClass::Permission
    } else {
        PromptClass::Decision
    }
}

/// Strip the dialog box borders (`│ … │`) and padding from an ANSI-stripped line.
fn content(stripped: &str) -> &str {
    stripped
        .trim()
        .trim_start_matches(['│', '┃'])
        .trim_end_matches(['│', '┃'])
        .trim()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Glyphs a coding CLI cycles through while a turn is streaming. Claude Code 2.1.x rotates the
/// asterisk family.
const SPINNER_GLYPHS: [char; 6] = [
    '\u{273b}', '\u{273d}', '\u{2733}', '\u{2736}', '\u{2722}', '\u{2217}',
];

/// Accept visible Braille Patterns spinner frames across providers, excluding the blank U+2800
/// spacer.
fn is_spinner_glyph(c: char) -> bool {
    SPINNER_GLYPHS.contains(&c) || ('\u{2801}'..='\u{28ff}').contains(&c)
}

/// Match standalone background-agent status lines rather than prose discussing background work.
fn subagent_wait_count(line: &str) -> Option<usize> {
    // Drop a leading spinner/bullet glyph and its padding; a digit is alphanumeric, so a line
    // that opens with its count survives.
    let t = line
        .trim()
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim();
    let lower = t.to_lowercase();
    if !(lower.contains("background agent")
        || lower.contains("background task")
        || lower.contains("subagent"))
    {
        return None;
    }
    // Prose introduces something; a status line states it. A trailing colon is prose.
    if t.ends_with(':') {
        return None;
    }
    let is_wait_line = lower.starts_with("waiting for");
    let is_count_line = t
        .split_whitespace()
        .next()
        .is_some_and(|w| w.parse::<usize>().is_ok())
        && lower.contains("running");
    if !(is_wait_line || is_count_line) {
        return None;
    }
    Some(
        t.split_whitespace()
            .find_map(|w| w.parse::<usize>().ok())
            .unwrap_or(1),
    )
}

/// Return a live pane work indicator that survives transcript silence, rejecting completed lines
/// carrying a done stamp.
pub fn detect_active_spinner(pane: &str) -> Option<String> {
    // Bottom-up: a capture carries scrollback, and only the last frame describes what the pane is
    // doing now. Scanning top-down reported a stale frame's phrase.
    let mut in_flight_footer = false;
    for line in pane.lines().rev().map(strip_ansi) {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let lower = t.to_lowercase();
        // An anchored in-flight footer survives spinner redraw gaps; prefer a visible spinner
        // phrase when available.
        if lower.starts_with("esc to cancel") {
            in_flight_footer = true;
            continue;
        }
        // A turn that has ended still shows its glyph plus a "done" stamp.
        if lower.contains("done ") || lower.ends_with("done") {
            continue;
        }
        let spinning = t.starts_with(is_spinner_glyph) || lower.contains("esc to interrupt");
        if !spinning {
            continue;
        }
        // The glyph alone (a bare redraw frame) says nothing worth reporting.
        let phrase = t.trim_start_matches(is_spinner_glyph).trim();
        if phrase.is_empty() {
            continue;
        }
        return Some(truncate(phrase, 60));
    }
    in_flight_footer.then(|| "turn in flight".to_string())
}

/// Detect running background subagents from pane text.
/// Returns a concise description if subagent(s) are actively running.
pub fn detect_subagent_running(pane: &str) -> Option<String> {
    let stripped: Vec<String> = pane.lines().map(strip_ansi).collect();
    let mut waiting_count: Option<usize> = None;
    let mut active_tasks: Vec<(String, Option<String>)> = Vec::new();

    for line in stripped.iter() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let lower = t.to_lowercase();

        if let Some(count) = subagent_wait_count(t) {
            waiting_count = Some(count);
        }

        // 2. Match active subagent row: `◯ <kind> <description> <timer> ...`
        // Ensure it is not a finished log (e.g. `U+23FA Agent "..." finished · 14m 22s`)
        if (t.contains('◯') || t.contains('○') || t.starts_with("◯") || t.starts_with("○"))
            && !lower.contains("finished")
        {
            if let Some((desc, timer)) = parse_subagent_row(t) {
                if !active_tasks.iter().any(|(d, _)| d == &desc) {
                    active_tasks.push((desc, timer));
                }
            }
        }
    }

    if active_tasks.is_empty() && waiting_count.is_none() {
        return None;
    }

    if let Some((desc, timer)) = active_tasks.first() {
        let timer_str = timer
            .as_deref()
            .map(|t| format!(" ({t})"))
            .unwrap_or_default();
        if active_tasks.len() > 1 {
            Some(format!(
                "{desc}{timer_str} +{} more",
                active_tasks.len() - 1
            ))
        } else if let Some(count) = waiting_count {
            if count > 1 {
                Some(format!("{desc}{timer_str} +{} more", count - 1))
            } else {
                Some(format!("{desc}{timer_str}"))
            }
        } else {
            Some(format!("{desc}{timer_str}"))
        }
    } else if let Some(count) = waiting_count {
        if count == 1 {
            Some("Waiting for 1 background agent to finish".to_string())
        } else {
            Some(format!("Waiting for {count} background agents to finish"))
        }
    } else {
        None
    }
}

/// Parse an individual subagent row (e.g. `◯ general-purpose  Editing interruption defaults in main.py  6m 54s · ↓ 134.9k tokens`)
fn parse_subagent_row(line: &str) -> Option<(String, Option<String>)> {
    let clean = line.trim();
    let circle_idx = clean.find(['◯', '○'])?;
    let rest = clean[circle_idx + '◯'.len_utf8()..].trim();
    if rest.is_empty() || rest.starts_with("main") || rest.eq_ignore_ascii_case("main") {
        return None;
    }
    if rest.to_lowercase().contains("finished") {
        return None;
    }

    if let Some((timer, timer_start, _)) = extract_timer(rest) {
        let before_timer = rest[..timer_start].trim();
        if before_timer.is_empty() {
            return None;
        }
        // If there is a double space separating agent kind and task description:
        let desc = if let Some(idx) = before_timer.find("  ") {
            let task = before_timer[idx..].trim();
            if !task.is_empty() { task } else { before_timer }
        } else {
            before_timer
        };
        Some((truncate(desc, 60), Some(timer)))
    } else {
        let desc = if let Some(idx) = rest.find("  ") {
            let task = rest[idx..].trim();
            if !task.is_empty() { task } else { rest }
        } else {
            rest
        };
        Some((truncate(desc, 60), None))
    }
}

/// Extract timer pattern from text (e.g. "6m 54s", "14s", "3m 16s", "1h 12m", "45s")
fn extract_timer(s: &str) -> Option<(String, usize, usize)> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    for i in 0..len {
        if !bytes[i].is_ascii_digit() {
            continue;
        }
        if i > 0
            && (bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'_'
                || bytes[i - 1] == b'-')
        {
            continue;
        }
        let mut curr = i;
        let mut found_unit = false;
        let mut has_h = false;
        let mut has_m = false;
        let mut has_s = false;

        while curr < len {
            let start_digits = curr;
            while curr < len && bytes[curr].is_ascii_digit() {
                curr += 1;
            }
            if curr == start_digits {
                break;
            }
            while curr < len && bytes[curr] == b' ' {
                curr += 1;
            }
            if curr < len && (bytes[curr] == b'h' || bytes[curr] == b'm' || bytes[curr] == b's') {
                let u = bytes[curr];
                curr += 1;
                found_unit = true;
                if u == b'h' {
                    has_h = true;
                }
                if u == b'm' {
                    has_m = true;
                }
                if u == b's' {
                    has_s = true;
                }

                while curr < len && bytes[curr] == b' ' {
                    curr += 1;
                }
                if curr < len && bytes[curr].is_ascii_digit() {
                    if (u == b'h' && (has_m || has_s)) || (u == b'm' && has_s) || u == b's' {
                        break;
                    }
                    continue;
                }
                break;
            } else {
                break;
            }
        }

        if found_unit && (has_h || has_m || has_s) {
            let timer_str = s[i..curr].trim().to_string();
            return Some((timer_str, i, curr));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_boxed_permission_dialog_with_header() {
        let pane = "● Running cargo test…\n\
            ╭──────────────────────────────────────────────╮\n\
            │ Bash command                                 │\n\
            │                                              │\n\
            │   cargo install --path crates/repomon-tui    │\n\
            │   Install the repomon TUI                    │\n\
            │                                              │\n\
            │ Do you want to proceed?                      │\n\
            │ ❯ 1. Yes                                     │\n\
            │   2. Yes, and don't ask again for cargo      │\n\
            │   3. No, and tell Claude what to do          │\n\
            ╰──────────────────────────────────────────────╯";
        assert_eq!(
            detect_pending_prompt(pane).as_deref(),
            Some("Bash command: Do you want to proceed?")
        );
    }

    #[test]
    fn detects_bare_trust_dialog_without_header() {
        let pane = "Do you trust the files in this folder?\n\
            ❯ 1. Yes, proceed\n\
              2. No, exit";
        assert_eq!(
            detect_pending_prompt(pane).as_deref(),
            Some("Do you trust the files in this folder?")
        );
    }

    #[test]
    fn detects_folder_trust_dialog_without_question_line() {
        // A live trust dialog may retain its options and footer after its question scrolls out of
        // capture.
        let pane = " Security guide\n\n ❯ 1. Yes, I trust this folder\n   2. No, exit\n\n Enter to confirm · Esc to cancel";
        assert_eq!(
            parse_option_line(" ❯ 1. Yes, I trust this folder"),
            Some((true, Some(1), "Yes, I trust this folder".to_string()))
        );
        assert_eq!(
            parse_option_line("   2. No, exit"),
            Some((false, Some(2), "No, exit".to_string()))
        );
        let summary = detect_pending_prompt(pane);
        assert_eq!(summary.as_deref(), Some("Do you trust this folder?"));
        assert_eq!(classify_prompt(&summary.unwrap()), PromptClass::Permission);
    }

    #[test]
    fn detects_folder_trust_dialog_with_question_line_visible() {
        // The unscrolled dialog: the question line sits above the "Security guide" section.
        // Same classification, but the real question is used instead of the synthetic label.
        let pane = "Do you trust the files in this folder?\n\nSecurity guide\n\n❯ 1. Yes, I trust this folder\n  2. No, exit\n\nEnter to confirm · Esc to cancel";
        assert_eq!(
            detect_pending_prompt(pane).as_deref(),
            Some("Do you trust the files in this folder?")
        );
    }

    #[test]
    fn trust_wording_without_confirm_footer_is_not_a_prompt() {
        // Same first-option wording, but no confirmation footer nearby and no question line -
        // not enough evidence, so this must not match (guards against loosening detection).
        let pane = "Security guide\n\n❯ 1. Yes, I trust this folder\n  2. No, exit";
        assert_eq!(detect_pending_prompt(pane), None);
    }

    #[test]
    fn detects_codex_mcp_tool_approval_dialog() {
        // Codex approval menus use U+203A, distinct from Claude's U+276F cursor.
        let pane = "  Field 1/1\n\
              Allow the repomon MCP server to run tool \"fleet_status\"?\n\
              › 1. Allow                   Run the tool and continue.\n\
                2. Allow for this session  Run the tool and remember this choice for this session.\n\
                3. Always allow            Run the tool and remember this choice for future tool calls.\n\
                4. Cancel                  Cancel this tool call\n\
              enter to submit | esc to cancel";
        let summary = detect_pending_prompt(pane);
        assert_eq!(
            summary.as_deref(),
            Some("Allow the repomon MCP server to run tool \"fleet_status\"?")
        );
        assert_eq!(classify_prompt(&summary.unwrap()), PromptClass::Permission);
    }

    #[test]
    fn detects_hermes_dangerous_command_dialog_without_question_line() {
        // Hermes 0.19's live renderer deliberately provides a title, command, and choices but
        // no question sentence. Keep this branded fixture narrow so ordinary numbered menus
        // without questions remain invisible to the prompt detector.
        let pane = "╭──────────────────────────────────────╮\n\
            │ ⚠️  Dangerous Command                │\n\
            │                                      │\n\
            │ cargo clean                          │\n\
            │                                      │\n\
            │ ❯ 1. Allow once                      │\n\
            │   2. Allow for this session          │\n\
            │   3. Add to permanent allowlist      │\n\
            │   4. Deny                            │\n\
            ╰──────────────────────────────────────╯";
        let dialog = detect_dialog(pane).expect("Hermes approval dialog");
        assert_eq!(dialog.title.as_deref(), Some("Dangerous Command"));
        assert_eq!(dialog.question, "Do you want to allow this command?");
        assert_eq!(dialog.body, ["cargo clean"]);
        assert_eq!(dialog.options.len(), 4);
        assert_eq!(dialog.selected, Some(0));
        assert_eq!(dialog.class(), PromptClass::Permission);
    }

    #[test]
    fn detects_question_dialog_by_trailing_question_mark() {
        let pane = "╭───────────────────────────────╮\n\
            │ Which auth method should we use?  │\n\
            │ ❯ 1. OAuth                        │\n\
            │   2. API keys                     │\n\
            │   3. Sessions                     │\n\
            ╰───────────────────────────────╯";
        assert_eq!(
            detect_pending_prompt(pane).as_deref(),
            Some("Which auth method should we use?")
        );
    }

    #[test]
    fn handles_ansi_escapes() {
        let pane = "Do you want to make this edit to app.rs?\n\
            \u{1b}[7m❯ 1. Yes\u{1b}[0m\n\
            \u{1b}[2m  2. Yes, allow all edits during this session\u{1b}[0m\n\
            \u{1b}[2m  3. No\u{1b}[0m";
        assert_eq!(
            detect_pending_prompt(pane).as_deref(),
            Some("Do you want to make this edit to app.rs?")
        );
    }

    #[test]
    fn usage_limit_menu_is_not_a_prompt() {
        // The limit menu is the auto-continue watcher's job; double-alerting would be noise.
        let pane = "What do you want to do?\n\
            ❯ 1. Stop and wait for limit to reset\n\
              2. Upgrade your plan";
        assert_eq!(detect_pending_prompt(pane), None);
    }

    #[test]
    fn numbered_list_without_cursor_is_not_a_prompt() {
        let pane = "Which option do you prefer?\n\
            1. Refactor the parser\n\
            2. Add tests first";
        assert_eq!(detect_pending_prompt(pane), None);
    }

    #[test]
    fn menu_without_question_is_not_a_prompt() {
        let pane = "❯ 1. alpha\n  2. beta\n  3. gamma";
        assert_eq!(detect_pending_prompt(pane), None);
    }

    #[test]
    fn ordinary_output_and_input_box_do_not_match() {
        let pane = "test result: ok. 121 passed; 0 failed\n\
            ╭─────────────────────────────╮\n\
            │ >                           │\n\
            ╰─────────────────────────────╯\n\
            ? for shortcuts";
        assert_eq!(detect_pending_prompt(pane), None);
    }

    #[test]
    fn picks_the_bottom_most_dialog() {
        // Scrollback may contain an old (answered) dialog; only the last one on screen counts.
        let pane = "Do you want to proceed?\n\
            ❯ 1. Yes\n\
              2. No\n\
            ● ran the command\n\
            Do you want to apply the patch?\n\
            ❯ 1. Yes\n\
              2. No";
        assert_eq!(
            detect_pending_prompt(pane).as_deref(),
            Some("Do you want to apply the patch?")
        );
    }

    #[test]
    fn answered_dialog_with_trailing_prose_is_not_a_pending_prompt() {
        let pane = "╭───────────────────────────────╮\n\
            │ Do you want to proceed?       │\n\
            │ ❯ 1. Yes                      │\n\
            │   2. No                       │\n\
            ╰───────────────────────────────╯\n\
            ● ran the tool\n\
            I have completed the task and all tests pass.";
        assert_eq!(detect_pending_prompt(pane), None);
    }

    #[test]
    fn long_summaries_truncate() {
        let q = format!("Do you want to {}?", "x".repeat(200));
        let pane = format!("{q}\n❯ 1. Yes\n  2. No");
        let s = detect_pending_prompt(&pane).unwrap();
        assert_eq!(s.chars().count(), 120);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn classify_permission_dialogs() {
        for s in [
            "Bash command: Do you want to proceed?",
            "Do you want to make this edit to app.rs?",
            "Do you trust the files in this folder?",
            "Do you trust this folder?",
            "Do you want to create README.md?",
        ] {
            assert_eq!(classify_prompt(s), PromptClass::Permission, "{s}");
        }
    }

    #[test]
    fn classify_real_questions_as_decisions() {
        // Anything that isn't a known permission phrasing escalates to the human.
        for s in [
            "Which auth method should we use?",
            "Should I target Postgres or SQLite for this?",
            "What should the default timeout be?",
        ] {
            assert_eq!(classify_prompt(s), PromptClass::Decision, "{s}");
        }
    }

    /// A structured question renders its choices as a short label and an explanation in a second
    /// column. Both were being flattened into one string, and the body had swallowed the whole
    /// preceding assistant message, so the question arrived at the top of a wall of text.
    #[test]
    fn structured_question_separates_label_from_description_and_leaves_the_message_out() {
        let pane = include_str!("fixtures/claude_structured_question.txt");
        let d = detect_dialog(pane).expect("structured question");
        assert_eq!(
            d.question,
            "What should I do about the unused sample documents?"
        );
        assert_eq!(
            d.options
                .iter()
                .map(|o| (o.text.as_str(), o.description.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "Leave it",
                    Some(
                        "No deletion. Everything currently works, but the next preview build will almost certainly fail on space"
                    )
                ),
                (
                    "Delete them",
                    Some("Drops 41 MB immediately. Reversible from git if a reader turns up")
                ),
                (
                    "Move to a fixture",
                    Some(
                        "Keeps them for tests without shipping them, but needs the loader path changed first"
                    )
                ),
            ]
        );
        // The message above the prompt is not the prompt's body.
        for line in d.body.iter().chain(d.context.iter()) {
            for banned in ["41 MB of the 58 MB", "demo in March", "nine minutes"] {
                assert!(
                    !line.contains(banned),
                    "body swallowed the message: {line:?}"
                );
            }
        }
    }

    /// The simple case must not get heavier: a plain yes/no carries labels and no descriptions at
    /// all, never an empty string standing in for one.
    #[test]
    fn a_plain_permission_prompt_has_labels_and_no_descriptions() {
        let pane = include_str!("fixtures/claude_permission_prompt.txt");
        let d = detect_dialog(pane).expect("permission prompt");
        assert_eq!(d.question, "Do you want to proceed?");
        assert_eq!(d.title.as_deref(), Some("Bash command"));
        assert_eq!(
            d.options
                .iter()
                .map(|o| (o.number, o.text.as_str(), o.description.as_deref()))
                .collect::<Vec<_>>(),
            vec![(Some(1), "Yes", None), (Some(2), "No", None)]
        );
        assert!(d.options.iter().all(|o| o.description.is_none()));
    }

    /// The column split, measured against a real capture: Claude's model picker prints the same
    /// label-then-description shape, and single spaces inside a label must not split it.
    #[test]
    fn the_label_column_split_matches_a_real_claude_menu() {
        let pane = include_str!("fixtures/claude_model_picker.txt");
        let rows: Vec<_> = pane
            .lines()
            .filter_map(parse_option_line)
            .map(|(_, n, t)| DialogOption::parse(n, &t))
            .filter(|o| o.number.is_some())
            .collect();
        assert!(rows.len() >= 5, "{rows:#?}");
        let first = &rows[0];
        assert_eq!(first.text, "Default (recommended)");
        assert_eq!(
            first.description.as_deref(),
            Some("Opus 5 with 1M context \u{b7} Best for everyday, complex tasks")
        );
        // A label keeps its own single spaces and its trailing mark.
        assert!(rows.iter().any(|o| o.text == "Opus (1M context) \u{2714}"));
    }

    #[test]
    fn extracts_structured_dialog_from_boxed_permission() {
        let pane = "● Running cargo test…\n\
            ╭──────────────────────────────────────────────╮\n\
            │ Bash command                                 │\n\
            │                                              │\n\
            │   cargo install --path crates/repomon-tui    │\n\
            │   Install the repomon TUI                    │\n\
            │                                              │\n\
            │ Do you want to proceed?                      │\n\
            │ ❯ 1. Yes                                     │\n\
            │   2. Yes, and don't ask again for cargo      │\n\
            │   3. No, and tell Claude what to do          │\n\
            ╰──────────────────────────────────────────────╯";
        let d = detect_dialog(pane).expect("dialog");
        assert_eq!(d.title.as_deref(), Some("Bash command"));
        assert_eq!(d.question, "Do you want to proceed?");
        assert_eq!(
            d.body,
            vec![
                "cargo install --path crates/repomon-tui".to_string(),
                "Install the repomon TUI".to_string(),
            ]
        );
        assert_eq!(
            d.options,
            vec![
                DialogOption {
                    number: Some(1),
                    text: "Yes".into(),
                    description: None
                },
                DialogOption {
                    number: Some(2),
                    text: "Yes, and don't ask again for cargo".into(),
                    description: None
                },
                DialogOption {
                    number: Some(3),
                    text: "No, and tell Claude what to do".into(),
                    description: None
                },
            ]
        );
        assert_eq!(d.selected, Some(0));
        assert_eq!(d.summary(), "Bash command: Do you want to proceed?");
        assert_eq!(d.class(), PromptClass::Permission);
    }

    #[test]
    fn extracts_codex_dialog_without_box_header() {
        // Codex's boxless MCP approval: no `╭` header → no title, no body; `›` cursor row 0.
        let pane = "  Field 1/1\n\
              Allow the repomon MCP server to run tool \"fleet_status\"?\n\
              › 1. Allow                   Run the tool and continue.\n\
                2. Allow for this session  Run the tool and remember this choice for this session.\n\
                3. Always allow            Run the tool and remember this choice for future tool calls.\n\
                4. Cancel                  Cancel this tool call\n\
              enter to submit | esc to cancel";
        let d = detect_dialog(pane).expect("dialog");
        assert_eq!(d.title, None);
        assert_eq!(
            d.question,
            "Allow the repomon MCP server to run tool \"fleet_status\"?"
        );
        assert!(d.body.is_empty());
        assert_eq!(d.options.len(), 4);
        assert_eq!(d.options[3].number, Some(4));
        assert!(d.options[3].text.starts_with("Cancel"));
        assert_eq!(d.selected, Some(0));
        assert_eq!(d.class(), PromptClass::Permission);
    }

    #[test]
    fn trust_dialog_without_question_gets_synthetic_question() {
        let pane = " Security guide\n\n ❯ 1. Yes, I trust this folder\n   2. No, exit\n\n Enter to confirm · Esc to cancel";
        let d = detect_dialog(pane).expect("dialog");
        assert_eq!(d.title, None);
        assert_eq!(d.question, "Do you trust this folder?");
        assert_eq!(d.summary(), "Do you trust this folder?");
        assert_eq!(d.options.len(), 2);
        assert_eq!(d.selected, Some(0));
    }

    #[test]
    fn dialog_matches_summary_on_every_detection() {
        // The structured detector and the summary shim must never disagree.
        for pane in [
            "Do you want to make this edit to app.rs?\n❯ 1. Yes\n  2. No",
            "Which auth method should we use?\n❯ 1. OAuth\n  2. API keys",
        ] {
            let d = detect_dialog(pane).expect("dialog");
            assert_eq!(
                detect_pending_prompt(pane).as_deref(),
                Some(d.summary().as_str())
            );
        }
    }

    #[test]
    fn dialog_body_is_capped() {
        let body: String = (1..=12).map(|i| format!("│ line {i}\n")).collect();
        let pane = format!(
            "╭────────────╮\n│ Bash command │\n{body}│ Do you want to proceed?  │\n│ ❯ 1. Yes │\n│   2. No  │\n╰────────────╯"
        );
        let d = detect_dialog(&pane).expect("dialog");
        assert_eq!(d.body.len(), BODY_MAX_LINES);
        assert_eq!(d.body[0], "line 1");
    }

    #[test]
    fn dialog_select_keys_steers_from_cursor() {
        let d = PendingDialog {
            title: None,
            question: "Do you want to proceed?".into(),
            body: vec![],
            options: vec![
                DialogOption {
                    number: Some(1),
                    text: "Yes".into(),
                    description: None,
                },
                DialogOption {
                    number: Some(2),
                    text: "Yes, always".into(),
                    description: None,
                },
                DialogOption {
                    number: Some(3),
                    text: "No".into(),
                    description: None,
                },
            ],
            selected: Some(0),
            context: vec![],
            fingerprint: String::new(),
        };
        assert_eq!(dialog_select_keys(&d, 2), vec!["Down", "Down", "Enter"]);
        assert_eq!(dialog_select_keys(&d, 0), vec!["Enter"]);
        let up = PendingDialog {
            selected: Some(2),
            ..d
        };
        assert_eq!(dialog_select_keys(&up, 0), vec!["Up", "Up", "Enter"]);
    }

    #[test]
    fn dialog_select_keys_falls_back_to_number_without_cursor() {
        let d = PendingDialog {
            title: None,
            question: "Do you want to proceed?".into(),
            body: vec![],
            options: vec![
                DialogOption {
                    number: Some(1),
                    text: "Yes".into(),
                    description: None,
                },
                DialogOption {
                    number: Some(2),
                    text: "No".into(),
                    description: None,
                },
            ],
            selected: None,
            context: vec![],
            fingerprint: String::new(),
        };
        assert_eq!(dialog_select_keys(&d, 1), vec!["2", "Enter"]);
    }

    #[test]
    fn pending_dialog_serde_round_trips() {
        let d = detect_dialog("Do you want to proceed?\n❯ 1. Yes\n  2. No").expect("dialog");
        let json = serde_json::to_string(&d).unwrap();
        assert_eq!(serde_json::from_str::<PendingDialog>(&json).unwrap(), d);
    }

    #[test]
    fn detects_antigravity_permission_menu() {
        let pane = r#"
Requesting permission for:
   ps aux | grep -i repomon

Do you want to proceed?
> 1. Yes
  2. Yes, and always allow in this conversation
  3. Yes, and always allow in settings
  4. No
"#;
        let dialog = detect_dialog(pane).expect("Antigravity dialog");
        assert_eq!(dialog.question, "Do you want to proceed?");
        assert_eq!(dialog.selected, Some(0));
        assert_eq!(dialog.options.len(), 4);
        assert_eq!(
            dialog.context,
            vec![
                "Requesting permission for:".to_string(),
                "ps aux | grep -i repomon".to_string()
            ]
        );
    }

    #[test]
    fn detects_claude_code_subagent_with_timer_and_tokens() {
        let pane = r#"
✻ Waiting for 1 background agent to finish

  ◯ general-purpose  Drafting 2026-08-api-contract.md  3m 16s . down 85.1k tokens
"#;
        let sub = detect_subagent_running(pane);
        assert_eq!(
            sub.as_deref(),
            Some("Drafting 2026-08-api-contract.md (3m 16s)")
        );
    }

    #[test]
    fn detects_multiple_claude_code_subagents() {
        let pane = r#"
✻ Waiting for 2 background agents to finish

───────────────────────────────────────────────────────────────────────────── voice-ai ──
❯ status update
─────────────────────────────────────────────────────────────────────────────────────────
  ⏵⏵ auto mode on (shift+tab to cycle) · ← 2 agents · ↓ to manage                     /rc

  ⏺ main
  ◯ general-purpose  Editing interruption defaults in main.py                  6m 54s · ↓ 134.9k tokens
  ◯ general-purpose  P9: widget design overhaul                                    14s · ↓ 37.6k tokens
"#;
        let sub = detect_subagent_running(pane);
        assert_eq!(
            sub.as_deref(),
            Some("Editing interruption defaults in main.py (6m 54s) +1 more")
        );
    }

    #[test]
    fn detects_waiting_for_background_agent_header_alone() {
        let pane = "✻ Waiting for 1 background agent to finish\n❯ idle prompt";
        let sub = detect_subagent_running(pane);
        assert_eq!(
            sub.as_deref(),
            Some("Waiting for 1 background agent to finish")
        );
    }

    /// Prose about running background agents must not count as a work indicator.
    #[test]
    fn prose_about_background_agents_is_not_a_running_subagent() {
        let pane = include_str!("fixtures/antigravity_idle_prose_subagents.txt");
        assert_eq!(detect_subagent_running(pane), None);
        assert_eq!(detect_active_spinner(pane), None);
    }

    #[test]
    fn prose_mentioning_background_agents_never_counts() {
        assert_eq!(
            detect_subagent_running("Here is the status of the running background agents:"),
            None
        );
        assert_eq!(
            detect_subagent_running("I dispatched the background agents and they are running now"),
            None
        );
    }

    #[test]
    fn bare_count_status_line_still_counts() {
        assert_eq!(
            detect_subagent_running("3 background agents running").as_deref(),
            Some("Waiting for 3 background agents to finish")
        );
    }

    /// A live spinner overrides transcript-only waiting evidence.
    #[test]
    fn claude_pane_with_live_subagents_reads_running() {
        let pane = include_str!("fixtures/claude_running_subagents.txt");
        assert!(detect_subagent_running(pane).is_some());
        assert_eq!(
            detect_active_spinner(pane).as_deref(),
            Some("Waiting for 2 background agents to finish")
        );
        assert_eq!(detect_dialog(pane), None);
    }

    /// A completed spinner must not count as ongoing work.
    #[test]
    fn finished_turn_spinner_stamp_is_not_active() {
        let pane = include_str!("fixtures/claude_idle_done_spinner.txt");
        assert_eq!(detect_active_spinner(pane), None);
        assert_eq!(detect_subagent_running(pane), None);
    }

    /// Background-task prose in scrollback is not live activity.
    #[test]
    fn idle_antigravity_prompt_reads_neither_running_nor_dialog() {
        let pane = include_str!("fixtures/antigravity_idle_prompt.txt");
        assert_eq!(detect_subagent_running(pane), None);
        assert_eq!(detect_active_spinner(pane), None);
    }

    #[test]
    fn detects_streaming_spinner_without_done_stamp() {
        assert_eq!(
            detect_active_spinner("\u{273b} Thinking\u{2026} (12s \u{00b7} esc to interrupt)")
                .as_deref(),
            Some("Thinking\u{2026} (12s \u{00b7} esc to interrupt)")
        );
    }

    /// Boxless menus and eight-dot braille spinners must remain recognizable.
    #[test]
    fn antigravity_working_pane_reads_running() {
        let pane = include_str!("fixtures/antigravity_working_spinner.txt");
        assert_eq!(
            detect_active_spinner(pane).as_deref(),
            Some("Reading file...")
        );
        assert_eq!(detect_dialog(pane), None);
    }

    /// The eight-dot cycle Antigravity rotates through, each glyph on its own.
    #[test]
    fn every_braille_spinner_glyph_reads_as_working() {
        for glyph in [
            '\u{28fe}', '\u{28fd}', '\u{28fb}', '\u{28bf}', '\u{287f}', '\u{28df}', '\u{28ef}',
            '\u{28f7}',
        ] {
            let pane = format!("{glyph}  Understanding Task Parallelization...");
            assert_eq!(
                detect_active_spinner(&pane).as_deref(),
                Some("Understanding Task Parallelization..."),
                "glyph {glyph} did not read as a spinner"
            );
        }
    }

    /// A capture that lands between redraws loses the glyph but keeps the footer, which
    /// Antigravity prints only while a turn is in flight.
    #[test]
    fn antigravity_cancel_footer_alone_reads_as_working() {
        let pane = "\u{25cf} Bash(cargo test -p repomon-core)\nesc to cancel";
        assert_eq!(
            detect_active_spinner(pane).as_deref(),
            Some("turn in flight")
        );
    }

    /// Claude's folder-trust dialog carries "Enter to confirm \u{b7} Esc to cancel" as a key hint,
    /// which must not read as Antigravity's live footer.
    #[test]
    fn claude_confirm_hint_is_not_a_live_footer() {
        let pane = include_str!("fixtures/trust_prompt.txt");
        assert_eq!(detect_active_spinner(pane), None);
    }

    /// The operator could not type while a turn was running: Antigravity's prompt echo plus the
    /// first lines of its answer rendered as three answerable chips, so the composer was disabled
    /// with "Answer the prompt first". The pane is mid turn, so "esc to cancel" is on screen, and
    /// that alone used to satisfy the footer requirement. A real menu prints its navigation hints;
    /// a running turn does not.
    #[test]
    fn antigravity_answer_lines_mid_turn_are_not_an_answerable_dialog() {
        let pane = include_str!("fixtures/antigravity_suggestion_chips.txt");
        assert_eq!(
            detect_dialog(pane),
            None,
            "prompt echo and answer read as a dialog"
        );
        assert_eq!(detect_pending_prompt(pane), None);
        // The frame is still a running turn, which must keep working.
        assert!(
            detect_active_spinner(pane).is_some(),
            "mid turn should still read as running"
        );
    }

    /// What separates a real Antigravity prompt from that frame: both shipped dialogs print
    /// "Navigate" key hints under their options. Neither ordinary output nor a running turn does.
    #[test]
    fn real_antigravity_dialogs_are_distinguished_by_their_navigate_hints() {
        for (name, pane) in [
            (
                "permission",
                include_str!("fixtures/antigravity_permission_dialog.txt"),
            ),
            (
                "trust",
                include_str!("fixtures/antigravity_trust_dialog.txt"),
            ),
        ] {
            let dialog = detect_dialog(pane).unwrap_or_else(|| panic!("{name} no longer detected"));
            assert!(dialog.options.len() >= 2, "{name}");
            assert!(
                pane.lines().any(is_antigravity_menu_hint),
                "{name} fixture should carry the hint the detector now requires"
            );
        }
        // The hint is specific: a running turn's cancel row must not stand in for it.
        assert!(!is_antigravity_menu_hint(
            "esc to cancel                 Gemini 3.8 Flash · high"
        ));
        assert!(is_antigravity_menu_hint("  ↑/↓ Navigate · enter Confirm"));
    }
    /// Menu navigation hints must not make an active permission prompt look like scrollback.

    #[test]
    fn antigravity_permission_dialog_is_a_pending_prompt() {
        let pane = include_str!("fixtures/antigravity_permission_dialog.txt");
        let dialog = detect_dialog(pane).expect("permission dialog");
        assert_eq!(dialog.question, "Do you want to proceed?");
        assert_eq!(dialog.options.len(), 4);
        assert_eq!(dialog.options[0].text, "Yes");
        assert_eq!(dialog.options[3].text, "No");
        assert_eq!(dialog.selected, Some(0));
    }

    /// The same capture re-wrapped at 80 columns, the width the production tmux server usually
    /// runs. The long "(Persist to settings.json)" option wraps, which splits the contiguous
    /// option run the generic scan needs.
    #[test]
    fn antigravity_permission_dialog_survives_an_80_column_wrap() {
        let pane = include_str!("fixtures/antigravity_permission_dialog_80col.txt");
        let dialog = detect_dialog(pane).expect("permission dialog at 80 columns");
        assert_eq!(dialog.question, "Do you want to proceed?");
        assert_eq!(dialog.options.len(), 4);
        assert_eq!(dialog.options[3].text, "No");
    }

    /// Folder-trust choices can be unnumbered.
    #[test]
    fn antigravity_trust_dialog_is_a_pending_prompt() {
        let pane = include_str!("fixtures/antigravity_trust_dialog.txt");
        let dialog = detect_dialog(pane).expect("trust dialog");
        assert!(
            dialog.question.to_lowercase().contains("trust"),
            "unexpected question: {}",
            dialog.question
        );
        assert_eq!(dialog.options.len(), 2);
        assert_eq!(dialog.options[0].text, "Yes, I trust this folder");
    }

    /// A background shell task in the footer does not make the agent active.
    #[test]
    fn antigravity_background_task_ticking_is_still_idle() {
        let pane = include_str!("fixtures/antigravity_idle_background_task.txt");
        assert_eq!(detect_active_spinner(pane), None);
        assert_eq!(detect_subagent_running(pane), None);
        assert_eq!(detect_dialog(pane), None);
        assert_eq!(detect_quota_exhausted(pane), None);
    }

    /// An empty composer with shortcut hints indicates a finished turn.
    #[test]
    fn antigravity_finished_turn_reads_idle() {
        let pane = include_str!("fixtures/antigravity_idle_after_turn.txt");
        assert_eq!(detect_active_spinner(pane), None);
        assert_eq!(detect_dialog(pane), None);
    }

    /// A quota-exhausted Antigravity pane is idle, but "no output for 4m" hides why. Report the
    /// reset window so the sidebar can say what actually stopped the agent.
    #[test]
    fn antigravity_quota_error_is_reported_as_exhausted() {
        let pane = include_str!("fixtures/antigravity_quota_exhausted.txt");
        assert_eq!(
            detect_quota_exhausted(pane).as_deref(),
            Some("quota exhausted, resets in 2h 15m")
        );
        assert_eq!(detect_active_spinner(pane), None);
        assert_eq!(detect_dialog(pane), None);
    }

    #[test]
    fn parses_the_quota_reset_window_into_a_duration() {
        assert_eq!(
            parse_reset_duration("quota exhausted, resets in 2h 15m"),
            Some(chrono::Duration::hours(2) + chrono::Duration::minutes(15))
        );
        assert_eq!(
            parse_reset_duration("quota exhausted"),
            None,
            "an open-ended wall names no window to parse"
        );
    }

    /// Prose about quotas is not a quota wall, and neither is Claude's own usage-limit copy
    /// (which [`super::limit`] owns and auto-continues).
    #[test]
    fn quota_prose_and_claude_limits_are_not_antigravity_quota_walls() {
        assert_eq!(
            detect_quota_exhausted("I checked whether the individual quota reached its cap:"),
            None
        );
        assert_eq!(
            detect_quota_exhausted("Claude usage limit reached. Your limit will reset at 3:00 PM."),
            None
        );
    }

    #[test]
    fn ignores_finished_subagents() {
        let pane = r#"
⏺ Agent "P7: site content ingestion packet" finished · 14m 22s
⏺ All tasks completed
❯ 
"#;
        assert_eq!(detect_subagent_running(pane), None);
    }

    #[test]
    fn fingerprint_is_stable_and_tracks_what_is_asked() {
        let pane = "╭──────────────────────────────╮\n\
                    │ Bash command                 │\n\
                    │                              │\n\
                    │   ls                         │\n\
                    │                              │\n\
                    │ Do you want to proceed?      │\n\
                    │ ❯ 1. Yes                     │\n\
                    │   2. No                      │\n\
                    ╰──────────────────────────────╯";
        let a = detect_dialog(pane).unwrap();
        assert_eq!(a.fingerprint.len(), 32);
        assert!(
            a.fingerprint
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(a.fingerprint, a.compute_fingerprint());
        // The same pane always gives the same fingerprint.
        assert_eq!(detect_dialog(pane).unwrap().fingerprint, a.fingerprint);

        // Same title and question, different command: a different dialog.
        let b = detect_dialog(&pane.replace("  ls  ", "  id  ")).unwrap();
        assert_eq!(a.summary(), b.summary());
        assert_ne!(a.fingerprint, b.fingerprint);

        // Moving the cursor does not change what is asked.
        let mut moved = a.clone();
        moved.selected = Some(1);
        assert_eq!(moved.compute_fingerprint(), a.fingerprint);

        // Text moved from one field into another changes it.
        let mut shifted = a.clone();
        shifted.body.clear();
        shifted.context.push("ls".into());
        assert_ne!(shifted.compute_fingerprint(), a.fingerprint);
    }

    #[test]
    fn fingerprint_serializes_and_old_payloads_still_parse() {
        let d = detect_dialog(include_str!("fixtures/claude_permission_prompt.txt")).unwrap();
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["fingerprint"], serde_json::json!(d.fingerprint));
        let mut old = v.clone();
        old.as_object_mut().unwrap().remove("fingerprint");
        let back: PendingDialog = serde_json::from_value(old).unwrap();
        assert_eq!(back.fingerprint, "");
    }
}
