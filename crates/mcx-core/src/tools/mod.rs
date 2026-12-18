//! Built-in tool schemas (14 core + optional `computer`) and unified dispatcher.

pub mod computer;
pub mod edit;
pub mod fs_tools;
pub mod outline;
pub mod shaper;
pub mod shell;
pub mod web;

use crate::config::Config;
use crate::jobs::JobManager;
use crate::undo::UndoStack;
use edit::{edit_file_tool, write_file_tool, FileDiff};
use fs_tools::{
    list_files_tool, read_file_tool, read_many_files_tool, search_files_tool, view_image_tool,
};
use mcx_gw::ContentPart;
use serde::Deserialize;
use serde_json::{json, Value};
use shell::run_shell_with_yield;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tokio::sync::watch;
use web::web_fetch_tool;

/// Single source of truth for all 14 built-in tools: parsing, parallel safety,
/// and subagent read-only allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolName {
    EditFile,
    WriteFile,
    SearchFiles,
    CodeOutline,
    ReadFile,
    ReadManyFiles,
    ListFiles,
    ViewImage,
    Shell,
    UpdatePlan,
    WebFetch,
    Subagent,
    Computer,
    AskUser,
    UndoHistory,
}

impl ToolName {
    pub const ALL: &'static [ToolName] = &[
        Self::EditFile,
        Self::WriteFile,
        Self::SearchFiles,
        Self::CodeOutline,
        Self::ReadFile,
        Self::ReadManyFiles,
        Self::ListFiles,
        Self::ViewImage,
        Self::Shell,
        Self::UpdatePlan,
        Self::WebFetch,
        Self::Subagent,
        Self::Computer,
        Self::AskUser,
        Self::UndoHistory,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "edit_file" => Some(Self::EditFile),
            "write_file" => Some(Self::WriteFile),
            "search_files" => Some(Self::SearchFiles),
            "code_outline" => Some(Self::CodeOutline),
            "read_file" => Some(Self::ReadFile),
            "read_many_files" => Some(Self::ReadManyFiles),
            "list_files" => Some(Self::ListFiles),
            "view_image" => Some(Self::ViewImage),
            "shell" => Some(Self::Shell),
            "update_plan" => Some(Self::UpdatePlan),
            "web_fetch" => Some(Self::WebFetch),
            "subagent" => Some(Self::Subagent),
            "computer" => Some(Self::Computer),
            "ask_user" => Some(Self::AskUser),
            "undo_history" => Some(Self::UndoHistory),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EditFile => "edit_file",
            Self::WriteFile => "write_file",
            Self::SearchFiles => "search_files",
            Self::CodeOutline => "code_outline",
            Self::ReadFile => "read_file",
            Self::ReadManyFiles => "read_many_files",
            Self::ListFiles => "list_files",
            Self::ViewImage => "view_image",
            Self::Shell => "shell",
            Self::UpdatePlan => "update_plan",
            Self::WebFetch => "web_fetch",
            Self::Subagent => "subagent",
            Self::Computer => "computer",
            Self::AskUser => "ask_user",
            Self::UndoHistory => "undo_history",
        }
    }

    pub const fn is_parallel_safe(self) -> bool {
        matches!(
            self,
            Self::ReadFile
                | Self::ReadManyFiles
                | Self::SearchFiles
                | Self::CodeOutline
                | Self::ListFiles
                | Self::ViewImage
                | Self::WebFetch
                | Self::Subagent
        )
    }

    pub const fn is_subagent_allowed(self) -> bool {
        matches!(
            self,
            Self::ReadFile
                | Self::ReadManyFiles
                | Self::ListFiles
                | Self::SearchFiles
                | Self::CodeOutline
                | Self::WebFetch
        )
    }
}

#[derive(Debug, Default, Deserialize)]
struct ReadFileArgs {
    #[serde(default)]
    path: String,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct ListFilesArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
}

/// Shell backend selected for a `shell` tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShellKind {
    #[default]
    PowerShell,
    Bash,
}

impl ShellKind {
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::PowerShell);
        };
        match s.to_ascii_lowercase().as_str() {
            "powershell" | "pwsh" => Ok(Self::PowerShell),
            "bash" => Ok(Self::Bash),
            other => Err(format!(
                "未知 shell：{}（仅支持 powershell / bash）",
                other
            )),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ShellArgs {
    #[serde(default)]
    command: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    timeout_sec: Option<u64>,
    #[serde(default)]
    yield_after_sec: Option<u64>,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    job_action: Option<String>,
    #[serde(default)]
    job_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PlanStepInput {
    step: String,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct UpdatePlanArgs {
    #[serde(default)]
    explanation: Option<String>,
    #[serde(default)]
    plan: Vec<PlanStepInput>,
}

#[derive(Debug, Clone)]
pub struct PlanStep {
    pub step: String,
    pub status: String,
}

#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    pub ok: bool,
    pub text: String,
    pub diffs: Vec<FileDiff>,
    pub image_part: Option<ContentPart>,
    pub plan_update: Option<(Option<String>, Vec<PlanStep>)>,
    pub compact_summary: Option<String>,
}

impl ToolResult {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            ok: true,
            text: text.into(),
            ..Default::default()
        }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: text.into(),
            ..Default::default()
        }
    }
}

/// Visible top-level desktop window metadata returned by `PlatformHooks::list_windows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: u64,
    pub pid: u32,
    pub process: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub minimized: bool,
    pub is_self: bool,
}

/// Physical capture rectangle & scaled output image size returned by `PlatformHooks::capture_region`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureMeta {
    pub phys_x: i32,
    pub phys_y: i32,
    pub phys_w: i32,
    pub phys_h: i32,
    pub img_w: u32,
    pub img_h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseOp {
    Click {
        phys_x: i32,
        phys_y: i32,
        button: MouseButton,
        count: u8,
    },
    Scroll {
        phys_x: i32,
        phys_y: i32,
        delta_y: i32,
    },
    Drag {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        button: MouseButton,
    },
}

