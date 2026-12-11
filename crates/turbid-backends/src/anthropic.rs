//! The Anthropic upstream for `claude:` targets in API-key mode (ADR-006).
//!
//! Requests go to `<upstream>/v1/messages` with the API key in `x-api-key`. The incoming
//! request's credential (`authorization`, `x-api-key`) is never forwarded: only
//! `anthropic-version` and the headers in [`FORWARDED_REQUEST_HEADERS`] are. Bodies are
//! forwarded as given, and error responses come back as they are, since Anthropic's errors
//! already have the shape Claude Code expects.

use crate::backend::{
    ANTHROPIC_VERSION, Backend, BackendError, Capabilities, Health, ModelInfo, RawResponse,
    byte_stream, pick_headers, read_json, send,
};
use serde_json::Value;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The environment variable the API key is read from by default (`proxy.api_key_env`).
pub const DEFAULT_KEY_ENV: &str = "ANTHROPIC_API_KEY";

/// Incoming request headers forwarded upstream (lowercase). Everything else is dropped.
pub const FORWARDED_REQUEST_HEADERS: &[&str] = &[
    "anthropic-beta",
    "x-claude-code-session-id",
    "x-claude-code-request-class",
    "x-claude-code-agent-type",
];

/// How long a health answer is reused.
const HEALTH_TTL: Duration = Duration::from_secs(60);

/// Response headers passed back to Claude Code (lowercase names or prefixes).
fn forwarded_response_header(name: &str) -> bool {
    matches!(name, "content-type" | "request-id" | "retry-after")
        || name.starts_with("anthropic-ratelimit-")
}

/// The newest model id of Claude `family` (`haiku`, `sonnet` or `opus`) in `ids`, a list as
/// `GET /v1/models` returns it (newest first): the first `claude-` id with `family` as one of
/// its `-`-separated parts.
pub fn newest_of_family(ids: &[String], family: &str) -> Option<String> {
    ids.iter()
        .find(|id| {
            let id = id.to_ascii_lowercase();
            id.starts_with("claude-") && id.split('-').any(|part| part == family)
        })
        .cloned()
}

pub struct AnthropicBackend {
    pub name: String,
    pub upstream: String,
    api_key: String,
    http: reqwest::Client,
    health_cache: Mutex<Option<(Instant, Health)>>,
}

