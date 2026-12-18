//! Composer: the bottom block, multi-line editing, Tab completion, `/` popup, `@` files,
//! image path detection + Ctrl+V clipboard screenshot attachment.
//!
//! `build_bottom` reproduces `CodexComposer.buildFrame` (ui.mjs) row for row, including
//! the background bar, the status line and the hint line.

use crate::theme::*;
use crate::viewport::Viewport;
use crate::width::{char_width, display_width, strip_unsafe_ansi, wrap_line};
use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use mcx_core::commands::strip_invisible;
use mcx_core::tools::fs_tools::extract_prompt_image_paths;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub enum LineOutcome {
    Line(String),
    ToggleMode(String),
    Interrupted,
    Eof,
}

/// Invisible / zero-width characters injected by Windows Terminal Shift+Enter or IMEs.
pub fn is_invisible_char(c: char) -> bool {
    matches!(
        c,
        '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}' | '\u{00AD}'
    )
}

/// Insert pasted text into `Buf` (aligned with JS `cleanChars`: drop `\r`, keep `\n`,
/// expand `\t`, drop control & zero-width chars, normalize CRLF without double newlines).
/// Long pastes (>= 150 chars or >= 4 lines) fold into a single atomic chip so one Backspace
/// or Ctrl+Z deletes the entire accidental paste instantaneously.
pub fn paste_insert(buf: &mut Buf, text: &str) {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut cleaned = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        if is_invisible_char(ch) {
            continue;
        }
        match ch {
            '\n' => cleaned.push('\n'),
            '\t' => cleaned.push_str("    "),
            c if !c.is_control() => cleaned.push(c),
            _ => {}
        }
    }
    if cleaned.is_empty() {
        return;
    }
    buf.push_undo();
    buf.delete_selection_no_undo();
    let char_count = cleaned.chars().count();
    let line_count = cleaned.lines().count().max(1);
    if char_count >= 150 || line_count >= 4 {
        buf.insert_folded_paste(cleaned);
    } else {
        buf.insert_str_no_undo(&cleaned);
    }
}

/// Everything the status/hint rows need. Refreshed by the turn ticker.
#[derive(Clone)]
pub struct BottomInfo {
    pub model: String,
    pub effort: String,
    pub cwd: String,
    pub est_tokens: u64,
    pub real_tokens: Option<u64>,
    pub cache_hit_pct: Option<u64>,
    pub context_window: u64,
    pub undo_count: usize,
    pub api_mode: String,
    pub approval_mode: String,
    pub busy: bool,
    pub queued: usize,
    pub scroll_offset: usize,
    pub mouse_scroll: bool,
    pub image_count: usize,
    pub bg_jobs: usize,
}

impl Default for BottomInfo {
    fn default() -> Self {
        Self {
            model: String::new(),
            effort: String::new(),
            cwd: String::new(),
            est_tokens: 0,
            real_tokens: None,
            cache_hit_pct: None,
            context_window: 128_000,
            undo_count: 0,
            api_mode: "chat".into(),
            approval_mode: "Ask".into(),
            busy: false,
            queued: 0,
            scroll_offset: 0,
            mouse_scroll: true,
            image_count: 0,
            bg_jobs: 0,
        }
    }
}

#[derive(Default)]
pub struct History {
    items: Vec<String>,
    pos: usize,
    draft: String,
}

impl History {
    pub fn push(&mut self, line: String) {
        if line.trim().is_empty() || self.items.last().map(|l| l == &line).unwrap_or(false) {
            return;
        }
        self.items.push(line);
        if self.items.len() > 200 {
            self.items.remove(0);
        }
        self.pos = self.items.len();
        self.draft.clear();
    }
    fn prev(&mut self, live: &str) -> Option<String> {
        if self.items.is_empty() || self.pos == 0 {
            return None;
        }
        if self.pos == self.items.len() {
            self.draft = live.to_string();
        }
        self.pos -= 1;
        Some(self.items[self.pos].clone())
    }
    fn next(&mut self) -> Option<String> {
        if self.pos >= self.items.len() {
            return None;
        }
        self.pos += 1;
        if self.pos == self.items.len() {
            return Some(std::mem::take(&mut self.draft));
        }
        Some(self.items[self.pos].clone())
    }
}

/// Slash commands, mirroring the JS `SLASH_COMMANDS` table (same text, same order).
pub const COMMANDS: &[(&str, &str, &str)] = &[
    (
        "/cd",
        "[dir]",
        "Switch workspace (paste or drag folder path, or open picker)",
    ),
    (
        "/model",
        "[id]",
        "Switch active model (live gateway picker)",
    ),
    ("/resume", "[id]", "Resume a saved previous session"),
    ("/effort", "[off|low|med|high|max]", "Set reasoning effort"),
    (
        "/mode",
        "[ask|yolo|save]",
        "Switch approval mode (Ask / YOLO · Shift+Tab)",
    ),
    (
        "/computer",
        "[off|ask|yolo|save]",
        "Toggle desktop Computer Use (emergency stop: Ctrl+Shift+X)",
    ),
    ("/yolo", "", "Quick switch to YOLO mode (bypass approvals)"),
    (
        "/ask",
        "",
        "Quick switch to Ask mode (confirm writes & shell)",
    ),
    (
        "/key",
        "[api-key]",
        "View or set API key (saved to global config)",
    ),
    (
        "/url",
        "[base-url]",
        "View or set API Base URL (saved to global config)",
    ),
    ("/undo", "", "Roll back last turn file changes"),
    (
        "/doctor",
        "",
        "Run read-only environment & gateway health diagnostics",
    ),
    ("/diff", "", "Show line diff of last snapshotted turn"),
    (
        "/jobs",
        "[run|logs|stop]",
        "Manage lightweight background job slots",
    ),
    ("/copy", "", "Copy last assistant reply to clipboard"),
    ("/compact", "", "Summarize conversation to save context"),
    (
        "/skill",
        "[name]",
        "List or load a skill (.mcx/skills, ~/.mcx/skills)",
    ),
    (
        "/mouse",
        "",
        "Toggle wheel scroll & direct drag-select (off = native terminal select)",
    ),
    ("/status", "", "Show model, gateway, tokens, undo depth"),
    ("/clear", "", "Start a fresh conversation"),
    ("/help", "", "Show commands and shortcuts"),
    ("/exit", "", "Quit Mcx"),
];

#[derive(Debug, Clone)]
struct PasteBlock {
    sentinel: char,
    label: String,
    content: String,
}

#[derive(Debug, Clone)]
struct BufSnapshot {
    chars: Vec<char>,
    cur: usize,
    pastes: Vec<PasteBlock>,
}

const PASTE_SENTINEL_BASE: u32 = 0xE000;
const PASTE_SENTINEL_LIMIT: u32 = 0xE0FF;
const MAX_BUF_UNDO: usize = 32;

pub struct Buf {
    chars: Vec<char>,
    cur: usize,
    sel_anchor: Option<usize>,
    pastes: Vec<PasteBlock>,
    next_paste_id: u32,
    undo_stack: Vec<BufSnapshot>,
}

impl Buf {
    pub fn new() -> Self {
        Self {
            chars: Vec::new(),
            cur: 0,
            sel_anchor: None,
            pastes: Vec::new(),
            next_paste_id: 0,
            undo_stack: Vec::new(),
        }
    }

