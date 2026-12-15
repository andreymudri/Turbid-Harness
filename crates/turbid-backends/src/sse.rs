//! Anthropic Messages server-sent events: synthesising a stream from a whole message
//! ([`from_message`]), parsing a stream incrementally ([`SseParser`]) and the keep-alive
//! [`ping`] frame.

use bytes::Bytes;
use serde_json::{Value, json};

/// One `event:`/`data:` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` field; `message` when the frame has none.
    pub event: String,
    /// The `data:` lines, joined with `\n`.
    pub data: String,
}

/// An `event: ping` frame, as Anthropic sends to keep a quiet stream open.
pub fn ping() -> Bytes {
    frame("ping", &json!({"type": "ping"}))
}

fn frame(event: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

/// The event stream Anthropic would have sent for `msg`, a complete Messages response:
/// `message_start`, then per content block `content_block_start`, one
/// `content_block_delta` (`text_delta`, `input_json_delta` or `thinking_delta`, plus a
/// `signature_delta` for signed thinking) and `content_block_stop`, then `message_delta`
/// (stop reason and output tokens) and `message_stop`. Other block types are sent whole in
/// their `content_block_start`.
pub fn from_message(msg: &Value) -> Vec<Bytes> {
    let usage = msg.get("usage").cloned().unwrap_or_else(|| json!({}));
    let mut start_usage = serde_json::Map::new();
    start_usage.insert(
        "input_tokens".into(),
        usage.get("input_tokens").cloned().unwrap_or(json!(0)),
    );
    for key in ["cache_creation_input_tokens", "cache_read_input_tokens"] {
        if let Some(v) = usage.get(key) {
            start_usage.insert(key.into(), v.clone());
        }
    }
    start_usage.insert("output_tokens".into(), json!(0));

    let field = |k: &str| msg.get(k).cloned().unwrap_or(Value::Null);
    let id = msg
        .get("id")
        .cloned()
        .unwrap_or_else(|| json!("msg_turbid"));
    let mut out = vec![frame(
        "message_start",
        &json!({
            "type": "message_start",
            "message": {
                "id": id,
                "type": "message",
                "role": "assistant",
                "model": field("model"),
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": Value::Object(start_usage),
            }
        }),
    )];

    let blocks = msg
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (index, block) in blocks.iter().enumerate() {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        let (start, deltas): (Value, Vec<Value>) = match kind {
            "text" => (
                json!({"type": "text", "text": ""}),
                vec![
                    json!({"type": "text_delta", "text": block.get("text").cloned().unwrap_or(json!(""))}),
                ],
            ),
            "tool_use" | "server_tool_use" => {
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                (
                    json!({
                        "type": kind,
                        "id": block.get("id").cloned().unwrap_or(Value::Null),
                        "name": block.get("name").cloned().unwrap_or(Value::Null),
                        "input": {},
                    }),
                    vec![json!({"type": "input_json_delta", "partial_json": input.to_string()})],
                )
            }
            "thinking" => {
                let mut d = vec![json!({
                    "type": "thinking_delta",
                    "thinking": block.get("thinking").cloned().unwrap_or(json!("")),
                })];
                if let Some(sig) = block.get("signature") {
                    d.push(json!({"type": "signature_delta", "signature": sig}));
                }
                (json!({"type": "thinking", "thinking": ""}), d)
            }
            _ => (block.clone(), Vec::new()),
        };
        out.push(frame(
            "content_block_start",
            &json!({"type": "content_block_start", "index": index, "content_block": start}),
        ));
        for delta in deltas {
            out.push(frame(
                "content_block_delta",
                &json!({"type": "content_block_delta", "index": index, "delta": delta}),
            ));
        }
        out.push(frame(
            "content_block_stop",
            &json!({"type": "content_block_stop", "index": index}),
        ));
    }

    out.push(frame(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": {"stop_reason": field("stop_reason"), "stop_sequence": field("stop_sequence")},
            "usage": {"output_tokens": usage.get("output_tokens").cloned().unwrap_or(json!(0))},
        }),
    ));
    out.push(frame("message_stop", &json!({"type": "message_stop"})));
    out
}

/// Incremental SSE parser: feed it bytes as they arrive, in any split, and get the frames
/// completed so far. Handles `\n` and `\r\n` line ends, multi-line `data:`, and ignores
/// comment lines (`:`) and unknown fields.
#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    /// The rest of a line dropped for its size is still to come: ignore up to its end.
    skip_rest: bool,
}

