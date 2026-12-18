//! Session persistence (`~/.minicodex-sessions/*.json`) and lightweight local state
//! (`~/.minicodex-state.json`), strictly preserving JS JSON field names (Hard Constraint C7).

use mcx_gw::Message;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalState {
    #[serde(default)]
    pub recent_workspaces: Vec<String>,
    #[serde(default)]
    pub recent_models: Vec<String>,
    #[serde(default)]
    pub last_cwd: Option<String>,
    #[serde(default)]
    pub prev_cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMeta {
    pub id: String,
    pub created_at: u64,
    pub cwd: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub id: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub cwd: String,
    pub model: String,
    pub title: String,
    pub turn_count: usize,
    pub messages: Vec<Message>,
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn create_session_id() -> String {
    let ms = now_millis();
    let secs = ms / 1000;
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    let mut x = ms ^ pid.rotate_left(17) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    format!("{}-{:012x}", secs, x & 0xFFFF_FFFF_FFFF)
}

pub fn sessions_dir(home_dir: Option<&Path>) -> PathBuf {
    match home_dir {
        Some(h) => {
            let mcx_dir = h.join(".mcx").join("sessions");
            if mcx_dir.is_dir() {
                return mcx_dir;
            }
            let legacy = h.join(".minicodex-sessions");
            if legacy.is_dir() {
                return legacy;
            }
            mcx_dir
        }
        None => PathBuf::from(".mcx").join("sessions"),
    }
}

pub fn state_path(home_dir: Option<&Path>) -> PathBuf {
    match home_dir {
        Some(h) => h.join(".mcx").join("state.json"),
        None => PathBuf::from(".mcx").join("state.json"),
    }
}

pub fn load_state(home_dir: Option<&Path>) -> LocalState {
    let p = state_path(home_dir);
    if let Some(st) = fs::read_to_string(&p)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
    {
        return st;
    }
    if let Some(h) = home_dir {
        let legacy = h.join(".minicodex-state.json");
        if let Some(st) = fs::read_to_string(legacy)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
        {
            return st;
        }
    }
    LocalState::default()
}

pub fn save_state(state: &LocalState, home_dir: Option<&Path>) {
    let p = state_path(home_dir);
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(state) {
        let _ = fs::write(p, text);
    }
}

pub fn record_workspace(dir: &Path, home_dir: Option<&Path>) {
    record_workspace_switch(None, dir, home_dir);
}

pub fn record_workspace_switch(prev: Option<&Path>, next: &Path, home_dir: Option<&Path>) {
    let abs = fs::canonicalize(next).unwrap_or_else(|_| next.to_path_buf());
    let abs_str = abs.to_string_lossy().to_string();
    let mut st = load_state(home_dir);
    if let Some(p) = prev {
        let prev_abs = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let prev_str = prev_abs.to_string_lossy().to_string();
        if !prev_str.eq_ignore_ascii_case(&abs_str) {
            st.prev_cwd = Some(prev_str);
        }
    }
    st.last_cwd = Some(abs_str.clone());
    st.recent_workspaces
        .retain(|d| !d.eq_ignore_ascii_case(&abs_str));
    st.recent_workspaces.insert(0, abs_str);
    st.recent_workspaces.truncate(12);
    save_state(&st, home_dir);
}

pub fn record_model(model_id: &str, home_dir: Option<&Path>) {
    if model_id.trim().is_empty() {
        return;
    }
    let mut st = load_state(home_dir);
    st.recent_models.retain(|m| m != model_id);
    st.recent_models.insert(0, model_id.to_string());
    st.recent_models.truncate(12);
    save_state(&st, home_dir);
}

pub fn message_text(m: &Message) -> String {
    m.text()
}

pub fn has_image_parts(m: &Message) -> bool {
    m.has_images()
}

pub fn sanitize_messages_for_disk(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|m| match m {
            Message::User { .. } if m.has_images() => {
                let txt = m.text();
                let label = if txt.is_empty() {
                    "[view_image 图像附件]".to_string()
                } else {
                    txt
                };
                Message::user(format!("{}（会话持久化已省略原始图片字节）", label))
            }
            Message::Assistant {
                content,
                tool_calls,
                reasoning_content: Some(_),
            } => Message::assistant(content.clone(), tool_calls.clone(), None),
            other => other.clone(),
        })
        .collect()
}

/// Strip leading `[tag]` prefixes and Markdown punctuation (`#`, `**`, `` ` ``, `--`, `>`, etc.)
/// so `/resume` session titles are clean, readable plain text.
pub fn clean_session_title(raw: &str) -> String {
    let mut s = raw.trim();
    // Strip leading bracketed tag like `[用户中途插话] ` or `[前情提要] `
    if let Some(after_open) = s.strip_prefix('[') {
        if let Some(close) = after_open.find(']') {
            s = after_open[close + 1..].trim_start();
        }
    }
    // Take first non-empty line after stripping markdown decorations
    let mut cleaned = String::with_capacity(s.len().min(128));
    for line in s.lines() {
        let mut l = line.trim();
        // Strip heading/quote/list prefixes
        l = l.trim_start_matches(['#', '>', '-', '*', '•', ' ']);
        if l.is_empty()
            || l.chars()
                .all(|c| matches!(c, '-' | '=' | '_' | '*' | '─' | ' '))
        {
            continue;
        }
        // Remove inline markdown punctuation while keeping real words/paths/punctuation
        let stripped: String = l
            .replace("**", "")
            .replace("__", "")
            .replace("~~", "")
            .replace("--", " ")
            .chars()
            .filter(|&c| !matches!(c, '`' | '#' | '*'))
            .collect();
        let collapsed: String = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            cleaned = collapsed;
            break;
        }
    }
    cleaned.chars().take(52).collect()
}

