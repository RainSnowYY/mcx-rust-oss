//! Alt-screen viewport with **diff rendering** and live streaming preview line.
//!
//! Port of the JS `ui.mjs` `Viewport` class. Layout parity rules (all bought with bugs):
//!
//! 1. **The spinner row always exists** (empty when idle). It used to only appear while a
//!    tool ran, which changed the bottom height and shifted the whole transcript by a line.
//! 2. **Rendering is diffed.** Repainting every row on each 75 ms spinner tick is visible
//!    flicker in Windows Terminal / conhost.
//! 3. **A full repaint happens every 10 s anyway.** Diffing cannot self-heal a row that
//!    was mis-measured once; the misalignment would stay on screen forever.

use crate::theme::DIM;
use crate::width::{display_width, sanitize_single_line, truncate_ansi_keep, wrap_line};
use std::io::Write;

pub const SYNC_START: &str = "\x1b[?2026h";
pub const SYNC_END: &str = "\x1b[?2026l";
pub const HIDE_CURSOR: &str = "\x1b[?25l";
pub const SHOW_CURSOR: &str = "\x1b[?25h";
pub const RESET: &str = "\x1b[0m";

/// Rows the composer always contributes: empty bar / input / empty bar / status / hint.
pub const COMPOSER_ROWS: usize = 5;
/// Spinner row that always sits on top of the composer block.
pub const SPINNER_ROWS: usize = 1;
/// Kept for tests/compat: total fixed height when idle.
pub const BOTTOM_ROWS: usize = COMPOSER_ROWS + SPINNER_ROWS;

const NORMAL_STATUS_WORDS: &[&str] = &[
    "Distilling...",
    "Crystallizing...",
    "Untangling...",
    "Sharpening edges...",
    "Calibrating...",
    "Thinking in Rust...",
    "Connecting dots...",
];

const LONG_STATUS_WORDS: &[&str] = &[
    "Borrow-checking reality...",
    "Negotiating with entropy...",
    "Listening to silicon...",
    "Warming KV cache...",
    "Still cooking...",
];

const SPINNER_FRAMES: [char; 4] = ['×', '✕', '✖', '✕'];

const SPINNER_GRADIENT: [(u8, u8, u8); 4] = [
    (125, 196, 228), // ice blue
    (150, 180, 233),
    (175, 164, 238),
    (198, 149, 242), // soft lavender
];

/// Strictly 1-cell breathing dot sequence for live reasoning preview (clean on Windows Terminal CJK fonts).
const BREATH_FRAMES: [char; 6] = ['·', '∙', '•', '●', '•', '∙'];

const BREATH_GRADIENT: [(u8, u8, u8); 6] = [
    (125, 196, 228), // ice blue
    (149, 180, 233),
    (174, 165, 238),
    (198, 149, 242), // soft lavender
    (174, 165, 238),
    (149, 180, 233),
];

const STREAM_FRAME_MS: u64 = 16;
const FULL_REPAINT_EVERY_SECS: u64 = 10;
const COPY_FLASH_MS: u128 = 1800;

/// Absolute position inside the wrapped transcript (`wrapped` + `live_wrapped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextPos {
    pub line: usize,
    pub col: usize,
}

/// Active mouse drag selection anchored to absolute wrapped transcript rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptSelection {
    pub anchor: TextPos,
    pub head: TextPos,
    pub dragging: bool,
}

impl TranscriptSelection {
    pub fn ordered(self) -> (TextPos, TextPos) {
        if (self.anchor.line, self.anchor.col) <= (self.head.line, self.head.col) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_non_empty(self) -> bool {
        self.anchor != self.head
    }
}

pub struct Viewport {
    out: Box<dyn Write + Send>,
    pub active: bool,

    raw_lines: Vec<String>,
    partial: String,
    wrapped: Vec<String>,
    /// Parallel to `wrapped`: `true` when the row is a soft-wrapped continuation of the
    /// preceding wrapped row (so copying a wrapped paragraph joins without fake `\n`).
    wrapped_is_cont: Vec<bool>,
    wrapped_width: usize,
    pub scroll_offset: usize,

    /// Unfinished streaming Markdown preview line (rendered below `wrapped` until `\n` arrives).
    pub live_line: String,
    /// True while the model's final-answer text is streaming (ice-teal breathing cursor active).
    pub stream_cursor_active: bool,
    /// Preview without the cursor; re-styled on each ticker breath without re-parsing markdown.
    stream_live_base: String,
    stream_cursor_t0: Option<std::time::Instant>,

    /// Always occupies one row (may be empty) — see rule 1.
    pub spinner_line: String,
    /// Composer block, rebuilt by the composer each frame.
    pub bottom: Vec<String>,
    /// Caret column (0-based) inside the bottom row.
    pub caret_override: Option<usize>,
    /// 0-based row index inside `self.bottom` where the caret sits (default 1 = first input row).
    pub caret_bottom_row: usize,
    /// 选择器 overlay：画在正文区上方，选完即消失（绝不 ingest 进正文）。
    pub overlay_choice: Option<Vec<String>>,
    /// 选择器激活时的物理光标覆盖 `(row_offset_in_overlay, col_1based)`，方便过滤框内中文输入法跟随。
    pub overlay_caret: Option<(usize, usize)>,
    /// Empty-screen MX splash rows (shown only while transcript is empty; cleared in 1 frame on first ingest).
    pub splash_rows: Option<Vec<String>>,

    /// What the agent is doing (`None` = idle). The ticker turns this into a spinner line.
    pub busy_label: Option<String>,
    pub busy_since: Option<std::time::Instant>,
    busy_seed: usize,
    /// Ephemeral single-line reasoning excerpt rendered with a 1-cell breathing glyph (never enters transcript).
    pub reasoning_preview: Option<String>,

    /// Active transcript drag selection (anchored to absolute wrapped row + display column).
    pub selection: Option<TranscriptSelection>,
    /// Brief status flash `(started_at, plain_label)` after auto-copying a transcript selection.
    copy_flash: Option<(std::time::Instant, String)>,

    painted_rows: Option<Vec<String>>,
    painted_w: usize,
    painted_h: usize,
    painted_caret: (usize, usize),
    last_full_paint: Option<std::time::Instant>,
    last_paint: Option<std::time::Instant>,
    dirty: bool,

