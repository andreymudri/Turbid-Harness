//! The API-key proxy (ADR-002, ADR-006): an Anthropic-compatible HTTP server on a loopback
//! address that Claude Code talks to in API-key mode.
//!
//! Requests must carry a per-run token registered by `turbid run` (`authorization: Bearer
//! <token>` or `x-api-key: <token>`); the incoming credential is never sent upstream. Each
//! `POST /v1/messages` is routed by [`turbid_core::router::decide`]; local targets run
//! through the backend's scheduler and stream back event by event, with `ping` frames after
//! every 5 s in which Claude Code got nothing (a silent backend, or a block the guard holds)
//! and the requested model name put back into `message_start`; `claude:`
//! targets go to Anthropic with the API key. A failure before any content was sent falls
//! back to the next candidate; after that the stream ends with an Anthropic `error` event.
//! Errors keep Anthropic's shape. Traces hold metadata only, never prompt or answer text.
//!
//! From M3 (ADR-005, ADR-007, ADR-012, ADR-013): every local answer runs through the stream
//! guard ([`turbid_core::guard`]); a guard failure before any content reached Claude Code
//! tries the next candidate, one after content ends the turn with an `error` event and
//! sends the session's next `escalation.cooloff_turns` turns of that class to Claude.
//! Plugin hooks run around routing and local calls, traces go to `event` plugins and the
//! OTLP exporter, Claude-served answers are captured with `capture.enabled`, and failures
//! Turbid did not handle are recorded as incidents (redacted, no prompt text).

use std::collections::HashSet;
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
use axum::serve::ListenerExt;
use bytes::Bytes;
use futures::channel::mpsc;
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use turbid_backends::backend::{Backend, BackendError, RawResponse};
use turbid_backends::sse::SseParser;
use turbid_core::command_risk::workspace_from_system;
use turbid_core::config::{AuthMode, Config};
use turbid_core::guard::{
    Guard, GuardFailure, GuardLimits, GuardOut, GuardVerdict, RiskPolicy, check_message,
    repair_message, screen_message,
};
use turbid_core::incident::{IncidentKind, redact, safe_name, unknown_fields};
use turbid_core::plugin::{RequestParams, RouteParams, StreamEndParams};
use turbid_core::protocol::{Event, Signals, TraceRecord, Verdict};
use turbid_core::router::{self, Decision, RouteError, RouteInput};
use turbid_core::schema_dialect::{Dialect, normalize, rejected_keyword};
use turbid_core::types::{RequestClass, Target, TargetKind};

use crate::plugins::PluginHost;
use crate::prefix_cache::PrefixMonitor;
use crate::routing::{ESCALATION_RULE, RunToken, local_backend, priority, session_id};
use crate::served_ctx::{effective_limit, truncation_suspected};
use crate::state::{InflightGuard, Shared, lock, now_ms};

/// Silence on a local stream after which a `ping` frame is sent.
pub(crate) const PING_EVERY: Duration = Duration::from_secs(5);
/// How often a non-streaming request checks whether its client hung up.
const HANGUP_CHECK: Duration = Duration::from_secs(1);
/// Largest request body accepted.
const BODY_LIMIT: usize = 64 * 1024 * 1024;
/// Most bytes of a non-streaming Claude answer kept to read its usage.
const USAGE_SCAN_LIMIT: usize = 4 * 1024 * 1024;
/// Most chars of a panic message kept in its incident.
const PANIC_MESSAGE_CHARS: usize = 300;
/// SSE event names of the Anthropic Messages stream; anything else from a local backend is
/// an `unparsed_event` incident (and is passed on).
const KNOWN_EVENTS: &[&str] = &[
    "message_start",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "message_delta",
    "message_stop",
    "ping",
    "error",
];
/// Highest content block index the capture assembler keeps.
const MAX_BLOCKS: usize = 4096;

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
        // Without TCP_NODELAY the last small write of every answer (the chunked
        // terminator) waits for the client's delayed ACK: about 40 ms per request,
        // found by the bench in `tests/bench.rs`.
        let listener = listener.tap_io(|tcp| {
            if let Err(e) = tcp.set_nodelay(true) {
                tracing::debug!(error = %e, "could not set TCP_NODELAY on a proxy connection");
            }
        });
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

/// The schema keyword a local backend's 400 blames, when a retry without it is worth one:
/// the schema is normalized for the backend (`dialect`), this request was not retried yet,
/// and the keyword is not already learned (dropping it again would change nothing).
fn rejected_schema_keyword(
    dialect: Option<Dialect>,
    e: &BackendError,
    learned: &[String],
    retried: bool,
) -> Option<String> {
    if retried || dialect.is_none_or(|d| d == Dialect::Passthrough) {
        return None;
    }
    let BackendError::Status { status: 400, body } = e else {
        return None;
    };
    rejected_keyword(body).filter(|k| !learned.contains(k))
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

/// `None` unless the request carries a registered per-run token; else what that run
/// registered (its directory, whose config the request gets, and whether it is local-only).
fn authorized(shared: &Shared, headers: &[(String, String)]) -> Option<RunToken> {
    let bearer = header(headers, "authorization").and_then(|v| {
        v.strip_prefix("Bearer ")
            .or_else(|| v.strip_prefix("bearer "))
    });
    let token = bearer.or_else(|| header(headers, "x-api-key"))?;
    shared.routing.token_run(token.trim())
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

/// Everything in a request that may carry local-only content: [`body_text`] plus the input
/// of every `tool_use` block and the text of every `thinking` block.
fn privacy_text(body: &Value) -> String {
    let mut parts: Vec<String> = body_text(body).into_iter().map(str::to_owned).collect();
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for block in msgs
            .iter()
            .filter_map(|m| m.get("content").and_then(Value::as_array))
            .flatten()
        {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    if let Some(input) = block.get("input") {
                        parts.push(input.to_string());
                        // String values unescaped too, so multi-line text matches as read.
                        collect_strings(input, &mut parts);
                    }
                }
                Some("thinking") => {
                    if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                        parts.push(t.to_owned());
                    }
                }
                _ => {}
            }
        }
    }
    parts.join("\n")
}

