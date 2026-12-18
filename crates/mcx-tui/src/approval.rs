//! Ultra-light inline Approval Bar rendered right above the composer via `Viewport::overlay_choice`.
//!
//! Features:
//! - IME-friendly controls: number keys (`1/2/3/4`), arrows (`←/→`), `Enter`/`Esc`, ASCII (`Y/A/S/N`),
//!   common Chinese IME confirmations (`是/好/全/建/改/否/不/拒`), AND SGR mouse left-clicks.
//! - Locks/dims the bottom composer while open and moves the physical cursor onto the approval bar
//!   so Chinese IME composition never drifts into the bottom input box.
//! - `[S]` Suggest mode opens a dedicated 1-line inline feedback input right inside the approval bar:
//!   submitting denies the tool call AND passes the user's exact words straight back to the model.
//! - Sets Windows Terminal `OSC 9;4;4;100` (yellow paused/waiting taskbar state) while waiting.

use crate::cancel::PauseCancelGuard;
use crate::composer::{is_invisible_char, paste_insert, Buf};
use crate::inputbus::{lease, InputEvent, RecvResult};
use crate::theme::{
    accent, accent_bg, bar_bg, green, model_yellow, muted, red, soft_white, BOLD, RESET,
};
use crate::viewport::Viewport;
use crate::width::{display_width, sanitize_single_line, strip_unsafe_ansi, truncate_display};
use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use mcx_core::approval::{ApprovalDecision, ApprovalRequest, RiskLevel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChoiceAction {
    AllowOnce,
    AllowSession,
    AllowAndYolo,
    Suggest,
    Deny,
}

#[derive(Debug, Clone, Copy)]
struct ButtonHitbox {
    start_col: usize,
    end_col: usize,
    action: ChoiceAction,
}

struct OptionSpec {
    key: &'static str,
    label: &'static str,
    color: &'static str,
    action: ChoiceAction,
}

fn option_specs(allow_session_opt: bool, allow_yolo_opt: bool) -> Vec<OptionSpec> {
    if allow_session_opt {
        vec![
            OptionSpec {
                key: "1/Y",
                label: "允许一次",
                color: green(),
                action: ChoiceAction::AllowOnce,
            },
            OptionSpec {
                key: "2/A",
                label: "本会话放行",
                color: accent(),
                action: ChoiceAction::AllowSession,
            },
            OptionSpec {
                key: "3/O",
                label: "放行并切 YOLO",
                color: model_yellow(),
                action: ChoiceAction::AllowAndYolo,
            },
            OptionSpec {
                key: "4/S",
                label: "给建议",
                color: model_yellow(),
                action: ChoiceAction::Suggest,
            },
            OptionSpec {
                key: "5/N",
                label: "拒绝",
                color: red(),
                action: ChoiceAction::Deny,
            },
        ]
    } else if allow_yolo_opt {
        vec![
            OptionSpec {
                key: "1/Y",
                label: "允许一次",
                color: green(),
                action: ChoiceAction::AllowOnce,
            },
            OptionSpec {
                key: "2/O",
                label: "放行并切 YOLO",
                color: model_yellow(),
                action: ChoiceAction::AllowAndYolo,
            },
            OptionSpec {
                key: "3/S",
                label: "给建议",
                color: model_yellow(),
                action: ChoiceAction::Suggest,
            },
            OptionSpec {
                key: "4/N",
                label: "拒绝",
                color: red(),
                action: ChoiceAction::Deny,
            },
        ]
    } else {
        vec![
            OptionSpec {
                key: "1/Y",
                label: "允许一次",
                color: green(),
                action: ChoiceAction::AllowOnce,
            },
            OptionSpec {
                key: "2/S",
                label: "给建议",
                color: model_yellow(),
                action: ChoiceAction::Suggest,
            },
            OptionSpec {
                key: "3/N",
                label: "拒绝",
                color: red(),
                action: ChoiceAction::Deny,
            },
        ]
    }
}

fn build_locked_bottom(width: usize, suggest_mode: bool) -> Vec<String> {
    let w = width.max(30).saturating_sub(2);
    let empty_bar = format!(" {}{}{}", bar_bg(), " ".repeat(w), RESET);
    let msg = if suggest_mode {
        "⏸ 正在上方输入给模型的建议（Enter 发送 · Esc 返回选项）"
    } else {
        "⏸ 等待审批确认（按数字 1-5 / ←→+Enter / 点击上方按钮 · 输入栏已暂停）"
    };
    let disp = truncate_display(msg, w.saturating_sub(4).max(16));
    let pad = " ".repeat(w.saturating_sub(3 + display_width(&disp)));
    let mid = format!(" {}   {}{}{}{}", bar_bg(), muted(), disp, pad, RESET);
    vec![
        empty_bar.clone(),
        mid,
        empty_bar,
        String::new(),
        String::new(),
    ]
}

fn build_approval_rows(
    req: &ApprovalRequest,
    width: usize,
    selected_idx: usize,
    suggest_buf: Option<&Buf>,
) -> (Vec<String>, Vec<ButtonHitbox>, Option<(usize, usize)>) {
    let w = width.max(30).saturating_sub(2);
    let allow_session_opt = req.risk == RiskLevel::WorkspaceWrite;
    let allow_yolo_opt = req.tool_name != "undo_history";

    let (badge_color, badge_text) = match req.risk {
        RiskLevel::WorkspaceWrite => (accent(), "[WRITE]"),
        RiskLevel::ShellOrExternal => (model_yellow(), "[SHELL]"),
        RiskLevel::HighRisk => (red(), "[⚠ HIGH RISK]"),
    };

    let clean_tool = sanitize_single_line(&strip_unsafe_ansi(&req.tool_name));
    let clean_target = sanitize_single_line(&strip_unsafe_ansi(&req.target));
    let clean_summary = sanitize_single_line(&strip_unsafe_ansi(&req.summary));

    let r1_prefix_w = 1 + display_width(badge_text) + 1 + display_width(&clean_tool) + 3;
    let r1_t_max = w.saturating_sub(r1_prefix_w + 1).max(10);
    let r1_target = truncate_display(&clean_target, r1_t_max);
    let r1_pad = " ".repeat(w.saturating_sub(r1_prefix_w + display_width(&r1_target)));
    let line1 = format!(
        " {} {}{}{}{}{} {}{}{} {}·{} {}{}{}{}",
        bar_bg(),
        badge_color,
        BOLD,
        badge_text,
        RESET,
        bar_bg(),
        soft_white(),
        clean_tool,
        RESET,
        bar_bg(),
        muted(),
        soft_white(),
        r1_target,
        r1_pad,
        RESET
    );

    let sum_disp = truncate_display(&clean_summary, w.saturating_sub(4).max(12));
    let r2_pad = " ".repeat(w.saturating_sub(3 + display_width(&sum_disp)));
    let line2 = format!(" {}   {}{}{}{}", bar_bg(), muted(), sum_disp, r2_pad, RESET);

    // Suggest mode: dedicated inline Chinese-IME-friendly input row right inside the approval bar
    if let Some(buf) = suggest_buf {
        let hint = "✎ 拒绝本次操作并告诉模型怎么改（Enter 发送 · Esc 返回选项）";
        let hint_disp = truncate_display(hint, w.saturating_sub(3).max(16));
        let h_pad = " ".repeat(w.saturating_sub(2 + display_width(&hint_disp)));
        let line3 = format!(
            " {} {}{}{}{}{}",
            bar_bg(),
            model_yellow(),
            BOLD,
            hint_disp,
            h_pad,
            RESET
        );

        let raw = buf.text();
        let max_in = w.saturating_sub(5).max(14);
        let (body, vis_w, caret_col) = if raw.is_empty() {
            let ph = truncate_display("输入你的建议（支持中文输入法）…", max_in);
            let vw = display_width(&ph);
            (
                format!("{}{}{}{}", muted(), ph, RESET, bar_bg()),
                vw,
                5usize,
            )
        } else {
            let shown = truncate_display(&raw, max_in);
            let vw = display_width(&shown);
            (
                format!("{}{}{}{}", soft_white(), shown, RESET, bar_bg()),
                vw,
                5 + vw,
            )
        };
        let in_pad = " ".repeat(w.saturating_sub(3 + vis_w));
        let line4 = format!(
            " {} {}›{}{} {}{}{}",
            bar_bg(),
            model_yellow(),
            RESET,
            bar_bg(),
            body,
            in_pad,
            RESET
        );
        return (
            vec![line1, line2, line3, line4],
            Vec::new(),
            Some((3, caret_col)),
        );
    }

    // Choice mode: IME-proof numbered + arrow-selectable + clickable buttons
    let specs = option_specs(allow_session_opt, allow_yolo_opt);
    let sel = selected_idx.min(specs.len().saturating_sub(1));
    let mut hitboxes = Vec::with_capacity(specs.len());
    let mut line3 = format!(" {} ", bar_bg());
    let mut col = 2usize; // 1 leading space + 1 inside bar_bg

    for (idx, opt) in specs.iter().enumerate() {
        if idx > 0 {
            let sep = "  ";
            line3.push_str(&format!("{}{}", bar_bg(), sep));
            col += sep.len();
        }
        let plain = format!(" [{}] {} ", opt.key, opt.label);
        let bw = display_width(&plain);
        hitboxes.push(ButtonHitbox {
            start_col: col,
            end_col: col + bw,
            action: opt.action,
        });
        if idx == sel {
            line3.push_str(&format!(
                "{} {}{}[{}]{}{} {}{} {}",
                accent_bg(),
                opt.color,
                BOLD,
                opt.key,
                RESET,
                accent_bg(),
                BOLD,
                opt.label,
                RESET
            ));
        } else {
            line3.push_str(&format!(
                "{} {}{}[{}]{}{}{} {} {}",
                bar_bg(),
                opt.color,
                BOLD,
                opt.key,
                RESET,
                bar_bg(),
                soft_white(),
                opt.label,
                ""
            ));
        }
        col += bw;
    }

    let used_inside = col.saturating_sub(1);
    let r3_pad = " ".repeat(w.saturating_sub(used_inside));
    line3.push_str(&format!("{}{}{}", bar_bg(), r3_pad, RESET));

    // Park physical cursor at column 2 of row 2 (on the approval bar, NOT inside bottom composer!)
    (vec![line1, line2, line3], hitboxes, Some((2, 2)))
}

fn map_char_to_action(
    ch: char,
    allow_session_opt: bool,
    allow_yolo_opt: bool,
) -> Option<ChoiceAction> {
    match ch {
        '1' | '１' | 'y' | 'Y' | '是' | '好' | '允' | '准' => Some(ChoiceAction::AllowOnce),
        '2' | '２' => {
            if allow_session_opt {
                Some(ChoiceAction::AllowSession)
            } else if allow_yolo_opt {
                Some(ChoiceAction::AllowAndYolo)
            } else {
                Some(ChoiceAction::Suggest)
            }
        }
        '3' | '３' => {
            if allow_session_opt {
                Some(ChoiceAction::AllowAndYolo)
            } else if allow_yolo_opt {
                Some(ChoiceAction::Suggest)
            } else {
                Some(ChoiceAction::Deny)
            }
        }
        '4' | '４' => {
            if allow_session_opt {
                Some(ChoiceAction::Suggest)
            } else if allow_yolo_opt {
                Some(ChoiceAction::Deny)
            } else {
                None
            }
        }
        '5' | '５' if allow_session_opt => Some(ChoiceAction::Deny),
        'a' | 'A' | '全' | '放' if allow_session_opt => Some(ChoiceAction::AllowSession),
        'o' | 'O' | '切' if allow_yolo_opt => Some(ChoiceAction::AllowAndYolo),
        's' | 'S' | '建' | '改' | '说' => Some(ChoiceAction::Suggest),
        'n' | 'N' | '否' | '不' | '拒' => Some(ChoiceAction::Deny),
        _ => None,
    }
}

/// Show the inline approval bar and block until the user chooses Allow / Session / Suggest / Deny.
pub fn prompt_inline_approval(
    vp: &Arc<Mutex<Viewport>>,
    req: &ApprovalRequest,
) -> ApprovalDecision {
    let allow_session_opt = req.risk == RiskLevel::WorkspaceWrite;
    let allow_yolo_opt = req.tool_name != "undo_history";
    let specs = option_specs(allow_session_opt, allow_yolo_opt);

    // Yellow paused taskbar indicator while waiting for human approval
    crate::set_taskbar_progress(4, 100);

    // Pause active CancelGuard so we can borrow the single inputbus lease cleanly
    let _pause_guard = PauseCancelGuard::acquire();

    let (prev_busy, prev_bottom, prev_caret_override, prev_caret_row) = {
        let mut v = crate::lock_unpoison(vp);
        let prev_b = v.busy_label.clone();
        let prev_bot = v.bottom.clone();
        let prev_co = v.caret_override;
        let prev_cr = v.caret_bottom_row;
        v.selection = None;
        v.end_busy();
        (prev_b, prev_bot, prev_co, prev_cr)
    };

    let Some(bus_lease) = lease() else {
        let mut v = crate::lock_unpoison(vp);
        v.overlay_choice = None;
        v.overlay_caret = None;
        v.bottom = prev_bottom;
        v.caret_override = prev_caret_override;
        v.caret_bottom_row = prev_caret_row;
        if let Some(b) = prev_busy {
            v.set_busy_label(&b);
        }
        v.render(true);
        crate::set_taskbar_progress(3, 0);
        return ApprovalDecision::Deny(Some("无法获取终端输入租约，已安全拒绝执行。".into()));
    };

    let mut selected_idx = 0usize;
    let mut suggest_mode = false;
    let mut suggest_buf = Buf::new();

    let paint = |vp: &Arc<Mutex<Viewport>>,
                 sel: usize,
                 in_suggest: bool,
                 sbuf: &Buf|
     -> (usize, Vec<ButtonHitbox>) {
        let mut v = crate::lock_unpoison(vp);
        let vw = v.width;
        v.set_bottom(build_locked_bottom(vw, in_suggest));
        let (rows, hitboxes, caret) = build_approval_rows(req, vw, sel, in_suggest.then_some(sbuf));
        let block_h = 1 + v.bottom.len();
        let top_h = v.height.saturating_sub(block_h).max(1);
        let overlay_n = rows.len().min(top_h);
        let start_row = top_h.saturating_sub(overlay_n);
        let action_row_0based = start_row + overlay_n.saturating_sub(1);
        v.overlay_choice = Some(rows);
        v.overlay_caret = caret;
        v.render(true);
        (action_row_0based, hitboxes)
    };

    let (mut action_row, mut hitboxes) = paint(vp, selected_idx, suggest_mode, &suggest_buf);

    let decision = loop {
        match bus_lease.recv_timeout(Duration::from_millis(80)) {
            RecvResult::Timeout => continue,
            RecvResult::Disconnected => {
                break ApprovalDecision::Deny(Some("输入流已断开，已拒绝执行。".into()));
            }
            RecvResult::Event(ev) => match ev {
                InputEvent::Key(k) => {
                    if k.kind == KeyEventKind::Release {
                        continue;
                    }
                    if suggest_mode {
                        match (k.code, k.modifiers) {
                            (KeyCode::Esc, _) => {
                                suggest_mode = false;
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
                                break ApprovalDecision::Deny(Some(
                                    "用户按 Ctrl+C 取消了审批。".into(),
                                ));
                            }
                            (KeyCode::Enter, _) => {
                                let note = suggest_buf.text().trim().to_string();
                                if note.is_empty() {
                                    break ApprovalDecision::Deny(None);
                                }
                                break ApprovalDecision::Deny(Some(format!(
                                    "用户拒绝了本次操作，并给出建议/指示：{}",
                                    note
                                )));
                            }
                            (KeyCode::Backspace, _) => {
                                suggest_buf.backspace();
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            (KeyCode::Delete, _) => {
                                suggest_buf.delete();
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            (KeyCode::Left, _) => {
                                suggest_buf.move_left();
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            (KeyCode::Right, _) => {
                                suggest_buf.move_right();
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            (KeyCode::Home, _) => {
                                suggest_buf.move_home();
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            (KeyCode::End, _) => {
                                suggest_buf.move_end();
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                                suggest_buf.clear();
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            (KeyCode::Char(c), m)
                                if !m.contains(KeyModifiers::CONTROL)
                                    && !m.contains(KeyModifiers::ALT)
                                    && !c.is_control()
                                    && !is_invisible_char(c) =>
                            {
                                suggest_buf.insert(c);
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Choice mode
                    match (k.code, k.modifiers) {
                        (KeyCode::Left | KeyCode::Up, _) => {
                            selected_idx = if selected_idx == 0 {
                                specs.len() - 1
                            } else {
                                selected_idx - 1
                            };
                            let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                            action_row = u.0;
                            hitboxes = u.1;
                        }
                        (KeyCode::Right | KeyCode::Down | KeyCode::Tab, _) => {
                            selected_idx = (selected_idx + 1) % specs.len();
                            let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                            action_row = u.0;
                            hitboxes = u.1;
                        }
                        (KeyCode::Enter, _) => match specs[selected_idx].action {
                            ChoiceAction::AllowOnce => break ApprovalDecision::AllowOnce,
                            ChoiceAction::AllowSession => break ApprovalDecision::AllowSession,
                            ChoiceAction::AllowAndYolo => break ApprovalDecision::AllowAndYolo,
                            ChoiceAction::Suggest => {
                                suggest_mode = true;
                                let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                action_row = u.0;
                                hitboxes = u.1;
                            }
                            ChoiceAction::Deny => break ApprovalDecision::Deny(None),
                        },
                        (KeyCode::Esc, _) => break ApprovalDecision::Deny(None),
                        (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
                            break ApprovalDecision::Deny(Some(
                                "用户按 Ctrl+C 取消了审批。".into(),
                            ));
                        }
                        (KeyCode::Char(c), m)
                            if !m.contains(KeyModifiers::CONTROL)
                                && !m.contains(KeyModifiers::ALT) =>
                        {
                            if let Some(act) =
                                map_char_to_action(c, allow_session_opt, allow_yolo_opt)
                            {
                                match act {
                                    ChoiceAction::AllowOnce => break ApprovalDecision::AllowOnce,
                                    ChoiceAction::AllowSession => {
                                        break ApprovalDecision::AllowSession;
                                    }
                                    ChoiceAction::AllowAndYolo => {
                                        break ApprovalDecision::AllowAndYolo;
                                    }
                                    ChoiceAction::Suggest => {
                                        suggest_mode = true;
                                        let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                        action_row = u.0;
                                        hitboxes = u.1;
                                    }
                                    ChoiceAction::Deny => break ApprovalDecision::Deny(None),
                                }
                            }
                        }
                        _ => {}
                    }
                }
                InputEvent::Paste(text) => {
                    if suggest_mode {
                        paste_insert(&mut suggest_buf, &text);
                        let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                        action_row = u.0;
                        hitboxes = u.1;
                    } else if let Some(first) = text.trim().chars().next() {
                        if let Some(act) =
                            map_char_to_action(first, allow_session_opt, allow_yolo_opt)
                        {
                            match act {
                                ChoiceAction::AllowOnce => break ApprovalDecision::AllowOnce,
                                ChoiceAction::AllowSession => break ApprovalDecision::AllowSession,
                            ChoiceAction::AllowAndYolo => break ApprovalDecision::AllowAndYolo,
                                ChoiceAction::Suggest => {
                                    suggest_mode = true;
                                    let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                    action_row = u.0;
                                    hitboxes = u.1;
                                }
                                ChoiceAction::Deny => break ApprovalDecision::Deny(None),
                            }
                        }
                    }
                }
                InputEvent::Mouse(m) => match m.kind {
                    MouseEventKind::Down(MouseButton::Left) if !suggest_mode => {
                        if (m.row as usize) == action_row {
                            let col = m.column as usize;
                            if let Some(hb) = hitboxes
                                .iter()
                                .find(|h| col >= h.start_col && col < h.end_col)
                            {
                                match hb.action {
                                    ChoiceAction::AllowOnce => break ApprovalDecision::AllowOnce,
                                    ChoiceAction::AllowSession => {
                                        break ApprovalDecision::AllowSession;
                                    }
                                    ChoiceAction::AllowAndYolo => {
                                        break ApprovalDecision::AllowAndYolo;
                                    }
                                    ChoiceAction::Suggest => {
                                        suggest_mode = true;
                                        let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                                        action_row = u.0;
                                        hitboxes = u.1;
                                    }
                                    ChoiceAction::Deny => break ApprovalDecision::Deny(None),
                                }
                            }
                        }
                    }
                    MouseEventKind::ScrollUp => {
                        crate::lock_unpoison(vp).scroll_by(3);
                    }
                    MouseEventKind::ScrollDown => {
                        crate::lock_unpoison(vp).scroll_by(-3);
                    }
                    _ => {}
                },
                InputEvent::Resize(w, h) => {
                    crate::lock_unpoison(vp).resize(w, h);
                    let u = paint(vp, selected_idx, suggest_mode, &suggest_buf);
                    action_row = u.0;
                    hitboxes = u.1;
                }
            },
        }
    };

    drop(bus_lease);
    {
        let mut v = crate::lock_unpoison(vp);
        v.overlay_choice = None;
        v.overlay_caret = None;
        v.bottom = prev_bottom;
        v.caret_override = prev_caret_override;
        v.caret_bottom_row = prev_caret_row;
        if let Some(b) = prev_busy {
            v.set_busy_label(&b);
        }
        v.render(true);
    }
    crate::set_taskbar_progress(3, 0);
    decision
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::width::strip_ansi;

    #[test]
    fn high_risk_approval_bar_hides_session_option_and_shows_suggest_and_warning() {
        let req = ApprovalRequest {
            tool_name: "shell".into(),
            risk: RiskLevel::HighRisk,
            target: "rm -rf /tmp/test".into(),
            summary: "cwd: /tmp".into(),
        };
        let (rows, hitboxes, caret) = build_approval_rows(&req, 90, 0, None);
        assert_eq!(rows.len(), 3);
        assert!(caret.is_some());
        let plain: String = rows
            .iter()
            .map(|r| strip_ansi(r))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("HIGH RISK"));
        assert!(plain.contains("[1/Y] 允许一次"));
        assert!(plain.contains("[2/O] 放行并切 YOLO"));
        assert!(plain.contains("[3/S] 给建议"));
        assert!(plain.contains("[4/N] 拒绝"));
        assert!(!plain.contains("本会话放行"));
        assert_eq!(hitboxes.len(), 4);
    }

    #[test]
    fn workspace_write_approval_bar_exposes_four_ime_safe_options_and_suggest_input() {
        let req = ApprovalRequest {
            tool_name: "edit_file".into(),
            risk: RiskLevel::WorkspaceWrite,
            target: "src/main.rs".into(),
            summary: "+4 -2 lines".into(),
        };
        let (rows, hitboxes, _) = build_approval_rows(&req, 110, 0, None);
        let plain = strip_ansi(&rows[2]);
        assert!(plain.contains("[1/Y] 允许一次"));
        assert!(plain.contains("[2/A] 本会话放行"));
        assert!(plain.contains("[3/O] 放行并切 YOLO"));
        assert!(plain.contains("[4/S] 给建议"));
        assert!(plain.contains("[5/N] 拒绝"));
        assert_eq!(hitboxes.len(), 5);

        // Chinese & number shortcuts work even under Chinese IME
        assert_eq!(
            map_char_to_action('1', true, true),
            Some(ChoiceAction::AllowOnce)
        );
        assert_eq!(
            map_char_to_action('是', true, true),
            Some(ChoiceAction::AllowOnce)
        );
        assert_eq!(
            map_char_to_action('3', true, true),
            Some(ChoiceAction::AllowAndYolo)
        );
        assert_eq!(
            map_char_to_action('o', true, true),
            Some(ChoiceAction::AllowAndYolo)
        );
        assert_eq!(
            map_char_to_action('切', true, true),
            Some(ChoiceAction::AllowAndYolo)
        );
        assert_eq!(
            map_char_to_action('4', true, true),
            Some(ChoiceAction::Suggest)
        );
        assert_eq!(
            map_char_to_action('s', true, true),
            Some(ChoiceAction::Suggest)
        );
        assert_eq!(
            map_char_to_action('建', true, true),
            Some(ChoiceAction::Suggest)
        );
        assert_eq!(map_char_to_action('否', true, true), Some(ChoiceAction::Deny));

        // undo_history(restore) must hide YOLO switch button and ignore 'o'
        let undo_req = ApprovalRequest {
            tool_name: "undo_history".into(),
            risk: RiskLevel::HighRisk,
            target: "undo_history(action=\"restore\")".into(),
            summary: "回滚最近一次文件快照".into(),
        };
        let (urows, uhitboxes, _) = build_approval_rows(&undo_req, 90, 0, None);
        let uplain = strip_ansi(&urows[2]);
        assert!(!uplain.contains("YOLO"), "undo_history must not show YOLO button: {uplain}");
        assert_eq!(uhitboxes.len(), 3);
        assert_eq!(map_char_to_action('o', false, false), None);
        assert_eq!(
            map_char_to_action('2', false, false),
            Some(ChoiceAction::Suggest)
        );
        assert_eq!(
            map_char_to_action('3', false, false),
            Some(ChoiceAction::Deny)
        );

        // Suggest mode renders inline input row with physical cursor on row 3
        let mut buf = Buf::new();
        buf.set("只改 foo.rs 别删目录");
        let (srows, _, scaret) = build_approval_rows(&req, 90, 0, Some(&buf));
        assert_eq!(srows.len(), 4);
        assert!(strip_ansi(&srows[3]).contains("只改 foo.rs 别删目录"));
        assert_eq!(scaret.unwrap().0, 3);
    }
}
