//! Lightweight in-process read-only subagent for parallel context-isolated exploration.
//!
//! Runs inside `mcx-core` with zero extra crates and zero `#[cfg(windows)]` code:
//! - Whitelisted read-only tools only (`read_file`, `read_many_files`, `list_files`, `search_files`, `code_outline`, `web_fetch`).
//! - Never exposes `subagent` to itself (prevents recursion).
//! - Discards intermediate file reads when finished so the parent conversation's KV Cache stays clean.

use crate::config::Config;
use crate::tools::{
    execute_readonly_fs_tool, execute_readonly_tool, middle_truncate, tool_schemas, ToolName,
    ToolResult,
};
use mcx_gw::{call_gateway, GatewayRequestConfig, Message, ToolCall, Usage};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::watch;

const DEFAULT_MAX_STEPS: usize = 8;
const MAX_ALLOWED_STEPS: usize = 12;
const MAX_REPORT_CHARS: usize = 12_000;
const SUBAGENT_WALL_TIMEOUT_SECS: u64 = 120;

static SUBAGENT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Filtered schema list exposed to a subagent (strictly read-only, non-recursive).
pub fn subagent_schemas() -> Vec<Value> {
    tool_schemas()
        .into_iter()
        .filter(|s| {
            s.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .and_then(ToolName::parse)
                .is_some_and(ToolName::is_subagent_allowed)
        })
        .collect()
}

async fn run_readonly_tool(
    tc: ToolCall,
    cwd: PathBuf,
    exe_dir: Option<PathBuf>,
    cancel: Option<watch::Receiver<bool>>,
) -> ToolResult {
    let name = tc.function.name;
    let raw = tc.function.arguments;
    let Some(tool) = ToolName::parse(&name).filter(|t| t.is_subagent_allowed()) else {
        return ToolResult::err(format!("Subagent only allows read-only tools; blocked: {}", name));
    };
    let args: Value = match serde_json::from_str(if raw.trim().is_empty() { "{}" } else { &raw }) {
        Ok(v) => v,
        Err(_) => return ToolResult::err(format!("Invalid JSON arguments for {}", name)),
    };
    if tool == ToolName::WebFetch {
        let mut c = cancel;
        let mut stamps = HashMap::new();
        return execute_readonly_tool(
            tool,
            &args,
            &cwd,
            exe_dir.as_deref(),
            &mut stamps,
            c.as_mut(),
        )
        .await
        .unwrap_or_else(|| ToolResult::err(format!("Unsupported tool in subagent: {}", name)));
    }
    tokio::task::spawn_blocking(move || {
        let mut stamps = HashMap::new();
        execute_readonly_fs_tool(tool, &args, &cwd, exe_dir.as_deref(), &mut stamps)
            .unwrap_or_else(|| ToolResult::err(format!("Unsupported tool in subagent: {}", name)))
    })
    .await
    .unwrap_or_else(|e| ToolResult::err(format!("Subagent read error: {}", e)))
}

async fn collect_parallel_tool_results(
    tool_calls: &[ToolCall],
    handles: Vec<tokio::task::JoinHandle<ToolResult>>,
) -> Vec<(String, ToolResult)> {
    let mut out = Vec::with_capacity(tool_calls.len());
    for (tc, handle) in tool_calls.iter().zip(handles) {
        let res = match handle.await {
            Ok(r) => r,
            Err(join_err) => ToolResult::err(format!("[Parallel tool error] {}", join_err)),
        };
        out.push((tc.id.clone(), res));
    }
    out
}

fn subagent_timeout_result(last_text: &str) -> ToolResult {
    ToolResult::err(format!(
        "[Subagent timed out ({}s limit)] Exploration stopped{}",
        SUBAGENT_WALL_TIMEOUT_SECS,
        if last_text.is_empty() {
            String::new()
        } else {
            format!(
                "; partial findings:\n{}",
                middle_truncate(last_text, 4000, 2500, 1200)
            )
        }
    ))
}

