//! `web_fetch` tool: fetches HTTP(S) webpages or runs lightweight keyless web search
//! (DuckDuckGo HTML with Bing HTML fallback), returning cleaned plain text.

use crate::tools::{middle_truncate, ToolResult};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::watch;

fn decode_html_entities(s: &str) -> String {
    static NUM_ENTITY_RE: OnceLock<Regex> = OnceLock::new();
    let num_re = NUM_ENTITY_RE.get_or_init(|| {
        Regex::new(r"&#(?:x([0-9a-fA-F]{1,6})|([0-9]{1,7}));").expect("INVARIANT: static regex")
    });

    // Decode named & numeric entities first, and decode `&amp;` LAST so literal
    // escaped entities like `&amp;lt;` or `&amp;#39;` are never double-unescaped.
    let basic = s
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");

    let decoded = num_re.replace_all(&basic, |caps: &regex::Captures| {
        let code = if let Some(hex) = caps.get(1) {
            u32::from_str_radix(hex.as_str(), 16).ok()
        } else if let Some(dec) = caps.get(2) {
            dec.as_str().parse::<u32>().ok()
        } else {
            None
        };
        code.and_then(char::from_u32)
            .map(|c| c.to_string())
            .unwrap_or_else(|| caps[0].to_string())
    });
    decoded.replace("&amp;", "&")
}

pub(crate) fn strip_html(html: &str) -> String {
    static SELF_CLOSE_BLOCK_RE: OnceLock<Regex> = OnceLock::new();
    static SCRIPT_RE: OnceLock<Regex> = OnceLock::new();
    static STYLE_RE: OnceLock<Regex> = OnceLock::new();
    static NOSCRIPT_RE: OnceLock<Regex> = OnceLock::new();
    static SVG_RE: OnceLock<Regex> = OnceLock::new();
    static BR_RE: OnceLock<Regex> = OnceLock::new();
    static STRUCT_RE: OnceLock<Regex> = OnceLock::new();
    static LI_RE: OnceLock<Regex> = OnceLock::new();
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    static SP_RE: OnceLock<Regex> = OnceLock::new();
    static NL_RE: OnceLock<Regex> = OnceLock::new();

    // Remove self-closing `<svg ... />` / `<script ... />` first, then pair each tag
    // independently so a self-closing `<svg />` can never swallow body content up to `</script>`.
    let self_close = SELF_CLOSE_BLOCK_RE.get_or_init(|| {
        Regex::new(r"(?is)<(?:script|style|noscript|svg)\b[^>]*/>")
            .expect("INVARIANT: static regex")
    });
    let script_re = SCRIPT_RE.get_or_init(|| {
        Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>").expect("INVARIANT: static regex")
    });
    let style_re = STYLE_RE.get_or_init(|| {
        Regex::new(r"(?is)<style\b[^>]*>.*?</style\s*>").expect("INVARIANT: static regex")
    });
    let noscript_re = NOSCRIPT_RE.get_or_init(|| {
        Regex::new(r"(?is)<noscript\b[^>]*>.*?</noscript\s*>").expect("INVARIANT: static regex")
    });
    let svg_re = SVG_RE.get_or_init(|| {
        Regex::new(r"(?is)<svg\b[^>]*>.*?</svg\s*>").expect("INVARIANT: static regex")
    });
    let br = BR_RE.get_or_init(|| Regex::new(r"(?i)<br\s*/?>").expect("INVARIANT: static regex"));
    let li = LI_RE.get_or_init(|| Regex::new(r"(?i)<li[^>]*>").expect("INVARIANT: static regex"));
    let struct_end = STRUCT_RE.get_or_init(|| {
        Regex::new(r"(?i)</?(p|div|section|article|header|footer|h[1-6]|ul|ol|li|pre|blockquote|tr|table|hr)[^>]*>")
            .expect("INVARIANT: static regex")
    });
    let tag = TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("INVARIANT: static regex"));
    let sp = SP_RE.get_or_init(|| Regex::new(r"[ \t\r]+").expect("INVARIANT: static regex"));
    let nl = NL_RE.get_or_init(|| Regex::new(r"\n[ \t]*\n+").expect("INVARIANT: static regex"));

    let s = self_close.replace_all(html, " ");
    let s = script_re.replace_all(&s, " ");
    let s = style_re.replace_all(&s, " ");
    let s = noscript_re.replace_all(&s, " ");
    let s = svg_re.replace_all(&s, " ");
    let s = br.replace_all(&s, "\n");
    let s = li.replace_all(&s, "\n- ");
    let s = struct_end.replace_all(&s, "\n");
    let s = tag.replace_all(&s, " ");
    let s = decode_html_entities(&s);
    let s = sp.replace_all(&s, " ");
    let lines: Vec<&str> = s.lines().map(str::trim).collect();
    nl.replace_all(&lines.join("\n"), "\n").trim().to_string()
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{:02X}", other)),
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchHit {
    title: String,
    url: String,
    snippet: String,
}