/// Platform hooks injected from `mcx-win` so `mcx-core` stays free of `#[cfg(windows)]`.
pub trait PlatformHooks: Send + Sync {
    fn is_windows(&self) -> bool;
    fn build_shell_command(&self, command: &str, cwd: &Path) -> tokio::process::Command;
    fn build_shell_command_with(
        &self,
        shell: ShellKind,
        command: &str,
        cwd: &Path,
    ) -> std::io::Result<tokio::process::Command> {
        let _ = shell;
        Ok(self.build_shell_command(command, cwd))
    }
    fn spawn_shell_command(
        &self,
        command: &str,
        cwd: &Path,
    ) -> std::io::Result<tokio::process::Child> {
        let mut cmd = self.build_shell_command(command, cwd);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd.spawn()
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
    fn warmup_shell(&self) {}
    fn shutdown_warm_shell(&self) {}
    fn kill_process_tree(&self, pid: Option<u32>);
    fn capture_screen(&self, out_path: &Path) -> Result<(), String>;
    fn copy_to_clipboard(&self, _text: &str) -> bool {
        false
    }
    fn get_clipboard_text(&self) -> Option<String> {
        None
    }
    fn pick_folder_dialog(&self) -> Option<PathBuf> {
        None
    }
    fn clipboard_image(&self, _out_path: &Path) -> bool {
        false
    }
    fn global_tool_cancel_gen(&self) -> u64 {
        0
    }
    fn ensure_global_cancel_hotkey(&self) {}
    /// Return `(default_shell_label, bash_available)` for `/doctor` diagnostics.
    fn shell_probe(&self) -> (String, bool) {
        let bash_ok = std::process::Command::new("bash")
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        ("/bin/sh".to_string(), bash_ok)
    }
    fn capture_region(
        &self,
        _rect: Option<(i32, i32, i32, i32)>,
        _out_path: &Path,
        _max_width: u32,
    ) -> Result<CaptureMeta, String> {
        Err("Computer Use `capture_region` is not supported on this platform".to_string())
    }
    fn list_windows(&self) -> Result<Vec<WindowInfo>, String> {
        Err("Computer Use `list_windows` is not supported on this platform".to_string())
    }
    fn focus_window(&self, _hwnd: u64) -> Result<WindowInfo, String> {
        Err("Computer Use `focus_window` is not supported on this platform".to_string())
    }
    fn foreground_window(&self) -> Result<Option<WindowInfo>, String> {
        Err("Computer Use `foreground_window` is not supported on this platform".to_string())
    }
    fn send_mouse(&self, _op: MouseOp) -> Result<(), String> {
        Err("Computer Use `send_mouse` is not supported on this platform".to_string())
    }
    fn send_keys(&self, _keys: &[String]) -> Result<(), String> {
        Err("Computer Use `send_keys` is not supported on this platform".to_string())
    }
    fn send_unicode_text(&self, _text: &str) -> Result<(), String> {
        Err("Computer Use `send_unicode_text` is not supported on this platform".to_string())
    }
}

/// Default POSIX platform implementation (used in Linux tests and non-Windows hosts).
pub struct DefaultPosixPlatform;

impl PlatformHooks for DefaultPosixPlatform {
    fn is_windows(&self) -> bool {
        false
    }

    fn build_shell_command(&self, command: &str, cwd: &Path) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-lc", command]).current_dir(cwd);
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
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        cmd
    }

    fn kill_process_tree(&self, pid: Option<u32>) {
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

    fn capture_screen(&self, _out_path: &Path) -> Result<(), String> {
        Err("Screen capture is not supported on this platform; pass an image path instead".to_string())
    }
}

pub fn format_p3_error(what: &str, why: &str, next: &str) -> String {
    format!("✗ {}\n原因：{}\n下一步：{}", what, why, next)
}

pub fn middle_truncate(
    text: &str,
    max_chars: usize,
    head_chars: usize,
    tail_chars: usize,
) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(head_chars).collect();
    let tail: String = text
        .chars()
        .skip(total.saturating_sub(tail_chars))
        .collect();
    let omitted = total.saturating_sub(head_chars + tail_chars);
    format!("{}\n... [省略中间 {} 字符] ...\n{}", head, omitted, tail)
}

