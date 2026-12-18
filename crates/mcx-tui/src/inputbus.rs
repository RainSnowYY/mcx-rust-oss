//! 全局键盘事件总线 —— 全进程**唯一**的 crossterm 事件消费者。
//!
//! 设计要点（全部踩过真坑）：
//! 1. 只有一个后台线程调用 `crossterm::event::read()`，绝不让多个组件抢事件。
//! 2. 队列基于 `Mutex<VecDeque>` + `Condvar`（上限 512，满丢最旧）。`Lease` 归还时
//!    只把 `leased` 置回 `false`，永远不会像 `Option<Receiver>::take()` 那样把通道永久关掉。
//! 3. 明确区分 `RecvResult::Timeout` 和 `RecvResult::Disconnected`，防止超时被当成 EOF。
//! 4. 保留完整的 `MouseEvent`（包含滚轮上下方向）。
//! 5. 内置 Windows Bracketed Paste 状态机（`ESC[200~ ... ESC[201~`）：
//!    crossterm Windows 后端把 WT 粘贴拆成独立 `KeyEvent`，本层统一拼回 `InputEvent::Paste`，
//!    单发 `Esc` 经 15ms 探测原样放出，绝不吞键、绝不把多行粘贴拆成多次回车提交。

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const QUEUE_CAP: usize = 65_536;
const ESC_PROBE_MS: u64 = 15;
const ENTER_BURST_PROBE_MS: u64 = 18;
const BURST_IDLE_MS: u64 = 35;
const PASTE_IDLE_TIMEOUT_MS: u64 = 600;

#[derive(Debug, Clone)]
pub enum InputEvent {
    Key(KeyEvent),
    Resize(usize, usize),
    Paste(String),
    Mouse(MouseEvent),
}

#[derive(Debug, Clone)]
pub enum RecvResult {
    Event(InputEvent),
    Timeout,
    Disconnected,
}

struct BusState {
    queue: VecDeque<InputEvent>,
    leased: bool,
    closed: bool,
    started: bool,
}

struct Bus {
    state: Mutex<BusState>,
    cvar: Condvar,
    /// Ctrl+C 按下次数（跨租用者累加，供外部诊断/兜底）
    ctrl_c: AtomicU64,
}

static BUS: OnceLock<Bus> = OnceLock::new();

fn bus() -> &'static Bus {
    BUS.get_or_init(|| Bus {
        state: Mutex::new(BusState {
            queue: VecDeque::with_capacity(64),
            leased: false,
            closed: false,
            started: false,
        }),
        cvar: Condvar::new(),
        ctrl_c: AtomicU64::new(0),
    })
}

fn push_event(b: &Bus, ev: InputEvent) {
    let mut st = crate::lock_unpoison(&b.state);
    if st.queue.len() >= QUEUE_CAP {
        st.queue.pop_front();
    }
    st.queue.push_back(ev);
    b.cvar.notify_all();
}

