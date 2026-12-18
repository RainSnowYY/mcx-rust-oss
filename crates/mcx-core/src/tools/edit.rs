//! `edit_file` (4-level fuzzy matching, reindent, multi-file atomic, UTF-8 safe)
//! and `write_file` (create / rewrite / delete with auto-undo snapshot).

use crate::undo::UndoStack;
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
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

/// Lexically normalized absolute path: drops `.` segments and resolves `..` without
/// touching the filesystem (used as the canonicalization fallback).
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Canonicalized / lexically-normalized key for `read_stamps` so `./src/a.rs`, `src\a.rs`,
/// and `src/a.rs` always hit the same `mtime` stale-guard entry on every platform.
pub fn canonical_stamp_path(abs: &Path) -> PathBuf {
    fs::canonicalize(abs).unwrap_or_else(|_| lexical_normalize(abs))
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

/// Indices where `needle` occurs as a contiguous block inside `haystack`.
fn block_hits<T: PartialEq>(haystack: &[T], needle: &[T]) -> Vec<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    (0..=haystack.len() - needle.len())
        .filter(|&i| haystack[i..i + needle.len()] == needle[..])
        .collect()
}

/// The single contiguous matcher behind every matching rung. `key` projects each line
/// exactly once (never per sliding window), so exact matching borrows, trim-fuzzy
/// matching only trims, and Unicode normalization extracts are amortized over the file.
/// The caller projects the file once too (see `StagedDoc::normalized_lines`).
fn find_all_matches<'a>(
    haystack: &'a [String],
    needle: &'a [String],
    key: impl Fn(&'a str) -> Cow<'a, str>,
) -> Vec<usize> {
    let hay: Vec<Cow<'a, str>> = haystack.iter().map(|l| key(l)).collect();
    let ndl: Vec<Cow<'a, str>> = needle.iter().map(|l| key(l)).collect();
    block_hits(&hay, &ndl)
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

/// Longest prefix of `s` that is at most `limit` bytes **and** ends on a UTF-8 char
/// boundary. Leading whitespace is not necessarily ASCII (e.g. `\u{3000}` is 3 bytes),
/// so byte-counted slicing must be snapped back to a char boundary first.
fn floor_char_boundary(s: &str, limit: usize) -> usize {
    let mut cut = limit.min(s.len());
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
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
                let cut = floor_char_boundary(leading_ws(l), (-delta) as usize);
                l[cut..].to_string()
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

/// Number of leading chars two lines share (used to point at the first divergence).
fn common_prefix_chars(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

/// Best candidate line from `old_lines` for diagnosing a failed match.
struct ClosestLine<'a> {
    old_idx: usize,
    old_text: &'a str,
    file_idx: usize,
    score: f64,
    weight: f64,
}

/// Stage 1 of the miss diagnostic: pick which `old_lines` entry is closest to a line of
/// the file (exact equality scores 100, containment scores 50 + a length tiebreak).
fn pick_closest_line<'a>(file_lines: &[String], old_lines: &'a [String]) -> Option<ClosestLine<'a>> {
    let mut best: Option<ClosestLine<'a>> = None;
    for (i, raw) in old_lines.iter().enumerate() {
        let cand = raw.trim();
        if cand.chars().count() < 6 {
            continue;
        }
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
        if score > 0.0 && best.as_ref().is_none_or(|b| weight > b.weight) {
            best = Some(ClosestLine {
                old_idx: i,
                old_text: cand,
                file_idx: at,
                score,
                weight,
            });
        }
    }
    best
}

