//! 把会话历史重新画回屏幕（`--resume` / `/resume` 用）。
//!
//! 为什么需要单独一份：`--resume` 早期只把消息读进内存，屏幕上什么都不显示，
//! 用户看到的就是一片空白。JS 版有 `replaySession`，这里是它的对应实现。
//!
//! 规则和 JS 一致：
//!   - 只重放用户提问和助手正文，工具调用/系统注入全部跳过
//!   - 单条正文最多 400 行，整段历史总预算 2000 行（从最近的往前分配）
//!   - 用户消息画成高亮块，助手正文走 Markdown 渲染

use crate::composer::render_user_message;
use crate::markdown::MarkdownStream;
use crate::viewport::Viewport;

const PER_MESSAGE_LINES: usize = 400;
const TOTAL_LINE_BUDGET: usize = 2000;
const MAX_MESSAGES: usize = 80;

/// 把 `pairs`（role, text）重放到视口里。**追加**，不清屏
/// （调用方通常在 banner 之后调它，清屏会把抬头抹掉）。
pub fn replay(vp: &mut Viewport, pairs: &[(String, String)]) {
    let start = pairs.len().saturating_sub(MAX_MESSAGES);
    let slice = &pairs[start..];

    // 从最后往前分配行预算
    let mut budgets: Vec<usize> = vec![0; slice.len()];
    let mut left = TOTAL_LINE_BUDGET;
    for i in (0..slice.len()).rev() {
        let lines = slice[i].1.lines().count().min(PER_MESSAGE_LINES);
        let take = lines.min(left);
        budgets[i] = take;
        left -= take;
        if left == 0 {
            break;
        }
    }

    let width = vp.width;
    let mut text = String::new();
    for (i, (role, body)) in slice.iter().enumerate() {
        if budgets[i] == 0 {
            continue;
        }
        let lines: Vec<&str> = body.lines().collect();
        let from = lines.len().saturating_sub(budgets[i]);
        let shown = lines[from..].join("\n");
        // 双保险：`replayable()` 已过滤过，但这里再挡一次，避免调用方直接传原始消息
        if shown.trim_start().starts_with("[系统切换提示]")
            || shown.trim_start().starts_with("[用户刚在终端手动执行")
            || shown.trim_start().starts_with("[view_image")
        {
            continue;
        }
        if role == "user" {
            text.push_str(&render_user_message(&shown, width));
        } else {
            let mut md = MarkdownStream::with_width(width);
            let mut rendered = Vec::new();
            for line in shown.lines() {
                rendered.extend(md.line(line));
            }
            rendered.extend(md.flush());
            for line in rendered {
                text.push_str(&line);
                text.push('\n');
            }
            text.push('\n');
        }
    }
    if !text.is_empty() {
        vp.ingest(&text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewport::SharedSink;

    fn vp(cols: usize, rows: usize) -> (Viewport, SharedSink) {
        let sink = SharedSink::new();
        let v = Viewport::new(Box::new(sink.clone()), cols, rows);
        (v, sink)
    }

    #[test]
    fn replay_puts_history_on_screen() {
        let (mut v, _sink) = vp(80, 24);
        v.active = true;
        v.open();
        let pairs = vec![
            ("user".to_string(), "你好，帮我看看代码".to_string()),
            (
                "assistant".to_string(),
                "第一行回答\n第二行回答\n第三行".to_string(),
            ),
        ];
        replay(&mut v, &pairs);

        let frame = _sink.peek();
        let mut scr = crate::Screen::new(80, 24);
        scr.apply(&frame);
        let screen = scr.text().join("\n");
        assert!(
            screen.contains("帮我看看代码"),
            "user message missing: {}",
            screen
        );
        assert!(
            screen.contains("第二行回答"),
            "assistant body missing: {}",
            screen
        );
    }

    #[test]
    fn replay_skips_machine_notices() {
        let (mut v, sink) = vp(80, 24);
        v.active = true;
        v.open();
        let pairs = vec![
            (
                "user".to_string(),
                "[系统切换提示] model changed".to_string(),
            ),
            ("user".to_string(), "真正的问题".to_string()),
        ];
        replay(&mut v, &pairs);
        let frame = sink.peek();
        assert!(!frame.contains("系统切换提示"), "notice should be filtered");
        assert!(frame.contains("真正的问题"));
    }

    #[test]
    fn replay_respects_total_budget() {
        let (mut v, sink) = vp(80, 24);
        v.active = true;
        v.open();
        let mut pairs = Vec::new();
        for i in 0..40 {
            pairs.push((
                "assistant".to_string(),
                format!("MSG{}-{}", i, "x".repeat(300)),
            ));
        }
        replay(&mut v, &pairs);
        // 只验证不炸 + 有内容；预算具体值由 PER_MESSAGE/TOTAL 决定
        assert!(!sink.peek().is_empty());
    }
}
