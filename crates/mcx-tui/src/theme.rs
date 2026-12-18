//! Exact colour palette + string helpers copied from the JS `ui.mjs`.
//!
//! Every value here is the same RGB triplet the Node version uses, so the two programs
//! look identical. Don't "improve" a colour: the point is parity.

pub const RESET: &str = "\x1b[0m";
pub const BOLD: &str = "\x1b[1m";
pub const DIM: &str = "\x1b[2m";

macro_rules! ansi_fg {
    ($name:ident, $r:expr, $g:expr, $b:expr) => {
        pub fn $name() -> &'static str {
            // 24-bit foreground: \x1b[38;2;R;G;Bm
            match ($r, $g, $b) {
                (92, 200, 255) => "\x1b[38;2;92;200;255m",
                (155, 227, 255) => "\x1b[38;2;155;227;255m",
                (255, 90, 110) => "\x1b[38;2;255;90;110m",
                (124, 147, 168) => "\x1b[38;2;124;147;168m",
                (220, 232, 242) => "\x1b[38;2;220;232;242m",
                (61, 214, 140) => "\x1b[38;2;61;214;140m",
                (169, 193, 217) => "\x1b[38;2;169;193;217m",
                _ => "\x1b[39m",
            }
        }
    };
}

ansi_fg!(accent_impl, 92, 200, 255);
ansi_fg!(model_yellow_impl, 155, 227, 255);
ansi_fg!(path_green_impl, 155, 227, 255);
ansi_fg!(yolo_magenta_impl, 255, 90, 110);
ansi_fg!(muted_impl, 124, 147, 168);
ansi_fg!(soft_white_impl, 220, 232, 242);
ansi_fg!(red_impl, 255, 90, 110);
ansi_fg!(green_impl, 61, 214, 140);
ansi_fg!(light_blue_impl, 169, 193, 217);

/// #5CC8FF Cold Steel Blue v2 primary accent / prompt / model highlight
pub fn accent() -> &'static str {
    accent_impl()
}
/// #7C93A8 readable muted steel gray (labels & meta)
pub fn muted() -> &'static str {
    muted_impl()
}
/// #DCE8F2 primary text (Cold Steel Blue v2 body & title)
pub fn soft_white() -> &'static str {
    if supports_truecolor() {
        "\x1b[38;2;220;232;242m"
    } else {
        "\x1b[38;5;255m"
    }
}
/// #9BE3FF value / model / link highlight
pub fn model_yellow() -> &'static str {
    model_yellow_impl()
}
/// #9BE3FF workspace path value
pub fn path_green() -> &'static str {
    path_green_impl()
}
/// #FF5A6E hot / YOLO status accent
pub fn yolo_magenta() -> &'static str {
    yolo_magenta_impl()
}
pub fn red() -> &'static str {
    red_impl()
}
pub fn green() -> &'static str {
    green_impl()
}
/// #A9C1D9 secondary steel (rules path / chat mode / H3)
pub fn light_blue() -> &'static str {
    light_blue_impl()
}

// ── 「冷钢蓝 Cold Steel Blue v2」 semantic Markdown & UI palette ─────────────
// Every helper emits 24-bit TrueColor when the terminal supports it and falls
// back to a nearest xterm-256 index otherwise (no heavyweight colour crates).
macro_rules! frost_fg {
    ($name:ident, $true24:literal, $fallback256:literal) => {
        pub fn $name() -> &'static str {
            if supports_truecolor() {
                $true24
            } else {
                $fallback256
            }
        }
    };
}

frost_fg!(sep, "\x1b[38;2;58;81;104m", "\x1b[38;5;240m"); // #3A5168
frost_fg!(hint, "\x1b[38;2;84;107;130m", "\x1b[38;5;243m"); // #546B82
frost_fg!(h1, "\x1b[38;2;181;236;255m", "\x1b[38;5;153m"); // #B5ECFF HIGH
frost_fg!(h2, "\x1b[38;2;92;200;255m", "\x1b[38;5;75m"); // #5CC8FF PRIMARY
frost_fg!(h3, "\x1b[38;2;169;193;217m", "\x1b[38;5;152m"); // #A9C1D9 SECONDARY
frost_fg!(bold_white, "\x1b[38;2;255;255;255m", "\x1b[38;5;231m"); // #FFFFFF BOLD
frost_fg!(italic_blue, "\x1b[38;2;124;147;168m", "\x1b[38;5;103m"); // #7C93A8 MUTED
frost_fg!(list_num, "\x1b[38;2;92;200;255m", "\x1b[38;5;75m"); // #5CC8FF PRIMARY
frost_fg!(check_ok, "\x1b[38;2;61;214;140m", "\x1b[38;5;78m"); // #3DD68C SUCCESS
frost_fg!(strike_gray, "\x1b[38;2;84;107;130m", "\x1b[38;5;243m"); // #546B82 DIM
frost_fg!(quote_bar, "\x1b[38;2;92;200;255m", "\x1b[38;5;75m"); // #5CC8FF PRIMARY
frost_fg!(quote_text, "\x1b[38;2;124;147;168m", "\x1b[38;5;103m"); // #7C93A8 MUTED
frost_fg!(inline_teal, "\x1b[38;2;155;227;255m", "\x1b[38;5;117m"); // #9BE3FF INLINE_FG
frost_fg!(code_kw, "\x1b[38;2;127;216;255m", "\x1b[38;5;117m"); // #7FD8FF KEYWORD
frost_fg!(code_fn, "\x1b[38;2;168;232;255m", "\x1b[38;5;153m"); // #A8E8FF FUNCTION
frost_fg!(code_str, "\x1b[38;2;126;224;184m", "\x1b[38;5;79m"); // #7EE0B8 STRING
frost_fg!(code_num, "\x1b[38;2;255;184;107m", "\x1b[38;5;215m"); // #FFB86B NUMBER
frost_fg!(md_muted, "\x1b[38;2;95;122;145m", "\x1b[38;5;244m"); // #5F7A91 COMMENT
frost_fg!(hairline, "\x1b[38;2;51;84;111m", "\x1b[38;5;239m"); // #33546F BORDER_STRONG

