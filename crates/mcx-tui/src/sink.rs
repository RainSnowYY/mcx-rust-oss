//! `UiSink` implementation that renders into the alt-screen viewport.
//!
//! Features:
//! - Live character-by-character streaming preview via `Viewport::live_line`
//! - Dynamic Markdown table width synced to actual `vp.width` (auto-degrades to stacked cards)
//! - Plan box (`update_plan`), diff previews, steer notifications, replay, and shared Choice overlay.

use crate::composer::render_user_message_with_prefix;
use crate::markdown::MarkdownStream;
use crate::theme::{
    accent, add_bg, del_bg, green, muted, osc8_file_link, red, soft_white, BOLD, DIM, RESET,
};
use crate::viewport::Viewport;
use crate::width::{display_width, sanitize_single_line, strip_unsafe_ansi, truncate_display};
use mcx_core::agent::UiSink;
use mcx_core::approval::{ApprovalDecision, ApprovalRequest};
use mcx_core::tools::PlanStep;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

struct StreamCore {
    md: MarkdownStream,
    line_buf: String,
    pending: VecDeque<char>,
    last_reveal: Option<Instant>,
    tty: bool,
    notify: Arc<Notify>,
}

impl StreamCore {
    /// Feed one already-unwrapped chunk through the markdown renderer and refresh live preview.
    fn commit_chunk(&mut self, vp: &Arc<Mutex<Viewport>>, chunk: &str, streaming: bool) {
        let mut v = crate::lock_unpoison(vp);
        self.md.set_width(v.width);
        self.line_buf.push_str(chunk);
        let mut lines = Vec::new();
        while let Some(i) = self.line_buf.find('\n') {
            let line: String = self.line_buf.drain(..=i).collect();
            let line = line.trim_end_matches(['\n', '\r']);
            lines.extend(self.md.line(line));
        }
        if !lines.is_empty() {
            let mut out = String::new();
            for l in lines {
                out.push_str(&l);
                out.push('\n');
            }
            v.live_line.clear();
            v.ingest_deferred(&out);
        }
        let preview = if self.line_buf.is_empty() {
            String::new()
        } else {
            self.md.preview_partial(&self.line_buf)
        };
        if streaming {
            v.set_stream_live(preview);
        } else {
            v.live_line = preview;
        }
        v.render(false);
    }

    /// Light adaptive catch-up pacing for interactive TTY bursts only.
    fn pump(&mut self, vp: &Arc<Mutex<Viewport>>, force: bool) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        let now = Instant::now();
        if !force {
            if let Some(last) = self.last_reveal {
                if now.duration_since(last) < Duration::from_millis(16) {
                    return false;
                }
            }
        }
        self.last_reveal = Some(now);
        let plen = self.pending.len();
        let in_code = self.md.in_code();
        let budget = if plen > 180 {
            plen
        } else if in_code && plen > 60 {
            (plen / 2).max(24)
        } else if in_code {
            16
        } else if plen > 80 {
            (plen / 4).max(12)
        } else {
            5
        };
        let take = budget.min(plen).max(1);
        let mut chunk = String::with_capacity(take);
        for _ in 0..take {
            if let Some(c) = self.pending.pop_front() {
                chunk.push(c);
            }
        }
        self.commit_chunk(vp, &chunk, true);
        true
    }
}

/// Ticker-side handle that drains a large TTY SSE burst smoothly at ~60fps without blocking the agent.
pub struct StreamPump {
    vp: Arc<Mutex<Viewport>>,
    stream: Arc<Mutex<StreamCore>>,
    notify: Arc<Notify>,
}

