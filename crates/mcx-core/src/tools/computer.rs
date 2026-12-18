//! Unified `computer` tool (P0 + P1 + P2) for safe, DPI-aware desktop inspection and control.
//!
//! Hard Constraint C4: ZERO `#[cfg(windows)]` here — all OS calls go through `PlatformHooks`.

use crate::config::ComputerMode;
use crate::tools::fs_tools::load_image_data_url;
use crate::tools::{
    format_p3_error, CaptureMeta, MouseButton, MouseOp, PlatformHooks, ToolContext, ToolResult,
    WindowInfo,
};
use mcx_gw::{ContentPart, ImageUrlPart};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

pub const MAX_COMPUTER_ACTIONS_PER_TURN: usize = 60;
const DEFAULT_MAX_SCREENSHOT_WIDTH: u32 = 1280;
const AFTER_ACTION_WAIT_MS: u64 = 120;
const PASTE_SETTLE_WAIT_MS: u64 = 60;

static SHOT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Built-in process blacklist that NEVER allows keyboard/mouse/focus injection, even in YOLO mode.
pub const BUILTIN_DENY_PROCESSES: &[&str] = &[
    // Host / terminals (always use `shell` tool instead of GUI keystroke injection)
    "windowsterminal.exe",
    "conhost.exe",
    "openconsole.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "mcx.exe",
    // Sensitive system tools
    "taskmgr.exe",
    "regedit.exe",
    "mmc.exe",
    "consent.exe",
    // Password managers
    "1password.exe",
    "keepass.exe",
    "keepassxc.exe",
    "bitwarden.exe",
];

/// Per-turn Computer Use state tracked across tool calls within a single agent turn.
#[derive(Debug, Default)]
pub struct ComputerSession {
    pub actions: usize,
    pub last_capture: Option<CaptureMeta>,
    pub home_dir: Option<PathBuf>,
}

impl ComputerSession {
    pub fn new(home_dir: Option<&Path>) -> Self {
        Self {
            actions: 0,
            last_capture: None,
            home_dir: home_dir.map(Path::to_path_buf),
        }
    }
}

/// JSON schema for the unified `computer` tool (injected ONLY when `computer_mode != Off`).
pub fn computer_tool_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "computer",
            "description": "Inspect and control desktop GUI windows (screenshot, list/focus windows, paste/type/key, click/double_click/scroll/drag). Default coordinates use 0..1000 normalized integers (`coord_mode: \"norm\"`) relative to target `window` (or full virtual screen if omitted). Input actions automatically capture an after-screenshot unless `auto_screenshot: false` (or `after: false`). Example: {\"action\":\"click\",\"window\":\"notepad.exe\",\"x\":500,\"y\":300,\"wait_ms\":300}",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["screenshot", "windows", "focus", "paste", "type", "key", "click", "double_click", "scroll", "drag"],
                        "description": "Desktop action to perform"
                    },
                    "window": {
                        "type": "string",
                        "description": "Target window title substring, process name (e.g. notepad.exe), or \"hwnd:<id>\""
                    },
                    "x": { "type": "integer", "description": "X coordinate (0..1000 in norm mode, or screenshot pixel in px mode)" },
                    "y": { "type": "integer", "description": "Y coordinate (0..1000 in norm mode, or screenshot pixel in px mode)" },
                    "x2": { "type": "integer", "description": "Drag destination X coordinate" },
                    "y2": { "type": "integer", "description": "Drag destination Y coordinate" },
                    "coord_mode": {
                        "type": "string",
                        "enum": ["norm", "px"],
                        "description": "Coordinate mode: \"norm\" (0..1000 default) or \"px\" (last screenshot pixels)"
                    },
                    "button": {
                        "type": "string",
                        "enum": ["left", "right", "middle"],
                        "description": "Mouse button (default: left)"
                    },
                    "count": { "type": "integer", "description": "Click count: 1 or 2 (default: 1)" },
                    "delta": { "type": "integer", "description": "Scroll wheel notches (positive=up, negative=down)" },
                    "keys": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Key chord, e.g. [\"ctrl\", \"s\"], [\"alt\", \"tab\"], [\"enter\"]"
                    },
                    "text": { "type": "string", "description": "Text payload for paste or type" },
                    "wait_ms": {
                        "type": "integer",
                        "description": "Optional settle wait after action in ms (0..3000, default: 120)"
                    },
                    "auto_screenshot": {
                        "type": "boolean",
                        "description": "Capture an after-action JPEG screenshot (default: true; alias for `after`)"
                    },
                    "after": {
                        "type": "boolean",
                        "description": "Capture an after-action JPEG screenshot (default: true; pass false during rapid keyboard entry)"
                    }
                },
                "required": ["action"]
            }
        }
    })
}

fn is_cancelled(cancel: &Option<&mut watch::Receiver<bool>>) -> bool {
    cancel.as_deref().is_some_and(|rx| *rx.borrow())
}

