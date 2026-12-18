//! Main agent turn loop, parallel read-only tool batching, TurnWatchdog, mid-turn Steering,
//! image attachments, context trimming, and UI event sink trait.

use crate::approval::{ApprovalDecision, ApprovalGate, ApprovalRequest};
use crate::config::Config;
use crate::jobs::JobManager;
use crate::prompt::estimate_tokens;
use crate::session::{save_session, sessions_dir, SessionMeta};
use crate::tools::computer::{format_computer_label, run_computer_tool, ComputerSession};
use crate::tools::fs_tools::{extract_prompt_image_paths, load_image_data_url, view_image_tool};
use crate::tools::{
    execute_readonly_fs_tool, execute_readonly_tool, execute_tool, is_parallel_safe_tool,
    tool_schemas_for, PlanStep, PlatformHooks, ToolContext, ToolName, ToolResult,
};
use crate::undo::UndoStack;
use mcx_gw::{
    call_gateway_with_reasoning, ContentPart, GatewayReply, GatewayRequestConfig, ImageUrlPart,
    Message, StreamDelta, ToolCall, Usage,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};
use tokio::sync::{watch, Semaphore};

/// Context folding: stay append-only while under 85% of the window; once crossed, fold
/// old tool outputs down to 60% in a single batch.
const FOLD_TRIGGER_RATIO: f64 = 0.85;
const FOLD_TARGET_RATIO: f64 = 0.60;
/// Most recent messages that batch folding never touches.
const KEEP_RECENT_MESSAGES: usize = 12;
/// Tool outputs shorter than this (chars) are not worth folding.
const MIN_FOLD_CHARS: usize = 900;
/// Head / tail budgets kept by the blind fallback fold (when no compact summary exists).
const FOLD_HEAD_CHARS: usize = 400;
const FOLD_TAIL_CHARS: usize = 300;

/// Parallel fan-out caps inside one read-only batch.
const MAX_PARALLEL_READS: usize = 6;
const MAX_PARALLEL_SUBAGENTS: usize = 3;
/// Gateway retry budget per model request.
const GATEWAY_RETRIES: usize = 3;

