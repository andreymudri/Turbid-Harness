//! The control socket: binding, the accept loop and one task per connection.

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context as _;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use turbid_core::fsutil;
use turbid_core::incident::{Incident, IncidentKind, IncidentState, redact, safe_name};
use turbid_core::ipc::{self, Inherited, Listener, ReadHalf, Stream, WriteHalf};
use turbid_core::protocol::{
    Event, EventEnvelope, Hello, Method, PROTOCOL_VERSION, RpcError, RpcErrorCode, RpcRequest,
    RpcResponse, ServerMessage, TraceRecord, Verdict, WhyReport,
};
use turbid_core::signal::{self, Kind};
use turbid_core::types::{Priority, Target, TargetKind};

use crate::state::{ClientGuard, InflightGuard, Shared, lock, read};

/// Method names this daemon understands, for telling "unknown method" from "bad params".
const KNOWN_METHODS: &[&str] = &[
    "hello",
    "status",
    "infer",
    "recent_traces",
    "set_live",
    "subscribe",
    "shutdown",
    "pin",
    "why",
    "probe",
    "scorecards",
    "proposals",
    "decide_proposal",
    "context_limit",
    "day_totals",
    "tune",
    "incidents",
    "set_incident_state",
    "shadow",
    "shadow_runs",
    "browse",
    "browser_attach",
];

/// Wraps a listener handed over by systemd.
pub(crate) fn adopt(listener: Inherited) -> anyhow::Result<Listener> {
    ipc::adopt(listener)
        .context("could not use the socket passed by systemd; restart turbid.socket")
}

/// Binds `path` (parent 0700 and owned by this user, socket 0600), replacing a stale socket
/// file and refusing to touch one a daemon still answers on.
pub(crate) fn bind(path: &Path) -> anyhow::Result<Listener> {
    if let Some(parent) = path.parent() {
        private_socket_dir(parent)?;
    }
    if std::fs::symlink_metadata(path).is_ok() {
        if ipc::answers(path) {
            return Err(crate::AlreadyRunning {
                socket: path.to_path_buf(),
            }
            .into());
        }
        std::fs::remove_file(path).with_context(|| {
            format!(
                "could not remove the stale socket {}; delete it and start again",
                path.display()
            )
        })?;
    }
    let listener = Listener::bind(path).with_context(|| {
        format!(
            "could not listen on {}; check that the runtime directory is writable",
            path.display()
        )
    })?;
    fsutil::set_mode(path, fsutil::PRIVATE_FILE).with_context(|| {
        format!(
            "could not restrict {}; check the runtime directory permissions",
            path.display()
        )
    })?;
    Ok(listener)
}

/// Makes sure `dir` is a real directory (not a symlink) owned by this user and mode 0700,
/// creating it if needed. Anything else is fatal: another user could swap the socket.
fn private_socket_dir(dir: &Path) -> anyhow::Result<()> {
    fsutil::create_private_dir(dir).with_context(|| {
        format!(
            "could not create {}; check that the runtime directory is writable",
            dir.display()
        )
    })?;
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("could not inspect {}; check its permissions", dir.display()))?;
    if !meta.is_dir() {
        anyhow::bail!(
            "the socket directory {} is not a plain directory; remove it and start again",
            dir.display()
        );
    }
    #[cfg(unix)]
    check_owner(dir, meta.uid(), own_uid_in(dir)?)?;
    fsutil::set_mode(dir, fsutil::PRIVATE_DIR).with_context(|| {
        format!(
            "could not restrict the socket directory {} to your user; fix its owner or permissions",
            dir.display()
        )
    })
}