/// Core built-in tool schemas (13 always-on tools).
pub fn tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "Replace exact text in existing files. Pass path + old_text (include 1-2 lines of context so it is unique) + new_text. Use edits[] for several changes at once; give an edit its own path to touch multiple files in ONE atomic call (nothing is written unless every edit matches). Indent differences are auto-corrected, read_file line-number prefixes (\"123: \") are tolerated, and failures return the nearest file snippet. Example: {\"path\":\"src/lib.rs\",\"edits\":[{\"old_text\":\"a\",\"new_text\":\"b\"}]}",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Default file path; individual entries in edits[] may override it" },
                        "old_text": { "type": "string" },
                        "new_text": { "type": "string" },
                        "replace_all": { "type": "boolean" },
                        "edits": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "path": { "type": "string", "description": "File path for this edit (defaults to top-level path)" },
                                    "old_text": { "type": "string" },
                                    "new_text": { "type": "string" },
                                    "replace_all": { "type": "boolean" }
                                },
                                "required": ["old_text", "new_text"]
                            }
                        }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Create or fully rewrite a file. Set delete: true to remove one. Previous state is auto-snapshotted for /undo.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" },
                        "delete": { "type": "boolean" }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_files",
                "description": "Search file contents by keyword or regex across the project (uses ripgrep when available), or pass files_only: true for fast filename/path search (`rg --files`). Supports optional glob file filter (e.g. \"*.ts\"). Safe to call in parallel.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "path": { "type": "string" },
                        "ext": { "type": "string" },
                        "glob": { "type": "string", "description": "Optional filename glob filter (e.g. \"*.rs\", \"*config*\")" },
                        "regex": { "type": "boolean" },
                        "files_only": { "type": "boolean", "description": "true = search filenames/paths instead of file contents (fast ripgrep --files)" }
                    },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file by line range (default 500 lines). Always read before editing. Safe to call in parallel.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "number" },
                        "end_line": { "type": "number" }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_many_files",
                "description": "Read up to 20 files concurrently in one call to save round-trips.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "paths": { "type": "array", "items": { "type": "string" } },
                        "max_lines_per_file": { "type": "number" }
                    },
                    "required": ["paths"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_files",
                "description": "List the project tree (up to 5 levels, 400 entries) with file sizes, or run fast filename/path search via `glob` (`rg --files --iglob`, e.g. glob: \"*config*\"). Directories end with `/`. Safe to call in parallel.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "glob": { "type": "string", "description": "Optional filename/path glob pattern for fast file search (`rg --files --iglob`)" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "view_image",
                "description": "Look at an image. Pass path to open an existing file; pass nothing (or screenshot: true) to grab the current screen and look at that.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Image file path; omit to capture the current screen" },
                        "detail": { "type": "string", "enum": ["auto", "low", "high"] },
                        "screenshot": { "type": "boolean", "description": "true = capture the current screen first" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "shell",
                "description": "Run a shell command (Windows PowerShell default for Windows-native/.ps1 tasks, UTF-8 output preconfigured; or pass `shell: \"bash\"` for Git Bash on heredoc, multi-line scripts, or Unix pipes/quoting; POSIX sh/bash on non-Windows; no sandbox, default 180s timeout). Foreground commands auto-detach into a background job slot after `yield_after_sec` (default 90s when `timeout_sec` is omitted; an explicit `timeout_sec` never auto-detaches; pass `yield_after_sec: 0` to force waiting until completion). Pass `background: true` to launch directly in a background slot (up to 8 concurrent jobs) and manage slots via `job_action` (`list` | `logs` | `stop`) + `job_id`. Working directory defaults to project root (pass optional `cwd` and `timeout_sec` 10-600). Example: {\"job_action\":\"logs\",\"job_id\":\"job-1\"}",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to execute (required unless job_action is set)" },
                        "summary": { "type": "string", "description": "Optional short plain-language label (3-10 chars, e.g. 'run tests') shown to the user before the command" },
                        "cwd": { "type": "string", "description": "Optional subdirectory relative to workspace (or absolute path)" },
                        "shell": { "type": "string", "enum": ["powershell", "bash"], "description": "Optional shell: powershell (default on Windows for native/.ps1) or bash (Git Bash for heredoc, multi-line scripts, Unix pipes/quoting)" },
                        "timeout_sec": { "type": "number", "description": "Optional timeout in seconds (10-600); explicit timeout_sec disables auto-detach unless yield_after_sec is also set" },
                        "yield_after_sec": { "type": "number", "description": "Optional seconds before auto-detaching a still-running command into a background job (default 90 when timeout_sec is omitted; 0 disables auto-detach)" },
                        "background": { "type": "boolean", "description": "true = run in a background job slot and return job_id immediately" },
                        "job_action": { "type": "string", "enum": ["list", "logs", "stop"], "description": "Inspect or stop background jobs" },
                        "job_id": { "type": "string", "description": "Target job ID for logs/stop (e.g. \"job-1\", or \"all\" for stop)" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "update_plan",
                "description": "Create or update a task plan before tasks with 3+ steps; update status as you progress.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "explanation": { "type": "string" },
                        "plan": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "step": { "type": "string" },
                                    "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                                },
                                "required": ["step", "status"]
                            }
                        }
                    },
                    "required": ["plan"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "web_fetch",
                "description": "Fetch an HTTP(S) webpage as clean plain text (`url`) OR run keyless web search (`query`, DuckDuckGo with Bing fallback). Example: {\"url\":\"https://example.com\"} or {\"query\":\"rust tokio watch\",\"max_results\":6}",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "Full http:// or https:// URL (mutually exclusive with query)" },
                        "query": { "type": "string", "description": "Keyless web search query (mutually exclusive with url)" },
                        "max_results": { "type": "integer", "description": "Maximum search results (1-10, default 6)" },
                        "max_chars": { "type": "integer", "description": "Maximum characters returned for webpage fetch (default 16000)" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "subagent",
                "description": "Spawn a lightweight, context-isolated read-only subagent to explore files, trace call chains, or audit code without polluting the main conversation context. Safe to call in parallel for independent research questions; returns a concise summary with file:line citations.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "task": { "type": "string", "description": "Clear, specific read-only research task" },
                        "scope": { "type": "string", "description": "Optional target subdirectory or file scope" },
                        "max_steps": { "type": "integer", "description": "Optional step limit (1-12, default 8)" },
                        "model": { "type": "string", "description": "Optional model override for the subagent" }
                    },
                    "required": ["task"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "ask_user",
                "description": "Ask the user a concise clarifying question inside the current turn with optional 2-5 choices (plus automatic custom free-text option). Use ONLY when there is a genuine ambiguity or key decision that materially changes the outcome; never use for trivial defaults.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "question": { "type": "string", "description": "Short, clear question title" },
                        "options": {
                            "type": "array",
                            "maxItems": 5,
                            "description": "Optional 2-5 choices; omit for a single-line free-text prompt",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "label": { "type": "string", "description": "Short option label" },
                                    "description": { "type": "string", "description": "Optional brief explanation" }
                                },
                                "required": ["label"]
                            }
                        }
                    },
                    "required": ["question"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "undo_history",
                "description": "Inspect or restore per-turn file snapshots (/undo stack). `list` and `diff` are read-only; `restore` rolls back the latest snapshotted turn and always requires explicit user confirmation.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["list", "diff", "restore"],
                            "description": "list = show restorable turns and files; diff = inspect latest snapshot diff; restore = roll back latest turn (always requires user confirmation)"
                        }
                    },
                    "required": ["action"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "code_outline",
                "description": "Return a compact, line-numbered structural skeleton of top-level definitions (struct/enum/trait/impl/fn/class/def/interface/type/func) for a single source file or directory. Pure read-only, skips target/.git and respects .gitignore. Use before targeted read_file calls in unfamiliar code.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Target file or directory path (default '.')" },
                        "max_chars": { "type": "integer", "description": "Output character budget (1000-64000, default 12000)" },
                        "max_depth": { "type": "integer", "description": "Directory scan depth limit (1-10, default 4)" },
                        "max_files": { "type": "integer", "description": "Maximum source files scanned in directory mode (1-200, default 60)" }
                    }
                }
            }
        }),
    ]
}

/// Active tool schemas: returns the 14 core tools, appending `computer` only when `computer_enabled` is true.
pub fn tool_schemas_for(computer_enabled: bool) -> Vec<Value> {
    let mut list = tool_schemas();
    if computer_enabled {
        list.push(computer::computer_tool_schema());
    }
    list
}

pub fn is_parallel_safe_tool(name: &str) -> bool {
    ToolName::parse(name).is_some_and(ToolName::is_parallel_safe)
}

pub struct ToolContext<'a> {
    pub cwd: &'a Path,
    pub shell_cwd: &'a mut PathBuf,
    pub exe_dir: Option<&'a Path>,
    pub cfg: &'a Config,
    pub undo_stack: &'a mut UndoStack,
    pub read_stamps: &'a mut HashMap<PathBuf, Option<SystemTime>>,
    pub jobs: &'a JobManager,
    pub platform: &'a dyn PlatformHooks,
}

fn parse_typed_args<T: serde::de::DeserializeOwned>(
    tool: ToolName,
    args: &Value,
) -> Result<T, Box<ToolResult>> {
    serde_json::from_value::<T>(args.clone()).map_err(|e| {
        Box::new(ToolResult::err(format_p3_error(
            &format!("{} 参数格式无效", tool.as_str()),
            &e.to_string(),
            "请按工具 schema 传入正确类型与必填字段后重试",
        )))
    })
}

/// Strip Windows verbatim prefix (`\\?\` / `//?/`) and format cleanly relative to `cwd` when inside it.
fn clean_snapshot_display_path(p: &Path, cwd: &Path) -> String {
    let strip_verbatim = |path: &Path| -> String {
        let s = path.to_string_lossy().replace('\\', "/");
        s.strip_prefix("//?/").unwrap_or(&s).to_string()
    };
    let clean_p = strip_verbatim(p);
    let canon_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let clean_cwd = strip_verbatim(&canon_cwd);
    let cwd_prefix = if clean_cwd.ends_with('/') {
        clean_cwd.clone()
    } else {
        format!("{}/", clean_cwd)
    };
    if std::path::MAIN_SEPARATOR == '\\' {
        let lp = clean_p.to_ascii_lowercase();
        let lc = cwd_prefix.to_ascii_lowercase();
        if lp.starts_with(&lc) {
            return clean_p[cwd_prefix.len()..].to_string();
        }
    } else if let Some(rel) = clean_p.strip_prefix(&cwd_prefix) {
        return rel.to_string();
    }
    clean_p
}