/// Watchdog: identical-failure streak / same-tool failure streak thresholds, how many
/// steps before the limit the model gets a wrap-up reminder, and how many leading
/// argument chars identify a "same call".
const WATCHDOG_SAME_FAILURE_LIMIT: usize = 3;
const WATCHDOG_TOOL_FAILURE_LIMIT: usize = 2;
const WATCHDOG_WRAPUP_STEPS: usize = 8;
const WATCHDOG_SIG_CHARS: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskUserOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskUserAnswer {
    Selected(String),
    Custom(String),
    Cancelled,
    TimedOut,
    NonInteractive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChoicePick {
    Selected(usize),
    Input(String),
    Cancelled,
}

/// Event sink decouples `mcx-core` from terminal rendering (plain pipe sink vs alt-screen TUI).
pub trait UiSink {
    fn on_text_delta(&mut self, text: &str);
    /// Reasoning/thinking delta (ephemeral UI preview; never persisted into transcript).
    fn on_reasoning_delta(&mut self, _text: &str) {}
    fn on_text_done(&mut self);
    fn on_tool_start(&mut self, label: &str);
    fn on_tool_result(&mut self, label: &str, ok: bool, summary: &str);
    /// Diff preview for `edit_file` / `write_file`. Default: ignored (pipe mode).
    fn on_diff(
        &mut self,
        _rel_path: &str,
        _removed: &[String],
        _added: &[String],
        _show_path: bool,
    ) {
    }
    /// Plan box for `update_plan`. Default: plain lines.
    fn on_plan(&mut self, explanation: Option<&str>, plan: &[PlanStep]) {
        let mut out = String::from(" ● Updated Plan\n");
        if let Some(exp) = explanation.filter(|s| !s.trim().is_empty()) {
            out.push_str(&format!("   └ {}\n", exp));
        }
        for p in plan {
            let icon = match p.status.as_str() {
                "completed" => "✔",
                "in_progress" => "▸",
                _ => "□",
            };
            out.push_str(&format!("   {} {}\n", icon, p.step));
        }
        self.on_notice(&out);
    }
    /// Mid-turn steer message injected into the next step.
    fn on_steer_injected(&mut self, text: &str) {
        self.on_notice(&format!(" › [steer] {}\n", text));
    }
    /// Replay conversation history (`--resume` / `/resume`).
    fn on_replay(&mut self, pairs: &[(String, String)]) {
        for (role, text) in pairs {
            if role == "user" {
                self.on_notice(&format!(" › {}\n", text.trim()));
            } else {
                self.on_notice(&format!("{}\n", text.trim_end()));
            }
        }
    }
    /// Interactive list choice picker; returns 0-based index or `None` if cancelled / non-TTY.
    fn on_choice(&mut self, _title: &str, _candidates: &[(String, String)]) -> Option<usize> {
        None
    }

    /// Interactive list choice picker that also accepts direct pasted/typed input when no list
    /// item matches (used by `/cd` so users can paste or drag-and-drop folder paths directly).
    fn on_choice_or_input(
        &mut self,
        title: &str,
        candidates: &[(String, String)],
        _input_hint: &str,
    ) -> ChoicePick {
        match self.on_choice(title, candidates) {
            Some(i) => ChoicePick::Selected(i),
            None => ChoicePick::Cancelled,
        }
    }

    /// Interactive clarifying question prompt (`ask_user` tool). Default fails cleanly in pipe mode.
    fn on_ask_user(&mut self, _question: &str, _options: &[AskUserOption]) -> AskUserAnswer {
        AskUserAnswer::NonInteractive
    }

    /// Approval hook called ONLY in `Ask` mode for non-L0 tool calls not yet session-approved.
    /// Default fails closed cleanly for non-interactive / pipe mode.
    fn request_approval(&mut self, _req: &ApprovalRequest) -> ApprovalDecision {
        ApprovalDecision::Deny(Some(
            "Non-interactive mode requires --yolo (or MCX_APPROVAL=yolo) for write/shell tools."
                .into(),
        ))
    }

    fn on_notice(&mut self, text: &str);
}

pub struct TurnWatchdog {
    max_steps: usize,
    last_error_tool: Option<String>,
    tool_streak: usize,
    last_error_sig: Option<String>,
    sig_streak: usize,
}

impl TurnWatchdog {
    pub fn new(max_steps: usize) -> Self {
        Self {
            max_steps,
            last_error_tool: None,
            tool_streak: 0,
            last_error_sig: None,
            sig_streak: 0,
        }
    }

    pub fn observe_tool_result(&mut self, ok: bool, name: &str, raw_args: &str) -> Option<String> {
        if ok {
            self.tool_streak = 0;
            self.last_error_tool = None;
            self.sig_streak = 0;
            self.last_error_sig = None;
            return None;
        }
        let prefix: String = raw_args.chars().take(WATCHDOG_SIG_CHARS).collect();
        let sig = format!("{}:{}", name, prefix);
        if self.last_error_sig.as_deref() == Some(&sig) {
            self.sig_streak += 1;
        } else {
            self.last_error_sig = Some(sig);
            self.sig_streak = 1;
        }
        // Decouple distinct non-zero shell exit codes (e.g. different failing test runs)
        // from `tool_streak` so normal iterative test debugging does not trip the watchdog.
        if name == "shell" {
            self.tool_streak = 0;
            self.last_error_tool = None;
        } else if self.last_error_tool.as_deref() == Some(name) {
            self.tool_streak += 1;
        } else {
            self.last_error_tool = Some(name.to_string());
            self.tool_streak = 1;
        }

        if self.sig_streak >= WATCHDOG_SAME_FAILURE_LIMIT {
            return Some(format!(
                "[System] Repeated identical failure ({}x on `{}`). Stop retrying the same call; change approach or report the blocker to the user.",
                self.sig_streak, name
            ));
        }
        if self.tool_streak >= WATCHDOG_TOOL_FAILURE_LIMIT {
            return Some(format!(
                "[System] `{}` failed {} times in a row. Adjust arguments or try a different approach instead of repeating.",
                name, self.tool_streak
            ));
        }
        None
    }

    pub fn observe_steps(&self, step: usize) -> Option<String> {
        if self.max_steps > WATCHDOG_WRAPUP_STEPS && step == self.max_steps - WATCHDOG_WRAPUP_STEPS {
            return Some(format!(
                "[System] {} steps remaining before the {}-step turn limit. Finish verification and summarize.",
                WATCHDOG_WRAPUP_STEPS, self.max_steps
            ));
        }
        None
    }
}

/// Retain the 2 most recent image-bearing messages so models can compare before/after screenshots,
/// and replace older image bytes with a compact text placeholder to save context.
pub fn prune_old_images(messages: &mut [Message]) -> usize {
    const KEEP_RECENT_IMAGES: usize = 2;
    let mut kept = 0usize;
    let mut pruned = 0usize;
    for m in messages.iter_mut().rev() {
        if !m.has_images() {
            continue;
        }
        if kept < KEEP_RECENT_IMAGES {
            kept += 1;
            continue;
        }
        let txt = m.text();
        let label = if txt.is_empty() {
            "[Image attachment]".to_string()
        } else {
            txt
        };
        *m = Message::user(format!(
            "{} [earlier image bytes omitted to save context; call `view_image` to inspect again]",
            label
        ));
        pruned += 1;
    }
    pruned
}

/// Strip `reasoning_content` from previous turns at the start of a new turn
/// (retained only between multi-step tool calls within the same turn).
pub fn strip_old_reasoning(messages: &mut [Message]) {
    for m in messages.iter_mut() {
        if let Message::Assistant {
            reasoning_content, ..
        } = m
        {
            *reasoning_content = None;
        }
    }
}

/// True for the `tool_name`s whose outputs count as the freshest file context.
fn is_file_context_tool_name(name: &str) -> bool {
    let Some(tool) = ToolName::parse(name) else {
        return false;
    };
    matches!(
        tool,
        ToolName::ReadFile | ToolName::ReadManyFiles | ToolName::EditFile | ToolName::WriteFile
    )
}

/// Collect `tool_call_id`s from the most recent assistant message that invoked a
/// file-context tool (`read_file` / `read_many_files` / `edit_file` / `write_file`),
/// so batch folding never discards the freshest file context.
fn latest_file_tool_call_ids(messages: &[Message]) -> HashSet<String> {
    for m in messages.iter().rev() {
        if let Message::Assistant { tool_calls, .. } = m {
            let ids: HashSet<String> = tool_calls
                .iter()
                .filter(|tc| is_file_context_tool_name(&tc.function.name))
                .map(|tc| tc.id.clone())
                .collect();
            if !ids.is_empty() {
                return ids;
            }
        }
    }
    HashSet::new()
}

fn is_synthetic_tool_id(id: &str) -> bool {
    id.is_empty()
        || id
            .strip_prefix("call_")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        || id
            .strip_prefix("inline_")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

/// Namespace synthetic tool call IDs (`call_0`, `inline_0`, or empty) with the step index
/// so step 2+ synthetic IDs never collide with earlier steps in `seen_tool_ids`.
pub fn namespace_synthetic_tool_ids(calls: &mut [ToolCall], step: usize) {
    for (idx, tc) in calls.iter_mut().enumerate() {
        if tc.id.is_empty() {
            tc.id = format!("step_{}_call_{}", step, idx);
        } else if is_synthetic_tool_id(&tc.id) {
            tc.id = format!("step_{}_{}", step, tc.id);
        }
    }
}

/// Partition incoming `tool_calls` into `(fresh_calls, skipped_duplicate_calls)` using a
/// per-turn `seen_tool_ids` set so gateway retries never execute the same tool call twice.
pub fn filter_duplicate_tool_calls(
    calls: &[ToolCall],
    seen_tool_ids: &mut HashSet<String>,
) -> (Vec<ToolCall>, Vec<ToolCall>) {
    let mut fresh = Vec::with_capacity(calls.len());
    let mut dupes = Vec::new();
    for tc in calls {
        if !tc.id.is_empty() && !seen_tool_ids.insert(tc.id.clone()) {
            dupes.push(tc.clone());
        } else {
            fresh.push(tc.clone());
        }
    }
    (fresh, dupes)
}

/// Convenience wrapper without per-call metadata or a real-token anchor.
pub fn trim_old_tool_outputs(messages: &mut [Message], context_window: usize) -> usize {
    trim_old_tool_outputs_with_meta(messages, context_window, &HashMap::new(), None)
}

/// KV-Cache-preserving batch fold:
/// - Stays strictly append-only while under 85% of `context_window` (calibrated against real
///   API `prompt_tokens` when available).
/// - Once crossed, folds old tool outputs in a single batch down to <= 60%, preferring a
///   tool-layer `compact_summary` over blind head/tail slicing.
/// - Protects the most recent file read/edit tool call and the last 12 messages.
pub fn trim_old_tool_outputs_with_meta(
    messages: &mut [Message],
    context_window: usize,
    tool_meta: &HashMap<String, String>,
    token_anchor: Option<(u64, usize)>,
) -> usize {
    if context_window == 0 {
        return 0;
    }
    let trigger = (context_window as f64) * FOLD_TRIGGER_RATIO;
    let target = (context_window as f64) * FOLD_TARGET_RATIO;
    let mut est_tokens = match token_anchor {
        Some((real_prompt, at_len)) if real_prompt > 0 && at_len <= messages.len() => {
            (real_prompt as usize).saturating_add(estimate_tokens(&messages[at_len..]))
        }
        _ => estimate_tokens(messages),
    };
    if (est_tokens as f64) < trigger {
        return 0;
    }
    let protected_ids = latest_file_tool_call_ids(messages);
    let keep_recent = KEEP_RECENT_MESSAGES;
    let cutoff = messages.len().saturating_sub(keep_recent).max(1);
    let mut trimmed = 0;
    for msg in messages.iter_mut().take(cutoff).skip(1) {
        if (est_tokens as f64) <= target {
            break;
        }
        let (call_id, total) = match msg {
            Message::Tool {
                tool_call_id,
                content,
            } if !protected_ids.contains(tool_call_id.as_str()) => {
                (tool_call_id.clone(), content.chars().count())
            }
            _ => continue,
        };
        if total <= MIN_FOLD_CHARS {
            continue;
        }
        let before_est = estimate_tokens(std::slice::from_ref(msg));
        let Message::Tool { content, .. } = msg else {
            continue;
        };
        if let Some(summary) = tool_meta.get(&call_id).filter(|s| !s.is_empty()) {
            *content = format!("[folded earlier tool output: {}]", summary);
        } else {
            *content = fallback_fold_text(content, total);
        }
        let after_est = estimate_tokens(std::slice::from_ref(msg));
        est_tokens = est_tokens.saturating_sub(before_est.saturating_sub(after_est));
        trimmed += 1;
    }
    trimmed
}

fn fallback_fold_text(content: &str, total: usize) -> String {
    let head: String = content.chars().take(FOLD_HEAD_CHARS).collect();
    let tail: String = content
        .chars()
        .skip(total.saturating_sub(FOLD_TAIL_CHARS))
        .collect();
    format!(
        "{}\n... [earlier tool output truncated by {} chars; re-read if needed] ...\n{}",
        head,
        total.saturating_sub(FOLD_HEAD_CHARS + FOLD_TAIL_CHARS),
        tail
    )
}

pub fn ensure_tool_call_responses(
    messages: &mut Vec<Message>,
    tool_calls: &[ToolCall],
    responded_ids: &mut HashSet<String>,
) {
    for tc in tool_calls {
        if responded_ids.insert(tc.id.clone()) {
            messages.push(Message::tool(tc.id.clone(), "[Tool aborted by user]"));
        }
    }
}

pub(crate) fn collapse_single_line(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if pending_space {
            if count >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
}

const USER_SKIPPED_TOOL_MSG: &str = "[USER_ABORTED_TOOL] The user manually stopped this tool call via Ctrl+X (the conversation is still active; this is not a tool error or timeout). Do NOT retry the same or an equivalent command/action. Pause, briefly state what was stopped, and prefer calling `ask_user` with 2–4 concrete next-step choices.";

fn is_shell_boilerplate_stmt(stmt: &str) -> bool {
    let s = stmt.trim();
    if s.is_empty() {
        return true;
    }
    let lo = s.to_ascii_lowercase();
    lo.starts_with("$erroractionpreference")
        || lo.starts_with("$progresspreference")
        || lo.starts_with("$warningpreference")
        || lo.starts_with("$verbosepreference")
        || lo.starts_with("$informationpreference")
        || lo.starts_with("$outputencoding")
        || lo.starts_with("[console]::outputencoding")
        || lo.starts_with("[system.console]::outputencoding")
        || lo.starts_with("[console]::inputencoding")
        || lo.starts_with("[system.console]::inputencoding")
        || lo.starts_with("chcp ")
        || lo == "set -e"
        || lo.starts_with("set -euo")
        || lo == "cls"
        || lo == "clear"
}

fn is_cd_only_stmt(stmt: &str) -> bool {
    let lo = stmt.trim().to_ascii_lowercase();
    lo.starts_with("cd ")
        || lo.starts_with("set-location ")
        || lo.starts_with("sl ")
        || lo.starts_with("push-location ")
        || lo.starts_with("pushd ")
}

/// Split at the first top-level `;`, `&&`, or `\n` outside quotes so we can strip
/// PowerShell/cmd boilerplate prefixes without mangling quoted strings.
fn split_first_top_level_stmt(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if (b == b'`' || b == b'\\') && in_double {
            escaped = true;
            i += 1;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if b == b';' || b == b'\n' {
                return Some((&s[..i], &s[i + 1..]));
            }
            if b == b'&' && i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                return Some((&s[..i], &s[i + 2..]));
            }
        }
        i += 1;
    }
    None
}

/// Strip leading PowerShell/cmd boilerplate (encoding, `$ErrorActionPreference`, `chcp`, leading `cd`
/// when followed by a real command) so the user immediately sees what the shell is actually doing.
pub(crate) fn strip_shell_boilerplate(raw: &str) -> &str {
    let mut cur = raw.trim();
    for _ in 0..8 {
        let Some((head, tail)) = split_first_top_level_stmt(cur) else {
            break;
        };
        let tail_trim = tail.trim();
        if tail_trim.is_empty() {
            break;
        }
        if is_shell_boilerplate_stmt(head) || is_cd_only_stmt(head) {
            cur = tail_trim;
            continue;
        }
        break;
    }
    cur
}

fn unwrap_shell_wrapper(cmd: &str) -> &str {
    let trimmed = cmd.trim();
    let lo = trimmed.to_ascii_lowercase();
    for prefix in ["cmd /c ", "cmd.exe /c ", "powershell -noprofile -command ", "powershell -command "] {
        if lo.starts_with(prefix) {
            let rest = trimmed[prefix.len()..].trim();
            return rest
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| rest.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(rest);
        }
    }
    trimmed
}

/// Infer a concise plain-language Chinese action tag for a shell command.
pub(crate) fn infer_shell_intent(core_cmd: &str) -> &'static str {
    let unwrapped = unwrap_shell_wrapper(core_cmd);
    let first_pipe = unwrapped.split('|').next().unwrap_or(unwrapped).trim();
    let lo_all = unwrapped.to_ascii_lowercase();
    let lo = first_pipe.to_ascii_lowercase();
    let mut words = lo.split_whitespace();
    let w0 = words.next().unwrap_or("");
    let w1 = words.next().unwrap_or("");
    let cmd0 = w0.trim_start_matches('&').trim_matches(|c| c == '"' || c == '\'');
    let base0 = cmd0
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(cmd0)
        .trim_end_matches(".exe")
        .trim_end_matches(".cmd")
        .trim_end_matches(".bat");

    if lo_all.contains("deploy.ps1") {
        return "热部署";
    }
    match base0 {
        "cargo" => match w1 {
            "test" => "跑单测",
            "check" | "clippy" | "fmt" => "代码检查",
            "build" => "编译构建",
            "run" => "编译运行",
            "add" | "update" => "管理依赖",
            "clean" => "清理构建",
            _ => "Cargo 构建",
        },
        "git" => match w1 {
            "status" => "查仓库状态",
            "diff" => "看代码改动",
            "log" | "show" | "blame" => "看提交记录",
            "apply" | "am" => "应用补丁",
            "commit" | "add" => "提交代码",
            "push" => "推送代码",
            "pull" | "fetch" => "拉取代码",
            "checkout" | "switch" | "branch" => "切分支",
            "clone" => "克隆仓库",
            "stash" => "暂存改动",
            _ => "Git 操作",
        },
        "rg" | "ripgrep" | "select-string" | "sls" | "findstr" | "grep" => "搜索内容",
        "dir" | "get-childitem" | "gci" | "ls" | "tree" | "find" | "fd" => {
            if lo.contains("-recurse")
                || lo.contains(" /s")
                || lo.contains("-filter")
                || lo.contains('*')
                || base0 == "find"
                || base0 == "fd"
            {
                "搜索文件"
            } else {
                "查看目录"
            }
        }
        "get-content" | "gc" | "cat" | "type" | "head" | "tail" | "more" => "读取文件",
        "test-path" | "get-item" | "gi" | "get-itemproperty" | "stat" | "wc" | "measure-object" => {
            "检查文件"
        }
        "robocopy" | "rsync" => "同步文件",
        "copy-item" | "cp" | "copy" | "xcopy" => "复制文件",
        "move-item" | "mv" | "move" | "rename-item" | "ren" => "移动重命名",
        "remove-item" | "rm" | "del" | "rmdir" | "rd" => "删除文件",
        "new-item" | "mkdir" | "md" | "touch" => "创建文件",
        "set-content" | "out-file" | "add-content" => "写入文件",
        "expand-archive" | "compress-archive" | "tar" | "unzip" | "7z" => "解压压缩",
        "python" | "python3" | "py" => "运行 Python",
        "pytest" => "跑测试",
        "node" | "npx" | "deno" | "bun" => "运行 Node",
        "npm" | "pnpm" | "yarn" => match w1 {
            "test" => "跑测试",
            "install" | "i" | "add" => "安装依赖",
            "run" | "build" => "构建运行",
            _ => "包管理",
        },
        "pip" | "pip3" | "uv" => "Python 包管理",
        "gradle" | "gradlew" | "msbuild" | "cmake" | "make" | "tsc" | "rustc" => "编译构建",
        "go" => match w1 {
            "test" => "跑测试",
            "build" => "编译构建",
            "run" => "运行程序",
            _ => "Go 操作",
        },
        "get-process" | "tasklist" | "ps" => "查进程",
        "stop-process" | "taskkill" | "kill" => "终止进程",
        "curl" | "invoke-webrequest" | "invoke-restmethod" | "iwr" | "irm" | "wget" => "网络请求",
        "ffmpeg" | "ffprobe" => "音视频处理",
        "adb" => "安卓调试",
        "docker" => "容器操作",
        "cd" | "set-location" | "sl" | "push-location" | "pushd" => "切换目录",
        "powershell" | "pwsh" => "运行脚本",
        _ => {
            if lo_all.contains("select-string") || lo_all.contains("findstr") {
                "搜索内容"
            } else if lo_all.contains("get-childitem") || lo_all.contains("dir ") {
                "搜索文件"
            } else if lo_all.contains("get-content") {
                "读取文件"
            } else if lo_all.contains("set-content") || lo_all.contains("writealltext") {
                "写入文件"
            } else if base0.ends_with(".ps1") || base0.ends_with(".sh") {
                "运行脚本"
            } else {
                "执行命令"
            }
        }
    }
}

