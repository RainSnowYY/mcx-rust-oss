//! Empty-screen `MX` ①→②→③ splash animation using the exact `200×200` vector geometry
//! from `docs/mcx_splash_preview.html`, with dual-track Unicode half-block (`▀▄█`) + Sixel support.
//!
//! Lifecycle:
//! - Only shown when session has 0 messages (never on `--resume` or non-TTY pipe mode).
//! - Any keypress immediately skips animation (without swallowing the key!).
//! - Dismisses cleanly in 1 frame on first submitted message or `/resume` (never enters transcript).

use crate::cancel::stash_pending;
use crate::inputbus::{lease, InputEvent, RecvResult};
use crate::theme::{accent, supports_truecolor, BOLD, RESET};
use crate::viewport::Viewport;
use crate::width::display_width;
use crossterm::event::KeyEventKind;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Exact `X` polygon vertices in 200×200 virtual space (from `docs/mcx_splash_preview.html`).
const X_POLY: [(f32, f32); 12] = [
    (57.0, 10.0),
    (100.0, 24.0),
    (138.0, 76.0),
    (158.0, 48.0),
    (192.0, 48.0),
    (153.0, 99.0),
    (190.0, 148.0),
    (151.0, 148.0),
    (132.0, 121.0),
    (94.0, 176.0),
    (53.0, 190.0),
    (121.0, 99.0),
];

/// Exact `M` polygon vertices in 200×200 virtual space (from `docs/mcx_splash_preview.html`).
const M_POLY: [(f32, f32); 11] = [
    (10.0, 48.0),
    (33.0, 48.0),
    (60.0, 86.0),
    (85.0, 57.0),
    (115.0, 99.0),
    (85.0, 140.0),
    (85.0, 101.0),
    (60.0, 132.0),
    (38.0, 101.0),
    (38.0, 144.0),
    (10.0, 144.0),
];

/// Phase ① dual slash blades: `\` `(57,10)→(151,148)` and `/` `(158,48)→(53,190)`.
const SLASH_1: ((f32, f32), (f32, f32)) = ((57.0, 10.0), (151.0, 148.0));
const SLASH_2: ((f32, f32), (f32, f32)) = ((158.0, 48.0), (53.0, 190.0));

/// Phase ③ `M` right-to-left-to-down stroke path.
const M_TRACE: [(f32, f32); 6] = [
    (100.0, 122.0),
    (106.0, 99.0),
    (84.0, 70.0),
    (60.0, 106.0),
    (24.0, 62.0),
    (24.0, 146.0),
];

fn ease_out_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    1.0 - (1.0 - c).powi(3)
}

