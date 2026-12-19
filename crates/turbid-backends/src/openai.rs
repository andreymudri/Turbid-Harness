//! Adapter for servers that speak OpenAI's `/v1/chat/completions` instead of Anthropic
//! `/v1/messages`: any OpenAI-compatible server (`kind = "openai"`) and qe, our own engine
//! (`kind = "qe"`). A request is translated to a chat completion ([`to_openai`]) and the
//! streamed answer back to Anthropic server-sent events ([`Translator`]), so everything after
//! the adapter (stream guard, escalation, traces) sees an Anthropic stream.

use crate::backend::{
    Backend, BackendError, ByteStream, Capabilities, Health, ModelInfo, RawResponse, bearer,
    byte_stream, classify_error, prepare_raw, read_json, send,
};
use crate::sse::SseParser;
use bytes::Bytes;
use futures::StreamExt as _;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Which server an [`OpenAiBackend`] talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// Any `/v1/chat/completions` server.
    Openai,
    /// qe: health from `/api/version`, the served context from `/api/ps`, model `qe`.
    Qe,
}

pub struct OpenAiBackend {
    pub name: String,
    pub flavor: Flavor,
    pub url: String,
    pub model: Option<String>,
    pub context: Option<u32>,
    pub slots: u32,
    /// Environment variable holding this server's key ([`crate::backend::bearer`]).
    pub api_key_env: Option<String>,
    pub http: reqwest::Client,
    /// The first model `/v1/models` lists, used when no `model` is configured.
    discovered: tokio::sync::OnceCell<String>,
}

impl OpenAiBackend {
    pub fn new(
        name: &str,
        flavor: Flavor,
        url: &str,
        model: Option<String>,
        context: Option<u32>,
        slots: u32,
        api_key_env: Option<String>,
    ) -> anyhow::Result<Self> {
        let model = model.or_else(|| (flavor == Flavor::Qe).then(|| "qe".to_owned()));
        Ok(Self {
            name: name.to_owned(),
            flavor,
            url: crate::backend::trim_url(url).to_owned(),
            model,
            context,
            slots,
            api_key_env,
            http: crate::backend::http_client()?,
            discovered: tokio::sync::OnceCell::new(),
        })
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response, BackendError> {
        let url = self.endpoint(path);
        send(
            bearer(self.http.get(&url), self.api_key_env.as_deref()),
            &self.name,
            &url,
        )
        .await
    }

    async fn models_json(&self) -> Result<Value, BackendError> {
        read_json(self.get("/v1/models").await?, self.context).await
    }

    /// The configured model, else the first one `/v1/models` lists.
    async fn model(&self) -> Result<String, BackendError> {
        if let Some(m) = &self.model {
            return Ok(m.clone());
        }
        self.discovered
            .get_or_try_init(|| async {
                let v = self.models_json().await?;
                v.pointer("/data/0/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        BackendError::Invalid(
                            "/v1/models lists no model; set `model` for this backend".to_owned(),
                        )
                    })
            })
            .await
            .cloned()
    }

    /// POSTs the translated request and returns the server's answer as Anthropic SSE.
    async fn stream(&self, body: Value) -> Result<ByteStream, BackendError> {
        let model = self.model().await?;
        let body = prepare_raw(body, Some(&model), Some(4096), &self.capabilities())?;
        let request = to_openai(&body, &model)?;
        let url = self.endpoint("/v1/chat/completions");
        let req = bearer(self.http.post(&url), self.api_key_env.as_deref()).json(&request);
        let resp = send(req, &self.name, &url).await?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let text = resp.text().await.map_err(|e| {
                BackendError::Invalid(format!("could not read the response body: {e}"))
            })?;
            return Err(classify_error(status, &text, self.context));
        }
        let is_json = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("application/json"));
        let stops = body
            .get("stop_sequences")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let translator = Translator::new(model, stops);
        if is_json {
            // A server that ignored `stream: true`: translate the whole completion at once.
            let v = read_json(resp, self.context).await?;
            let mut tr = translator;
            let mut frames = tr.chunk(&completion_as_chunk(&v))?;
            frames.extend(tr.finish()?);
            return Ok(Box::pin(futures::stream::iter(frames.into_iter().map(Ok))));
        }
        Ok(translate(byte_stream(resp), translator))
    }
}

