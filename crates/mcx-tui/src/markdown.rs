//! Streaming Markdown rendering (aligned with JS `StreamMarkdownRenderer` v2.2.2+).
//!
//! Handles fenced code blocks (lightweight 5-colour highlighter), layered headings,
//! task lists, numbered lists, blockquotes, horizontal rules, tables (box-drawn when they fit,
//! stacked `field: value` cards when wider than terminal so ZERO characters are ever lost!),
//! `**bold**`, `*italic*` / `_italic_`, `~~strike~~`, `[link](url)`, and `` `code` ``.

use crate::theme::{
    bold_white, check_ok, code_fn, code_kw, code_num, code_str, hairline, h1, h2, h3, inline_teal,
    italic_blue, list_num, md_muted, osc8_link, osc8_url_link, quote_bar, quote_text, soft_white,
    strike_gray, BOLD, RESET,
};
use crate::width::{display_width, strip_ansi, strip_unsafe_ansi};

const ITALIC: &str = "\x1b[3m";
const STRIKE: &str = "\x1b[9m";
const INDENT: &str = "  ";

#[derive(Default)]
pub struct MarkdownStream {
    in_code: bool,
    code_lang: String,
    /// Header + separator + rows collected until the table ends.
    table: Option<Vec<String>>,
    /// A `|` line seen but not yet known to be a table header.
    pending_header: Option<String>,
    col: usize,
}

impl MarkdownStream {
    pub fn new() -> Self {
        Self {
            col: 100,
            ..Default::default()
        }
    }

    pub fn with_width(col: usize) -> Self {
        Self {
            col: col.clamp(30, 200),
            ..Default::default()
        }
    }

    pub fn set_width(&mut self, col: usize) {
        self.col = col.clamp(30, 200);
    }

    /// True while inside a fenced code block (used by the interactive stream pacer).
    pub fn in_code(&self) -> bool {
        self.in_code
    }

    /// Render an unfinished streaming partial line as a live preview (safe to replace when `\n` arrives).
    pub fn preview_partial(&self, raw_line: &str) -> String {
        let clean = strip_unsafe_ansi(raw_line);
        let line = clean.as_str();
        if line.is_empty() {
            return String::new();
        }
        if self.in_code {
            return code_line(&self.code_lang, line);
        }
        if is_table_row(line) || self.table.is_some() || self.pending_header.is_some() {
            // While collecting table rows, show subtle muted streaming indicator without breaking layout
            return format!("{}{}{}{}", INDENT, md_muted(), line, RESET);
        }
        let body = line.trim_start();
        // Same block + inline colours as `line()` so newline commit never flashes white→colour.
        if let Some((level, text)) = parse_heading(body) {
            return render_heading(level, text, "");
        }
        if let Some(rest) = body.strip_prefix("> ").or_else(|| (body == ">").then_some("")) {
            return render_quote(rest, "");
        }
        if let Some((done, rest)) = split_task(body) {
            return render_task(done, rest, "");
        }
        if let Some((marker, rest)) = ordered_marker(body) {
            return render_ordered(marker, rest, "");
        }
        if let Some(rest) = body.strip_prefix("- ").or_else(|| body.strip_prefix("* ")) {
            return render_bullet(rest, "");
        }
        format!("{}{}", INDENT, inline(line))
    }

    /// Feed one completed line (no trailing newline). Returns rendered lines.
    pub fn line(&mut self, raw_line: &str) -> Vec<String> {
        let clean = strip_unsafe_ansi(raw_line);
        let line = clean.as_str();
        let mut out = Vec::new();

        // ── fenced code ──
        if line.trim_start().starts_with("```") {
            if self.in_code {
                self.in_code = false;
                self.code_lang.clear();
                out.push(format!("{}{}╰{}", INDENT, md_muted(), RESET));
            } else {
                // Flush any pending table before opening code block
                if let Some(t) = self.table.take() {
                    out.extend(self.render_table(&t));
                }
                if let Some(h) = self.pending_header.take() {
                    out.push(format!("{}{}", INDENT, inline(&h)));
                }
                self.in_code = true;
                let lang = line.trim_start().trim_start_matches('`').trim();
                self.code_lang = lang
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c| c == '{' || c == '}')
                    .to_ascii_lowercase();
                let head = if lang.is_empty() {
                    format!("{}╭─", INDENT)
                } else {
                    format!("{}╭─ {}", INDENT, lang)
                };
                out.push(format!("{}{}{}", md_muted(), head, RESET));
            }
            return out;
        }
        if self.in_code {
            out.push(code_line(&self.code_lang, line));
            return out;
        }

        // ── tables ──
        if is_table_row(line) {
            if let Some(table) = self.table.as_mut() {
                table.push(line.to_string());
            } else if let Some(h) = self.pending_header.take() {
                if is_table_sep(line) {
                    self.table = Some(vec![h, line.to_string()]);
                } else {
                    out.push(format!("{}{}", INDENT, inline(&h)));
                    self.pending_header = Some(line.to_string());
                }
            } else {
                self.pending_header = Some(line.to_string());
            }
            return out;
        }
        if let Some(t) = self.table.take() {
            out.extend(self.render_table(&t));
        }

        if let Some(h) = self.pending_header.take() {
            out.push(format!("{}{}", INDENT, inline(&h)));
        }

        // ── block elements ──
        let t = line.trim_end();
        if t.trim().is_empty() {
            out.push(String::new());
            return out;
        }
        let body = t.trim_start();
        let lead = t.len() - body.len();