/// #111A26 Cold Steel Blue v2 surface / user-message card background
pub fn user_msg_bg() -> &'static str {
    "\x1b[48;2;17;26;38m"
}
/// #182230 Cold Steel Blue v2 full-width input bar background
pub fn bar_bg() -> &'static str {
    "\x1b[48;2;24;34;48m"
}
/// #112D24 diff added-line background
pub fn add_bg() -> &'static str {
    "\x1b[48;2;17;45;36m"
}
/// #3A1923 diff removed-line background
pub fn del_bg() -> &'static str {
    "\x1b[48;2;58;25;35m"
}
/// #263852 subtle blue selection fill
pub fn accent_bg() -> &'static str {
    "\x1b[48;2;38;56;82m"
}

/// `~`-collapsed directory, same rule as `formatDirectory` in ui.mjs.
pub fn format_directory(cwd: &str) -> String {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if !home.is_empty() {
        let lower_cwd = cwd.to_lowercase();
        let lower_home = home.to_lowercase();
        if lower_cwd.starts_with(&lower_home) {
            let rel = cwd[home.len()..].trim_start_matches(['\\', '/']);
            return if rel.is_empty() {
                "~".to_string()
            } else {
                format!("~\\{}", rel.replace('/', "\\"))
            };
        }
    }
    cwd.to_string()
}

/// `1234` -> `~1.2k tok`
pub fn format_tokens(tokens: u64) -> String {
    format!("~{:.1}k tok", tokens as f64 / 1000.0)
}

/// True when running inside Windows Terminal (`WT_SESSION` set).
pub fn is_windows_terminal() -> bool {
    std::env::var_os("WT_SESSION").is_some()
}

/// True when the terminal supports 24-bit TrueColor.
/// Modern Windows (WT / Win10+ conhost) and Unix terminals support RGB SGR natively even when
/// launched directly via shortcut without `WT_SESSION` or `COLORTERM`; only disable on `NO_COLOR` / `TERM=dumb`.
pub fn supports_truecolor() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if let Ok(term) = std::env::var("TERM") {
        if term.eq_ignore_ascii_case("dumb") {
            return false;
        }
    }
    true
}

/// Subtle 24-bit TrueColor horizontal gradient across characters (cleanly falls back on legacy conhost).
pub fn gradient_text(text: &str, start: (u8, u8, u8), end: (u8, u8, u8)) -> String {
    gradient_text_styled(text, start, end, false)
}

/// Same as `gradient_text`, optionally bolding uppercase ASCII letters (e.g. MCXR acrostic).
pub fn gradient_text_styled(
    text: &str,
    start: (u8, u8, u8),
    end: (u8, u8, u8),
    bold_caps: bool,
) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if !supports_truecolor() {
        return format!("{}{}{}", accent(), text, RESET);
    }
    let denom = (chars.len().saturating_sub(1)).max(1) as f32;
    let mut out = String::with_capacity(text.len() * 20);
    for (idx, ch) in chars.into_iter().enumerate() {
        let t = idx as f32 / denom;
        let r = (start.0 as f32 + (end.0 as f32 - start.0 as f32) * t).round() as u8;
        let g = (start.1 as f32 + (end.1 as f32 - start.1 as f32) * t).round() as u8;
        let b = (start.2 as f32 + (end.2 as f32 - start.2 as f32) * t).round() as u8;
        if bold_caps && ch.is_ascii_uppercase() {
            out.push_str(&format!(
                "{}\x1b[38;2;{};{};{}m{}{}",
                BOLD, r, g, b, ch, RESET
            ));
        } else {
            out.push_str(&format!("\x1b[38;2;{};{};{}m{}", r, g, b, ch));
        }
    }
    out.push_str(RESET);
    out
}

