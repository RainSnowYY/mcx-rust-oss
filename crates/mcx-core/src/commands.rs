//! Static `match` dispatcher over `SlashCmd<'a>` and agent turn orchestration.
//!
//! State & formatting live in `state.rs`; zero-allocation parsing lives in `slash.rs`.

use crate::agent::{run_agent_turn, TurnCtx, UiSink};
use crate::approval::ApprovalMode;
use crate::config::{
    global_config_path, mask_api_key, normalize_base_url, save_global_config, save_user_config,
};
use crate::prompt::{
    build_system_prompt, detect_model_family, estimate_tokens, load_skill_body, load_skills,
    skill_roots,
};
use crate::session::{
    clean_session_title, create_session_id, find_session_by_id_or_latest, format_relative_time,
    list_saved_sessions, load_state, now_millis, save_session, sessions_dir, SessionMeta,
};
use crate::slash::{parse_slash, SlashCmd};
use crate::tools::shell::run_shell;
use crate::tools::PlatformHooks;
use crate::undo::UndoStack;
use mcx_gw::{Message, Usage};
use serde_json::{Map, Value};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

pub use crate::slash::strip_invisible;
pub use crate::state::{AppState, LineAction};

impl AppState {
    pub async fn handle_input_line(
        &mut self,
        raw_line: &str,
        platform: &dyn PlatformHooks,
        sink: &mut dyn UiSink,
        cancel: Option<&mut watch::Receiver<bool>>,
    ) -> LineAction {
        self.handle_input_line_with_steer(raw_line, platform, sink, cancel, None)
            .await
    }

    pub async fn handle_input_line_with_steer(
        &mut self,
        raw_line: &str,
        platform: &dyn PlatformHooks,
        sink: &mut dyn UiSink,
        cancel: Option<&mut watch::Receiver<bool>>,
        steer_queue: Option<Arc<Mutex<VecDeque<String>>>>,
    ) -> LineAction {
        self.handle_input_line_with_controls(raw_line, platform, sink, cancel, None, steer_queue)
            .await
    }

    pub async fn handle_input_line_with_controls(
        &mut self,
        raw_line: &str,
        platform: &dyn PlatformHooks,
        sink: &mut dyn UiSink,
        cancel: Option<&mut watch::Receiver<bool>>,
        tool_cancel: Option<&mut watch::Receiver<u64>>,
        steer_queue: Option<Arc<Mutex<VecDeque<String>>>>,
    ) -> LineAction {
        let clean = strip_invisible(raw_line.trim());
        let line = clean.as_str();
        if line.is_empty() {
            return LineAction::Handled;
        }

        if let Some(cmd) = parse_slash(line) {
            return self.dispatch_slash(cmd, platform, sink, cancel).await;
        }

        // Normal user prompt -> run agent turn
        let last_usage_anchor = self.last_usage_anchor();
        let mut turn_ctx = TurnCtx {
            cfg: &self.cfg,
            messages: &mut self.messages,
            cwd: &self.cwd,
            shell_cwd: &mut self.shell_cwd,
            exe_dir: self.exe_dir.as_deref(),
            home_dir: self.home_dir.as_deref(),
            last_usage_anchor,
            undo_stack: &mut self.undo_stack,
            read_stamps: &mut self.read_stamps,
            tool_meta: &mut self.tool_meta,
            jobs: &self.jobs,
            approval: &mut self.approval,
            session_meta: &self.session_meta,
            platform,
            sink,
            cancel,
            tool_cancel,
            steer_queue,
        };
        let turn_res = run_agent_turn(line, &mut turn_ctx).await;
        // Sync back mid-turn approval domain switches (e.g. `[O] 放行并切 YOLO`) so `/status` & badges stay aligned.
        self.cfg.approval_mode = self.approval.mode();
        self.cfg.computer_mode = self.approval.computer_mode();
        match turn_res {
            Ok(outcome) => {
                if let Some(u) = outcome.last_usage {
                    self.last_usage = Some(u);
                    self.last_usage_msg_len = outcome
                        .usage_anchor
                        .map_or(self.messages.len(), |(_, at_len)| at_len);
                }
                self.session_usage.add_assign(&outcome.turn_usage);
                self.last_timing = Some(outcome.timing);
                if outcome.aborted {
                    sink.on_notice(" ● Turn aborted.\n");
                }
                if outcome.touched_files > 0 {
                    let n = outcome.touched_files;
                    sink.on_notice(&format!(
                        " ● {} file{} snapshotted (/undo)\n",
                        n,
                        if n == 1 { "" } else { "s" }
                    ));
                }
                let pct = if self.cfg.context_window > 0 {
                    let est = match self.last_usage_anchor() {
                        Some((real, at_len)) => {
                            real as usize
                                + estimate_tokens(
                                    &self.messages[at_len.min(self.messages.len())..],
                                )
                        }
                        None => estimate_tokens(&self.messages),
                    };
                    (est as u64 * 100 / self.cfg.context_window.max(1) as u64) as u32
                } else {
                    0
                };
                if pct >= 85 {
                    sink.on_notice(&format!(
                        " ⚠ context {}% full — /compact recommended\n",
                        pct
                    ));
                }
            }
            Err(err) => {
                sink.on_notice(&format!(" ✗ {}\n", err));
            }
        }
        LineAction::RanTurn
    }