/// 独立可测的 Windows VT / CSI / Bracketed Paste 状态机：
/// - 拼装括号粘贴 `ESC[200~ ... ESC[201~` 为 `InputEvent::Paste`
/// - 解码 Kitty 键盘协议 CSI-u（如 `ESC[27u` → Esc、`ESC[99;5u` → Ctrl+C、`ESC[13;2u` → Shift+Enter）
/// - 解码 SGR 鼠标滚轮（`ESC[<64;...M` / `ESC[<65;...M`），静默吞掉鼠标移动/点击/焦点/光标回报等杂项 CSI，
///   彻底杜绝任何转义序列数字漏进输入框！
/// - 单发 `Esc` 经 15ms 探测原样放出。
#[derive(Debug)]
pub struct PasteAssembler {
    mode: AsmMode,
    /// 收到单发 `Esc` 后暂存，15ms 内若没跟 `[` 则原样放出
    esc_buf: Vec<InputEvent>,
    /// 正在收集的 CSI 参数体（不含前导 `ESC[`，也不含终结字节）
    csi_params: String,
    /// 正在收集的粘贴正文
    paste_buf: String,
    /// 粘贴正文里遇到的 `ESC[201~` 候选缓冲
    end_seq: Vec<char>,
    /// 无括号多行粘贴探测：暂存单个无修饰 Enter，18ms 内若紧跟新字符则自动合入粘贴块
    pending_enter: Option<InputEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AsmMode {
    Normal,
    /// 收到 `Esc`，15ms 探测后面是否紧跟 `[`（CSI 序列）
    AfterEsc,
    /// 已收到 `ESC[`，正在收集参数直到终结字节 `0x40..=0x7E`
    InCsi,
    /// 已经在 `ESC[200~` 内部，正在收集粘贴文本
    InPaste,
    /// 在 `InPaste` 中收到 `Esc`，正在匹配 `[`, `2`, `0`, `1`, `~`
    MaybeEnd,
    /// 收到裸无修饰 `Enter`：18ms 探测后面是否紧跟高速粘贴字符（人类单按回车 18ms 无感放行）
    PendingEnter,
    /// 确认处于无括号多行粘贴流中：35ms 内连续涌入的字符与回车全部合并成一条 `InputEvent::Paste`
    InBurstPaste,
}

const END_TAIL: [char; 5] = ['[', '2', '0', '1', '~'];

fn decode_csi_modifiers(m: u32) -> KeyModifiers {
    let bits = m.saturating_sub(1);
    let mut mods = KeyModifiers::empty();
    if (bits & 1) != 0 {
        mods |= KeyModifiers::SHIFT;
    }
    if (bits & 2) != 0 {
        mods |= KeyModifiers::ALT;
    }
    if (bits & 4) != 0 {
        mods |= KeyModifiers::CONTROL;
    }
    mods
}

fn decode_csi_sequence(params: &str, final_ch: char) -> Option<InputEvent> {
    use crossterm::event::MouseEventKind;

    // 1. SGR mouse: ESC [ < btn ; x ; y M/m
    if let Some(rest) = params.strip_prefix('<') {
        if matches!(final_ch, 'M' | 'm') {
            let mut segs = rest.split(';');
            let btn = segs.next().and_then(|s| s.parse::<u32>().ok())?;
            let x = segs.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(1);
            let y = segs.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(1);
            let col = x.saturating_sub(1);
            let row = y.saturating_sub(1);
            // Strip Shift(4)/Alt(8)/Ctrl(16) modifier bits so drag/wheel stays intact with modifiers.
            let base = btn & !0x1C;
            if final_ch == 'M' && (base & 64) != 0 {
                let kind = if (base & 1) == 0 {
                    MouseEventKind::ScrollUp
                } else {
                    MouseEventKind::ScrollDown
                };
                return Some(InputEvent::Mouse(MouseEvent {
                    kind,
                    column: col,
                    row,
                    modifiers: KeyModifiers::empty(),
                }));
            }
            if final_ch == 'M' && base == 0 {
                return Some(InputEvent::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                    column: col,
                    row,
                    modifiers: KeyModifiers::empty(),
                }));
            }
            if final_ch == 'M' && base == 32 {
                return Some(InputEvent::Mouse(MouseEvent {
                    kind: MouseEventKind::Drag(crossterm::event::MouseButton::Left),
                    column: col,
                    row,
                    modifiers: KeyModifiers::empty(),
                }));
            }
            if final_ch == 'm' && (base == 0 || base == 32) {
                return Some(InputEvent::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(crossterm::event::MouseButton::Left),
                    column: col,
                    row,
                    modifiers: KeyModifiers::empty(),
                }));
            }
        }
        // Silently absorb non-wheel / non-left-click mouse events (hover, middle/right clicks)
        return None;
    }

    // 2. Kitty keyboard protocol CSI-u: ESC [ codepoint[:shifted] [; modifiers[:event_type]] u
    if final_ch == 'u' {
        let mut parts = params.split(';');
        let cp_part = parts.next().unwrap_or("");
        let mod_part = parts.next().unwrap_or("");
        // Ignore key-release event type (`:3`)
        if let Some((_, ev_ty)) = mod_part.split_once(':') {
            if ev_ty == "3" {
                return None;
            }
        }
        let cp = cp_part
            .split(':')
            .next()
            .and_then(|s| s.parse::<u32>().ok())?;
        let mods = mod_part
            .split(':')
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .map(decode_csi_modifiers)
            .unwrap_or_else(KeyModifiers::empty);
        let code = match cp {
            27 => KeyCode::Esc,
            13 => KeyCode::Enter,
            9 => {
                if mods.contains(KeyModifiers::SHIFT) {
                    KeyCode::BackTab
                } else {
                    KeyCode::Tab
                }
            }
            8 | 127 => KeyCode::Backspace,
            c if c >= 32 => KeyCode::Char(char::from_u32(c)?),
            _ => return None,
        };
        return Some(InputEvent::Key(KeyEvent::new(code, mods)));
    }

    // 3. Standard CSI navigation / function keys (e.g. ESC[A, ESC[5~, ESC[1;5C)
    let mod_val = params
        .split(';')
        .nth(1)
        .and_then(|s| s.split(':').next())
        .and_then(|s| s.parse::<u32>().ok());
    let mods = mod_val
        .map(decode_csi_modifiers)
        .unwrap_or_else(KeyModifiers::empty);
    let first_num = params
        .split(';')
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);

    let code = match final_ch {
        'A' => Some(KeyCode::Up),
        'B' => Some(KeyCode::Down),
        'C' => Some(KeyCode::Right),
        'D' => Some(KeyCode::Left),
        'H' => Some(KeyCode::Home),
        'F' => Some(KeyCode::End),
        'Z' => Some(KeyCode::BackTab),
        '~' => match first_num {
            1 | 7 => Some(KeyCode::Home),
            2 => Some(KeyCode::Insert),
            3 => Some(KeyCode::Delete),
            4 | 8 => Some(KeyCode::End),
            5 => Some(KeyCode::PageUp),
            6 => Some(KeyCode::PageDown),
            _ => None,
        },
        // Focus in/out (DECSET 1004: ESC[I / ESC[O]) -> update focus flag & silently drop!
        'I' if params.is_empty() => {
            mcx_win::set_terminal_focused(true);
            None
        }
        'O' if params.is_empty() => {
            mcx_win::set_terminal_focused(false);
            None
        }
        // Cursor position reports (R), device attrs (c/n), etc. -> silently drop!
        _ => None,
    }?;
    Some(InputEvent::Key(KeyEvent::new(code, mods)))
}