/// Unified auto-detach threshold calculation:
/// - `Some(0)` -> never auto-detach
/// - `Some(s)` -> clamp to `2s..=300s`
/// - `None` + explicit `timeout_sec` -> never auto-detach (wait full timeout)
/// - `None` + omitted `timeout_sec` -> default `90s`
fn resolve_yield_ms(yield_after_sec: Option<u64>, explicit_timeout: bool) -> Option<u64> {
    match yield_after_sec {
        Some(0) => None,
        Some(s) => Some(s.saturating_mul(1000).clamp(2_000, 300_000)),
        None if explicit_timeout => None,
        None => Some(90_000),
    }
}

async fn run_shell_tool(
    args: ShellArgs,
    ctx: &mut ToolContext<'_>,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> ToolResult {
    if let Some(action) = args
        .job_action
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let job_id = args.job_id.as_deref().unwrap_or("");
        return match action {
            "list" => ToolResult::ok(ctx.jobs.list()),
            "logs" => match ctx.jobs.logs(job_id, 16_000) {
                Ok(t) => ToolResult::ok(t),
                Err(e) => ToolResult::err(e),
            },
            "stop" => match ctx.jobs.stop(job_id, ctx.platform) {
                Ok(t) => ToolResult::ok(t),
                Err(e) => ToolResult::err(e),
            },
            other => ToolResult::err(format!(
                "未知 job_action：{}（仅支持 list / logs / stop）",
                other
            )),
        };
    }

    let explicit_cwd = args.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let target_cwd = match explicit_cwd {
        Some(sub) => {
            let p = if Path::new(sub).is_absolute() {
                PathBuf::from(sub)
            } else {
                ctx.cwd.join(sub)
            };
            if !p.is_dir() {
                return ToolResult::err(format!("shell working directory does not exist: {}", sub));
            }
            p
        }
        None => {
            if ctx.shell_cwd.is_dir() {
                ctx.shell_cwd.clone()
            } else {
                ctx.cwd.to_path_buf()
            }
        }
    };

    let shell_kind = match ShellKind::parse(args.shell.as_deref()) {
        Ok(k) => k,
        Err(e) => return ToolResult::err(e),
    };

    let cmd = args.command.as_str();
    if args.background {
        return match ctx.jobs.spawn_with_shell(cmd, &target_cwd, shell_kind, ctx.platform) {
            Ok(t) => ToolResult::ok(t),
            Err(e) => ToolResult::err(e),
        };
    }

    let explicit_timeout = args.timeout_sec;
    let timeout_ms = explicit_timeout
        .map(|s| s.saturating_mul(1000).clamp(10_000, 600_000))
        .unwrap_or(ctx.cfg.shell_timeout_ms);
    let yield_after_ms = resolve_yield_ms(args.yield_after_sec, explicit_timeout.is_some());

    let might_write = shell::writes_to_disk(cmd) || shell::is_dangerous_command(cmd);
    let pre_snaps: Vec<(PathBuf, Vec<u8>)> = if might_write {
        let targets = shell::collect_shell_snapshot_targets(cmd, &target_cwd, ctx.read_stamps);
        let mut added = Vec::new();
        for p in targets {
            if !ctx.undo_stack.has_snapshot(&p) {
                if let Ok(bytes) = std::fs::read(&p) {
                    ctx.undo_stack.snapshot(&p);
                    added.push((p, bytes));
                }
            }
        }
        added
    } else {
        Vec::new()
    };

    let outcome = run_shell_with_yield(
        cmd,
        &target_cwd,
        shell_kind,
        timeout_ms,
        yield_after_ms,
        ctx.cfg.shell_output_chars,
        cancel,
        ctx.platform,
        ctx.jobs,
    )
    .await;
    let detached = outcome.detached;
    let mut res = outcome.result;

    // Track explicit `cd` / `Set-Location` across calls when command finished and succeeded
    if !detached && res.ok && explicit_cwd.is_none() {
        if let Some(next_dir) = shell::resolve_shell_cd(cmd, &target_cwd, ctx.cwd) {
            *ctx.shell_cwd = next_dir;
        }
    }
    let effective_cwd = if explicit_cwd.is_some() {
        &target_cwd
    } else {
        ctx.shell_cwd.as_path()
    };
    let canon_root = std::fs::canonicalize(ctx.cwd).unwrap_or_else(|_| ctx.cwd.to_path_buf());
    let canon_eff =
        std::fs::canonicalize(effective_cwd).unwrap_or_else(|_| effective_cwd.to_path_buf());
    if canon_eff != canon_root {
        let rel = canon_eff
            .strip_prefix(&canon_root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| canon_eff.to_string_lossy().to_string());
        res.text = format!("[cwd: {}]\n{}", rel, res.text);
    }

    if !pre_snaps.is_empty() {
        if detached {
            res.text.push_str(
                "\n🛡 [shell 自动快照] 命令已转入后台，本会话已知文件的 /undo 快照已保留（未清理）。",
            );
        } else {
            let cand_paths: Vec<PathBuf> = pre_snaps.iter().map(|(p, _)| p.clone()).collect();
            ctx.undo_stack.prune_unchanged(&cand_paths);
            let mut modified = 0usize;
            let mut warnings = Vec::new();
            for (p, before) in &pre_snaps {
                let rel = clean_snapshot_display_path(p, ctx.cwd);
                match std::fs::read(p) {
                    Ok(after) if &after == before => {}
                    Ok(after) => {
                        modified += 1;
                        let pre_lines = String::from_utf8_lossy(before).lines().count();
                        let post_lines = String::from_utf8_lossy(&after).lines().count();
                        if pre_lines >= 30 && post_lines * 3 < pre_lines {
                            warnings.push(format!(
                                "⚠ [自动防毁保护] shell 大幅截断了 {}（原 {} 行 → 现 {} 行），原文件已自动存入 /undo！",
                                rel, pre_lines, post_lines
                            ));
                        }
                    }
                    Err(_) => {
                        modified += 1;
                        warnings.push(format!(
                            "⚠ [自动防毁保护] shell 删除了 {}，原文件已自动存入 /undo！",
                            rel
                        ));
                    }
                }
            }
            if !warnings.is_empty() {
                res.text.push_str(&format!("\n{}", warnings.join("\n")));
            } else if modified > 0 {
                res.text.push_str(&format!(
                    "\n🛡 [shell 自动快照] 已为 {} 个被改动文件保留 /undo 快照。",
                    modified
                ));
            } else if shell::is_dangerous_command(cmd) {
                res.text.push_str(
                    "\n⚠ 该命令涉及系统/不可逆删除操作，且未命中本会话已知文件的 /undo 快照，无法通过 /undo 恢复。",
                );
            }
        }
    } else if shell::is_dangerous_command(cmd) {
        res.text.push_str(
            "\n⚠ 该命令涉及系统/不可逆删除操作，未命中本会话已知文件的 /undo 快照，无法通过 /undo 恢复。",
        );
    }
    res
}

