//! Pure `AppState` data model, status/help cards, session adoption, and workspace/model switching.

use crate::agent::{ChoicePick, TurnTiming, UiSink};
use crate::approval::ApprovalGate;
use crate::config::Config;
use crate::jobs::JobManager;
use crate::prompt::{build_system_prompt, estimate_tokens};
use crate::session::{
    create_session_id, load_state, now_millis, record_model, record_workspace_switch, SessionMeta,
    SessionRecord,
};
use crate::slash::{parse_slash, strip_invisible, SlashCmd};
use crate::tools::fs_tools::SKIP_DIRS;
use crate::tools::PlatformHooks;
use crate::undo::UndoStack;
use mcx_gw::{Message, Usage};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub struct AppState {
    pub cfg: Config,
    pub cwd: PathBuf,
    pub shell_cwd: PathBuf,
    pub exe_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub messages: Vec<Message>,
    pub loaded_guides: Vec<String>,
    pub session_meta: SessionMeta,
    pub undo_stack: UndoStack,
    pub read_stamps: HashMap<PathBuf, Option<SystemTime>>,
    pub tool_meta: HashMap<String, String>,
    pub jobs: JobManager,
    pub approval: ApprovalGate,
    pub last_usage: Option<Usage>,
    pub last_usage_msg_len: usize,
    pub session_usage: Usage,
    pub last_timing: Option<TurnTiming>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LineAction {
    /// Local slash command or empty line handled (do NOT print `▸ Worked for`).
    Handled,
    /// Ran an agent turn or `!shell` / `/compact` (print `▸ Worked for` in TUI).
    RanTurn,
    Exit,
}

impl AppState {
    pub fn new(
        cfg: Config,
        cwd: PathBuf,
        exe_dir: Option<PathBuf>,
        home_dir: Option<PathBuf>,
        is_windows: bool,
    ) -> Self {
        let sys = build_system_prompt(&cwd, &cfg, is_windows, home_dir.as_deref());
        let messages = vec![Message::system(sys.prompt)];
        let session_meta = SessionMeta {
            id: create_session_id(),
            created_at: now_millis(),
            cwd: cwd.to_string_lossy().to_string(),
            model: cfg.model.clone(),
        };
        let shell_cwd = cwd.clone();
        let approval = ApprovalGate::new_with_computer(cfg.approval_mode, cfg.computer_mode);
        Self {
            cfg,
            cwd,
            shell_cwd,
            exe_dir,
            home_dir,
            messages,
            loaded_guides: sys.loaded_guides,
            session_meta,
            undo_stack: UndoStack::new(20),
            read_stamps: HashMap::new(),
            tool_meta: HashMap::new(),
            jobs: JobManager::new(),
            approval,
            last_usage: None,
            last_usage_msg_len: 0,
            session_usage: Usage::default(),
            last_timing: None,
        }
    }

    /// Returns true if this input line will run a long cancellable operation (agent turn, `!cmd`, `/compact`).
    /// Interactive slash commands (`/model`, `/resume`, `/cd`, `/effort`, `/status`, ...) return `false`
    /// so `CancelGuard` never holds the `inputbus` lease while `Choice::open` runs!
    pub fn needs_cancel_guard(raw_line: &str) -> bool {
        let clean = strip_invisible(raw_line.trim());
        if clean.is_empty() {
            return false;
        }
        match parse_slash(&clean) {
            Some(SlashCmd::Compact | SlashCmd::Doctor | SlashCmd::Shell(_)) => true,
            Some(_) => false,
            None => true,
        }
    }

    /// Returns true if this input line is a normal user prompt that should enable mid-turn Steering.
    pub fn is_agent_prompt(raw_line: &str) -> bool {
        let clean = strip_invisible(raw_line.trim());
        !clean.is_empty() && parse_slash(&clean).is_none()
    }

    pub fn est_tokens(&self) -> u64 {
        estimate_tokens(&self.messages) as u64
    }

    pub fn last_usage_anchor(&self) -> Option<(u64, usize)> {
        self.last_usage
            .as_ref()
            .filter(|u| u.prompt_tokens > 0)
            .map(|u| (u.prompt_tokens, self.last_usage_msg_len))
    }

    pub(crate) fn refresh_system_prompt(&mut self, is_windows: bool) {
        let sys = build_system_prompt(&self.cwd, &self.cfg, is_windows, self.home_dir.as_deref());
        self.loaded_guides = sys.loaded_guides;
        if let Some(Message::System { content }) = self.messages.first_mut() {
            *content = sys.prompt;
        }
    }

    pub fn adopt_session(&mut self, s: SessionRecord, keep_model: bool, is_windows: bool) {
        let p = PathBuf::from(&s.cwd);
        if !s.cwd.is_empty() && p.is_dir() {
            self.cwd = p;
        }
        self.shell_cwd = self.cwd.clone();
        if !s.model.is_empty() && !keep_model {
            self.cfg.model = s.model;
        }
        self.messages = s.messages;
        self.refresh_system_prompt(is_windows);
        self.session_meta = SessionMeta {
            id: s.id,
            created_at: s.created_at,
            cwd: self.cwd.to_string_lossy().to_string(),
            model: self.cfg.model.clone(),
        };
        self.last_usage = None;
        self.last_usage_msg_len = 0;
        self.session_usage = Usage::default();
        self.last_timing = None;
        self.undo_stack = UndoStack::new(20);
        self.read_stamps.clear();
        self.tool_meta.clear();
        self.approval.reset_session_grants();
    }

    pub fn format_status_card(&self) -> String {
        let est = estimate_tokens(&self.messages) as u64;
        let (shown_tok, tok_prefix) = match &self.last_usage {
            Some(u) if u.prompt_tokens > 0 => (u.prompt_tokens, ""),
            _ => (est, "~"),
        };
        let pct = if self.cfg.context_window > 0 {
            ((shown_tok as f64 / self.cfg.context_window as f64) * 100.0)
                .round()
                .min(100.0) as usize
        } else {
            0
        };
        let effort = if self.cfg.reasoning_effort.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.cfg.reasoning_effort)
        };
        let rules = if self.loaded_guides.is_empty() {
            "none".to_string()
        } else {
            self.loaded_guides.join(" → ")
        };
        let usage_line = if self.session_usage.prompt_tokens > 0 {
            let hit = self.session_usage.cache_hit_pct().unwrap_or(0);
            format!(
                "   usage:      {:.1}k in ({:.1}k cached · {}% hit) · {:.1}k out\n",
                self.session_usage.prompt_tokens as f64 / 1000.0,
                self.session_usage.cached_tokens as f64 / 1000.0,
                hit,
                self.session_usage.completion_tokens as f64 / 1000.0,
            )
        } else {
            String::new()
        };
        let timing_line = if let Some(t) = &self.last_timing {
            let ttft = match t.gw_first_byte_ms {
                Some(ms) => format!(" (ttft {:.1}s)", ms as f64 / 1000.0),
                None => String::new(),
            };
            format!(
                "   last turn:  gateway {:.1}s{} · tools {:.1}s\n",
                t.gw_total_ms as f64 / 1000.0,
                ttft,
                t.tool_total_ms as f64 / 1000.0,
            )
        } else {
            String::new()
        };
        let approval_tag = if self.approval.session_workspace_write_allowed()
            && self.approval.mode() == crate::approval::ApprovalMode::Ask
        {
            "Ask (workspace writes allowed for session)"
        } else {
            self.approval.mode().display_label()
        };
        let steps_label = if self.cfg.max_steps == 0 {
            "unlimited".to_string()
        } else {
            self.cfg.max_steps.to_string()
        };
        format!(
            "\n >_ Session Status ({})\n   model:      {}{}\n   mode:       {} (/mode ask|yolo|save) · computer: {} (/computer off|ask|yolo)\n   gateway:    {} [{}]\n   directory:  {}\n   context:    {}{:.1}k tokens ({}% of {}k) · undo: {}/20 turns · bg jobs: {}\n{}{}   limits:     maxSteps={} · shellTimeout={}s · shellOutput={}k\n   rules:      {}\n   keyboard:   newline = Shift+Enter / Alt+Enter / Ctrl+J · stop tool = Ctrl+X (global Ctrl+Shift+X)\n",
            self.session_meta.id,
            self.cfg.model,
            effort,
            approval_tag,
            self.approval.computer_mode().display_label(),
            self.cfg.base_url,
            self.cfg.api_mode,
            self.cwd.display(),
            tok_prefix,
            shown_tok as f64 / 1000.0,
            pct,
            self.cfg.context_window / 1000,
            self.undo_stack.depth(),
            self.jobs.running_count(),
            usage_line,
            timing_line,
            steps_label,
            self.cfg.shell_timeout_ms / 1000,
            self.cfg.shell_output_chars / 1000,
            rules
        )
    }

    pub fn apply_workspace_switch(
        &mut self,
        target: PathBuf,
        platform: &dyn PlatformHooks,
        sink: &mut dyn UiSink,
    ) {
        let prev = self.cwd.clone();
        self.cwd = std::fs::canonicalize(&target).unwrap_or(target);
        self.shell_cwd = self.cwd.clone();
        self.undo_stack = UndoStack::new(20);
        self.read_stamps.clear();
        self.approval.reset_session_grants();
        self.refresh_system_prompt(platform.is_windows());
        self.session_meta.cwd = self.cwd.to_string_lossy().to_string();
        record_workspace_switch(Some(&prev), &self.cwd, self.home_dir.as_deref());
        sink.on_notice(&format!(" ● Workspace: {}\n", self.cwd.display()));
    }

    /// Update approval mode while keeping `messages[0]` frozen once a conversation has started
    /// so toggling Ask/YOLO never invalidates the entire KV-cache prefix.
    pub fn set_approval_mode_preserving_cache(
        &mut self,
        next: crate::approval::ApprovalMode,
        is_windows: bool,
    ) {
        self.cfg.approval_mode = next;
        self.approval.set_mode(next);
        if self.messages.len() <= 1 {
            self.refresh_system_prompt(is_windows);
        } else {
            self.messages.push(Message::user(format!(
                "[系统切换提示] 当前审批模式已切换为 {}。",
                next.display_label()
            )));
        }
    }

    pub fn toggle_approval_mode(
        &mut self,
        platform: &dyn PlatformHooks,
    ) -> crate::approval::ApprovalMode {
        let next = match self.approval.mode() {
            crate::approval::ApprovalMode::Ask => crate::approval::ApprovalMode::Yolo,
            crate::approval::ApprovalMode::Yolo => crate::approval::ApprovalMode::Ask,
        };
        self.set_approval_mode_preserving_cache(next, platform.is_windows());
        if self.home_dir.is_some() {
            let mut patch = serde_json::Map::new();
            patch.insert(
                "approvalMode".into(),
                serde_json::Value::String(next.as_str().to_string()),
            );
            let _ = crate::config::save_global_config(&patch, self.home_dir.as_deref());
        }
        next
    }

    pub fn apply_model_switch(
        &mut self,
        model: &str,
        platform: &dyn PlatformHooks,
        sink: &mut dyn UiSink,
    ) {
        self.cfg.model = model.to_string();
        self.session_meta.model = self.cfg.model.clone();
        self.refresh_system_prompt(platform.is_windows());
        record_model(&self.cfg.model, self.home_dir.as_deref());
        sink.on_notice(&format!(" ● Model switched to {}\n", self.cfg.model));
    }

    /// `--resume` / `/resume` history replay: keep user questions + assistant text, skip tool/system noise.
    pub fn replayable(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for m in &self.messages {
            let (role, text) = match m {
                Message::User { .. } => ("user", m.text()),
                Message::Assistant { content, .. } => ("assistant", content.clone()),
                _ => continue,
            };
            let t = text.trim();
            if t.is_empty()
                || t.starts_with("[系统切换提示]")
                || t.starts_with("[用户刚在终端手动执行")
                || t.starts_with("[view_image")
            {
                continue;
            }
            out.push((role.to_string(), text));
        }
        out
    }

    pub fn format_help_card(&self) -> String {
        "\n >_ Commands & Shortcuts\n   /status         模型 / 接口地址 / 目录 / token / undo / 后台任务\n   /doctor         只读一键体检（工作区 / 配置回退 / 网关连通性 / shell / rg / 上下文水位）\n   /diff           查看上一轮快照的文件行级差异（不依赖 git）\n   /jobs [...]     后台任务槽（/jobs | /jobs logs <id> | /jobs stop <id|all>）\n   /cd [dir]       切换工作区（支持直接粘贴或拖入文件夹路径；无参弹选择器）\n   /model [id]     切换模型（无参弹实时筛选选择器）\n   /effort [lvl]   思考档位（off / low / medium / high / max）\n   /mode [m]       审批模式（无参弹窗选择 · /yolo · /ask · Shift+Tab 秒切）\n   /key [sk-...]   查看或设置 API key（写入全局配置）\n   /url [https://] 查看或设置接口地址 Base URL（写入全局配置）\n   /resume [id]    恢复历史会话（无参弹选择器）\n   /compact        压缩当前上下文\n   /skill [name]   查看或加载技能\n   /undo           回滚上一轮文件改动（含 shell 自动快照）\n   /copy           复制上一条助手回复\n   /mouse          切换鼠标滚轮模式\n   /clear          开启新对话\n   /exit           退出\n   !<命令>         直接在本机 shell 执行 shell 命令\n   快捷键          Shift+Tab 切审批模式 · Shift/Alt+Enter 或 Ctrl+J 换行 · Ctrl+V 贴图 · PgUp/PgDn/滚轮 翻页 · Ctrl+X 仅停当前工具 · Esc / Ctrl+C 中止整轮\n"
            .to_string()
    }

    pub(crate) fn interactive_switch_workspace(
        &mut self,
        platform: &dyn PlatformHooks,
        sink: &mut dyn UiSink,
    ) {
        let mut browse_dir = self.cwd.clone();
        let st = load_state(self.home_dir.as_deref());

        enum CdChoice {
            Select(PathBuf),
            Browse(PathBuf),
            Dialog,
        }

        loop {
            let mut entries: Vec<((String, String), CdChoice)> = Vec::new();

            if let Some(clip_raw) = platform.get_clipboard_text() {
                if let Some((clip_dir, from_file)) =
                    resolve_cd_path(&clip_raw, &browse_dir, self.home_dir.as_deref())
                {
                    let canon_clip =
                        std::fs::canonicalize(&clip_dir).unwrap_or_else(|_| clip_dir.clone());
                    let canon_cur =
                        std::fs::canonicalize(&self.cwd).unwrap_or_else(|_| self.cwd.clone());
                    if canon_clip != canon_cur && clip_dir != browse_dir {
                        let tag = if from_file {
                            "剪贴板文件所在目录 · 回车即切"
                        } else {
                            "剪贴板路径 · 回车即切"
                        };
                        entries.push((
                            (
                                "📋 粘贴剪贴板目录".to_string(),
                                format!("{} ({})", clip_dir.display(), tag),
                            ),
                            CdChoice::Select(clip_dir),
                        ));
                    }
                }
            }

            let active_tag = if browse_dir == self.cwd {
                "● active"
            } else {
                "confirm"
            };
            entries.push((
                (
                    "✓ Use current folder".to_string(),
                    format!("{} ({})", browse_dir.display(), active_tag),
                ),
                CdChoice::Select(browse_dir.clone()),
            ));

            if let Some(parent) = browse_dir.parent() {
                if parent != browse_dir {
                    entries.push((
                        ("../".to_string(), format!("Up to {}", parent.display())),
                        CdChoice::Browse(parent.to_path_buf()),
                    ));
                }
            }

            if let Ok(rd) = std::fs::read_dir(&browse_dir) {
                let mut subdirs: Vec<String> = rd
                    .flatten()
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| !n.starts_with('.') && !SKIP_DIRS.contains(&n.as_str()))
                    .collect();
                subdirs.sort_by_key(|s| s.to_ascii_lowercase());
                for name in subdirs.into_iter().take(60) {
                    let next = browse_dir.join(&name);
                    entries.push((
                        (format!("{}/", name), "Enter folder".to_string()),
                        CdChoice::Browse(next),
                    ));
                }
            }

            for r in &st.recent_workspaces {
                let p = PathBuf::from(r);
                if p == browse_dir || !p.is_dir() {
                    continue;
                }
                let label = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(r)
                    .to_string();
                entries.push(((label, format!("{} · recent", r)), CdChoice::Select(p)));
            }

            if platform.is_windows() {
                entries.push((
                    (
                        "Open Windows folder dialog…".to_string(),
                        "Pick any folder via system GUI".to_string(),
                    ),
                    CdChoice::Dialog,
                ));
            }

            let items: Vec<(String, String)> = entries.iter().map(|(it, _)| it.clone()).collect();
            let title = format!("Switch Workspace · {}", browse_dir.display());
            match sink.on_choice_or_input(
                &title,
                &items,
                "筛选列表，或直接粘贴 / 拖入文件夹路径按 Enter 切换…",
            ) {
                ChoicePick::Cancelled => {
                    sink.on_notice(" 已取消\n");
                    return;
                }
                ChoicePick::Input(raw) => {
                    if let Some((dir, from_file)) =
                        resolve_cd_path(&raw, &browse_dir, self.home_dir.as_deref())
                    {
                        if from_file {
                            sink.on_notice(" ● 检测到文件路径，已自动切换到其所在目录\n");
                        }
                        self.apply_workspace_switch(dir, platform, sink);
                    } else {
                        sink.on_notice(&format!(
                            " ● 目录不存在：{}（请确认粘贴或拖入的是有效路径）\n",
                            raw.trim()
                        ));
                    }
                    return;
                }
                ChoicePick::Selected(idx) => {
                    let Some((_, action)) = entries.get(idx) else {
                        sink.on_notice(" 已取消\n");
                        return;
                    };
                    match action {
                        CdChoice::Select(dir) => {
                            self.apply_workspace_switch(dir.clone(), platform, sink);
                            return;
                        }
                        CdChoice::Browse(dir) => {
                            browse_dir = dir.clone();
                        }
                        CdChoice::Dialog => {
                            if let Some(dir) = platform.pick_folder_dialog() {
                                self.apply_workspace_switch(dir, platform, sink);
                            } else {
                                sink.on_notice(" 已取消\n");
                            }
                            return;
                        }
                    }
                }
            }
        }
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        crate::tools::shaper::cleanup_spill_logs();
    }
}

