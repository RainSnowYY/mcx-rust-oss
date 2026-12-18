//! Ultra-light, deterministic 3-tier Approval Gate (`Ask / YOLO`) for `mcx-core`.
//!
//! - L0 (Read-Only): never prompts, parallel batching untouched.
//! - L1 (In-Workspace Write): prompts in `Ask` mode; `[A] Allow for session` auto-allows subsequent L1 writes.
//! - L2 (Shell / Out-of-Workspace Write): always prompts in `Ask` mode.
//! - HighRisk (destructive shell commands): warning badge, never auto-approved by `[A]`, bypassed only in `YOLO`.

use crate::agent::UiSink;
use crate::config::ComputerMode;
use crate::tools::ToolName;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    #[default]
    Ask,
    Yolo,
}

impl ApprovalMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "yolo" | "bypass" => Some(Self::Yolo),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Yolo => "yolo",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::Yolo => "YOLO",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskLevel {
    WorkspaceWrite,  // L1
    ShellOrExternal, // L2
    HighRisk,        // L2 + destructive pattern
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub tool_name: String,
    pub risk: RiskLevel,
    pub target: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    AllowAndYolo,
    Deny(Option<String>),
}

#[derive(Debug, Clone)]
pub struct ApprovalGate {
    mode: ApprovalMode,
    computer_mode: ComputerMode,
    session_allow_workspace_write: bool,
}

impl ApprovalGate {
    pub fn new(mode: ApprovalMode) -> Self {
        Self::new_with_computer(mode, ComputerMode::Off)
    }

    pub fn new_with_computer(mode: ApprovalMode, computer_mode: ComputerMode) -> Self {
        Self {
            mode,
            computer_mode,
            session_allow_workspace_write: false,
        }
    }

