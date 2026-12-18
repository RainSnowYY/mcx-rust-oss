//! Gateway HTTP + SSE client supporting both `/chat/completions` and `/responses`,
//! with idle-chunk timeout, cancellation, and retry matching JS `minicodex.mjs`.

use crate::sse::{SseEvent, SseParser};
use crate::types::{
    finalize_reply, ContentPart, GatewayError, GatewayReply, GatewayRequestConfig, Message,
    ToolCall, ToolCallFunction, Usage, UserContent,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::watch;

const MAX_STREAM_TOOL_CALL_INDEX: usize = 256;
const MAX_RAW_ERROR_BYTES: usize = 8192;

/// Streaming chunk kind emitted by [`call_gateway_with_reasoning`].
/// Using a single callback avoids Rust double-`&mut` borrow conflicts when callers
/// route both text and reasoning deltas into the same sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDelta<'a> {
    Text(&'a str),
    Reasoning(&'a str),
}

type UnsupportedFeatureSet = Mutex<HashSet<(String, String, &'static str)>>;

/// Gateways that returned HTTP 400 when optional fields (`stream_options`, `prompt_cache_key`,
/// or `cache_control`) were sent. Keyed by `(base_url, model, feature)` and committed only
/// after the degraded retry succeeds.
fn unsupported_features() -> &'static UnsupportedFeatureSet {
    static SET: OnceLock<UnsupportedFeatureSet> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn feature_disabled(base_url: &str, model: &str, feat: &'static str) -> bool {
    let key = (
        base_url.trim_end_matches('/').to_string(),
        model.to_string(),
        feat,
    );
    unsupported_features()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key)
}

fn disable_feature(base_url: &str, model: &str, feat: &'static str) {
    let key = (
        base_url.trim_end_matches('/').to_string(),
        model.to_string(),
        feat,
    );
    unsupported_features()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key);
}

/// Zero-pollution request projection: attaches Anthropic `cache_control: {"type": "ephemeral"}`
/// on the system prompt for Claude models without mutating the authoritative `messages` history.
fn project_claude_cached_messages(messages: &[Message]) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len());
    let mut marked = false;
    for m in messages {
        if !marked {
            if let Message::System { content } = m {
                marked = true;
                out.push(json!({
                    "role": "system",
                    "content": [{
                        "type": "text",
                        "text": content,
                        "cache_control": { "type": "ephemeral" }
                    }]
                }));
                continue;
            }
        }
        out.push(serde_json::to_value(m).unwrap_or(Value::Null));
    }
    out
}

#[derive(Deserialize, Default)]
struct RawTokenDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
}

#[derive(Deserialize, Default)]
struct RawUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<RawTokenDetails>,
    #[serde(default)]
    input_tokens_details: Option<RawTokenDetails>,
}

impl RawUsage {
    fn into_usage(self) -> Option<Usage> {
        let prompt_tokens = self.prompt_tokens.or(self.input_tokens).unwrap_or(0);
        let completion_tokens = self.completion_tokens.or(self.output_tokens).unwrap_or(0);
        let cached_tokens = self
            .prompt_tokens_details
            .and_then(|d| d.cached_tokens)
            .or_else(|| self.input_tokens_details.and_then(|d| d.cached_tokens))
            .or(self.prompt_cache_hit_tokens)
            .or(self.cache_read_input_tokens)
            .unwrap_or(0);
        if prompt_tokens == 0 && completion_tokens == 0 && cached_tokens == 0 {
            None
        } else {
            Some(Usage {
                prompt_tokens,
                cached_tokens,
                completion_tokens,
            })
        }
    }
}

fn parse_usage_value(val: Option<&Value>) -> Option<Usage> {
    let v = val.filter(|v| !v.is_null())?;
    serde_json::from_value::<RawUsage>(v.clone())
        .ok()
        .and_then(RawUsage::into_usage)
}

#[derive(Deserialize, Default)]
struct StreamChunk {
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    choices: Vec<StreamChoice>,
    #[serde(default)]
    usage: Option<RawUsage>,
}

#[derive(Deserialize, Default)]
struct StreamChoice {
    #[serde(default)]
    delta: Option<RawStreamDelta>,
    #[serde(default)]
    message: Option<ChatMessage>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawStreamDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<StreamToolCall>,
}

#[derive(Deserialize, Default)]
struct StreamToolCall {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<StreamToolCallFunc>,
}

#[derive(Deserialize, Default)]
struct StreamToolCallFunc {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Deserialize, Default)]
struct ChatMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCall>>,
}

/// Shared HTTP client with connection pooling and TLS session reuse across gateway calls.
pub(crate) fn shared_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .pool_max_idle_per_host(8)
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .expect("init reqwest client")
    })
}

fn is_sse(res: &reqwest::Response) -> bool {
    res.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().contains("text/event-stream"))
        .unwrap_or(false)
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn format_stream_err(err_val: &Value) -> GatewayError {
    if let Some(msg) = err_val
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return GatewayError::new(format!("网关流式报错：{}", truncate_chars(msg, 300)));
    }
    let raw = serde_json::to_string(err_val).unwrap_or_else(|_| err_val.to_string());
    GatewayError::new(format!("网关流式报错：{}", truncate_chars(&raw, 300)))
}

fn diagnose_empty_or_raw_sse(raw_buf: &[u8]) -> GatewayError {
    let raw = String::from_utf8_lossy(raw_buf);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return GatewayError::new("网关返回空 SSE 流");
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
            return format_stream_err(err);
        }
        return GatewayError::new(format!(
            "网关返回非 SSE JSON 响应：{}",
            truncate_chars(trimmed, 300)
        ));
    }
    GatewayError::new(format!(
        "网关返回无效 SSE 响应：{}",
        truncate_chars(trimmed, 300)
    ))
}

