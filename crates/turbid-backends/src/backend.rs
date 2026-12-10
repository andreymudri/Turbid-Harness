//! The backend contract (ADR-002). Adapters in `ollama` and `llamacpp`; helpers here are
//! implemented by plan task T4.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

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
}

/// Remove request fields the backend does not support (`tool_choice`, `cache_control`
/// anywhere in the body, `thinking`), per `caps`, and force `"stream": false` (M1 is
/// non-streaming).
pub fn strip_unsupported(body: &mut Value, caps: &Capabilities) {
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
        obj.insert("stream".into(), Value::Bool(false));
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

/// Build a backend from config. Trailing slashes on `url` are trimmed.
pub fn from_config(
    name: &str,
    cfg: &turbid_core::config::BackendConfig,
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
        other => {
            let kind = match serde_json::to_value(other) {
                Ok(Value::String(s)) => s,
                _ => format!("{other:?}"),
            };
            anyhow::bail!("backend kind {kind} arrives in a later milestone")
        }
    })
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
/// then strips what the backend does not support.
pub(crate) fn prepare_messages(
    mut body: Value,
    model: Option<&str>,
    default_max_tokens: Option<u32>,
    caps: &Capabilities,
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
    strip_unsupported(&mut body, caps);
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
    fn from_config_rejects_later_milestone_kinds() {
        for (kind, name) in [
            (BackendKind::Vllm, "vllm"),
            (BackendKind::Sglang, "sglang"),
            (BackendKind::LmStudio, "lm-studio"),
            (BackendKind::Anthropic, "anthropic"),
        ] {
            let err = from_config("x", &cfg(kind)).err().unwrap();
            assert_eq!(
                err.to_string(),
                format!("backend kind {name} arrives in a later milestone")
            );
        }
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
