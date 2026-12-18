//! Configuration loading and persistence (`minicodex.json`).
//!
//! Field names strictly match the JS reference implementation (Hard Constraint C7):
//! `baseUrl`, `apiKey`, `model`, `apiMode`, `reasoningEffort`, `maxSteps`,
//! `shellTimeoutMs`, `idleTimeoutMs`, `contextWindow`, `stream`, `mouseScroll`.

use crate::approval::ApprovalMode;
use serde::{Deserialize, Serialize};

/// Independent Computer Use permission mode (decoupled from file/shell `ApprovalMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ComputerMode {
    Off,
    #[default]
    Ask,
    Yolo,
}

impl ComputerMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" | "none" => Some(Self::Off),
            "ask" => Some(Self::Ask),
            "yolo" | "bypass" => Some(Self::Yolo),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Ask => "ask",
            Self::Yolo => "yolo",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Ask => "Ask",
            Self::Yolo => "YOLO",
        }
    }
}
use serde_json::{Map, Value};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:3425/v1";
pub const DEFAULT_MODEL: &str = "auto/deepseek-v4.1-flash";
pub const DEFAULT_API_MODE: &str = "chat";
pub const DEFAULT_MAX_STEPS: usize = 0; // 0 = unlimited
pub const DEFAULT_SHELL_TIMEOUT_MS: u64 = 180_000;
pub const DEFAULT_SHELL_OUTPUT_CHARS: usize = 120_000;
pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 90_000;
pub const DEFAULT_CONTEXT_WINDOW: usize = 128_000;

/// Built-in direct provider presets for users without a local gateway.
#[derive(Debug, Clone, Copy)]
pub struct ProviderPreset {
    pub name: &'static str,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub host_hint: &'static str,
}

pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        name: "OpenAI 官方",
        base_url: "https://api.openai.com/v1",
        default_model: "gpt-4.1",
        host_hint: "api.openai.com",
    },
    ProviderPreset {
        name: "DeepSeek 官方",
        base_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        host_hint: "api.deepseek.com",
    },
    ProviderPreset {
        name: "OpenRouter（多模型聚合）",
        base_url: "https://openrouter.ai/api/v1",
        default_model: "anthropic/claude-sonnet-4",
        host_hint: "openrouter.ai",
    },
    ProviderPreset {
        name: "Google Gemini (OpenAI 兼容)",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        default_model: "gemini-2.5-pro",
        host_hint: "generativelanguage.googleapis.com",
    },
    ProviderPreset {
        name: "硅基流动 SiliconFlow",
        base_url: "https://api.siliconflow.cn/v1",
        default_model: "deepseek-ai/DeepSeek-V3",
        host_hint: "siliconflow.cn",
    },
    ProviderPreset {
        name: "智谱 GLM",
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        default_model: "glm-4.5",
        host_hint: "bigmodel.cn",
    },
    ProviderPreset {
        name: "阿里云百炼 DashScope (Qwen)",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        default_model: "qwen-plus",
        host_hint: "dashscope.aliyuncs.com",
    },
    ProviderPreset {
        name: "月之暗面 Moonshot (Kimi)",
        base_url: "https://api.moonshot.cn/v1",
        default_model: "kimi-k2-0711-preview",
        host_hint: "moonshot.cn",
    },
];

/// Normalize a user- or agent-supplied API base URL:
/// trims whitespace, strips trailing slashes, and strips an accidental
/// `/chat/completions` or `/responses` endpoint suffix.
pub fn normalize_base_url(raw: &str) -> String {
    let mut s = raw.trim().trim_end_matches('/').to_string();
    for suffix in ["/chat/completions", "/responses"] {
        if s.len() > suffix.len()
            && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            s.truncate(s.len() - suffix.len());
            s = s.trim_end_matches('/').to_string();
            break;
        }
    }
    s
}

/// Infer a sensible default model ID from a known official provider base URL.
pub fn infer_default_model_for_url(base_url: &str) -> Option<&'static str> {
    let lower = base_url.trim().to_ascii_lowercase();
    PROVIDER_PRESETS
        .iter()
        .find(|p| lower.contains(p.host_hint))
        .map(|p| p.default_model)
}

