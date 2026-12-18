//! Layered `MCX.md` instructions, skills index, system prompt builder, and CJK-aware token estimator.

use crate::approval::ApprovalMode;
use crate::config::Config;
use mcx_gw::{ContentPart, Message, UserContent};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

const SKILL_MAX_INDEX: usize = 40;

#[derive(Debug, Clone)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub chars: usize,
}

#[derive(Debug, Clone)]
pub struct SkillDoc {
    pub info: SkillInfo,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct SystemPromptResult {
    pub prompt: String,
    pub loaded_guides: Vec<String>,
}

pub fn detect_model_family(model: &str) -> &'static str {
    let m = model.to_ascii_lowercase();
    if m.contains("deepseek") {
        "deepseek"
    } else if m.contains("glm") || m.contains("chatglm") {
        "glm"
    } else if m.contains("qwen") {
        "qwen"
    } else if m.contains("kimi") {
        "kimi"
    } else if m.contains("gemini") {
        "gemini"
    } else if m.contains("claude") {
        "claude"
    } else if m.contains("gpt") {
        "gpt"
    } else {
        "other"
    }
}

fn family_prompt_note(family: &str) -> Option<&'static str> {
    match family {
        "deepseek" => Some(
            "Always invoke tools via structured tool calls; never print tool-call JSON in plain text.",
        ),
        _ => None,
    }
}

pub fn load_layered_instructions(cwd: &Path, home_dir: Option<&Path>) -> (String, Vec<String>) {
    let mut chunks = Vec::new();
    let mut names = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut seen_bodies = HashSet::new();

    let mut add = |p: PathBuf, label: String, tag: &str| {
        if !p.is_file() || !seen_paths.insert(p.clone()) {
            return;
        }
        let Ok(raw) = fs::read_to_string(&p) else {
            return;
        };
        let body: String = raw.chars().take(12_000).collect();
        if !seen_bodies.insert(body.clone()) {
            return;
        }
        names.push(label.clone());
        chunks.push(format!("[{} {}]\n{}", tag, label, body));
    };

    let mut has_global = false;
    if let Some(home) = home_dir {
        let p_mcx = home.join(".mcx").join("MCX.md");
        if p_mcx.is_file() {
            add(p_mcx, "~/.mcx/MCX.md".to_string(), "Global Instructions");
            has_global = true;
        } else {
            let p_legacy = home.join(".minicodex").join("MCX.md");
            if p_legacy.is_file() {
                add(p_legacy, "~/.minicodex/MCX.md".to_string(), "Global Instructions");
                has_global = true;
            }
        }
    }

    // Portable fallback: only load `<exe_dir>/MCX.md` when no global `MCX.md` was loaded.
    if !has_global {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                add(
                    dir.join("MCX.md"),
                    "<exe_dir>/MCX.md".to_string(),
                    "Global Instructions (Portable)",
                );
            }
        }
    }

    let mut dirs = Vec::new();
    let mut cur = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for _ in 0..4 {
        dirs.insert(0, cur.clone());
        if cur.join(".git").exists() {
            break;
        }
        let Some(parent) = cur.parent() else { break };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }

    let base_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for dir in dirs {
        // Strict CWD-only AGENTS.md: never walk up parents, never scan subdirs, never load global.
        // Loaded immediately before `<cwd>/MCX.md` so `MCX.md` retains highest precedence.
        if dir == base_cwd {
            add(
                base_cwd.join("AGENTS.md"),
                "AGENTS.md".to_string(),
                "Project Instructions",
            );
        }
        let candidate = dir.join("MCX.md");
        let label = candidate
            .strip_prefix(&base_cwd)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "MCX.md".to_string());
        add(candidate, label, "Project Instructions");
    }

    let text = if chunks.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", chunks.join("\n\n"))
    };
    (text, names)
}

pub fn skill_roots(cwd: &Path, home_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![cwd.join(".mcx").join("skills")];
    if let Some(h) = home_dir {
        roots.push(h.join(".mcx").join("skills"));
        roots.push(h.join(".minicodex").join("skills"));
    }
    roots
}