    pub fn mode(&self) -> ApprovalMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: ApprovalMode) {
        self.mode = mode;
        if mode == ApprovalMode::Ask {
            self.session_allow_workspace_write = false;
        }
    }

    pub fn computer_mode(&self) -> ComputerMode {
        self.computer_mode
    }

    pub fn set_computer_mode(&mut self, mode: ComputerMode) {
        self.computer_mode = mode;
    }

    pub fn reset_session_grants(&mut self) {
        self.session_allow_workspace_write = false;
    }

    pub fn session_workspace_write_allowed(&self) -> bool {
        self.session_allow_workspace_write
    }

    /// Classify a tool call into L0 (`None` = no prompt needed) or an `ApprovalRequest`.
    pub fn classify(
        &self,
        tool_name: &str,
        raw_args: &str,
        cwd: &Path,
        shell_cwd: &Path,
    ) -> Option<ApprovalRequest> {
        let args: Value = serde_json::from_str(if raw_args.trim().is_empty() {
            "{}"
        } else {
            raw_args
        })
        .unwrap_or(Value::Null);

        match ToolName::parse(tool_name)? {
            // L0: strictly read-only or plan-only tools never prompt
            ToolName::ReadFile
            | ToolName::ReadManyFiles
            | ToolName::ListFiles
            | ToolName::SearchFiles
            | ToolName::CodeOutline
            | ToolName::ViewImage
            | ToolName::WebFetch
            | ToolName::Subagent
            | ToolName::UpdatePlan
            | ToolName::AskUser => None,

            ToolName::EditFile => Some(classify_edit_file(&args, cwd)),
            ToolName::WriteFile => Some(classify_write_file(&args, cwd)),
            ToolName::Shell => classify_shell(&args, cwd, shell_cwd),
            ToolName::Computer => classify_computer(&args),
            ToolName::UndoHistory => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("list")
                    .trim()
                    .to_ascii_lowercase();
                if action == "restore" {
                    Some(ApprovalRequest {
                        tool_name: "undo_history".to_string(),
                        risk: RiskLevel::HighRisk,
                        summary: "回滚最近一次文件快照（本轮有改动则回滚本轮，否则回滚上一轮）"
                            .to_string(),
                        target: "undo_history(action=\"restore\")".to_string(),
                    })
                } else {
                    None
                }
            }
        }
    }

    /// Evaluate approval for a tool call. Returns `Ok(())` if allowed, or `Err(reason)` if denied.
    pub fn check(
        &mut self,
        tool_name: &str,
        raw_args: &str,
        cwd: &Path,
        shell_cwd: &Path,
        sink: &mut dyn UiSink,
    ) -> Result<(), String> {
        // Independent Computer Use approval domain (decoupled from file/shell YOLO)
        if ToolName::parse(tool_name) == Some(ToolName::Computer) {
            if self.computer_mode == ComputerMode::Off {
                return Err(
                    "Computer Use 当前为关闭状态（Off）。如需启用，请先执行 `/computer ask` 或 `/computer yolo`。"
                        .to_string(),
                );
            }
            let Some(req) = self.classify(tool_name, raw_args, cwd, shell_cwd) else {
                // L0 read-only computer actions (`screenshot`, `windows`) never prompt
                return Ok(());
            };
            // HighRisk key combos (Win / Ctrl+Alt+Del / Alt+F4 / Ctrl+W) ALWAYS prompt even in YOLO!
            if self.computer_mode == ComputerMode::Yolo && req.risk != RiskLevel::HighRisk {
                return Ok(());
            }
            return match sink.request_approval(&req) {
                ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession => Ok(()),
                ApprovalDecision::AllowAndYolo => {
                    self.computer_mode = ComputerMode::Yolo;
                    Ok(())
                }
                ApprovalDecision::Deny(reason) => Err(reason
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("User denied execution of `{}`.", req.tool_name))),
            };
        }

        // `undo_history(restore)` MUST always require explicit confirmation, even in YOLO mode.
        if ToolName::parse(tool_name) == Some(ToolName::UndoHistory) {
            let Some(req) = self.classify(tool_name, raw_args, cwd, shell_cwd) else {
                return Ok(());
            };
            return match sink.request_approval(&req) {
                ApprovalDecision::AllowOnce
                | ApprovalDecision::AllowSession
                | ApprovalDecision::AllowAndYolo => Ok(()),
                ApprovalDecision::Deny(reason) => Err(reason
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("User denied execution of `{}`.", req.tool_name))),
            };
        }

        if self.mode == ApprovalMode::Yolo {
            return Ok(());
        }
        let Some(req) = self.classify(tool_name, raw_args, cwd, shell_cwd) else {
            return Ok(());
        };
        if req.risk == RiskLevel::WorkspaceWrite && self.session_allow_workspace_write {
            return Ok(());
        }
        match sink.request_approval(&req) {
            ApprovalDecision::AllowOnce => Ok(()),
            ApprovalDecision::AllowSession => {
                if req.risk == RiskLevel::WorkspaceWrite {
                    self.session_allow_workspace_write = true;
                }
                Ok(())
            }
            ApprovalDecision::AllowAndYolo => {
                self.mode = ApprovalMode::Yolo;
                Ok(())
            }
            ApprovalDecision::Deny(reason) => Err(reason
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("User denied execution of `{}`.", req.tool_name))),
        }
    }
}

/// Detect high-risk desktop shortcut combinations that MUST always prompt even in Computer YOLO mode.
pub fn is_high_risk_computer_keys(keys: &[String]) -> bool {
    let norm: Vec<String> = keys
        .iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    if norm.is_empty() {
        return false;
    }
    let has = |targets: &[&str]| norm.iter().any(|k| targets.contains(&k.as_str()));
    let has_win = has(&["win", "lwin", "rwin", "meta", "super", "cmd", "command"]);
    let has_ctrl = has(&["ctrl", "control", "lctrl", "rctrl"]);
    let has_alt = has(&["alt", "menu", "lalt", "ralt"]);
    let has_del = has(&["del", "delete"]);
    let has_f4 = has(&["f4"]);
    let has_w = has(&["w"]);

    has_win || (has_ctrl && has_alt && has_del) || (has_alt && has_f4) || (has_ctrl && has_w)
}