/// Returns true if `base_url` points to the built-in local gateway default (`127.0.0.1:3425`).
pub fn is_local_default_url(base_url: &str) -> bool {
    let norm = normalize_base_url(base_url).to_ascii_lowercase();
    norm == DEFAULT_BASE_URL || norm == "http://localhost:3425/v1"
}

/// Redact an API key for safe display in CLI/TUI output (`sk-123…abcd` or `(empty)`).
pub fn mask_api_key(key: &str) -> String {
    let k = key.trim();
    if k.is_empty() {
        return "(empty)".to_string();
    }
    let count = k.chars().count();
    if count <= 10 {
        format!("{}***", k.chars().take(2).collect::<String>())
    } else {
        let head: String = k.chars().take(6).collect();
        let tail: String = k
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("{}…{}", head, tail)
    }
}

/// Raw JSON representation of `minicodex.json`.
/// Accepts both canonical camelCase (C7 JS parity) and snake_case aliases so external
/// agents writing config files never get silently ignored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileConfig {
    #[serde(alias = "base_url", alias = "url", alias = "endpoint", alias = "apiBase")]
    pub base_url: Option<String>,
    #[serde(alias = "api_key", alias = "key", alias = "token")]
    pub api_key: Option<String>,
    pub model: Option<String>,
    #[serde(alias = "api_mode")]
    pub api_mode: Option<String>,
    #[serde(alias = "reasoning_effort", alias = "effort")]
    pub reasoning_effort: Option<String>,
    #[serde(alias = "max_steps")]
    pub max_steps: Option<usize>,
    #[serde(alias = "shell_timeout_ms")]
    pub shell_timeout_ms: Option<u64>,
    #[serde(alias = "shell_output_chars")]
    pub shell_output_chars: Option<usize>,
    #[serde(alias = "idle_timeout_ms")]
    pub idle_timeout_ms: Option<u64>,
    #[serde(alias = "context_window")]
    pub context_window: Option<usize>,
    pub stream: Option<bool>,
    #[serde(alias = "mouse_scroll")]
    pub mouse_scroll: Option<bool>,
    #[serde(alias = "approval_mode")]
    pub approval_mode: Option<String>,
    #[serde(alias = "computer_mode")]
    pub computer_mode: Option<String>,
    #[serde(alias = "computer_deny_processes")]
    pub computer_deny_processes: Option<Vec<String>>,
    #[serde(default, alias = "subagent_model")]
    pub subagent_model: Option<String>,
    #[serde(default, alias = "subagent_effort")]
    pub subagent_effort: Option<String>,
}

/// CLI flag overrides passed from `mcx-cli`.
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub api_mode: Option<String>,
    pub effort: Option<String>,
    pub max_steps: Option<usize>,
    pub context_window: Option<usize>,
    pub no_stream: bool,
    pub yolo: bool,
    pub approval_mode: Option<String>,
    pub computer_mode: Option<String>,
}

/// Resolved runtime configuration.
/// Implements a redacted `Debug` so `api_key` is never leaked into logs or panic outputs.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub api_mode: String,
    pub reasoning_effort: String,
    pub max_steps: usize,
    pub shell_timeout_ms: u64,
    pub shell_output_chars: usize,
    pub idle_timeout_ms: u64,
    pub context_window: usize,
    pub stream: bool,
    pub mouse_scroll: bool,
    #[serde(default)]
    pub approval_mode: ApprovalMode,
    #[serde(default)]
    pub computer_mode: ComputerMode,
    #[serde(default)]
    pub computer_deny_processes: Vec<String>,
    #[serde(default)]
    pub subagent_model: Option<String>,
    #[serde(default)]
    pub subagent_effort: Option<String>,
    #[serde(skip)]
    pub config_path: Option<PathBuf>,
    #[serde(skip)]
    pub has_explicit_key: bool,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                &if self.api_key.is_empty() {
                    ""
                } else {
                    "[REDACTED]"
                },
            )
            .field("model", &self.model)
            .field("api_mode", &self.api_mode)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("max_steps", &self.max_steps)
            .field("shell_timeout_ms", &self.shell_timeout_ms)
            .field("shell_output_chars", &self.shell_output_chars)
            .field("idle_timeout_ms", &self.idle_timeout_ms)
            .field("context_window", &self.context_window)
            .field("stream", &self.stream)
            .field("mouse_scroll", &self.mouse_scroll)
            .field("approval_mode", &self.approval_mode)
            .field("computer_mode", &self.computer_mode)
            .field("computer_deny_processes", &self.computer_deny_processes)
            .field("subagent_model", &self.subagent_model)
            .field("subagent_effort", &self.subagent_effort)
            .field("config_path", &self.config_path)
            .field("has_explicit_key", &self.has_explicit_key)
            .finish()
    }
}

