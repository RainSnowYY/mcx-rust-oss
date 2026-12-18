//! Gateway request/response types matching JS `minicodex.mjs` field names verbatim.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImageUrlPart {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        #[serde(default)]
        text: String,
    },
    ImageUrl {
        image_url: ImageUrlPart,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl Default for UserContent {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

/// Strongly-typed conversation message matching OpenAI/JS wire JSON 1-to-1.
/// Compile-time invariant: only `Assistant` carries `tool_calls`/`reasoning_content`,
/// and only `Tool` carries `tool_call_id`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        #[serde(default, deserialize_with = "null_as_default")]
        content: String,
    },
    User {
        #[serde(default, deserialize_with = "null_as_default")]
        content: UserContent,
    },
    Assistant {
        #[serde(default, deserialize_with = "null_as_default")]
        content: String,
        #[serde(
            default,
            deserialize_with = "null_as_default",
            skip_serializing_if = "Vec::is_empty"
        )]
        tool_calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
    },
    Tool {
        #[serde(default, deserialize_with = "null_as_default")]
        tool_call_id: String,
        #[serde(default, deserialize_with = "null_as_default")]
        content: String,
    },
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System {
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            content: UserContent::Text(content.into()),
        }
    }

    pub fn user_parts(parts: Vec<ContentPart>) -> Self {
        Self::User {
            content: UserContent::Parts(parts),
        }
    }

    pub fn assistant(
        content: impl Into<String>,
        tool_calls: Vec<ToolCall>,
        reasoning_content: Option<String>,
    ) -> Self {
        Self::Assistant {
            content: content.into(),
            tool_calls,
            reasoning_content,
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::Tool {
            tool_call_id: tool_call_id.into(),
            content: content.into(),
        }
    }

    pub fn is_user(&self) -> bool {
        matches!(self, Self::User { .. })
    }

    pub fn is_assistant(&self) -> bool {
        matches!(self, Self::Assistant { .. })
    }

    pub fn has_images(&self) -> bool {
        matches!(
            self,
            Self::User {
                content: UserContent::Parts(parts)
            } if parts.iter().any(|p| matches!(p, ContentPart::ImageUrl { .. }))
        )
    }

    pub fn text(&self) -> String {
        match self {
            Self::System { content }
            | Self::Assistant { content, .. }
            | Self::Tool { content, .. } => content.clone(),
            Self::User {
                content: UserContent::Text(s),
            } => s.clone(),
            Self::User {
                content: UserContent::Parts(parts),
            } => parts
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } => Some(text.as_str()),
                    ContentPart::ImageUrl { .. } => None,
                })
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

pub const KNOWN_TOOLS: &[&str] = &[
    "read_file",
    "read_many_files",
    "list_files",
    "search_files",
    "code_outline",
    "edit_file",
    "write_file",
    "view_image",
    "web_fetch",
    "shell",
    "update_plan",
    "subagent",
    "computer",
    "ask_user",
    "undo_history",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCallFunction {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: ToolCallFunction,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
}

impl Usage {
    pub fn add_assign(&mut self, other: &Usage) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
    }

    pub fn cache_hit_pct(&self) -> Option<u64> {
        if self.prompt_tokens == 0 {
            return None;
        }
        Some(((self.cached_tokens * 100) / self.prompt_tokens).min(100))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GatewayReply {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone)]
pub struct GatewayRequestConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub api_mode: String,
    pub reasoning_effort: String,
    pub stream: bool,
    pub idle_timeout_ms: u64,
    pub session_id: String,
}

#[derive(Debug, Clone)]
pub struct GatewayError {
    pub message: String,
    pub status: Option<u16>,
    pub aborted: bool,
    pub retry_after_secs: Option<u64>,
}

impl GatewayError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            aborted: false,
            retry_after_secs: None,
        }
    }

    pub fn with_status(status: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: Some(status),
            aborted: false,
            retry_after_secs: None,
        }
    }

    pub fn with_retry_after(mut self, secs: Option<u64>) -> Self {
        self.retry_after_secs = secs;
        self
    }

    pub fn aborted() -> Self {
        Self {
            message: "请求已中断".to_string(),
            status: None,
            aborted: true,
            retry_after_secs: None,
        }
    }

    pub fn is_non_retryable_client_error(&self) -> bool {
        matches!(self.status, Some(s) if (400..500).contains(&s) && s != 429)
    }
}

impl std::fmt::Display for GatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for GatewayError {}

