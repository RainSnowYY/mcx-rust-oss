//! 回合进行中的统一输入守卫：`CancelGuard`（支持 Ctrl+C 中止 + 滚轮/PgUp 翻页 + 中途插话 Steering）。
//!
//! 关键修复：
//! - 明确处理 `RecvResult::Timeout`：超时继续等 `stop` 标志，绝不再像旧版那样 100ms 无键就退出导致 Ctrl+C 失灵！
//! - 运行期间滚轮/PgUp/PgDn/Resize 依然丝滑有效。
//! - 运行期间可以在底部输入框继续打字插话（Enter 排入队列，Esc 清草稿），回合结束若草稿未提交会无缝移交给下一轮 Composer。

use crate::composer::{build_bottom, paste_insert, BottomInfo, Buf};
use crate::inputbus::{lease, InputEvent, RecvResult};
use crate::viewport::Viewport;
use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use mcx_core::commands::strip_invisible;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// 回合期间遗留的未消费事件（非 Steering 模式或特殊交接用）
static PENDING_GLOBAL: Mutex<Vec<InputEvent>> = Mutex::new(Vec::new());

/// When `true`, an active `CancelGuard` temporarily releases its `inputbus` lease so
/// mid-turn inline approval prompts can cleanly read keyboard/mouse input without deadlock.
static PAUSE_FOR_MODAL: AtomicBool = AtomicBool::new(false);
static MODAL_RELEASED: AtomicBool = AtomicBool::new(false);

/// RAII guard that pauses an active `CancelGuard` so a mid-turn modal (e.g. approval bar)
/// can borrow the single `inputbus` lease cleanly, and resumes `CancelGuard` on drop.
pub struct PauseCancelGuard;

impl PauseCancelGuard {
    pub fn acquire() -> Self {
        PAUSE_FOR_MODAL.store(true, Ordering::Release);
        // Wait briefly for CancelGuard's 40ms poll loop to drop its lease (if active)
        let deadline = std::time::Instant::now() + Duration::from_millis(160);
        while !MODAL_RELEASED.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        Self
    }
}

impl Drop for PauseCancelGuard {
    fn drop(&mut self) {
        PAUSE_FOR_MODAL.store(false, Ordering::Release);
    }
}

pub fn take_pending() -> Vec<InputEvent> {
    std::mem::take(&mut crate::lock_unpoison(&PENDING_GLOBAL))
}

pub fn stash_pending(events: Vec<InputEvent>) {
    if !events.is_empty() {
        crate::lock_unpoison(&PENDING_GLOBAL).splice(0..0, events);
    }
}

