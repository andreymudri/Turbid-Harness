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

mod assemble;
mod claude;
mod local;
mod parse;
pub(crate) use parse::estimate_tokens;
mod trace;
mod usage;

use assemble::Assembler;
use local::*;
use parse::*;
use trace::*;
use usage::*;

/// Silence on a local stream after which a `ping` frame is sent.
pub(crate) const PING_EVERY: Duration = Duration::from_secs(5);
/// How often a non-streaming request checks whether its client hung up.
const HANGUP_CHECK: Duration = Duration::from_secs(1);
/// How much longer than its `stream_end` plugins' budget a session's next request waits
/// for the previous one's bookkeeping.
const SETTLE_MARGIN: Duration = Duration::from_secs(1);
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
    settle(&shared, &p).await;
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
        settling: None,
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

/// Waits, within the `stream_end` plugins' budget, for the session's previous request to
/// finish what it does after its answer ended (see [`Shared::settling`]).
async fn settle(shared: &Shared, p: &Parsed) {
    let Some(session) = &p.session else {
        return;
    };
    let rx = lock(&shared.settling).get(session).cloned();
    let Some(mut rx) = rx else {
        return;
    };
    let hooks = u64::try_from(p.cfg.plugins.stream_end.len()).unwrap_or(u64::MAX);
    let limit = Duration::from_millis(u64::from(p.cfg.plugins.budget_ms).saturating_mul(hooks))
        + SETTLE_MARGIN;
    let _ = tokio::time::timeout(limit, rx.wait_for(|done| *done)).await;
}

/// Marks a session settled when the request that ended its answer finishes.
struct Settling {
    shared: Arc<Shared>,
    session: String,
    done: tokio::sync::watch::Sender<bool>,
}

impl Drop for Settling {
    fn drop(&mut self) {
        let _ = self.done.send(true);
        let mut settling = lock(&self.shared.settling);
        if settling
            .get(&self.session)
            .is_some_and(|rx| rx.same_channel(&self.done.subscribe()))
        {
            settling.remove(&self.session);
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
    /// Set once the answer ended; the session counts as settled when the job ends.
    settling: Option<Settling>,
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
    /// Ends the client's response now, and holds the session's next request until this
    /// job's bookkeeping is done.
    fn end_answer(&mut self) {
        self.sink.close();
        if self.settling.is_none()
            && let Some(session) = &self.p.session
        {
            let (done, rx) = tokio::sync::watch::channel(false);
            lock(&self.shared.settling).insert(session.clone(), rx);
            self.settling = Some(Settling {
                shared: self.shared.clone(),
                session: session.clone(),
                done,
            });
        }
    }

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
        self.end_answer();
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