    pub width: usize,
    pub height: usize,
}

impl Viewport {
    pub fn new(out: Box<dyn Write + Send>, width: usize, height: usize) -> Self {
        let mut bottom = Vec::with_capacity(COMPOSER_ROWS);
        bottom.resize(COMPOSER_ROWS, String::new());
        Self {
            out,
            active: false,
            raw_lines: Vec::new(),
            partial: String::new(),
            wrapped: Vec::new(),
            wrapped_is_cont: Vec::new(),
            wrapped_width: 0,
            scroll_offset: 0,
            live_line: String::new(),
            stream_cursor_active: false,
            stream_live_base: String::new(),
            stream_cursor_t0: None,
            spinner_line: String::new(),
            bottom,
            caret_override: None,
            caret_bottom_row: 1,
            overlay_choice: None,
            overlay_caret: None,
            splash_rows: None,
            busy_label: None,
            busy_since: None,
            busy_seed: 0,
            reasoning_preview: None,
            selection: None,
            copy_flash: None,
            painted_rows: None,
            painted_w: 0,
            painted_h: 0,
            painted_caret: (0, 0),
            last_full_paint: None,
            last_paint: None,
            dirty: false,
            width: width.max(20),
            height: height.max(10),
        }
    }

    fn write_all(&mut self, s: &str) {
        let _ = self.out.write_all(s.as_bytes());
        let _ = self.out.flush();
    }

    pub fn set_window_title(&mut self, title: &str) {
        let clean = sanitize_single_line(title);
        self.write_all(&format!("\x1b]0;{}\x07", clean));
    }

    pub fn open(&mut self) {
        if self.active {
            return;
        }
        self.active = true;
        self.raw_lines.clear();
        self.partial.clear();
        self.wrapped.clear();
        self.wrapped_is_cont.clear();
        self.live_line.clear();
        self.wrapped_width = 0;
        self.scroll_offset = 0;
        self.stream_cursor_active = false;
        self.stream_live_base.clear();
        self.stream_cursor_t0 = None;
        self.selection = None;
        self.copy_flash = None;
        self.painted_rows = None;
        self.write_all("\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[1;1H");
        self.render(false);
    }

    pub fn close(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        self.write_all(&format!("\x1b[?2004l{}{}\x1b[?1049l", SHOW_CURSOR, RESET));
    }

    pub fn clear_splash(&mut self) {
        self.splash_rows = None;
    }

    pub fn splash_avail_height(&mut self) -> usize {
        self.ensure_wrapped();
        let top_h = self.top_h();
        let used = self.wrapped.len() + self.live_wrapped().len();
        top_h.saturating_sub(used).max(1)
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.width = width.max(20);
        self.height = height.max(10);
        self.wrapped_width = 0;
        self.selection = None;
        if self.splash_rows.is_some() {
            let avail_h = self.splash_avail_height();
            self.splash_rows = Some(crate::splash::build_splash_rows(self.width, avail_h, 1.0));
        }
        self.painted_rows = None;
        self.render(true);
    }

    pub fn clear_transcript(&mut self) {
        self.raw_lines.clear();
        self.partial.clear();
        self.wrapped.clear();
        self.wrapped_is_cont.clear();
        self.live_line.clear();
        self.stream_cursor_active = false;
        self.stream_live_base.clear();
        self.stream_cursor_t0 = None;
        self.splash_rows = None;
        self.selection = None;
        self.copy_flash = None;
        self.scroll_offset = 0;
        self.painted_rows = None;
        self.render(true);
    }

    /// Update the live streaming preview line (cleared automatically when final line is ingested).
    pub fn set_live_line(&mut self, preview: String) {
        if self.live_line != preview {
            self.live_line = preview;
            self.render(true);
        }
    }

    /// Streaming final-answer preview with the soft ice-teal breathing cursor appended (`▍`).
    /// Keeps a standalone cursor even when the partial line is empty right after a `\n`.
    pub fn set_stream_live(&mut self, base: String) {
        if !self.stream_cursor_active || self.stream_cursor_t0.is_none() {
            self.stream_cursor_t0 = Some(std::time::Instant::now());
        }
        self.stream_cursor_active = true;
        self.stream_live_base = base;
        self.live_line = self.stream_cursor_rendered();
    }

    fn stream_cursor_rendered(&self) -> String {
        let ms = self
            .stream_cursor_t0
            .map(|t| t.elapsed().as_millis())
            .unwrap_or(0) as f32;
        // ~560 ms per slow breath, smooth raised-cosine pulse between #45D9FF and #5EC4FF.
        let phase = (ms % 560.0) / 560.0 * std::f32::consts::TAU;
        let wave = 0.5 - 0.5 * (phase.cos());
        let glyph = if crate::theme::supports_truecolor() {
            let r = (94.0 + (69.0 - 94.0) * wave).round() as u8;
            let g = (196.0 + (217.0 - 196.0) * wave).round() as u8;
            let b = 255u8;
            if wave < 0.28 {
                format!("{}\x1b[38;2;{};{};{}m▍{}", DIM, r, g, b, RESET)
            } else {
                format!("\x1b[38;2;{};{};{}m▍{}", r, g, b, RESET)
            }
        } else if wave < 0.5 {
            format!("{}▍{}", crate::theme::accent(), RESET)
        } else {
            format!("{}{}▍{}", crate::theme::inline_teal(), DIM, RESET)
        };
        format!("{}{}", self.stream_live_base, glyph)
    }

    /// Immediately drop the streaming preview + cursor (clean end-of-turn paint).
    pub fn clear_stream_live(&mut self) {
        self.stream_cursor_active = false;
        self.stream_live_base.clear();
        self.stream_cursor_t0 = None;
        self.live_line.clear();
    }

    /// Refresh only the cursor colour phase; repaints through the 60fps coalescer when it changes.
    pub fn tick_stream_cursor(&mut self) {
        if !self.stream_cursor_active {
            return;
        }
        let next = self.stream_cursor_rendered();
        if next != self.live_line {
            self.live_line = next;
            self.render(false);
        }
    }