fn collect_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => items.iter().for_each(|i| collect_strings(i, out)),
        Value::Object(map) => map.values().for_each(|i| collect_strings(i, out)),
        _ => {}
    }
}

/// Whether privacy routing applies (`checked`: any config layer of the request turned it
/// on) and the body holds fingerprinted local-only content. The store is read on a
/// blocking thread. An unreadable fingerprint store counts as private, so nothing leaves
/// by mistake.
async fn is_private(shared: &Arc<Shared>, checked: bool, body: &Value) -> bool {
    if !checked {
        return false;
    }
    let text = privacy_text(body);
    let sh = shared.clone();
    let found = tokio::task::spawn_blocking(move || {
        sh.routing.fingerprints(&sh).and_then(|s| s.contains(&text))
    })
    .await
    .unwrap_or_else(|e| Err(anyhow::anyhow!("the fingerprint check stopped: {e}")));
    match found {
        Ok(found) => found.is_some(),
        Err(e) => {
            tracing::warn!(error = %e, "could not check the fingerprints; keeping the request local");
            true
        }
    }
}

/// [`parse`], then the privacy check off the async workers.
async fn parse_checked(
    shared: &Arc<Shared>,
    headers: &HeaderMap,
    raw: &[u8],
) -> Result<Parsed, Box<Response<Body>>> {
    let mut p = parse(shared, headers, raw)?;
    p.private = is_private(shared, p.cfg.features.privacy_routing, &p.body).await;
    Ok(p)
}