impl Default for PasteAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl PasteAssembler {
    pub fn new() -> Self {
        Self {
            mode: AsmMode::Normal,
            esc_buf: Vec::new(),
            csi_params: String::new(),
            paste_buf: String::new(),
            end_seq: Vec::new(),
            pending_enter: None,
        }
    }

    pub fn needs_timeout(&self) -> Option<Duration> {
        match self.mode {
            AsmMode::Normal => None,
            AsmMode::AfterEsc | AsmMode::InCsi => Some(Duration::from_millis(ESC_PROBE_MS)),
            AsmMode::PendingEnter => Some(Duration::from_millis(ENTER_BURST_PROBE_MS)),
            AsmMode::InBurstPaste => Some(Duration::from_millis(BURST_IDLE_MS)),
            AsmMode::InPaste | AsmMode::MaybeEnd => {
                Some(Duration::from_millis(PASTE_IDLE_TIMEOUT_MS))
            }
        }
    }

    pub fn is_in_paste(&self) -> bool {
        matches!(
            self.mode,
            AsmMode::InPaste | AsmMode::MaybeEnd | AsmMode::InBurstPaste
        )
    }

    /// 是否是可以并入无括号多行粘贴流的文本按键（不含 Ctrl/Alt 快捷键与导航键）。
    fn burst_text_key(k: &KeyEvent) -> Option<char> {
        if k.modifiers.contains(KeyModifiers::CONTROL) || k.modifiers.contains(KeyModifiers::ALT) {
            return None;
        }
        match k.code {
            KeyCode::Enter => Some('\n'),
            KeyCode::Tab => Some('\t'),
            KeyCode::Char(c) if c == '\r' || c == '\n' => Some('\n'),
            KeyCode::Char(c) if !c.is_control() || c == '\t' => Some(c),
            _ => None,
        }
    }

