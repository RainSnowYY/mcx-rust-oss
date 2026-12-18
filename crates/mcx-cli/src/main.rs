//! CLI entry point for MCX RUST: config, first-run wizard, `--pick`, gateway context probe,
//! alt-screen TUI with live streaming, mid-turn steering, pickers, and non-TTY pipe mode.
//!
//! Hard constraint C4: ZERO `#[cfg(windows)]` here — all platform code lives in `mcx-win`.

mod serve;
mod wizard;

use clap::Parser;
use mcx_core::agent::UiSink;
use mcx_core::commands::{AppState, LineAction};
use mcx_core::config::{
    global_config_path, inspect_config_candidates, is_local_default_url, load_config, mask_api_key,
    resolve_home_dir, save_global_cli_overrides, CandidateState, CliOverrides, Config,
};
use mcx_core::session::{clean_session_title, find_session_by_id_or_latest, sessions_dir};
use mcx_core::tools::PlatformHooks;
use mcx_win::HostPlatform;
use std::collections::VecDeque;
use std::env;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, BufReader};
use wizard::{run_first_run_wizard, WizardOutcome};

const CONFIG_HELP: &str = "\
CONFIGURATION (standalone, no local gateway required):
  1) One-command non-interactive setup + verify (recommended for scripts/agents):
       mcx --save-config --base-url https://api.deepseek.com/v1 --api-key sk-... --model deepseek-chat --test-config
     Inspect active config:   mcx --show-config
     Test connection & key:   mcx --test-config
     Interactive setup UI:    mcx --setup

  2) Config file search order (first valid JSON wins):
       1. <cwd>/mcx.json                      (legacy: minicodex.json)
       2. <exe_dir>/mcx.json                  (portable mode, next to mcx.exe)
       3. ~/.mcx/mcx.json                     (default global target; Windows: %USERPROFILE%\\.mcx\\mcx.json)
       4. ~/.minicodex/minicodex.json         (legacy fallback)

  3) Config JSON schema (camelCase preferred; snake_case & UTF-8 BOM also accepted):
       {
         \"baseUrl\": \"https://api.openai.com/v1\",
         \"apiKey\": \"sk-...\",
         \"model\": \"gpt-4.1\",
         \"apiMode\": \"chat\"
       }
     Protocol: apiMode=\"chat\" uses POST {baseUrl}/chat/completions (default, OpenAI-compatible);
               apiMode=\"responses\" uses POST {baseUrl}/responses.

  4) Common OpenAI-compatible Base URLs (direct provider, no gateway needed):
       OpenAI:       https://api.openai.com/v1                       (e.g. gpt-4.1)
       DeepSeek:     https://api.deepseek.com/v1                     (e.g. deepseek-chat)
       OpenRouter:   https://openrouter.ai/api/v1                    (e.g. anthropic/claude-sonnet-4)
       Gemini:       https://generativelanguage.googleapis.com/v1beta/openai  (e.g. gemini-2.5-pro)
       SiliconFlow:  https://api.siliconflow.cn/v1                   (e.g. deepseek-ai/DeepSeek-V3)
       Zhipu GLM:    https://open.bigmodel.cn/api/paas/v4            (e.g. glm-4.5)
       DashScope:    https://dashscope.aliyuncs.com/compatible-mode/v1 (e.g. qwen-plus)
       Moonshot:     https://api.moonshot.cn/v1                      (e.g. kimi-k2-0711-preview)
       Custom relay: https://<your-relay-host>/v1

  5) Environment variables (override config file):
       MCX_API_KEY (or MINICODEX_API_KEY / OPENAI_API_KEY)
       MCX_BASE_URL (or MINICODEX_BASE_URL / OPENAI_BASE_URL)
       MCX_MODEL, MCX_API_MODE, MCX_EFFORT";

#[derive(Debug, Parser)]
#[command(
    name = "mcx",
    about = "MCX RUST — lightweight standalone coding agent CLI",
    after_help = CONFIG_HELP,
    disable_version_flag = true
)]
struct Cli {
    /// Print version and exit
    #[arg(short = 'v', short_alias = 'V', long = "version")]
    version: bool,

    /// Show resolved config, config file paths, and diagnostics (API key masked)
    #[arg(long = "show-config")]
    show_config: bool,

    /// Save provided CLI flags (--base-url/--api-key/--model/...) to global config and exit
    #[arg(long = "save-config")]
    save_config: bool,

    /// Test connectivity and authentication against GET {baseUrl}/models and exit
    #[arg(long = "test-config")]
    test_config: bool,

    /// Run read-only environment, config, gateway, shell, and ripgrep diagnostics and exit
    #[arg(long = "doctor")]
    doctor: bool,

    /// Force-launch the interactive configuration wizard
    #[arg(long = "setup")]
    setup: bool,

