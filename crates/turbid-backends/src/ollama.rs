//! Ollama adapter: `/v1/messages`, `/api/tags`, `/api/ps`, `/api/generate` keep_alive,
//! `/api/version`. M2 adds `messages_raw`, passing streams through.

use crate::backend::{
    ANTHROPIC_VERSION, Backend, BackendError, Capabilities, Health, ModelInfo, RawResponse,
    prepare_messages, prepare_raw, raw_local, read_json, send,
};
use serde_json::{Value, json};
use std::time::Duration;

pub struct OllamaBackend {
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

impl OllamaBackend {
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

    async fn get(&self, path: &str) -> Result<Value, BackendError> {
        let url = self.endpoint(path);
        let resp = send(self.http_get(&url), &self.name, &url).await?;
        read_json(resp, self.context).await
    }

    /// POST `/api/generate` with an empty prompt: loads the model, or unloads it with
    /// `keep_alive: 0`. It never sends `options.num_ctx`: Ollama reloads a model whose
    /// options differ from the next request's, and `/v1/messages` carries none, so a
    /// `num_ctx` set here is dropped by the first Messages request (8192 fell to 4096 in CI).
    /// The model is loaded at the window the server itself serves (the Modelfile's
    /// `PARAMETER num_ctx`, else `OLLAMA_CONTEXT_LENGTH`, else Ollama's default), the same
    /// window every later request gets.
    async fn generate(&self, keep_alive: Option<Value>) -> Result<(), BackendError> {
        let model = self.model.as_deref().ok_or_else(|| {
            BackendError::Invalid(format!(
                "backend {} has no model configured; set backends.{}.model",
                self.name, self.name
            ))
        })?;
        let mut body = json!({"model": model, "prompt": "", "stream": false});
        if let Some(k) = keep_alive {
            body["keep_alive"] = k;
        }
        let url = self.endpoint("/api/generate");
        let resp = send(self.http_post(&url).json(&body), &self.name, &url).await?;
        read_json(resp, self.context).await?;
        Ok(())
    }
}

/// Claude models think only when a request asks; Qwen3 and other thinking models on
/// Ollama think by default and can spend a small `max_tokens` (titles, probes) entirely on
/// thinking. A request without `thinking` therefore gets `{"type": "disabled"}`, which Ollama
/// maps to the model's lowest level when it cannot turn thinking off.
fn thinking_off_unless_asked(mut body: Value) -> Value {
    if let Some(obj) = body.as_object_mut() {
        obj.entry("thinking")
            .or_insert_with(|| serde_json::json!({"type": "disabled"}));
    }
    body
}

/// Whether `model` runs on Ollama's cloud rather than the local runner (its window is never
/// in `/api/ps`).
pub use turbid_core::config::is_cloud;

/// `name` with Ollama's implied `:latest` tag added when it has no tag (a `:` after the
/// last `/`, so a registry port is not mistaken for a tag).
pub fn with_tag(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    if base.contains(':') {
        name.to_owned()
    } else {
        format!("{name}:latest")
    }
}

fn models(v: &Value) -> Result<&Vec<Value>, BackendError> {
    v.get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| BackendError::Invalid("expected a `models` array".to_owned()))
}