fn clean_ddg_href(raw: &str) -> String {
    let unescaped = decode_html_entities(raw);
    if let Some(pos) = unescaped.find("uddg=") {
        let rest = &unescaped[pos + 5..];
        let end = rest.find('&').unwrap_or(rest.len());
        return percent_decode(&rest[..end]);
    }
    if unescaped.starts_with("//") {
        return format!("https:{}", unescaped);
    }
    unescaped
}

fn parse_ddg_html(html: &str, max_results: usize) -> Vec<SearchHit> {
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    static SNIP_RE: OnceLock<Regex> = OnceLock::new();
    let link_re = LINK_RE.get_or_init(|| {
        Regex::new(r#"(?is)<a[^>]*class="[^"]*result__a[^"]*"[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#)
            .expect("INVARIANT: static regex")
    });
    let snip_re = SNIP_RE.get_or_init(|| {
        Regex::new(r#"(?is)<(?:a|div|span)[^>]*class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</(?:a|div|span)>"#)
            .expect("INVARIANT: static regex")
    });

    let links: Vec<(usize, String, String)> = link_re
        .captures_iter(html)
        .filter_map(|c| {
            let m = c.get(0)?;
            let href = clean_ddg_href(c.get(1)?.as_str());
            let title = strip_html(c.get(2)?.as_str()).replace('\n', " ");
            if title.is_empty() || !href.starts_with("http") {
                return None;
            }
            Some((m.end(), title, href))
        })
        .collect();

    let mut hits = Vec::new();
    for (idx, (end_pos, title, url)) in links.iter().enumerate() {
        if hits.len() >= max_results {
            break;
        }
        let mut next_pos = links
            .get(idx + 1)
            .map(|(p, _, _)| *p)
            .unwrap_or_else(|| (*end_pos + 2500).min(html.len()));
        next_pos = next_pos.min(html.len());
        while next_pos > *end_pos && !html.is_char_boundary(next_pos) {
            next_pos -= 1;
        }
        let slice = &html[*end_pos..next_pos];
        let snippet = snip_re
            .captures(slice)
            .and_then(|c| c.get(1))
            .map(|m| strip_html(m.as_str()).replace('\n', " "))
            .unwrap_or_default();
        hits.push(SearchHit {
            title: title.clone(),
            url: url.clone(),
            snippet,
        });
    }
    hits
}

fn parse_bing_html(html: &str, max_results: usize) -> Vec<SearchHit> {
    static ITEM_RE: OnceLock<Regex> = OnceLock::new();
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    static SNIP_RE: OnceLock<Regex> = OnceLock::new();
    let item_re = ITEM_RE.get_or_init(|| {
        Regex::new(r#"(?is)<li[^>]*class="[^"]*b_algo[^"]*"[^>]*>(.*?)</li>"#)
            .expect("INVARIANT: static regex")
    });
    let link_re = LINK_RE.get_or_init(|| {
        Regex::new(r#"(?is)<h2[^>]*>\s*<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>"#)
            .expect("INVARIANT: static regex")
    });
    let snip_re = SNIP_RE.get_or_init(|| {
        Regex::new(r#"(?is)<p[^>]*>(.*?)</p>"#).expect("INVARIANT: static regex")
    });

    let mut hits = Vec::new();
    for cap in item_re.captures_iter(html) {
        if hits.len() >= max_results {
            break;
        }
        let body = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let Some(lc) = link_re.captures(body) else {
            continue;
        };
        let url = decode_html_entities(lc.get(1).map(|m| m.as_str()).unwrap_or(""));
        let title = strip_html(lc.get(2).map(|m| m.as_str()).unwrap_or("")).replace('\n', " ");
        if title.is_empty() || !url.starts_with("http") {
            continue;
        }
        let snippet = snip_re
            .captures(body)
            .and_then(|c| c.get(1))
            .map(|m| strip_html(m.as_str()).replace('\n', " "))
            .unwrap_or_default();
        hits.push(SearchHit {
            title,
            url,
            snippet,
        });
    }
    hits
}

fn classify_http_status(status: u16, url: &str) -> String {
    let hint = match status {
        403 => "访问被拒绝 (403 Forbidden)",
        404 => "页面不存在 (404 Not Found)",
        429 => "请求过于频繁被限流 (429 Too Many Requests)",
        500..=599 => "目标服务器异常 (5xx)",
        _ => "HTTP 状态异常",
    };
    format!("HTTP {} — {} ({})", status, hint, url)
}

async fn run_web_search(
    query: &str,
    max_results: usize,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> ToolResult {
    let encoded = percent_encode(query);
    let ddg_url = format!("https://html.duckduckgo.com/html/?q={}", encoded);
    let mut errors = Vec::new();

    match mcx_gw::fetch_url(&ddg_url, Duration::from_secs(12), cancel.as_deref_mut()).await {
        Ok((status, _, body)) if (200..300).contains(&status) => {
            let hits = parse_ddg_html(&body, max_results);
            if !hits.is_empty() {
                return ToolResult::ok(format_search_results(query, "DuckDuckGo", &hits));
            }
            errors.push("DuckDuckGo 未返回可解析结果".to_string());
        }
        Ok((status, _, _)) => errors.push(format!("DuckDuckGo HTTP {}", status)),
        Err(e) => {
            if e.contains("中止") {
                return ToolResult::err(format!("搜索已中止：{}", e));
            }
            errors.push(format!("DuckDuckGo {}", e));
        }
    }

    let bing_url = format!("https://www.bing.com/search?q={}", encoded);
    match mcx_gw::fetch_url(&bing_url, Duration::from_secs(12), cancel).await {
        Ok((status, _, body)) if (200..300).contains(&status) => {
            let hits = parse_bing_html(&body, max_results);
            if !hits.is_empty() {
                return ToolResult::ok(format_search_results(query, "Bing", &hits));
            }
            errors.push("Bing 未返回可解析结果".to_string());
        }
        Ok((status, _, _)) => errors.push(format!("Bing HTTP {}", status)),
        Err(e) => errors.push(format!("Bing {}", e)),
    }

    ToolResult::err(format!(
        "搜索失败（{}）。可尝试换关键词，或直接提供具体 url 抓取。",
        errors.join("；")
    ))
}

fn format_search_results(query: &str, engine: &str, hits: &[SearchHit]) -> String {
    let mut out = format!("Search: \"{}\" ({}, {} results)\n", query, engine, hits.len());
    for (i, h) in hits.iter().enumerate() {
        out.push_str(&format!("{}. {} | {}\n", i + 1, h.title, h.url));
        if !h.snippet.is_empty() {
            let clipped: String = h.snippet.chars().take(240).collect();
            out.push_str(&format!("   {}\n", clipped));
        }
    }
    out.trim_end().to_string()
}

pub async fn web_fetch_tool(
    args: &Value,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> ToolResult {
    let url = args.get("url").and_then(Value::as_str).unwrap_or("").trim();
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    if url.is_empty() && !query.is_empty() {
        let max_results = args
            .get("max_results")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, 10))
            .unwrap_or(6);
        return run_web_search(query, max_results, cancel).await;
    }

    if url.is_empty() {
        return ToolResult::err("请提供 url（抓取网页）或 query（网页搜索）");
    }

    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return ToolResult::err("url 必须以 http:// 或 https:// 开头");
    }

    let (status, ct, mut text) = match mcx_gw::fetch_url(url, Duration::from_secs(15), cancel).await
    {
        Ok(v) => v,
        Err(e) => return ToolResult::err(format!("抓取失败：{}", e)),
    };

    if !(200..300).contains(&status) {
        return ToolResult::err(classify_http_status(status, url));
    }

    if ct.to_ascii_lowercase().contains("html") || text.trim_start().starts_with('<') {
        text = strip_html(&text);
    }

    let cap = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1000, 60_000))
        .unwrap_or(16_000);
    let body = if text.is_empty() {
        "(空响应)".to_string()
    } else {
        middle_truncate(&text, cap, (cap * 65) / 100, (cap * 30) / 100)
    };

    ToolResult::ok(format!("URL: {}\n{}", url, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_html_preserves_structure_and_decodes_numeric_entities() {
        let html = "<h1>Title</h1><p>It&#39;s &apos;clean&apos; &#x2713; &#65;</p><ul><li>One</li><li>Two</li></ul>";
        let out = strip_html(html);
        assert!(out.contains("Title\nIt's 'clean' ✓ A"), "{out:?}");
        assert!(out.contains("- One\n- Two"), "{out:?}");
    }

    #[test]
    fn parses_ddg_and_bing_html_search_results() {
        let ddg = r#"<div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F&amp;rut=1">Rust Lang</a><a class="result__snippet">Systems programming &amp; safety</a></div>"#;
        let hits = parse_ddg_html(ddg, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Rust Lang");
        assert_eq!(hits[0].url, "https://rust-lang.org/");
        assert!(hits[0].snippet.contains("Systems programming & safety"));

        let bing = r#"<li class="b_algo"><h2><a href="https://example.com/doc">Example Doc</a></h2><p>Quick &#39;summary&#39;</p></li>"#;
        let bhits = parse_bing_html(bing, 5);
        assert_eq!(bhits.len(), 1);
        assert_eq!(bhits[0].url, "https://example.com/doc");
        assert_eq!(bhits[0].snippet, "Quick 'summary'");
    }

    #[test]
    fn strip_html_prevents_double_unescape_and_self_closing_svg_swallow() {
        let html = r#"<nav><svg class="icon" viewBox="0 0 16 16" /></nav><main><p>&amp;lt;div&amp;gt; &amp;#39;ok&#39;</p></main><script>var x=1;</script>"#;
        let out = strip_html(html);
        assert!(out.contains("&lt;div&gt;"), "must not double-unescape: {out:?}");
        assert!(out.contains("&#39;ok'"), "must not double-unescape numeric entity: {out:?}");
        assert!(!out.contains("var x=1"), "script body must still be stripped: {out:?}");
    }

    #[test]
    fn parse_ddg_html_never_panics_on_multibyte_cjk_slice_boundary() {
        // Construct HTML where `*end_pos + 2500` lands inside a 3-byte CJK character.
        let prefix = r#"<div class="result"><a class="result__a" href="https://example.com/cn">中文结果</a><a class="result__snippet">测试摘要</a>"#;
        let padding = "汉".repeat(1200); // 3600 bytes (> 2500)
        for shift in 0..3 {
            let html = format!("{}{}{}", prefix, "a".repeat(shift), padding);
            let hits = parse_ddg_html(&html, 5);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].title, "中文结果");
            assert_eq!(hits[0].snippet, "测试摘要");
        }
    }
}