fn parse_skill_meta(raw: &str, file_name: &str) -> (String, String, String) {
    let mut name = file_name
        .strip_suffix(".md")
        .or_else(|| file_name.strip_suffix(".txt"))
        .or_else(|| file_name.strip_suffix(".MD"))
        .or_else(|| file_name.strip_suffix(".TXT"))
        .unwrap_or(file_name)
        .to_string();
    let mut description = String::new();
    let mut body = raw.to_string();

    let norm = raw.replace("\r\n", "\n");
    if let Some(after_open) = norm.strip_prefix("---\n") {
        if let Some(end) = after_open.find("\n---") {
            let fm = &after_open[..end];
            let rest = &after_open[end + 4..];
            body = rest.strip_prefix('\n').unwrap_or(rest).to_string();
            for line in fm.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
                    if key == "name" && !val.is_empty() {
                        name = val;
                    } else if key == "description" && !val.is_empty() {
                        description = val;
                    }
                }
            }
        }
    }

    if description.is_empty() {
        description = body
            .lines()
            .map(|l| l.trim_start_matches('#').trim())
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .chars()
            .take(100)
            .collect();
    }

    (name, description, body)
}

pub fn load_skills(cwd: &Path, home_dir: Option<&Path>) -> Vec<SkillInfo> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for dir in skill_roots(cwd, home_dir) {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(|e| e.file_name());

        for ent in ents {
            let Ok(ft) = ent.file_type() else { continue };
            let fname = ent.file_name().to_string_lossy().to_string();
            if fname.starts_with('_') || fname.starts_with('.') {
                continue;
            }
            let (full, fallback_name) = if ft.is_file() {
                let lower = fname.to_ascii_lowercase();
                if (!lower.ends_with(".md") && !lower.ends_with(".txt"))
                    || lower.starts_with("readme.")
                {
                    continue;
                }
                (ent.path(), fname)
            } else if ft.is_dir() {
                // Also support standard `<skill-name>/SKILL.md` directory layout
                let cand = ent.path().join("SKILL.md");
                if !cand.is_file() {
                    continue;
                }
                (cand, fname)
            } else {
                continue;
            };
            let Ok(raw) = fs::read_to_string(&full) else {
                continue;
            };
            let (name, description, _) = parse_skill_meta(&raw, &fallback_name);
            let key = name.to_ascii_lowercase();
            if key.is_empty() || !seen.insert(key) {
                continue;
            }
            out.push(SkillInfo {
                name,
                description,
                path: full,
                chars: raw.chars().count(),
            });
        }
    }
    out
}

pub fn load_skill_body(name: &str, cwd: &Path, home_dir: Option<&Path>) -> Option<SkillDoc> {
    let target = name.trim().to_ascii_lowercase();
    let info = load_skills(cwd, home_dir)
        .into_iter()
        .find(|s| s.name.to_ascii_lowercase() == target)?;
    let raw = fs::read_to_string(&info.path).ok()?;
    let fname = info.path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let (_, _, body) = parse_skill_meta(&raw, fname);
    Some(SkillDoc {
        info,
        body: body.trim().to_string(),
    })
}

fn skills_prompt_section(cwd: &Path, home_dir: Option<&Path>) -> String {
    let skills = load_skills(cwd, home_dir);
    if skills.is_empty() {
        return String::new();
    }
    let shown = &skills[..skills.len().min(SKILL_MAX_INDEX)];
    let mut lines: Vec<String> = shown
        .iter()
        .map(|s| {
            let desc = if s.description.is_empty() {
                "(no description)"
            } else {
                &s.description
            };
            format!("- `{}` — {}", s.name, desc)
        })
        .collect();
    if skills.len() > shown.len() {
        lines.push(format!(
            "- ...and {} more (user can inspect all via `/skill`).",
            skills.len() - shown.len()
        ));
    }
    let roots = skill_roots(cwd, home_dir)
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join(", ");

    format!(
        "\n\n# Available Skills\nWhen a task matches a skill, read its full file via `read_file` before acting.\nRoots: {} (project overrides global)\n{}",
        roots,
        lines.join("\n")
    )
}

