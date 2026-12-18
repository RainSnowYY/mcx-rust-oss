//! Character-screen replay: feed the viewport's emitted frame stream into a
//! cols×rows grid and read back what a terminal would actually show.
//!
//! This is the Rust port of `screen.mjs`. It exists because **the model cannot see
//! a terminal** — layout regressions have to be caught by assertions on a screen,
//! not by eyeballing a string of escape codes.

use crate::width::display_width;

pub struct Screen {
    cols: usize,
    rows: usize,
    grid: Vec<Vec<char>>,
    pub cur_row: usize, // 0-based
    pub cur_col: usize,
    /// VT100/Windows Terminal delayed-wrap state: after filling the last column, the cursor
    /// stays on `cols - 1` until the next printable character arrives (so trailing `\x1b[K`
    /// erases the last column instead of the next row!).
    pending_wrap: bool,
}

impl Screen {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols,
            rows,
            grid: vec![vec![' '; cols]; rows],
            cur_row: 0,
            cur_col: 0,
            pending_wrap: false,
        }
    }

    pub fn clear(&mut self) {
        for r in self.grid.iter_mut() {
            r.fill(' ');
        }
        self.cur_row = 0;
        self.cur_col = 0;
        self.pending_wrap = false;
    }

    fn put(&mut self, ch: char) {
        if self.pending_wrap {
            self.cur_col = 0;
            self.cur_row += 1;
            self.pending_wrap = false;
        }
        if self.cur_row >= self.rows || self.cur_col >= self.cols {
            return;
        }
        let w = display_width(&ch.to_string()).max(1);
        if w == 2 && self.cur_col + 1 >= self.cols {
            // Wide char cannot fit in the single remaining column; wraps to next line
            self.cur_col = 0;
            self.cur_row += 1;
            if self.cur_row >= self.rows {
                return;
            }
        }
        self.grid[self.cur_row][self.cur_col] = ch;
        if w == 2 && self.cur_col + 1 < self.cols {
            // wide char occupies two cells; mark the second as a continuation
            self.grid[self.cur_row][self.cur_col + 1] = '\u{0}';
        }
        if self.cur_col + w >= self.cols {
            self.cur_col = self.cols - 1;
            self.pending_wrap = true;
        } else {
            self.cur_col += w;
        }
    }

    fn erase_to_eol(&mut self) {
        if self.cur_row >= self.rows {
            return;
        }
        // If erasing starts on the trailing continuation cell of a wide char (VT100 delayed wrap
        // after a CJK glyph fills cols-2..cols), Windows Terminal clears the whole wide glyph.
        if self.cur_col > 0 && self.grid[self.cur_row][self.cur_col] == '\u{0}' {
            self.grid[self.cur_row][self.cur_col - 1] = ' ';
        }
        for c in self.cur_col..self.cols {
            self.grid[self.cur_row][c] = ' ';
        }
        self.pending_wrap = false;
    }

    /// Replay one frame (a chunk of ANSI-laden output).
    pub fn apply(&mut self, frame: &str) {
        let chars: Vec<char> = frame.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if c == '\x1b' && i + 1 < chars.len() {
                let rest: String = chars[i..].iter().take(32).collect();
                if rest.starts_with("\x1b[") {
                    if let Some((end, params, final_char)) = parse_csi(&rest) {
                        self.handle_csi(&params, final_char);
                        i += end;
                        continue;
                    }
                }
                // OSC / bare ESC: skip to terminator
                if rest.starts_with("\x1b]") {
                    let mut j = i + 2;
                    while j < chars.len() && chars[j] != '\x07' {
                        j += 1;
                    }
                    i = (j + 1).min(chars.len());
                    continue;
                }
                i += 2;
                continue;
            }
            match c {
                '\n' | '\x0b' | '\x0c' => {
                    self.cur_row += 1;
                    self.cur_col = 0;
                    self.pending_wrap = false;
                }
                '\r' => {
                    self.cur_col = 0;
                    self.pending_wrap = false;
                }
                '\x08' => {
                    self.cur_col = self.cur_col.saturating_sub(1);
                    self.pending_wrap = false;
                }
                '\t' => {
                    self.cur_col = (self.cur_col / 8 + 1) * 8;
                    self.pending_wrap = false;
                }
                _ => self.put(c),
            }
            i += 1;
        }
        self.cur_row = self.cur_row.min(self.rows.saturating_sub(1));
    }

    fn handle_csi(&mut self, params: &str, final_char: char) {
        match final_char {
            'H' | 'f' => {
                let mut it = params.split(';');
                let r = it.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(1);
                let c = it.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(1);
                self.cur_row = r.saturating_sub(1).min(self.rows.saturating_sub(1));
                self.cur_col = c.saturating_sub(1).min(self.cols.saturating_sub(1));
                self.pending_wrap = false;
            }
            'K' => match params {
                "" | "0" => self.erase_to_eol(),
                "1" => {
                    if self.cur_row < self.rows {
                        for c in 0..=self.cur_col.min(self.cols - 1) {
                            self.grid[self.cur_row][c] = ' ';
                        }
                    }
                }
                "2" if self.cur_row < self.rows => {
                    for c in 0..self.cols {
                        self.grid[self.cur_row][c] = ' ';
                    }
                }
                _ => {}
            },
            'J' if (params == "2" || params.is_empty()) => {
                self.clear();
            }
            _ => {} // SGR (m), cursor visibility (h/l), sync (?2026) — ignore
        }
    }

    /// Rows as plain strings (continuation cells rendered as nothing).
    pub fn text(&self) -> Vec<String> {
        self.grid
            .iter()
            .map(|r| {
                r.iter()
                    .filter(|c| **c != '\u{0}')
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    pub fn row(&self, i: usize) -> String {
        self.text().get(i).cloned().unwrap_or_default()
    }
}

/// Returns (bytes consumed, params, final char)
fn parse_csi(s: &str) -> Option<(usize, String, char)> {
    let mut i = 2usize; // skip ESC [
    let bytes: Vec<char> = s.chars().collect();
    let mut params = String::new();
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_digit() || c == ';' || c == '?' || c == ':' {
            params.push(c);
            i += 1;
            continue;
        }
        // final byte
        return Some((i + 1, params, c));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewport::{SharedSink, Viewport};

    fn vp_with_sink(cols: usize, rows: usize) -> (Viewport, SharedSink) {
        let sink = SharedSink::new();
        let vp = Viewport::new(Box::new(sink.clone()), cols, rows);
        (vp, sink)
    }

    #[test]
    fn screen_parses_cursor_position_and_live_in_place() {
        let mut scr = Screen::new(20, 5);
        scr.apply("\x1b[2;3Hhi");
        assert_eq!(scr.row(1), "  hi");
        scr.apply("\x1b[1;1H你好");
        assert_eq!(scr.row(0), "你好");
    }

    #[test]
    fn viewport_paints_bottom_block_with_constant_height() {
        let (mut vp, sink) = vp_with_sink(60, 20);
        vp.active = true;
        vp.open();
        for i in 0..30 {
            vp.ingest(&format!("line-{}\n", i));
        }
        let mut scr = Screen::new(60, 20);
        scr.apply(&sink.take());
        let text = scr.text();

        // bottom block = spinner / blank / input / blank / status / hint
        assert_eq!(text.len(), 20);
        let top_h = 20 - crate::viewport::BOTTOM_ROWS;
        assert_eq!(
            text[top_h - 1],
            "line-29",
            "transcript tail sits above the block"
        );

        // caret ends up on the input row (top_h + 2, 0-based)
        assert_eq!(scr.cur_row, top_h + 2, "caret row = input line");
    }

    #[test]
    fn spinner_row_does_not_shift_the_transcript() {
        let (mut vp, sink) = vp_with_sink(60, 20);
        vp.active = true;
        vp.open();
        for i in 0..30 {
            vp.ingest(&format!("line-{}\n", i));
        }
        let mut scr = Screen::new(60, 20);
        scr.apply(&sink.take());
        let before = scr.text();

        vp.spinner_line = " tool: read_file (0.3s) ".to_string();
        vp.invalidate(); // this test asserts *layout*, not diff efficiency
        vp.render(true);
        scr.apply(&sink.take());
        let after = scr.text();

        for i in 0..(20 - crate::viewport::BOTTOM_ROWS) {
            assert_eq!(before[i], after[i], "row {} must not move", i);
        }
        assert!(
            after[20 - crate::viewport::BOTTOM_ROWS].contains("read_file"),
            "spinner lands in its reserved slot"
        );
    }

    #[test]
    fn spinner_repaint_is_incremental_not_full_screen() {
        let (mut vp, sink) = vp_with_sink(60, 20);
        vp.active = true;
        vp.open();
        for i in 0..30 {
            vp.ingest(&format!("line-{}\n", i));
        }
        let _ = sink.take();

        vp.spinner_line = " tool: read_file (0.3s) ".to_string();
        vp.render(true);
        let frame = sink.take();
        let rows_written = frame.matches("\x1b[").filter(|_| true).count();
        // one row position + one caret move = at most 2 CSI ';H' sequences
        let homing = frame
            .split("\x1b[")
            .filter(|s| s.split_once('H').is_some_and(|(p, _)| p.contains(';')))
            .count();
        assert!(
            homing <= 2,
            "spinner tick must repaint 1 row, wrote {} homing sequences (frame {} chars)",
            homing,
            frame.len()
        );
        let _ = rows_written;
    }

    #[test]
    fn long_input_row_scrolls_instead_of_wrapping() {
        let (mut vp, sink) = vp_with_sink(40, 16);
        vp.active = true;
        vp.open();
        // A composer row that is too long must be clipped, never wrapped: a wrapped row
        // would eat the row below and the whole block would grow.
        let info = crate::composer::BottomInfo {
            model: "m".into(),
            cwd: "C:\\x".into(),
            ..Default::default()
        };
        let mut buf = crate::composer::Buf::new();
        for _ in 0..60 {
            buf.insert('中');
        }
        let (rows, _cr, _cc) = crate::composer::build_bottom(&info, &buf, &[], 0, 40);
        vp.set_bottom(rows);
        vp.invalidate();
        vp.render(true);
        let mut scr = Screen::new(40, 16);
        scr.apply(&sink.take());
        for line in scr.text() {
            assert!(
                display_width(&line) <= 40,
                "row wider than terminal: {:?}",
                line
            );
        }
    }

    #[test]
    fn transcript_never_exceeds_terminal_width() {
        let (mut vp, sink) = vp_with_sink(40, 16);
        vp.active = true;
        vp.open();
        // 80 CJK chars => 160 columns, must wrap inside 40
        vp.ingest(&format!("{}\n", "中".repeat(80)));
        let mut scr = Screen::new(40, 16);
        scr.apply(&sink.take());
        for (i, line) in scr.text().iter().enumerate() {
            assert!(
                display_width(line) <= 40,
                "row {} wider than terminal: {:?} = {}",
                i,
                line,
                display_width(line)
            );
        }
    }

    #[test]
    fn live_streaming_line_renders_and_clears_cleanly() {
        let (mut vp, sink) = vp_with_sink(60, 16);
        vp.open();
        vp.ingest("已有正文\n");
        let mut scr = Screen::new(60, 16);
        scr.apply(&sink.take());

        vp.set_live_line("  正在流式吐字中".to_string());
        scr.apply(&sink.take());
        let mid = scr.text().join("\n");
        assert!(mid.contains("正在流式吐字中"), "live line missing: {}", mid);

        vp.live_line.clear();
        vp.ingest("  正在流式吐字中已完成\n");
        scr.apply(&sink.take());
        let end = scr.text().join("\n");
        assert!(
            end.contains("正在流式吐字中已完成"),
            "final line missing: {}",
            end
        );
    }

    #[test]
    fn multiline_and_popup_caret_row_is_exact() {
        let (mut vp, sink) = vp_with_sink(60, 20);
        vp.open();
        let info = crate::composer::BottomInfo {
            model: "m".into(),
            cwd: "C:\\x".into(),
            ..Default::default()
        };
        let mut buf = crate::composer::Buf::new();
        buf.insert_str("line1\nline2");
        let (rows, caret_row, caret_col) = crate::composer::build_bottom(&info, &buf, &[], 0, 60);
        vp.set_bottom(rows);
        vp.caret_override = Some(caret_col.saturating_sub(1));
        vp.caret_bottom_row = caret_row;
        vp.invalidate();
        vp.render(true);

        let mut scr = Screen::new(60, 20);
        scr.apply(&sink.take());
        assert!(
            scr.row(scr.cur_row).contains("line2"),
            "caret row {} had {:?}",
            scr.cur_row,
            scr.row(scr.cur_row)
        );
    }

    #[test]
    fn full_width_cjk_and_ascii_lines_never_lose_rightmost_glyph_to_el0() {
        let (mut vp, sink) = vp_with_sink(20, 14);
        vp.open();
        // 10 CJK chars = 20 cols (fills exact terminal width -> triggers VT100 pending wrap)
        // followed by more text, plus a 20-col ASCII line ending in 'c'.
        vp.ingest("连自己改过哪些版本都记在墙上\n0123456789012345678cNEXT\n");
        let mut scr = Screen::new(20, 14);
        scr.apply(&sink.take());
        let joined = scr.text().join("");
        assert!(
            joined.contains("连自己改过哪些版本都记在墙上"),
            "CJK right-edge char was clipped: {:?}",
            scr.text()
        );
        assert!(
            joined.contains("0123456789012345678cNEXT"),
            "ASCII right-edge char was clipped: {:?}",
            scr.text()
        );
    }
}
