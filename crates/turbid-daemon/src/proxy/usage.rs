//! Token usage and time to first token, read from an answer.

use super::*;

#[derive(Default)]
pub(super) struct Usage {
    pub(super) tokens_in: u32,
    pub(super) tokens_out: u32,
    pub(super) ttft_ms: Option<u32>,
    /// `cache_read_input_tokens`, when the answer reported it.
    pub(super) cache_read: Option<u32>,
    /// `cache_creation_input_tokens`, when the answer reported it.
    pub(super) cache_creation: Option<u32>,
}

pub(super) fn as_u32(v: Option<&Value>) -> Option<u32> {
    v.and_then(Value::as_u64)
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

impl Usage {
    /// Reads usage and time to first token from one SSE event.
    pub(super) fn see(&mut self, event: &str, data: &Value, started: Instant) {
        match event {
            "message_start" => {
                if let Some(n) = as_u32(data.pointer("/message/usage/input_tokens")) {
                    self.tokens_in = n;
                }
                if let Some(n) = as_u32(data.pointer("/message/usage/output_tokens")) {
                    self.tokens_out = n;
                }
                if let Some(n) = as_u32(data.pointer("/message/usage/cache_read_input_tokens")) {
                    self.cache_read = Some(n);
                }
                if let Some(n) = as_u32(data.pointer("/message/usage/cache_creation_input_tokens"))
                {
                    self.cache_creation = Some(n);
                }
            }
            "content_block_delta" if self.ttft_ms.is_none() => {
                self.ttft_ms = Some(elapsed_ms(started));
            }
            "message_delta" => {
                if let Some(n) = as_u32(data.pointer("/usage/output_tokens")) {
                    self.tokens_out = n;
                }
                if let Some(n) = as_u32(data.pointer("/usage/input_tokens")) {
                    self.tokens_in = n;
                }
                if let Some(n) = as_u32(data.pointer("/usage/cache_read_input_tokens")) {
                    self.cache_read = Some(n);
                }
                if let Some(n) = as_u32(data.pointer("/usage/cache_creation_input_tokens")) {
                    self.cache_creation = Some(n);
                }
            }
            _ => {}
        }
    }
    pub(super) fn see_message(&mut self, msg: &Value) {
        if let Some(n) = as_u32(msg.pointer("/usage/input_tokens")) {
            self.tokens_in = n;
        }
        if let Some(n) = as_u32(msg.pointer("/usage/output_tokens")) {
            self.tokens_out = n;
        }
        if let Some(n) = as_u32(msg.pointer("/usage/cache_read_input_tokens")) {
            self.cache_read = Some(n);
        }
        if let Some(n) = as_u32(msg.pointer("/usage/cache_creation_input_tokens")) {
            self.cache_creation = Some(n);
        }
    }

    /// The prompt tokens the server read: under Anthropic's usage semantics
    /// `input_tokens` leaves out the cached part (`cache_read_input_tokens`) and the part
    /// written to the cache (`cache_creation_input_tokens`).
    pub(super) fn prompt_tokens(&self) -> u32 {
        self.tokens_in
            .saturating_add(self.cache_read.unwrap_or(0))
            .saturating_add(self.cache_creation.unwrap_or(0))
    }
}

/// An event's data, parsed only when something reads it: usage and errors always,
/// everything else only for a capture.
pub(super) fn event_data(ev: &turbid_backends::sse::SseEvent, all: bool) -> Value {
    if all
        || matches!(
            ev.event.as_str(),
            "message_start" | "message_delta" | "error"
        )
    {
        serde_json::from_str(&ev.data).unwrap_or(Value::Null)
    } else {
        Value::Null
    }
}

pub(super) fn elapsed_ms(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}