    /// Resume latest or specific session ID
    #[arg(short = 'r', long = "resume", num_args = 0..=1, default_missing_value = "latest")]
    resume: Option<String>,

    /// Override model ID
    #[arg(short = 'm', long = "model")]
    model: Option<String>,

    /// Override gateway base URL
    #[arg(long = "base-url")]
    base_url: Option<String>,

    /// Override API key
    #[arg(long = "api-key")]
    api_key: Option<String>,

    /// Gateway protocol (chat | responses)
    #[arg(long = "api")]
    api_mode: Option<String>,

    /// Reasoning effort (off | low | medium | high | max)
    #[arg(long = "effort")]
    effort: Option<String>,

    /// Max agent steps per turn
    #[arg(long = "max-steps")]
    max_steps: Option<usize>,

    /// Model context window size
    #[arg(long = "context-window")]
    context_window: Option<usize>,

    /// Disable streaming output
    #[arg(long = "no-stream")]
    no_stream: bool,

    /// Bypass all approval prompts (YOLO mode)
    #[arg(long = "yolo")]
    yolo: bool,

    /// Approval mode (ask | yolo)
    #[arg(long = "approval", value_name = "MODE")]
    approval: Option<String>,

    /// Computer Use mode (off | ask | yolo)
    #[arg(long = "computer", value_name = "MODE")]
    computer: Option<String>,

    /// Working directory
    #[arg(short = 'C', long = "cwd")]
    cwd: Option<PathBuf>,

    /// Open folder picker dialog on startup
    #[arg(long = "pick")]
    pick: bool,

    /// Run headless HTTP+SSE remote control server for MCX Mobile
    #[arg(long = "serve")]
    serve: bool,

    /// Bind address for --serve (default: 0.0.0.0:3426)
    #[arg(long = "bind", default_value = "0.0.0.0:3426")]
    bind: String,

    /// Bearer token for --serve (auto-generated 32-char hex if omitted)
    #[arg(long = "token")]
    token: Option<String>,

    /// Prompt text or target workspace directory
    #[arg(trailing_var_arg = true)]
    rest: Vec<String>,
}

struct PlainSink;

impl UiSink for PlainSink {
    fn on_text_delta(&mut self, text: &str) {
        print!("{}", text);
        let _ = io::stdout().flush();
    }

    fn on_text_done(&mut self) {
        println!();
    }

    fn on_tool_start(&mut self, label: &str) {
        println!(" ● Running {}", label);
    }

    fn on_tool_result(&mut self, label: &str, ok: bool, summary: &str) {
        let mark = if ok { "✓" } else { "✗" };
        println!(" {} {} — {}", mark, label, summary);
    }