#[async_trait::async_trait]
impl Backend for OpenAiBackend {
    fn name(&self) -> &str {
        &self.name
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            count_tokens: false,
            tool_choice: true,
            cache_control: false,
            // qe refuses `think` on its OpenAI endpoint, and the OpenAI API has no common
            // switch for it: thinking is stripped from requests.
            thinking: false,
            max_context: self.context,
            slots: self.slots,
        }
    }
    /// `openai`: `GET /v1/models`. `qe`: `GET /api/version`. 2xx is healthy.
    async fn health(&self) -> Result<Health, BackendError> {
        let path = match self.flavor {
            Flavor::Openai => "/v1/models",
            Flavor::Qe => "/api/version",
        };
        let resp = self.get(path).await?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let hint = if matches!(status, 401 | 403) {
                ": the server wants a key; set api_key_env"
            } else {
                ""
            };
            return Ok(Health {
                ok: false,
                version: None,
                detail: Some(format!("{path} returned {status}{hint}")),
            });
        }
        let version = match self.flavor {
            Flavor::Qe => read_json(resp, self.context)
                .await
                .ok()
                .and_then(|v| v.get("version").and_then(Value::as_str).map(str::to_owned)),
            Flavor::Openai => None,
        };
        Ok(Health {
            ok: true,
            version,
            detail: None,
        })
    }
    /// `GET /v1/models`, one entry per `data[].id`, each reported loaded.
    async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError> {
        let v = self.models_json().await?;
        let data = v
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| BackendError::Invalid("expected a `data` array".to_owned()))?;
        data.iter()
            .map(|m| {
                let id = m
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BackendError::Invalid("a model has no `id`".to_owned()))?;
                Ok(ModelInfo {
                    name: id.to_owned(),
                    size_bytes: None,
                    loaded: true,
                })
            })
            .collect()
    }
    async fn messages(&self, body: Value) -> Result<Value, BackendError> {
        let mut stream = self.stream(body).await?;
        let mut parser = SseParser::new();
        let mut builder = MessageBuilder::default();
        while let Some(chunk) = stream.next().await {
            for ev in parser.push(&chunk?) {
                builder.event(&ev.data)?;
            }
        }
        builder.finish()
    }
    /// Always streams from the server; a caller that asked `stream: false` gets the
    /// translated message as one JSON body.
    async fn messages_raw(
        &self,
        body: Value,
        _headers: &[(String, String)],
    ) -> Result<RawResponse, BackendError> {
        let wants_stream = body.get("stream").and_then(Value::as_bool) == Some(true);
        if !wants_stream {
            return Ok(RawResponse::json(&self.messages(body).await?));
        }
        Ok(RawResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: self.stream(body).await?,
        })
    }
    /// `qe`: `/api/ps`'s `context_length`, at the top of the entry or under `details`.
    /// `openai`: vLLM's `max_model_len` in the model's `/v1/models` entry, when present.
    async fn served_context(&self) -> Result<Option<u32>, BackendError> {
        let (v, pointer, path) = match self.flavor {
            Flavor::Qe => (
                read_json(self.get("/api/ps").await?, self.context).await?,
                "/models",
                ["context_length", "details/context_length"],
            ),
            Flavor::Openai => (
                self.models_json().await?,
                "/data",
                ["max_model_len", "max_model_len"],
            ),
        };
        let model = self.model.as_deref();
        let entry = v.pointer(pointer).and_then(Value::as_array).and_then(|a| {
            a.iter()
                .find(|m| {
                    model.is_none_or(|want| {
                        ["id", "name", "model"]
                            .iter()
                            .any(|k| m.get(*k).and_then(Value::as_str) == Some(want))
                    })
                })
                .or_else(|| (self.flavor == Flavor::Qe).then(|| a.first()).flatten())
        });
        Ok(entry
            .and_then(|m| {
                path.iter()
                    .find_map(|p| m.pointer(&format!("/{p}")).and_then(Value::as_u64))
            })
            .and_then(|c| u32::try_from(c).ok()))
    }
    async fn load(&self, _keep_alive: Option<Duration>) -> Result<(), BackendError> {
        Ok(())
    }
    async fn unload(&self) -> Result<(), BackendError> {
        Ok(())
    }
}

/// An Anthropic Messages request as an OpenAI chat-completion request for `model`,
/// streamed with usage. Images and documents are refused.
pub(crate) fn to_openai(body: &Value, model: &str) -> Result<Value, BackendError> {
    let mut messages = Vec::new();
    match body.get("system") {
        Some(Value::String(s)) if !s.is_empty() => {
            messages.push(json!({"role": "system", "content": s}));
        }
        Some(Value::Array(blocks)) => {
            let text = join_text(blocks)?;
            if !text.is_empty() {
                messages.push(json!({"role": "system", "content": text}));
            }
        }
        _ => {}
    }
    for m in body
        .get("messages")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
    {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let blocks = match m.get("content") {
            Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        if role == "assistant" {
            messages.push(assistant_message(&blocks)?);
        } else {
            user_messages(&blocks, &mut messages)?;
        }
    }
    let mut out = Map::new();
    out.insert("model".into(), json!(model));
    out.insert("messages".into(), Value::Array(messages));
    out.insert("stream".into(), json!(true));
    out.insert("stream_options".into(), json!({"include_usage": true}));
    for (from, to) in [
        ("max_tokens", "max_tokens"),
        ("temperature", "temperature"),
        ("top_p", "top_p"),
        ("top_k", "top_k"),
        ("stop_sequences", "stop"),
    ] {
        if let Some(v) = body.get(from).filter(|v| !v.is_null()) {
            out.insert(to.into(), v.clone());
        }
    }
    if let Some(tools) = body.get("tools").and_then(Value::as_array)
        && !tools.is_empty()
    {
        let tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                let mut f = Map::new();
                f.insert("name".into(), t.get("name").cloned().unwrap_or(json!("")));
                if let Some(d) = t.get("description") {
                    f.insert("description".into(), d.clone());
                }
                f.insert(
                    "parameters".into(),
                    t.get("input_schema")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"})),
                );
                json!({"type": "function", "function": f})
            })
            .collect();
        out.insert("tools".into(), Value::Array(tools));
    }
    if let Some(choice) = body.get("tool_choice") {
        let mapped = match choice.get("type").and_then(Value::as_str) {
            Some("auto") => Some(json!("auto")),
            Some("any") => Some(json!("required")),
            Some("none") => Some(json!("none")),
            Some("tool") => choice
                .get("name")
                .map(|n| json!({"type": "function", "function": {"name": n}})),
            _ => None,
        };
        if let Some(c) = mapped {
            out.insert("tool_choice".into(), c);
        }
    }
    Ok(Value::Object(out))
}

/// The text of `blocks` joined with blank lines; images and documents are refused, other
/// non-text blocks skipped.
fn join_text(blocks: &[Value]) -> Result<String, BackendError> {
    let mut parts = Vec::new();
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    parts.push(t);
                }
            }
            Some("image" | "document") => return Err(no_images()),
            _ => {}
        }
    }
    Ok(parts.join("\n\n"))
}

fn no_images() -> BackendError {
    BackendError::Invalid("this backend does not accept images or documents".to_owned())
}

/// One assistant message: text joined, `tool_use` blocks as `tool_calls`, thinking dropped.
fn assistant_message(blocks: &[Value]) -> Result<Value, BackendError> {
    let mut text = Vec::new();
    let mut calls = Vec::new();
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    text.push(t);
                }
            }
            Some("tool_use") => calls.push(json!({
                "id": b.get("id").cloned().unwrap_or(json!("")),
                "type": "function",
                "function": {
                    "name": b.get("name").cloned().unwrap_or(json!("")),
                    "arguments": b.get("input").cloned().unwrap_or_else(|| json!({})).to_string(),
                },
            })),
            Some("image" | "document") => return Err(no_images()),
            _ => {}
        }
    }
    let mut m = Map::new();
    m.insert("role".into(), json!("assistant"));
    m.insert(
        "content".into(),
        if text.is_empty() && !calls.is_empty() {
            Value::Null
        } else {
            json!(text.join("\n\n"))
        },
    );
    if !calls.is_empty() {
        m.insert("tool_calls".into(), Value::Array(calls));
    }
    Ok(Value::Object(m))
}

