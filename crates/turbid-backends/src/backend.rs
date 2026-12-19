//! The backend contract (ADR-002). Adapters in `ollama`, `llamacpp`, `compat` (vLLM,
//! SGLang, LM Studio), `openai` (OpenAI-compatible servers and qe) and `anthropic`.

use bytes::Bytes;
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// A response body as it arrives, chunk by chunk.
pub type ByteStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = Result<bytes::Bytes, BackendError>> + Send>>;

/// A Messages response passed through without parsing: an SSE stream or a JSON body.
pub struct RawResponse {
    pub status: u16,
    /// Response headers worth forwarding (content-type, request-id, anthropic-ratelimit-*, retry-after).
    pub headers: Vec<(String, String)>,
    pub body: ByteStream,
}

impl std::fmt::Debug for RawResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

impl RawResponse {
    /// A 200 `text/event-stream` response made of `frames`.
    pub fn sse(frames: Vec<Bytes>) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: Box::pin(futures::stream::iter(frames.into_iter().map(Ok))),
        }
    }

    /// A 200 `application/json` response holding `value`.
    pub fn json(value: &Value) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Box::pin(futures::stream::once(futures::future::ready(Ok(
                Bytes::from(value.to_string()),
            )))),
        }
    }

    /// The first header named `name`, compared case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Read the whole body. For tests and small error bodies; the proxy streams instead.
    pub async fn collect(mut self) -> Result<Bytes, BackendError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.body.next().await {
            out.extend_from_slice(&chunk?);
        }
        Ok(Bytes::from(out))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub count_tokens: bool,
    pub tool_choice: bool,
    pub cache_control: bool,
    pub thinking: bool,
    pub max_context: Option<u32>,
    pub slots: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub ok: bool,
    pub version: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub name: String,
    pub size_bytes: Option<u64>,
    pub loaded: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("backend unreachable: {0}")]
    Unreachable(String),
    /// The request exceeded the served context; message reworded for Claude Code.
    #[error("prompt is too long: {tokens} tokens > {limit} maximum")]
    ContextExceeded { tokens: u32, limit: u32 },
    #[error("backend returned {status}: {body}")]
    Status { status: u16, body: String },
    #[error("invalid response: {0}")]
    Invalid(String),
}

#[async_trait::async_trait]
pub trait Backend: Send + Sync {
    fn name(&self) -> &str;
    fn capabilities(&self) -> Capabilities;
    async fn health(&self) -> Result<Health, BackendError>;
    async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError>;
    /// Non-streaming Anthropic Messages call. `body["model"]` is filled with the configured
    /// model when absent, and unsupported fields are stripped first.
    async fn messages(&self, body: Value) -> Result<Value, BackendError>;
    /// Load the model and keep it resident for `keep_alive` (None = server default).
    async fn load(&self, keep_alive: Option<Duration>) -> Result<(), BackendError>;
    async fn unload(&self) -> Result<(), BackendError>;
    /// An Anthropic Messages call whose response is passed through as it arrives, streaming
    /// when `body["stream"]` is true. `headers` are the incoming request's headers; an
    /// adapter forwards only those it allows.
    ///
    /// The default calls [`Backend::messages`] and, when `body["stream"] == true`, turns the
    /// whole message into an SSE stream with [`crate::sse::from_message`]; otherwise it
    /// returns the message as a JSON body.
    async fn messages_raw(
        &self,
        body: Value,
        headers: &[(String, String)],
    ) -> Result<RawResponse, BackendError> {
        let _ = headers;
        let stream = body.get("stream").and_then(Value::as_bool) == Some(true);
        let msg = self.messages(body).await?;
        Ok(if stream {
            RawResponse::sse(crate::sse::from_message(&msg))
        } else {
            RawResponse::json(&msg)
        })
    }
    /// `input_tokens` for a Messages body, or `None` when the backend cannot count.
    async fn count_tokens(&self, body: Value) -> Result<Option<u32>, BackendError> {
        let _ = body;
        Ok(None)
    }
    /// The context the server serves right now, in tokens, or `None` when unknown. It can
    /// be smaller than the configured `context`: Ollama silently truncates a prompt to it.
    async fn served_context(&self) -> Result<Option<u32>, BackendError> {
        Ok(None)
    }
}