    fn on_notice(&mut self, text: &str) {
        print!("{}", text);
        if !text.ends_with('\n') {
            println!();
        }
        let _ = io::stdout().flush();
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    mcx_win::init_console();
    mcx_win::init_computer_runtime();
    let cli = Cli::parse();

    if cli.version {
        println!("{}", mcx_core::VERSION_STRING);
        return ExitCode::SUCCESS;
    }

    let platform = HostPlatform;

    let exe_dir = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let home_dir = resolve_home_dir();

    let has_cli_model = cli.model.is_some();
    let has_cli_ctx = cli.context_window.is_some();
    let overrides = CliOverrides {
        base_url: cli.base_url.clone(),
        api_key: cli.api_key.clone(),
        model: cli.model.clone(),
        api_mode: cli.api_mode.clone(),
        effort: cli.effort.clone(),
        max_steps: cli.max_steps,
        context_window: cli.context_window,
        no_stream: cli.no_stream,
        yolo: cli.yolo,
        approval_mode: cli.approval.clone(),
        computer_mode: cli.computer.clone(),
    };

    // Non-interactive config management flags (`--save-config`, `--show-config`, `--test-config`, `--doctor`)
    if cli.save_config || cli.show_config || cli.test_config || cli.doctor {
        let diag_cwd = cli
            .cwd
            .clone()
            .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        if cli.save_config {
            match save_global_cli_overrides(&overrides, home_dir.as_deref()) {
                Ok(Some(saved_path)) => {
                    println!("已保存全局配置：{}", saved_path.display());
                }
                Ok(None) => {
                    eprintln!(
                        "错误：--save-config 需要至少传入一项配置参数（例如 --base-url、--api-key、--model）。\n示例：mcx --save-config --base-url https://api.deepseek.com/v1 --api-key sk-... --model deepseek-chat"
                    );
                    return ExitCode::FAILURE;
                }
                Err(e) => {
                    eprintln!("错误：写入全局配置失败：{}", e);
                    return ExitCode::FAILURE;
                }
            }
        }

        let cfg = load_config(&overrides, &diag_cwd, exe_dir.as_deref(), home_dir.as_deref());

        if cli.show_config || cli.save_config {
            print_config_summary(&cfg, &diag_cwd, exe_dir.as_deref(), home_dir.as_deref());
        }

        if cli.doctor {
            let platform = HostPlatform;
            let report = mcx_core::doctor::run_doctor(
                mcx_core::doctor::DoctorInput {
                    cfg: &cfg,
                    cwd: &diag_cwd,
                    exe_dir: exe_dir.as_deref(),
                    home_dir: home_dir.as_deref(),
                    platform: &platform,
                    session: None,
                    probe_gateway: true,
                },
                None,
            )
            .await;
            print!("{}", report.format_card());
            return if report.has_failures() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }

        if cli.test_config {
            return run_test_config(&cfg).await;
        }
        return ExitCode::SUCCESS;
    }

    if let Some(ref explicit_cwd) = cli.cwd {
        if !explicit_cwd.is_dir() {
            eprintln!("错误：指定的目录不存在：{}", explicit_cwd.display());
            return ExitCode::FAILURE;
        }
    }

    let mut explicit_dir_chosen = cli.cwd.is_some();
    let mut cwd = cli
        .cwd
        .clone()
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    if cli.pick {
        match platform.pick_folder_dialog() {
            Some(picked) => {
                cwd = picked;
                explicit_dir_chosen = true;
            }
            None => return ExitCode::SUCCESS,
        }
    }

    let mut single_prompt = String::new();
    if cli.rest.len() == 1 {
        let candidate = PathBuf::from(&cli.rest[0]);
        if candidate.is_dir() && cli.cwd.is_none() && !cli.pick {
            cwd = candidate;
            explicit_dir_chosen = true;
        } else {
            single_prompt = cli.rest[0].clone();
        }
    } else if !cli.rest.is_empty() {
        single_prompt = cli.rest.join(" ");
    }

    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();

    let mut cwd_restore_notice: Option<String> = None;
    if !explicit_dir_chosen
        && is_tty
        && single_prompt.is_empty()
        && !cli.serve
        && is_generic_launcher_dir(&cwd, home_dir.as_deref(), exe_dir.as_deref())
    {
        let st = mcx_core::session::load_state(home_dir.as_deref());
        if let Some(saved) = st.last_cwd.map(PathBuf::from) {
            if saved.is_dir() && !same_dir(&saved, &cwd) {
                cwd = saved;
                cwd_restore_notice = Some(format!("↪ 已恢复上次目录: {}", cwd.display()));
            }
        }
    }

    if !cwd.is_dir() {
        eprintln!("错误：工作目录不存在：{}", cwd.display());
        return ExitCode::FAILURE;
    }
    mcx_core::session::record_workspace(&cwd, home_dir.as_deref());

    let mut cfg = load_config(&overrides, &cwd, exe_dir.as_deref(), home_dir.as_deref());
    // In non-TTY / pipe mode, keep Computer Use Off unless explicitly requested via CLI or env,
    // so headless runs never silently take desktop screenshots.
    if !is_tty
        && cli.computer.is_none()
        && env::var_os("MCX_COMPUTER").is_none()
    {
        cfg.computer_mode = mcx_core::config::ComputerMode::Off;
    }
    if cfg.computer_mode != mcx_core::config::ComputerMode::Off {
        platform.ensure_global_cancel_hotkey();
    }

    if cli.setup || cfg.needs_wizard() {
        if !is_tty {
            let target_path = global_config_path(home_dir.as_deref());
            eprintln!(
                "错误：未配置 API Key（非交互模式不会启动配置向导）。\n\
                 配置方式（任选其一，无需本地网关）：\n\
                   1) 命令行一键写入全局配置并验证（推荐）：\n\
                      mcx --save-config --base-url https://api.deepseek.com/v1 --api-key <sk-...> --model deepseek-chat --test-config\n\
                   2) 写入 JSON 配置文件 {}（或 <exe同目录>/mcx.json）：\n\
                      {{\"baseUrl\":\"https://api.openai.com/v1\",\"apiKey\":\"sk-...\",\"model\":\"gpt-4.1\",\"apiMode\":\"chat\"}}\n\
                   3) 环境变量：MCX_API_KEY / OPENAI_API_KEY、MCX_BASE_URL / OPENAI_BASE_URL、MCX_MODEL\n\
                 运行 `mcx --help` 查看常见服务商地址与完整说明，`mcx --show-config` 查看当前配置。",
                target_path.display()
            );
            return ExitCode::FAILURE;
        }
        match run_first_run_wizard(&mut cfg, home_dir.as_deref()).await {
            Ok(WizardOutcome::Completed) => {
                if cli.setup && single_prompt.is_empty() {
                    return ExitCode::SUCCESS;
                }
            }
            Ok(WizardOutcome::Cancelled) => return ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("配置向导出错：{}", e);
                return ExitCode::FAILURE;
            }
        }
    }