/// The longest SSE line kept; a longer one is dropped.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; returns every frame completed by them.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(at) = self.buf[start..].iter().position(|b| *b == b'\n') {
            let nl = start + at;
            let mut end = nl;
            if end > start && self.buf[end - 1] == b'\r' {
                end -= 1;
            }
            let line = String::from_utf8_lossy(&self.buf[start..end]).into_owned();
            start = nl + 1;
            self.line(&line, &mut out);
        }
        // One shift of the leftover partial line per push, not one per line.
        self.buf.drain(..start);
        if self.buf.len() > MAX_LINE_BYTES {
            tracing::warn!(
                bytes = self.buf.len(),
                "an SSE line passed the size cap; dropping it"
            );
            self.buf.clear();
            self.skip_rest = true;
        }
        out
    }

    /// Bytes held for a line not yet complete.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    fn line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if std::mem::take(&mut self.skip_rest) {
            // The tail of a line dropped for its size.
            return;
        }
        if line.is_empty() {
            if !self.data.is_empty() || self.event.is_some() {
                out.push(SseEvent {
                    event: self.event.take().unwrap_or_else(|| "message".to_owned()),
                    data: std::mem::take(&mut self.data).join("\n"),
                });
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_owned()),
            "data" => self.data.push(value.to_owned()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(frames: &[Bytes]) -> Vec<SseEvent> {
        let mut p = SseParser::new();
        frames.iter().flat_map(|f| p.push(f)).collect()
    }

    fn data(e: &SseEvent) -> Value {
        serde_json::from_str(&e.data).unwrap()
    }

    #[test]
    fn many_lines_in_one_chunk_parse_in_order() {
        let mut text = String::new();
        for i in 0..5000 {
            text.push_str(&format!("event: e{i}\r\ndata: {i}\r\n\r\n"));
        }
        let mut p = SseParser::new();
        // Split mid-line so a partial line is carried over.
        let (a, b) = text.as_bytes().split_at(text.len() / 2 + 3);
        let mut events = p.push(a);
        events.extend(p.push(b));
        assert_eq!(events.len(), 5000);
        assert_eq!(events[0].event, "e0");
        assert_eq!(events[4999].data, "4999");
    }

    #[test]
    fn a_line_past_the_cap_is_dropped_and_parsing_recovers() {
        let mut p = SseParser::new();
        let huge = vec![b'x'; MAX_LINE_BYTES + 10];
        assert!(p.push(b"data: ").is_empty());
        assert!(p.push(&huge).is_empty());
        assert!(p.buffered() <= MAX_LINE_BYTES);
        let events = p.push(b"\n\nevent: ok\ndata: 1\n\n");
        assert_eq!(events.last().map(|e| e.event.as_str()), Some("ok"));
    }

    #[test]
    fn from_message_produces_the_anthropic_event_sequence() {
        let msg = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "qwen3:8b",
            "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "sig"},
                {"type": "text", "text": "Hello"},
                {"type": "tool_use", "id": "tu_1", "name": "glob", "input": {"pattern": "*.rs"}},
            ],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "usage": {"input_tokens": 12, "output_tokens": 7, "cache_read_input_tokens": 3},
        });
        let events = parse_all(&from_message(&msg));
        let names: Vec<&str> = events.iter().map(|e| e.event.as_str()).collect();
        assert_eq!(
            names,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        for e in &events {
            assert_eq!(
                data(e)["type"],
                json!(e.event),
                "type field matches event name"
            );
        }
        let start = data(&events[0]);
        assert_eq!(start["message"]["id"], "msg_1");
        assert_eq!(start["message"]["model"], "qwen3:8b");
        assert_eq!(start["message"]["content"], json!([]));
        assert_eq!(start["message"]["usage"]["input_tokens"], 12);
        assert_eq!(start["message"]["usage"]["cache_read_input_tokens"], 3);

        assert_eq!(
            data(&events[2])["delta"],
            json!({"type": "thinking_delta", "thinking": "hmm"})
        );
        assert_eq!(
            data(&events[3])["delta"],
            json!({"type": "signature_delta", "signature": "sig"})
        );
        assert_eq!(data(&events[5])["index"], 1);
        assert_eq!(
            data(&events[6])["delta"],
            json!({"type": "text_delta", "text": "Hello"})
        );
        let tool_start = data(&events[8]);
        assert_eq!(
            tool_start["content_block"],
            json!({"type": "tool_use", "id": "tu_1", "name": "glob", "input": {}})
        );
        let partial = data(&events[9])["delta"]["partial_json"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            serde_json::from_str::<Value>(&partial).unwrap(),
            json!({"pattern": "*.rs"})
        );
        let delta = data(&events[11]);
        assert_eq!(
            delta["delta"],
            json!({"stop_reason": "tool_use", "stop_sequence": null})
        );
        assert_eq!(delta["usage"], json!({"output_tokens": 7}));
    }

    #[test]
    fn from_message_tolerates_a_sparse_message() {
        let events = parse_all(&from_message(
            &json!({"content": [{"type": "text", "text": "x"}]}),
        ));
        assert_eq!(events.first().unwrap().event, "message_start");
        assert_eq!(events.last().unwrap().event, "message_stop");
        assert_eq!(data(&events[0])["message"]["usage"]["input_tokens"], 0);
    }

    #[test]
    fn parser_handles_any_split_crlf_comments_and_multiline_data() {
        let raw = b": comment\r\nevent: a\r\ndata: {\"x\":1}\r\n\r\nevent: b\ndata: line1\ndata: line2\n\ndata: plain\n\n";
        let expect = vec![
            SseEvent {
                event: "a".into(),
                data: "{\"x\":1}".into(),
            },
            SseEvent {
                event: "b".into(),
                data: "line1\nline2".into(),
            },
            SseEvent {
                event: "message".into(),
                data: "plain".into(),
            },
        ];
        let mut p = SseParser::new();
        assert_eq!(p.push(raw), expect);
        let mut p = SseParser::new();
        let one_by_one: Vec<SseEvent> = raw.iter().flat_map(|b| p.push(&[*b])).collect();
        assert_eq!(one_by_one, expect);
        // An unfinished frame waits for its blank line.
        let mut p = SseParser::new();
        assert!(p.push(b"event: c\ndata: 1\n").is_empty());
        assert_eq!(p.push(b"\n").len(), 1);
    }

    #[test]
    fn ping_is_an_anthropic_ping_frame() {
        let mut p = SseParser::new();
        let events = p.push(&ping());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "ping");
        assert_eq!(data(&events[0]), json!({"type": "ping"}));
        assert_eq!(&ping()[..], b"event: ping\ndata: {\"type\":\"ping\"}\n\n");
    }
}