fn extract_session_title(messages: &[Message]) -> String {
    for m in messages {
        if !m.is_user() {
            continue;
        }
        let title = clean_session_title(&m.text());
        if !title.is_empty() {
            return title;
        }
    }
    "(untitled session)".to_string()
}

/// Human-readable relative age (`just now`, `5m ago`, `3h ago`, `2d ago`), matching JS `formatRelativeTime`.
pub fn format_relative_time(ts_ms: u64) -> String {
    let now = now_millis();
    let diff_secs = now.saturating_sub(ts_ms) / 1000;
    if diff_secs < 60 {
        "just now".to_string()
    } else if diff_secs < 3600 {
        format!("{}m ago", diff_secs / 60)
    } else if diff_secs < 86_400 {
        format!("{}h ago", diff_secs / 3600)
    } else {
        format!("{}d ago", diff_secs / 86_400)
    }
}

pub fn save_session(meta: &SessionMeta, messages: &[Message], dir: &Path) {
    let user_turns = messages.iter().filter(|m| m.is_user()).count();
    if user_turns == 0 {
        return;
    }
    if fs::create_dir_all(dir).is_err() {
        return;
    }

    let record = SessionRecord {
        id: meta.id.clone(),
        created_at: meta.created_at,
        updated_at: now_millis(),
        cwd: meta.cwd.clone(),
        model: meta.model.clone(),
        title: extract_session_title(messages),
        turn_count: user_turns,
        messages: sanitize_messages_for_disk(messages),
    };

    if let Ok(json_str) = serde_json::to_string(&record) {
        let target = dir.join(format!("{}.json", meta.id));
        let tmp = dir.join(format!(
            ".{}.tmp-{}-{}",
            meta.id,
            std::process::id(),
            SESSION_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if fs::write(&tmp, &json_str).is_ok() && fs::rename(&tmp, &target).is_err() {
            let _ = fs::remove_file(&tmp);
            let _ = fs::write(&target, &json_str);
        }
    }

    // Retain latest 30 session files
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut files: Vec<(PathBuf, SystemTime)> = rd
        .flatten()
        .filter_map(|ent| {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                return None;
            }
            let mt = ent
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(UNIX_EPOCH);
            Some((p, mt))
        })
        .collect();
    files.sort_by_key(|a| std::cmp::Reverse(a.1));
    for (old, _) in files.into_iter().skip(30) {
        let _ = fs::remove_file(old);
    }
}

pub fn list_saved_sessions(dir: &Path) -> Vec<SessionRecord> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&p) else {
            continue;
        };
        if let Ok(rec) = serde_json::from_str::<SessionRecord>(&raw) {
            if !rec.id.is_empty() && !rec.messages.is_empty() {
                out.push(rec);
            }
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    out
}

pub fn find_session_by_id_or_latest(
    id_prefix: &str,
    current_cwd: &Path,
    dir: &Path,
) -> Option<SessionRecord> {
    let all = list_saved_sessions(dir);
    if all.is_empty() {
        return None;
    }
    if id_prefix.is_empty() || id_prefix == "latest" {
        let cur = current_cwd.to_string_lossy();
        if let Some(same) = all.iter().find(|s| s.cwd.eq_ignore_ascii_case(&cur)) {
            return Some(same.clone());
        }
        return all.into_iter().next();
    }
    all.into_iter()
        .find(|s| s.id == id_prefix || s.id.starts_with(id_prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_legacy_js_and_null_content_sessions_100_percent() {
        let legacy_json = r#"{
            "id": "20261211-143707-k5yv",
            "createdAt": 1733899027000,
            "updatedAt": 1733899999000,
            "cwd": "C:\\Users\\dev\\mcx-rust",
            "model": "auto/deepseek-v4.1-flash",
            "title": "旧会话测试",
            "turnCount": 2,
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "看看 Cargo.toml"},
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": "{\"path\":\"Cargo.toml\"}"}
                        }
                    ]
                },
                {"role": "tool", "tool_call_id": "call_1", "content": "ok"},
                {"role": "assistant", "content": "看完了"}
            ]
        }"#;
        let rec: SessionRecord =
            serde_json::from_str(legacy_json).expect("legacy session JSON must deserialize");
        assert_eq!(rec.messages.len(), 5);
        assert!(
            matches!(&rec.messages[2], Message::Assistant { content, tool_calls, .. } if content.is_empty() && tool_calls.len() == 1)
        );
        assert!(
            matches!(&rec.messages[3], Message::Tool { tool_call_id, .. } if tool_call_id == "call_1")
        );

        // Round-trip wire format keeps exact OpenAI/JS fields
        let re = serde_json::to_string(&rec).unwrap();
        let rec2: SessionRecord = serde_json::from_str(&re).unwrap();
        assert_eq!(rec.messages, rec2.messages);

        // Also verify every real saved session file on this machine deserializes cleanly
        if let Some(home) = crate::home_dir() {
            let real_dir = sessions_dir(Some(&home));
            if let Ok(rd) = fs::read_dir(&real_dir) {
                for ent in rd.flatten().take(20) {
                    let p = ent.path();
                    if p.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    if let Ok(raw) = fs::read_to_string(&p) {
                        let parsed: Result<SessionRecord, _> = serde_json::from_str(&raw);
                        assert!(
                            parsed.is_ok(),
                            "failed to deserialize real historical session {:?}: {:?}",
                            p,
                            parsed.err()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn create_session_id_is_unique_across_rapid_calls() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..256 {
            let id = create_session_id();
            assert!(seen.insert(id.clone()), "duplicate session id: {id}");
        }
    }
}
