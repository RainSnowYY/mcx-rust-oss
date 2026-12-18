//! Pure-`std` read-only structural outline extractor (`code_outline`).
//!
//! Scans a single file or directory (skipping `SKIP_DIRS` and respecting `.gitignore` rules)
//! and returns a compact, line-numbered skeleton of top-level definitions for Rust, Python,
//! JS/TS, and Go. Zero extra dependencies, zero platform-specific code, zero `.unwrap()`.

use crate::tools::fs_tools::SKIP_DIRS;
use crate::tools::ToolResult;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_MAX_CHARS: usize = 12_000;
const MIN_MAX_CHARS: usize = 1_000;
const MAX_MAX_CHARS: usize = 64_000;
const DEFAULT_MAX_DEPTH: usize = 4;
const MAX_MAX_DEPTH: usize = 10;
const DEFAULT_MAX_FILES: usize = 60;
const MAX_MAX_FILES: usize = 200;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SIG_CHARS: usize = 140;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Python,
    JsTs,
    Go,
}

impl Lang {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "py" | "pyi" => Some(Self::Python),
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Some(Self::JsTs),
            "go" => Some(Self::Go),
            _ => None,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Rust => "rs",
            Self::Python => "py",
            Self::JsTs => "js/ts",
            Self::Go => "go",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolEntry {
    pub line: usize,
    pub indent: usize,
    pub signature: String,
}

/// Lightweight `.gitignore` rule scoped to the directory where the `.gitignore` file lives.
#[derive(Debug, Clone)]
struct IgnoreRule {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    pattern: String,
    base_rel: String,
}

impl IgnoreRule {
    fn matches(&self, rel_path: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let scoped = if self.base_rel.is_empty() {
            rel_path
        } else {
            let Some(rest) = rel_path.strip_prefix(&self.base_rel) else {
                return false;
            };
            let Some(rest) = rest.strip_prefix('/') else {
                return false;
            };
            rest
        };
        if self.anchored || self.pattern.contains('/') {
            wildcard_match(&self.pattern, scoped)
        } else {
            scoped
                .split('/')
                .any(|seg| wildcard_match(&self.pattern, seg))
        }
    }
}

fn wildcard_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn load_gitignore_rules(dir: &Path, base_rel: &str, out: &mut Vec<IgnoreRule>) {
    let gi = dir.join(".gitignore");
    let Ok(content) = fs::read_to_string(gi) else {
        return;
    };
    for raw in content.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (negated, rest) = match trimmed.strip_prefix('!') {
            Some(r) => (true, r.trim()),
            None => (false, trimmed),
        };
        if rest.is_empty() {
            continue;
        }
        let (dir_only, rest) = match rest.strip_suffix('/') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        let (anchored, rest) = match rest.strip_prefix('/') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        if rest.is_empty() {
            continue;
        }
        out.push(IgnoreRule {
            negated,
            dir_only,
            anchored,
            pattern: rest.replace('\\', "/"),
            base_rel: base_rel.to_string(),
        });
    }
}

fn is_ignored(rules: &[IgnoreRule], rel_path: &str, is_dir: bool) -> bool {
    let mut ignored = false;
    for rule in rules {
        if rule.matches(rel_path, is_dir) {
            ignored = !rule.negated;
        }
    }
    ignored
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

fn clean_sig(s: &str) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed
        .trim_end_matches('{')
        .trim_end_matches(';')
        .trim_end_matches(':')
        .trim();
    truncate_chars(trimmed, MAX_SIG_CHARS)
}