fn classify_computer(args: &Value) -> Option<ApprovalRequest> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    // L0 read-only desktop inspection never prompts
    if matches!(action.as_str(), "screenshot" | "windows") {
        return None;
    }

    let window = args
        .get("window")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("当前前台窗口");

    let keys: Vec<String> = args
        .get("keys")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let risk = if action == "key" && is_high_risk_computer_keys(&keys) {
        RiskLevel::HighRisk
    } else {
        RiskLevel::ShellOrExternal
    };

    let summary = match action.as_str() {
        "focus" => format!("聚焦窗口 [{}]", window),
        "paste" => {
            let n = args
                .get("text")
                .and_then(Value::as_str)
                .map(|s| s.chars().count())
                .unwrap_or(0);
            format!("无痕粘贴 {} 字 -> [{}]", n, window)
        }
        "type" => {
            let n = args
                .get("text")
                .and_then(Value::as_str)
                .map(|s| s.chars().count())
                .unwrap_or(0);
            format!("键入 {} 字 -> [{}]", n, window)
        }
        "key" => format!("发送按键 [{}] -> [{}]", keys.join("+"), window),
        "click" => format!(
            "点击 ({}, {}) {} -> [{}]",
            args.get("x").and_then(Value::as_i64).unwrap_or(0),
            args.get("y").and_then(Value::as_i64).unwrap_or(0),
            args.get("button").and_then(Value::as_str).unwrap_or("left"),
            window
        ),
        "double_click" => format!(
            "双击 ({}, {}) {} -> [{}]",
            args.get("x").and_then(Value::as_i64).unwrap_or(0),
            args.get("y").and_then(Value::as_i64).unwrap_or(0),
            args.get("button").and_then(Value::as_str).unwrap_or("left"),
            window
        ),
        "scroll" => format!(
            "滚轮 ({}, {}) delta={} -> [{}]",
            args.get("x").and_then(Value::as_i64).unwrap_or(0),
            args.get("y").and_then(Value::as_i64).unwrap_or(0),
            args.get("delta").and_then(Value::as_i64).unwrap_or(0),
            window
        ),
        "drag" => format!(
            "拖拽 ({},{}) -> ({},{}) [{}]",
            args.get("x").and_then(Value::as_i64).unwrap_or(0),
            args.get("y").and_then(Value::as_i64).unwrap_or(0),
            args.get("x2").and_then(Value::as_i64).unwrap_or(0),
            args.get("y2").and_then(Value::as_i64).unwrap_or(0),
            window
        ),
        other => format!("computer action={}", other),
    };

    Some(ApprovalRequest {
        tool_name: "computer".to_string(),
        risk,
        target: window.to_string(),
        summary,
    })
}

pub fn is_high_risk_command(command: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)(?:",
            r"\brm\s+-[a-z]*r[a-z]*f|\brm\s+-[a-z]*f[a-z]*r",
            r"|\bgit\s+reset\s+--hard",
            r"|\bgit\s+clean\s+-[a-z]*f",
            r"|\bdel\s+/[sqf]",
            r"|\brmdir\s+/s",
            r"|\bRemove-Item[^\n]*-Recurse",
            r"|\b(?:curl|wget)\b[^\n]*\|\s*(?:ba|z|da)?sh\b",
            r"|\b(?:iwr|irm|Invoke-WebRequest|Invoke-RestMethod)\b[^\n]*\|\s*(?:iex|Invoke-Expression)\b",
            r"|\bformat\s+[a-z]:",
            r"|(?:^|[;&|]\s*)format\s+/",
            r"|\bdiskpart\b",
            r"|\breg\s+delete\b",
            r"|\bshutdown\b",
            r")"
        ))
        .expect("INVARIANT: static regex")
    });
    re.is_match(command)
}