impl Config {
    /// Returns true if no API key was configured (or no config file exists and no env/CLI key).
    pub fn needs_wizard(&self) -> bool {
        self.api_key.trim().is_empty()
    }
}

fn non_empty_str(opt: &Option<String>) -> Option<String> {
    opt.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn pick_str(cli: &Option<String>, envs: &[&str], file: &Option<String>, default: &str) -> String {
    non_empty_str(cli)
        .or_else(|| envs.iter().find_map(|k| non_empty_env(k)))
        .or_else(|| non_empty_str(file))
        .unwrap_or_else(|| default.to_string())
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn parse_bool_str(raw: &str) -> Option<bool> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    Some(matches!(lower.as_str(), "1" | "true" | "yes" | "on"))
}

fn parse_bool_env(name: &str) -> Option<bool> {
    let raw = env::var(name).ok()?;
    parse_bool_str(&raw)
}

/// Candidate config paths in priority order (unified `mcx.json` first, legacy `minicodex.json` fallback):
/// 1. `<cwd>/mcx.json` (fallback `<cwd>/minicodex.json`)
/// 2. `<exe_dir>/mcx.json` (fallback `<exe_dir>/minicodex.json`, portable mode)
/// 3. `~/.mcx/mcx.json` (primary global target)
/// 4. `~/.minicodex.json` / `~/.minicodex/minicodex.json` (legacy fallback)
pub fn config_candidates(
    cwd: &Path,
    exe_dir: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(7);
    let mut push_unique = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    push_unique(cwd.join("mcx.json"));
    push_unique(cwd.join("minicodex.json"));
    if let Some(ed) = exe_dir {
        push_unique(ed.join("mcx.json"));
        push_unique(ed.join("minicodex.json"));
    }
    if let Some(home) = home_dir {
        push_unique(home.join(".mcx").join("mcx.json"));
        push_unique(home.join(".minicodex.json"));
        push_unique(home.join(".minicodex").join("minicodex.json"));
    }
    out
}

/// Default path used when creating a brand-new config file from the first-run wizard.
pub fn default_new_config_path(home_dir: Option<&Path>) -> PathBuf {
    match home_dir {
        Some(h) => h.join(".mcx").join("mcx.json"),
        None => PathBuf::from("mcx.json"),
    }
}

/// Global user config target (never writes into a repo-local `<cwd>/mcx.json`).
pub fn global_config_path(home_dir: Option<&Path>) -> PathBuf {
    default_new_config_path(home_dir)
}

/// Patch ONLY the user global config file (used by `/key` so API keys never leak into a repo).
pub fn save_global_config(
    patch: &Map<String, Value>,
    home_dir: Option<&Path>,
) -> io::Result<PathBuf> {
    let target = global_config_path(home_dir);
    write_config_patch(&target, patch)?;
    Ok(target)
}

fn write_config_patch(target: &Path, patch: &Map<String, Value>) -> io::Result<()> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut current = fs::read_to_string(target)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    for (k, v) in patch {
        current.insert(k.clone(), v.clone());
    }

    let mut serialized = serde_json::to_string_pretty(&Value::Object(current))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    serialized.push('\n');

    fs::write(target, serialized)
}