    /// 喂入一条底层事件，返回已经可以向上游派发的 0..N 条事件。
    pub fn feed(&mut self, ev: InputEvent) -> Vec<InputEvent> {
        // 丢弃 Windows 上的 Key Release，防止它打断序列识别
        if let InputEvent::Key(k) = &ev {
            if k.kind == KeyEventKind::Release {
                return Vec::new();
            }
        }

        match self.mode {
            AsmMode::Normal => {
                if let InputEvent::Key(k) = &ev {
                    if k.code == KeyCode::Esc && k.modifiers.is_empty() {
                        self.mode = AsmMode::AfterEsc;
                        self.esc_buf.clear();
                        self.esc_buf.push(ev);
                        return Vec::new();
                    }
                    if k.code == KeyCode::Enter && k.modifiers.is_empty() {
                        self.mode = AsmMode::PendingEnter;
                        self.pending_enter = Some(ev);
                        return Vec::new();
                    }
                }
                vec![ev]
            }
            AsmMode::PendingEnter => match &ev {
                InputEvent::Key(k) if Self::burst_text_key(k).is_some() => {
                    // 18ms 内紧跟新字符/换行 => 实锤无括号多行粘贴，绝不误发！
                    self.pending_enter = None;
                    self.paste_buf.clear();
                    self.paste_buf.push('\n');
                    if let Some(ch) = Self::burst_text_key(k) {
                        self.paste_buf.push(ch);
                    }
                    self.mode = AsmMode::InBurstPaste;
                    Vec::new()
                }
                InputEvent::Paste(s) => {
                    self.pending_enter = None;
                    self.paste_buf.clear();
                    self.paste_buf.push('\n');
                    self.paste_buf.push_str(s);
                    self.mode = AsmMode::InBurstPaste;
                    Vec::new()
                }
                InputEvent::Resize(_, _) | InputEvent::Mouse(_) => vec![ev],
                _ => {
                    self.mode = AsmMode::Normal;
                    let mut out = Vec::new();
                    if let Some(ent) = self.pending_enter.take() {
                        out.push(ent);
                    }
                    out.extend(self.feed(ev));
                    out
                }
            },
            AsmMode::InBurstPaste => match &ev {
                InputEvent::Key(k) if Self::burst_text_key(k).is_some() => {
                    if let Some(ch) = Self::burst_text_key(k) {
                        self.paste_buf.push(ch);
                    }
                    Vec::new()
                }
                InputEvent::Paste(s) => {
                    self.paste_buf.push_str(s);
                    Vec::new()
                }
                InputEvent::Resize(_, _) | InputEvent::Mouse(_) => vec![ev],
                _ => {
                    self.mode = AsmMode::Normal;
                    let text = std::mem::take(&mut self.paste_buf);
                    let mut out = vec![InputEvent::Paste(text)];
                    out.extend(self.feed(ev));
                    out
                }
            },
            AsmMode::AfterEsc => {
                if let InputEvent::Key(k) = &ev {
                    if k.code == KeyCode::Char('[') && k.modifiers.is_empty() {
                        self.esc_buf.clear();
                        self.csi_params.clear();
                        self.mode = AsmMode::InCsi;
                        return Vec::new();
                    }
                }
                // Not a CSI sequence: flush held Esc and process current event normally
                self.mode = AsmMode::Normal;
                let mut out = std::mem::take(&mut self.esc_buf);
                if let InputEvent::Key(k) = &ev {
                    if k.code == KeyCode::Esc && k.modifiers.is_empty() {
                        self.mode = AsmMode::AfterEsc;
                        self.esc_buf.push(ev);
                        return out;
                    }
                }
                out.push(ev);
                out
            }
            AsmMode::InCsi => {
                if let InputEvent::Key(k) = &ev {
                    if let KeyCode::Char(c) = k.code {
                        if (0x20..=0x3F).contains(&(c as u32)) && self.csi_params.len() < 32 {
                            self.csi_params.push(c);
                            return Vec::new();
                        }
                        if (0x40..=0x7E).contains(&(c as u32)) {
                            let params = std::mem::take(&mut self.csi_params);
                            self.mode = AsmMode::Normal;
                            if params == "200" && c == '~' {
                                self.paste_buf.clear();
                                self.end_seq.clear();
                                self.mode = AsmMode::InPaste;
                                return Vec::new();
                            }
                            return decode_csi_sequence(&params, c).into_iter().collect();
                        }
                    }
                }
                // Malformed or interrupted CSI: drop partial params cleanly, process current event
                self.csi_params.clear();
                self.mode = AsmMode::Normal;
                self.feed(ev)
            }
            AsmMode::InPaste => {
                match &ev {
                    InputEvent::Key(k) => match k.code {
                        KeyCode::Esc => {
                            self.mode = AsmMode::MaybeEnd;
                            self.end_seq.clear();
                            Vec::new()
                        }
                        KeyCode::Enter => {
                            self.paste_buf.push('\n');
                            Vec::new()
                        }
                        KeyCode::Tab => {
                            self.paste_buf.push('\t');
                            Vec::new()
                        }
                        KeyCode::Char(c) => {
                            if c == '\r' {
                                self.paste_buf.push('\n');
                            } else if !c.is_control() || c == '\n' || c == '\t' {
                                self.paste_buf.push(c);
                            }
                            Vec::new()
                        }
                        _ => Vec::new(),
                    },
                    InputEvent::Paste(s) => {
                        self.paste_buf.push_str(s);
                        Vec::new()
                    }
                    // Resize/Mouse 透传，不打断粘贴
                    InputEvent::Resize(_, _) | InputEvent::Mouse(_) => vec![ev],
                }
            }
            AsmMode::MaybeEnd => {
                if let InputEvent::Key(k) = &ev {
                    if let KeyCode::Char(c) = k.code {
                        let idx = self.end_seq.len();
                        if idx < END_TAIL.len() && c == END_TAIL[idx] {
                            self.end_seq.push(c);
                            if self.end_seq.len() == END_TAIL.len() {
                                // 完整匹配 ESC [ 2 0 1 ~ !
                                self.end_seq.clear();
                                self.mode = AsmMode::Normal;
                                let text = std::mem::take(&mut self.paste_buf);
                                return vec![InputEvent::Paste(text)];
                            }
                            return Vec::new();
                        }
                    }
                }
                // 不是结束序列：把误扣的字符还原回 paste_buf，回到 InPaste 并处理当前键
                for c in self.end_seq.drain(..) {
                    self.paste_buf.push(c);
                }
                self.mode = AsmMode::InPaste;
                self.feed(ev)
            }
        }
    }

