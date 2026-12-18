//! Optional MCXR_TRACE_PATH JSONL observation switch (off by default).
//!
//! The field names mirror the MCXS v0.5 D4 flight-recorder schema; every
//! write is best-effort and never affects the agent turn.

use serde_json::{json, Value};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};

static CALL_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn enabled() -> bool {
    std::env::var_os("MCXR_TRACE_PATH").is_some_and(|v| !v.is_empty())
}

fn output_hash(text: &str) -> String {
    let mut hash = DefaultHasher::new();
    text.hash(&mut hash);
    format!("{:016x}", hash.finish())
}

fn append(mut record: Value) {
    if !enabled() {
        return;
    }
    let seq = CALL_SEQ.fetch_add(1, Ordering::Relaxed);
    if let Some(obj) = record.as_object_mut() {
        obj.insert("call_seq".into(), Value::from(seq));
    }
    let Some(path) = std::env::var_os("MCXR_TRACE_PATH").filter(|v| !v.is_empty()) else {
        return;
    };
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let Ok(line) = serde_json::to_string(&record) else {
        return;
    };
    let _ = writeln!(file, "{}", line);
}

fn base(run_id: &str, model: &str, turn: u64) -> Value {
    json!({
        "run_id": run_id,
        "task_id": std::env::var("MCXR_TRACE_TASK_ID").unwrap_or_default(),
        "commit": std::env::var("MCXR_TRACE_COMMIT").unwrap_or_default(),
        "model": model,
        "turn": turn,
        "call_seq": 0,
    })
}

pub fn record_gateway(run_id: &str, model: &str, turn: u64, usage: Option<&mcx_gw::Usage>) {
    if !enabled() {
        return;
    }
    let mut record = base(run_id, model, turn);
    if let Some(obj) = record.as_object_mut() {
        obj.insert("prompt_tokens".into(), json!(usage.map_or(0, |u| u.prompt_tokens)));
        obj.insert(
            "completion_tokens".into(),
            json!(usage.map_or(0, |u| u.completion_tokens)),
        );
        obj.insert("cached_tokens".into(), json!(usage.map_or(0, |u| u.cached_tokens)));
        obj.insert("task_passed".into(), Value::Null);
    }
    append(record);
}

pub struct ToolTrace<'a> {
    pub run_id: &'a str,
    pub model: &'a str,
    pub turn: u64,
    pub tool_name: &'a str,
    pub args: &'a str,
    pub cwd: &'a str,
    pub ok: bool,
    pub output: &'a str,
}

pub fn record_tool(entry: &ToolTrace<'_>) {
    if !enabled() {
        return;
    }
    let mut record = base(entry.run_id, entry.model, entry.turn);
    if let Some(obj) = record.as_object_mut() {
        obj.insert(
            "cmd".into(),
            json!(format!("{} {}", entry.tool_name, entry.args)),
        );
        obj.insert("cwd".into(), json!(entry.cwd));
        obj.insert("stdin_hash".into(), Value::Null);
        obj.insert("exit_code".into(), Value::Null);
        obj.insert(
            "end_reason".into(),
            json!(if entry.ok { "ok" } else { "blocked" }),
        );
        obj.insert("snapshot_ms".into(), json!(0));
        obj.insert("exec_ms".into(), json!(0));
        obj.insert("total_ms".into(), json!(0));
        obj.insert("raw_bytes".into(), json!(entry.output.len()));
        obj.insert("returned_bytes".into(), json!(entry.output.len()));
        obj.insert("truncated".into(), Value::Null);
        obj.insert("output_hash".into(), json!(output_hash(entry.output)));
        obj.insert("prompt_tokens".into(), Value::Null);
        obj.insert("completion_tokens".into(), Value::Null);
        obj.insert("cached_tokens".into(), Value::Null);
        obj.insert("task_passed".into(), Value::Null);
    }
    append(record);
}