    /// Feed rendered program output (`\n` separates lines) without immediately painting.
    /// Used by high-frequency streaming paths that coalesce multiple updates into one `render(false)`.
    pub fn ingest_deferred(&mut self, text: &str) {
        if !self.active || text.is_empty() {
            return;
        }
        let prev_len = self.wrapped.len();
        let w = self.width;
        let mut buf = String::new();
        buf.push_str(&self.partial);
        buf.push_str(text);

        let mut parts: Vec<&str> = buf.split('\n').collect();
        if let Some(tail) = parts.pop() {
            self.partial = tail.to_string();
        }
        for line in parts {
            let line = match line.rfind('\r') {
                Some(i) => &line[i + 1..],
                None => line,
            };
            self.raw_lines.push(line.to_string());
            if self.wrapped_width == w {
                let rows = wrap_line(line, w);
                for (i, r) in rows.into_iter().enumerate() {
                    self.wrapped.push(r);
                    self.wrapped_is_cont.push(i > 0);
                }
            }
        }

        const MAX_RAW: usize = 5000;
        if self.raw_lines.len() > MAX_RAW {
            let drop = self.raw_lines.len() - MAX_RAW;
            self.raw_lines.drain(0..drop);
            self.wrapped_width = 0;
            // Absolute line indices shifted after draining old rows; drop stale selection.
            self.selection = None;
        }

        if self.scroll_offset > 0 && self.wrapped_width == w {
            let added = self.wrapped.len().saturating_sub(prev_len);
            let max = self.max_scroll();
            self.scroll_offset = (self.scroll_offset + added).min(max);
        }
    }

    /// Feed rendered program output (`\n` separates lines) and paint immediately.
    pub fn ingest(&mut self, text: &str) {
        if !self.active || text.is_empty() {
            return;
        }
        self.ingest_deferred(text);
        self.render(true);
    }

    /// Replace the last committed transcript line in-place (used for compact folding of
    /// consecutive successful `computer` steps so long GUI runs don't flood the viewport).
    pub fn replace_last_raw_line(&mut self, line: String) {
        if !self.active {
            return;
        }
        if let Some(last) = self.raw_lines.last_mut() {
            *last = line;
            self.wrapped_width = 0;
            self.selection = None;
            self.render(true);
        } else {
            self.ingest(&format!("{}\n", line));
        }
    }

    fn ensure_wrapped(&mut self) {
        let w = self.width;
        if self.wrapped_width != w {
            let mut out = Vec::with_capacity(self.raw_lines.len());
            let mut cont = Vec::with_capacity(self.raw_lines.len());
            for l in &self.raw_lines {
                for (i, r) in wrap_line(l, w).into_iter().enumerate() {
                    out.push(r);
                    cont.push(i > 0);
                }
            }
            self.wrapped = out;
            self.wrapped_is_cont = cont;
            self.wrapped_width = w;
        }
    }

    fn block_rows(&self) -> Vec<String> {
        let mut rows = Vec::with_capacity(1 + self.bottom.len());
        rows.push(truncate_keep(&self.spinner_line, self.width));
        for r in &self.bottom {
            rows.push(truncate_keep(r, self.width));
        }
        rows
    }

    fn top_h(&self) -> usize {
        self.height.saturating_sub(1 + self.bottom.len()).max(1)
    }

    fn overlay_h(&self, top_h: usize) -> usize {
        self.overlay_choice
            .as_ref()
            .map(|m| m.len().min(top_h))
            .unwrap_or(0)
    }

    fn live_wrapped(&self) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        if !self.partial.is_empty() {
            for (i, r) in wrap_line(&self.partial, self.width).into_iter().enumerate() {
                out.push((r, i > 0));
            }
        }
        if !self.live_line.is_empty() {
            for (i, r) in wrap_line(&self.live_line, self.width).into_iter().enumerate() {
                out.push((r, i > 0));
            }
        }
        out
    }

    fn max_scroll(&mut self) -> usize {
        let top_h = self.top_h();
        let body_h = top_h.saturating_sub(self.overlay_h(top_h));
        self.ensure_wrapped();
        let total = self.wrapped.len() + self.live_wrapped().len();
        total.saturating_sub(body_h)
    }

