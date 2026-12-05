//! Maintains the authoritative vt100 screen and scrollback for capture, cursor, size, and initial
//! byte-stream replay.

/// Scrollback depth. vt100 keeps every history row at the pane's full width, about 36 bytes per
/// cell, so the 50,000 rows tmux keeps came to some 400 MB per agent at 220 columns. The deepest
/// reader asks for 2,000 lines (the TUI's scrollback view and the spawn checks), so this keeps
/// two and a half times that, about 40 MB at 220 columns.
pub const HISTORY_LIMIT: usize = 5_000;

/// The most scrollback any caller requests through `capture`.
#[cfg(test)]
const DEEPEST_CAPTURE: usize = 2_000;

/// Stores the terminal screen with protocol-order geometry (columns before rows), adapting vt100’s
/// opposite order internally.
pub struct Screen {
    parser: vt100::Parser,
}

impl Screen {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            parser: vt100::Parser::new(rows, cols, HISTORY_LIMIT),
        }
    }

    /// Feed raw PTY output bytes.
    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    /// Parity with `tmux capture-pane -e -p [-S -lines]`: up to `lines` rows of scrollback,
    /// then every visible row, joined with `\n`, each row carrying its inline SGR escapes.
    pub fn capture(&mut self, lines: Option<u32>) -> String {
        let (_, cols) = self.parser.screen().size();
        let mut out: Vec<String> = Vec::new();
        if let Some(want) = lines {
            // Clamp to the scrollback actually available (set_scrollback clamps for us).
            self.parser.set_scrollback(usize::MAX);
            let avail = self.parser.screen().scrollback();
            let take = (want as usize).min(avail);
            // At offset k the top visible row is the row k above the live top: walking k from
            // `take` down to 1 yields the history rows oldest-first, ending flush against the
            // live screen.
            for k in (1..=take).rev() {
                self.parser.set_scrollback(k);
                let row = self
                    .parser
                    .screen()
                    .rows_formatted(0, cols)
                    .next()
                    .unwrap_or_default();
                out.push(String::from_utf8_lossy(&row).into_owned());
            }
        }
        self.parser.set_scrollback(0);
        for row in self.parser.screen().rows_formatted(0, cols) {
            out.push(String::from_utf8_lossy(&row).into_owned());
        }
        out.join("\n")
    }

    /// `(col, row, visible)`, 0-based - parity with `#{cursor_x}/#{cursor_y}/#{cursor_flag}`.
    pub fn cursor(&self) -> (u16, u16, bool) {
        let screen = self.parser.screen();
        let (row, col) = screen.cursor_position();
        (col, row, !screen.hide_cursor())
    }

    /// `(cols, rows)` - parity with `#{pane_width}/#{pane_height}`.
    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (cols, rows)
    }

    /// Whether the child is on the alternate screen - parity with `#{alternate_on}`.
    pub fn alternate_on(&self) -> bool {
        self.parser.screen().alternate_screen()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.parser.set_size(rows, cols);
    }

    /// The `subscribe_bytes` first frame: bytes that recreate the current terminal state
    /// (contents, attributes, cursor, input modes) from scratch on an empty emulator.
    pub fn replay(&self) -> Vec<u8> {
        self.parser.screen().state_formatted()
    }

    /// Bytes that bring an emulator holding *stale* state to the current terminal state, for a
    /// byte subscriber that fell behind and lost output.
    ///
    /// [`Screen::replay`] is only guaranteed on an empty emulator: it never switches screen
    /// buffers and writes mouse modes only when they are on, so applied to an emulator that
    /// missed a buffer switch or still holds a mouse mode it would paint the wrong buffer or
    /// leave the mode set. The prefix below first puts the stale emulator into the state a fresh
    /// one starts in, and names the buffer explicitly; the replay then converges as documented.
    pub fn resync(&self) -> Vec<u8> {
        let screen = self.parser.screen();
        let mut out = Vec::new();
        out.extend_from_slice(RESYNC_RESET);
        out.extend_from_slice(if screen.alternate_screen() {
            b"\x1b[?1049h"
        } else {
            b"\x1b[?1049l"
        });
        out.extend_from_slice(&screen.state_formatted());
        out
    }
}

