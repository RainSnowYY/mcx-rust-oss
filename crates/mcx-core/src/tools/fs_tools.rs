//! Read-only filesystem tools: `read_file`, `read_many_files`, `list_files`, `search_files`, `view_image`.

use crate::tools::edit::{canonical_stamp_path, mtime_of};
use crate::tools::{PlatformHooks, ToolResult};
use base64::Engine;
use regex::RegexBuilder;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

pub(crate) const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".venv",
    "venv",
    "__pycache__",
    ".idea",
    ".vscode",
    "coverage",
    ".cache",
];

pub(crate) fn skip_dir_globs() -> Vec<String> {
    let mut args = Vec::with_capacity(SKIP_DIRS.len() * 2);
    for name in SKIP_DIRS {
        args.push("--glob".to_string());
        args.push(format!("!**/{name}/**"));
    }
    args
}

fn normalize_rel_slashes(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub fn glob_to_regex(glob: &str) -> Result<regex::Regex, String> {
    let mut pat = String::from("(?i)");
    let has_slash = glob.contains('/') || glob.contains('\\');
    if !has_slash {
        pat.push_str("(?:^|/)");
    } else {
        pat.push('^');
    }
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    pat.push_str(".*");
                    i += 2;
                    if i < chars.len() && (chars[i] == '/' || chars[i] == '\\') {
                        pat.push_str("(?:/)?");
                        i += 1;
                    }
                    continue;
                }
                pat.push_str("[^/]*");
            }
            '?' => pat.push_str("[^/]"),
            '\\' => pat.push('/'),
            c => pat.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    pat.push('$');
    RegexBuilder::new(&pat).build().map_err(|e| e.to_string())
}

pub(crate) fn resolve_ripgrep(exe_dir: Option<&Path>) -> Option<PathBuf> {
    let names = ["rg.exe", "rg"];
    if let Some(dir) = exe_dir {
        for n in names {
            let p = dir.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for n in names {
        let ok = Command::new(n)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Some(PathBuf::from(n));
        }
    }
    None
}

pub fn read_file_tool(
    rel_path: &str,
    cwd: &Path,
    start_line: Option<usize>,
    end_line: Option<usize>,
    read_stamps: &mut HashMap<PathBuf, Option<SystemTime>>,
) -> ToolResult {
    let abs = cwd.join(rel_path);
    let meta = match fs::metadata(&abs) {
        Ok(m) => m,
        Err(_) => return ToolResult::err(format!("文件不存在：{}", rel_path)),
    };
    if meta.is_dir() {
        return ToolResult::err(format!("{} 是目录，请用 list_files", rel_path));
    }
    const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
    if meta.len() > MAX_FILE_BYTES {
        return ToolResult::err(format!(
            "文件过大（{:.1} MB > 5 MB）：{}，请改用 search_files 或 shell 分段查看",
            meta.len() as f64 / (1024.0 * 1024.0),
            rel_path
        ));
    }
    let bytes = match fs::read(&abs) {
        Ok(b) => b,
        Err(e) => return ToolResult::err(format!("读取失败：{}", e)),
    };
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return ToolResult::err(format!(
            "{} 是二进制文件，无法按文本读取（图片请用 view_image）",
            rel_path
        ));
    }
    read_stamps.insert(canonical_stamp_path(&abs), mtime_of(&abs));

    let raw = String::from_utf8_lossy(&bytes);
    let normalized = raw.replace("\r\n", "\n");
    let all: Vec<&str> = normalized.split('\n').collect();
    let s = start_line.unwrap_or(1).max(1);
    let e = end_line.unwrap_or(s + 499).min(all.len());
    let mut slice = if s <= e && !all.is_empty() {
        all[s - 1..e]
            .iter()
            .enumerate()
            .map(|(idx, l)| format!("{}: {}", s + idx, l))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        String::new()
    };

    const MAX_CHARS: usize = 60_000;
    if slice.chars().count() > MAX_CHARS {
        let truncated: String = slice.chars().take(MAX_CHARS).collect();
        slice = format!(
            "{}\n...(内容过长已截断至 {} 字符，请缩小 start_line / end_line 分段读取)",
            truncated, MAX_CHARS
        );
    }

    ToolResult::ok(format!(
        "[{} 第 {}-{} 行 / 共 {} 行]\n{}",
        rel_path,
        s,
        e,
        all.len(),
        slice
    ))
}