/// 3-stop 24-bit TrueColor horizontal gradient (prevents muddy gray midpoints between red/blue).
pub fn gradient_text_3(
    text: &str,
    c0: (u8, u8, u8),
    c1: (u8, u8, u8),
    c2: (u8, u8, u8),
    bold_caps: bool,
) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if !supports_truecolor() {
        return format!("{}{}{}", accent(), text, RESET);
    }
    let denom = (chars.len().saturating_sub(1)).max(1) as f32;
    let mut out = String::with_capacity(text.len() * 20);
    for (idx, ch) in chars.into_iter().enumerate() {
        let t = idx as f32 / denom;
        let (a, b, lt) = if t <= 0.5 {
            (c0, c1, t * 2.0)
        } else {
            (c1, c2, (t - 0.5) * 2.0)
        };
        let r = (a.0 as f32 + (b.0 as f32 - a.0 as f32) * lt).round() as u8;
        let g = (a.1 as f32 + (b.1 as f32 - a.1 as f32) * lt).round() as u8;
        let bl = (a.2 as f32 + (b.2 as f32 - a.2 as f32) * lt).round() as u8;
        if bold_caps && ch.is_ascii_uppercase() {
            out.push_str(&format!(
                "{}\x1b[38;2;{};{};{}m{}{}",
                BOLD, r, g, bl, ch, RESET
            ));
        } else {
            out.push_str(&format!("\x1b[38;2;{};{};{}m{}", r, g, bl, ch));
        }
    }
    out.push_str(RESET);
    out
}

/// Restrained ice-blue / silver-white 24-bit sweep for `Working` / `Running` status text.
pub fn shimmer_text(text: &str, step: usize) -> String {
    if !supports_truecolor() || text.is_empty() {
        return format!("{}{}{}", soft_white(), text, RESET);
    }
    let chars: Vec<char> = text.chars().collect();
    let span = chars.len() + 6;
    let center = (step % span) as f32 - 3.0;
    let mut out = String::with_capacity(text.len() * 20);
    for (i, ch) in chars.into_iter().enumerate() {
        let dist = (i as f32 - center).abs();
        let glow = (1.0 - (dist / 3.2)).clamp(0.0, 1.0);
        // Base ice-blue (125, 196, 228) -> highlight silver-white (236, 240, 248)
        let r = (125.0 + (236.0 - 125.0) * glow).round() as u8;
        let g = (196.0 + (240.0 - 196.0) * glow).round() as u8;
        let b = (228.0 + (248.0 - 228.0) * glow).round() as u8;
        out.push_str(&format!("\x1b[38;2;{};{};{}m{}", r, g, b, ch));
    }
    out.push_str(RESET);
    out
}

/// True when stdout is an interactive TTY inside Windows Terminal (`WT_SESSION` set).
pub fn is_windows_terminal_tty() -> bool {
    use std::io::IsTerminal;
    is_windows_terminal() && std::io::stdout().is_terminal()
}

/// Wrap `display` in an OSC 8 clickable `file:///` hyperlink when inside an interactive Windows Terminal.
pub fn osc8_file_link(display: &str, abs_path: &std::path::Path) -> String {
    if !is_windows_terminal_tty() {
        return display.to_string();
    }
    let norm = abs_path.to_string_lossy().replace('\\', "/");
    let trimmed = norm.strip_prefix("//?/").unwrap_or(&norm);
    let url = if trimmed.starts_with('/') {
        format!("file://{}", trimmed)
    } else {
        format!("file:///{}", trimmed)
    };
    let encoded = url.replace(' ', "%20");
    format!("\x1b]8;;{}\x07{}\x1b]8;;\x07", encoded, display)
}

/// Wrap a URL in an OSC 8 clickable hyperlink when inside an interactive Windows Terminal.
pub fn osc8_url_link(url: &str) -> String {
    osc8_link(url, url)
}

/// Wrap arbitrary display `label` in an OSC 8 clickable hyperlink to `url`
/// when inside an interactive Windows Terminal.
pub fn osc8_link(label: &str, url: &str) -> String {
    if !is_windows_terminal_tty() {
        return label.to_string();
    }
    let clean = url.replace(['\x07', '\x1b', '\r', '\n', ' '], "");
    format!("\x1b]8;;{}\x07{}\x1b]8;;\x07", clean, label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_collapses_home() {
        let home = std::env::var("USERPROFILE").unwrap_or_default();
        if home.is_empty() {
            return;
        }
        let d = format_directory(&format!("{}\\CodexMini", home));
        assert_eq!(d, "~\\CodexMini");
        assert_eq!(format_directory(&home), "~");
    }

    #[test]
    fn palette_matches_cold_steel_blue_v2_theme() {
        assert_eq!(accent(), "\x1b[38;2;92;200;255m");
        assert_eq!(model_yellow(), "\x1b[38;2;155;227;255m");
        assert_eq!(path_green(), "\x1b[38;2;155;227;255m");
        assert_eq!(yolo_magenta(), "\x1b[38;2;255;90;110m");
        assert_eq!(muted(), "\x1b[38;2;124;147;168m");
        assert_eq!(bar_bg(), "\x1b[48;2;24;34;48m");
    }
}