/// Remove request fields the backend does not support (`tool_choice`, `cache_control`
/// anywhere in the body, `thinking`), per `caps`, and force `"stream": false` (for
/// [`Backend::messages`], which is non-streaming).
pub fn strip_unsupported(body: &mut Value, caps: &Capabilities) {
    strip_unsupported_fields(body, caps);
    if let Some(obj) = body.as_object_mut() {
        obj.insert("stream".into(), Value::Bool(false));
    }
}

/// [`strip_unsupported`] without touching `stream`, for [`Backend::messages_raw`].
pub fn strip_unsupported_fields(body: &mut Value, caps: &Capabilities) {
    if !caps.cache_control {
        remove_key_everywhere(body, "cache_control");
    }
    if let Some(obj) = body.as_object_mut() {
        if !caps.tool_choice {
            obj.remove("tool_choice");
        }
        if !caps.thinking {
            obj.remove("thinking");
        }
    }
}

fn remove_key_everywhere(v: &mut Value, key: &str) {
    match v {
        Value::Object(map) => {
            map.remove(key);
            for child in map.values_mut() {
                remove_key_everywhere(child, key);
            }
        }
        Value::Array(items) => {
            for child in items {
                remove_key_everywhere(child, key);
            }
        }
        _ => {}
    }
}

/// Build a backend from config. Trailing slashes on `url` are trimmed. An `anthropic`
/// backend reads its API key from `ANTHROPIC_API_KEY`; see [`from_config_with_key_env`].
pub fn from_config(
    name: &str,
    cfg: &turbid_core::config::BackendConfig,
) -> anyhow::Result<std::sync::Arc<dyn Backend>> {
    from_config_with_key_env(name, cfg, crate::anthropic::DEFAULT_KEY_ENV)
}

/// [`from_config`], with an `anthropic` backend reading its API key from the environment
/// variable `api_key_env` (the config's `proxy.api_key_env`); unset or empty is an error.
pub fn from_config_with_key_env(
    name: &str,
    cfg: &turbid_core::config::BackendConfig,
    api_key_env: &str,
) -> anyhow::Result<std::sync::Arc<dyn Backend>> {
    use turbid_core::config::BackendKind;
    let url = trim_url(&cfg.url);
    Ok(match cfg.kind {
        BackendKind::Ollama => std::sync::Arc::new(
            crate::ollama::OllamaBackend::new(
                name,
                url,
                cfg.model.clone(),
                cfg.context,
                cfg.slots,
            )?
            .with_api_key_env(cfg.api_key_env.clone()),
        ),
        BackendKind::LlamaCpp => std::sync::Arc::new(
            crate::llamacpp::LlamaCppBackend::new(
                name,
                url,
                cfg.model.clone(),
                cfg.context,
                cfg.slots,
            )?
            .with_api_key_env(cfg.api_key_env.clone()),
        ),
        BackendKind::Anthropic => std::sync::Arc::new(
            crate::anthropic::AnthropicBackend::from_env(name, url, api_key_env)?,
        ),
        BackendKind::Vllm => compat(name, cfg, url, crate::compat::CompatKind::Vllm)?,
        BackendKind::Sglang => compat(name, cfg, url, crate::compat::CompatKind::Sglang)?,
        BackendKind::LmStudio => compat(name, cfg, url, crate::compat::CompatKind::LmStudio)?,
        BackendKind::Openai => openai(name, cfg, url, crate::openai::Flavor::Openai)?,
        BackendKind::Qe => openai(name, cfg, url, crate::openai::Flavor::Qe)?,
    })
}

/// A [`crate::compat::CompatBackend`] for `cfg`, sending `cfg.api_key_env`'s value as a
/// bearer key when that variable is set.
fn compat(
    name: &str,
    cfg: &turbid_core::config::BackendConfig,
    url: &str,
    kind: crate::compat::CompatKind,
) -> anyhow::Result<std::sync::Arc<dyn Backend>> {
    Ok(std::sync::Arc::new(crate::compat::CompatBackend::new(
        name,
        kind,
        url,
        cfg.model.clone(),
        cfg.context,
        cfg.slots,
        cfg.api_key_env.clone(),
    )?))
}

/// An [`crate::openai::OpenAiBackend`] for `cfg`.
fn openai(
    name: &str,
    cfg: &turbid_core::config::BackendConfig,
    url: &str,
    flavor: crate::openai::Flavor,
) -> anyhow::Result<std::sync::Arc<dyn Backend>> {
    Ok(std::sync::Arc::new(crate::openai::OpenAiBackend::new(
        name,
        flavor,
        url,
        cfg.model.clone(),
        cfg.context,
        cfg.slots,
        cfg.api_key_env.clone(),
    )?))
}

