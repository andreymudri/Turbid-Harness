//! Folding an Anthropic SSE stream back into a message, for the capture store.

use super::*;

/// Folds an Anthropic SSE stream back into the Messages API `message` it carried, for the
/// capture store.
#[derive(Default)]
pub(super) struct Assembler {
    pub(super) message: Option<Value>,
    pub(super) blocks: Vec<Value>,
    /// Joined `input_json_delta`s per block.
    pub(super) json: Vec<String>,
}

impl Assembler {
    pub(super) fn index(data: &Value) -> Option<usize> {
        let i = usize::try_from(data.get("index")?.as_u64()?).ok()?;
        (i < MAX_BLOCKS).then_some(i)
    }

    pub(super) fn see(&mut self, event: &str, data: &Value) {
        match event {
            "message_start" => self.message = data.get("message").cloned(),
            "content_block_start" => {
                let Some(i) = Self::index(data) else { return };
                if self.blocks.len() <= i {
                    self.blocks.resize(i + 1, Value::Null);
                    self.json.resize(i + 1, String::new());
                }
                self.blocks[i] = data.get("content_block").cloned().unwrap_or(Value::Null);
            }
            "content_block_delta" => {
                let Some(i) = Self::index(data).filter(|i| *i < self.blocks.len()) else {
                    return;
                };
                let delta = &data["delta"];
                let append = |block: &mut Value, key: &str, more: Option<&str>| {
                    if let (Some(more), Some(obj)) = (more, block.as_object_mut()) {
                        let mut text = obj
                            .get(key)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        text.push_str(more);
                        obj.insert(key.to_owned(), Value::String(text));
                    }
                };
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        append(&mut self.blocks[i], "text", delta["text"].as_str())
                    }
                    Some("thinking_delta") => {
                        append(&mut self.blocks[i], "thinking", delta["thinking"].as_str());
                    }
                    Some("signature_delta") => {
                        append(
                            &mut self.blocks[i],
                            "signature",
                            delta["signature"].as_str(),
                        );
                    }
                    Some("input_json_delta") => {
                        if let Some(p) = delta["partial_json"].as_str() {
                            self.json[i].push_str(p);
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let Some(i) = Self::index(data).filter(|i| *i < self.blocks.len()) else {
                    return;
                };
                if !self.json[i].trim().is_empty()
                    && let Ok(input) = serde_json::from_str::<Value>(&self.json[i])
                    && let Some(obj) = self.blocks[i].as_object_mut()
                {
                    obj.insert("input".into(), input);
                }
            }
            "message_delta" => {
                let Some(msg) = self.message.as_mut().and_then(Value::as_object_mut) else {
                    return;
                };
                if let Some(delta) = data.get("delta").and_then(Value::as_object) {
                    for (k, v) in delta {
                        msg.insert(k.clone(), v.clone());
                    }
                }
                if let Some(usage) = data.get("usage").and_then(Value::as_object) {
                    let entry = msg
                        .entry("usage")
                        .or_insert_with(|| Value::Object(serde_json::Map::new()));
                    if let Some(u) = entry.as_object_mut() {
                        for (k, v) in usage {
                            u.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The assembled message, when the stream began with `message_start`.
    pub(super) fn message(self) -> Option<Value> {
        let mut msg = self.message?;
        let blocks: Vec<Value> = self.blocks.into_iter().filter(|b| !b.is_null()).collect();
        msg.as_object_mut()?
            .insert("content".into(), Value::Array(blocks));
        Some(msg)
    }
}