pub fn build_system_prompt(
    cwd: &Path,
    cfg: &Config,
    is_windows: bool,
    home_dir: Option<&Path>,
) -> SystemPromptResult {
    let (layered_text, loaded_guides) = load_layered_instructions(cwd, home_dir);
    let cwd_str = cwd.to_string_lossy();
    let family = detect_model_family(&cfg.model);

    let shell_desc = if is_windows {
        "Windows PowerShell (UTF-8 preconfigured; pass `shell: \"bash\"` for Git Bash on heredocs, multi-line scripts, or Unix pipes/quoting)."
    } else {
        "`/bin/sh` (or pass `shell: \"bash\"`)."
    };
    let approval_desc = match cfg.approval_mode {
        ApprovalMode::Ask => {
            "Ask — file writes and shell commands require user confirmation; if denied, pause and check with the user."
        }
        ApprovalMode::Yolo => {
            "YOLO — no approval prompts; Ctrl+C is the only stop valve."
        }
    };

    // Static prefix (invariant across cwd / mode changes for KV-cache prefix reuse)
    let mut lines: Vec<String> = vec![
        "You are running inside MCXR — a minimal, single-process Rust terminal coding harness (lean binary, zero-bloat, not a heavyweight corporate black box).".to_string(),
        String::new(),
        "# Rules".to_string(),
        "- Batch independent read-only calls in parallel in a single turn instead of fetching one-by-one.".to_string(),
        "- Prefer dedicated read/list/search/outline tools over `shell`; use `code_outline` to map unfamiliar files or directories before targeted `read_file` ranges.".to_string(),
        "- Act directly on quick 1–2 file lookups or edits without calling `update_plan` or spawning `subagent`; reserve `subagent` for broad multi-area exploration.".to_string(),
        format!("- Shell: {}", shell_desc),
    ];

    if let Some(note) = family_prompt_note(family) {
        lines.push(format!("- {}", note));
    }

    // Dynamic suffix (session-specific state: cwd, approval, computer_mode, skills, instructions)
    lines.push(String::new());
    lines.push("# Session Context".to_string());
    lines.push(format!("- Working directory: {}", cwd_str));
    lines.push(format!("- Approval mode: {}", approval_desc));
    if cfg.computer_mode != crate::config::ComputerMode::Off {
        lines.push(format!(
            "- Computer Use (`computer` tool): enabled (`computer_mode={}`). Always inspect first with `computer(action=\"windows\")` or `computer(action=\"screenshot\")` before clicking or typing; prefer `paste` (stealth clipboard, auto-restored) for long text or non-ASCII input; coordinates default to `0..1000` normalized integers (`coord_mode: \"norm\"`) relative to target `window`; stop immediately and report if focus fails, a protected window is blocked, or the user triggers emergency stop (`Ctrl+X` / `Ctrl+Shift+X`).",
            cfg.computer_mode.as_str()
        ));
    }

    let prompt = format!(
        "{}{}{}",
        lines.join("\n"),
        skills_prompt_section(cwd, home_dir),
        layered_text
    );

    SystemPromptResult {
        prompt,
        loaded_guides,
    }
}