/// Resolves only when the cancellation flag explicitly becomes `true`.
/// Ignores spurious `false` updates and stays pending if the sender is dropped.
pub(crate) async fn wait_cancel(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn await_with_idle_and_cancel<F, T>(
    fut: F,
    idle_ms: u64,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<T, GatewayError>
where
    F: std::future::Future<Output = T>,
{
    let timeout_dur = if idle_ms > 0 {
        Duration::from_millis(idle_ms)
    } else {
        Duration::from_secs(3600 * 24)
    };

    if let Some(rx) = cancel {
        if *rx.borrow() {
            return Err(GatewayError::aborted());
        }
        tokio::select! {
            biased;
            _ = wait_cancel(rx) => Err(GatewayError::aborted()),
            res = fut => Ok(res),
            _ = tokio::time::sleep(timeout_dur) => {
                Err(GatewayError::new(format!(
                    "网关响应空闲超时（{}s）",
                    (idle_ms + 500) / 1000
                )))
            }
        }
    } else {
        tokio::select! {
            res = fut => Ok(res),
            _ = tokio::time::sleep(timeout_dur) => {
                Err(GatewayError::new(format!(
                    "网关响应空闲超时（{}s）",
                    (idle_ms + 500) / 1000
                )))
            }
        }
    }
}

fn parse_retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let secs = if let Ok(n) = raw.parse::<u64>() {
        n
    } else if let Ok(f) = raw.parse::<f64>() {
        if f.is_finite() && f >= 0.0 {
            f.ceil() as u64
        } else {
            return None;
        }
    } else {
        return None;
    };
    Some(secs.min(15))
}

async fn post_gateway(
    client: &reqwest::Client,
    cfg: &GatewayRequestConfig,
    endpoint: &str,
    payload: &Value,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<reqwest::Response, GatewayError> {
    let url = format!("{}/{}", cfg.base_url.trim_end_matches('/'), endpoint);
    let req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .bearer_auth(&cfg.api_key)
        .json(payload);

    let res = await_with_idle_and_cancel(req.send(), cfg.idle_timeout_ms, cancel)
        .await?
        .map_err(|e| GatewayError::new(format!("网关连接失败：{}", e)))?;

    let status = res.status();
    if !status.is_success() {
        let code = status.as_u16();
        let retry_after = if code == 429 {
            parse_retry_after_secs(res.headers())
        } else {
            None
        };
        let body = res.text().await.unwrap_or_default();
        return Err(GatewayError::with_status(
            code,
            format!("网关返回 {}: {}", code, truncate_chars(&body, 300)),
        )
        .with_retry_after(retry_after));
    }
    Ok(res)
}

async fn call_chat<F>(
    client: &reqwest::Client,
    cfg: &GatewayRequestConfig,
    messages: &[Message],
    tools: Option<&[Value]>,
    mut on_delta: F,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<GatewayReply, GatewayError>
where
    F: FnMut(StreamDelta<'_>),
{
    let is_claude = cfg.model.to_ascii_lowercase().contains("claude");
    let use_claude_cache =
        is_claude && !feature_disabled(&cfg.base_url, &cfg.model, "cache_control");
    let outgoing_msgs = if use_claude_cache {
        Value::Array(project_claude_cached_messages(messages))
    } else {
        serde_json::to_value(messages).unwrap_or(Value::Array(Vec::new()))
    };
    let mut payload = json!({
        "model": cfg.model,
        "messages": outgoing_msgs,
    });
    if let Some(t) = tools {
        if !t.is_empty() {
            payload["tools"] = Value::Array(t.to_vec());
            payload["tool_choice"] = Value::String("auto".to_string());
        }
    }
    let mut sent_stream_options = false;
    if cfg.stream {
        payload["stream"] = Value::Bool(true);
        if !feature_disabled(&cfg.base_url, &cfg.model, "stream_options") {
            payload["stream_options"] = json!({"include_usage": true});
            sent_stream_options = true;
        }
    }
    let mut sent_cache_key = false;
    if !cfg.session_id.is_empty()
        && !feature_disabled(&cfg.base_url, &cfg.model, "prompt_cache_key")
    {
        payload["prompt_cache_key"] = Value::String(cfg.session_id.clone());
        sent_cache_key = true;
    }
    if !cfg.reasoning_effort.trim().is_empty() {
        payload["reasoning_effort"] = Value::String(cfg.reasoning_effort.clone());
    }

    let mut res = match post_gateway(
        client,
        cfg,
        "chat/completions",
        &payload,
        cancel.as_deref_mut(),
    )
    .await
    {
        Ok(r) => r,
        Err(e)
            if (sent_stream_options || sent_cache_key || use_claude_cache)
                && matches!(e.status, Some(400 | 422)) =>
        {
            if sent_stream_options {
                if let Some(obj) = payload.as_object_mut() {
                    obj.remove("stream_options");
                }
            }
            if sent_cache_key {
                if let Some(obj) = payload.as_object_mut() {
                    obj.remove("prompt_cache_key");
                }
            }
            if use_claude_cache {
                payload["messages"] =
                    serde_json::to_value(messages).unwrap_or(Value::Array(Vec::new()));
            }
            let r = post_gateway(
                client,
                cfg,
                "chat/completions",
                &payload,
                cancel.as_deref_mut(),
            )
            .await?;
            if sent_stream_options {
                disable_feature(&cfg.base_url, &cfg.model, "stream_options");
            }
            if sent_cache_key {
                disable_feature(&cfg.base_url, &cfg.model, "prompt_cache_key");
            }
            if use_claude_cache {
                disable_feature(&cfg.base_url, &cfg.model, "cache_control");
            }
            r
        }
        Err(e) => return Err(e),
    };

    if is_sse(&res) {
        let mut parser = SseParser::new();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut acc: Vec<Option<ToolCall>> = Vec::new();
        let mut usage: Option<Usage> = None;
        let mut saw_any_event = false;
        let mut saw_done = false;
        let mut finish_reason: Option<String> = None;
        let mut raw_buf: Vec<u8> = Vec::new();

        loop {
            let chunk_res =
                await_with_idle_and_cancel(res.chunk(), cfg.idle_timeout_ms, cancel.as_deref_mut())
                    .await?;
            let chunk = chunk_res.map_err(|e| GatewayError::new(format!("流式读取失败：{}", e)))?;
            if let Some(bytes) = &chunk {
                if !saw_any_event && raw_buf.len() < MAX_RAW_ERROR_BYTES {
                    let take = bytes.len().min(MAX_RAW_ERROR_BYTES - raw_buf.len());
                    raw_buf.extend_from_slice(&bytes[..take]);
                }
            }
            let events = match &chunk {
                Some(bytes) => parser.push_bytes(bytes),
                None => parser.finish(),
            };
            let is_eof = chunk.is_none();

            for ev in events {
                match ev {
                    SseEvent::Done => {
                        saw_done = true;
                        break;
                    }
                    SseEvent::Data(val) => {
                        saw_any_event = true;
                        if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
                            return Err(format_stream_err(err));
                        }
                        let Ok(parsed) = serde_json::from_value::<StreamChunk>(val) else {
                            continue;
                        };
                        if let Some(err) = parsed.error.as_ref().filter(|v| !v.is_null()) {
                            return Err(format_stream_err(err));
                        }
                        if let Some(u) = parsed.usage.and_then(RawUsage::into_usage) {
                            usage = Some(u);
                        }
                        let Some(choice) = parsed.choices.into_iter().next() else {
                            continue;
                        };
                        if let Some(fr) = choice.finish_reason.filter(|s| !s.trim().is_empty()) {
                            finish_reason = Some(fr);
                        }
                        let Some(delta) = choice.delta else {
                            continue;
                        };

                        if let Some(rc) = delta.reasoning_content {
                            if !rc.is_empty() {
                                reasoning.push_str(&rc);
                                on_delta(StreamDelta::Reasoning(&rc));
                            }
                        }
                        if let Some(text) = delta.content {
                            if !text.is_empty() {
                                content.push_str(&text);
                                on_delta(StreamDelta::Text(&text));
                            }
                        }
                        for tc in delta.tool_calls {
                            let idx = tc.index;
                            if idx > MAX_STREAM_TOOL_CALL_INDEX {
                                return Err(GatewayError::new(format!(
                                    "流式工具调用索引超出上限（{} > {}）",
                                    idx, MAX_STREAM_TOOL_CALL_INDEX
                                )));
                            }
                            if acc.len() <= idx {
                                acc.resize(idx + 1, None);
                            }
                            let slot = acc[idx].get_or_insert_with(|| ToolCall {
                                id: String::new(),
                                call_type: "function".to_string(),
                                function: ToolCallFunction {
                                    name: String::new(),
                                    arguments: String::new(),
                                },
                            });
                            if let Some(id) = tc.id.filter(|s| !s.is_empty()) {
                                slot.id = id;
                            }
                            if let Some(func) = tc.function {
                                if let Some(name) = func.name.filter(|s| !s.is_empty()) {
                                    if slot.function.name.is_empty() {
                                        slot.function.name = name;
                                    } else if slot.function.name != name {
                                        slot.function.name.push_str(&name);
                                    }
                                }
                                if let Some(args) = func.arguments {
                                    slot.function.arguments.push_str(&args);
                                }
                            }
                        }
                    }
                }
            }

            if is_eof || parser.is_done() {
                break;
            }
        }

        if !saw_any_event && !saw_done {
            return Err(diagnose_empty_or_raw_sse(&raw_buf));
        }
        if !saw_done && finish_reason.is_none() {
            return Err(GatewayError::new("网关流式响应异常中断（未收到结束标记）"));
        }

        let calls: Vec<ToolCall> = acc.into_iter().flatten().collect();
        if finish_reason.as_deref() == Some("length") && !calls.is_empty() {
            return Err(GatewayError::new(
                "模型输出达到长度上限，工具调用参数被截断",
            ));
        }
        let mut reply = finalize_reply(content, calls, reasoning);
        reply.usage = usage;
        return Ok(reply);
    }

    // Non-SSE JSON response
    let body = await_with_idle_and_cancel(res.text(), cfg.idle_timeout_ms, cancel)
        .await?
        .map_err(|e| GatewayError::new(format!("读取响应失败：{}", e)))?;
    let parsed: StreamChunk = serde_json::from_str(&body)
        .map_err(|e| GatewayError::new(format!("网关 JSON 解析失败：{}", e)))?;
    if let Some(err) = parsed.error.as_ref().filter(|v| !v.is_null()) {
        return Err(format_stream_err(err));
    }
    let usage = parsed.usage.and_then(RawUsage::into_usage);
    let Some(choice) = parsed.choices.into_iter().next() else {
        return Err(GatewayError::new("网关返回空响应"));
    };
    let finish_reason = choice.finish_reason;
    let Some(msg) = choice.message else {
        return Err(GatewayError::new("网关返回空响应"));
    };

    let content = msg.content.unwrap_or_default();
    if !content.is_empty() {
        on_delta(StreamDelta::Text(&content));
    }
    let reasoning = msg.reasoning_content.unwrap_or_default();
    let calls = msg.tool_calls.unwrap_or_default();
    if finish_reason.as_deref() == Some("length") && !calls.is_empty() {
        return Err(GatewayError::new(
            "模型输出达到长度上限，工具调用参数被截断",
        ));
    }

    let mut reply = finalize_reply(content, calls, reasoning);
    reply.usage = usage;
    Ok(reply)
}

fn to_responses_content(content: &UserContent) -> Value {
    match content {
        UserContent::Text(s) => Value::String(s.clone()),
        UserContent::Parts(parts) => Value::Array(
            parts
                .iter()
                .map(|part| match part {
                    ContentPart::ImageUrl { image_url } => {
                        let mut obj = json!({
                            "type": "input_image",
                            "image_url": image_url.url,
                        });
                        if let Some(detail) = &image_url.detail {
                            obj["detail"] = Value::String(detail.clone());
                        }
                        obj
                    }
                    ContentPart::Text { text } => json!({
                        "type": "input_text",
                        "text": text,
                    }),
                })
                .collect(),
        ),
    }
}

async fn call_responses<F>(
    client: &reqwest::Client,
    cfg: &GatewayRequestConfig,
    messages: &[Message],
    tools: Option<&[Value]>,
    mut on_delta: F,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<GatewayReply, GatewayError>
where
    F: FnMut(StreamDelta<'_>),
{
    let mut input: Vec<Value> = Vec::new();
    let mut instructions = String::new();

    for m in messages {
        match m {
            Message::System { content } => {
                if instructions.is_empty() {
                    instructions = content.clone();
                }
            }
            Message::Tool {
                tool_call_id,
                content,
            } => {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_call_id,
                    "output": content,
                }));
            }
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                if !tool_calls.is_empty() {
                    if !content.is_empty() {
                        input.push(json!({"role": "assistant", "content": content}));
                    }
                    for tc in tool_calls {
                        input.push(json!({
                            "type": "function_call",
                            "call_id": tc.id,
                            "name": tc.function.name,
                            "arguments": tc.function.arguments,
                        }));
                    }
                } else {
                    input.push(json!({
                        "role": "assistant",
                        "content": content,
                    }));
                }
            }
            Message::User { content } => {
                input.push(json!({
                    "role": "user",
                    "content": to_responses_content(content),
                }));
            }
        }
    }

    let mut payload = json!({
        "model": cfg.model,
        "instructions": instructions,
        "input": input,
    });
    if let Some(t) = tools {
        if !t.is_empty() {
            let mapped: Vec<Value> = t
                .iter()
                .filter_map(|item| {
                    let f = item.get("function")?;
                    Some(json!({
                        "type": "function",
                        "name": f.get("name")?,
                        "description": f.get("description").cloned().unwrap_or(Value::String(String::new())),
                        "parameters": f.get("parameters").cloned().unwrap_or_else(|| json!({})),
                    }))
                })
                .collect();
            if !mapped.is_empty() {
                payload["tools"] = Value::Array(mapped);
            }
        }
    }
    if cfg.stream {
        payload["stream"] = Value::Bool(true);
    }
    let mut sent_cache_key = false;
    if !cfg.session_id.is_empty()
        && !feature_disabled(&cfg.base_url, &cfg.model, "prompt_cache_key")
    {
        payload["prompt_cache_key"] = Value::String(cfg.session_id.clone());
        sent_cache_key = true;
    }
    if !cfg.reasoning_effort.trim().is_empty() {
        payload["reasoning"] = json!({"effort": cfg.reasoning_effort});
    }

    let mut res = match post_gateway(client, cfg, "responses", &payload, cancel.as_deref_mut())
        .await
    {
        Ok(r) => r,
        Err(e) if sent_cache_key && matches!(e.status, Some(400 | 422)) => {
            if let Some(obj) = payload.as_object_mut() {
                obj.remove("prompt_cache_key");
            }
            let r = post_gateway(client, cfg, "responses", &payload, cancel.as_deref_mut()).await?;
            disable_feature(&cfg.base_url, &cfg.model, "prompt_cache_key");
            r
        }
        Err(e) => return Err(e),
    };

    let mut out: Vec<Value> = Vec::new();
    let mut streamed_text = String::new();
    let mut usage: Option<Usage> = None;
    let mut response_incomplete = false;

    if is_sse(&res) {
        let mut parser = SseParser::new();
        let mut items: Vec<Value> = Vec::new();
        let mut saw_any_event = false;
        let mut saw_done = false;
        let mut saw_terminal_event = false;
        let mut raw_buf: Vec<u8> = Vec::new();

        loop {
            let chunk_res =
                await_with_idle_and_cancel(res.chunk(), cfg.idle_timeout_ms, cancel.as_deref_mut())
                    .await?;
            let chunk = chunk_res.map_err(|e| GatewayError::new(format!("流式读取失败：{}", e)))?;
            if let Some(bytes) = &chunk {
                if !saw_any_event && raw_buf.len() < MAX_RAW_ERROR_BYTES {
                    let take = bytes.len().min(MAX_RAW_ERROR_BYTES - raw_buf.len());
                    raw_buf.extend_from_slice(&bytes[..take]);
                }
            }
            let events = match &chunk {
                Some(bytes) => parser.push_bytes(bytes),
                None => parser.finish(),
            };
            let is_eof = chunk.is_none();

            for ev in events {
                match ev {
                    SseEvent::Done => {
                        saw_done = true;
                        break;
                    }
                    SseEvent::Data(val) => {
                        saw_any_event = true;
                        if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
                            return Err(format_stream_err(err));
                        }
                        let ty = val.get("type").and_then(Value::as_str).unwrap_or("");
                        if ty == "response.output_text.delta" {
                            if let Some(d) = val.get("delta").and_then(Value::as_str) {
                                if !d.is_empty() {
                                    streamed_text.push_str(d);
                                    on_delta(StreamDelta::Text(d));
                                }
                            }
                        } else if ty == "response.reasoning_summary_text.delta"
                            || ty == "response.reasoning_text.delta"
                        {
                            if let Some(d) = val.get("delta").and_then(Value::as_str) {
                                if !d.is_empty() {
                                    on_delta(StreamDelta::Reasoning(d));
                                }
                            }
                        } else if ty == "response.output_item.done" {
                            if let Some(item) = val.get("item") {
                                items.push(item.clone());
                            }
                        } else if ty == "response.completed" {
                            saw_terminal_event = true;
                            if let Some(resp) = val.get("response") {
                                if let Some(arr) = resp.get("output").and_then(Value::as_array) {
                                    out = arr.clone();
                                }
                                if let Some(u) = parse_usage_value(resp.get("usage")) {
                                    usage = Some(u);
                                }
                            }
                        } else if ty == "response.incomplete" {
                            saw_terminal_event = true;
                            response_incomplete = true;
                            if let Some(resp) = val.get("response") {
                                if let Some(arr) = resp.get("output").and_then(Value::as_array) {
                                    out = arr.clone();
                                }
                                if let Some(u) = parse_usage_value(resp.get("usage")) {
                                    usage = Some(u);
                                }
                            }
                        } else if ty == "response.failed" || ty == "error" {
                            let err = val
                                .get("response")
                                .and_then(|r| r.get("error"))
                                .or_else(|| val.get("error"))
                                .unwrap_or(&val);
                            return Err(format_stream_err(err));
                        }
                    }
                }
            }
            if is_eof || parser.is_done() {
                break;
            }
        }
        if !saw_any_event && !saw_done {
            return Err(diagnose_empty_or_raw_sse(&raw_buf));
        }
        if !saw_terminal_event && !saw_done {
            return Err(GatewayError::new("网关流式响应异常中断（未收到结束标记）"));
        }
        if out.is_empty() {
            out = items;
        }
    } else {
        let body = await_with_idle_and_cancel(res.text(), cfg.idle_timeout_ms, cancel)
            .await?
            .map_err(|e| GatewayError::new(format!("读取响应失败：{}", e)))?;
        let data: Value = serde_json::from_str(&body)
            .map_err(|e| GatewayError::new(format!("网关 JSON 解析失败：{}", e)))?;
        if let Some(err) = data.get("error").filter(|v| !v.is_null()) {
            return Err(format_stream_err(err));
        }
        if data.get("status").and_then(Value::as_str) == Some("incomplete") {
            response_incomplete = true;
        }
        out = data
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        usage = parse_usage_value(data.get("usage"));
        streamed_text = extract_responses_text(&out);
        if !streamed_text.is_empty() {
            on_delta(StreamDelta::Text(&streamed_text));
        }
    }

    let text = if !streamed_text.is_empty() {
        streamed_text
    } else {
        extract_responses_text(&out)
    };
    let calls: Vec<ToolCall> = out
        .iter()
        .filter(|x| x.get("type").and_then(Value::as_str) == Some("function_call"))
        .map(|fc| ToolCall {
            id: fc
                .get("call_id")
                .or_else(|| fc.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: fc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                arguments: fc
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}")
                    .to_string(),
            },
        })
        .collect();
    if response_incomplete && !calls.is_empty() {
        return Err(GatewayError::new(
            "模型输出达到长度上限，工具调用参数被截断",
        ));
    }

    let mut reply = finalize_reply(text, calls, String::new());
    reply.usage = usage;
    Ok(reply)
}

