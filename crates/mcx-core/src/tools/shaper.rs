//! Error-aware shell output shaper: ANSI cleanup, head+error-excerpt+tail truncation,
//! spillover log, and structured compact summaries for context folding.

use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 12_000;
const PLAIN_HEAD_CHARS: usize = 4_000;
const PLAIN_TAIL_CHARS: usize = 6_000;
const ERR_HEAD_CHARS: usize = 2_000;
const ERR_EXCERPT_CHARS: usize = 3_500;
const ERR_TAIL_CHARS: usize = 5_000;
const ERR_CONTEXT_RADIUS: usize = 2;

static SHELL_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn next_seq() -> u64 {
    SHELL_SEQ.fetch_add(1, Ordering::Relaxed)
}

pub fn spill_dir() -> PathBuf {
    std::env::temp_dir().join(format!("mcx_shell_logs_{}", std::process::id()))
}

pub fn cleanup_spill_logs() {
    let _ = std::fs::remove_dir_all(spill_dir());
}

pub fn clean_shell_text(raw: &str) -> String {
    static OSC_RE: OnceLock<Regex> = OnceLock::new();
    static CSI_RE: OnceLock<Regex> = OnceLock::new();
    static ESC_RE: OnceLock<Regex> = OnceLock::new();
    static NL_RE: OnceLock<Regex> = OnceLock::new();

    let osc = OSC_RE.get_or_init(|| {
        Regex::new(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").expect("INVARIANT: static regex")
    });
    let csi = CSI_RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("INVARIANT: static regex")
    });
    let esc = ESC_RE.get_or_init(|| Regex::new(r"\x1b[@-_]").expect("INVARIANT: static regex"));
    let nl = NL_RE.get_or_init(|| Regex::new(r"\n{4,}").expect("INVARIANT: static regex"));

    let s = osc.replace_all(raw, "");
    let s = csi.replace_all(&s, "");
    let s = esc.replace_all(&s, "");
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    nl.replace_all(&s, "\n\n\n").into_owned()
}

/// Deterministic error-line detector for Rust, Python, JS/TS, C/C++, Go, and test runners.
pub fn is_error_line(line: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?i)\berror(\[E\d+\])?\s*:|\bfatal error\b|\bFAILED\b|panicked at|Traceback \(most recent|AssertionError|SyntaxError|TypeError|ReferenceError|ModuleNotFoundError|ImportError|undefined reference|cannot find (value|type|function|macro|module)|thread '.+' panicked|^\s*-->\s+\S+:\d+"
        )
        .expect("INVARIANT: static regex")
    });
    re.is_match(line)
}

#[derive(Debug, Clone)]
pub struct ShapedOutput {
    pub text: String,
    pub truncated: bool,
    pub spillover_path: Option<PathBuf>,
    pub matched_error_lines: Vec<usize>,
    pub first_error_snippet: Option<String>,
}