fn normalize_lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_best_effort(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    let mut tail = Vec::new();
    let mut cur = p;
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            let mut res = c;
            for seg in tail.into_iter().rev() {
                res.push(seg);
            }
            return normalize_lexical(&res);
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) if parent != cur => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return normalize_lexical(p),
        }
    }
}

pub fn is_path_inside_workspace(target: &Path, cwd: &Path) -> bool {
    let abs_target = if target.is_absolute() {
        target.to_path_buf()
    } else {
        cwd.join(target)
    };
    let norm_cwd = canonicalize_best_effort(cwd);
    let norm_target = canonicalize_best_effort(&abs_target);
    if std::path::MAIN_SEPARATOR == '\\' {
        let c = norm_cwd
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        let t = norm_target
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        let c = c.trim_end_matches('/');
        t == c || t.starts_with(&format!("{}/", c))
    } else {
        norm_target.starts_with(&norm_cwd)
    }
}

fn classify_edit_file(args: &Value, cwd: &Path) -> ApprovalRequest {
    let default_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let mut paths: Vec<String> = Vec::new();
    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;

    if let Some(arr) = args.get("edits").and_then(Value::as_array) {
        for item in arr {
            let p = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_path);
            if !p.is_empty() && !paths.iter().any(|x| x == p) {
                paths.push(p.to_string());
            }
            if let Some(old) = item.get("old_text").and_then(Value::as_str) {
                removed_lines += old.lines().count().max(usize::from(!old.is_empty()));
            }
            if let Some(new) = item.get("new_text").and_then(Value::as_str) {
                added_lines += new.lines().count().max(usize::from(!new.is_empty()));
            }
        }
    } else {
        if !default_path.is_empty() {
            paths.push(default_path.to_string());
        }
        if let Some(old) = args.get("old_text").and_then(Value::as_str) {
            removed_lines += old.lines().count().max(usize::from(!old.is_empty()));
        }
        if let Some(new) = args.get("new_text").and_then(Value::as_str) {
            added_lines += new.lines().count().max(usize::from(!new.is_empty()));
        }
    }

    let outside = paths
        .iter()
        .any(|p| !is_path_inside_workspace(Path::new(p), cwd));
    let risk = if outside {
        RiskLevel::ShellOrExternal
    } else {
        RiskLevel::WorkspaceWrite
    };
    let target = if paths.is_empty() {
        "(unspecified path)".to_string()
    } else if paths.len() == 1 {
        paths[0].clone()
    } else {
        format!("{} (+{} files)", paths[0], paths.len() - 1)
    };
    let summary = if outside {
        format!(
            "+{} -{} lines (outside workspace)",
            added_lines, removed_lines
        )
    } else {
        format!("+{} -{} lines", added_lines, removed_lines)
    };
    ApprovalRequest {
        tool_name: "edit_file".to_string(),
        risk,
        target,
        summary,
    }
}

fn classify_write_file(args: &Value, cwd: &Path) -> ApprovalRequest {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let outside = !raw_path.is_empty() && !is_path_inside_workspace(Path::new(raw_path), cwd);
    let risk = if outside {
        RiskLevel::ShellOrExternal
    } else {
        RiskLevel::WorkspaceWrite
    };
    let delete = args.get("delete").and_then(Value::as_bool) == Some(true);
    let summary = if delete {
        if outside {
            "delete file (outside workspace)".to_string()
        } else {
            "delete file".to_string()
        }
    } else {
        let lines = args
            .get("content")
            .and_then(Value::as_str)
            .map(|c| c.lines().count())
            .unwrap_or(0);
        let existed = !raw_path.is_empty() && cwd.join(raw_path).exists();
        let kind = if existed { "overwrite" } else { "new file" };
        if outside {
            format!("{}, {} lines (outside workspace)", kind, lines)
        } else {
            format!("{}, {} lines", kind, lines)
        }
    };
    ApprovalRequest {
        tool_name: "write_file".to_string(),
        risk,
        target: if raw_path.is_empty() {
            "(unspecified path)".to_string()
        } else {
            raw_path.to_string()
        },
        summary,
    }
}

