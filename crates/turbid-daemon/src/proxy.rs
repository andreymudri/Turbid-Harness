//! The API-key proxy (ADR-002, ADR-006): an Anthropic-compatible HTTP server on a loopback
//! address that Claude Code talks to in API-key mode.
//!
//! Requests must carry a per-run token registered by `turbid run` (`authorization: Bearer
//! <token>` or `x-api-key: <token>`); the incoming credential is never sent upstream. Each
//! `POST /v1/messages` is routed by [`turbid_core::router::decide`]; local targets run
//! through the backend's scheduler and stream back event by event, with `ping` frames every
//! 5 s of silence and the requested model name put back into `message_start`; `claude:`
//! targets go to Anthropic with the API key. A failure before any content was sent falls
//! back to the next candidate; after that the stream ends with an Anthropic `error` event.
//! Errors keep Anthropic's shape. Traces hold metadata only, never prompt or answer text.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, Response, StatusCode};
use axum::routing::post;
use bytes::Bytes;
use futures::channel::mpsc;
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use turbid_backends::backend::{Backend, BackendError, RawResponse};
use turbid_backends::sse::SseParser;
use turbid_core::config::{AuthMode, Config};
use turbid_core::protocol::{Event, TraceRecord, Verdict};
use turbid_core::router::{self, Decision, RouteError, RouteInput};
use turbid_core::types::{RequestClass, Target, TargetKind};

use crate::routing::{View, local_backend, priority, session_id};
use crate::state::{InflightGuard, Shared, lock, now_ms};

/// Silence on a local stream after which a `ping` frame is sent.
pub(crate) const PING_EVERY: Duration = Duration::from_secs(5);
/// Largest request body accepted.
const BODY_LIMIT: usize = 64 * 1024 * 1024;
/// Most bytes of a non-streaming Claude answer kept to read its usage.
const USAGE_SCAN_LIMIT: usize = 4 * 1024 * 1024;

const UNAUTHORIZED: &str = "this proxy accepts only the per-run token `turbid run --api-key` gives Claude Code; start Claude Code through turbid run";

/// Starts the proxy when `auth = "api-key"` and it is not running yet.
pub(crate) fn ensure(shared: &Arc<Shared>) -> anyhow::Result<()> {
    if shared.config().auth != AuthMode::ApiKey {
        return Ok(());
    }
    start(shared).map(|_| ())
}

/// `listen` as a socket address, refusing anything but loopback.
fn loopback(listen: &str) -> anyhow::Result<SocketAddr> {
    let addr: SocketAddr = match listen.strip_prefix("localhost:") {
        Some(port) => {
            let port: u16 = port.parse().with_context(|| {
                format!("proxy.listen {listen} has no valid port; use 127.0.0.1:<port>")
            })?;
            SocketAddr::from(([127, 0, 0, 1], port))
        }
        None => listen.parse().with_context(|| {
            format!("proxy.listen {listen} is not a host:port address; use 127.0.0.1:<port>")
        })?,
    };
    if !addr.ip().is_loopback() {
        anyhow::bail!(
            "proxy.listen {listen} is not a loopback address; the proxy only listens on 127.0.0.1 or ::1"
        );
    }
    Ok(addr)
}

/// Binds `proxy.listen` (loopback only) and serves until the daemon stops. Returns the
/// bound address; a running proxy is left as it is.
pub(crate) fn start(shared: &Arc<Shared>) -> anyhow::Result<SocketAddr> {
    let cfg = shared.config();
    let mut slot = lock(&shared.routing.proxy_addr);
    if let Some(a) = *slot {
        return Ok(a);
    }
    let addr = loopback(&cfg.proxy.listen)?;
    let std_listener = std::net::TcpListener::bind(addr).with_context(|| {
        format!("could not listen on {addr}; another program may use it, change proxy.listen")
    })?;
    std_listener
        .set_nonblocking(true)
        .context("could not set up the proxy socket")?;
    let listener = tokio::net::TcpListener::from_std(std_listener)
        .context("could not set up the proxy socket")?;
    let local = listener
        .local_addr()
        .context("could not read the proxy address")?;
    *slot = Some(local);
    drop(slot);

    let app = Router::new()
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(shared.clone());
    let mut stop = shared.stop.subscribe();
    let s = shared.clone();
    crate::spawn_task(shared, async move {
        let served = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stop.wait_for(|v| *v).await;
            })
            .await;
        if let Err(e) = served {
            tracing::warn!(error = %e, "the proxy stopped");
        }
        *lock(&s.routing.proxy_addr) = None;
    });
    tracing::info!(address = %local, "proxy listening");
    shared.broadcast(Event::ConfigChanged);
    Ok(local)
}

// ---------------------------------------------------------------------------------------
// Anthropic-shaped answers

fn error_json(kind: &str, message: &str) -> Value {
    json!({"type": "error", "error": {"type": kind, "message": message}})
}