fn extract_middle_error_excerpts(
    lines: &[&str],
    start_idx: usize,
    end_idx: usize,
    budget_chars: usize,
) -> (String, Vec<usize>, Option<String>) {
    if start_idx >= end_idx || end_idx > lines.len() || budget_chars == 0 {
        return (String::new(), Vec::new(), None);
    }
    let mut hit_lines: Vec<usize> = Vec::new();
    let mut first_snippet: Option<String> = None;
    for (i, line) in lines.iter().enumerate().take(end_idx).skip(start_idx) {
        if is_error_line(line) {
            hit_lines.push(i + 1);
            if first_snippet.is_none() {
                first_snippet = Some(line.trim().chars().take(120).collect());
            }
        }
    }
    if hit_lines.is_empty() {
        return (String::new(), Vec::new(), None);
    }

    let mut windows: Vec<(usize, usize)> = Vec::new();
    for &ln1 in &hit_lines {
        let idx0 = ln1 - 1;
        let lo = idx0.saturating_sub(ERR_CONTEXT_RADIUS).max(start_idx);
        let hi = (idx0 + ERR_CONTEXT_RADIUS + 1).min(end_idx);
        if let Some(last) = windows.last_mut() {
            if lo <= last.1 {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        windows.push((lo, hi));
    }

    let mut out = String::new();
    let mut used = 0usize;
    for (included_windows, &(lo, hi)) in windows.iter().enumerate() {
        let mut block = String::new();
        if included_windows > 0 {
            block.push_str("  ---\n");
        }
        for (offset, line) in lines[lo..hi].iter().enumerate() {
            let line_trimmed: String = line.chars().take(240).collect();
            block.push_str(&format!("{:>5} | {}\n", lo + offset + 1, line_trimmed));
        }
        let block_chars = block.chars().count();
        if used + block_chars > budget_chars {
            if included_windows == 0 {
                let slice: String = block.chars().take(budget_chars).collect();
                out.push_str(&slice);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            break;
        }
        out.push_str(&block);
        used += block_chars;
    }

    (out, hit_lines, first_snippet)
}

fn take_tail_chars(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    s.chars().skip(total - max_chars).collect()
}

/// Cleans ANSI escapes and, when longer than `max_chars`, keeps HEAD + MIDDLE ERROR
/// EXCERPTS + TAIL and writes the full cleaned output into `log_dir/cmd_<seq>.log`.
pub fn shape_output(
    raw: &str,
    max_chars: usize,
    log_dir: Option<&Path>,
    seq: u64,
) -> ShapedOutput {
    let cleaned = clean_shell_text(raw);
    let total_chars = cleaned.chars().count();
    if total_chars <= max_chars {
        let mut hit_lines = Vec::new();
        let mut first_snippet = None;
        for (i, line) in cleaned.lines().enumerate() {
            if is_error_line(line) {
                hit_lines.push(i + 1);
                if first_snippet.is_none() {
                    first_snippet = Some(line.trim().chars().take(120).collect());
                }
            }
        }
        return ShapedOutput {
            text: cleaned,
            truncated: false,
            spillover_path: None,
            matched_error_lines: hit_lines,
            first_error_snippet: first_snippet,
        };
    }

    let spillover_path = log_dir.and_then(|dir| {
        if std::fs::create_dir_all(dir).is_ok() {
            let path = dir.join(format!("cmd_{seq:04}.log"));
            if std::fs::write(&path, cleaned.as_bytes()).is_ok() {
                return Some(path);
            }
        }
        None
    });

    let lines: Vec<&str> = cleaned.lines().collect();
    let total_lines = lines.len().max(1);

    let probe_head_chars = ERR_HEAD_CHARS.min(max_chars / 3);
    let probe_tail_chars = ERR_TAIL_CHARS.min(max_chars / 2);
    let probe_head: String = cleaned.chars().take(probe_head_chars).collect();
    let probe_tail = take_tail_chars(&cleaned, probe_tail_chars);
    let probe_head_lines = probe_head.lines().count();
    let probe_tail_lines = probe_tail.lines().count();
    let mid_start = probe_head_lines.min(lines.len());
    let mid_end = lines.len().saturating_sub(probe_tail_lines).max(mid_start);

    let err_budget =
        ERR_EXCERPT_CHARS.min(max_chars.saturating_sub(probe_head_chars + probe_tail_chars));
    let (err_excerpt, matched_error_lines, first_error_snippet) =
        extract_middle_error_excerpts(&lines, mid_start, mid_end, err_budget);

    let (head, tail, omit_start, omit_end, omitted_chars) = if !err_excerpt.is_empty() {
        let omitted = total_chars.saturating_sub(
            probe_head_chars + probe_tail_chars + err_excerpt.chars().count(),
        );
        let os = (mid_start + 1).min(total_lines);
        let oe = mid_end.max(os);
        (probe_head, probe_tail, os, oe, omitted)
    } else {
        let head_keep = PLAIN_HEAD_CHARS.min(max_chars / 2);
        let tail_keep = PLAIN_TAIL_CHARS.min(max_chars.saturating_sub(head_keep));
        let h: String = cleaned.chars().take(head_keep).collect();
        let t = take_tail_chars(&cleaned, tail_keep);
        let hl = h.lines().count();
        let tl = t.lines().count();
        let os = (hl + 1).min(total_lines);
        let oe = total_lines.saturating_sub(tl).max(os);
        let omitted = total_chars.saturating_sub(head_keep + tail_keep);
        (h, t, os, oe, omitted)
    };

    let err_tag = if matched_error_lines.is_empty() {
        String::new()
    } else {
        let shown: Vec<String> = matched_error_lines
            .iter()
            .take(8)
            .map(|n| n.to_string())
            .collect();
        let more = matched_error_lines.len().saturating_sub(shown.len());
        let suffix = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        format!(
            "; matched {} error line(s) in omitted middle at L{}{}",
            matched_error_lines.len(),
            shown.join(", L"),
            suffix
        )
    };

    let spill_note = match &spillover_path {
        Some(p) => {
            let chunk_end = (omit_start + 199).min(omit_end);
            let hint_path = p.to_string_lossy().replace('\\', "/");
            format!(
                "\n... [truncated {omitted_chars} chars (lines {omit_start}-{omit_end} of {total_lines}{err_tag}); full output saved to `{hint_path}` - continue with `read_file(path=\"{hint_path}\", start_line={omit_start}, end_line={chunk_end})`] ...\n",
            )
        }
        None => format!(
            "\n... [truncated {omitted_chars} chars (lines {omit_start}-{omit_end} of {total_lines}{err_tag})] ...\n"
        ),
    };

    let text = if err_excerpt.is_empty() {
        format!("{head}{spill_note}{tail}")
    } else {
        format!("{head}{spill_note}[middle error excerpts]\n{err_excerpt}[tail]\n{tail}")
    };

    ShapedOutput {
        text,
        truncated: true,
        spillover_path,
        matched_error_lines,
        first_error_snippet,
    }
}

/// One-line structured summary for `shell` tool context folding.
pub fn build_compact_summary(
    command: &str,
    exit_code: i32,
    elapsed_ms: u64,
    shaped: &ShapedOutput,
) -> String {
    let cmd_one_line: String = command
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(90)
        .collect();
    let mut parts = vec![format!(
        "[shell] cmd={} exit={} {}ms",
        cmd_one_line, exit_code, elapsed_ms
    )];
    parts.push(format!("errors={}", shaped.matched_error_lines.len()));
    if let Some(err) = &shaped.first_error_snippet {
        parts.push(format!("first_err={}", err.replace('`', "'")));
    } else if let Some(first_non_empty) = shaped.text.lines().find(|l| !l.trim().is_empty()) {
        let preview: String = first_non_empty.trim().chars().take(100).collect();
        let key = if exit_code == 0 { "out" } else { "first_err" };
        parts.push(format!("{}={}", key, preview.replace('`', "'")));
    }
    if let Some(p) = &shaped.spillover_path {
        parts.push(format!("log={}", p.display()));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_and_spills_large_output() {
        let dir = std::env::temp_dir().join(format!("mcx_shaper_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let big = format!("\x1b[32mSTART\x1b[0m\n{}\nEND_ERR", "x".repeat(20_000));
        let shaped = shape_output(&big, 12_000, Some(&dir), 7);
        assert!(shaped.truncated);
        assert!(shaped.text.contains("START"));
        assert!(shaped.text.contains("END_ERR"));
        assert!(!shaped.text.contains("\x1b[32m"));
        let log = shaped.spillover_path.expect("spillover log created");
        assert!(log.exists());
        assert!(shaped.text.contains("read_file(path=\""));
        assert!(!shaped.text.contains("mx-read"));
        let saved = std::fs::read_to_string(&log).unwrap();
        assert!(saved.len() > 20_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_middle_compile_errors_in_long_log() {
        let mut lines = Vec::new();
        lines.push("Compiling mcxr v3.6".to_string());
        for i in 0..250 {
            lines.push(format!("   Compiling dep_{i:03} v1.0.0 (filler text padding line)"));
        }
        lines.push("error[E0308]: mismatched types".to_string());
        lines.push("  --> crates/mcx-core/src/agent.rs:42:9".to_string());
        lines.push("   | let _ = wrong_type;".to_string());
        for i in 0..300 {
            lines.push(format!("   Compiling tail_dep_{i:03} v1.0.0 (filler text padding line)"));
        }
        lines.push("error: could not compile `mcx-core`".to_string());

        let raw = lines.join("\n");
        assert!(raw.len() > 12_000);
        let dir = std::env::temp_dir().join(format!("mcx_shaper_err_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shaped = shape_output(&raw, 12_000, Some(&dir), 1);
        assert!(shaped.truncated);
        assert!(shaped.text.contains("error[E0308]"));
        assert!(shaped.text.contains("crates/mcx-core/src/agent.rs:42:9"));
        assert!(shaped.text.contains("could not compile `mcx-core`"));
        assert!(shaped.text.contains("read_file(path="));
        assert!(!shaped.text.contains("mx-read"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_summary_labels_clean_exit_preview_as_out() {
        let shaped = shape_output("hello world\nsecond line", 12_000, None, 1);
        let summary = build_compact_summary("echo hello", 0, 3, &shaped);
        assert!(summary.contains("out=hello world"), "{summary}");
        assert!(!summary.contains("first_err="), "{summary}");
        let failed = build_compact_summary("false", 1, 2, &shaped);
        assert!(failed.contains("first_err=hello world"), "{failed}");
    }

    #[test]
    fn spillover_read_file_hint_uses_forward_slashes() {
        let dir = std::env::temp_dir().join(format!("mcx_shaper_slash_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let raw = "ok line\n".repeat(400);
        let shaped = shape_output(&raw, 400, Some(&dir), 7);
        assert!(shaped.truncated);
        assert!(
            !shaped.text.contains("read_file(path=\"" )
                || !shaped
                    .text
                    .split("read_file(path=\"")
                    .nth(1)
                    .and_then(|s| s.split('"').next())
                    .unwrap_or("")
                    .contains('\\'),
            "read_file path hint must not contain unescaped backslashes: {}",
            shaped.text
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}