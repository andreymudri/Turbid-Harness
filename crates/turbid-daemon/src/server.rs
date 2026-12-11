//! The control socket: binding, the accept loop and one task per connection.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context as _;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use turbid_core::incident::{IncidentKind, redact};
use turbid_core::protocol::{
    Event, EventEnvelope, Hello, Method, PROTOCOL_VERSION, RpcError, RpcErrorCode, RpcRequest,
    RpcResponse, ServerMessage,
};

use crate::state::{ClientGuard, InflightGuard, Shared, lock};

/// Method names this daemon understands, for telling "unknown method" from "bad params".
const KNOWN_METHODS: &[&str] = &[
    "hello",
    "status",
    "infer",
    "recent_traces",
    "set_live",
    "subscribe",
    "shutdown",
];

/// Wraps a listener handed over by systemd.
pub(crate) fn adopt(listener: std::os::unix::net::UnixListener) -> anyhow::Result<UnixListener> {
    listener
        .set_nonblocking(true)
        .context("could not use the socket passed by systemd; restart turbid.socket")?;
    UnixListener::from_std(listener)
        .context("could not use the socket passed by systemd; restart turbid.socket")
}

/// Binds `path` (parent 0700 and owned by this user, socket 0600), replacing a stale socket
/// file and refusing to touch one a daemon still answers on.
pub(crate) fn bind(path: &Path) -> anyhow::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        private_socket_dir(parent)?;
    }
    if std::fs::symlink_metadata(path).is_ok() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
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
    let listener = UnixListener::bind(path).with_context(|| {
        format!(
            "could not listen on {}; check that the runtime directory is writable",
            path.display()
        )
    })?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).with_context(|| {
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
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    turbid_core::fsutil::create_private_dir(dir).with_context(|| {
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
    // Our uid is the owner of a file we just created.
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
    let me = created
        .with_context(|| {
            format!(
                "could not create a file in {}; check that the runtime directory is writable",
                dir.display()
            )
        })?
        .uid();
    check_owner(dir, meta.uid(), me)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).with_context(|| {
        format!(
            "could not restrict the socket directory {} to your user; fix its owner or permissions",
            dir.display()
        )
    })
}

/// Refuses a socket directory whose owner is not `me`.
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
    listener: UnixListener,
    idle_exit: Option<Duration>,
) -> anyhow::Result<()> {
    let mut stop = shared.stop.subscribe();
    let mut sigterm = signal(SignalKind::terminate())
        .context("could not install the SIGTERM handler; check the process limits")?;
    let mut sigint = signal(SignalKind::interrupt())
        .context("could not install the SIGINT handler; check the process limits")?;
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let s = shared.clone();
                    conns.spawn(handle(s, stream));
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

async fn send(w: &mut OwnedWriteHalf, msg: &ServerMessage) -> std::io::Result<()> {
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
                    shared.record_incident(
                        IncidentKind::UnparsedEvent,
                        name,
                        &format!("a client sent the unknown method {name}"),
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
async fn handle(shared: Arc<Shared>, stream: UnixStream) {
    let _client = ClientGuard::new(&shared);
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
            Method::SetLive { key, value } => match shared.set_live(&key, &value) {
                Ok(()) => {
                    crate::ensure_gpu_watcher(&shared);
                    ok(id, Value::Null)
                }
                Err(e) => err(
                    id,
                    RpcErrorCode::BadRequest,
                    format!("could not set {key} ({e:#}); check the key and value"),
                ),
            },
            Method::Subscribe => {
                let rx = shared.events.subscribe();
                if send(&mut w, &ok(id, Value::Null)).await.is_err() {
                    return;
                }
                stream_events(rx, lines, w).await;
                return;
            }
            Method::Pin { .. }
            | Method::Why { .. }
            | Method::Probe { .. }
            | Method::Scorecards
            | Method::Proposals
            | Method::DecideProposal { .. }
            | Method::Tune => err(
                id,
                RpcErrorCode::BadRequest,
                "this daemon does not implement that method yet; update turbid",
            ),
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

/// Forwards events until the client hangs up. A lagging subscriber gets `ConfigChanged`
/// so it refetches state instead of being disconnected.
async fn stream_events(
    mut rx: broadcast::Receiver<Event>,
    mut lines: Lines<BufReader<OwnedReadHalf>>,
    mut w: OwnedWriteHalf,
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