fn classify_shell(args: &Value, cwd: &Path, shell_cwd: &Path) -> Option<ApprovalRequest> {
    if let Some(action) = args
        .get("job_action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // Inspecting background job list/logs is pure L0 read-only
        if matches!(action, "list" | "logs") {
            return None;
        }
        let job_id = args.get("job_id").and_then(Value::as_str).unwrap_or("");
        return Some(ApprovalRequest {
            tool_name: "shell".to_string(),
            risk: RiskLevel::ShellOrExternal,
            target: format!("job_action={} {}", action, job_id)
                .trim()
                .to_string(),
            summary: format!("cwd: {}", cwd.display()),
        });
    }

    let command = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let effective_cwd = args
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|sub| {
            let p = Path::new(sub);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            }
        })
        .unwrap_or_else(|| {
            if shell_cwd.is_dir() {
                shell_cwd.to_path_buf()
            } else {
                cwd.to_path_buf()
            }
        });

    let risk = if is_high_risk_command(command) {
        RiskLevel::HighRisk
    } else {
        RiskLevel::ShellOrExternal
    };
    Some(ApprovalRequest {
        tool_name: "shell".to_string(),
        risk,
        target: command.to_string(),
        summary: format!("cwd: {}", effective_cwd.display()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct ScriptedSink {
        decisions: RefCell<Vec<ApprovalDecision>>,
        seen: Vec<ApprovalRequest>,
    }

    impl ScriptedSink {
        fn new(decisions: Vec<ApprovalDecision>) -> Self {
            Self {
                decisions: RefCell::new(decisions),
                seen: Vec::new(),
            }
        }
    }

    impl UiSink for ScriptedSink {
        fn on_text_delta(&mut self, _text: &str) {}
        fn on_text_done(&mut self) {}
        fn on_tool_start(&mut self, _label: &str) {}
        fn on_tool_result(&mut self, _label: &str, _ok: bool, _summary: &str) {}
        fn on_notice(&mut self, _text: &str) {}
        fn request_approval(&mut self, req: &ApprovalRequest) -> ApprovalDecision {
            self.seen.push(req.clone());
            let mut q = self.decisions.borrow_mut();
            if q.is_empty() {
                ApprovalDecision::Deny(None)
            } else {
                q.remove(0)
            }
        }
    }

    struct NonInteractiveSink;
    impl UiSink for NonInteractiveSink {
        fn on_text_delta(&mut self, _text: &str) {}
        fn on_text_done(&mut self) {}
        fn on_tool_start(&mut self, _label: &str) {}
        fn on_tool_result(&mut self, _label: &str, _ok: bool, _summary: &str) {}
        fn on_notice(&mut self, _text: &str) {}
    }

    #[test]
    fn approval_gate_l0_l1_l2_high_risk_yolo_and_non_tty_behavior() {
        let ws = std::env::temp_dir().join(format!("mcx-approval-ws-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&ws);

        // 1) L0 read-only tools never prompt
        let mut gate = ApprovalGate::new(ApprovalMode::Ask);
        let mut sink = ScriptedSink::new(vec![]);
        for tool in [
            "read_file",
            "read_many_files",
            "list_files",
            "search_files",
            "web_fetch",
            "subagent",
            "update_plan",
        ] {
            assert!(gate.check(tool, "{}", &ws, &ws, &mut sink).is_ok());
        }
        assert!(sink.seen.is_empty(), "L0 tools must never prompt");
        assert!(
            gate.classify("ask_user", r#"{"question":"选哪个?"}"#, &ws, &ws)
                .is_none(),
            "ask_user must be L0 (never prompt)"
        );

        // 2) L1 workspace write prompts once, then AllowSession skips subsequent L1 writes
        let mut sink = ScriptedSink::new(vec![ApprovalDecision::AllowSession]);
        let edit_args = r#"{"path":"src/main.rs","old_text":"a","new_text":"b\nc"}"#;
        assert!(gate
            .check("edit_file", edit_args, &ws, &ws, &mut sink)
            .is_ok());
        assert_eq!(sink.seen.len(), 1);
        assert_eq!(sink.seen[0].risk, RiskLevel::WorkspaceWrite);
        // Second L1 write auto-approved without prompting
        assert!(gate
            .check(
                "write_file",
                r#"{"path":"foo.txt","content":"hi"}"#,
                &ws,
                &ws,
                &mut sink
            )
            .is_ok());
        assert_eq!(sink.seen.len(), 1);

        // 3) Out-of-workspace write is L2 and STILL prompts despite L1 session grant
        let mut sink2 = ScriptedSink::new(vec![ApprovalDecision::Deny(None)]);
        let outside_args = r#"{"path":"../escape.txt","content":"x"}"#;
        assert!(gate
            .check("write_file", outside_args, &ws, &ws, &mut sink2)
            .is_err());
        assert_eq!(sink2.seen.len(), 1);
        assert_eq!(sink2.seen[0].risk, RiskLevel::ShellOrExternal);

        // 4) HighRisk shell never auto-approved by session AllowSession
        let mut sink3 = ScriptedSink::new(vec![
            ApprovalDecision::AllowSession,
            ApprovalDecision::Deny(None),
        ]);
        let danger = r#"{"command":"rm -rf /tmp/foo"}"#;
        assert!(gate.check("shell", danger, &ws, &ws, &mut sink3).is_ok());
        assert_eq!(sink3.seen[0].risk, RiskLevel::HighRisk);
        assert!(gate.check("shell", danger, &ws, &ws, &mut sink3).is_err());
        assert_eq!(sink3.seen.len(), 2, "HighRisk must prompt every time");

        // 5) YOLO bypasses everything without prompting
        let mut yolo = ApprovalGate::new(ApprovalMode::Yolo);
        let mut sink4 = ScriptedSink::new(vec![]);
        assert!(yolo.check("shell", danger, &ws, &ws, &mut sink4).is_ok());
        assert!(sink4.seen.is_empty());

        // 6) Non-TTY default UiSink::request_approval fails closed cleanly in Ask mode
        let mut ask = ApprovalGate::new(ApprovalMode::Ask);
        let mut non_tty = NonInteractiveSink;
        let err = ask
            .check(
                "write_file",
                r#"{"path":"a.txt","content":"x"}"#,
                &ws,
                &ws,
                &mut non_tty,
            )
            .unwrap_err();
        assert!(err.contains("--yolo"));

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn allow_and_yolo_switches_mode_and_bypasses_subsequent_prompts() {
        let cwd = std::env::temp_dir();
        let mut gate = ApprovalGate::new(ApprovalMode::Ask);
        let mut sink = ScriptedSink::new(vec![ApprovalDecision::AllowAndYolo]);
        assert!(gate
            .check("shell", r#"{"command":"echo hi"}"#, &cwd, &cwd, &mut sink)
            .is_ok());
        assert_eq!(gate.mode(), ApprovalMode::Yolo);
        assert!(gate
            .check("shell", r#"{"command":"rm -rf tmp"}"#, &cwd, &cwd, &mut sink)
            .is_ok());
        assert_eq!(sink.seen.len(), 1);

        let mut cgate = ApprovalGate::new_with_computer(ApprovalMode::Ask, ComputerMode::Ask);
        let mut csink = ScriptedSink::new(vec![ApprovalDecision::AllowAndYolo]);
        assert!(cgate
            .check("computer", r#"{"action":"click","x":10,"y":10}"#, &cwd, &cwd, &mut csink)
            .is_ok());
        assert_eq!(cgate.computer_mode(), ComputerMode::Yolo);
    }
}