impl StreamPump {
    /// Event-driven drain loop: sleeps on `Notify` when the queue is empty (zero idle polling).
    pub async fn run(self) {
        loop {
            if crate::lock_unpoison(&self.stream).pending.is_empty() {
                self.notify.notified().await;
                continue;
            }
            let more = {
                let mut core = crate::lock_unpoison(&self.stream);
                if core.pending.is_empty() {
                    false
                } else {
                    let _ = core.pump(&self.vp, false);
                    !core.pending.is_empty()
                }
            };
            if more {
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
        }
    }
    pub fn tick(&self) {
        let mut core = crate::lock_unpoison(&self.stream);
        core.pump(&self.vp, false);
    }
    pub fn has_pending(&self) -> bool {
        !crate::lock_unpoison(&self.stream).pending.is_empty()
    }
}

pub struct TuiSink {
    vp: Arc<Mutex<Viewport>>,
    cwd: PathBuf,
    stream: Arc<Mutex<StreamCore>>,
    /// True while the model's final-answer text is actively streaming.
    pub streaming_text: bool,
    tool_started: Option<Instant>,
    reasoning_tail: String,
    reasoning_newline_pending: bool,
    last_reasoning_push: Option<Instant>,
    computer_streak: usize,
}

impl TuiSink {
    pub fn new(vp: Arc<Mutex<Viewport>>) -> Self {
        let w = crate::lock_unpoison(&vp).width;
        let tty = !cfg!(test) && {
            use std::io::IsTerminal;
            std::io::stdout().is_terminal() && std::io::stdin().is_terminal()
        };
        Self {
            vp,
            cwd: std::env::current_dir().unwrap_or_default(),
            stream: Arc::new(Mutex::new(StreamCore {
                md: MarkdownStream::with_width(w),
                line_buf: String::new(),
                pending: VecDeque::new(),
                last_reveal: None,
                tty,
                notify: Arc::new(Notify::new()),
            })),
            streaming_text: false,
            tool_started: None,
            reasoning_tail: String::new(),
            reasoning_newline_pending: false,
            last_reasoning_push: None,
            computer_streak: 0,
        }
    }

    pub fn stream_pump(&self) -> StreamPump {
        let notify = crate::lock_unpoison(&self.stream).notify.clone();
        StreamPump {
            vp: self.vp.clone(),
            stream: self.stream.clone(),
            notify,
        }
    }

    fn clear_reasoning_state(&mut self) {
        self.reasoning_tail.clear();
        self.reasoning_newline_pending = false;
        self.last_reasoning_push = None;
    }

    pub fn set_cwd(&mut self, cwd: PathBuf) {
        self.cwd = cwd;
    }

    fn linkify_tool_label(&self, label: &str) -> String {
        let (tool, rest) = match label.split_once(' ') {
            Some(pair) => pair,
            None => return label.to_string(),
        };
        if !matches!(
            tool,
            "read_file" | "edit_file" | "write_file" | "view_image" | "list_files"
        ) {
            return label.to_string();
        }
        let (raw_path, suffix) = match rest.strip_suffix(" [parallel]") {
            Some(p) => (p, " [parallel]"),
            None => (rest, ""),
        };
        if raw_path.is_empty() || raw_path.starts_with('(') {
            return label.to_string();
        }
        let p = Path::new(raw_path);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.cwd.join(p)
        };
        format!("{} {}{}", tool, osc8_file_link(raw_path, &abs), suffix)
    }

    fn finish_markdown(&mut self) {
        self.finish_markdown_with(Vec::new());
    }

    fn finish_markdown_with(&mut self, before: Vec<String>) {
        self.streaming_text = false;
        let mut core = crate::lock_unpoison(&self.stream);
        core.last_reveal = None;
        let mut v = crate::lock_unpoison(&self.vp);
        core.md.set_width(v.width);
        let mut all = before;
        // Never swallow un-revealed paced text (e.g. when `on_tool_start` interrupts a burst):
        // drain the pending queue first, then render complete lines + the remaining partial line.
        let pending: String = core.pending.drain(..).collect();
        core.line_buf.push_str(&pending);
        while let Some(i) = core.line_buf.find('\n') {
            let line: String = core.line_buf.drain(..=i).collect();
            let line = line.trim_end_matches(['\n', '\r']);
            all.extend(core.md.line(line));
        }
        let tail = std::mem::take(&mut core.line_buf);
        if !tail.trim().is_empty() {
            all.extend(core.md.line(tail.trim_end_matches('\r')));
        }
        all.extend(core.md.flush());
        v.clear_stream_live();
        if all.is_empty() {
            v.render(true);
        } else {
            let mut out = String::new();
            for l in all {
                out.push_str(&l);
                out.push('\n');
            }
            v.ingest(&out);
        }
    }
}

fn format_ms(ms: u128) -> String {
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}ms", ms)
    }
}