async fn cancellable_sleep(ms: u64, cancel: &mut Option<&mut watch::Receiver<bool>>) -> bool {
    if is_cancelled(cancel) {
        return true;
    }
    let dur = Duration::from_millis(ms);
    if let Some(rx) = cancel.as_deref_mut() {
        let mut cloned = rx.clone();
        tokio::select! {
            biased;
            _ = async {
                loop {
                    if *cloned.borrow() {
                        break;
                    }
                    if cloned.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            } => true,
            _ = tokio::time::sleep(dur) => *rx.borrow(),
        }
    } else {
        tokio::time::sleep(dur).await;
        false
    }
}

fn normalize_proc_name(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    s.strip_suffix(".exe").unwrap_or(&s).to_string()
}

/// Returns `true` if the target process is denied by built-in or user-configured blacklists.
pub fn is_process_denied(process: &str, extra_deny: &[String]) -> bool {
    let p = normalize_proc_name(process);
    if p.is_empty() {
        return false;
    }
    if BUILTIN_DENY_PROCESSES
        .iter()
        .any(|&d| normalize_proc_name(d) == p)
    {
        return true;
    }
    extra_deny.iter().any(|d| normalize_proc_name(d) == p)
}

fn check_window_allowed(w: &WindowInfo, extra_deny: &[String]) -> Result<(), String> {
    if w.is_self {
        return Err(format!(
            "自保护硬拦截：禁止操作当前 MCX 所在窗口（{} / {}）",
            w.process, w.title
        ));
    }
    if is_process_denied(&w.process, extra_deny) {
        return Err(format!(
            "进程黑名单硬拦截：禁止向受保护进程 `{}`（{}）注入桌面操作（终端类请改用 shell 工具）",
            w.process, w.title
        ));
    }
    Ok(())
}

/// Match a window selector (`hwnd:<id>`, exact process name, or case-insensitive title substring).
pub fn match_window<'a>(windows: &'a [WindowInfo], selector: &str) -> Option<&'a WindowInfo> {
    let sel = selector.trim();
    if sel.is_empty() {
        return None;
    }
    if let Some(rest) = sel
        .strip_prefix("hwnd:")
        .or_else(|| sel.strip_prefix("HWND:"))
    {
        if let Ok(id) = rest.trim().parse::<u64>() {
            return windows.iter().find(|w| w.hwnd == id);
        }
    }
    let lower = sel.to_ascii_lowercase();
    let lower_no_exe = normalize_proc_name(&lower);
    // 1) Exact process name match
    if let Some(w) = windows
        .iter()
        .find(|w| normalize_proc_name(&w.process) == lower_no_exe && !w.is_self)
    {
        return Some(w);
    }
    // 2) Exact/case-insensitive title substring (prefer non-self windows first)
    if let Some(w) = windows
        .iter()
        .find(|w| !w.is_self && w.title.to_ascii_lowercase().contains(&lower))
    {
        return Some(w);
    }
    // 3) Fallback including self so self-protection can report an explicit hard-block reason
    windows.iter().find(|w| {
        normalize_proc_name(&w.process) == lower_no_exe
            || w.title.to_ascii_lowercase().contains(&lower)
    })
}

/// Convert `norm` (0..1000) or `px` (last screenshot logical pixels) into physical virtual-screen
/// coordinates, supporting arbitrary DPI scales and negative multi-monitor coordinates.
pub fn resolve_physical_point(
    x: i32,
    y: i32,
    coord_mode: &str,
    target_rect: (i32, i32, i32, i32),
    last_capture: Option<&CaptureMeta>,
) -> Result<(i32, i32), String> {
    let (rx, ry, rw, rh) = target_rect;
    if rw <= 0 || rh <= 0 {
        return Err("目标区域宽高无效（<= 0）".to_string());
    }
    match coord_mode.trim().to_ascii_lowercase().as_str() {
        "" | "norm" => {
            if !(0..=1000).contains(&x) || !(0..=1000).contains(&y) {
                return Err(format!("norm 坐标超出 0..1000 范围：({}, {})", x, y));
            }
            let px = rx + ((x as f64 / 1000.0) * rw as f64).round() as i32;
            let py = ry + ((y as f64 / 1000.0) * rh as f64).round() as i32;
            Ok((px.clamp(rx, rx + rw - 1), py.clamp(ry, ry + rh - 1)))
        }
        "px" => {
            let (scale_x, scale_y, origin_x, origin_y, cap_w, cap_h) = match last_capture {
                Some(meta) if meta.img_w > 0 && meta.img_h > 0 => (
                    meta.phys_w as f64 / meta.img_w as f64,
                    meta.phys_h as f64 / meta.img_h as f64,
                    meta.phys_x,
                    meta.phys_y,
                    meta.phys_w,
                    meta.phys_h,
                ),
                _ => (1.0, 1.0, rx, ry, rw, rh),
            };
            if x < 0 || y < 0 {
                return Err(format!("px 坐标不能为负：({}, {})", x, y));
            }
            let px = origin_x + (x as f64 * scale_x).round() as i32;
            let py = origin_y + (y as f64 * scale_y).round() as i32;
            Ok((
                px.clamp(origin_x, origin_x + cap_w - 1),
                py.clamp(origin_y, origin_y + cap_h - 1),
            ))
        }
        other => Err(format!(
            "不支持的 coord_mode：{}（仅支持 norm 或 px）",
            other
        )),
    }
}

fn parse_button(raw: Option<&str>) -> Result<MouseButton, String> {
    match raw.unwrap_or("left").trim().to_ascii_lowercase().as_str() {
        "" | "left" => Ok(MouseButton::Left),
        "right" => Ok(MouseButton::Right),
        "middle" => Ok(MouseButton::Middle),
        other => Err(format!(
            "不支持的鼠标按键：{}（仅支持 left / right / middle）",
            other
        )),
    }
}

fn temp_shot_path(ext: &str) -> PathBuf {
    let seq = SHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "mcx-cu-{}-{}-{}.{}",
        std::process::id(),
        ms,
        seq,
        ext
    ))
}

