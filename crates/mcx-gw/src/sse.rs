//! Incremental UTF-8 safe SSE (`data: ...`) line parser.

use serde_json::Value;

#[derive(Debug, PartialEq)]
pub enum SseEvent {
    Data(Value),
    Done,
}

/// Streaming SSE parser that buffers incomplete UTF-8 byte sequences across TCP chunks
/// and splits on `\n` (stripping trailing `\r`).
#[derive(Default)]
pub struct SseParser {
    pending_bytes: Vec<u8>,
    line_buf: String,
    done: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Feed a raw byte chunk from HTTP response stream, returning parsed SSE JSON events.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        if self.done || chunk.is_empty() {
            return Vec::new();
        }
        self.pending_bytes.extend_from_slice(chunk);

        // Decode as much valid UTF-8 prefix as possible; keep trailing incomplete sequence for next chunk.
        loop {
            match std::str::from_utf8(&self.pending_bytes) {
                Ok(valid) => {
                    self.line_buf.push_str(valid);
                    self.pending_bytes.clear();
                    break;
                }
                Err(e) => {
                    let valid_up_to = e.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = std::str::from_utf8(&self.pending_bytes[..valid_up_to])
                            .expect("valid UTF-8 prefix");
                        self.line_buf.push_str(valid);
                    }
                    if let Some(err_len) = e.error_len() {
                        // Invalid UTF-8 byte sequence: emit replacement char and advance.
                        self.line_buf.push('\u{FFFD}');
                        self.pending_bytes.drain(..valid_up_to + err_len);
                    } else {
                        // Incomplete multi-byte character at end of chunk: wait for more bytes.
                        self.pending_bytes.drain(..valid_up_to);
                        break;
                    }
                }
            }
        }

        self.drain_lines()
    }

    /// Flush any remaining buffered line at EOF.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        if self.done {
            return Vec::new();
        }
        if !self.pending_bytes.is_empty() {
            let lossy = String::from_utf8_lossy(&self.pending_bytes);
            self.line_buf.push_str(&lossy);
            self.pending_bytes.clear();
        }
        let mut out = self.drain_lines();
        if !self.done && !self.line_buf.is_empty() {
            let tail = std::mem::take(&mut self.line_buf);
            if let Some(ev) = parse_sse_line(&tail) {
                if matches!(ev, SseEvent::Done) {
                    self.done = true;
                }
                out.push(ev);
            }
        }
        out
    }

    fn drain_lines(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        while !self.done {
            let Some(nl) = self.line_buf.find('\n') else {
                break;
            };
            let raw_line = self.line_buf[..nl].to_string();
            self.line_buf.drain(..=nl);
            if let Some(ev) = parse_sse_line(&raw_line) {
                if matches!(ev, SseEvent::Done) {
                    self.done = true;
                    events.push(ev);
                    break;
                }
                events.push(ev);
            }
        }
        events
    }
}

fn parse_sse_line(raw: &str) -> Option<SseEvent> {
    let line = raw.strip_suffix('\r').unwrap_or(raw);
    let payload = line.strip_prefix("data:")?.trim();
    if payload.is_empty() {
        return None;
    }
    if payload == "[DONE]" {
        return Some(SseEvent::Done);
    }
    serde_json::from_str::<Value>(payload)
        .ok()
        .map(SseEvent::Data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_split_multibyte_utf8_across_chunks() {
        let full = "data: {\"choices\":[{\"delta\":{\"content\":\"你好世界\"}}]}\n\ndata: [DONE]\n";
        let bytes = full.as_bytes();
        // Split right inside a 3-byte Chinese character
        let split_at = full.find("好").unwrap() + 1;
        let mut parser = SseParser::new();
        let mut all = parser.push_bytes(&bytes[..split_at]);
        all.extend(parser.push_bytes(&bytes[split_at..]));
        all.extend(parser.finish());

        assert_eq!(all.len(), 2);
        match &all[0] {
            SseEvent::Data(v) => assert_eq!(v["choices"][0]["delta"]["content"], "你好世界"),
            _ => panic!("expected data event"),
        }
        assert_eq!(all[1], SseEvent::Done);
    }
}