/// Run an isolated read-only subagent turn and return `(ToolResult, accumulated Usage)`.
pub async fn run_subagent_tool(
    args: &Value,
    cfg: &Config,
    cwd: &Path,
    exe_dir: Option<&Path>,
    mut cancel: Option<watch::Receiver<bool>>,
) -> (ToolResult, Usage) {
    let task = args
        .get("task")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if task.is_empty() {
        return (
            ToolResult::err("subagent requires non-empty `task`"),
            Usage::default(),
        );
    }

    let scope = args
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let max_steps = args
        .get("max_steps")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_ALLOWED_STEPS))
        .unwrap_or(DEFAULT_MAX_STEPS);
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(cfg.subagent_model.as_deref())
        .unwrap_or(&cfg.model)
        .to_string();

    let reasoning_effort = if let Some(ref eff) = cfg.subagent_effort {
        let low = eff.trim().to_ascii_lowercase();
        if low == "off" || low == "none" {
            String::new()
        } else {
            low
        }
    } else if matches!(cfg.reasoning_effort.as_str(), "high" | "max") {
        "low".to_string()
    } else {
        cfg.reasoning_effort.clone()
    };

    let seq = SUBAGENT_SEQ.fetch_add(1, Ordering::Relaxed);
    let gw_cfg = GatewayRequestConfig {
        base_url: cfg.base_url.clone(),
        api_key: cfg.api_key.clone(),
        model,
        api_mode: cfg.api_mode.clone(),
        reasoning_effort,
        stream: false,
        idle_timeout_ms: cfg.idle_timeout_ms,
        session_id: format!("mcx-sub-{}", seq),
    };

    let sys = "You are a read-only exploration subagent inside MCXR. Locate relevant code and facts in minimal steps and return a concise, structured summary. Cite verified `path:line` evidence from actual tool output for every claim; never fabricate paths, line numbers, or symbols.";
    let user_prompt = match scope {
        Some(sc) => format!("Scope: {}\nTask: {}", sc, task),
        None => task.to_string(),
    };

    let schemas = subagent_schemas();
    let mut messages = vec![Message::system(sys), Message::user(user_prompt)];
    let mut total_usage = Usage::default();
    let mut last_text = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(SUBAGENT_WALL_TIMEOUT_SECS);

    for step in 1..=max_steps {
        if let Some(rx) = cancel.as_ref() {
            if *rx.borrow() {
                return (ToolResult::err("[Subagent aborted]"), total_usage);
            }
        }
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            return (subagent_timeout_result(&last_text), total_usage);
        };

        let mut reply = match tokio::time::timeout(
            remaining,
            call_gateway(
                &gw_cfg,
                &messages,
                Some(&schemas),
                |_| {},
                cancel.as_mut(),
                2,
            ),
        )
        .await
        {
            Ok(Ok(r)) => {
                if let Some(u) = &r.usage {
                    total_usage.add_assign(u);
                }
                r
            }
            Ok(Err(e)) => {
                let msg = if e.aborted {
                    "[Subagent aborted]".to_string()
                } else {
                    format!("[Subagent gateway error] {}", e.message)
                };
                return (ToolResult::err(msg), total_usage);
            }
            Err(_) => {
                return (subagent_timeout_result(&last_text), total_usage);
            }
        };

        crate::agent::namespace_synthetic_tool_ids(&mut reply.tool_calls, step);

        if !reply.content.trim().is_empty() {
            last_text = reply.content.clone();
        }
        let reasoning_keep = if !reply.tool_calls.is_empty() {
            reply.reasoning_content.clone()
        } else {
            None
        };
        messages.push(Message::assistant(
            reply.content,
            reply.tool_calls.clone(),
            reasoning_keep,
        ));

        if reply.tool_calls.is_empty() {
            let body = if last_text.is_empty() {
                "(Subagent returned no text summary)".to_string()
            } else {
                middle_truncate(&last_text, MAX_REPORT_CHARS, 7_000, 4_000)
            };
            return (
                ToolResult::ok(format!("[subagent#{} | {} steps]\n{}", seq, step, body)),
                total_usage,
            );
        }

        // Fan out all read-only tool calls concurrently, bounded by the remaining 120s wall clock,
        // and inject a synthetic ToolResult on JoinError so tool_call/tool_result pairing never breaks.
        let Some(tool_remaining) = deadline.checked_duration_since(tokio::time::Instant::now())
        else {
            return (subagent_timeout_result(&last_text), total_usage);
        };
        let mut handles = Vec::with_capacity(reply.tool_calls.len());
        let mut abort_handles = Vec::with_capacity(reply.tool_calls.len());
        for tc in reply.tool_calls.iter().cloned() {
            let cwd_c = cwd.to_path_buf();
            let exe_c = exe_dir.map(Path::to_path_buf);
            let cancel_c = cancel.clone();
            let h = tokio::spawn(async move {
                run_readonly_tool(tc, cwd_c, exe_c, cancel_c).await
            });
            abort_handles.push(h.abort_handle());
            handles.push(h);
        }
        match tokio::time::timeout(
            tool_remaining,
            collect_parallel_tool_results(&reply.tool_calls, handles),
        )
        .await
        {
            Ok(results) => {
                for (id, res) in results {
                    messages.push(Message::tool(id, res.text));
                }
            }
            Err(_) => {
                for ah in abort_handles {
                    ah.abort();
                }
                return (subagent_timeout_result(&last_text), total_usage);
            }
        }
    }

    let body = if last_text.is_empty() {
        "(Reached max steps without a final summary)".to_string()
    } else {
        middle_truncate(&last_text, MAX_REPORT_CHARS, 7_000, 4_000)
    };
    (
        ToolResult::ok(format!("[subagent#{} | reached {}-step limit]\n{}", seq, max_steps, body)),
        total_usage,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{load_config, CliOverrides};
    use serde_json::json;

    #[test]
    fn subagent_schemas_exclude_writes_and_recursion() {
        let names: Vec<String> = subagent_schemas()
            .into_iter()
            .filter_map(|s| s["function"]["name"].as_str().map(ToString::to_string))
            .collect();
        assert_eq!(names.len(), 6);
        assert!(names
            .iter()
            .all(|n| ToolName::parse(n).is_some_and(ToolName::is_subagent_allowed)));
        for forbidden in [
            "edit_file",
            "write_file",
            "shell",
            "subagent",
            "update_plan",
            "view_image",
        ] {
            assert!(
                !names.iter().any(|n| n == forbidden),
                "must not expose {}",
                forbidden
            );
        }
    }

    #[tokio::test]
    async fn subagent_rejects_empty_task() {
        let ws = std::env::temp_dir();
        let cfg = load_config(&CliOverrides::default(), &ws, None, None);
        let (res, usage) =
            run_subagent_tool(&json!({ "task": "   " }), &cfg, &ws, None, None).await;
        assert!(!res.ok);
        assert!(res.text.contains("task"));
        assert_eq!(usage.prompt_tokens, 0);
    }

    #[tokio::test]
    async fn subagent_parallel_collect_injects_synthetic_result_on_join_error() {
        use mcx_gw::ToolCallFunction;
        let mk = |id: &str| ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: ToolCallFunction {
                name: "read_file".to_string(),
                arguments: "{}".to_string(),
            },
        };
        let calls = vec![mk("tc_ok"), mk("tc_panic")];
        let handles = vec![
            tokio::spawn(async { ToolResult::ok("fine") }),
            tokio::spawn(async {
                panic!("simulated worker panic");
            }),
        ];
        let collected = collect_parallel_tool_results(&calls, handles).await;
        assert_eq!(collected.len(), 2);
        assert_eq!(collected[0].0, "tc_ok");
        assert!(collected[0].1.ok);
        assert_eq!(collected[1].0, "tc_panic");
        assert!(!collected[1].1.ok);
        assert!(collected[1].1.text.contains("[Parallel tool error]"));
    }
}
