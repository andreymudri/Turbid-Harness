//! llama.cpp `llama-server` adapter: `/v1/messages`, `/v1/models`, `/health`, `/props`.
//! M2 adds `messages_raw`, passing streams through, and `/v1/messages/count_tokens`.

use crate::backend::{
    ANTHROPIC_VERSION, Backend, BackendError, Capabilities, Health, ModelInfo, RawResponse,
    prepare_messages, prepare_raw, raw_local, read_json, send,
};
use serde_json::Value;
use std::time::Duration;

pub struct LlamaCppBackend {
    pub name: String,
    pub url: String,
    pub model: Option<String>,
    pub context: Option<u32>,
    pub slots: u32,
    pub http: reqwest::Client,
    /// Environment variable holding this server's key, sent as `Authorization: Bearer <key>`
    /// when set and non-empty ([`crate::backend::bearer`]).
    pub api_key_env: Option<String>,
}

impl LlamaCppBackend {
    pub fn new(
        name: &str,
        url: &str,
        model: Option<String>,
        context: Option<u32>,
        slots: u32,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            name: name.to_owned(),
            url: crate::backend::trim_url(url).to_owned(),
            model,
            context,
            slots,
            http: crate::backend::http_client()?,
            api_key_env: None,
        })
    }

    /// This backend, sending `api_key_env`'s value as a bearer key.
    #[must_use]
    pub fn with_api_key_env(mut self, api_key_env: Option<String>) -> Self {
        self.api_key_env = api_key_env;
        self
    }

    fn http_get(&self, url: &str) -> reqwest::RequestBuilder {
        crate::backend::bearer(self.http.get(url), self.api_key_env.as_deref())
    }

    fn http_post(&self, url: &str) -> reqwest::RequestBuilder {
        crate::backend::bearer(self.http.post(url), self.api_key_env.as_deref())
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }
}