fn point_in_poly(px: f32, py: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = poly.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let crosses = (yi > py) != (yj > py);
        if crosses {
            let x_int = (xj - xi) * (py - yi) / (yj - yi) + xi;
            if px < x_int {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-6 {
        return ((px - ax).powi(2) + (py - ay).powi(2)).sqrt();
    }
    let t = (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0);
    let cx = ax + dx * t;
    let cy = ay + dy * t;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// Rasterize the MX logo at animation progress `0.0..=1.0` into `w * h` pixels:
/// `0 = empty`, `1 = primary solid`, `2 = luminous leading edge / cutting tip`.
pub fn rasterize_mx(w: usize, h: usize, progress: f32) -> Vec<u8> {
    let mut buf = vec![0u8; w * h];
    let p = progress.clamp(0.0, 1.0);
    let t1 = ease_out_cubic(p / 0.36);
    let t2 = ease_out_cubic((p - 0.28) / 0.38);
    let t3 = ease_out_cubic((p - 0.58) / 0.42);

    // Precompute Phase ① current blade endpoints
    let b1 = (
        SLASH_1.0 .0 + (SLASH_1.1 .0 - SLASH_1.0 .0) * t1,
        SLASH_1.0 .1 + (SLASH_1.1 .1 - SLASH_1.0 .1) * t1,
    );
    let b2 = (
        SLASH_2.0 .0 + (SLASH_2.1 .0 - SLASH_2.0 .0) * t1,
        SLASH_2.0 .1 + (SLASH_2.1 .1 - SLASH_2.0 .1) * t1,
    );
    let blade_visible = t1 > 0.0 && t2 < 0.92;

    // Precompute Phase ② X wipe X-coordinate
    let wipe_x = 52.0 + (196.0 - 52.0) * t2;

    // Precompute Phase ③ active M trace segments
    let mut m_segs: Vec<((f32, f32), (f32, f32))> = Vec::new();
    let mut m_tip = M_TRACE[0];
    if t3 > 0.0 && t3 < 0.98 {
        let mut total_len = 0.0f32;
        let mut seg_lens = [0.0f32; 5];
        for i in 0..5 {
            let dx = M_TRACE[i + 1].0 - M_TRACE[i].0;
            let dy = M_TRACE[i + 1].1 - M_TRACE[i].1;
            seg_lens[i] = (dx * dx + dy * dy).sqrt();
            total_len += seg_lens[i];
        }
        let mut rem = total_len * t3;
        for i in 0..5 {
            if rem >= seg_lens[i] {
                m_segs.push((M_TRACE[i], M_TRACE[i + 1]));
                m_tip = M_TRACE[i + 1];
                rem -= seg_lens[i];
            } else if rem > 0.0 {
                let f = rem / seg_lens[i];
                let ex = M_TRACE[i].0 + (M_TRACE[i + 1].0 - M_TRACE[i].0) * f;
                let ey = M_TRACE[i].1 + (M_TRACE[i + 1].1 - M_TRACE[i].1) * f;
                m_segs.push((M_TRACE[i], (ex, ey)));
                m_tip = (ex, ey);
                break;
            }
        }
    }

    let scale = (w as f32 / 210.0).min(h as f32 / 205.0);
    let ox = (w as f32 - 202.0 * scale) * 0.5;
    let oy = (h as f32 - 200.0 * scale) * 0.5;

    for py in 0..h {
        let vy = (py as f32 + 0.5 - oy) / scale;
        for px in 0..w {
            let vx = (px as f32 + 0.5 - ox) / scale;
            let mut pix = 0u8;

            // Phase ②: X solid polygon swept left -> right
            if t2 > 0.0 && vx <= wipe_x && point_in_poly(vx, vy, &X_POLY) {
                pix = if t2 < 0.98 && (wipe_x - vx) < 10.0 {
                    2
                } else {
                    1
                };
            }

            // Phase ①: Dual cutting blades
            if blade_visible {
                let d1 = dist_to_segment(vx, vy, SLASH_1.0 .0, SLASH_1.0 .1, b1.0, b1.1);
                let d2 = dist_to_segment(vx, vy, SLASH_2.0 .0, SLASH_2.0 .1, b2.0, b2.1);
                if d1 <= 3.6 || d2 <= 3.6 {
                    let tip_d1 = ((vx - b1.0).powi(2) + (vy - b1.1).powi(2)).sqrt();
                    let tip_d2 = ((vx - b2.0).powi(2) + (vy - b2.1).powi(2)).sqrt();
                    if t1 < 0.96 && (tip_d1 <= 5.5 || tip_d2 <= 5.5) {
                        pix = 2;
                    } else if pix == 0 {
                        pix = 1;
                    }
                }
            }

            // Phase ③: M reverse stroke clipped to M_POLY
            if t3 > 0.0 && point_in_poly(vx, vy, &M_POLY) {
                if t3 >= 0.98 {
                    pix = 1;
                } else {
                    let hit = m_segs
                        .iter()
                        .any(|&(a, b)| dist_to_segment(vx, vy, a.0, a.1, b.0, b.1) <= 28.0);
                    if hit {
                        let tip_d = ((vx - m_tip.0).powi(2) + (vy - m_tip.1).powi(2)).sqrt();
                        pix = if tip_d <= 8.0 { 2 } else { 1 };
                    }
                }
            }

            buf[py * w + px] = pix;
        }
    }

    buf
}

/// Cold Steel Blue v2 primary stop (`#61A6F5`) used for the splash MX logo.
const MX_ICE_BLUE: (u8, u8, u8) = (97, 166, 245);

/// Render the MX splash frame as Unicode half-block rows (`▀ ▄ █` + solid ice-blue TrueColor).
pub fn render_halfblock_rows(px_w: usize, px_h: usize, progress: f32) -> Vec<String> {
    let h_even = px_h + (px_h % 2);
    let pixels = rasterize_mx(px_w, h_even, progress);
    let tc = supports_truecolor();
    let mut rows = Vec::with_capacity(h_even / 2);

    for row in 0..(h_even / 2) {
        let y_top = row * 2;
        let y_bot = y_top + 1;
        let mut line = String::with_capacity(px_w * 8);
        let mut last_color: Option<(u8, u8, u8)> = None;

        for x in 0..px_w {
            let top = pixels[y_top * px_w + x];
            let bot = pixels[y_bot * px_w + x];
            let glyph = match (top > 0, bot > 0) {
                (false, false) => ' ',
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
            };
            if glyph == ' ' {
                if last_color.is_some() {
                    line.push_str(RESET);
                    last_color = None;
                }
                line.push(' ');
                continue;
            }
            let bright = top == 2 || bot == 2;
            let rgb = if bright { (198, 224, 255) } else { MX_ICE_BLUE };
            if tc {
                if last_color != Some(rgb) {
                    line.push_str(&format!("\x1b[38;2;{};{};{}m", rgb.0, rgb.1, rgb.2));
                    last_color = Some(rgb);
                }
            } else if last_color.is_none() {
                line.push_str(accent());
                last_color = Some((0, 0, 0));
            }
            line.push(glyph);
        }
        if last_color.is_some() {
            line.push_str(RESET);
        }
        rows.push(line);
    }

    rows
}

/// Encode the MX splash frame as a compact RLE Sixel sequence (`\x1bPq...\x1b\\`, ~1–3 KB).
pub fn encode_sixel(px_w: usize, px_h: usize, progress: f32) -> String {
    let pixels = rasterize_mx(px_w, px_h, progress);
    let mut out = String::with_capacity(2048);
    // DCS Sixel header + 2 palette registers: #1 ice-blue (#7DC4E4), #2 highlight (#C6E0FF)
    out.push_str("\x1bPq#1;2;49;77;89#2;2;78;88;100");

    let bands = px_h.div_ceil(6);
    for band in 0..bands {
        let y0 = band * 6;
        for color in [1u8, 2u8] {
            let mut has_any = false;
            let mut band_chars = Vec::with_capacity(px_w);
            for x in 0..px_w {
                let mut bits = 0u8;
                for dy in 0..6 {
                    let y = y0 + dy;
                    if y < px_h && pixels[y * px_w + x] == color {
                        bits |= 1 << dy;
                    }
                }
                if bits != 0 {
                    has_any = true;
                }
                band_chars.push((bits + 63) as char);
            }
            if !has_any {
                continue;
            }
            out.push('#');
            out.push(if color == 1 { '1' } else { '2' });
            let mut i = 0;
            while i < band_chars.len() {
                let ch = band_chars[i];
                let mut run = 1usize;
                while i + run < band_chars.len() && band_chars[i + run] == ch {
                    run += 1;
                }
                if run >= 4 {
                    out.push_str(&format!("!{}{}", run, ch));
                } else {
                    for _ in 0..run {
                        out.push(ch);
                    }
                }
                i += run;
            }
            out.push('$'); // carriage return within same 6-row band
        }
        out.push('-'); // next 6-row band
    }
    out.push_str("\x1b\\");
    out
}

/// Compact 4-row dual-blade diagonal slash mini-logo (`15×8` px -> 4 terminal rows × 15 cols).
/// MCXR Cold Steel Blue v2: left blade `#61A6F5` (256: 75), right blade `#2F6BFF` (256: 27).
pub fn render_mini_mx_rows() -> Vec<String> {
    const GRID: [&str; 8] = [
        ".......111..222",
        "......111..222.",
        ".....111..222..",
        "....111..222...",
        "...111..222....",
        "..111..222.....",
        ".111..222......",
        "111..222.......",
    ];
    let tc = supports_truecolor();
    let left_fg = if tc {
        "\x1b[38;2;97;166;245m"
    } else {
        "\x1b[38;5;75m"
    };
    let right_fg = if tc {
        "\x1b[38;2;47;107;255m"
    } else {
        "\x1b[38;5;27m"
    };

    let mut rows = Vec::with_capacity(4);
    for row in 0..4 {
        let top = GRID[row * 2].as_bytes();
        let bot = GRID[row * 2 + 1].as_bytes();
        let mut line = String::with_capacity(128);
        let mut cur: u8 = 0; // 0=none, b'1'=left, b'2'=right

        for x in 0..15 {
            let t = top[x];
            let b = bot[x];
            let owner = if t != b'.' { t } else { b };
            let glyph = match (t != b'.', b != b'.') {
                (false, false) => ' ',
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
            };
            if glyph == ' ' {
                if cur != 0 {
                    line.push_str(RESET);
                    cur = 0;
                }
                line.push(' ');
                continue;
            }
            if cur != owner {
                line.push_str(if owner == b'1' { left_fg } else { right_fg });
                cur = owner;
            }
            line.push(glyph);
        }
        if cur != 0 {
            line.push_str(RESET);
        }
        rows.push(line);
    }
    rows
}

/// Build the clean centered big `MX` logo frame fitting inside `(width, avail_h)` (no dangling text lines).
pub fn build_splash_rows(width: usize, avail_h: usize, progress: f32) -> Vec<String> {
    let mut content: Vec<String> = Vec::new();

    if avail_h >= 16 && width >= 44 {
        content.extend(render_halfblock_rows(42, 30, progress));
    } else if avail_h >= 11 && width >= 30 {
        content.extend(render_halfblock_rows(28, 20, progress));
    } else if avail_h >= 6 && width >= 18 {
        content.extend(render_halfblock_rows(16, 10, progress));
    } else {
        content.push(format!("{}{}M X{}", BOLD, accent(), RESET));
    }

    let mut rows = vec![String::new(); avail_h];
    let n = content.len().min(avail_h);
    let top_pad = avail_h.saturating_sub(n) / 2;

    for (i, line) in content.into_iter().take(n).enumerate() {
        let vis = display_width(&line);
        let left_pad = width.saturating_sub(vis) / 2;
        rows[top_pad + i] = format!("{}{}", " ".repeat(left_pad), line);
    }

    rows
}

/// Play the `MX` ①→②→③ empty-screen splash animation centered below the top-left header.
/// Waits `520ms` (ignoring non-keydown events like startup Enter release / initial Resize) so
/// Windows Terminal finishes opening and painting the alt-screen before frame 1, plays ~1000ms
/// at 40fps so all 3 beats are completely visible from the very beginning, skips instantaneously
/// on any keypress without losing that keystroke, and leaves the static `MX` centered until the
/// user sends their first message or `/resume`.
pub fn play_splash(vp: &Arc<Mutex<Viewport>>) {
    play_splash_with_info(vp, None);
}

/// Same as `play_splash`, but also refreshes the bottom composer box whenever Windows Terminal
/// or conhost resizes during startup settle / animation frames (fixes right-edge clipping on launch).
pub fn play_splash_with_info(
    vp: &Arc<Mutex<Viewport>>,
    info: Option<&Arc<Mutex<crate::BottomInfo>>>,
) {
    const SETTLE_MS: u64 = 520;
    const TOTAL_MS: u64 = 1000;
    const FRAME_MS: u64 = 25;

    let sync_size = |vp: &Arc<Mutex<Viewport>>, explicit: Option<(usize, usize)>| {
        let (c, r) = explicit.unwrap_or_else(crate::terminal_size);
        let resized = {
            let mut v = crate::lock_unpoison(vp);
            if v.width != c || v.height != r {
                v.resize(c, r);
                true
            } else {
                false
            }
        };
        if resized {
            if let Some(i) = info {
                crate::refresh_bottom(vp, i);
            }
        }
    };

    let bus_lease = lease();
    let skip_to_final = |vp: &Arc<Mutex<Viewport>>, ev: InputEvent| {
        stash_pending(vec![ev]);
        sync_size(vp, None);
        let mut v = crate::lock_unpoison(vp);
        let avail_h = v.splash_avail_height();
        v.splash_rows = Some(build_splash_rows(v.width, avail_h, 1.0));
        v.render(true);
    };

    sync_size(vp, None);

    // Wait the full settle window so Windows Terminal window fade-in and alt-screen init finish
    // before Beat ① starts; poll terminal size every 40ms so initial window expand refreshes bottom.
    let settle_deadline = Instant::now() + Duration::from_millis(SETTLE_MS);
    while let Some(rem) = settle_deadline.checked_duration_since(Instant::now()) {
        let slice = rem.min(Duration::from_millis(40));
        if let Some(ref l) = bus_lease {
            match l.recv_timeout(slice) {
                RecvResult::Event(ev) => match &ev {
                    InputEvent::Key(k) if k.kind != KeyEventKind::Release => {
                        skip_to_final(vp, ev);
                        return;
                    }
                    InputEvent::Paste(_) => {
                        skip_to_final(vp, ev);
                        return;
                    }
                    InputEvent::Resize(w, h) => {
                        sync_size(vp, Some((*w, *h)));
                    }
                    _ => {}
                },
                RecvResult::Timeout => {
                    sync_size(vp, None);
                }
                RecvResult::Disconnected => return,
            }
        } else {
            std::thread::sleep(slice);
            sync_size(vp, None);
        }
    }

    sync_size(vp, None);
    let started = Instant::now();
    let mut frame_idx: u64 = 0;

    loop {
        sync_size(vp, None);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let progress = (elapsed_ms as f32 / TOTAL_MS as f32).clamp(0.0, 1.0);
        let done = elapsed_ms >= TOTAL_MS;
        {
            let mut v = crate::lock_unpoison(vp);
            let avail_h = v.splash_avail_height();
            v.splash_rows = Some(build_splash_rows(v.width, avail_h, progress));
            v.render(true);
        }
        if done {
            break;
        }
        frame_idx += 1;
        let next_tick = started + Duration::from_millis(frame_idx * FRAME_MS);
        while let Some(rem) = next_tick.checked_duration_since(Instant::now()) {
            if let Some(ref l) = bus_lease {
                match l.recv_timeout(rem) {
                    RecvResult::Event(ev) => match &ev {
                        InputEvent::Key(k) if k.kind != KeyEventKind::Release => {
                            skip_to_final(vp, ev);
                            return;
                        }
                        InputEvent::Paste(_) => {
                            skip_to_final(vp, ev);
                            return;
                        }
                        InputEvent::Resize(w, h) => {
                            sync_size(vp, Some((*w, *h)));
                        }
                        _ => {}
                    },
                    RecvResult::Timeout => break,
                    RecvResult::Disconnected => return,
                }
            } else {
                std::thread::sleep(rem);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mx_rasterizer_produces_three_beats_and_valid_sixel_and_halfblocks() {
        let f1 = rasterize_mx(42, 30, 0.20);
        let f2 = rasterize_mx(42, 30, 0.50);
        let f3 = rasterize_mx(42, 30, 1.0);
        let c1 = f1.iter().filter(|&&p| p > 0).count();
        let c2 = f2.iter().filter(|&&p| p > 0).count();
        let c3 = f3.iter().filter(|&&p| p > 0).count();
        assert!(c1 > 10, "phase 1 blades should draw pixels, got {c1}");
        assert!(c2 > c1, "phase 2 X sweep should add area: {c1} -> {c2}");
        assert!(c3 > c2, "phase 3 M stroke should add area: {c2} -> {c3}");

        let rows = render_halfblock_rows(42, 30, 1.0);
        assert_eq!(rows.len(), 15);
        assert!(rows
            .iter()
            .any(|r| r.contains('█') || r.contains('▀') || r.contains('▄')));

        let sixel = encode_sixel(42, 30, 1.0);
        assert!(sixel.starts_with("\x1bPq"));
        assert!(sixel.ends_with("\x1b\\"));

        let mini = render_mini_mx_rows();
        assert_eq!(mini.len(), 4, "mini MX logo must fit in 4 rows");
        for row in &mini {
            assert_eq!(display_width(row), 15, "mini MX row must be 15 cols wide");
        }
        let plain_r1 = crate::width::strip_ansi(&mini[1]);
        assert!(
            plain_r1.contains('█') && plain_r1.contains(" "),
            "dual-blade slash row must contain solid blocks and gap: {plain_r1:?}"
        );
    }
}
