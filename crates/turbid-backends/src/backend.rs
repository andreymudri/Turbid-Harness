//! The backend contract (ADR-002). Adapters in `ollama`, `llamacpp`, `compat` (vLLM,
//! SGLang, LM Studio) and `anthropic`.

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
        BackendKind::Ollama => std::sync::Arc::new(crate::ollama::OllamaBackend::new(
            name,
            url,
            cfg.model.clone(),
            cfg.context,
            cfg.slots,
        )?),
        BackendKind::LlamaCpp => std::sync::Arc::new(crate::llamacpp::LlamaCppBackend::new(
            name,
            url,
            cfg.model.clone(),
            cfg.context,
            cfg.slots,
        )?),
        BackendKind::Anthropic => std::sync::Arc::new(
            crate::anthropic::AnthropicBackend::from_env(name, url, api_key_env)?,
        ),
        BackendKind::Vllm => compat(name, cfg, url, crate::compat::CompatKind::Vllm)?,
        BackendKind::Sglang => compat(name, cfg, url, crate::compat::CompatKind::Sglang)?,
        BackendKind::LmStudio => compat(name, cfg, url, crate::compat::CompatKind::LmStudio)?,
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

/// `url` without trailing slashes.
pub(crate) fn trim_url(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// The HTTP client every adapter uses: 2 s to connect, 600 s per request.
pub(crate) fn http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(600))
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
/// [`BackendError::ContextExceeded`] (numbers parsed when present, else `tokens: 0` and
/// `limit: context` or 0), anything else [`BackendError::Status`].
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
    if let (Some(tokens), Some(limit)) = (field("n_prompt_tokens"), field("n_ctx")) {
        return BackendError::ContextExceeded { tokens, limit };
    }
    let message = json
        .as_ref()
        .and_then(|j| find_str(j, "message"))
        .unwrap_or(body);
    let numbers: Vec<u32> = message
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|s| s.parse().ok())
        .collect();
    match numbers.as_slice() {
        [tokens, limit, ..] => BackendError::ContextExceeded {
            tokens: *tokens,
            limit: *limit,
        },
        _ => BackendError::ContextExceeded {
            tokens: 0,
            limit: context.unwrap_or(0),
        },
    }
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

/// The body of `resp` as a [`ByteStream`]; a broken connection mid-body is
/// [`BackendError::Unreachable`].
pub(crate) fn byte_stream(resp: reqwest::Response) -> ByteStream {
    Box::pin(
        resp.bytes_stream().map(|r| {
            r.map_err(|e| BackendError::Unreachable(format!("the stream broke off ({e})")))
        }),
    )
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
                tokens: 0,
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
}