impl UiSink for TuiSink {
    fn on_reasoning_delta(&mut self, text: &str) {
        let clean = strip_unsafe_ansi(text);
        let mut changed = false;
        for ch in clean.chars() {
            if ch == '\n' {
                self.reasoning_newline_pending = true;
                continue;
            }
            if ch == '\r' || ch == '\t' {
                if !self.reasoning_newline_pending && !self.reasoning_tail.ends_with(' ') {
                    self.reasoning_tail.push(' ');
                    changed = true;
                }
                continue;
            }
            if ch.is_control() {
                continue;
            }
            if self.reasoning_newline_pending {
                if ch.is_whitespace() {
                    continue;
                }
                self.reasoning_tail.clear();
                self.reasoning_newline_pending = false;
            }
            if ch.is_whitespace() && self.reasoning_tail.ends_with(' ') {
                continue;
            }
            self.reasoning_tail.push(ch);
            changed = true;
        }
        // Keep the latest ~90 display columns so long unbroken reasoning lines stay responsive.
        let max_tail_cols = 90usize;
        if display_width(&self.reasoning_tail) > max_tail_cols {
            let chars: Vec<char> = self.reasoning_tail.chars().collect();
            let mut kept = Vec::new();
            let mut w = 0usize;
            for &c in chars.iter().rev() {
                let cw = crate::width::char_width(c);
                if w + cw > max_tail_cols {
                    break;
                }
                w += cw;
                kept.push(c);
            }
            kept.reverse();
            self.reasoning_tail = kept.into_iter().collect();
        }
        if !changed {
            return;
        }
        let trimmed = self.reasoning_tail.trim();
        if trimmed.is_empty() {
            return;
        }
        let should_push = match self.last_reasoning_push {
            None => true,
            Some(t) => t.elapsed() >= std::time::Duration::from_millis(50),
        };
        if should_push {
            self.last_reasoning_push = Some(std::time::Instant::now());
            let mut v = crate::lock_unpoison(&self.vp);
            v.set_reasoning_preview(Some(trimmed.to_string()));
            v.tick_busy();
        }
    }

    fn on_text_delta(&mut self, text: &str) {
        self.clear_reasoning_state();
        self.computer_streak = 0;
        self.streaming_text = true;
        {
            let mut v = crate::lock_unpoison(&self.vp);
            v.end_busy();
        }
        let mut core = crate::lock_unpoison(&self.stream);
        let n = text.chars().count();
        let newlines = text.matches('\n').count();
        let burst = core.tty && (n > 24 || (newlines >= 2 && n > 12));
        if !burst && core.pending.is_empty() {
            core.commit_chunk(&self.vp, text, true);
            core.last_reveal = Some(Instant::now());
        } else {
            core.pending.extend(text.chars());
            core.pump(&self.vp, true);
            if !core.pending.is_empty() {
                core.notify.notify_one();
            }
        }
    }

    fn on_text_done(&mut self) {
        self.clear_reasoning_state();
        self.streaming_text = false;
        let before = {
            let mut core = crate::lock_unpoison(&self.stream);
            let pending: String = core.pending.drain(..).collect();
            core.last_reveal = None;
            let width = crate::lock_unpoison(&self.vp).width;
            core.md.set_width(width);
            core.line_buf.push_str(&pending);
            let mut rendered = Vec::new();
            while let Some(i) = core.line_buf.find('\n') {
                let line: String = core.line_buf.drain(..=i).collect();
                let line = line.trim_end_matches(['\n', '\r']);
                rendered.extend(core.md.line(line));
            }
            let tail = std::mem::take(&mut core.line_buf);
            if !tail.trim().is_empty() {
                rendered.extend(core.md.line(tail.trim_end_matches('\r')));
            }
            crate::lock_unpoison(&self.vp).set_reasoning_preview(None);
            rendered
        };
        self.finish_markdown_with(before);
    }

    fn on_tool_start(&mut self, label: &str) {
        self.clear_reasoning_state();
        self.finish_markdown();
        self.tool_started = Some(std::time::Instant::now());
        let clean = sanitize_single_line(&strip_unsafe_ansi(label));
        let mut v = crate::lock_unpoison(&self.vp);
        v.set_busy_label(&format!("Running {}", clean));
        v.render(true);
    }

