//! Gateway HTTP and SSE streaming client for MCX RUST.
//!
//! Pure network/protocol layer — must never depend on `mcx-tui` or `mcx-win`.

pub mod client;
pub mod models;
pub mod sse;
pub mod types;

pub use client::{call_gateway, call_gateway_with_reasoning, StreamDelta};
pub use models::{fetch_models, parse_models_json, ModelInfo};
pub use sse::{SseEvent, SseParser};
pub use types::{
    extract_inline_tool_calls, finalize_reply, normalize_tool_calls, ContentPart, GatewayError,
    GatewayReply, GatewayRequestConfig, ImageUrlPart, Message, ToolCall, ToolCallFunction, Usage,
    UserContent, KNOWN_TOOLS,
};

use std::time::Duration;
use tokio::sync::watch;

pub fn crate_name() -> &'static str {
    "mcx-gw"
}

/// Classify reqwest transport errors into concise, actionable categories.
fn classify_fetch_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        format!("timeout: {}", e)
    } else if e.is_connect() {
        let msg = e.to_string();
        let low = msg.to_ascii_lowercase();
        if low.contains("dns") || low.contains("resolve") || low.contains("lookup") {
            format!("DNS 解析失败: {}", msg)
        } else {
            format!("连接失败: {}", msg)
        }
    } else {
        e.to_string()
    }
}

async fn sleep_or_cancel(dur: Duration, cancel: &mut Option<&mut watch::Receiver<bool>>) -> bool {
    if let Some(rx) = cancel.as_deref_mut() {
        if *rx.borrow() {
            return true;
        }
        tokio::select! {
            biased;
            _ = client::wait_cancel(rx) => true,
            _ = tokio::time::sleep(dur) => false,
        }
    } else {
        tokio::time::sleep(dur).await;
        false
    }
}

/// Simple HTTP(S) GET helper used by `web_fetch` so `mcx-core` stays free of direct HTTP client deps.
/// Includes standard browser headers and up to 2 short-backoff retries on transport/timeout/429/5xx.
pub async fn fetch_url(
    url: &str,
    timeout: Duration,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<(u16, String, String), String> {
    const MAX_RETRIES: usize = 2;
    const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

    let mut last_err = String::new();
    for attempt in 0..=MAX_RETRIES {
        if let Some(rx) = cancel.as_deref() {
            if *rx.borrow() {
                return Err("请求已中止".to_string());
            }
        }
        let req = client::shared_client()
            .get(url)
            .timeout(timeout)
            .header(reqwest::header::USER_AGENT, BROWSER_UA)
            .header(
                reqwest::header::ACCEPT,
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(reqwest::header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8");

        let send_res = if let Some(rx) = cancel.as_deref_mut() {
            tokio::select! {
                biased;
                _ = client::wait_cancel(rx) => return Err("请求已中止".to_string()),
                r = req.send() => r,
            }
        } else {
            req.send().await
        };

        let resp = match send_res {
            Ok(r) => r,
            Err(e) => {
                last_err = classify_fetch_error(&e);
                if attempt < MAX_RETRIES {
                    let backoff = Duration::from_millis(350 * (attempt as u64 + 1));
                    if sleep_or_cancel(backoff, &mut cancel).await {
                        return Err("请求已中止".to_string());
                    }
                    continue;
                }
                return Err(last_err);
            }
        };

        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if (status == 429 || status >= 500) && attempt < MAX_RETRIES {
            let backoff = Duration::from_millis(400 * (attempt as u64 + 1));
            if sleep_or_cancel(backoff, &mut cancel).await {
                return Err("请求已中止".to_string());
            }
            continue;
        }

        let body_res = if let Some(rx) = cancel.as_deref_mut() {
            if *rx.borrow() {
                return Err("请求已中止".to_string());
            }
            tokio::select! {
                biased;
                _ = client::wait_cancel(rx) => return Err("请求已中止".to_string()),
                b = resp.text() => b,
            }
        } else {
            resp.text().await
        };

        match body_res {
            Ok(body) => return Ok((status, content_type, body)),
            Err(e) => {
                last_err = classify_fetch_error(&e);
                if attempt < MAX_RETRIES {
                    let backoff = Duration::from_millis(350 * (attempt as u64 + 1));
                    if sleep_or_cancel(backoff, &mut cancel).await {
                        return Err("请求已中止".to_string());
                    }
                    continue;
                }
                return Err(last_err);
            }
        }
    }

    Err(if last_err.is_empty() {
        "未知网络错误".to_string()
    } else {
        last_err
    })
}
