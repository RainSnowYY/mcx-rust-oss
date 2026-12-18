//! Terminal UI layer for MCX RUST: alt-screen viewport, diff renderer, character-screen
//! replay, Markdown, theme, composer and the shared choice picker. Visual parity with
//! the Node `ui.mjs`.
//!
//! Hard constraint C4: ZERO `#[cfg(windows)]` here — all platform code lives in `mcx-win`.

pub mod approval;
pub mod cancel;
pub mod choice;
pub mod composer;
pub mod inputbus;
pub mod markdown;
pub mod replay;
pub mod screen;
pub mod sink;
pub mod splash;
pub mod theme;
pub mod viewport;
pub mod width;

pub use cancel::CancelGuard;
pub use choice::Choice;
pub use composer::{
    read_line, refresh_bottom, render_user_message, render_user_message_with_prefix, BottomInfo,
    History, LineOutcome, COMMANDS,
};
pub use inputbus::{drain, lease, start_pump, take_ctrl_c, InputEvent, Lease, RecvResult};
pub use markdown::MarkdownStream;
pub use replay::replay;
pub use screen::Screen;
pub use sink::{StreamPump, TuiSink};
pub use viewport::{SharedSink, Viewport, BOTTOM_ROWS};
pub use width::{display_width, strip_ansi, strip_unsafe_ansi, truncate_display, wrap_line};

use crossterm::terminal;

/// Enter raw mode (no line buffering / no terminal echo) + enable Kitty keyboard protocol
/// disambiguate mode so Windows Terminal reports Shift+Enter distinctly from plain Enter.
pub fn enter_raw_mode() -> bool {
    let ok = terminal::enable_raw_mode().is_ok();
    if ok {
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = out.write_all(b"\x1b[>1u\x1b[?1004h");
        let _ = out.flush();
    }
    ok
}

/// Leave raw mode and pop Kitty keyboard protocol (safe to call twice).
pub fn leave_raw_mode() {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[?1004l\x1b[<u\x1b[<u");
    let _ = out.flush();
    let _ = terminal::disable_raw_mode();
}

/// Lock-free terminal restore safe inside panic hooks (even under `panic = "abort"`).
pub fn restore_terminal() {
    use std::io::Write;
    let mut out = std::io::stdout();
    if theme::is_windows_terminal() {
        let _ = out.write_all(b"\x1b]9;4;0;0\x07");
    }
    let _ = out
        .write_all(b"\x1b[?1004l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[<u\x1b[<u\x1b[?25h\x1b[0m\x1b[?1049l");
    let _ = out.flush();
    mcx_win::set_mouse_capture(false);
    let _ = terminal::disable_raw_mode();
}

/// Set Windows Terminal taskbar/tab progress ring via OSC 9;4 (no-op outside interactive WT).
/// `state`: 0 = hidden, 1 = normal, 2 = error, 3 = indeterminate, 4 = paused (amber/approval).
pub fn set_taskbar_progress(state: u8, pct: u8) {
    if !theme::is_windows_terminal_tty() {
        return;
    }
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]9;4;{};{}\x07", state, pct.min(100));
    let _ = out.flush();
}

/// Acquire a `Mutex` guard even if a previous holder panicked (prevents cascading poison).
#[inline]
pub fn lock_unpoison<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Drain any leftover queued keys through the single `inputbus` (never calls `event::read` directly!).
pub fn drain_input(ms: u64) {
    inputbus::drain(ms);
}

/// Mouse wheel + button-event drag reporting (`?1000h` + `?1002h` + `?1006h` + Win32 `ENABLE_MOUSE_INPUT`).
/// Off means the terminal handles selection natively.
pub fn set_mouse_wheel(on: bool) {
    use std::io::Write;
    let seq = if on {
        "\x1b[?1000h\x1b[?1002h\x1b[?1006h"
    } else {
        "\x1b[?1006l\x1b[?1002l\x1b[?1000l"
    };
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
    mcx_win::set_mouse_capture(on);
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Copy plain UTF-8 text to clipboard via native OS API (`mcx_win::set_clipboard_text`),
/// falling back to OSC 52 (`\x1b]52;c;<base64>\x07`) on non-Windows terminals.
pub fn copy_to_clipboard(text: &str) -> bool {
    if mcx_win::set_clipboard_text(text) {
        return true;
    }
    use std::io::Write;
    let b64 = encode_base64(text.as_bytes());
    let mut out = std::io::stdout();
    let ok = write!(out, "\x1b]52;c;{}\x07", b64).is_ok() && out.flush().is_ok();
    ok
}

/// Current visible terminal size in `(columns, rows)`.
/// Delegates to `mcx_win::visible_size()` first (returns Win32 `srWindow` on Windows, `None` elsewhere).
pub fn terminal_size() -> (usize, usize) {
    if let Some((c, r)) = mcx_win::visible_size() {
        return (c, r);
    }
    match terminal::size() {
        Ok((c, r)) => (c as usize, r as usize),
        Err(_) => (100, 30),
    }
}