#[async_trait::async_trait]
impl Backend for LlamaCppBackend {
    fn name(&self) -> &str {
        &self.name
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            count_tokens: true,
            tool_choice: true,
            cache_control: false,
            thinking: false,
            max_context: self.context,
            slots: self.slots,
        }
    }
    async fn health(&self) -> Result<Health, BackendError> {
        let url = self.endpoint("/health");
        let resp = send(self.http_get(&url), &self.name, &url).await?;
        if resp.status().as_u16() == 503 {
            return Ok(Health {
                ok: false,
                version: None,
                detail: Some("loading model".to_owned()),
            });
        }
        let v = read_json(resp, self.context).await?;
        match v.get("status").and_then(Value::as_str) {
            Some("ok") => Ok(Health {
                ok: true,
                version: None,
                detail: None,
            }),
            other => Ok(Health {
                ok: false,
                version: None,
                detail: Some(format!("status {}", other.unwrap_or("missing"))),
            }),
        }
    }
    async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError> {
        let url = self.endpoint("/v1/models");
        let v = read_json(
            send(self.http_get(&url), &self.name, &url).await?,
            self.context,
        )
        .await?;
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
                    size_bytes: m.pointer("/meta/size").and_then(Value::as_u64),
                    // llama-server loads its model at start.
                    loaded: true,
                })
            })
            .collect()
    }
    async fn messages(&self, body: Value) -> Result<Value, BackendError> {
        let body = prepare_messages(body, self.model.as_deref(), None, &self.capabilities())?;
        let url = self.endpoint("/v1/messages");
        let req = self
            .http_post(&url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
        read_json(send(req, &self.name, &url).await?, self.context).await
    }
    /// POST `/v1/messages` with `stream` as asked; a 2xx streams back untouched, an error
    /// status is read and mapped to a [`BackendError`]. Incoming headers are not forwarded.
    async fn messages_raw(
        &self,
        body: Value,
        _headers: &[(String, String)],
    ) -> Result<RawResponse, BackendError> {
        let body = prepare_raw(body, self.model.as_deref(), None, &self.capabilities())?;
        let url = self.endpoint("/v1/messages");
        let req = self
            .http_post(&url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
        raw_local(send(req, &self.name, &url).await?, self.context).await
    }
    /// POST `/v1/messages/count_tokens`; a 404 (an older llama-server) is `None`.
    async fn count_tokens(&self, body: Value) -> Result<Option<u32>, BackendError> {
        let mut body = prepare_raw(body, self.model.as_deref(), None, &self.capabilities())?;
        if let Some(obj) = body.as_object_mut() {
            obj.remove("stream");
            obj.remove("max_tokens");
        }
        let url = self.endpoint("/v1/messages/count_tokens");
        let req = self
            .http_post(&url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
        let resp = send(req, &self.name, &url).await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        let v = read_json(resp, self.context).await?;
        v.get("input_tokens")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| BackendError::Invalid("expected `input_tokens`".to_owned()))
    }
    /// Context per slot from `GET /props`. A top-level `n_ctx` is the whole context and is
    /// divided by `total_slots` when the server reports more than one slot;
    /// `default_generation_settings.n_ctx` is used as is, because llama-server reports it
    /// per slot. That per-slot reading comes from llama.cpp server behaviour and is
    /// unverified against a live server here (only wiremock tests). `None` when the field
    /// is absent or the server has no `/props` (404).
    async fn served_context(&self) -> Result<Option<u32>, BackendError> {
        let url = self.endpoint("/props");
        let resp = send(self.http_get(&url), &self.name, &url).await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        let v = read_json(resp, self.context).await?;
        let slots = v
            .get("total_slots")
            .and_then(Value::as_u64)
            .filter(|s| *s > 1)
            .unwrap_or(1);
        let per_slot = match v.get("n_ctx").and_then(Value::as_u64) {
            Some(n) => Some(n / slots),
            None => v
                .pointer("/default_generation_settings/n_ctx")
                .and_then(Value::as_u64),
        };
        Ok(per_slot.and_then(|n| u32::try_from(n).ok()))
    }
    /// No-op: llama-server loads its model at start.
    async fn load(&self, _keep_alive: Option<Duration>) -> Result<(), BackendError> {
        Ok(())
    }
    /// No-op: llama-server keeps its model for its whole life.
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

    fn backend(url: &str) -> LlamaCppBackend {
        LlamaCppBackend::new("spark", url, Some("qwen3-32b".into()), Some(32768), 4).unwrap()
    }

    fn dead_url() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn messages_strips_thinking_and_cache_control_keeps_tool_choice() {
        let server = MockServer::start().await;
        let reply = json!({"type": "message", "content": []});
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("anthropic-version", "2023-06-01"))
            .and(body_json(json!({
                "model": "qwen3-32b",
                "max_tokens": 100,
                "stream": false,
                "tool_choice": {"type": "auto"},
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(&reply))
            .expect(1)
            .mount(&server)
            .await;
        let out = backend(&format!("{}/", server.uri()))
            .messages(json!({
                "max_tokens": 100,
                "tool_choice": {"type": "auto"},
                "thinking": {"type": "enabled", "budget_tokens": 10},
                "messages": [{"role": "user", "content": [
                    {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
                ]}]
            }))
            .await
            .unwrap();
        assert_eq!(out, reply);
    }

    #[tokio::test]
    async fn messages_raw_keeps_stream_and_tool_choice() {
        let server = MockServer::start().await;
        let sse = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("anthropic-version", "2023-06-01"))
            .and(body_json(json!({
                "model": "qwen3-32b",
                "stream": true,
                "tool_choice": {"type": "auto"},
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        let raw = backend(&server.uri())
            .messages_raw(
                json!({
                    "stream": true,
                    "tool_choice": {"type": "auto"},
                    "thinking": {"type": "enabled", "budget_tokens": 10},
                    "messages": [{"role": "user", "content": [
                        {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
                    ]}]
                }),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(raw.status, 200);
        assert_eq!(raw.header("content-type"), Some("text/event-stream"));
        assert_eq!(&raw.collect().await.unwrap()[..], sse.as_bytes());
    }

    #[tokio::test]
    async fn messages_raw_maps_context_overflow() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
                "code": 400,
                "message": "the request exceeds the available context size, try increasing it",
                "type": "exceed_context_size_error",
                "n_prompt_tokens": 40000,
                "n_ctx": 32768
            }})))
            .mount(&server)
            .await;
        assert!(matches!(
            backend(&server.uri())
                .messages_raw(json!({"stream": true}), &[])
                .await,
            Err(BackendError::ContextExceeded {
                tokens: 40000,
                limit: 32768
            })
        ));
    }

    #[tokio::test]
    async fn count_tokens_asks_the_server_and_404_means_unsupported() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages/count_tokens"))
            .and(body_json(json!({"model": "qwen3-32b", "messages": []})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 17})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages/count_tokens"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages/count_tokens"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        let body = json!({"messages": [], "stream": false, "max_tokens": 5});
        assert_eq!(
            b.count_tokens(json!({"messages": []})).await.unwrap(),
            Some(17)
        );
        assert_eq!(b.count_tokens(body.clone()).await.unwrap(), None);
        assert!(matches!(
            b.count_tokens(body).await,
            Err(BackendError::Status { status: 500, .. })
        ));
    }

    #[tokio::test]
    async fn messages_maps_failures() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
                "code": 400,
                "message": "the request exceeds the available context size, try increasing it",
                "type": "exceed_context_size_error",
                "n_prompt_tokens": 40000,
                "n_ctx": 32768
            }})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(503).set_body_string("busy"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{"))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        let body = json!({"messages": []});
        assert!(matches!(
            b.messages(body.clone()).await,
            Err(BackendError::ContextExceeded {
                tokens: 40000,
                limit: 32768
            })
        ));
        assert!(matches!(
            b.messages(body.clone()).await,
            Err(BackendError::Status { status: 503, .. })
        ));
        assert!(matches!(
            b.messages(body).await,
            Err(BackendError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn health_ok_loading_and_failures() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(
                ResponseTemplate::new(503)
                    .set_body_json(json!({"error": {"code": 503, "message": "Loading model"}})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(500).set_body_string("x"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_string("x"))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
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
                detail: Some("loading model".into())
            }
        );
        assert!(matches!(
            b.health().await,
            Err(BackendError::Status { status: 500, .. })
        ));
        assert!(matches!(b.health().await, Err(BackendError::Invalid(_))));
    }

    #[tokio::test]
    async fn list_models_reads_v1_models() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [{"id": "qwen3-32b.gguf", "object": "model", "meta": {"size": 123}},
                         {"id": "other", "object": "model"}]
            })))
            .mount(&server)
            .await;
        assert_eq!(
            backend(&server.uri()).list_models().await.unwrap(),
            vec![
                ModelInfo {
                    name: "qwen3-32b.gguf".into(),
                    size_bytes: Some(123),
                    loaded: true
                },
                ModelInfo {
                    name: "other".into(),
                    size_bytes: None,
                    loaded: true
                },
            ]
        );
    }

    #[tokio::test]
    async fn list_models_maps_failures() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/models"))
            .respond_with(ResponseTemplate::new(404).set_body_string("x"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"nope": 1})))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        assert!(matches!(
            b.list_models().await,
            Err(BackendError::Status { status: 404, .. })
        ));
        assert!(matches!(
            b.list_models().await,
            Err(BackendError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn connection_refused_is_unreachable() {
        let b = backend(&dead_url());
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
    }

    #[tokio::test]
    async fn load_and_unload_are_no_ops() {
        // Nothing listens here; a no-op must not try to connect.
        let b = backend(&dead_url());
        b.load(Some(Duration::from_secs(5))).await.unwrap();
        b.unload().await.unwrap();
    }

    async fn props_mock(props: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/props"))
            .respond_with(ResponseTemplate::new(200).set_body_json(props))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn served_context_reads_n_ctx_at_the_top_level() {
        let server = props_mock(json!({"n_ctx": 16384, "total_slots": 1})).await;
        assert_eq!(
            backend(&server.uri()).served_context().await.unwrap(),
            Some(16384)
        );
    }

    #[tokio::test]
    async fn served_context_reads_n_ctx_under_default_generation_settings() {
        let server = props_mock(json!({"default_generation_settings": {"n_ctx": 8192}})).await;
        assert_eq!(
            backend(&server.uri()).served_context().await.unwrap(),
            Some(8192)
        );
    }

    #[tokio::test]
    async fn served_context_divides_a_top_level_n_ctx_among_the_servers_slots() {
        let server = props_mock(json!({"n_ctx": 32768, "total_slots": 4})).await;
        assert_eq!(
            backend(&server.uri()).served_context().await.unwrap(),
            Some(8192)
        );
    }

    #[tokio::test]
    async fn served_context_uses_default_generation_settings_n_ctx_as_is() {
        let server = props_mock(json!({
            "default_generation_settings": {"n_ctx": 8192},
            "total_slots": 4
        }))
        .await;
        assert_eq!(
            backend(&server.uri()).served_context().await.unwrap(),
            Some(8192)
        );
    }

    #[tokio::test]
    async fn served_context_is_none_without_n_ctx_or_props() {
        let server = props_mock(json!({"total_slots": 2})).await;
        assert_eq!(backend(&server.uri()).served_context().await.unwrap(), None);
        let server = MockServer::start().await; // no /props: 404
        assert_eq!(backend(&server.uri()).served_context().await.unwrap(), None);
    }

    /// The bearer header on every request of `reqs`: PATH's value, or none.
    fn assert_bearer(reqs: &[wiremock::Request], expect: bool) {
        let want = format!("Bearer {}", std::env::var("PATH").unwrap());
        for r in reqs {
            let got = r
                .headers
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_owned());
            if expect {
                assert_eq!(got.as_deref(), Some(want.as_str()), "{}", r.url);
            } else {
                assert_eq!(got, None, "{}", r.url);
            }
        }
    }

    #[tokio::test]
    async fn api_key_env_sends_a_bearer_on_gets_and_posts() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"type": "message", "models": [], "data": []})),
            )
            .mount(&server)
            .await;
        // PATH is always set; the key is its value.
        let b = backend(&server.uri()).with_api_key_env(Some("PATH".into()));
        let _ = b.health().await;
        let _ = b.messages(json!({"messages": [], "max_tokens": 1})).await;
        let reqs = server.received_requests().await.unwrap();
        assert!(reqs.iter().any(|r| r.method.as_str() == "GET"));
        assert!(reqs.iter().any(|r| r.method.as_str() == "POST"));
        assert_bearer(&reqs, true);
        server.reset().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"type": "message", "models": [], "data": []})),
            )
            .mount(&server)
            .await;
        let b = backend(&server.uri()).with_api_key_env(Some("TURBID_TEST_NO_SUCH_KEY_VAR".into()));
        let _ = b.health().await;
        let _ = b.messages(json!({"messages": [], "max_tokens": 1})).await;
        assert_bearer(&server.received_requests().await.unwrap(), false);
    }
}