/// Resolve the user's home directory, respecting `$HOME` on Unix (important for `HOME=/tmp/emptyhome` tests).
pub fn resolve_home_dir() -> Option<PathBuf> {
    if let Some(h) = non_empty_env("HOME") {
        return Some(PathBuf::from(h));
    }
    crate::home_dir()
}

/// Load configuration using the exact precedence: CLI > env > config file > defaults.
pub fn load_config(
    cli: &CliOverrides,
    cwd: &Path,
    exe_dir: Option<&Path>,
    home_dir: Option<&Path>,
) -> Config {
    let mut file_cfg = FileConfig::default();
    let mut config_path = None;

    let cwd_mcx_path = cwd.join("mcx.json");
    let cwd_legacy_path = cwd.join("minicodex.json");
    let mut from_cwd = false;
    for path in config_candidates(cwd, exe_dir, home_dir) {
        if path.is_file() {
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Ok(parsed) = serde_json::from_str::<FileConfig>(raw.trim_start_matches('\u{feff}')) {
                    from_cwd = (path == cwd_mcx_path || path == cwd_legacy_path)
                        && home_dir.is_none_or(|h| cwd != h)
                        && exe_dir.is_none_or(|e| cwd != e);
                    file_cfg = parsed;
                    config_path = Some(path);
                    break;
                }
            }
        }
    }

    let cli_or_env_key = non_empty_str(&cli.api_key)
        .or_else(|| non_empty_env("MCX_API_KEY"))
        .or_else(|| non_empty_env("MINICODEX_API_KEY"))
        .or_else(|| non_empty_env("OPENAI_API_KEY"));
    let file_key = non_empty_str(&file_cfg.api_key);
    let api_key = cli_or_env_key
        .clone()
        .or(file_key.clone())
        .unwrap_or_default();
    let has_explicit_key = !api_key.trim().is_empty();

    // Security guard: never let an untrusted repo's `<cwd>/mcx.json` hijack `baseUrl`
    // and exfiltrate an API key that came from environment variables or CLI flags.
    let safe_file_base_url = if from_cwd && cli_or_env_key.is_some() && file_key.is_none() {
        None
    } else {
        file_cfg.base_url.clone()
    };

    let base_url = normalize_base_url(&pick_str(
        &cli.base_url,
        &["MCX_BASE_URL", "MINICODEX_BASE_URL", "OPENAI_BASE_URL"],
        &safe_file_base_url,
        DEFAULT_BASE_URL,
    ));

    let model = pick_str(
        &cli.model,
        &["MCX_MODEL", "MINICODEX_MODEL"],
        &file_cfg.model,
        DEFAULT_MODEL,
    );
    let api_mode = pick_str(
        &cli.api_mode,
        &["MCX_API_MODE", "MINICODEX_API_MODE"],
        &file_cfg.api_mode,
        DEFAULT_API_MODE,
    )
    .to_ascii_lowercase();
    let raw_effort = non_empty_str(&cli.effort)
        .or_else(|| non_empty_env("MCX_EFFORT"))
        .or_else(|| non_empty_env("MINICODEX_EFFORT"))
        .or_else(|| {
            file_cfg
                .reasoning_effort
                .as_ref()
                .map(|s| s.trim().to_string())
        });
    let reasoning_effort = match raw_effort {
        Some(v) => {
            let low = v.to_ascii_lowercase();
            if low.is_empty() || low == "off" || low == "none" {
                String::new()
            } else {
                low
            }
        }
        None => "medium".to_string(),
    };

    let max_steps = cli
        .max_steps
        .or(file_cfg.max_steps)
        .unwrap_or(DEFAULT_MAX_STEPS);

    let shell_timeout_ms = file_cfg
        .shell_timeout_ms
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_SHELL_TIMEOUT_MS);

    let shell_output_chars = file_cfg
        .shell_output_chars
        .filter(|&n| n >= 4_000)
        .unwrap_or(DEFAULT_SHELL_OUTPUT_CHARS);

    let idle_timeout_ms = non_empty_env("MINICODEX_IDLE_TIMEOUT_MS")
        .and_then(|v| v.parse::<u64>().ok())
        .or(file_cfg.idle_timeout_ms)
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_IDLE_TIMEOUT_MS);

    let context_window = cli
        .context_window
        .or(file_cfg.context_window)
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW);

    let stream = if cli.no_stream {
        false
    } else {
        parse_bool_env("MINICODEX_STREAM")
            .or(file_cfg.stream)
            .unwrap_or(true)
    };

    let mouse_scroll = parse_bool_env("MINICODEX_MOUSE_SCROLL")
        .or(file_cfg.mouse_scroll)
        .unwrap_or(true);

    let approval_mode = if cli.yolo {
        ApprovalMode::Yolo
    } else {
        non_empty_str(&cli.approval_mode)
            .and_then(|s| ApprovalMode::parse(&s))
            .or_else(|| non_empty_env("MCX_APPROVAL").and_then(|s| ApprovalMode::parse(&s)))
            .or_else(|| {
                non_empty_str(&file_cfg.approval_mode).and_then(|s| ApprovalMode::parse(&s))
            })
            .unwrap_or(ApprovalMode::Ask)
    };

    let computer_mode = non_empty_str(&cli.computer_mode)
        .and_then(|s| ComputerMode::parse(&s))
        .or_else(|| non_empty_env("MCX_COMPUTER").and_then(|s| ComputerMode::parse(&s)))
        .or_else(|| non_empty_str(&file_cfg.computer_mode).and_then(|s| ComputerMode::parse(&s)))
        .unwrap_or(ComputerMode::Ask);

    let computer_deny_processes = file_cfg
        .computer_deny_processes
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let subagent_model = non_empty_env("MCX_SUBAGENT_MODEL")
        .or_else(|| non_empty_str(&file_cfg.subagent_model));
    let subagent_effort = non_empty_env("MCX_SUBAGENT_EFFORT")
        .or_else(|| non_empty_str(&file_cfg.subagent_effort))
        .map(|s| s.to_ascii_lowercase());

    Config {
        base_url,
        api_key,
        model,
        api_mode,
        reasoning_effort,
        max_steps,
        shell_timeout_ms,
        shell_output_chars,
        idle_timeout_ms,
        context_window,
        stream,
        mouse_scroll,
        approval_mode,
        computer_mode,
        computer_deny_processes,
        subagent_model,
        subagent_effort,
        config_path,
        has_explicit_key,
    }
}