fn percent_decode_uri(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Normalize a user-typed, clipboard-copied, or Explorer-dragged path for `/cd`.
/// Returns `(directory_path, used_parent_of_file)` if the target exists.
pub fn resolve_cd_path(raw: &str, cwd: &Path, home_dir: Option<&Path>) -> Option<(PathBuf, bool)> {
    let cleaned = strip_invisible(raw);
    let mut s = cleaned.trim();
    if s.is_empty() || s.contains('\n') || s.contains('\r') {
        // Multi-line clipboard prose is not a directory path; still allow single-line with trailing newline
        let lines: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if lines.len() != 1 {
            return None;
        }
        s = lines[0];
    }
    // Strip PowerShell drag-and-drop call operator `& '...'` / `& "..."`
    if let Some(rest) = s.strip_prefix('&') {
        let rest = rest.trim_start();
        if rest.starts_with(['"', '\'']) {
            s = rest;
        }
    }
    // Unwrap matching or pasted quotes (e.g. Explorer "Copy as path" -> `"C:\foo bar"`)
    loop {
        let trimmed = s.trim();
        let next = trimmed
            .strip_prefix('"')
            .and_then(|x| x.strip_suffix('"'))
            .or_else(|| {
                trimmed
                    .strip_prefix('\'')
                    .and_then(|x| x.strip_suffix('\''))
            });
        match next {
            Some(inner) => s = inner,
            None => {
                s = trimmed.trim_matches(['"', '\'']).trim();
                break;
            }
        }
    }
    if s.is_empty() {
        return None;
    }

    let decoded_owned: String;
    if let Some(uri_rest) = s
        .strip_prefix("file:///")
        .or_else(|| s.strip_prefix("FILE:///"))
    {
        let dec = percent_decode_uri(uri_rest);
        // On POSIX `file:///tmp/x` needs the leading `/`; on Windows `file:///C:/x` has a drive letter.
        let has_drive = dec.as_bytes().get(1) == Some(&b':');
        decoded_owned = if has_drive {
            dec.replace('/', "\\")
        } else {
            format!("/{}", dec)
        };
        s = decoded_owned.as_str();
    }

    let expanded = if s == "~" || s.starts_with("~/") || s.starts_with("~\\") {
        let home = home_dir
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))?;
        let tail = s[1..].trim_start_matches(['/', '\\']);
        if tail.is_empty() {
            home
        } else {
            home.join(tail)
        }
    } else {
        let p = PathBuf::from(s);
        if p.is_absolute() {
            p
        } else {
            cwd.join(p)
        }
    };

    if expanded.is_dir() {
        Some((expanded, false))
    } else if expanded.is_file() {
        expanded
            .parent()
            .filter(|p| p.is_dir())
            .map(|p| (p.to_path_buf(), true))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_cd_path_handles_quotes_ps_drag_bidi_file_uri_and_file_parent() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mcx-cd-test-{nanos}"));
        let proj = root.join("我的 项目");
        std::fs::create_dir_all(&proj).unwrap();
        let file = proj.join("README.md");
        std::fs::write(&file, "hi").unwrap();

        // 1) Explorer Copy-as-path quotes + hidden LRE bidi char
        let quoted = format!("\u{202a}\"{}\"", proj.display());
        let (dir, from_file) = resolve_cd_path(&quoted, &root, None).expect("quoted dir");
        assert_eq!(dir, proj);
        assert!(!from_file);

        // 2) PowerShell drag `& '...'`
        let ps_drag = format!("& '{}'", proj.display());
        let (dir2, from_file2) = resolve_cd_path(&ps_drag, &root, None).expect("ps drag dir");
        assert_eq!(dir2, proj);
        assert!(!from_file2);

        // 3) Dragging a file inside the project resolves to its parent folder
        let (dir3, from_file3) =
            resolve_cd_path(&format!("\"{}\"", file.display()), &root, None).expect("file parent");
        assert_eq!(dir3, proj);
        assert!(from_file3);

        // 4) Non-path multi-line clipboard prose returns None
        assert!(resolve_cd_path("line1\nline2", &root, None).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