/// Our uid: the owner of a file we create in `dir`.
#[cfg(unix)]
fn own_uid_in(dir: &Path) -> anyhow::Result<u32> {
    let probe = dir.join(format!(
        ".turbid-owner-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)
        .and_then(|f| f.metadata());
    let _ = std::fs::remove_file(&probe);
    Ok(created
        .with_context(|| {
            format!(
                "could not create a file in {}; check that the runtime directory is writable",
                dir.display()
            )
        })?
        .uid())
}

/// Refuses a socket directory whose owner is not `me`.
#[cfg(unix)]
fn check_owner(dir: &Path, owner: u32, me: u32) -> anyhow::Result<()> {
    if owner != me {
        anyhow::bail!(
            "the socket directory {} belongs to another user (uid {owner}); remove it or set XDG_RUNTIME_DIR to a private directory",
            dir.display()
        );
    }
    Ok(())
}

/// Resolves once the daemon has been idle for `idle`, never when `idle` is `None`.
async fn idle(shared: &Shared, idle: Option<Duration>) {
    let Some(idle) = idle else {
        return std::future::pending().await;
    };
    let step = (idle / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
    loop {
        tokio::time::sleep(step).await;
        if shared.idle_for(idle) {
            return;
        }
    }
}

/// Accepts connections until a stop request, a signal or `idle_exit`, then waits for
/// in-flight requests to finish.
pub(crate) async fn serve(
    shared: Arc<Shared>,
    listener: Listener,
    idle_exit: Option<Duration>,
) -> anyhow::Result<()> {
    let mut stop = shared.stop.subscribe();
    let mut sigterm = signal::listen(Kind::Terminate)
        .context("could not install the SIGTERM handler; check the process limits")?;
    let mut sigint = signal::listen(Kind::Interrupt)
        .context("could not install the SIGINT handler; check the process limits")?;
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let s = shared.clone();
                    conns.spawn(crate::in_panic_scope(handle(s, stream)));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            () = async { let _ = stop.wait_for(|v| *v).await; } => {
                tracing::info!("shutdown requested");
                break;
            }
            _ = sigterm.recv() => {
                tracing::info!("SIGTERM received; shutting down");
                break;
            }
            _ = sigint.recv() => {
                tracing::info!("SIGINT received; shutting down");
                break;
            }
            () = idle(&shared, idle_exit) => {
                tracing::info!("idle; shutting down");
                break;
            }
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
    drop(listener);
    while shared.inflight.load(Ordering::SeqCst) > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    conns.abort_all();
    while conns.join_next().await.is_some() {}
    Ok(())
}

fn ok(id: u64, result: Value) -> ServerMessage {
    ServerMessage::Response(RpcResponse {
        id,
        result: Some(result),
        error: None,
    })
}

fn err(id: u64, code: RpcErrorCode, message: impl Into<String>) -> ServerMessage {
    ServerMessage::Response(RpcResponse {
        id,
        result: None,
        error: Some(RpcError {
            code,
            message: message.into(),
        }),
    })
}

fn to_value<T: serde::Serialize>(id: u64, v: &T) -> ServerMessage {
    match serde_json::to_value(v) {
        Ok(v) => ok(id, v),
        Err(e) => err(
            id,
            RpcErrorCode::Internal,
            format!("could not encode the reply ({e}); this is a turbid bug, please report it"),
        ),
    }
}

async fn send(w: &mut WriteHalf, msg: &ServerMessage) -> std::io::Result<()> {
    let mut line = serde_json::to_string(msg).map_err(std::io::Error::other)?;
    line.push('\n');
    w.write_all(line.as_bytes()).await
}

/// Parses one request line; on failure returns the reply to send.
fn parse(shared: &Shared, line: &str) -> Result<RpcRequest, Box<ServerMessage>> {
    let value: Value = serde_json::from_str(line).map_err(|_| {
        Box::new(err(
            0,
            RpcErrorCode::BadRequest,
            "the request is not valid JSON; send one JSON object per line",
        ))
    })?;
    let id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
    match serde_json::from_value::<RpcRequest>(value.clone()) {
        Ok(req) => Ok(req),
        Err(e) => {
            let method = value
                .get("method")
                .and_then(|m| m.get("method"))
                .and_then(Value::as_str);
            match method {
                Some(name) if !KNOWN_METHODS.contains(&name) => {
                    let shown = safe_name(name, "method");
                    shared.record_incident(
                        IncidentKind::UnparsedEvent,
                        &shown,
                        &format!("a client sent the unknown method {shown}"),
                        Some(redact(&value)),
                    );
                    Err(Box::new(err(
                        id,
                        RpcErrorCode::BadRequest,
                        format!("unknown method {name}; update turbid or the client so they match"),
                    )))
                }
                _ => Err(Box::new(err(
                    id,
                    RpcErrorCode::BadRequest,
                    format!("the request does not match the protocol ({e}); fix the request"),
                ))),
            }
        }
    }
}

/// Serves one connection until it closes or turns into an event stream.
async fn handle(shared: Arc<Shared>, stream: Stream) {
    let client_guard = ClientGuard::new(&shared);
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    let mut client: Option<String> = None;
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let req = match parse(&shared, &line) {
            Ok(req) => req,
            Err(reply) => {
                if send(&mut w, &reply).await.is_err() {
                    return;
                }
                continue;
            }
        };
        let id = req.id;
        let reply = match req.method {
            Method::Hello { client: name, .. } => {
                client = Some(name);
                to_value(
                    id,
                    &Hello {
                        daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
                        protocol: PROTOCOL_VERSION,
                    },
                )
            }
            _ if client.is_none() => err(
                id,
                RpcErrorCode::BadRequest,
                "the first request must be hello; send hello and retry",
            ),
            Method::Status => to_value(id, &shared.status()),
            Method::ContextLimit { backend, repo_dir } => to_value(
                id,
                &crate::infer::context_limit(&shared, &backend, repo_dir.as_deref()).await,
            ),
            Method::Infer(req) => {
                let guard = InflightGuard::new(&shared);
                let name = client.as_deref().unwrap_or("unknown");
                let reply = match crate::infer::infer(&shared, req, name).await {
                    Ok(resp) => to_value(id, &resp),
                    Err(e) => ServerMessage::Response(RpcResponse {
                        id,
                        result: None,
                        error: Some(e),
                    }),
                };
                let sent = send(&mut w, &reply).await;
                drop(guard);
                if sent.is_err() {
                    return;
                }
                continue;
            }
            Method::RecentTraces { limit } => {
                let traces = lock(&shared.traces).recent(limit);
                match traces {
                    Ok(t) => to_value(id, &t),
                    Err(e) => err(
                        id,
                        RpcErrorCode::Internal,
                        format!("could not read the trace store ({e}); check the data directory"),
                    ),
                }
            }
            Method::DayTotals { starts_ms, end_ms } => {
                let mut ends: Vec<i64> = starts_ms.iter().skip(1).copied().collect();
                ends.push(end_ms);
                let ordered = starts_ms.len() <= turbid_core::protocol::MAX_DAY_TOTALS
                    && starts_ms.iter().zip(&ends).all(|(a, b)| a < b);
                if ordered {
                    let days = lock(&shared.traces).totals_for(&starts_ms, end_ms);
                    match days {
                        Ok(d) => to_value(id, &d),
                        Err(e) => err(
                            id,
                            RpcErrorCode::Internal,
                            format!(
                                "could not read the trace store ({e}); check the data directory"
                            ),
                        ),
                    }
                } else {
                    err(
                        id,
                        RpcErrorCode::BadRequest,
                        format!(
                            "day_totals needs increasing starts before end_ms, at most {}",
                            turbid_core::protocol::MAX_DAY_TOTALS
                        ),
                    )
                }
            }
            Method::SetLive { key, value } => set_live(&shared, id, &key, &value),
            Method::Subscribe => {
                let rx = shared.events.subscribe();
                if send(&mut w, &ok(id, Value::Null)).await.is_err() {
                    return;
                }
                stream_events(rx, lines, w).await;
                return;
            }
            Method::Pin {
                session,
                target,
                force,
            } => pin(&shared, id, session, target, force),
            Method::Why { trace_id } => why(&shared, id, trace_id.as_deref()),
            Method::Probe { target } => {
                let _guard = InflightGuard::new(&shared);
                reply(
                    id,
                    crate::probes::probe(&shared, &target, Priority::Interactive).await,
                )
            }
            Method::Scorecards => match crate::probes::store(&shared).all() {
                Ok(cards) => to_value(id, &cards),
                Err(e) => err(
                    id,
                    RpcErrorCode::Internal,
                    format!("could not read the scorecards ({e:#}); check the data directory"),
                ),
            },
            Method::Proposals => reply(id, crate::tuning::list(&shared)),
            Method::DecideProposal { id: pid, approve } => {
                reply(id, crate::tuning::decide(&shared, &pid, approve).await)
            }
            Method::Tune => {
                if shared.config().features.tuner {
                    let _guard = InflightGuard::new(&shared);
                    reply(id, crate::tuning::tune(&shared).await)
                } else {
                    err(
                        id,
                        RpcErrorCode::BadRequest,
                        "the tuner is off; turn it on with `turbid feature tuner on`",
                    )
                }
            }
            Method::Incidents { state } => incidents(&shared, id, state),
            Method::SetIncidentState { id: iid, state } => {
                set_incident_state(&shared, id, &iid, state)
            }
            Method::Shadow { target, class, n } => {
                reply(id, crate::shadow::start(&shared, target, class, n))
            }
            Method::ShadowRuns => reply(id, crate::shadow::runs(&shared)),
            Method::Browse(_) | Method::BrowserAttach if !shared.config().features.navigate => err(
                id,
                RpcErrorCode::BadRequest,
                "Turbid Navigate is off; the user can turn it on with `turbid feature navigate on`",
            ),
            Method::Browse(req) => {
                let _guard = InflightGuard::new(&shared);
                match shared.browser.browse(req).await {
                    Ok(out) => to_value(id, &out),
                    Err(e) => err(id, RpcErrorCode::BadRequest, e),
                }
            }
            Method::BrowserAttach => {
                let Some(joined) = shared.browser.join() else {
                    let full = "too many browsers are connected";
                    if send(&mut w, &err(id, RpcErrorCode::BadRequest, full))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    continue;
                };
                if send(&mut w, &ok(id, Value::Null)).await.is_ok() {
                    // An open browser is no reason to keep an idle daemon running.
                    drop(client_guard);
                    shared.browser.attach(joined, lines, w).await;
                }
                return;
            }
            Method::Shutdown => {
                let sent = send(&mut w, &ok(id, Value::Null)).await;
                shared.request_stop();
                if sent.is_err() {
                    return;
                }
                continue;
            }
        };
        if send(&mut w, &reply).await.is_err() {
            return;
        }
    }
}

fn reply<T: serde::Serialize>(id: u64, r: Result<T, RpcError>) -> ServerMessage {
    match r {
        Ok(v) => to_value(id, &v),
        Err(e) => ServerMessage::Response(RpcResponse {
            id,
            result: None,
            error: Some(e),
        }),
    }
}

/// `SetLive`: `proxy.tokens.<sha256>` registers a per-run proxy token in memory only;
/// any other key goes to the live config layer, and setting `auth` starts the proxy when
/// it becomes `api-key`.
fn set_live(shared: &Arc<Shared>, id: u64, key: &str, value: &Value) -> ServerMessage {
    if let Some(hash) = key.strip_prefix(crate::routing::TOKEN_KEY_PREFIX) {
        return match shared.routing.set_token(hash, value) {
            Ok(()) => ok(id, Value::Null),
            Err(e) => err(id, RpcErrorCode::BadRequest, format!("{e:#}")),
        };
    }
    if let Err(e) = shared.set_live(key, value) {
        return err(
            id,
            RpcErrorCode::BadRequest,
            format!("could not set {key} ({e:#}); check the key and value"),
        );
    }
    crate::ensure_gpu_watcher(shared);
    if key == "auth"
        && let Err(e) = crate::proxy::ensure(shared)
    {
        return err(
            id,
            RpcErrorCode::BadRequest,
            format!("auth is set, but the API-key proxy could not start: {e:#}"),
        );
    }
    ok(id, Value::Null)
}

/// `Incidents`: newest first, only those in `state` when it is set.
fn incidents(shared: &Shared, id: u64, state: Option<IncidentState>) -> ServerMessage {
    match shared.incidents.list() {
        Ok(all) => {
            let list: Vec<Incident> = all
                .into_iter()
                .filter(|i| state.is_none_or(|s| i.state == s))
                .collect();
            to_value(id, &list)
        }
        Err(e) => err(
            id,
            RpcErrorCode::Internal,
            format!("could not read the incidents ({e:#}); check the data directory"),
        ),
    }
}

/// `SetIncidentState`: the incident in its new state, also broadcast as
/// `IncidentRecorded` so subscribers update it.
fn set_incident_state(shared: &Shared, id: u64, iid: &str, state: IncidentState) -> ServerMessage {
    match shared.incidents.get(iid) {
        Ok(Some(_)) => {}
        Ok(None) => {
            return err(
                id,
                RpcErrorCode::BadRequest,
                format!("no incident {iid}; list them with `turbid incidents`"),
            );
        }
        Err(e) => return err(id, RpcErrorCode::BadRequest, format!("{e:#}")),
    }
    let updated = shared
        .incidents
        .set_state(iid, state)
        .and_then(|()| shared.incidents.get(iid));
    match updated {
        Ok(Some(incident)) => {
            shared.broadcast(Event::IncidentRecorded {
                incident: incident.clone(),
            });
            to_value(id, &incident)
        }
        Ok(None) => err(
            id,
            RpcErrorCode::Internal,
            format!("incident {iid} vanished while it was updated; retry"),
        ),
        Err(e) => err(
            id,
            RpcErrorCode::Internal,
            format!("could not update incident {iid} ({e:#}); check the data directory"),
        ),
    }
}

/// `Pin`: a local target must name a configured backend.
fn pin(
    shared: &Arc<Shared>,
    id: u64,
    session: Option<String>,
    target: Option<Target>,
    force: bool,
) -> ServerMessage {
    // Leaving a live local pin, by clearing it or pinning to Claude, would send the history
    // of the sessions it covers to Claude on their next turn: only with `force`.
    let to_local = target.as_ref().is_some_and(|t| t.kind == TargetKind::Local);
    if !force && !to_local {
        let pins = shared.routing.pins();
        let find = |s: &Option<String>| pins.iter().find(|(k, _)| k == s).map(|(_, t)| t);
        // The session's own pin, else the global one it falls under (for `None`, the
        // global pin, which covers every session without a pin of its own).
        let covering = match &session {
            Some(_) => find(&session).or_else(|| find(&None)),
            None => find(&None),
        }
        .filter(|t| t.kind == TargetKind::Local)
        .map(ToString::to_string);
        if let Some(t) = covering {
            return err(
                id,
                RpcErrorCode::BadRequest,
                format!(
                    "a local pin ({t}) covers this; leaving it would send those sessions' history to Claude on their next turn. Start a new session for cloud work, or force it (--force)"
                ),
            );
        }
    }
    if let Some(t) = &target
        && t.kind == TargetKind::Local
    {
        let known = shared.config().backends.contains_key(&t.name)
            || (shared.injected && read(&shared.backends).contains_key(&t.name));
        if !known {
            return err(
                id,
                RpcErrorCode::BadRequest,
                format!(
                    "no backend named {}; pin a backend from `backends` in the turbid config",
                    t.name
                ),
            );
        }
    }
    // A pin is the user's choice: it also ends the escalation cool-offs it covers.
    lock(&shared.cooloffs).clear(session.as_deref());
    shared.routing.set_pin(session, target);
    if let Err(e) = shared.routing.save_pins(&shared.pins_file()) {
        tracing::warn!(error = %e, "could not save the pins; they last until the daemon restarts");
    }
    shared.broadcast(Event::ConfigChanged);
    ok(id, Value::Null)
}

/// `Why`: the trace and its routing explained, one sentence per line.
fn why(shared: &Shared, id: u64, trace_id: Option<&str>) -> ServerMessage {
    let found = {
        let traces = lock(&shared.traces);
        match trace_id {
            Some(t) => traces.by_id(t),
            None => traces.recent(1).map(|v| v.into_iter().next()),
        }
    };
    let trace = match found {
        Ok(Some(t)) => t,
        Ok(None) => {
            let message = match trace_id {
                Some(t) => format!("no trace {t}; list recent ones with `turbid traces`"),
                None => "no traces yet; send a request first".to_owned(),
            };
            return err(id, RpcErrorCode::BadRequest, message);
        }
        Err(e) => {
            return err(
                id,
                RpcErrorCode::Internal,
                format!("could not read the trace store ({e}); check the data directory"),
            );
        }
    };
    to_value(
        id,
        &WhyReport {
            explanation: explain(&trace),
            trace,
        },
    )
}

fn explain(t: &TraceRecord) -> Vec<String> {
    let class = serde_json::to_value(t.class)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let mut head = format!("A {class} request");
    if let Some(a) = &t.agent_type {
        head.push_str(&format!(" from agent {a}"));
    }
    if let Some(s) = &t.session {
        head.push_str(&format!(" in session {s}"));
    }
    match &t.rule {
        Some(r) => head.push_str(&format!(" went to {} by rule {r}.", t.target)),
        None => head.push_str(&format!(" went to {}.", t.target)),
    }
    let mut lines = vec![head];
    lines.extend(
        t.reason
            .split("; ")
            .filter(|s| !s.is_empty())
            .map(|s| format!("{s}.")),
    );
    match (t.verdict, &t.escalated_to) {
        (Verdict::Escalated, Some(to)) => lines.push(format!("It was served by {to} instead.")),
        (Verdict::Failed, _) => lines.push(format!(
            "It failed: {}.",
            t.detail.as_deref().unwrap_or("no detail")
        )),
        (Verdict::Paused, _) => lines.push("Local work was paused.".to_owned()),
        _ => {}
    }
    let mut size = format!("{} tokens in, {} out", t.tokens_in, t.tokens_out);
    if let Some(ms) = t.ttft_ms {
        size.push_str(&format!(", first token after {ms} ms"));
    }
    size.push_str(&format!(", {} ms in all.", t.duration_ms));
    lines.push(size);
    lines
}

/// Forwards events until the client hangs up. A lagging subscriber gets `ConfigChanged`
/// so it refetches state instead of being disconnected.
async fn stream_events(
    mut rx: broadcast::Receiver<Event>,
    mut lines: Lines<BufReader<ReadHalf>>,
    mut w: WriteHalf,
) {
    loop {
        let event = tokio::select! {
            got = rx.recv() => match got {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(_)) => Event::ConfigChanged,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            line = lines.next_line() => match line {
                Ok(Some(_)) => continue,
                _ => return,
            },
        };
        if send(&mut w, &ServerMessage::Event(EventEnvelope { event }))
            .await
            .is_err()
        {
            return;
        }
    }
}