        // Horizontal rule
        if (body.len() >= 3)
            && (body.chars().all(|c| c == '-' || c == ' ') && body.matches('-').count() >= 3
                || body.chars().all(|c| c == '─' || c == ' ') && body.matches('─').count() >= 3)
        {
            let rule_w = self.col.saturating_sub(6).clamp(16, 60);
            out.push(format!(
                "{}{}{}{}",
                INDENT,
                hairline(),
                "─".repeat(rule_w),
                RESET
            ));
            return out;
        }

        if let Some((level, text)) = parse_heading(body) {
            out.push(render_heading(level, text, ""));
            return out;
        }

        if let Some(rest) = body.strip_prefix("> ").or_else(|| (body == ">").then_some("")) {
            let sub = if lead >= 2 { "  " } else { "" };
            out.push(render_quote(rest, sub));
            return out;
        }

        if let Some((done, rest)) = split_task(body) {
            let sub = if lead >= 2 { "  " } else { "" };
            out.push(render_task(done, rest, sub));
            return out;
        }

        if let Some((marker, rest)) = ordered_marker(body) {
            let sub = if lead >= 2 { "  " } else { "" };
            out.push(render_ordered(marker, rest, sub));
            return out;
        }

        if let Some(rest) = body.strip_prefix("- ").or_else(|| body.strip_prefix("* ")) {
            let sub = if lead >= 2 { "  " } else { "" };
            out.push(render_bullet(rest, sub));
            return out;
        }

        if lead >= 2 {
            out.push(format!("{}{}{}", INDENT, "  ", inline(body)));
            return out;
        }
        out.push(format!("{}{}", INDENT, inline(body)));
        out
    }

    /// Flush whatever is buffered (end of turn).
    pub fn flush(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(t) = self.table.take() {
            out.extend(self.render_table(&t));
        }
        if let Some(h) = self.pending_header.take() {
            out.push(format!("{}{}", INDENT, inline(&h)));
        }
        if self.in_code {
            self.in_code = false;
            self.code_lang.clear();
            out.push(format!("{}{}╰{}", INDENT, md_muted(), RESET));
        }
        out
    }

    /// Render a markdown table (JS v2.2.2 parity):
    /// - If natural widths fit inside terminal columns, render a crisp aligned box table
    ///   where EVERY row has identical display width.
    /// - If natural widths exceed terminal columns, degrade cleanly to stacked `field: value`
    ///   cards so ZERO characters are truncated or lost!
    fn render_table(&self, lines: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        if lines.len() < 2 {
            for l in lines {
                out.push(format!("{}{}", INDENT, l));
            }
            return out;
        }
        let header = split_row(&lines[0]);
        let aligns = parse_aligns(&lines[1]);
        let rows: Vec<Vec<String>> = lines[2..]
            .iter()
            .map(|l| split_row(l))
            .filter(|r| r.iter().any(|c| !c.is_empty()))
            .collect();

        let cols = header.len().max(1);
        let pad_row = |r: &Vec<String>| -> Vec<String> {
            (0..cols)
                .map(|i| r.get(i).cloned().unwrap_or_default())
                .collect()
        };
        let header = pad_row(&header);
        let rows: Vec<Vec<String>> = rows.iter().map(pad_row).collect();

        // Measure natural display width using rendered inline text (stripped of ANSI)
        // so `**bold**` doesn't count the 4 asterisks as visible width!
        let plain_w = |s: &str| -> usize { display_width(&strip_ansi(&inline(s))) };

        let widths: Vec<usize> = (0..cols)
            .map(|i| {
                let mut w = plain_w(&header[i]).max(3);
                for r in &rows {
                    w = w.max(plain_w(&r[i]));
                }
                w
            })
            .collect();

        // Box chrome: indent(2) + left │(1) + each col (w + 2) + internal │(cols - 1) + right │(1)
        let overhead = INDENT.len() + cols * 2 + (cols - 1) + 2;
        let total: usize = widths.iter().sum::<usize>() + overhead;

        if total > self.col {
            return render_stacked_table(&header, &rows);
        }

        let rule = |ch: &str| -> String {
            let parts: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            parts.join(ch)
        };

        let render_row = |cells: &Vec<String>, header: bool| -> String {
            let mut parts: Vec<String> = Vec::with_capacity(cols);
            for i in 0..cols {
                let w = widths[i];
                let body = inline(&cells[i]);
                let vis = display_width(&body);
                let pad = w.saturating_sub(vis);
                let cell = match aligns.get(i).copied().unwrap_or(Align::Left) {
                    Align::Right => format!("{}{}", " ".repeat(pad), body),
                    Align::Center => {
                        let l = pad / 2;
                        format!("{}{}{}", " ".repeat(l), body, " ".repeat(pad - l))
                    }
                    Align::Left => format!("{}{}", body, " ".repeat(pad)),
                };
                parts.push(if header {
                    format!("{}{}{}{}", BOLD, h2(), cell, RESET)
                } else {
                    cell
                });
            }
            let sep = format!(" {}│{} ", hairline(), RESET);
            format!(
                "{}{}│{} {} {}│{}",
                INDENT,
                hairline(),
                RESET,
                parts.join(&sep),
                hairline(),
                RESET
            )
        };

        out.push(format!(
            "{}{}┌{}┐{}",
            INDENT,
            hairline(),
            rule("┬"),
            RESET
        ));
        out.push(render_row(&header, true));
        out.push(format!(
            "{}{}├{}┤{}",
            INDENT,
            hairline(),
            rule("┼"),
            RESET
        ));
        for r in &rows {
            out.push(render_row(r, false));
        }
        out.push(format!(
            "{}{}└{}┘{}",
            INDENT,
            hairline(),
            rule("┴"),
            RESET
        ));
        out
    }
}