/// `req` with `Authorization: Bearer <key>` when `api_key_env` names a set, non-empty
/// variable. The key is never logged.
pub(crate) fn bearer(
    req: reqwest::RequestBuilder,
    api_key_env: Option<&str>,
) -> reqwest::RequestBuilder {
    match api_key_env
        .and_then(|var| std::env::var(var).ok())
        .filter(|k| !k.is_empty())
    {
        Some(k) => req.bearer_auth(k),
        None => req,
    }
}

/// `url` without trailing slashes.
pub(crate) fn trim_url(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// The longest a backend may stay silent before its answer starts: a large prompt can take
/// minutes to process locally.
pub(crate) const FIRST_BYTE_LIMIT: Duration = Duration::from_secs(600);

/// The longest a streamed body may stay silent once it has started.
pub(crate) const STREAM_IDLE_LIMIT: Duration = Duration::from_secs(120);

/// The HTTP client every adapter uses: 2 s to connect, and no read may wait longer than
/// [`FIRST_BYTE_LIMIT`]. There is no deadline for a whole request, so a long answer that
/// keeps arriving is never cut off; [`byte_stream`] catches a stream that stalls.
pub(crate) fn http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .read_timeout(FIRST_BYTE_LIMIT)
        .build()
        .map_err(|e| anyhow::anyhow!("could not set up the HTTP client ({e}); check the TLS setup"))
}

/// Sends `req`, mapping transport failures to [`BackendError::Unreachable`].
pub(crate) async fn send(
    req: reqwest::RequestBuilder,
    name: &str,
    url: &str,
) -> Result<reqwest::Response, BackendError> {
    req.send().await.map_err(|e| {
        BackendError::Unreachable(format!(
            "{name} at {url} did not answer ({e}); check that the server is running"
        ))
    })
}

/// Reads a JSON body, mapping error statuses through [`classify_error`].
pub(crate) async fn read_json(
    resp: reqwest::Response,
    context: Option<u32>,
) -> Result<Value, BackendError> {
    let status = resp.status().as_u16();
    let text = resp
        .text()
        .await
        .map_err(|e| BackendError::Invalid(format!("could not read the response body: {e}")))?;
    if !(200..300).contains(&status) {
        return Err(classify_error(status, &text, context));
    }
    serde_json::from_str(&text)
        .map_err(|e| BackendError::Invalid(format!("response is not JSON: {e}")))
}

/// Map an error status and body to a [`BackendError`]: context overflows become
/// [`BackendError::ContextExceeded`], anything else [`BackendError::Status`]. The numbers
/// are read by their wording ([`overflow_numbers`]), since servers order them differently
/// (vLLM names the limit first). The result always has more tokens than the limit: when the
/// server gives no token count, it is one over the limit (`context` when the body names no
/// limit, else 0).
pub(crate) fn classify_error(status: u16, body: &str, context: Option<u32>) -> BackendError {
    let lower = body.to_lowercase();
    let is_context = [
        "exceeds the available context size",
        "context length",
        "too long",
    ]
    .iter()
    .any(|p| lower.contains(p));
    if !is_context {
        return BackendError::Status {
            status,
            body: body.to_owned(),
        };
    }
    let json: Option<Value> = serde_json::from_str(body).ok();
    let field = |k: &str| json.as_ref().and_then(|j| find_u32(j, k));
    let message = json
        .as_ref()
        .and_then(|j| find_str(j, "message").or_else(|| find_str(j, "error")))
        .unwrap_or(body);
    let read = overflow_numbers(message);
    let limit = field("n_ctx").or(read.limit).or(context).unwrap_or(0);
    let tokens = field("n_prompt_tokens")
        .or(read.tokens)
        .or_else(|| read.excess.map(|n| limit.saturating_add(n)))
        .unwrap_or(0);
    let tokens = if limit > 0 && tokens <= limit {
        limit.saturating_add(1)
    } else {
        tokens
    };
    BackendError::ContextExceeded { tokens, limit }
}