/// A user turn: each `tool_result` as a `tool` message, in order, then the turn's text as
/// one user message.
fn user_messages(blocks: &[Value], out: &mut Vec<Value>) -> Result<(), BackendError> {
    let mut text = Vec::new();
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("tool_result") => {
                let content = match b.get("content") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(a)) => join_text(a)?,
                    _ => String::new(),
                };
                let content = if b.get("is_error").and_then(Value::as_bool) == Some(true) {
                    format!("Error: {content}")
                } else {
                    content
                };
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": b.get("tool_use_id").cloned().unwrap_or(json!("")),
                    "content": content,
                }));
            }
            Some("text") => {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    text.push(t.to_owned());
                }
            }
            Some("image" | "document") => return Err(no_images()),
            _ => {}
        }
    }
    if !text.is_empty() {
        out.push(json!({"role": "user", "content": text.join("\n\n")}));
    }
    Ok(())
}

/// A whole (non-streamed) completion in the shape of one stream chunk.
fn completion_as_chunk(v: &Value) -> Value {
    let choice = v.pointer("/choices/0").cloned().unwrap_or(Value::Null);
    let mut delta = choice.get("message").cloned().unwrap_or_else(|| json!({}));
    if let Some(calls) = delta.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (i, c) in calls.iter_mut().enumerate() {
            if let Some(obj) = c.as_object_mut() {
                obj.entry("index").or_insert(json!(i));
            }
        }
    }
    json!({
        "id": v.get("id").cloned().unwrap_or(Value::Null),
        "choices": [{"index": 0, "delta": delta, "finish_reason": choice.get("finish_reason").cloned().unwrap_or(Value::Null)}],
        "usage": v.get("usage").cloned().unwrap_or(Value::Null),
    })
}

fn frame(event: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    Thinking(usize),
    Text(usize),
    Tool(usize),
}

/// A tool call whose arguments are still arriving.
struct PendingTool {
    id: String,
    name: String,
    args: String,
}

/// Turns OpenAI chat-completion chunks into the Anthropic event sequence: `message_start`,
/// one content block per run of reasoning, text or tool call, `message_delta` with the stop
/// reason and usage, `message_stop`.
///
/// Tool calls are buffered per OpenAI index and sent as whole blocks, in index order, when
/// other content arrives or the stream ends: servers may interleave the arguments of
/// parallel calls, and Anthropic blocks cannot overlap.
pub(crate) struct Translator {
    model: String,
    id: Option<String>,
    started: bool,
    finished: bool,
    open: Option<Open>,
    next_index: usize,
    /// Tool calls not sent yet, by OpenAI index.
    pending: BTreeMap<u64, PendingTool>,
    /// OpenAI indices already sent as blocks.
    flushed: BTreeSet<u64>,
    /// The stop sequences the request asked for.
    stops: Vec<String>,
    /// The end of the text so far, long enough to hold any stop sequence.
    tail: String,
    /// The matched stop sequence, when the server names it (vLLM's `stop_reason`).
    stop_named: Option<String>,
    /// Content chunks seen, the output count when the server sends no usage.
    chunks: u64,
    usage: Option<(u64, u64)>,
    finish_reason: Option<String>,
}

impl Translator {
    pub(crate) fn new(model: String, stops: Vec<String>) -> Self {
        Self {
            model,
            id: None,
            started: false,
            finished: false,
            open: None,
            next_index: 0,
            pending: BTreeMap::new(),
            flushed: BTreeSet::new(),
            stops,
            tail: String::new(),
            stop_named: None,
            chunks: 0,
            usage: None,
            finish_reason: None,
        }
    }

    /// Sends the buffered tool calls as whole blocks, in index order.
    fn flush_tools(&mut self, out: &mut Vec<Bytes>) {
        if self.pending.is_empty() {
            return;
        }
        self.close(out);
        for (index, t) in std::mem::take(&mut self.pending) {
            let b = self.open_block(
                out,
                "tool_use",
                json!({"type": "tool_use", "id": t.id, "name": t.name, "input": {}}),
            );
            if !t.args.is_empty() {
                Self::delta(
                    out,
                    b,
                    json!({"type": "input_json_delta", "partial_json": t.args}),
                );
            }
            self.close(out);
            self.flushed.insert(index);
        }
    }

    /// Keeps the end of the text, enough to match the longest stop sequence.
    fn remember_text(&mut self, t: &str) {
        let keep = self.stops.iter().map(String::len).max().unwrap_or(0);
        if keep == 0 {
            return;
        }
        self.tail.push_str(t);
        if self.tail.len() > keep.saturating_mul(2).max(64) {
            let mut cut = self.tail.len() - keep;
            while !self.tail.is_char_boundary(cut) {
                cut -= 1;
            }
            self.tail.drain(..cut);
        }
    }

    /// The requested stop sequence that ended the answer, if one did.
    fn matched_stop(&self) -> Option<String> {
        if let Some(named) = &self.stop_named {
            return self.stops.iter().find(|s| *s == named).cloned();
        }
        self.stops
            .iter()
            .filter(|s| !s.is_empty())
            .find(|s| self.tail.ends_with(s.as_str()))
            .cloned()
    }