/// Stacked card fallback when a table is wider than the terminal (JS v2.2.2 `printStackedTable`):
/// never truncates, never wraps broken box lines, zero characters lost.
fn render_stacked_table(header: &[String], rows: &[Vec<String>]) -> Vec<String> {
    let mut out = Vec::new();
    let cols = header.len();
    for (ri, r) in rows.iter().enumerate() {
        if ri > 0 {
            out.push(String::new());
        }
        for (i, hdr) in header.iter().enumerate().take(cols) {
            let key = hdr.trim();
            let val = r.get(i).map(|s| s.trim()).unwrap_or("");
            if key.is_empty() && val.is_empty() {
                continue;
            }
            if i == 0 {
                out.push(format!("{}{}{}{}{}", INDENT, BOLD, h2(), inline(val), RESET));
            } else {
                out.push(format!(
                    "{}   {}{}{}{} {}",
                    INDENT,
                    BOLD,
                    h2(),
                    inline(key),
                    RESET,
                    inline(val)
                ));
            }
        }
    }
    out
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Right,
    Center,
}

fn is_table_row(line: &str) -> bool {
    line.trim_start().starts_with('|')
}

fn is_table_sep(line: &str) -> bool {
    if !is_table_row(line) {
        return false;
    }
    let body = line.trim().trim_start_matches('|').trim_end_matches('|');
    body.contains('-') && body.chars().all(|c| matches!(c, ' ' | ':' | '-' | '|'))
}

fn split_row(line: &str) -> Vec<String> {
    let s = line.trim();
    let s = s.strip_prefix('|').unwrap_or(s);
    let s = s.strip_suffix('|').unwrap_or(s);
    s.split('|').map(|c| c.trim().to_string()).collect()
}

fn parse_aligns(sep: &str) -> Vec<Align> {
    split_row(sep)
        .into_iter()
        .map(|c| {
            let left = c.starts_with(':');
            let right = c.ends_with(':');
            match (left, right) {
                (true, true) => Align::Center,
                (false, true) => Align::Right,
                _ => Align::Left,
            }
        })
        .collect()
}

// ── Block-level Clear Frost renderers (shared by `line` + `preview_partial`) ──

fn parse_heading(body: &str) -> Option<(usize, &str)> {
    let level = body.bytes().take_while(|b| *b == b'#').count();
    if level == 0 || level > 6 {
        return None;
    }
    // CommonMark ATX heading requires whitespace after `#`s (prevents eating `#` from
    // `#include`, `#123`, `#FF00AA`, `#TODO` in plain text).
    let after = &body[level..];
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }
    let rest = after.trim_start();
    if rest.is_empty() {
        return None;
    }
    Some((level, rest))
}

fn render_heading(level: usize, text: &str, sub: &str) -> String {
    let color = match level {
        1 => h1(),
        2 => h2(),
        _ => h3(),
    };
    let base = format!("{}{}", BOLD, color);
    format!(
        "{}{}{}{}{}",
        INDENT,
        sub,
        base,
        inline_styled(text, &base),
        RESET
    )
}

fn split_task(body: &str) -> Option<(bool, &str)> {
    let rest = body
        .strip_prefix("- ")
        .or_else(|| body.strip_prefix("* "))?;
    if let Some(r) = rest
        .strip_prefix("[x] ")
        .or_else(|| rest.strip_prefix("[X] "))
    {
        Some((true, r))
    } else {
        rest.strip_prefix("[ ] ").map(|r| (false, r))
    }
}

fn render_task(done: bool, rest: &str, sub: &str) -> String {
    if done {
        format!(
            "{}{}{}{}[x]{}{} {}{}{}",
            INDENT,
            sub,
            check_ok(),
            BOLD,
            RESET,
            md_muted(),
            inline_styled(rest, md_muted()),
            RESET,
            ""
        )
    } else {
        format!(
            "{}{}{}[ ]{} {}{}{}{}",
            INDENT,
            sub,
            md_muted(),
            RESET,
            soft_white(),
            inline_styled(rest, soft_white()),
            RESET,
            ""
        )
    }
}

fn ordered_marker(body: &str) -> Option<(&str, &str)> {
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i > 4 {
        return None;
    }
    let rest = body[i..].strip_prefix(". ")?;
    Some((&body[..i + 1], rest))
}

fn render_ordered(marker: &str, rest: &str, sub: &str) -> String {
    format!(
        "{}{}{}{}{}{} {}{}{}",
        INDENT,
        sub,
        list_num(),
        BOLD,
        marker,
        RESET,
        soft_white(),
        inline_styled(rest, soft_white()),
        RESET
    )
}

fn render_bullet(rest: &str, sub: &str) -> String {
    format!(
        "{}{}{}•{} {}{}{}",
        INDENT,
        sub,
        md_muted(),
        RESET,
        soft_white(),
        inline_styled(rest, soft_white()),
        RESET
    )
}

fn render_quote(rest: &str, sub: &str) -> String {
    format!(
        "{}{}{}▎{} {}{}{}",
        INDENT,
        sub,
        quote_bar(),
        RESET,
        quote_text(),
        inline_styled(rest, quote_text()),
        RESET
    )
}

// ── Inline formatting ──────────────────────────────────────────────────────

/// Inline formatting with Clear Frost colours: `` `code` ``, `**bold**`,
/// `*italic*` / `_italic_`, `~~strike~~`, `[label](url)`, bare URLs.
pub fn inline(text: &str) -> String {
    format!(
        "{}{}{}",
        soft_white(),
        inline_styled(text, soft_white()),
        RESET
    )
}