    let mut app = AppState::new(
        cfg,
        cwd,
        exe_dir,
        home_dir.clone(),
        mcx_win::is_windows_platform(),
    );

    let mut resume_notice: Option<String> = None;
    if let Some(ref resume_id) = cli.resume {
        let sdir = sessions_dir(home_dir.as_deref());
        if let Some(found) = find_session_by_id_or_latest(resume_id, &app.cwd, &sdir) {
            let title = clean_session_title(&found.title);
            let turns = found.turn_count;
            app.adopt_session(found, has_cli_model, mcx_win::is_windows_platform());
            resume_notice = Some(format!("● Resumed: {} ({} turns)", title, turns));
        } else {
            resume_notice = Some(format!("● Session not found: {}", resume_id));
        }
    }

    // Background context-window probe against gateway `/models` (non-blocking, matches JS v2.1.4)
    let ctx_probe = if !has_cli_ctx {
        let base_url = app.cfg.base_url.clone();
        let api_key = app.cfg.api_key.clone();
        let model = app.cfg.model.clone();
        Some(tokio::spawn(async move {
            let list = mcx_gw::models::fetch_models(
                &base_url,
                &api_key,
                std::time::Duration::from_secs(3),
            )
            .await
            .ok()?;
            list.into_iter()
                .find(|m| m.id == model && m.context > 0)
                .map(|m| m.context)
        }))
    } else {
        None
    };

    // 0. Headless HTTP+SSE remote server mode: `mcx --serve`
    if cli.serve {
        if let Some(handle) = ctx_probe {
            if let Ok(Ok(Some(ctx_len))) =
                tokio::time::timeout(std::time::Duration::from_millis(600), handle).await
            {
                app.cfg.context_window = ctx_len;
            }
        }
        return match serve::run_serve(app, &cli.bind, cli.token).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("错误：启动远程服务失败（{}）：{}", cli.bind, e);
                ExitCode::FAILURE
            }
        };
    }

    let mut sink = PlainSink;

    // 1. Single-shot mode: `mcx "do something"`
    if !single_prompt.is_empty() {
        app.handle_input_line(&single_prompt, &platform, &mut sink, None)
            .await;
        app.jobs.stop_all(&platform);
        platform.shutdown_warm_shell();
        return ExitCode::SUCCESS;
    }

    // 2. TTY: full alt-screen viewport. Non-TTY: clean pipe loop.
    if is_tty {
        return run_tui(&mut app, &platform, resume_notice, cwd_restore_notice, ctx_probe).await;
    }

    let mut ctx_probe = ctx_probe;
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    loop {
        line.clear();
        let n = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\n Session ended.");
                break;
            }
            res = reader.read_line(&mut line) => {
                res.unwrap_or_default()
            }
        };
        if n == 0 {
            break;
        }
        // If user immediately runs `/status`, wait briefly for gateway context-window detection
        if line.trim() == "/status" {
            if let Some(handle) = ctx_probe.take() {
                if let Ok(Ok(Some(ctx))) =
                    tokio::time::timeout(std::time::Duration::from_secs(2), handle).await
                {
                    app.cfg.context_window = ctx;
                }
            }
        }
        if app
            .handle_input_line(&line, &platform, &mut sink, None)
            .await
            == LineAction::Exit
        {
            println!(" Session ended.");
            break;
        }
    }

    app.jobs.stop_all(&platform);
    platform.shutdown_warm_shell();
    ExitCode::SUCCESS
}

fn sync_bottom_info(app: &AppState, info: &Arc<Mutex<mcx_tui::BottomInfo>>) {
    let mut i = mcx_tui::lock_unpoison(info);
    i.model = app.cfg.model.clone();
    i.effort = app.cfg.reasoning_effort.clone();
    i.cwd = app.cwd.display().to_string();
    i.est_tokens = app.est_tokens();
    if let Some(u) = &app.last_usage {
        i.real_tokens = (u.prompt_tokens > 0).then_some(u.prompt_tokens);
        i.cache_hit_pct = (u.cached_tokens > 0).then(|| u.cache_hit_pct()).flatten();
    } else {
        i.real_tokens = None;
        i.cache_hit_pct = None;
    }
    i.context_window = app.cfg.context_window as u64;
    i.undo_count = app.undo_stack.depth();
    i.bg_jobs = app.jobs.running_count();
    i.api_mode = app.cfg.api_mode.clone();
    i.approval_mode = app.approval.mode().display_label().to_string();
    i.mouse_scroll = app.cfg.mouse_scroll;
}