/// Extract inline tool calls from `<tool_call>...</tool_call>` or fenced JSON blocks
/// when a model outputs tool calls in plain text instead of structured `tool_calls`.
pub fn extract_inline_tool_calls(content: &str) -> Vec<ToolCall> {
    if content.is_empty() {
        return Vec::new();
    }

    let mut candidates: Vec<&str> = Vec::new();

    // 1. <tool_call> ... </tool_call>
    let mut rest = content;
    while let Some(start) = rest.find("<tool_call>") {
        let after_open = &rest[start + "<tool_call>".len()..];
        if let Some(end) = after_open.find("</tool_call>") {
            candidates.push(after_open[..end].trim());
            rest = &after_open[end + "</tool_call>".len()..];
        } else {
            break;
        }
    }

    // 2. Fallback: ```json / ```tool_code / ```tool fenced blocks
    if candidates.is_empty() {
        let mut scan = content;
        while let Some(pos) = scan.find("```") {
            let after = &scan[pos + 3..];
            if let Some(nl) = after.find('\n') {
                let lang = after[..nl].trim();
                let body_start = &after[nl + 1..];
                if let Some(close) = body_start.find("```") {
                    if matches!(lang, "json" | "tool_code" | "tool") {
                        candidates.push(body_start[..close].trim());
                    }
                    scan = &body_start[close + 3..];
                    continue;
                }
            }
            break;
        }
    }

    let mut calls = Vec::new();
    for raw in candidates {
        let Ok(val) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let entries: Vec<&Value> = match &val {
            Value::Array(arr) => arr.iter().collect(),
            Value::Object(_) => vec![&val],
            _ => continue,
        };
        for e in entries {
            let name = e
                .get("name")
                .or_else(|| e.get("tool"))
                .or_else(|| e.get("tool_name"))
                .or_else(|| e.get("function").and_then(|f| f.get("name")))
                .and_then(Value::as_str);

            let Some(name) = name else { continue };
            let trimmed = name.trim().trim_matches(|c| c == '"' || c == '\'');
            let canonical = if let Some(tail) = trimmed.rsplit('.').next() {
                if KNOWN_TOOLS.contains(&tail) {
                    tail
                } else {
                    trimmed
                }
            } else {
                trimmed
            };
            if !KNOWN_TOOLS.contains(&canonical) {
                continue;
            }

            let args_val = e
                .get("arguments")
                .or_else(|| e.get("args"))
                .or_else(|| e.get("parameters"))
                .or_else(|| e.get("input"))
                .or_else(|| e.get("function").and_then(|f| f.get("arguments")));

            let args_str = match args_val {
                Some(Value::String(s)) => s.clone(),
                Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string()),
                None => "{}".to_string(),
            };

            let id = e
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("inline_{}", calls.len()));

            calls.push(ToolCall {
                id,
                call_type: "function".to_string(),
                function: ToolCallFunction {
                    name: name.to_string(),
                    arguments: args_str,
                },
            });
        }
    }
    calls
}

/// Normalize tool call names, IDs, and double-wrapped `{"arguments": ...}` payloads.
pub fn normalize_tool_calls(calls: Vec<ToolCall>) -> Vec<ToolCall> {
    calls
        .into_iter()
        .enumerate()
        .filter_map(|(i, mut tc)| {
            let mut name = tc.function.name.trim().to_string();
            if name.contains('.') {
                if let Some(tail) = name.rsplit('.').next() {
                    if KNOWN_TOOLS.contains(&tail) {
                        name = tail.to_string();
                    }
                }
            }
            name = name.trim_matches(|c| c == '"' || c == '\'').to_string();
            if name.is_empty() {
                return None;
            }

            let mut args = if tc.function.arguments.is_empty() {
                "{}".to_string()
            } else {
                tc.function.arguments
            };

            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&args) {
                if map.len() == 1 {
                    if let Some(inner) = map.get("arguments") {
                        args = match inner {
                            Value::String(s) => s.clone(),
                            other => serde_json::to_string(other).unwrap_or(args),
                        };
                    }
                }
            }

            if tc.id.is_empty() {
                tc.id = format!("call_{}", i);
            }
            tc.call_type = "function".to_string();
            tc.function.name = name;
            tc.function.arguments = args;
            Some(tc)
        })
        .collect()
}

/// Build final `GatewayReply` with inline tool-call fallback and normalization.
pub fn finalize_reply(content: String, calls: Vec<ToolCall>, reasoning: String) -> GatewayReply {
    let raw_calls = if !calls.is_empty() {
        calls
    } else {
        extract_inline_tool_calls(&content)
    };
    let tool_calls = normalize_tool_calls(raw_calls);
    let reasoning_content = if reasoning.is_empty() {
        None
    } else {
        Some(reasoning)
    };
    GatewayReply {
        content,
        tool_calls,
        reasoning_content,
        usage: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_json_extraction_ignores_unknown_tools_and_prose_json() {
        let prose = "Here is a package example:\n```json\n{\"name\": \"my-app\", \"version\": \"1.0.0\"}\n```\n";
        assert!(extract_inline_tool_calls(prose).is_empty());

        let known_fenced = "```json\n{\"name\": \"tools.read_file\", \"arguments\": {\"path\": \"Cargo.toml\"}}\n```";
        let calls = extract_inline_tool_calls(known_fenced);
        assert_eq!(calls.len(), 1);
        let norm = normalize_tool_calls(calls);
        assert_eq!(norm[0].function.name, "read_file");
        assert_eq!(norm[0].function.arguments, r#"{"path":"Cargo.toml"}"#);
    }
}