/// Numbers in a context-overflow message, by what the words around them say.
#[derive(Debug, Default, PartialEq)]
struct OverflowNumbers {
    tokens: Option<u32>,
    limit: Option<u32>,
    /// How many tokens over the limit ("exceeded … by 100 tokens").
    excess: Option<u32>,
}

/// Words before a number (since the previous number) that make it the limit.
const LIMIT_WORDS: &[&str] = &[
    "maximum",
    "max ",
    "limit",
    "context length",
    "context size",
    "context window",
    "n_ctx",
];
/// Words before a number that make it the request's size.
const TOKEN_WORDS: &[&str] = &[
    "requested",
    "request has",
    "prompt",
    "input",
    "messages",
    "got",
];

/// Reads the token count, the limit and an excess out of `message`. Each number is judged by
/// the closest of [`LIMIT_WORDS`] / [`TOKEN_WORDS`] before it (since the previous number),
/// `maximum`/`limit` right after it ("… > 200000 maximum"), or a `by` right before it (an
/// excess). Two numbers no wording explains are read as the larger being the tokens.
fn overflow_numbers(message: &str) -> OverflowNumbers {
    let lower = message.to_lowercase();
    let mut out = OverflowNumbers::default();
    let mut unexplained = Vec::new();
    let mut since = 0;
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        // Part of a word or a decimal ("qwen3", "1.5"): not a count.
        let glued = |b: u8| b.is_ascii_alphabetic() || b == b'.' || b == b'_';
        if (start > 0 && glued(bytes[start - 1])) || (i < bytes.len() && glued(bytes[i])) {
            since = i;
            continue;
        }
        let Ok(n) = lower[start..i].parse::<u32>() else {
            since = i;
            continue;
        };
        let before = &lower[since..start];
        let after: String = lower[i..].chars().take(24).collect();
        since = i;
        let rightmost = |words: &[&str]| words.iter().filter_map(|w| before.rfind(w)).max();
        let after_limit = ["maximum", "max", "limit"].iter().any(|w| {
            after
                .trim_start()
                .trim_start_matches("tokens")
                .trim_start()
                .starts_with(w)
        });
        let kind = if before.trim_end().ends_with(" by") {
            Some("excess")
        } else if after_limit {
            Some("limit")
        } else {
            match (rightmost(LIMIT_WORDS), rightmost(TOKEN_WORDS)) {
                (Some(l), Some(t)) => Some(if l > t { "limit" } else { "tokens" }),
                (Some(_), None) => Some("limit"),
                (None, Some(_)) => Some("tokens"),
                (None, None) => None,
            }
        };
        match kind {
            Some("excess") if out.excess.is_none() => out.excess = Some(n),
            Some("limit") if out.limit.is_none() => out.limit = Some(n),
            Some("tokens") if out.tokens.is_none() => out.tokens = Some(n),
            Some(_) => {}
            None => unexplained.push(n),
        }
    }
    if out.tokens.is_none()
        && out.limit.is_none()
        && let [a, b, ..] = unexplained.as_slice()
    {
        out.tokens = Some(*a.max(b));
        out.limit = Some(*a.min(b));
    }
    out
}

fn find_u32(v: &Value, key: &str) -> Option<u32> {
    match v {
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .or_else(|| map.values().find_map(|c| find_u32(c, key))),
        Value::Array(items) => items.iter().find_map(|c| find_u32(c, key)),
        _ => None,
    }
}

fn find_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    match v {
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_str)
            .or_else(|| map.values().find_map(|c| find_str(c, key))),
        Value::Array(items) => items.iter().find_map(|c| find_str(c, key)),
        _ => None,
    }
}

/// Fills `model` (when configured) and, when given, `max_tokens` if the body lacks them,
/// then strips what the backend does not support and forces `stream: false`.
pub(crate) fn prepare_messages(
    body: Value,
    model: Option<&str>,
    default_max_tokens: Option<u32>,
    caps: &Capabilities,
) -> Result<Value, BackendError> {
    let mut body = fill_defaults(body, model, default_max_tokens)?;
    strip_unsupported(&mut body, caps);
    Ok(body)
}

/// [`prepare_messages`] keeping `stream` as the caller asked, for `messages_raw`.
pub(crate) fn prepare_raw(
    body: Value,
    model: Option<&str>,
    default_max_tokens: Option<u32>,
    caps: &Capabilities,
) -> Result<Value, BackendError> {
    let mut body = fill_defaults(body, model, default_max_tokens)?;
    strip_unsupported_fields(&mut body, caps);
    Ok(body)
}