fn update_window_title(app: &AppState, vp: &Arc<Mutex<mcx_tui::Viewport>>) {
    let dir_name = app
        .cwd
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Mcx");
    let title = format!("Mcx · {} · {}", dir_name, app.cfg.model);
    mcx_tui::lock_unpoison(vp).set_window_title(&title);
}

/// Interactive mode: alt-screen viewport + diff rendering + single-bus composer + steering.
fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca.to_string_lossy()
        .eq_ignore_ascii_case(&cb.to_string_lossy())
}

fn is_generic_launcher_dir(
    cwd: &std::path::Path,
    home_dir: Option<&std::path::Path>,
    exe_dir: Option<&std::path::Path>,
) -> bool {
    if let Some(ex) = exe_dir {
        if same_dir(cwd, ex) {
            return true;
        }
    }
    if let Some(h) = home_dir {
        if same_dir(cwd, h) || same_dir(cwd, &h.join("Desktop")) {
            return true;
        }
    }
    if let Some(la) = env::var_os("LOCALAPPDATA") {
        let mcx_install = PathBuf::from(la).join("McxRust");
        if same_dir(cwd, &mcx_install) {
            return true;
        }
    }
    false
}

async fn run_tui(
    app: &mut AppState,
    platform: &HostPlatform,
    resume_notice: Option<String>,
    cwd_restore_notice: Option<String>,
    mut ctx_probe: Option<tokio::task::JoinHandle<Option<usize>>>,
) -> ExitCode {
    use mcx_tui::theme::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    let (cols, rows) = mcx_tui::terminal_size();
    let vp = Arc::new(Mutex::new(mcx_tui::Viewport::new(
        Box::new(io::stdout()),
        cols,
        rows,
    )));

    let info = Arc::new(Mutex::new(mcx_tui::BottomInfo::default()));
    sync_bottom_info(app, &info);

    {
        let mut v = mcx_tui::lock_unpoison(&vp);
        v.open();
        let mini = mcx_tui::splash::render_mini_mx_rows();
        let dir = format_directory(&app.cwd.display().to_string());
        let brand = format!(
            "{}{}>_ {}{}RAinSNowYY Mcx (Rust){}",
            BOLD,
            accent(),
            RESET,
            BOLD,
            soft_white()
        );
        let (mode_color, mode_label) = match app.approval.mode() {
            mcx_core::approval::ApprovalMode::Yolo => (yolo_magenta(), "YOLO mode"),
            mcx_core::approval::ApprovalMode::Ask => (accent(), "Ask mode"),
        };
        let guides_line = if app.loaded_guides.is_empty() {
            format!(
                "{}shortcuts:{} {}/model · /resume · /mode{}",
                muted(),
                RESET,
                mcx_tui::theme::light_blue(),
                RESET
            )
        } else {
            format!(
                "{}rules:{} {}{}{}",
                muted(),
                RESET,
                mcx_tui::theme::light_blue(),
                app.loaded_guides.join(", "),
                RESET
            )
        };
        let row0 = format!(
            " {}  {}{} {}·{} {}{}{}",
            mini.first().map(String::as_str).unwrap_or(""),
            brand,
            RESET,
            mcx_tui::theme::sep(),
            RESET,
            path_green(),
            dir,
            RESET
        );
        let row1 = format!(
            " {}  {}model:{} {}{}{} {}·{} {}{}{}{} {}(Shift+Tab 切模式){}",
            mini.get(1).map(String::as_str).unwrap_or(""),
            muted(),
            RESET,
            model_yellow(),
            app.cfg.model,
            RESET,
            mcx_tui::theme::sep(),
            RESET,
            mode_color,
            BOLD,
            mode_label,
            RESET,
            mcx_tui::theme::hint(),
            RESET
        );
        let row2 = format!(
            " {}  {}",
            mini.get(2).map(String::as_str).unwrap_or(""),
            guides_line
        );
        let row3 = format!(
            " {}  {}Ctrl+X 仅停当前工具 · Esc 中止整轮 · /help 全部命令{}",
            mini.get(3).map(String::as_str).unwrap_or(""),
            mcx_tui::theme::hint(),
            RESET
        );
        v.ingest(&format!("{}\n{}\n{}\n{}\n", row0, row1, row2, row3));
        if let Some(note) = &cwd_restore_notice {
            v.ingest(&format!(" {}{}{}\n", muted(), note, RESET));
        }
        v.ingest("\n");
        v.render(true);
    }
    update_window_title(app, &vp);

    if let Some(note) = &resume_notice {
        let pairs = app.replayable();
        {
            let mut v = mcx_tui::lock_unpoison(&vp);
            v.clear_splash();
            mcx_tui::replay(&mut v, &pairs);
            v.ingest(&format!(" {}{}{}\n\n", green(), note, RESET));
            v.render(true);
        }
    }
    mcx_tui::refresh_bottom(&vp, &info);

    if !mcx_tui::enter_raw_mode() {
        mcx_tui::lock_unpoison(&vp).close();
        eprintln!("无法进入 raw mode（终端不支持？）");
        return ExitCode::FAILURE;
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        mcx_tui::restore_terminal();
        prev_hook(panic_info);
    }));

    // Start the single global event pump, pre-warm 1 standby shell, and apply mouse-wheel preference
    mcx_tui::start_pump();
    platform.warmup_shell();
    mcx_tui::set_mouse_wheel(app.cfg.mouse_scroll);

    // Empty session (0 messages): play the MX ①→②→③ splash cleanly centered below the top-left header.
    // Any key immediately skips (without losing the keystroke), and first message dismisses in 1 frame.
    if resume_notice.is_none() {
        tokio::task::block_in_place(|| {
            mcx_tui::splash::play_splash_with_info(&vp, Some(&info));
        });
    }

    let mut history = mcx_tui::History::default();
    let mut sink = mcx_tui::TuiSink::new(vp.clone());
    sink.set_cwd(app.cwd.clone());
    let stream_pump = sink.stream_pump();
    let pump_task = tokio::spawn(stream_pump.run());
    let input_active = Arc::new(AtomicBool::new(false));
    let steer_active = Arc::new(AtomicBool::new(false));
    let mut pending_draft = String::new();

    // 75 ms ticker: animates the spinner line, detects terminal resize, and refreshes footer.
    let ticker = {
        let vp = vp.clone();
        let info = info.clone();
        let input_active = input_active.clone();
        let steer_active = steer_active.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(std::time::Duration::from_millis(75));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut tick: u64 = 0;
            loop {
                iv.tick().await;
                tick += 1;
                {
                    let (c, r) = mcx_tui::terminal_size();
                    let mut v = mcx_tui::lock_unpoison(&vp);
                    if v.width != c || v.height != r {
                        v.resize(c, r);
                    }
                }
                if tick.is_multiple_of(10) && std::env::var("MCX_DEBUG").is_ok() {
                    let v = mcx_tui::lock_unpoison(&vp);
                    if let Ok(p) = std::env::var("MCX_DEBUG_FILE") {
                        use std::io::Write as _;
                        if let Ok(mut f) = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&p)
                        {
                            let _ = writeln!(
                                f,
                                "tick={} cols={} rows={} bottom={} spinner={:?}",
                                tick,
                                v.width,
                                v.height,
                                v.bottom.len(),
                                v.spinner_line,
                            );
                        }
                    }
                }
                {
                    let v = mcx_tui::lock_unpoison(&vp);
                    let mut i = mcx_tui::lock_unpoison(&info);
                    i.busy = v.busy_label.is_some();
                    i.scroll_offset = v.scroll_offset;
                }
                mcx_tui::lock_unpoison(&vp).tick_busy();
                // Do not overwrite user's live input/steer buffer while they are typing!
                if !input_active.load(Ordering::Relaxed) && !steer_active.load(Ordering::Relaxed) {
                    let has_overlay = mcx_tui::lock_unpoison(&vp).overlay_choice.is_some();
                    if !has_overlay {
                        mcx_tui::refresh_bottom(&vp, &info);
                    }
                }
            }
        })
    };

    loop {
        // Apply background context-window detection if it finished
        if let Some(handle) = ctx_probe.as_ref() {
            if handle.is_finished() {
                if let Some(h) = ctx_probe.take() {
                    if let Ok(Some(ctx)) = h.await {
                        app.cfg.context_window = ctx;
                        sync_bottom_info(app, &info);
                    }
                }
            }
        }

        sync_bottom_info(app, &info);
        let cwd_snapshot = app.cwd.clone();
        let draft_now = std::mem::take(&mut pending_draft);

        input_active.store(true, Ordering::Relaxed);
        let clip_fn = |p: &std::path::Path| platform.clipboard_image(p);
        let outcome = tokio::task::block_in_place(|| {
            mcx_tui::read_line(
                vp.clone(),
                &mut history,
                &cwd_snapshot,
                info.clone(),
                &draft_now,
                Some(&clip_fn),
            )
        });
        input_active.store(false, Ordering::Relaxed);

        match outcome {
            mcx_tui::LineOutcome::Line(line) => {
                if line.trim().is_empty() {
                    continue;
                }

                // If user immediately types `/status`, wait briefly for gateway context-window detection
                if line.trim() == "/status" {
                    if let Some(h) = ctx_probe.take() {
                        if let Ok(Ok(Some(ctx))) =
                            tokio::time::timeout(std::time::Duration::from_secs(2), h).await
                        {
                            app.cfg.context_window = ctx;
                        }
                    }
                }

                let prev_mouse = app.cfg.mouse_scroll;
                let needs_guard = AppState::needs_cancel_guard(&line);
                let is_prompt = AppState::is_agent_prompt(&line);
                let turn_started = std::time::Instant::now();

                let action = if needs_guard {
                    mcx_tui::set_taskbar_progress(3, 0);
                    mcx_tui::lock_unpoison(&vp).begin_busy(if is_prompt {
                        "Working"
                    } else {
                        "Running"
                    });

                    if is_prompt {
                        let steer_q = Arc::new(Mutex::new(VecDeque::new()));
                        steer_active.store(true, Ordering::Relaxed);
                        let mut guard = mcx_tui::CancelGuard::start_with_steer(
                            vp.clone(),
                            info.clone(),
                            steer_q.clone(),
                        );
                        let (cancel_rx, tool_skip_rx) = guard.rx_and_tool_skip_mut();
                        let act = app
                            .handle_input_line_with_controls(
                                &line,
                                platform,
                                &mut sink,
                                Some(cancel_rx),
                                Some(tool_skip_rx),
                                Some(steer_q),
                            )
                            .await;
                        pending_draft = guard.finish().await;
                        steer_active.store(false, Ordering::Relaxed);
                        mcx_tui::lock_unpoison(&info).queued = 0;
                        act
                    } else {
                        let mut guard = mcx_tui::CancelGuard::start();
                        let act = app
                            .handle_input_line(&line, platform, &mut sink, Some(guard.rx_mut()))
                            .await;
                        let _ = guard.finish().await;
                        act
                    }
                } else {
                    // Interactive slash commands (`/model`, `/resume`, `/cd`, `/effort`, ...)
                    // NEVER start `CancelGuard` so `Choice::open` owns the `inputbus` lease cleanly!
                    app.handle_input_line(&line, platform, &mut sink, None)
                        .await
                };

                {
                    let mut v = mcx_tui::lock_unpoison(&vp);
                    v.end_busy();
                    v.live_line.clear();
                }

                if needs_guard {
                    mcx_tui::set_taskbar_progress(0, 0);
                    // Drain extra Ctrl+C taps after an aborted turn so they don't leak into next line
                    let _ = mcx_tui::take_ctrl_c();
                    mcx_tui::drain_input(80);
                }

                if app.cfg.mouse_scroll != prev_mouse {
                    mcx_tui::set_mouse_wheel(app.cfg.mouse_scroll);
                }

                sink.set_cwd(app.cwd.clone());
                sync_bottom_info(app, &info);
                update_window_title(app, &vp);

                if action == LineAction::RanTurn {
                    let ms = turn_started.elapsed().as_millis() as u64;
                    if ms >= 5_000 {
                        mcx_win::flash_if_background();
                    }
                    let mut v = mcx_tui::lock_unpoison(&vp);
                    v.ingest(&format!(
                        " {}▸ Worked for {} · {}{}\n\n",
                        muted(),
                        format_worked(ms),
                        format_clock_hm(),
                        RESET
                    ));
                    v.render(true);
                }

                if action == LineAction::Exit {
                    break;
                }

                if action == LineAction::RanTurn {
                    mcx_tui::lock_unpoison(&vp).scroll_to_bottom();
                }
            }
            mcx_tui::LineOutcome::ToggleMode(draft) => {
                let next = app.toggle_approval_mode(platform);
                pending_draft = draft;
                sync_bottom_info(app, &info);
                {
                    let mut v = mcx_tui::lock_unpoison(&vp);
                    if v.splash_rows.is_none() {
                        let (c, label) = match next {
                            mcx_core::approval::ApprovalMode::Yolo => {
                                (yolo_magenta(), "YOLO（无审批拦截 · 已写入配置）")
                            }
                            mcx_core::approval::ApprovalMode::Ask => {
                                (accent(), "Ask（写盘与 Shell 需确认 · 已写入配置）")
                            }
                        };
                        v.ingest(&format!(
                            " {}●{} Approval mode → {}{}{}{}\n",
                            c, RESET, c, BOLD, label, RESET
                        ));
                    }
                }
                mcx_tui::refresh_bottom(&vp, &info);
            }
            mcx_tui::LineOutcome::Interrupted => {
                let mut v = mcx_tui::lock_unpoison(&vp);
                v.end_busy();
                v.ingest(&format!(
                    "\n {}● Press Ctrl+D (or /exit) to quit{}\n",
                    muted(),
                    RESET
                ));
                v.render(true);
            }
            mcx_tui::LineOutcome::Eof => break,
        }
    }

    ticker.abort();
    pump_task.abort();
    app.jobs.stop_all(platform);
    platform.shutdown_warm_shell();
    mcx_tui::set_mouse_wheel(false);
    mcx_tui::leave_raw_mode();
    mcx_tui::lock_unpoison(&vp).close();
    println!(" Session ended.");
    ExitCode::SUCCESS
}

