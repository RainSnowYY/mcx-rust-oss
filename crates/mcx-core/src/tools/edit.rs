//! `edit_file` (4-level fuzzy matching, reindent, multi-file atomic, UTF-8 safe)
//! and `write_file` (create / rewrite / delete with auto-undo snapshot).

use crate::undo::UndoStack;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone)]
pub struct DiffHunk {
    pub start_line: usize,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct FileDiff {
    pub rel_path: String,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone)]
pub struct EditOutput {
    pub text: String,
    pub diffs: Vec<FileDiff>,
}

fn write_text_file(abs: &Path, content: &str) -> std::io::Result<()> {
    // .ps1 must carry a UTF-8 BOM: Windows PowerShell 5.1 decodes BOM-less files with the
    // system ANSI code page, and any Chinese comment breaks the whole script's syntax.
    // Other extensions are written verbatim (a BOM in .bat/.cmd breaks execution).
    let is_ps1 = abs
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("ps1"))
        .unwrap_or(false);
    let data: Vec<u8> = if is_ps1 {
        let body = content.strip_prefix('\u{feff}').unwrap_or(content);
        let mut bytes = Vec::with_capacity(body.len() + 3);
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        bytes.extend_from_slice(body.as_bytes());
        bytes
    } else {
        content.as_bytes().to_vec()
    };

    // Crash-safe write: write to a sibling temp file first, then rename over the target
    // so power loss or mid-write failure never leaves a truncated file behind.
    let parent = abs.parent().unwrap_or_else(|| Path::new("."));
    let fname = abs.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".{}.mcx-tmp-{}-{}",
        fname,
        std::process::id(),
        nanos
    ));
    fs::write(&tmp, &data)?;
    let write_res = match fs::rename(&tmp, abs) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // On Windows, fs::rename may fail if target is temporarily locked or on some FS;
            // fall back to direct write while cleaning up the temp file.
            let _ = fs::remove_file(&tmp);
            fs::write(abs, &data).or(Err(rename_err))
        }
    };
    write_res?;
    let actual_len = fs::metadata(abs)?.len();
    if actual_len != data.len() as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            format!(
                "写后字节数校验失败：期望 {} bytes，实际 {} bytes",
                data.len(),
                actual_len
            ),
        ));
    }
    Ok(())
}

