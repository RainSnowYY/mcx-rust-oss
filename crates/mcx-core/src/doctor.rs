//! Read-only, zero-side-effect environment & session self-check diagnostics (`/doctor`, `--doctor`).
//!
//! All platform-specific shell checks are routed through `PlatformHooks::shell_probe()` so
//! `mcx-core` stays strictly free of `#[cfg(windows)]` code (hard rule C4).

use crate::config::{inspect_config_candidates, mask_api_key, CandidateState, ComputerMode, Config};
use crate::prompt::estimate_tokens;
use crate::tools::fs_tools::resolve_ripgrep;
use crate::tools::PlatformHooks;
use mcx_gw::{fetch_models, Message, Usage};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::sync::watch;

const GATEWAY_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
    Info,
}

impl CheckStatus {
    const fn badge(self) -> &'static str {
        match self {
            Self::Ok => "[OK]  ",
            Self::Warn => "[WARN]",
            Self::Fail => "[FAIL]",
            Self::Info => "[INFO]",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckItem {
    pub status: CheckStatus,
    pub label: &'static str,
    pub detail: String,
    pub fix: Option<String>,
}

impl CheckItem {
    fn ok(label: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Ok,
            label,
            detail: detail.into(),
            fix: None,
        }
    }

    fn warn(label: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Warn,
            label,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }

    fn fail(label: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Fail,
            label,
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }

    fn info(label: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status: CheckStatus::Info,
            label,
            detail: detail.into(),
            fix: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DoctorReport {
    pub items: Vec<CheckItem>,
    pub cancelled: bool,
}

impl DoctorReport {
    pub fn has_failures(&self) -> bool {
        self.items.iter().any(|i| i.status == CheckStatus::Fail)
    }

    pub fn format_card(&self) -> String {
        let mut out = String::from("\n >_ MCXR Doctor\n");
        let (mut ok_n, mut warn_n, mut fail_n) = (0usize, 0usize, 0usize);
        for item in &self.items {
            match item.status {
                CheckStatus::Ok => ok_n += 1,
                CheckStatus::Warn => warn_n += 1,
                CheckStatus::Fail => fail_n += 1,
                CheckStatus::Info => {}
            }
            out.push_str(&format!(
                "   {} {:<12} {}\n",
                item.status.badge(),
                item.label,
                item.detail
            ));
            if let Some(fix) = &item.fix {
                out.push_str(&format!("          fix: {}\n", fix));
            }
        }
        if self.cancelled {
            out.push_str("   [INFO] summary      probe cancelled before completion\n");
        } else {
            out.push_str(&format!(
                "   summary: {} ok · {} warn · {} fail\n",
                ok_n, warn_n, fail_n
            ));
        }
        out
    }
}

/// Optional live session snapshot passed from `AppState` (omitted in CLI `--doctor` mode).
pub struct SessionSnapshot<'a> {
    pub messages: &'a [Message],
    pub last_usage: Option<&'a Usage>,
    pub loaded_guides: &'a [String],
    pub undo_depth: usize,
    pub running_jobs: usize,
}

pub struct DoctorInput<'a> {
    pub cfg: &'a Config,
    pub cwd: &'a Path,
    pub exe_dir: Option<&'a Path>,
    pub home_dir: Option<&'a Path>,
    pub platform: &'a dyn PlatformHooks,
    pub session: Option<SessionSnapshot<'a>>,
    pub probe_gateway: bool,
}

fn check_workspace(cwd: &Path, loaded_guides: Option<&[String]>) -> CheckItem {
    if !cwd.is_dir() {
        return CheckItem::fail(
            "workspace",
            format!("missing directory: {}", cwd.display()),
            "Use `/cd <valid-dir>` or pass `--cwd <dir>`.",
        );
    }
    let guide_summary = match loaded_guides {
        Some(list) if !list.is_empty() => format!("guides: {}", list.join(" -> ")),
        Some(_) => "guides: none (no MCX.md / AGENTS.md)".to_string(),
        None => {
            let mut found = Vec::new();
            for name in ["MCX.md", "AGENTS.md"] {
                if cwd.join(name).is_file() {
                    found.push(name);
                }
            }
            if found.is_empty() {
                "guides: none in cwd".to_string()
            } else {
                format!("guides found: {}", found.join(", "))
            }
        }
    };
    CheckItem::ok("workspace", format!("{} ({})", cwd.display(), guide_summary))
}

fn check_config(cfg: &Config, cwd: &Path, exe_dir: Option<&Path>, home_dir: Option<&Path>) -> CheckItem {
    let candidates = inspect_config_candidates(cwd, exe_dir, home_dir);
    let mut active_path = None;
    let mut invalid = Vec::new();

    for (p, state) in &candidates {
        match state {
            CandidateState::Valid if active_path.is_none() => active_path = Some(p.clone()),
            CandidateState::InvalidJson(err) => {
                invalid.push(format!("{} ({})", p.display(), err));
            }
            _ => {}
        }
    }

    if let Some(path) = active_path {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_legacy = name.contains("minicodex");
        if is_legacy {
            return CheckItem::warn(
                "config",
                format!("C7 legacy fallback active: {}", path.display()),
                "Migrate to `~/.mcx/mcx.json` when convenient.",
            );
        }
        if !invalid.is_empty() {
            return CheckItem::warn(
                "config",
                format!(
                    "active: {} (invalid candidate ignored: {})",
                    path.display(),
                    invalid.len()
                ),
                format!("Fix or remove invalid JSON: {}", invalid[0]),
            );
        }
        return CheckItem::ok("config", format!("active: {}", path.display()));
    }

    if let Some(first_bad) = invalid.first() {
        return CheckItem::fail(
            "config",
            format!("no valid config; invalid JSON at {}", first_bad),
            "Fix JSON syntax or run `mcx --setup` to regenerate `~/.mcx/mcx.json`.",
        );
    }

    if !cfg.api_key.trim().is_empty() {
        CheckItem::info("config", "no config file on disk (using env/CLI overrides)")
    } else {
        CheckItem::warn(
            "config",
            "no config file found and API key is empty",
            "Run `/key <sk-...>` or `mcx --setup` to configure gateway credentials.",
        )
    }
}

fn check_shell_and_rg(platform: &dyn PlatformHooks, exe_dir: Option<&Path>) -> (CheckItem, CheckItem) {
    let (shell_name, bash_ok) = platform.shell_probe();
    let shell_item = if bash_ok {
        CheckItem::ok("shell", format!("{} (bash: available)", shell_name))
    } else {
        CheckItem::ok("shell", format!("{} (bash: not found)", shell_name))
    };

    let rg_item = match resolve_ripgrep(exe_dir) {
        Some(p) => CheckItem::ok("ripgrep", format!("available ({})", p.display())),
        None => CheckItem::warn(
            "ripgrep",
            "rg not found (search_files falls back to slower scan)",
            "Install ripgrep (`rg`) or place `rg.exe` next to the MCX binary.",
        ),
    };
    (shell_item, rg_item)
}

fn check_computer_use(cfg: &Config, platform: &dyn PlatformHooks) -> CheckItem {
    let mode = cfg.computer_mode.display_label();
    if !platform.is_windows() {
        return CheckItem::info(
            "computer",
            format!("{} (desktop automation only supported on Windows)", mode),
        );
    }
    match cfg.computer_mode {
        ComputerMode::Off => CheckItem::info("computer", "Off (`/computer ask` to enable)"),
        ComputerMode::Ask => CheckItem::ok("computer", "Ask (safe default · stop: Ctrl+Shift+X)"),
        ComputerMode::Yolo => CheckItem::warn(
            "computer",
            "YOLO (desktop actions run without per-step prompts · stop: Ctrl+Shift+X)",
            "Use `/computer ask` if you want confirmation before clicks/typing.",
        ),
    }
}

fn check_session(cfg: &Config, session: Option<&SessionSnapshot<'_>>) -> CheckItem {
    let Some(s) = session else {
        return CheckItem::info(
            "session",
            format!("model={} · context_window={}k", cfg.model, cfg.context_window / 1000),
        );
    };
    let est = estimate_tokens(s.messages) as u64;
    let (shown_tok, prefix) = match s.last_usage {
        Some(u) if u.prompt_tokens > 0 => (u.prompt_tokens, ""),
        _ => (est, "~"),
    };
    let pct = if cfg.context_window > 0 {
        ((shown_tok as f64 / cfg.context_window as f64) * 100.0)
            .round()
            .min(100.0) as usize
    } else {
        0
    };
    let detail = format!(
        "{} msgs · {}{:.1}k/{}k tokens ({}%) · undo {}/20 · bg jobs {}",
        s.messages.len(),
        prefix,
        shown_tok as f64 / 1000.0,
        cfg.context_window / 1000,
        pct,
        s.undo_depth,
        s.running_jobs
    );
    if pct >= 85 {
        CheckItem::warn("session", detail, "Run `/compact` to free context headroom.")
    } else {
        CheckItem::ok("session", detail)
    }
}

async fn probe_gateway_item(
    cfg: &Config,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> (CheckItem, bool) {
    let base = cfg.base_url.trim();
    if base.is_empty() {
        return (
            CheckItem::fail(
                "gateway",
                "base URL is empty",
                "Set gateway URL with `/url https://...` or `mcx --setup`.",
            ),
            false,
        );
    }
    let key_masked = mask_api_key(&cfg.api_key);
    let started = Instant::now();
    let probe_fut = fetch_models(base, &cfg.api_key, GATEWAY_PROBE_TIMEOUT);

    let result = match cancel {
        Some(rx) => {
            if *rx.borrow() {
                return (
                    CheckItem::info("gateway", format!("{} (probe cancelled)", base)),
                    true,
                );
            }
            let mut probe = std::pin::pin!(probe_fut);
            loop {
                tokio::select! {
                    r = &mut probe => break r,
                    changed = rx.changed() => match changed {
                        Ok(()) => {
                            if *rx.borrow() {
                                return (
                                    CheckItem::info("gateway", format!("{} (probe cancelled)", base)),
                                    true,
                                );
                            }
                        }
                        Err(_) => break probe.await,
                    },
                }
            }
        }
        None => probe_fut.await,
    };
    let elapsed_ms = started.elapsed().as_millis();

    match result {
        Ok(models) => (
            CheckItem::ok(
                "gateway",
                format!(
                    "{} [{}] · {}ms · {} models · key {}",
                    base,
                    cfg.api_mode,
                    elapsed_ms,
                    models.len(),
                    key_masked
                ),
            ),
            false,
        ),
        Err(err) => {
            let fix = if err.contains("401") || err.contains("403") {
                "Check or update API key via `/key <sk-...>`."
            } else if err.to_ascii_lowercase().contains("timeout")
                || err.to_ascii_lowercase().contains("timed out")
            {
                "Verify network/proxy and that the gateway endpoint is reachable."
            } else {
                "Check `/url` and gateway service status, or run `mcx --test-config`."
            };
            (
                CheckItem::fail(
                    "gateway",
                    format!("{} · {}ms · {}", base, elapsed_ms, err),
                    fix,
                ),
                false,
            )
        }
    }
}

pub async fn run_doctor(
    input: DoctorInput<'_>,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> DoctorReport {
    let mut items = Vec::with_capacity(7);
    let loaded_guides = input.session.as_ref().map(|s| s.loaded_guides);
    items.push(check_workspace(input.cwd, loaded_guides));
    items.push(check_config(
        input.cfg,
        input.cwd,
        input.exe_dir,
        input.home_dir,
    ));

    let mut cancelled = false;
    if input.probe_gateway {
        let (gw_item, was_cancelled) = probe_gateway_item(input.cfg, cancel).await;
        items.push(gw_item);
        cancelled = was_cancelled;
    } else {
        items.push(CheckItem::info(
            "gateway",
            format!("{} [{}] (probe skipped)", input.cfg.base_url, input.cfg.api_mode),
        ));
    }

    let (shell_item, rg_item) = check_shell_and_rg(input.platform, input.exe_dir);
    items.push(shell_item);
    items.push(rg_item);
    items.push(check_computer_use(input.cfg, input.platform));
    items.push(check_session(input.cfg, input.session.as_ref()));

    DoctorReport { items, cancelled }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{load_config, CliOverrides};
    use crate::tools::DefaultPosixPlatform;

    #[tokio::test]
    async fn doctor_runs_offline_and_reports_core_sections() {
        let tmp = std::env::temp_dir().join(format!("mcx_doctor_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("mkdir");
        std::fs::write(tmp.join("AGENTS.md"), "# rules\n").expect("write agents");

        let cfg = load_config(&CliOverrides::default(), &tmp, None, Some(&tmp));
        let msgs = vec![Message::system("sys"), Message::user("hello doctor")];
        let guides = vec!["AGENTS.md".to_string()];
        let report = run_doctor(
            DoctorInput {
                cfg: &cfg,
                cwd: &tmp,
                exe_dir: None,
                home_dir: Some(&tmp),
                platform: &DefaultPosixPlatform,
                session: Some(SessionSnapshot {
                    messages: &msgs,
                    last_usage: None,
                    loaded_guides: &guides,
                    undo_depth: 1,
                    running_jobs: 0,
                }),
                probe_gateway: false,
            },
            None,
        )
        .await;

        let text = report.format_card();
        assert!(text.contains("MCXR Doctor"));
        assert!(text.contains("workspace"));
        assert!(text.contains("AGENTS.md"));
        assert!(text.contains("config"));
        assert!(text.contains("shell"));
        assert!(text.contains("ripgrep"));
        assert!(text.contains("computer"));
        assert!(text.contains("session"));
        assert!(text.contains("2 msgs"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn doctor_respects_precancelled_gateway_probe() {
        let tmp = std::env::temp_dir();
        let cfg = load_config(&CliOverrides::default(), &tmp, None, Some(&tmp));
        let (_tx, mut rx) = watch::channel(true);
        let report = run_doctor(
            DoctorInput {
                cfg: &cfg,
                cwd: &tmp,
                exe_dir: None,
                home_dir: Some(&tmp),
                platform: &DefaultPosixPlatform,
                session: None,
                probe_gateway: true,
            },
            Some(&mut rx),
        )
        .await;
        assert!(report.cancelled);
        assert!(report.format_card().contains("cancelled"));
    }
}
