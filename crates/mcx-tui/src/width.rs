//! Display-width helpers shared by the viewport and the markdown/table renderer.
//!
//! Ported from the JS `ui.mjs` (`displayWidth` / `truncateDisplay` / `wrapAnsiLine`).
//! The rules there were bought with bugs — keep them:
//!   - CJK / emoji / wide symbols (`✅`, `⚠`, etc.) count as 2 columns
//!   - Variation selectors (`U+FE0E/F`) and zero-width chars count as 0 columns
//!   - ANSI escapes cost 0 columns
//!   - truncation leaves `…` only when the text actually exceeds `max_width`, never splits a char

use regex::Regex;
use std::sync::OnceLock;
use unicode_width::UnicodeWidthChar;

const RESET: &str = "\x1b[0m";

fn csi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("INVARIANT: static regex"))
}

fn osc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").expect("INVARIANT: static regex"))
}

fn esc_other_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\x1b[PX^_][^\x1b]*(?:\x1b\\|\x07)|\x1b[@-_]").expect("INVARIANT: static regex")
    })
}

/// Remove ANSI escape sequences (CSI + OSC). Does not touch content.
pub fn strip_ansi(s: &str) -> String {
    let a = osc_re().replace_all(s, "");
    csi_re().replace_all(&a, "").into_owned()
}

/// Strip untrusted terminal escape sequences (OSC, CSI, DCS/APC/PM/SOS, stray ESC)
/// before model/tool/user text enters the TUI renderer.
pub fn strip_unsafe_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let a = osc_re().replace_all(s, "");
    let b = csi_re().replace_all(&a, "");
    let c = esc_other_re().replace_all(&b, "");
    c.replace('\x1b', "")
}

/// Terminal column width of a single Unicode scalar, aligned with JS v2.2.2 + Windows Terminal.
pub fn char_width(ch: char) -> usize {
    let cp = ch as u32;
    // Zero-width: variation selectors, ZWJ, ZWSP family, soft hyphen, BOM
    if cp == 0xFE0E
        || cp == 0xFE0F
        || cp == 0x200D
        || (0x200B..=0x200F).contains(&cp)
        || cp == 0x2060
        || cp == 0xFEFF
        || cp == 0x00AD
    {
        return 0;
    }
    // Emoji & dingbats blocks rendered 2 cells wide by Windows Terminal / emoji fonts
    // (counting `✅`/`⚠` as 1 pushes table right borders out of alignment)
    if (0x2600..=0x27BF).contains(&cp)
        || (0x2B00..=0x2BFF).contains(&cp)
        || (0x1F000..=0x1FAFF).contains(&cp)
    {
        return 2;
    }
    ch.width().unwrap_or(0)
}

/// Display width in terminal columns.
pub fn display_width(s: &str) -> usize {
    strip_ansi(s).chars().map(char_width).sum()
}

#[inline]
fn is_stripped_control(ch: char) -> bool {
    let cp = ch as u32;
    cp < 0x20 || cp == 0x7f || (0x80..=0x9f).contains(&cp)
}

/// Length in bytes of an ECMA-48 CSI sequence (`\x1b[` ... final byte `0x40..=0x7E`) at the start of `s`.
pub(crate) fn csi_byte_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.len() < 3 || b[0] != 0x1b || b[1] != b'[' {
        return None;
    }
    let mut i = 2;
    while i < b.len() && (0x30..=0x3f).contains(&b[i]) {
        i += 1;
    }
    while i < b.len() && (0x20..=0x2f).contains(&b[i]) {
        i += 1;
    }
    if i < b.len() && (0x40..=0x7e).contains(&b[i]) {
        Some(i + 1)
    } else {
        None
    }
}

/// Length in bytes of a valid OSC sequence (`\x1b]` ... BEL or ST) at the start of `s`.
/// Rejects embedded CR/LF so malformed OSC payloads can never smuggle line breaks.
pub(crate) fn osc_byte_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.len() < 3 || b[0] != 0x1b || b[1] != b']' {
        return None;
    }
    let mut i = 2;
    while i < b.len() {
        match b[i] {
            0x07 => return Some(i + 1),
            0x1b if i + 1 < b.len() && b[i + 1] == b'\\' => return Some(i + 2),
            b'\n' | b'\r' => return None,
            _ => i += 1,
        }
    }
    None
}

/// Flatten plain text into a single safe terminal line:
/// - Strips untrusted ANSI escape sequences if present
/// - Collapses `\r`, `\n`, `\t`, `\x0b` (VT), `\x0c` (FF) into single ASCII spaces
///   while preserving deliberate repeated spaces for column alignment
/// - Strips all other C0 controls (`< 0x20`), DEL (`0x7f`), and C1 controls (`U+0080..=U+009F`).
pub fn sanitize_single_line(s: &str) -> String {
    let clean: std::borrow::Cow<'_, str> = if s.contains('\x1b') {
        std::borrow::Cow::Owned(strip_unsafe_ansi(s))
    } else {
        std::borrow::Cow::Borrowed(s)
    };
    let mut out = String::with_capacity(clean.len());
    let mut last_was_space = false;
    for ch in clean.chars() {
        match ch {
            '\r' | '\n' | '\t' | '\x0b' | '\x0c' => {
                if !last_was_space {
                    out.push(' ');
                    last_was_space = true;
                }
            }
            c if is_stripped_control(c) => {}
            c => {
                out.push(c);
                last_was_space = c == ' ';
            }
        }
    }
    out
}