    /// Frames for one SSE `data:` payload: a chunk, or `[DONE]`.
    pub(crate) fn event(&mut self, data: &str) -> Result<Vec<Bytes>, BackendError> {
        let data = data.trim();
        if data == "[DONE]" {
            return self.finish();
        }
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| BackendError::Invalid(format!("a stream chunk is not JSON: {e}")))?;
        self.chunk(&v)
    }

    pub(crate) fn finished(&self) -> bool {
        self.finished
    }

    fn start(&mut self, out: &mut Vec<Bytes>) {
        if self.started {
            return;
        }
        self.started = true;
        let id = format!("msg_{}", self.id.as_deref().unwrap_or("turbid"));
        out.push(frame(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": id, "type": "message", "role": "assistant", "model": self.model,
                    "content": [], "stop_reason": null, "stop_sequence": null,
                    "usage": {"input_tokens": 0, "output_tokens": 0},
                }
            }),
        ));
    }

    fn close(&mut self, out: &mut Vec<Bytes>) {
        if let Some(Open::Thinking(i) | Open::Text(i) | Open::Tool(i)) = self.open.take() {
            out.push(frame(
                "content_block_stop",
                &json!({"type": "content_block_stop", "index": i}),
            ));
        }
    }

    /// Opens a block of `kind` unless one is open already; returns its index.
    fn open_block(&mut self, out: &mut Vec<Bytes>, kind: &str, block: Value) -> usize {
        let i = self.next_index;
        self.next_index += 1;
        out.push(frame(
            "content_block_start",
            &json!({"type": "content_block_start", "index": i, "content_block": block}),
        ));
        self.open = Some(match kind {
            "thinking" => Open::Thinking(i),
            "text" => Open::Text(i),
            _ => Open::Tool(i),
        });
        i
    }

    fn delta(out: &mut Vec<Bytes>, index: usize, delta: Value) {
        out.push(frame(
            "content_block_delta",
            &json!({"type": "content_block_delta", "index": index, "delta": delta}),
        ));
    }

    /// Frames for one parsed chunk.
    pub(crate) fn chunk(&mut self, v: &Value) -> Result<Vec<Bytes>, BackendError> {
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let status = err
                .get("code")
                .and_then(Value::as_u64)
                .and_then(|c| u16::try_from(c).ok())
                .filter(|c| (400..600).contains(c))
                .unwrap_or(502);
            let body = err
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| err.to_string(), str::to_owned);
            return Err(BackendError::Status { status, body });
        }
        if self.id.is_none() {
            self.id = v.get("id").and_then(Value::as_str).map(str::to_owned);
        }
        if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            self.usage = Some((n("prompt_tokens"), n("completion_tokens")));
        }
        let mut out = Vec::new();
        self.start(&mut out);
        let Some(choice) = v.pointer("/choices/0") else {
            return Ok(out);
        };
        let delta = choice.get("delta").cloned().unwrap_or(Value::Null);
        let reasoning = ["reasoning_content", "reasoning"]
            .iter()
            .find_map(|k| delta.get(*k).and_then(Value::as_str))
            .filter(|s| !s.is_empty());
        if let Some(r) = reasoning {
            self.flush_tools(&mut out);
            let i = match self.open {
                Some(Open::Thinking(i)) => i,
                _ => {
                    self.close(&mut out);
                    self.open_block(
                        &mut out,
                        "thinking",
                        json!({"type": "thinking", "thinking": ""}),
                    )
                }
            };
            Self::delta(
                &mut out,
                i,
                json!({"type": "thinking_delta", "thinking": r}),
            );
            self.chunks += 1;
        }
        if let Some(t) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.flush_tools(&mut out);
            self.remember_text(t);
            let i = match self.open {
                Some(Open::Text(i)) => i,
                _ => {
                    self.close(&mut out);
                    self.open_block(&mut out, "text", json!({"type": "text", "text": ""}))
                }
            };
            Self::delta(&mut out, i, json!({"type": "text_delta", "text": t}));
            self.chunks += 1;
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (pos, call) in calls.iter().enumerate() {
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(pos as u64);
                if self.flushed.contains(&index) {
                    return Err(BackendError::Invalid(format!(
                        "tool call {index}'s arguments arrived after another block started"
                    )));
                }
                let made_up = format!("toolu_{}_{index}", self.id.as_deref().unwrap_or("turbid"));
                let t = self.pending.entry(index).or_insert_with(|| PendingTool {
                    id: made_up,
                    name: String::new(),
                    args: String::new(),
                });
                if let Some(id) = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    id.clone_into(&mut t.id);
                }
                if let Some(name) = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    name.clone_into(&mut t.name);
                }
                if let Some(args) = call
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    t.args.push_str(args);
                    self.chunks += 1;
                }
            }
        }
        if let Some(f) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(f.to_owned());
        }
        if let Some(named) = choice.get("stop_reason").and_then(Value::as_str) {
            self.stop_named = Some(named.to_owned());
        }
        Ok(out)
    }

    /// The closing frames; an error when the server never said why it stopped.
    pub(crate) fn finish(&mut self) -> Result<Vec<Bytes>, BackendError> {
        if self.finished {
            return Ok(Vec::new());
        }
        let Some(reason) = self.finish_reason.as_deref() else {
            return Err(BackendError::Unreachable(
                "the stream ended before the server said why it stopped".to_owned(),
            ));
        };
        let stop_sequence = if reason == "stop" {
            self.matched_stop()
        } else {
            None
        };
        let stop_reason = match reason {
            "stop" if stop_sequence.is_some() => "stop_sequence",
            "stop" => "end_turn",
            "length" => "max_tokens",
            "tool_calls" | "function_call" => "tool_use",
            "content_filter" => "refusal",
            other => {
                tracing::warn!(
                    finish_reason = other,
                    "unknown finish_reason; ending the turn"
                );
                "end_turn"
            }
        };
        self.finished = true;
        let mut out = Vec::new();
        self.start(&mut out);
        self.flush_tools(&mut out);
        self.close(&mut out);
        let (input, output) = self.usage.unwrap_or((0, self.chunks));
        out.push(frame(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_reason, "stop_sequence": stop_sequence},
                "usage": {"input_tokens": input, "output_tokens": output},
            }),
        ));
        out.push(frame("message_stop", &json!({"type": "message_stop"})));
        Ok(out)
    }
}

/// `body` (OpenAI SSE) as an Anthropic SSE stream.
fn translate(body: ByteStream, translator: Translator) -> ByteStream {
    struct State {
        body: ByteStream,
        parser: SseParser,
        tr: Translator,
        done: bool,
    }
    let state = State {
        body,
        parser: SseParser::new(),
        tr: translator,
        done: false,
    };
    Box::pin(futures::stream::unfold(state, |mut st| async move {
        loop {
            if st.done {
                return None;
            }
            match st.body.next().await {
                Some(Ok(chunk)) => {
                    let mut out = Vec::new();
                    for ev in st.parser.push(&chunk) {
                        match st.tr.event(&ev.data) {
                            Ok(frames) => out.extend(frames),
                            Err(e) => {
                                st.done = true;
                                return Some((Err(e), st));
                            }
                        }
                    }
                    st.done = st.tr.finished();
                    if !out.is_empty() {
                        return Some((Ok(Bytes::from(out.concat())), st));
                    }
                }
                Some(Err(e)) => {
                    st.done = true;
                    return Some((Err(e), st));
                }
                None => {
                    st.done = true;
                    return match st.tr.finish() {
                        Ok(frames) if frames.is_empty() => None,
                        Ok(frames) => Some((Ok(Bytes::from(frames.concat())), st)),
                        Err(e) => Some((Err(e), st)),
                    };
                }
            }
        }
    }))
}