/// Execute one of the 5 blocking filesystem/search read-only tools (`read_file`,
/// `read_many_files`, `list_files`, `search_files`, `code_outline`). Returns `None` for any other tool.
pub fn execute_readonly_fs_tool(
    tool: ToolName,
    args: &Value,
    cwd: &Path,
    exe_dir: Option<&Path>,
    read_stamps: &mut HashMap<PathBuf, Option<SystemTime>>,
) -> Option<ToolResult> {
    let mut res = match tool {
        ToolName::SearchFiles => search_files_tool(args, cwd, exe_dir),
        ToolName::CodeOutline => outline::code_outline_tool(args, cwd),
        ToolName::ReadFile => match parse_typed_args::<ReadFileArgs>(tool, args) {
            Ok(a) => read_file_tool(&a.path, cwd, a.start_line, a.end_line, read_stamps),
            Err(e) => *e,
        },
        ToolName::ReadManyFiles => read_many_files_tool(args, cwd, read_stamps),
        ToolName::ListFiles => match parse_typed_args::<ListFilesArgs>(tool, args) {
            Ok(a) => list_files_tool(
                a.path.as_deref().unwrap_or("."),
                cwd,
                a.glob.as_deref(),
                exe_dir,
            ),
            Err(e) => *e,
        },
        _ => return None,
    };
    if res.compact_summary.is_none() {
        res.compact_summary = auto_compact_summary(tool, args, &res);
    }
    Some(res)
}

fn brief_line(s: &str, max: usize) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

pub(crate) fn auto_compact_summary(tool: ToolName, args: &Value, res: &ToolResult) -> Option<String> {
    if res.compact_summary.is_some() {
        return None;
    }
    let text = res.text.as_str();
    match tool {
        ToolName::ReadFile => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let start = args.get("start_line").and_then(Value::as_u64).unwrap_or(1);
            let end = args
                .get("end_line")
                .and_then(Value::as_u64)
                .unwrap_or(start.saturating_add(499));
            Some(format!(
                "[read_file] path={} lines={}-{} chars={}",
                path,
                start,
                end,
                text.chars().count()
            ))
        }
        ToolName::ReadManyFiles => {
            let n = args
                .get("paths")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Some(format!(
                "[read_many_files] files={} chars={}",
                n,
                text.chars().count()
            ))
        }
        ToolName::EditFile | ToolName::WriteFile => {
            let plus: usize = res.diffs.iter().map(|d| d.hunks.iter().map(|h| h.added.len()).sum::<usize>()).sum();
            let minus: usize = res.diffs.iter().map(|d| d.hunks.iter().map(|h| h.removed.len()).sum::<usize>()).sum();
            let path = res
                .diffs
                .first()
                .map(|d| d.rel_path.as_str())
                .or_else(|| args.get("path").and_then(Value::as_str))
                .unwrap_or("");
            let status = if res.ok { "ok" } else { "failed" };
            Some(format!(
                "[{}] path={} +{} -{} lines {}",
                tool.as_str(),
                path,
                plus,
                minus,
                status
            ))
        }
        ToolName::SearchFiles => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let mut files = std::collections::HashSet::new();
            let mut matches = 0usize;
            for line in text.lines() {
                if line.starts_with('[') {
                    continue;
                }
                if let Some((file, _)) = line.split_once(':') {
                    files.insert(file.to_string());
                    matches += 1;
                }
            }
            Some(format!(
                "[search_files] query={} matches={} files={}",
                brief_line(query, 80),
                matches,
                files.len()
            ))
        }
        ToolName::CodeOutline => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
            Some(format!(
                "[code_outline] path={} chars={}",
                brief_line(path, 80),
                text.chars().count()
            ))
        }
        ToolName::WebFetch => {
            let target = args
                .get("url")
                .or_else(|| args.get("query"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let conclusion = text
                .lines()
                .find(|l| !l.trim().is_empty() && !l.starts_with("URL:") && !l.starts_with("Search:"))
                .unwrap_or("");
            Some(format!(
                "[web_fetch] target={} | {}",
                brief_line(target, 120),
                brief_line(conclusion, 120)
            ))
        }
        ToolName::Subagent => {
            let task = args.get("task").and_then(Value::as_str).unwrap_or("");
            let conclusion = text
                .lines()
                .find(|l| !l.trim().is_empty() && !l.starts_with('['))
                .unwrap_or("");
            Some(format!(
                "[subagent] task={} | {}",
                brief_line(task, 120),
                brief_line(conclusion, 120)
            ))
        }
        _ => None,
    }
}