pub fn read_many_files_tool(
    args: &Value,
    cwd: &Path,
    read_stamps: &mut HashMap<PathBuf, Option<SystemTime>>,
) -> ToolResult {
    let paths: Vec<String> = args
        .get("paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(20)
                .collect()
        })
        .unwrap_or_default();

    if paths.is_empty() {
        return ToolResult::err("请提供 paths 文件路径数组");
    }

    let max_lines = args
        .get("max_lines_per_file")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(30, 800))
        .unwrap_or(300);

    let mut blocks = Vec::new();
    let mut total_chars = 0usize;
    let mut ok_count = 0usize;

    for rel in &paths {
        let r = read_file_tool(rel, cwd, Some(1), Some(max_lines), read_stamps);
        if r.ok {
            ok_count += 1;
        }
        let len = r.text.chars().count();
        if total_chars + len > 80_000 {
            blocks.push(format!(
                "[{}] （本批总字数已达 80K 上限，剩余文件请单独用 read_file 读取）",
                rel
            ));
            break;
        }
        blocks.push(r.text);
        total_chars += len;
    }

    ToolResult {
        ok: ok_count > 0,
        text: blocks.join("\n\n"),
        ..Default::default()
    }
}

pub fn list_files_tool(
    rel_dir: &str,
    cwd: &Path,
    glob_filter: Option<&str>,
    exe_dir: Option<&Path>,
) -> ToolResult {
    let target = if rel_dir.trim().is_empty() {
        "."
    } else {
        rel_dir.trim()
    };
    let abs = cwd.join(target);
    if !abs.exists() {
        return ToolResult::err(format!("目录不存在：{}", target));
    }

    let glob = glob_filter.unwrap_or("").trim();
    if !glob.is_empty() {
        if let Some(rg_bin) = resolve_ripgrep(exe_dir) {
            let mut cmd = Command::new(&rg_bin);
            cmd.args(["--no-config", "--files", "--iglob", glob])
                .args(skip_dir_globs())
                .arg(&abs)
                .current_dir(cwd)
                .stdin(Stdio::null());
            if let Ok(output) = cmd.output() {
                if output.status.success() {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let items: Vec<String> = stdout
                        .replace("\r\n", "\n")
                        .lines()
                        .filter(|l| !l.is_empty())
                        .take(400)
                        .map(|p| {
                            let path = Path::new(p);
                            let rel = path.strip_prefix(cwd).unwrap_or(path);
                            normalize_rel_slashes(rel)
                        })
                        .collect();
                    let text = if items.is_empty() {
                        format!("(未找到匹配「{}」的文件)", glob)
                    } else {
                        items.join("\n")
                    };
                    return ToolResult::ok(text);
                }
                if output.status.code() == Some(1) {
                    return ToolResult::ok(format!("(未找到匹配「{}」的文件)", glob));
                }
            }
        }
    }

    let glob_re = if glob.is_empty() {
        None
    } else {
        match glob_to_regex(glob) {
            Ok(r) => Some(r),
            Err(e) => return ToolResult::err(format!("glob 无效：{}", e)),
        }
    };

    let max_depth = if glob_re.is_some() { 10 } else { 5 };
    let mut out: Vec<String> = Vec::new();

    fn walk(
        dir: &Path,
        cwd: &Path,
        depth: usize,
        max_depth: usize,
        glob_re: Option<&regex::Regex>,
        out: &mut Vec<String>,
    ) {
        if depth > max_depth || out.len() >= 400 {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());

        for ent in entries {
            if out.len() >= 400 {
                break;
            }
            let name = ent.file_name().to_string_lossy().to_string();
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let full = ent.path();
            let rel_path = full.strip_prefix(cwd).unwrap_or(&full);
            let rel = normalize_rel_slashes(rel_path);
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() {
                if glob_re.is_none() {
                    out.push(format!("{}/", rel));
                }
                walk(&full, cwd, depth + 1, max_depth, glob_re, out);
            } else if glob_re.map(|re| re.is_match(&rel)).unwrap_or(true) {
                let size = ent
                    .metadata()
                    .ok()
                    .map(|m| format_size(m.len()))
                    .unwrap_or_default();
                if size.is_empty() {
                    out.push(rel);
                } else {
                    out.push(format!("{}  ({})", rel, size));
                }
            }
        }
    }

    walk(&abs, cwd, 0, max_depth, glob_re.as_ref(), &mut out);
    let text = if out.is_empty() {
        if glob.is_empty() {
            "(空目录)".to_string()
        } else {
            format!("(未找到匹配「{}」的文件)", glob)
        }
    } else {
        out.join("\n")
    };
    ToolResult::ok(text)
}