/// Turn a local server's response into a [`RawResponse`]: a 2xx streams through untouched
/// with its status and content-type; anything else is read and mapped by
/// [`classify_error`].
pub(crate) async fn raw_local(
    resp: reqwest::Response,
    context: Option<u32>,
) -> Result<RawResponse, BackendError> {
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let text = resp
            .text()
            .await
            .map_err(|e| BackendError::Invalid(format!("could not read the response body: {e}")))?;
        return Err(classify_error(status, &text, context));
    }
    let headers = pick_headers(resp.headers(), |k| k == "content-type");
    Ok(RawResponse {
        status,
        headers,
        body: byte_stream(resp),
    })
}

/// The response headers whose lowercase name passes `keep`.
pub(crate) fn pick_headers(
    headers: &reqwest::header::HeaderMap,
    keep: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, _)| keep(k.as_str()))
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect()
}

/// The body of `resp` as a [`ByteStream`]; a broken connection mid-body, or one silent for
/// [`STREAM_IDLE_LIMIT`] after its first chunk, is [`BackendError::Unreachable`].
pub(crate) fn byte_stream(resp: reqwest::Response) -> ByteStream {
    idle_stream(
        resp.bytes_stream().map(|r| {
            r.map_err(|e| BackendError::Unreachable(format!("the stream broke off ({e})")))
        }),
        FIRST_BYTE_LIMIT,
        STREAM_IDLE_LIMIT,
    )
}

/// `inner`, ended with an error when its first chunk takes longer than `first` or a later
/// one longer than `idle`.
fn idle_stream<S>(inner: S, first: Duration, idle: Duration) -> ByteStream
where
    S: futures::Stream<Item = Result<Bytes, BackendError>> + Send + 'static,
{
    struct State<S> {
        inner: std::pin::Pin<Box<S>>,
        started: bool,
        done: bool,
    }
    let state = State {
        inner: Box::pin(inner),
        started: false,
        done: false,
    };
    Box::pin(futures::stream::unfold(state, move |mut st| async move {
        if st.done {
            return None;
        }
        let limit = if st.started { idle } else { first };
        match tokio::time::timeout(limit, st.inner.next()).await {
            Ok(Some(item)) => {
                st.started = true;
                Some((item, st))
            }
            Ok(None) => None,
            Err(_) => {
                st.done = true;
                let e = BackendError::Unreachable(format!(
                    "the stream stalled: nothing arrived for {} s",
                    limit.as_secs_f64().round()
                ));
                Some((Err(e), st))
            }
        }
    }))
}

fn fill_defaults(
    mut body: Value,
    model: Option<&str>,
    default_max_tokens: Option<u32>,
) -> Result<Value, BackendError> {
    let obj = body
        .as_object_mut()
        .ok_or_else(|| BackendError::Invalid("request body must be a JSON object".to_owned()))?;
    if let Some(m) = model
        && !obj.contains_key("model")
    {
        obj.insert("model".into(), Value::String(m.to_owned()));
    }
    if let Some(n) = default_max_tokens
        && !obj.contains_key("max_tokens")
    {
        obj.insert("max_tokens".into(), Value::from(n));
    }
    Ok(body)
}