/// Stage 2 of the miss diagnostic: render "expected vs actual" at the first differing
/// char plus the surrounding file preview.
fn render_closest_hint(
    file_lines: &[String],
    old_lines: &[String],
    best: &ClosestLine<'_>,
) -> String {
    let s = best.file_idx.saturating_sub(2);
    let e = file_lines.len().min(best.file_idx + old_lines.len().max(2) + 2);
    let preview: String = file_lines[s..e]
        .iter()
        .enumerate()
        .map(|(k, l)| format!("{}: {}", s + k + 1, l))
        .collect::<Vec<_>>()
        .join("\n");

    let diag = if (best.score - 100.0).abs() < f64::EPSILON {
        // First line matched: point at the first following line that diverges.
        let start_rel = best.file_idx as isize - best.old_idx as isize;
        let mut message = String::new();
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
            let ch = common_prefix_chars(want, got);
            message = format!(
                "\n首行对上了，但你的第 {} 行与文件第 {} 行对不上，从第 {} 个字符开始不同：\n  期望：…{}\n  实际：…{}",
                k + 1,
                pos + 1,
                ch,
                char_slice(want, ch.saturating_sub(20), ch + 30),
                char_slice(got, ch.saturating_sub(20), ch + 30),
            );
            break;
        }
        message
    } else {
        let expected = best.old_text;
        let actual = file_lines[best.file_idx].trim();
        let ch = common_prefix_chars(expected, actual);
        format!(
            "\n最接近的是你的第 {} 行 ↔ 文件第 {} 行，从第 {} 个字符开始不同：\n  期望：…{}\n  实际：…{}",
            best.old_idx + 1,
            best.file_idx + 1,
            ch,
            char_slice(expected, ch.saturating_sub(20), ch + 30),
            char_slice(actual, ch.saturating_sub(20), ch + 30),
        )
    };

    format!(
        "{}\n文件里最接近的片段（第 {}-{} 行）：\n{}",
        diag,
        s + 1,
        e,
        preview
    )
}

fn find_closest_hint(file_lines: &[String], old_lines: &[String]) -> String {
    match pick_closest_line(file_lines, old_lines) {
        Some(best) => render_closest_hint(file_lines, old_lines, &best),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Tool argument shapes (typed; the wire adapters stay tolerant of loosely typed
// fields so a model emitting `null` / a number / a wrong type degrades to the
// documented default instead of failing the whole call).
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct SingleEditArg {
    #[serde(default, deserialize_with = "opt_trimmed_string")]
    path: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    old_text: String,
    #[serde(default, deserialize_with = "lenient_string")]
    new_text: String,
    #[serde(default, deserialize_with = "lenient_bool")]
    replace_all: bool,
}

#[derive(Debug, Default, Deserialize)]
struct EditArgs {
    #[serde(default, deserialize_with = "opt_trimmed_string")]
    path: Option<String>,
    #[serde(default, deserialize_with = "lenient_opt_string")]
    old_text: Option<String>,
    #[serde(default, deserialize_with = "lenient_opt_string")]
    new_text: Option<String>,
    #[serde(default, deserialize_with = "lenient_bool")]
    replace_all: bool,
    #[serde(default, deserialize_with = "lenient_edits")]
    edits: Option<Vec<SingleEditArg>>,
}

#[derive(Debug, Default, Deserialize)]
struct WriteFileArgs {
    #[serde(default, deserialize_with = "opt_trimmed_string")]
    path: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    content: String,
    #[serde(default, deserialize_with = "lenient_bool")]
    delete: bool,
}

fn lenient_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value.as_str().unwrap_or_default().to_owned())
}

fn lenient_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value.as_str().map(ToOwned::to_owned))
}

fn opt_trimmed_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty()))
}

fn lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value.as_bool().unwrap_or(false))
}

fn lenient_edits<'de, D>(deserializer: D) -> Result<Option<Vec<SingleEditArg>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value.as_array().map(|items| {
        items
            .iter()
            .map(|item| serde_json::from_value(item.clone()).unwrap_or_default())
            .collect()
    }))
}