fn summarize_tool_output(tool_name: &str, res: &ToolResult) -> String {
    if tool_name == "shell" {
        let mut exit_line: Option<&str> = None;
        let mut after_output = false;
        let mut first_body: Option<&str> = None;
        for line in res.text.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if t.starts_with("Exit code:") {
                exit_line = Some(t);
                continue;
            }
            if t.starts_with("Wall time:") || t.starts_with("Total output lines:") {
                continue;
            }
            if t == "Output:" {
                after_output = true;
                continue;
            }
            if after_output {
                if t == "[stderr]" {
                    continue;
                }
                first_body = Some(t);
                break;
            }
            if first_body.is_none() {
                first_body = Some(t);
            }
        }
        return match (res.ok, exit_line, first_body) {
            (true, _, Some(body)) if body != "(无输出)" => body.to_string(),
            (true, _, _) => String::new(),
            (false, Some(ex), Some(body)) if body != "(无输出)" => format!("{} · {}", ex, body),
            (false, Some(ex), _) => ex.to_string(),
            (false, None, Some(body)) => body.to_string(),
            (false, None, None) => String::new(),
        };
    }
    res.text.lines().next().unwrap_or("").to_string()
}

pub fn format_tool_label(tc: &ToolCall) -> String {
    let name = &tc.function.name;
    if let Ok(a) = serde_json::from_str::<Value>(&tc.function.arguments) {
        if name == "computer" {
            return format_computer_label(&a);
        }
        if name == "ask_user" {
            let q = a.get("question").and_then(Value::as_str).unwrap_or("提问");
            let s = collapse_single_line(q, 28);
            return format!("ask_user · {}", if s.is_empty() { "提问" } else { &s });
        }
        if name == "undo_history" {
            let act = a.get("action").and_then(Value::as_str).unwrap_or("list");
            return format!("undo_history · {}", collapse_single_line(act, 16));
        }
        if name == "code_outline" {
            let p = a.get("path").and_then(Value::as_str).unwrap_or(".");
            return format!("code_outline {}", collapse_single_line(p, 200));
        }
        if let Some(arr) = a.get("paths").and_then(Value::as_array) {
            return format!("{} ({} files)", name, arr.len());
        }
        if let Some(p) = a.get("path").and_then(Value::as_str) {
            return format!("{} {}", name, collapse_single_line(p, 200));
        }
        if let Some(q) = a.get("query").and_then(Value::as_str) {
            let s = collapse_single_line(q, 28);
            return format!("{} \"{}\"", name, s);
        }
        if let Some(u) = a.get("url").and_then(Value::as_str) {
            let s = collapse_single_line(u, 42);
            return format!("{} {}", name, s);
        }
        if let Some(t) = a.get("task").and_then(Value::as_str) {
            let s = collapse_single_line(t, 36);
            return format!("{} \"{}\"", name, s);
        }
        if let Some(act) = a.get("job_action").and_then(Value::as_str) {
            let act = collapse_single_line(act, 16);
            let id =
                collapse_single_line(a.get("job_id").and_then(Value::as_str).unwrap_or(""), 24);
            let verb = match act.as_str() {
                "list" => "查后台任务",
                "logs" => "看任务日志",
                "stop" => "停后台任务",
                _ => "后台任务",
            };
            return if id.is_empty() {
                format!("shell 「{}」 [job:{}]", verb, act)
            } else {
                format!("shell 「{}」 [job:{} {}]", verb, act, id)
            };
        }
        if let Some(c) = a.get("command").and_then(Value::as_str) {
            let core = strip_shell_boilerplate(c);
            let custom_summary = a
                .get("summary")
                .and_then(Value::as_str)
                .map(|s| collapse_single_line(s, 18))
                .filter(|s| !s.is_empty());
            let intent = custom_summary.unwrap_or_else(|| infer_shell_intent(core).to_string());
            let preview = collapse_single_line(core, 48);
            if a.get("background").and_then(Value::as_bool) == Some(true) {
                return format!("{} [bg] 「{}」 {}", name, intent, preview);
            }
            return format!("{} 「{}」 {}", name, intent, preview);
        }
    }
    collapse_single_line(name, 48)
}