    async fn dispatch_slash(
        &mut self,
        cmd: SlashCmd<'_>,
        platform: &dyn PlatformHooks,
        sink: &mut dyn UiSink,
        cancel: Option<&mut watch::Receiver<bool>>,
    ) -> LineAction {
        match cmd {
            SlashCmd::Exit => LineAction::Exit,
            SlashCmd::Help => {
                sink.on_notice(&self.format_help_card());
                LineAction::Handled
            }
            SlashCmd::Status => {
                sink.on_notice(&self.format_status_card());
                LineAction::Handled
            }
            SlashCmd::Doctor => {
                let report = crate::doctor::run_doctor(
                    crate::doctor::DoctorInput {
                        cfg: &self.cfg,
                        cwd: &self.cwd,
                        exe_dir: self.exe_dir.as_deref(),
                        home_dir: self.home_dir.as_deref(),
                        platform,
                        session: Some(crate::doctor::SessionSnapshot {
                            messages: &self.messages,
                            last_usage: self.last_usage.as_ref(),
                            loaded_guides: &self.loaded_guides,
                            undo_depth: self.undo_stack.depth(),
                            running_jobs: self.jobs.running_count(),
                        }),
                        probe_gateway: true,
                    },
                    cancel,
                )
                .await;
                sink.on_notice(&report.format_card());
                LineAction::Handled
            }
            SlashCmd::Diff => {
                sink.on_notice(&self.undo_stack.format_last_diff(&self.cwd));
                LineAction::Handled
            }
            SlashCmd::Compact => self.cmd_compact(platform, sink, cancel).await,
            SlashCmd::Clear => {
                let sys = build_system_prompt(
                    &self.cwd,
                    &self.cfg,
                    platform.is_windows(),
                    self.home_dir.as_deref(),
                );
                self.loaded_guides = sys.loaded_guides;
                self.messages = vec![Message::system(sys.prompt)];
                self.session_meta = SessionMeta {
                    id: create_session_id(),
                    created_at: now_millis(),
                    cwd: self.cwd.to_string_lossy().to_string(),
                    model: self.cfg.model.clone(),
                };
                self.last_usage = None;
                self.last_usage_msg_len = 0;
                self.tool_meta.clear();
                self.session_usage = Usage::default();
                self.last_timing = None;
                self.shell_cwd = self.cwd.clone();
                self.undo_stack = UndoStack::new(20);
                self.read_stamps.clear();
                self.approval.reset_session_grants();
                sink.on_notice(" ● Started a new conversation\n");
                LineAction::Handled
            }
            SlashCmd::Jobs(rest) => {
                self.cmd_jobs(rest, platform, sink);
                LineAction::Handled
            }
            SlashCmd::Undo => {
                let r = self.undo_stack.undo_last();
                if r.ok {
                    sink.on_notice(&format!(
                        " ● Rolled back {} file(s): {}\n",
                        r.count,
                        r.files.join(", ")
                    ));
                } else {
                    sink.on_notice(" Nothing to undo.\n");
                }
                LineAction::Handled
            }
            SlashCmd::Copy => {
                let last = self.messages.iter().rev().find_map(|m| match m {
                    Message::Assistant { content, .. } if !content.trim().is_empty() => {
                        Some(content.as_str())
                    }
                    _ => None,
                });
                match last {
                    None => sink.on_notice(" Nothing to copy yet.\n"),
                    Some(text) => {
                        if platform.copy_to_clipboard(text) {
                            sink.on_notice(&format!(
                                " ● Copied last reply to clipboard ({} chars)\n",
                                text.chars().count()
                            ));
                        } else {
                            sink.on_notice(" ● Clipboard copy failed\n");
                        }
                    }
                }
                LineAction::Handled
            }
            SlashCmd::Mouse => {
                self.cfg.mouse_scroll = !self.cfg.mouse_scroll;
                let mut patch = Map::new();
                patch.insert("mouseScroll".into(), Value::Bool(self.cfg.mouse_scroll));
                let _ = save_user_config(&mut self.cfg, &patch, self.home_dir.as_deref());
                if self.cfg.mouse_scroll {
                    sink.on_notice(" ● Wheel scroll ON (drag directly to select & auto-copy)\n");
                } else {
                    sink.on_notice(" ● Wheel scroll OFF (drag to select; PgUp/PgDn to scroll)\n");
                }
                LineAction::Handled
            }
            SlashCmd::Shell(cmd_str) => {
                if cmd_str.is_empty() {
                    sink.on_notice(
                        " 用法：!<命令> 直接在本机 shell 执行，不经过模型（例：!git status）\n",
                    );
                    return LineAction::Handled;
                }
                sink.on_notice(&format!(" $ {}", cmd_str));
                let res = run_shell(
                    cmd_str,
                    &self.cwd,
                    self.cfg.shell_timeout_ms,
                    self.cfg.shell_output_chars,
                    cancel,
                    platform,
                )
                .await;
                sink.on_notice(&format!("{}\n", res.text));
                let clipped: String = res.text.chars().take(4000).collect();
                self.messages.push(Message::user(format!(
                    "[用户刚在终端手动执行了 shell 命令，结果如下，供你参考]\n$ {}\n{}",
                    cmd_str, clipped
                )));
                LineAction::RanTurn
            }
            SlashCmd::Skill(arg) => {
                self.cmd_skill(arg, sink);
                LineAction::Handled
            }
            SlashCmd::Key(val) => {
                self.cmd_key(val, sink);
                LineAction::Handled
            }
            SlashCmd::Url(val) => {
                self.cmd_url(val, sink);
                LineAction::Handled
            }
            SlashCmd::Cd(arg) => {
                if arg.is_empty() {
                    self.interactive_switch_workspace(platform, sink);
                } else if arg.trim() == "-" {
                    let st = load_state(self.home_dir.as_deref());
                    match st.prev_cwd.map(std::path::PathBuf::from) {
                        Some(prev) if prev.is_dir() => {
                            self.apply_workspace_switch(prev, platform, sink);
                        }
                        Some(prev) => {
                            sink.on_notice(&format!(
                                " ● 上一个目录已不存在：{}\n",
                                prev.display()
                            ));
                        }
                        None => {
                            sink.on_notice(" ● 还没有可切回的上一个目录\n");
                        }
                    }
                } else if let Some((dir, from_file)) =
                    crate::state::resolve_cd_path(arg, &self.cwd, self.home_dir.as_deref())
                {
                    if from_file {
                        sink.on_notice(" ● 检测到文件路径，已自动切换到其所在目录\n");
                    }
                    self.apply_workspace_switch(dir, platform, sink);
                } else {
                    sink.on_notice(&format!(" ● 目录不存在：{}\n", arg.trim()));
                }
                LineAction::Handled
            }
            SlashCmd::Model(arg) => {
                self.cmd_model(arg, platform, sink).await;
                LineAction::Handled
            }
            SlashCmd::Effort(arg) => {
                self.cmd_effort(arg, sink);
                LineAction::Handled
            }
            SlashCmd::Mode(arg) => {
                self.cmd_mode(arg, platform, sink);
                LineAction::Handled
            }
            SlashCmd::Computer(arg) => {
                self.cmd_computer(arg, platform, sink);
                LineAction::Handled
            }
            SlashCmd::Resume(arg) => {
                self.cmd_resume(arg, platform, sink);
                LineAction::Handled
            }
            SlashCmd::Unknown(cmd) => {
                sink.on_notice(&format!(
                    " ● 未知命令：{}（输入 /help 查看全部命令）\n",
                    cmd
                ));
                LineAction::Handled
            }
        }
    }