impl std::fmt::Debug for AnthropicBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicBackend")
            .field("name", &self.name)
            .field("upstream", &self.upstream)
            .field("api_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl AnthropicBackend {
    pub fn new(name: &str, upstream: &str, api_key: String) -> anyhow::Result<Self> {
        Ok(Self {
            name: name.to_owned(),
            upstream: crate::backend::trim_url(upstream).to_owned(),
            api_key,
            http: crate::backend::http_client()?,
            health_cache: Mutex::new(None),
        })
    }

    /// [`Self::new`] with the key read from the environment variable `env`.
    pub fn from_env(name: &str, upstream: &str, env: &str) -> anyhow::Result<Self> {
        let key = std::env::var(env).ok().filter(|k| !k.trim().is_empty());
        let Some(key) = key else {
            anyhow::bail!("set {env} (or proxy.api_key_env) to use API-key mode");
        };
        Self::new(name, upstream, key)
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.upstream)
    }

    /// A request carrying the API key, `anthropic-version` (the incoming one, else
    /// 2023-06-01) and the allowed incoming headers.
    fn request(
        &self,
        req: reqwest::RequestBuilder,
        incoming: &[(String, String)],
    ) -> reqwest::RequestBuilder {
        let version = incoming
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-version"))
            .map_or(ANTHROPIC_VERSION, |(_, v)| v.as_str());
        let mut req = req
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", version);
        for (k, v) in incoming {
            let lower = k.to_ascii_lowercase();
            if FORWARDED_REQUEST_HEADERS.contains(&lower.as_str()) {
                req = req.header(lower, v);
            }
        }
        req
    }

    fn json_post(
        &self,
        path: &str,
        body: &Value,
        incoming: &[(String, String)],
    ) -> reqwest::RequestBuilder {
        self.request(self.http.post(self.endpoint(path)), incoming)
            .header("content-type", "application/json")
            .body(body.to_string())
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[async_trait::async_trait]
impl Backend for AnthropicBackend {
    fn name(&self) -> &str {
        &self.name
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            count_tokens: true,
            tool_choice: true,
            cache_control: true,
            thinking: true,
            max_context: None,
            slots: 1,
        }
    }
    /// A GET of the upstream root with the key; any answer below 500 counts as healthy.
    /// Answers are reused for 60 s.
    async fn health(&self) -> Result<Health, BackendError> {
        if let Some((at, h)) = lock(&self.health_cache).as_ref()
            && at.elapsed() < HEALTH_TTL
        {
            return Ok(h.clone());
        }
        let url = self.endpoint("/");
        let resp = send(self.request(self.http.get(&url), &[]), &self.name, &url).await?;
        let status = resp.status().as_u16();
        let h = Health {
            ok: status < 500,
            version: None,
            detail: (status >= 500).then(|| format!("Anthropic answered {status}")),
        };
        *lock(&self.health_cache) = Some((Instant::now(), h.clone()));
        Ok(h)
    }
    async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError> {
        let url = self.endpoint("/v1/models");
        let v = read_json(
            send(self.request(self.http.get(&url), &[]), &self.name, &url).await?,
            None,
        )
        .await?;
        let data = v
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| BackendError::Invalid("expected a `data` array".to_owned()))?;
        Ok(data
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str))
            .map(|id| ModelInfo {
                name: id.to_owned(),
                size_bytes: None,
                loaded: true,
            })
            .collect())
    }
    async fn messages(&self, mut body: Value) -> Result<Value, BackendError> {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("stream".into(), Value::Bool(false));
        }
        let url = self.endpoint("/v1/messages");
        let resp = send(self.json_post("/v1/messages", &body, &[]), &self.name, &url).await?;
        read_json(resp, None).await
    }
    /// Forwards `body` unchanged. Any status comes back as a [`RawResponse`] with its body
    /// untouched; only a transport failure is an error.
    async fn messages_raw(
        &self,
        body: Value,
        headers: &[(String, String)],
    ) -> Result<RawResponse, BackendError> {
        let url = self.endpoint("/v1/messages");
        let resp = send(
            self.json_post("/v1/messages", &body, headers),
            &self.name,
            &url,
        )
        .await?;
        Ok(RawResponse {
            status: resp.status().as_u16(),
            headers: pick_headers(resp.headers(), forwarded_response_header),
            body: byte_stream(resp),
        })
    }
    async fn count_tokens(&self, body: Value) -> Result<Option<u32>, BackendError> {
        let url = self.endpoint("/v1/messages/count_tokens");
        let resp = send(
            self.json_post("/v1/messages/count_tokens", &body, &[]),
            &self.name,
            &url,
        )
        .await?;
        let v = read_json(resp, None).await?;
        v.get("input_tokens")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| BackendError::Invalid("expected `input_tokens`".to_owned()))
    }
    /// No-op: nothing to load upstream.
    async fn load(&self, _keep_alive: Option<Duration>) -> Result<(), BackendError> {
        Ok(())
    }
    /// No-op: nothing to unload upstream.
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

    fn backend(url: &str) -> AnthropicBackend {
        AnthropicBackend::new("claude", url, "sk-test-key".into()).unwrap()
    }

    fn incoming() -> Vec<(String, String)> {
        [
            ("Authorization", "Bearer run-token"),
            ("x-api-key", "incoming-key"),
            ("cookie", "c=1"),
            ("anthropic-version", "2023-06-01"),
            ("Anthropic-Beta", "prompt-caching-2024-07-31"),
            ("x-claude-code-session-id", "sess-1"),
            ("x-claude-code-request-class", "main"),
            ("x-claude-code-something-new", "nope"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
    }

    const SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    #[tokio::test]
    async fn messages_raw_forwards_the_body_and_allowed_headers_only() {
        let server = MockServer::start().await;
        let body = json!({"model": "claude-sonnet-4-5", "stream": true, "max_tokens": 5,
            "tool_choice": {"type": "auto"},
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]}]});
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "sk-test-key"))
            .and(header("anthropic-version", "2023-06-01"))
            .and(body_json(&body))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("request-id", "req_1")
                    .insert_header("anthropic-ratelimit-tokens-remaining", "1000")
                    .insert_header("set-cookie", "x=1")
                    .set_body_raw(SSE, "text/event-stream"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let raw = backend(&format!("{}/", server.uri()))
            .messages_raw(body.clone(), &incoming())
            .await
            .unwrap();
        assert_eq!(raw.status, 200);
        assert_eq!(raw.header("content-type"), Some("text/event-stream"));
        assert_eq!(raw.header("request-id"), Some("req_1"));
        assert_eq!(
            raw.header("anthropic-ratelimit-tokens-remaining"),
            Some("1000")
        );
        assert_eq!(raw.header("set-cookie"), None);
        assert_eq!(&raw.collect().await.unwrap()[..], SSE.as_bytes());

        let reqs = server.received_requests().await.unwrap();
        let h = &reqs[0].headers;
        assert!(h.get("authorization").is_none(), "{h:?}");
        assert!(h.get("cookie").is_none());
        assert_eq!(h.get("x-api-key").unwrap(), "sk-test-key");
        assert_eq!(
            h.get("anthropic-beta").unwrap(),
            "prompt-caching-2024-07-31"
        );
        assert_eq!(h.get("x-claude-code-session-id").unwrap(), "sess-1");
        assert_eq!(h.get("x-claude-code-request-class").unwrap(), "main");
        assert!(h.get("x-claude-code-something-new").is_none());
    }

    #[tokio::test]
    async fn anthropic_version_defaults_and_follows_the_incoming_one() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        b.messages_raw(json!({}), &[]).await.unwrap();
        b.messages_raw(
            json!({}),
            &[("Anthropic-Version".into(), "2099-01-01".into())],
        )
        .await
        .unwrap();
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(
            reqs[0].headers.get("anthropic-version").unwrap(),
            "2023-06-01"
        );
        assert_eq!(
            reqs[1].headers.get("anthropic-version").unwrap(),
            "2099-01-01"
        );
    }

    #[tokio::test]
    async fn upstream_errors_come_back_untouched() {
        let server = MockServer::start().await;
        let err = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "Number of request tokens has exceeded your per-minute rate limit"}});
        Mock::given(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "7")
                    .set_body_json(&err),
            )
            .mount(&server)
            .await;
        let raw = backend(&server.uri())
            .messages_raw(json!({"stream": true}), &[])
            .await
            .unwrap();
        assert_eq!(raw.status, 429);
        assert_eq!(raw.header("retry-after"), Some("7"));
        let bytes = raw.collect().await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), err);
    }

    #[tokio::test]
    async fn unreachable_upstream_is_an_error() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        let b = backend(&url);
        assert!(matches!(
            b.messages_raw(json!({}), &[]).await,
            Err(BackendError::Unreachable(_))
        ));
        assert!(matches!(
            b.health().await,
            Err(BackendError::Unreachable(_))
        ));
    }

    #[tokio::test]
    async fn count_tokens_posts_to_the_upstream() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages/count_tokens"))
            .and(header("x-api-key", "sk-test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 42})))
            .expect(1)
            .mount(&server)
            .await;
        let n = backend(&server.uri())
            .count_tokens(json!({"model": "claude-haiku-4-5", "messages": []}))
            .await
            .unwrap();
        assert_eq!(n, Some(42));
    }

    #[tokio::test]
    async fn messages_is_non_streaming_and_maps_errors() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages"))
            .and(body_json(
                json!({"model": "m", "stream": false, "messages": []}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "message"})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(500).set_body_string("down"))
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        let out = b
            .messages(json!({"model": "m", "stream": true, "messages": []}))
            .await
            .unwrap();
        assert_eq!(out, json!({"type": "message"}));
        assert!(matches!(
            b.messages(json!({})).await,
            Err(BackendError::Status { status: 500, .. })
        ));
    }

    #[tokio::test]
    async fn health_is_cached_for_a_minute() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .and(header("x-api-key", "sk-test-key"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let b = backend(&server.uri());
        let h = b.health().await.unwrap();
        assert!(h.ok);
        assert_eq!(b.health().await.unwrap(), h);
    }

    #[tokio::test]
    async fn a_5xx_root_is_unhealthy() {
        let server = MockServer::start().await;
        Mock::given(path("/"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let h = backend(&server.uri()).health().await.unwrap();
        assert!(!h.ok);
        assert_eq!(h.detail.as_deref(), Some("Anthropic answered 503"));
    }

    #[test]
    fn newest_of_family_takes_the_first_listed_id_of_the_family() {
        let ids: Vec<String> = [
            "claude-sonnet-4-6",
            "claude-opus-4-7-20261001",
            "claude-opus-4-5-20251101",
            "claude-3-5-haiku-20241022",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            newest_of_family(&ids, "opus").as_deref(),
            Some("claude-opus-4-7-20261001")
        );
        assert_eq!(
            newest_of_family(&ids, "sonnet").as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(
            newest_of_family(&ids, "haiku").as_deref(),
            Some("claude-3-5-haiku-20241022")
        );
        assert_eq!(newest_of_family(&ids, "mythos"), None);
        assert_eq!(newest_of_family(&["haiku-like".into()], "haiku"), None);
    }

    #[tokio::test]
    async fn list_models_reads_ids() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"data": [{"id": "claude-opus-4-5"}, {"id": "claude-haiku-4-5"}]}),
            ))
            .mount(&server)
            .await;
        let names: Vec<String> = backend(&server.uri())
            .list_models()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, ["claude-opus-4-5", "claude-haiku-4-5"]);
    }

    #[test]
    fn debug_never_shows_the_key() {
        let b = backend("http://127.0.0.1:1");
        let d = format!("{b:?}");
        assert!(!d.contains("sk-test-key"), "{d}");
        assert!(d.contains("<redacted>"));
    }

    #[test]
    fn from_env_requires_a_non_empty_key() {
        let err = AnthropicBackend::from_env(
            "c",
            "https://api.anthropic.com",
            "TURBID_TEST_NO_SUCH_KEY_VAR",
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "set TURBID_TEST_NO_SUCH_KEY_VAR (or proxy.api_key_env) to use API-key mode"
        );
    }
}