fn run_ask_user_tool(raw_args: &str, sink: &mut dyn UiSink) -> ToolResult {
    let args = parse_args(raw_args);

    let question = args
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if question.is_empty() {
        return ToolResult::err("ask_user 缺少必填字段 question");
    }

    let options: Vec<AskUserOption> = args
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .take(5)
                .filter_map(|item| {
                    let label = item.get("label").and_then(Value::as_str)?.trim();
                    if label.is_empty() {
                        return None;
                    }
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    Some(AskUserOption {
                        label: label.to_string(),
                        description,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    match sink.on_ask_user(question, &options) {
        AskUserAnswer::Selected(choice) => ToolResult::ok(format!("用户选择了：{}", choice)),
        AskUserAnswer::Custom(text) => ToolResult::ok(format!("用户自定义回复：{}", text)),
        AskUserAnswer::Cancelled => ToolResult::ok(
            "用户按 Esc 跳过了该提问；请采用最稳妥的默认方案继续，或在最终回复中简短说明。",
        ),
        AskUserAnswer::TimedOut => ToolResult::ok(
            "等待用户回复超过 15 分钟无操作，已自动跳过；请采用最稳妥的默认方案继续，并在最终回复中说明默认选择。",
        ),
        AskUserAnswer::NonInteractive => ToolResult::ok(
            "当前为非交互模式，无法弹窗提问；请基于合理默认继续并在回复中写明假设。",
        ),
    }
}

/// Group consecutive parallel-safe tool calls into batches; write/shell tools form serial barriers.
pub fn build_tool_batches(calls: &[ToolCall]) -> Vec<(bool, Vec<ToolCall>)> {
    let mut batches: Vec<(bool, Vec<ToolCall>)> = Vec::new();
    for tc in calls {
        let parallel = is_parallel_safe_tool(&tc.function.name);
        if parallel {
            if let Some((true, group)) = batches.last_mut() {
                group.push(tc.clone());
                continue;
            }
            batches.push((true, vec![tc.clone()]));
        } else {
            batches.push((false, vec![tc.clone()]));
        }
    }
    batches
}

async fn run_parallel_safe_one(
    tc: ToolCall,
    cfg: Config,
    cwd: PathBuf,
    exe_dir: Option<PathBuf>,
    cancel: Option<watch::Receiver<bool>>,
) -> (ToolResult, HashMap<PathBuf, Option<SystemTime>>, Usage) {
    let name = tc.function.name.clone();
    let raw_args = tc.function.arguments.clone();
    let args: Value = match parse_args_strict(&raw_args) {
        Ok(v) => v,
        Err(()) => {
            return (
                ToolResult::err(crate::tools::format_p3_error(
                    &format!("Invalid JSON arguments for `{}`", name),
                    "Malformed tool arguments",
                    "Retry with a valid JSON object using double-quoted keys and string values.",
                )),
                HashMap::new(),
                Usage::default(),
            );
        }
    };

    let Some(tool) = ToolName::parse(&name) else {
        return (
            ToolResult::err(format!("Not a parallel read-only tool: {}", name)),
            HashMap::new(),
            Usage::default(),
        );
    };

    if tool == ToolName::Subagent {
        let (mut res, usage) =
            crate::subagent::run_subagent_tool(&args, &cfg, &cwd, exe_dir.as_deref(), cancel).await;
        if res.compact_summary.is_none() {
            res.compact_summary = crate::tools::auto_compact_summary(tool, &args, &res);
        }
        return (res, HashMap::new(), usage);
    }

    if tool == ToolName::WebFetch {
        let mut c = cancel;
        let mut stamps = HashMap::new();
        let res = execute_readonly_tool(
            tool,
            &args,
            &cwd,
            exe_dir.as_deref(),
            &mut stamps,
            c.as_mut(),
        )
        .await
        .unwrap_or_else(|| ToolResult::err(format!("Not a parallel read-only tool: {}", name)));
        return (res, stamps, Usage::default());
    }

    // Blocking filesystem / ripgrep reads run concurrently on tokio's blocking pool
    tokio::task::spawn_blocking(move || {
        let mut stamps = HashMap::new();
        let res = execute_readonly_fs_tool(tool, &args, &cwd, exe_dir.as_deref(), &mut stamps)
            .unwrap_or_else(|| ToolResult::err(format!("Not a parallel read-only tool: {}", name)));
        (res, stamps, Usage::default())
    })
    .await
    .unwrap_or_else(|e| {
        (
            ToolResult::err(format!("[Parallel task error] {}", e)),
            HashMap::new(),
            Usage::default(),
        )
    })
}

fn drain_steer_queue(
    steer_queue: Option<&Arc<Mutex<VecDeque<String>>>>,
    messages: &mut Vec<Message>,
    sink: &mut dyn UiSink,
) -> usize {
    let Some(sq) = steer_queue else { return 0 };
    let items: Vec<String> = {
        let mut g = crate::lock_unpoison(sq);
        g.drain(..).collect()
    };
    let mut count = 0;
    for text in items {
        let t = text.trim();
        if t.is_empty() {
            continue;
        }
        sink.on_steer_injected(t);
        messages.push(Message::user(format!("[User interjection] {}", t)));
        count += 1;
    }
    count
}

#[derive(Debug, Clone, Default)]
pub struct TurnTiming {
    pub gw_first_byte_ms: Option<u64>,
    pub gw_total_ms: u64,
    pub tool_total_ms: u64,
}

pub struct TurnOutcome {
    pub last_reply: Option<String>,
    pub touched_files: usize,
    pub aborted: bool,
    pub last_usage: Option<Usage>,
    pub usage_anchor: Option<(u64, usize)>,
    pub turn_usage: Usage,
    pub timing: TurnTiming,
}

/// Borrowed context for a single `run_agent_turn` invocation (replaces 15 positional args).
pub struct TurnCtx<'a> {
    pub cfg: &'a Config,
    pub messages: &'a mut Vec<Message>,
    pub cwd: &'a Path,
    pub shell_cwd: &'a mut PathBuf,
    pub exe_dir: Option<&'a Path>,
    pub home_dir: Option<&'a Path>,
    pub tool_meta: &'a mut HashMap<String, String>,
    pub last_usage_anchor: Option<(u64, usize)>,
    pub undo_stack: &'a mut UndoStack,
    pub read_stamps: &'a mut HashMap<PathBuf, Option<SystemTime>>,
    pub jobs: &'a JobManager,
    pub approval: &'a mut ApprovalGate,
    pub session_meta: &'a SessionMeta,
    pub platform: &'a dyn PlatformHooks,
    pub sink: &'a mut dyn UiSink,
    pub cancel: Option<&'a mut watch::Receiver<bool>>,
    pub tool_cancel: Option<&'a mut watch::Receiver<u64>>,
    pub steer_queue: Option<Arc<Mutex<VecDeque<String>>>>,
}

/// Bridge optional turn-level cancel (`bool`) and tool-only skip (`u64` generation counter)
/// into a single per-tool `watch::Receiver<bool>` without aborting the parent turn on tool skip.
fn spawn_tool_cancel_bridge(
    turn_cancel: Option<&watch::Receiver<bool>>,
    tool_skip: Option<&watch::Receiver<u64>>,
    handled_skip_gen: u64,
) -> (
    watch::Receiver<bool>,
    Option<tokio::task::JoinHandle<()>>,
) {
    let already_turn_aborted = turn_cancel.is_some_and(|r| *r.borrow());
    let already_skipped = tool_skip.is_some_and(|r| *r.borrow() > handled_skip_gen);
    let already_triggered = already_turn_aborted || already_skipped;
    let (tx, rx) = watch::channel(already_triggered);
    if already_triggered || (turn_cancel.is_none() && tool_skip.is_none()) {
        return (rx, None);
    }
    let mut turn_rx = turn_cancel.cloned();
    let mut skip_rx = tool_skip.cloned();
    if let Some(r) = skip_rx.as_mut() {
        // Mark current value as seen so `changed().await` wakes cleanly on the next Ctrl+X.
        let _ = r.borrow_and_update();
    }
    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                res = async {
                    match turn_rx.as_mut() {
                        Some(r) => r.changed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if res.is_err() {
                        turn_rx = None;
                        if skip_rx.is_none() {
                            break;
                        }
                    } else if turn_rx.as_ref().is_some_and(|r| *r.borrow()) {
                        let _ = tx.send(true);
                        break;
                    }
                }
                res = async {
                    match skip_rx.as_mut() {
                        Some(r) => r.changed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if res.is_err() {
                        skip_rx = None;
                        if turn_rx.is_none() {
                            break;
                        }
                    } else if skip_rx.as_ref().is_some_and(|r| *r.borrow() > handled_skip_gen) {
                        let _ = tx.send(true);
                        break;
                    }
                }
            }
        }
    });
    (rx, Some(handle))
}

/// Strict JSON argument parse used where malformed arguments must be reported back to
/// the model as an explicit error result.
fn parse_args_strict(raw: &str) -> Result<Value, ()> {
    let text = if raw.trim().is_empty() { "{}" } else { raw };
    serde_json::from_str(text).map_err(|_| ())
}

/// Best-effort JSON argument parse for tools that accept empty arguments or report
/// their own structured errors: malformed input degrades to `{}` instead of aborting.
fn parse_args(raw: &str) -> Value {
    parse_args_strict(raw).unwrap_or_else(|()| json!({}))
}

/// Per-turn mutable accumulators threaded through the phases of `run_agent_turn`.
struct TurnAcc<'a> {
    run_id: &'a str,
    model: &'a str,
    step: usize,
    last_reply: Option<String>,
    aborted: bool,
    last_usage: Option<Usage>,
    usage_anchor: Option<(u64, usize)>,
    turn_usage: Usage,
    timing: TurnTiming,
}

impl<'a> TurnAcc<'a> {
    fn new(
        session_meta: &'a SessionMeta,
        cfg: &'a Config,
        usage_anchor: Option<(u64, usize)>,
    ) -> Self {
        Self {
            run_id: &session_meta.id,
            model: &cfg.model,
            step: 0,
            last_reply: None,
            aborted: false,
            last_usage: None,
            usage_anchor,
            turn_usage: Usage::default(),
            timing: TurnTiming::default(),
        }
    }

    fn into_outcome(self, touched_files: usize) -> TurnOutcome {
        TurnOutcome {
            last_reply: self.last_reply,
            touched_files,
            aborted: self.aborted,
            last_usage: self.last_usage,
            usage_anchor: self.usage_anchor,
            turn_usage: self.turn_usage,
            timing: self.timing,
        }
    }
}

/// Result of one streamed model request inside the turn loop.
enum ModelStep {
    Reply(GatewayReply),
    /// The user aborted the turn while the request was in flight.
    Aborted,
    /// Non-abort gateway failure; `run_agent_turn` commits undo state and saves the session.
    Failed(String),
}

