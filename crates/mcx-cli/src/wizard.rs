//! First-run / `--setup` interactive configuration wizard.
//!
//! Designed to work smoothly for users WITHOUT a local gateway: offers built-in presets for
//! major OpenAI-compatible providers (OpenAI, DeepSeek, OpenRouter, Gemini, SiliconFlow, GLM,
//! DashScope, Kimi) as well as arbitrary custom relays, probes `GET {baseUrl}/models`, and
//! saves cleanly to global `~/.minicodex/minicodex.json`.

use mcx_core::config::{
    infer_default_model_for_url, is_local_default_url, mask_api_key, normalize_base_url,
    save_global_full_config, Config, DEFAULT_MODEL, PROVIDER_PRESETS,
};
use mcx_gw::fetch_models;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Debug, PartialEq, Eq)]
pub enum WizardOutcome {
    Completed,
    Cancelled,
}

async fn prompt_line(
    reader: &mut BufReader<tokio::io::Stdin>,
    prompt: &str,
) -> io::Result<Option<String>> {
    print!("{}", prompt);
    io::stdout().flush()?;

    let mut line = String::new();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            println!("\n已取消配置。");
            Ok(None)
        }
        res = reader.read_line(&mut line) => {
            let n = res?;
            if n == 0 {
                println!("\n输入结束，已取消配置。");
                Ok(None)
            } else {
                Ok(Some(line.trim().to_string()))
            }
        }
    }
}

