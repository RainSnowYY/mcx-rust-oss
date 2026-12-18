//! 交互式选择器（列表类交互的唯一实现，对齐 JS `openPicker` + Rust overlay）。
//!
//! 特性：
//! 1. **悬浮 overlay，不进 transcript** —— 48 个模型也不会把底部栏顶出屏幕。
//! 2. **实时输入过滤** —— 直接打字搜模型/目录/会话，光标落在过滤栏（兼容中文输入法）。
//! 3. **数字 1-9 快选 + ↑/↓/PgUp/PgDn 翻页 + 滚轮双向翻正文（互不抢）**。
//! 4. **独占一次 `inputbus` 租约**，退出自动归还，零死锁、零调试杂音。

use crate::inputbus::InputEvent;
use crate::theme::{accent, accent_bg, bar_bg, muted, soft_white, BOLD, RESET};
use crate::viewport::Viewport;
use crate::width::{display_width, sanitize_single_line, strip_unsafe_ansi, truncate_display};
use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use mcx_core::agent::ChoicePick;
use mcx_core::tools::PlatformHooks;
use std::sync::{Arc, Mutex};

const PAGE: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceOutcome {
    Selected(usize),
    Cancelled,
    TimedOut,
}

const ASK_USER_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

pub struct Choice {
    vp: Arc<Mutex<Viewport>>,
}

impl Choice {
    pub fn new(vp: Arc<Mutex<Viewport>>) -> Self {
        Self { vp }
    }

    /// 弹出选择器。`candidates` 是 `(label, desc)`；返回 0 基下标，Esc / Ctrl+C 返回 None。
    pub fn open(&self, title: &str, candidates: &[(String, String)]) -> Option<usize> {
        match self.open_with_timeout(title, candidates, None) {
            ChoiceOutcome::Selected(i) => Some(i),
            ChoiceOutcome::Cancelled | ChoiceOutcome::TimedOut => None,
        }
    }

    /// 支持“列表选择 + 直接粘贴/拖入自由路径”的选择器（供 `/cd` 使用）。
    pub fn open_or_input(
        &self,
        title: &str,
        candidates: &[(String, String)],
        input_hint: &str,
    ) -> ChoicePick {
        match self.open_inner(title, candidates, None, Some(input_hint)) {
            InnerOutcome::Selected(i) => ChoicePick::Selected(i),
            InnerOutcome::Input(s) => ChoicePick::Input(s),
            InnerOutcome::Cancelled | InnerOutcome::TimedOut => ChoicePick::Cancelled,
        }
    }

    /// 带可选空闲超时的选择器；`None` 表示永不超时（手动选择器保持原行为）。
    pub fn open_with_timeout(
        &self,
        title: &str,
        candidates: &[(String, String)],
        idle_timeout: Option<std::time::Duration>,
    ) -> ChoiceOutcome {
        match self.open_inner(title, candidates, idle_timeout, None) {
            InnerOutcome::Selected(i) => ChoiceOutcome::Selected(i),
            InnerOutcome::TimedOut => ChoiceOutcome::TimedOut,
            InnerOutcome::Cancelled | InnerOutcome::Input(_) => ChoiceOutcome::Cancelled,
        }
    }