/// Rebuilds one Anthropic message from the translated events.
#[derive(Default)]
struct MessageBuilder {
    message: Option<Value>,
    blocks: Vec<Value>,
    /// Partial JSON of each tool block, by block index.
    json: BTreeMap<usize, String>,
    stopped: bool,
}

impl MessageBuilder {
    fn event(&mut self, data: &str) -> Result<(), BackendError> {
        let v: Value = serde_json::from_str(data)
            .map_err(|e| BackendError::Invalid(format!("an event is not JSON: {e}")))?;
        match v.get("type").and_then(Value::as_str) {
            Some("message_start") => self.message = v.get("message").cloned(),
            Some("content_block_start") => {
                self.blocks
                    .push(v.get("content_block").cloned().unwrap_or(Value::Null));
            }
            Some("content_block_delta") => {
                let i = v
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|i| usize::try_from(i).ok())
                    .unwrap_or(0);
                let d = v.get("delta").cloned().unwrap_or(Value::Null);
                let Some(block) = self.blocks.get_mut(i) else {
                    return Err(BackendError::Invalid("a delta for no block".to_owned()));
                };
                match d.get("type").and_then(Value::as_str) {
                    Some("text_delta") => append(block, "text", &d),
                    Some("thinking_delta") => append(block, "thinking", &d),
                    Some("input_json_delta") => {
                        let part = d.get("partial_json").and_then(Value::as_str).unwrap_or("");
                        self.json.entry(i).or_default().push_str(part);
                    }
                    _ => {}
                }
            }
            Some("message_delta") => {
                if let Some(m) = self.message.as_mut().and_then(Value::as_object_mut) {
                    if let Some(d) = v.get("delta").and_then(Value::as_object) {
                        for (k, val) in d {
                            m.insert(k.clone(), val.clone());
                        }
                    }
                    if let Some(u) = v.get("usage") {
                        m.insert("usage".into(), u.clone());
                    }
                }
            }
            Some("message_stop") => self.stopped = true,
            _ => {}
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Value, BackendError> {
        let mut message = self
            .message
            .take()
            .filter(|_| self.stopped)
            .ok_or_else(|| BackendError::Invalid("the answer ended early".to_owned()))?;
        for (i, raw) in &self.json {
            let input: Value = if raw.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(raw).map_err(|e| {
                    BackendError::Invalid(format!("a tool call's arguments are not JSON: {e}"))
                })?
            };
            if let Some(b) = self.blocks.get_mut(*i).and_then(Value::as_object_mut) {
                b.insert("input".into(), input);
            }
        }
        if let Some(m) = message.as_object_mut() {
            m.insert("content".into(), Value::Array(self.blocks));
        }
        Ok(message)
    }
}