/// Shared read-only tool dispatcher (`read_file`, `read_many_files`, `list_files`,
/// `search_files`, `web_fetch`) reused by `execute_tool`, `agent` parallel batches,
/// and `subagent`. Returns `None` for non-read-only tools.
pub async fn execute_readonly_tool(
    tool: ToolName,
    args: &Value,
    cwd: &Path,
    exe_dir: Option<&Path>,
    read_stamps: &mut HashMap<PathBuf, Option<SystemTime>>,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> Option<ToolResult> {
    let mut res = if tool == ToolName::WebFetch {
        web_fetch_tool(args, cancel).await
    } else {
        execute_readonly_fs_tool(tool, args, cwd, exe_dir, read_stamps)?
    };
    if res.compact_summary.is_none() {
        res.compact_summary = auto_compact_summary(tool, args, &res);
    }
    Some(res)
}

pub async fn execute_tool(
    name: &str,
    raw_args: &str,
    ctx: &mut ToolContext<'_>,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> ToolResult {
    let Some(tool) = ToolName::parse(name) else {
        let supported = ToolName::ALL
            .iter()
            .filter(|&&t| {
                t != ToolName::Computer || ctx.cfg.computer_mode != crate::config::ComputerMode::Off
            })
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(" / ");
        return ToolResult::err(format_p3_error(
            &format!("未知工具：{}", name),
            "调用了不存在的工具名",
            &format!("仅支持：{}", supported),
        ));
    };

    let args: Value = match serde_json::from_str(if raw_args.trim().is_empty() {
        "{}"
    } else {
        raw_args
    }) {
        Ok(v) => v,
        Err(_) => {
            return ToolResult::err(format_p3_error(
                &format!("{} 的 arguments 不是合法 JSON", name),
                "模型输出的参数格式畸形",
                "下一轮请用标准 JSON 对象重新调用该工具，确保键名和值都用双引号",
            ));
        }
    };

    if let Some(res) = execute_readonly_tool(
        tool,
        &args,
        ctx.cwd,
        ctx.exe_dir,
        ctx.read_stamps,
        cancel.as_deref_mut(),
    )
    .await
    {
        return res;
    }

    let mut result = match tool {
        ToolName::EditFile => match edit_file_tool(&args, ctx.cwd, ctx.undo_stack, ctx.read_stamps)
        {
            Ok(out) => ToolResult {
                ok: true,
                text: out.text,
                diffs: out.diffs,
                ..Default::default()
            },
            Err(msg) => ToolResult::err(format_p3_error(
                "edit_file 执行失败",
                &msg.chars().take(2400).collect::<String>(),
                "根据上面的错误信息修正参数后重试；若反复失败请换一种实现思路",
            )),
        },
        ToolName::WriteFile => {
            match write_file_tool(&args, ctx.cwd, ctx.undo_stack, ctx.read_stamps) {
                Ok(out) => ToolResult {
                    ok: true,
                    text: out.text,
                    diffs: out.diffs,
                    ..Default::default()
                },
                Err(msg) => ToolResult::err(format_p3_error(
                    "write_file 执行失败",
                    &msg.chars().take(2400).collect::<String>(),
                    "根据上面的错误信息修正参数后重试；若反复失败请换一种实现思路",
                )),
            }
        }
        ToolName::SearchFiles
        | ToolName::CodeOutline
        | ToolName::ReadFile
        | ToolName::ReadManyFiles
        | ToolName::ListFiles
        | ToolName::WebFetch => unreachable!("handled by execute_readonly_tool"),
        ToolName::ViewImage => view_image_tool(&args, ctx.cwd, ctx.platform),
        ToolName::Subagent => {
            let (res, _) = crate::subagent::run_subagent_tool(
                &args,
                ctx.cfg,
                ctx.cwd,
                ctx.exe_dir,
                cancel.map(|rx| rx.clone()),
            )
            .await;
            res
        }
        ToolName::Shell => match parse_typed_args::<ShellArgs>(tool, &args) {
            Ok(a) => run_shell_tool(a, ctx, cancel).await,
            Err(e) => *e,
        },
        ToolName::Computer => {
            let mut session = computer::ComputerSession::default();
            computer::run_computer_tool(&args, ctx, &mut session, cancel).await
        }
        ToolName::AskUser => ToolResult::err(
            "ask_user 仅可在交互回合中调用；当前为非交互模式，请基于合理默认继续或直接说明。",
        ),
        ToolName::UndoHistory => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("list")
                .trim()
                .to_ascii_lowercase();
            match action.as_str() {
                "list" => ToolResult::ok(ctx.undo_stack.format_history(ctx.cwd)),
                "diff" => ToolResult::ok(ctx.undo_stack.format_last_diff(ctx.cwd)),
                "restore" => {
                    let (r, was_current, restored_paths) = ctx.undo_stack.undo_current_or_last();
                    for p in &restored_paths {
                        ctx.read_stamps.remove(p);
                        ctx.read_stamps
                            .remove(&edit::canonical_stamp_path(p));
                    }
                    if r.ok {
                        let scope = if was_current {
                            "本轮未提交改动"
                        } else {
                            "上一已完成轮改动"
                        };
                        ToolResult::ok(format!(
                            "已回滚{}（{} 个文件）：{}",
                            scope,
                            r.count,
                            r.files.join(", ")
                        ))
                    } else {
                        ToolResult::ok("当前没有可回滚的快照。")
                    }
                }
                other => ToolResult::err(format!(
                    "undo_history 未知 action：{}（仅支持 list / diff / restore）",
                    other
                )),
            }
        }
        ToolName::UpdatePlan => match parse_typed_args::<UpdatePlanArgs>(tool, &args) {
            Ok(a) => {
                let items: Vec<PlanStep> = a
                    .plan
                    .into_iter()
                    .map(|p| PlanStep {
                        step: p.step,
                        status: p.status.unwrap_or_else(|| "pending".to_string()),
                    })
                    .collect();
                if items.is_empty() {
                    return ToolResult::ok("计划为空，未更新");
                }
                let done = items.iter().filter(|p| p.status == "completed").count();
                ToolResult {
                    ok: true,
                    text: format!("计划已更新（{}/{} 完成）", done, items.len()),
                    plan_update: Some((a.explanation, items)),
                    ..Default::default()
                }
            }
            Err(e) => *e,
        },
    };
    if result.compact_summary.is_none() {
        result.compact_summary = auto_compact_summary(tool, &args, &result);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{load_config, CliOverrides};
    use std::fs;
    use std::time::UNIX_EPOCH;

    fn tmp_ws(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mcx-p3-{}-{}", tag, nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn schemas_contain_all_core_tools_and_optional_computer_tool() {
        let base = tool_schemas();
        assert_eq!(base.len(), 14);
        let base_names: Vec<&str> = base
            .iter()
            .map(|s| s["function"]["name"].as_str().unwrap())
            .collect();
        assert!(
            !base_names.contains(&"computer"),
            "computer must stay hidden when Off"
        );
        assert!(
            base_names.contains(&"code_outline"),
            "code_outline must always be available"
        );
        assert!(
            base_names.contains(&"ask_user"),
            "ask_user must always be available"
        );
        assert!(
            base_names.contains(&"undo_history"),
            "undo_history must always be available"
        );

        let all = tool_schemas_for(true);
        assert_eq!(all.len(), 15);
        assert_eq!(ToolName::ALL.len(), all.len());
        let all_names: Vec<&str> = all
            .iter()
            .map(|s| s["function"]["name"].as_str().unwrap())
            .collect();
        for want in mcx_gw::KNOWN_TOOLS {
            assert!(all_names.contains(want), "missing tool schema {}", want);
        }
    }

    #[tokio::test]
    async fn edit_file_multi_file_atomic_fuzzy_and_undo() {
        let ws = tmp_ws("atomic");
        fs::write(
            ws.join("a.txt"),
            "fn main() {\n    let x = 1;\n    println!(\"{}\", x);\n}\n",
        )
        .unwrap();
        fs::write(ws.join("b.txt"), "hello world\n").unwrap();

        let cfg = load_config(&CliOverrides::default(), &ws, None, None);
        let mut undo = UndoStack::new(20);
        let mut stamps = HashMap::new();
        let jobs = JobManager::new();
        let plat = DefaultPosixPlatform;

        // 1. Atomic failure: edit 1 matches a.txt, edit 2 fails on b.txt -> NEITHER file written!
        undo.begin_turn();
        let mut shell_cwd = ws.clone();
        let mut ctx = ToolContext {
            cwd: &ws,
            shell_cwd: &mut shell_cwd,
            exe_dir: None,
            cfg: &cfg,
            undo_stack: &mut undo,
            read_stamps: &mut stamps,
            jobs: &jobs,
            platform: &plat,
        };
        let bad = json!({
            "edits": [
                {"path": "a.txt", "old_text": "let x = 1;", "new_text": "let x = 2;"},
                {"path": "b.txt", "old_text": "DOES NOT EXIST", "new_text": "nope"}
            ]
        });
        let res = execute_tool("edit_file", &bad.to_string(), &mut ctx, None).await;
        assert!(!res.ok);
        assert!(fs::read_to_string(ws.join("a.txt"))
            .unwrap()
            .contains("let x = 1;"));
        undo.commit_turn();

        // 2. Fuzzy indent + auto-reindent + multi-file atomic success + /undo restores both!
        undo.begin_turn();
        let mut shell_cwd = ws.clone();
        let mut ctx = ToolContext {
            cwd: &ws,
            shell_cwd: &mut shell_cwd,
            exe_dir: None,
            cfg: &cfg,
            undo_stack: &mut undo,
            read_stamps: &mut stamps,
            jobs: &jobs,
            platform: &plat,
        };
        let good = json!({
            "edits": [
                {"path": "a.txt", "old_text": "let x = 1;", "new_text": "let x = 42;"},
                {"path": "b.txt", "old_text": "hello world", "new_text": "hello rust"}
            ]
        });
        let res = execute_tool("edit_file", &good.to_string(), &mut ctx, None).await;
        assert!(res.ok, "{}", res.text);
        assert!(fs::read_to_string(ws.join("a.txt"))
            .unwrap()
            .contains("    let x = 42;"));
        assert_eq!(
            fs::read_to_string(ws.join("b.txt")).unwrap(),
            "hello rust\n"
        );
        assert_eq!(undo.commit_turn(), 2);

        let rolled = undo.undo_last();
        assert!(rolled.ok);
        assert_eq!(rolled.count, 2);
        assert!(fs::read_to_string(ws.join("a.txt"))
            .unwrap()
            .contains("    let x = 1;"));
        assert_eq!(
            fs::read_to_string(ws.join("b.txt")).unwrap(),
            "hello world\n"
        );

        // 3. Rejects non-UTF8 (GBK) bytes
        fs::write(ws.join("gbk.txt"), [0xC4, 0xE3, 0xBA, 0xC3]).unwrap();
        let mut shell_cwd = ws.clone();
        let mut ctx = ToolContext {
            cwd: &ws,
            shell_cwd: &mut shell_cwd,
            exe_dir: None,
            cfg: &cfg,
            undo_stack: &mut undo,
            read_stamps: &mut stamps,
            jobs: &jobs,
            platform: &plat,
        };
        let gbk_edit = json!({"path": "gbk.txt", "old_text": "a", "new_text": "b"});
        let res = execute_tool("edit_file", &gbk_edit.to_string(), &mut ctx, None).await;
        assert!(!res.ok);
        assert!(res.text.contains("UTF-8"), "{}", res.text);

        let _ = fs::remove_dir_all(ws);
    }

    #[tokio::test]
    async fn search_files_preserves_backslashes_in_content_and_list_files_adds_slash() {
        let ws = tmp_ws("search");
        fs::create_dir_all(ws.join("sub")).unwrap();
        fs::write(ws.join("sub/code.rs"), r#"let s = "\x1b[?1049h";"#).unwrap();

        let cfg = load_config(&CliOverrides::default(), &ws, None, None);
        let mut undo = UndoStack::new(20);
        let mut stamps = HashMap::new();
        let jobs = JobManager::new();
        let plat = DefaultPosixPlatform;
        let mut shell_cwd = ws.clone();
        let mut ctx = ToolContext {
            cwd: &ws,
            shell_cwd: &mut shell_cwd,
            exe_dir: None,
            cfg: &cfg,
            undo_stack: &mut undo,
            read_stamps: &mut stamps,
            jobs: &jobs,
            platform: &plat,
        };

        let sres = execute_tool("search_files", r#"{"query":"1049h"}"#, &mut ctx, None).await;
        assert!(sres.ok);
        assert!(sres.text.contains("sub/code.rs:1:"), "{}", sres.text);
        assert!(
            sres.text.contains(r"\x1b[?1049h"),
            "must NOT mangle content backslashes: {}",
            sres.text
        );

        let lres = execute_tool("list_files", r#"{}"#, &mut ctx, None).await;
        assert!(lres.ok);
        assert!(lres.text.contains("sub/"), "{}", lres.text);

        let fres = execute_tool(
            "search_files",
            r#"{"query":"code","files_only":true}"#,
            &mut ctx,
            None,
        )
        .await;
        assert!(fres.ok, "{}", fres.text);
        assert!(fres.text.contains("sub/code.rs"), "{}", fres.text);

        let _ = fs::remove_dir_all(ws);
    }

    #[tokio::test]
    async fn ps1_bom_and_non_ps1_no_bom_and_edit_preserves_bom() {
        let ws = tmp_ws("ps1-bom");
        let cfg = load_config(&CliOverrides::default(), &ws, None, None);
        let mut undo = UndoStack::new(20);
        let mut stamps = HashMap::new();
        let jobs = JobManager::new();
        let plat = DefaultPosixPlatform;

        let mut shell_cwd = ws.clone();
        let mut ctx = ToolContext {
            cwd: &ws,
            shell_cwd: &mut shell_cwd,
            exe_dir: None,
            cfg: &cfg,
            undo_stack: &mut undo,
            read_stamps: &mut stamps,
            jobs: &jobs,
            platform: &plat,
        };
        let r1 = execute_tool(
            "write_file",
            &json!({"path": "hello.ps1", "content": "# 中文注释\nWrite-Host 'hi'\n"}).to_string(),
            &mut ctx,
            None,
        )
        .await;
        assert!(r1.ok, "{}", r1.text);
        let raw = fs::read(ws.join("hello.ps1")).unwrap();
        assert!(
            raw.starts_with(&[0xEF, 0xBB, 0xBF]),
            ".ps1 must start with UTF-8 BOM"
        );

        // edit_file must match first line despite BOM and preserve BOM after edit
        let r2 = execute_tool(
            "edit_file",
            &json!({"path": "hello.ps1", "old_text": "# 中文注释", "new_text": "# 修改后注释"})
                .to_string(),
            &mut ctx,
            None,
        )
        .await;
        assert!(r2.ok, "{}", r2.text);
        let raw2 = fs::read(ws.join("hello.ps1")).unwrap();
        assert!(
            raw2.starts_with(&[0xEF, 0xBB, 0xBF]),
            "BOM must survive edit"
        );

        // non-.ps1 must NOT get a BOM
        let r3 = execute_tool(
            "write_file",
            r#"{"path":"run.cmd","content":"@echo off\r\necho hi\r\n"}"#,
            &mut ctx,
            None,
        )
        .await;
        assert!(r3.ok);
        let raw3 = fs::read(ws.join("run.cmd")).unwrap();
        assert!(
            !raw3.starts_with(&[0xEF, 0xBB, 0xBF]),
            ".cmd must NOT carry BOM"
        );

        let _ = fs::remove_dir_all(ws);
    }

    #[test]
    fn writes_to_disk_detects_real_writes_without_fd_redirect_false_positives() {
        use crate::tools::shell::writes_to_disk;
        // Real disk writes
        assert!(writes_to_disk("Set-Content a.txt 'hi'"));
        assert!(writes_to_disk("echo hi > out.txt"));
        assert!(writes_to_disk("robocopy a b /MIR"));
        assert!(writes_to_disk("Copy-Item a b"));
        // Pure stream/null redirects must NOT false-positive
        assert!(!writes_to_disk("git log --oneline 2>&1"));
        assert!(!writes_to_disk("cargo test 2>nul"));
        assert!(!writes_to_disk("Get-Process >$null"));
        assert!(!writes_to_disk("Get-ChildItem | Select-Object -First 10"));
    }

    #[tokio::test]
    async fn mcx_md_and_skills_and_js_session_compat() {
        let ws = tmp_ws("compat");
        let home = tmp_ws("compat-home");
        fs::write(ws.join("MCX.md"), "项目规则：只用 MCX").unwrap();
        fs::write(ws.join("AGENTS.md"), "项目根目录 AGENTS 规则").unwrap();
        fs::write(home.join("AGENTS.md"), "全局 AGENTS 不应被加载").unwrap();
        fs::create_dir_all(ws.join(".mcx/skills")).unwrap();
        fs::write(
            ws.join(".mcx/skills/demo.md"),
            "---\nname: demo\ndescription: 示例技能\n---\n详细步骤",
        )
        .unwrap();
        fs::write(ws.join(".mcx/skills/_draft.md"), "忽略我").unwrap();
        fs::write(ws.join(".mcx/skills/README.md"), "忽略说明").unwrap();

        let cfg = load_config(&CliOverrides::default(), &ws, None, Some(&home));
        let sys = crate::prompt::build_system_prompt(&ws, &cfg, false, Some(&home));
        assert!(sys.prompt.contains("项目规则：只用 MCX"));
        assert!(sys.prompt.contains("项目根目录 AGENTS 规则"));
        assert!(!sys.prompt.contains("全局 AGENTS 不应被加载"));
        assert!(
            sys.prompt.find("项目根目录 AGENTS 规则").unwrap()
                < sys.prompt.find("项目规则：只用 MCX").unwrap()
        );
        assert!(sys.prompt.contains("`demo` — 示例技能"));
        assert!(!sys.prompt.contains("_draft"));

        // Verify legacy session JSON deserializes cleanly
        let sdir = crate::session::sessions_dir(Some(&home));
        fs::create_dir_all(&sdir).unwrap();
        let js_session = json!({
            "id": "20261210-232945-c9ha",
            "createdAt": 1733844585000u64,
            "updatedAt": 1733844600000u64,
            "cwd": ws.to_string_lossy(),
            "model": "auto/deepseek-v4.1-flash",
            "title": "### **旧会话标题**",
            "turnCount": 3,
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "你好"},
                {"role": "assistant", "content": "你好！"}
            ]
        });
        fs::write(
            sdir.join("20261210-232945-c9ha.json"),
            js_session.to_string(),
        )
        .unwrap();
        let loaded = crate::session::find_session_by_id_or_latest("latest", &ws, &sdir)
            .expect("must load JS session JSON");
        assert_eq!(loaded.id, "20261210-232945-c9ha");
        assert_eq!(loaded.turn_count, 3);
        assert_eq!(
            crate::session::clean_session_title(&loaded.title),
            "旧会话标题"
        );

        let _ = fs::remove_dir_all(ws);
        let _ = fs::remove_dir_all(home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_ignores_stdin_strips_ansi_and_separates_stderr() {
        // POSIX 专用：这条测试写死了 `/bin/sh` + printf。Windows 上跑不了，
        // 对应覆盖在 `mcx-win` 的 windows_shell_runs_powershell_with_utf8_and_no_window 里。
        let ws = tmp_ws("shell");
        let cfg = load_config(&CliOverrides::default(), &ws, None, None);
        let mut undo = UndoStack::new(20);
        let mut stamps = HashMap::new();
        let jobs = JobManager::new();
        let plat = DefaultPosixPlatform;
        let mut shell_cwd = ws.clone();
        let mut ctx = ToolContext {
            cwd: &ws,
            shell_cwd: &mut shell_cwd,
            exe_dir: None,
            cfg: &cfg,
            undo_stack: &mut undo,
            read_stamps: &mut stamps,
            jobs: &jobs,
            platform: &plat,
        };

        let res = execute_tool(
            "shell",
            r#"{"command":"printf '\\033[31mhello中文\\033[0m\\n'; echo oops >&2"}"#,
            &mut ctx,
            None,
        )
        .await;
        assert!(res.ok, "{}", res.text);
        assert!(res.text.contains("Exit code: 0"));
        assert!(res.text.contains("hello中文"));
        assert!(!res.text.contains("\x1b[31m"));
        assert!(res.text.contains("[stderr]\noops"));

        let _ = fs::remove_dir_all(ws);
    }

    #[test]
    fn resolve_yield_ms_follows_single_rule() {
        assert_eq!(resolve_yield_ms(Some(0), false), None);
        assert_eq!(resolve_yield_ms(Some(0), true), None);
        assert_eq!(resolve_yield_ms(None, true), None);
        assert_eq!(resolve_yield_ms(None, false), Some(90_000));
        assert_eq!(resolve_yield_ms(Some(1), false), Some(2_000));
        assert_eq!(resolve_yield_ms(Some(500), false), Some(300_000));
    }

    #[test]
    fn shell_kind_parse_and_schema_enum_match() {
        assert_eq!(ShellKind::parse(None).unwrap(), ShellKind::PowerShell);
        assert_eq!(ShellKind::parse(Some("pwsh")).unwrap(), ShellKind::PowerShell);
        assert_eq!(ShellKind::parse(Some("BASH")).unwrap(), ShellKind::Bash);
        assert!(ShellKind::parse(Some("fish")).is_err());

        let schemas = tool_schemas();
        let shell_schema = schemas
            .iter()
            .find(|s| s["function"]["name"] == "shell")
            .expect("shell schema");
        let enum_vals = shell_schema["function"]["parameters"]["properties"]["shell"]["enum"]
            .as_array()
            .expect("shell enum");
        assert_eq!(enum_vals.len(), 2);
        assert_eq!(enum_vals[0], "powershell");
        assert_eq!(enum_vals[1], "bash");
    }

    #[test]
    fn skip_dir_globs_cover_shared_skip_dirs() {
        let globs = fs_tools::skip_dir_globs();
        assert!(globs.iter().any(|g| g == "!**/node_modules/**"));
        assert!(globs.iter().any(|g| g == "!**/target/**"));
        assert!(globs.iter().any(|g| g == "!**/.venv/**"));
    }

    #[test]
    fn auto_compact_summary_covers_read_and_edit_shapes() {
        let read = ToolResult::ok("1: hello");
        let s = auto_compact_summary(
            ToolName::ReadFile,
            &json!({"path":"a.rs","start_line":1,"end_line":20}),
            &read,
        )
        .unwrap();
        assert!(s.contains("[read_file] path=a.rs lines=1-20 chars="));
        let edit_res = ToolResult {
            ok: true,
            text: "done".to_string(),
            diffs: vec![FileDiff {
                rel_path: "a.rs".to_string(),
                hunks: vec![edit::DiffHunk {
                    start_line: 1,
                    removed: vec!["old".to_string()],
                    added: vec!["new".to_string()],
                }],
            }],
            ..Default::default()
        };
        let s = auto_compact_summary(ToolName::EditFile, &json!({}), &edit_res).unwrap();
        assert_eq!(s, "[edit_file] path=a.rs +1 -1 lines ok");
        let failed = ToolResult::err("edit failed");
        let s = auto_compact_summary(
            ToolName::EditFile,
            &json!({"path":"a.rs"}),
            &failed,
        )
        .unwrap();
        assert!(s.ends_with("lines failed"), "{s}");
        assert!(!s.contains(" ok"), "{s}");
    }
}