pub fn mtime_of(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

/// Canonicalized / lexically-normalized key for `read_stamps` so `./src/a.rs`, `src\a.rs`,
/// and `src/a.rs` always hit the same `mtime` stale-guard entry on every platform.
pub fn canonical_stamp_path(abs: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(abs) {
        return c;
    }
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn find_read_stamp(
    abs: &Path,
    read_stamps: &HashMap<PathBuf, Option<SystemTime>>,
) -> Option<Option<SystemTime>> {
    let canon = canonical_stamp_path(abs);
    if let Some(v) = read_stamps.get(&canon) {
        return Some(*v);
    }
    if let Some(v) = read_stamps.get(abs) {
        return Some(*v);
    }
    let want = normalize_group_key(abs);
    read_stamps
        .iter()
        .find(|(k, _)| normalize_group_key(k) == want)
        .map(|(_, v)| *v)
}

fn stale_note(abs: &Path, read_stamps: &HashMap<PathBuf, Option<SystemTime>>) -> Option<String> {
    if let Some(prev) = find_read_stamp(abs, read_stamps) {
        if prev != mtime_of(abs) {
            return Some(
                "⚠ 此文件在你读取之后被外部改动过，请重新 read_file 确认再继续改".to_string(),
            );
        }
    }
    None
}

fn normalize_unicode_punct(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

fn find_all_matches_normalized(haystack: &[String], needle: &[String]) -> Vec<usize> {
    let mut hits = Vec::new();
    if needle.is_empty() || needle.len() > haystack.len() {
        return hits;
    }
    let norm_needle: Vec<String> = needle.iter().map(|l| normalize_unicode_punct(l)).collect();
    for i in 0..=(haystack.len() - needle.len()) {
        let mut ok = true;
        for j in 0..needle.len() {
            if normalize_unicode_punct(&haystack[i + j]) != norm_needle[j] {
                ok = false;
                break;
            }
        }
        if ok {
            hits.push(i);
        }
    }
    hits
}

fn find_all_matches(haystack: &[String], needle: &[String], fuzzy: bool) -> Vec<usize> {
    let mut hits = Vec::new();
    if needle.is_empty() || needle.len() > haystack.len() {
        return hits;
    }
    for i in 0..=(haystack.len() - needle.len()) {
        let mut ok = true;
        for j in 0..needle.len() {
            let a = if fuzzy {
                haystack[i + j].trim()
            } else {
                haystack[i + j].as_str()
            };
            let b = if fuzzy {
                needle[j].trim()
            } else {
                needle[j].as_str()
            };
            if a != b {
                ok = false;
                break;
            }
        }
        if ok {
            hits.push(i);
        }
    }
    hits
}

/// Strip `NNN: ` prefixes when every line of `old_lines` has consecutive line numbers from `read_file`.
fn strip_read_line_numbers(lines: &[String]) -> Option<Vec<String>> {
    if lines.is_empty() {
        return None;
    }
    let mut nums = Vec::with_capacity(lines.len());
    let mut stripped = Vec::with_capacity(lines.len());
    for line in lines {
        let trimmed = line.trim_start();
        let colon = trimmed.find(':')?;
        let num_str = &trimmed[..colon];
        if num_str.is_empty() || !num_str.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let num: usize = num_str.parse().ok()?;
        nums.push(num);
        let after = &trimmed[colon + 1..];
        let body = after.strip_prefix(' ').unwrap_or(after);
        stripped.push(body.to_string());
    }
    for i in 1..nums.len() {
        if nums[i] != nums[i - 1] + 1 {
            return None;
        }
    }
    Some(stripped)
}

fn leading_ws(s: &str) -> &str {
    let end = s
        .char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    &s[..end]
}

fn reindent_replacement(
    matched_orig: &[String],
    old_lines: &[String],
    new_lines: &[String],
) -> Vec<String> {
    let target_indent = matched_orig
        .iter()
        .find(|l| !l.trim().is_empty())
        .map(|l| leading_ws(l))
        .unwrap_or("");
    let source_indent = old_lines
        .iter()
        .find(|l| !l.trim().is_empty())
        .map(|l| leading_ws(l))
        .unwrap_or("");
    if target_indent == source_indent {
        return new_lines.to_vec();
    }
    let delta = target_indent.len() as isize - source_indent.len() as isize;
    let pad_char = if target_indent.contains('\t') && !target_indent.contains(' ') {
        '\t'
    } else {
        ' '
    };
    new_lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                return l.clone();
            }
            if delta > 0 {
                let mut out = String::with_capacity(delta as usize + l.len());
                for _ in 0..delta {
                    out.push(pad_char);
                }
                out.push_str(l);
                out
            } else {
                let remove = leading_ws(l).len().min((-delta) as usize);
                l[remove..].to_string()
            }
        })
        .collect()
}

fn char_slice(s: &str, start_char: usize, end_char: usize) -> String {
    s.chars()
        .skip(start_char)
        .take(end_char.saturating_sub(start_char))
        .collect()
}