    async fn cmd_compact(
        &mut self,
        platform: &dyn PlatformHooks,
        sink: &mut dyn UiSink,
        cancel: Option<&mut watch::Receiver<bool>>,
    ) -> LineAction {
        if self.messages.len() <= 3 {
            sink.on_notice(" Context is still light; no need to compact.\n");
            return LineAction::Handled;
        }
        sink.on_notice(" ● Compacting conversation context\n");
        let gw_cfg = mcx_gw::GatewayRequestConfig {
            base_url: self.cfg.base_url.clone(),
            api_key: self.cfg.api_key.clone(),
            model: self.cfg.model.clone(),
            api_mode: self.cfg.api_mode.clone(),
            reasoning_effort: self.cfg.reasoning_effort.clone(),
            stream: self.cfg.stream,
            idle_timeout_ms: self.cfg.idle_timeout_ms,
            session_id: self.session_meta.id.clone(),
        };
        let mut req = self.messages.clone();
        req.push(Message::user(
            "请用简洁结构化要点总结当前会话（500字以内），必须保留：1) 已完成事项；2) 修改或新建过的具体文件路径；3) 当前未完成目标与下一步；4) 关键约定或踩过的坑。",
        ));
        match mcx_gw::call_gateway(&gw_cfg, &req, None, |_| {}, cancel, 3).await {
            Ok(reply) => {
                let summary = reply.content.trim().to_string();
                if summary.is_empty() {
                    sink.on_notice(
                        " ● Compaction returned empty summary; kept original context.\n",
                    );
                } else {
                    let sys = build_system_prompt(
                        &self.cwd,
                        &self.cfg,
                        platform.is_windows(),
                        self.home_dir.as_deref(),
                    );
                    self.messages = vec![
                        Message::system(sys.prompt),
                        Message::user(format!("[前情提要]\n{}", summary)),
                    ];
                    if let Some(u) = &reply.usage {
                        self.session_usage.add_assign(u);
                    }
                    self.last_usage = None;
                    self.last_usage_msg_len = 0;
                    self.tool_meta.clear();
                    save_session(
                        &self.session_meta,
                        &self.messages,
                        &sessions_dir(self.home_dir.as_deref()),
                    );
                    sink.on_notice(" ● Context compacted\n");
                }
            }
            Err(e) => {
                sink.on_notice(&format!(" ● Compaction failed: {}\n", e.message));
            }
        }
        LineAction::RanTurn
    }

    fn cmd_jobs(&self, rest: &str, platform: &dyn PlatformHooks, sink: &mut dyn UiSink) {
        if rest.is_empty() || rest == "list" {
            sink.on_notice(&format!(" {}\n", self.jobs.list().replace('\n', "\n ")));
        } else if let Some(id) = rest.strip_prefix("logs") {
            match self.jobs.logs(id.trim(), 12_000) {
                Ok(t) => sink.on_notice(&format!("{}\n", t)),
                Err(e) => sink.on_notice(&format!(" ● {}\n", e)),
            }
        } else if let Some(id) = rest.strip_prefix("stop") {
            let target = id.trim();
            let target = if target.is_empty() { "all" } else { target };
            match self.jobs.stop(target, platform) {
                Ok(t) => sink.on_notice(&format!(" ● {}\n", t)),
                Err(e) => sink.on_notice(&format!(" ● {}\n", e)),
            }
        } else if let Some(cmd) = rest.strip_prefix("run ") {
            match self.jobs.spawn(cmd.trim(), &self.cwd, platform) {
                Ok(t) => sink.on_notice(&format!(" ● {}\n", t)),
                Err(e) => sink.on_notice(&format!(" ● {}\n", e)),
            }
        } else {
            sink.on_notice(
                " 用法：/jobs | /jobs run <命令> | /jobs logs [job-1] | /jobs stop <job-1|all>\n",
            );
        }
    }