fn capture_jpeg_to_result(
    platform: &dyn PlatformHooks,
    rect: Option<(i32, i32, i32, i32)>,
    session: &mut ComputerSession,
) -> Result<(CaptureMeta, ContentPart, PathBuf), String> {
    let out_path = temp_shot_path("jpg");
    let meta = platform.capture_region(rect, &out_path, DEFAULT_MAX_SCREENSHOT_WIDTH)?;
    let (data_url, _) = load_image_data_url(&out_path)?;
    session.last_capture = Some(meta.clone());
    let part = ContentPart::ImageUrl {
        image_url: ImageUrlPart {
            url: data_url,
            detail: Some("high".to_string()),
        },
    };
    Ok((meta, part, out_path))
}

struct AuditEntry<'a> {
    action: &'a str,
    window: &'a str,
    process: &'a str,
    coords: Option<&'a str>,
    ok: bool,
    err: Option<&'a str>,
    screenshot: Option<&'a Path>,
}

fn append_audit_log(home_dir: Option<&Path>, entry: AuditEntry<'_>) {
    let Some(home) = home_dir else {
        return;
    };
    let mcx_dir = home.join(".mcx");
    let _ = std::fs::create_dir_all(&mcx_dir);
    let log_path = mcx_dir.join("computer.log");
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let record = json!({
        "ts": ts,
        "action": entry.action,
        "window": entry.window,
        "process": entry.process,
        "coords": entry.coords,
        "ok": entry.ok,
        "err": entry.err,
        "screenshot": entry.screenshot.map(|p| p.display().to_string()),
    });
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(f, "{}", record);
    }
}

fn format_visible_windows_brief(windows: &[WindowInfo], extra_deny: &[String]) -> String {
    let mut lines = Vec::new();
    for w in windows.iter().filter(|w| !w.is_self).take(12) {
        let tag = if is_process_denied(&w.process, extra_deny) {
            " [DENIED]"
        } else if w.minimized {
            " [minimized]"
        } else {
            ""
        };
        lines.push(format!(
            "  - hwnd:{} | {} | \"{}\"{}",
            w.hwnd, w.process, w.title, tag
        ));
    }
    if lines.is_empty() {
        "当前无其他可见窗口".to_string()
    } else {
        format!("当前可见窗口（前 {} 个）：\n{}", lines.len(), lines.join("\n"))
    }
}

fn resolve_target_window(
    platform: &dyn PlatformHooks,
    selector: Option<&str>,
    extra_deny: &[String],
    focus_if_selected: bool,
) -> Result<WindowInfo, String> {
    if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        let windows = platform.list_windows()?;
        let found = match_window(&windows, sel).ok_or_else(|| {
            format!(
                "未找到匹配 `{}` 的可见窗口。\n{}",
                sel,
                format_visible_windows_brief(&windows, extra_deny)
            )
        })?;
        check_window_allowed(found, extra_deny)?;
        if focus_if_selected {
            let focused = platform.focus_window(found.hwnd)?;
            check_window_allowed(&focused, extra_deny)?;
            Ok(focused)
        } else {
            Ok(found.clone())
        }
    } else {
        let fg = platform
            .foreground_window()?
            .ok_or_else(|| "当前没有有效的前台窗口，请显式传入 `window` 参数".to_string())?;
        check_window_allowed(&fg, extra_deny)?;
        Ok(fg)
    }
}

/// Format a concise Chinese label for TUI display & consecutive folding.
pub fn format_computer_label(args: &Value) -> String {
    let raw_action = args.get("action").and_then(Value::as_str).unwrap_or("?");
    let action = crate::agent::collapse_single_line(raw_action, 24);
    let win = args
        .get("window")
        .and_then(Value::as_str)
        .map(|s| crate::agent::collapse_single_line(s, 24))
        .filter(|s| !s.is_empty())
        .map(|s| format!(" [{}]", s))
        .unwrap_or_default();

    match action.as_str() {
        "screenshot" => format!("computer · 截屏{}", win),
        "windows" => "computer · 窗口列表".to_string(),
        "focus" => format!("computer · 聚焦{}", win),
        "paste" => {
            let n = args
                .get("text")
                .and_then(Value::as_str)
                .map(|s| s.chars().count())
                .unwrap_or(0);
            format!("computer · 粘贴 {} 字{}", n, win)
        }
        "type" => {
            let n = args
                .get("text")
                .and_then(Value::as_str)
                .map(|s| s.chars().count())
                .unwrap_or(0);
            format!("computer · 键入 {} 字{}", n, win)
        }
        "key" => {
            let k = args
                .get("keys")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("+")
                })
                .unwrap_or_default();
            let k = crate::agent::collapse_single_line(&k, 32);
            format!("computer · 按键 {}{}", k, win)
        }
        "click" => {
            let x = args.get("x").and_then(Value::as_i64).unwrap_or(0);
            let y = args.get("y").and_then(Value::as_i64).unwrap_or(0);
            format!("computer · 点击 ({}, {}){}", x, y, win)
        }
        "double_click" => {
            let x = args.get("x").and_then(Value::as_i64).unwrap_or(0);
            let y = args.get("y").and_then(Value::as_i64).unwrap_or(0);
            format!("computer · 双击 ({}, {}){}", x, y, win)
        }
        "scroll" => {
            let delta = args.get("delta").and_then(Value::as_i64).unwrap_or(0);
            format!("computer · 滚轮 {}{}", delta, win)
        }
        "drag" => {
            let x = args.get("x").and_then(Value::as_i64).unwrap_or(0);
            let y = args.get("y").and_then(Value::as_i64).unwrap_or(0);
            let x2 = args.get("x2").and_then(Value::as_i64).unwrap_or(0);
            let y2 = args.get("y2").and_then(Value::as_i64).unwrap_or(0);
            format!("computer · 拖拽 ({},{})->({},{}){}", x, y, x2, y2, win)
        }
        other => format!("computer · {}{}", other, win),
    }
}