/// Patch the active config file (or create `~/.minicodex/minicodex.json` if none exists),
/// preserving any extra unknown fields in the existing JSON.
pub fn save_user_config(
    cfg: &mut Config,
    patch: &Map<String, Value>,
    home_dir: Option<&Path>,
) -> io::Result<PathBuf> {
    let target = cfg
        .config_path
        .clone()
        .unwrap_or_else(|| default_new_config_path(home_dir));

    write_config_patch(&target, patch)?;
    cfg.config_path = Some(target.clone());
    Ok(target)
}

fn build_full_config_patch(cfg: &Config) -> Map<String, Value> {
    let mut patch = Map::new();
    patch.insert("baseUrl".into(), Value::String(cfg.base_url.clone()));
    patch.insert("apiKey".into(), Value::String(cfg.api_key.clone()));
    patch.insert("model".into(), Value::String(cfg.model.clone()));
    patch.insert("apiMode".into(), Value::String(cfg.api_mode.clone()));
    patch.insert(
        "reasoningEffort".into(),
        Value::String(cfg.reasoning_effort.clone()),
    );
    patch.insert("maxSteps".into(), Value::from(cfg.max_steps));
    patch.insert("shellTimeoutMs".into(), Value::from(cfg.shell_timeout_ms));
    patch.insert("contextWindow".into(), Value::from(cfg.context_window));
    patch.insert("stream".into(), Value::Bool(cfg.stream));
    patch.insert(
        "approvalMode".into(),
        Value::String(cfg.approval_mode.as_str().to_string()),
    );
    patch.insert(
        "computerMode".into(),
        Value::String(cfg.computer_mode.as_str().to_string()),
    );
    patch
}