pub struct CancelGuard {
    rx: watch::Receiver<bool>,
    tool_skip_rx: watch::Receiver<u64>,
    stop: Arc<AtomicBool>,
    draft_out: Arc<Mutex<String>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl CancelGuard {
    /// 纯中断守卫（不接管底部插话草稿，适合 `!cmd` 或 `/compact`）。
    pub fn start() -> Self {
        Self::start_inner(None, None, None)
    }

    /// 完整回合守卫：Ctrl+C 中止 + 滚轮/PgUp 翻正文 + 底部输入框中途插话（Steering）。
    pub fn start_with_steer(
        vp: Arc<Mutex<Viewport>>,
        info: Arc<Mutex<BottomInfo>>,
        steer_queue: Arc<Mutex<VecDeque<String>>>,
    ) -> Self {
        Self::start_inner(Some(vp), Some(info), Some(steer_queue))
    }

    fn start_inner(
        vp: Option<Arc<Mutex<Viewport>>>,
        info: Option<Arc<Mutex<BottomInfo>>>,
        steer_queue: Option<Arc<Mutex<VecDeque<String>>>>,
    ) -> Self {
        let (tx, rx) = watch::channel(false);
        let (tool_skip_tx, tool_skip_rx) = watch::channel(0u64);
        let stop = Arc::new(AtomicBool::new(false));
        let draft_out = Arc::new(Mutex::new(String::new()));
        let stop_for_task = stop.clone();
        let draft_for_task = draft_out.clone();

        let handle = tokio::task::spawn_blocking(move || {
            let mut active_lease = lease();
            if active_lease.is_none() {
                return;
            }
            let mut buf = Buf::new();
            let mut pending: Vec<InputEvent> = Vec::new();
            let mut skip_gen = 0u64;
            let mut last_global_gen = mcx_win::global_tool_cancel_gen();
            let steer_enabled = vp.is_some() && info.is_some() && steer_queue.is_some();

            let paint_steer = |buf: &Buf| {
                if let (Some(vp_arc), Some(info_arc), Some(sq_arc)) = (&vp, &info, &steer_queue) {
                    let queued = crate::lock_unpoison(sq_arc).len();
                    let mut snap = crate::lock_unpoison(info_arc).clone();
                    let mut v = crate::lock_unpoison(vp_arc);
                    snap.busy = v.busy_label.is_some();
                    snap.scroll_offset = v.scroll_offset;
                    snap.queued = queued;
                    let (rows, caret_row, caret_col) = build_bottom(&snap, buf, &[], 0, v.width);
                    v.set_bottom(rows);
                    v.caret_override = Some(caret_col.saturating_sub(1));
                    v.caret_bottom_row = caret_row;
                    v.render(true);
                }
            };

            while !stop_for_task.load(Ordering::Relaxed) {
                let cur_global = mcx_win::global_tool_cancel_gen();
                if cur_global > last_global_gen {
                    last_global_gen = cur_global;
                    skip_gen = skip_gen.wrapping_add(1);
                    let _ = tool_skip_tx.send(skip_gen);
                }
                if PAUSE_FOR_MODAL.load(Ordering::Acquire) {
                    if let Some(vp_arc) = &vp {
                        crate::lock_unpoison(vp_arc).clear_selection();
                    }
                    // Temporarily release the bus lease for the inline approval bar
                    drop(active_lease.take());
                    MODAL_RELEASED.store(true, Ordering::Release);
                    while PAUSE_FOR_MODAL.load(Ordering::Acquire)
                        && !stop_for_task.load(Ordering::Relaxed)
                    {
                        std::thread::sleep(Duration::from_millis(12));
                    }
                    MODAL_RELEASED.store(false, Ordering::Release);
                    if stop_for_task.load(Ordering::Relaxed) {
                        break;
                    }
                    active_lease = lease();
                    continue;
                }
                let Some(ref lease_ref) = active_lease else {
                    active_lease = lease();
                    if active_lease.is_none() {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    continue;
                };
                match lease_ref.recv_timeout(Duration::from_millis(40)) {
                    RecvResult::Timeout => {
                        let cur_global = mcx_win::global_tool_cancel_gen();
                        if cur_global > last_global_gen {
                            last_global_gen = cur_global;
                            skip_gen = skip_gen.wrapping_add(1);
                            let _ = tool_skip_tx.send(skip_gen);
                        }
                        continue;
                    }
                    RecvResult::Disconnected => break,
                    RecvResult::Event(ev) => match ev {
                        InputEvent::Key(k) => {
                            if k.kind == KeyEventKind::Release {
                                continue;
                            }
                            let is_ctrl_c = matches!(k.code, KeyCode::Char('c' | 'C'))
                                && k.modifiers.contains(KeyModifiers::CONTROL);
                            if is_ctrl_c {
                                let copied = vp.as_ref().and_then(|vp_arc| {
                                    crate::lock_unpoison(vp_arc).take_selected_text()
                                });
                                if let Some((text, lines)) = copied {
                                    if crate::copy_to_clipboard(&text) {
                                        if let Some(vp_arc) = &vp {
                                            crate::lock_unpoison(vp_arc)
                                                .flash_copy_notice(lines, text.chars().count());
                                        }
                                    }
                                } else {
                                    let _ = tx.send(true);
                                }
                                continue;
                            }
                            // Ctrl+X: cancel ONLY the currently running tool/command without aborting the turn!
                            let is_ctrl_x = matches!(k.code, KeyCode::Char('x' | 'X'))
                                && k.modifiers.contains(KeyModifiers::CONTROL);
                            if is_ctrl_x {
                                skip_gen = skip_gen.wrapping_add(1);
                                let _ = tool_skip_tx.send(skip_gen);
                                continue;
                            }
                            if k.code == KeyCode::Esc {
                                if let Some(vp_arc) = &vp {
                                    crate::lock_unpoison(vp_arc).clear_selection();
                                }
                                if steer_enabled && !buf.is_empty() {
                                    buf.clear();
                                    paint_steer(&buf);
                                } else {
                                    let _ = tx.send(true);
                                }
                                continue;
                            }

                            // 任何模式下都支持运行中翻页
                            if let Some(vp_arc) = &vp {
                                match k.code {
                                    KeyCode::PageUp => {
                                        let step = {
                                            let v = crate::lock_unpoison(vp_arc);
                                            (v.height / 2).max(5) as isize
                                        };
                                        crate::lock_unpoison(vp_arc).scroll_by(step);
                                        paint_steer(&buf);
                                        continue;
                                    }
                                    KeyCode::PageDown => {
                                        let step = {
                                            let v = crate::lock_unpoison(vp_arc);
                                            (v.height / 2).max(5) as isize
                                        };
                                        crate::lock_unpoison(vp_arc).scroll_by(-step);
                                        paint_steer(&buf);
                                        continue;
                                    }
                                    _ => {}
                                }
                            }

                            if !steer_enabled {
                                pending.push(InputEvent::Key(k));
                                if pending.len() > 64 {
                                    pending.remove(0);
                                }
                                continue;
                            }

                            // Steering 模式：底部栏实时接管打字插话
                            match (k.code, k.modifiers) {
                                (KeyCode::Enter, m)
                                    if m.contains(KeyModifiers::SHIFT)
                                        || m.contains(KeyModifiers::ALT)
                                        || m.contains(KeyModifiers::CONTROL) =>
                                {
                                    buf.insert('\n');
                                    paint_steer(&buf);
                                }
                                (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                                    buf.insert('\n');
                                    paint_steer(&buf);
                                }
                                (KeyCode::Enter, _) => {
                                    let text = strip_invisible(&buf.text()).trim().to_string();
                                    if !text.is_empty() {
                                        if let Some(sq) = &steer_queue {
                                            crate::lock_unpoison(sq).push_back(text.clone());
                                            let qn = crate::lock_unpoison(sq).len();
                                            if let Some(info_arc) = &info {
                                                crate::lock_unpoison(info_arc).queued = qn;
                                            }
                                        }
                                        if let Some(vp_arc) = &vp {
                                            let mut v = crate::lock_unpoison(vp_arc);
                                            let preview = crate::width::truncate_display(
                                                &text.replace('\n', " "),
                                                64,
                                            );
                                            v.ingest(&format!(
                                                " {}↳ queued: {}{}\n",
                                                crate::theme::accent(),
                                                preview,
                                                crate::theme::RESET
                                            ));
                                        }
                                        buf.clear();
                                        paint_steer(&buf);
                                    }
                                }
                                (KeyCode::Char('v' | 'V'), m)
                                    if m.contains(KeyModifiers::CONTROL)
                                        || m.contains(KeyModifiers::ALT) =>
                                {
                                    let tmp = std::env::temp_dir().join(format!(
                                        "mcx-clip-{}.png",
                                        std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_millis())
                                            .unwrap_or(0)
                                    ));
                                    if mcx_win::save_clipboard_image(&tmp) {
                                        buf.insert_image_chip(&tmp);
                                        paint_steer(&buf);
                                    } else if m.contains(KeyModifiers::CONTROL) {
                                        if let Some(txt) = mcx_win::get_clipboard_text() {
                                            if !txt.is_empty() {
                                                paste_insert(&mut buf, &txt);
                                                paint_steer(&buf);
                                            }
                                        }
                                    }
                                }
                                (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                                    buf.clear();
                                    paint_steer(&buf);
                                }
                                (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                                    buf.delete_word_back();
                                    paint_steer(&buf);
                                }
                                (KeyCode::Char('a'), KeyModifiers::CONTROL)
                                | (KeyCode::Home, _) => {
                                    buf.move_home();
                                    paint_steer(&buf);
                                }
                                (KeyCode::Char('e'), KeyModifiers::CONTROL) | (KeyCode::End, _) => {
                                    buf.move_end();
                                    paint_steer(&buf);
                                }
                                (KeyCode::Backspace, _) => {
                                    buf.backspace();
                                    paint_steer(&buf);
                                }
                                (KeyCode::Delete, _) => {
                                    buf.delete();
                                    paint_steer(&buf);
                                }
                                (KeyCode::Left, _) => {
                                    buf.move_left();
                                    paint_steer(&buf);
                                }
                                (KeyCode::Right, _) => {
                                    buf.move_right();
                                    paint_steer(&buf);
                                }
                                (KeyCode::Char(c), m)
                                    if !m.contains(KeyModifiers::CONTROL)
                                        && !m.contains(KeyModifiers::ALT)
                                        && !c.is_control()
                                        && !crate::composer::is_invisible_char(c) =>
                                {
                                    buf.insert(c);
                                    while let Some(next_ev) = lease_ref.try_recv() {
                                        match next_ev {
                                            InputEvent::Key(nk)
                                                if nk.kind != KeyEventKind::Release =>
                                            {
                                                if let KeyCode::Char(nc) = nk.code {
                                                    if !nk.modifiers.contains(KeyModifiers::CONTROL)
                                                        && !nk.modifiers.contains(KeyModifiers::ALT)
                                                        && !nc.is_control()
                                                        && !crate::composer::is_invisible_char(nc)
                                                    {
                                                        buf.insert(nc);
                                                        continue;
                                                    }
                                                }
                                                lease_ref.push_front(InputEvent::Key(nk));
                                                break;
                                            }
                                            InputEvent::Paste(pt) if !pt.is_empty() => {
                                                paste_insert(&mut buf, &pt);
                                            }
                                            other => {
                                                lease_ref.push_front(other);
                                                break;
                                            }
                                        }
                                    }
                                    paint_steer(&buf);
                                }
                                _ => {}
                            }
                        }
                        InputEvent::Paste(text) => {
                            if steer_enabled {
                                if text.is_empty() {
                                    let tmp = std::env::temp_dir().join(format!(
                                        "mcx-clip-{}.png",
                                        std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_millis())
                                            .unwrap_or(0)
                                    ));
                                    if mcx_win::save_clipboard_image(&tmp) {
                                        buf.insert_image_chip(&tmp);
                                        paint_steer(&buf);
                                    }
                                } else {
                                    paste_insert(&mut buf, &text);
                                    paint_steer(&buf);
                                }
                            } else {
                                pending.push(InputEvent::Paste(text));
                            }
                        }
                        InputEvent::Mouse(m) => {
                            if let Some(vp_arc) = &vp {
                                match m.kind {
                                    MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                                        let mut v = crate::lock_unpoison(vp_arc);
                                        if v.overlay_choice.is_none() {
                                            v.start_selection(m.column as usize, m.row as usize);
                                        }
                                    }
                                    MouseEventKind::Drag(crossterm::event::MouseButton::Left) => {
                                        crate::lock_unpoison(vp_arc)
                                            .extend_selection(m.column as usize, m.row as usize);
                                    }
                                    MouseEventKind::Up(crossterm::event::MouseButton::Left) => {
                                        crate::lock_unpoison(vp_arc)
                                            .finish_selection(m.column as usize, m.row as usize);
                                    }
                                    MouseEventKind::ScrollUp => {
                                        crate::lock_unpoison(vp_arc).scroll_with_selection(
                                            3,
                                            m.column as usize,
                                            m.row as usize,
                                        );
                                        paint_steer(&buf);
                                    }
                                    MouseEventKind::ScrollDown => {
                                        crate::lock_unpoison(vp_arc).scroll_with_selection(
                                            -3,
                                            m.column as usize,
                                            m.row as usize,
                                        );
                                        paint_steer(&buf);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        InputEvent::Resize(w, h) => {
                            if let Some(vp_arc) = &vp {
                                crate::lock_unpoison(vp_arc).resize(w, h);
                                paint_steer(&buf);
                            }
                        }
                    },
                }
            }

            // 保存未提交的草稿交给下一轮 Composer
            let leftover = buf.text();
            if !leftover.is_empty() {
                *crate::lock_unpoison(&draft_for_task) = leftover;
            }
            if !pending.is_empty() {
                crate::lock_unpoison(&PENDING_GLOBAL).extend(pending);
            }
        });

        Self {
            rx,
            tool_skip_rx,
            stop,
            draft_out,
            handle: Some(handle),
        }
    }

    pub fn rx_mut(&mut self) -> &mut watch::Receiver<bool> {
        &mut self.rx
    }

    pub fn rx_and_tool_skip_mut(
        &mut self,
    ) -> (&mut watch::Receiver<bool>, &mut watch::Receiver<u64>) {
        (&mut self.rx, &mut self.tool_skip_rx)
    }

    /// 优雅停止守卫并归还 `inputbus` 租约；返回用户在回合末尚未按回车提交的草稿文字。
    pub async fn finish(mut self) -> String {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.await;
        }
        std::mem::take(&mut *crate::lock_unpoison(&self.draft_out))
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}