    fn open_inner(
        &self,
        title: &str,
        candidates: &[(String, String)],
        idle_timeout: Option<std::time::Duration>,
        direct_input_hint: Option<&str>,
    ) -> InnerOutcome {
        let allow_direct_input = direct_input_hint.is_some();
        if candidates.is_empty() && !allow_direct_input {
            return InnerOutcome::Cancelled;
        }

        // 进入选择器前必须清掉 busy 状态，防止 75ms ticker 重写 spinner 行盖住提示
        {
            let mut v = crate::lock_unpoison(&self.vp);
            v.end_busy();
            v.overlay_choice = Some(Vec::new());
            v.render(true);
        }

        let Some(lease) = crate::inputbus::lease() else {
            let mut v = crate::lock_unpoison(&self.vp);
            v.overlay_choice = None;
            v.overlay_caret = None;
            v.spinner_line.clear();
            v.render(true);
            return InnerOutcome::Cancelled;
        };

        let clean_title = sanitize_single_line(&strip_unsafe_ansi(title));
        let head_title = clean_title.as_str();
        let clean_candidates: Vec<(String, String)> = candidates
            .iter()
            .map(|(lab, desc)| {
                (
                    sanitize_single_line(&strip_unsafe_ansi(lab)),
                    sanitize_single_line(&strip_unsafe_ansi(desc)),
                )
            })
            .collect();
        let mut query = String::new();
        let mut cur = 0usize; // 高亮条目（在 filtered 里的序号）
        let mut scroll_top = 0usize;

        let filter_indices = |q: &str| -> Vec<usize> {
            let ql = q.trim().to_ascii_lowercase();
            if ql.is_empty() {
                return (0..clean_candidates.len()).collect();
            }
            if allow_direct_input && looks_like_explicit_path(q) {
                return Vec::new();
            }
            clean_candidates
                .iter()
                .enumerate()
                .filter(|(_, (lab, desc))| {
                    lab.to_ascii_lowercase().contains(&ql)
                        || desc.to_ascii_lowercase().contains(&ql)
                })
                .map(|(i, _)| i)
                .collect()
        };

        let paint = |vp: &Arc<Mutex<Viewport>>,
                     query: &str,
                     filtered: &[usize],
                     scroll_top: &mut usize,
                     cur: &mut usize| {
            let mut v = crate::lock_unpoison(vp);
            let w = v.width.max(30).saturating_sub(2);
            // 留出：标题(1) + 过滤栏(1) + 翻页计数(1) = 3 行开销
            let max_list_h = v.height.saturating_sub(v.bottom.len() + 5).clamp(3, PAGE);

            if filtered.is_empty() {
                *cur = 0;
                *scroll_top = 0;
            } else {
                if *cur >= filtered.len() {
                    *cur = filtered.len() - 1;
                }
                if *cur < *scroll_top {
                    *scroll_top = *cur;
                }
                if *cur >= *scroll_top + max_list_h {
                    *scroll_top = *cur + 1 - max_list_h;
                }
            }

            let mut rows = Vec::new();
            let head = format!(
                " {}{}▸ {}{} {}· {}/{} · ↑↓/PgDn 翻页 · 滚轮看正文{}",
                accent(),
                BOLD,
                head_title,
                RESET,
                muted(),
                if filtered.is_empty() { 0 } else { *cur + 1 },
                filtered.len(),
                RESET
            );
            rows.push(head);

            // 过滤输入框
            let filter_max = w.saturating_sub(8).max(12);
            let placeholder = direct_input_hint.unwrap_or("打字实时筛选（清空时 1-9 快选）…");
            let (disp, vis_w, caret_col) = if query.is_empty() {
                let p = truncate_display(placeholder, filter_max);
                let vw = display_width(&p);
                (format!("{}{}{}{}", muted(), p, RESET, bar_bg()), vw, 5)
            } else {
                let q = truncate_display(query, filter_max);
                let vw = display_width(&q);
                (
                    format!("{}{}{}{}", soft_white(), q, RESET, bar_bg()),
                    vw,
                    5 + vw,
                )
            };
            let pad = " ".repeat(w.saturating_sub(5 + vis_w));
            rows.push(format!(
                " {} {}⌕{}{} {}{}{}",
                bar_bg(),
                accent(),
                RESET,
                bar_bg(),
                disp,
                pad,
                RESET
            ));

            if filtered.is_empty() {
                if allow_direct_input && !query.trim().is_empty() {
                    let body = format!("↳ 按 Enter 切换到路径：{}", query.trim());
                    let full = pad_end(
                        &truncate_display(&body, w.saturating_sub(3)),
                        w.saturating_sub(3),
                    );
                    rows.push(format!(
                        " {}▸{} {}{}{}{}",
                        accent(),
                        RESET,
                        accent_bg(),
                        BOLD,
                        full,
                        RESET
                    ));
                } else {
                    rows.push(format!("   {}(无匹配项){}", muted(), RESET));
                }
            } else {
                let end = (*scroll_top + max_list_h).min(filtered.len());
                let slice = &filtered[*scroll_top..end];
                let label_w = slice
                    .iter()
                    .map(|&idx| display_width(&clean_candidates[idx].0) + 2)
                    .max()
                    .unwrap_or(18)
                    .clamp(18, (w / 2).clamp(20, 42));

                for (local_i, &orig_idx) in slice.iter().enumerate() {
                    let global_i = *scroll_top + local_i;
                    let (label, desc) = &clean_candidates[orig_idx];
                    let num_tag = if query.is_empty() && local_i < 9 {
                        format!("{}.", local_i + 1)
                    } else {
                        "  ".to_string()
                    };
                    let lab = pad_end(&truncate_display(label, label_w), label_w);
                    let desc_w = w.saturating_sub(label_w + 10).max(8);
                    let dsc = truncate_display(desc, desc_w);
                    if global_i == *cur {
                        let body = if dsc.is_empty() {
                            format!("{} {}", num_tag, lab)
                        } else {
                            format!("{} {} · {}", num_tag, lab, dsc)
                        };
                        let full = pad_end(
                            &truncate_display(&body, w.saturating_sub(3)),
                            w.saturating_sub(3),
                        );
                        rows.push(format!(
                            " {}▸{} {}{}{}{}",
                            accent(),
                            RESET,
                            accent_bg(),
                            BOLD,
                            full,
                            RESET
                        ));
                    } else if dsc.is_empty() {
                        rows.push(format!(
                            "   {}{} {}{}{}",
                            muted(),
                            num_tag,
                            soft_white(),
                            lab,
                            RESET
                        ));
                    } else {
                        rows.push(format!(
                            "   {}{} {}{}{} {}· {}{}",
                            muted(),
                            num_tag,
                            soft_white(),
                            lab,
                            RESET,
                            muted(),
                            dsc,
                            RESET
                        ));
                    }
                }
                if filtered.len() > max_list_h {
                    rows.push(format!(
                        "   {}显示 {}-{} / 共 {} 条（↓/PgDn 翻页）{}",
                        muted(),
                        *scroll_top + 1,
                        end,
                        filtered.len(),
                        RESET
                    ));
                }
            }

            v.overlay_choice = Some(rows);
            v.overlay_caret = Some((1, caret_col));
            v.spinner_line = if allow_direct_input {
                format!(
                    " {}↑↓ 选择 · Ctrl+V 粘贴 / 拖入文件夹 · Enter 确认 · 1-9 快选 · Esc 取消{}",
                    muted(),
                    RESET
                )
            } else {
                format!(
                    " {}↑↓ 选择 · 打字筛选 · Enter 确认 · 1-9 快选 · Esc 取消{}",
                    muted(),
                    RESET
                )
            };
            v.render(true);
        };

        let mut filtered = filter_indices(&query);
        paint(&self.vp, &query, &filtered, &mut scroll_top, &mut cur);

        let mut last_activity = std::time::Instant::now();
        let out = loop {
            let pending = crate::cancel::take_pending();
            let ev: InputEvent = if let Some(first) = pending.first() {
                if pending.len() > 1 {
                    crate::cancel::stash_pending(pending[1..].to_vec());
                }
                last_activity = std::time::Instant::now();
                first.clone()
            } else {
                match lease.recv_timeout(std::time::Duration::from_millis(200)) {
                    crate::inputbus::RecvResult::Event(e) => {
                        last_activity = std::time::Instant::now();
                        e
                    }
                    crate::inputbus::RecvResult::Timeout => {
                        if idle_timeout.is_some_and(|t| last_activity.elapsed() >= t) {
                            break InnerOutcome::TimedOut;
                        }
                        continue;
                    }
                    crate::inputbus::RecvResult::Disconnected => break InnerOutcome::Cancelled,
                }
            };

            match ev {
                InputEvent::Key(k) => {
                    if k.kind == KeyEventKind::Release {
                        continue;
                    }
                    match (k.code, k.modifiers) {
                        (KeyCode::Esc, _) => break InnerOutcome::Cancelled,
                        (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
                            break InnerOutcome::Cancelled
                        }
                        (KeyCode::Enter, _) => {
                            if let Some(&orig_idx) = filtered.get(cur) {
                                break InnerOutcome::Selected(orig_idx);
                            }
                            if allow_direct_input && !query.trim().is_empty() {
                                break InnerOutcome::Input(query.trim().to_string());
                            }
                        }
                        (KeyCode::Up, _) => {
                            if !filtered.is_empty() {
                                cur = if cur == 0 {
                                    filtered.len() - 1
                                } else {
                                    cur - 1
                                };
                            }
                        }
                        (KeyCode::Down, _) => {
                            if !filtered.is_empty() {
                                cur = (cur + 1) % filtered.len();
                            }
                        }
                        (KeyCode::PageUp, _) => {
                            if !filtered.is_empty() {
                                cur = cur.saturating_sub(PAGE);
                                scroll_top = scroll_top.saturating_sub(PAGE);
                            }
                        }
                        (KeyCode::PageDown, _) => {
                            if !filtered.is_empty() {
                                cur = (cur + PAGE).min(filtered.len() - 1);
                            }
                        }
                        (KeyCode::Backspace, _) => {
                            query.pop();
                            filtered = filter_indices(&query);
                            cur = 0;
                            scroll_top = 0;
                        }
                        (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                            query.clear();
                            filtered = filter_indices(&query);
                            cur = 0;
                            scroll_top = 0;
                        }
                        (KeyCode::Char('v'), m) if m.contains(KeyModifiers::CONTROL) => {
                            if let Some(clip) = mcx_win::HostPlatform.get_clipboard_text() {
                                apply_pasted_query(&mut query, &clip, allow_direct_input);
                                filtered = filter_indices(&query);
                                cur = 0;
                                scroll_top = 0;
                            }
                        }
                        // 无筛选词时，1-9 快选当前页的第 1..9 项
                        (KeyCode::Char(c), m)
                            if query.is_empty()
                                && c.is_ascii_digit()
                                && !m.contains(KeyModifiers::CONTROL)
                                && !m.contains(KeyModifiers::ALT) =>
                        {
                            let d = c.to_digit(10).unwrap_or(0) as usize;
                            if (1..=9).contains(&d) {
                                let target_pos = scroll_top + (d - 1);
                                if let Some(&orig_idx) = filtered.get(target_pos) {
                                    break InnerOutcome::Selected(orig_idx);
                                }
                            }
                        }
                        (KeyCode::Char(c), m)
                            if !m.contains(KeyModifiers::CONTROL)
                                && !m.contains(KeyModifiers::ALT)
                                && !c.is_control()
                                && !crate::composer::is_invisible_char(c) =>
                        {
                            query.push(c);
                            filtered = filter_indices(&query);
                            cur = 0;
                            scroll_top = 0;
                        }
                        _ => {}
                    }
                    paint(&self.vp, &query, &filtered, &mut scroll_top, &mut cur);
                }
                InputEvent::Paste(s) => {
                    apply_pasted_query(&mut query, &s, allow_direct_input);
                    filtered = filter_indices(&query);
                    cur = 0;
                    scroll_top = 0;
                    paint(&self.vp, &query, &filtered, &mut scroll_top, &mut cur);
                }
                InputEvent::Mouse(m) => match m.kind {
                    MouseEventKind::ScrollUp => {
                        crate::lock_unpoison(&self.vp).scroll_by(3);
                    }
                    MouseEventKind::ScrollDown => {
                        crate::lock_unpoison(&self.vp).scroll_by(-3);
                    }
                    _ => {}
                },
                InputEvent::Resize(w, h) => {
                    crate::lock_unpoison(&self.vp).resize(w, h);
                    paint(&self.vp, &query, &filtered, &mut scroll_top, &mut cur);
                }
            }
        };

        drop(lease);

        {
            let mut v = crate::lock_unpoison(&self.vp);
            v.overlay_choice = None;
            v.overlay_caret = None;
            v.spinner_line.clear();
            v.render(true);
        }
        out
    }
}