pub fn estimate_tokens(messages: &[Message]) -> usize {
    fn tok(s: &str) -> f64 {
        let non_ascii = s.chars().filter(|c| !c.is_ascii()).count() as f64;
        let total = s.chars().count() as f64;
        (total - non_ascii) / 3.2 + non_ascii * 0.8
    }

    let mut total = 0.0f64;
    for m in messages {
        match m {
            Message::System { content } | Message::Tool { content, .. } => {
                total += tok(content);
            }
            Message::User {
                content: UserContent::Text(s),
            } => {
                total += tok(s);
            }
            Message::User {
                content: UserContent::Parts(parts),
            } => {
                for p in parts {
                    match p {
                        ContentPart::ImageUrl { .. } => total += 1000.0,
                        ContentPart::Text { text } => total += tok(text),
                    }
                }
            }
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                total += tok(content);
                if !tool_calls.is_empty() {
                    if let Ok(s) = serde_json::to_string(tool_calls) {
                        total += tok(&s);
                    }
                }
            }
        }
    }
    total.round() as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn load_layered_instructions_loads_only_cwd_agents_md_before_mcx_md() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mcx-agents-scope-{}", nanos));
        let home = root.join("home");
        let parent = root.join("parent");
        let cwd = parent.join("project");
        let child = cwd.join("sub");
        let sibling = parent.join("sibling");
        fs::create_dir_all(home.join(".minicodex")).unwrap();
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&sibling).unwrap();

        // Plant AGENTS.md in home, parent, sibling, child, and cwd
        fs::write(home.join("AGENTS.md"), "HOME_AGENTS_MUST_NOT_LOAD").unwrap();
        fs::write(
            home.join(".minicodex").join("AGENTS.md"),
            "HOME_DOT_AGENTS_MUST_NOT_LOAD",
        )
        .unwrap();
        fs::write(parent.join("AGENTS.md"), "PARENT_AGENTS_MUST_NOT_LOAD").unwrap();
        fs::write(sibling.join("AGENTS.md"), "SIBLING_AGENTS_MUST_NOT_LOAD").unwrap();
        fs::write(child.join("AGENTS.md"), "CHILD_AGENTS_MUST_NOT_LOAD").unwrap();
        fs::write(cwd.join("AGENTS.md"), "CWD_AGENTS_RULE").unwrap();
        fs::write(cwd.join("MCX.md"), "CWD_MCX_RULE").unwrap();

        let (text, guides) = load_layered_instructions(&cwd, Some(&home));
        assert!(text.contains("CWD_AGENTS_RULE"));
        assert!(text.contains("CWD_MCX_RULE"));
        assert!(!text.contains("HOME_AGENTS_MUST_NOT_LOAD"));
        assert!(!text.contains("HOME_DOT_AGENTS_MUST_NOT_LOAD"));
        assert!(!text.contains("PARENT_AGENTS_MUST_NOT_LOAD"));
        assert!(!text.contains("SIBLING_AGENTS_MUST_NOT_LOAD"));
        assert!(!text.contains("CHILD_AGENTS_MUST_NOT_LOAD"));

        let pos_agents = text.find("CWD_AGENTS_RULE").unwrap();
        let pos_mcx = text.find("CWD_MCX_RULE").unwrap();
        assert!(
            pos_agents < pos_mcx,
            "<cwd>/AGENTS.md must appear before <cwd>/MCX.md"
        );
        assert!(guides.iter().any(|g| g == "AGENTS.md"));
        assert!(guides.iter().any(|g| g == "MCX.md"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn system_prompt_guides_clean_mcxr_workflow() {
        let ws = std::env::temp_dir();
        let mut cfg =
            crate::config::load_config(&crate::config::CliOverrides::default(), &ws, None, None);
        cfg.model = "deepseek-flash".to_string();
        cfg.computer_mode = crate::config::ComputerMode::Off;
        let sys = build_system_prompt(&ws, &cfg, true, None);
        assert!(sys.prompt.contains("MCXR"));
        assert!(sys.prompt.contains("Batch independent read-only calls"));
        assert!(sys.prompt.contains("structured tool calls"));
        assert!(
            !sys.prompt.contains("computer_mode=off"),
            "disabled computer tool should not be mentioned in system prompt"
        );
        assert!(
            sys.prompt.find("# Rules").unwrap()
                < sys.prompt.find("# Session Context").unwrap(),
            "static prefix must precede dynamic session context"
        );

        cfg.computer_mode = crate::config::ComputerMode::Ask;
        let sys_cua = build_system_prompt(&ws, &cfg, true, None);
        assert!(sys_cua.prompt.contains("computer_mode=ask"));
    }
}
