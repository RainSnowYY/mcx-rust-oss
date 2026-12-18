//! Platform abstraction layer for MCX RUST.
//!
//! Hard constraint C4: all `#[cfg(windows)]` code must live exclusively in this crate.

use mcx_core::tools::{CaptureMeta, MouseOp, PlatformHooks, ShellKind, WindowInfo};
use std::path::{Path, PathBuf};

#[cfg(windows)]
mod computer;

/// Initialize Per-Monitor V2 DPI awareness and self-window protection once at startup (no-op off Windows).
pub fn init_computer_runtime() {
    #[cfg(windows)]
    computer::init_computer_runtime();
}

/// Monotonic generation counter incremented whenever the global `Ctrl+Shift+X` emergency-stop hotkey fires.
pub fn global_tool_cancel_gen() -> u64 {
    #[cfg(windows)]
    {
        computer::global_tool_cancel_gen()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Lazily start the global `Ctrl+Shift+X` emergency-stop hotkey listener (no-op off Windows).
pub fn ensure_global_cancel_hotkey() {
    #[cfg(windows)]
    computer::ensure_global_cancel_hotkey();
}

pub fn is_windows_platform() -> bool {
    #[cfg(windows)]
    {
        true
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Platform-neutral key codes returned by `WinConsoleReader` (fixes crossterm 0.28's Windows
/// UTF-16 surrogate-pair drop bug so Win+. / IME emojis work natively).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinKey {
    Char(char),
    Enter,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Esc,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    F(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinInputEvent {
    Key {
        code: WinKey,
        ctrl: bool,
        alt: bool,
        shift: bool,
    },
    MouseDownLeft {
        col: u16,
        row: u16,
    },
    MouseDragLeft {
        col: u16,
        row: u16,
    },
    MouseUpLeft {
        col: u16,
        row: u16,
    },
    MouseScrollUp {
        col: u16,
        row: u16,
    },
    MouseScrollDown {
        col: u16,
        row: u16,
    },
    Resize(usize, usize),
}

/// Pure stateful decoder for Win32 `MOUSE_EVENT_RECORD`: tracks left-button state and the last
/// valid viewport cell so direct drag-selection, wheel-while-selecting, and outside-window
/// releases all work reliably across Windows Terminal (ConPTY) and legacy `conhost.exe`.
#[derive(Default)]
pub struct WinMouseDecoder {
    left_down: bool,
    last_pos: (u16, u16),
}

impl WinMouseDecoder {
    #[expect(
        clippy::too_many_arguments,
        reason = "pure unit-testable mirror of Win32 MOUSE_EVENT_RECORD fields plus viewport bounds"
    )]
    pub fn decode(
        &mut self,
        raw_x: i16,
        raw_y: i16,
        win_left: i16,
        win_top: i16,
        cols: usize,
        rows: usize,
        button_state: u32,
        event_flags: u32,
    ) -> Option<WinInputEvent> {
        const FROM_LEFT_1ST_BUTTON_PRESSED: u32 = 0x0001;
        const MOUSE_MOVED: u32 = 0x0001;
        const DOUBLE_CLICK: u32 = 0x0002;
        const MOUSE_WHEELED: u32 = 0x0004;

        let rel_x = raw_x.saturating_sub(win_left);
        let rel_y = raw_y.saturating_sub(win_top);
        let in_bounds = rel_x >= 0
            && rel_y >= 0
            && (rel_x as usize) < cols.max(1)
            && (rel_y as usize) < rows.max(1);
        let col = rel_x.max(0) as u16;
        let row = rel_y.max(0) as u16;

        if (event_flags & MOUSE_WHEELED) != 0 {
            let delta = ((button_state >> 16) as u16) as i16;
            if delta == 0 {
                return None;
            }
            // Some conhost/ConPTY builds report screen pixels (out-of-bounds) or `(0, 0)` on
            // `MOUSE_WHEELED`. While dragging (or when out-of-bounds), fall back to `last_pos`
            // so spinning the wheel mid-selection never snaps the selection head to `(0, 0)`.
            let (wcol, wrow) = if !in_bounds
                || (self.left_down
                    && col == 0
                    && row == 0
                    && (self.last_pos.0 > 1 || self.last_pos.1 > 1))
            {
                self.last_pos
            } else {
                self.last_pos = (col, row);
                (col, row)
            };
            return Some(if delta > 0 {
                WinInputEvent::MouseScrollUp {
                    col: wcol,
                    row: wrow,
                }
            } else {
                WinInputEvent::MouseScrollDown {
                    col: wcol,
                    row: wrow,
                }
            });
        }

        let left_now = (button_state & FROM_LEFT_1ST_BUTTON_PRESSED) != 0;

        if event_flags == 0 || (event_flags & DOUBLE_CLICK) != 0 {
            if left_now && !self.left_down {
                self.left_down = true;
                self.last_pos = (col, row);
                return Some(WinInputEvent::MouseDownLeft { col, row });
            }
            if !left_now && self.left_down {
                self.left_down = false;
                self.last_pos = (col, row);
                return Some(WinInputEvent::MouseUpLeft { col, row });
            }
            return None;
        }

        if (event_flags & MOUSE_MOVED) != 0 {
            self.last_pos = (col, row);
            if left_now {
                if !self.left_down {
                    self.left_down = true;
                    return Some(WinInputEvent::MouseDownLeft { col, row });
                }
                return Some(WinInputEvent::MouseDragLeft { col, row });
            } else if self.left_down {
                // Button released outside the terminal window; finish selection cleanly on hover.
                self.left_down = false;
                return Some(WinInputEvent::MouseUpLeft { col, row });
            }
        }

        None
    }
}

/// Pure UTF-16 surrogate pair assembler (only processes key-down events; ignores key-up).
#[derive(Default)]
pub struct SurrogateAssembler {
    high: Option<u16>,
}

impl SurrogateAssembler {
    pub fn feed(&mut self, key_down: bool, u16_ch: u16) -> Option<char> {
        if !key_down {
            return None;
        }
        match u16_ch {
            0xD800..=0xDBFF => {
                self.high = Some(u16_ch);
                None
            }
            0xDC00..=0xDFFF => {
                let hi = self.high.take()?;
                std::char::decode_utf16([hi, u16_ch])
                    .next()
                    .and_then(Result::ok)
            }
            0 => {
                self.high = None;
                None
            }
            bmp => {
                self.high = None;
                std::char::from_u32(bmp as u32)
            }
        }
    }

    pub fn clear(&mut self) {
        self.high = None;
    }
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct KeyEventRecord {
        key_down: i32,
        repeat_count: u16,
        virtual_key_code: u16,
        virtual_scan_code: u16,
        u_char: u16,
        control_key_state: u32,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct MouseEventRecord {
        mouse_position: Coord,
        button_state: u32,
        control_key_state: u32,
        event_flags: u32,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct WindowBufferSizeRecord {
        size: Coord,
    }

    #[repr(C)]
    union InputEventUnion {
        key_event: KeyEventRecord,
        mouse_event: MouseEventRecord,
        window_buffer_size_event: WindowBufferSizeRecord,
    }

    #[repr(C)]
    struct InputRecord {
        event_type: u16,
        _pad: u16,
        event: InputEventUnion,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct Coord {
        x: i16,
        y: i16,
    }

    #[repr(C)]
    #[derive(Default)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ConsoleScreenBufferInfo {
        size: Coord,
        cursor_position: Coord,
        attributes: u16,
        window: SmallRect,
        maximum_window_size: Coord,
    }

    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[repr(C)]
    struct FlashWInfo {
        cb_size: u32,
        hwnd: *mut c_void,
        dw_flags: u32,
        u_count: u32,
        dw_timeout: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(nstdhandle: u32) -> isize;
        fn GetConsoleScreenBufferInfo(h: isize, info: *mut ConsoleScreenBufferInfo) -> i32;
        fn GetConsoleWindow() -> *mut c_void;
        fn GetLocalTime(st: *mut SystemTime);
        fn GetConsoleMode(h: isize, mode: *mut u32) -> i32;
        fn SetConsoleMode(h: isize, mode: u32) -> i32;
        fn SetConsoleCP(wcodepageid: u32) -> i32;
        fn SetConsoleOutputCP(wcodepageid: u32) -> i32;
        fn WaitForSingleObject(h: isize, dw_milliseconds: u32) -> u32;
        fn ReadConsoleInputW(h: isize, buf: *mut InputRecord, len: u32, read: *mut u32) -> i32;
        fn GlobalAlloc(uflags: u32, dwbytes: usize) -> *mut c_void;
        fn GlobalLock(hmem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
        fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(uformat: u32, hmem: *mut c_void) -> *mut c_void;
        fn CloseClipboard() -> i32;
        fn GetForegroundWindow() -> *mut c_void;
        fn GetAncestor(hwnd: *mut c_void, ga_flags: u32) -> *mut c_void;
        fn FlashWindowEx(pfwi: *const FlashWInfo) -> i32;
    }

    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const CP_UTF8: u32 = 65001;
    const ENABLE_PROCESSED_OUTPUT: u32 = 0x0001;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    const ENABLE_WINDOW_INPUT: u32 = 0x0008;
    const ENABLE_MOUSE_INPUT: u32 = 0x0010;
    const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;
    const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const KEY_EVENT: u16 = 0x0001;
    const MOUSE_EVENT: u16 = 0x0002;
    const WINDOW_BUFFER_SIZE_EVENT: u16 = 0x0004;
    const RIGHT_ALT_PRESSED: u32 = 0x0001;
    const LEFT_ALT_PRESSED: u32 = 0x0002;
    const RIGHT_CTRL_PRESSED: u32 = 0x0004;
    const LEFT_CTRL_PRESSED: u32 = 0x0008;
    const SHIFT_PRESSED: u32 = 0x0010;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const CF_UNICODETEXT: u32 = 13;
    const GA_ROOTOWNER: u32 = 3;
    const FLASHW_TRAY: u32 = 0x0000_0002;
    const FLASHW_TIMERNOFG: u32 = 0x0000_000C;

    /// Ensure UTF-8 console code pages and ANSI virtual terminal processing are active.
    /// Critical when a standalone `mcx.exe` is double-clicked and opens in legacy `conhost.exe`
    /// where `ENABLE_VIRTUAL_TERMINAL_PROCESSING` is disabled by default.
    pub fn init_console() {
        // SAFETY: `SetConsoleOutputCP`, `SetConsoleCP`, `GetStdHandle`, `GetConsoleMode`,
        // and `SetConsoleMode` are standard Win32 console calls operating on the current
        // process console; each handle is checked before use and failures on piped handles
        // are harmlessly ignored.
        unsafe {
            SetConsoleOutputCP(CP_UTF8);
            SetConsoleCP(CP_UTF8);
            for std_id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let h = GetStdHandle(std_id);
                if h == 0 || h == -1 {
                    continue;
                }
                let mut mode = 0u32;
                if GetConsoleMode(h, &mut mode) != 0 {
                    let want = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
                    if want != mode {
                        let _ = SetConsoleMode(h, want);
                    }
                }
            }
        }
    }

    static ORIGINAL_INPUT_MODE: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(u64::MAX);

    /// Toggle Win32 console mouse input (`ENABLE_MOUSE_INPUT`) and QuickEdit mode on
    /// `STD_INPUT_HANDLE` without clobbering raw-mode flags.
    pub fn set_mouse_capture(on: bool) {
        // SAFETY: operates on the process's `STD_INPUT_HANDLE` after checking validity;
        // failures on non-console/piped handles are harmlessly ignored.
        unsafe {
            let h = GetStdHandle(STD_INPUT_HANDLE);
            if h == 0 || h == -1 {
                return;
            }
            let mut mode = 0u32;
            if GetConsoleMode(h, &mut mode) == 0 {
                return;
            }
            let _ = ORIGINAL_INPUT_MODE.compare_exchange(
                u64::MAX,
                u64::from(mode),
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            );
            let want = if on {
                (mode & !ENABLE_QUICK_EDIT_MODE)
                    | ENABLE_MOUSE_INPUT
                    | ENABLE_WINDOW_INPUT
                    | ENABLE_EXTENDED_FLAGS
            } else {
                const MOUSE_BITS: u32 = ENABLE_MOUSE_INPUT | ENABLE_QUICK_EDIT_MODE;
                let orig = ORIGINAL_INPUT_MODE.load(std::sync::atomic::Ordering::Relaxed);
                let restore_bits = if orig != u64::MAX {
                    (orig as u32) & MOUSE_BITS
                } else {
                    ENABLE_QUICK_EDIT_MODE
                };
                (mode & !MOUSE_BITS) | restore_bits | ENABLE_EXTENDED_FLAGS
            };
            if want != mode {
                let _ = SetConsoleMode(h, want);
            }
        }
    }

    pub fn window_origin_and_size() -> Option<(i16, i16, usize, usize)> {
        // SAFETY: `GetStdHandle` and `GetConsoleScreenBufferInfo` are thread-safe Win32 queries
        // taking a stack-allocated out-pointer initialized to zero.
        unsafe {
            let h = GetStdHandle(STD_OUTPUT_HANDLE);
            if h == 0 || h == -1 {
                return None;
            }
            let mut info = ConsoleScreenBufferInfo::default();
            if GetConsoleScreenBufferInfo(h, &mut info) == 0 {
                return None;
            }
            let cols = (info.window.right - info.window.left + 1).max(1) as usize;
            let rows = (info.window.bottom - info.window.top + 1).max(1) as usize;
            if cols < 10 || rows < 5 {
                return None;
            }
            Some((info.window.left, info.window.top, cols, rows))
        }
    }

    /// 真实可见的字符尺寸（窗口部分，不是缓冲区）。
    ///
    /// 为什么不用 `crossterm::terminal::size()`：它在这里会返回错的（130x40，而窗口
    /// 实际约 50x40）。尺寸偏大时按它宽度拼出来的行会在真实窗口里折行，把整个
    /// alt-screen 布局冲垮——用户看到的就是“底部栏不见了”。
    pub fn visible_size() -> Option<(usize, usize)> {
        window_origin_and_size().map(|(_, _, cols, rows)| (cols, rows))
    }

    /// 本地小时与分钟：直接调 Win32 `GetLocalTime`，零子进程、零闪窗。
    pub fn local_hour_minute() -> (u32, u32) {
        // SAFETY: `GetLocalTime` writes into our valid stack-allocated `SystemTime`.
        unsafe {
            let mut st = SystemTime::default();
            GetLocalTime(&mut st);
            (st.hour as u32, st.minute as u32)
        }
    }

    /// RAII guard guaranteeing `CloseClipboard()` is called on every exit path.
    struct ClipboardGuard;

    impl ClipboardGuard {
        fn open() -> Option<Self> {
            for _ in 0..3 {
                // SAFETY: passing null HWND associates the open clipboard with the current task.
                if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                    return Some(Self);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            None
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: `ClipboardGuard` is only constructed after a successful `OpenClipboard`.
            unsafe {
                CloseClipboard();
            }
        }
    }

    /// 原生 Win32 UTF-16 剪贴板写入（< 1ms，不拉起任何子进程）。
    pub fn set_clipboard_text_native(text: &str) -> bool {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        let bytes = wide.len() * std::mem::size_of::<u16>();

        let Some(_guard) = ClipboardGuard::open() else {
            return false;
        };

        // SAFETY: clipboard is held by `_guard`; `hmem` is allocated for `bytes` matching
        // `wide.len() * size_of::<u16>()`, copied non-overlapping while locked, unlocked before
        // `SetClipboardData`, and only freed if `SetClipboardData` fails (on success, Windows
        // takes ownership of `hmem`).
        unsafe {
            if EmptyClipboard() == 0 {
                return false;
            }
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if hmem.is_null() {
                return false;
            }
            let ptr = GlobalLock(hmem) as *mut u16;
            if ptr.is_null() {
                GlobalFree(hmem);
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            GlobalUnlock(hmem);

            let res = SetClipboardData(CF_UNICODETEXT, hmem);
            if res.is_null() {
                GlobalFree(hmem);
                return false;
            }
            true
        }
    }

    /// 终端不在前台时，任务栏图标温和闪烁 1 次提醒回来看结果（零子进程、前台零打扰）。
    pub fn flash_if_background() {
        // SAFETY: Win32 window queries tolerate any console state; `hwnd` is null-checked and
        // `fwi.cb_size` matches `size_of::<FlashWInfo>()`.
        unsafe {
            let hwnd = GetConsoleWindow();
            if hwnd.is_null() {
                return;
            }
            let root = GetAncestor(hwnd, GA_ROOTOWNER);
            let target = if root.is_null() { hwnd } else { root };
            let fg = GetForegroundWindow();
            if fg == hwnd || fg == target {
                return;
            }
            let fwi = FlashWInfo {
                cb_size: std::mem::size_of::<FlashWInfo>() as u32,
                hwnd: target,
                dw_flags: FLASHW_TRAY | FLASHW_TIMERNOFG,
                u_count: 1,
                dw_timeout: 0,
            };
            let _ = FlashWindowEx(&fwi);
        }
    }

    static TERMINAL_FOCUSED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(true);

    pub fn set_terminal_focused(focused: bool) {
        TERMINAL_FOCUSED.store(focused, std::sync::atomic::Ordering::Relaxed);
    }

    pub struct NativeConsoleReader {
        handle: isize,
        surrogates: super::SurrogateAssembler,
        mouse: super::WinMouseDecoder,
        pending: std::collections::VecDeque<super::WinInputEvent>,
        last_was_cr: bool,
        ctrl_v_was_down: bool,
    }

    impl NativeConsoleReader {
        pub fn new() -> Option<Self> {
            // SAFETY: `GetStdHandle` and `GetConsoleMode` validate that `STD_INPUT_HANDLE` is a
            // real console input handle before storing it in `Self`.
            unsafe {
                let h = GetStdHandle(STD_INPUT_HANDLE);
                if h == 0 || h == -1 {
                    return None;
                }
                let mut mode = 0u32;
                if GetConsoleMode(h, &mut mode) == 0 {
                    return None;
                }
                Some(Self {
                    handle: h,
                    surrogates: super::SurrogateAssembler::default(),
                    mouse: super::WinMouseDecoder::default(),
                    pending: std::collections::VecDeque::with_capacity(256),
                    last_was_cr: false,
                    ctrl_v_was_down: false,
                })
            }
        }

        fn decode_record(&mut self, rec: InputRecord) -> Option<super::WinInputEvent> {
            use super::{WinInputEvent, WinKey};
            match rec.event_type {
                KEY_EVENT => {
                    // SAFETY: `rec.event_type == KEY_EVENT` selects the `key_event` union field.
                    let k = unsafe { rec.event.key_event };
                    let down = k.key_down != 0;
                    if !down {
                        // Ignore key-up completely so UTF-16 high/low surrogates never collide!
                        return None;
                    }
                    let vk = k.virtual_key_code;
                    let st = k.control_key_state;
                    let ctrl = (st & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED)) != 0;
                    let alt = (st & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED)) != 0;
                    let shift = (st & SHIFT_PRESSED) != 0;

                    // Pure modifier key presses (Shift/Ctrl/Alt)
                    if matches!(vk, 0x10..=0x12) {
                        return None;
                    }

                    // Deduplicate CRLF (`0x0D` immediately followed by `0x0A`) injected during paste
                    if vk == 0 && k.u_char == 0x0A && self.last_was_cr {
                        self.last_was_cr = false;
                        return None;
                    }
                    self.last_was_cr = vk == 0x0D || (vk == 0 && k.u_char == 0x0D);

                    // Special navigation / editing keys first (clear any stale surrogate)
                    let special = match vk {
                        0x08 => Some(WinKey::Backspace),
                        0x09 => Some(if shift { WinKey::BackTab } else { WinKey::Tab }),
                        0x0D => Some(WinKey::Enter),
                        0x1B => Some(WinKey::Esc),
                        0x21 => Some(WinKey::PageUp),
                        0x22 => Some(WinKey::PageDown),
                        0x23 => Some(WinKey::End),
                        0x24 => Some(WinKey::Home),
                        0x25 => Some(WinKey::Left),
                        0x26 => Some(WinKey::Up),
                        0x27 => Some(WinKey::Right),
                        0x28 => Some(WinKey::Down),
                        0x2D => Some(WinKey::Insert),
                        0x2E => Some(WinKey::Delete),
                        0x70..=0x87 => Some(WinKey::F((vk - 0x6F) as u8)),
                        _ => None,
                    };
                    if let Some(code) = special {
                        self.surrogates.clear();
                        return Some(WinInputEvent::Key {
                            code,
                            ctrl,
                            alt,
                            shift,
                        });
                    }

                    // Physical Ctrl+A..Z (e.g. Ctrl+C, Ctrl+J, Ctrl+U, Ctrl+V)
                    if ctrl && !alt && (0x41..=0x5A).contains(&vk) {
                        self.surrogates.clear();
                        let ch = ((vk as u8) + 32) as char;
                        return Some(WinInputEvent::Key {
                            code: WinKey::Char(ch),
                            ctrl: true,
                            alt: false,
                            shift,
                        });
                    }

                    // ConPTY / Windows Terminal injects VT sequences (Kitty CSI-u, bracketed
                    // paste, SGR mouse) with `vk == 0` and control bytes in `u_char`.
                    // Map them cleanly and NEVER leak raw control bytes as printable chars!
                    match k.u_char {
                        0x1B => {
                            self.surrogates.clear();
                            return Some(WinInputEvent::Key {
                                code: WinKey::Esc,
                                ctrl: false,
                                alt: false,
                                shift: false,
                            });
                        }
                        0x0D | 0x0A => {
                            self.surrogates.clear();
                            return Some(WinInputEvent::Key {
                                code: WinKey::Enter,
                                ctrl,
                                alt,
                                shift,
                            });
                        }
                        0x09 => {
                            self.surrogates.clear();
                            return Some(WinInputEvent::Key {
                                code: if shift { WinKey::BackTab } else { WinKey::Tab },
                                ctrl,
                                alt,
                                shift,
                            });
                        }
                        0x08 | 0x7F => {
                            self.surrogates.clear();
                            return Some(WinInputEvent::Key {
                                code: WinKey::Backspace,
                                ctrl,
                                alt,
                                shift,
                            });
                        }
                        0x01..=0x1A => {
                            self.surrogates.clear();
                            let ch = ((k.u_char as u8) - 1 + b'a') as char;
                            return Some(WinInputEvent::Key {
                                code: WinKey::Char(ch),
                                ctrl: true,
                                alt,
                                shift,
                            });
                        }
                        0x00..=0x1F => {
                            self.surrogates.clear();
                            return None;
                        }
                        _ => {}
                    }

                    if let Some(ch) = self.surrogates.feed(true, k.u_char) {
                        if !ch.is_control() {
                            return Some(WinInputEvent::Key {
                                code: WinKey::Char(ch),
                                ctrl,
                                alt,
                                shift,
                            });
                        }
                    }
                    None
                }
                MOUSE_EVENT => {
                    // SAFETY: `rec.event_type == MOUSE_EVENT` selects the `mouse_event` union field.
                    let m = unsafe { rec.event.mouse_event };
                    let (win_left, win_top, cols, rows) =
                        window_origin_and_size().unwrap_or((0, 0, 200, 100));
                    self.mouse.decode(
                        m.mouse_position.x,
                        m.mouse_position.y,
                        win_left,
                        win_top,
                        cols,
                        rows,
                        m.button_state,
                        m.event_flags,
                    )
                }
                WINDOW_BUFFER_SIZE_EVENT => {
                    // SAFETY: `rec.event_type == WINDOW_BUFFER_SIZE_EVENT` selects `window_buffer_size_event`.
                    let w = unsafe { rec.event.window_buffer_size_event };
                    let (cols, rows) = visible_size()
                        .unwrap_or(((w.size.x.max(20)) as usize, (w.size.y.max(10)) as usize));
                    Some(WinInputEvent::Resize(cols, rows))
                }
                _ => None,
            }
        }

        pub fn read_event(
            &mut self,
            timeout: Option<std::time::Duration>,
        ) -> std::io::Result<Option<super::WinInputEvent>> {
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            let deadline = timeout.map(|d| std::time::Instant::now() + d);
            loop {
                // Windows Terminal binds `Ctrl+V` to `Terminal.PasteFromClipboard` and silently
                // drops it (sending 0 bytes to ConPTY) when the clipboard holds only an image
                // (e.g. Win+Shift+S). When our tab has DECSET-1004 focus, the terminal is in the
                // foreground, and clipboard has image-only data, detect the Ctrl+V edge and
                // synthesize Ctrl+V only if the terminal sent nothing within 35ms.
                let focused = TERMINAL_FOCUSED.load(std::sync::atomic::Ordering::Relaxed);
                let watch_wt_img_paste = focused
                    && super::computer::clipboard_has_image()
                    && !super::computer::clipboard_has_text()
                    && super::computer::is_terminal_foreground_window();

                if watch_wt_img_paste {
                    let down = super::computer::is_ctrl_v_pressed();
                    if down && !self.ctrl_v_was_down {
                        self.ctrl_v_was_down = true;
                        // Give the terminal 35ms to deliver its own Ctrl+V or empty bracketed
                        // paste so we never double-paste on terminals that do forward it.
                        // SAFETY: `self.handle` is a valid console input handle.
                        let grace = unsafe { WaitForSingleObject(self.handle, 35) };
                        if grace == WAIT_TIMEOUT {
                            return Ok(Some(super::WinInputEvent::Key {
                                code: super::WinKey::Char('v'),
                                ctrl: true,
                                alt: false,
                                shift: false,
                            }));
                        }
                        if grace != WAIT_OBJECT_0 {
                            return Err(std::io::Error::last_os_error());
                        }
                    } else if !down {
                        self.ctrl_v_was_down = false;
                    }
                } else {
                    self.ctrl_v_was_down = false;
                }

                let poll_cap_ms: Option<u32> = if watch_wt_img_paste {
                    Some(30)
                } else if focused {
                    Some(120)
                } else {
                    None
                };

                let (wait_ms, is_poll_slice) = match deadline {
                    Some(dl) => {
                        let now = std::time::Instant::now();
                        if now >= dl {
                            return Ok(None);
                        }
                        let rem = dl.duration_since(now).as_millis().min(u32::MAX as u128) as u32;
                        if let Some(cap) = poll_cap_ms {
                            if rem > cap {
                                (cap, true)
                            } else {
                                (rem, false)
                            }
                        } else {
                            (rem, false)
                        }
                    }
                    None => match poll_cap_ms {
                        Some(cap) => (cap, true),
                        None => (INFINITE, false),
                    },
                };

                // SAFETY: `self.handle` is a valid console input handle.
                let wait_res = unsafe { WaitForSingleObject(self.handle, wait_ms) };
                if wait_res == WAIT_TIMEOUT {
                    if is_poll_slice {
                        continue;
                    }
                    return Ok(None);
                }
                if wait_res != WAIT_OBJECT_0 {
                    return Err(std::io::Error::last_os_error());
                }

                // Batch-read up to 256 console input records per syscall so long pasted
                // prompts drain instantaneously without dropping characters in ConPTY.
                let mut recs = [const { std::mem::MaybeUninit::<InputRecord>::uninit() }; 256];
                let mut read = 0u32;
                // SAFETY: `self.handle` is a validated console input handle, `recs` has capacity
                // for `recs.len()` `InputRecord`s, and `read` receives the initialized count.
                let ok = unsafe {
                    ReadConsoleInputW(
                        self.handle,
                        recs.as_mut_ptr() as *mut InputRecord,
                        recs.len() as u32,
                        &mut read,
                    )
                };
                if ok == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                for slot in recs.iter().take(read as usize) {
                    // SAFETY: `ReadConsoleInputW` initialized the first `read` entries.
                    let rec = unsafe { slot.assume_init_read() };
                    if let Some(ev) = self.decode_record(rec) {
                        self.pending.push_back(ev);
                    }
                }
                if let Some(ev) = self.pending.pop_front() {
                    return Ok(Some(ev));
                }
            }
        }
    }
}

/// Platform-abstracted console reader: native Win32 on Windows (with proper UTF-16 surrogate
/// assembly for emoji input), `None` off Windows so `mcx-tui` uses `crossterm::event::read`.
pub struct WinConsoleReader {
    #[cfg(windows)]
    inner: win32::NativeConsoleReader,
}

impl WinConsoleReader {
    pub fn new() -> Option<Self> {
        #[cfg(windows)]
        {
            win32::NativeConsoleReader::new().map(|inner| Self { inner })
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    pub fn read_event(
        &mut self,
        timeout: Option<std::time::Duration>,
    ) -> std::io::Result<Option<WinInputEvent>> {
        #[cfg(windows)]
        {
            self.inner.read_event(timeout)
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            Ok(None)
        }
    }
}

/// Initialize Windows console UTF-8 code pages and ANSI VT processing (no-op off Windows).
pub fn init_console() {
    #[cfg(windows)]
    {
        win32::init_console();
    }
}

/// Enable or disable Win32 console mouse capture (`ENABLE_MOUSE_INPUT` & QuickEdit toggle; no-op off Windows).
pub fn set_mouse_capture(on: bool) {
    #[cfg(windows)]
    {
        win32::set_mouse_capture(on);
    }
    #[cfg(not(windows))]
    {
        let _ = on;
    }
}

/// Gently flash the taskbar icon once if the terminal window is in the background (no-op off Windows).
pub fn flash_if_background() {
    #[cfg(windows)]
    {
        win32::flash_if_background();
    }
}

/// Update DECSET 1004 terminal focus state (used on Windows to guard image-paste Ctrl+V recovery).
pub fn set_terminal_focused(focused: bool) {
    #[cfg(windows)]
    {
        win32::set_terminal_focused(focused);
    }
    #[cfg(not(windows))]
    {
        let _ = focused;
    }
}

/// Save a clipboard image to PNG (native Win32 + GDI+ < 5ms first, PowerShell fallback; `false` off Windows).
pub fn save_clipboard_image(out_path: &Path) -> bool {
    #[cfg(windows)]
    {
        if computer::save_clipboard_image_native(out_path) {
            return true;
        }
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let esc = out_path.to_string_lossy().replace('\'', "''");
        let ps = format!(
            "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
             $img = [System.Windows.Forms.Clipboard]::GetImage(); \
             if ($img) {{ $img.Save('{}', [System.Drawing.Imaging.ImageFormat]::Png); $img.Dispose(); 'OK' }}",
            esc
        );
        let Ok(out) = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-STA", "-Command", &ps])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        else {
            return false;
        };
        String::from_utf8_lossy(&out.stdout).contains("OK") && out_path.is_file()
    }
    #[cfg(not(windows))]
    {
        let _ = out_path;
        false
    }
}

/// Read UTF-8 text from the native OS clipboard (< 1ms, zero subprocesses; `None` off Windows or when non-text).
pub fn get_clipboard_text() -> Option<String> {
    #[cfg(windows)]
    {
        computer::get_clipboard_text()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Write UTF-8 text to the native OS clipboard (< 1ms Win32 CF_UNICODETEXT; `false` off Windows).
pub fn set_clipboard_text(text: &str) -> bool {
    #[cfg(windows)]
    {
        win32::set_clipboard_text_native(text)
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        false
    }
}

/// 跨平台暴露可见终端尺寸（Windows 用 Win32 srWindow，其它平台返回 None 由 crossterm 兜底）。
pub fn visible_size() -> Option<(usize, usize)> {
    #[cfg(windows)]
    {
        win32::visible_size()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 本地时钟 `(HH, MM)`。Windows 走原生 `GetLocalTime`，零进程开销。
pub fn local_hour_minute() -> (u32, u32) {
    #[cfg(windows)]
    {
        win32::local_hour_minute()
    }
    #[cfg(not(windows))]
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let day_secs = secs % 86_400;
        ((day_secs / 3600) as u32, ((day_secs % 3600) / 60) as u32)
    }
}

#[cfg(windows)]
mod warm_shell {
    use std::path::Path;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const READY_MARKER: &str = "__MCX_WARM_READY__";

    struct WarmPs {
        child: tokio::process::Child,
        stdin: tokio::process::ChildStdin,
    }

    static SLOT: Mutex<Option<WarmPs>> = Mutex::new(None);
    static WARMING: AtomicBool = AtomicBool::new(false);
    static SHUTDOWN: AtomicBool = AtomicBool::new(false);

    struct WarmingGuard;
    impl Drop for WarmingGuard {
        fn drop(&mut self) {
            WARMING.store(false, Ordering::Release);
        }
    }

    async fn spawn_and_handshake() -> Option<WarmPs> {
        let mut cmd = tokio::process::Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-NoLogo", "-Command", "-"])
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        super::apply_anti_hang_env(&mut cmd);

        let mut child = cmd.spawn().ok()?;
        let mut stdin = child.stdin.take()?;
        let mut stdout = child.stdout.take()?;

        let init = format!(
            "$utf8=[System.Text.UTF8Encoding]::new($false); $OutputEncoding=$utf8; \
             [Console]::InputEncoding=$utf8; [Console]::OutputEncoding=$utf8; \
             try {{ chcp 65001 >$null 2>$null }} catch {{}}; \
             [Console]::WriteLine('{}')\r\n",
            READY_MARKER
        );
        if stdin.write_all(init.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            let _ = child.start_kill();
            return None;
        }

        // Read byte-by-byte until READY_MARKER line arrives (0 extra read-ahead bytes).
        let handshake = tokio::time::timeout(Duration::from_secs(5), async {
            let mut line = Vec::with_capacity(64);
            let mut b = [0u8; 1];
            loop {
                match stdout.read(&mut b).await {
                    Ok(0) | Err(_) => return false,
                    Ok(_) => {
                        if b[0] == b'\n' {
                            let s = String::from_utf8_lossy(&line);
                            if s.trim() == READY_MARKER {
                                return true;
                            }
                            line.clear();
                        } else if line.len() < 256 {
                            line.push(b[0]);
                        }
                    }
                }
            }
        })
        .await;

        if handshake != Ok(true) {
            let _ = child.start_kill();
            return None;
        }

        child.stdout = Some(stdout);
        Some(WarmPs { child, stdin })
    }

    pub fn trigger_warmup() {
        if SHUTDOWN.load(Ordering::Acquire) {
            return;
        }
        {
            let guard = SLOT.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_some() {
                return;
            }
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if WARMING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        handle.spawn(async {
            let _reset = WarmingGuard;
            let Some(mut warm) = spawn_and_handshake().await else {
                return;
            };
            if SHUTDOWN.load(Ordering::Acquire) {
                if let Some(pid) = warm.child.id() {
                    crate::computer::kill_process_tree_native(pid);
                }
                let _ = warm.child.start_kill();
                return;
            }
            let mut guard = SLOT.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(warm);
            } else {
                if let Some(pid) = warm.child.id() {
                    crate::computer::kill_process_tree_native(pid);
                }
                let _ = warm.child.start_kill();
            }
        });
    }

    pub fn take_or_spawn(
        command: &str,
        cwd: &Path,
        fallback: impl FnOnce() -> tokio::process::Command,
    ) -> std::io::Result<tokio::process::Child> {
        let taken = if SHUTDOWN.load(Ordering::Acquire) {
            None
        } else {
            let mut guard = SLOT.lock().unwrap_or_else(|e| e.into_inner());
            match guard.take() {
                Some(mut w) => match w.child.try_wait() {
                    Ok(None) => Some(w),
                    _ => None,
                },
                None => None,
            }
        };

        // Immediately warm the next fresh process while this command runs.
        trigger_warmup();

        if let Some(WarmPs { child, mut stdin }) = taken {
            use base64::Engine as _;
            let clean_cwd = crate::strip_verbatim_prefix(cwd);
            let cwd_esc = clean_cwd.to_string_lossy().replace('\'', "''");
            // Trust `$global:LASTEXITCODE` over `$?` when a native binary ran (stderr via `2>&1 |`
            // sets `$? = $false` even when the native process exited 0). Trade-off: a failing cmdlet
            // appended after a succeeding native binary in the same command keeps `$LASTEXITCODE = 0`.
            let script = format!(
                "Set-Location -LiteralPath '{}'\n\
                 $global:LASTEXITCODE = $null\n\
                 {}\n\
                 $__ok = $?\n\
                 $__le = $global:LASTEXITCODE\n\
                 if ($null -ne $__le) {{ exit [int]$__le }} elseif ($__ok) {{ exit 0 }} else {{ exit 1 }}\n",
                cwd_esc, command
            );
            // Send pure-ASCII Base64 over stdin so Windows PowerShell 5.1's legacy ANSI
            // StreamReader can NEVER corrupt UTF-8 / CJK / emoji / multiline commands.
            let b64 = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
            let dispatch = format!(
                "Invoke-Expression ([System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{}')))\r\n",
                b64
            );
            tokio::spawn(async move {
                let _ = stdin.write_all(dispatch.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
            return Ok(child);
        }

        let mut cmd = fallback();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.spawn()
    }

    pub fn shutdown() {
        SHUTDOWN.store(true, Ordering::Release);
        let mut guard = SLOT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut w) = guard.take() {
            if let Some(pid) = w.child.id() {
                crate::computer::kill_process_tree_native(pid);
            }
            let _ = w.child.start_kill();
        }
    }

    #[cfg(test)]
    pub fn reset_for_test() {
        SHUTDOWN.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub fn is_ready() -> bool {
        SLOT.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }
}

/// Strip Windows verbatim prefix (`\\?\`) before setting a child process `current_dir`
/// so `cmd /c` never fails with `"UNC paths are not supported"`.
pub(crate) fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// Returns `true` for the built-in Windows WSL stub (`System32\bash.exe` / `WindowsApps\bash.exe`),
/// which exists even when no WSL distro is installed and must NOT be mistaken for Git Bash.
pub(crate) fn is_wsl_bash_stub(path: &Path) -> bool {
    let low = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    low.ends_with(r"\system32\bash.exe") || low.ends_with(r"\windowsapps\bash.exe")
}

#[cfg(windows)]
fn git_usr_bin_for_bash(bash_exe: &Path) -> Option<PathBuf> {
    let parent = bash_exe.parent()?;
    if parent
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("bin"))
    {
        let usr_bin = parent.parent()?.join("usr").join("bin");
        if usr_bin.is_dir() {
            return Some(usr_bin);
        }
    }
    if parent.is_dir() {
        return Some(parent.to_path_buf());
    }
    None
}

#[cfg(windows)]
pub(crate) fn bash_path() -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if let Ok(env_p) = std::env::var("MCX_BASH") {
        let p = PathBuf::from(env_p.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates = vec![
        PathBuf::from(r"C:\Program Files\Git\bin\bash.exe"),
        PathBuf::from(r"C:\Program Files\Git\usr\bin\bash.exe"),
    ];
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(&local).join(r"Programs\Git\bin\bash.exe"));
        candidates.push(PathBuf::from(&local).join(r"Programs\Git\usr\bin\bash.exe"));
    }
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    if let Ok(out) = std::process::Command::new("where")
        .arg("bash.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let p = PathBuf::from(trimmed);
                if p.is_file() && !is_wsl_bash_stub(&p) {
                    return Some(p);
                }
            }
        }
    }
    // Portable Git for Windows / MinGit fallback: locate `git.exe` and inspect its root.
    // MinGit ships GNU Bash 5.x as `usr\bin\sh.exe` alongside coreutils (`cat/grep/sed/awk`).
    if let Ok(out) = std::process::Command::new("where")
        .arg("git.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let git_exe = PathBuf::from(line.trim());
                let Some(bin_dir) = git_exe.parent() else {
                    continue;
                };
                for root in [bin_dir.parent(), bin_dir.parent().and_then(Path::parent)]
                    .into_iter()
                    .flatten()
                {
                    for rel in [r"bin\bash.exe", r"usr\bin\bash.exe", r"usr\bin\sh.exe"] {
                        let cand = root.join(rel);
                        if cand.is_file() {
                            return Some(cand);
                        }
                    }
                }
            }
        }
    }
    None
}

pub struct HostPlatform;

/// Inject non-interactive pager/prompt env vars when unset (never sets `CI=true`).
fn apply_anti_hang_env(cmd: &mut tokio::process::Command) {
    for (k, v) in [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_PAGER", "cat"),
        ("PAGER", "cat"),
        ("GCM_INTERACTIVE", "never"),
    ] {
        if std::env::var_os(k).is_none() {
            cmd.env(k, v);
        }
    }
}

impl PlatformHooks for HostPlatform {
    fn is_windows(&self) -> bool {
        is_windows_platform()
    }

    fn shell_probe(&self) -> (String, bool) {
        ("powershell.exe".to_string(), bash_path().is_some())
    }

    fn build_shell_command(&self, command: &str, cwd: &Path) -> tokio::process::Command {
        let clean_cwd = strip_verbatim_prefix(cwd);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut cmd = tokio::process::Command::new("powershell.exe");
            // Trust `$global:LASTEXITCODE` over `$?` when a native binary ran.
            let wrapped = format!(
                "$utf8=[System.Text.UTF8Encoding]::new($false); $OutputEncoding=$utf8; [Console]::InputEncoding=$utf8; [Console]::OutputEncoding=$utf8; try {{ chcp 65001 >$null 2>$null }} catch {{}}; $global:LASTEXITCODE=$null; {}; $__ok=$?; $__le=$global:LASTEXITCODE; if ($null -ne $__le) {{ exit [int]$__le }} elseif ($__ok) {{ exit 0 }} else {{ exit 1 }}",
                command
            );
            cmd.args(["-NoProfile", "-NonInteractive", "-Command", &wrapped])
                .env("PYTHONUTF8", "1")
                .env("PYTHONIOENCODING", "utf-8")
                .current_dir(&clean_cwd)
                .creation_flags(CREATE_NO_WINDOW);
            apply_anti_hang_env(&mut cmd);
            cmd
        }
        #[cfg(not(windows))]
        {
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.args(["-lc", command]).current_dir(&clean_cwd);
            #[cfg(unix)]
            {
                cmd.process_group(0);
            }
            cmd
        }
    }

    fn build_shell_command_with(
        &self,
        shell: ShellKind,
        command: &str,
        cwd: &Path,
    ) -> std::io::Result<tokio::process::Command> {
        if shell != ShellKind::Bash {
            return Ok(self.build_shell_command(command, cwd));
        }
        let clean_cwd = strip_verbatim_prefix(cwd);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let Some(bash) = bash_path() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "未找到 bash：请安装 Git for Windows 或设置 MCX_BASH=<bash.exe 路径>",
                ));
            };
            let mut cmd = tokio::process::Command::new(&bash);
            cmd.args(["--noprofile", "--norc", "-c", command])
                .env("LANG", "C.UTF-8")
                .env("LC_ALL", "C.UTF-8")
                .env("MSYS_NO_PATHCONV", "1")
                .env("PYTHONUTF8", "1")
                .env("PYTHONIOENCODING", "utf-8")
                .current_dir(&clean_cwd)
                .creation_flags(CREATE_NO_WINDOW);
            apply_anti_hang_env(&mut cmd);
            if let Some(usr_bin) = git_usr_bin_for_bash(&bash) {
                let existing = std::env::var_os("PATH").unwrap_or_default();
                let mut paths = vec![usr_bin];
                paths.extend(std::env::split_paths(&existing));
                if let Ok(joined) = std::env::join_paths(paths) {
                    cmd.env("PATH", joined);
                }
            }
            Ok(cmd)
        }
        #[cfg(not(windows))]
        {
            let mut cmd = tokio::process::Command::new("bash");
            cmd.args(["--noprofile", "--norc", "-c", command])
                .current_dir(&clean_cwd);
            #[cfg(unix)]
            {
                cmd.process_group(0);
            }
            Ok(cmd)
        }
    }

    fn spawn_shell_command(
        &self,
        command: &str,
        cwd: &Path,
    ) -> std::io::Result<tokio::process::Child> {
        #[cfg(windows)]
        {
            warm_shell::take_or_spawn(command, cwd, || self.build_shell_command(command, cwd))
        }
        #[cfg(not(windows))]
        {
            let mut cmd = self.build_shell_command(command, cwd);
            cmd.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            cmd.spawn()
        }
    }

    fn spawn_shell_command_with(
        &self,
        shell: ShellKind,
        command: &str,
        cwd: &Path,
    ) -> std::io::Result<tokio::process::Child> {
        if shell == ShellKind::PowerShell {
            return self.spawn_shell_command(command, cwd);
        }
        let mut cmd = self.build_shell_command_with(shell, command, cwd)?;
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd.spawn()
    }

    fn warmup_shell(&self) {
        #[cfg(windows)]
        {
            warm_shell::trigger_warmup();
        }
    }

    fn shutdown_warm_shell(&self) {
        #[cfg(windows)]
        {
            warm_shell::shutdown();
        }
    }

    fn kill_process_tree(&self, pid: Option<u32>) {
        #[cfg(windows)]
        {
            if let Some(p) = pid {
                computer::kill_process_tree_native(p);
            }
        }
        #[cfg(not(windows))]
        {
            #[cfg(unix)]
            if let Some(p) = pid {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &format!("-{}", p)])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            #[cfg(not(unix))]
            {
                let _ = pid;
            }
        }
    }

    fn capture_screen(&self, out_path: &Path) -> Result<(), String> {
        #[cfg(windows)]
        {
            computer::capture_region(None, out_path, 0).map(|_| ())
        }
        #[cfg(not(windows))]
        {
            let _ = out_path;
            Err("当前环境不支持自动截屏，请传入图片路径".to_string())
        }
    }

    fn global_tool_cancel_gen(&self) -> u64 {
        global_tool_cancel_gen()
    }

    fn ensure_global_cancel_hotkey(&self) {
        ensure_global_cancel_hotkey();
    }

    fn capture_region(
        &self,
        rect: Option<(i32, i32, i32, i32)>,
        out_path: &Path,
        max_width: u32,
    ) -> Result<CaptureMeta, String> {
        #[cfg(windows)]
        {
            computer::capture_region(rect, out_path, max_width)
        }
        #[cfg(not(windows))]
        {
            let _ = (rect, out_path, max_width);
            Err("当前环境不支持 Computer Use 区域截屏".to_string())
        }
    }

    fn list_windows(&self) -> Result<Vec<WindowInfo>, String> {
        #[cfg(windows)]
        {
            computer::list_windows()
        }
        #[cfg(not(windows))]
        {
            Err("当前环境不支持 Computer Use 窗口枚举".to_string())
        }
    }

    fn focus_window(&self, hwnd: u64) -> Result<WindowInfo, String> {
        #[cfg(windows)]
        {
            computer::focus_window(hwnd)
        }
        #[cfg(not(windows))]
        {
            let _ = hwnd;
            Err("当前环境不支持 Computer Use 窗口聚焦".to_string())
        }
    }

    fn foreground_window(&self) -> Result<Option<WindowInfo>, String> {
        #[cfg(windows)]
        {
            computer::foreground_window()
        }
        #[cfg(not(windows))]
        {
            Err("当前环境不支持 Computer Use 前台窗口查询".to_string())
        }
    }

    fn get_clipboard_text(&self) -> Option<String> {
        #[cfg(windows)]
        {
            computer::get_clipboard_text()
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    fn send_mouse(&self, op: MouseOp) -> Result<(), String> {
        #[cfg(windows)]
        {
            computer::send_mouse(op)
        }
        #[cfg(not(windows))]
        {
            let _ = op;
            Err("当前环境不支持 Computer Use 鼠标控制".to_string())
        }
    }

    fn send_keys(&self, keys: &[String]) -> Result<(), String> {
        #[cfg(windows)]
        {
            computer::send_keys(keys)
        }
        #[cfg(not(windows))]
        {
            let _ = keys;
            Err("当前环境不支持 Computer Use 按键发送".to_string())
        }
    }

    fn send_unicode_text(&self, text: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            computer::send_unicode_text(text)
        }
        #[cfg(not(windows))]
        {
            let _ = text;
            Err("当前环境不支持 Computer Use Unicode 输入".to_string())
        }
    }

    fn copy_to_clipboard(&self, text: &str) -> bool {
        #[cfg(windows)]
        {
            if win32::set_clipboard_text_native(text) {
                return true;
            }
            // Fallback to PowerShell if Win32 clipboard is temporarily locked
            use std::io::Write;
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut child = match std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-Command",
                    "[Console]::InputEncoding=[Text.Encoding]::UTF8; $input | Out-String | Set-Clipboard",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
            {
                Ok(c) => c,
                Err(_) => return false,
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            child.wait().map(|s| s.success()).unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            let _ = text;
            false
        }
    }

    fn pick_folder_dialog(&self) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            let script = "Add-Type -AssemblyName System.Windows.Forms; \
                $f = New-Object System.Windows.Forms.FolderBrowserDialog; \
                $f.Description = 'Select workspace directory for Mcx'; \
                $f.ShowNewFolderButton = $true; \
                if ($f.ShowDialog() -eq 'OK') { [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); Write-Output $f.SelectedPath }";
            let out = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-STA", "-Command", script])
                .output()
                .ok()?;
            let picked = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if picked.is_empty() {
                return None;
            }
            let p = PathBuf::from(&picked);
            if p.is_dir() {
                Some(p)
            } else {
                None
            }
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    fn clipboard_image(&self, out_path: &Path) -> bool {
        save_clipboard_image(out_path)
    }
}

#[cfg(test)]
pub(crate) static CLIPBOARD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(all(test, windows))]
static WARM_SHELL_TEST_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn surrogate_assembler_decodes_windows_emoji_ignoring_key_up() {
        let mut asm = SurrogateAssembler::default();
        // 😄 = U+1F604 => UTF-16 [0xD83D, 0xDE04]
        assert_eq!(asm.feed(true, 0xD83D), None);
        // Key-up for high surrogate must NOT clobber the buffered high surrogate!
        assert_eq!(asm.feed(false, 0xD83D), None);
        assert_eq!(asm.feed(true, 0xDE04), Some('😄'));
        assert_eq!(asm.feed(false, 0xDE04), None);
        // Followed immediately by normal CJK char
        assert_eq!(asm.feed(true, '雨' as u16), Some('雨'));
    }

    #[test]
    fn powershell_runs_with_utf8_and_separates_stderr() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let p = HostPlatform;
            let cwd = std::env::current_dir().expect("cwd");
            let mut cmd = p.build_shell_command(
                "Write-Output 'hello中文'; [Console]::Error.WriteLine('oops')",
                &cwd,
            );
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let out = cmd.output().await.expect("spawn powershell");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "exit={:?} stderr={}",
                out.status,
                stderr
            );
            assert!(
                stdout.contains("hello中文"),
                "stdout must keep CJK intact: {:?}",
                stdout
            );
            assert!(
                stderr.contains("oops"),
                "stderr must be separated: {:?}",
                stderr
            );
        });
    }

    #[test]
    fn powershell_utf8_hardening_preserves_cjk_for_child_procs_and_exit_codes() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let p = HostPlatform;
            let cwd = std::env::current_dir().expect("cwd");

            // 1) cmd /c child must emit clean UTF-8 Chinese without BOM or mojibake
            let mut cmd_echo = p.build_shell_command("cmd /c echo 中文路径测试", &cwd);
            cmd_echo
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let out = cmd_echo.output().await.expect("spawn cmd /c");
            let stdout = String::from_utf8(out.stdout).expect("cmd /c stdout must be valid UTF-8");
            assert!(out.status.success(), "cmd exit={:?}", out.status);
            assert!(!stdout.starts_with('\u{feff}'), "must not emit UTF-8 BOM");
            assert!(
                stdout.contains("中文路径测试"),
                "cmd /c CJK corrupted: {:?}",
                stdout
            );

            // 2) Python child must inherit PYTHONUTF8=1 & PYTHONIOENCODING=utf-8 and emit clean UTF-8 CJK
            let py_cmd = "if (Get-Command python -ErrorAction SilentlyContinue) { python -c \"print('中文路径测试')\" } elseif (Get-Command py -ErrorAction SilentlyContinue) { py -3 -c \"print('中文路径测试')\" } else { Write-Output 'NO_PYTHON' }";
            let mut cmd_py = p.build_shell_command(py_cmd, &cwd);
            cmd_py
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let py_out = cmd_py.output().await.expect("spawn python via shell");
            let py_stdout =
                String::from_utf8(py_out.stdout).expect("python stdout must be valid UTF-8");
            assert!(
                py_out.status.success(),
                "python exit={:?} stderr={}",
                py_out.status,
                String::from_utf8_lossy(&py_out.stderr)
            );
            assert!(!py_stdout.starts_with('\u{feff}'), "python must not emit UTF-8 BOM");
            if !py_stdout.contains("NO_PYTHON") {
                assert!(
                    py_stdout.contains("中文路径测试"),
                    "python CJK corrupted: {:?}",
                    py_stdout
                );
            }

            // 3) Failing command exit code must still propagate accurately
            let mut cmd_fail = p.build_shell_command("exit 7", &cwd);
            cmd_fail
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let fail_out = cmd_fail.output().await.expect("spawn exit 7");
            assert_eq!(fail_out.status.code(), Some(7));
        });
    }

    #[test]
    fn clipboard_roundtrip() {
        let _guard = crate::CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let p = HostPlatform;
        let prior = p.get_clipboard_text();
        assert!(p.copy_to_clipboard("mcx-clip-test-中文"), "copy failed");
        assert_eq!(
            p.get_clipboard_text().as_deref(),
            Some("mcx-clip-test-中文")
        );
        if let Some(old) = prior {
            let _ = p.copy_to_clipboard(&old);
        }
    }

    #[test]
    fn win_mouse_decoder_handles_drag_wheel_while_selecting_and_outside_release() {
        let mut dec = WinMouseDecoder::default();
        // 1) Left down at (10, 5) with non-zero window origin (0, 2) -> viewport (10, 3)
        assert_eq!(
            dec.decode(10, 5, 0, 2, 100, 40, 0x0001, 0),
            Some(WinInputEvent::MouseDownLeft { col: 10, row: 3 })
        );
        // 2) Drag down to (20, 14) -> viewport (20, 12)
        assert_eq!(
            dec.decode(20, 14, 0, 2, 100, 40, 0x0001, 0x0001),
            Some(WinInputEvent::MouseDragLeft { col: 20, row: 12 })
        );
        // 3) Wheel down while STILL holding left button (-120 in high word, 0x0001 in low word)
        let wheel_down_with_left: u32 = ((-120i16 as u16 as u32) << 16) | 0x0001;
        assert_eq!(
            dec.decode(20, 14, 0, 2, 100, 40, wheel_down_with_left, 0x0004),
            Some(WinInputEvent::MouseScrollDown { col: 20, row: 12 })
        );
        // 4) Bogus (0, 0) or pixel-coordinate wheel event while dragging keeps last_pos (20, 12)
        assert_eq!(
            dec.decode(0, 2, 0, 2, 100, 40, wheel_down_with_left, 0x0004),
            Some(WinInputEvent::MouseScrollDown { col: 20, row: 12 })
        );
        assert_eq!(
            dec.decode(1400, 800, 0, 2, 100, 40, wheel_down_with_left, 0x0004),
            Some(WinInputEvent::MouseScrollDown { col: 20, row: 12 })
        );
        // 5) Continue dragging after wheel scroll -> MUST still emit MouseDragLeft!
        assert_eq!(
            dec.decode(30, 18, 0, 2, 100, 40, 0x0001, 0x0001),
            Some(WinInputEvent::MouseDragLeft { col: 30, row: 16 })
        );
        // 6) Release left button -> MouseUpLeft
        assert_eq!(
            dec.decode(30, 18, 0, 2, 100, 40, 0, 0),
            Some(WinInputEvent::MouseUpLeft { col: 30, row: 16 })
        );
        // 7) Hover without button -> None
        assert_eq!(dec.decode(32, 18, 0, 2, 100, 40, 0, 0x0001), None);

        // 8) Missed release outside window recovered cleanly on next unpressed move
        assert_eq!(
            dec.decode(5, 4, 0, 0, 100, 40, 0x0001, 0),
            Some(WinInputEvent::MouseDownLeft { col: 5, row: 4 })
        );
        assert_eq!(
            dec.decode(12, 8, 0, 0, 100, 40, 0, 0x0001),
            Some(WinInputEvent::MouseUpLeft { col: 12, row: 8 })
        );
    }

    #[test]
    fn local_time_returns_valid_hm() {
        let (h, m) = local_hour_minute();
        assert!(h < 24 && m < 60, "invalid time: {}:{}", h, m);
    }

    #[test]
    fn background_job_slots_run_concurrently_log_and_stop_cleanly() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let p = HostPlatform;
            let cwd = std::env::current_dir().expect("cwd");
            let jobs = mcx_core::jobs::JobManager::new();

            let r1 = jobs
                .spawn(
                    "Write-Output 'job-one-alive'; Start-Sleep -Seconds 20",
                    &cwd,
                    &p,
                )
                .expect("spawn job-1");
            let r2 = jobs
                .spawn(
                    "Write-Output 'job-two-alive'; Start-Sleep -Seconds 20",
                    &cwd,
                    &p,
                )
                .expect("spawn job-2");
            assert!(r1.contains("job-1") && r2.contains("job-2"));
            assert_eq!(jobs.running_count(), 2);

            // Give PowerShell a moment to flush stdout
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            let l1 = jobs.logs("job-1", 4000).expect("logs 1");
            let l2 = jobs.logs("job-2", 4000).expect("logs 2");
            assert!(l1.contains("job-one-alive"), "logs1={}", l1);
            assert!(l2.contains("job-two-alive"), "logs2={}", l2);

            let listed = jobs.list();
            assert!(listed.contains("2 运行中"), "list={}", listed);

            let stopped = jobs.stop("all", &p).expect("stop all");
            assert!(stopped.contains("2"), "stopped={}", stopped);
            assert_eq!(jobs.running_count(), 0);
        });
    }

    #[test]
    fn shell_truncation_auto_snapshots_warns_and_restores_via_undo() {
        let _warm_ro = WARM_SHELL_TEST_LOCK.read().unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let ws = std::env::temp_dir().join(format!("mcx-shell-undo-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&ws);
            std::fs::create_dir_all(&ws).unwrap();
            let target = ws.join("app.rs");
            let original: String = (1..=60).map(|i| format!("// line {i}\n")).collect();
            std::fs::write(&target, &original).unwrap();

            let cfg = mcx_core::config::load_config(
                &mcx_core::config::CliOverrides::default(),
                &ws,
                None,
                None,
            );
            let mut undo = mcx_core::undo::UndoStack::new(20);
            undo.begin_turn();
            let mut stamps = std::collections::HashMap::new();
            let jobs = mcx_core::jobs::JobManager::new();
            let plat = HostPlatform;
            let mut shell_cwd = ws.clone();
            let mut ctx = mcx_core::tools::ToolContext {
                cwd: &ws,
                shell_cwd: &mut shell_cwd,
                exe_dir: None,
                cfg: &cfg,
                undo_stack: &mut undo,
                read_stamps: &mut stamps,
                jobs: &jobs,
                platform: &plat,
            };

            let res = mcx_core::tools::execute_tool(
                "shell",
                r#"{"command":"Set-Content -Path app.rs -Value 'a','b','c','d','e','f'"}"#,
                &mut ctx,
                None,
            )
            .await;
            assert!(res.ok, "{}", res.text);
            assert!(
                res.text.contains("自动防毁保护") && res.text.contains("60 行"),
                "expected truncation warning, got: {}",
                res.text
            );
            assert_eq!(undo.commit_turn(), 1);

            let diff = undo.format_last_diff(&ws);
            assert!(diff.contains("app.rs"), "expected diff for app.rs: {diff}");

            let undone = undo.undo_last();
            assert!(undone.ok);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), original);

            let _ = std::fs::remove_dir_all(&ws);
        });
    }

    #[test]
    fn shell_detach_skips_prune_unchanged_so_undo_snapshot_survives() {
        let _warm_ro = WARM_SHELL_TEST_LOCK.read().unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let ws = std::env::temp_dir().join(format!("mcx-detach-undo-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&ws);
            std::fs::create_dir_all(&ws).unwrap();
            let target = ws.join("delayed.txt");
            std::fs::write(&target, "original-content\n").unwrap();

            let cfg = mcx_core::config::load_config(
                &mcx_core::config::CliOverrides::default(),
                &ws,
                None,
                None,
            );
            let mut undo = mcx_core::undo::UndoStack::new(20);
            undo.begin_turn();
            let mut stamps = std::collections::HashMap::new();
            let jobs = mcx_core::jobs::JobManager::new();
            let plat = HostPlatform;
            let mut shell_cwd = ws.clone();
            let mut ctx = mcx_core::tools::ToolContext {
                cwd: &ws,
                shell_cwd: &mut shell_cwd,
                exe_dir: None,
                cfg: &cfg,
                undo_stack: &mut undo,
                read_stamps: &mut stamps,
                jobs: &jobs,
                platform: &plat,
            };

            // Yield after 2s, while the command sleeps 3s before writing delayed.txt
            let res = mcx_core::tools::execute_tool(
                "shell",
                r#"{"command":"Start-Sleep -Seconds 3; Set-Content -Path delayed.txt -Value 'mutated-later'","yield_after_sec":2}"#,
                &mut ctx,
                None,
            )
            .await;
            assert!(res.ok, "{}", res.text);
            assert!(res.text.contains("已自动转入后台"), "expected detach: {}", res.text);
            assert!(
                res.text.contains("未清理"),
                "expected preserved snapshot note: {}",
                res.text
            );
            assert_eq!(
                undo.commit_turn(),
                1,
                "detached shell must NOT prune pre-command undo snapshot"
            );

            // Wait briefly for the detached job to write, then confirm /undo restores original
            tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
            jobs.stop_all(&plat);
            let undone = undo.undo_last();
            assert!(undone.ok);
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                "original-content\n"
            );

            let _ = std::fs::remove_dir_all(&ws);
        });
    }

    #[test]
    fn shell_snapshot_ux_consistency_matrix_and_undo_e2e() {
        let _warm_ro = WARM_SHELL_TEST_LOCK.read().unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let ws = std::env::temp_dir().join(format!("mcx-snap-ux-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&ws);
            let sub = ws.join("_probdir");
            std::fs::create_dir_all(&sub).unwrap();

            let cfg = mcx_core::config::load_config(
                &mcx_core::config::CliOverrides::default(),
                &ws,
                None,
                None,
            );
            let mut undo = mcx_core::undo::UndoStack::new(20);
            undo.begin_turn();
            let mut stamps = std::collections::HashMap::new();
            let jobs = mcx_core::jobs::JobManager::new();
            let plat = HostPlatform;
            let mut shell_cwd = ws.clone();

            // Create known files via write_file so harness tracks them in read_stamps
            {
                let mut ctx = mcx_core::tools::ToolContext {
                    cwd: &ws,
                    shell_cwd: &mut shell_cwd,
                    exe_dir: None,
                    cfg: &cfg,
                    undo_stack: &mut undo,
                    read_stamps: &mut stamps,
                    jobs: &jobs,
                    platform: &plat,
                };
                let _ = mcx_core::tools::execute_tool(
                    "write_file",
                    r#"{"path":"_probdir/a.txt","content":"KEEP-DIR-A\n"}"#,
                    &mut ctx,
                    None,
                )
                .await;
                let _ = mcx_core::tools::execute_tool(
                    "write_file",
                    r#"{"path":"_wild1.txt","content":"KEEP-WILD-1\n"}"#,
                    &mut ctx,
                    None,
                )
                .await;
            }
            let _ = undo.commit_turn();
            undo.begin_turn();

            let mut ctx = mcx_core::tools::ToolContext {
                cwd: &ws,
                shell_cwd: &mut shell_cwd,
                exe_dir: None,
                cfg: &cfg,
                undo_stack: &mut undo,
                read_stamps: &mut stamps,
                jobs: &jobs,
                platform: &plat,
            };

            // 1) Read-only command emits NO write-disk noise
            let ro = mcx_core::tools::execute_tool(
                "shell",
                r#"{"command":"Get-ChildItem | Select-Object -First 3"}"#,
                &mut ctx,
                None,
            )
            .await;
            assert!(ro.ok);
            assert!(!ro.text.contains("该命令可能写盘"), "{}", ro.text);

            // 2) Recursive delete of known file -> says 已自动存入, NEVER says 无法恢复, NO //?/
            let rec = mcx_core::tools::execute_tool(
                "shell",
                r#"{"command":"Remove-Item .\\_probdir -Recurse -Force"}"#,
                &mut ctx,
                None,
            )
            .await;
            assert!(rec.ok, "{}", rec.text);
            assert!(rec.text.contains("已自动存入"), "{}", rec.text);
            assert!(!rec.text.contains("无法恢复"), "contradictory text: {}", rec.text);
            assert!(!rec.text.contains("//?/"), "verbatim prefix leaked: {}", rec.text);

            // 3) Wildcard delete of known file -> saved & no //?/
            let wild = mcx_core::tools::execute_tool(
                "shell",
                r#"{"command":"Get-ChildItem .\\_wild*.txt | Remove-Item -Force"}"#,
                &mut ctx,
                None,
            )
            .await;
            assert!(wild.ok, "{}", wild.text);
            assert!(wild.text.contains("已自动存入"), "{}", wild.text);
            assert!(!wild.text.contains("//?/"), "verbatim prefix leaked: {}", wild.text);

            // 4) Shell-created then self-deleted untracked file -> does NOT claim 已自动存入
            let unt = mcx_core::tools::execute_tool(
                "shell",
                r#"{"command":"Set-Content .\\_shellmade.txt 'X'; Remove-Item .\\_shellmade.txt -Force"}"#,
                &mut ctx,
                None,
            )
            .await;
            assert!(unt.ok, "{}", unt.text);
            assert!(!unt.text.contains("已自动存入"), "{}", unt.text);

            // 5) /undo restores both deleted tracked files byte-for-byte
            assert!(undo.commit_turn() >= 2);
            let u = undo.undo_last();
            assert!(u.ok);
            assert_eq!(std::fs::read_to_string(sub.join("a.txt")).unwrap(), "KEEP-DIR-A\n");
            assert_eq!(std::fs::read_to_string(ws.join("_wild1.txt")).unwrap(), "KEEP-WILD-1\n");

            let _ = std::fs::remove_dir_all(&ws);
        });
    }

    #[test]
    fn shell_cancel_kills_grandchild_tree_and_never_hangs_on_pipe_drain() {
        let _warm_ro = WARM_SHELL_TEST_LOCK.read().unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let platform = HostPlatform;
            let cwd = std::env::current_dir().expect("cwd");
            let jobs = mcx_core::jobs::JobManager::new();
            let marker = format!("mcx-grandchild-test-{}", std::process::id());
            let pid_file = std::env::temp_dir().join(format!("{}.pid", marker));
            let _ = std::fs::remove_file(&pid_file);

            // Spawn a PowerShell command that launches a long-sleeping grandchild holding stdout open
            let cmd = format!(
                "$p = Start-Process -FilePath 'powershell.exe' -ArgumentList '-NoProfile','-Command','Write-Output GRANDCHILD_ALIVE; Start-Sleep 60' -PassThru -NoNewWindow; Set-Content -LiteralPath '{}' -Value $p.Id; Write-Output PARENT_WAITING; Wait-Process -Id $p.Id",
                pid_file.display()
            );

            let (tx, mut rx) = tokio::sync::watch::channel(false);
            let cancel_task = tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                let _ = tx.send(true);
            });

            let t0 = std::time::Instant::now();
            let out = mcx_core::tools::shell::run_shell_with_yield(
                &cmd,
                &cwd,
                ShellKind::PowerShell,
                60_000,
                Some(30_000),
                120_000,
                Some(&mut rx),
                &platform,
                &jobs,
            )
            .await;
            let _ = cancel_task.await;
            let elapsed = t0.elapsed();

            assert!(!out.detached);
            assert!(!out.result.ok);
            assert!(
                out.result.text.contains("已被用户中止"),
                "expected aborted result, got: {}",
                out.result.text
            );
            assert!(
                elapsed < std::time::Duration::from_secs(4),
                "shell cancel hung too long: {:?}",
                elapsed
            );

            // Verify grandchild PID was actually killed (no lingering orphan process)
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                if let Ok(gc_pid) = raw.trim().parse::<u32>() {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    let check = std::process::Command::new("powershell.exe")
                        .args([
                            "-NoProfile",
                            "-Command",
                            &format!("if (Get-Process -Id {} -ErrorAction SilentlyContinue) {{ 'ALIVE' }} else {{ 'DEAD' }}", gc_pid),
                        ])
                        .output()
                        .expect("check grandchild");
                    let status = String::from_utf8_lossy(&check.stdout);
                    assert!(
                        status.contains("DEAD"),
                        "grandchild PID {} survived kill_process_tree!",
                        gc_pid
                    );
                }
            }
            let _ = std::fs::remove_file(&pid_file);
        });
    }

    #[test]
    fn warm_shell_standby_preserves_utf8_stderr_exit_code_and_speed() {
        let _warm_exclusive = WARM_SHELL_TEST_LOCK.write().unwrap_or_else(|e| e.into_inner());
        warm_shell::reset_for_test();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let p = HostPlatform;
            let cwd = std::env::current_dir().expect("cwd");
            p.warmup_shell();
            // Poll briefly until the standby PowerShell finishes its UTF-8 handshake
            for _ in 0..40 {
                if warm_shell::is_ready() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(warm_shell::is_ready(), "warm standby failed to handshake in time");

            // Measure a same-host cold powershell.exe invocation for a relative baseline
            // (Windows Defender + debug builds make hardcoded 220ms thresholds flaky).
            let cold_t0 = std::time::Instant::now();
            let _ = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", "Write-Output 'cold'"])
                .output();
            let cold_dt = cold_t0.elapsed();

            // 1) UTF-8 CJK stdout + separated stderr on warm standby
            assert!(warm_shell::is_ready(), "warm standby should be ready right before execution");
            let t0 = std::time::Instant::now();
            let r1 = mcx_core::tools::shell::run_shell(
                "Write-Output 'hello中文预热'; [Console]::Error.WriteLine('err_warm')",
                &cwd,
                15_000,
                32_000,
                None,
                &p,
            )
            .await;
            let dt1 = t0.elapsed();
            assert!(r1.ok, "r1 failed: {}", r1.text);
            assert!(r1.text.contains("hello中文预热"), "missing CJK: {}", r1.text);
            assert!(r1.text.contains("[stderr]") && r1.text.contains("err_warm"), "missing stderr: {}", r1.text);
            assert!(
                dt1 <= std::time::Duration::from_millis(1500),
                "warm standby exceeded 1500ms sanity ceiling: {:?} (cold={:?})",
                dt1,
                cold_dt
            );
            assert!(
                dt1 < cold_dt || dt1 < std::time::Duration::from_millis(600),
                "warm standby ({:?}) should beat same-host cold start ({:?})",
                dt1,
                cold_dt
            );

            // 2) Wait for auto-replenished standby and verify non-zero exit code propagation
            for _ in 0..40 {
                if warm_shell::is_ready() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let r2 = mcx_core::tools::shell::run_shell(
                "exit 7",
                &cwd,
                15_000,
                32_000,
                None,
                &p,
            )
            .await;
            assert!(!r2.ok);
            assert!(r2.text.contains("Exit code: 7"), "wrong exit code: {}", r2.text);

            // Clean up standby so cargo test exits with zero stray processes
            p.shutdown_warm_shell();
            warm_shell::reset_for_test();
        });
    }

    #[test]
    fn wsl_bash_stub_and_verbatim_prefix_helpers() {
        assert!(is_wsl_bash_stub(Path::new(r"C:\Windows\System32\bash.exe")));
        assert!(is_wsl_bash_stub(Path::new(r"c:\windows\system32\BASH.EXE")));
        assert!(is_wsl_bash_stub(Path::new(r"C:\Users\u\AppData\Local\Microsoft\WindowsApps\bash.exe")));
        assert!(!is_wsl_bash_stub(Path::new(r"C:\Program Files\Git\bin\bash.exe")));
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\G:\mcx-rust-oss")),
            PathBuf::from(r"G:\mcx-rust-oss")
        );
    }

    #[cfg(windows)]
    #[test]
    fn powershell_exit_codes_trust_lastexitcode() {
        let _warm_ro = WARM_SHELL_TEST_LOCK.read().unwrap_or_else(|e| e.into_inner());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let p = HostPlatform;
            let cwd = std::env::temp_dir();
            let cases = [
                (r#"cmd /c "echo ERR 1>&2" 2>&1 | Select-Object -Last 1"#, 0),
                (r#"cmd /c "exit 7""#, 7),
                ("Write-Error boom", 1),
                ("Get-ChildItem . | Select-Object -First 1", 0),
            ];
            for (cmd_str, expected) in cases {
                let mut child = p
                    .spawn_shell_command_with(ShellKind::PowerShell, cmd_str, &cwd)
                    .unwrap();
                let status = child.wait().await.unwrap();
                assert_eq!(status.code(), Some(expected), "cmd={}", cmd_str);
            }
        });
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn bash_runs_when_available() {
        if bash_path().is_none() {
            return;
        }
        let p = HostPlatform;
        let cwd = std::env::temp_dir();
        let child = p
            .spawn_shell_command_with(
                ShellKind::Bash,
                "printf 'héllo\\n'; cat <<'EOF'\nheredoc-中文\nEOF\nexit 3",
                &cwd,
            )
            .unwrap();
        let out = child.wait_with_output().await.unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(3));
        assert!(stdout.contains("héllo"), "stdout={:?}", stdout);
        assert!(stdout.contains("heredoc-中文"), "stdout={:?}", stdout);
    }
}