fn error_response(status: u16, kind: &str, message: &str) -> Response<Body> {
    let mut r = Response::new(Body::from(error_json(kind, message).to_string()));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if let Ok(v) = "application/json".parse() {
        r.headers_mut().insert("content-type", v);
    }
    r
}

fn json_response(value: &Value) -> Response<Body> {
    let mut r = Response::new(Body::from(value.to_string()));
    if let Ok(v) = "application/json".parse() {
        r.headers_mut().insert("content-type", v);
    }
    r
}

fn sse_frame(event: &str, data: &str) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

fn error_event(kind: &str, message: &str) -> Bytes {
    sse_frame("error", &error_json(kind, message).to_string())
}

async fn not_found() -> Response<Body> {
    error_response(
        404,
        "not_found_error",
        "the turbid proxy serves POST /v1/messages and /v1/messages/count_tokens only",
    )
}

/// An error to send Claude Code, and what the trace records about it.
#[derive(Debug, Clone)]
struct Failure {
    status: u16,
    kind: &'static str,
    message: String,
}

impl Failure {
    fn overloaded(message: String) -> Self {
        Self {
            status: 529,
            kind: "overloaded_error",
            message,
        }
    }
    fn invalid(message: String) -> Self {
        Self {
            status: 400,
            kind: "invalid_request_error",
            message,
        }
    }
}

/// Rewords a local backend error the way Anthropic would put it.
fn reword(name: &str, e: &BackendError) -> Failure {
    match e {
        BackendError::ContextExceeded { .. } => Failure::invalid(e.to_string()),
        BackendError::Status { status, .. } if (400..500).contains(status) => Failure::invalid(
            format!("local model {name} rejected the request (HTTP {status})"),
        ),
        _ => Failure::overloaded(format!("local model {name} is unavailable")),
    }
}

// ---------------------------------------------------------------------------------------
// Request parsing

fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect()
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// `None` unless the request carries a registered per-run token; else the directory that
/// run started in, whose config the request gets.
fn authorized(shared: &Shared, headers: &[(String, String)]) -> Option<Option<String>> {
    let bearer = header(headers, "authorization").and_then(|v| {
        v.strip_prefix("Bearer ")
            .or_else(|| v.strip_prefix("bearer "))
    });
    let token = bearer.or_else(|| header(headers, "x-api-key"))?;
    shared.routing.token_repo(token.trim())
}

fn class_of(headers: &[(String, String)]) -> RequestClass {
    header(headers, "x-claude-code-request-class")
        .and_then(|c| serde_json::from_value(Value::String(c.trim().to_ascii_lowercase())).ok())
        .unwrap_or(RequestClass::Main)
}