    pub fn text(&self) -> String {
        if self.pastes.is_empty() {
            return self.chars.iter().collect();
        }
        let mut out = String::new();
        for &ch in &self.chars {
            if let Some(pb) = self.pastes.iter().find(|p| p.sentinel == ch) {
                out.push_str(&pb.content);
            } else {
                out.push(ch);
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let a = self.sel_anchor?;
        if a == self.cur {
            None
        } else {
            Some((a.min(self.cur), a.max(self.cur)))
        }
    }

    pub fn select_all(&mut self) {
        if !self.chars.is_empty() {
            self.sel_anchor = Some(0);
            self.cur = self.chars.len();
        }
    }

    pub fn clear_selection(&mut self) {
        self.sel_anchor = None;
    }

    pub fn set_cursor(&mut self, idx: usize) {
        self.cur = idx.min(self.chars.len());
        self.sel_anchor = None;
    }

    pub fn start_mouse_select(&mut self, idx: usize) {
        let pos = idx.min(self.chars.len());
        self.cur = pos;
        self.sel_anchor = Some(pos);
    }

    pub fn extend_mouse_select(&mut self, idx: usize) {
        let pos = idx.min(self.chars.len());
        if self.sel_anchor.is_none() {
            self.sel_anchor = Some(self.cur);
        }
        self.cur = pos;
    }

    pub fn selected_text(&self) -> Option<String> {
        let (lo, hi) = self.selection_range()?;
        let mut out = String::new();
        for &ch in &self.chars[lo..hi] {
            if let Some(pb) = self.pastes.iter().find(|p| p.sentinel == ch) {
                out.push_str(&pb.content);
            } else {
                out.push(ch);
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    pub fn visible_line_count(&self) -> usize {
        let lines = self.chars.iter().filter(|&&c| c == '\n').count() + 1;
        lines.min(8)
    }

    /// Map a 0-based terminal `(input_row_offset, screen_col)` inside the composer input area
    /// to the exact `self.chars` index (supporting CJK/Emoji double-width glyphs, folded chips,
    /// multiline scrolling, and single-line horizontal scrolling).
    pub fn hit_test_input(&self, width: usize, input_row_offset: usize, screen_col: usize) -> usize {
        if self.chars.is_empty() {
            return 0;
        }
        let max_input_w = composer_input_width(width);

        let mut raw_lines: Vec<(Vec<(char, usize)>, usize)> = Vec::new();
        let mut cur_line: (Vec<(char, usize)>, usize) = (Vec::new(), 0);
        let mut caret_line = 0usize;
        let mut caret_col = 0usize;
        let mut caret_idx = 0usize;

        for (i, &ch) in self.chars.iter().enumerate() {
            if ch == '\n' {
                cur_line.1 = i;
                if i < self.cur {
                    caret_line += 1;
                    caret_col = 0;
                    caret_idx = 0;
                }
                raw_lines.push(std::mem::replace(&mut cur_line, (Vec::new(), i + 1)));
            } else if let Some(label) = self.paste_label(ch) {
                for lc in label.chars() {
                    cur_line.0.push((lc, i));
                    if i < self.cur {
                        caret_col += char_width(lc);
                        caret_idx += 1;
                    }
                }
                cur_line.1 = i + 1;
            } else {
                cur_line.0.push((ch, i));
                if i < self.cur {
                    caret_col += char_width(ch);
                    caret_idx += 1;
                }
                cur_line.1 = i + 1;
            }
        }
        raw_lines.push(cur_line);

        const MAX_INPUT_LINES: usize = 8;
        let line_count = raw_lines.len();
        let first_line = if line_count > MAX_INPUT_LINES {
            caret_line
                .saturating_sub(MAX_INPUT_LINES - 1)
                .min(line_count - MAX_INPUT_LINES)
        } else {
            0
        };
        let target_li = (first_line + input_row_offset).min(line_count - 1);
        let (ref cw, line_end_idx) = raw_lines[target_li];
        let is_caret = target_li == caret_line;

        let mut start = 0usize;
        if is_caret && caret_col > max_input_w.saturating_sub(2) {
            let mut acc = 0usize;
            start = caret_idx.min(cw.len());
            while start > 0 {
                let ch_w = char_width(cw[start - 1].0);
                if acc + ch_w > max_input_w.saturating_sub(4) {
                    break;
                }
                acc += ch_w;
                start -= 1;
            }
        }

        let target_col = screen_col.saturating_sub(4);
        let mut used_w = 0usize;
        for &(ch, char_idx) in cw.iter().skip(start) {
            let ch_w = char_width(ch);
            if used_w + ch_w > max_input_w {
                break;
            }
            if target_col < used_w + ch_w {
                let after = target_col >= used_w + ch_w.div_ceil(2);
                return if after {
                    (char_idx + 1).min(self.chars.len())
                } else {
                    char_idx
                };
            }
            used_w += ch_w;
        }
        line_end_idx.min(self.chars.len())
    }

    pub(crate) fn push_undo(&mut self) {
        if self.undo_stack.len() >= MAX_BUF_UNDO {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(BufSnapshot {
            chars: self.chars.clone(),
            cur: self.cur,
            pastes: self.pastes.clone(),
        });
    }

    pub fn undo(&mut self) -> bool {
        let Some(snap) = self.undo_stack.pop() else {
            return false;
        };
        self.chars = snap.chars;
        self.cur = snap.cur.min(self.chars.len());
        self.pastes = snap.pastes;
        self.sel_anchor = None;
        true
    }

    fn delete_selection_no_undo(&mut self) -> bool {
        let Some((lo, hi)) = self.selection_range() else {
            return false;
        };
        self.chars.drain(lo..hi);
        self.cur = lo;
        self.sel_anchor = None;
        true
    }

    fn insert_str_no_undo(&mut self, s: &str) {
        for (i, c) in s.chars().enumerate() {
            self.chars.insert(self.cur + i, c);
        }
        self.cur += s.chars().count();
    }

    fn insert_folded_paste(&mut self, content: String) {
        let code = PASTE_SENTINEL_BASE + (self.next_paste_id % (PASTE_SENTINEL_LIMIT - PASTE_SENTINEL_BASE));
        self.next_paste_id = self.next_paste_id.wrapping_add(1);
        let Some(sentinel) = char::from_u32(code) else {
            self.insert_str_no_undo(&content);
            return;
        };
        let char_count = content.chars().count();
        let line_count = content.lines().count().max(1);
        let label = if line_count > 1 {
            format!("[已粘贴 {} 行 · {} 字]", line_count, char_count)
        } else {
            format!("[已粘贴 {} 字]", char_count)
        };
        self.pastes.retain(|p| p.sentinel != sentinel);
        self.pastes.push(PasteBlock {
            sentinel,
            label,
            content,
        });
        self.chars.insert(self.cur, sentinel);
        self.cur += 1;
    }

    /// Insert a clipboard screenshot path as a clean atomic chip (`[截图 #N]`) while keeping
    /// the full quoted file path in `self.text()` for multimodal attachment.
    pub fn insert_image_chip(&mut self, path: &Path) {
        self.push_undo();
        self.delete_selection_no_undo();
        let code = PASTE_SENTINEL_BASE
            + (self.next_paste_id % (PASTE_SENTINEL_LIMIT - PASTE_SENTINEL_BASE));
        self.next_paste_id = self.next_paste_id.wrapping_add(1);
        let content = format!(" \"{}\" ", path.display());
        let Some(sentinel) = char::from_u32(code) else {
            self.insert_str_no_undo(&content);
            return;
        };
        let img_idx = self
            .pastes
            .iter()
            .filter(|p| p.label.starts_with("[截图 #"))
            .count()
            + 1;
        let label = format!("[截图 #{}]", img_idx);
        self.pastes.retain(|p| p.sentinel != sentinel);
        self.pastes.push(PasteBlock {
            sentinel,
            label,
            content,
        });
        self.chars.insert(self.cur, sentinel);
        self.cur += 1;
    }

    fn paste_label(&self, ch: char) -> Option<&str> {
        self.pastes
            .iter()
            .find(|p| p.sentinel == ch)
            .map(|p| p.label.as_str())
    }

    pub fn clear(&mut self) {
        if !self.chars.is_empty() {
            self.push_undo();
        }
        self.chars.clear();
        self.cur = 0;
        self.sel_anchor = None;
        self.pastes.clear();
    }

    pub fn insert(&mut self, c: char) {
        if self.selection_range().is_some() {
            self.push_undo();
            self.delete_selection_no_undo();
        }
        self.chars.insert(self.cur, c);
        self.cur += 1;
    }

    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.push_undo();
        self.delete_selection_no_undo();
        self.insert_str_no_undo(s);
    }

    pub fn backspace(&mut self) {
        if self.selection_range().is_some() {
            self.push_undo();
            self.delete_selection_no_undo();
            return;
        }
        if self.cur > 0 {
            if self.paste_label(self.chars[self.cur - 1]).is_some() {
                self.push_undo();
            }
            self.cur -= 1;
            self.chars.remove(self.cur);
        }
    }

    pub fn delete(&mut self) {
        if self.selection_range().is_some() {
            self.push_undo();
            self.delete_selection_no_undo();
            return;
        }
        if self.cur < self.chars.len() {
            if self.paste_label(self.chars[self.cur]).is_some() {
                self.push_undo();
            }
            self.chars.remove(self.cur);
        }
    }

    pub fn delete_word_back(&mut self) {
        if self.selection_range().is_some() {
            self.push_undo();
            self.delete_selection_no_undo();
            return;
        }
        if self.cur == 0 {
            return;
        }
        self.push_undo();
        while self.cur > 0 && self.chars[self.cur - 1] == ' ' {
            self.cur -= 1;
            self.chars.remove(self.cur);
        }
        while self.cur > 0 && self.chars[self.cur - 1] != ' ' {
            self.cur -= 1;
            self.chars.remove(self.cur);
        }
    }

    pub fn move_left_ext(&mut self, select: bool) {
        if select {
            if self.sel_anchor.is_none() {
                self.sel_anchor = Some(self.cur);
            }
            if self.cur > 0 {
                self.cur -= 1;
            }
        } else if let Some((lo, _)) = self.selection_range() {
            self.cur = lo;
            self.sel_anchor = None;
        } else {
            self.sel_anchor = None;
            if self.cur > 0 {
                self.cur -= 1;
            }
        }
    }

    pub fn move_right_ext(&mut self, select: bool) {
        if select {
            if self.sel_anchor.is_none() {
                self.sel_anchor = Some(self.cur);
            }
            if self.cur < self.chars.len() {
                self.cur += 1;
            }
        } else if let Some((_, hi)) = self.selection_range() {
            self.cur = hi;
            self.sel_anchor = None;
        } else {
            self.sel_anchor = None;
            if self.cur < self.chars.len() {
                self.cur += 1;
            }
        }
    }

    pub fn move_home_ext(&mut self, select: bool) {
        if select {
            if self.sel_anchor.is_none() {
                self.sel_anchor = Some(self.cur);
            }
        } else {
            self.sel_anchor = None;
        }
        self.cur = 0;
    }

    pub fn move_end_ext(&mut self, select: bool) {
        if select {
            if self.sel_anchor.is_none() {
                self.sel_anchor = Some(self.cur);
            }
        } else {
            self.sel_anchor = None;
        }
        self.cur = self.chars.len();
    }

    pub fn move_left(&mut self) {
        self.move_left_ext(false);
    }
    pub fn move_right(&mut self) {
        self.move_right_ext(false);
    }
    pub fn move_home(&mut self) {
        self.move_home_ext(false);
    }
    pub fn move_end(&mut self) {
        self.move_end_ext(false);
    }
    pub fn set(&mut self, s: &str) {
        self.chars = s.chars().collect();
        self.cur = self.chars.len();
        self.sel_anchor = None;
        self.pastes.clear();
    }
    /// `(char_start_index_of_at, fragment)` for an `@path` being typed under the cursor.
    /// Uses char indices exclusively so CJK prefixes never panic when slicing `self.chars`.
    pub fn at_fragment(&self) -> Option<(usize, String)> {
        let cur = self.cur.min(self.chars.len());
        let start = (0..cur).rev().find(|&i| self.chars[i] == '@')?;
        if start > 0 {
            let prev = self.chars[start - 1];
            if !prev.is_whitespace() && prev != '(' {
                return None;
            }
        }
        let frag: String = self.chars[start + 1..cur].iter().collect();
        if frag.contains(' ') || frag.contains('\n') {
            return None;
        }
        Some((start, frag))
    }

    /// Perform Tab completion for `@path`, preserving directory prefix and any trailing text.
    pub fn complete_at_tab(&mut self, cwd: &Path) -> bool {
        let Some((start, frag)) = self.at_fragment() else {
            return false;
        };
        let cands = list_candidates(cwd, &frag);
        if cands.len() != 1 {
            return false;
        }
        let dir_prefix = match frag.rfind('/') {
            Some(i) => &frag[..=i],
            None => "",
        };
        let inserted: Vec<char> = format!("{}{}", dir_prefix, cands[0]).chars().collect();
        let replace_start = start + 1;
        let new_cur = replace_start + inserted.len();
        self.chars.splice(replace_start..self.cur, inserted);
        self.cur = new_cur;
        true
    }
}

impl Default for Buf {
    fn default() -> Self {
        Self::new()
    }
}

fn list_candidates(dir: &Path, frag: &str) -> Vec<String> {
    let (parent, prefix) = match frag.rfind('/') {
        Some(i) => (dir.join(&frag[..i]), frag[i + 1..].to_string()),
        None => (dir.to_path_buf(), frag.to_string()),
    };
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&parent) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') && !prefix.starts_with('.') {
                continue;
            }
            if !name.to_lowercase().starts_with(&prefix.to_lowercase()) {
                continue;
            }
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            out.push(if is_dir { format!("{}/", name) } else { name });
        }
    }
    out.sort();
    out.truncate(24);
    out
}

/// `(cmd, args, desc)` matches for the `/` popup; mirrors `getPopupMatches`.
fn popup_matches(input: &str) -> Vec<(&'static str, &'static str, &'static str)> {
    let t = input.trim_start();
    if !t.starts_with('/') || t.contains(' ') || t.contains('\n') {
        return Vec::new();
    }
    let lower = t.to_lowercase();
    COMMANDS
        .iter()
        .filter(|(c, _, _)| c.starts_with(&lower))
        .map(|(c, a, d)| (*c, *a, *d))
        .collect()
}

fn spaces(n: usize) -> String {
    " ".repeat(n)
}

fn composer_input_width(width: usize) -> usize {
    let w = width.max(30) - 2;
    w.saturating_sub(4).max(16)
}

/// Build the composer block. Returns `(rows, caret_row_index_in_rows, caret_col_1based)`.
pub fn build_bottom(
    info: &BottomInfo,
    buf: &Buf,
    popup: &[(&'static str, &'static str, &'static str)],
    popup_idx: usize,
    width: usize,
) -> (Vec<String>, usize, usize) {
    let w = width.max(30) - 2; // fullWidth()
    let empty_bar = format!(" {}{}{}", bar_bg(), spaces(w), RESET);

    // ── input rows ──
    let max_input_w = composer_input_width(width);
    let q_suffix = if info.busy && info.queued > 0 {
        format!("  [{} queued]", info.queued)
    } else {
        String::new()
    };
    let ph_text = if info.busy {
        format!(
            "Type to steer next step · Enter queue · Ctrl+C stop{}",
            q_suffix
        )
    } else {
        "Ask Mcx to do anything  ·  type / for commands".to_string()
    };
    let placeholder = crate::width::truncate_display(&ph_text, max_input_w.min(68));

    let chars = &buf.chars;
    let sel_range = buf.selection_range();
    // Each rendered cell carries `(char, is_selected, is_paste_chip)`.
    let mut raw_lines: Vec<Vec<(char, bool, bool)>> = Vec::new();
    let mut cur_line: Vec<(char, bool, bool)> = Vec::new();
    let mut caret_line = 0usize;
    let mut caret_col = 0usize;
    let mut caret_idx = 0usize;
    for (i, ch) in chars.iter().enumerate() {
        let is_sel = sel_range.is_some_and(|(lo, hi)| i >= lo && i < hi);
        if *ch == '\n' {
            raw_lines.push(std::mem::take(&mut cur_line));
            if i < buf.cur {
                caret_line = raw_lines.len();
                caret_col = 0;
                caret_idx = 0;
            }
        } else if let Some(label) = buf.paste_label(*ch) {
            for lc in label.chars() {
                cur_line.push((lc, is_sel, true));
                if i < buf.cur {
                    caret_col += char_width(lc);
                    caret_idx += 1;
                }
            }
        } else {
            cur_line.push((*ch, is_sel, false));
            if i < buf.cur {
                caret_col += char_width(*ch);
                caret_idx += 1;
            }
        }
    }
    raw_lines.push(cur_line);

    const MAX_INPUT_LINES: usize = 8;
    let line_count = raw_lines.len();
    let first_line = if line_count > MAX_INPUT_LINES {
        caret_line
            .saturating_sub(MAX_INPUT_LINES - 1)
            .min(line_count - MAX_INPUT_LINES)
    } else {
        0
    };
    let last_line = (first_line + MAX_INPUT_LINES).min(line_count);

    let lead_glyph = if info.busy {
        format!("{}↳{}", accent(), RESET)
    } else {
        format!("{}›{}", muted(), RESET)
    };

    let mut input_rows: Vec<String> = Vec::new();
    let mut caret_row_idx = 0usize;
    let mut caret_display_col = 0usize;

    for (li, cw) in raw_lines
        .iter()
        .enumerate()
        .take(last_line)
        .skip(first_line)
    {
        let is_first = li == 0;
        let is_caret = li == caret_line;

        let mut start = 0usize;
        if is_caret && caret_col > max_input_w.saturating_sub(2) {
            let mut acc = 0usize;
            start = caret_idx.min(cw.len());
            while start > 0 {
                let ch_w = char_width(cw[start - 1].0);
                if acc + ch_w > max_input_w.saturating_sub(4) {
                    break;
                }
                acc += ch_w;
                start -= 1;
            }
        }
        let mut text = String::new();
        let mut used_w = 0usize;
        let mut col = 0usize;
        let mut cur_sel = false;
        let mut cur_chip = false;
        for (i, &(ch, is_sel, is_chip)) in cw.iter().enumerate().skip(start) {
            let ch_w = char_width(ch);
            if used_w + ch_w > max_input_w {
                break;
            }
            if is_caret && i < caret_idx {
                col += ch_w;
            }
            if is_sel != cur_sel || is_chip != cur_chip {
                text.push_str(RESET);
                text.push_str(bar_bg());
                if is_sel {
                    text.push_str("\x1b[7m");
                }
                if is_chip {
                    text.push_str(accent());
                } else {
                    text.push_str(soft_white());
                }
                cur_sel = is_sel;
                cur_chip = is_chip;
            }
            text.push(ch);
            used_w += ch_w;
        }

        let prefix = if is_first {
            format!(" {} {}{} ", bar_bg(), lead_glyph, bar_bg())
        } else {
            format!(" {}   ", bar_bg())
        };

        let (body, vis_w) = if chars.is_empty() {
            (
                format!("{}{}{}{}", muted(), placeholder, RESET, bar_bg()),
                display_width(&placeholder),
            )
        } else {
            (
                format!("{}{}{}{}", soft_white(), text, RESET, bar_bg()),
                used_w,
            )
        };
        // `prefix` fills 3 cells inside `bar_bg()` (`" › "` / `"   "`), so pad to exact `w` cells
        // (eliminates the 1-cell right-edge gap against `empty_bar`).
        let pad_right = spaces(w.saturating_sub(3 + vis_w));
        input_rows.push(format!("{}{}{}{}", prefix, body, pad_right, RESET));
        if is_caret {
            caret_row_idx = input_rows.len() - 1;
            caret_display_col = col;
        }
    }

    // ── popup rows ──
    let mut popup_rows: Vec<String> = Vec::new();
    if !popup.is_empty() {
        let max_w = 76.min(w);
        let label_w = 12usize;
        let text_w = max_w.saturating_sub(label_w + 4).max(12);
        for (i, (cmd, args, desc)) in popup.iter().enumerate() {
            let label = pad_end(&crate::width::truncate_display(cmd, label_w), label_w);
            let right = if args.is_empty() {
                desc.to_string()
            } else {
                format!("{} · {}", args, desc)
            };
            let text_col = crate::width::truncate_display(&right, text_w);
            if i == popup_idx.min(popup.len().saturating_sub(1)) {
                let fill = pad_end(&format!("{} {}", label, text_col), max_w.saturating_sub(3));
                popup_rows.push(format!(
                    " {}{}{} {}{}{}{}",
                    accent(),
                    "▸",
                    RESET,
                    accent_bg(),
                    BOLD,
                    fill,
                    RESET
                ));
            } else {
                popup_rows.push(format!(
                    "   {}{}{} {}{}{}",
                    accent(),
                    label,
                    RESET,
                    muted(),
                    text_col,
                    RESET
                ));
            }
        }
    }

    // ── status row ──
    let effort_part = if info.effort.is_empty() {
        String::new()
    } else {
        format!(" {}", info.effort)
    };
    let model_plain = format!("{}{}", info.model, effort_part);
    let shown_tokens = info.real_tokens.unwrap_or(info.est_tokens);
    let pct = if info.context_window > 0 {
        ((shown_tokens as f64 / info.context_window as f64) * 100.0).round() as u64
    } else {
        0
    }
    .min(100);
    let tok_label_raw = crate::theme::format_tokens(shown_tokens);
    let tok_label = if info.real_tokens.is_some() {
        tok_label_raw.trim_start_matches('~')
    } else {
        tok_label_raw.as_str()
    };
    let win_k = if info.context_window >= 1000 {
        format!("/{}k", info.context_window / 1000)
    } else {
        String::new()
    };
    let tok_plain = match info.cache_hit_pct {
        Some(hit) => format!("{}{} ({}%) · {}% cached", tok_label, win_k, pct, hit),
        None => format!("{}{} ({}%)", tok_label, win_k, pct),
    };
    let path_max = w
        .saturating_sub(display_width(&model_plain) + display_width(&tok_plain) + 8)
        .max(12);
    let dir_plain = crate::width::truncate_display(&format_directory(&info.cwd), path_max);
    let ctx_color = if pct >= 88 {
        red()
    } else if pct >= 70 {
        model_yellow()
    } else {
        muted()
    };
    let status_row = format!(
        " {}{}{} {}·{} {}{}{} {}·{} {}{}{}",
        accent(),
        model_plain,
        RESET,
        crate::theme::sep(),
        RESET,
        path_green(),
        dir_plain,
        RESET,
        crate::theme::sep(),
        RESET,
        ctx_color,
        tok_plain,
        RESET
    );

    // ── hint row (composable compact badges; Ask/YOLO mode badge is NEVER hidden) ──
    let mode_label = if info.approval_mode.is_empty() {
        "Ask"
    } else {
        info.approval_mode.as_str()
    };
    let mode_color = if mode_label.eq_ignore_ascii_case("yolo") {
        yolo_magenta()
    } else {
        accent()
    };
    let mut badges: Vec<(String, String)> = Vec::new();
    if info.scroll_offset > 0 {
        let p = format!("↑ {}L", info.scroll_offset);
        badges.push((p.clone(), format!("{}{}{}", accent(), p, RESET)));
    }
    if info.image_count > 0 {
        let p = format!("📎 {} img", info.image_count);
        badges.push((p.clone(), format!("{}{}{}", accent(), p, RESET)));
    }
    if info.busy && info.queued > 0 {
        let p = format!("↳ {} queued", info.queued);
        badges.push((p.clone(), format!("{}{}{}", accent(), p, RESET)));
    }
    if info.bg_jobs > 0 {
        let p = format!("⚙ {} bg", info.bg_jobs);
        badges.push((p.clone(), format!("{}{}{}", accent(), p, RESET)));
    }
    if info.undo_count > 0 {
        let p = format!("{} undo", info.undo_count);
        badges.push((p.clone(), format!("{}{}{}", model_yellow(), p, RESET)));
    }

    let (right_plain, right_info) = if badges.is_empty() {
        let p = format!("{} (Shift+Tab) · {}", mode_label, info.api_mode);
        (
            p,
            format!(
                "{}{}{} {}(Shift+Tab){} {}·{} {}{}{}",
                mode_color,
                mode_label,
                RESET,
                crate::theme::hint(),
                RESET,
                crate::theme::sep(),
                RESET,
                crate::theme::light_blue(),
                info.api_mode,
                RESET
            ),
        )
    } else {
        badges.push((
            mode_label.to_string(),
            format!("{}{}{}", mode_color, mode_label, RESET),
        ));
        let sep_styled = format!(" {}·{} ", crate::theme::sep(), RESET);
        let p = badges
            .iter()
            .map(|(plain, _)| plain.as_str())
            .collect::<Vec<_>>()
            .join(" · ");
        let s = badges
            .iter()
            .map(|(_, styled)| styled.as_str())
            .collect::<Vec<_>>()
            .join(&sep_styled);
        (p, s)
    };
    let left_full = "✦ Minimal Core, eXecution Refined. ✦";
    let left_plain = crate::width::truncate_display(
        left_full,
        w.saturating_sub(display_width(&right_plain) + 3).max(14),
    );
    let left_styled = crate::theme::gradient_text_3(
        &left_plain,
        (92, 200, 255),
        (139, 156, 255),
        (255, 90, 110),
        true,
    );
    let gap = w
        .saturating_sub(display_width(&left_plain) + display_width(&right_plain))
        .max(2);
    let hint_row = format!(" {}{}{}", left_styled, spaces(gap), right_info);

    let popup_hint = format!(
        "   {}{}{}",
        muted(),
        crate::width::truncate_display(
            "↑/↓ select · Tab fill · Enter run · Shift/Alt+Enter newline",
            w.saturating_sub(4).max(18)
        ),
        RESET
    );

    if popup_rows.is_empty() {
        let mut rows = vec![empty_bar.clone()];
        rows.extend(input_rows);
        rows.push(empty_bar);
        rows.push(status_row);
        rows.push(hint_row);
        (rows, 1 + caret_row_idx, 5 + caret_display_col)
    } else {
        let n = popup_rows.len();
        let mut rows = popup_rows;
        rows.push(empty_bar.clone());
        rows.extend(input_rows);
        rows.push(empty_bar);
        rows.push(popup_hint);
        (rows, n + 1 + caret_row_idx, 5 + caret_display_col)
    }
}

fn pad_end(s: &str, target: usize) -> String {
    let w = display_width(s);
    if w >= target {
        s.to_string()
    } else {
        format!("{}{}", s, spaces(target - w))
    }
}

/// Rebuild the idle bottom block (no popup, empty buffer) and push it into the viewport.
pub fn refresh_bottom(vp: &Arc<Mutex<Viewport>>, info: &Arc<Mutex<BottomInfo>>) {
    let snap = crate::lock_unpoison(info).clone();
    let mut v = crate::lock_unpoison(vp);
    let mut i = snap;
    i.scroll_offset = v.scroll_offset;
    i.busy = v.busy_label.is_some();
    let (rows, caret_row, _) = build_bottom(&i, &Buf::new(), &[], 0, v.width);
    v.set_bottom(rows);
    v.caret_override = Some(4);
    v.caret_bottom_row = caret_row;
    v.render(true);
}

/// The highlight box the JS version prints for a submitted user message.
pub fn render_user_message(text: &str, width: usize) -> String {
    render_user_message_with_prefix(text, "", width)
}

/// Same highlight box with an optional label prefix (e.g. `[steer] `).
/// Uses a subtle 1-cell ice-blue→lavender left accent bar `▎` and slightly darker background
/// so submitted user messages clearly separate from the bottom composer bar.
pub fn render_user_message_with_prefix(text: &str, label_prefix: &str, width: usize) -> String {
    let w = width.max(30) - 2;
    let clean_text = strip_unsafe_ansi(text);
    let full_text = if label_prefix.is_empty() {
        clean_text
    } else {
        format!("{}{}", label_prefix, clean_text)
    };
    let mut wrapped = Vec::new();
    for raw in full_text.split('\n') {
        wrapped.extend(wrap_line(raw, w.saturating_sub(5).max(20)));
    }
    if wrapped.is_empty() {
        wrapped.push(String::new());
    }
    let bg = user_msg_bg();
    let bar = format!("{}▎", accent());
    let mut out = String::new();
    out.push('\n');
    out.push_str(&format!(
        " {}{}{}{}{}\n",
        bg,
        bar,
        bg,
        spaces(w.saturating_sub(1)),
        RESET
    ));
    for (idx, line) in wrapped.iter().enumerate() {
        let prefix = if idx == 0 {
            format!("{}›{}{} ", accent(), RESET, bg)
        } else {
            "  ".to_string()
        };
        let pad = spaces(w.saturating_sub(4 + display_width(line)));
        out.push_str(&format!(
            " {}{}{} {}{}{}{}{}\n",
            bg,
            bar,
            bg,
            prefix,
            soft_white(),
            line,
            pad,
            RESET
        ));
    }
    out.push_str(&format!(
        " {}{}{}{}{}\n\n",
        bg,
        bar,
        bg,
        spaces(w.saturating_sub(1)),
        RESET
    ));
    out
}

pub fn read_line(
    vp: Arc<Mutex<Viewport>>,
    history: &mut History,
    cwd: &Path,
    info: Arc<Mutex<BottomInfo>>,
    initial_draft: &str,
    clipboard_img_fn: Option<&dyn Fn(&Path) -> bool>,
) -> LineOutcome {
    let Some(lease) = crate::inputbus::lease() else {
        std::thread::sleep(std::time::Duration::from_millis(50));
        return LineOutcome::Eof;
    };

    let mut buf = Buf::new();
    if !initial_draft.is_empty() {
        buf.set(initial_draft);
    }
    let mut popup_idx = 0usize;

    let input_layout = std::cell::Cell::new((1usize, 1usize, 5usize)); // (input_top_rel, input_h, bottom_len)
    let mut input_dragging = false;
    let paint = |buf: &Buf, popup_idx: usize| {
        let imgs = extract_prompt_image_paths(&buf.text(), cwd);
        let snap = crate::lock_unpoison(&info).clone();
        let matches = popup_matches(&buf.text());
        let mut v = crate::lock_unpoison(&vp);
        let mut i = snap;
        i.scroll_offset = v.scroll_offset;
        i.busy = v.busy_label.is_some();
        i.image_count = imgs.len();
        let (rows, caret_row, caret_col) = build_bottom(&i, buf, &matches, popup_idx, v.width);
        let top_rel = if matches.is_empty() { 1 } else { matches.len() + 1 };
        input_layout.set((top_rel, buf.visible_line_count(), rows.len()));
        v.set_bottom(rows);
        v.caret_override = Some(caret_col.saturating_sub(1));
        v.caret_bottom_row = caret_row;
        v.render(true);
    };
    paint(&buf, popup_idx);

    let try_paste_clipboard_image = |buf: &mut Buf| -> bool {
        let Some(f) = clipboard_img_fn else {
            return false;
        };
        let tmp = std::env::temp_dir().join(format!(
            "mcx-clip-{}.png",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        if f(&tmp) {
            buf.insert_image_chip(&tmp);
            return true;
        }
        false
    };

    loop {
        let pending = crate::cancel::take_pending();
        let ev = if let Some(first) = pending.first() {
            if pending.len() > 1 {
                crate::cancel::stash_pending(pending[1..].to_vec());
            }
            first.clone()
        } else {
            let idle_wait = crate::lock_unpoison(&vp).idle_poll_timeout();
            match idle_wait {
                Some(dur) => match lease.recv_timeout(dur) {
                    crate::inputbus::RecvResult::Event(e) => e,
                    crate::inputbus::RecvResult::Timeout => {
                        crate::lock_unpoison(&vp).tick_idle();
                        continue;
                    }
                    crate::inputbus::RecvResult::Disconnected => return LineOutcome::Eof,
                },
                None => match lease.recv() {
                    Some(e) => e,
                    None => return LineOutcome::Eof,
                },
            }
        };

        match ev {
            crate::inputbus::InputEvent::Key(k) => {
                if k.kind == KeyEventKind::Release {
                    continue;
                }
                match (k.code, k.modifiers) {
                    // Shift/Alt/Ctrl+Enter：换行；普通回车提交
                    (KeyCode::Enter, m)
                        if m.contains(KeyModifiers::SHIFT)
                            || m.contains(KeyModifiers::ALT)
                            || m.contains(KeyModifiers::CONTROL) =>
                    {
                        buf.insert('\n');
                        popup_idx = 0;
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Enter, _) => {
                        let matches = popup_matches(&buf.text());
                        let raw_line = if !matches.is_empty() {
                            matches[popup_idx.min(matches.len() - 1)].0.to_string()
                        } else {
                            strip_invisible(&buf.text())
                                .trim_end_matches(['\r', '\n'])
                                .to_string()
                        };
                        if raw_line.trim().is_empty() {
                            buf.clear();
                            popup_idx = 0;
                            paint(&buf, popup_idx);
                            continue;
                        }
                        {
                            let mut v = crate::lock_unpoison(&vp);
                            v.clear_selection();
                            v.clear_splash();
                            let msg = render_user_message(&raw_line, v.width);
                            v.ingest(&msg);
                        }
                        // Clear the input bar & any `/` popup immediately on submit so pickers
                        // (e.g. /model, /resume) open over a clean, calm bottom bar.
                        buf.clear();
                        popup_idx = 0;
                        paint(&buf, popup_idx);
                        history.push(raw_line.clone());
                        return LineOutcome::Line(raw_line);
                    }
                    (KeyCode::Char('c' | 'C'), m) if m.contains(KeyModifiers::CONTROL) => {
                        let copied = crate::lock_unpoison(&vp).take_selected_text();
                        if let Some((text, lines)) = copied {
                            if crate::copy_to_clipboard(&text) {
                                crate::lock_unpoison(&vp)
                                    .flash_copy_notice(lines, text.chars().count());
                            }
                        } else if let Some(sel_text) = buf.selected_text() {
                            if crate::copy_to_clipboard(&sel_text) {
                                let lines = sel_text.lines().count().max(1);
                                crate::lock_unpoison(&vp)
                                    .flash_copy_notice(lines, sel_text.chars().count());
                            }
                        } else if !buf.is_empty() {
                            buf.clear();
                            popup_idx = 0;
                            paint(&buf, popup_idx);
                        } else {
                            return LineOutcome::Interrupted;
                        }
                    }
                    (KeyCode::Char('d'), m)
                        if m.contains(KeyModifiers::CONTROL) && buf.is_empty() =>
                    {
                        return LineOutcome::Eof;
                    }
                    (KeyCode::Char('l'), m) if m.contains(KeyModifiers::CONTROL) => {
                        crate::lock_unpoison(&vp).clear_transcript();
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Char('v' | 'V'), m)
                        if m.contains(KeyModifiers::CONTROL) || m.contains(KeyModifiers::ALT) =>
                    {
                        if try_paste_clipboard_image(&mut buf) {
                            popup_idx = 0;
                            paint(&buf, popup_idx);
                        } else if m.contains(KeyModifiers::CONTROL) {
                            if let Some(txt) = mcx_win::get_clipboard_text() {
                                if !txt.is_empty() {
                                    paste_insert(&mut buf, &txt);
                                    popup_idx = 0;
                                    paint(&buf, popup_idx);
                                }
                            }
                        }
                    }
                    (KeyCode::BackTab, _) => {
                        return LineOutcome::ToggleMode(buf.text());
                    }
                    (KeyCode::Tab, m) if m.contains(KeyModifiers::SHIFT) => {
                        return LineOutcome::ToggleMode(buf.text());
                    }
                    (KeyCode::Tab, _) => {
                        if !buf.complete_at_tab(cwd) {
                            let matches = popup_matches(&buf.text());
                            if !matches.is_empty() {
                                let cmd = matches[popup_idx.min(matches.len() - 1)].0;
                                buf.set(&format!("{} ", cmd));
                            }
                        }
                        popup_idx = 0;
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                        buf.clear();
                        popup_idx = 0;
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Char('a' | 'A'), m) if m.contains(KeyModifiers::CONTROL) => {
                        buf.select_all();
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Char('z'), m) if m.contains(KeyModifiers::CONTROL) => {
                        if buf.undo() {
                            popup_idx = 0;
                            paint(&buf, popup_idx);
                        }
                    }
                    (KeyCode::Char('e'), m) if m.contains(KeyModifiers::CONTROL) => {
                        buf.move_end();
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Char('w'), m) if m.contains(KeyModifiers::CONTROL) => {
                        buf.delete_word_back();
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Char('j'), m) if m.contains(KeyModifiers::CONTROL) => {
                        buf.insert('\n');
                        popup_idx = 0;
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Backspace, m) if m.contains(KeyModifiers::CONTROL) => {
                        buf.delete_word_back();
                        popup_idx = 0;
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Backspace, _) => {
                        buf.backspace();
                        popup_idx = 0;
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Delete, _) => {
                        buf.delete();
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Left, m) => {
                        buf.move_left_ext(m.contains(KeyModifiers::SHIFT));
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Right, m) => {
                        buf.move_right_ext(m.contains(KeyModifiers::SHIFT));
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Home, m) => {
                        buf.move_home_ext(m.contains(KeyModifiers::SHIFT));
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::End, m) => {
                        buf.move_end_ext(m.contains(KeyModifiers::SHIFT));
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Up, _) => {
                        let matches = popup_matches(&buf.text());
                        if !matches.is_empty() {
                            popup_idx = if popup_idx == 0 {
                                matches.len() - 1
                            } else {
                                popup_idx - 1
                            };
                        } else if let Some(p) = history.prev(&buf.text()) {
                            buf.set(&p);
                        }
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Down, _) => {
                        let matches = popup_matches(&buf.text());
                        if !matches.is_empty() {
                            popup_idx = (popup_idx + 1) % matches.len();
                        } else if let Some(n) = history.next() {
                            buf.set(&n);
                        }
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Esc, _) => {
                        let cleared_sel = {
                            let mut v = crate::lock_unpoison(&vp);
                            if v.selection.is_some() {
                                v.clear_selection();
                                true
                            } else {
                                false
                            }
                        };
                        if !cleared_sel {
                            if buf.selection_range().is_some() {
                                buf.clear_selection();
                                paint(&buf, popup_idx);
                            } else {
                                buf.clear();
                                popup_idx = 0;
                                paint(&buf, popup_idx);
                            }
                        }
                    }
                    (KeyCode::PageUp, _) => {
                        let step = {
                            let v = crate::lock_unpoison(&vp);
                            (v.height / 2).max(5) as isize
                        };
                        crate::lock_unpoison(&vp).scroll_by(step);
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::PageDown, _) => {
                        let step = {
                            let v = crate::lock_unpoison(&vp);
                            (v.height / 2).max(5) as isize
                        };
                        crate::lock_unpoison(&vp).scroll_by(-step);
                        paint(&buf, popup_idx);
                    }
                    (KeyCode::Char(c), m)
                        if !m.contains(KeyModifiers::CONTROL)
                            && !m.contains(KeyModifiers::ALT)
                            && !c.is_control()
                            && !is_invisible_char(c) =>
                    {
                        buf.insert(c);
                        // Coalesce burst-queued printable chars / pastes before painting once
                        while let Some(next_ev) = lease.try_recv() {
                            match next_ev {
                                crate::inputbus::InputEvent::Key(nk)
                                    if nk.kind != KeyEventKind::Release =>
                                {
                                    if let KeyCode::Char(nc) = nk.code {
                                        if !nk.modifiers.contains(KeyModifiers::CONTROL)
                                            && !nk.modifiers.contains(KeyModifiers::ALT)
                                            && !nc.is_control()
                                            && !is_invisible_char(nc)
                                        {
                                            buf.insert(nc);
                                            continue;
                                        }
                                    }
                                    lease.push_front(crate::inputbus::InputEvent::Key(nk));
                                    break;
                                }
                                crate::inputbus::InputEvent::Paste(pt) if !pt.is_empty() => {
                                    paste_insert(&mut buf, &pt);
                                }
                                other => {
                                    lease.push_front(other);
                                    break;
                                }
                            }
                        }
                        popup_idx = 0;
                        paint(&buf, popup_idx);
                    }
                    _ => {}
                }
            }
            crate::inputbus::InputEvent::Mouse(m) => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let (h, w, has_overlay) = {
                        let v = crate::lock_unpoison(&vp);
                        (v.height, v.width, v.overlay_choice.is_some())
                    };
                    let row = m.row as usize;
                    let col = m.column as usize;
                    // Priority 1: bottom-right `Ask / YOLO (Shift+Tab)` area toggles approval mode
                    if row + 1 == h && col >= w.saturating_sub(26) {
                        return LineOutcome::ToggleMode(buf.text());
                    }
                    let (in_top_rel, in_h, bot_len) = input_layout.get();
                    let in_top = h.saturating_sub(bot_len) + in_top_rel;
                    // Priority 2: click / drag-select inside the composer input box
                    if !has_overlay && row >= in_top && row < in_top + in_h {
                        crate::lock_unpoison(&vp).clear_selection();
                        let idx = buf.hit_test_input(w, row - in_top, col);
                        buf.start_mouse_select(idx);
                        input_dragging = true;
                        paint(&buf, popup_idx);
                    } else if !has_overlay {
                        // Priority 3: drag-select inside transcript body (clear input selection)
                        input_dragging = false;
                        if buf.selection_range().is_some() {
                            buf.clear_selection();
                            paint(&buf, popup_idx);
                        }
                        crate::lock_unpoison(&vp).start_selection(col, row);
                    }
                }
                MouseEventKind::Drag(MouseButton::Left) => {
                    if input_dragging {
                        let (h, w) = {
                            let v = crate::lock_unpoison(&vp);
                            (v.height, v.width)
                        };
                        let (in_top_rel, in_h, bot_len) = input_layout.get();
                        let in_top = h.saturating_sub(bot_len) + in_top_rel;
                        let clamped = (m.row as usize).clamp(in_top, in_top + in_h.saturating_sub(1));
                        let idx = buf.hit_test_input(w, clamped - in_top, m.column as usize);
                        buf.extend_mouse_select(idx);
                        paint(&buf, popup_idx);
                    } else {
                        crate::lock_unpoison(&vp)
                            .extend_selection(m.column as usize, m.row as usize);
                    }
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    if input_dragging {
                        input_dragging = false;
                        if buf.selection_range().is_none() {
                            buf.clear_selection();
                        }
                        paint(&buf, popup_idx);
                    } else {
                        crate::lock_unpoison(&vp)
                            .finish_selection(m.column as usize, m.row as usize);
                    }
                }
                MouseEventKind::ScrollUp => {
                    crate::lock_unpoison(&vp)
                        .scroll_with_selection(3, m.column as usize, m.row as usize);
                    paint(&buf, popup_idx);
                }
                MouseEventKind::ScrollDown => {
                    crate::lock_unpoison(&vp)
                        .scroll_with_selection(-3, m.column as usize, m.row as usize);
                    paint(&buf, popup_idx);
                }
                _ => {}
            },
            crate::inputbus::InputEvent::Resize(w, h) => {
                crate::lock_unpoison(&vp).resize(w, h);
                paint(&buf, popup_idx);
            }
            crate::inputbus::InputEvent::Paste(text) => {
                if text.is_empty() {
                    // Empty bracketed paste = Windows Terminal swallowed Ctrl+V clipboard image!
                    if try_paste_clipboard_image(&mut buf) {
                        popup_idx = 0;
                        paint(&buf, popup_idx);
                    }
                } else {
                    paste_insert(&mut buf, &text);
                    popup_idx = 0;
                    paint(&buf, popup_idx);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::width::strip_ansi;

    #[test]
    fn at_completion_handles_cjk_prefix_without_panic_and_preserves_dir_prefix() {
        let dir = std::env::temp_dir().join(format!("mcx-at-tab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("main.rs"), "fn main() {}").unwrap();

        let mut buf = Buf::new();
        buf.set("请看看 中文 @src/ma");
        assert!(buf.complete_at_tab(&dir));
        assert_eq!(buf.text(), "请看看 中文 @src/main.rs");

        // Also test cursor in middle of text with CJK prefix
        let mut buf2 = Buf::new();
        buf2.set("你好 @src/ma 的逻辑");
        buf2.cur = "你好 @src/ma".chars().count();
        assert!(buf2.complete_at_tab(&dir));
        assert_eq!(buf2.text(), "你好 @src/main.rs 的逻辑");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn composer_input_row_matches_empty_bar_width_and_has_gemini_footer() {
        let info = BottomInfo::default();
        let mut buf = Buf::new();
        buf.set("hello");
        let (rows, _, _) = build_bottom(&info, &buf, &[], 0, 80);
        // rows[0] = top empty bar, rows[1] = input row, rows[2] = bottom empty bar
        assert_eq!(
            display_width(&rows[0]),
            display_width(&rows[1]),
            "input row must align flush with empty bar (no 1-cell right gap)"
        );
        assert_eq!(display_width(&rows[1]), display_width(&rows[2]));
        let footer_plain = strip_ansi(rows.last().unwrap());
        assert!(
            footer_plain.contains("✦ Minimal Core, eXecution Refined. ✦"),
            "footer={footer_plain}"
        );
    }

    #[test]
    fn user_message_has_left_accent_bar_and_strips_unsafe_ansi() {
        let rendered = render_user_message("hello \x1b[2Jworld", 60);
        assert!(!rendered.contains("\x1b[2J"));
        assert!(rendered.contains('▎'));
    }

    #[test]
    fn bottom_bar_keeps_mode_visible_with_badges_and_tiers_context_pct_color() {
        let buf = Buf::new();
        let mut info = BottomInfo {
            model: "m".into(),
            cwd: ".".into(),
            api_mode: "chat".into(),
            approval_mode: "YOLO".into(),
            context_window: 100_000,
            real_tokens: Some(72_000),
            bg_jobs: 1,
            undo_count: 2,
            ..Default::default()
        };
        let (rows, _, _) = build_bottom(&info, &buf, &[], 0, 100);
        assert_eq!(rows.len(), crate::viewport::COMPOSER_ROWS);
        assert!(
            rows[3].contains(model_yellow()),
            "72% should use model_yellow"
        );
        let hint_plain = strip_ansi(&rows[4]);
        assert!(hint_plain.contains("1 bg"), "hint={hint_plain}");
        assert!(hint_plain.contains("2 undo"), "hint={hint_plain}");
        assert!(
            hint_plain.contains("YOLO"),
            "mode must stay visible: {hint_plain}"
        );

        info.real_tokens = Some(90_000);
        let (rows_hi, _, _) = build_bottom(&info, &buf, &[], 0, 100);
        assert!(rows_hi[3].contains(red()), "90% should use red()");
    }

    #[test]
    fn long_paste_folds_into_single_chip_and_deletes_in_one_backspace_or_undo() {
        let mut buf = Buf::new();
        buf.set("前缀 ");
        let long_text = "a".repeat(220);
        paste_insert(&mut buf, &long_text);
        assert_eq!(buf.text(), format!("前缀 {}", long_text));
        buf.backspace();
        assert_eq!(buf.text(), "前缀 ");
        assert!(buf.undo());
        assert_eq!(buf.text(), format!("前缀 {}", long_text));
        assert!(buf.undo());
        assert_eq!(buf.text(), "前缀 ");
    }

    #[test]
    fn select_all_and_shift_selection_replace_or_delete_cleanly() {
        let mut buf = Buf::new();
        buf.set("hello world");
        buf.select_all();
        assert_eq!(buf.selection_range(), Some((0, 11)));
        buf.backspace();
        assert!(buf.is_empty());
        assert!(buf.undo());
        assert_eq!(buf.text(), "hello world");

        for _ in 0..5 {
            buf.move_left_ext(true);
        }
        buf.insert('!');
        assert_eq!(buf.text(), "hello !");
    }

    #[test]
    fn image_chip_expands_to_quoted_path_and_deletes_atomically() {
        let mut buf = Buf::new();
        buf.set("看图 ");
        let p = Path::new(r"C:\Temp\mcx-clip-123.png");
        buf.insert_image_chip(p);
        assert_eq!(buf.text(), "看图  \"C:\\Temp\\mcx-clip-123.png\" ");
        let (rows, _, _) = build_bottom(&BottomInfo::default(), &buf, &[], 0, 80);
        let input_plain = strip_ansi(&rows[1]);
        assert!(input_plain.contains("[截图 #1]"), "row={input_plain}");
        buf.backspace();
        assert_eq!(buf.text(), "看图 ");
        assert!(buf.undo());
        assert_eq!(buf.text(), "看图  \"C:\\Temp\\mcx-clip-123.png\" ");
    }

    #[test]
    fn mouse_click_and_drag_select_in_input_with_cjk_and_backspace_delete() {
        let mut buf = Buf::new();
        buf.set("你好ab\n世界cd");
        let i0 = buf.hit_test_input(80, 0, 4);
        assert_eq!(i0, 0);
        let i1 = buf.hit_test_input(80, 0, 6);
        assert_eq!(i1, 1);
        let i2 = buf.hit_test_input(80, 0, 8);
        assert_eq!(i2, 2);
        let i3 = buf.hit_test_input(80, 1, 8);
        assert_eq!(i3, 7);

        buf.start_mouse_select(i1);
        buf.extend_mouse_select(i3);
        assert_eq!(buf.selection_range(), Some((1, 7)));
        assert_eq!(buf.selected_text().as_deref(), Some("好ab\n世界"));
        buf.backspace();
        assert_eq!(buf.text(), "你cd");
    }

    #[test]
    fn hit_test_input_matches_double_width_midpoint_and_narrow_width() {
        let mut buf = Buf::new();
        buf.set("中文a");
        // Left half of '中' (col 4) -> 0; right half (col 5) -> 1
        assert_eq!(buf.hit_test_input(30, 0, 4), 0);
        assert_eq!(buf.hit_test_input(30, 0, 5), 1);
        // '文' occupies col 6..=7
        assert_eq!(buf.hit_test_input(30, 0, 6), 1);
        assert_eq!(buf.hit_test_input(30, 0, 7), 2);
        // 'a' occupies col 8
        assert_eq!(buf.hit_test_input(30, 0, 8), 2);
        assert_eq!(buf.hit_test_input(30, 0, 9), 3);
        assert_eq!(composer_input_width(30), 24);
    }
}