fn find_closest_hint(file_lines: &[String], old_lines: &[String]) -> String {
    let cands: Vec<(usize, &str)> = old_lines
        .iter()
        .enumerate()
        .map(|(i, l)| (i, l.trim()))
        .filter(|(_, l)| l.chars().count() >= 6)
        .collect();
    if cands.is_empty() {
        return String::new();
    }

    struct Best<'a> {
        i: usize,
        l: &'a str,
        at: usize,
        score: f64,
        weight: f64,
    }

    let mut best: Option<Best> = None;
    for (i, cand) in cands {
        let mut score = 0.0f64;
        let mut at = 0usize;
        for (j, fl) in file_lines.iter().enumerate() {
            let line = fl.trim();
            if line.is_empty() {
                continue;
            }
            if line == cand {
                score = 100.0;
                at = j;
                break;
            }
            if line.contains(cand) || cand.contains(line) {
                let s = 50.0 + (cand.len().min(line.len()).min(40) as f64) / 100.0;
                if s > score {
                    score = s;
                    at = j;
                }
            }
        }
        let weight = score + (cand.len().min(40) as f64) / 1000.0;
        if score > 0.0 && best.as_ref().map(|b| weight > b.weight).unwrap_or(true) {
            best = Some(Best {
                i,
                l: cand,
                at,
                score,
                weight,
            });
        }
    }

    let Some(best) = best else {
        return String::new();
    };

    let s = best.at.saturating_sub(2);
    let e = file_lines.len().min(best.at + old_lines.len().max(2) + 2);
    let preview: String = file_lines[s..e]
        .iter()
        .enumerate()
        .map(|(k, l)| format!("{}: {}", s + k + 1, l))
        .collect::<Vec<_>>()
        .join("\n");

    let mut diag = String::new();
    if (best.score - 100.0).abs() < f64::EPSILON {
        let start_rel = best.at as isize - best.i as isize;
        for (k, old_l) in old_lines.iter().enumerate() {
            let pos = start_rel + k as isize;
            let want = old_l.trim();
            let got = if pos >= 0 && (pos as usize) < file_lines.len() {
                file_lines[pos as usize].trim()
            } else {
                "<文件结束>"
            };
            if want == got {
                continue;
            }
            let ch = want
                .chars()
                .zip(got.chars())
                .take_while(|(a, b)| a == b)
                .count();
            diag = format!(
                "\n首行对上了，但你的第 {} 行与文件第 {} 行对不上，从第 {} 个字符开始不同：\n  期望：…{}\n  实际：…{}",
                k + 1,
                pos + 1,
                ch,
                char_slice(want, ch.saturating_sub(20), ch + 30),
                char_slice(got, ch.saturating_sub(20), ch + 30),
            );
            break;
        }
    } else {
        let expected = best.l;
        let actual = file_lines[best.at].trim();
        let ch = expected
            .chars()
            .zip(actual.chars())
            .take_while(|(a, b)| a == b)
            .count();
        diag = format!(
            "\n最接近的是你的第 {} 行 ↔ 文件第 {} 行，从第 {} 个字符开始不同：\n  期望：…{}\n  实际：…{}",
            best.i + 1,
            best.at + 1,
            ch,
            char_slice(expected, ch.saturating_sub(20), ch + 30),
            char_slice(actual, ch.saturating_sub(20), ch + 30),
        );
    }

    format!(
        "{}\n文件里最接近的片段（第 {}-{} 行）：\n{}",
        diag,
        s + 1,
        e,
        preview
    )
}

struct SingleEdit {
    path: Option<String>,
    old_text: String,
    new_text: String,
    replace_all: bool,
}

/// Pure staged edit plan for one file (computed without mutating disk).
#[derive(Debug, Clone)]
pub struct PlannedFileEdit {
    pub rel: String,
    pub abs: PathBuf,
    pub output: String,
    pub line_count: usize,
    pub applied: usize,
    pub hunks: Vec<DiffHunk>,
    pub notes: Vec<String>,
}