    fn cmd_skill(&mut self, arg: &str, sink: &mut dyn UiSink) {
        let skills = load_skills(&self.cwd, self.home_dir.as_deref());
        if arg.is_empty() {
            if skills.is_empty() {
                let dirs = skill_roots(&self.cwd, self.home_dir.as_deref())
                    .into_iter()
                    .map(|d| format!("   {}", d.display()))
                    .collect::<Vec<_>>()
                    .join("\n");
                sink.on_notice(&format!(
                    " 还没有技能。把 .md 文件放进以下任一目录就行：\n{}\n",
                    dirs
                ));
            } else {
                let mut out = format!(" ● {} 个技能\n", skills.len());
                for s in skills {
                    out.push_str(&format!("   {:<20} {}\n", s.name, s.description));
                }
                out.push_str(" 加载：/skill <名字>\n");
                sink.on_notice(&out);
            }
            return;
        }
        match load_skill_body(arg, &self.cwd, self.home_dir.as_deref()) {
            None => sink.on_notice(&format!(" ● 没有叫 {} 的技能 (/skill 看列表)\n", arg)),
            Some(doc) => {
                let body: String = doc.body.chars().take(20_000).collect();
                self.messages.push(Message::user(format!(
                    "[已加载技能：{}]\n\n{}",
                    doc.info.name, body
                )));
                sink.on_notice(&format!(
                    " ● Loaded skill {} ({} chars)\n",
                    doc.info.name,
                    doc.body.chars().count()
                ));
            }
        }
    }

    fn cmd_key(&mut self, val: &str, sink: &mut dyn UiSink) {
        if val.is_empty() {
            let masked = mask_api_key(&self.cfg.api_key);
            let cfg_file = self
                .cfg
                .config_path
                .clone()
                .unwrap_or_else(|| global_config_path(self.home_dir.as_deref()));
            sink.on_notice(&format!(
                " ● API key: {} (baseUrl: {})\n   Config:  {}\n   Update:  /key sk-xxxx · /url https://api.openai.com/v1\n",
                masked,
                self.cfg.base_url,
                cfg_file.display()
            ));
            return;
        }
        let cleaned = val.trim();
        self.cfg.api_key = cleaned.to_string();
        self.cfg.has_explicit_key = !cleaned.is_empty();
        let mut patch = Map::new();
        patch.insert("apiKey".into(), Value::String(cleaned.to_string()));
        match save_global_config(&patch, self.home_dir.as_deref()) {
            Ok(p) => sink.on_notice(&format!(" ● API key updated → {}\n", p.display())),
            Err(e) => sink.on_notice(&format!(" ● 保存 API key 失败：{}\n", e)),
        }
    }

    fn cmd_url(&mut self, val: &str, sink: &mut dyn UiSink) {
        if val.is_empty() {
            let cfg_file = self
                .cfg
                .config_path
                .clone()
                .unwrap_or_else(|| global_config_path(self.home_dir.as_deref()));
            sink.on_notice(&format!(
                " ● Base URL: {} [{}]\n   Config:   {}\n   Update:   /url https://api.deepseek.com/v1\n",
                self.cfg.base_url,
                self.cfg.api_mode,
                cfg_file.display()
            ));
            return;
        }
        let normalized = normalize_base_url(val);
        if normalized.is_empty() {
            sink.on_notice(" ● Base URL 不能为空\n");
            return;
        }
        self.cfg.base_url = normalized.clone();
        let mut patch = Map::new();
        patch.insert("baseUrl".into(), Value::String(normalized.clone()));
        match save_global_config(&patch, self.home_dir.as_deref()) {
            Ok(p) => sink.on_notice(&format!(
                " ● Base URL updated → {} (saved → {})\n",
                normalized,
                p.display()
            )),
            Err(e) => sink.on_notice(&format!(" ● 保存 Base URL 失败：{}\n", e)),
        }
    }