/// Phase 1 — prepare the user turn: prune stale images / reasoning from earlier turns,
/// attach local images referenced in the prompt, surface finished background-job
/// notices, and append the user message.
fn prepare_turn(
    user_text: &str,
    messages: &mut Vec<Message>,
    cwd: &Path,
    jobs: &JobManager,
    sink: &mut dyn UiSink,
) {
    prune_old_images(messages);
    strip_old_reasoning(messages);

    // Attach any local images referenced in the prompt (dragged screenshot / pasted path / Ctrl+V)
    let img_paths = extract_prompt_image_paths(user_text, cwd);
    let mut img_parts: Vec<ContentPart> = Vec::new();
    for p in &img_paths {
        if let Ok((data_url, _)) = load_image_data_url(p) {
            img_parts.push(ContentPart::ImageUrl {
                image_url: ImageUrlPart {
                    url: data_url,
                    detail: Some("high".to_string()),
                },
            });
        }
    }
    let job_notice = jobs.drain_completed_notices();
    if let Some(ref notice) = job_notice {
        sink.on_notice(&format!("{}\n", notice));
    }
    let effective_user_text = match &job_notice {
        Some(notice) if user_text.trim().is_empty() => notice.clone(),
        Some(notice) => format!("{}\n\n{}", notice, user_text),
        None => user_text.to_string(),
    };
    if img_parts.is_empty() {
        messages.push(Message::user(effective_user_text));
    } else {
        let mut parts = vec![ContentPart::Text {
            text: if effective_user_text.trim().is_empty() {
                format!("看一下这 {} 张图。", img_parts.len())
            } else {
                effective_user_text
            },
        }];
        parts.extend(img_parts);
        messages.push(Message::user_parts(parts));
    }
}

/// Phase 2 — one streamed model request. Updates usage / timing / trace accumulators
/// in `acc` and reports how the turn should proceed.
async fn call_model_step(
    gw_cfg: &GatewayRequestConfig,
    messages: &[Message],
    schemas: &[Value],
    cancel: Option<&mut watch::Receiver<bool>>,
    sink: &mut dyn UiSink,
    acc: &mut TurnAcc<'_>,
) -> ModelStep {
    let gw_start = Instant::now();
    let mut first_byte_ms: Option<u64> = None;
    let step_no = acc.step as u64;
    let result = call_gateway_with_reasoning(
        gw_cfg,
        messages,
        Some(schemas),
        |ev| match ev {
            StreamDelta::Text(delta) => {
                if first_byte_ms.is_none() {
                    first_byte_ms = Some(gw_start.elapsed().as_millis() as u64);
                }
                sink.on_text_delta(delta);
            }
            StreamDelta::Reasoning(delta) => {
                if first_byte_ms.is_none() {
                    first_byte_ms = Some(gw_start.elapsed().as_millis() as u64);
                }
                sink.on_reasoning_delta(delta);
            }
        },
        cancel,
        GATEWAY_RETRIES,
    )
    .await;

    match result {
        Ok(reply) => {
            acc.timing.gw_total_ms = acc
                .timing
                .gw_total_ms
                .saturating_add(gw_start.elapsed().as_millis() as u64);
            if acc.timing.gw_first_byte_ms.is_none() {
                acc.timing.gw_first_byte_ms = first_byte_ms;
            }
            if let Some(u) = &reply.usage {
                acc.turn_usage.add_assign(u);
                if u.prompt_tokens > 0 {
                    acc.usage_anchor = Some((u.prompt_tokens, messages.len()));
                }
                acc.last_usage = Some(u.clone());
            }
            crate::trace::record_gateway(acc.run_id, acc.model, step_no, reply.usage.as_ref());
            ModelStep::Reply(reply)
        }
        Err(e) if e.aborted => ModelStep::Aborted,
        Err(e) => ModelStep::Failed(e.message),
    }
}

/// Publish a model reply into the transcript: text-completion callback, synthetic-ID
/// namespacing, last-reply memory, and the assistant message (reasoning is kept only
/// when the reply still asks for tools).
fn record_model_reply(
    reply: &mut GatewayReply,
    messages: &mut Vec<Message>,
    sink: &mut dyn UiSink,
    acc: &mut TurnAcc<'_>,
) {
    if !reply.content.is_empty() {
        sink.on_text_done();
        acc.last_reply = Some(reply.content.clone());
    }
    namespace_synthetic_tool_ids(&mut reply.tool_calls, acc.step);
    let reasoning_keep = if !reply.tool_calls.is_empty() {
        reply.reasoning_content.clone()
    } else {
        None
    };
    messages.push(Message::assistant(
        reply.content.clone(),
        reply.tool_calls.clone(),
        reasoning_keep,
    ));
}

/// Wait for a concurrency permit unless the batch is cancelled first (cancellation wins
/// even while queued on the semaphore).
async fn acquire_or_cancel(
    sem: Arc<Semaphore>,
    cancel: Option<watch::Receiver<bool>>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let mut cancel_wait = cancel;
    tokio::select! {
        permit = sem.acquire_owned() => permit.ok(),
        _ = wait_cancelled(&mut cancel_wait) => None,
    }
}

/// Resolves once `cancel` flips to `true`; pends forever when no cancel channel is
/// wired or the channel closes.
async fn wait_cancelled(cancel: &mut Option<watch::Receiver<bool>>) {
    let Some(rx) = cancel else {
        std::future::pending::<()>().await;
        return;
    };
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn cancelled_parallel_result() -> (ToolResult, HashMap<PathBuf, Option<SystemTime>>, Usage) {
    (ToolResult::err("[Cancelled]"), HashMap::new(), Usage::default())
}

/// Execute one approved serial tool call. Every special-cased tool is matched through
/// `ToolName` (no raw string comparisons), so a new tool cannot be half-wired into only
/// one branch. Returns the tool result plus any usage the tool itself accounted for.
async fn dispatch_serial_tool(
    tc: &ToolCall,
    tool: Option<ToolName>,
    tctx: &mut ToolContext<'_>,
    cancel: &mut watch::Receiver<bool>,
    sink: &mut dyn UiSink,
    computer_session: &mut ComputerSession,
) -> (ToolResult, Usage) {
    let args = parse_args(&tc.function.arguments);
    match tool {
        Some(ToolName::Subagent) => {
            let (res, usage) = crate::subagent::run_subagent_tool(
                &args,
                tctx.cfg,
                tctx.cwd,
                tctx.exe_dir,
                Some(cancel.clone()),
            )
            .await;
            (res, usage)
        }
        Some(ToolName::ViewImage) => (
            view_image_tool(&args, tctx.cwd, tctx.platform),
            Usage::default(),
        ),
        Some(ToolName::Computer) => (
            run_computer_tool(&args, &mut *tctx, computer_session, Some(cancel)).await,
            Usage::default(),
        ),
        Some(ToolName::AskUser) => (
            run_ask_user_tool(&tc.function.arguments, sink),
            Usage::default(),
        ),
        _ => (
            execute_tool(
                &tc.function.name,
                &tc.function.arguments,
                &mut *tctx,
                Some(cancel),
            )
            .await,
            Usage::default(),
        ),
    }
}

/// Everything the tool phase of one model step touches, bundled so `run_parallel_batch`
/// / `run_serial_batch` stay short-argument methods instead of 20-argument functions.
/// Built fresh per step from `run_agent_turn`'s disjoint locals.
struct ToolStep<'a> {
    cfg: &'a Config,
    cwd: &'a Path,
    exe_dir: Option<&'a Path>,
    shell_cwd: &'a mut PathBuf,
    jobs: &'a JobManager,
    platform: &'a dyn PlatformHooks,

    messages: &'a mut Vec<Message>,
    tool_meta: &'a mut HashMap<String, String>,
    undo_stack: &'a mut UndoStack,
    read_stamps: &'a mut HashMap<PathBuf, Option<SystemTime>>,
    approval: &'a mut ApprovalGate,
    sink: &'a mut dyn UiSink,
    cancel: Option<&'a mut watch::Receiver<bool>>,
    tool_cancel: Option<&'a mut watch::Receiver<u64>>,
    steer_queue: Option<&'a Arc<Mutex<VecDeque<String>>>>,
    watchdog: &'a mut TurnWatchdog,
    computer_session: &'a mut ComputerSession,
    seen_tool_ids: &'a mut HashSet<String>,
    handled_skip_gen: &'a mut u64,

    run_id: &'a str,
    model: &'a str,
    step: usize,
    cwd_text: String,
    responded_ids: HashSet<String>,
    pending_notes: Vec<String>,
    pending_images: Vec<ContentPart>,
}