/// Write a complete `Config` object to disk (active config or global default).
pub fn save_full_config(cfg: &mut Config, home_dir: Option<&Path>) -> io::Result<PathBuf> {
    let patch = build_full_config_patch(cfg);
    save_user_config(cfg, &patch, home_dir)
}

/// Write a complete `Config` object to the user's global config file (never into a repo-local
/// `<cwd>/minicodex.json`), used by the interactive setup wizard so API keys never leak into repos.
pub fn save_global_full_config(cfg: &mut Config, home_dir: Option<&Path>) -> io::Result<PathBuf> {
    let patch = build_full_config_patch(cfg);
    let saved = save_global_config(&patch, home_dir)?;
    cfg.config_path = Some(saved.clone());
    Ok(saved)
}

/// Candidate inspection status for `--show-config` diagnostics.
#[derive(Debug, Clone)]
pub enum CandidateState {
    Missing,
    Valid,
    InvalidJson(String),
}

/// Inspect all candidate config paths in priority order (detects BOM/JSON syntax errors).
pub fn inspect_config_candidates(
    cwd: &Path,
    exe_dir: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<(PathBuf, CandidateState)> {
    config_candidates(cwd, exe_dir, home_dir)
        .into_iter()
        .map(|p| {
            let state = if !p.is_file() {
                CandidateState::Missing
            } else {
                match fs::read_to_string(&p) {
                    Ok(raw) => match serde_json::from_str::<FileConfig>(
                        raw.trim_start_matches('\u{feff}'),
                    ) {
                        Ok(_) => CandidateState::Valid,
                        Err(e) => CandidateState::InvalidJson(e.to_string()),
                    },
                    Err(e) => CandidateState::InvalidJson(e.to_string()),
                }
            };
            (p, state)
        })
        .collect()
}

/// Persist explicitly provided CLI configuration flags into the user's global config file
/// (`~/.minicodex/minicodex.json`, or `~/.minicodex.json` if that legacy file exists).
/// Returns `Ok(None)` when no config-related CLI flags were provided.
pub fn save_global_cli_overrides(
    cli: &CliOverrides,
    home_dir: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
    let target = global_config_path(home_dir);
    let existing = fs::read_to_string(&target)
        .ok()
        .and_then(|raw| serde_json::from_str::<FileConfig>(raw.trim_start_matches('\u{feff}')).ok());

    let mut patch = Map::new();
    let mut normalized_url: Option<String> = None;

    if let Some(url) = non_empty_str(&cli.base_url) {
        let norm = normalize_base_url(&url);
        if !norm.is_empty() {
            patch.insert("baseUrl".into(), Value::String(norm.clone()));
            normalized_url = Some(norm);
        }
    }
    if let Some(key) = non_empty_str(&cli.api_key) {
        patch.insert("apiKey".into(), Value::String(key));
    }
    if let Some(model) = non_empty_str(&cli.model) {
        patch.insert("model".into(), Value::String(model));
    } else if let Some(ref norm_url) = normalized_url {
        let existing_model = existing
            .as_ref()
            .and_then(|e| non_empty_str(&e.model));
        let should_infer = match existing_model.as_deref() {
            None => true,
            Some(m) => m == DEFAULT_MODEL && !is_local_default_url(norm_url),
        };
        if should_infer {
            if let Some(inferred) = infer_default_model_for_url(norm_url) {
                patch.insert("model".into(), Value::String(inferred.to_string()));
            }
        }
    }
    if let Some(mode) = non_empty_str(&cli.api_mode) {
        patch.insert("apiMode".into(), Value::String(mode.to_ascii_lowercase()));
    }
    if let Some(effort) = non_empty_str(&cli.effort) {
        let eff = effort.to_ascii_lowercase();
        let val = if eff == "off" || eff == "none" {
            String::new()
        } else {
            eff
        };
        patch.insert("reasoningEffort".into(), Value::String(val));
    }
    if let Some(steps) = cli.max_steps {
        patch.insert("maxSteps".into(), Value::from(steps));
    }
    if let Some(ctx) = cli.context_window.filter(|&n| n > 0) {
        patch.insert("contextWindow".into(), Value::from(ctx));
    }
    if cli.no_stream {
        patch.insert("stream".into(), Value::Bool(false));
    }
    if cli.yolo {
        patch.insert("approvalMode".into(), Value::String("yolo".to_string()));
    } else if let Some(am) = non_empty_str(&cli.approval_mode).and_then(|s| ApprovalMode::parse(&s))
    {
        patch.insert("approvalMode".into(), Value::String(am.as_str().to_string()));
    }
    if let Some(cm) = non_empty_str(&cli.computer_mode).and_then(|s| ComputerMode::parse(&s)) {
        patch.insert("computerMode".into(), Value::String(cm.as_str().to_string()));
    }

    if patch.is_empty() {
        return Ok(None);
    }

    if existing.is_none() {
        patch
            .entry("apiMode".to_string())
            .or_insert_with(|| Value::String(DEFAULT_API_MODE.to_string()));
        patch
            .entry("maxSteps".to_string())
            .or_insert_with(|| Value::from(DEFAULT_MAX_STEPS));
    }

    write_config_patch(&target, &patch)?;
    Ok(Some(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("mcx-cfg-{}-{}", tag, nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_home_requires_wizard_and_uses_defaults() {
        let cwd = temp_dir("empty-cwd");
        let home = temp_dir("empty-home");
        let cfg = load_config(&CliOverrides::default(), &cwd, None, Some(&home));
        assert!(cfg.needs_wizard());
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert_eq!(cfg.model, DEFAULT_MODEL);
        assert_eq!(cfg.max_steps, 0);
        assert_eq!(cfg.shell_timeout_ms, 180_000);
        assert!(cfg.stream);
        let _ = fs::remove_dir_all(cwd);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn loads_legacy_and_spec_home_configs_and_cwd_override() {
        let cwd = temp_dir("prio-cwd");
        let home = temp_dir("prio-home");

        // 1. SPEC path ~/.minicodex/minicodex.json
        let spec_dir = home.join(".minicodex");
        fs::create_dir_all(&spec_dir).unwrap();
        fs::write(
            spec_dir.join("minicodex.json"),
            r#"{"baseUrl":"https://spec.example/v1/","apiKey":"sk-spec","model":"m-spec","contextWindow":500000}"#,
        )
        .unwrap();
        let cfg = load_config(&CliOverrides::default(), &cwd, None, Some(&home));
        assert!(!cfg.needs_wizard());
        assert_eq!(cfg.base_url, "https://spec.example/v1");
        assert_eq!(cfg.api_key, "sk-spec");
        assert_eq!(cfg.model, "m-spec");
        assert_eq!(cfg.context_window, 500_000);

        // 2. Legacy path ~/.minicodex.json takes priority over spec path
        fs::write(
            home.join(".minicodex.json"),
            r#"{"apiKey":"sk-legacy","model":"m-legacy"}"#,
        )
        .unwrap();
        let cfg = load_config(&CliOverrides::default(), &cwd, None, Some(&home));
        assert_eq!(cfg.api_key, "sk-legacy");
        assert_eq!(cfg.model, "m-legacy");

        // 3. CWD minicodex.json takes priority over home
        fs::write(
            cwd.join("minicodex.json"),
            r#"{"apiKey":"sk-cwd","model":"m-cwd"}"#,
        )
        .unwrap();
        let cfg = load_config(&CliOverrides::default(), &cwd, None, Some(&home));
        assert_eq!(cfg.api_key, "sk-cwd");

        // 4. CLI overrides beat everything
        let cli = CliOverrides {
            api_key: Some("sk-cli".into()),
            model: Some("m-cli".into()),
            no_stream: true,
            ..Default::default()
        };
        let cfg = load_config(&cli, &cwd, None, Some(&home));
        assert_eq!(cfg.api_key, "sk-cli");
        assert_eq!(cfg.model, "m-cli");
        assert!(!cfg.stream);

        let _ = fs::remove_dir_all(cwd);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn save_full_config_writes_exact_js_field_names() {
        let home = temp_dir("save-home");
        let mut cfg = load_config(&CliOverrides::default(), &home, None, Some(&home));
        cfg.base_url = "https://api.example.com/v1".into();
        cfg.api_key = "sk-test-123".into();
        cfg.model = "deepseek-chat".into();

        let saved = save_full_config(&mut cfg, Some(&home)).unwrap();
        assert_eq!(saved, home.join(".mcx").join("mcx.json"));

        let raw = fs::read_to_string(&saved).unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["baseUrl"], "https://api.example.com/v1");
        assert_eq!(v["apiKey"], "sk-test-123");
        assert_eq!(v["model"], "deepseek-chat");
        assert_eq!(v["apiMode"], "chat");
        assert_eq!(v["maxSteps"], 0);
        assert_eq!(v["shellTimeoutMs"], 180000);
        assert_eq!(v["stream"], true);

        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn parse_bool_str_uses_strict_whitelist() {
        assert_eq!(parse_bool_str("1"), Some(true));
        assert_eq!(parse_bool_str("true"), Some(true));
        assert_eq!(parse_bool_str("YES"), Some(true));
        assert_eq!(parse_bool_str("On"), Some(true));
        assert_eq!(parse_bool_str("0"), Some(false));
        assert_eq!(parse_bool_str("false"), Some(false));
        assert_eq!(parse_bool_str("off"), Some(false));
        assert_eq!(parse_bool_str("no"), Some(false));
        assert_eq!(parse_bool_str("   "), None);
    }

    #[test]
    fn loads_utf8_bom_and_snake_case_agent_written_config() {
        let cwd = temp_dir("bom-cwd");
        let home = temp_dir("bom-home");
        let spec_dir = home.join(".minicodex");
        fs::create_dir_all(&spec_dir).unwrap();
        // Simulate Windows PowerShell 5.1 Out-File -Encoding utf8 (UTF-8 BOM) + snake_case keys
        let content = "\u{feff}{\"base_url\":\"https://api.deepseek.com/v1/chat/completions\",\"api_key\":\"sk-ds-test-9999\",\"model\":\"deepseek-chat\",\"api_mode\":\"chat\",\"context_window\":64000}";
        fs::write(spec_dir.join("minicodex.json"), content).unwrap();

        let cfg = load_config(&CliOverrides::default(), &cwd, None, Some(&home));
        assert!(!cfg.needs_wizard());
        assert_eq!(cfg.base_url, "https://api.deepseek.com/v1");
        assert_eq!(cfg.api_key, "sk-ds-test-9999");
        assert_eq!(cfg.model, "deepseek-chat");
        assert_eq!(cfg.context_window, 64_000);

        let _ = fs::remove_dir_all(cwd);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn normalizes_base_url_and_infers_provider_models() {
        assert_eq!(
            normalize_base_url("  https://api.openai.com/v1/chat/completions/ "),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1/responses"),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://open.bigmodel.cn/api/paas/v4/"),
            "https://open.bigmodel.cn/api/paas/v4"
        );
        assert_eq!(
            infer_default_model_for_url("https://api.deepseek.com/v1"),
            Some("deepseek-chat")
        );
        assert_eq!(
            infer_default_model_for_url("https://generativelanguage.googleapis.com/v1beta/openai"),
            Some("gemini-2.5-pro")
        );
        assert_eq!(
            infer_default_model_for_url("https://my-custom-relay.example/v1"),
            None
        );
        assert_eq!(mask_api_key(""), "(empty)");
        assert_eq!(mask_api_key("sk-short"), "sk***");
        assert_eq!(mask_api_key("sk-1234567890abcd"), "sk-123…abcd");
    }

    #[test]
    fn default_reasoning_effort_is_medium_unless_explicitly_off() {
        let dir = std::env::temp_dir().join(format!("mcx-cfg-eff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = load_config(&CliOverrides::default(), &dir, None, Some(&dir));
        assert_eq!(cfg.reasoning_effort, "medium");

        let off_cli = CliOverrides {
            effort: Some("off".into()),
            ..Default::default()
        };
        let cfg_off = load_config(&off_cli, &dir, None, Some(&dir));
        assert_eq!(cfg_off.reasoning_effort, "");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