/// `411000` -> `4m 11s`
fn format_worked(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{}s", secs.max(1));
    }
    let m = secs / 60;
    let s = secs % 60;
    if m < 60 {
        format!("{}m {}s", m, s)
    } else {
        format!("{}h {}m", m / 60, m % 60)
    }
}

/// Local clock as `HH:MM` via `mcx_win::local_hour_minute()` (zero subprocess overhead).
fn format_clock_hm() -> String {
    let (h, m) = mcx_win::local_hour_minute();
    format!("{:02}:{:02}", h, m)
}

fn print_config_summary(
    cfg: &Config,
    cwd: &Path,
    exe_dir: Option<&Path>,
    home_dir: Option<&Path>,
) {
    let active_file = cfg
        .config_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "(none — using defaults/env)".to_string());
    let global_target = global_config_path(home_dir);

    println!("MCX Config ({})", mcx_core::VERSION_STRING);
    println!("  activeFile:    {}", active_file);
    println!("  globalTarget:  {}", global_target.display());
    println!("  baseUrl:       {}", cfg.base_url);
    println!("  apiKey:        {}", mask_api_key(&cfg.api_key));
    println!("  model:         {}", cfg.model);
    println!("  apiMode:       {}", cfg.api_mode);
    println!("  contextWindow: {}", cfg.context_window);
    println!("  approvalMode:  {}", cfg.approval_mode.as_str());
    println!("  computerMode:  {}", cfg.computer_mode.as_str());
    println!("  candidates (priority order):");
    for (p, state) in inspect_config_candidates(cwd, exe_dir, home_dir) {
        let tag = match state {
            CandidateState::Missing => "missing".to_string(),
            CandidateState::Valid => {
                if cfg.config_path.as_deref() == Some(p.as_path()) {
                    "ACTIVE".to_string()
                } else {
                    "present".to_string()
                }
            }
            CandidateState::InvalidJson(err) => format!("INVALID JSON: {}", err),
        };
        println!("    - {}  [{}]", p.display(), tag);
    }

    if cfg.needs_wizard() {
        println!(
            "\n提示：尚未配置 API Key。可运行：\n  mcx --save-config --base-url https://api.deepseek.com/v1 --api-key sk-... --model deepseek-chat --test-config"
        );
    } else if is_local_default_url(&cfg.base_url) {
        println!(
            "\n⚠ 注意：baseUrl 当前仍为本地网关默认值 {}；如果没有本地网关，请用 --save-config --base-url <你的接口地址> --model <模型名> 指定直连服务商。",
            cfg.base_url
        );
    }
}