pub fn search_files_tool(args: &Value, cwd: &Path, exe_dir: Option<&Path>) -> ToolResult {
    let files_only = args
        .get("files_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let rel_dir = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let glob_filter = args
        .get("glob")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    if files_only {
        let raw_pat = if !glob_filter.is_empty() {
            glob_filter
        } else {
            query
        };
        if raw_pat.is_empty() {
            return ToolResult::ok("请提供要搜索的文件名关键词 query 或 glob");
        }
        let effective_glob = if raw_pat.contains(['*', '?', '[']) {
            raw_pat.to_string()
        } else if raw_pat.contains('/') || raw_pat.contains('\\') {
            format!("**/*{}*", raw_pat.replace('\\', "/"))
        } else {
            format!("*{raw_pat}*")
        };
        return list_files_tool(rel_dir, cwd, Some(&effective_glob), exe_dir);
    }

    if query.is_empty() {
        return ToolResult::ok("请提供要搜索的关键词 query");
    }
    let ext_filter = args
        .get("ext")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let is_regex = args.get("regex").and_then(Value::as_bool).unwrap_or(false);

    let abs_root = cwd.join(rel_dir);
    let root_meta = match fs::metadata(&abs_root) {
        Ok(m) => m,
        Err(_) => return ToolResult::ok(format!("路径不存在：{}", rel_dir)),
    };

    const MAX_HITS: usize = 200;

    if let Some(rg_bin) = resolve_ripgrep(exe_dir) {
        let mut rg_args: Vec<String> = vec![
            "--no-config".into(),
            "--no-heading".into(),
            "--line-number".into(),
            "--color=never".into(),
            "--ignore-case".into(),
            "--max-filesize".into(),
            "2M".into(),
        ];
        rg_args.extend(skip_dir_globs());
        if !is_regex {
            rg_args.push("--fixed-strings".into());
        }
        if !ext_filter.is_empty() {
            rg_args.push("--glob".into());
            rg_args.push(format!("*.{}", ext_filter.trim_start_matches('.')));
        }
        if !glob_filter.is_empty() {
            rg_args.push("--glob".into());
            rg_args.push(glob_filter.to_string());
        }
        rg_args.push("--".into());
        rg_args.push(query.to_string());

        if let Ok(output) = Command::new(&rg_bin)
            .args(&rg_args)
            .arg(&abs_root)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .output()
        {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
                let lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
                let single = root_meta.is_file();
                let mut parsed: Vec<(String, String)> = Vec::with_capacity(lines.len());
                for l in &lines {
                    // Format strictly as `path:line: content`, normalizing `\` -> `/` ONLY on path!
                    if let Some((path_part, line_no, content)) = split_rg_line(l) {
                        let p = Path::new(path_part);
                        let rel = normalize_rel_slashes(p.strip_prefix(cwd).unwrap_or(p));
                        let clipped: String = content.trim().chars().take(180).collect();
                        parsed.push((rel.clone(), format!("{}:{}: {}", rel, line_no, clipped)));
                    } else if single {
                        if let Some((line_no, content)) = split_single_rg_line(l) {
                            let rel = normalize_rel_slashes(abs_root.strip_prefix(cwd).unwrap_or(&abs_root));
                            let clipped: String = content.trim().chars().take(180).collect();
                            parsed.push((rel.clone(), format!("{}:{}: {}", rel, line_no, clipped)));
                        } else {
                            let raw: String = l.chars().take(220).collect();
                            parsed.push((String::new(), raw));
                        }
                    } else {
                        let raw: String = l.chars().take(220).collect();
                        parsed.push((String::new(), raw));
                    }
                }
                return ToolResult::ok(format_sampled_search_hits(parsed, MAX_HITS, false));
            }
            if output.status.code() == Some(1) {
                return ToolResult::ok(format!("未搜到包含「{}」的内容", query));
            }
        }
    }

    // Pure-Rust fallback traversal (uses the same anti-shadowing distribution + round-robin sampler)
    const FALLBACK_COLLECT_CAP: usize = MAX_HITS * 10;
    let pat = if is_regex {
        query.to_string()
    } else {
        regex::escape(query)
    };
    let re = match RegexBuilder::new(&pat).case_insensitive(true).build() {
        Ok(r) => r,
        Err(e) => return ToolResult::ok(format!("正则表达式无效：{}", e)),
    };
    let glob_re = if glob_filter.is_empty() {
        None
    } else {
        match glob_to_regex(glob_filter) {
            Ok(r) => Some(r),
            Err(e) => return ToolResult::ok(format!("glob 无效：{}", e)),
        }
    };

    let mut hits: Vec<(String, String)> = Vec::new();
    let scan_file = |full: &Path, hits: &mut Vec<(String, String)>| {
        if hits.len() >= FALLBACK_COLLECT_CAP {
            return;
        }
        if !ext_filter.is_empty() {
            let ext = full
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let want = ext_filter.trim_start_matches('.');
            if ext != want {
                return;
            }
        }
        let rel = normalize_rel_slashes(full.strip_prefix(cwd).unwrap_or(full));
        if let Some(gre) = &glob_re {
            if !gre.is_match(&rel) {
                return;
            }
        }
        let Ok(meta) = fs::metadata(full) else { return };
        if meta.len() > 2 * 1024 * 1024 {
            return;
        }
        let Ok(bytes) = fs::read(full) else { return };
        if bytes.contains(&0) {
            return;
        }
        let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
        let mut per_file = 0usize;
        for (i, line) in text.lines().enumerate() {
            if hits.len() >= FALLBACK_COLLECT_CAP || per_file >= MAX_HITS {
                break;
            }
            if re.is_match(line) {
                let clipped: String = line.trim().chars().take(180).collect();
                hits.push((rel.clone(), format!("{}:{}: {}", rel, i + 1, clipped)));
                per_file += 1;
            }
        }
    };

    fn walk_search(
        dir: &Path,
        depth: usize,
        scan: &impl Fn(&Path, &mut Vec<(String, String)>),
        hits: &mut Vec<(String, String)>,
    ) {
        if depth > 10 || hits.len() >= FALLBACK_COLLECT_CAP {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            if hits.len() >= FALLBACK_COLLECT_CAP {
                break;
            }
            let name = ent.file_name().to_string_lossy().to_string();
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() {
                walk_search(&ent.path(), depth + 1, scan, hits);
            } else if ft.is_file() {
                scan(&ent.path(), hits);
            }
        }
    }

    if root_meta.is_file() {
        scan_file(&abs_root, &mut hits);
    } else {
        walk_search(&abs_root, 0, &scan_file, &mut hits);
    }

    if hits.is_empty() {
        return ToolResult::ok(format!("未搜到包含「{}」的内容", query));
    }
    let truncated_collect = hits.len() >= FALLBACK_COLLECT_CAP;
    ToolResult::ok(format_sampled_search_hits(hits, MAX_HITS, truncated_collect))
}