    pub fn scroll_by(&mut self, delta: isize) {
        if !self.active {
            return;
        }
        let max = self.max_scroll();
        let cur = self.scroll_offset as isize;
        let next = (cur + delta).clamp(0, max as isize) as usize;
        if next != self.scroll_offset {
            self.scroll_offset = next;
            self.render(true);
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        if self.scroll_offset != 0 {
            self.scroll_offset = 0;
            self.render(true);
        }
    }

    /// Visible transcript body height (rows `0..body_h`, excluding overlay, spinner, and composer).
    pub fn body_height(&self) -> usize {
        let top_h = self.top_h();
        top_h.saturating_sub(self.overlay_h(top_h))
    }

    pub fn is_dragging_selection(&self) -> bool {
        self.selection.is_some_and(|s| s.dragging)
    }

    fn screen_to_text_pos(&mut self, col: usize, row: usize) -> Option<TextPos> {
        let body_h = self.body_height();
        if body_h == 0 {
            return None;
        }
        self.ensure_wrapped();
        let all_len = self.wrapped.len() + self.live_wrapped().len();
        if all_len == 0 {
            return None;
        }
        let max_scroll = all_len.saturating_sub(body_h);
        let eff_scroll = self.scroll_offset.min(max_scroll);
        let end_idx = all_len.saturating_sub(eff_scroll);
        let start_idx = end_idx.saturating_sub(body_h);
        let clamped_row = row.min(body_h - 1);
        let line = (start_idx + clamped_row).min(all_len - 1);
        // Dragging below the transcript body (into the composer) or past the last transcript
        // row selects through the end of the last visible transcript line instead of chopping it.
        let eff_col = if row >= body_h || start_idx + clamped_row >= all_len {
            self.width
        } else {
            col.min(self.width)
        };
        Some(TextPos { line, col: eff_col })
    }

    /// Start a transcript drag selection at 0-based screen `(col, row)`.
    /// Returns `false` if `(col, row)` is outside the transcript body (e.g. overlay or bottom bar).
    pub fn start_selection(&mut self, col: usize, row: usize) -> bool {
        if !self.active || row >= self.body_height() {
            if self.selection.is_some() {
                self.selection = None;
                self.render(true);
            }
            return false;
        }
        let Some(pos) = self.screen_to_text_pos(col, row) else {
            self.selection = None;
            return false;
        };
        self.selection = Some(TranscriptSelection {
            anchor: pos,
            head: pos,
            dragging: true,
        });
        self.render(true);
        true
    }

    /// Extend an active drag selection, auto-scrolling gently when dragging at the top/bottom edge.
    pub fn extend_selection(&mut self, col: usize, row: usize) {
        if !self.active || !self.is_dragging_selection() {
            return;
        }
        let prev_scroll = self.scroll_offset;
        let body_h = self.body_height();
        if body_h > 0 {
            let max = self.max_scroll();
            if row == 0 && self.scroll_offset < max {
                self.scroll_offset += 1;
            } else if row + 1 >= body_h && self.scroll_offset > 0 {
                self.scroll_offset -= 1;
            }
        }
        let scrolled = self.scroll_offset != prev_scroll;
        if let Some(pos) = self.screen_to_text_pos(col, row) {
            let mut changed = scrolled;
            if let Some(sel) = self.selection.as_mut() {
                if sel.head != pos {
                    sel.head = pos;
                    changed = true;
                }
            }
            if changed {
                self.render(false);
            }
        }
    }

    /// Scroll transcript by `delta` lines; if a drag selection is active, also extend `head`
    /// so cross-screen wheel-while-selecting works seamlessly.
    pub fn scroll_with_selection(&mut self, delta: isize, col: usize, row: usize) {
        if !self.active {
            return;
        }
        let max = self.max_scroll();
        let cur = self.scroll_offset as isize;
        let next = (cur + delta).clamp(0, max as isize) as usize;
        let moved = next != self.scroll_offset;
        self.scroll_offset = next;
        let mut sel_updated = false;
        if self.is_dragging_selection() {
            if let Some(pos) = self.screen_to_text_pos(col, row) {
                if let Some(sel) = self.selection.as_mut() {
                    if sel.head != pos {
                        sel.head = pos;
                        sel_updated = true;
                    }
                }
            }
        }
        if moved || sel_updated {
            self.render(true);
        }
    }

    /// Finish an active drag gesture. Keeps a non-empty selection highlighted (no auto-copy);
    /// a plain click without dragging clears any existing selection. Returns `true` if a
    /// non-empty selection remains highlighted.
    pub fn finish_selection(&mut self, col: usize, row: usize) -> bool {
        let Some(mut sel) = self.selection else {
            return false;
        };
        if !sel.dragging {
            self.selection = None;
            self.render(true);
            return false;
        }
        if let Some(pos) = self.screen_to_text_pos(col, row) {
            sel.head = pos;
        }
        sel.dragging = false;
        if !sel.is_non_empty() {
            self.selection = None;
            self.render(true);
            return false;
        }
        self.selection = Some(sel);
        self.render(true);
        true
    }

    /// Extract the currently highlighted transcript selection (if non-empty) and clear the
    /// highlight. Called on explicit copy (`Ctrl+C`), never automatically on mouse release.
    pub fn take_selected_text(&mut self) -> Option<(String, usize)> {
        let sel = self.selection?;
        if !sel.is_non_empty() {
            self.selection = None;
            self.render(true);
            return None;
        }
        let text = self.extract_selected_text(sel);
        self.selection = None;
        self.render(true);
        if text.is_empty() {
            return None;
        }
        let lines = text.lines().count().max(1);
        Some((text, lines))
    }

    pub fn clear_selection(&mut self) {
        if self.selection.take().is_some() {
            self.render(true);
        }
    }

    /// Extract clean plain text (ANSI stripped, trailing spaces trimmed per logical line,
    /// soft-wrapped continuation rows rejoined without fake `\n`) for `sel`.
    pub fn extract_selected_text(&mut self, sel: TranscriptSelection) -> String {
        self.ensure_wrapped();
        let live = self.live_wrapped();
        let base_len = self.wrapped.len();
        let all_len = base_len + live.len();
        if all_len == 0 {
            return String::new();
        }
        let (start, end) = sel.ordered();
        let first_line = start.line.min(all_len - 1);
        let last_line = end.line.min(all_len - 1);
        let mut out = String::new();
        let mut prev_reached_eol = false;
        for idx in first_line..=last_line {
            let (raw, is_cont) = if idx < base_len {
                (
                    self.wrapped[idx].as_str(),
                    self.wrapped_is_cont.get(idx).copied().unwrap_or(false),
                )
            } else {
                let (ref s, c) = live[idx - base_len];
                (s.as_str(), c)
            };
            let plain = crate::width::strip_ansi(raw);
            let (c_start, c_end) = if first_line == last_line {
                (start.col, end.col)
            } else if idx == first_line {
                (start.col, usize::MAX)
            } else if idx == last_line {
                (0, end.col)
            } else {
                (0, usize::MAX)
            };
            let mut cur_col = 0usize;
            let mut taken = String::new();
            let mut last_included = false;
            for ch in plain.chars() {
                let cw = crate::width::char_width(ch);
                if cw == 0 {
                    if last_included {
                        taken.push(ch);
                    }
                    continue;
                }
                // Inclusive end cell (`cur_col <= c_end`) so the rightmost screen column
                // (`col = width - 1`) and the cell under the pointer on release are selectable.
                let hit = cur_col + cw > c_start && cur_col <= c_end;
                if hit {
                    taken.push(ch);
                }
                last_included = hit;
                cur_col += cw;
            }
            let next_is_cont = if idx < last_line {
                let next_idx = idx + 1;
                if next_idx < base_len {
                    self.wrapped_is_cont.get(next_idx).copied().unwrap_or(false)
                } else {
                    live[next_idx - base_len].1
                }
            } else {
                false
            };
            let reached_eol = c_end == usize::MAX;
            if idx > first_line {
                if is_cont && prev_reached_eol {
                    // Soft-wrapped continuation of the same logical line: join seamlessly
                } else {
                    out.push('\n');
                }
            }
            // Only strip trailing spaces at logical line ends (not mid-wrap where a space
            // may separate words across the wrap boundary).
            if next_is_cont && reached_eol {
                out.push_str(&taken);
            } else {
                out.push_str(taken.trim_end());
            }
            prev_reached_eol = reached_eol;
        }
        out
    }

    /// Flash a brief copy confirmation on the spinner row (auto-clears after ~1.8s;
    /// also appended cleanly during busy/streaming turns so drag-copy always gives feedback).
    pub fn flash_copy_notice(&mut self, lines: usize, chars: usize) {
        let label = format!("✓ 已复制 {} 行 ({} 字)", lines, chars);
        self.copy_flash = Some((std::time::Instant::now(), label.clone()));
        if self.busy_label.is_none() {
            self.spinner_line = format!(" {}{}{}", crate::theme::check_ok(), label, RESET);
            self.render(true);
        } else {
            self.tick_busy();
        }
    }

    pub fn begin_busy(&mut self, label: &str) {
        self.busy_seed = self.busy_seed.wrapping_add(1);
        self.busy_label = Some(sanitize_single_line(label));
        self.busy_since = Some(std::time::Instant::now());
        self.reasoning_preview = None;
    }

    pub fn set_busy_label(&mut self, label: &str) {
        let clean = sanitize_single_line(label);
        let is_generic = matches!(clean.as_str(), "Working" | "thinking");
        if is_generic && self.busy_label.as_deref() != Some(clean.as_str()) {
            self.busy_seed = self.busy_seed.wrapping_add(1);
        }
        self.busy_label = Some(clean);
        self.reasoning_preview = None;
        if self.busy_since.is_none() {
            self.busy_since = Some(std::time::Instant::now());
        }
    }

    pub fn set_reasoning_preview(&mut self, preview: Option<String>) {
        let cleaned = preview.and_then(|s| {
            let clean = sanitize_single_line(&s);
            let t = clean.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        });
        if cleaned.is_some() {
            if self.busy_label.is_none() {
                self.busy_label = Some("thinking".to_string());
            }
            if self.busy_since.is_none() {
                self.busy_since = Some(std::time::Instant::now());
            }
        }
        if self.reasoning_preview != cleaned {
            self.reasoning_preview = cleaned;
            self.dirty = true;
        }
    }

    pub fn end_busy(&mut self) {
        self.busy_label = None;
        self.busy_since = None;
        self.reasoning_preview = None;
        self.spinner_line.clear();
    }

    pub fn set_bottom(&mut self, rows: Vec<String>) {
        self.bottom = rows;
    }

    /// Resolve display phrase for current busy state: preserves explicit tool labels,
    /// and uses the restrained English dry-humor pool for generic thinking/working states
    /// (switching to long-duration quips after 10s).
    fn effective_busy_text(&self, label: &str, elapsed: f64) -> String {
        if matches!(label, "Working" | "thinking") {
            if elapsed >= 10.0 {
                LONG_STATUS_WORDS[self.busy_seed % LONG_STATUS_WORDS.len()].to_string()
            } else {
                NORMAL_STATUS_WORDS[self.busy_seed % NORMAL_STATUS_WORDS.len()].to_string()
            }
        } else {
            label.to_string()
        }
    }

    /// Called from the ticker every ~75 ms; only paints when the visible text changed
    /// or when a 60fps-throttled streaming frame is waiting to flush.
    pub fn tick_busy(&mut self) {
        self.tick_stream_cursor();
        let active_copy_badge: Option<String> = match &self.copy_flash {
            Some((t0, label)) if t0.elapsed().as_millis() < COPY_FLASH_MS => Some(label.clone()),
            Some(_) => {
                self.copy_flash = None;
                None
            }
            None => None,
        };
        let Some(label) = self.busy_label.clone() else {
            if active_copy_badge.is_none() && !self.spinner_line.is_empty() {
                self.spinner_line.clear();
                self.render(true);
                return;
            }
            self.flush_if_dirty();
            return;
        };
        let elapsed = self
            .busy_since
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let step = (elapsed * 1000.0 / 75.0) as usize;
        let line = if let Some(ref excerpt) = self.reasoning_preview {
            let idx = (step / 2) % BREATH_FRAMES.len();
            let glyph = BREATH_FRAMES[idx];
            let glyph_styled = if crate::theme::supports_truecolor() {
                let (r, g, b) = BREATH_GRADIENT[idx];
                format!("\x1b[38;2;{};{};{}m{}{}", r, g, b, glyph, RESET)
            } else {
                format!("{}{}{}", crate::theme::accent(), glyph, RESET)
            };
            let max_excerpt = self.width.saturating_sub(4).max(12);
            let shown = crate::width::truncate_display(excerpt, max_excerpt);
            format!(
                " {} {}{}{}",
                glyph_styled,
                crate::theme::muted(),
                shown,
                RESET
            )
        } else {
            let idx = (step / 2) % SPINNER_FRAMES.len();
            let glyph = SPINNER_FRAMES[idx];
            let glyph_styled = if crate::theme::supports_truecolor() {
                let (r, g, b) = SPINNER_GRADIENT[idx];
                format!("\x1b[38;2;{};{};{}m{}{}", r, g, b, glyph, RESET)
            } else {
                format!("{}{}{}", crate::theme::accent(), glyph, RESET)
            };
            let display_label = self.effective_busy_text(&label, elapsed);
            let styled_label = crate::theme::shimmer_text(&display_label, step / 2);
            let hint_tail = if label.starts_with("Running ") {
                "Ctrl+X skip tool · esc to stop"
            } else {
                "type below to steer · esc to stop"
            };
            let mut base_line = format!(
                " {} {} {}({:.1}s · {}){}",
                glyph_styled,
                styled_label,
                crate::theme::muted(),
                elapsed,
                hint_tail,
                RESET
            );
            if let Some(ref badge) = active_copy_badge {
                base_line.push_str(&format!(
                    " {}·{} {}{}{}",
                    crate::theme::muted(),
                    RESET,
                    crate::theme::check_ok(),
                    badge,
                    RESET
                ));
            }
            base_line
        };
        if line != self.spinner_line {
            self.spinner_line = line;
            self.render(true);
        } else {
            self.flush_if_dirty();
        }
    }

    fn caret(&self, top_h: usize, overlay_start_row: Option<usize>) -> (usize, usize) {
        if let (Some(ov_start), Some((ov_row, ov_col))) = (overlay_start_row, self.overlay_caret) {
            return (
                (ov_start + ov_row + 1).min(self.height),
                ov_col.clamp(1, self.width),
            );
        }
        let col = match self.caret_override {
            Some(c) => c.min(self.width.saturating_sub(1)),
            None => display_width(&self.spinner_line).min(self.width.saturating_sub(1)),
        };
        // 1-based row: top_h transcript rows + SPINNER_ROWS (1) + 1-based offset into `bottom`
        let row = top_h + SPINNER_ROWS + 1 + self.caret_bottom_row;
        (row.min(self.height), (1 + col).min(self.width))
    }

    /// Paint the viewport. When `immediate` is `false`, coalesce rapid streaming updates to
    /// ~60fps (16ms), marking `dirty = true` so the next tick or `render(true)` flushes it.
    pub fn render(&mut self, immediate: bool) {
        if !self.active {
            return;
        }
        if !immediate {
            if let Some(last) = self.last_paint {
                if last.elapsed() < std::time::Duration::from_millis(STREAM_FRAME_MS) {
                    self.dirty = true;
                    return;
                }
            }
        }
        self.dirty = false;
        self.last_paint = Some(std::time::Instant::now());
        self.paint_now();
    }

    pub fn flush_if_dirty(&mut self) {
        if self.dirty {
            self.render(true);
        }
    }

    /// Optional poll timeout for idle input loops (`composer::read_line`) so coalesced drag
    /// frames flush promptly after 16ms and idle copy notices auto-clear after 1.8s.
    pub fn idle_poll_timeout(&self) -> Option<std::time::Duration> {
        if self.dirty {
            return Some(std::time::Duration::from_millis(STREAM_FRAME_MS));
        }
        if self.busy_label.is_none() {
            if let Some((t0, _)) = &self.copy_flash {
                let elapsed = t0.elapsed().as_millis();
                let rem = COPY_FLASH_MS.saturating_sub(elapsed).max(16) as u64;
                return Some(std::time::Duration::from_millis(rem));
            }
        }
        None
    }

    /// Periodic idle maintenance: flushes throttled drag repaints and expires idle copy flash.
    pub fn tick_idle(&mut self) {
        if self.dirty {
            self.render(true);
        }
        if self.busy_label.is_none() {
            if let Some((t0, _)) = &self.copy_flash {
                if t0.elapsed().as_millis() >= COPY_FLASH_MS {
                    self.copy_flash = None;
                    self.spinner_line.clear();
                    self.render(true);
                }
            }
        }
    }

    pub fn invalidate(&mut self) {
        self.painted_rows = None;
    }

    fn paint_now(&mut self) {
        if !self.active {
            return;
        }
        let h = self.height;
        let w = self.width;
        let block = self.block_rows();
        let top_h = h.saturating_sub(block.len()).max(1);
        let overlay_h = self.overlay_h(top_h);
        let body_h = top_h.saturating_sub(overlay_h);

        self.ensure_wrapped();
        let live = self.live_wrapped();
        let base_len = self.wrapped.len();
        let all_len = base_len + live.len();

        let max_scroll = all_len.saturating_sub(body_h);
        if self.scroll_offset > max_scroll {
            self.scroll_offset = max_scroll;
        }
        let end_idx = all_len.saturating_sub(self.scroll_offset);
        let start_idx = end_idx.saturating_sub(body_h);

        let sel_bounds = self
            .selection
            .filter(|s| s.is_non_empty())
            .map(TranscriptSelection::ordered);

        let mut rows: Vec<String> = Vec::with_capacity(top_h + block.len());
        for r in 0..body_h {
            let idx = start_idx + r;
            let mut line = if idx < end_idx {
                if idx < base_len {
                    self.wrapped[idx].clone()
                } else {
                    live[idx - base_len].0.clone()
                }
            } else if self.scroll_offset == 0 {
                if let Some(splash) = &self.splash_rows {
                    let s_idx = r.saturating_sub(end_idx.saturating_sub(start_idx));
                    splash
                        .get(s_idx)
                        .map(|s| truncate_keep(s, w))
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            if idx < end_idx {
                if let Some((s, e)) = sel_bounds {
                    if idx >= s.line && idx <= e.line {
                        let (c_start, c_end) = if s.line == e.line {
                            (s.col, e.col)
                        } else if idx == s.line {
                            (s.col, w)
                        } else if idx == e.line {
                            (0, e.col)
                        } else {
                            (0, w)
                        };
                        line = highlight_ansi_range(&line, c_start, c_end);
                    }
                }
            }
            rows.push(line);
        }

        // 弹窗紧贴在正文区下方（body_h..top_h），绝不覆盖正文任何一行
        let mut overlay_start_row = None;
        if let Some(menu) = &self.overlay_choice {
            if overlay_h > 0 {
                overlay_start_row = Some(body_h);
                for row in menu.iter().take(overlay_h) {
                    rows.push(truncate_keep(row, w));
                }
            }
        }
        rows.extend(block);

        let (crow, ccol) = self.caret(top_h, overlay_start_row);

        let now = std::time::Instant::now();
        let want_full = match self.last_full_paint {
            None => true,
            Some(t) => now.duration_since(t).as_secs() >= FULL_REPAINT_EVERY_SECS,
        };
        let mut body = String::new();
        let mut changed = 0usize;
        if let Some(prev) = self
            .painted_rows
            .as_mut()
            .filter(|p| !want_full && self.painted_w == w && self.painted_h == h && p.len() == rows.len())
        {
            for (i, row) in rows.iter().enumerate() {
                if prev[i] == *row {
                    continue;
                }
                // Clear the row BEFORE painting it: issuing `\x1b[K` AFTER a full-width row
                // hits VT100/Windows Terminal delayed-wrap (cursor stays on last column) and
                // erases the final column (or entire 2-cell CJK glyph) at the right edge!
                body.push_str(&format!("\x1b[{};1H\x1b[2K{}{}", i + 1, row, RESET));
                prev[i] = row.clone();
                changed += 1;
            }
        } else {
            for (i, row) in rows.iter().enumerate() {
                body.push_str(&format!("\x1b[{};1H\x1b[2K{}{}", i + 1, row, RESET));
            }
            changed = rows.len();
            self.painted_rows = Some(rows.clone());
            self.painted_w = w;
            self.painted_h = h;
            self.last_full_paint = Some(now);
        }

        let caret = (crow, ccol);
        if changed == 0 && self.painted_caret == caret {
            return;
        }
        self.painted_caret = caret;
        let frame = format!(
            "{}{}{}\x1b[{};{}H{}{}",
            SYNC_START, HIDE_CURSOR, body, crow, ccol, SHOW_CURSOR, SYNC_END
        );
        self.write_all(&frame);
    }
}

/// Rows are single-line by contract: clip while preserving ANSI colours, never wrap.
fn truncate_keep(s: &str, width: usize) -> String {
    truncate_ansi_keep(s, width)
}

/// Overlay a subtle Clear Frost selection background over inclusive display columns `[c_start, c_end]`
/// while preserving CSI foregrounds, OSC 8 hyperlinks, and CJK 2-cell glyph widths.
fn highlight_ansi_range(line: &str, c_start: usize, c_end: usize) -> String {
    if c_start > c_end {
        return line.to_string();
    }
    let bg = crate::theme::accent_bg();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut cur_col = 0usize;
    let mut in_sel = false;
    let mut out = String::with_capacity(line.len() + 24);

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let rest = &line[i..];
            if let Some(n) = crate::width::csi_byte_len(rest) {
                out.push_str(&rest[..n]);
                if in_sel {
                    out.push_str(bg);
                }
                i += n;
                continue;
            }
            if let Some(n) = crate::width::osc_byte_len(rest) {
                // Pass OSC sequences (e.g. OSC 8 hyperlinks) through verbatim without
                // advancing `cur_col` or injecting SGR codes inside the OSC payload.
                out.push_str(&rest[..n]);
                i += n;
                continue;
            }
            out.push('\x1b');
            i += 1;
            continue;
        }
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        let ch_len = ch.len_utf8();
        let cw = crate::width::char_width(ch);
        let want_sel = if cw == 0 {
            in_sel
        } else {
            cur_col + cw > c_start && cur_col <= c_end
        };
        if want_sel && !in_sel {
            out.push_str(bg);
            in_sel = true;
        } else if !want_sel && in_sel {
            out.push_str("\x1b[49m");
            in_sel = false;
        }
        out.push(ch);
        cur_col += cw;
        i += ch_len;
    }
    if in_sel {
        out.push_str("\x1b[49m");
    }
    out
}

/// In-memory sink so tests can replay frames into a character screen.
#[derive(Clone, Default)]
pub struct SharedSink(pub std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl SharedSink {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn take(&self) -> String {
        let mut g = crate::lock_unpoison(&self.0);
        let s = String::from_utf8_lossy(&g).into_owned();
        g.clear();
        s
    }
    pub fn peek(&self) -> String {
        String::from_utf8_lossy(&crate::lock_unpoison(&self.0)).into_owned()
    }
}

impl Write for SharedSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        crate::lock_unpoison(&self.0).extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::Screen;

    #[test]
    fn partial_text_survives_resize() {
        let sink = SharedSink::new();
        let mut vp = Viewport::new(Box::new(sink.clone()), 40, 12);
        vp.open();
        vp.ingest("hello partial");
        vp.resize(60, 12);
        vp.ingest(" world");
        let mut scr = Screen::new(60, 12);
        scr.apply(&sink.take());
        let text = scr.text().join("\n");
        assert!(
            text.contains("hello partial world"),
            "partial text was lost or split on resize: {text:?}"
        );
    }

    #[test]
    fn breathing_reasoning_preview_is_single_cell_numberless_and_clears_on_end_busy() {
        for ch in BREATH_FRAMES {
            assert_eq!(
                crate::width::char_width(ch),
                1,
                "breathing glyph {ch:?} must be strictly 1 cell wide"
            );
        }
        let sink = SharedSink::new();
        let mut vp = Viewport::new(Box::new(sink.clone()), 60, 12);
        vp.open();
        vp.set_reasoning_preview(Some("checking coupling chains".into()));
        vp.tick_busy();
        let spinner_plain = crate::width::strip_ansi(&vp.spinner_line);
        assert!(
            spinner_plain.contains("checking coupling chains"),
            "{spinner_plain:?}"
        );
        assert!(
            !spinner_plain.chars().any(|c| c.is_ascii_digit()),
            "reasoning preview must contain no token/time numbers: {spinner_plain:?}"
        );
        vp.end_busy();
        assert!(vp.reasoning_preview.is_none());
        assert!(vp.spinner_line.is_empty());
    }

    #[test]
    fn overlay_sits_below_body_without_covering_last_line() {
        let sink = SharedSink::new();
        let mut vp = Viewport::new(Box::new(sink.clone()), 40, 12);
        vp.open();
        for i in 1..=30 {
            vp.ingest(&format!("BODY-{:02}\n", i));
        }
        vp.overlay_choice = Some(vec![
            "OVERLAY-1".to_string(),
            "OVERLAY-2".to_string(),
            "OVERLAY-3".to_string(),
        ]);
        vp.render(true);
        let mut scr = Screen::new(40, 12);
        scr.apply(&sink.take());
        let rows = scr.text();
        let body_row = rows
            .iter()
            .position(|r| r.contains("BODY-30"))
            .expect("last body line must remain visible");
        assert_eq!(
            rows[body_row + 1].trim(),
            "OVERLAY-1",
            "overlay must start directly below the last body line: {rows:?}"
        );
        assert_eq!(rows[body_row + 3].trim(), "OVERLAY-3");
    }

    #[test]
    fn non_immediate_render_coalesces_within_16ms_and_flushes_on_dirty() {
        let sink = SharedSink::new();
        let mut vp = Viewport::new(Box::new(sink.clone()), 40, 12);
        vp.open();
        let _ = sink.take();
        vp.ingest_deferred("line-one\n");
        vp.render(false);
        // open() just painted (<16ms ago), so non-immediate render coalesces and marks dirty
        assert!(vp.dirty);
        assert!(sink.take().is_empty());
        vp.flush_if_dirty();
        assert!(!vp.dirty);
        let frame = sink.take();
        assert!(
            frame.contains("line-one"),
            "flush_if_dirty must emit deferred frame: {frame:?}"
        );
    }

    #[test]
    fn multiline_busy_reasoning_and_overlay_never_corrupt_composer_or_footer() {
        let sink = SharedSink::new();
        let mut vp = Viewport::new(Box::new(sink.clone()), 60, 14);
        vp.open();
        let sentinel_bottom = vec![
            "---TOP-BAR---".to_string(),
            " > USER INPUT STAY INTACT".to_string(),
            "---MID-BAR---".to_string(),
            "STATUS: MODEL-OK · 42%".to_string(),
            "FOOTER: HINT-LINE".to_string(),
        ];
        vp.set_bottom(sentinel_bottom.clone());
        vp.render(true);
        let mut scr = Screen::new(60, 14);
        scr.apply(&sink.take());
        let baseline = scr.text();
        let top_h = 14 - BOTTOM_ROWS;
        assert_eq!(baseline.len(), 14);

        // 1) Multiline busy_label (the exact field bug: python -c "\nimport os\n...")
        vp.begin_busy("Running shell python -c \"\nimport os\nhits=[]\nfor base in x:\"");
        vp.tick_busy();
        scr.apply(&sink.take());
        let after_busy = scr.text();
        assert_eq!(after_busy.len(), 14);
        assert_eq!(
            &after_busy[top_h + 1..],
            &baseline[top_h + 1..],
            "multiline busy_label corrupted composer/footer: {after_busy:?}"
        );
        assert!(
            after_busy[top_h].contains("python -c"),
            "{}",
            after_busy[top_h]
        );

        // 2) Multiline reasoning_preview with \r, \t, \x08, \x0b, \x0c
        vp.set_reasoning_preview(Some("step1\nstep2\r\t\x08\x0b\x0cstep3".into()));
        vp.tick_busy();
        scr.apply(&sink.take());
        let after_reason = scr.text();
        assert_eq!(after_reason.len(), 14);
        assert_eq!(
            &after_reason[top_h + 1..],
            &baseline[top_h + 1..],
            "multiline reasoning_preview corrupted composer/footer: {after_reason:?}"
        );

        // 3) Multiline overlay_choice rows (e.g. raw ask_user with embedded newlines)
        vp.overlay_choice = Some(vec![
            "HEADER\nINJECTED-LINE".to_string(),
            "OPT-1\r\nOPT-2\t\x08END".to_string(),
        ]);
        vp.render(true);
        scr.apply(&sink.take());
        let after_overlay = scr.text();
        assert_eq!(after_overlay.len(), 14);
        assert_eq!(
            &after_overlay[top_h + 1..],
            &baseline[top_h + 1..],
            "multiline overlay_choice corrupted composer/footer: {after_overlay:?}"
        );
        assert_eq!(after_overlay[top_h - 2].trim(), "HEADER INJECTED-LINE");
        assert_eq!(after_overlay[top_h - 1].trim(), "OPT-1 OPT-2 END");
    }

    #[test]
    fn transcript_selection_handles_multiline_cjk_cross_screen_scroll_and_highlight() {
        let sink = SharedSink::new();
        // height=12 -> body_h = 12 - 6 = 6 visible transcript rows
        let mut vp = Viewport::new(Box::new(sink.clone()), 50, 12);
        vp.open();
        for i in 1..=10 {
            vp.ingest(&format!(
                "\x1b[38;2;127;227;245mL{:02}\x1b[0m 你好世界 item-{:02}\n",
                i, i
            ));
        }
        let _ = sink.take();

        // Scroll up 4 lines so lines L01..L06 are visible (L01 at row 0)
        vp.scroll_by(4);
        assert!(vp.start_selection(4, 0)); // "你好世界 item-01" on L01 (col 4 = "你")
        // Scroll down 4 lines while dragging to bottom (L05..L10 visible), extend to row 5 col 12
        vp.scroll_with_selection(-4, 12, 5);
        let frame = sink.take();
        assert!(
            frame.contains(crate::theme::accent_bg()),
            "active selection must render accent_bg highlight"
        );
        // Verify Screen still parses highlighted frame cleanly without width corruption
        let mut scr = Screen::new(50, 12);
        scr.apply(&frame);
        let rows = scr.text();
        assert!(rows.iter().any(|r| r.contains("L10 你好世界")));

        // Release at row 5 col 12 ("L10 你好世界" -> L10(3) + ' '(1) + 你好世界(8) = 12 cols)
        // Releasing keeps the selection highlighted without auto-copying.
        assert!(vp.finish_selection(12, 5));
        assert!(vp.selection.is_some());
        assert!(!vp.is_dragging_selection());

        // Explicit copy (Ctrl+C) extracts text and clears the highlight.
        let (copied, line_count) = vp
            .take_selected_text()
            .expect("explicit copy must return selected text");
        assert!(vp.selection.is_none());
        assert_eq!(line_count, 10, "copied:\n{copied}");
        assert!(copied.starts_with("你好世界 item-01\n"), "copied:\n{copied}");
        assert!(copied.ends_with("\nL10 你好世界"), "copied:\n{copied}");
        assert!(!copied.contains('\x1b'), "copied text must strip ANSI");

        // Plain click clears selection and returns false
        assert!(vp.start_selection(2, 1));
        assert!(!vp.finish_selection(2, 1));
        assert!(vp.selection.is_none());
    }

    #[test]
    fn highlight_preserves_osc8_hyperlinks_and_inclusive_right_edge_and_soft_wrap_join() {
        // 1) OSC 8 hyperlink must never be split or counted toward display columns
        let osc_line = "See \x1b]8;;https://example.com/very/long/path\x07docs\x1b]8;;\x07 end";
        let hi = highlight_ansi_range(osc_line, 4, 7);
        assert!(
            hi.contains("\x1b]8;;https://example.com/very/long/path\x07"),
            "OSC 8 opener was corrupted: {hi:?}"
        );
        assert!(
            hi.contains("\x1b]8;;\x07"),
            "OSC 8 closer was corrupted: {hi:?}"
        );
        assert_eq!(crate::width::strip_ansi(&hi), "See docs end");

        // 2) Soft-wrapped long paragraph joins back without fake `\n`, AND rightmost column is selectable
        let sink = SharedSink::new();
        let mut vp = Viewport::new(Box::new(sink.clone()), 20, 12);
        vp.open();
        vp.ingest("0123456789abcdefghijKLMNO\n");
        let _ = sink.take();
        // Select from col 0 row 0 to col 19 row 0 (inclusive last column 'j')
        assert!(vp.start_selection(0, 0));
        assert!(vp.finish_selection(19, 0));
        let (row0_text, _) = vp.take_selected_text().expect("row0 full width");
        assert_eq!(row0_text, "0123456789abcdefghij");

        // Select across soft wrap (row 0 col 15 -> row 1 col 4) -> joins without fake '\n'
        assert!(vp.start_selection(15, 0));
        assert!(vp.finish_selection(4, 1));
        let (joined, lines) = vp.take_selected_text().expect("wrapped join");
        assert_eq!(joined, "fghijKLMNO");
        assert_eq!(lines, 1);

        // 3) Busy copy flash still shows feedback on the spinner line during streaming
        vp.begin_busy("Working");
        vp.flash_copy_notice(2, 18);
        assert!(
            crate::width::strip_ansi(&vp.spinner_line).contains("✓ 已复制 2 行 (18 字)"),
            "busy spinner should surface copy notice: {:?}",
            vp.spinner_line
        );
    }
}