fn extract_responses_text(out: &[Value]) -> String {
    let mut s = String::new();
    for item in out {
        if item.get("type").and_then(Value::as_str) == Some("message") {
            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        s.push_str(t);
                    }
                }
            }
        }
    }
    s
}

/// Top-level gateway call with retry (`max_retries = 3`, backoff `700ms * attempt`),
/// skipping retry on abort, HTTP 4xx (except 429), or after any text was already streamed.
pub async fn call_gateway<F>(
    cfg: &GatewayRequestConfig,
    messages: &[Message],
    tools: Option<&[Value]>,
    mut on_text: F,
    cancel: Option<&mut watch::Receiver<bool>>,
    max_retries: usize,
) -> Result<GatewayReply, GatewayError>
where
    F: FnMut(&str),
{
    call_gateway_with_reasoning(
        cfg,
        messages,
        tools,
        |ev| {
            if let StreamDelta::Text(t) = ev {
                on_text(t);
            }
        },
        cancel,
        max_retries,
    )
    .await
}

/// Top-level gateway call emitting both answer text and reasoning deltas through one callback.
pub async fn call_gateway_with_reasoning<F>(
    cfg: &GatewayRequestConfig,
    messages: &[Message],
    tools: Option<&[Value]>,
    mut on_delta: F,
    mut cancel: Option<&mut watch::Receiver<bool>>,
    max_retries: usize,
) -> Result<GatewayReply, GatewayError>
where
    F: FnMut(StreamDelta<'_>),
{
    let client = shared_client();

    let attempts = max_retries.max(1);
    let mut last_err = GatewayError::new("未知网关错误");

    for attempt in 1..=attempts {
        let mut emitted_text = false;
        let res = if cfg.api_mode == "responses" {
            call_responses(
                client,
                cfg,
                messages,
                tools,
                |ev| {
                    if matches!(ev, StreamDelta::Text(_)) {
                        emitted_text = true;
                    }
                    on_delta(ev);
                },
                cancel.as_deref_mut(),
            )
            .await
        } else {
            call_chat(
                client,
                cfg,
                messages,
                tools,
                |ev| {
                    if matches!(ev, StreamDelta::Text(_)) {
                        emitted_text = true;
                    }
                    on_delta(ev);
                },
                cancel.as_deref_mut(),
            )
            .await
        };

        match res {
            Ok(reply) => return Ok(reply),
            Err(err) => {
                let stop = err.aborted
                    || err.is_non_retryable_client_error()
                    || emitted_text
                    || attempt == attempts;
                last_err = err;
                if stop {
                    return Err(last_err);
                }
                let delay = match last_err.retry_after_secs {
                    Some(secs) => Duration::from_secs(secs.min(15)),
                    None => Duration::from_millis(700 * attempt as u64),
                };
                if let Some(rx) = cancel.as_deref_mut() {
                    tokio::select! {
                        biased;
                        _ = wait_cancel(rx) => return Err(GatewayError::aborted()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                } else {
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    Err(last_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_server<F, Fut>(handler: F) -> String
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Vec<Vec<u8>>> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let h = handler.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let chunks = h(req).await;
                    for chunk in chunks {
                        if sock.write_all(&chunk).await.is_err() {
                            break;
                        }
                        let _ = sock.flush().await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });

        format!("http://{}/v1", addr)
    }

    fn base_cfg(base_url: String) -> GatewayRequestConfig {
        GatewayRequestConfig {
            base_url,
            api_key: "sk-test".into(),
            model: "deepseek-chat".into(),
            api_mode: "chat".into(),
            reasoning_effort: String::new(),
            stream: true,
            idle_timeout_ms: 5000,
            session_id: String::new(),
        }
    }

    #[tokio::test]
    async fn sse_chat_streams_content_reasoning_and_tool_calls() {
        let base_url = spawn_mock_server(|_req| async {
            let header = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec();
            let body1 = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"先想一下\"}}]}\n\n\
                         data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n";
            let body2 = "data: {\"choices\":[{\"delta\":{\"content\":\"世界\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n\
                         data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"read_file\",\"arguments\":\"\\\"a.txt\\\"}\"}}]}}]}\n\n\
                         data: [DONE]\n\n";
            // Split body1 inside UTF-8 bytes
            let b1 = body1.as_bytes();
            let mid = body1.find("好").unwrap() + 1;
            vec![header, b1[..mid].to_vec(), b1[mid..].to_vec(), body2.as_bytes().to_vec()]
        })
        .await;

        let cfg = base_cfg(base_url);
        let msgs = vec![Message::user("hi")];
        let mut streamed = String::new();
        let reply = call_gateway(&cfg, &msgs, None, |t| streamed.push_str(t), None, 1)
            .await
            .unwrap();

        assert_eq!(streamed, "你好世界");
        assert_eq!(reply.content, "你好世界");
        assert_eq!(reply.reasoning_content.as_deref(), Some("先想一下"));
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "call_1");
        assert_eq!(reply.tool_calls[0].function.name, "read_file");
        assert_eq!(
            reply.tool_calls[0].function.arguments,
            r#"{"path":"a.txt"}"#
        );
    }

    #[tokio::test]
    async fn http_200_error_body_surfaces_real_message() {
        let base_url = spawn_mock_server(|_req| async {
            let resp =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                        data: {\"error\":{\"message\":\"quota exceeded on upstream\"}}\n\n";
            vec![resp.as_bytes().to_vec()]
        })
        .await;

        let cfg = base_cfg(base_url);
        let msgs = vec![Message::user("hi")];
        let err = call_gateway(&cfg, &msgs, None, |_| {}, None, 1)
            .await
            .unwrap_err();
        assert!(
            err.message.contains("quota exceeded on upstream"),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn retries_on_500_and_succeeds() {
        let counter = Arc::new(AtomicUsize::new(0));
        let c2 = counter.clone();
        let base_url = spawn_mock_server(move |_req| {
            let n = c2.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    vec![b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\nboom".to_vec()]
                } else {
                    let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n\
                              {\"choices\":[{\"message\":{\"content\":\"recovered\"}}]}";
                    vec![ok.as_bytes().to_vec()]
                }
            }
        })
        .await;

        let mut cfg = base_cfg(base_url);
        cfg.stream = false;
        let msgs = vec![Message::user("hi")];
        let reply = call_gateway(&cfg, &msgs, None, |_| {}, None, 3)
            .await
            .unwrap();
        assert_eq!(reply.content, "recovered");
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn retries_on_429_honoring_retry_after_header_and_cap() {
        let mut hm = reqwest::header::HeaderMap::new();
        hm.insert(reqwest::header::RETRY_AFTER, "42".parse().unwrap());
        assert_eq!(parse_retry_after_secs(&hm), Some(15));

        let counter = Arc::new(AtomicUsize::new(0));
        let c2 = counter.clone();
        let base_url = spawn_mock_server(move |_req| {
            let n = c2.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    vec![b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nConnection: close\r\n\r\nrate limited".to_vec()]
                } else {
                    let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n\
                              {\"choices\":[{\"message\":{\"content\":\"after-429\"}}]}";
                    vec![ok.as_bytes().to_vec()]
                }
            }
        })
        .await;

        let mut cfg = base_cfg(base_url);
        cfg.stream = false;
        let t0 = std::time::Instant::now();
        let reply = call_gateway(&cfg, &[Message::user("hi")], None, |_| {}, None, 3)
            .await
            .unwrap();
        assert_eq!(reply.content, "after-429");
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        assert!(
            t0.elapsed() >= Duration::from_millis(900),
            "must honor Retry-After: 1s, elapsed {:?}",
            t0.elapsed()
        );
    }

    #[tokio::test]
    async fn responses_api_sse_streams_text_and_function_call() {
        let base_url = spawn_mock_server(|_req| async {
            let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                       data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK \"}\n\n\
                       data: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\n\
                       data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"fc_9\",\"name\":\"functions.list_files\",\"arguments\":\"{\\\"path\\\":\\\".\\\"}\"}]}}\n\n\
                       data: [DONE]\n\n";
            vec![sse.as_bytes().to_vec()]
        })
        .await;

        let mut cfg = base_cfg(base_url);
        cfg.api_mode = "responses".into();
        let msgs = vec![Message::system("be brief"), Message::user("list")];
        let mut streamed = String::new();
        let reply = call_gateway(&cfg, &msgs, None, |t| streamed.push_str(t), None, 1)
            .await
            .unwrap();
        assert_eq!(streamed, "OK done");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "fc_9");
        assert_eq!(reply.tool_calls[0].function.name, "list_files");
    }

    #[test]
    fn extracts_inline_tool_calls_fallback() {
        let txt = "让我看看\n<tool_call>{\"name\":\"tools.read_file\",\"arguments\":{\"path\":\"a.rs\"}}</tool_call>";
        let reply = finalize_reply(txt.into(), vec![], String::new());
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].function.name, "read_file");
        assert_eq!(reply.tool_calls[0].function.arguments, r#"{"path":"a.rs"}"#);
    }

    #[tokio::test]
    async fn sse_chat_parses_openai_and_responses_usage() {
        // 1) OpenAI Chat Completions trailing usage chunk (`choices: []`, `prompt_tokens_details.cached_tokens`)
        let base_url = spawn_mock_server(|req| async move {
            assert!(
                req.contains("\"include_usage\":true"),
                "expected stream_options.include_usage in request: {req}"
            );
            let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                       data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                       data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10000,\"completion_tokens\":250,\"prompt_tokens_details\":{\"cached_tokens\":8900}}}\n\n\
                       data: [DONE]\n\n";
            vec![sse.as_bytes().to_vec()]
        })
        .await;

        let cfg = base_cfg(base_url);
        let msgs = vec![Message::user("hi")];
        let reply = call_gateway(&cfg, &msgs, None, |_| {}, None, 1)
            .await
            .unwrap();
        let u = reply.usage.expect("expected usage");
        assert_eq!(u.prompt_tokens, 10_000);
        assert_eq!(u.cached_tokens, 8_900);
        assert_eq!(u.completion_tokens, 250);
        assert_eq!(u.cache_hit_pct(), Some(89));

        // 2) Responses API `response.completed` usage (`input_tokens_details.cached_tokens`)
        let base_url2 = spawn_mock_server(|_req| async {
            let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                       data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n\
                       data: {\"type\":\"response.completed\",\"response\":{\"output\":[],\"usage\":{\"input_tokens\":5000,\"output_tokens\":120,\"input_tokens_details\":{\"cached_tokens\":4000}}}}\n\n\
                       data: [DONE]\n\n";
            vec![sse.as_bytes().to_vec()]
        })
        .await;

        let mut cfg2 = base_cfg(base_url2);
        cfg2.api_mode = "responses".into();
        let reply2 = call_gateway(&cfg2, &msgs, None, |_| {}, None, 1)
            .await
            .unwrap();
        let u2 = reply2.usage.expect("expected responses usage");
        assert_eq!(u2.prompt_tokens, 5_000);
        assert_eq!(u2.cached_tokens, 4_000);
        assert_eq!(u2.completion_tokens, 120);
        assert_eq!(u2.cache_hit_pct(), Some(80));
    }

    #[tokio::test]
    async fn deepseek_cache_hit_and_stream_options_400_fallback() {
        let hits = Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        let base_url = spawn_mock_server(move |req| {
            let n = h2.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 && req.contains("stream_options") {
                    vec![b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nunknown field stream_options".to_vec()]
                } else {
                    assert!(
                        !req.contains("stream_options"),
                        "fallback/subsequent request must omit stream_options"
                    );
                    let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                               data: {\"choices\":[{\"delta\":{\"content\":\"ds\"}}],\"usage\":{\"prompt_tokens\":2000,\"completion_tokens\":80,\"prompt_cache_hit_tokens\":1600}}\n\n\
                               data: [DONE]\n\n";
                    vec![sse.as_bytes().to_vec()]
                }
            }
        })
        .await;

        let cfg = base_cfg(base_url);
        let msgs = vec![Message::user("hi")];
        // First call: 400 on stream_options -> auto fallback -> succeeds with DeepSeek usage
        let reply = call_gateway(&cfg, &msgs, None, |_| {}, None, 1)
            .await
            .unwrap();
        assert_eq!(reply.content, "ds");
        let u = reply.usage.expect("expected deepseek usage");
        assert_eq!(u.prompt_tokens, 2_000);
        assert_eq!(u.cached_tokens, 1_600);
        assert_eq!(u.completion_tokens, 80);
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // Second call to same base_url: remembers and skips stream_options immediately (only 1 request)
        let reply2 = call_gateway(&cfg, &msgs, None, |_| {}, None, 1)
            .await
            .unwrap();
        assert_eq!(reply2.content, "ds");
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn sends_prompt_cache_key_and_claude_cache_control_without_mutating_history() {
        let base_url = spawn_mock_server(|req| async move {
            assert!(
                req.contains("\"prompt_cache_key\":\"sess-42\""),
                "expected prompt_cache_key in request: {req}"
            );
            assert!(
                req.contains("\"cache_control\":{\"type\":\"ephemeral\"}"),
                "expected claude cache_control in request: {req}"
            );
            let ok =
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n\
                      {\"choices\":[{\"message\":{\"content\":\"cached\"}}]}";
            vec![ok.as_bytes().to_vec()]
        })
        .await;

        let mut cfg = base_cfg(base_url);
        cfg.stream = false;
        cfg.model = "claude-sonnet-4".into();
        cfg.session_id = "sess-42".into();
        let msgs = vec![Message::system("sys"), Message::user("hi")];
        let reply = call_gateway(&cfg, &msgs, None, |_| {}, None, 1)
            .await
            .unwrap();
        assert_eq!(reply.content, "cached");
        // Authoritative history remains untouched plain string
        assert_eq!(msgs[0], Message::system("sys"));
    }

    #[tokio::test]
    async fn sse_empty_and_raw_json_error_and_truncated_stream_fail_explicitly() {
        // 1) Empty SSE body
        let base_empty = spawn_mock_server(|_req| async {
            vec![
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            ]
        })
        .await;
        let err = call_gateway(
            &base_cfg(base_empty),
            &[Message::user("hi")],
            None,
            |_| {},
            None,
            1,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("空 SSE 流"), "{}", err.message);

        // 2) HTTP 200 text/event-stream with raw JSON error (no `data:` prefix)
        let base_raw = spawn_mock_server(|_req| async {
            let resp =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                        {\"error\":{\"message\":\"raw proxy auth error\"}}";
            vec![resp.as_bytes().to_vec()]
        })
        .await;
        let err = call_gateway(
            &base_cfg(base_raw),
            &[Message::user("hi")],
            None,
            |_| {},
            None,
            1,
        )
        .await
        .unwrap_err();
        assert!(
            err.message.contains("raw proxy auth error"),
            "{}",
            err.message
        );

        // 3) Truncated SSE stream (partial delta then EOF without [DONE] or finish_reason)
        let base_trunc = spawn_mock_server(|_req| async {
            let resp =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                        data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n";
            vec![resp.as_bytes().to_vec()]
        })
        .await;
        let err = call_gateway(
            &base_cfg(base_trunc),
            &[Message::user("hi")],
            None,
            |_| {},
            None,
            1,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("异常中断"), "{}", err.message);

        // 4) finish_reason == "length" with tool_calls rejects truncated arguments
        let base_len = spawn_mock_server(|_req| async {
            let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                        data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\",\\\"con\"}}]}}]}\n\n\
                        data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n\
                        data: [DONE]\n\n";
            vec![resp.as_bytes().to_vec()]
        })
        .await;
        let err = call_gateway(
            &base_cfg(base_len),
            &[Message::user("hi")],
            None,
            |_| {},
            None,
            1,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("长度上限"), "{}", err.message);
    }

    #[tokio::test]
    async fn cancel_ignores_dropped_sender_and_false_updates_and_cancels_retry_sleep() {
        // Dropped sender or false update must not abort await_with_idle_and_cancel
        let (tx, mut rx) = watch::channel(false);
        let _ = tx.send(false);
        drop(tx);
        let val = await_with_idle_and_cancel(async { 42 }, 2000, Some(&mut rx))
            .await
            .unwrap();
        assert_eq!(val, 42);

        // Retry backoff sleep must abort immediately on cancel=true
        let base_url = spawn_mock_server(|_req| async {
            vec![b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 10\r\nConnection: close\r\n\r\nslow down".to_vec()]
        })
        .await;
        let (tx, mut rx) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = tx.send(true);
        });
        let mut cfg = base_cfg(base_url);
        cfg.stream = false;
        let t0 = std::time::Instant::now();
        let err = call_gateway(&cfg, &[Message::user("hi")], None, |_| {}, Some(&mut rx), 3)
            .await
            .unwrap_err();
        assert!(
            err.aborted,
            "expected aborted during retry backoff, got: {:?}",
            err
        );
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "retry sleep did not cancel promptly: {:?}",
            t0.elapsed()
        );
    }

    #[tokio::test]
    async fn fetch_url_cancels_during_slow_body_read() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 1000\r\n\r\nhello")
                    .await;
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });

        let (tx, mut rx) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = tx.send(true);
        });
        let t0 = std::time::Instant::now();
        let err = crate::fetch_url(
            &format!("http://{}/slow", addr),
            Duration::from_secs(10),
            Some(&mut rx),
        )
        .await
        .unwrap_err();
        assert!(err.contains("中止"), "{}", err);
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn downgrade_cache_scoped_by_model_and_only_committed_on_success_and_index_capped() {
        // 1) Retry failure must NOT poison cache
        let seen_with_opt = Arc::new(AtomicUsize::new(0));
        let s2 = seen_with_opt.clone();
        let base_fail = spawn_mock_server(move |req| {
            if req.contains("stream_options") {
                s2.fetch_add(1, Ordering::SeqCst);
            }
            async {
                vec![
                    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\ncontext too long"
                        .to_vec(),
                ]
            }
        })
        .await;
        let cfg_fail = base_cfg(base_fail);
        let _ = call_gateway(&cfg_fail, &[Message::user("hi")], None, |_| {}, None, 1).await;
        let _ = call_gateway(&cfg_fail, &[Message::user("hi")], None, |_| {}, None, 1).await;
        assert_eq!(
            seen_with_opt.load(Ordering::SeqCst),
            2,
            "failed 400 retry must not poison stream_options cache"
        );

        // 2) Downgrade on model-a must NOT disable stream_options on model-b at the same base_url
        let model_b_saw_opt = Arc::new(AtomicUsize::new(0));
        let mb = model_b_saw_opt.clone();
        let base_scoped = spawn_mock_server(move |req| {
            let is_a = req.contains("\"model\":\"model-a\"");
            let has_opt = req.contains("stream_options");
            if !is_a && has_opt {
                mb.fetch_add(1, Ordering::SeqCst);
            }
            async move {
                if is_a && has_opt {
                    vec![b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nno stream_options".to_vec()]
                } else {
                    let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                               data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n\
                               data: [DONE]\n\n";
                    vec![sse.as_bytes().to_vec()]
                }
            }
        })
        .await;
        let mut cfg_a = base_cfg(base_scoped.clone());
        cfg_a.model = "model-a".into();
        let _ = call_gateway(&cfg_a, &[Message::user("hi")], None, |_| {}, None, 1)
            .await
            .unwrap();
        let mut cfg_b = base_cfg(base_scoped);
        cfg_b.model = "model-b".into();
        let _ = call_gateway(&cfg_b, &[Message::user("hi")], None, |_| {}, None, 1)
            .await
            .unwrap();
        assert_eq!(model_b_saw_opt.load(Ordering::SeqCst), 1);

        // 3) Streaming tool_calls index > 256 must be rejected
        let base_idx = spawn_mock_server(|_req| async {
            let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                       data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":99999,\"id\":\"x\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{}\"}}]}}]}\n\n\
                       data: [DONE]\n\n";
            vec![sse.as_bytes().to_vec()]
        })
        .await;
        let err = call_gateway(
            &base_cfg(base_idx),
            &[Message::user("hi")],
            None,
            |_| {},
            None,
            1,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("索引超出上限"), "{}", err.message);
    }

    #[tokio::test]
    async fn call_gateway_with_reasoning_streams_chat_and_responses_reasoning_deltas() {
        let base_chat = spawn_mock_server(|_req| async {
            let sse =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                       data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"step 1 \"}}]}\n\n\
                       data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"step 2\"}}]}\n\n\
                       data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\n\
                       data: [DONE]\n\n";
            vec![sse.as_bytes().to_vec()]
        })
        .await;
        let mut r_chat = String::new();
        let mut t_chat = String::new();
        let reply = call_gateway_with_reasoning(
            &base_cfg(base_chat),
            &[Message::user("hi")],
            None,
            |ev| match ev {
                StreamDelta::Reasoning(r) => r_chat.push_str(r),
                StreamDelta::Text(t) => t_chat.push_str(t),
            },
            None,
            1,
        )
        .await
        .unwrap();
        assert_eq!(r_chat, "step 1 step 2");
        assert_eq!(t_chat, "done");
        assert_eq!(reply.content, "done");

        let base_resp = spawn_mock_server(|_req| async {
            let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                       data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking...\"}\n\n\
                       data: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\n\
                       data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n";
            vec![sse.as_bytes().to_vec()]
        })
        .await;
        let mut cfg_resp = base_cfg(base_resp);
        cfg_resp.api_mode = "responses".into();
        let mut r_resp = String::new();
        let mut t_resp = String::new();
        let reply2 = call_gateway_with_reasoning(
            &cfg_resp,
            &[Message::user("hi")],
            None,
            |ev| match ev {
                StreamDelta::Reasoning(r) => r_resp.push_str(r),
                StreamDelta::Text(t) => t_resp.push_str(t),
            },
            None,
            1,
        )
        .await
        .unwrap();
        assert_eq!(r_resp, "thinking...");
        assert_eq!(t_resp, "answer");
        assert_eq!(reply2.content, "answer");
    }
}
