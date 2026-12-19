//! Adapter for servers that speak Anthropic `/v1/messages` natively besides Ollama and
//! llama.cpp: vLLM, SGLang and LM Studio. One type, [`CompatBackend`], with the
//! differences (health endpoint, `tool_choice` support, default port) keyed on
//! [`CompatKind`].

use crate::backend::{
    ANTHROPIC_VERSION, Backend, BackendError, Capabilities, Health, ModelInfo, RawResponse,
    prepare_messages, prepare_raw, raw_local, read_json, send,
};
use serde_json::Value;
use std::time::Duration;

/// Which server a [`CompatBackend`] talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompatKind {
    Vllm,
    Sglang,
    LmStudio,
}

impl CompatKind {
    /// The server's name as a user reads it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Vllm => "vLLM",
            Self::Sglang => "SGLang",
            Self::LmStudio => "LM Studio",
        }
    }

    /// The port the server listens on by default, for `doctor`/`init` discovery.
    pub fn default_port(self) -> u16 {
        match self {
            Self::Vllm => 8000,
            Self::Sglang => 30000,
            Self::LmStudio => 1234,
        }
    }

    /// `http://127.0.0.1:<default port>`.
    pub fn default_url(self) -> String {
        format!("http://127.0.0.1:{}", self.default_port())
    }

    /// The kind for a config [`turbid_core::config::BackendKind`], if it is one of these.
    pub fn from_backend_kind(kind: turbid_core::config::BackendKind) -> Option<Self> {
        use turbid_core::config::BackendKind;
        match kind {
            BackendKind::Vllm => Some(Self::Vllm),
            BackendKind::Sglang => Some(Self::Sglang),
            BackendKind::LmStudio => Some(Self::LmStudio),
            BackendKind::Ollama
            | BackendKind::LlamaCpp
            | BackendKind::Anthropic
            | BackendKind::Openai
            | BackendKind::Qe => None,
        }
    }
}

pub struct CompatBackend {
    pub name: String,
    pub kind: CompatKind,
    pub url: String,
    pub model: Option<String>,
    pub context: Option<u32>,
    pub slots: u32,
    /// Environment variable holding this server's own API key. Sent as
    /// `Authorization: Bearer <key>` only when the variable is set and non-empty; an
    /// incoming request's credentials are never forwarded.
    pub api_key_env: Option<String>,
    pub http: reqwest::Client,
}

impl CompatBackend {
    pub fn new(
        name: &str,
        kind: CompatKind,
        url: &str,
        model: Option<String>,
        context: Option<u32>,
        slots: u32,
        api_key_env: Option<String>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            name: name.to_owned(),
            kind,
            url: crate::backend::trim_url(url).to_owned(),
            model,
            context,
            slots,
            api_key_env,
            http: crate::backend::http_client()?,
        })
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }

    /// `req` with `Authorization: Bearer <key>` when `api_key_env` names a set variable.
    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let key = self
            .api_key_env
            .as_deref()
            .and_then(|var| std::env::var(var).ok())
            .filter(|k| !k.is_empty());
        match key {
            Some(k) => req.bearer_auth(k),
            None => req,
        }
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response, BackendError> {
        let url = self.endpoint(path);
        send(self.auth(self.http.get(&url)), &self.name, &url).await
    }

    fn post_messages(&self, path: &str, body: &Value) -> (String, reqwest::RequestBuilder) {
        let url = self.endpoint(path);
        let req = self
            .auth(self.http.post(&url))
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(body);
        (url, req)
    }

    /// The `version` from `GET /version`, or `None` when it is absent or unreadable.
    async fn version(&self) -> Option<String> {
        let resp = self.get("/version").await.ok()?;
        let v = read_json(resp, self.context).await.ok()?;
        v.get("version").and_then(Value::as_str).map(str::to_owned)
    }
}

/// A request without `thinking` gets `{"type": "disabled"}`, as the Ollama adapter does:
/// Claude models think only when asked, so a request that does not ask should not get a
/// thinking model's default thinking spending a small `max_tokens`.
fn thinking_off_unless_asked(mut body: Value) -> Value {
    if let Some(obj) = body.as_object_mut() {
        obj.entry("thinking")
            .or_insert_with(|| serde_json::json!({"type": "disabled"}));
    }
    body
}