    fn on_tool_result(&mut self, label: &str, ok: bool, summary: &str) {
        self.clear_reasoning_state();
        let ms = self
            .tool_started
            .take()
            .map(|t| t.elapsed().as_millis())
            .unwrap_or(0);
        let clean_label = sanitize_single_line(&strip_unsafe_ansi(label));
        let clean_summary = strip_unsafe_ansi(summary);
        let mut v = crate::lock_unpoison(&self.vp);
        v.end_busy();

        // Compact single-line folding for consecutive successful `computer` steps
        // (breaks immediately on error or any other tool/text).
        if ok && clean_label.starts_with("computer") {
            self.computer_streak += 1;
            let detail = clean_label
                .strip_prefix("computer · ")
                .unwrap_or(&clean_label);
            let compact = format!(
                " {}{}✓{} {}computer ({}步){} {}· {} · {}{}",
                green(),
                BOLD,
                RESET,
                BOLD,
                self.computer_streak,
                RESET,
                muted(),
                detail,
                format_ms(ms),
                RESET
            );
            if self.computer_streak == 1 {
                v.ingest(&format!("{}\n", compact));
            } else {
                v.replace_last_raw_line(compact);
            }
            v.set_busy_label("thinking");
            return;
        }
        self.computer_streak = 0;

        let bullet = if ok {
            format!("{}{}●{}", green(), BOLD, RESET)
        } else {
            format!("{}{}●{}", red(), BOLD, RESET)
        };
        let linked_label = self.linkify_tool_label(&clean_label);
        let mut text = format!(
            " {} {}{}{} {}· {}{}\n",
            bullet,
            BOLD,
            linked_label,
            RESET,
            muted(),
            format_ms(ms),
            RESET
        );
        let first = clean_summary.lines().next().unwrap_or("");
        if !first.is_empty() && first != "(无输出)" {
            let preview = truncate_display(first, 72);
            text.push_str(&format!("   {}└ {}{}\n", muted(), preview, RESET));
        }
        v.ingest(&text);
        v.set_busy_label("thinking");
    }

    fn on_plan(&mut self, explanation: Option<&str>, plan: &[PlanStep]) {
        self.computer_streak = 0;
        let mut v = crate::lock_unpoison(&self.vp);
        let mut out = format!(" {}●{} {}Updated Plan{}\n", accent(), RESET, BOLD, RESET);
        if let Some(exp) = explanation.filter(|s| !s.trim().is_empty()) {
            let clean_exp = sanitize_single_line(&strip_unsafe_ansi(exp));
            out.push_str(&format!("   {}└ {}{}\n", muted(), clean_exp, RESET));
        }
        for p in plan {
            let clean_step = sanitize_single_line(&strip_unsafe_ansi(&p.step));
            match p.status.as_str() {
                "completed" => {
                    out.push_str(&format!(
                        "   {}✔{} {}{}{}\n",
                        green(),
                        RESET,
                        muted(),
                        clean_step,
                        RESET
                    ));
                }
                "in_progress" => {
                    out.push_str(&format!(
                        "   {}{}▸{} {}{}{}\n",
                        accent(),
                        BOLD,
                        RESET,
                        BOLD,
                        clean_step,
                        RESET
                    ));
                }
                _ => {
                    out.push_str(&format!("   {}□ {}{}\n", muted(), clean_step, RESET));
                }
            }
        }
        out.push('\n');
        v.ingest(&out);
    }

    fn on_steer_injected(&mut self, text: &str) {
        self.computer_streak = 0;
        let mut v = crate::lock_unpoison(&self.vp);
        let box_str =
            render_user_message_with_prefix(&strip_unsafe_ansi(text), "[steer] ", v.width);
        v.ingest(&box_str);
    }

    fn on_notice(&mut self, text: &str) {
        self.computer_streak = 0;
        let clean = strip_unsafe_ansi(text);
        let mut v = crate::lock_unpoison(&self.vp);
        v.ingest(&format!("{}{}{}\n", soft_white(), clean.trim_end(), RESET));
    }

    fn on_replay(&mut self, pairs: &[(String, String)]) {
        self.computer_streak = 0;
        let mut v = crate::lock_unpoison(&self.vp);
        v.clear_splash();
        crate::replay::replay(&mut v, pairs);
        v.render(true);
    }

    fn on_choice(&mut self, title: &str, candidates: &[(String, String)]) -> Option<usize> {
        crate::choice::Choice::new(self.vp.clone()).open(title, candidates)
    }