fn format_sampled_search_hits(
    parsed: Vec<(String, String)>,
    max_hits: usize,
    plus_more: bool,
) -> String {
    if parsed.len() <= max_hits {
        return parsed
            .into_iter()
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
            .join("\n");
    }
    let total = parsed.len();
    let mut file_order: Vec<String> = Vec::new();
    let mut buckets: HashMap<String, Vec<String>> = HashMap::new();
    for (file, line) in parsed {
        if !buckets.contains_key(&file) {
            file_order.push(file.clone());
        }
        buckets.entry(file).or_default().push(line);
    }
    let mut counts: Vec<(&str, usize)> = file_order
        .iter()
        .map(|f| (f.as_str(), buckets[f].len()))
        .collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let dist_preview: Vec<String> = counts
        .iter()
        .take(8)
        .map(|(f, n)| {
            let label = if f.is_empty() { "(other)" } else { f };
            format!("{}({})", label, n)
        })
        .collect();
    let banner = format!(
        "[共 {}{} 条命中，分布于 {} 个文件：{}{}; 以下按文件轮询采样 {} 条]",
        total,
        if plus_more { "+" } else { "" },
        file_order.len(),
        dist_preview.join(", "),
        if counts.len() > 8 { ", ..." } else { "" },
        max_hits
    );
    let mut sampled: Vec<String> = Vec::with_capacity(max_hits);
    let mut cursors: Vec<usize> = vec![0; file_order.len()];
    while sampled.len() < max_hits {
        let mut progressed = false;
        for (fi, fname) in file_order.iter().enumerate() {
            if sampled.len() >= max_hits {
                break;
            }
            let bucket = &buckets[fname];
            if cursors[fi] < bucket.len() {
                sampled.push(bucket[cursors[fi]].clone());
                cursors[fi] += 1;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    format!("{}\n{}", banner, sampled.join("\n"))
}

fn split_rg_line(l: &str) -> Option<(&str, &str, &str)> {
    // Handle Windows drive letter like `C:\foo:12:content` by scanning `:<digits>:`
    let bytes = l.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' {
            let num_start = i + 1;
            let mut j = num_start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > num_start && j < bytes.len() && bytes[j] == b':' {
                return Some((&l[..i], &l[num_start..j], &l[j + 1..]));
            }
        }
        i += 1;
    }
    None
}

fn split_single_rg_line(l: &str) -> Option<(&str, &str)> {
    let colon = l.find(':')?;
    let num = &l[..colon];
    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
        Some((num, &l[colon + 1..]))
    } else {
        None
    }
}

