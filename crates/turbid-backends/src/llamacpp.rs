//! llama.cpp `llama-server` adapter: `/v1/messages`, `/v1/models`, `/health`.
//! Implemented by plan task T4.

use crate::backend::{
    ANTHROPIC_VERSION, Backend, BackendError, Capabilities, Health, ModelInfo, prepare_messages,
    read_json, send,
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
        })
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
        let resp = send(self.http.get(&url), &self.name, &url).await?;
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
            send(self.http.get(&url), &self.name, &url).await?,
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
            .http
            .post(&url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body);
        read_json(send(req, &self.name, &url).await?, self.context).await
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
}