#[async_trait::async_trait]
impl Backend for OllamaBackend {
    fn name(&self) -> &str {
        &self.name
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            count_tokens: false,
            tool_choice: false,
            cache_control: false,
            thinking: true,
            max_context: self.context,
            slots: self.slots,
        }
    }
    async fn health(&self) -> Result<Health, BackendError> {
        let v = self.get("/api/version").await?;
        Ok(Health {
            ok: true,
            version: v.get("version").and_then(Value::as_str).map(str::to_owned),
            detail: None,
        })
    }
    async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError> {
        let tags = self.get("/api/tags").await?;
        let ps = self.get("/api/ps").await?;
        let loaded: Vec<&str> = models(&ps)?
            .iter()
            .filter_map(|m| m.get("name").and_then(Value::as_str))
            .collect();
        models(&tags)?
            .iter()
            .map(|m| {
                let name = m
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BackendError::Invalid("a model has no `name`".to_owned()))?;
                Ok(ModelInfo {
                    name: name.to_owned(),
                    size_bytes: m.get("size").and_then(Value::as_u64),
                    loaded: loaded.contains(&name),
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
        let body = prepare_raw(
            thinking_off_unless_asked(body),
            self.model.as_deref(),
            Some(4096),
            &self.capabilities(),
        )?;
        let url = self.endpoint("/v1/messages");
        let req = self
            .http_post(&url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
        raw_local(send(req, &self.name, &url).await?, self.context).await
    }
    async fn load(&self, keep_alive: Option<Duration>) -> Result<(), BackendError> {
        self.generate(keep_alive.map(|d| Value::String(format!("{}s", d.as_secs()))))
            .await
    }
    async fn unload(&self) -> Result<(), BackendError> {
        self.generate(Some(json!(0))).await
    }
    /// `context_length` of the configured model's entry in `/api/ps`, matched by `name` or
    /// `model` with an implied `:latest` tag. `None` when the model is not loaded, the field
    /// is absent, no model is configured, or the model ends in `:cloud` (served by Ollama's
    /// cloud, not the local runner; `/api/ps` is not asked).
    async fn served_context(&self) -> Result<Option<u32>, BackendError> {
        let Some(model) = self.model.as_deref() else {
            return Ok(None);
        };
        if is_cloud(model) {
            return Ok(None);
        }
        let want = with_tag(model);
        let ps = self.get("/api/ps").await?;
        Ok(models(&ps)?
            .iter()
            .find(|m| {
                ["name", "model"].iter().any(|k| {
                    m.get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|n| with_tag(n) == want)
                })
            })
            // qe writes it under `details`.
            .and_then(|m| {
                m.get("context_length")
                    .or_else(|| m.pointer("/details/context_length"))
            })
            .and_then(Value::as_u64)
            .and_then(|c| u32::try_from(c).ok()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn backend(url: &str) -> OllamaBackend {
        OllamaBackend::new("qwen8b", url, Some("qwen3:8b".into()), Some(8192), 1).unwrap()
    }

    /// A local URL nothing listens on: bind an ephemeral port, then release it.
    fn dead_url() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        format!("http://127.0.0.1:{port}")
    }

    #[tokio::test]
    async fn messages_fills_defaults_strips_and_posts() {
        let server = MockServer::start().await;
        let reply = json!({"type": "message", "content": [{"type": "text", "text": "ok"}]});
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("anthropic-version", "2023-06-01"))
            .and(body_json(json!({
                "model": "qwen3:8b",
                "max_tokens": 4096,
                "stream": false,
                "thinking": {"type": "enabled", "budget_tokens": 10},
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(&reply))
            .expect(1)
            .mount(&server)
            .await;
        let out = backend(&server.uri())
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
        assert_eq!(out, reply);
    }

    #[tokio::test]
    async fn messages_keeps_given_model_and_max_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(body_json(
                json!({"model": "other", "max_tokens": 10, "stream": false,
                    "thinking": {"type": "disabled"}, "messages": []}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        backend(&server.uri())
            .messages(json!({"model": "other", "max_tokens": 10, "messages": []}))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn messages_maps_failures() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": "input length exceeds context length"}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        let body = json!({"messages": []});
        match b.messages(body.clone()).await {
            Err(BackendError::Status { status: 500, body }) => assert_eq!(body, "boom"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            b.messages(body.clone()).await,
            Err(BackendError::ContextExceeded {
                tokens: 8193,
                limit: 8192
            })
        ));
        assert!(matches!(
            b.messages(body).await,
            Err(BackendError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn connection_refused_is_unreachable_on_every_endpoint() {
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
        assert!(matches!(
            b.load(None).await,
            Err(BackendError::Unreachable(_))
        ));
        assert!(matches!(
            b.unload().await,
            Err(BackendError::Unreachable(_))
        ));
    }

    #[tokio::test]
    async fn health_reads_version() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/version"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.12.3"})))
            .mount(&server)
            .await;
        let h = backend(&format!("{}/", server.uri()))
            .health()
            .await
            .unwrap();
        assert_eq!(
            h,
            Health {
                ok: true,
                version: Some("0.12.3".into()),
                detail: None
            }
        );
    }

    #[tokio::test]
    async fn health_maps_status_and_invalid() {
        let server = MockServer::start().await;
        Mock::given(path("/api/version"))
            .respond_with(ResponseTemplate::new(502).set_body_string("bad gateway"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/api/version"))
            .respond_with(ResponseTemplate::new(200).set_body_string("nope"))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        assert!(matches!(
            b.health().await,
            Err(BackendError::Status { status: 502, .. })
        ));
        assert!(matches!(b.health().await, Err(BackendError::Invalid(_))));
    }

    #[tokio::test]
    async fn list_models_merges_tags_and_ps() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
                {"name": "qwen3:8b", "size": 5200000000u64},
                {"name": "llama3.2:3b", "size": 2000000000u64}
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
                {"name": "qwen3:8b", "size": 6000000000u64}
            ]})))
            .mount(&server)
            .await;
        let models = backend(&server.uri()).list_models().await.unwrap();
        assert_eq!(
            models,
            vec![
                ModelInfo {
                    name: "qwen3:8b".into(),
                    size_bytes: Some(5200000000),
                    loaded: true
                },
                ModelInfo {
                    name: "llama3.2:3b".into(),
                    size_bytes: Some(2000000000),
                    loaded: false
                },
            ]
        );
    }

    #[tokio::test]
    async fn list_models_maps_failures() {
        let server = MockServer::start().await;
        Mock::given(path("/api/tags"))
            .respond_with(ResponseTemplate::new(500).set_body_string("x"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_string("x"))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        assert!(matches!(
            b.list_models().await,
            Err(BackendError::Status { status: 500, .. })
        ));
        assert!(matches!(
            b.list_models().await,
            Err(BackendError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn load_and_unload_post_generate_with_keep_alive() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/generate"))
            .and(body_json(json!({
                "model": "qwen3:8b", "prompt": "", "stream": false,
                "keep_alive": "300s"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"done": true})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/generate"))
            .and(body_json(json!({
                "model": "qwen3:8b", "prompt": "", "stream": false
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"done": true})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/generate"))
            .and(body_json(json!({
                "model": "qwen3:8b", "prompt": "", "stream": false,
                "keep_alive": 0
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"done": true})))
            .expect(1)
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        b.load(Some(Duration::from_secs(300))).await.unwrap();
        b.load(None).await.unwrap();
        b.unload().await.unwrap();
    }

    const SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    #[tokio::test]
    async fn thinking_is_off_unless_the_request_asks_for_it() {
        // Claude models do not think unless asked; Qwen3 on Ollama thinks by default and
        // spends a small max_tokens (titles, probes) on thinking, leaving an empty answer.
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .and(body_json(json!({
                "model": "qwen3:8b", "max_tokens": 64, "stream": true,
                "thinking": {"type": "disabled"}, "messages": []
            })))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SSE, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages"))
            .and(body_json(json!({
                "model": "qwen3:8b", "max_tokens": 64, "stream": false,
                "thinking": {"type": "disabled"}, "messages": []
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "message"})))
            .expect(1)
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        let raw = b
            .messages_raw(
                json!({"max_tokens": 64, "stream": true, "messages": []}),
                &[],
            )
            .await
            .unwrap();
        assert_eq!(raw.status, 200);
        b.messages(json!({"max_tokens": 64, "messages": []}))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn messages_raw_keeps_stream_and_passes_bytes_through() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("anthropic-version", "2023-06-01"))
            .and(body_json(json!({
                "model": "qwen3:8b",
                "max_tokens": 4096,
                "stream": true,
                "thinking": {"type": "enabled", "budget_tokens": 10},
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SSE, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        let raw = backend(&server.uri())
            .messages_raw(
                json!({
                    "stream": true,
                    "tool_choice": {"type": "any"},
                    "thinking": {"type": "enabled", "budget_tokens": 10},
                    "messages": [{"role": "user", "content": [
                        {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}
                    ]}]
                }),
                &[("authorization".into(), "Bearer t".into())],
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
        assert!(reqs[0].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn messages_raw_without_stream_leaves_it_unset() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .and(body_json(json!({"model": "qwen3:8b", "max_tokens": 4096,
                    "thinking": {"type": "disabled"}, "messages": []})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "message"})))
            .expect(1)
            .mount(&server)
            .await;
        let raw = backend(&server.uri())
            .messages_raw(json!({"messages": []}), &[])
            .await
            .unwrap();
        assert_eq!(raw.header("content-type"), Some("application/json"));
    }

    #[tokio::test]
    async fn messages_raw_maps_error_statuses() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": "input length exceeds context length"}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        assert!(matches!(
            b.messages_raw(json!({"stream": true}), &[]).await,
            Err(BackendError::ContextExceeded {
                tokens: 8193,
                limit: 8192
            })
        ));
        assert!(matches!(
            b.messages_raw(json!({"stream": true}), &[]).await,
            Err(BackendError::Status { status: 500, .. })
        ));
        assert!(matches!(
            backend(&dead_url()).messages_raw(json!({}), &[]).await,
            Err(BackendError::Unreachable(_))
        ));
        assert_eq!(b.count_tokens(json!({})).await.unwrap(), None);
    }

    /// A server that sends the response headers and a first chunk, then waits for `go`
    /// before sending the rest.
    async fn held_stream(
        first: &'static str,
        rest: &'static str,
    ) -> (String, tokio::sync::oneshot::Sender<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Read the request: headers, then Content-Length bytes of body.
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = sock.read(&mut buf).await.unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_lowercase();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len: usize = text
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    if req.len() >= end + 4 + len {
                        break;
                    }
                }
            }
            let chunk = |s: &str| format!("{:x}\r\n{s}\r\n", s.len());
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
            sock.write_all(format!("{head}{}", chunk(first)).as_bytes())
                .await
                .unwrap();
            sock.flush().await.unwrap();
            let _ = wait.await;
            sock.write_all(format!("{}0\r\n\r\n", chunk(rest)).as_bytes())
                .await
                .unwrap();
            sock.flush().await.unwrap();
        });
        (url, go)
    }

    #[tokio::test]
    async fn messages_raw_streams_chunks_as_they_arrive() {
        use futures::StreamExt as _;
        let first = "event: message_start\ndata: {}\n\n";
        let rest = "event: message_stop\ndata: {}\n\n";
        let (url, go) = held_stream(first, rest).await;
        let mut raw = backend(&url)
            .messages_raw(json!({"stream": true, "messages": []}), &[])
            .await
            .unwrap();
        // The first chunk arrives while the server still holds the rest back.
        let got = tokio::time::timeout(Duration::from_secs(5), raw.body.next())
            .await
            .expect("first chunk was buffered")
            .unwrap()
            .unwrap();
        assert_eq!(&got[..], first.as_bytes());
        go.send(()).unwrap();
        let mut tail = Vec::new();
        while let Some(c) = raw.body.next().await {
            tail.extend_from_slice(&c.unwrap());
        }
        assert_eq!(tail, rest.as_bytes());
    }

    #[tokio::test]
    async fn load_maps_status() {
        let server = MockServer::start().await;
        Mock::given(path("/api/generate"))
            .respond_with(ResponseTemplate::new(404).set_body_string("model not found"))
            .mount(&server)
            .await;
        assert!(matches!(
            backend(&server.uri()).load(None).await,
            Err(BackendError::Status { status: 404, .. })
        ));
    }

    async fn ps_mock(models: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": models})))
            .mount(&server)
            .await;
        server
    }

    fn with_model(url: &str, model: &str) -> OllamaBackend {
        OllamaBackend::new("o", url, Some(model.into()), Some(8192), 1).unwrap()
    }

    #[tokio::test]
    async fn served_context_reads_the_loaded_models_context_length() {
        let server = ps_mock(json!([
            {"name": "other:1b", "model": "other:1b", "context_length": 2048},
            {"name": "qwen3:8b", "model": "qwen3:8b", "context_length": 4096}
        ]))
        .await;
        assert_eq!(
            backend(&server.uri()).served_context().await.unwrap(),
            Some(4096)
        );
    }

    #[tokio::test]
    async fn served_context_is_none_when_the_model_is_not_loaded_or_has_no_length() {
        let server = ps_mock(json!([{"name": "other:1b", "context_length": 2048}])).await;
        assert_eq!(backend(&server.uri()).served_context().await.unwrap(), None);
        let server = ps_mock(json!([{"name": "qwen3:8b"}])).await;
        assert_eq!(backend(&server.uri()).served_context().await.unwrap(), None);
    }

    #[tokio::test]
    async fn served_context_matches_an_implied_latest_tag() {
        let server = ps_mock(json!([{"name": "llama3.2:latest", "context_length": 4096}])).await;
        assert_eq!(
            with_model(&server.uri(), "llama3.2")
                .served_context()
                .await
                .unwrap(),
            Some(4096)
        );
        let server = ps_mock(json!([{"model": "mistral", "context_length": 2048}])).await;
        assert_eq!(
            with_model(&server.uri(), "mistral:latest")
                .served_context()
                .await
                .unwrap(),
            Some(2048)
        );
    }

    #[test]
    fn cloud_models_are_told_apart_by_their_tag() {
        assert!(is_cloud("gpt-oss:cloud"));
        assert!(is_cloud("qwen3-coder:480b-cloud"));
        assert!(!is_cloud("qwen3:8b"));
        assert!(!is_cloud("cloudy"));
        assert!(!is_cloud("richardyoung/qwen3-8b-abliterated:Q4_K_M"));
        assert!(!is_cloud("host:5000/cloud"));
    }

    #[tokio::test]
    async fn served_context_is_none_for_cloud_models_without_asking() {
        let server = MockServer::start().await;
        Mock::given(path("/api/ps"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
                {"name": "gpt-oss:cloud", "context_length": 4096}
            ]})))
            .expect(0)
            .mount(&server)
            .await;
        assert_eq!(
            with_model(&server.uri(), "gpt-oss:cloud")
                .served_context()
                .await
                .unwrap(),
            None
        );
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

    #[tokio::test]
    async fn served_context_reads_qes_details_context_length() {
        let server = ps_mock(json!([
            {"name": "qe", "model": "qe", "details": {"family": "qwen3", "context_length": 40960}}
        ]))
        .await;
        assert_eq!(
            with_model(&server.uri(), "qe")
                .served_context()
                .await
                .unwrap(),
            Some(40960)
        );
    }
}