pub async fn run_first_run_wizard(
    cfg: &mut Config,
    home_dir: Option<&Path>,
) -> io::Result<WizardOutcome> {
    println!();
    println!("=== {} 配置向导 ===", mcx_core::VERSION_STRING);
    println!("支持直连任意 OpenAI 兼容接口（无需本地网关），随时按 Ctrl+C 退出。\n");

    let mut reader = BufReader::new(tokio::io::stdin());

    // 1. Provider / Base URL
    println!("1) 选择服务商编号，或直接粘贴你的接口地址 Base URL（支持中转站/本地网关）：");
    for (idx, p) in PROVIDER_PRESETS.iter().enumerate() {
        println!("   [{}] {:<26} {}", idx + 1, p.name, p.base_url);
    }
    println!("   [自定义] 直接粘贴完整 URL（例：https://你的中转站/v1 或 http://127.0.0.1:11434/v1）");

    let has_existing_url = !cfg.base_url.trim().is_empty() && !is_local_default_url(&cfg.base_url);
    let url_prompt = if has_existing_url {
        format!(
            "\n   请输入编号 1-{} 或完整 URL [回车保持: {}]: ",
            PROVIDER_PRESETS.len(),
            cfg.base_url
        )
    } else {
        format!(
            "\n   请输入编号 1-{} 或完整 URL: ",
            PROVIDER_PRESETS.len()
        )
    };

    let (base_url, preset_model) = loop {
        let Some(url_in) = prompt_line(&mut reader, &url_prompt).await? else {
            return Ok(WizardOutcome::Cancelled);
        };
        if url_in.is_empty() {
            if has_existing_url {
                let norm = normalize_base_url(&cfg.base_url);
                let inferred = infer_default_model_for_url(&norm);
                break (norm, inferred);
            }
            println!(
                "   请输入 1-{} 选择服务商，或直接粘贴 http(s):// 开头的接口地址。",
                PROVIDER_PRESETS.len()
            );
            continue;
        }
        if let Ok(idx) = url_in.parse::<usize>() {
            if idx >= 1 && idx <= PROVIDER_PRESETS.len() {
                let p = PROVIDER_PRESETS[idx - 1];
                println!("   已选择：{} ({})", p.name, p.base_url);
                break (p.base_url.to_string(), Some(p.default_model));
            }
        }
        let norm = normalize_base_url(&url_in);
        if norm.starts_with("http://") || norm.starts_with("https://") {
            let inferred = infer_default_model_for_url(&norm);
            break (norm, inferred);
        }
        println!(
            "   输入无效：请输入 1-{}，或粘贴以 http:// / https:// 开头的完整地址。",
            PROVIDER_PRESETS.len()
        );
    };

    // 2. API Key
    let has_existing_key = !cfg.api_key.trim().is_empty();
    let key_prompt = if has_existing_key {
        format!(
            "\n2) API Key [回车保持当前: {}]: ",
            mask_api_key(&cfg.api_key)
        )
    } else {
        "\n2) API Key（必填）: ".to_string()
    };
    let api_key = loop {
        let Some(key_in) = prompt_line(&mut reader, &key_prompt).await? else {
            return Ok(WizardOutcome::Cancelled);
        };
        if !key_in.is_empty() {
            break key_in;
        }
        if has_existing_key {
            break cfg.api_key.clone();
        }
        println!("   API Key 不能为空，请重新输入（或按 Ctrl+C 退出）。");
    };

    // 3. Query GET {baseUrl}/models
    println!("\n正在从 {}/models 拉取模型列表...", base_url);
    let models = match fetch_models(&base_url, &api_key, Duration::from_secs(8)).await {
        Ok(list) if !list.is_empty() => {
            println!("找到 {} 个可用模型：", list.len());
            for (idx, m) in list.iter().take(20).enumerate() {
                if m.context > 0 {
                    println!("  {:>2}. {}  ({}k)", idx + 1, m.id, m.context / 1000);
                } else {
                    println!("  {:>2}. {}", idx + 1, m.id);
                }
            }
            if list.len() > 20 {
                println!("  ... 共 {} 个（也可直接输入完整模型名）", list.len());
            }
            list
        }
        Ok(_) => {
            println!("接口返回了空模型列表，请手动输入模型名称。");
            Vec::new()
        }
        Err(err) => {
            println!(
                "未能拉取模型列表（{}），不影响使用，请直接输入模型名称。",
                err
            );
            Vec::new()
        }
    };

    let existing_model_usable =
        !cfg.model.trim().is_empty() && (cfg.model != DEFAULT_MODEL || is_local_default_url(&base_url));
    let fallback_model = preset_model
        .or_else(|| infer_default_model_for_url(&base_url))
        .or_else(|| existing_model_usable.then_some(cfg.model.as_str()))
        .unwrap_or("gpt-4.1");

    let default_model = models
        .first()
        .map(|m| m.id.as_str())
        .unwrap_or(fallback_model);

    let prompt = if models.is_empty() {
        format!("\n3) 模型名称 [默认: {}]: ", default_model)
    } else {
        format!("\n3) 输入序号或模型名称 [默认 1: {}]: ", default_model)
    };
    let Some(model_in) = prompt_line(&mut reader, &prompt).await? else {
        return Ok(WizardOutcome::Cancelled);
    };

    let (chosen_model, chosen_ctx) = if model_in.is_empty() {
        (
            default_model.to_string(),
            models.first().map(|m| m.context).unwrap_or(0),
        )
    } else if let Ok(idx) = model_in.parse::<usize>() {
        if idx >= 1 && idx <= models.len() {
            let m = &models[idx - 1];
            (m.id.clone(), m.context)
        } else {
            (model_in, 0)
        }
    } else {
        let ctx = models
            .iter()
            .find(|m| m.id == model_in)
            .map(|m| m.context)
            .unwrap_or(0);
        (model_in, ctx)
    };

    cfg.base_url = base_url;
    cfg.api_key = api_key;
    cfg.model = chosen_model;
    if chosen_ctx > 0 {
        cfg.context_window = chosen_ctx;
    }
    cfg.has_explicit_key = true;

    let saved_path = save_global_full_config(cfg, home_dir)?;
    println!("\n配置已保存到：{}", saved_path.display());
    println!(
        "当前配置：{} · {} · Key {}\n",
        cfg.model,
        cfg.base_url,
        mask_api_key(&cfg.api_key)
    );

    Ok(WizardOutcome::Completed)
}