impl ToolStep<'_> {
    /// Run the tool phase of one model reply: skip duplicates, walk the batches
    /// (parallel read-only fan-out vs serial barrier), then flush pending items.
    async fn run(&mut self, tool_calls: &[ToolCall], acc: &mut TurnAcc<'_>) {
        let (fresh_calls, dup_calls) = filter_duplicate_tool_calls(tool_calls, self.seen_tool_ids);
        let batches = build_tool_batches(&fresh_calls);
        let tool_phase_start = Instant::now();

        for dup in &dup_calls {
            let label = format_tool_label(dup);
            self.sink
                .on_tool_result(&label, true, "[已跳过重复工具调用]");
            self.responded_ids.insert(dup.id.clone());
            self.messages.push(Message::tool(
                dup.id.clone(),
                "[Skipped duplicate tool call]",
            ));
        }

        for (is_parallel_batch, batch) in batches {
            if self.cancel.as_deref().is_some_and(|rx| *rx.borrow()) {
                acc.aborted = true;
                break;
            }
            // Fan-out requires >1 read-only tools and none of them `view_image`, which
            // needs the platform layer and is therefore not safe to run concurrently.
            let can_fan_out = is_parallel_batch
                && batch.len() > 1
                && batch
                    .iter()
                    .all(|tc| ToolName::parse(&tc.function.name) != Some(ToolName::ViewImage));
            if can_fan_out {
                self.run_parallel_batch(&batch, acc).await;
            } else {
                self.run_serial_batch(&batch, acc).await;
            }
        }

        acc.timing.tool_total_ms = acc
            .timing
            .tool_total_ms
            .saturating_add(tool_phase_start.elapsed().as_millis() as u64);
        self.flush_pending(tool_calls, acc.aborted);
    }

    /// Execute a read-only batch concurrently (semaphore-capped). Results are collected
    /// in batch order so write-back order is deterministic and independent of timing.
    async fn run_parallel_batch(&mut self, batch: &[ToolCall], acc: &mut TurnAcc<'_>) {
        let names: Vec<String> = batch.iter().map(format_tool_label).collect();
        self.sink.on_tool_start(&format!(
            "{} tools in parallel ({})",
            batch.len(),
            names.join(", ")
        ));

        let (batch_cancel_rx, bridge_handle) = spawn_tool_cancel_bridge(
            self.cancel.as_deref(),
            self.tool_cancel.as_deref(),
            *self.handled_skip_gen,
        );
        let read_sem = Arc::new(Semaphore::new(MAX_PARALLEL_READS));
        let subagent_sem = Arc::new(Semaphore::new(MAX_PARALLEL_SUBAGENTS));
        let mut handles = Vec::with_capacity(batch.len());
        for tc in batch.iter().cloned() {
            let cfg_c = self.cfg.clone();
            let cwd_c = self.cwd.to_path_buf();
            let exe_c = self.exe_dir.map(Path::to_path_buf);
            let cancel_c = Some(batch_cancel_rx.clone());
            let sem = if ToolName::parse(&tc.function.name) == Some(ToolName::Subagent) {
                Arc::clone(&subagent_sem)
            } else {
                Arc::clone(&read_sem)
            };
            handles.push(tokio::spawn(async move {
                // Keep the permit for the whole tool call; dropping it early would let
                // more than MAX_PARALLEL_* tasks run at once.
                let Some(_permit) = acquire_or_cancel(sem, cancel_c.clone()).await else {
                    return cancelled_parallel_result();
                };
                if cancel_c.as_ref().is_some_and(|r| *r.borrow()) {
                    return cancelled_parallel_result();
                }
                run_parallel_safe_one(tc, cfg_c, cwd_c, exe_c, cancel_c).await
            }));
        }

        // Preserve batch order without sorting and surface any task panic explicitly
        // (never silently drop failed tasks and mislabel them as user-aborted).
        let mut joined_items = Vec::with_capacity(batch.len());
        for (tc, handle) in batch.iter().zip(handles) {
            let item = match handle.await {
                Ok(item) => item,
                Err(join_err) => (
                    ToolResult::err(format!("[Parallel tool error] {}", join_err)),
                    HashMap::new(),
                    Usage::default(),
                ),
            };
            joined_items.push((tc, item));
        }
        if let Some(h) = bridge_handle {
            h.abort();
        }

        // `handled_skip_gen` advances once per observed Ctrl+X so the next batch starts clean.
        let turn_aborted_now = self.cancel.as_deref().is_some_and(|r| *r.borrow());
        let tool_skipped_now = !turn_aborted_now
            && self
                .tool_cancel
                .as_deref()
                .is_some_and(|r| *r.borrow() > *self.handled_skip_gen);
        if tool_skipped_now {
            *self.handled_skip_gen = self.handled_skip_gen.saturating_add(1);
        }

        for (tc, (mut res, stamps, sub_u)) in joined_items {
            acc.turn_usage.add_assign(&sub_u);
            self.read_stamps.extend(stamps);
            let label = format!("{} [parallel]", format_tool_label(tc));
            if tool_skipped_now && !res.ok {
                res.text = USER_SKIPPED_TOOL_MSG.to_string();
                self.sink
                    .on_tool_result(&label, false, "已跳过当前工具（Ctrl+X），继续对话");
            } else {
                let first_line = summarize_tool_output(&tc.function.name, &res);
                self.sink.on_tool_result(&label, res.ok, &first_line);
            }
            self.finish_tool(tc, res, tool_skipped_now);
        }
    }

    /// Execute a serial batch (or a single tool): approval gate → dispatch → UI → finish.
    async fn run_serial_batch(&mut self, batch: &[ToolCall], acc: &mut TurnAcc<'_>) {
        for tc in batch {
            if self.cancel.as_deref().is_some_and(|rx| *rx.borrow()) {
                acc.aborted = true;
                break;
            }
            let label = format_tool_label(tc);
            if let Err(deny_msg) = self.approval.check(
                &tc.function.name,
                &tc.function.arguments,
                self.cwd,
                self.shell_cwd,
                self.sink,
            ) {
                let tool_text = format!("User denied execution: {}", deny_msg);
                self.sink.on_tool_result(&label, false, &deny_msg);
                self.responded_ids.insert(tc.id.clone());
                self.messages
                    .push(Message::tool(tc.id.clone(), tool_text));
                continue;
            }
            self.sink.on_tool_start(&label);

            let (mut tool_cancel_rx, bridge_handle) = spawn_tool_cancel_bridge(
                self.cancel.as_deref(),
                self.tool_cancel.as_deref(),
                *self.handled_skip_gen,
            );
            let tool = ToolName::parse(&tc.function.name);
            let mut res = if *tool_cancel_rx.borrow() {
                ToolResult::err("tool skipped before start")
            } else {
                let mut tctx = ToolContext {
                    cwd: self.cwd,
                    shell_cwd: &mut *self.shell_cwd,
                    exe_dir: self.exe_dir,
                    cfg: self.cfg,
                    undo_stack: &mut *self.undo_stack,
                    read_stamps: &mut *self.read_stamps,
                    jobs: self.jobs,
                    platform: self.platform,
                };
                let (res, usage) = dispatch_serial_tool(
                    tc,
                    tool,
                    &mut tctx,
                    &mut tool_cancel_rx,
                    &mut *self.sink,
                    &mut *self.computer_session,
                )
                .await;
                acc.turn_usage.add_assign(&usage);
                res
            };
            if let Some(h) = bridge_handle {
                h.abort();
            }
            if res.compact_summary.is_none() {
                if let Some(tool) = tool {
                    let args_v = parse_args(&tc.function.arguments);
                    res.compact_summary =
                        crate::tools::auto_compact_summary(tool, &args_v, &res);
                }
            }

            // Mirror the parallel path: Ctrl+X advances the skip generation exactly once.
            let turn_aborted_now = self.cancel.as_deref().is_some_and(|r| *r.borrow());
            let tool_skipped_now = !turn_aborted_now
                && self
                    .tool_cancel
                    .as_deref()
                    .is_some_and(|r| *r.borrow() > *self.handled_skip_gen);
            if tool_skipped_now {
                *self.handled_skip_gen = self.handled_skip_gen.saturating_add(1);
            }
            if tool_skipped_now {
                res.ok = false;
                res.text = USER_SKIPPED_TOOL_MSG.to_string();
                self.sink
                    .on_tool_result(&label, false, "已跳过当前工具（Ctrl+X），继续对话");
            } else if let Some((exp, steps)) = &res.plan_update {
                self.sink.on_plan(exp.as_deref(), steps);
            } else {
                let first_line = summarize_tool_output(&tc.function.name, &res);
                self.sink.on_tool_result(&label, res.ok, &first_line);
                let many = res.diffs.len() > 1;
                for d in &res.diffs {
                    let removed: Vec<String> =
                        d.hunks.iter().flat_map(|h| h.removed.clone()).collect();
                    let added: Vec<String> =
                        d.hunks.iter().flat_map(|h| h.added.clone()).collect();
                    self.sink.on_diff(&d.rel_path, &removed, &added, many);
                }
            }
            self.finish_tool(tc, res, tool_skipped_now);
        }
    }

    /// Common tail of every executed tool call (parallel and serial alike):
    /// compact-summary capture → trace record → transcript push → image collection →
    /// watchdog observation. `skipped` (Ctrl+X single-tool skip) suppresses the summary
    /// and the watchdog so a user interruption never counts as a model failure.
    fn finish_tool(&mut self, tc: &ToolCall, mut res: ToolResult, skipped: bool) {
        if !skipped {
            if let Some(summary) = res.compact_summary.take() {
                self.tool_meta.insert(tc.id.clone(), summary);
            }
        }
        crate::trace::record_tool(&crate::trace::ToolTrace {
            run_id: self.run_id,
            model: self.model,
            turn: self.step as u64,
            tool_name: &tc.function.name,
            args: &tc.function.arguments,
            cwd: &self.cwd_text,
            ok: res.ok,
            output: &res.text,
        });
        self.responded_ids.insert(tc.id.clone());
        self.messages.push(Message::tool(tc.id.clone(), res.text));
        if let Some(img) = res.image_part {
            self.pending_images.push(img);
        }
        if !skipped {
            if let Some(note) = self.watchdog.observe_tool_result(
                res.ok,
                &tc.function.name,
                &tc.function.arguments,
            ) {
                self.pending_notes.push(note);
            }
        }
    }

    /// Close a tool phase. Ordering is an API invariant: every `tool_call` must receive
    /// its tool response first, and only THEN watchdog notes, attached images and
    /// mid-turn steering may be appended — never interleaved (some gateways reject
    /// out-of-order tool messages).
    fn flush_pending(&mut self, tool_calls: &[ToolCall], aborted: bool) {
        ensure_tool_call_responses(self.messages, tool_calls, &mut self.responded_ids);
        if let Some(note) = self.watchdog.observe_steps(self.step) {
            self.pending_notes.push(note);
        }
        for note in self.pending_notes.drain(..) {
            self.messages.push(Message::user(note));
        }
        if !self.pending_images.is_empty() {
            let mut parts = vec![ContentPart::Text {
                text: "[Image attachment]".to_string(),
            }];
            parts.append(&mut self.pending_images);
            self.messages.push(Message::user_parts(parts));
        }
        if !aborted {
            drain_steer_queue(self.steer_queue, self.messages, &mut *self.sink);
        }
    }
}