/// Load a local image file as a base64 `data:<mime>;base64,...` URL (max 20 MB).
pub fn load_image_data_url(target_path: &Path) -> Result<(String, u64), String> {
    let meta = match fs::metadata(target_path) {
        Ok(m) if m.is_file() => m,
        _ => return Err(format!("图片不存在：{}", target_path.display())),
    };
    if meta.len() > 20 * 1024 * 1024 {
        return Err("图片超过 20 MB 上限".to_string());
    }
    let bytes = fs::read(target_path).map_err(|e| format!("读取图片失败：{}", e))?;
    let ext = target_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        _ => "image/png",
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok((format!("data:{};base64,{}", mime, b64), meta.len()))
}

/// Extract existing local image paths referenced in a user prompt (dragged or pasted paths).
pub fn extract_prompt_image_paths(text: &str, cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let exts = ["png", "jpg", "jpeg", "webp", "gif", "bmp"];
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    let mut check = |raw: &str| {
        let s = raw.trim();
        if s.is_empty() || s.starts_with("http://") || s.starts_with("https://") {
            return;
        }
        let p = Path::new(s);
        let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
            return;
        };
        if !exts.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
            return;
        }
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        };
        if abs.is_file() && !out.contains(&abs) {
            out.push(abs);
        }
    };
    while i < chars.len() {
        if chars[i] == '"' || chars[i] == '\'' {
            let q = chars[i];
            if let Some(end) = ((i + 1)..chars.len()).find(|&j| chars[j] == q) {
                let cand: String = chars[i + 1..end].iter().collect();
                check(&cand);
                i = end + 1;
                continue;
            }
        }
        if !chars[i].is_whitespace() {
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            let token: String = chars[start..i].iter().collect();
            let trimmed = token.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';' | '(' | ')'));
            check(trimmed);
            continue;
        }
        i += 1;
    }
    out
}

pub fn view_image_tool(args: &Value, cwd: &Path, platform: &dyn PlatformHooks) -> ToolResult {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let want_screenshot = args
        .get("screenshot")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || raw_path.is_empty();
    let detail = args.get("detail").and_then(Value::as_str).unwrap_or("auto");

    let target_path = if want_screenshot {
        let tmp = std::env::temp_dir().join(format!(
            "mcx-screen-{}.png",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        ));
        match platform.capture_screen(&tmp) {
            Ok(()) => tmp,
            Err(e) => return ToolResult::err(format!("截屏失败：{}", e)),
        }
    } else {
        cwd.join(raw_path)
    };

    let (data_url, byte_len) = match load_image_data_url(&target_path) {
        Ok(v) => v,
        Err(e) => return ToolResult::err(e),
    };

    let mut res = ToolResult::ok(format!(
        "已加载图片：{}（{}）",
        target_path.display(),
        format_size(byte_len)
    ));
    res.image_part = Some(mcx_gw::ContentPart::ImageUrl {
        image_url: mcx_gw::ImageUrlPart {
            url: data_url,
            detail: Some(detail.to_string()),
        },
    });
    res
}