fn sanitize_ansi_inner(s: &str, expand_tab_to_4: bool, cr_to_space: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_was_space = false;
    let mut i = 0usize;
    while i < s.len() {
        let rest = &s[i..];
        if rest.as_bytes()[0] == 0x1b {
            if let Some(n) = csi_byte_len(rest) {
                out.push_str(&rest[..n]);
                i += n;
                continue;
            }
            if let Some(n) = osc_byte_len(rest) {
                out.push_str(&rest[..n]);
                i += n;
                continue;
            }
            // Stray ESC or malformed escape: drop the ESC byte itself.
            i += 1;
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        let ch_len = ch.len_utf8();
        match ch {
            '\t' => {
                if expand_tab_to_4 {
                    out.push_str("    ");
                    last_was_space = true;
                } else if !last_was_space {
                    out.push(' ');
                    last_was_space = true;
                }
            }
            '\r' => {
                if cr_to_space && !last_was_space {
                    out.push(' ');
                    last_was_space = true;
                }
            }
            '\n' | '\x0b' | '\x0c' => {
                if !last_was_space {
                    out.push(' ');
                    last_was_space = true;
                }
            }
            c if is_stripped_control(c) => {}
            c => {
                out.push(c);
                last_was_space = c == ' ';
            }
        }
        i += ch_len;
    }
    out
}

/// Sanitize an ANSI-styled string to a guaranteed single line: preserves valid internal CSI
/// and OSC sequences untouched while flattening `\r`/`\n`/`\t`/`\x0b`/`\x0c` and stripping
/// all cursor-perturbing C0/DEL/C1 control characters.
pub fn sanitize_single_line_ansi(s: &str) -> String {
    sanitize_ansi_inner(s, false, true)
}

/// Truncate plain text to `max_width` columns, appending `…` ONLY when truncation actually occurs.
/// Unconditionally guarantees a sanitized single-line result.
pub fn truncate_display(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let plain = sanitize_single_line(&strip_ansi(s));
    if display_width(&plain) <= max_width {
        return plain;
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in plain.chars() {
        let cw = char_width(ch);
        if w + cw > max_width - 1 {
            return format!("{}…", out);
        }
        out.push(ch);
        w += cw;
    }
    out
}

/// Truncate an ANSI-styled single line to `max_width` columns while preserving colours.
/// Unconditionally sanitizes control chars / embedded newlines even when the line fits.
pub fn truncate_ansi_keep(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let clean = sanitize_single_line_ansi(s);
    if display_width(&clean) <= max_width {
        return clean;
    }
    let mut out = String::with_capacity(clean.len());
    let mut w = 0usize;
    let mut saw_ansi = false;
    let mut in_osc8 = false;
    let mut i = 0usize;
    while i < clean.len() {
        let rest = &clean[i..];
        if rest.as_bytes()[0] == 0x1b {
            if let Some(n) = csi_byte_len(rest) {
                out.push_str(&rest[..n]);
                saw_ansi = true;
                i += n;
                continue;
            }
            if let Some(n) = osc_byte_len(rest) {
                let seq = &rest[..n];
                out.push_str(seq);
                if seq == "\x1b]8;;\x07" || seq == "\x1b]8;;\x1b\\" {
                    in_osc8 = false;
                } else if seq.starts_with("\x1b]8;") {
                    in_osc8 = true;
                }
                i += n;
                continue;
            }
            i += 1;
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        let cw = char_width(ch);
        if w + cw > max_width {
            break;
        }
        out.push(ch);
        w += cw;
        i += ch.len_utf8();
    }
    if in_osc8 {
        out.push_str("\x1b]8;;\x07");
    }
    if saw_ansi {
        out.push_str(RESET);
    }
    out
}

/// Wrap one logical line into physical rows of at most `max_w` columns,
/// re-applying the active SGR sequence on every continuation row.
/// Expands tabs to 4 spaces and strips stray `\r` / non-ESC C0 / C1 controls so
/// `display_width` always matches physical terminal columns.
pub fn wrap_line(line: &str, max_w: usize) -> Vec<String> {
    let clean = sanitize_ansi_inner(line, true, false);
    if max_w <= 4 || display_width(&clean) <= max_w {
        return vec![clean];
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    let mut active_sgr = String::new();

    let mut i = 0usize;
    while i < clean.len() {
        let rest = &clean[i..];
        if rest.as_bytes()[0] == 0x1b {
            if let Some(n) = csi_byte_len(rest) {
                let m = &rest[..n];
                cur.push_str(m);
                if m.ends_with('m') {
                    if m == "\x1b[0m" || m == "\x1b[m" {
                        active_sgr.clear();
                    } else {
                        active_sgr.push_str(m);
                    }
                }
                i += n;
                continue;
            }
            if let Some(n) = osc_byte_len(rest) {
                cur.push_str(&rest[..n]);
                i += n;
                continue;
            }
            i += 1;
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        let cw = char_width(ch);
        if cur_w + cw > max_w && cur_w > 0 {
            if active_sgr.is_empty() {
                out.push(std::mem::take(&mut cur));
            } else {
                let mut done = std::mem::take(&mut cur);
                done.push_str(RESET);
                out.push(done);
                cur.push_str(&active_sgr);
            }
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += cw;
        i += ch.len_utf8();
    }
    out.push(cur);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_and_emoji_widths() {
        assert_eq!(display_width("中文"), 4);
        assert_eq!(display_width("ab"), 2);
        assert_eq!(display_width("a中b"), 4);
        assert_eq!(display_width("✅"), 2);
        assert_eq!(display_width("⚠\u{fe0f}"), 2);
    }

    #[test]
    fn ansi_costs_nothing() {
        let s = "\x1b[31m红\x1b[0m";
        assert_eq!(display_width(s), 2);
        assert_eq!(strip_ansi(s), "红");
    }

    #[test]
    fn truncate_keeps_exact_fit_and_clips_overflow() {
        assert_eq!(truncate_display("hello", 5), "hello");
        let t = truncate_display("一二三四五六", 5);
        assert!(t.ends_with('…'));
        assert!(display_width(&t) <= 5, "{:?} w={}", t, display_width(&t));
    }

    #[test]
    fn truncate_ansi_preserves_colors() {
        let s = "\x1b[36mhello world\x1b[0m";
        let clipped = truncate_ansi_keep(s, 5);
        assert!(clipped.starts_with("\x1b[36m"));
        assert!(clipped.ends_with("\x1b[0m"));
        assert_eq!(strip_ansi(&clipped), "hello");
    }

    #[test]
    fn wrap_never_exceeds_width() {
        let line = "中文".repeat(30);
        let rows = wrap_line(&line, 20);
        assert!(rows.len() > 1);
        for r in &rows {
            assert!(display_width(r) <= 20, "{:?} = {}", r, display_width(r));
        }
    }

    #[test]
    fn wrap_reapplies_colour_on_continuation_rows() {
        let line = format!("\x1b[31m{}\x1b[0m", "中".repeat(20));
        let rows = wrap_line(&line, 10);
        assert!(rows.len() > 1);
        assert!(rows[1].starts_with("\x1b[31m"), "continuation keeps colour");
        for r in &rows {
            assert!(display_width(r) <= 10);
        }
    }

    #[test]
    fn strip_unsafe_ansi_removes_csi_osc_and_stray_esc() {
        let dirty = "hello \x1b[2J\x1b[31mworld\x1b[0m \x1b]52;c;YWJj\x07\x1b]8;;https://evil\x1b\\click\x1b]8;;\x1b\\!";
        assert_eq!(strip_unsafe_ansi(dirty), "hello world click!");
    }

    #[test]
    fn truncate_sanitizes_controls_even_when_fitting_within_max_width() {
        let dirty_plain = "cmd\nline2\r\t\x08\x0b\x0c\x07\x7f\u{0085}end";
        let out_plain = truncate_display(dirty_plain, 80);
        assert!(
            !out_plain.chars().any(|c| matches!(
                c,
                '\n' | '\r' | '\t' | '\x08' | '\x0b' | '\x0c' | '\x07' | '\x7f' | '\u{0085}'
            )),
            "plain truncate leaked control char: {out_plain:?}"
        );
        assert_eq!(out_plain, "cmd line2 end");

        let dirty_ansi = "\x1b[36mrun\nfoo\r\t\x08\x0b\x0c\x07bar\x1b[0m";
        let out_ansi = truncate_ansi_keep(dirty_ansi, 80);
        assert!(out_ansi.starts_with("\x1b[36m"));
        assert!(out_ansi.ends_with("\x1b[0m"));
        assert_eq!(strip_ansi(&out_ansi), "run foo bar");

        // Preserves valid OSC 8 hyperlinks while stripping stray BEL outside OSC
        let with_osc = "\x1b]8;;file:///a\x07a.rs\x1b]8;;\x07\x07\nok";
        let clean_osc = sanitize_single_line_ansi(with_osc);
        assert!(clean_osc.contains("\x1b]8;;file:///a\x07a.rs\x1b]8;;\x07"));
        assert_eq!(strip_ansi(&clean_osc), "a.rs ok");
    }

    #[test]
    fn wrap_line_expands_tabs_and_strips_control_chars_accurately() {
        let rows = wrap_line("a\tb\r\x08c", 80);
        assert_eq!(rows, vec!["a    bc"]);
        assert_eq!(display_width(&rows[0]), 7);

        let long_tabs = "\t\t\tabcdef";
        let wrapped = wrap_line(long_tabs, 10);
        assert!(wrapped.len() >= 2);
        for r in &wrapped {
            assert!(display_width(r) <= 10, "{r:?} w={}", display_width(r));
            assert!(!r.contains('\t'));
        }
    }
}