/// The text of a request: `system`, message text blocks and `tool_result` contents.
fn body_text(body: &Value) -> Vec<&str> {
    fn blocks<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
        match v {
            Value::String(s) => out.push(s),
            Value::Array(items) => {
                for b in items {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                out.push(t);
                            }
                        }
                        Some("tool_result") => {
                            if let Some(c) = b.get("content") {
                                blocks(c, out);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Some(s) = body.get("system") {
        blocks(s, &mut out);
    }
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if let Some(c) = m.get("content") {
                blocks(c, &mut out);
            }
        }
    }
    out
}

/// `ceil(chars / 4)` over the request text plus the tool schemas.
fn estimate_tokens(body: &Value) -> u64 {
    let mut chars: usize = body_text(body).iter().map(|t| t.chars().count()).sum();
    if let Some(tools) = body.get("tools") {
        chars += tools.to_string().chars().count();
    }
    u64::try_from(chars.div_ceil(4)).unwrap_or(u64::MAX)
}

/// Whether privacy routing applies (`checked`: any config layer of the request turned it
/// on) and the body holds fingerprinted local-only content. An unreadable fingerprint
/// store counts as private, so nothing leaves by mistake.
fn is_private(shared: &Shared, checked: bool, body: &Value) -> bool {
    if !checked {
        return false;
    }
    let text = body_text(body).join("\n");
    match shared
        .routing
        .fingerprints(shared)
        .and_then(|s| s.contains(&text))
    {
        Ok(found) => found.is_some(),
        Err(e) => {
            tracing::warn!(error = %e, "could not check the fingerprints; keeping the request local");
            true
        }
    }
}

/// The model id sent to Anthropic for `target`: the requested one when it is the same
/// family, else the target's (a bare `haiku` uses `proxy.haiku_model` when set).
fn claude_model(cfg: &Config, target: &Target, requested: &str) -> Option<String> {
    if router::alias_from_model(requested) == router::alias_from_model(&target.name) {
        return None;
    }
    Some(match target.name.as_str() {
        "haiku" => cfg
            .proxy
            .haiku_model
            .clone()
            .unwrap_or_else(|| "claude-haiku-4-5".to_owned()),
        "sonnet" => "claude-sonnet-4-5".to_owned(),
        "opus" => "claude-opus-4-1".to_owned(),
        other => other.to_owned(),
    })
}

/// Everything about one proxied request that routing needs.
struct Parsed {
    headers: Vec<(String, String)>,
    body: Value,
    class: RequestClass,
    agent_type: Option<String>,
    session: Option<String>,
    model: String,
    private: bool,
    cfg: Config,
}

fn parse(shared: &Shared, headers: &HeaderMap, raw: &[u8]) -> Result<Parsed, Box<Response<Body>>> {
    let headers = header_pairs(headers);
    let Some(repo_dir) = authorized(shared, &headers) else {
        return Err(Box::new(error_response(
            401,
            "authentication_error",
            UNAUTHORIZED,
        )));
    };
    let body: Value = serde_json::from_slice(raw).map_err(|_| {
        Box::new(error_response(
            400,
            "invalid_request_error",
            "the request body is not valid JSON",
        ))
    })?;
    if !body.is_object() {
        return Err(Box::new(error_response(
            400,
            "invalid_request_error",
            "the request body must be a JSON object",
        )));
    }
    // The config of the repo the run started in: its routes, mode, pin and privacy.
    let resolved = shared.config_for(repo_dir.as_deref()).map_err(|e| {
        tracing::warn!(error = %e, "could not load the run's config");
        Box::new(error_response(
            500,
            "api_error",
            &format!("turbid could not load the config for this run ({e:#}); fix it and retry"),
        ))
    })?;
    let mut cfg = resolved.config.clone();
    // Fail closed: a layer that turned privacy routing on keeps it on for this request.
    cfg.features.privacy_routing = resolved.privacy_checked();
    Ok(Parsed {
        class: class_of(&headers),
        agent_type: header(&headers, "x-claude-code-agent-type").map(str::to_owned),
        session: session_id(&headers, &body),
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        private: is_private(shared, cfg.features.privacy_routing, &body),
        headers,
        body,
        cfg,
    })
}

fn route(shared: &Shared, p: &Parsed) -> Result<Decision, RouteError> {
    let view = View::new(shared, &p.cfg);
    router::decide(
        &p.cfg,
        &RouteInput {
            class: p.class,
            agent_type: p.agent_type.as_deref(),
            session: p.session.as_deref(),
            model: &p.model,
            private: p.private,
        },
        &view,
    )
}

// ---------------------------------------------------------------------------------------
// count_tokens

async fn count_tokens(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response<Body> {
    let p = match parse(&shared, &headers, &raw) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    if let Ok(d) = route(&shared, &p)
        && d.target.kind == TargetKind::Local
        && let Ok((backend, _)) = local_backend(&shared, &p.cfg, &d.target.name)
        && backend.capabilities().count_tokens
    {
        let mut body = p.body.clone();
        set_local_model(&mut body, &p.cfg, &d.target.name);
        match backend.count_tokens(body).await {
            Ok(Some(n)) => return json_response(&json!({"input_tokens": n})),
            Ok(None) => {}
            Err(e) => tracing::debug!(error = %e, "local count_tokens failed"),
        }
    }
    if !p.private
        && let Some(anthropic) = shared.routing.anthropic(&p.cfg)
    {
        match anthropic.count_tokens(p.body.clone()).await {
            Ok(Some(n)) => return json_response(&json!({"input_tokens": n})),
            Ok(None) => {}
            Err(e) => tracing::debug!(error = %e, "Anthropic count_tokens failed"),
        }
    }
    json_response(&json!({"input_tokens": estimate_tokens(&p.body)}))
}

/// Points `body` at local backend `name`'s model (or lets the backend fill it in).
fn set_local_model(body: &mut Value, cfg: &Config, name: &str) {
    if let Some(obj) = body.as_object_mut() {
        match cfg.backends.get(name).and_then(|b| b.model.clone()) {
            Some(m) => {
                obj.insert("model".into(), Value::String(m));
            }
            None => {
                obj.remove("model");
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// messages

/// What the producer task sends the response: the status line first, then body chunks.
enum Out {
    Head {
        status: u16,
        headers: Vec<(String, String)>,
    },
    Chunk(Bytes),
}

async fn messages(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response<Body> {
    let started = Instant::now();
    let p = match parse(&shared, &headers, &raw) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let decision = match route(&shared, &p) {
        Ok(d) => d,
        Err(e) => {
            let (failure, rule) = match &e {
                RouteError::PrivacyBlocked => (Failure::invalid(e.to_string()), "privacy"),
                RouteError::NoTarget { .. } => (Failure::overloaded(e.to_string()), "none"),
            };
            let mut t = trace_base(&p, started);
            t.target = "none".to_owned();
            t.rule = Some(rule.to_owned());
            t.reason = e.to_string();
            t.verdict = Verdict::Failed;
            t.detail = Some(failure.message.clone());
            record(&shared, t);
            return error_response(failure.status, failure.kind, &failure.message);
        }
    };

    let (tx, mut rx) = mpsc::channel::<Out>(32);
    let stream = p.body.get("stream").and_then(Value::as_bool) == Some(true);
    let job = Job {
        shared: shared.clone(),
        p,
        decision,
        started,
        stream,
        sink: Sink {
            tx,
            head_sent: false,
        },
    };
    tokio::spawn(job.run());

    let Some(Out::Head { status, headers }) = rx.next().await else {
        return error_response(
            500,
            "api_error",
            "the turbid proxy failed to answer; this is a turbid bug, please report it",
        );
    };
    let body = rx.filter_map(|o| async move {
        match o {
            Out::Chunk(b) => Some(Ok::<Bytes, Infallible>(b)),
            Out::Head { .. } => None,
        }
    });
    let mut r = Response::new(Body::from_stream(body));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (k, v) in headers {
        if let (Ok(k), Ok(v)) = (
            axum::http::HeaderName::from_bytes(k.as_bytes()),
            axum::http::HeaderValue::from_str(&v),
        ) {
            r.headers_mut().insert(k, v);
        }
    }
    r
}

/// The client went away.
struct Gone;

/// The response side of one request.
struct Sink {
    tx: mpsc::Sender<Out>,
    head_sent: bool,
}

impl Sink {
    async fn head(&mut self, status: u16, headers: Vec<(String, String)>) -> Result<(), Gone> {
        if self.head_sent {
            return Ok(());
        }
        self.head_sent = true;
        self.tx
            .send(Out::Head { status, headers })
            .await
            .map_err(|_| Gone)
    }
    async fn sse_head(&mut self) -> Result<(), Gone> {
        self.head(
            200,
            vec![
                ("content-type".into(), "text/event-stream".into()),
                ("cache-control".into(), "no-cache".into()),
            ],
        )
        .await
    }
    async fn chunk(&mut self, b: Bytes) -> Result<(), Gone> {
        self.tx.send(Out::Chunk(b)).await.map_err(|_| Gone)
    }
    async fn ping(&mut self) -> Result<(), Gone> {
        self.sse_head().await?;
        self.chunk(turbid_backends::sse::ping()).await
    }
    /// Sends `f` as a whole response, or as an `error` event when a stream already began.
    async fn fail(&mut self, f: &Failure) -> Result<(), Gone> {
        if self.head_sent {
            self.chunk(error_event(f.kind, &f.message)).await
        } else {
            self.head(
                f.status,
                vec![("content-type".into(), "application/json".into())],
            )
            .await?;
            self.chunk(Bytes::from(error_json(f.kind, &f.message).to_string()))
                .await
        }
    }
}

/// How one attempt at one target ended.
enum Attempt {
    /// Served; the answer's status (2xx, or an Anthropic error passed through).
    Done {
        status: u16,
    },
    /// Failed before any content reached the client: the next candidate may try.
    Retry(Failure),
    /// Failed after content was sent; the stream was ended with an error event.
    Broken(Failure),
    Gone,
}

#[derive(Default)]
struct Usage {
    tokens_in: u32,
    tokens_out: u32,
    ttft_ms: Option<u32>,
}

fn as_u32(v: Option<&Value>) -> Option<u32> {
    v.and_then(Value::as_u64)
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

impl Usage {
    /// Reads usage and time to first token from one SSE event.
    fn see(&mut self, event: &str, data: &Value, started: Instant) {
        match event {
            "message_start" => {
                if let Some(n) = as_u32(data.pointer("/message/usage/input_tokens")) {
                    self.tokens_in = n;
                }
                if let Some(n) = as_u32(data.pointer("/message/usage/output_tokens")) {
                    self.tokens_out = n;
                }
            }
            "content_block_delta" if self.ttft_ms.is_none() => {
                self.ttft_ms = Some(elapsed_ms(started));
            }
            "message_delta" => {
                if let Some(n) = as_u32(data.pointer("/usage/output_tokens")) {
                    self.tokens_out = n;
                }
                if let Some(n) = as_u32(data.pointer("/usage/input_tokens")) {
                    self.tokens_in = n;
                }
            }
            _ => {}
        }
    }
    fn see_message(&mut self, msg: &Value) {
        if let Some(n) = as_u32(msg.pointer("/usage/input_tokens")) {
            self.tokens_in = n;
        }
        if let Some(n) = as_u32(msg.pointer("/usage/output_tokens")) {
            self.tokens_out = n;
        }
    }
}

fn elapsed_ms(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

struct Job {
    shared: Arc<Shared>,
    p: Parsed,
    decision: Decision,
    started: Instant,
    stream: bool,
    sink: Sink,
}

impl Job {
    async fn run(mut self) {
        let _inflight = InflightGuard::new(&self.shared);
        let mut candidates = vec![self.decision.target.clone()];
        candidates.extend(self.decision.fallbacks.iter().cloned());
        let mut failed: Vec<(Target, Failure)> = Vec::new();
        let mut usage = Usage::default();
        let count = candidates.len();
        for (i, target) in candidates.into_iter().enumerate() {
            let last = i + 1 == count;
            let attempt = match target.kind {
                TargetKind::Local => self.local(&target, &mut usage).await,
                TargetKind::Claude => self.claude(&target, last, &mut usage).await,
            };
            match attempt {
                Attempt::Done { status } => {
                    // A pinned answer says nothing about where the session belongs once
                    // the pin is gone.
                    if (200..300).contains(&status)
                        && self.decision.rule != "pin"
                        && let Some(s) = &self.p.session
                    {
                        self.shared.routing.touch_sticky(s, self.p.class, &target);
                    }
                    let detail = (!(200..300).contains(&status))
                        .then(|| format!("Anthropic answered {status}"));
                    self.finish(&target, &failed, &usage, status, detail);
                    return;
                }
                Attempt::Retry(f) => failed.push((target, f)),
                Attempt::Broken(f) => {
                    failed.push((target.clone(), f.clone()));
                    self.finish_failed(&failed, &usage, Some(target));
                    return;
                }
                Attempt::Gone => {
                    failed.push((
                        target.clone(),
                        Failure::invalid("the client hung up".to_owned()),
                    ));
                    self.finish_failed(&failed, &usage, Some(target));
                    return;
                }
            }
        }
        // Every candidate failed before sending content: report the last failure.
        if let Some((_, f)) = failed.last() {
            let f = f.clone();
            let _ = self.sink.fail(&f).await;
        }
        self.finish_failed(&failed, &usage, None);
    }

    /// Waits for `fut`, sending pings every 5 s of silence when streaming.
    async fn with_pings<F: std::future::Future>(&mut self, fut: F) -> Result<F::Output, Gone> {
        tokio::pin!(fut);
        if !self.stream {
            return Ok(fut.await);
        }
        loop {
            match tokio::time::timeout(PING_EVERY, &mut fut).await {
                Ok(v) => return Ok(v),
                Err(_) => self.sink.ping().await?,
            }
        }
    }

    async fn local(&mut self, target: &Target, usage: &mut Usage) -> Attempt {
        let name = target.name.clone();
        let (backend, scheduler) = match local_backend(&self.shared, &self.p.cfg, &name) {
            Ok(b) => b,
            Err(m) => {
                tracing::warn!(backend = %name, error = %m, "local target not usable");
                return Attempt::Retry(Failure::overloaded(format!(
                    "local model {name} is unavailable"
                )));
            }
        };
        let session = self.p.session.clone();
        let acquire = scheduler.acquire(priority(self.p.class), session.as_deref());
        let permit = match self.with_pings(acquire).await {
            Err(Gone) => return Attempt::Gone,
            Ok(Err(e)) => {
                return Attempt::Retry(Failure::overloaded(format!(
                    "local model {name} is unavailable ({e})"
                )));
            }
            Ok(Ok(p)) => p,
        };
        let mut body = self.p.body.clone();
        set_local_model(&mut body, &self.p.cfg, &name);
        let headers = self.p.headers.clone();
        let call = backend.messages_raw(body, &headers);
        let raw = match self.with_pings(call).await {
            Err(Gone) => return Attempt::Gone,
            Ok(Err(e)) => return Attempt::Retry(reword(&name, &e)),
            Ok(Ok(r)) => r,
        };
        let result = if !(200..300).contains(&raw.status) {
            Attempt::Retry(Failure::overloaded(format!(
                "local model {name} is unavailable"
            )))
        } else if self.stream {
            self.local_stream(&name, raw, usage).await
        } else {
            self.local_json(&name, raw, usage).await
        };
        drop(permit);
        result
    }

    /// Re-frames a local SSE stream event by event, putting the requested model name into
    /// `message_start` and sending pings over silences.
    async fn local_stream(
        &mut self,
        name: &str,
        mut raw: RawResponse,
        usage: &mut Usage,
    ) -> Attempt {
        let mut parser = SseParser::new();
        let mut content_sent = false;
        let mut stopped = false;
        loop {
            let next = match tokio::time::timeout(PING_EVERY, raw.body.next()).await {
                Err(_) => {
                    if self.sink.ping().await.is_err() {
                        return Attempt::Gone;
                    }
                    continue;
                }
                Ok(n) => n,
            };
            let chunk = match next {
                None => break,
                Some(Ok(c)) => c,
                Some(Err(e)) => {
                    let f = reword(name, &e);
                    if !content_sent {
                        return Attempt::Retry(f);
                    }
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
            };
            for ev in parser.push(&chunk) {
                let mut data: Value = serde_json::from_str(&ev.data).unwrap_or(Value::Null);
                if ev.event == "error" {
                    let f = Failure::overloaded(format!("local model {name} is unavailable"));
                    if !content_sent {
                        return Attempt::Retry(f);
                    }
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
                usage.see(&ev.event, &data, self.started);
                let frame = if ev.event == "message_start" && !self.p.model.is_empty() {
                    if let Some(m) = data.get_mut("message").and_then(Value::as_object_mut) {
                        m.insert("model".into(), Value::String(self.p.model.clone()));
                    }
                    sse_frame(&ev.event, &data.to_string())
                } else {
                    sse_frame(&ev.event, &ev.data)
                };
                if ev.event == "message_stop" {
                    stopped = true;
                }
                if ev.event != "ping" {
                    content_sent = true;
                }
                if self.sink.sse_head().await.is_err() || self.sink.chunk(frame).await.is_err() {
                    return Attempt::Gone;
                }
            }
        }
        if stopped {
            return Attempt::Done { status: 200 };
        }
        let f = Failure::overloaded(format!("local model {name} ended its answer early"));
        if !content_sent {
            return Attempt::Retry(f);
        }
        let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
        Attempt::Broken(f)
    }

    /// A whole local JSON answer, with the requested model name put back.
    async fn local_json(&mut self, name: &str, raw: RawResponse, usage: &mut Usage) -> Attempt {
        let bytes = match raw.collect().await {
            Ok(b) => b,
            Err(e) => return Attempt::Retry(reword(name, &e)),
        };
        let Ok(mut msg) = serde_json::from_slice::<Value>(&bytes) else {
            return Attempt::Retry(Failure::overloaded(format!(
                "local model {name} is unavailable"
            )));
        };
        usage.see_message(&msg);
        usage.ttft_ms = Some(elapsed_ms(self.started));
        if !self.p.model.is_empty()
            && let Some(obj) = msg.as_object_mut()
        {
            obj.insert("model".into(), Value::String(self.p.model.clone()));
        }
        let headers = vec![("content-type".into(), "application/json".into())];
        if self.sink.head(200, headers).await.is_err()
            || self.sink.chunk(Bytes::from(msg.to_string())).await.is_err()
        {
            return Attempt::Gone;
        }
        Attempt::Done { status: 200 }
    }

    /// Forwards to Anthropic with the API key. A 429 or 5xx falls back when another
    /// candidate remains; otherwise the answer passes through untouched.
    async fn claude(&mut self, target: &Target, last: bool, usage: &mut Usage) -> Attempt {
        let Some(backend) = self.shared.routing.anthropic(&self.p.cfg) else {
            return Attempt::Retry(Failure::overloaded(format!(
                "{target} needs an Anthropic API key; set {} for the daemon",
                self.p.cfg.proxy.api_key_env
            )));
        };
        let mut body = self.p.body.clone();
        if let Some(m) = claude_model(&self.p.cfg, target, &self.p.model)
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("model".into(), Value::String(m));
        }
        let mut raw = match call_claude(&backend, body, &self.p.headers).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "Anthropic unreachable");
                return Attempt::Retry(Failure::overloaded(
                    "Anthropic could not be reached; check the network".to_owned(),
                ));
            }
        };
        self.shared.routing.update_quota(&raw.headers);
        let status = raw.status;
        if (status == 429 || status >= 500) && !last {
            let _ = raw.collect().await;
            return Attempt::Retry(Failure::overloaded(format!("Anthropic answered {status}")));
        }
        let is_sse = raw
            .header("content-type")
            .is_some_and(|c| c.starts_with("text/event-stream"));
        if self.sink.head_sent && !(200..300).contains(&status) {
            // Pings already began a 200 stream: pass the error on as an event.
            let bytes = raw.collect().await.unwrap_or_default();
            let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let kind = v
                .pointer("/error/type")
                .and_then(Value::as_str)
                .unwrap_or("api_error");
            let message = v
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map_or_else(|| format!("Anthropic answered {status}"), str::to_owned);
            let f = Failure {
                status,
                kind: if kind == "overloaded_error" {
                    "overloaded_error"
                } else {
                    "api_error"
                },
                message,
            };
            let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
            return Attempt::Broken(f);
        }
        let mut parser = SseParser::new();
        // An `error` event a 2xx stream carried, passed on to Claude Code.
        let mut streamed_error: Option<Failure> = None;
        // A 2xx stream is held until its first event that is not a ping: when that is an
        // `error`, the next candidate may still take the request.
        let mut held: Vec<Bytes> = Vec::new();
        if is_sse && (200..300).contains(&status) {
            let mut first: Option<(String, Value)> = None;
            while first.is_none() {
                let Some(chunk) = raw.body.next().await else {
                    break;
                };
                let Ok(chunk) = chunk else {
                    held.clear();
                    break;
                };
                for ev in parser.push(&chunk) {
                    let data: Value = serde_json::from_str(&ev.data).unwrap_or(Value::Null);
                    usage.see(&ev.event, &data, self.started);
                    if first.is_none() && ev.event != "ping" {
                        first = Some((ev.event, data));
                    } else if first.is_some() && ev.event == "error" {
                        streamed_error.get_or_insert_with(|| stream_failure(&data));
                    }
                }
                held.push(chunk);
            }
            match first {
                Some((event, data)) if event == "error" => {
                    let f = stream_failure(&data);
                    if !last {
                        return Attempt::Retry(f);
                    }
                    streamed_error.get_or_insert(f);
                }
                Some(_) => {}
                None => {
                    let f = Failure::overloaded(
                        "Anthropic ended its answer before sending anything".to_owned(),
                    );
                    if !last {
                        return Attempt::Retry(f);
                    }
                    if !self.sink.head_sent {
                        let _ = self.sink.fail(&f).await;
                        return Attempt::Broken(f);
                    }
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
            }
        }
        if self.sink.head(status, raw.headers.clone()).await.is_err() {
            return Attempt::Gone;
        }
        for chunk in held {
            if self.sink.chunk(chunk).await.is_err() {
                return Attempt::Gone;
            }
        }
        let mut kept: Vec<u8> = Vec::new();
        while let Some(chunk) = raw.body.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    let f = Failure::overloaded(format!("the Anthropic stream broke off ({e})"));
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
            };
            if is_sse {
                for ev in parser.push(&chunk) {
                    let data: Value = serde_json::from_str(&ev.data).unwrap_or(Value::Null);
                    usage.see(&ev.event, &data, self.started);
                    if ev.event == "error" {
                        streamed_error.get_or_insert_with(|| stream_failure(&data));
                    }
                }
            } else if kept.len() + chunk.len() <= USAGE_SCAN_LIMIT {
                kept.extend_from_slice(&chunk);
            }
            if self.sink.chunk(chunk).await.is_err() {
                return Attempt::Gone;
            }
        }
        if let Some(f) = streamed_error {
            return Attempt::Broken(f);
        }
        if !is_sse && let Ok(msg) = serde_json::from_slice::<Value>(&kept) {
            usage.see_message(&msg);
            usage.ttft_ms = Some(elapsed_ms(self.started));
        }
        Attempt::Done { status }
    }

    // -- traces --

    fn finish(
        &self,
        served: &Target,
        failed: &[(Target, Failure)],
        usage: &Usage,
        status: u16,
        detail: Option<String>,
    ) {
        let mut t = trace_base(&self.p, self.started);
        t.rule = Some(self.decision.rule.clone());
        t.tokens_in = usage.tokens_in;
        t.tokens_out = usage.tokens_out;
        t.ttft_ms = usage.ttft_ms;
        let ok = (200..300).contains(&status);
        if served.kind == TargetKind::Local && ok {
            let pricing = &self.p.cfg.pricing;
            t.cost_avoided_usd = f64::from(usage.tokens_in) * pricing.reference_input_per_mtok
                / 1e6
                + f64::from(usage.tokens_out) * pricing.reference_output_per_mtok / 1e6;
        }
        let mut reason = self.decision.reason.clone();
        match failed.first() {
            None => {
                t.target = served.to_string();
                t.verdict = if ok { Verdict::Ok } else { Verdict::Failed };
                t.detail = detail;
            }
            Some((first, _)) => {
                for (ft, f) in failed {
                    reason.push_str(&format!("; {ft} failed ({})", f.message));
                }
                reason.push_str(&format!("; fell back to {served}"));
                t.target = first.to_string();
                t.verdict = if ok {
                    Verdict::Escalated
                } else {
                    Verdict::Failed
                };
                t.escalated_to = Some(served.to_string());
                t.detail = Some(
                    failed
                        .iter()
                        .map(|(ft, f)| format!("{ft}: {}", f.message))
                        .collect::<Vec<_>>()
                        .join("; "),
                );
            }
        }
        t.reason = reason;
        record(&self.shared, t);
    }

    fn finish_failed(&self, failed: &[(Target, Failure)], usage: &Usage, last: Option<Target>) {
        let mut t = trace_base(&self.p, self.started);
        t.rule = Some(self.decision.rule.clone());
        t.tokens_in = usage.tokens_in;
        t.tokens_out = usage.tokens_out;
        t.ttft_ms = usage.ttft_ms;
        t.verdict = Verdict::Failed;
        let first = failed
            .first()
            .map(|(t, _)| t.clone())
            .or(last)
            .unwrap_or_else(|| self.decision.target.clone());
        t.target = first.to_string();
        let mut reason = self.decision.reason.clone();
        for (ft, f) in failed {
            reason.push_str(&format!("; {ft} failed ({})", f.message));
        }
        t.reason = reason;
        t.detail = Some(
            failed
                .iter()
                .map(|(ft, f)| format!("{ft}: {}", f.message))
                .collect::<Vec<_>>()
                .join("; "),
        );
        record(&self.shared, t);
    }
}

/// What an Anthropic `error` event inside a stream says, as a failure.
fn stream_failure(data: &Value) -> Failure {
    let kind = data
        .pointer("/error/type")
        .and_then(Value::as_str)
        .unwrap_or("api_error");
    let message = data
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("no message");
    Failure::overloaded(format!("Anthropic sent an error event ({kind}: {message})"))
}

async fn call_claude(
    backend: &Arc<dyn Backend>,
    body: Value,
    headers: &[(String, String)],
) -> Result<RawResponse, BackendError> {
    backend.messages_raw(body, headers).await
}

/// A trace for `p` with no outcome yet. Metadata only.
fn trace_base(p: &Parsed, started: Instant) -> TraceRecord {
    TraceRecord {
        id: uuid::Uuid::new_v4().simple().to_string(),
        ts_ms: now_ms(),
        session: p.session.clone(),
        class: p.class,
        agent_type: p.agent_type.clone(),
        origin: Some("proxy".to_owned()),
        target: String::new(),
        rule: None,
        reason: String::new(),
        tokens_in: 0,
        tokens_out: 0,
        ttft_ms: None,
        duration_ms: elapsed_ms(started),
        verdict: Verdict::Ok,
        detail: None,
        escalated_to: None,
        cost_avoided_usd: 0.0,
    }
}

fn record(shared: &Shared, t: TraceRecord) {
    if let Err(e) = lock(&shared.traces).insert(&t) {
        tracing::warn!(error = %e, "could not write a trace");
    }
    shared.broadcast(Event::Trace(t));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_addresses_are_accepted() {
        assert!(loopback("127.0.0.1:4791").is_ok());
        assert!(loopback("[::1]:4791").is_ok());
        assert_eq!(
            loopback("localhost:4791").unwrap(),
            SocketAddr::from(([127, 0, 0, 1], 4791))
        );
        let e = loopback("0.0.0.0:4791").unwrap_err().to_string();
        assert!(e.contains("loopback"), "{e}");
        assert!(loopback("192.168.1.2:80").is_err());
        assert!(loopback("nonsense").is_err());
    }

    #[test]
    fn body_text_covers_system_text_blocks_and_tool_results() {
        let body = json!({
            "system": [{"type": "text", "text": "sys"}],
            "messages": [
                {"role": "user", "content": "plain"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "said"},
                    {"type": "tool_use", "id": "t", "name": "x", "input": {"secret": "no"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t", "content": [{"type": "text", "text": "result"}]},
                    {"type": "tool_result", "tool_use_id": "u", "content": "flat"}
                ]}
            ]
        });
        assert_eq!(
            body_text(&body),
            vec!["sys", "plain", "said", "result", "flat"]
        );
    }

    #[test]
    fn the_estimate_counts_text_and_tool_schemas() {
        let body = json!({"messages": [{"role": "user", "content": "abcde"}]});
        assert_eq!(estimate_tokens(&body), 2);
        let tools = json!([{"name": "t"}]);
        let with_tools =
            json!({"messages": [{"role": "user", "content": "abcde"}], "tools": tools});
        let expected = (5 + tools.to_string().len()).div_ceil(4) as u64;
        assert_eq!(estimate_tokens(&with_tools), expected);
    }

    #[test]
    fn local_errors_are_reworded() {
        let f = reword(
            "q",
            &BackendError::ContextExceeded {
                tokens: 10,
                limit: 5,
            },
        );
        assert_eq!((f.status, f.kind), (400, "invalid_request_error"));
        assert_eq!(f.message, "prompt is too long: 10 tokens > 5 maximum");
        let f = reword("q", &BackendError::Unreachable("x".into()));
        assert_eq!((f.status, f.kind), (529, "overloaded_error"));
        assert_eq!(f.message, "local model q is unavailable");
        let f = reword(
            "q",
            &BackendError::Status {
                status: 500,
                body: "boom".into(),
            },
        );
        assert_eq!(f.status, 529);
        let f = reword(
            "q",
            &BackendError::Status {
                status: 422,
                body: "bad".into(),
            },
        );
        assert_eq!(f.status, 400);
        assert!(!f.message.contains("bad"));
    }

    #[test]
    fn claude_model_keeps_the_requested_family() {
        let cfg = Config::default();
        let haiku: Target = "claude:haiku".parse().unwrap();
        assert_eq!(claude_model(&cfg, &haiku, "claude-haiku-4-5"), None);
        assert_eq!(
            claude_model(&cfg, &haiku, "claude-sonnet-4-5").as_deref(),
            Some("claude-haiku-4-5")
        );
        let mut cfg = Config::default();
        cfg.proxy.haiku_model = Some("my-haiku".into());
        assert_eq!(
            claude_model(&cfg, &haiku, "claude-opus-4-1").as_deref(),
            Some("my-haiku")
        );
        let full: Target = "claude:claude-sonnet-4-5-20250929".parse().unwrap();
        assert_eq!(
            claude_model(&cfg, &full, "claude-haiku-4-5").as_deref(),
            Some("claude-sonnet-4-5-20250929")
        );
    }

    #[test]
    fn the_class_header_defaults_to_main() {
        let h = |v: &str| vec![("X-Claude-Code-Request-Class".to_owned(), v.to_owned())];
        assert_eq!(class_of(&h("auxiliary")), RequestClass::Auxiliary);
        assert_eq!(class_of(&h("Compaction")), RequestClass::Compaction);
        assert_eq!(class_of(&h("weird")), RequestClass::Main);
        assert_eq!(class_of(&[]), RequestClass::Main);
    }
}