/// Execute the unified `computer` tool with full P0/P1/P2 guardrails, quota, audit log, and
/// high-frequency cancellation checkpoints.
pub async fn run_computer_tool(
    args: &Value,
    ctx: &mut ToolContext<'_>,
    session: &mut ComputerSession,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> ToolResult {
    if ctx.cfg.computer_mode == ComputerMode::Off {
        return ToolResult::err(format_p3_error(
            "computer 工具未开启",
            "当前 computer_mode 为 Off",
            "请先让用户执行 `/computer ask`（或 `/computer yolo`）后再使用桌面操作",
        ));
    }

    ctx.platform.ensure_global_cancel_hotkey();

    if is_cancelled(&cancel) {
        return ToolResult::err("[急停中止] 本次 computer 操作已取消。");
    }

    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let window_sel = args.get("window").and_then(Value::as_str);
    let coord_mode = args
        .get("coord_mode")
        .and_then(Value::as_str)
        .unwrap_or("norm");
    let want_after = args
        .get("auto_screenshot")
        .or_else(|| args.get("after"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let explicit_wait_ms = args.get("wait_ms").and_then(Value::as_u64).map(|v| v.min(3000));
    let wait_ms = explicit_wait_ms.unwrap_or(AFTER_ACTION_WAIT_MS);
    let extra_deny = &ctx.cfg.computer_deny_processes;

    // Read-only actions (L0): do NOT count toward the 60-action quota
    match action.as_str() {
        "windows" => {
            return match ctx.platform.list_windows() {
                Ok(list) => {
                    let mut lines = Vec::with_capacity(list.len() + 1);
                    lines.push(format!("可见窗口（共 {} 个）：", list.len()));
                    for w in &list {
                        let tag = if w.is_self {
                            " [SELF/PROTECTED]"
                        } else if is_process_denied(&w.process, extra_deny) {
                            " [DENIED]"
                        } else if w.minimized {
                            " [minimized]"
                        } else {
                            ""
                        };
                        lines.push(format!(
                            "- hwnd:{} | {} | \"{}\" | ({},{}) {}x{}{}",
                            w.hwnd, w.process, w.title, w.x, w.y, w.w, w.h, tag
                        ));
                    }
                    ToolResult::ok(lines.join("\n"))
                }
                Err(e) => ToolResult::err(format!("获取窗口列表失败：{}", e)),
            };
        }
        "screenshot" => {
            let rect_and_desc =
                if let Some(sel) = window_sel.map(str::trim).filter(|s| !s.is_empty()) {
                    match ctx.platform.list_windows() {
                        Ok(list) => match match_window(&list, sel) {
                            Some(w) if w.w > 0 && w.h > 0 => (
                                Some((w.x, w.y, w.w, w.h)),
                                format!("窗口 [{} / {}]", w.process, w.title),
                            ),
                            Some(w) => {
                                return ToolResult::err(format!(
                                    "窗口 [{}] 当前最小化或尺寸无效，请先 focus 还原",
                                    w.title
                                ));
                            }
                            None => {
                                return ToolResult::err(format!(
                                    "未找到匹配 `{}` 的窗口。\n{}",
                                    sel,
                                    format_visible_windows_brief(&list, extra_deny)
                                ));
                            }
                        },
                        Err(e) => return ToolResult::err(format!("查询窗口失败：{}", e)),
                    }
                } else {
                    (None, "全虚拟屏".to_string())
                };
            if is_cancelled(&cancel) {
                return ToolResult::err("[急停中止] 截屏已取消。");
            }
            return match capture_jpeg_to_result(ctx.platform, rect_and_desc.0, session) {
                Ok((meta, part, _)) => ToolResult {
                    ok: true,
                    text: format!(
                        "已截屏：{} · 物理 ({},{}) {}x{} -> 图像 {}x{}（坐标默认使用 0..1000 归一化）",
                        rect_and_desc.1,
                        meta.phys_x,
                        meta.phys_y,
                        meta.phys_w,
                        meta.phys_h,
                        meta.img_w,
                        meta.img_h
                    ),
                    image_part: Some(part),
                    ..Default::default()
                },
                Err(e) => ToolResult::err(format!("截屏失败：{}", e)),
            };
        }
        _ => {}
    }

    // Input/focus actions count toward the 60-action per-turn quota
    if session.actions >= MAX_COMPUTER_ACTIONS_PER_TURN {
        return ToolResult::err(format!(
            "单回合桌面注入配额已达上限（{} 次），已自动熔断。请汇报当前进度并等待用户下一步指示。",
            MAX_COMPUTER_ACTIONS_PER_TURN
        ));
    }

    // Checkpoint 1: before focusing / resolving target window
    if is_cancelled(&cancel) {
        return ToolResult::err("[急停中止] 聚焦前已收到急停信号，未执行任何桌面输入。");
    }

    let target_win = match resolve_target_window(ctx.platform, window_sel, extra_deny, true) {
        Ok(w) => w,
        Err(e) => {
            append_audit_log(
                session.home_dir.as_deref(),
                AuditEntry {
                    action: &action,
                    window: window_sel.unwrap_or(""),
                    process: "",
                    coords: None,
                    ok: false,
                    err: Some(&e),
                    screenshot: None,
                },
            );
            return ToolResult::err(e);
        }
    };

    // Checkpoint 2: immediately before input injection
    if is_cancelled(&cancel) {
        return ToolResult::err("[急停中止] 注入前已收到急停信号，已立即刹停。");
    }

    let rect_for_coords = if window_sel.map(str::trim).is_some_and(|s| !s.is_empty()) {
        (target_win.x, target_win.y, target_win.w, target_win.h)
    } else if let Some(ref cap) = session.last_capture {
        (cap.phys_x, cap.phys_y, cap.phys_w, cap.phys_h)
    } else {
        (target_win.x, target_win.y, target_win.w, target_win.h)
    };

    let mut coords_note: Option<String> = None;
    let exec_res: Result<String, String> = match action.as_str() {
        "focus" => Ok(format!(
            "已聚焦窗口 [{} / {}] ({},{}) {}x{}",
            target_win.process, target_win.title, target_win.x, target_win.y, target_win.w, target_win.h
        )),
        "paste" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                Err("paste 缺少非空 `text` 参数".to_string())
            } else {
                let backup = ctx.platform.get_clipboard_text();
                if !ctx.platform.copy_to_clipboard(text) {
                    Err("写入系统剪贴板失败".to_string())
                } else {
                    let key_res = ctx
                        .platform
                        .send_keys(&["ctrl".to_string(), "v".to_string()]);
                    let cancelled_wait = cancellable_sleep(PASTE_SETTLE_WAIT_MS, &mut cancel).await;
                    if let Some(old) = backup {
                        let _ = ctx.platform.copy_to_clipboard(&old);
                    }
                    if cancelled_wait {
                        Err("[急停中止] 粘贴等待期间收到急停信号（已恢复原剪贴板）".to_string())
                    } else {
                        key_res.map(|()| {
                            format!(
                                "已无痕粘贴 {} 字到 [{} / {}]（已还原剪贴板）",
                                text.chars().count(),
                                target_win.process,
                                target_win.title
                            )
                        })
                    }
                }
            }
        }
        "type" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                Err("type 缺少非空 `text` 参数".to_string())
            } else {
                ctx.platform.send_unicode_text(text).map(|()| {
                    format!(
                        "已键入 {} 字到 [{} / {}]",
                        text.chars().count(),
                        target_win.process,
                        target_win.title
                    )
                })
            }
        }
        "key" => {
            let keys: Vec<String> = args
                .get("keys")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if keys.is_empty() {
                Err("key 缺少非空 `keys` 数组（如 [\"ctrl\", \"s\"]）".to_string())
            } else {
                ctx.platform.send_keys(&keys).map(|()| {
                    format!(
                        "已发送按键 [{}] 到 [{} / {}]",
                        keys.join("+"),
                        target_win.process,
                        target_win.title
                    )
                })
            }
        }
        "click" | "double_click" => {
            let x = args.get("x").and_then(Value::as_i64).map(|v| v as i32);
            let y = args.get("y").and_then(Value::as_i64).map(|v| v as i32);
            let button = parse_button(args.get("button").and_then(Value::as_str));
            let count = if action == "double_click" {
                2u8
            } else {
                args.get("count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .clamp(1, 2) as u8
            };
            match (x, y, button) {
                (Some(x), Some(y), Ok(btn)) => {
                    match resolve_physical_point(
                        x,
                        y,
                        coord_mode,
                        rect_for_coords,
                        session.last_capture.as_ref(),
                    ) {
                        Ok((px, py)) => {
                            coords_note = Some(format!("in=({},{})->phys=({},{})", x, y, px, py));
                            ctx.platform
                                .send_mouse(MouseOp::Click {
                                    phys_x: px,
                                    phys_y: py,
                                    button: btn,
                                    count,
                                })
                                .map(|()| {
                                    format!(
                                        "已点击 ({}, {}) -> 物理 ({}, {}) x{} [{} / {}]",
                                        x, y, px, py, count, target_win.process, target_win.title
                                    )
                                })
                        }
                        Err(e) => Err(e),
                    }
                }
                (_, _, Err(e)) => Err(e),
                _ => Err("click 缺少整数坐标 `x` 与 `y`".to_string()),
            }
        }
        "scroll" => {
            let x = args.get("x").and_then(Value::as_i64).unwrap_or(500) as i32;
            let y = args.get("y").and_then(Value::as_i64).unwrap_or(500) as i32;
            let delta = args.get("delta").and_then(Value::as_i64).unwrap_or(-3) as i32;
            match resolve_physical_point(
                x,
                y,
                coord_mode,
                rect_for_coords,
                session.last_capture.as_ref(),
            ) {
                Ok((px, py)) => {
                    coords_note = Some(format!("in=({},{})->phys=({},{}) d={}", x, y, px, py, delta));
                    ctx.platform
                        .send_mouse(MouseOp::Scroll {
                            phys_x: px,
                            phys_y: py,
                            delta_y: delta,
                        })
                        .map(|()| {
                            format!(
                                "已滚动 delta={} 于 ({}, {}) [{} / {}]",
                                delta, x, y, target_win.process, target_win.title
                            )
                        })
                }
                Err(e) => Err(e),
            }
        }
        "drag" => {
            let x = args.get("x").and_then(Value::as_i64).map(|v| v as i32);
            let y = args.get("y").and_then(Value::as_i64).map(|v| v as i32);
            let x2 = args.get("x2").and_then(Value::as_i64).map(|v| v as i32);
            let y2 = args.get("y2").and_then(Value::as_i64).map(|v| v as i32);
            let button = parse_button(args.get("button").and_then(Value::as_str));
            match (x, y, x2, y2, button) {
                (Some(x), Some(y), Some(x2), Some(y2), Ok(btn)) => {
                    let p1 = resolve_physical_point(
                        x,
                        y,
                        coord_mode,
                        rect_for_coords,
                        session.last_capture.as_ref(),
                    );
                    let p2 = resolve_physical_point(
                        x2,
                        y2,
                        coord_mode,
                        rect_for_coords,
                        session.last_capture.as_ref(),
                    );
                    match (p1, p2) {
                        (Ok((px1, py1)), Ok((px2, py2))) => {
                            coords_note = Some(format!("({},{})->({},{})", px1, py1, px2, py2));
                            ctx.platform
                                .send_mouse(MouseOp::Drag {
                                    x1: px1,
                                    y1: py1,
                                    x2: px2,
                                    y2: py2,
                                    button: btn,
                                })
                                .map(|()| {
                                    format!(
                                        "已拖拽 ({},{})->({},{}) [{} / {}]",
                                        x, y, x2, y2, target_win.process, target_win.title
                                    )
                                })
                        }
                        (Err(e), _) | (_, Err(e)) => Err(e),
                    }
                }
                (_, _, _, _, Err(e)) => Err(e),
                _ => Err("drag 缺少整数坐标 `x`, `y`, `x2`, `y2`".to_string()),
            }
        }
        other => Err(format!(
            "未知 computer action：`{}`（仅支持 screenshot / windows / focus / paste / type / key / click / double_click / scroll / drag）",
            other
        )),
    };

    session.actions += 1;

    match exec_res {
        Err(err) => {
            append_audit_log(
                session.home_dir.as_deref(),
                AuditEntry {
                    action: &action,
                    window: &target_win.title,
                    process: &target_win.process,
                    coords: coords_note.as_deref(),
                    ok: false,
                    err: Some(&err),
                    screenshot: None,
                },
            );
            ToolResult::err(err)
        }
        Ok(mut msg) => {
            let mut image_part = None;
            let mut shot_path_for_log: Option<PathBuf> = None;

            if want_after {
                // Checkpoint 3: cancellable settle wait before after-screenshot
                if wait_ms > 0 && cancellable_sleep(wait_ms, &mut cancel).await {
                    append_audit_log(
                        session.home_dir.as_deref(),
                        AuditEntry {
                            action: &action,
                            window: &target_win.title,
                            process: &target_win.process,
                            coords: coords_note.as_deref(),
                            ok: true,
                            err: Some("cancelled before after screenshot"),
                            screenshot: None,
                        },
                    );
                    return ToolResult::err(format!(
                        "{}\n[急停中止] 动作后等待阶段收到急停信号，已跳过后续截屏。",
                        msg
                    ));
                }
                // Checkpoint 4: right before after-screenshot
                if is_cancelled(&cancel) {
                    return ToolResult::err(format!(
                        "{}\n[急停中止] 截屏前收到急停信号，已立即刹停。",
                        msg
                    ));
                }
                let after_rect = if window_sel.map(str::trim).is_some_and(|s| !s.is_empty()) {
                    Some((target_win.x, target_win.y, target_win.w, target_win.h))
                } else {
                    None
                };
                match capture_jpeg_to_result(ctx.platform, after_rect, session) {
                    Ok((meta, part, path)) => {
                        msg.push_str(&format!("（已自动截屏 {}x{}）", meta.img_w, meta.img_h));
                        image_part = Some(part);
                        shot_path_for_log = Some(path);
                    }
                    Err(e) => {
                        msg.push_str(&format!("（自动截屏跳过：{}）", e));
                    }
                }
            } else if let Some(ms) = explicit_wait_ms.filter(|&v| v > 0) {
                if cancellable_sleep(ms, &mut cancel).await {
                    return ToolResult::err(format!(
                        "{}\n[急停中止] 动作后等待阶段收到急停信号。",
                        msg
                    ));
                }
            }

            append_audit_log(
                session.home_dir.as_deref(),
                AuditEntry {
                    action: &action,
                    window: &target_win.title,
                    process: &target_win.process,
                    coords: coords_note.as_deref(),
                    ok: true,
                    err: None,
                    screenshot: shot_path_for_log.as_deref(),
                },
            );

            ToolResult {
                ok: true,
                text: msg,
                image_part,
                ..Default::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::UiSink;
    use crate::approval::{
        ApprovalDecision, ApprovalGate, ApprovalMode, ApprovalRequest, RiskLevel,
    };
    use crate::config::{load_config, CliOverrides};
    use crate::jobs::JobManager;
    use crate::undo::UndoStack;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct MockPlatform {
        windows: Vec<WindowInfo>,
        fg_hwnd: Mutex<Option<u64>>,
        clipboard: Mutex<Option<String>>,
        mouse_ops: Mutex<Vec<MouseOp>>,
        sent_keys: Mutex<Vec<Vec<String>>>,
        sent_text: Mutex<Vec<String>>,
    }

    impl MockPlatform {
        fn new(windows: Vec<WindowInfo>, fg: Option<u64>, clip: Option<&str>) -> Self {
            Self {
                windows,
                fg_hwnd: Mutex::new(fg),
                clipboard: Mutex::new(clip.map(ToString::to_string)),
                mouse_ops: Mutex::new(Vec::new()),
                sent_keys: Mutex::new(Vec::new()),
                sent_text: Mutex::new(Vec::new()),
            }
        }
    }

    impl PlatformHooks for MockPlatform {
        fn is_windows(&self) -> bool {
            true
        }
        fn build_shell_command(&self, _command: &str, _cwd: &Path) -> tokio::process::Command {
            tokio::process::Command::new("echo")
        }
        fn kill_process_tree(&self, _pid: Option<u32>) {}
        fn capture_screen(&self, out_path: &Path) -> Result<(), String> {
            std::fs::write(out_path, b"\xFF\xD8\xFF\xD9").map_err(|e| e.to_string())
        }
        fn copy_to_clipboard(&self, text: &str) -> bool {
            *self.clipboard.lock().unwrap() = Some(text.to_string());
            true
        }
        fn get_clipboard_text(&self) -> Option<String> {
            self.clipboard.lock().unwrap().clone()
        }
        fn capture_region(
            &self,
            rect: Option<(i32, i32, i32, i32)>,
            out_path: &Path,
            _max_width: u32,
        ) -> Result<CaptureMeta, String> {
            std::fs::write(out_path, b"\xFF\xD8\xFF\xD9").map_err(|e| e.to_string())?;
            let (px, py, pw, ph) = rect.unwrap_or((-1920, 0, 3840, 2160));
            Ok(CaptureMeta {
                phys_x: px,
                phys_y: py,
                phys_w: pw,
                phys_h: ph,
                img_w: 1280,
                img_h: 720,
            })
        }
        fn list_windows(&self) -> Result<Vec<WindowInfo>, String> {
            Ok(self.windows.clone())
        }
        fn focus_window(&self, hwnd: u64) -> Result<WindowInfo, String> {
            let w = self
                .windows
                .iter()
                .find(|w| w.hwnd == hwnd)
                .cloned()
                .ok_or_else(|| "not found".to_string())?;
            if w.is_self {
                return Err("self window blocked".to_string());
            }
            *self.fg_hwnd.lock().unwrap() = Some(hwnd);
            Ok(w)
        }
        fn foreground_window(&self) -> Result<Option<WindowInfo>, String> {
            let cur = *self.fg_hwnd.lock().unwrap();
            Ok(cur.and_then(|id| self.windows.iter().find(|w| w.hwnd == id).cloned()))
        }
        fn send_mouse(&self, op: MouseOp) -> Result<(), String> {
            self.mouse_ops.lock().unwrap().push(op);
            Ok(())
        }
        fn send_keys(&self, keys: &[String]) -> Result<(), String> {
            self.sent_keys.lock().unwrap().push(keys.to_vec());
            Ok(())
        }
        fn send_unicode_text(&self, text: &str) -> Result<(), String> {
            self.sent_text.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    fn sample_windows() -> Vec<WindowInfo> {
        vec![
            WindowInfo {
                hwnd: 100,
                pid: 1,
                process: "windowsterminal.exe".into(),
                title: "Mcx · release".into(),
                x: 0,
                y: 0,
                w: 1200,
                h: 800,
                minimized: false,
                is_self: true,
            },
            WindowInfo {
                hwnd: 200,
                pid: 2,
                process: "notepad.exe".into(),
                title: "Untitled - Notepad".into(),
                x: -1920, // left secondary monitor (negative X) at 150% DPI
                y: 100,
                w: 1500,
                h: 900,
                minimized: false,
                is_self: false,
            },
            WindowInfo {
                hwnd: 300,
                pid: 3,
                process: "1Password.exe".into(),
                title: "1Password Vault".into(),
                x: 100,
                y: 100,
                w: 800,
                h: 600,
                minimized: false,
                is_self: false,
            },
        ]
    }

    #[test]
    fn coord_conversion_handles_150_dpi_and_negative_secondary_monitor() {
        // 150% DPI 4K secondary monitor at (-2880, 0) physical size 2880x1620,
        // downscaled to 1280x720 screenshot.
        let rect = (-2880, 0, 2880, 1620);
        let cap = CaptureMeta {
            phys_x: -2880,
            phys_y: 0,
            phys_w: 2880,
            phys_h: 1620,
            img_w: 1280,
            img_h: 720,
        };
        let (nx, ny) = resolve_physical_point(500, 500, "norm", rect, Some(&cap)).unwrap();
        assert_eq!((nx, ny), (-1440, 810));

        let (px, py) = resolve_physical_point(640, 360, "px", rect, Some(&cap)).unwrap();
        assert_eq!((px, py), (-1440, 810));
    }

    #[tokio::test]
    async fn self_window_blacklist_paste_restore_quota_and_cancel_work() {
        let ws = std::env::temp_dir();
        let mut cfg = load_config(&CliOverrides::default(), &ws, None, None);
        cfg.computer_mode = ComputerMode::Yolo;

        let mock = MockPlatform::new(sample_windows(), Some(200), Some("原剪贴板内容"));
        let mut shell_cwd = ws.clone();
        let mut undo = UndoStack::new(5);
        let mut stamps = HashMap::new();
        let jobs = JobManager::new();
        let mut session = ComputerSession::new(None);

        let mut ctx = ToolContext {
            cwd: &ws,
            shell_cwd: &mut shell_cwd,
            exe_dir: None,
            cfg: &cfg,
            undo_stack: &mut undo,
            read_stamps: &mut stamps,
            jobs: &jobs,
            platform: &mock,
        };

        // 1) Self window hard-blocked even in YOLO
        let r_self = run_computer_tool(
            &json!({"action": "click", "window": "Mcx", "x": 500, "y": 500, "after": false}),
            &mut ctx,
            &mut session,
            None,
        )
        .await;
        assert!(!r_self.ok, "self window must be blocked: {}", r_self.text);
        assert!(r_self.text.contains("自保护"), "{}", r_self.text);

        // 2) Built-in process blacklist (1Password) hard-blocked
        let r_deny = run_computer_tool(
            &json!({"action": "paste", "window": "1Password", "text": "abc", "after": false}),
            &mut ctx,
            &mut session,
            None,
        )
        .await;
        assert!(!r_deny.ok);
        assert!(r_deny.text.contains("黑名单"), "{}", r_deny.text);

        // 3) Stealth paste into Notepad restores original clipboard intact
        let r_paste = run_computer_tool(
            &json!({"action": "paste", "window": "Notepad", "text": "你好世界😄", "after": false}),
            &mut ctx,
            &mut session,
            None,
        )
        .await;
        assert!(r_paste.ok, "{}", r_paste.text);
        assert_eq!(mock.get_clipboard_text().as_deref(), Some("原剪贴板内容"));
        assert_eq!(
            mock.sent_keys.lock().unwrap().last().unwrap(),
            &vec!["ctrl", "v"]
        );

        // 4) Negative secondary monitor click maps accurately
        let r_click = run_computer_tool(
            &json!({"action": "click", "window": "Notepad", "x": 500, "y": 500, "after": false}),
            &mut ctx,
            &mut session,
            None,
        )
        .await;
        assert!(r_click.ok, "{}", r_click.text);
        assert_eq!(
            mock.mouse_ops.lock().unwrap().last(),
            Some(&MouseOp::Click {
                phys_x: -1170,
                phys_y: 550,
                button: MouseButton::Left,
                count: 1,
            })
        );

        // 4b) double_click emits count=2 and respects auto_screenshot:false + wait_ms
        let r_dclick = run_computer_tool(
            &json!({"action": "double_click", "window": "Notepad", "x": 500, "y": 500, "wait_ms": 0, "auto_screenshot": false}),
            &mut ctx,
            &mut session,
            None,
        )
        .await;
        assert!(r_dclick.ok, "{}", r_dclick.text);
        assert!(r_dclick.image_part.is_none());
        assert_eq!(
            mock.mouse_ops.lock().unwrap().last(),
            Some(&MouseOp::Click {
                phys_x: -1170,
                phys_y: 550,
                button: MouseButton::Left,
                count: 2,
            })
        );

        // 4c) Missing window selector includes visible window list in error
        let r_miss = run_computer_tool(
            &json!({"action": "click", "window": "NoSuchApp", "x": 500, "y": 500, "after": false}),
            &mut ctx,
            &mut session,
            None,
        )
        .await;
        assert!(!r_miss.ok);
        assert!(r_miss.text.contains("notepad.exe"), "{}", r_miss.text);

        // 5) Cancel signal aborts immediately without injecting
        let (_tx, mut rx) = watch::channel(true);
        let before_ops = mock.mouse_ops.lock().unwrap().len();
        let r_cancel = run_computer_tool(
            &json!({"action": "click", "window": "Notepad", "x": 100, "y": 100, "after": false}),
            &mut ctx,
            &mut session,
            Some(&mut rx),
        )
        .await;
        assert!(!r_cancel.ok);
        assert!(r_cancel.text.contains("急停"), "{}", r_cancel.text);
        assert_eq!(mock.mouse_ops.lock().unwrap().len(), before_ops);

        // 6) 60-action per-turn quota trips cleanly (while L0 `windows` still works)
        session.actions = MAX_COMPUTER_ACTIONS_PER_TURN;
        let r_quota = run_computer_tool(
            &json!({"action": "click", "window": "Notepad", "x": 100, "y": 100, "after": false}),
            &mut ctx,
            &mut session,
            None,
        )
        .await;
        assert!(!r_quota.ok);
        assert!(r_quota.text.contains("配额"), "{}", r_quota.text);
        let r_win =
            run_computer_tool(&json!({"action": "windows"}), &mut ctx, &mut session, None).await;
        assert!(r_win.ok);
    }

    struct DenyAllSink(usize);
    impl UiSink for DenyAllSink {
        fn on_text_delta(&mut self, _: &str) {}
        fn on_text_done(&mut self) {}
        fn on_tool_start(&mut self, _: &str) {}
        fn on_tool_result(&mut self, _: &str, _: bool, _: &str) {}
        fn on_notice(&mut self, _: &str) {}
        fn request_approval(&mut self, req: &ApprovalRequest) -> ApprovalDecision {
            self.0 += 1;
            assert_eq!(req.tool_name, "computer");
            ApprovalDecision::Deny(Some(format!("risk={:?}", req.risk)))
        }
    }

    #[test]
    fn high_risk_keys_prompt_even_in_computer_yolo_and_l0_skips_prompt() {
        let ws = std::env::temp_dir();
        let mut gate = ApprovalGate::new_with_computer(ApprovalMode::Yolo, ComputerMode::Yolo);
        let mut sink = DenyAllSink(0);

        // L0 screenshot never prompts
        assert!(gate
            .check(
                "computer",
                r#"{"action":"screenshot"}"#,
                &ws,
                &ws,
                &mut sink
            )
            .is_ok());
        // Normal click auto-allowed in Computer YOLO
        assert!(gate
            .check(
                "computer",
                r#"{"action":"click","x":100,"y":100}"#,
                &ws,
                &ws,
                &mut sink
            )
            .is_ok());
        assert_eq!(sink.0, 0);

        // HighRisk Alt+F4 & Win+R MUST prompt even in Computer YOLO!
        let e1 = gate
            .check(
                "computer",
                r#"{"action":"key","keys":["alt","f4"]}"#,
                &ws,
                &ws,
                &mut sink,
            )
            .unwrap_err();
        assert!(e1.contains(&format!("{:?}", RiskLevel::HighRisk)), "{e1}");
        let e2 = gate
            .check(
                "computer",
                r#"{"action":"key","keys":["win","r"]}"#,
                &ws,
                &ws,
                &mut sink,
            )
            .unwrap_err();
        assert!(e2.contains(&format!("{:?}", RiskLevel::HighRisk)), "{e2}");
        assert_eq!(sink.0, 2);

        // Off mode always denies even when file approval is YOLO
        gate.set_computer_mode(ComputerMode::Off);
        assert!(gate
            .check(
                "computer",
                r#"{"action":"screenshot"}"#,
                &ws,
                &ws,
                &mut sink
            )
            .is_err());
    }
}