fn append(block: &mut Value, key: &str, delta: &Value) {
    let add = delta.get(key).and_then(Value::as_str).unwrap_or("");
    if let Some(obj) = block.as_object_mut() {
        let cur = obj
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        obj.insert(key.into(), Value::String(cur + add));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn req(extra: Value) -> Value {
        let mut base = json!({"messages": [{"role": "user", "content": "hi"}]});
        if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                b.insert(k.clone(), v.clone());
            }
        }
        base
    }

    #[test]
    fn system_string_and_blocks_lead_the_messages() {
        let o = to_openai(&req(json!({"system": "be brief"})), "m").unwrap();
        assert_eq!(
            o["messages"][0],
            json!({"role": "system", "content": "be brief"})
        );
        let o = to_openai(
            &req(json!({"system": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]})),
            "m",
        )
        .unwrap();
        assert_eq!(o["messages"][0]["content"], "a\n\nb");
        assert_eq!(o["messages"][1], json!({"role": "user", "content": "hi"}));
        assert_eq!(o["model"], "m");
        assert_eq!(o["stream"], true);
        assert_eq!(o["stream_options"], json!({"include_usage": true}));
    }

    #[test]
    fn tool_use_and_tool_results_translate_in_order() {
        let body = json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "list"}]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "s"},
                {"type": "tool_use", "id": "toolu_1", "name": "ls", "input": {"path": "."}},
                {"type": "tool_use", "id": "toolu_2", "name": "cat", "input": {}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.rs"},
                {"type": "tool_result", "tool_use_id": "toolu_2", "is_error": true,
                 "content": [{"type": "text", "text": "no file"}]},
                {"type": "text", "text": "go on"}
            ]}
        ]});
        let o = to_openai(&body, "m").unwrap();
        let m = o["messages"].as_array().unwrap();
        assert_eq!(m[1]["role"], "assistant");
        assert_eq!(m[1]["content"], Value::Null);
        assert_eq!(m[1]["tool_calls"][0]["id"], "toolu_1");
        assert_eq!(m[1]["tool_calls"][0]["function"]["name"], "ls");
        assert_eq!(
            m[1]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\".\"}"
        );
        assert_eq!(
            m[2],
            json!({"role": "tool", "tool_call_id": "toolu_1", "content": "a.rs"})
        );
        assert_eq!(m[3]["content"], "Error: no file");
        assert_eq!(m[4], json!({"role": "user", "content": "go on"}));
    }

    #[test]
    fn images_are_refused() {
        let body = json!({"messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": ""}}
        ]}]});
        let e = to_openai(&body, "m").unwrap_err().to_string();
        assert!(e.contains("does not accept images"), "{e}");
    }

    #[test]
    fn tools_choice_and_sampling_translate() {
        let o = to_openai(
            &req(json!({
                "tools": [{"name": "ls", "description": "list", "input_schema": {"type": "object", "properties": {}}}],
                "max_tokens": 100, "temperature": 0.2, "top_p": 0.9, "top_k": 20,
                "stop_sequences": ["END"],
            })),
            "m",
        )
        .unwrap();
        assert_eq!(
            o["tools"][0],
            json!({"type": "function", "function": {"name": "ls", "description": "list", "parameters": {"type": "object", "properties": {}}}})
        );
        assert_eq!(o["max_tokens"], 100);
        assert_eq!(o["temperature"], 0.2);
        assert_eq!(o["top_p"], 0.9);
        assert_eq!(o["top_k"], 20);
        assert_eq!(o["stop"], json!(["END"]));
        for (choice, want) in [
            (json!({"type": "auto"}), json!("auto")),
            (json!({"type": "any"}), json!("required")),
            (json!({"type": "none"}), json!("none")),
            (
                json!({"type": "tool", "name": "ls"}),
                json!({"type": "function", "function": {"name": "ls"}}),
            ),
        ] {
            let o = to_openai(&req(json!({"tool_choice": choice})), "m").unwrap();
            assert_eq!(o["tool_choice"], want);
        }
    }

    /// The events `frames` hold, as (event name, data JSON).
    fn events(frames: &[Bytes]) -> Vec<(String, Value)> {
        let mut p = SseParser::new();
        frames
            .iter()
            .flat_map(|f| p.push(f))
            .map(|e| (e.event, serde_json::from_str(&e.data).unwrap()))
            .collect()
    }

    fn run(chunks: &[Value]) -> Result<Vec<(String, Value)>, BackendError> {
        let mut tr = Translator::new("m".into(), Vec::new());
        let mut frames = Vec::new();
        for c in chunks {
            frames.extend(tr.event(&c.to_string())?);
        }
        frames.extend(tr.event("[DONE]")?);
        Ok(events(&frames))
    }

    fn names(ev: &[(String, Value)]) -> Vec<&str> {
        ev.iter().map(|(n, _)| n.as_str()).collect()
    }

    fn chunk(delta: Value, finish: Option<&str>) -> Value {
        json!({"id": "c1", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    }

    #[test]
    fn text_becomes_one_text_block() {
        let ev = run(&[
            chunk(json!({"role": "assistant", "content": "Hel"}), None),
            chunk(json!({"content": "lo"}), None),
            chunk(json!({}), Some("stop")),
            json!({"id": "c1", "choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 2}}),
        ])
        .unwrap();
        assert_eq!(
            names(&ev),
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert_eq!(ev[0].1["message"]["id"], "msg_c1");
        assert_eq!(ev[0].1["message"]["model"], "m");
        assert_eq!(
            ev[1].1["content_block"],
            json!({"type": "text", "text": ""})
        );
        assert_eq!(
            ev[3].1["delta"],
            json!({"type": "text_delta", "text": "lo"})
        );
        assert_eq!(ev[5].1["delta"]["stop_reason"], "end_turn");
        assert_eq!(
            ev[5].1["usage"],
            json!({"input_tokens": 7, "output_tokens": 2})
        );
    }

    #[test]
    fn reasoning_then_text_are_two_blocks() {
        let ev = run(&[
            chunk(json!({"reasoning_content": "think"}), None),
            chunk(json!({"content": "answer"}), Some("stop")),
        ])
        .unwrap();
        assert_eq!(ev[1].1["content_block"]["type"], "thinking");
        assert_eq!(
            ev[2].1["delta"],
            json!({"type": "thinking_delta", "thinking": "think"})
        );
        assert_eq!(ev[3].1, json!({"type": "content_block_stop", "index": 0}));
        assert_eq!(ev[4].1["index"], 1);
        assert_eq!(ev[4].1["content_block"]["type"], "text");
    }

    #[test]
    fn split_and_parallel_tool_calls() {
        let ev = run(&[
            chunk(json!({"tool_calls": [{"index": 0, "id": "call_a", "type": "function",
                "function": {"name": "ls", "arguments": "{\"pa"}}]}), None),
            chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "th\":"}}]}), None),
            chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "\".\"}"}}]}), None),
            chunk(json!({"tool_calls": [{"index": 1, "function": {"name": "cat", "arguments": "{}"}}]}), None),
            chunk(json!({}), Some("tool_calls")),
        ])
        .unwrap();
        let starts: Vec<&Value> = ev
            .iter()
            .filter(|(n, _)| n == "content_block_start")
            .map(|(_, v)| &v["content_block"])
            .collect();
        assert_eq!(
            starts[0],
            &json!({"type": "tool_use", "id": "call_a", "name": "ls", "input": {}})
        );
        assert_eq!(starts[1]["id"], "toolu_c1_1", "a missing id is made up");
        assert_eq!(starts[1]["name"], "cat");
        let args: String = ev
            .iter()
            .filter(|(_, v)| v["index"] == 0 && v["delta"]["type"] == "input_json_delta")
            .map(|(_, v)| v["delta"]["partial_json"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(args, "{\"path\":\".\"}");
        let last = &ev[ev.len() - 2].1;
        assert_eq!(last["delta"]["stop_reason"], "tool_use");
    }

    #[test]
    fn interleaved_tool_arguments_are_buffered_per_call() {
        let ev = run(&[
            chunk(json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "x", "arguments": "{\"p\":"}}]}), None),
            chunk(json!({"tool_calls": [{"index": 1, "id": "b", "function": {"name": "y", "arguments": "{}"}}]}), None),
            chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]}), None),
            chunk(json!({}), Some("tool_calls")),
        ])
        .unwrap();
        let starts: Vec<(u64, &Value)> = ev
            .iter()
            .filter(|(n, _)| n == "content_block_start")
            .map(|(_, v)| (v["index"].as_u64().unwrap(), &v["content_block"]))
            .collect();
        assert_eq!(starts.len(), 2);
        assert_eq!((starts[0].0, &starts[0].1["id"]), (0, &json!("a")));
        assert_eq!((starts[1].0, &starts[1].1["id"]), (1, &json!("b")));
        let args = |i: u64| -> String {
            ev.iter()
                .filter(|(_, v)| v["index"] == i && v["delta"]["type"] == "input_json_delta")
                .map(|(_, v)| v["delta"]["partial_json"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(args(0), "{\"p\":1}");
        assert_eq!(args(1), "{}");
        // Blocks never overlap: each start is followed by its own stop before the next start.
        let order: Vec<&str> = names(&ev)
            .into_iter()
            .filter(|n| n.starts_with("content_block_s"))
            .collect();
        assert_eq!(
            order,
            [
                "content_block_start",
                "content_block_stop",
                "content_block_start",
                "content_block_stop"
            ]
        );
    }

    #[test]
    fn tool_calls_flush_before_later_text() {
        let ev = run(&[
            chunk(json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "x", "arguments": "{}"}}]}), None),
            chunk(json!({"content": "done"}), None),
            chunk(json!({}), Some("stop")),
        ])
        .unwrap();
        let kinds: Vec<&Value> = ev
            .iter()
            .filter(|(n, _)| n == "content_block_start")
            .map(|(_, v)| &v["content_block"]["type"])
            .collect();
        assert_eq!(kinds, [&json!("tool_use"), &json!("text")]);
    }

    #[test]
    fn arguments_for_a_flushed_call_are_an_error() {
        let e = run(&[
            chunk(json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "x", "arguments": "{"}}]}), None),
            chunk(json!({"content": "hm"}), None),
            chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "}"}}]}), None),
        ])
        .unwrap_err();
        assert!(e.to_string().contains("after another block"), "{e}");
    }

    fn run_with_stops(chunks: &[Value], stops: &[&str]) -> Vec<(String, Value)> {
        let mut tr = Translator::new("m".into(), stops.iter().map(|s| (*s).to_owned()).collect());
        let mut frames = Vec::new();
        for c in chunks {
            frames.extend(tr.event(&c.to_string()).unwrap());
        }
        frames.extend(tr.event("[DONE]").unwrap());
        events(&frames)
    }

    #[test]
    fn a_requested_stop_sequence_is_reported() {
        // vLLM names the matched sequence in `stop_reason`.
        let vllm = json!({"id": "c1", "choices": [{"index": 0, "delta": {"content": "a"},
            "finish_reason": "stop", "stop_reason": "END"}]});
        let ev = run_with_stops(&[vllm], &["END", "STOP"]);
        let d = &ev[ev.len() - 2].1["delta"];
        assert_eq!(d["stop_reason"], "stop_sequence");
        assert_eq!(d["stop_sequence"], "END");
        // A server that keeps the sequence in the text: matched on the text's tail.
        let ev = run_with_stops(
            &[
                chunk(json!({"content": "abc ST"}), None),
                chunk(json!({"content": "OP"}), Some("stop")),
            ],
            &["END", "STOP"],
        );
        let d = &ev[ev.len() - 2].1["delta"];
        assert_eq!(d["stop_reason"], "stop_sequence");
        assert_eq!(d["stop_sequence"], "STOP");
        // A natural stop stays end_turn, and so does a `stop_reason` nobody asked for.
        let other = json!({"id": "c1", "choices": [{"index": 0, "delta": {"content": "a"},
            "finish_reason": "stop", "stop_reason": 151645}]});
        let ev = run_with_stops(&[other], &["END"]);
        let d = &ev[ev.len() - 2].1["delta"];
        assert_eq!(d["stop_reason"], "end_turn");
        assert_eq!(d["stop_sequence"], Value::Null);
    }

    #[test]
    fn finish_reasons_map_to_stop_reasons() {
        for (f, want) in [
            ("stop", "end_turn"),
            ("length", "max_tokens"),
            ("tool_calls", "tool_use"),
            ("content_filter", "refusal"),
            ("weird", "end_turn"),
        ] {
            let ev = run(&[chunk(json!({"content": "x"}), Some(f))]).unwrap();
            assert_eq!(ev[ev.len() - 2].1["delta"]["stop_reason"], want, "{f}");
        }
    }

    #[test]
    fn without_usage_output_counts_content_chunks() {
        let ev = run(&[
            chunk(json!({"content": "a"}), None),
            chunk(json!({"content": "b"}), None),
            chunk(json!({"content": "c"}), Some("stop")),
        ])
        .unwrap();
        assert_eq!(
            ev[ev.len() - 2].1["usage"],
            json!({"input_tokens": 0, "output_tokens": 3})
        );
    }

    #[test]
    fn an_error_chunk_is_a_status_error() {
        let e = run(&[json!({"error": {"message": "boom", "code": 500}})]).unwrap_err();
        assert!(
            matches!(e, BackendError::Status { status: 500, ref body } if body == "boom"),
            "{e}"
        );
    }

    #[test]
    fn a_stream_without_a_finish_reason_is_an_error() {
        let mut tr = Translator::new("m".into(), Vec::new());
        tr.event(&chunk(json!({"content": "x"}), None).to_string())
            .unwrap();
        assert!(matches!(tr.finish(), Err(BackendError::Unreachable(_))));
    }

    fn backend(flavor: Flavor, url: &str, model: Option<&str>) -> OpenAiBackend {
        OpenAiBackend::new(
            "b",
            flavor,
            url,
            model.map(str::to_owned),
            Some(8192),
            1,
            None,
        )
        .unwrap()
    }

    fn sse(chunks: &[Value]) -> String {
        let mut s: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
        s.push_str("data: [DONE]\n\n");
        s
    }

    async fn chat_server(body: String) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn messages_raw_streams_anthropic_events() {
        let server = chat_server(sse(&[chunk(json!({"content": "hi"}), Some("stop"))])).await;
        let b = backend(Flavor::Openai, &server.uri(), Some("llama"));
        let raw = b
            .messages_raw(req(json!({"stream": true, "model": "claude-haiku"})), &[])
            .await
            .unwrap();
        assert_eq!(raw.header("content-type"), Some("text/event-stream"));
        let body = raw.collect().await.unwrap();
        let ev = events(&[body]);
        assert_eq!(names(&ev).first(), Some(&"message_start"));
        assert_eq!(names(&ev).last(), Some(&"message_stop"));
        let sent = &server.received_requests().await.unwrap()[0];
        let sent: Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(sent["model"], "llama", "the backend's model, not Claude's");
        assert_eq!(sent["max_tokens"], 4096);
    }

    #[tokio::test]
    async fn messages_rebuilds_a_tool_call() {
        let server = chat_server(sse(&[
            chunk(json!({"content": "let me look"}), None),
            chunk(json!({"tool_calls": [{"index": 0, "id": "call_x", "function": {"name": "ls", "arguments": "{\"path\":\".\"}"}}]}), Some("tool_calls")),
        ]))
        .await;
        let b = backend(Flavor::Qe, &server.uri(), None);
        let m = b.messages(req(json!({}))).await.unwrap();
        assert_eq!(m["stop_reason"], "tool_use");
        assert_eq!(m["model"], "qe");
        assert_eq!(
            m["content"][0],
            json!({"type": "text", "text": "let me look"})
        );
        assert_eq!(
            m["content"][1],
            json!({"type": "tool_use", "id": "call_x", "name": "ls", "input": {"path": "."}})
        );
    }

    #[tokio::test]
    async fn the_model_is_discovered_when_unset() {
        let server = chat_server(sse(&[chunk(json!({"content": "x"}), Some("stop"))])).await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "nim-8b"}]})),
            )
            .mount(&server)
            .await;
        let b = backend(Flavor::Openai, &server.uri(), None);
        b.messages(req(json!({}))).await.unwrap();
        let posts: Vec<Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(posts[0]["model"], "nim-8b");
    }

    #[tokio::test]
    async fn a_json_answer_is_translated_too() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "c9",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": null,
                    "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "ls", "arguments": "{}"}}]},
                    "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 4}
            })))
            .mount(&server)
            .await;
        let m = backend(Flavor::Openai, &server.uri(), Some("x"))
            .messages(req(json!({})))
            .await
            .unwrap();
        assert_eq!(m["content"][0]["name"], "ls");
        assert_eq!(m["usage"], json!({"input_tokens": 3, "output_tokens": 4}));
    }

    #[tokio::test]
    async fn errors_and_context_overflow() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"message": "This model's maximum context length is 8192 tokens. However, you requested 9000 tokens."}
            })))
            .mount(&server)
            .await;
        let e = backend(Flavor::Openai, &server.uri(), Some("x"))
            .messages(req(json!({})))
            .await
            .unwrap_err();
        assert!(
            matches!(
                e,
                BackendError::ContextExceeded {
                    tokens: 9000,
                    limit: 8192
                }
            ),
            "{e}"
        );
    }

    #[tokio::test]
    async fn health_per_flavor() {
        let server = MockServer::start().await;
        Mock::given(path("/api/version"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "qe-1"})))
            .mount(&server)
            .await;
        Mock::given(path("/v1/models"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let h = backend(Flavor::Qe, &server.uri(), None)
            .health()
            .await
            .unwrap();
        assert!(h.ok);
        assert_eq!(h.version.as_deref(), Some("qe-1"));
        let h = backend(Flavor::Openai, &server.uri(), None)
            .health()
            .await
            .unwrap();
        assert!(!h.ok);
        assert!(h.detail.unwrap().contains("set api_key_env"));
    }

    #[tokio::test]
    async fn qe_served_context_from_details() {
        let server = MockServer::start().await;
        Mock::given(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
                {"name": "qe", "model": "qe", "details": {"context_length": 40960}}
            ]})))
            .mount(&server)
            .await;
        assert_eq!(
            backend(Flavor::Qe, &server.uri(), None)
                .served_context()
                .await
                .unwrap(),
            Some(40960)
        );
    }

    #[tokio::test]
    async fn the_requested_stop_sequences_reach_the_translator() {
        let server = chat_server(sse(&[json!({"id": "c1", "choices": [{"index": 0,
            "delta": {"content": "a"}, "finish_reason": "stop", "stop_reason": "END"}]})]))
        .await;
        let m = backend(Flavor::Openai, &server.uri(), Some("x"))
            .messages(req(json!({"stop_sequences": ["END"]})))
            .await
            .unwrap();
        assert_eq!(m["stop_reason"], "stop_sequence");
        assert_eq!(m["stop_sequence"], "END");
    }

    #[tokio::test]
    async fn messages_raw_without_stream_answers_one_json_message() {
        let server = chat_server(sse(&[chunk(json!({"content": "hi"}), Some("stop"))])).await;
        let raw = backend(Flavor::Openai, &server.uri(), Some("x"))
            .messages_raw(req(json!({"stream": false})), &[])
            .await
            .unwrap();
        assert_eq!(raw.header("content-type"), Some("application/json"));
        let body: Value = serde_json::from_slice(&raw.collect().await.unwrap()).unwrap();
        assert_eq!(body["type"], "message");
        assert_eq!(body["content"][0], json!({"type": "text", "text": "hi"}));
        assert_eq!(body["stop_reason"], "end_turn");
    }

    #[tokio::test]
    async fn openai_models_context_and_list() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
                {"id": "llama-70b", "max_model_len": 32768},
                {"id": "other"}
            ]})))
            .mount(&server)
            .await;
        let b = backend(Flavor::Openai, &server.uri(), Some("llama-70b"));
        assert_eq!(b.served_context().await.unwrap(), Some(32768));
        let names: Vec<String> = b
            .list_models()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, ["llama-70b", "other"]);
        let h = b.health().await.unwrap();
        assert!(h.ok, "{h:?}");
    }

    /// Every request, GETs included, carries the key; none does when the variable is unset.
    #[tokio::test]
    async fn bearer_on_every_request_and_flavor() {
        async fn server() -> MockServer {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "m1"}]})),
                )
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/api/version"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "1"})))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(sse(&[chunk(json!({"content": "x"}), Some("stop"))])),
                )
                .mount(&server)
                .await;
            server
        }
        let want = format!("Bearer {}", std::env::var("PATH").unwrap());
        for flavor in [Flavor::Openai, Flavor::Qe] {
            let server = server().await;
            let mut b = backend(flavor, &server.uri(), None);
            b.api_key_env = Some("PATH".into());
            assert!(b.health().await.unwrap().ok);
            b.messages(req(json!({}))).await.unwrap();
            let got = server.received_requests().await.unwrap();
            assert!(got.len() >= 2, "{flavor:?}: {got:?}");
            for r in &got {
                assert_eq!(
                    r.headers.get("authorization").map(|h| h.to_str().unwrap()),
                    Some(want.as_str()),
                    "{flavor:?} {} {}",
                    r.method,
                    r.url.path()
                );
            }
        }
        let server = server().await;
        let mut b = backend(Flavor::Openai, &server.uri(), None);
        b.api_key_env = Some("TURBID_TEST_SURELY_UNSET_KEY".into());
        b.health().await.unwrap();
        b.messages(req(json!({}))).await.unwrap();
        for r in server.received_requests().await.unwrap() {
            assert!(r.headers.get("authorization").is_none(), "{}", r.url.path());
        }
    }

    #[tokio::test]
    async fn bearer_is_sent_when_configured() {
        let server = chat_server(sse(&[chunk(json!({"content": "x"}), Some("stop"))])).await;
        let mut b = backend(Flavor::Openai, &server.uri(), Some("x"));
        b.api_key_env = Some("PATH".into());
        b.messages(req(json!({}))).await.unwrap();
        let r = &server.received_requests().await.unwrap()[0];
        assert_eq!(
            r.headers.get("authorization").unwrap().to_str().unwrap(),
            format!("Bearer {}", std::env::var("PATH").unwrap())
        );
    }
}