    async fn cmd_model(&mut self, arg: &str, platform: &dyn PlatformHooks, sink: &mut dyn UiSink) {
        if arg.is_empty() {
            sink.on_notice(" ● Fetching models from gateway…\n");
            let gw = mcx_gw::models::fetch_models(
                &self.cfg.base_url,
                &self.cfg.api_key,
                Duration::from_secs(10),
            )
            .await;
            let st = load_state(self.home_dir.as_deref());
            let mut seen = HashSet::new();
            let mut items: Vec<(String, String)> = Vec::new();
            let mut push = |id: String, desc: String| {
                if id.is_empty() || !seen.insert(id.clone()) {
                    return;
                }
                items.push((id, desc));
            };
            push(self.cfg.model.clone(), "● active".to_string());
            for m in &st.recent_models {
                push(m.clone(), "recent".to_string());
            }
            if let Ok(list) = &gw {
                for m in list {
                    let fam = detect_model_family(&m.id);
                    let desc = if m.context > 0 {
                        format!("{} · {}k", fam, m.context / 1000)
                    } else {
                        fam.to_string()
                    };
                    push(m.id.clone(), desc);
                }
            }
            if items.is_empty() {
                sink.on_notice(" ● 接口没返回模型列表，且没有历史记录（可直接输入 /model <模型名>，或检查 /url 与 /key）\n");
                return;
            }
            let list_note = match &gw {
                Ok(list) => format!("Switch Model · {} from gateway", list.len()),
                Err(_) => "Switch Model · offline / recent list".to_string(),
            };
            let Some(idx) = sink.on_choice(&list_note, &items) else {
                sink.on_notice(" 已取消\n");
                return;
            };
            let Some((picked_id, _)) = items.get(idx) else {
                return;
            };
            let picked_id = picked_id.clone();
            if let Ok(list) = &gw {
                if let Some(hit) = list.iter().find(|m| m.id == picked_id) {
                    if hit.context > 0 && hit.context != self.cfg.context_window {
                        self.cfg.context_window = hit.context;
                        sink.on_notice(&format!(
                            " ● Context window: {}k tokens\n",
                            hit.context / 1000
                        ));
                    }
                }
            }
            self.apply_model_switch(&picked_id, platform, sink);
            return;
        }
        if let Ok(list) = mcx_gw::models::fetch_models(
            &self.cfg.base_url,
            &self.cfg.api_key,
            Duration::from_secs(3),
        )
        .await
        {
            if let Some(hit) = list.iter().find(|m| m.id == arg) {
                if hit.context > 0 && hit.context != self.cfg.context_window {
                    self.cfg.context_window = hit.context;
                    sink.on_notice(&format!(
                        " ● Context window: {}k tokens\n",
                        hit.context / 1000
                    ));
                }
            }
        }
        self.apply_model_switch(arg, platform, sink);
    }

    fn cmd_effort(&mut self, arg: &str, sink: &mut dyn UiSink) {
        if arg.is_empty() {
            let levels = [
                ("off", "", "Disable reasoning (fastest)"),
                ("low", "low", "Light reasoning"),
                ("medium", "medium", "Balanced reasoning (default)"),
                ("high", "high", "Deep reasoning for complex tasks"),
                ("max", "max", "Hardest level (only models that expose it)"),
            ];
            let items: Vec<(String, String)> = levels
                .iter()
                .map(|(lab, val, desc)| {
                    let d = if *val == self.cfg.reasoning_effort.as_str() {
                        format!("{} · ● active", desc)
                    } else {
                        desc.to_string()
                    };
                    (lab.to_string(), d)
                })
                .collect();
            if let Some(idx) = sink.on_choice("Reasoning Effort", &items) {
                if let Some((_, val, _)) = levels.get(idx) {
                    self.cfg.reasoning_effort = (*val).to_string();
                }
            }
        } else {
            let lower = arg.to_ascii_lowercase();
            self.cfg.reasoning_effort = if lower == "off" || lower == "none" {
                String::new()
            } else {
                lower
            };
        }
        sink.on_notice(&format!(
            " ● Reasoning effort: {}\n",
            if self.cfg.reasoning_effort.is_empty() {
                "off"
            } else {
                &self.cfg.reasoning_effort
            }
        ));
    }

    fn cmd_mode(&mut self, arg: &str, platform: &dyn PlatformHooks, sink: &mut dyn UiSink) {
        let parts: Vec<&str> = arg.split_whitespace().collect();
        if parts.is_empty() {
            let cur = self.approval.mode();
            let items = vec![
                (
                    "Ask".to_string(),
                    format!(
                        "写盘与 Shell 需确认{}",
                        if cur == ApprovalMode::Ask {
                            " · ● active"
                        } else {
                            ""
                        }
                    ),
                ),
                (
                    "YOLO".to_string(),
                    format!(
                        "全放行无审批拦截{}",
                        if cur == ApprovalMode::Yolo {
                            " · ● active"
                        } else {
                            ""
                        }
                    ),
                ),
                (
                    "Save current as default".to_string(),
                    format!("将当前 {} 写入全局配置", cur.display_label()),
                ),
            ];
            if let Some(idx) = sink.on_choice("Approval Mode (Shift+Tab 秒切)", &items) {
                match idx {
                    0 => self.cmd_mode("ask", platform, sink),
                    1 => self.cmd_mode("yolo", platform, sink),
                    2 => self.cmd_mode("save", platform, sink),
                    _ => {}
                }
            } else {
                sink.on_notice(&format!(
                    " ● Approval mode: {} (usage: /mode ask | /mode yolo | /mode save | /yolo | /ask)\n",
                    cur.display_label()
                ));
            }
            return;
        }
        let mut persist = true;
        let mut target_mode: Option<ApprovalMode> = None;
        for token in parts {
            if token.eq_ignore_ascii_case("save") || token.eq_ignore_ascii_case("--save") {
                persist = true;
            } else if token.eq_ignore_ascii_case("once") || token.eq_ignore_ascii_case("--once") {
                persist = false;
            } else if let Some(m) = ApprovalMode::parse(token) {
                target_mode = Some(m);
            } else {
                sink.on_notice(&format!(
                    " ● 未知审批模式：{}（可用：/mode ask | /mode yolo | /mode save）\n",
                    token
                ));
                return;
            }
        }
        if let Some(m) = target_mode {
            self.set_approval_mode_preserving_cache(m, platform.is_windows());
        }
        if persist && self.home_dir.is_some() {
            let mut patch = Map::new();
            patch.insert(
                "approvalMode".into(),
                Value::String(self.cfg.approval_mode.as_str().to_string()),
            );
            match save_global_config(&patch, self.home_dir.as_deref()) {
                Ok(p) => sink.on_notice(&format!(
                    " ● Approval mode: {} (saved → {})\n",
                    self.approval.mode().display_label(),
                    p.display()
                )),
                Err(e) => sink.on_notice(&format!(" ● 保存审批模式失败：{}\n", e)),
            }
        } else {
            sink.on_notice(&format!(
                " ● Approval mode: {} (session only; run `/mode save` to persist)\n",
                self.approval.mode().display_label()
            ));
        }
    }