fn inline_styled(text: &str, base: &str) -> String {
    inline_styled_depth(text, base, 0)
}

fn inline_styled_depth(text: &str, base: &str, depth: usize) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        // inline code
        if chars[i] == '`' {
            if let Some(end) = find_from(&chars, i + 1, '`') {
                let code: String = chars[i + 1..end].iter().collect();
                out.push_str(inline_teal());
                out.push_str(BOLD);
                out.push_str(&code);
                out.push_str(RESET);
                out.push_str(base);
                i = end + 1;
                continue;
            }
        }
        // ~~strikethrough~~
        if depth < 4 && chars[i] == '~' && i + 1 < chars.len() && chars[i + 1] == '~' {
            if let Some(end) = find_pair_outside_code(&chars, i + 2, '~', '~') {
                let body: String = chars[i + 2..end].iter().collect();
                let nested_base = format!("{}{}", STRIKE, strike_gray());
                out.push_str(&nested_base);
                out.push_str(&inline_styled_depth(&body, &nested_base, depth + 1));
                out.push_str(RESET);
                out.push_str(base);
                i = end + 2;
                continue;
            }
        }
        // ***bold italic***
        if depth < 4
            && chars[i] == '*'
            && chars.get(i + 1) == Some(&'*')
            && chars.get(i + 2) == Some(&'*')
        {
            if let Some(end) = find_triple_outside_code(&chars, i + 3, '*') {
                let body: String = chars[i + 3..end].iter().collect();
                let nested_base = format!("{}{}{}", BOLD, ITALIC, bold_white());
                out.push_str(&nested_base);
                out.push_str(&inline_styled_depth(&body, &nested_base, depth + 1));
                out.push_str(RESET);
                out.push_str(base);
                i = end + 3;
                continue;
            }
        }
        // **bold**
        if depth < 4 && chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if let Some(end) = find_pair_outside_code(&chars, i + 2, '*', '*') {
                let bold: String = chars[i + 2..end].iter().collect();
                let nested_base = format!("{}{}", BOLD, bold_white());
                out.push_str(&nested_base);
                out.push_str(&inline_styled_depth(&bold, &nested_base, depth + 1));
                out.push_str(RESET);
                out.push_str(base);
                i = end + 2;
                continue;
            }
        }
        // *italic*
        if depth < 4 && chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] != ' ' && chars[i + 1] != '*' {
            if let Some(end) = find_from_outside_code(&chars, i + 1, '*', |pos| {
                pos > i + 1 && chars[pos - 1] != ' '
            }) {
                let ital: String = chars[i + 1..end].iter().collect();
                let nested_base = format!("{}{}", ITALIC, italic_blue());
                out.push_str(&nested_base);
                out.push_str(&inline_styled_depth(&ital, &nested_base, depth + 1));
                out.push_str(RESET);
                out.push_str(base);
                i = end + 1;
                continue;
            }
        }
        // _italic_ (word-boundary aware so snake_case is untouched)
        if depth < 4
            && chars[i] == '_'
            && (i == 0 || !chars[i - 1].is_alphanumeric())
            && i + 1 < chars.len()
            && !chars[i + 1].is_whitespace()
        {
            if let Some(end) = find_from_outside_code(&chars, i + 1, '_', |pos| {
                pos > i + 1
                    && chars[pos - 1] != ' '
                    && chars.get(pos + 1).is_none_or(|c| !c.is_alphanumeric())
            }) {
                let ital: String = chars[i + 1..end].iter().collect();
                let nested_base = format!("{}{}", ITALIC, italic_blue());
                out.push_str(&nested_base);
                out.push_str(&inline_styled_depth(&ital, &nested_base, depth + 1));
                out.push_str(RESET);
                out.push_str(base);
                i = end + 1;
                continue;
            }
        }
        // [label](url) — keeps OSC8 clickable links
        if chars[i] == '[' {
            if let Some(rb) = find_from(&chars, i + 1, ']') {
                if chars.get(rb + 1) == Some(&'(') {
                    if let Some(rp) = find_from(&chars, rb + 2, ')') {
                        let label: String = chars[i + 1..rb].iter().collect();
                        let url: String = chars[rb + 2..rp].iter().collect();
                        let url_clean = url.trim();
                        if !label.is_empty() && !url_clean.is_empty() && !url_clean.contains([' ', '\n']) {
                            let display = format!(
                                "{}{}{}{}",
                                inline_teal(),
                                BOLD,
                                label,
                                RESET
                            );
                            out.push_str(&osc8_link(&display, url_clean));
                            out.push_str(RESET);
                            out.push_str(base);
                            i = rp + 1;
                            continue;
                        }
                    }
                }
            }
        }
        if chars[i] == 'h'
            && (starts_with_chars(&chars[i..], "https://")
                || starts_with_chars(&chars[i..], "http://"))
        {
            let mut end = i;
            while end < chars.len()
                && !chars[end].is_whitespace()
                && !matches!(chars[end], ')' | ']' | '>' | '"' | '\'' | '`')
            {
                end += 1;
            }
            // Trim trailing sentence punctuation like `.`, `,`, `;`
            while end > i && matches!(chars[end - 1], '.' | ',' | ';' | '!' | '?') {
                end -= 1;
            }
            if end > i + 8 {
                let url: String = chars[i..end].iter().collect();
                out.push_str(inline_teal());
                out.push_str(&osc8_url_link(&url));
                out.push_str(RESET);
                out.push_str(base);
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn starts_with_chars(slice: &[char], prefix: &str) -> bool {
    let mut it = slice.iter();
    for pc in prefix.chars() {
        if it.next() != Some(&pc) {
            return false;
        }
    }
    true
}

fn find_from(chars: &[char], from: usize, target: char) -> Option<usize> {
    (from..chars.len()).find(|&i| chars[i] == target)
}

fn find_from_outside_code<F: Fn(usize) -> bool>(
    chars: &[char],
    from: usize,
    target: char,
    pred: F,
) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(close) = find_from(chars, i + 1, '`') {
                i = close + 1;
                continue;
            }
        }
        if chars[i] == target && pred(i) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_pair_outside_code(chars: &[char], from: usize, a: char, b: char) -> Option<usize> {
    let mut i = from;
    while i + 1 < chars.len() {
        if chars[i] == '`' {
            if let Some(close) = find_from(chars, i + 1, '`') {
                i = close + 1;
                continue;
            }
        }
        if chars[i] == a && chars[i + 1] == b {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_triple_outside_code(chars: &[char], from: usize, a: char) -> Option<usize> {
    let mut i = from;
    while i + 2 < chars.len() {
        if chars[i] == '`' {
            if let Some(close) = find_from(chars, i + 1, '`') {
                i = close + 1;
                continue;
            }
        }
        if chars[i] == a && chars[i + 1] == a && chars[i + 2] == a {
            return Some(i);
        }
        i += 1;
    }
    None
}

// ── Lightweight hand-written 5-colour code highlighter (~150 lines, zero crates) ──

fn code_line(lang: &str, line: &str) -> String {
    format!(
        "{}{}│{} {}",
        INDENT,
        md_muted(),
        RESET,
        highlight_code_line(lang, line)
    )
}

/// Scan one source line and colour: comments (muted), strings (mint),
/// numbers / f-string `{interpolations}` (sand), keywords (bold lilac) and
/// identifiers immediately followed by `(` (ice blue). Plain blocks stay soft white.
pub fn highlight_code_line(lang: &str, line: &str) -> String {
    let l = lang.trim().to_ascii_lowercase();
    if l.is_empty() || matches!(l.as_str(), "text" | "txt" | "plain" | "plaintext") {
        return format!("{}{}{}", soft_white(), line, RESET);
    }
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len() + 32);
    out.push_str(soft_white());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        // Comments
        if is_comment_start(&l, &chars, i) {
            out.push_str(md_muted());
            out.extend(chars[i..].iter());
            break;
        }
        // Block comment /* ... */ within a single line
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            let end = (i + 2..chars.len().saturating_sub(1))
                .find(|&j| chars[j] == '*' && chars[j + 1] == '/')
                .map(|j| j + 2)
                .unwrap_or(chars.len());
            out.push_str(md_muted());
            out.extend(chars[i..end].iter());
            out.push_str(RESET);
            out.push_str(soft_white());
            i = end;
            continue;
        }
        // Python f"..." / F'...' strings
        if matches!(c, 'f' | 'F')
            && matches!(chars.get(i + 1), Some('"') | Some('\''))
            && (i == 0 || !is_ident_char(chars[i - 1]))
        {
            let (end, text) = scan_string(&chars, i + 1);
            let mut full = String::with_capacity(text.len() + 1);
            full.push(c);
            full.push_str(&text);
            push_string(&mut out, &full, true);
            i = end;
            continue;
        }
        // Strings
        if matches!(c, '"' | '`') || (c == '\'' && is_char_literal(&chars, i)) {
            let (end, text) = scan_string(&chars, i);
            let template = c == '`';
            push_string(&mut out, &text, template);
            i = end;
            continue;
        }
        // Numbers
        if c.is_ascii_digit() && (i == 0 || !is_ident_char(chars[i - 1])) {
            let mut j = i + 1;
            while j < chars.len() {
                let n = chars[j];
                if n.is_ascii_alphanumeric()
                    || n == '_'
                    || n == '.'
                    || (matches!(n, '+' | '-')
                        && matches!(chars[j - 1], 'e' | 'E')
                        && l != "json")
                {
                    j += 1;
                } else {
                    break;
                }
            }
            let token: String = chars[i..j].iter().collect();
            out.push_str(code_num());
            out.push_str(&token);
            out.push_str(RESET);
            out.push_str(soft_white());
            i = j;
            continue;
        }
        // Identifiers / keywords / function calls
        if c.is_alphabetic() || c == '_' || (c == '$' && chars.get(i + 1).is_some_and(|n| n.is_alphabetic() || *n == '_')) {
            let mut j = i + 1;
            while j < chars.len() && is_ident_char(chars[j]) {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            let bare = word.trim_start_matches('$');
            if is_keyword(&l, bare) {
                out.push_str(BOLD);
                out.push_str(code_kw());
                out.push_str(&word);
                out.push_str(RESET);
                out.push_str(soft_white());
            } else if chars.get(j) == Some(&'(') {
                out.push_str(code_fn());
                out.push_str(&word);
                out.push_str(RESET);
                out.push_str(soft_white());
            } else {
                out.push_str(&word);
            }
            i = j;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out.push_str(RESET);
    out
}

fn push_string(out: &mut String, text: &str, interpolate: bool) {
    let chars: Vec<char> = text.chars().collect();
    out.push_str(code_str());
    let mut i = 0usize;
    while i < chars.len() {
        if interpolate && matches!(chars[i], '{' | '}') && chars[i] == '{' {
            if let Some(rel) = chars[i + 1..].iter().position(|c| *c == '}') {
                let end = i + 1 + rel;
                let seg: String = chars[i..=end].iter().collect();
                out.push_str(RESET);
                out.push_str(code_num());
                out.push_str(&seg);
                out.push_str(RESET);
                out.push_str(code_str());
                i = end + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out.push_str(RESET);
    out.push_str(soft_white());
}

fn scan_string(chars: &[char], start: usize) -> (usize, String) {
    let quote = chars[start];
    let mut i = start + 1;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if chars[i] == quote {
            i += 1;
            break;
        }
        i += 1;
    }
    (i, chars[start..i].iter().collect())
}

fn is_char_literal(chars: &[char], i: usize) -> bool {
    // Rust lifetime `'a` has no closing quote; char literal `'x'` / `'\n'` does.
    let mut j = i + 1;
    if j < chars.len() && chars[j] == '\\' {
        j += 2;
    } else if j < chars.len() {
        j += 1;
    }
    chars.get(j) == Some(&'\'')
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn is_comment_start(lang: &str, chars: &[char], i: usize) -> bool {
    let n = chars.get(i + 1).copied();
    match lang {
        "python" | "py" | "py3" | "bash" | "sh" | "shell" | "zsh" | "console" | "toml" | "yaml"
        | "yml" | "powershell" | "ps1" | "pwsh" | "ruby" | "rb" => chars[i] == '#',
        "sql" => (chars[i] == '-' && n == Some('-')) || (chars[i] == '/' && n == Some('/')),
        "lua" | "haskell" | "hs" => chars[i] == '-' && n == Some('-'),
        _ => chars[i] == '/' && n == Some('/'),
    }
}

const RUST_KW: &[&str] = &[
    "fn", "let", "mut", "pub", "use", "mod", "struct", "enum", "impl", "trait", "for", "while",
    "loop", "if", "else", "match", "return", "break", "continue", "const", "static", "type",
    "where", "async", "await", "move", "ref", "self", "Self", "super", "crate", "extern", "unsafe",
    "dyn", "as", "in", "true", "false",
];
const PY_KW: &[&str] = &[
    "def", "class", "import", "from", "as", "if", "elif", "else", "for", "while", "in", "return",
    "pass", "break", "continue", "try", "except", "finally", "with", "lambda", "None", "True",
    "False", "and", "or", "not", "is", "global", "nonlocal", "yield", "async", "await", "raise",
    "assert", "del",
];
const JS_KW: &[&str] = &[
    "const", "let", "var", "function", "return", "if", "else", "for", "while", "class", "import",
    "export", "from", "default", "new", "async", "await", "try", "catch", "finally", "throw",
    "typeof", "instanceof", "of", "in", "extends", "super", "this", "null", "undefined", "true",
    "false", "interface", "type", "enum", "implements", "public", "private", "readonly", "yield",
];
const SH_KW: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "do", "done", "while", "case", "esac", "function",
    "in", "export", "local", "return", "echo", "cd", "exit", "source", "set", "unset", "alias",
];
const PS_KW: &[&str] = &[
    "function", "param", "if", "else", "elseif", "foreach", "for", "while", "return", "try",
    "catch", "finally", "throw", "switch", "process", "begin", "end", "true", "false", "null",
    "export", "import", "class", "enum",
];
const SQL_KW: &[&str] = &[
    "select", "from", "where", "insert", "into", "update", "delete", "create", "table", "alter",
    "drop", "join", "left", "right", "inner", "outer", "on", "group", "by", "order", "having",
    "limit", "values", "set", "and", "or", "not", "null", "as", "distinct", "union", "SELECT",
    "FROM", "WHERE", "JOIN", "ON", "AND", "OR", "NOT", "NULL", "AS",
];
const GO_KW: &[&str] = &[
    "package", "import", "func", "var", "const", "type", "struct", "interface", "if", "else",
    "for", "range", "return", "go", "defer", "chan", "map", "switch", "case", "default", "break",
    "continue", "nil", "true", "false",
];
const CS_KW: &[&str] = &[
    "using", "namespace", "class", "struct", "interface", "public", "private", "protected",
    "internal", "static", "void", "int", "string", "bool", "var", "new", "return", "if", "else",
    "for", "foreach", "while", "switch", "case", "break", "continue", "try", "catch", "finally",
    "throw", "async", "await", "override", "virtual", "abstract", "sealed", "get", "set", "value",
    "null", "true", "false",
];
const JSON_KW: &[&str] = &["true", "false", "null"];
const TOML_KW: &[&str] = &["true", "false"];
const C_KW: &[&str] = &[
    "if", "else", "for", "while", "return", "break", "continue", "struct", "typedef", "const",
    "static", "void", "int", "char", "float", "double", "switch", "case", "default", "include",
    "define", "true", "false", "null",
];

fn keyword_table(lang: &str) -> &'static [&'static str] {
    match lang {
        "rust" | "rs" => RUST_KW,
        "python" | "py" | "py3" => PY_KW,
        "js" | "javascript" | "jsx" | "ts" | "typescript" | "tsx" | "node" => JS_KW,
        "bash" | "sh" | "shell" | "zsh" | "console" => SH_KW,
        "powershell" | "ps1" | "pwsh" => PS_KW,
        "sql" | "mysql" | "postgres" | "postgresql" | "sqlite" => SQL_KW,
        "go" | "golang" => GO_KW,
        "csharp" | "cs" | "c#" => CS_KW,
        "json" | "jsonc" => JSON_KW,
        "toml" | "yaml" | "yml" => TOML_KW,
        _ => C_KW,
    }
}

fn is_keyword(lang: &str, word: &str) -> bool {
    let table = keyword_table(lang);
    if matches!(lang, "sql" | "mysql" | "postgres" | "postgresql" | "sqlite") {
        table.iter().any(|k| k.eq_ignore_ascii_case(word))
    } else {
        table.contains(&word)
    }
}

/// Strip ANSI and trim — convenience for tests and width checks.
pub fn visible(s: &str) -> String {
    strip_ansi(s).trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(lines: &[&str], cols: usize) -> Vec<String> {
        let mut md = MarkdownStream::with_width(cols);
        let mut out = Vec::new();
        for l in lines {
            out.extend(md.line(l));
        }
        out.extend(md.flush());
        out
    }

    #[test]
    fn inline_bold_italic_and_code() {
        let s = inline("a **b** *i* `d`");
        assert!(s.contains(BOLD) && s.contains(inline_teal()) && s.contains(ITALIC));
        assert_eq!(visible(&s), "a b i d");
    }

    #[test]
    fn code_fence_is_boxed() {
        let out = render(&["```js", "const a = 1;", "```"], 80);
        assert!(out[0].contains("╭─ js"), "{:?}", out);
        assert!(visible(&out[1]).contains("const a = 1;"));
        assert!(out[2].contains('╰'));
    }

    #[test]
    fn table_rows_share_one_width_including_emoji_and_bold() {
        let out = render(
            &[
                "| 项 | 状态 | 值 |",
                "| --- | :---: | ---: |",
                "| 上下文窗口 | ✅ | **1000000** |",
                "| 模型 | ⚠ | `deepseek` |",
            ],
            80,
        );
        let widths: Vec<usize> = out.iter().map(|r| display_width(r)).collect();
        assert_eq!(out.len(), 6, "{:#?}", out);
        assert!(
            widths.iter().all(|x| *x == widths[0]),
            "row widths differ: {:?}\n{:#?}",
            widths,
            out.iter().map(|l| visible(l)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn wide_table_degrades_to_stacked_cards_without_truncating() {
        let cols = 50;
        let long_desc = "这是一段很长的中文说明绝对不能被截断成省略号必须完整保留到最后一个字";
        let out = render(
            &[
                "| 项 | 说明 |",
                "| --- | --- |",
                &format!("| Rust | {} |", long_desc),
            ],
            cols,
        );
        // Should NOT draw a broken box
        assert!(!out.iter().any(|l| l.contains('┌')), "{:?}", out);
        let joined = out
            .iter()
            .map(|l| visible(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Rust"), "missing key: {}", joined);
        assert!(
            joined.contains(long_desc),
            "stacked card must keep EVERY character: {}",
            joined
        );
        assert!(!joined.contains('…'), "must not truncate: {}", joined);
    }

    #[test]
    fn right_alignment_is_honoured() {
        let out = render(&["| a | b |", "| --- | ---: |", "| x | 42 |"], 60);
        let row = out.iter().find(|l| visible(l).contains("42")).unwrap();
        let v = visible(row);
        assert!(v.ends_with('│'), "row keeps its right border: {:?}", v);
        assert!(
            v.contains(" 42 │"),
            "right-aligned cell hugs its border: {:?}",
            v
        );
    }

    #[test]
    fn rules_and_rows_line_up() {
        let out = render(&["| a | b |", "| --- | --- |", "| x | y |"], 60);
        let widths: Vec<usize> = out.iter().map(|l| display_width(l)).collect();
        assert!(widths.iter().all(|w| *w == widths[0]), "{:?}", widths);
    }

    #[test]
    fn lone_pipe_line_is_not_a_table() {
        let out = render(&["| only one row |"], 60);
        assert!(!out.iter().any(|l| l.contains('┌')), "{:?}", out);
        assert!(out.iter().any(|l| l.contains("| only one row |")));
    }

    #[test]
    fn headings_and_bullets() {
        let out = render(&["# Title", "- one", "- two"], 60);
        assert!(out[0].contains(BOLD));
        assert!(out[1].contains('•') && out[2].contains('•'));
    }

    #[test]
    fn markdown_strips_untrusted_ansi_escapes() {
        let out = render(
            &[
                "hello \x1b[2J\x1b]52;c;evil\x07world",
                "```",
                "\x1b[31mcode\x1b[0m",
                "```",
            ],
            60,
        );
        let joined = out.join("\n");
        assert!(
            !joined.contains("\x1b[2J"),
            "CSI clear screen must be stripped"
        );
        assert!(
            !joined.contains("\x1b]52;"),
            "OSC 52 clipboard attack must be stripped"
        );
        assert!(visible(&out[0]).contains("hello world"));
        assert!(visible(&out[2]).contains("code"));
    }

    #[test]
    fn clear_frost_headings_layers_h1_h2_h3() {
        let out = render(&["# H1", "## H2", "### H3", "#### H4"], 70);
        assert_eq!(visible(&out[0]).trim(), "H1");
        assert_eq!(visible(&out[1]).trim(), "H2");
        assert_eq!(visible(&out[2]).trim(), "H3");
        assert_eq!(visible(&out[3]).trim(), "H4");
        assert!(out[0].contains(h1()) && out[0].contains(BOLD));
        assert!(out[1].contains(h2()) && out[1].contains(BOLD));
        assert!(out[2].contains(h3()) && out[2].contains(BOLD));
        assert!(out[3].contains(h3()));
        assert!(!visible(&out[1]).contains('#'), "raw markdown # must be stripped");
    }

    #[test]
    fn inline_bold_renders_nested_code_without_raw_backticks() {
        let rendered = inline("**secret-key 在 `~/.local-mcp/cli.json` 的 `secretKey` 字段里**");
        let plain = visible(&rendered);
        assert_eq!(plain, "secret-key 在 ~/.local-mcp/cli.json 的 secretKey 字段里");
        assert!(!plain.contains('`'), "nested backticks must be stripped: {plain:?}");
        assert!(rendered.contains(inline_teal()), "nested code must use teal highlight");
        assert!(rendered.contains(bold_white()), "surrounding bold white must be restored");

        let strike = inline("~~旧字段 `oldKey` 已废弃~~");
        assert_eq!(visible(&strike), "旧字段 oldKey 已废弃");
        assert!(strike.contains(STRIKE) && strike.contains(inline_teal()));

        // Delimiters inside backticks must not prematurely close outer bold/italic
        let pow = inline("**使用 `a ** b` 幂运算**");
        assert_eq!(visible(&pow), "使用 a ** b 幂运算");
        assert!(pow.contains(BOLD) && pow.contains(inline_teal()));

        let snake = inline("_检查 `foo_bar` 字段_");
        assert_eq!(visible(&snake), "检查 foo_bar 字段");
        assert!(snake.contains(ITALIC) && snake.contains(inline_teal()));

        let triple = inline("***bold italic***");
        assert_eq!(visible(&triple), "bold italic");
        assert!(triple.contains(BOLD) && triple.contains(ITALIC));
    }

    #[test]
    fn non_heading_hash_lines_preserve_leading_hash() {
        let out = render(&["#include <stdio.h>", "#123 issue", "#FF00AA", "####### too many"], 70);
        assert_eq!(visible(&out[0]).trim(), "#include <stdio.h>");
        assert_eq!(visible(&out[1]).trim(), "#123 issue");
        assert_eq!(visible(&out[2]).trim(), "#FF00AA");
        assert_eq!(visible(&out[3]).trim(), "####### too many");
    }

    #[test]
    fn clear_frost_task_lists_and_strikethrough() {
        let out = render(&["- [x] done item", "- [ ] todo item", "~~gone~~"], 70);
        assert!(out[0].contains(check_ok()) && out[0].contains(BOLD));
        assert!(out[0].contains("[x]") && out[0].contains(md_muted()));
        assert_eq!(visible(&out[0]).trim(), "[x] done item");
        assert!(out[1].contains(md_muted()) && out[1].contains("[ ]"));
        assert_eq!(visible(&out[1]).trim(), "[ ] todo item");
        assert!(out[2].contains(STRIKE) && out[2].contains(strike_gray()));
        assert_eq!(visible(&out[2]).trim(), "gone");
    }

    #[test]
    fn clear_frost_ordered_list_quote_and_inline_code() {
        let out = render(&["1. first", "2. second", "> quoted **bold**", "run `cargo`"], 70);
        assert!(out[0].contains(list_num()) && out[0].contains(BOLD));
        assert!(visible(&out[0]).trim().starts_with("1. first"));
        assert!(out[1].contains(list_num()));
        assert!(out[2].contains(quote_bar()) && out[2].contains("▎"));
        assert!(out[2].contains(quote_text()) && out[2].contains(BOLD));
        assert!(out[3].contains(inline_teal()) && out[3].contains(BOLD));
        assert_eq!(visible(&out[3]).trim(), "run cargo");
    }

    #[test]
    fn clear_frost_code_highlight_python_and_rust() {
        let py = highlight_code_line("python", "def greet(name): return f\"hi {name}\" # note");
        assert!(py.contains(code_kw()), "{py:?}");
        assert!(py.contains(code_fn()), "{py:?}");
        assert!(py.contains(code_str()), "{py:?}");
        assert!(py.contains(code_num()), "{py:?}");
        assert!(py.contains(md_muted()), "{py:?}");
        let py_num = highlight_code_line("python", "x = 42");
        assert!(py_num.contains(code_num()), "{py_num:?}");

        let rs = highlight_code_line("rust", "fn add(a: i32) -> i32 { a + 1 } // comment");
        assert!(rs.contains(code_kw()) && rs.contains(BOLD), "{rs:?}");
        assert!(rs.contains(code_fn()), "{rs:?}");
        assert!(rs.contains(code_num()), "{rs:?}");
        assert!(rs.contains(md_muted()), "{rs:?}");
        let rs_str = highlight_code_line("rust", "let s = \"hello\";");
        assert!(rs_str.contains(code_str()), "{rs_str:?}");

        let plain = highlight_code_line("", "no highlighting here");
        assert!(!plain.contains(code_kw()));
        assert!(plain.contains(soft_white()));

        let fstr = highlight_code_line("python", r#"return f"你好，{name}""#);
        assert!(
            visible(&fstr).contains(r#"f"你好，{name}""#),
            "f-string prefix must be kept: {fstr:?}"
        );
    }

    #[test]
    fn clear_frost_table_header_and_hairline() {
        let out = render(&["| A | B |", "| --- | --- |", "| 1 | 2 |"], 60);
        assert!(out[0].contains(hairline()));
        assert!(out[1].contains(h2()) && out[1].contains(BOLD));
        assert!(out[2].contains(hairline()));
    }

    #[test]
    fn preview_partial_matches_final_colouring() {
        let mut md = MarkdownStream::with_width(70);
        let h = md.preview_partial("## Heading");
        assert!(h.contains(h2()) && h.contains(BOLD));
        assert_eq!(visible(&h).trim(), "Heading");
        let task = md.preview_partial("- [x] done");
        assert!(task.contains(check_ok()));
        let quote = md.preview_partial("> hi");
        assert!(quote.contains(quote_bar()) && quote.contains(quote_text()));
        let ordered = md.preview_partial("2. item");
        assert!(ordered.contains(list_num()));
        md.line("```python");
        let code = md.preview_partial("def hi(): return 1");
        assert!(code.contains(code_kw()) && code.contains(code_fn()), "{code:?}");
        md.line("```");
    }
}