pub async fn run_agent_turn(user_text: &str, ctx: &mut TurnCtx<'_>) -> Result<TurnOutcome, String> {
    let cfg = ctx.cfg;
    let messages = &mut *ctx.messages;
    let cwd = ctx.cwd;
    let shell_cwd = &mut *ctx.shell_cwd;
    let exe_dir = ctx.exe_dir;
    let home_dir = ctx.home_dir;
    let tool_meta = &mut *ctx.tool_meta;
    let undo_stack = &mut *ctx.undo_stack;
    let read_stamps = &mut *ctx.read_stamps;
    let jobs = ctx.jobs;
    let approval = &mut *ctx.approval;
    let session_meta = ctx.session_meta;
    let platform = ctx.platform;
    let sink = &mut *ctx.sink;
    let mut cancel = ctx.cancel.as_deref_mut();
    let mut tool_cancel = ctx.tool_cancel.as_deref_mut();
    let steer_queue = ctx.steer_queue.clone();

    prepare_turn(user_text, messages, cwd, jobs, sink);

    undo_stack.begin_turn();
    let mut watchdog = TurnWatchdog::new(cfg.max_steps);
    let computer_enabled = cfg.computer_mode != crate::config::ComputerMode::Off;
    if computer_enabled {
        platform.ensure_global_cancel_hotkey();
    }
    let schemas = tool_schemas_for(computer_enabled);
    let mut computer_session = ComputerSession::new(home_dir);
    let mut handled_skip_gen: u64 = tool_cancel.as_deref().map(|r| *r.borrow()).unwrap_or(0);
    let mut seen_tool_ids: HashSet<String> = HashSet::new();
    let mut acc = TurnAcc::new(session_meta, cfg, ctx.last_usage_anchor);
    let gw_cfg = GatewayRequestConfig {
        base_url: cfg.base_url.clone(),
        api_key: cfg.api_key.clone(),
        model: cfg.model.clone(),
        api_mode: cfg.api_mode.clone(),
        reasoning_effort: cfg.reasoning_effort.clone(),
        stream: cfg.stream,
        idle_timeout_ms: cfg.idle_timeout_ms,
        session_id: session_meta.id.clone(),
    };

    loop {
        acc.step += 1;
        if cfg.max_steps > 0 && acc.step > cfg.max_steps {
            break;
        }
        if cancel.as_deref().is_some_and(|rx| *rx.borrow()) {
            acc.aborted = true;
            break;
        }
        let folded =
            trim_old_tool_outputs_with_meta(messages, cfg.context_window, tool_meta, acc.usage_anchor);
        if folded > 0 {
            // Reset the real-token anchor after folding so the next check reflects the newly folded size.
            acc.usage_anchor = None;
        }

        let mut reply = match call_model_step(
            &gw_cfg,
            messages,
            &schemas,
            cancel.as_deref_mut(),
            sink,
            &mut acc,
        )
        .await
        {
            ModelStep::Reply(reply) => reply,
            ModelStep::Aborted => {
                acc.aborted = true;
                break;
            }
            ModelStep::Failed(msg) => {
                let _ = undo_stack.commit_turn();
                save_session(session_meta, messages, &sessions_dir(home_dir));
                return Err(msg);
            }
        };

        record_model_reply(&mut reply, messages, sink, &mut acc);
        if reply.tool_calls.is_empty() {
            if !acc.aborted && drain_steer_queue(steer_queue.as_ref(), messages, sink) > 0 {
                continue;
            }
            break;
        }

        {
            let mut step = ToolStep {
                cfg,
                cwd,
                exe_dir,
                shell_cwd: &mut *shell_cwd,
                jobs,
                platform,
                messages: &mut *messages,
                tool_meta: &mut *tool_meta,
                undo_stack: &mut *undo_stack,
                read_stamps: &mut *read_stamps,
                approval: &mut *approval,
                sink: &mut *sink,
                cancel: cancel.as_deref_mut(),
                tool_cancel: tool_cancel.as_deref_mut(),
                steer_queue: steer_queue.as_ref(),
                watchdog: &mut watchdog,
                computer_session: &mut computer_session,
                seen_tool_ids: &mut seen_tool_ids,
                handled_skip_gen: &mut handled_skip_gen,
                run_id: acc.run_id,
                model: acc.model,
                step: acc.step,
                cwd_text: cwd.to_string_lossy().into_owned(),
                responded_ids: HashSet::new(),
                pending_notes: Vec::new(),
                pending_images: Vec::new(),
            };
            step.run(&reply.tool_calls, &mut acc).await;
        }
        if acc.aborted {
            break;
        }
    }

    let touched_files = undo_stack.commit_turn();
    save_session(session_meta, messages, &sessions_dir(home_dir));
    Ok(acc.into_outcome(touched_files))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_old_tool_outputs_batch_folds_once_without_step_jitter() {
        // Window = 10_000 tokens -> trigger at 8_500, target floor at 6_000.
        let mut msgs = vec![Message::system("sys")];
        // Add 6 large old tool outputs (~1_500 tokens each => ~9_000 tokens > 8_500)
        for i in 0..6 {
            msgs.push(Message::assistant(format!("step {i}"), vec![], None));
            msgs.push(Message::tool(format!("call_{i}"), "a".repeat(4_800)));
        }
        // Keep 8 recent small messages after the old tool outputs
        for i in 0..8 {
            msgs.push(Message::user(format!("recent {i}")));
        }

        // Step 1 crosses 85% -> triggers 1 batch fold down below 60%
        let folded_step1 = trim_old_tool_outputs(&mut msgs, 10_000);
        assert!(
            folded_step1 >= 2,
            "expected batch fold on step 1, got {folded_step1}"
        );
        assert!(
            estimate_tokens(&msgs) <= 6_000,
            "expected tokens <= 60% after batch fold, got {}",
            estimate_tokens(&msgs)
        );

        // Next 4 steps append small messages -> strictly append-only (0 prefix mutations)
        for s in 2..=5 {
            msgs.push(Message::assistant(format!("small reply {s}"), vec![], None));
            msgs.push(Message::user(format!("follow-up {s}")));
            let folded = trim_old_tool_outputs(&mut msgs, 10_000);
            assert_eq!(folded, 0, "step {s} must stay append-only without jitter");
        }
    }

    #[test]
    fn filter_duplicate_tool_calls_skips_seen_ids() {
        use mcx_gw::ToolCallFunction;
        let mk = |id: &str, name: &str| ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        };
        let mut seen = HashSet::new();
        let (fresh1, dup1) = filter_duplicate_tool_calls(
            &[mk("call_1", "read_file"), mk("call_1", "read_file")],
            &mut seen,
        );
        assert_eq!(fresh1.len(), 1);
        assert_eq!(dup1.len(), 1);
        assert_eq!(dup1[0].id, "call_1");

        // Next step repeats call_1 due to gateway retry, plus a new call_2
        let (fresh2, dup2) = filter_duplicate_tool_calls(
            &[mk("call_1", "read_file"), mk("call_2", "edit_file")],
            &mut seen,
        );
        assert_eq!(fresh2.len(), 1);
        assert_eq!(fresh2[0].id, "call_2");
        assert_eq!(dup2.len(), 1);
        assert_eq!(dup2[0].id, "call_1");
    }

    #[test]
    fn step_namespaced_synthetic_ids_do_not_collide_across_steps() {
        use mcx_gw::ToolCallFunction;
        let mk = |id: &str, name: &str| ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        };
        let mut seen = HashSet::new();

        let mut step1 = vec![
            mk("call_0", "read_file"),
            mk("inline_0", "list_files"),
            mk("call_real_xyz", "search_files"),
        ];
        namespace_synthetic_tool_ids(&mut step1, 1);
        assert_eq!(step1[0].id, "step_1_call_0");
        assert_eq!(step1[1].id, "step_1_inline_0");
        assert_eq!(step1[2].id, "call_real_xyz");
        let (f1, d1) = filter_duplicate_tool_calls(&step1, &mut seen);
        assert_eq!(f1.len(), 3);
        assert!(d1.is_empty());

        let mut step2 = vec![
            mk("call_0", "read_file"),
            mk("inline_0", "list_files"),
            mk("call_real_xyz", "search_files"),
        ];
        namespace_synthetic_tool_ids(&mut step2, 2);
        assert_eq!(step2[0].id, "step_2_call_0");
        assert_eq!(step2[1].id, "step_2_inline_0");
        assert_eq!(step2[2].id, "call_real_xyz");
        let (f2, d2) = filter_duplicate_tool_calls(&step2, &mut seen);
        assert_eq!(f2.len(), 2, "step 2 synthetic IDs must not collide");
        assert_eq!(
            d2.len(),
            1,
            "real duplicate provider ID must still be deduplicated"
        );
        assert_eq!(d2[0].id, "call_real_xyz");
    }

    #[test]
    fn trim_old_tool_outputs_protects_latest_read_and_edit_outputs() {
        use mcx_gw::ToolCallFunction;
        let mk = |id: &str, name: &str| ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        };
        let mut msgs = vec![Message::system("sys")];
        // Earlier shell outputs (foldable, push total well past 85% of 10_000 window)
        for i in 0..7 {
            msgs.push(Message::assistant(
                "",
                vec![mk(&format!("sh_{i}"), "shell")],
                None,
            ));
            msgs.push(Message::tool(format!("sh_{i}"), "x".repeat(4_800)));
        }
        // Most recent read_file output (must be protected even if outside keep_recent=8)
        msgs.push(Message::assistant(
            "",
            vec![mk("read_latest", "read_file")],
            None,
        ));
        let original_read = "r".repeat(4_800);
        msgs.push(Message::tool("read_latest", original_read.clone()));
        // Push 10 small trailing messages so read_latest falls before `cutoff`
        for i in 0..10 {
            msgs.push(Message::user(format!("tail {i}")));
        }

        let folded = trim_old_tool_outputs(&mut msgs, 10_000);
        assert!(folded >= 1, "older shell outputs should fold");
        let read_msg = msgs
            .iter()
            .find_map(|m| match m {
                Message::Tool {
                    tool_call_id,
                    content,
                } if tool_call_id == "read_latest" => Some(content.as_str()),
                _ => None,
            })
            .expect("read_latest tool message must exist");
        assert_eq!(
            read_msg, original_read,
            "latest read_file output must be protected from batch folding"
        );
    }

    #[tokio::test]
    async fn tool_only_cancel_fires_without_aborting_parent_turn() {
        let (turn_tx, turn_rx) = watch::channel(false);
        let (skip_tx, skip_rx) = watch::channel(0u64);
        let (mut bridged, handle) =
            spawn_tool_cancel_bridge(Some(&turn_rx), Some(&skip_rx), 0);
        assert!(!*bridged.borrow());

        // Trigger Ctrl+X (tool-only skip)
        skip_tx.send(1).unwrap();
        bridged.changed().await.unwrap();
        assert!(*bridged.borrow(), "bridged tool cancel must become true");
        assert!(!*turn_rx.borrow(), "parent turn cancel must remain false");
        drop(turn_tx);
        if let Some(h) = handle {
            h.abort();
        }
    }

    #[test]
    fn format_tool_label_flattens_multiline_commands_and_controls() {
        let tc = ToolCall {
            id: "call_1".into(),
            call_type: "function".into(),
            function: mcx_gw::ToolCallFunction {
                name: "shell".into(),
                arguments: json!({
                    "command": "python -c \"\nimport os\r\n\thits=[]\x08\nfor x in a:\""
                })
                .to_string(),
            },
        };
        let label = format_tool_label(&tc);
        assert!(
            !label.chars().any(|c| c.is_control()),
            "tool label must stay single-line and control-free: {label:?}"
        );
        assert!(
            label.contains("python -c \" import os hits=[]"),
            "{label:?}"
        );
        assert!(label.contains("「运行 Python」"), "{label:?}");
    }

    #[test]
    fn format_tool_label_strips_powershell_boilerplate_and_translates_intent() {
        let mk = |args: Value| ToolCall {
            id: "call_s".into(),
            call_type: "function".into(),
            function: mcx_gw::ToolCallFunction {
                name: "shell".into(),
                arguments: args.to_string(),
            },
        };

        let l1 = format_tool_label(&mk(json!({
            "command": "$ErrorActionPreference='SilentlyContinue'; [Console]::OutputEncoding=[Text.Encoding]::UTF8; dir E:\\github_recovery* /s /b"
        })));
        assert!(l1.starts_with("shell 「搜索文件」 dir E:\\github_recovery*"), "{l1:?}");

        let l2 = format_tool_label(&mk(json!({
            "command": "cd crates/mcx-core; cargo test --workspace"
        })));
        assert!(l2.starts_with("shell 「跑单测」 cargo test --workspace"), "{l2:?}");

        let l3 = format_tool_label(&mk(json!({
            "command": "$ErrorActionPreference='Stop'; git log -n 5 --oneline",
            "summary": "查看最近提交"
        })));
        assert!(l3.starts_with("shell 「查看最近提交」 git log -n 5"), "{l3:?}");
    }

    #[test]
    fn summarize_shell_output_skips_exit_code_zero_boilerplate() {
        let ok_res = ToolResult::ok("Exit code: 0\nWall time: 0.2 seconds\nOutput:\nE:\\github_recovery\\a.rs\nmore");
        assert_eq!(summarize_tool_output("shell", &ok_res), "E:\\github_recovery\\a.rs");

        let ok_empty = ToolResult::ok("Exit code: 0\nWall time: 0.1 seconds\nOutput:\n(无输出)");
        assert_eq!(summarize_tool_output("shell", &ok_empty), "");

        let err_res = ToolResult::err("Exit code: 1\nWall time: 1.0 seconds\nOutput:\n[stderr]\ncargo failed");
        assert_eq!(summarize_tool_output("shell", &err_res), "Exit code: 1 · cargo failed");
    }

    #[tokio::test]
    async fn consecutive_ctrl_x_skips_are_not_swallowed() {
        let (_turn_tx, turn_rx) = watch::channel(false);
        let (skip_tx, skip_rx) = watch::channel(0u64);
        let mut handled = 0u64;

        // Tool 1 starts; user rapidly presses Ctrl+X twice (gen 1 and gen 2)
        let (rx1, h1) = spawn_tool_cancel_bridge(Some(&turn_rx), Some(&skip_rx), handled);
        assert!(!*rx1.borrow());
        skip_tx.send(1).unwrap();
        skip_tx.send(2).unwrap();
        let mut rx1_wait = rx1.clone();
        rx1_wait.changed().await.unwrap();
        assert!(*rx1_wait.borrow());
        if let Some(h) = h1 {
            h.abort();
        }
        handled += 1;

        // Tool 2 starts immediately: queued second Ctrl+X (gen 2 > handled 1) triggers immediately
        let (rx2, h2) = spawn_tool_cancel_bridge(Some(&turn_rx), Some(&skip_rx), handled);
        assert!(*rx2.borrow(), "second queued Ctrl+X must not be swallowed");
        assert!(h2.is_none());
        handled += 1;

        // Tool 3 starts cleanly: no pending Ctrl+X, waits until user presses Ctrl+X a 3rd time
        let (rx3, h3) = spawn_tool_cancel_bridge(Some(&turn_rx), Some(&skip_rx), handled);
        assert!(!*rx3.borrow());
        skip_tx.send(3).unwrap();
        let mut rx3_wait = rx3.clone();
        rx3_wait.changed().await.unwrap();
        assert!(*rx3_wait.borrow());
        if let Some(h) = h3 {
            h.abort();
        }
    }

    #[test]
    fn real_token_anchor_triggers_folding_when_char_heuristic_underestimates() {
        let mut msgs = vec![Message::system("sys")];
        msgs.push(Message::assistant("step 0", vec![], None));
        msgs.push(Message::tool("c0", "z".repeat(2_000)));
        for i in 0..12 {
            msgs.push(Message::user(format!("m{i}")));
        }
        let anchor = Some((9_000u64, msgs.len()));
        let folded = trim_old_tool_outputs_with_meta(&mut msgs, 10_000, &HashMap::new(), anchor);
        assert_eq!(folded, 1);
    }

    #[test]
    fn trim_old_tool_outputs_prefers_compact_summary_and_keeps_last_12() {
        use mcx_gw::ToolCallFunction;
        let mk = |id: &str, name: &str| ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        };
        let mut msgs = vec![Message::system("sys")];
        let mut meta = HashMap::new();
        for i in 0..7 {
            let id = format!("build{i}");
            msgs.push(Message::assistant("", vec![mk(&id, "shell")], None));
            msgs.push(Message::tool(id.clone(), "x".repeat(4_800)));
            meta.insert(id, format!("[shell] cmd=cargo test exit=101 errors=1 first_err=boom log=f{i}"));
        }
        msgs.push(Message::assistant("", vec![mk("read_latest", "read_file")], None));
        let original_read = "r".repeat(4_800);
        msgs.push(Message::tool("read_latest", original_read.clone()));
        for i in 0..14 {
            msgs.push(Message::user(format!("tail {i}")));
        }
        let last12_before: Vec<String> = msgs[msgs.len() - 12..]
            .iter()
            .map(|m| m.text())
            .collect();
        let folded = trim_old_tool_outputs_with_meta(&mut msgs, 10_000, &meta, None);
        assert!(folded >= 1);
        assert!(msgs.iter().any(|m| m.text().contains("[folded earlier tool output: [shell]")));
        let read_msg = msgs
            .iter()
            .find_map(|m| match m {
                Message::Tool { tool_call_id, content } if tool_call_id == "read_latest" => {
                    Some(content.as_str())
                }
                _ => None,
            })
            .expect("read_latest exists");
        assert_eq!(read_msg, original_read);
        let last12_after: Vec<String> = msgs[msgs.len() - 12..]
            .iter()
            .map(|m| m.text())
            .collect();
        assert_eq!(last12_before, last12_after);
        let mut fallback_msgs = vec![Message::system("sys")];
        for i in 0..7 {
            let id = format!("plain{i}");
            fallback_msgs.push(Message::assistant("", vec![mk(&id, "shell")], None));
            fallback_msgs.push(Message::tool(id, "y".repeat(4_800)));
        }
        let folded = trim_old_tool_outputs_with_meta(&mut fallback_msgs, 10_000, &HashMap::new(), None);
        assert!(folded >= 1);
        assert!(fallback_msgs.iter().any(|m| m.text().contains("earlier tool output truncated by ")));
    }
}