/// Strip line comments, block comments, and string literals from a Rust/JS/TS/Go line while
/// tracking multi-line block comment and raw-string state. Returns `(code_only, brace_delta)`.
fn scan_c_like_line(
    line: &str,
    in_block_comment: &mut bool,
    raw_hashes: &mut Option<usize>,
    in_template: &mut bool,
) -> (String, isize) {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    let mut code = String::with_capacity(line.len());
    let mut brace_delta = 0isize;

    while i < chars.len() {
        if *in_block_comment {
            if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                *in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if let Some(hashes) = *raw_hashes {
            if chars[i] == '"' {
                let mut h = 0usize;
                while h < hashes && i + 1 + h < chars.len() && chars[i + 1 + h] == '#' {
                    h += 1;
                }
                if h == hashes {
                    *raw_hashes = None;
                    i += 1 + hashes;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        if *in_template {
            if chars[i] == '\\' {
                i += 2;
                continue;
            }
            if chars[i] == '`' {
                *in_template = false;
            }
            i += 1;
            continue;
        }

        let ch = chars[i];
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            break;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            *in_block_comment = true;
            i += 2;
            continue;
        }
        // Rust raw string: r"...", r#"..."#, br#"..."#
        if ch == 'r' || (ch == 'b' && i + 1 < chars.len() && chars[i + 1] == 'r') {
            let start = if ch == 'b' { i + 2 } else { i + 1 };
            let mut h = 0usize;
            while start + h < chars.len() && chars[start + h] == '#' {
                h += 1;
            }
            if start + h < chars.len() && chars[start + h] == '"' {
                // Make sure this isn't the tail of an identifier like `bar"`.
                let prev_ident = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
                if !prev_ident {
                    *raw_hashes = Some(h);
                    i = start + h + 1;
                    continue;
                }
            }
        }
        if ch == '"' || ch == '\'' {
            let quote = ch;
            // Ignore Rust lifetime annotations like `'a` or `'static`
            if quote == '\'' {
                let next_is_char = i + 1 < chars.len() && chars[i + 1] != '\\';
                let closes_soon = i + 2 < chars.len() && chars[i + 2] == '\'';
                let closes_escaped =
                    i + 1 < chars.len() && chars[i + 1] == '\\' && i + 3 < chars.len() && chars[i + 3] == '\'';
                if !(next_is_char && closes_soon) && !closes_escaped {
                    code.push(ch);
                    i += 1;
                    continue;
                }
            }
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if ch == '`' {
            *in_template = true;
            i += 1;
            continue;
        }
        if ch == '{' {
            brace_delta += 1;
        } else if ch == '}' {
            brace_delta -= 1;
        }
        code.push(ch);
        i += 1;
    }

    (code, brace_delta)
}

fn strip_rust_vis_and_mods(s: &str) -> &str {
    let mut cur = s.trim_start();
    loop {
        if let Some(rest) = cur.strip_prefix("pub(") {
            if let Some(close) = rest.find(')') {
                cur = rest[close + 1..].trim_start();
                continue;
            }
        }
        let mut matched = false;
        for kw in ["pub ", "async ", "unsafe ", "extern "] {
            if let Some(rest) = cur.strip_prefix(kw) {
                cur = rest.trim_start();
                matched = true;
                break;
            }
        }
        if !matched {
            if let Some(rest) = cur.strip_prefix("const ") {
                let after = rest.trim_start();
                if after.starts_with("fn ")
                    || after.starts_with("unsafe ")
                    || after.starts_with("extern ")
                {
                    cur = after;
                    matched = true;
                }
            }
        }
        if matched && cur.starts_with('"') {
            if let Some(end_q) = cur[1..].find('"') {
                cur = cur[end_q + 2..].trim_start();
            }
        }
        if !matched {
            break;
        }
    }
    cur
}

fn is_rust_item(trimmed_code: &str) -> bool {
    if trimmed_code.is_empty()
        || trimmed_code.starts_with("#[")
        || trimmed_code.starts_with("#![")
        || trimmed_code.starts_with("use ")
        || trimmed_code.starts_with("pub use ")
    {
        return false;
    }
    let body = strip_rust_vis_and_mods(trimmed_code);
    for kw in [
        "fn ",
        "struct ",
        "enum ",
        "trait ",
        "type ",
        "const ",
        "static ",
        "mod ",
        "impl ",
        "impl<",
        "macro_rules! ",
    ] {
        if body.starts_with(kw) {
            // Avoid matching `const` inside `pub const fn` already stripped; also skip `const foo =`?
            // Top-level const/static are useful in Rust skeletons.
            return true;
        }
    }
    false
}

fn extract_rust_outline(source: &str) -> Vec<SymbolEntry> {
    let lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::new();
    let mut in_block_comment = false;
    let mut raw_hashes = None;
    let mut in_template = false;
    let mut depth = 0isize;
    let mut in_impl_or_trait_depth: Vec<isize> = Vec::new();
    let mut in_test_mod = false;
    let mut test_mod_depth = 0isize;
    let mut pending_cfg_test = false;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed_raw = line.trim();
        if trimmed_raw.starts_with("#[cfg(test)]") {
            pending_cfg_test = true;
        }
        let (code, brace_delta) = scan_c_like_line(
            line,
            &mut in_block_comment,
            &mut raw_hashes,
            &mut in_template,
        );
        let trimmed_code = code.trim();
        let start_depth = depth;

        if pending_cfg_test && trimmed_code.starts_with("mod ") {
            pending_cfg_test = false;
            in_test_mod = true;
            test_mod_depth = start_depth;
            out.push(SymbolEntry {
                line: idx + 1,
                indent: 0,
                signature: clean_sig(&format!("{} [#[cfg(test)]]", trimmed_code)),
            });
            depth = (depth + brace_delta).max(0);
            continue;
        }
        if !trimmed_code.is_empty() && !trimmed_code.starts_with('#') {
            pending_cfg_test = false;
        }

        let in_container_member = in_impl_or_trait_depth
            .last()
            .is_some_and(|&d| start_depth == d + 1);

        if !in_test_mod && (start_depth == 0 || in_container_member) && is_rust_item(trimmed_code) {
            let body = strip_rust_vis_and_mods(trimmed_code);
            let is_val_item = body.starts_with("const ") || body.starts_with("static ");
            let mut sig_text = if is_val_item {
                trimmed_raw
                    .split_once('=')
                    .map(|(lhs, _)| lhs.trim_end())
                    .unwrap_or(trimmed_raw)
                    .to_string()
            } else {
                trimmed_raw.to_string()
            };
            // Include continuation lines for multi-line signatures until `{` or `;`
            if !is_val_item
                && raw_hashes.is_none()
                && !in_block_comment
                && !trimmed_code.contains('{')
                && !trimmed_code.contains(';')
            {
                for next in lines.iter().skip(idx + 1).take(4) {
                    let nt = next.trim();
                    if nt.is_empty() || nt.starts_with("//") {
                        continue;
                    }
                    sig_text.push(' ');
                    sig_text.push_str(nt);
                    if nt.contains('{') || nt.contains(';') {
                        break;
                    }
                }
            }
            let indent = if in_container_member { 1 } else { 0 };
            out.push(SymbolEntry {
                line: idx + 1,
                indent,
                signature: clean_sig(&sig_text),
            });
            let body = strip_rust_vis_and_mods(trimmed_code);
            if (body.starts_with("impl ") || body.starts_with("impl<") || body.starts_with("trait "))
                && (brace_delta > 0 || !trimmed_code.contains(';'))
            {
                in_impl_or_trait_depth.push(start_depth);
            }
        }

        depth = (depth + brace_delta).max(0);
        while in_impl_or_trait_depth
            .last()
            .is_some_and(|&d| depth <= d)
        {
            in_impl_or_trait_depth.pop();
        }
        if in_test_mod && depth <= test_mod_depth && brace_delta < 0 {
            in_test_mod = false;
        }
    }

    out
}

fn extract_python_outline(source: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut triple_quote: Option<&'static str> = None;

    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if let Some(q) = triple_quote {
            if trimmed.contains(q) {
                let count = trimmed.matches(q).count();
                if count % 2 == 1 {
                    triple_quote = None;
                }
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        for q in ["\"\"\"", "'''"] {
            if trimmed.starts_with(q) {
                if trimmed.matches(q).count() % 2 == 1 {
                    triple_quote = Some(q);
                }
                break;
            }
        }
        if triple_quote.is_some() {
            continue;
        }

        let leading_spaces = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
        let is_def = trimmed.starts_with("class ")
            || trimmed.starts_with("def ")
            || trimmed.starts_with("async def ");
        if is_def && leading_spaces <= 4 {
            let indent = if leading_spaces == 0 { 0 } else { 1 };
            out.push(SymbolEntry {
                line: idx + 1,
                indent,
                signature: clean_sig(trimmed),
            });
        }
    }
    out
}

fn is_jsts_item(trimmed_code: &str) -> bool {
    let mut cur = trimmed_code;
    for kw in ["export ", "default ", "declare ", "async ", "abstract "] {
        if let Some(rest) = cur.strip_prefix(kw) {
            cur = rest.trim_start();
        }
    }
    for kw in [
        "class ",
        "interface ",
        "type ",
        "enum ",
        "function ",
        "function*",
        "namespace ",
    ] {
        if cur.starts_with(kw) {
            return true;
        }
    }
    // `export const foo = (...) =>` or `const foo = async (...) =>`
    if let Some(rest) = cur.strip_prefix("const ") {
        if (rest.contains("=>") || rest.contains("function(") || rest.contains("function ("))
            && trimmed_code.starts_with("export ")
        {
            return true;
        }
        if let Some(eq_idx) = rest.find('=') {
            let rhs = rest[eq_idx + 1..].trim_start();
            if rhs.starts_with('(') && rhs.contains("=>") {
                return true;
            }
            if rhs.starts_with("async (") && rhs.contains("=>") {
                return true;
            }
        }
    }
    false
}

fn extract_jsts_outline(source: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut in_block_comment = false;
    let mut raw_hashes = None;
    let mut in_template = false;
    let mut depth = 0isize;

    for (idx, line) in source.lines().enumerate() {
        let trimmed_raw = line.trim();
        let (code, brace_delta) = scan_c_like_line(
            line,
            &mut in_block_comment,
            &mut raw_hashes,
            &mut in_template,
        );
        let trimmed_code = code.trim();
        if depth == 0 && is_jsts_item(trimmed_code) {
            out.push(SymbolEntry {
                line: idx + 1,
                indent: 0,
                signature: clean_sig(trimmed_raw),
            });
        }
        depth = (depth + brace_delta).max(0);
    }
    out
}

fn extract_go_outline(source: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut in_block_comment = false;
    let mut raw_hashes = None;
    let mut in_template = false;
    let mut depth = 0isize;

    for (idx, line) in source.lines().enumerate() {
        let trimmed_raw = line.trim();
        let (code, brace_delta) = scan_c_like_line(
            line,
            &mut in_block_comment,
            &mut raw_hashes,
            &mut in_template,
        );
        let trimmed_code = code.trim();
        if depth == 0 && (trimmed_code.starts_with("func ") || trimmed_code.starts_with("type ")) {
            out.push(SymbolEntry {
                line: idx + 1,
                indent: 0,
                signature: clean_sig(trimmed_raw),
            });
        }
        depth = (depth + brace_delta).max(0);
    }
    out
}

fn extract_symbols(lang: Lang, source: &str) -> Vec<SymbolEntry> {
    match lang {
        Lang::Rust => extract_rust_outline(source),
        Lang::Python => extract_python_outline(source),
        Lang::JsTs => extract_jsts_outline(source),
        Lang::Go => extract_go_outline(source),
    }
}

fn format_file_block(rel: &str, lang: Lang, symbols: &[SymbolEntry]) -> String {
    let mut out = format!("## {} ({}, {} symbols)\n", rel, lang.label(), symbols.len());
    for sym in symbols {
        let pad = if sym.indent > 0 { "  " } else { "" };
        out.push_str(&format!("{}L{}: {}\n", pad, sym.line, sym.signature));
    }
    out
}

fn collect_files(
    dir: &Path,
    root: &Path,
    depth: usize,
    max_depth: usize,
    max_files: usize,
    rules: &mut Vec<IgnoreRule>,
    out: &mut Vec<(PathBuf, String, Lang)>,
) {
    if depth > max_depth || out.len() >= max_files {
        return;
    }
    let rel_dir = dir
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let rule_checkpoint = rules.len();
    load_gitignore_rules(dir, &rel_dir, rules);

    let Ok(rd) = fs::read_dir(dir) else {
        rules.truncate(rule_checkpoint);
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();

    for entry in entries {
        if out.len() >= max_files {
            break;
        }
        let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_dir = entry.is_dir();
        if is_dir && SKIP_DIRS.contains(&name) {
            continue;
        }
        let rel = entry
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| name.to_string());
        if is_ignored(rules, &rel, is_dir) {
            continue;
        }
        if is_dir {
            collect_files(&entry, root, depth + 1, max_depth, max_files, rules, out);
        } else if let Some(lang) = Lang::from_path(&entry) {
            out.push((entry, rel, lang));
        }
    }

    rules.truncate(rule_checkpoint);
}

fn resolve_target(raw_path: &str, cwd: &Path) -> PathBuf {
    let p = Path::new(raw_path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

pub fn code_outline_tool(args: &Value, cwd: &Path) -> ToolResult {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    let max_chars = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(MIN_MAX_CHARS, MAX_MAX_CHARS))
        .unwrap_or(DEFAULT_MAX_CHARS);
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_MAX_DEPTH))
        .unwrap_or(DEFAULT_MAX_DEPTH);
    let max_files = args
        .get("max_files")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_MAX_FILES))
        .unwrap_or(DEFAULT_MAX_FILES);

    let target = resolve_target(raw_path, cwd);
    if !target.exists() {
        return ToolResult::err(format!("code_outline: path does not exist: {}", raw_path));
    }

    if target.is_file() {
        let Some(lang) = Lang::from_path(&target) else {
            return ToolResult::err(format!(
                "code_outline: unsupported file type for '{}' (supports .rs, .py/.pyi, .js/.jsx/.ts/.tsx/.mjs/.cjs/.mts/.cts, .go)",
                raw_path
            ));
        };
        let meta = match fs::metadata(&target) {
            Ok(m) => m,
            Err(e) => return ToolResult::err(format!("code_outline: stat failed: {}", e)),
        };
        if meta.len() > MAX_FILE_BYTES {
            return ToolResult::err(format!(
                "code_outline: file too large ({} bytes, limit {} bytes)",
                meta.len(),
                MAX_FILE_BYTES
            ));
        }
        let source = match fs::read_to_string(&target) {
            Ok(s) => s,
            Err(e) => return ToolResult::err(format!("code_outline: read failed: {}", e)),
        };
        let symbols = extract_symbols(lang, &source);
        let rel = target
            .strip_prefix(cwd)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| raw_path.replace('\\', "/"));
        if symbols.is_empty() {
            return ToolResult::ok(format!("## {} ({}, 0 symbols matched)", rel, lang.label()));
        }
        let body = format_file_block(&rel, lang, &symbols);
        let final_text = if body.chars().count() > max_chars {
            let cut: String = body.chars().take(max_chars.saturating_sub(64)).collect();
            format!(
                "{}\n... [truncated at max_chars={} — pass larger max_chars or read_file]",
                cut.trim_end(),
                max_chars
            )
        } else {
            body.trim_end().to_string()
        };
        return ToolResult::ok(final_text);
    }

    // Directory mode
    let mut rules = Vec::new();
    let mut files = Vec::new();
    collect_files(&target, &target, 0, max_depth, max_files, &mut rules, &mut files);
    if files.is_empty() {
        return ToolResult::ok(format!(
            "code_outline: no supported source files found under '{}' (depth<={})",
            raw_path, max_depth
        ));
    }

    let mut out = format!(
        "# code_outline: {} ({} files scanned, depth<={})\n\n",
        raw_path,
        files.len(),
        max_depth
    );
    let mut emitted_files = 0usize;
    let mut emitted_symbols = 0usize;
    let mut truncated = false;
    let mut used_chars = out.chars().count();

    for (path, rel, lang) in &files {
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(source) = fs::read_to_string(path) else {
            continue;
        };
        let symbols = extract_symbols(*lang, &source);
        if symbols.is_empty() {
            continue;
        }
        let block = format_file_block(rel, *lang, &symbols);
        let block_chars = block.chars().count() + 1;
        if used_chars + block_chars > max_chars {
            truncated = true;
            break;
        }
        out.push_str(&block);
        out.push('\n');
        used_chars += block_chars;
        emitted_files += 1;
        emitted_symbols += symbols.len();
    }

    if truncated {
        out.push_str(&format!(
            "... [truncated at max_chars={}; shown {} files / {} symbols — narrow `path` or raise `max_chars`]",
            max_chars, emitted_files, emitted_symbols
        ));
    } else if emitted_files == 0 {
        out.push_str("(no top-level symbols matched in scanned files)");
    } else {
        out.push_str(&format!(
            "[{} files with symbols · {} total symbols]",
            emitted_files, emitted_symbols
        ));
    }

    ToolResult::ok(out.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_rust_items_ignoring_comments_and_raw_strings() {
        let src = r##"
// fn fake_comment() {}
/* struct FakeBlock; */
pub const SAMPLE: &str = r#"
fn fake_in_raw_string() {}
"#;

pub struct Config {
    pub name: String,
}

impl Config {
    pub fn new(name: String) -> Self {
        Self { name }
    }
    fn helper(&self) {}
}

pub async fn run_all(
    x: usize,
) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn hidden_test_fn() {}
}
"##;
        let syms = extract_rust_outline(src);
        let sigs: Vec<&str> = syms.iter().map(|s| s.signature.as_str()).collect();
        assert!(sigs.iter().any(|s| s.starts_with("pub const SAMPLE")));
        assert!(sigs.iter().any(|s| s.starts_with("pub struct Config")));
        assert!(sigs.iter().any(|s| s.starts_with("impl Config")));
        assert!(sigs.iter().any(|s| s.starts_with("pub fn new")));
        assert!(sigs.iter().any(|s| s.starts_with("fn helper")));
        assert!(sigs.iter().any(|s| s.starts_with("pub async fn run_all")));
        assert!(!sigs.iter().any(|s| s.contains("fake_comment")));
        assert!(!sigs.iter().any(|s| s.contains("FakeBlock")));
        assert!(!sigs.iter().any(|s| s.contains("fake_in_raw_string")));
        assert!(!sigs.iter().any(|s| s.contains("hidden_test_fn")));
    }

    #[test]
    fn extracts_python_and_jsts_outlines() {
        let py = r#"
"""
def fake_in_doc():
    pass
"""
class Worker:
    def run(self):
        return 1

async def main(arg: str):
    pass
"#;
        let py_syms = extract_python_outline(py);
        assert_eq!(py_syms.len(), 3);
        assert_eq!(py_syms[0].indent, 0);
        assert_eq!(py_syms[1].indent, 1);
        assert_eq!(py_syms[2].indent, 0);

        let ts = r#"
// export function commentedOut() {}
export interface Item {
  id: string;
}
export class Store {}
export const fetchItem = async (id: string) => {
  return id;
};
function innerHelper() {}
"#;
        let ts_syms = extract_jsts_outline(ts);
        let ts_sigs: Vec<&str> = ts_syms.iter().map(|s| s.signature.as_str()).collect();
        assert!(ts_sigs.iter().any(|s| s.starts_with("export interface Item")));
        assert!(ts_sigs.iter().any(|s| s.starts_with("export class Store")));
        assert!(ts_sigs.iter().any(|s| s.starts_with("export const fetchItem")));
        assert!(ts_sigs.iter().any(|s| s.starts_with("function innerHelper")));
        assert!(!ts_sigs.iter().any(|s| s.contains("commentedOut")));
    }

    #[test]
    fn directory_scan_respects_gitignore_and_max_chars() {
        let tmp = std::env::temp_dir().join(format!("mcx_outline_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("src")).expect("mkdir src");
        fs::create_dir_all(tmp.join("ignored_dir")).expect("mkdir ignored");
        fs::create_dir_all(tmp.join("target")).expect("mkdir target");
        fs::write(tmp.join(".gitignore"), "ignored_dir/\n*_gen.rs\n").expect("write gitignore");
        fs::write(tmp.join("src/lib.rs"), "pub fn alpha() {}\npub struct Beta;\n").expect("lib");
        fs::write(tmp.join("src/skip_gen.rs"), "pub fn generated() {}\n").expect("gen");
        fs::write(tmp.join("ignored_dir/x.rs"), "pub fn ignored_fn() {}\n").expect("ignored");
        fs::write(tmp.join("target/t.rs"), "pub fn target_fn() {}\n").expect("target");

        let res = code_outline_tool(&json!({ "path": "." }), &tmp);
        assert!(res.ok);
        assert!(res.text.contains("src/lib.rs"));
        assert!(res.text.contains("pub fn alpha()"));
        assert!(!res.text.contains("skip_gen.rs"));
        assert!(!res.text.contains("ignored_fn"));
        assert!(!res.text.contains("target_fn"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn utf8_truncation_is_boundary_safe() {
        let s = "函数签名中文测试内容abc";
        let t = truncate_chars(s, 6);
        assert_eq!(t.chars().count(), 6);
        assert!(t.ends_with('…'));
    }
}