    fn cmd_computer(&mut self, arg: &str, platform: &dyn PlatformHooks, sink: &mut dyn UiSink) {
        use crate::config::ComputerMode;

        let parts: Vec<&str> = arg.split_whitespace().collect();
        if parts.is_empty() {
            let cur = self.approval.computer_mode();
            let items = vec![
                (
                    "Off".to_string(),
                    format!(
                        "关闭桌面控制（不注入 computer 工具）{}",
                        if cur == ComputerMode::Off {
                            " · ● active"
                        } else {
                            ""
                        }
                    ),
                ),
                (
                    "Ask".to_string(),
                    format!(
                        "桌面操作需确认（默认；截屏/窗口列表免确认；急停 Ctrl+Shift+X）{}",
                        if cur == ComputerMode::Ask {
                            " · ● active"
                        } else {
                            ""
                        }
                    ),
                ),
                (
                    "YOLO".to_string(),
                    format!(
                        "桌面操作自动放行（Win/Alt+F4/Ctrl+W 等高危键仍弹窗）{}",
                        if cur == ComputerMode::Yolo {
                            " · ● active"
                        } else {
                            ""
                        }
                    ),
                ),
                (
                    "Save current as default".to_string(),
                    format!("将当前 {} 写入全局配置", cur.display_label()),
                ),
            ];
            if let Some(idx) = sink.on_choice("Computer Use Mode (/computer off|ask|yolo)", &items)
            {
                match idx {
                    0 => self.cmd_computer("off", platform, sink),
                    1 => self.cmd_computer("ask", platform, sink),
                    2 => self.cmd_computer("yolo", platform, sink),
                    3 => self.cmd_computer("save", platform, sink),
                    _ => {}
                }
            } else {
                sink.on_notice(&format!(
                    " ● Computer Use: {} (usage: /computer off | /computer ask | /computer yolo | /computer save)\n",
                    cur.display_label()
                ));
            }
            return;
        }
        let mut persist = true;
        let mut target_mode: Option<ComputerMode> = None;
        for token in parts {
            if token.eq_ignore_ascii_case("save") || token.eq_ignore_ascii_case("--save") {
                persist = true;
            } else if token.eq_ignore_ascii_case("once") || token.eq_ignore_ascii_case("--once") {
                persist = false;
            } else if let Some(m) = ComputerMode::parse(token) {
                target_mode = Some(m);
            } else {
                sink.on_notice(&format!(
                    " ● 未知 Computer Use 模式：{}（可用：/computer off | /computer ask | /computer yolo | /computer save）\n",
                    token
                ));
                return;
            }
        }
        if let Some(m) = target_mode {
            self.cfg.computer_mode = m;
            self.approval.set_computer_mode(m);
            if m != ComputerMode::Off {
                platform.ensure_global_cancel_hotkey();
            }
            self.refresh_system_prompt(platform.is_windows());
        }
        if persist && self.home_dir.is_some() {
            let mut patch = Map::new();
            patch.insert(
                "computerMode".into(),
                Value::String(self.cfg.computer_mode.as_str().to_string()),
            );
            match save_global_config(&patch, self.home_dir.as_deref()) {
                Ok(p) => sink.on_notice(&format!(
                    " ● Computer Use: {} (saved → {})\n",
                    self.approval.computer_mode().display_label(),
                    p.display()
                )),
                Err(e) => sink.on_notice(&format!(" ● 保存 Computer Use 模式失败：{}\n", e)),
            }
        } else {
            sink.on_notice(&format!(
                " ● Computer Use: {} (session only; 急停: Ctrl+X / 全局 Ctrl+Shift+X)\n",
                self.approval.computer_mode().display_label()
            ));
        }
    }