    /// 超时回调：单发 Esc/Enter 到点立刻放行；异常未闭合 CSI 静默丢弃；未闭合粘贴安全收尾。
    pub fn on_timeout(&mut self) -> Vec<InputEvent> {
        match self.mode {
            AsmMode::Normal => Vec::new(),
            AsmMode::AfterEsc => {
                self.mode = AsmMode::Normal;
                std::mem::take(&mut self.esc_buf)
            }
            AsmMode::InCsi => {
                self.csi_params.clear();
                self.mode = AsmMode::Normal;
                Vec::new()
            }
            AsmMode::PendingEnter => {
                self.mode = AsmMode::Normal;
                self.pending_enter.take().into_iter().collect()
            }
            AsmMode::InBurstPaste => {
                self.mode = AsmMode::Normal;
                let text = std::mem::take(&mut self.paste_buf);
                vec![InputEvent::Paste(text)]
            }
            AsmMode::InPaste | AsmMode::MaybeEnd => {
                for c in self.end_seq.drain(..) {
                    self.paste_buf.push(c);
                }
                self.mode = AsmMode::Normal;
                let text = std::mem::take(&mut self.paste_buf);
                vec![InputEvent::Paste(text)]
            }
        }
    }
}

fn map_win_event(ev: mcx_win::WinInputEvent) -> InputEvent {
    use crossterm::event::MouseEventKind;
    match ev {
        mcx_win::WinInputEvent::Key {
            code,
            ctrl,
            alt,
            shift,
        } => {
            let kc = match code {
                mcx_win::WinKey::Char(c) => KeyCode::Char(c),
                mcx_win::WinKey::Enter => KeyCode::Enter,
                mcx_win::WinKey::Tab => KeyCode::Tab,
                mcx_win::WinKey::BackTab => KeyCode::BackTab,
                mcx_win::WinKey::Backspace => KeyCode::Backspace,
                mcx_win::WinKey::Delete => KeyCode::Delete,
                mcx_win::WinKey::Esc => KeyCode::Esc,
                mcx_win::WinKey::Left => KeyCode::Left,
                mcx_win::WinKey::Right => KeyCode::Right,
                mcx_win::WinKey::Up => KeyCode::Up,
                mcx_win::WinKey::Down => KeyCode::Down,
                mcx_win::WinKey::Home => KeyCode::Home,
                mcx_win::WinKey::End => KeyCode::End,
                mcx_win::WinKey::PageUp => KeyCode::PageUp,
                mcx_win::WinKey::PageDown => KeyCode::PageDown,
                mcx_win::WinKey::Insert => KeyCode::Insert,
                mcx_win::WinKey::F(n) => KeyCode::F(n),
            };
            let mut mods = KeyModifiers::empty();
            if ctrl {
                mods |= KeyModifiers::CONTROL;
            }
            if alt {
                mods |= KeyModifiers::ALT;
            }
            if shift {
                mods |= KeyModifiers::SHIFT;
            }
            InputEvent::Key(KeyEvent::new(kc, mods))
        }
        mcx_win::WinInputEvent::MouseDownLeft { col, row } => InputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }),
        mcx_win::WinInputEvent::MouseDragLeft { col, row } => InputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }),
        mcx_win::WinInputEvent::MouseUpLeft { col, row } => InputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Up(crossterm::event::MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }),
        mcx_win::WinInputEvent::MouseScrollUp { col, row } => InputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }),
        mcx_win::WinInputEvent::MouseScrollDown { col, row } => InputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }),
        mcx_win::WinInputEvent::Resize(w, h) => InputEvent::Resize(w, h),
    }
}