async fn run_test_config(cfg: &Config) -> ExitCode {
    if cfg.needs_wizard() {
        eprintln!("✗ 测试失败：未配置 API Key（请先运行 mcx --save-config 或配置 ~/.mcx/mcx.json）。");
        return ExitCode::FAILURE;
    }
    println!(
        "正在测试连通性与鉴权：GET {}/models （Key: {}）...",
        cfg.base_url,
        mask_api_key(&cfg.api_key)
    );
    match mcx_gw::models::fetch_models(
        &cfg.base_url,
        &cfg.api_key,
        std::time::Duration::from_secs(10),
    )
    .await
    {
        Ok(list) => {
            println!("✓ 连接与鉴权成功！返回 {} 个模型。", list.len());
            for m in list.iter().take(15) {
                if m.context > 0 {
                    println!("  - {} ({}k)", m.id, m.context / 1000);
                } else {
                    println!("  - {}", m.id);
                }
            }
            if list.len() > 15 {
                println!("  ... 共 {} 个模型", list.len());
            }
            if !list.is_empty() && !list.iter().any(|m| m.id == cfg.model) {
                println!(
                    "⚠ 提示：当前配置的 model ({}) 不在上述 /models 列表中，如调用失败请用 --save-config --model <模型ID> 切换。",
                    cfg.model
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("✗ 连接测试失败：{}", err);
            if err.contains("HTTP 401") || err.contains("HTTP 403") {
                eprintln!("  原因：API Key 无效、已过期或无权访问该接口。");
            } else if err.contains("HTTP 404") {
                eprintln!("  提示：请检查 baseUrl 是否缺少 /v1 后缀（如 https://.../v1），或该中转站禁用了 /models 列表接口。");
            } else if is_local_default_url(&cfg.base_url) {
                eprintln!(
                    "  提示：当前 baseUrl 是本地网关默认值 {}；如果你没有运行本地网关，请配置真实服务商地址（运行 `mcx --help` 查看常见地址）。",
                    cfg.base_url
                );
            }
            ExitCode::FAILURE
        }
    }
}