/// The Claude family (`haiku`, `sonnet`, `opus`) whose model must replace the requested one
/// for `target`, or the target's own model id: `None` when the requested model is already of
/// the target's family.
fn cross_family(target: &Target, requested: &str) -> Option<Result<&'static str, String>> {
    if router::alias_from_model(requested) == router::alias_from_model(&target.name) {
        return None;
    }
    Some(match target.name.as_str() {
        "haiku" => Ok("haiku"),
        "sonnet" => Ok("sonnet"),
        "opus" => Ok("opus"),
        other => Err(other.to_owned()),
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
    /// The run is local-only (`turbid run --local`): this target, and never Anthropic.
    local_only: Option<Target>,
}

fn parse(shared: &Shared, headers: &HeaderMap, raw: &[u8]) -> Result<Parsed, Box<Response<Body>>> {
    let headers = header_pairs(headers);
    let Some(run) = authorized(shared, &headers) else {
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
    let resolved = shared.config_for(run.repo_dir.as_deref()).map_err(|e| {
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
        // Set by `parse_checked`.
        private: false,
        headers,
        body,
        cfg,
        local_only: run.local_only,
    })
}

/// Routes `p`; `turn` uses up a turn of a live escalation cool-off (see
/// [`crate::routing::decide`]).
fn route(shared: &Shared, p: &Parsed, turn: bool) -> Result<Decision, RouteError> {
    crate::routing::decide(
        shared,
        &p.cfg,
        &RouteInput {
            class: p.class,
            agent_type: p.agent_type.as_deref(),
            session: p.session.as_deref(),
            model: &p.model,
            private: p.private,
        },
        turn,
        p.local_only.as_ref(),
    )
}

// ---------------------------------------------------------------------------------------
// count_tokens

async fn count_tokens(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response<Body> {
    let p = match parse_checked(&shared, &headers, &raw).await {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let decision = route(&shared, &p, false);
    // Only a request routed to Claude is counted by Anthropic. Anything else (a local
    // target, a pin, a local-only run, a routing error) stays on this machine and is
    // estimated when the local backend cannot count.
    let to_claude = p.local_only.is_none()
        && decision
            .as_ref()
            .is_ok_and(|d| d.target.kind == TargetKind::Claude);
    if let Ok(d) = &decision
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
        && to_claude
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
    let p = match parse_checked(&shared, &headers, &raw).await {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let trace_id = uuid::Uuid::new_v4().simple().to_string();
    record_unknown_fields(&shared, &p.body, &trace_id, kept_local(&shared, &p));
    let decision = match route(&shared, &p, true) {
        Ok(d) => d,
        Err(e) => {
            let (failure, rule) = match &e {
                RouteError::PrivacyBlocked => (Failure::invalid(e.to_string()), "privacy"),
                RouteError::NoTarget { .. } => (Failure::overloaded(e.to_string()), "none"),
                RouteError::Config(_) => (Failure::invalid(e.to_string()), "config"),
            };
            let mut t = trace_base(&p, started, &trace_id);
            t.target = "none".to_owned();
            t.rule = Some(rule.to_owned());
            t.reason = e.to_string();
            t.verdict = Verdict::Failed;
            t.detail = Some(failure.message.clone());
            record(&shared, t);
            return error_response(failure.status, failure.kind, &failure.message);
        }
    };
    let plugins = shared.plugins();
    let decision = match &plugins {
        Some(host) => match plugin_route(host, &p, decision).await {
            Ok(d) => d,
            Err(vetoed) => {
                let (decision, failure) = *vetoed;
                let mut t = trace_base(&p, started, &trace_id);
                t.target = decision.target.to_string();
                t.rule = Some(decision.rule.clone());
                t.reason = format!("{}; a route plugin vetoed every candidate", decision.reason);
                t.verdict = Verdict::Failed;
                t.detail = Some(failure.message.clone());
                record(&shared, t);
                return error_response(failure.status, failure.kind, &failure.message);
            }
        },
        None => decision,
    };

    let (tx, mut rx) = mpsc::channel::<Out>(32);
    let stream = p.body.get("stream").and_then(Value::as_bool) == Some(true);
    // What the trace says if the handler panics.
    let mut panic_trace = trace_base(&p, started, &trace_id);
    panic_trace.target = decision.target.to_string();
    panic_trace.rule = Some(decision.rule.clone());
    panic_trace.reason = decision.reason.clone();
    let job = Job {
        shared: shared.clone(),
        p,
        decision,
        started,
        stream,
        sink: Sink {
            tx,
            head_sent: false,
            last_sent: Instant::now(),
        },
        trace_id,
        plugins,
        guard_note: None,
        repaired: false,
        escalated: None,
        signals: Signals::default(),
    };
    // The handler's panic is recorded once, here through its join error with the trace id;
    // the process-wide panic hook leaves it alone.
    let handle = tokio::spawn(crate::panic_handled(job.run()));
    let s = shared.clone();
    tokio::spawn(async move {
        if let Err(e) = handle.await
            && e.is_panic()
        {
            record_handler_panic(&s, e.into_panic(), panic_trace);
        }
    });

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

/// Whether the user wants `p` kept on this machine before it is routed: a local-only run, a
/// local pin covering its session, or a config that pins a local model.
fn kept_local(shared: &Shared, p: &Parsed) -> bool {
    if p.local_only.is_some() {
        return true;
    }
    let pins = shared.routing.pins();
    let find = |s: Option<&str>| {
        pins.iter()
            .find(|(k, _)| k.as_deref() == s)
            .map(|(_, t)| t.kind == TargetKind::Local)
    };
    let live = p
        .session
        .as_deref()
        .and_then(|s| find(Some(s)))
        .or_else(|| find(None));
    live.unwrap_or_else(|| {
        p.cfg.mode == turbid_core::config::Mode::Pin
            && p.cfg
                .pin
                .as_ref()
                .is_some_and(|t| t.kind == TargetKind::Local)
    })
}

/// Records each top-level request field outside Anthropic's documented Messages fields as
/// an `unknown_field` incident named by the field; the request is still served.
fn record_unknown_fields(shared: &Shared, body: &Value, trace_id: &str, local: bool) {
    let fields = unknown_fields(body);
    if fields.is_empty() {
        return;
    }
    let fixture = std::cell::OnceCell::new();
    let build = || {
        let mut f = redact(body);
        if local && let Some(obj) = f.as_object_mut() {
            obj.insert("local_only".into(), Value::Bool(true));
        }
        f
    };
    for field in fields {
        shared.record_incident_traced(
            IncidentKind::UnknownField,
            &field,
            &format!("a Claude Code request has the unknown field {field}"),
            || Some(fixture.get_or_init(build).clone()),
            Some(trace_id),
        );
    }
}

/// Runs the `route` plugins over the decision's candidates. A veto (an empty list) is the
/// failure to answer with, along with the decision it overruled.
async fn plugin_route(
    host: &PluginHost,
    p: &Parsed,
    decision: Decision,
) -> Result<Decision, Box<(Decision, Failure)>> {
    let mut candidates = vec![decision.target.clone()];
    candidates.extend(decision.fallbacks.iter().cloned());
    let chosen = host
        .route(RouteParams {
            class: p.class,
            agent_type: p.agent_type.clone(),
            session: p.session.clone(),
            candidates: candidates.clone(),
            rule: Some(decision.rule.clone()),
        })
        .await;
    if chosen.is_empty() {
        let failure = Failure::overloaded(format!(
            "no available target for {:?}: a route plugin vetoed every candidate",
            p.class
        ));
        return Err(Box::new((decision, failure)));
    }
    if chosen == candidates {
        return Ok(decision);
    }
    let mut chosen = chosen.into_iter();
    let Some(target) = chosen.next() else {
        return Ok(decision);
    };
    Ok(Decision {
        target,
        fallbacks: chosen.collect(),
        reason: format!("{}; a route plugin changed the candidates", decision.reason),
        rule: decision.rule,
    })
}

/// A proxy request task panicked (its join error): record a `panic` incident (message
/// only, cut short) and a failed trace. When no answer had started, the client gets a 500
/// `api_error`; the daemon goes on serving.
fn record_handler_panic(
    shared: &Shared,
    payload: Box<dyn std::any::Any + Send>,
    mut trace: TraceRecord,
) {
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic with a non-text payload".to_owned());
    let message: String = message.chars().take(PANIC_MESSAGE_CHARS).collect();
    tracing::error!(panic = %message, "a proxy request handler panicked");
    shared.record_incident_traced(
        IncidentKind::Panic,
        "proxy request handler",
        "a proxy request handler panicked",
        || Some(json!({"message": message, "task": "proxy request handler"})),
        Some(&trace.id),
    );
    trace.verdict = Verdict::Failed;
    trace.detail = Some("the request handler panicked".to_owned());
    record(shared, trace);
}

/// The client went away.
struct Gone;

/// The response side of one request.
struct Sink {
    tx: mpsc::Sender<Out>,
    head_sent: bool,
    /// When the last body chunk went to the client (or the request started).
    last_sent: Instant,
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
        self.last_sent = Instant::now();
        self.tx.send(Out::Chunk(b)).await.map_err(|_| Gone)
    }
    /// Ends the response: what was sent still reaches the client, and the body ends
    /// now, not when the job finishes its bookkeeping.
    fn close(&mut self) {
        self.tx.close_channel();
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
    /// `cache_read_input_tokens`, when the answer reported it.
    cache_read: Option<u32>,
    /// `cache_creation_input_tokens`, when the answer reported it.
    cache_creation: Option<u32>,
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
                if let Some(n) = as_u32(data.pointer("/message/usage/cache_read_input_tokens")) {
                    self.cache_read = Some(n);
                }
                if let Some(n) = as_u32(data.pointer("/message/usage/cache_creation_input_tokens"))
                {
                    self.cache_creation = Some(n);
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
                if let Some(n) = as_u32(data.pointer("/usage/cache_read_input_tokens")) {
                    self.cache_read = Some(n);
                }
                if let Some(n) = as_u32(data.pointer("/usage/cache_creation_input_tokens")) {
                    self.cache_creation = Some(n);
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
        if let Some(n) = as_u32(msg.pointer("/usage/cache_read_input_tokens")) {
            self.cache_read = Some(n);
        }
        if let Some(n) = as_u32(msg.pointer("/usage/cache_creation_input_tokens")) {
            self.cache_creation = Some(n);
        }
    }

    /// The prompt tokens the server read: under Anthropic's usage semantics
    /// `input_tokens` leaves out the cached part (`cache_read_input_tokens`) and the part
    /// written to the cache (`cache_creation_input_tokens`).
    fn prompt_tokens(&self) -> u32 {
        self.tokens_in
            .saturating_add(self.cache_read.unwrap_or(0))
            .saturating_add(self.cache_creation.unwrap_or(0))
    }
}

/// An event's data, parsed only when something reads it: usage and errors always,
/// everything else only for a capture.
fn event_data(ev: &turbid_backends::sse::SseEvent, all: bool) -> Value {
    if all
        || matches!(
            ev.event.as_str(),
            "message_start" | "message_delta" | "error"
        )
    {
        serde_json::from_str(&ev.data).unwrap_or(Value::Null)
    } else {
        Value::Null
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
    /// The id the request's trace gets (incidents and `stream_end` name it).
    trace_id: String,
    plugins: Option<PluginHost>,
    /// The guard's verdict detail on the last local answer, for the trace.
    guard_note: Option<String>,
    /// The served local answer was repaired by the guard.
    repaired: bool,
    /// The Claude target a cool-off started by this request sends the session to.
    escalated: Option<Target>,
    /// What the jcode-derived checks found about the local attempt, for the trace.
    signals: Signals,
}

/// What forwarding guard output decided.
enum Flow {
    Go,
    Gone,
    Fail(GuardFailure),
}

/// What a local model did wrong, for the error Claude Code sees. Names no answer text.
fn failure_phrase(f: &GuardFailure) -> &'static str {
    match f {
        GuardFailure::MalformedToolInput { .. }
        | GuardFailure::SchemaViolation { .. }
        | GuardFailure::UnknownTool { .. } => "an invalid tool call",
        GuardFailure::RepeatedToolCall { .. } => "the same tool call over and over",
        GuardFailure::TextLoop => "text in a loop",
        GuardFailure::EmptyAnswer => "an empty answer",
    }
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
            // A local pin set while this request was in flight holds for its fallbacks too.
            if target.kind == TargetKind::Claude && i > 0 && kept_local(&self.shared, &self.p) {
                failed.push((
                    target,
                    Failure::overloaded(
                        "a local pin now covers this session, so the fallback to Claude was skipped"
                            .to_owned(),
                    ),
                ));
                break;
            }
            // Signals describe the attempt that serves: each local attempt starts clean.
            if target.kind == TargetKind::Local {
                self.signals = Signals::default();
            }
            let attempt = match target.kind {
                TargetKind::Local => self.local(&target, &mut usage).await,
                TargetKind::Claude => self.claude(&target, last, &mut usage).await,
            };
            match attempt {
                Attempt::Done { status } => {
                    // An earlier local attempt's signals say nothing about Claude's answer.
                    if target.kind != TargetKind::Local {
                        self.signals = Signals::default();
                    }
                    // A pinned answer says nothing about where the session belongs once
                    // the pin is gone.
                    // Nor does an answer an escalation cool-off sent to Claude.
                    if (200..300).contains(&status)
                        && self.decision.rule != "pin"
                        && self.decision.rule != crate::routing::LOCAL_ONLY_RULE
                        && self.decision.rule != ESCALATION_RULE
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
        self.sink.close();
        self.finish_failed(&failed, &usage, None);
    }

    /// Waits for `fut`, sending pings every 5 s of silence when streaming; without a
    /// stream there is nothing to ping with, so the client is watched for a hang-up.
    async fn with_pings<F: std::future::Future>(&mut self, fut: F) -> Result<F::Output, Gone> {
        tokio::pin!(fut);
        if !self.stream {
            loop {
                match tokio::time::timeout(HANGUP_CHECK, &mut fut).await {
                    Ok(v) => return Ok(v),
                    Err(_) if self.sink.tx.is_closed() => return Err(Gone),
                    Err(_) => {}
                }
            }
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
        let features = &self.p.cfg.features;
        let (served_on, dialects_on, prefix_on) = (
            features.served_context,
            features.schema_dialects,
            features.prefix_monitor,
        );
        let configured = self.p.cfg.backends.get(&name).and_then(|b| b.context);
        // What the server really serves, as last learned (no I/O here), even when older
        // than the TTL: after a pause the last value beats no limit at all. A stale one is
        // read again in the background now, without delaying this request, and again
        // (when still stale) after the answer.
        let served = if served_on {
            let (served, stale) = self.shared.served.last_known(&name);
            if stale {
                let shared = self.shared.clone();
                let b = backend.clone();
                let n = name.clone();
                tokio::spawn(async move {
                    shared.served.refresh(&n, b.as_ref()).await;
                });
            }
            served
        } else {
            None
        };
        if served.is_some() {
            self.signals.served_context = served;
            self.signals.served_below_config =
                matches!((configured, served), (Some(c), Some(s)) if s < c);
        }
        let est = estimate_tokens(&self.p.body);
        // A request that cannot fit the local model's window fails up front, with the
        // words Claude Code reacts to ("prompt is too long"), instead of after a long wait
        // for the backend to truncate or refuse it.
        if let Some(limit) = effective_limit(configured, served)
            && est > u64::from(limit)
        {
            let fix = if configured.is_some_and(|c| c > limit) {
                format!(
                    "the server serves only {limit} tokens of context; run /compact or see turbid doctor"
                )
            } else {
                format!("run /compact or raise backends.{name}.context")
            };
            return Attempt::Retry(Failure::invalid(format!(
                "prompt is too long: about {est} tokens > {limit} maximum for local model {name}; {fix}"
            )));
        }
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
        let mut base = self.p.body.clone();
        set_local_model(&mut base, &self.p.cfg, &name);
        if let Some(host) = self.plugins.clone() {
            let rewrite = host.request(RequestParams {
                class: self.p.class,
                body: base.clone(),
            });
            if let Ok(Some(new)) = self.with_pings(rewrite).await {
                base = new;
            }
        }
        // The backend gets tool schemas in its dialect; the guard keeps the original ones.
        let dialect = if dialects_on {
            self.p
                .cfg
                .backends
                .get(&name)
                .map(|b| Dialect::for_kind(&b.kind))
        } else {
            None
        };
        let mut learned = match dialect {
            Some(_) => self.shared.quirks.learned(&name),
            None => Vec::new(),
        };
        let mut body = self.local_body(&base, dialect, &learned);
        let min_missed = self.p.cfg.prefix_cache.min_missed_tokens;
        let mut prefix = prefix_on.then(|| {
            self.shared
                .prefix
                .observe(session.as_deref(), &name, &body, min_missed)
        });
        let headers = self.p.headers.clone();
        let mut retried = false;
        let raw = loop {
            // A retry rebuilds the body, so this one can be handed over.
            let call = backend.messages_raw(std::mem::take(&mut body), &headers);
            // `answered`: the backend answered with an error status instead of the call
            // failing; Claude Code then hears only that the model is unavailable.
            let (e, answered) = match self.with_pings(call).await {
                Err(Gone) => return Attempt::Gone,
                Ok(Err(e)) => (e, false),
                Ok(Ok(r)) if (200..300).contains(&r.status) => break r,
                Ok(Ok(r)) => {
                    let status = r.status;
                    let text = r.collect().await.unwrap_or_default();
                    let body = String::from_utf8_lossy(&text).into_owned();
                    (BackendError::Status { status, body }, true)
                }
            };
            // A schema keyword the backend refuses: remember it and try once without it.
            if let Some(keyword) = rejected_schema_keyword(dialect, &e, &learned, retried) {
                tracing::info!(backend = %name, keyword = %keyword, "a local backend rejected a schema keyword; retrying without it");
                if let Err(err) = self.shared.quirks.learn(&name, &keyword) {
                    tracing::warn!(error = %err, "could not save a learned schema keyword");
                }
                learned.push(keyword);
                retried = true;
                body = self.local_body(&base, dialect, &learned);
                if prefix_on {
                    // The server sees the retried body: that is the shape to compare with
                    // next time. This request's estimate stays the one made before sending.
                    let _ =
                        self.shared
                            .prefix
                            .observe(session.as_deref(), &name, &body, min_missed);
                }
                continue;
            }
            self.backend_incident(&name, &e);
            return Attempt::Retry(if answered {
                Failure::overloaded(format!("local model {name} is unavailable"))
            } else {
                reword(&name, &e)
            });
        };
        let attempt = if self.stream {
            self.local_stream(target, raw, usage).await
        } else {
            self.local_json(target, raw, usage).await
        };
        if !matches!(attempt, Attempt::Retry(_)) {
            self.sink.close();
        }
        self.stream_end(target, &attempt).await;
        if let Some(reuse) = prefix.as_mut() {
            if let Some(n) = usage.cache_read {
                PrefixMonitor::reported(reuse, &json!({ "cache_read_input_tokens": n }));
            }
            self.signals.prefix = prefix;
        }
        if served_on {
            let prompt_tokens = usage.prompt_tokens();
            if matches!(attempt, Attempt::Done { .. })
                && prompt_tokens > 0
                && truncation_suspected(prompt_tokens, served, est)
            {
                self.context_truncated(&name, est, prompt_tokens, served, configured);
            }
            // Learn the served context for the next request without delaying this one.
            let shared = self.shared.clone();
            let b = backend.clone();
            let n = name.clone();
            tokio::spawn(async move {
                shared.served.refresh(&n, b.as_ref()).await;
            });
        }
        drop(permit);
        attempt
    }

    /// `base` with its tool schemas normalized for `dialect` (unchanged without one);
    /// notes the dropped keywords for the trace.
    fn local_body(&mut self, base: &Value, dialect: Option<Dialect>, learned: &[String]) -> Value {
        let mut body = base.clone();
        if let Some(d) = dialect
            && let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut)
        {
            let describe = self.p.cfg.schema_dialects.describe_dropped;
            self.signals.schema_dropped = normalize(tools, d, learned, describe);
        }
        body
    }

    /// The answer's input tokens suggest the server cut the prompt: mark the trace, forget
    /// the served context so it is read again, and record a `context_truncated` incident
    /// holding numbers only.
    fn context_truncated(
        &mut self,
        name: &str,
        estimate: u64,
        input_tokens: u32,
        served: Option<u32>,
        configured: Option<u32>,
    ) {
        self.signals.truncation_suspected = true;
        self.shared.served.invalidate(name);
        self.shared.record_incident_traced(
            IncidentKind::ContextTruncated,
            &format!("{name} context_truncated"),
            &format!("local model {name}: a local server cut a prompt to its served context"),
            || {
                Some(json!({
                    "estimate": estimate,
                    "input_tokens": input_tokens,
                    "served": served,
                    "configured": configured,
                    "local_only": self.kept_local(),
                }))
            },
            Some(&self.trace_id),
        );
    }

    /// A local backend error that is not a reworded context overflow nor an unreachable
    /// server: an incident with the redacted request, the status and the redacted error.
    fn backend_incident(&self, name: &str, e: &BackendError) {
        let (status, signature, error) = match e {
            BackendError::ContextExceeded { .. } | BackendError::Unreachable(_) => return,
            BackendError::Status { status, body } => {
                (json!(status), format!("{name} {status}"), body.as_str())
            }
            BackendError::Invalid(m) => (Value::Null, format!("{name} invalid"), m.as_str()),
        };
        // Error bodies may quote the prompt: only their redacted JSON shape is kept.
        let error = crate::infer::redacted_error(error);
        self.shared.record_incident_traced(
            IncidentKind::BackendError,
            &signature,
            &format!("local backend {name} failed: {signature}"),
            || {
                Some(json!({
                    "request": redact(&self.p.body),
                    "status": status,
                    "error": error,
                    "local_only": self.kept_local(),
                }))
            },
            Some(&self.trace_id),
        );
    }

    /// A guard for this request: its `tools`, `[escalation]` limits, and the tool calls of
    /// the conversation so far.
    fn guard(&self) -> Guard {
        let tools = self.tools();
        let mut g = Guard::new(&tools, GuardLimits::from_escalation(&self.p.cfg.escalation));
        if let Some(messages) = self.p.body.get("messages").and_then(Value::as_array) {
            g.seed(messages);
        }
        match self.risk_policy() {
            Some(policy) => g.with_command_risk(policy),
            None => g,
        }
    }

    /// The command-risk check for this request's local answer (`features.command_risk`):
    /// Claude Code's `Bash` plus `command_risk.extra_tools`, in the working directory the
    /// system prompt names.
    fn risk_policy(&self) -> Option<RiskPolicy> {
        if !self.p.cfg.features.command_risk {
            return None;
        }
        let cfg = &self.p.cfg.command_risk;
        let mut tools = vec!["Bash".to_owned()];
        tools.extend(cfg.extra_tools.iter().cloned());
        Some(RiskPolicy {
            action: cfg.action,
            tools,
            workspace: self.p.body.get("system").and_then(workspace_from_system),
        })
    }

    fn tools(&self) -> Vec<Value> {
        self.p
            .body
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    /// The Claude target a cool-off sends this session to: the route's first Claude
    /// candidate, else `claude:<requested family>`.
    fn claude_target(&self) -> Target {
        std::iter::once(&self.decision.target)
            .chain(&self.decision.fallbacks)
            .find(|t| t.kind == TargetKind::Claude)
            .cloned()
            .unwrap_or_else(|| Target {
                kind: TargetKind::Claude,
                name: router::alias_from_model(&self.p.model),
            })
    }

    /// Whether this request was pinned to a local model or came from a local-only run: the
    /// user wants it kept on this machine, so its incidents stay out of `turbid improve`.
    fn kept_local(&self) -> bool {
        self.p.local_only.is_some()
            || self.decision.rule == "pin"
            || self.decision.rule == crate::routing::LOCAL_ONLY_RULE
    }

    /// Starts a cool-off of `escalation.cooloff_turns` turns sending this session's
    /// requests of this class to Claude, and broadcasts `Escalated`. Nothing happens
    /// without a session, with 0 turns, for local-only content, or for a pinned request:
    /// a pin is the user's choice and is never overridden. Returns the turns.
    fn start_cooloff(&mut self, from: &Target, reason: &str) -> Option<u32> {
        let turns = self.p.cfg.escalation.cooloff_turns;
        let session = self.p.session.clone()?;
        if turns == 0
            || self.p.private
            || kept_local(&self.shared, &self.p)
            || self.decision.rule == "pin"
            || self.decision.rule == crate::routing::LOCAL_ONLY_RULE
        {
            return None;
        }
        let to = self.claude_target();
        lock(&self.shared.cooloffs).start(Some(&session), self.p.class, turns, to.clone());
        tracing::info!(session = %session, from = %from, to = %to, turns, "escalated to Claude");
        self.shared.broadcast(Event::Escalated {
            session: Some(session),
            class: self.p.class,
            from: from.clone(),
            to: to.clone(),
            reason: reason.to_owned(),
        });
        self.escalated = Some(to);
        Some(turns)
    }

    /// Tells the `stream_end` plugins how a local answer ended; one asking to escalate
    /// starts a cool-off (unless this request already started one).
    async fn stream_end(&mut self, target: &Target, attempt: &Attempt) {
        let Some(host) = self.plugins.clone() else {
            return;
        };
        let verdict = match attempt {
            Attempt::Done { .. } if self.repaired => "repaired",
            Attempt::Done { .. } => "ok",
            Attempt::Gone => "gone",
            Attempt::Retry(_) | Attempt::Broken(_) => "failed",
        };
        let escalate = host
            .stream_end(StreamEndParams {
                trace_id: self.trace_id.clone(),
                class: self.p.class,
                target: target.clone(),
                verdict: verdict.to_owned(),
                guard: self.guard_note.clone(),
            })
            .await;
        if escalate && self.escalated.is_none() {
            self.start_cooloff(target, "a stream_end plugin asked to escalate");
        }
    }

    /// The guard rejected a local answer: record a `guard_failure` incident; before any
    /// content reached Claude Code the next candidate may try, after it the stream ends
    /// with an `error` event and a cool-off starts.
    async fn guard_failed(
        &mut self,
        target: &Target,
        f: GuardFailure,
        content_sent: bool,
    ) -> Attempt {
        let name = &target.name;
        self.guard_note = Some(f.to_string());
        self.repaired = false;
        self.shared.record_incident_traced(
            IncidentKind::GuardFailure,
            &format!("{name}: {f}"),
            &format!("local model {name}: {f}"),
            || {
                Some(json!({
                    "request": redact(&self.p.body),
                    "failure": serde_json::to_value(&f).unwrap_or(Value::Null),
                    "local_only": self.kept_local(),
                }))
            },
            Some(&self.trace_id),
        );
        let what = failure_phrase(&f);
        if !content_sent {
            return Attempt::Retry(Failure::overloaded(format!(
                "local model {name} produced {what}"
            )));
        }
        let message = match self.start_cooloff(target, &format!("guard: {f}")) {
            Some(turns) => format!(
                "local model {name} produced {what}; Turbid will use Claude for the next {turns} turns"
            ),
            None => format!("local model {name} produced {what}"),
        };
        let failure = Failure::overloaded(message);
        let _ = self
            .sink
            .chunk(error_event(failure.kind, &failure.message))
            .await;
        Attempt::Broken(failure)
    }

    /// Sends what the guard released. `message_start` (and pings) wait in `pending` until
    /// the first content event, so a failure before content can still fall back; frames
    /// released together (a held tool block) go out as one chunk.
    async fn forward(
        &mut self,
        outs: Vec<GuardOut>,
        pending: &mut Vec<Bytes>,
        content_sent: &mut bool,
        stopped: &mut bool,
    ) -> Flow {
        let mut batch: Vec<u8> = Vec::new();
        let mut failed = None;
        for o in outs {
            let (event, mut data) = match o {
                GuardOut::Emit(e, d) => (e, d),
                GuardOut::Fail(f) => {
                    failed = Some(f);
                    break;
                }
            };
            if event == "message_start"
                && !self.p.model.is_empty()
                && let Some(m) = data.get_mut("message").and_then(Value::as_object_mut)
            {
                m.insert("model".into(), Value::String(self.p.model.clone()));
            }
            let frame = sse_frame(&event, &data.to_string());
            if event == "message_stop" {
                *stopped = true;
            }
            if !*content_sent {
                if event == "message_start" || event == "ping" {
                    pending.push(frame);
                    continue;
                }
                *content_sent = true;
                for p in pending.drain(..) {
                    batch.extend_from_slice(&p);
                }
            }
            batch.extend_from_slice(&frame);
        }
        if !batch.is_empty()
            && (self.sink.sse_head().await.is_err()
                || self.sink.chunk(Bytes::from(batch)).await.is_err())
        {
            return Flow::Gone;
        }
        match failed {
            Some(f) => Flow::Fail(f),
            None => Flow::Go,
        }
    }

    /// Re-frames a local SSE stream event by event through the guard, putting the
    /// requested model name into `message_start` and sending pings over silences.
    async fn local_stream(
        &mut self,
        target: &Target,
        mut raw: RawResponse,
        usage: &mut Usage,
    ) -> Attempt {
        let name = target.name.clone();
        let mut guard = self.guard();
        let mut parser = SseParser::new();
        let mut pending: Vec<Bytes> = Vec::new();
        let mut content_sent = false;
        let mut stopped = false;
        let mut unparsed: HashSet<String> = HashSet::new();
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
                    self.backend_incident(&name, &e);
                    let f = reword(&name, &e);
                    if !content_sent {
                        return Attempt::Retry(f);
                    }
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
            };
            for ev in parser.push(&chunk) {
                let data: Value = serde_json::from_str(&ev.data).unwrap_or(Value::Null);
                let kind = if ev.event.is_empty() {
                    data.get("type").and_then(Value::as_str).unwrap_or_default()
                } else {
                    ev.event.as_str()
                };
                if kind == "error" {
                    let f = Failure::overloaded(format!("local model {name} is unavailable"));
                    if !content_sent {
                        return Attempt::Retry(f);
                    }
                    let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
                    return Attempt::Broken(f);
                }
                if !KNOWN_EVENTS.contains(&kind) && unparsed.insert(kind.to_owned()) {
                    // The backend named this event: only a short plain name is shown.
                    let shown = safe_name(kind, "event");
                    self.shared.record_incident_traced(
                        IncidentKind::UnparsedEvent,
                        &format!("{name} sse {shown}"),
                        &format!("local backend {name} sent the unknown SSE event {shown}"),
                        || {
                            Some(json!({
                                "event": shown,
                                "data": redact(&data),
                                "local_only": self.kept_local(),
                            }))
                        },
                        Some(&self.trace_id),
                    );
                }
                usage.see(kind, &data, self.started);
                let outs = guard.push(&ev.event, &data);
                // Kept after every event: a later early return must not lose a block.
                self.signals.command_risk = guard.command_risk();
                match self
                    .forward(outs, &mut pending, &mut content_sent, &mut stopped)
                    .await
                {
                    Flow::Go => {}
                    Flow::Gone => return Attempt::Gone,
                    Flow::Fail(f) => return self.guard_failed(target, f, content_sent).await,
                }
                // The backend is busy but the guard is holding what it sent (and
                // `message_start` waits for content): keep Claude Code's connection alive.
                if self.sink.last_sent.elapsed() >= PING_EVERY && self.sink.ping().await.is_err() {
                    return Attempt::Gone;
                }
            }
        }
        let outs = guard.finish();
        self.signals.command_risk = guard.command_risk();
        match self
            .forward(outs, &mut pending, &mut content_sent, &mut stopped)
            .await
        {
            Flow::Go => {}
            Flow::Gone => return Attempt::Gone,
            Flow::Fail(f) => return self.guard_failed(target, f, content_sent).await,
        }
        if stopped {
            self.note_verdict(guard.verdict());
            return Attempt::Done { status: 200 };
        }
        let f = Failure::overloaded(format!("local model {name} ended its answer early"));
        if !content_sent {
            return Attempt::Retry(f);
        }
        let _ = self.sink.chunk(error_event(f.kind, &f.message)).await;
        Attempt::Broken(f)
    }

    /// Keeps a served answer's guard verdict for the trace.
    fn note_verdict(&mut self, v: GuardVerdict) {
        match v {
            GuardVerdict::Ok => {}
            GuardVerdict::Repaired(detail) => {
                self.guard_note = Some(detail);
                self.repaired = true;
            }
            GuardVerdict::Failed(f) => self.guard_note = Some(f.to_string()),
        }
    }

    /// A whole local JSON answer, checked by the guard's rules (a leaked tool call is
    /// repaired, a failure falls back) and with the requested model name put back.
    async fn local_json(
        &mut self,
        target: &Target,
        raw: RawResponse,
        usage: &mut Usage,
    ) -> Attempt {
        let name = target.name.clone();
        let bytes = match raw.collect().await {
            Ok(b) => b,
            Err(e) => return Attempt::Retry(reword(&name, &e)),
        };
        let Ok(mut msg) = serde_json::from_slice::<Value>(&bytes) else {
            self.backend_incident(
                &name,
                &BackendError::Invalid("the answer is not JSON".to_owned()),
            );
            return Attempt::Retry(Failure::overloaded(format!(
                "local model {name} is unavailable"
            )));
        };
        let tools = self.tools();
        match check_message(&tools, &msg) {
            GuardVerdict::Failed(f) => return self.guard_failed(target, f, false).await,
            GuardVerdict::Repaired(detail) => {
                repair_message(&tools, &mut msg);
                self.note_verdict(GuardVerdict::Repaired(detail));
            }
            GuardVerdict::Ok => {}
        }
        if let Some(policy) = self.risk_policy() {
            self.signals.command_risk = screen_message(&mut msg, &policy);
        }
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
        let model = match cross_family(target, &self.p.model) {
            None => None,
            Some(Err(id)) => Some(id),
            Some(Ok(family)) => {
                self.shared
                    .routing
                    .claude_model(&self.p.cfg, &backend, family)
                    .await
            }
        };
        if let Some(m) = model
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
        // Claude's answer, folded from its events when it may be captured.
        let mut answer =
            (self.p.cfg.capture.enabled && (200..300).contains(&status)).then(Assembler::default);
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
                    let data = event_data(&ev, answer.is_some());
                    usage.see(&ev.event, &data, self.started);
                    if let Some(a) = answer.as_mut() {
                        a.see(&ev.event, &data);
                    }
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
                    let data = event_data(&ev, answer.is_some());
                    usage.see(&ev.event, &data, self.started);
                    if let Some(a) = answer.as_mut() {
                        a.see(&ev.event, &data);
                    }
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
        self.sink.close();
        if let Some(f) = streamed_error {
            return Attempt::Broken(f);
        }
        let mut whole = None;
        if !is_sse && let Ok(msg) = serde_json::from_slice::<Value>(&kept) {
            usage.see_message(&msg);
            usage.ttft_ms = Some(elapsed_ms(self.started));
            whole = Some(msg);
        }
        if let Some(a) = answer {
            let msg = if is_sse { a.message() } else { whole };
            if let Some(msg) = msg {
                self.capture(&msg);
            }
        }
        Attempt::Done { status }
    }

    /// Saves the request and Claude's answer to the capture store (ADR-012); a failure to
    /// write is only logged.
    fn capture(&self, answer: &Value) {
        let store = self.shared.capture_store();
        let store =
            turbid_core::shadow::CaptureStore::new(store.dir, self.p.cfg.capture.max_per_class);
        if let Err(e) = store.save(self.p.class, &self.p.body, answer) {
            tracing::warn!(error = %e, "could not save a capture");
        }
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
        let mut t = trace_base(&self.p, self.started, &self.trace_id);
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
        t.guard = self.guard_note.clone();
        t.signals = self.signals.clone();
        let mut reason = self.decision.reason.clone();
        match failed.first() {
            None => {
                t.target = served.to_string();
                t.verdict = match (ok, self.repaired) {
                    (true, true) => Verdict::Repaired,
                    (true, false) => Verdict::Ok,
                    (false, _) => Verdict::Failed,
                };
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
        let mut t = trace_base(&self.p, self.started, &self.trace_id);
        t.rule = Some(self.decision.rule.clone());
        t.tokens_in = usage.tokens_in;
        t.tokens_out = usage.tokens_out;
        t.ttft_ms = usage.ttft_ms;
        t.guard = self.guard_note.clone();
        t.signals = self.signals.clone();
        // A turn the guard ended mid-stream that started a cool-off is an escalation.
        t.verdict = match &self.escalated {
            Some(to) => {
                t.escalated_to = Some(to.to_string());
                Verdict::Escalated
            }
            None => Verdict::Failed,
        };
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

/// A trace for `p` with no outcome yet, with id `id`. Metadata only.
fn trace_base(p: &Parsed, started: Instant, id: &str) -> TraceRecord {
    TraceRecord {
        id: id.to_owned(),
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
        guard: None,
        signals: Default::default(),
    }
}

/// Folds an Anthropic SSE stream back into the Messages API `message` it carried, for the
/// capture store.
#[derive(Default)]
struct Assembler {
    message: Option<Value>,
    blocks: Vec<Value>,
    /// Joined `input_json_delta`s per block.
    json: Vec<String>,
}

impl Assembler {
    fn index(data: &Value) -> Option<usize> {
        let i = usize::try_from(data.get("index")?.as_u64()?).ok()?;
        (i < MAX_BLOCKS).then_some(i)
    }

    fn see(&mut self, event: &str, data: &Value) {
        match event {
            "message_start" => self.message = data.get("message").cloned(),
            "content_block_start" => {
                let Some(i) = Self::index(data) else { return };
                if self.blocks.len() <= i {
                    self.blocks.resize(i + 1, Value::Null);
                    self.json.resize(i + 1, String::new());
                }
                self.blocks[i] = data.get("content_block").cloned().unwrap_or(Value::Null);
            }
            "content_block_delta" => {
                let Some(i) = Self::index(data).filter(|i| *i < self.blocks.len()) else {
                    return;
                };
                let delta = &data["delta"];
                let append = |block: &mut Value, key: &str, more: Option<&str>| {
                    if let (Some(more), Some(obj)) = (more, block.as_object_mut()) {
                        let mut text = obj
                            .get(key)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        text.push_str(more);
                        obj.insert(key.to_owned(), Value::String(text));
                    }
                };
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        append(&mut self.blocks[i], "text", delta["text"].as_str())
                    }
                    Some("thinking_delta") => {
                        append(&mut self.blocks[i], "thinking", delta["thinking"].as_str());
                    }
                    Some("signature_delta") => {
                        append(
                            &mut self.blocks[i],
                            "signature",
                            delta["signature"].as_str(),
                        );
                    }
                    Some("input_json_delta") => {
                        if let Some(p) = delta["partial_json"].as_str() {
                            self.json[i].push_str(p);
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let Some(i) = Self::index(data).filter(|i| *i < self.blocks.len()) else {
                    return;
                };
                if !self.json[i].trim().is_empty()
                    && let Ok(input) = serde_json::from_str::<Value>(&self.json[i])
                    && let Some(obj) = self.blocks[i].as_object_mut()
                {
                    obj.insert("input".into(), input);
                }
            }
            "message_delta" => {
                let Some(msg) = self.message.as_mut().and_then(Value::as_object_mut) else {
                    return;
                };
                if let Some(delta) = data.get("delta").and_then(Value::as_object) {
                    for (k, v) in delta {
                        msg.insert(k.clone(), v.clone());
                    }
                }
                if let Some(usage) = data.get("usage").and_then(Value::as_object) {
                    let entry = msg
                        .entry("usage")
                        .or_insert_with(|| Value::Object(serde_json::Map::new()));
                    if let Some(u) = entry.as_object_mut() {
                        for (k, v) in usage {
                            u.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The assembled message, when the stream began with `message_start`.
    fn message(self) -> Option<Value> {
        let mut msg = self.message?;
        let blocks: Vec<Value> = self.blocks.into_iter().filter(|b| !b.is_null()).collect();
        msg.as_object_mut()?
            .insert("content".into(), Value::Array(blocks));
        Some(msg)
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
    fn cross_family_targets_need_another_model() {
        let haiku: Target = "claude:haiku".parse().unwrap();
        assert_eq!(cross_family(&haiku, "claude-haiku-4-5"), None);
        assert_eq!(cross_family(&haiku, "claude-sonnet-4-5"), Some(Ok("haiku")));
        let full: Target = "claude:claude-sonnet-4-5-20250929".parse().unwrap();
        assert_eq!(cross_family(&full, "claude-sonnet-4-5"), None);
        assert_eq!(
            cross_family(&full, "claude-haiku-4-5"),
            Some(Err("claude-sonnet-4-5-20250929".to_owned()))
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