/// 启动唯一的事件泵（幂等）。在进入 raw mode 后调用。
pub fn start_pump() {
    let b = bus();
    {
        let mut st = crate::lock_unpoison(&b.state);
        if st.started {
            return;
        }
        st.started = true;
        st.closed = false;
    }

    std::thread::Builder::new()
        .name("mcx-input-pump".into())
        .spawn(move || {
            let mut asm = PasteAssembler::new();
            let mut win_reader = mcx_win::WinConsoleReader::new();
            loop {
                let mapped = if let Some(reader) = win_reader.as_mut() {
                    match reader.read_event(asm.needs_timeout()) {
                        Ok(Some(wev)) => Some(map_win_event(wev)),
                        Ok(None) => {
                            for out in asm.on_timeout() {
                                push_event(b, out);
                            }
                            continue;
                        }
                        Err(e) => {
                            mark_closed(b, &e);
                            return;
                        }
                    }
                } else {
                    let raw_ev = if let Some(timeout) = asm.needs_timeout() {
                        match event::poll(timeout) {
                            Ok(true) => match event::read() {
                                Ok(ev) => Some(ev),
                                Err(e) => {
                                    mark_closed(b, &e);
                                    return;
                                }
                            },
                            Ok(false) => {
                                for out in asm.on_timeout() {
                                    push_event(b, out);
                                }
                                continue;
                            }
                            Err(e) => {
                                mark_closed(b, &e);
                                return;
                            }
                        }
                    } else {
                        match event::read() {
                            Ok(ev) => Some(ev),
                            Err(e) => {
                                mark_closed(b, &e);
                                return;
                            }
                        }
                    };
                    match raw_ev {
                        Some(Event::Key(k)) => Some(InputEvent::Key(k)),
                        Some(Event::Resize(w, h)) => {
                            Some(InputEvent::Resize(w as usize, h as usize))
                        }
                        Some(Event::Paste(t)) => Some(InputEvent::Paste(t)),
                        Some(Event::Mouse(m)) => Some(InputEvent::Mouse(m)),
                        _ => None,
                    }
                };

                let Some(mapped) = mapped else { continue };

                for out in asm.feed(mapped) {
                    // Count Ctrl+C AFTER CSI-u decoding so `\x1b[99;5u` is counted too!
                    if let InputEvent::Key(k) = &out {
                        if k.kind != KeyEventKind::Release
                            && k.code == KeyCode::Char('c')
                            && k.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            b.ctrl_c.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    push_event(b, out);
                }
            }
        })
        .expect("spawn input pump");
}

fn mark_closed(b: &Bus, err: &std::io::Error) {
    if let Ok(p) = std::env::var("MCX_DEBUG_FILE") {
        let _ = std::fs::write(&p, format!("pump died: {:?}", err));
    }
    let mut st = crate::lock_unpoison(&b.state);
    st.closed = true;
    b.cvar.notify_all();
}

/// 租用接收端。租到的人独占事件流，直到 drop；drop 时安全归还租约，永不关闭队列。
pub struct Lease {
    _private: (),
}

impl Lease {
    /// 阻塞收下一个事件。只有底层泵彻底断开且队列为空时才返回 `None`。
    pub fn recv(&self) -> Option<InputEvent> {
        let b = bus();
        let mut st = crate::lock_unpoison(&b.state);
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some(ev);
            }
            if st.closed {
                return None;
            }
            st = b.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// 带超时收事件，明确区分 `Event` / `Timeout` / `Disconnected`。
    pub fn recv_timeout(&self, dur: Duration) -> RecvResult {
        let b = bus();
        let deadline = Instant::now() + dur;
        let mut st = crate::lock_unpoison(&b.state);
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return RecvResult::Event(ev);
            }
            if st.closed {
                return RecvResult::Disconnected;
            }
            let now = Instant::now();
            if now >= deadline {
                return RecvResult::Timeout;
            }
            let wait = deadline.saturating_duration_since(now);
            let (guard, res) = b
                .cvar
                .wait_timeout(st, wait)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if res.timed_out() && st.queue.is_empty() {
                return if st.closed {
                    RecvResult::Disconnected
                } else {
                    RecvResult::Timeout
                };
            }
        }
    }

    /// 非阻塞收事件。
    pub fn try_recv(&self) -> Option<InputEvent> {
        let b = bus();
        let mut st = crate::lock_unpoison(&b.state);
        st.queue.pop_front()
    }

    /// 把未消费的事件放回队列头部，下一个租用者会最先收到。
    pub fn push_front(&self, ev: InputEvent) {
        let b = bus();
        let mut st = crate::lock_unpoison(&b.state);
        st.queue.push_front(ev);
        b.cvar.notify_all();
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let b = bus();
        let mut st = crate::lock_unpoison(&b.state);
        st.leased = false;
        b.cvar.notify_all();
    }
}

/// 尝试立即租用事件流；如果已被别的组件租用返回 `None`。
pub fn try_lease() -> Option<Lease> {
    let b = bus();
    let mut st = crate::lock_unpoison(&b.state);
    if st.leased {
        return None;
    }
    st.leased = true;
    Some(Lease { _private: () })
}

/// 租用事件流，若短时间被上一消费者释放途中占用则最多等待 `timeout`。
pub fn lease_wait(timeout: Duration) -> Option<Lease> {
    let b = bus();
    let deadline = Instant::now() + timeout;
    let mut st = crate::lock_unpoison(&b.state);
    while st.leased {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let (guard, _) = b
            .cvar
            .wait_timeout(st, deadline.saturating_duration_since(now))
            .unwrap_or_else(|e| e.into_inner());
        st = guard;
    }
    st.leased = true;
    Some(Lease { _private: () })
}

/// 默认租用（等待最多 500ms 应对线程交接抖动）。
pub fn lease() -> Option<Lease> {
    lease_wait(Duration::from_millis(500))
}