/// Returns an emulator to its power-on modes without touching its contents or scrollback:
/// soft reset (margins, origin and insert modes, character sets, attributes), autowrap on, and
/// every mouse tracking mode and encoding off.
const RESYNC_RESET: &[u8] =
    b"\x1b[!p\x1b[?7h\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_limit_covers_the_deepest_capture_with_room_to_spare() {
        const { assert!(HISTORY_LIMIT >= 2 * DEEPEST_CAPTURE) };
    }

    /// The deepest capture still gets all it asks for, and what is kept stops at the limit.
    #[test]
    fn scrollback_is_capped_but_still_serves_the_deepest_capture() {
        // As tall as the history: vt100 0.15.2 subtracts the scrollback offset from the row
        // count when rendering, which overflows in a debug build once the offset passes the
        // pane height. Release builds wrap and render correctly; this keeps the test about the
        // limit rather than about that.
        let rows = HISTORY_LIMIT as u16;
        let mut s = Screen::new(40, rows);
        for i in 0..2 * HISTORY_LIMIT + 1_000 {
            s.process(format!("line {i}\r\n").as_bytes());
        }
        let deep = s.capture(Some(DEEPEST_CAPTURE as u32));
        assert_eq!(deep.split('\n').count(), DEEPEST_CAPTURE + HISTORY_LIMIT);
        let all = s.capture(Some(u32::MAX));
        assert_eq!(all.split('\n').count(), 2 * HISTORY_LIMIT);
    }

    #[test]
    fn capture_renders_visible_rows() {
        let mut s = Screen::new(80, 24);
        s.process(b"hello\r\nworld");
        let text = s.capture(None);
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines.len(), 24, "one line per visible row");
        assert_eq!(lines[0], "hello");
        assert_eq!(lines[1], "world");
    }

    #[test]
    fn capture_preserves_sgr_escapes() {
        let mut s = Screen::new(80, 24);
        s.process(b"\x1b[31mred\x1b[0m plain");
        let text = s.capture(None);
        assert!(text.contains("red"), "text survives: {text:?}");
        assert!(text.contains('\x1b'), "escapes included: {text:?}");
    }

    #[test]
    fn capture_with_lines_prepends_scrollback() {
        let mut s = Screen::new(80, 24);
        for i in 0..30 {
            s.process(format!("line-{i}\r\n").as_bytes());
        }
        // 31 rows used (trailing prompt row) on a 24-row screen → 7 rows of scrollback.
        let visible = s.capture(None);
        assert!(
            !visible.contains("line-0"),
            "line-0 scrolled out: {visible:?}"
        );

        let with_history = s.capture(Some(10));
        let lines: Vec<&str> = with_history.split('\n').collect();
        assert_eq!(lines.len(), 24 + 7, "clamped to available scrollback");
        assert_eq!(lines[0], "line-0");
        assert_eq!(lines[6], "line-6");
        assert_eq!(
            lines[7], "line-7",
            "visible screen follows history seamlessly"
        );

        // Asking for less history than available takes the newest rows.
        let two = s.capture(Some(2));
        let lines: Vec<&str> = two.split('\n').collect();
        assert_eq!(lines.len(), 26);
        assert_eq!(lines[0], "line-5");
    }

    #[test]
    fn capture_after_scrollback_read_leaves_view_at_bottom() {
        let mut s = Screen::new(80, 24);
        for i in 0..30 {
            s.process(format!("line-{i}\r\n").as_bytes());
        }
        let _ = s.capture(Some(5));
        // A later plain capture must see the live (bottom) view, not a scrolled one.
        let visible = s.capture(None);
        assert!(
            visible.contains("line-29"),
            "back at the live view: {visible:?}"
        );
    }

    #[test]
    fn cursor_tracks_position_and_visibility() {
        let mut s = Screen::new(80, 24);
        s.process(b"abc");
        assert_eq!(s.cursor(), (3, 0, true), "(col, row, visible)");
        s.process(b"\x1b[?25l");
        assert!(!s.cursor().2, "hidden cursor reports visible=false");
        s.process(b"\x1b[?25h\x1b[5;11H");
        assert_eq!(s.cursor(), (10, 4, true), "0-based col/row");
    }

    #[test]
    fn size_and_resize() {
        let mut s = Screen::new(220, 50);
        assert_eq!(s.size(), (220, 50), "(cols, rows)");
        s.resize(100, 30);
        assert_eq!(s.size(), (100, 30));
        assert_eq!(s.capture(None).split('\n').count(), 30);
    }

    #[test]
    fn alternate_screen_tracking() {
        let mut s = Screen::new(80, 24);
        assert!(!s.alternate_on());
        s.process(b"\x1b[?1049h");
        assert!(s.alternate_on(), "smcup enters the alternate screen");
        s.process(b"\x1b[?1049l");
        assert!(!s.alternate_on(), "rmcup leaves it");
    }

    #[test]
    fn replay_reproduces_screen_on_a_fresh_emulator() {
        let mut s = Screen::new(80, 24);
        s.process(b"\x1b[2;3H\x1b[1;32mgreen bold\x1b[0m\r\ntail");
        let replay = s.replay();

        let mut fresh = vt100::Parser::new(24, 80, 0);
        fresh.process(&replay);
        let (orig, copy) = (s.parser.screen(), fresh.screen());
        assert_eq!(copy.contents(), orig.contents(), "text converges");
        assert_eq!(
            copy.cursor_position(),
            orig.cursor_position(),
            "cursor converges"
        );
        assert_eq!(
            copy.cell(1, 2).unwrap().fgcolor(),
            orig.cell(1, 2).unwrap().fgcolor(),
            "attributes converge"
        );
    }

    /// Everything a subscriber's emulator must agree on after a resync.
    fn assert_converged(host: &Screen, stale: &vt100::Parser) {
        let (orig, copy) = (host.parser.screen(), stale.screen());
        assert_eq!(copy.contents(), orig.contents(), "text converges");
        assert_eq!(
            copy.cursor_position(),
            orig.cursor_position(),
            "cursor converges"
        );
        assert_eq!(
            copy.alternate_screen(),
            orig.alternate_screen(),
            "screen buffer converges"
        );
        assert_eq!(copy.hide_cursor(), orig.hide_cursor(), "cursor visibility");
        assert_eq!(
            copy.mouse_protocol_mode(),
            orig.mouse_protocol_mode(),
            "mouse mode converges"
        );
        assert_eq!(
            copy.mouse_protocol_encoding(),
            orig.mouse_protocol_encoding(),
            "mouse encoding converges"
        );
        assert_eq!(
            copy.bracketed_paste(),
            orig.bracketed_paste(),
            "bracketed paste converges"
        );
        assert_eq!(
            copy.application_cursor(),
            orig.application_cursor(),
            "cursor key mode converges"
        );
    }

    #[test]
    fn resync_converges_a_stale_emulator_that_missed_leaving_the_alternate_screen() {
        // The subscriber last saw a full-screen TUI with mouse tracking on and the cursor hidden.
        let mut stale = vt100::Parser::new(24, 80, 0);
        stale.process(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[?25l\x1b[?2004hold tui frame");
        // The host has since left the TUI and printed at the shell; the subscriber lost all of it.
        let mut host = Screen::new(80, 24);
        host.process(b"$ cargo build\r\n\x1b[32mFinished\x1b[0m\r\n$ ");
        assert!(stale.screen().alternate_screen());
        assert!(!host.alternate_on());

        stale.process(&host.resync());
        assert_converged(&host, &stale);
    }

    #[test]
    fn resync_converges_a_stale_emulator_that_missed_entering_the_alternate_screen() {
        let mut stale = vt100::Parser::new(24, 80, 0);
        stale.process(b"$ vim notes.txt\r\n");
        let mut host = Screen::new(80, 24);
        host.process(b"$ vim notes.txt\r\n\x1b[?1049h\x1b[?1000h\x1b[?25l\x1b[3;5H~ notes");
        assert!(!stale.screen().alternate_screen());

        stale.process(&host.resync());
        assert_converged(&host, &stale);
    }

    #[test]
    fn resync_matches_replay_on_a_fresh_emulator() {
        // A resync must never be worse than the first frame: on an empty emulator both converge.
        let mut host = Screen::new(80, 24);
        host.process(b"\x1b[2;3H\x1b[1;32mgreen bold\x1b[0m\r\ntail\x1b[?2004h");
        let mut via_resync = vt100::Parser::new(24, 80, 0);
        via_resync.process(&host.resync());
        assert_converged(&host, &via_resync);
        assert!(host.resync().ends_with(&host.replay()));
    }
}