enum InnerOutcome {
    Selected(usize),
    Input(String),
    Cancelled,
    TimedOut,
}

fn looks_like_explicit_path(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with(['"', '\'', '~', '/', '\\'])
        || t.starts_with("& ")
        || t.starts_with("file:///")
        || t.starts_with("FILE:///")
    {
        return true;
    }
    let bytes = t.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn apply_pasted_query(query: &mut String, raw: &str, allow_direct_input: bool) {
    let clean: String = raw
        .chars()
        .filter(|&c| !c.is_control() && !crate::composer::is_invisible_char(c))
        .collect();
    if clean.is_empty() {
        return;
    }
    if allow_direct_input && looks_like_explicit_path(&clean) {
        *query = clean.trim().to_string();
    } else {
        query.push_str(&clean);
    }
}

fn pad_end(s: &str, target: usize) -> String {
    let w = display_width(s);
    if w >= target {
        s.to_string()
    } else {
        format!("{}{}", s, " ".repeat(target - w))
    }
}

/// 轻量 `ask_user` 交互弹窗：自动暂停 `CancelGuard` 租约；
/// 支持选项快选 + 自定义单行输入 + Esc 跳过 + 15 分钟无操作自动超时（有按键/粘贴/滚轮自动重置计时）。
pub fn prompt_ask_user(
    vp: &Arc<Mutex<Viewport>>,
    question: &str,
    options: &[mcx_core::agent::AskUserOption],
) -> mcx_core::agent::AskUserAnswer {
    use mcx_core::agent::AskUserAnswer;
    let _pause = crate::cancel::PauseCancelGuard::acquire();

    if !options.is_empty() {
        let mut candidates: Vec<(String, String)> = options
            .iter()
            .map(|o| (o.label.clone(), o.description.clone()))
            .collect();
        let custom_idx = candidates.len();
        candidates.push(("自定义输入…".to_string(), "手动输入你的回答".to_string()));

        match Choice::new(vp.clone()).open_with_timeout(
            question,
            &candidates,
            Some(ASK_USER_IDLE_TIMEOUT),
        ) {
            ChoiceOutcome::Cancelled => return AskUserAnswer::Cancelled,
            ChoiceOutcome::TimedOut => return AskUserAnswer::TimedOut,
            ChoiceOutcome::Selected(i) if i < custom_idx => {
                return AskUserAnswer::Selected(options[i].label.clone());
            }
            ChoiceOutcome::Selected(_) => {} // 继续进入下方自由输入框
        }
    }

    prompt_free_text_overlay(vp, question, ASK_USER_IDLE_TIMEOUT)
}

fn prompt_free_text_overlay(
    vp: &Arc<Mutex<Viewport>>,
    question: &str,
    idle_timeout: std::time::Duration,
) -> mcx_core::agent::AskUserAnswer {
    use mcx_core::agent::AskUserAnswer;
    {
        let mut v = crate::lock_unpoison(vp);
        v.end_busy();
        v.overlay_choice = Some(Vec::new());
        v.render(true);
    }

    let Some(lease) = crate::inputbus::lease() else {
        let mut v = crate::lock_unpoison(vp);
        v.overlay_choice = None;
        v.overlay_caret = None;
        v.render(true);
        return AskUserAnswer::NonInteractive;
    };

    let title = sanitize_single_line(&strip_unsafe_ansi(question));
    let mut input = String::new();
    let mut last_activity = std::time::Instant::now();

    let paint = |vp: &Arc<Mutex<Viewport>>, buf: &str| {
        let mut v = crate::lock_unpoison(vp);
        let w = v.width.max(30).saturating_sub(2);
        let prefix = " › ";
        let shown = truncate_display(buf, w.saturating_sub(6));
        let rows = vec![
            format!(
                "{}{} ? {}{}",
                bar_bg(),
                accent(),
                truncate_display(&title, w.saturating_sub(4)),
                RESET
            ),
            format!("{}{}{}{}{}", bar_bg(), soft_white(), prefix, shown, RESET),
            format!(
                "{}{} Enter 提交 · Esc 跳过（15 分钟无操作自动默认）{}",
                bar_bg(),
                muted(),
                RESET
            ),
        ];
        let caret_col = (1 + display_width(prefix) + display_width(&shown)).min(v.width);
        v.overlay_choice = Some(rows);
        v.overlay_caret = Some((1, caret_col));
        v.render(true);
    };

    paint(vp, &input);
    let answer = loop {
        match lease.recv_timeout(std::time::Duration::from_millis(200)) {
            crate::inputbus::RecvResult::Disconnected => break AskUserAnswer::Cancelled,
            crate::inputbus::RecvResult::Timeout => {
                if last_activity.elapsed() >= idle_timeout {
                    break AskUserAnswer::TimedOut;
                }
                continue;
            }
            crate::inputbus::RecvResult::Event(ev) => {
                last_activity = std::time::Instant::now();
                match ev {
                    InputEvent::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                        KeyCode::Esc => break AskUserAnswer::Cancelled,
                        KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                            break AskUserAnswer::Cancelled
                        }
                        KeyCode::Enter => {
                            let trimmed = input.trim().to_string();
                            if trimmed.is_empty() {
                                break AskUserAnswer::Cancelled;
                            }
                            break AskUserAnswer::Custom(trimmed);
                        }
                        KeyCode::Backspace => {
                            input.pop();
                            paint(vp, &input);
                        }
                        KeyCode::Char(ch)
                            if !k.modifiers.contains(KeyModifiers::CONTROL)
                                && !ch.is_control()
                                && !crate::composer::is_invisible_char(ch) =>
                        {
                            input.push(ch);
                            paint(vp, &input);
                        }
                        _ => {}
                    },
                    InputEvent::Paste(text) => {
                        for ch in text.chars() {
                            if !ch.is_control() && !crate::composer::is_invisible_char(ch) {
                                input.push(ch);
                            }
                        }
                        paint(vp, &input);
                    }
                    InputEvent::Mouse(m) => match m.kind {
                        MouseEventKind::ScrollUp => crate::lock_unpoison(vp).scroll_by(3),
                        MouseEventKind::ScrollDown => crate::lock_unpoison(vp).scroll_by(-3),
                        _ => {}
                    },
                    InputEvent::Resize(w, h) => {
                        crate::lock_unpoison(vp).resize(w, h);
                        paint(vp, &input);
                    }
                    _ => {}
                }
            }
        }
    };

    drop(lease);
    {
        let mut v = crate::lock_unpoison(vp);
        v.overlay_choice = None;
        v.overlay_caret = None;
        v.render(true);
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_path_detection_and_paste_replace_for_cd_picker() {
        assert!(looks_like_explicit_path(r"C:\Users\dev\Desktop\proj"));
        assert!(looks_like_explicit_path(r#""E:\GLM工作区\桌宠""#));
        assert!(looks_like_explicit_path("& 'E:\\my dir'"));
        assert!(looks_like_explicit_path("~/Desktop"));
        assert!(!looks_like_explicit_path("deepseek"));

        let mut q = "old".to_string();
        apply_pasted_query(&mut q, "\"E:\\GLM工作区\\桌宠\"\r\n", true);
        assert_eq!(q, "\"E:\\GLM工作区\\桌宠\"");
    }
}