/// 自最近一次查询以来 Ctrl+C 被按了几次（并清零）。
pub fn take_ctrl_c() -> u64 {
    bus().ctrl_c.swap(0, Ordering::SeqCst)
}

/// 把队列排干（丢弃全部积压事件），最多静默等待 `ms` 毫秒。
pub fn drain(ms: u64) {
    let Some(lease) = lease_wait(Duration::from_millis(200)) else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(30));
        match lease.recv_timeout(step) {
            RecvResult::Event(_) => continue,
            RecvResult::Timeout | RecvResult::Disconnected => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_char(c: char) -> InputEvent {
        InputEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }
    fn key_code(code: KeyCode) -> InputEvent {
        InputEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn paste_assembler_assembles_multiline_windows_bracketed_paste() {
        let mut asm = PasteAssembler::new();
        let mut out = Vec::new();
        // ESC [ 2 0 0 ~
        for ev in [
            key_code(KeyCode::Esc),
            key_char('['),
            key_char('2'),
            key_char('0'),
            key_char('0'),
            key_char('~'),
        ] {
            out.extend(asm.feed(ev));
        }
        assert!(out.is_empty());
        assert!(asm.is_in_paste());

        // "第一行\n第二行" with real Enter key inside paste!
        for ev in [
            key_char('第'),
            key_char('一'),
            key_char('行'),
            key_code(KeyCode::Enter),
            key_char('第'),
            key_char('二'),
            key_char('行'),
        ] {
            out.extend(asm.feed(ev));
        }
        assert!(out.is_empty(), "Enter inside paste must NOT submit");

        // ESC [ 2 0 1 ~
        for ev in [
            key_code(KeyCode::Esc),
            key_char('['),
            key_char('2'),
            key_char('0'),
            key_char('1'),
            key_char('~'),
        ] {
            out.extend(asm.feed(ev));
        }
        assert!(!asm.is_in_paste());
        assert_eq!(out.len(), 1);
        match &out[0] {
            InputEvent::Paste(s) => assert_eq!(s, "第一行\n第二行"),
            other => panic!("expected Paste, got {:?}", other),
        }
    }

    #[test]
    fn paste_assembler_passes_single_esc_on_timeout() {
        let mut asm = PasteAssembler::new();
        assert!(asm.feed(key_code(KeyCode::Esc)).is_empty());
        assert!(asm.needs_timeout().is_some());
        let out = asm.on_timeout();
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], InputEvent::Key(k) if k.code == KeyCode::Esc));
    }

    #[test]
    fn paste_assembler_decodes_csi_u_and_absorbs_sgr_mouse_and_cursor_reports() {
        let mut asm = PasteAssembler::new();
        let feed_seq = |asm: &mut PasteAssembler, seq: &str| -> Vec<InputEvent> {
            let mut out = asm.feed(key_code(KeyCode::Esc));
            for c in seq.chars() {
                out.extend(asm.feed(key_char(c)));
            }
            out
        };

        // Kitty Esc: ESC[27u -> KeyCode::Esc
        let out = feed_seq(&mut asm, "[27u");
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], InputEvent::Key(k) if k.code == KeyCode::Esc));

        // Kitty Ctrl+C: ESC[99;5u -> KeyCode::Char('c') + CONTROL
        let out = feed_seq(&mut asm, "[99;5u");
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0],
            InputEvent::Key(k) if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL)
        ));

        // Kitty Shift+Enter: ESC[13;2u -> KeyCode::Enter + SHIFT
        let out = feed_seq(&mut asm, "[13;2u");
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0],
            InputEvent::Key(k) if k.code == KeyCode::Enter && k.modifiers.contains(KeyModifiers::SHIFT)
        ));

        // Standard Up arrow: ESC[A -> KeyCode::Up
        let out = feed_seq(&mut asm, "[A");
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], InputEvent::Key(k) if k.code == KeyCode::Up));

        // SGR mouse wheel up: ESC[<64;25;23M -> ScrollUp
        let out = feed_seq(&mut asm, "[<64;25;23M");
        assert_eq!(out.len(), 1);
        assert!(
            matches!(out[0], InputEvent::Mouse(m) if m.kind == crossterm::event::MouseEventKind::ScrollUp)
        );

        // SGR mouse left-click: ESC[<0;25;23M -> Down(Left) at (24, 22) for clickable approval/splash
        let out = feed_seq(&mut asm, "[<0;25;23M");
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0],
            InputEvent::Mouse(m)
                if m.kind == crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)
                    && m.column == 24
                    && m.row == 22
        ));

        // SGR mouse left-drag & left-up (button-event mode ?1002h): forwarded cleanly
        let out = feed_seq(&mut asm, "[<32;26;23M");
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0],
            InputEvent::Mouse(m)
                if m.kind == crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left)
                    && m.column == 25
                    && m.row == 22
        ));
        let out = feed_seq(&mut asm, "[<0;26;23m");
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0],
            InputEvent::Mouse(m)
                if m.kind == crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left)
                    && m.column == 25
                    && m.row == 22
        ));

        // SGR mouse wheel while dragging (bit 32 + 64/65 = 96/97) or with modifiers: forwarded cleanly
        let out = feed_seq(&mut asm, "[<97;18;14M");
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0],
            InputEvent::Mouse(m)
                if m.kind == crossterm::event::MouseEventKind::ScrollDown
                    && m.column == 17
                    && m.row == 13
        ));

        // SGR hover/move + cursor report + focus: MUST be absorbed cleanly (ZERO leaked digits!)
        assert!(feed_seq(&mut asm, "[<35;25;23m").is_empty());
        assert!(feed_seq(&mut asm, "[25;23R").is_empty());
        assert!(feed_seq(&mut asm, "[I").is_empty());
        assert!(feed_seq(&mut asm, "[O").is_empty());
    }

    #[test]
    fn paste_assembler_handles_empty_paste_for_clipboard_image_trigger() {
        let mut asm = PasteAssembler::new();
        let mut out = Vec::new();
        for ev in [
            key_code(KeyCode::Esc),
            key_char('['),
            key_char('2'),
            key_char('0'),
            key_char('0'),
            key_char('~'),
            key_code(KeyCode::Esc),
            key_char('['),
            key_char('2'),
            key_char('0'),
            key_char('1'),
            key_char('~'),
        ] {
            out.extend(asm.feed(ev));
        }
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], InputEvent::Paste(s) if s.is_empty()));
    }

    #[test]
    fn unbracketed_multiline_paste_coalesces_into_single_paste_without_submitting() {
        let mut asm = PasteAssembler::new();
        let mut out = Vec::new();
        // Simulate raw ConPTY paste (no ESC[200~): "任务一\n\n【背景】\n- 第1条\n- 第2条\n"
        for ch in "任务一".chars() {
            out.extend(asm.feed(key_char(ch)));
        }
        // First Enter enters PendingEnter (not emitted!)
        assert!(asm.feed(key_code(KeyCode::Enter)).is_empty());
        // Blank line + subsequent lines arrive immediately -> coalesced into InBurstPaste
        assert!(asm.feed(key_code(KeyCode::Enter)).is_empty());
        assert!(asm.is_in_paste());
        for ch in "【背景】".chars() {
            assert!(asm.feed(key_char(ch)).is_empty());
        }
        assert!(asm.feed(key_code(KeyCode::Enter)).is_empty());
        for ch in "- 第1条".chars() {
            assert!(asm.feed(key_char(ch)).is_empty());
        }
        assert!(asm.feed(key_code(KeyCode::Enter)).is_empty());
        // Idle timeout flushes everything as ONE Paste event (never an Enter submit!)
        out.extend(asm.on_timeout());

        assert!(
            !out.iter()
                .any(|e| matches!(e, InputEvent::Key(k) if k.code == KeyCode::Enter)),
            "unbracketed multiline paste MUST NOT emit KeyCode::Enter submit!"
        );
        let paste = out
            .iter()
            .find_map(|e| match e {
                InputEvent::Paste(s) => Some(s.as_str()),
                _ => None,
            })
            .expect("must emit coalesced Paste event");
        assert_eq!(paste, "\n\n【背景】\n- 第1条\n");
    }

    #[test]
    fn single_enter_after_typing_or_ime_still_submits_cleanly_on_timeout() {
        let mut asm = PasteAssembler::new();
        let mut out = Vec::new();
        for ch in "帮我修图标".chars() {
            out.extend(asm.feed(key_char(ch)));
        }
        assert!(asm.feed(key_code(KeyCode::Enter)).is_empty());
        assert!(asm.needs_timeout().is_some());
        out.extend(asm.on_timeout());
        assert!(matches!(
            out.last(),
            Some(InputEvent::Key(k)) if k.code == KeyCode::Enter
        ));
    }

    #[test]
    fn lease_can_be_reacquired_repeatedly_without_closing_bus() {
        // 回归测试：之前 Lease::drop 丢掉 Receiver 导致第二次 lease() 永远返回 None！
        {
            let l1 = try_lease().expect("first lease");
            l1.push_front(key_char('x'));
        }
        {
            let l2 = try_lease().expect("second lease must succeed after first drop");
            let ev = l2
                .try_recv()
                .expect("queued event must survive across leases");
            assert!(matches!(ev, InputEvent::Key(k) if k.code == KeyCode::Char('x')));
        }
    }
}