fn normalize_group_key(abs: &Path) -> String {
    let canon = fs::canonicalize(abs).unwrap_or_else(|_| {
        let mut out = PathBuf::new();
        for comp in abs.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        out
    });
    let s = canon.to_string_lossy().replace('\\', "/");
    if std::path::MAIN_SEPARATOR == '\\' {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Phase 1 (pure validation & patch computation): validates every edit across every target file,
/// computes fuzzy matches, reindentation, and diff hunks without touching disk.
pub fn plan_edits(
    args: &Value,
    cwd: &Path,
    read_stamps: &HashMap<PathBuf, Option<SystemTime>>,
) -> Result<Vec<PlannedFileEdit>, String> {
    let default_path = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let mut edits: Vec<SingleEdit> = Vec::new();
    if let Some(arr) = args.get("edits").and_then(Value::as_array) {
        for item in arr {
            edits.push(SingleEdit {
                path: item
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                old_text: item
                    .get("old_text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                new_text: item
                    .get("new_text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                replace_all: item
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
    } else if args.get("old_text").and_then(Value::as_str).is_some()
        && args.get("new_text").and_then(Value::as_str).is_some()
    {
        edits.push(SingleEdit {
            path: None,
            old_text: args["old_text"].as_str().unwrap_or("").to_string(),
            new_text: args["new_text"].as_str().unwrap_or("").to_string(),
            replace_all: args
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }

    if edits.is_empty() {
        return Err("请提供 old_text/new_text 或 edits 数组".to_string());
    }
    if default_path.is_empty() && !edits.iter().any(|e| e.path.is_some()) {
        return Err("缺少 path 参数".to_string());
    }

    // Group edits by canonicalized/normalized absolute target path while preserving order
    type EditGroup<'a> = (String, PathBuf, Vec<(usize, &'a SingleEdit)>);
    let mut group_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, EditGroup<'_>> = HashMap::new();
    for (idx, ed) in edits.iter().enumerate() {
        let rel = ed
            .path
            .as_deref()
            .unwrap_or(&default_path)
            .trim()
            .to_string();
        if rel.is_empty() {
            return Err(format!("第 {} 处修改缺少 path", idx + 1));
        }
        let abs = cwd.join(&rel);
        let key = normalize_group_key(&abs);
        groups
            .entry(key)
            .or_insert_with_key(|k| {
                group_order.push(k.clone());
                (rel, abs, Vec::new())
            })
            .2
            .push((idx, ed));
    }

    // Stage EVERY file before touching disk (multi-file atomic)
    let mut staged: Vec<PlannedFileEdit> = Vec::new();
    for key in &group_order {
        let (rel, abs, list) = &groups[key];
        if !abs.exists() {
            return Err(format!("文件不存在：{}（新建文件请用 write_file）", rel));
        }
        let bytes = fs::read(abs).map_err(|e| format!("读取 {} 失败：{}", rel, e))?;
        // Strip a UTF-8 BOM before matching: otherwise the first line never matches the
        // model's `old_text`, and every edit to a BOM-prefixed file fails mysteriously.
        let bytes = bytes
            .strip_prefix(&[0xEF, 0xBB, 0xBF][..])
            .map(|b| b.to_vec())
            .unwrap_or(bytes);
        let original = String::from_utf8(bytes).map_err(|_| {
            format!(
                "{} 不是合法 UTF-8（可能是 GBK 等编码），写回会把中文改成乱码，已拒绝修改。请改用 shell 处理，或先转成 UTF-8。",
                rel
            )
        })?;
        let had_crlf = original.contains("\r\n");
        let normalized = original.replace("\r\n", "\n");
        let mut file_lines: Vec<String> = normalized.split('\n').map(ToString::to_string).collect();
        let mut diff_hunks: Vec<DiffHunk> = Vec::new();
        let mut note_set: HashSet<String> = HashSet::new();
        let mut notes: Vec<String> = Vec::new();
        let is_stale = if let Some(sn) = stale_note(abs, read_stamps) {
            note_set.insert(sn.clone());
            notes.push(sn);
            true
        } else {
            false
        };
        let mut applied = 0usize;

        for (idx, ed) in list {
            let old_norm = ed.old_text.replace("\r\n", "\n");
            let new_norm = ed.new_text.replace("\r\n", "\n");
            if old_norm.is_empty() {
                return Err(format!("第 {} 处修改的 old_text 为空", idx + 1));
            }
            let mut old_lines: Vec<String> =
                old_norm.split('\n').map(ToString::to_string).collect();
            let new_lines: Vec<String> = new_norm.split('\n').map(ToString::to_string).collect();

            let mut hits = find_all_matches(&file_lines, &old_lines, false);
            let mut used_fuzzy = false;

            if hits.is_empty() {
                if let Some(denumbered) = strip_read_line_numbers(&old_lines) {
                    let h = find_all_matches(&file_lines, &denumbered, false);
                    if !h.is_empty() {
                        hits = h;
                        old_lines = denumbered;
                        let n = "已忽略 old_text 里的行号".to_string();
                        if note_set.insert(n.clone()) {
                            notes.push(n);
                        }
                    }
                }
            }

            // Conditional mtime stale guard: when the file changed externally after `read_file`,
            // allow only exact unique matches and disable fuzzy matching to prevent mis-edits.
            if hits.is_empty() && !is_stale {
                let h = find_all_matches(&file_lines, &old_lines, true);
                if !h.is_empty() {
                    hits = h;
                    used_fuzzy = true;
                    let n = "原片段对不上，用了模糊匹配并自动对齐缩进".to_string();
                    if note_set.insert(n.clone()) {
                        notes.push(n);
                    }
                }
            }

            if hits.is_empty() && !is_stale {
                let h = find_all_matches_normalized(&file_lines, &old_lines);
                if !h.is_empty() {
                    hits = h;
                    used_fuzzy = true;
                    let n = "原片段含 Unicode 标点/空格差异，已归一化匹配并对齐缩进".to_string();
                    if note_set.insert(n.clone()) {
                        notes.push(n);
                    }
                }
            }

            if hits.is_empty() {
                let hint = find_closest_hint(&file_lines, &old_lines);
                if is_stale {
                    return Err(format!(
                        "文件 {} 在你上次 read_file 后已被外部修改，已禁用模糊匹配；第 {} 处 old_text 未能精确命中，请先重新 read_file 确认最新内容。{}",
                        rel,
                        idx + 1,
                        hint
                    ));
                }
                return Err(format!(
                    "在 {} 中找不到第 {} 处 old_text（请核对内容，或缩小上下文重新替换）。{}",
                    rel,
                    idx + 1,
                    hint
                ));
            }

            if hits.len() > 1 && !ed.replace_all {
                let line_nums: String = hits
                    .iter()
                    .map(|h| (h + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "第 {} 处 old_text 在 {} 中匹配了 {} 处（第 {} 行），请多带 1-2 行上下文，或传 replace_all: true",
                    idx + 1,
                    rel,
                    hits.len(),
                    line_nums
                ));
            }

            for &pos in hits.iter().rev() {
                let matched_orig = file_lines[pos..pos + old_lines.len()].to_vec();
                let final_new = if used_fuzzy {
                    reindent_replacement(&matched_orig, &old_lines, &new_lines)
                } else {
                    new_lines.clone()
                };
                diff_hunks.push(DiffHunk {
                    start_line: pos + 1,
                    removed: matched_orig,
                    added: final_new.clone(),
                });
                file_lines.splice(pos..pos + old_lines.len(), final_new);
                applied += 1;
            }
        }

        diff_hunks.reverse();
        let line_count = file_lines.len();
        let output = file_lines.join(if had_crlf { "\r\n" } else { "\n" });
        staged.push(PlannedFileEdit {
            rel: rel.clone(),
            abs: abs.clone(),
            output,
            line_count,
            applied,
            hunks: diff_hunks,
            notes,
        });
    }

    Ok(staged)
}

/// Phase 2 (atomic disk commit): snapshots each planned file into `UndoStack`, writes via
/// temp+rename, and rolls back earlier files in this batch if any subsequent write fails.
pub fn apply_edit_plan(
    staged: Vec<PlannedFileEdit>,
    undo_stack: &mut UndoStack,
    read_stamps: &mut HashMap<PathBuf, Option<SystemTime>>,
) -> Result<EditOutput, String> {
    let mut written: Vec<PathBuf> = Vec::with_capacity(staged.len());
    for s in &staged {
        undo_stack.snapshot(&s.abs);
        if let Err(e) = write_text_file(&s.abs, &s.output) {
            // Roll back the current file too in case a fallback direct write partially wrote it.
            undo_stack.restore_in_turn(&s.abs);
            for prev in written.iter().rev() {
                undo_stack.restore_in_turn(prev);
            }
            return Err(format!("写入 {} 失败（已回滚本批全部文件）：{}", s.rel, e));
        }
        written.push(s.abs.clone());
        let canon = canonical_stamp_path(&s.abs);
        if read_stamps.contains_key(&canon) || read_stamps.contains_key(&s.abs) {
            let now_mt = mtime_of(&s.abs);
            read_stamps.insert(canon, now_mt);
            if read_stamps.contains_key(&s.abs) {
                read_stamps.insert(s.abs.clone(), now_mt);
            }
        }
    }

    let text = staged
        .iter()
        .map(|s| {
            let plus: usize = s.hunks.iter().map(|h| h.added.len()).sum();
            let minus: usize = s.hunks.iter().map(|h| h.removed.len()).sum();
            let stats = format!(" (+{} -{} lines)", plus, minus);
            if s.notes.is_empty() {
                format!(
                    "已修改 {}（完成 {} 处替换，共 {} 行）{}",
                    s.rel, s.applied, s.line_count, stats
                )
            } else {
                format!(
                    "已修改 {}（完成 {} 处替换，共 {} 行） · {}{}",
                    s.rel,
                    s.applied,
                    s.line_count,
                    s.notes.join("；"),
                    stats
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let diffs = staged
        .into_iter()
        .map(|s| FileDiff {
            rel_path: s.rel,
            hunks: s.hunks,
        })
        .collect();

    Ok(EditOutput { text, diffs })
}

pub fn edit_file_tool(
    args: &Value,
    cwd: &Path,
    undo_stack: &mut UndoStack,
    read_stamps: &mut HashMap<PathBuf, Option<SystemTime>>,
) -> Result<EditOutput, String> {
    let plan = plan_edits(args, cwd, read_stamps)?;
    apply_edit_plan(plan, undo_stack, read_stamps)
}

pub fn write_file_tool(
    args: &Value,
    cwd: &Path,
    undo_stack: &mut UndoStack,
    read_stamps: &mut HashMap<PathBuf, Option<SystemTime>>,
) -> Result<EditOutput, String> {
    let rel = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if rel.is_empty() {
        return Err("缺少 path 参数".to_string());
    }
    let abs = cwd.join(&rel);

    if args.get("delete").and_then(Value::as_bool) == Some(true) {
        if !abs.exists() {
            return Ok(EditOutput {
                text: format!("文件本就不存在：{}", rel),
                diffs: Vec::new(),
            });
        }
        let old_lines: Vec<String> = fs::read_to_string(&abs)
            .unwrap_or_default()
            .replace("\r\n", "\n")
            .split('\n')
            .take(12)
            .map(ToString::to_string)
            .collect();
        let old_count = fs::read_to_string(&abs).map(|s| s.lines().count()).unwrap_or(0);
        undo_stack.snapshot(&abs);
        fs::remove_file(&abs).map_err(|e| format!("删除 {} 失败：{}", rel, e))?;
        return Ok(EditOutput {
            text: format!("已删除 {} (+0 -{} lines)", rel, old_count),
            diffs: vec![FileDiff {
                rel_path: rel,
                hunks: vec![DiffHunk {
                    start_line: 1,
                    removed: old_lines,
                    added: Vec::new(),
                }],
            }],
        });
    }

    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let existed = abs.exists();
    let old_count = if existed {
        fs::read_to_string(&abs).map(|s| s.lines().count()).unwrap_or(0)
    } else {
        0
    };
    let stale = if existed {
        stale_note(&abs, read_stamps)
    } else {
        None
    };
    let new_lines: Vec<String> = content
        .replace("\r\n", "\n")
        .split('\n')
        .map(ToString::to_string)
        .collect();
    undo_stack.snapshot(&abs);
    if let Some(parent) = abs.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{}", e))?;
    }
    if let Err(e) = write_text_file(&abs, content) {
        undo_stack.restore_in_turn(&abs);
        return Err(format!("写入 {} 失败（已回滚原文件）：{}", rel, e));
    }
    read_stamps.insert(canonical_stamp_path(&abs), mtime_of(&abs));

    let base_msg = if existed {
        format!("已重写 {}（{} 行）", rel, new_lines.len())
    } else {
        format!("已新建 {}（{} 行）", rel, new_lines.len())
    };
    let text = match stale {
        Some(s) => format!("{} · {} (+{} -{} lines)", base_msg, s, new_lines.len(), old_count),
        None => format!("{} (+{} -{} lines)", base_msg, new_lines.len(), old_count),
    };

    Ok(EditOutput {
        text,
        diffs: vec![FileDiff {
            rel_path: rel,
            hunks: vec![DiffHunk {
                start_line: 1,
                removed: Vec::new(),
                added: new_lines.into_iter().take(16).collect(),
            }],
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plan_edits_computes_hunks_without_mutating_disk() {
        let dir = std::env::temp_dir().join(format!("mcx-plan-edit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.rs");
        fs::write(&file, "fn hi() {\n    let a = 1;\n}\n").unwrap();

        let args = json!({
            "path": "sample.rs",
            "old_text": "let a = 1;",
            "new_text": "let a = 2;"
        });
        let stamps = HashMap::new();
        let plan = plan_edits(&args, &dir, &stamps).expect("plan must succeed");
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].applied, 1);
        assert!(plan[0].output.contains("let a = 2;"));
        // Pure plan phase must NOT have mutated the file on disk!
        assert!(fs::read_to_string(&file).unwrap().contains("let a = 1;"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_edits_unicode_punctuation_fallback_matches_curly_quotes_dashes_and_spaces() {
        let dir = std::env::temp_dir().join(format!("mcx-unicode-edit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("doc.txt");
        // Disk file has curly quotes, em-dash, and NBSP/full-width spaces
        fs::write(
            &file,
            "fn note() {\n    // \u{201C}hello\u{201D} \u{2014} \u{2018}world\u{2019}\u{00A0}test\u{3000}ok\n}\n",
        )
        .unwrap();

        let args = json!({
            "path": "doc.txt",
            "old_text": "// \"hello\" - 'world' test ok",
            "new_text": "// \"updated\" - 'ok'"
        });
        let stamps = HashMap::new();
        let plan = plan_edits(&args, &dir, &stamps).expect("unicode fallback must match");
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].applied, 1);
        assert!(plan[0].output.contains("    // \"updated\" - 'ok'"));
        assert!(plan[0].notes.iter().any(|n| n.contains("Unicode")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_edits_groups_equivalent_paths_into_single_file_edit() {
        let dir = std::env::temp_dir().join(format!("mcx-group-edit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(&file, "line1\nline2\nline3\n").unwrap();

        let args = json!({
            "edits": [
                { "path": "a.txt", "old_text": "line1", "new_text": "LINE1" },
                { "path": "./a.txt", "old_text": "line3", "new_text": "LINE3" }
            ]
        });
        let stamps = HashMap::new();
        let plan = plan_edits(&args, &dir, &stamps).expect("equivalent paths must merge");
        assert_eq!(
            plan.len(),
            1,
            "a.txt and ./a.txt must group into 1 staged file"
        );
        assert_eq!(plan[0].applied, 2);
        assert_eq!(plan[0].output, "LINE1\nline2\nLINE3\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_guard_matches_equivalent_path_variants_and_blocks_fuzzy_match() {
        let dir = std::env::temp_dir().join(format!("mcx-stale-edit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        let file = dir.join("src").join("a.rs");
        fs::write(&file, "fn main() {\n    let x = 1;\n}\n").unwrap();

        let mut stamps = HashMap::new();
        // Record a deliberately stale mtime under `src/a.rs`
        stamps.insert(
            canonical_stamp_path(&dir.join("src/a.rs")),
            Some(std::time::UNIX_EPOCH),
        );

        // Model passes `./src/a.rs` with unindented old_text (needs fuzzy match) -> must be blocked!
        let fuzzy_args = json!({
            "path": "./src/a.rs",
            "old_text": "let x = 1;",
            "new_text": "let x = 2;"
        });
        let err = plan_edits(&fuzzy_args, &dir, &stamps).unwrap_err();
        assert!(err.contains("外部修改"), "{err}");

        // Exact match with stale file is still allowed, with a stale warning note.
        let exact_args = json!({
            "path": "./src/a.rs",
            "old_text": "    let x = 1;",
            "new_text": "    let x = 2;"
        });
        let plan = plan_edits(&exact_args, &dir, &stamps).expect("exact match should pass");
        assert!(plan[0].notes.iter().any(|n| n.contains("外部改动")));

        let _ = fs::remove_dir_all(&dir);
    }
}