/// One edit after both accepted argument shapes (`edits` array / top-level pair) are
/// normalized into the same form.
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
    let canon = fs::canonicalize(abs).unwrap_or_else(|_| lexical_normalize(abs));
    let s = canon.to_string_lossy().replace('\\', "/");
    if std::path::MAIN_SEPARATOR == '\\' {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Phase 1 (pure validation & patch computation): validates every edit across every target
/// file, computes fuzzy matches, reindentation, and diff hunks without touching disk.
pub fn plan_edits(
    args: &Value,
    cwd: &Path,
    read_stamps: &HashMap<PathBuf, Option<SystemTime>>,
) -> Result<Vec<PlannedFileEdit>, String> {
    let (default_path, edits) = parse_edits(args)?;
    let groups = group_by_file(cwd, &default_path, edits)?;
    groups
        .into_iter()
        .map(|group| stage_file(group, read_stamps))
        .collect()
}

/// Normalize both accepted argument shapes (`edits: [...]` or top-level
/// `old_text`/`new_text`) into one ordered edit list.
fn parse_edits(args: &Value) -> Result<(String, Vec<SingleEdit>), String> {
    let args: EditArgs = serde_json::from_value(args.clone()).unwrap_or_default();
    let default_path = args.path.unwrap_or_default();
    let mut edits: Vec<SingleEdit> = Vec::new();

    if let Some(items) = args.edits {
        for item in items {
            edits.push(SingleEdit {
                path: item.path,
                old_text: item.old_text,
                new_text: item.new_text,
                replace_all: item.replace_all,
            });
        }
    } else if args.old_text.is_some() && args.new_text.is_some() {
        edits.push(SingleEdit {
            path: None,
            old_text: args.old_text.unwrap_or_default(),
            new_text: args.new_text.unwrap_or_default(),
            replace_all: args.replace_all,
        });
    }

    if edits.is_empty() {
        return Err("请提供 old_text/new_text 或 edits 数组".to_string());
    }
    if default_path.is_empty() && !edits.iter().any(|e| e.path.is_some()) {
        return Err("缺少 path 参数".to_string());
    }
    Ok((default_path, edits))
}

/// All edits targeting one file, in first-seen order; the stored index is the 0-based
/// edit position (reported 1-based in error messages).
struct EditGroup {
    rel: String,
    abs: PathBuf,
    edits: Vec<(usize, SingleEdit)>,
}

/// Group edits by canonicalized/normalized absolute path while preserving first-seen order.
fn group_by_file(
    cwd: &Path,
    default_path: &str,
    edits: Vec<SingleEdit>,
) -> Result<Vec<EditGroup>, String> {
    let mut groups: Vec<EditGroup> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    for (idx, edit) in edits.into_iter().enumerate() {
        let rel = edit
            .path
            .as_deref()
            .unwrap_or(default_path)
            .trim()
            .to_string();
        if rel.is_empty() {
            return Err(format!("第 {} 处修改缺少 path", idx + 1));
        }
        let abs = cwd.join(&rel);
        let key = normalize_group_key(&abs);
        match index_by_key.entry(key) {
            Entry::Occupied(slot) => groups[*slot.get()].edits.push((idx, edit)),
            Entry::Vacant(slot) => {
                slot.insert(groups.len());
                groups.push(EditGroup {
                    rel,
                    abs,
                    edits: vec![(idx, edit)],
                });
            }
        }
    }
    Ok(groups)
}

/// Mutable staging state for one file: the in-memory line buffer plus every note and
/// hunk accumulated while replaying the file's edits in order.
struct StagedDoc {
    rel: String,
    lines: Vec<String>,
    norm_lines: Option<Vec<String>>,
    hunks: Vec<DiffHunk>,
    notes: Vec<String>,
    seen_notes: HashSet<String>,
    applied: usize,
    is_stale: bool,
}

impl StagedDoc {
    fn add_note(&mut self, note: impl Into<String>) {
        let note = note.into();
        if self.seen_notes.insert(note.clone()) {
            self.notes.push(note);
        }
    }

    /// Whole-file Unicode normalization, computed once on first use and invalidated
    /// after every edit (so repeated fallback searches never re-normalize per window).
    fn normalized_lines(&mut self) -> &[String] {
        if self.norm_lines.is_none() {
            let normalized: Vec<String> =
                self.lines.iter().map(|l| normalize_unicode_punct(l)).collect();
            self.norm_lines = Some(normalized);
        }
        self.norm_lines.as_deref().unwrap_or(&[])
    }
}

/// Read one target file and replay its edits purely in memory (BOM stripping, CRLF
/// preservation, stale-mtime guard and UTF-8 validation all enforced here).
fn stage_file(
    group: EditGroup,
    read_stamps: &HashMap<PathBuf, Option<SystemTime>>,
) -> Result<PlannedFileEdit, String> {
    let EditGroup { rel, abs, edits } = group;
    if !abs.exists() {
        return Err(format!("文件不存在：{}（新建文件请用 write_file）", rel));
    }
    let bytes = fs::read(&abs).map_err(|e| format!("读取 {} 失败：{}", rel, e))?;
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
    let mut doc = StagedDoc {
        rel,
        lines: normalized.split('\n').map(ToString::to_string).collect(),
        norm_lines: None,
        hunks: Vec::new(),
        notes: Vec::new(),
        seen_notes: HashSet::new(),
        applied: 0,
        is_stale: false,
    };
    if let Some(note) = stale_note(&abs, read_stamps) {
        doc.is_stale = true;
        doc.add_note(note);
    }

    for (idx, edit) in &edits {
        apply_one_edit(&mut doc, *idx, edit)?;
    }

    let mut hunks = doc.hunks;
    hunks.reverse();
    let line_count = doc.lines.len();
    let output = doc.lines.join(if had_crlf { "\r\n" } else { "\n" });
    Ok(PlannedFileEdit {
        rel: doc.rel,
        abs,
        output,
        line_count,
        applied: doc.applied,
        hunks,
        notes: doc.notes,
    })
}

/// Apply a single edit to the staged document.
///
/// Matching ladder (each rung records a note when used):
///   1. exact match
///   2. `NNN: ` read_file line-number prefixes stripped, then exact
///   3. trim-fuzzy match (indentation / trailing whitespace differs)
///   4. Unicode punctuation / space normalization
///
/// Rungs 3–4 are disabled when the file changed on disk since `read_file` (stale guard).
fn apply_one_edit(doc: &mut StagedDoc, idx: usize, edit: &SingleEdit) -> Result<(), String> {
    let old_norm = edit.old_text.replace("\r\n", "\n");
    let new_norm = edit.new_text.replace("\r\n", "\n");
    if old_norm.is_empty() {
        return Err(format!("第 {} 处修改的 old_text 为空", idx + 1));
    }
    let mut old_lines: Vec<String> = old_norm.split('\n').map(ToString::to_string).collect();
    let new_lines: Vec<String> = new_norm.split('\n').map(ToString::to_string).collect();

    let mut hits = find_all_matches(&doc.lines, &old_lines, Cow::Borrowed);
    let mut used_fuzzy = false;

    if hits.is_empty() {
        if let Some(denumbered) = strip_read_line_numbers(&old_lines) {
            let h = find_all_matches(&doc.lines, &denumbered, Cow::Borrowed);
            if !h.is_empty() {
                hits = h;
                old_lines = denumbered;
                doc.add_note("已忽略 old_text 里的行号");
            }
        }
    }

    // Conditional mtime stale guard: when the file changed externally after `read_file`,
    // allow only exact matches and disable fuzzy matching to prevent mis-edits.
    if hits.is_empty() && !doc.is_stale {
        let h = find_all_matches(&doc.lines, &old_lines, |l| Cow::Borrowed(l.trim()));
        if !h.is_empty() {
            hits = h;
            used_fuzzy = true;
            doc.add_note("原片段对不上，用了模糊匹配并自动对齐缩进");
        }
    }

    if hits.is_empty() && !doc.is_stale {
        let norm_needle: Vec<String> =
            old_lines.iter().map(|l| normalize_unicode_punct(l)).collect();
        let h = block_hits(doc.normalized_lines(), &norm_needle);
        if !h.is_empty() {
            hits = h;
            used_fuzzy = true;
            doc.add_note("原片段含 Unicode 标点/空格差异，已归一化匹配并对齐缩进");
        }
    }

    if hits.is_empty() {
        let hint = find_closest_hint(&doc.lines, &old_lines);
        return Err(if doc.is_stale {
            format!(
                "文件 {} 在你上次 read_file 后已被外部修改，已禁用模糊匹配；第 {} 处 old_text 未能精确命中，请先重新 read_file 确认最新内容。{}",
                doc.rel,
                idx + 1,
                hint
            )
        } else {
            format!(
                "在 {} 中找不到第 {} 处 old_text（请核对内容，或缩小上下文重新替换）。{}",
                doc.rel,
                idx + 1,
                hint
            )
        });
    }

    if hits.len() > 1 && !edit.replace_all {
        let line_nums: String = hits
            .iter()
            .map(|h| (h + 1).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "第 {} 处 old_text 在 {} 中匹配了 {} 处（第 {} 行），请多带 1-2 行上下文，或传 replace_all: true",
            idx + 1,
            doc.rel,
            hits.len(),
            line_nums
        ));
    }

    // Splice back-to-front so earlier hit positions stay valid.
    for &pos in hits.iter().rev() {
        let matched_orig = doc.lines[pos..pos + old_lines.len()].to_vec();
        let final_new = if used_fuzzy {
            reindent_replacement(&matched_orig, &old_lines, &new_lines)
        } else {
            new_lines.clone()
        };
        doc.hunks.push(DiffHunk {
            start_line: pos + 1,
            removed: matched_orig,
            added: final_new.clone(),
        });
        doc.lines.splice(pos..pos + old_lines.len(), final_new);
        doc.norm_lines = None;
        doc.applied += 1;
    }
    Ok(())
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
    let args: WriteFileArgs = serde_json::from_value(args.clone()).unwrap_or_default();
    let Some(rel) = args.path else {
        return Err("缺少 path 参数".to_string());
    };
    let abs = cwd.join(&rel);

    if args.delete {
        if !abs.exists() {
            return Ok(EditOutput {
                text: format!("文件本就不存在：{}", rel),
                diffs: Vec::new(),
            });
        }
        // Read once: the diff preview shows the first 12 lines, the count covers the whole file.
        let raw = fs::read_to_string(&abs).unwrap_or_default();
        let old_lines: Vec<String> = raw
            .replace("\r\n", "\n")
            .split('\n')
            .take(12)
            .map(ToString::to_string)
            .collect();
        let old_count = raw.lines().count();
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

    let content = args.content;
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
    if let Err(e) = write_text_file(&abs, &content) {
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

    #[test]
    fn reindent_with_full_width_space_indent_never_slices_inside_a_char() {
        // `\u{3000}` is 3 bytes: removing a 4-byte indent delta must snap back to a char boundary.
        assert_eq!(floor_char_boundary("\u{3000}\u{3000}x", 4), 3);
        assert_eq!(floor_char_boundary("  abc", 1), 1);
        assert_eq!(floor_char_boundary("abc", 9), 3);

        let dir = std::env::temp_dir().join(format!("mcx-fw-reindent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f.rs");
        // File line has no indentation; the model's old_text carries a 4-space indent
        // (delta = -4), and the replacement carries full-width-space indentation.
        fs::write(&file, "fn main() {\nlet x = 1;\n}\n").unwrap();

        let args = json!({
            "path": "f.rs",
            "old_text": "    let x = 1;",
            "new_text": "\u{3000}\u{3000}let x = 2;"
        });
        let stamps = HashMap::new();
        let plan = plan_edits(&args, &dir, &stamps).expect("full-width indentation must not panic");
        assert_eq!(plan[0].applied, 1);
        // One 3-byte full-width space fits inside the 4-byte budget; the second must stay intact.
        assert_eq!(plan[0].output, "fn main() {\n\u{3000}let x = 2;\n}\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn typed_edit_args_treat_wrongly_typed_fields_as_absent() {
        let dir = std::env::temp_dir().join(format!("mcx-typed-args-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "one\none\n").unwrap();
        let stamps = HashMap::new();

        // `replace_all: "yes"` is not a bool -> behaves like `false`, so two hits still error out.
        let args = json!({
            "path": "a.txt",
            "old_text": "one",
            "new_text": "two",
            "replace_all": "yes"
        });
        let err = plan_edits(&args, &dir, &stamps).unwrap_err();
        assert!(err.contains("匹配了 2 处"), "{err}");

        // A non-string `path` behaves like a missing path instead of failing deserialization.
        let bad_path = json!({ "path": 123, "old_text": "one", "new_text": "two" });
        let err = plan_edits(&bad_path, &dir, &stamps).unwrap_err();
        assert!(err.contains("缺少 path 参数"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }
}