    fn cmd_resume(&mut self, arg: &str, platform: &dyn PlatformHooks, sink: &mut dyn UiSink) {
        let dir = sessions_dir(self.home_dir.as_deref());
        let picked = if arg.is_empty() {
            let all = list_saved_sessions(&dir);
            if all.is_empty() {
                sink.on_notice(" ● No saved sessions yet.\n");
                return;
            }
            let items: Vec<(String, String)> = all
                .iter()
                .take(30)
                .map(|s| {
                    let title = if s.title.is_empty() {
                        s.id.clone()
                    } else {
                        clean_session_title(&s.title)
                    };
                    let folder = std::path::Path::new(&s.cwd)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&s.cwd);
                    let age = if s.id == self.session_meta.id {
                        "● current".to_string()
                    } else {
                        format_relative_time(s.updated_at.max(s.created_at))
                    };
                    (
                        title,
                        format!("{} · {} · {}t · {}", folder, s.model, s.turn_count, age),
                    )
                })
                .collect();
            match sink.on_choice(&format!("Resume Session · {} saved", all.len()), &items) {
                Some(idx) => all.into_iter().nth(idx),
                None => {
                    sink.on_notice(" 已取消\n");
                    return;
                }
            }
        } else {
            match find_session_by_id_or_latest(arg, &self.cwd, &dir) {
                Some(rec) => Some(rec),
                None => {
                    sink.on_notice(&format!(" ● Session not found: {}\n", arg));
                    return;
                }
            }
        };
        if let Some(rec) = picked {
            let title = clean_session_title(&rec.title);
            let turns = rec.turn_count;
            self.adopt_session(rec, false, platform.is_windows());
            let pairs = self.replayable();
            if !pairs.is_empty() {
                sink.on_replay(&pairs);
            }
            sink.on_notice(&format!(
                " ● Resumed: {} ({} turns · {})\n",
                title,
                turns,
                self.cwd.display()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{load_config, CliOverrides};
    use crate::tools::DefaultPosixPlatform;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct VecSink {
        text: String,
        notices: Vec<String>,
        tools: Vec<(String, bool)>,
        plans: usize,
        steers: Vec<String>,
    }

    impl VecSink {
        fn new() -> Self {
            Self {
                text: String::new(),
                notices: Vec::new(),
                tools: Vec::new(),
                plans: 0,
                steers: Vec::new(),
            }
        }
    }

    impl UiSink for VecSink {
        fn on_text_delta(&mut self, text: &str) {
            self.text.push_str(text);
        }
        fn on_text_done(&mut self) {}
        fn on_tool_start(&mut self, _label: &str) {}
        fn on_tool_result(&mut self, label: &str, ok: bool, _summary: &str) {
            self.tools.push((label.to_string(), ok));
        }
        fn on_plan(&mut self, _explanation: Option<&str>, _plan: &[crate::tools::PlanStep]) {
            self.plans += 1;
        }
        fn on_steer_injected(&mut self, text: &str) {
            self.steers.push(text.to_string());
        }
        fn on_notice(&mut self, text: &str) {
            self.notices.push(text.to_string());
        }
    }

    #[test]
    fn clean_session_title_strips_markdown_and_tags() {
        assert_eq!(
            clean_session_title("### **修复** `mcx-rust` -- 问题"),
            "修复 mcx-rust 问题"
        );
        assert_eq!(
            clean_session_title("[前情提要]\n---\n# 新会话标题"),
            "新会话标题"
        );
        assert_eq!(clean_session_title("普通中文问题"), "普通中文问题");
    }

    #[test]
    fn needs_cancel_guard_distinguishes_interactive_commands() {
        assert!(!AppState::needs_cancel_guard("/model"));
        assert!(!AppState::needs_cancel_guard("/resume"));
        assert!(!AppState::needs_cancel_guard("/cd"));
        assert!(!AppState::needs_cancel_guard("/effort"));
        assert!(!AppState::needs_cancel_guard("/status"));
        assert!(!AppState::needs_cancel_guard("/diff"));
        assert!(AppState::needs_cancel_guard("/compact"));
        assert!(AppState::needs_cancel_guard("!git status"));
        assert!(AppState::needs_cancel_guard("帮我重构一下"));
    }

    #[tokio::test]
    async fn end_to_end_agent_turn_edits_file_saves_session_and_undoes() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ws = std::env::temp_dir().join(format!("mcx-p4-e2e-{}", nanos));
        let home = std::env::temp_dir().join(format!("mcx-p4-home-{}", nanos));
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(ws.join("hello.txt"), "version = 1\n").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step = Arc::new(AtomicUsize::new(0));
        let s2 = step.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = s2.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let _ = sock.read(&mut buf).await;
                    let resp = if n == 0 {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                         data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc_1\",\"function\":{\"name\":\"edit_file\",\"arguments\":\"{\\\"path\\\":\\\"hello.txt\\\",\\\"old_text\\\":\\\"version = 1\\\",\\\"new_text\\\":\\\"version = 2\\\"}\"}}]}}]}\n\n\
                         data: [DONE]\n\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                         data: {\"choices\":[{\"delta\":{\"content\":\"已把 version 改成了 2\"}}]}\n\n\
                         data: [DONE]\n\n"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let cli = CliOverrides {
            base_url: Some(format!("http://{}/v1", addr)),
            api_key: Some("sk-e2e".into()),
            model: Some("deepseek-chat".into()),
            yolo: true,
            ..Default::default()
        };
        let cfg = load_config(&cli, &ws, None, Some(&home));
        let plat = DefaultPosixPlatform;
        let mut app = AppState::new(cfg, ws.clone(), None, Some(home.clone()), false);
        let mut sink = VecSink::new();

        let act = app
            .handle_input_line("把 hello.txt 升级到 2", &plat, &mut sink, None)
            .await;
        assert_eq!(act, LineAction::RanTurn);
        assert_eq!(sink.text, "已把 version 改成了 2");
        assert_eq!(sink.tools.len(), 1);
        assert!(sink.tools[0].1);
        assert_eq!(
            fs::read_to_string(ws.join("hello.txt")).unwrap(),
            "version = 2\n"
        );

        let saved = list_saved_sessions(&sessions_dir(Some(&home)));
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].turn_count, 1);

        let uact = app.handle_input_line("/undo", &plat, &mut sink, None).await;
        assert_eq!(uact, LineAction::Handled);
        assert_eq!(
            fs::read_to_string(ws.join("hello.txt")).unwrap(),
            "version = 1\n"
        );

        let _ = fs::remove_dir_all(ws);
        let _ = fs::remove_dir_all(home);
    }

    #[tokio::test]
    async fn parallel_read_tools_and_steer_queue_work_end_to_end() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ws = std::env::temp_dir().join(format!("mcx-par-{}", nanos));
        let home = std::env::temp_dir().join(format!("mcx-par-home-{}", nanos));
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(ws.join("a.txt"), "alpha\n").unwrap();
        fs::write(ws.join("b.txt"), "beta\n").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let step = Arc::new(AtomicUsize::new(0));
        let s2 = step.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = s2.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let _ = sock.read(&mut buf).await;
                    let resp = match n {
                        0 => "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                             data: {\"choices\":[{\"delta\":{\"tool_calls\":[\
                               {\"index\":0,\"id\":\"p1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}},\
                               {\"index\":1,\"id\":\"p2\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"b.txt\\\"}\"}}\
                             ]}}]}\n\n\
                             data: [DONE]\n\n",
                        1 => "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                             data: {\"choices\":[{\"delta\":{\"content\":\"读完两份文件\"}}]}\n\n\
                             data: [DONE]\n\n",
                        _ => "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                             data: {\"choices\":[{\"delta\":{\"content\":\"收到插话\"}}]}\n\n\
                             data: [DONE]\n\n",
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let cli = CliOverrides {
            base_url: Some(format!("http://{}/v1", addr)),
            api_key: Some("sk-par".into()),
            model: Some("deepseek-chat".into()),
            ..Default::default()
        };
        let cfg = load_config(&cli, &ws, None, Some(&home));
        let plat = DefaultPosixPlatform;
        let mut app = AppState::new(cfg, ws.clone(), None, Some(home.clone()), false);
        let mut sink = VecSink::new();
        let steer = Arc::new(Mutex::new(VecDeque::from(vec![
            "顺便检查下格式".to_string()
        ])));

        app.handle_input_line_with_steer("读 a 和 b", &plat, &mut sink, None, Some(steer))
            .await;

        assert_eq!(sink.tools.len(), 2);
        assert!(sink.tools[0].0.contains("[parallel]"));
        assert!(sink.tools[1].0.contains("[parallel]"));
        assert_eq!(sink.steers, vec!["顺便检查下格式"]);
        assert!(sink.text.contains("读完两份文件"));

        let _ = fs::remove_dir_all(ws);
        let _ = fs::remove_dir_all(home);
    }

    #[tokio::test]
    async fn clear_resets_undo_stack_and_key_writes_only_global_config() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ws = std::env::temp_dir().join(format!("mcx-2c-ws-{}", nanos));
        let home = std::env::temp_dir().join(format!("mcx-2c-home-{}", nanos));
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&home).unwrap();
        let repo_cfg = ws.join("minicodex.json");
        fs::write(&repo_cfg, r#"{"model":"repo-model"}"#).unwrap();
        let sample = ws.join("x.txt");
        fs::write(&sample, "old").unwrap();

        let cfg = load_config(&CliOverrides::default(), &ws, None, Some(&home));
        let plat = DefaultPosixPlatform;
        let mut app = AppState::new(cfg, ws.clone(), None, Some(home.clone()), false);
        let mut sink = VecSink::new();

        // Toggling approval mode mid-conversation MUST freeze messages[0] (KV-cache safe).
        let sys_before = app.messages[0].text();
        app.messages.push(Message::user("hello"));
        assert_eq!(app.toggle_approval_mode(&plat), ApprovalMode::Yolo);
        assert_eq!(
            app.messages[0].text(),
            sys_before,
            "system prompt must stay frozen mid-session on mode toggle"
        );
        assert!(app.messages.last().unwrap().text().contains("[系统切换提示]"));

        // Push a snapshot into undo_stack, then /clear must empty it
        app.undo_stack.begin_turn();
        app.undo_stack.snapshot(&sample);
        fs::write(&sample, "new").unwrap();
        let _ = app.undo_stack.commit_turn();
        assert_eq!(app.undo_stack.depth(), 1);

        app.handle_input_line("/clear", &plat, &mut sink, None)
            .await;
        assert_eq!(app.undo_stack.depth(), 0, "/clear must clear undo_stack");

        // /key must write to global home config, NEVER into repo-local <cwd>/minicodex.json
        app.handle_input_line("/key sk-secret-global", &plat, &mut sink, None)
            .await;
        let repo_raw = fs::read_to_string(&repo_cfg).unwrap();
        assert!(
            !repo_raw.contains("sk-secret-global"),
            "/key must never write API key into repo-local minicodex.json"
        );
        let global_cfg = home.join(".mcx").join("mcx.json");
        let global_raw = fs::read_to_string(&global_cfg).expect("global config must exist");
        assert!(global_raw.contains("sk-secret-global"));

        // /yolo, /mode ask & Shift+Tab toggle persist approvalMode cleanly to global config
        app.handle_input_line("/yolo", &plat, &mut sink, None).await;
        assert_eq!(app.approval.mode(), ApprovalMode::Yolo);
        let global_after_yolo = fs::read_to_string(&global_cfg).unwrap();
        assert!(
            global_after_yolo.contains(r#""approvalMode": "yolo""#),
            "/yolo must auto-persist approvalMode to global config: {}",
            global_after_yolo
        );

        app.handle_input_line("/mode ask", &plat, &mut sink, None)
            .await;
        assert_eq!(app.approval.mode(), ApprovalMode::Ask);
        let global_after_ask = fs::read_to_string(&global_cfg).unwrap();
        assert!(global_after_ask.contains(r#""approvalMode": "ask""#));

        assert_eq!(app.toggle_approval_mode(&plat), ApprovalMode::Yolo);
        let global_after_toggle = fs::read_to_string(&global_cfg).unwrap();
        assert!(global_after_toggle.contains(r#""approvalMode": "yolo""#));

        let _ = fs::remove_dir_all(ws);
        let _ = fs::remove_dir_all(home);
    }
}