    fn on_choice_or_input(
        &mut self,
        title: &str,
        candidates: &[(String, String)],
        input_hint: &str,
    ) -> mcx_core::agent::ChoicePick {
        crate::choice::Choice::new(self.vp.clone()).open_or_input(title, candidates, input_hint)
    }

    fn on_ask_user(
        &mut self,
        question: &str,
        options: &[mcx_core::agent::AskUserOption],
    ) -> mcx_core::agent::AskUserAnswer {
        self.finish_markdown();
        crate::choice::prompt_ask_user(&self.vp, question, options)
    }

    fn request_approval(&mut self, req: &ApprovalRequest) -> ApprovalDecision {
        self.finish_markdown();
        crate::approval::prompt_inline_approval(&self.vp, req)
    }

    fn on_diff(&mut self, rel_path: &str, removed: &[String], added: &[String], show_path: bool) {
        self.computer_streak = 0;
        const MAX_LINES: usize = 24;
        let clean_rel = sanitize_single_line(&strip_unsafe_ansi(rel_path));
        let mut v = crate::lock_unpoison(&self.vp);
        let max_w = (v.width.saturating_sub(3)).max(40);
        let mut out = String::new();
        if show_path {
            let p = Path::new(&clean_rel);
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                self.cwd.join(p)
            };
            let linked = osc8_file_link(&clean_rel, &abs);
            out.push_str(&format!("   {}{}{}\n", muted(), linked, RESET));
        }
        let mut printed = 0usize;
        let push =
            |bg: &str, mark: &str, mark_color: &str, body: &str, num: usize, out: &mut String| {
                let clean = strip_unsafe_ansi(body).replace('\t', "    ");
                let body = truncate_display(&clean, max_w.saturating_sub(8));
                let pad = " ".repeat(max_w.saturating_sub(8 + display_width(&body)));
                out.push_str(&format!(
                    "   {}{}{:>4} {}{}{}{} {}{}{}\n",
                    bg, DIM, num, RESET, bg, mark_color, mark, body, pad, RESET
                ));
            };
        for line in removed {
            if printed >= MAX_LINES {
                break;
            }
            push(del_bg(), "-", red(), line, printed + 1, &mut out);
            printed += 1;
        }
        for (add_no, line) in (1usize..).zip(added.iter()) {
            if printed >= MAX_LINES {
                break;
            }
            push(add_bg(), "+", green(), line, add_no, &mut out);
            printed += 1;
        }
        let total = removed.len() + added.len();
        if total > MAX_LINES {
            out.push_str(&format!(
                "   {}… +{} more diff lines in {}{}\n",
                muted(),
                total - MAX_LINES,
                clean_rel,
                RESET
            ));
        }
        v.ingest(&out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::Screen;
    use crate::viewport::SharedSink;
    use crate::width::strip_ansi;

    #[test]
    fn streaming_cursor_keeps_standalone_breath_after_newline_and_clears_on_done() {
        let out = SharedSink::new();
        let vp = Arc::new(Mutex::new(Viewport::new(Box::new(out.clone()), 60, 14)));
        crate::lock_unpoison(&vp).open();
        let mut sink = TuiSink::new(vp.clone());
        assert!(!sink.streaming_text);

        sink.on_text_delta("hello\n");
        assert!(sink.streaming_text);
        {
            let v = crate::lock_unpoison(&vp);
            assert!(v.stream_cursor_active);
            let plain = strip_ansi(&v.live_line);
            assert_eq!(plain.trim(), "▍", "empty line must keep standalone breathing cursor: {:?}", v.live_line);
        }

        sink.on_text_delta("world");
        {
            let v = crate::lock_unpoison(&vp);
            let plain = strip_ansi(&v.live_line);
            assert!(plain.contains("world") && plain.contains('▍'), "{plain:?}");
        }

        sink.on_text_done();
        assert!(!sink.streaming_text);
        {
            let v = crate::lock_unpoison(&vp);
            assert!(!v.stream_cursor_active);
            assert!(v.live_line.is_empty());
        }
        let mut scr = Screen::new(60, 14);
        scr.apply(&out.take());
        let text = scr.text().join("\n");
        assert!(text.contains("hello") && text.contains("world"), "{text:?}");
        assert!(!text.contains('▍'), "cursor must disappear after done: {text:?}");
    }

    #[test]
    fn short_delta_after_unfinished_long_burst_preserves_order() {
        let out = SharedSink::new();
        let vp = Arc::new(Mutex::new(Viewport::new(Box::new(out.clone()), 80, 14)));
        crate::lock_unpoison(&vp).open();
        let mut sink = TuiSink::new(vp.clone());
        crate::lock_unpoison(&sink.stream).tty = true;
        let long = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        sink.on_text_delta(long);
        {
            let core = crate::lock_unpoison(&sink.stream);
            assert!(!core.pending.is_empty(), "long burst should leave pending chars");
        }
        // A short packet arriving while the queue is still draining must queue behind it.
        sink.on_text_delta("tail");
        {
            let core = crate::lock_unpoison(&sink.stream);
            let pending: String = core.pending.iter().collect();
            assert!(pending.ends_with("tail"), "short packet jumped ahead: {pending:?}");
        }
        sink.on_text_done();
        let mut scr = Screen::new(80, 14);
        scr.apply(&out.take());
        let text = scr.text().join("\n");
        let expected = format!("{}tail", long);
        assert!(
            text.contains(&expected),
            "streamed chunks reordered: expected {expected:?} in {text:?}"
        );
    }

    #[test]
    fn tool_start_flushes_unrevealed_paced_tail() {
        let out = SharedSink::new();
        let vp = Arc::new(Mutex::new(Viewport::new(Box::new(out.clone()), 80, 14)));
        crate::lock_unpoison(&vp).open();
        let mut sink = TuiSink::new(vp.clone());
        crate::lock_unpoison(&sink.stream).tty = true;
        let long = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        sink.on_text_delta(long);
        assert!(!crate::lock_unpoison(&sink.stream).pending.is_empty());
        sink.on_tool_start("read_file demo.txt");
        let mut scr = Screen::new(80, 14);
        scr.apply(&out.take());
        let text = scr.text().join("\n");
        assert!(
            text.contains(long),
            "on_tool_start swallowed unrevealed streamed text: {text:?}"
        );
    }

    #[test]
    fn tool_start_cancels_streaming_cursor() {
        let out = SharedSink::new();
        let vp = Arc::new(Mutex::new(Viewport::new(Box::new(out.clone()), 60, 14)));
        crate::lock_unpoison(&vp).open();
        let mut sink = TuiSink::new(vp.clone());
        sink.on_text_delta("partial");
        assert!(crate::lock_unpoison(&vp).stream_cursor_active);
        sink.on_tool_start("read_file foo.txt");
        assert!(!sink.streaming_text);
        assert!(!crate::lock_unpoison(&vp).stream_cursor_active);
    }

    #[test]
    fn consecutive_computer_results_fold_into_one_line_and_break_on_error() {
        let out = SharedSink::new();
        let vp = Arc::new(Mutex::new(Viewport::new(Box::new(out.clone()), 80, 14)));
        crate::lock_unpoison(&vp).open();
        let mut sink = TuiSink::new(vp.clone());

        sink.on_tool_result("computer · 截屏", true, "ok");
        sink.on_tool_result("computer · 点击 (500, 320) [Notepad]", true, "ok");
        sink.on_tool_result("computer · 粘贴 12 字 [Notepad]", true, "ok");
        assert_eq!(sink.computer_streak, 3);

        let mut scr = Screen::new(80, 14);
        scr.apply(&out.take());
        let rows_ok = scr.text();
        let comp_lines: Vec<&String> = rows_ok
            .iter()
            .filter(|l| l.contains("computer ("))
            .collect();
        assert_eq!(
            comp_lines.len(),
            1,
            "consecutive computer ok steps must fold: {:?}",
            rows_ok
        );
        assert!(
            comp_lines[0].contains("computer (3步)"),
            "{}",
            comp_lines[0]
        );
        assert!(comp_lines[0].contains("粘贴 12 字"), "{}", comp_lines[0]);

        // Failure immediately breaks folding and preserves error detail
        sink.on_tool_result("computer · 点击 (10, 10)", false, "自保护硬拦截");
        assert_eq!(sink.computer_streak, 0);
        scr.apply(&out.take());
        let full = scr.text().join("\n");
        assert!(
            full.contains("自保护硬拦截"),
            "error detail must stay visible: {full}"
        );
    }
}