/// Header value sent with every `/v1/messages` call.
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(t: &str) -> Result<Bytes, BackendError> {
        Ok(Bytes::from(t.to_owned()))
    }

    #[tokio::test]
    async fn a_stream_that_goes_quiet_after_its_first_chunk_fails_after_the_idle_limit() {
        let inner = futures::stream::iter([chunk("a")]).chain(futures::stream::pending());
        let mut s = idle_stream(inner, Duration::from_secs(5), Duration::from_millis(50));
        assert_eq!(s.next().await.unwrap().unwrap(), "a");
        let started = std::time::Instant::now();
        let e = s.next().await.unwrap().unwrap_err();
        assert!(e.to_string().contains("stalled"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(s.next().await.is_none());
    }

    #[tokio::test]
    async fn a_slow_first_chunk_and_a_long_steady_stream_are_not_cut() {
        let inner = futures::stream::unfold(0u32, |n| async move {
            if n == 10 {
                return None;
            }
            let wait = if n == 0 { 150 } else { 20 };
            tokio::time::sleep(Duration::from_millis(wait)).await;
            Some((chunk("x"), n + 1))
        });
        // The first chunk may take longer than the idle limit; the whole stream lasts far
        // longer than it.
        let s = idle_stream(inner, Duration::from_secs(5), Duration::from_millis(100));
        let got: Vec<_> = s.collect().await;
        assert_eq!(got.len(), 10);
        assert!(got.iter().all(Result::is_ok));
    }
    use serde_json::json;
    use turbid_core::config::{BackendConfig, BackendKind};

    fn caps(tool_choice: bool, cache_control: bool, thinking: bool) -> Capabilities {
        Capabilities {
            tool_choice,
            cache_control,
            thinking,
            ..Capabilities::default()
        }
    }

    fn body() -> Value {
        json!({
            "model": "m",
            "stream": true,
            "tool_choice": {"type": "auto"},
            "thinking": {"type": "enabled", "budget_tokens": 100},
            "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
            ]}]
        })
    }

    #[test]
    fn strip_removes_everything_unsupported_and_forces_no_stream() {
        let mut b = body();
        strip_unsupported(&mut b, &caps(false, false, false));
        assert_eq!(
            b,
            json!({
                "model": "m",
                "stream": false,
                "system": [{"type": "text", "text": "s"}],
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]
            })
        );
    }

    #[test]
    fn strip_keeps_supported_fields() {
        let mut b = body();
        strip_unsupported(&mut b, &caps(true, true, true));
        let mut expected = body();
        expected["stream"] = json!(false);
        assert_eq!(b, expected);
    }

    #[test]
    fn strip_adds_stream_false_when_absent() {
        let mut b = json!({"messages": []});
        strip_unsupported(&mut b, &caps(true, true, true));
        assert_eq!(b, json!({"messages": [], "stream": false}));
    }

    fn cfg(kind: BackendKind) -> BackendConfig {
        BackendConfig {
            kind,
            url: "http://127.0.0.1:11434/".into(),
            model: Some("qwen3:8b".into()),
            context: Some(8192),
            slots: 2,
            enabled: true,
            api_key_env: None,
            trusted_remote: false,
            ssh: None,
        }
    }

    /// The factory passes `api_key_env` through: every request of every local-API kind,
    /// health GETs and message POSTs alike, carries the key; none does when it is unset.
    #[tokio::test]
    async fn from_config_wires_the_bearer_key_for_each_kind() {
        use wiremock::matchers::any;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let want = format!("Bearer {}", std::env::var("PATH").unwrap());
        for kind in [
            BackendKind::Ollama,
            BackendKind::LlamaCpp,
            BackendKind::Openai,
            BackendKind::Qe,
        ] {
            for (var, keyed) in [("PATH", true), ("TURBID_TEST_SURELY_UNSET_KEY", false)] {
                let server = MockServer::start().await;
                Mock::given(any())
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
                    .mount(&server)
                    .await;
                let mut c = cfg(kind);
                c.url = server.uri();
                c.api_key_env = Some(var.into());
                let b = from_config("k", &c).unwrap();
                let _ = b.health().await;
                let _ = b
                    .messages(json!({"model": "m", "max_tokens": 8,
                        "messages": [{"role": "user", "content": "hi"}]}))
                    .await;
                let got = server.received_requests().await.unwrap();
                assert!(
                    got.iter().any(|r| r.method.as_str() == "GET"),
                    "{kind:?}: no GET"
                );
                assert!(
                    got.iter().any(|r| r.method.as_str() == "POST"),
                    "{kind:?}: no POST"
                );
                for r in &got {
                    let auth = r.headers.get("authorization").map(|h| h.to_str().unwrap());
                    assert_eq!(
                        auth,
                        keyed.then_some(want.as_str()),
                        "{kind:?} {} {}",
                        r.method,
                        r.url.path()
                    );
                }
            }
        }
    }

    #[test]
    fn from_config_builds_ollama_and_llamacpp() {
        let o = from_config("qwen8b", &cfg(BackendKind::Ollama)).unwrap();
        assert_eq!(o.name(), "qwen8b");
        assert_eq!(
            o.capabilities(),
            Capabilities {
                count_tokens: false,
                tool_choice: false,
                cache_control: false,
                thinking: true,
                max_context: Some(8192),
                slots: 2,
            }
        );
        let l = from_config("spark", &cfg(BackendKind::LlamaCpp)).unwrap();
        assert_eq!(l.name(), "spark");
        assert_eq!(
            l.capabilities(),
            Capabilities {
                count_tokens: true,
                tool_choice: true,
                cache_control: false,
                thinking: false,
                max_context: Some(8192),
                slots: 2,
            }
        );
    }

    #[test]
    fn from_config_builds_vllm_sglang_and_lmstudio() {
        for (kind, tool_choice) in [
            (BackendKind::Vllm, true),
            (BackendKind::Sglang, true),
            (BackendKind::LmStudio, false),
        ] {
            let b = from_config("gpu", &cfg(kind)).unwrap();
            assert_eq!(b.name(), "gpu");
            assert_eq!(
                b.capabilities(),
                Capabilities {
                    count_tokens: true,
                    tool_choice,
                    cache_control: false,
                    thinking: true,
                    max_context: Some(8192),
                    slots: 2,
                },
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn compat_backends_send_the_configured_api_key_env_as_a_bearer() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "message"})))
            .mount(&server)
            .await;
        let mut c = cfg(BackendKind::Vllm);
        c.url = server.uri();
        // PATH is always set; the key is its value.
        c.api_key_env = Some("PATH".into());
        let b = from_config("gpu", &c).unwrap();
        b.messages(json!({"messages": []})).await.unwrap();
        c.api_key_env = None;
        let b = from_config("gpu", &c).unwrap();
        b.messages(json!({"messages": []})).await.unwrap();
        let reqs = server.received_requests().await.unwrap();
        let key = std::env::var("PATH").unwrap();
        assert_eq!(
            reqs[0]
                .headers
                .get("authorization")
                .unwrap()
                .to_str()
                .unwrap(),
            format!("Bearer {key}")
        );
        assert!(reqs[1].headers.get("authorization").is_none());
    }

    #[test]
    fn from_config_builds_anthropic_only_with_a_key() {
        let mut c = cfg(BackendKind::Anthropic);
        c.url = "https://api.anthropic.com/".into();
        let err = from_config_with_key_env("claude", &c, "TURBID_TEST_NO_SUCH_KEY_VAR")
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            "set TURBID_TEST_NO_SUCH_KEY_VAR (or proxy.api_key_env) to use API-key mode"
        );
        // Any variable that is set works as the key source; PATH always is.
        let b = from_config_with_key_env("claude", &c, "PATH").unwrap();
        assert_eq!(b.name(), "claude");
        let caps = b.capabilities();
        assert!(caps.count_tokens && caps.tool_choice && caps.cache_control && caps.thinking);
    }

    #[test]
    fn strip_unsupported_fields_leaves_stream_alone() {
        let mut b = body();
        strip_unsupported_fields(&mut b, &caps(false, false, false));
        assert_eq!(b["stream"], json!(true));
        assert!(b.get("thinking").is_none());
        assert!(b.get("tool_choice").is_none());
        let mut b = json!({"messages": []});
        strip_unsupported_fields(&mut b, &caps(false, false, false));
        assert_eq!(b, json!({"messages": []}));
    }

    /// A backend with only `messages`, to exercise the trait's default methods.
    struct Fixed(Value);

    #[async_trait::async_trait]
    impl Backend for Fixed {
        fn name(&self) -> &str {
            "fixed"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn health(&self) -> Result<Health, BackendError> {
            unreachable!()
        }
        async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError> {
            unreachable!()
        }
        async fn messages(&self, _body: Value) -> Result<Value, BackendError> {
            Ok(self.0.clone())
        }
        async fn load(&self, _keep_alive: Option<Duration>) -> Result<(), BackendError> {
            Ok(())
        }
        async fn unload(&self) -> Result<(), BackendError> {
            Ok(())
        }
    }

    fn reply() -> Value {
        json!({"id": "m1", "type": "message", "role": "assistant", "model": "x",
            "content": [{"type": "text", "text": "hi"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 3, "output_tokens": 1}})
    }

    #[tokio::test]
    async fn default_messages_raw_synthesises_a_stream_when_asked() {
        let b = Fixed(reply());
        let raw = b
            .messages_raw(json!({"stream": true, "messages": []}), &[])
            .await
            .unwrap();
        assert_eq!(raw.status, 200);
        assert_eq!(raw.header("content-type"), Some("text/event-stream"));
        let bytes = raw.collect().await.unwrap();
        let mut p = crate::sse::SseParser::new();
        let events = p.push(&bytes);
        assert_eq!(events.first().unwrap().event, "message_start");
        assert_eq!(events.last().unwrap().event, "message_stop");
        assert!(events.iter().any(|e| e.data.contains("\"text_delta\"")));
    }

    #[tokio::test]
    async fn default_served_context_is_unknown() {
        assert_eq!(Fixed(reply()).served_context().await.unwrap(), None);
    }

    #[tokio::test]
    async fn default_messages_raw_returns_json_without_stream() {
        let b = Fixed(reply());
        let raw = b.messages_raw(json!({"messages": []}), &[]).await.unwrap();
        assert_eq!(raw.status, 200);
        assert_eq!(raw.header("Content-Type"), Some("application/json"));
        let bytes = raw.collect().await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), reply());
        assert_eq!(b.count_tokens(json!({})).await.unwrap(), None);
    }

    #[test]
    fn trim_url_drops_trailing_slashes() {
        assert_eq!(trim_url("http://h:1//"), "http://h:1");
        assert_eq!(trim_url("http://h:1"), "http://h:1");
    }

    #[test]
    fn context_error_parses_numbers_when_present() {
        let llama = r#"{"error":{"code":400,"message":"the request exceeds the available context size, try increasing it","type":"exceed_context_size_error","n_prompt_tokens":9000,"n_ctx":8192}}"#;
        assert!(matches!(
            classify_error(400, llama, Some(4096)),
            BackendError::ContextExceeded {
                tokens: 9000,
                limit: 8192
            }
        ));
        let msg = r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#;
        assert!(matches!(
            classify_error(400, msg, None),
            BackendError::ContextExceeded {
                tokens: 210000,
                limit: 200000
            }
        ));
        assert!(matches!(
            classify_error(500, "input exceeds context length", Some(4096)),
            BackendError::ContextExceeded {
                tokens: 4097,
                limit: 4096
            }
        ));
        assert!(matches!(
            classify_error(500, "Too long", None),
            BackendError::ContextExceeded {
                tokens: 0,
                limit: 0
            }
        ));
        assert!(matches!(
            classify_error(404, "model not found", None),
            BackendError::Status { status: 404, .. }
        ));
    }

    fn overflow(body: &str, context: Option<u32>) -> (u32, u32) {
        match classify_error(400, body, context) {
            BackendError::ContextExceeded { tokens, limit } => (tokens, limit),
            other => panic!("not a context overflow: {other:?}"),
        }
    }

    #[test]
    fn context_errors_are_read_by_their_wording_not_number_order() {
        // vLLM: the limit comes first.
        let vllm = r#"{"object":"error","message":"This model's maximum context length is 8192 tokens. However, you requested 9000 tokens (8000 in the messages, 1000 in the completion). Please reduce the length of the messages or completion.","type":"BadRequestError","code":400}"#;
        assert_eq!(overflow(vllm, None), (9000, 8192));
        let vllm_new = "This model's maximum context length is 4096 tokens. However, your request has 5000 input tokens. Please reduce the length of the input messages.";
        assert_eq!(overflow(vllm_new, None), (5000, 4096));
        // SGLang.
        let sglang =
            "The input (9000 tokens) is longer than the model's context length (8192 tokens).";
        assert_eq!(overflow(sglang, None), (9000, 8192));
        // llama.cpp with only the limit in the text.
        let llama =
            "the request exceeds the available context size (8192 tokens), try increasing it";
        assert_eq!(overflow(llama, None), (8193, 8192));
        // Ollama: by how much it went over.
        let ollama =
            r#"{"error":{"message":"prompt too long; exceeded max context length by 100 tokens"}}"#;
        assert_eq!(overflow(ollama, Some(4096)), (4196, 4096));
        let ollama_plain = r#"{"error":"the input length exceeds the context length"}"#;
        assert_eq!(overflow(ollama_plain, Some(4096)), (4097, 4096));
        // Anthropic's own wording keeps its order.
        assert_eq!(
            overflow("prompt is too long: 210000 tokens > 200000 maximum", None),
            (210000, 200000)
        );
        // Never fewer tokens than the limit.
        for body in [vllm, vllm_new, sglang, llama, ollama, ollama_plain] {
            let (tokens, limit) = overflow(body, Some(4096));
            assert!(tokens > limit, "{body}: {tokens} <= {limit}");
        }
    }
}