#[async_trait::async_trait]
impl Backend for CompatBackend {
    fn name(&self) -> &str {
        &self.name
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            count_tokens: true,
            tool_choice: matches!(self.kind, CompatKind::Vllm | CompatKind::Sglang),
            cache_control: false,
            thinking: true,
            max_context: self.context,
            slots: self.slots,
        }
    }
    /// vLLM and SGLang: `GET /health` (200 = ok), version from `GET /version` when served.
    /// LM Studio: `GET /v1/models` (200 = ok).
    async fn health(&self) -> Result<Health, BackendError> {
        let path = match self.kind {
            CompatKind::Vllm | CompatKind::Sglang => "/health",
            CompatKind::LmStudio => "/v1/models",
        };
        let status = self.get(path).await?.status().as_u16();
        if status != 200 {
            return Ok(Health {
                ok: false,
                version: None,
                detail: Some(format!("{path} returned {status}")),
            });
        }
        let version = match self.kind {
            CompatKind::Vllm | CompatKind::Sglang => self.version().await,
            CompatKind::LmStudio => None,
        };
        Ok(Health {
            ok: true,
            version,
            detail: None,
        })
    }
    /// `GET /v1/models`, one entry per `data[].id`, each reported loaded.
    async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError> {
        let v = read_json(self.get("/v1/models").await?, self.context).await?;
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
        let body = prepare_messages(
            thinking_off_unless_asked(body),
            self.model.as_deref(),
            Some(4096),
            &self.capabilities(),
        )?;
        let (url, req) = self.post_messages("/v1/messages", &body);
        read_json(send(req, &self.name, &url).await?, self.context).await
    }
    /// POST `/v1/messages` with `stream` as asked; a 2xx streams back untouched, an error
    /// status is read and mapped to a [`BackendError`]. Incoming headers are not forwarded.
    async fn messages_raw(
        &self,
        body: Value,
        _headers: &[(String, String)],
    ) -> Result<RawResponse, BackendError> {
        let body = prepare_raw(
            thinking_off_unless_asked(body),
            self.model.as_deref(),
            Some(4096),
            &self.capabilities(),
        )?;
        let (url, req) = self.post_messages("/v1/messages", &body);
        raw_local(send(req, &self.name, &url).await?, self.context).await
    }
    /// POST `/v1/messages/count_tokens`; 404, 405 and 501 (not served) are `None`.
    async fn count_tokens(&self, body: Value) -> Result<Option<u32>, BackendError> {
        let mut body = prepare_raw(body, self.model.as_deref(), None, &self.capabilities())?;
        if let Some(obj) = body.as_object_mut() {
            obj.remove("stream");
            obj.remove("max_tokens");
        }
        let (url, req) = self.post_messages("/v1/messages/count_tokens", &body);
        let resp = send(req, &self.name, &url).await?;
        if matches!(resp.status().as_u16(), 404 | 405 | 501) {
            return Ok(None);
        }
        let v = read_json(resp, self.context).await?;
        v.get("input_tokens")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| BackendError::Invalid("expected `input_tokens`".to_owned()))
    }
    /// No-op: Turbid does not load models on these servers.
    async fn load(&self, _keep_alive: Option<Duration>) -> Result<(), BackendError> {
        Ok(())
    }
    /// No-op: Turbid does not unload models on these servers.
    async fn unload(&self) -> Result<(), BackendError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ALL: [CompatKind; 3] = [CompatKind::Vllm, CompatKind::Sglang, CompatKind::LmStudio];

    fn backend(kind: CompatKind, url: &str) -> CompatBackend {
        CompatBackend::new(
            "gpu",
            kind,
            url,
            Some("qwen3-32b".into()),
            Some(32768),
            4,
            None,
        )
        .unwrap()
    }

    fn dead_url() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        format!("http://127.0.0.1:{port}")
    }

    const SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    #[test]
    fn capabilities_per_kind() {
        for kind in ALL {
            let caps = backend(kind, "http://h").capabilities();
            assert_eq!(
                caps,
                Capabilities {
                    count_tokens: true,
                    tool_choice: kind != CompatKind::LmStudio,
                    cache_control: false,
                    thinking: true,
                    max_context: Some(32768),
                    slots: 4,
                },
                "{kind:?}"
            );
        }
    }

    #[test]
    fn default_ports_and_kinds() {
        use turbid_core::config::BackendKind;
        assert_eq!(CompatKind::Vllm.default_port(), 8000);
        assert_eq!(CompatKind::Sglang.default_port(), 30000);
        assert_eq!(CompatKind::LmStudio.default_port(), 1234);
        assert_eq!(CompatKind::Sglang.default_url(), "http://127.0.0.1:30000");
        assert_eq!(CompatKind::LmStudio.label(), "LM Studio");
        assert_eq!(
            CompatKind::from_backend_kind(BackendKind::Vllm),
            Some(CompatKind::Vllm)
        );
        assert_eq!(
            CompatKind::from_backend_kind(BackendKind::LmStudio),
            Some(CompatKind::LmStudio)
        );
        assert_eq!(CompatKind::from_backend_kind(BackendKind::Ollama), None);
    }

    #[tokio::test]
    async fn messages_fills_defaults_strips_and_posts_for_every_kind() {
        for kind in ALL {
            let server = MockServer::start().await;
            let reply = json!({"type": "message", "content": [{"type": "text", "text": "ok"}]});
            let mut expected = json!({
                "model": "qwen3-32b",
                "max_tokens": 4096,
                "stream": false,
                "thinking": {"type": "enabled", "budget_tokens": 10},
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]
            });
            if kind != CompatKind::LmStudio {
                expected["tool_choice"] = json!({"type": "any"});
            }
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .and(header("anthropic-version", "2023-06-01"))
                .and(body_json(expected))
                .respond_with(ResponseTemplate::new(200).set_body_json(&reply))
                .expect(1)
                .mount(&server)
                .await;
            let out = backend(kind, &format!("{}/", server.uri()))
                .messages(json!({
                    "stream": true,
                    "tool_choice": {"type": "any"},
                    "thinking": {"type": "enabled", "budget_tokens": 10},
                    "messages": [{"role": "user", "content": [
                        {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
                    ]}]
                }))
                .await
                .unwrap();
            assert_eq!(out, reply, "{kind:?}");
        }
    }

    #[tokio::test]
    async fn thinking_is_off_unless_the_request_asks_for_it() {
        for kind in ALL {
            let server = MockServer::start().await;
            Mock::given(path("/v1/messages"))
                .and(body_json(json!({
                    "model": "other", "max_tokens": 64, "stream": true,
                    "thinking": {"type": "disabled"}, "messages": []
                })))
                .respond_with(ResponseTemplate::new(200).set_body_raw(SSE, "text/event-stream"))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(path("/v1/messages"))
                .and(body_json(json!({
                    "model": "other", "max_tokens": 64, "stream": false,
                    "thinking": {"type": "disabled"}, "messages": []
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "message"})))
                .expect(1)
                .mount(&server)
                .await;
            let b = backend(kind, &server.uri());
            let raw = b
                .messages_raw(
                    json!({"model": "other", "max_tokens": 64, "stream": true, "messages": []}),
                    &[],
                )
                .await
                .unwrap();
            assert_eq!(raw.status, 200);
            b.messages(json!({"model": "other", "max_tokens": 64, "messages": []}))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn messages_raw_passes_bytes_through_without_incoming_credentials() {
        for kind in ALL {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(SSE, "text/event-stream"))
                .expect(1)
                .mount(&server)
                .await;
            let raw = backend(kind, &server.uri())
                .messages_raw(
                    json!({"stream": true, "messages": []}),
                    &[
                        ("authorization".into(), "Bearer t".into()),
                        ("x-api-key".into(), "k".into()),
                    ],
                )
                .await
                .unwrap();
            assert_eq!(raw.status, 200);
            assert_eq!(
                raw.headers,
                vec![("content-type".to_owned(), "text/event-stream".to_owned())]
            );
            assert_eq!(&raw.collect().await.unwrap()[..], SSE.as_bytes());
            let reqs = server.received_requests().await.unwrap();
            assert!(reqs[0].headers.get("authorization").is_none(), "{kind:?}");
            assert!(reqs[0].headers.get("x-api-key").is_none(), "{kind:?}");
            let sent: Value = serde_json::from_slice(&reqs[0].body).unwrap();
            assert_eq!(sent["stream"], json!(true));
        }
    }

    #[tokio::test]
    async fn api_key_env_sends_a_bearer_only_when_the_variable_is_set() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "message"})))
            .mount(&server)
            .await;
        // PATH is always set; the key is its value.
        let mut b = backend(CompatKind::Vllm, &server.uri());
        b.api_key_env = Some("PATH".into());
        b.messages(json!({"messages": []})).await.unwrap();
        b.api_key_env = Some("TURBID_TEST_NO_SUCH_KEY_VAR".into());
        b.messages(json!({"messages": []})).await.unwrap();
        let reqs = server.received_requests().await.unwrap();
        let path_value = std::env::var("PATH").unwrap();
        assert_eq!(
            reqs[0]
                .headers
                .get("authorization")
                .unwrap()
                .to_str()
                .unwrap(),
            format!("Bearer {path_value}")
        );
        assert!(reqs[1].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn errors_map_with_context_overflow_parsing() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "type": "error",
                "error": {"type": "invalid_request_error",
                    "message": "input length exceeds context length"}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let b = backend(CompatKind::Vllm, &server.uri());
        assert!(matches!(
            b.messages_raw(json!({"stream": true}), &[]).await,
            Err(BackendError::ContextExceeded {
                tokens: 32769,
                limit: 32768
            })
        ));
        match b.messages(json!({"messages": []})).await {
            Err(BackendError::Status { status: 500, body }) => assert_eq!(body, "boom"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn count_tokens_reads_input_tokens_and_maps_unserved_to_none() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages/count_tokens"))
            .and(body_json(json!({"model": "qwen3-32b", "messages": []})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 42})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        for status in [404u16, 405, 501] {
            Mock::given(path("/v1/messages/count_tokens"))
                .respond_with(ResponseTemplate::new(status))
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        Mock::given(path("/v1/messages/count_tokens"))
            .respond_with(ResponseTemplate::new(500).set_body_string("x"))
            .mount(&server)
            .await;
        let b = backend(CompatKind::Sglang, &server.uri());
        let body = json!({"stream": true, "max_tokens": 9, "messages": []});
        assert_eq!(b.count_tokens(body.clone()).await.unwrap(), Some(42));
        for _ in 0..3 {
            assert_eq!(b.count_tokens(body.clone()).await.unwrap(), None);
        }
        assert!(matches!(
            b.count_tokens(body).await,
            Err(BackendError::Status { status: 500, .. })
        ));
    }

    #[tokio::test]
    async fn vllm_and_sglang_health_use_health_and_version() {
        for kind in [CompatKind::Vllm, CompatKind::Sglang] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/health"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/version"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.9.1"})))
                .mount(&server)
                .await;
            let h = backend(kind, &server.uri()).health().await.unwrap();
            assert_eq!(
                h,
                Health {
                    ok: true,
                    version: Some("0.9.1".into()),
                    detail: None
                },
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn health_without_version_endpoint_and_when_not_ready() {
        let server = MockServer::start().await;
        Mock::given(path("/health"))
            .respond_with(ResponseTemplate::new(200))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/health"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let b = backend(CompatKind::Vllm, &server.uri());
        assert_eq!(
            b.health().await.unwrap(),
            Health {
                ok: true,
                version: None,
                detail: None
            }
        );
        assert_eq!(
            b.health().await.unwrap(),
            Health {
                ok: false,
                version: None,
                detail: Some("/health returned 503".into())
            }
        );
    }

    #[tokio::test]
    async fn lmstudio_health_uses_models() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .expect(1)
            .mount(&server)
            .await;
        let h = backend(CompatKind::LmStudio, &server.uri())
            .health()
            .await
            .unwrap();
        assert_eq!(
            h,
            Health {
                ok: true,
                version: None,
                detail: None
            }
        );
    }

    #[tokio::test]
    async fn list_models_reads_data_ids() {
        for kind in ALL {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "object": "list",
                    "data": [{"id": "qwen3-32b", "object": "model"}, {"id": "gemma-3", "object": "model"}]
                })))
                .mount(&server)
                .await;
            let models = backend(kind, &server.uri()).list_models().await.unwrap();
            let names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, ["qwen3-32b", "gemma-3"], "{kind:?}");
        }
        let server = MockServer::start().await;
        Mock::given(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
            .mount(&server)
            .await;
        assert!(matches!(
            backend(CompatKind::Vllm, &server.uri()).list_models().await,
            Err(BackendError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn connection_refused_is_unreachable() {
        for kind in ALL {
            let b = backend(kind, &dead_url());
            assert!(matches!(
                b.health().await,
                Err(BackendError::Unreachable(_))
            ));
            assert!(matches!(
                b.list_models().await,
                Err(BackendError::Unreachable(_))
            ));
            assert!(matches!(
                b.messages(json!({"messages": []})).await,
                Err(BackendError::Unreachable(_))
            ));
            assert!(matches!(
                b.count_tokens(json!({"messages": []})).await,
                Err(BackendError::Unreachable(_))
            ));
            b.load(None).await.unwrap();
            b.unload().await.unwrap();
        }
    }
}
