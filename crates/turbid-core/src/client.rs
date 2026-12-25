//! Socket client for the control protocol. Implemented by plan task T2.
//!
//! Each request uses its own short-lived connection: connect, `hello`, the request, then
//! read lines until the response carrying the request's id. `subscribe` keeps its
//! connection open and forwards events until the daemon hangs up.

use crate::incident::{Incident, IncidentState};
use crate::ipc::{ReadHalf, WriteHalf};
use crate::probe::Scorecard;
use crate::protocol::{
    BrowseReply, BrowseRequest, Event, Hello, InferRequest, InferResponse, Inference, Method,
    PROTOCOL_VERSION, RpcErrorCode, RpcRequest, RpcResponse, ServerMessage, ShadowRun,
    StatusReport, TraceRecord, WhyReport,
};
use crate::tuner::Proposal;
use crate::types::{RequestClass, Target};
use anyhow::Context as _;
use serde::de::DeserializeOwned;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};

pub struct ControlClient {
    pub socket: PathBuf,
    client: String,
    next_id: AtomicU64,
    /// Connecting plus `hello`.
    open_timeout: Duration,
    /// The reply to a quick request (not `infer`, `probe`, `tune` or `shadow`).
    reply_timeout: Duration,
}

/// How long connecting to the daemon and its `hello` may take.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the daemon may take to answer a quick request such as `status`.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(15);

/// Refuses a socket that another user owns. On Windows [`crate::ipc::connect`] itself checks who
/// answers.
#[cfg(unix)]
pub fn verify_socket(socket: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    match std::fs::metadata(socket) {
        Ok(meta) => check_socket_owner(socket, meta.uid(), own_uid()),
        Err(_) => Ok(()),
    }
}
#[cfg(windows)]
pub fn verify_socket(_socket: &std::path::Path) -> anyhow::Result<()> {
    Ok(())
}

/// The uid this client runs as: the owner of its data directory, else of `$HOME`. `None`
/// when neither exists.
#[cfg(unix)]
fn own_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    let data = crate::paths::Paths::resolve().ok().map(|p| p.data_dir);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    [data, home]
        .into_iter()
        .flatten()
        .find_map(|d| std::fs::metadata(d).ok())
        .map(|m| m.uid())
}

/// Refuses a socket that another user owns: talking to it would hand them every request.
#[cfg(unix)]
fn check_socket_owner(socket: &std::path::Path, owner: u32, me: Option<u32>) -> anyhow::Result<()> {
    match me {
        Some(me) if me != owner => anyhow::bail!(
            "the socket {} belongs to another user (uid {owner}); refusing to connect. Stop whatever created it and start turbid again",
            socket.display()
        ),
        _ => Ok(()),
    }
}

/// Lowercase hex sha256 of a per-run proxy token: the daemon is told this hash, never the
/// token itself.
pub fn token_hash(token: &str) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One open, greeted connection to the daemon.
struct Conn {
    lines: Lines<BufReader<ReadHalf>>,
    writer: WriteHalf,
}

impl ControlClient {
    /// Connect and exchange `hello`. Errors if no daemon listens, or if it does not answer
    /// within [`OPEN_TIMEOUT`].
    pub async fn connect(socket: PathBuf, client: &str) -> anyhow::Result<Self> {
        Self::connect_with(socket, client, OPEN_TIMEOUT, REPLY_TIMEOUT).await
    }

    /// [`ControlClient::connect`] with other limits.
    pub async fn connect_with(
        socket: PathBuf,
        client: &str,
        open_timeout: Duration,
        reply_timeout: Duration,
    ) -> anyhow::Result<Self> {
        let this = Self {
            socket,
            client: client.to_owned(),
            next_id: AtomicU64::new(1),
            open_timeout,
            reply_timeout,
        };
        this.open().await?;
        Ok(this)
    }

    fn silent(&self, limit: Duration) -> anyhow::Error {
        anyhow::anyhow!(
            "the turbid daemon on {} did not answer within {} s; it may be stuck: restart it with `turbid stop` and `turbid daemon`",
            self.socket.display(),
            limit.as_secs_f64().round()
        )
    }
    pub async fn status(&self) -> anyhow::Result<StatusReport> {
        self.call(Method::Status).await
    }
    pub async fn recent_traces(&self, limit: u32) -> anyhow::Result<Vec<TraceRecord>> {
        self.call(Method::RecentTraces { limit }).await
    }
    /// Trace totals per interval (see [`Method::DayTotals`]).
    pub async fn day_totals(
        &self,
        starts_ms: Vec<i64>,
        end_ms: i64,
    ) -> anyhow::Result<Vec<crate::trace::Totals>> {
        self.call(Method::DayTotals { starts_ms, end_ms }).await
    }
    pub async fn set_live(&self, key: &str, value: serde_json::Value) -> anyhow::Result<()> {
        self.call_unit(Method::SetLive {
            key: key.to_owned(),
            value,
        })
        .await
    }
    /// Opens a second connection and yields events until it closes.
    pub async fn subscribe(&self) -> anyhow::Result<tokio::sync::mpsc::Receiver<Event>> {
        let mut conn = self.open().await?;
        let id = self.send(&mut conn, Method::Subscribe).await?;
        self.wait_for(&mut conn, id).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(256);
        tokio::spawn(async move {
            loop {
                match conn.lines.next_line().await {
                    Ok(Some(line)) => match serde_json::from_str::<ServerMessage>(&line) {
                        Ok(ServerMessage::Event(env)) => {
                            if tx.send(env.event).await.is_err() {
                                return;
                            }
                        }
                        Ok(ServerMessage::Response(_)) => {}
                        Err(e) => tracing::warn!(error = %e, "skipping unreadable daemon event"),
                    },
                    Ok(None) => return,
                    Err(e) => {
                        tracing::warn!(error = %e, "daemon event stream failed");
                        return;
                    }
                }
            }
        });
        Ok(rx)
    }
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.call_unit(Method::Shutdown).await
    }
    /// Pins `session` (every session when `None`) to `target`; a `None` target goes back
    /// to automatic routing.
    pub async fn pin(&self, session: Option<&str>, target: Option<Target>) -> anyhow::Result<()> {
        self.pin_with(session, target, false).await
    }
    /// [`Self::pin`]; `force` also leaves a live local pin (the daemon refuses otherwise).
    pub async fn pin_with(
        &self,
        session: Option<&str>,
        target: Option<Target>,
        force: bool,
    ) -> anyhow::Result<()> {
        self.call_unit(Method::Pin {
            session: session.map(str::to_owned),
            target,
            force,
        })
        .await
    }
    /// Why trace `trace_id` (the latest when `None`) went where it did.
    pub async fn why(&self, trace_id: Option<&str>) -> anyhow::Result<WhyReport> {
        self.call(Method::Why {
            trace_id: trace_id.map(str::to_owned),
        })
        .await
    }
    /// Runs the admission suite against `target` and returns the stored scorecard.
    pub async fn probe(&self, target: Target) -> anyhow::Result<Scorecard> {
        self.call_long(Method::Probe { target }).await
    }
    /// The latest scorecard of every target.
    pub async fn scorecards(&self) -> anyhow::Result<Vec<Scorecard>> {
        self.call(Method::Scorecards).await
    }
    /// Every proposal, newest first.
    pub async fn proposals(&self) -> anyhow::Result<Vec<Proposal>> {
        self.call(Method::Proposals).await
    }
    /// Approves (writing its file) or rejects proposal `id`; returns it in its new state.
    pub async fn decide_proposal(&self, id: &str, approve: bool) -> anyhow::Result<Proposal> {
        self.call(Method::DecideProposal {
            id: id.to_owned(),
            approve,
        })
        .await
    }
    /// Runs the tuner now; returns the proposals it created.
    pub async fn tune(&self) -> anyhow::Result<Vec<Proposal>> {
        self.call_long(Method::Tune).await
    }
    /// Incidents, newest first; only those in `state` when it is set.
    pub async fn incidents(&self, state: Option<IncidentState>) -> anyhow::Result<Vec<Incident>> {
        self.call(Method::Incidents { state }).await
    }
    /// Moves incident `id` to `state`; returns it in its new state.
    pub async fn set_incident_state(
        &self,
        id: &str,
        state: IncidentState,
    ) -> anyhow::Result<Incident> {
        self.call(Method::SetIncidentState {
            id: id.to_owned(),
            state,
        })
        .await
    }
    /// Starts a shadow replay of the newest `n` captures of `class` against `target`;
    /// returns the run's id. The run finishes in the background.
    pub async fn shadow(
        &self,
        target: Target,
        class: RequestClass,
        n: Option<u32>,
    ) -> anyhow::Result<String> {
        self.call_long(Method::Shadow { target, class, n }).await
    }
    /// Every stored shadow run, newest first.
    pub async fn shadow_runs(&self) -> anyhow::Result<Vec<ShadowRun>> {
        self.call(Method::ShadowRuns).await
    }
    /// Runs steps in the user's browser (see [`Method::Browse`]).
    pub async fn browse(&self, req: BrowseRequest) -> anyhow::Result<BrowseReply> {
        self.call_long(Method::Browse(req)).await
    }
    /// A connection that carries the browser extension's messages from here on.
    pub async fn attach_browser(&self) -> anyhow::Result<(Lines<BufReader<ReadHalf>>, WriteHalf)> {
        let mut conn = self.open().await?;
        let id = self.send(&mut conn, Method::BrowserAttach).await?;
        tokio::time::timeout(self.reply_timeout, self.wait_for(&mut conn, id))
            .await
            .map_err(|_| self.silent(self.reply_timeout))??;
        Ok((conn.lines, conn.writer))
    }
    /// Lets the proxy accept `token` (as `authorization: Bearer` or `x-api-key`). Only its
    /// sha256 is sent; the daemon keeps it in memory.
    ///
    /// `repo_dir` is the directory the run started in: the proxy routes the token's
    /// requests (privacy included) by that repo's config. `None` uses the daemon's own.
    pub async fn register_token(
        &self,
        token: &str,
        repo_dir: Option<&std::path::Path>,
    ) -> anyhow::Result<()> {
        self.register_run_token(token, repo_dir, None).await
    }

    /// [`Self::register_token`] for a local-only run (`turbid run --local`): every request
    /// with this token goes to `local_only`, and nothing to Anthropic.
    pub async fn register_run_token(
        &self,
        token: &str,
        repo_dir: Option<&std::path::Path>,
        local_only: Option<&crate::types::Target>,
    ) -> anyhow::Result<()> {
        let dir = repo_dir.map(|d| {
            let d = std::path::absolute(d).unwrap_or_else(|_| d.to_path_buf());
            d.display().to_string()
        });
        let value = match (dir, local_only) {
            (dir, Some(t)) => serde_json::json!({"repo_dir": dir, "local_only": t.to_string()}),
            (Some(d), None) => serde_json::Value::String(d),
            (None, None) => serde_json::Value::Bool(true),
        };
        self.set_live(&format!("proxy.tokens.{}", token_hash(token)), value)
            .await
    }
    /// Makes the proxy refuse `token` again.
    pub async fn forget_token(&self, token: &str) -> anyhow::Result<()> {
        self.set_live(
            &format!("proxy.tokens.{}", token_hash(token)),
            serde_json::Value::Bool(false),
        )
        .await
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Connects and exchanges `hello`, checking the daemon's protocol version, within
    /// `open_timeout`.
    async fn open(&self) -> anyhow::Result<Conn> {
        tokio::time::timeout(self.open_timeout, self.open_inner())
            .await
            .map_err(|_| self.silent(self.open_timeout))?
    }

    async fn open_inner(&self) -> anyhow::Result<Conn> {
        verify_socket(&self.socket)?;
        let stream = crate::ipc::connect(&self.socket).await.map_err(|_| {
            anyhow::anyhow!(
                "no turbid daemon on {}; start one with `turbid daemon` or `turbid run`",
                self.socket.display()
            )
        })?;
        let (r, w) = stream.into_split();
        let mut conn = Conn {
            lines: BufReader::new(r).lines(),
            writer: w,
        };
        let id = self
            .send(
                &mut conn,
                Method::Hello {
                    client: self.client.clone(),
                    protocol: PROTOCOL_VERSION,
                },
            )
            .await?;
        let hello: Hello = decode(self.wait_for(&mut conn, id).await?)?;
        if hello.protocol != PROTOCOL_VERSION {
            anyhow::bail!(
                "daemon speaks protocol {}, this turbid speaks {}; restart the daemon",
                hello.protocol,
                PROTOCOL_VERSION
            );
        }
        Ok(conn)
    }

    async fn send(&self, conn: &mut Conn, method: Method) -> anyhow::Result<u64> {
        let id = self.next_id();
        let mut line = serde_json::to_string(&RpcRequest { id, method })
            .context("could not encode the request; this is a turbid bug, please report it")?;
        line.push('\n');
        conn.writer
            .write_all(line.as_bytes())
            .await
            .with_context(|| self.lost())?;
        Ok(id)
    }

    /// Reads lines until the response with `id`, skipping events and other responses.
    async fn wait_for(&self, conn: &mut Conn, id: u64) -> anyhow::Result<serde_json::Value> {
        loop {
            let line = conn
                .lines
                .next_line()
                .await
                .with_context(|| self.lost())?
                .ok_or_else(|| anyhow::anyhow!(self.lost()))?;
            let msg: ServerMessage = serde_json::from_str(&line).with_context(|| {
                format!(
                    "daemon on {} sent an unreadable reply; restart the daemon",
                    self.socket.display()
                )
            })?;
            match msg {
                ServerMessage::Response(RpcResponse {
                    id: got,
                    result,
                    error,
                }) if got == id => {
                    if let Some(e) = error {
                        return Err(anyhow::Error::new(RpcFailure {
                            code: e.code,
                            message: e.message,
                        }));
                    }
                    return Ok(result.unwrap_or(serde_json::Value::Null));
                }
                _ => {}
            }
        }
    }

    fn lost(&self) -> String {
        format!(
            "lost the connection to the turbid daemon on {}; check that it is still running",
            self.socket.display()
        )
    }

    /// A quick request: its reply must come within `reply_timeout`.
    async fn call<T: DeserializeOwned>(&self, method: Method) -> anyhow::Result<T> {
        let mut conn = self.open().await?;
        let id = self.send(&mut conn, method).await?;
        let reply = tokio::time::timeout(self.reply_timeout, self.wait_for(&mut conn, id))
            .await
            .map_err(|_| self.silent(self.reply_timeout))??;
        decode(reply)
    }

    /// A request that runs a model (`infer`, `probe`, `tune`, `shadow`): no limit on the
    /// reply, which comes when the work is done.
    async fn call_long<T: DeserializeOwned>(&self, method: Method) -> anyhow::Result<T> {
        let mut conn = self.open().await?;
        let id = self.send(&mut conn, method).await?;
        decode(self.wait_for(&mut conn, id).await?)
    }

    async fn call_unit(&self, method: Method) -> anyhow::Result<()> {
        self.call::<serde_json::Value>(method).await.map(|_| ())
    }
}

fn decode<T: DeserializeOwned>(v: serde_json::Value) -> anyhow::Result<T> {
    serde_json::from_value(v)
        .context("the daemon's reply did not match this turbid's protocol; restart the daemon")
}

#[async_trait::async_trait]
impl Inference for ControlClient {
    async fn infer(&self, req: InferRequest) -> anyhow::Result<InferResponse> {
        self.call_long(Method::Infer(req)).await
    }

    async fn context_limit(&self, backend: &str, repo_dir: Option<String>) -> Option<u32> {
        // An older daemon does not know the method: no limit, as before.
        self.call(Method::ContextLimit {
            backend: backend.to_owned(),
            repo_dir,
        })
        .await
        .ok()
        .flatten()
    }
}

/// The daemon answered a request with an [`crate::protocol::RpcError`]. It is the root cause
/// of the `anyhow` error the client returns, so callers can `downcast_ref::<RpcFailure>()`
/// and react to codes such as [`RpcErrorCode::Paused`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcFailure {
    pub code: RpcErrorCode,
    pub message: String,
}

impl std::fmt::Display for RpcFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcFailure {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AuthMode, Features, Mode};
    use crate::ipc::Listener as UnixListener;
    use crate::protocol::{
        EventEnvelope, Hello, Method, PROTOCOL_VERSION, RpcError, RpcRequest, RpcResponse,
        ServerMessage, Verdict,
    };
    use crate::types::{Priority, RequestClass};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// What the fake daemon does with one request: the messages it writes back, and whether
    /// it then hangs up.
    type Handler = Arc<dyn Fn(&RpcRequest) -> (Vec<ServerMessage>, bool) + Send + Sync>;

    struct Fake {
        _dir: tempfile::TempDir,
        socket: PathBuf,
        seen: Arc<Mutex<Vec<Method>>>,
    }

    fn ok(id: u64, v: serde_json::Value) -> ServerMessage {
        ServerMessage::Response(RpcResponse {
            id,
            result: Some(v),
            error: None,
        })
    }

    /// A fake daemon on a temp socket speaking newline-delimited JSON. It answers `hello`
    /// with `protocol` and hands every other request to `handler`.
    fn fake(protocol: u32, handler: Handler) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                let seen = seen2.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = BufReader::new(r).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let req: RpcRequest = serde_json::from_str(&line).unwrap();
                        seen.lock().unwrap().push(req.method.clone());
                        let (out, close) = match &req.method {
                            Method::Hello { .. } => (
                                vec![ok(
                                    req.id,
                                    serde_json::to_value(Hello {
                                        daemon_version: "0.0.0-test".into(),
                                        protocol,
                                    })
                                    .unwrap(),
                                )],
                                false,
                            ),
                            _ => handler(&req),
                        };
                        for m in out {
                            let mut s = serde_json::to_string(&m).unwrap();
                            s.push('\n');
                            w.write_all(s.as_bytes()).await.unwrap();
                        }
                        if close {
                            return;
                        }
                    }
                });
            }
        });
        Fake {
            _dir: dir,
            socket,
            seen,
        }
    }

    fn trace(id: &str) -> TraceRecord {
        TraceRecord {
            id: id.into(),
            ts_ms: 1,
            session: None,
            class: RequestClass::Mcp,
            agent_type: None,
            origin: Some("local_ask".into()),
            target: "local:qwen8b".into(),
            rule: None,
            reason: "test".into(),
            tokens_in: 10,
            tokens_out: 5,
            ttft_ms: None,
            duration_ms: 20,
            verdict: Verdict::Ok,
            detail: None,
            escalated_to: None,
            cost_avoided_usd: 0.0,
            guard: None,
            signals: Default::default(),
        }
    }

    fn infer_req() -> InferRequest {
        InferRequest {
            backend: "qwen8b".into(),
            priority: Priority::Interactive,
            class: RequestClass::Mcp,
            session: None,
            origin: Some("local_ask".into()),
            repo_dir: None,
            body: serde_json::json!({"messages": []}),
        }
    }

    #[tokio::test]
    async fn a_daemon_that_accepts_but_never_greets_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("mute.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let started = std::time::Instant::now();
        let err = ControlClient::connect_with(
            socket.clone(),
            "test",
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(200),
        )
        .await
        .err()
        .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert!(err.to_string().contains("did not answer"), "{err}");
        assert!(err.to_string().contains("mute.sock"), "{err}");
    }

    #[tokio::test]
    async fn a_quick_call_the_daemon_never_answers_times_out() {
        let f = fake(PROTOCOL_VERSION, Arc::new(|_| (vec![], false)));
        let c = ControlClient::connect_with(
            f.socket.clone(),
            "test",
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(200),
        )
        .await
        .unwrap();
        let err = c.status().await.unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{err}");
    }

    #[tokio::test]
    async fn connect_fails_fast_without_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("nothing.sock");
        let err = ControlClient::connect(socket.clone(), "test")
            .await
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            format!(
                "no turbid daemon on {}; start one with `turbid daemon` or `turbid run`",
                socket.display()
            )
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn socket_owned_by_another_user_is_refused() {
        let f = fake(PROTOCOL_VERSION, Arc::new(|_| (vec![], false)));
        // Needs root to hand the socket to another uid; elsewhere there is nothing to test.
        if std::os::unix::fs::chown(&f.socket, Some(65534), Some(65534)).is_err() {
            eprintln!("skipped: cannot chown without root");
            return;
        }
        let err = ControlClient::connect(f.socket.clone(), "test")
            .await
            .err()
            .expect("a socket owned by another user must be refused")
            .to_string();
        assert!(err.contains("belongs to another user"), "{err}");
        assert!(f.seen.lock().unwrap().is_empty(), "the client talked to it");
    }

    #[cfg(unix)]
    #[test]
    fn owner_check_compares_uids() {
        let p = std::path::Path::new("/run/turbid.sock");
        assert!(check_socket_owner(p, 1000, Some(1000)).is_ok());
        assert!(check_socket_owner(p, 1000, None).is_ok());
        let err = check_socket_owner(p, 0, Some(1000))
            .unwrap_err()
            .to_string();
        assert!(err.contains("belongs to another user (uid 0)"), "{err}");
    }

    #[tokio::test]
    async fn hello_rejects_other_protocol_version() {
        let f = fake(PROTOCOL_VERSION + 1, Arc::new(|_| (vec![], false)));
        let err = ControlClient::connect(f.socket.clone(), "test")
            .await
            .err()
            .unwrap();
        assert_eq!(
            err.to_string(),
            format!(
                "daemon speaks protocol {}, this turbid speaks {}; restart the daemon",
                PROTOCOL_VERSION + 1,
                PROTOCOL_VERSION
            )
        );
    }

    #[tokio::test]
    async fn hello_sends_client_name_and_protocol() {
        let f = fake(PROTOCOL_VERSION, Arc::new(|_| (vec![], false)));
        let c = ControlClient::connect(f.socket.clone(), "tui")
            .await
            .unwrap();
        assert_eq!(c.socket, f.socket);
        let seen = f.seen.lock().unwrap().clone();
        assert_eq!(
            seen.first(),
            Some(&Method::Hello {
                client: "tui".into(),
                protocol: PROTOCOL_VERSION
            })
        );
    }

    #[tokio::test]
    async fn status_round_trips() {
        let report = StatusReport {
            daemon_version: "0.0.0-test".into(),
            uptime_s: 42,
            mode: Mode::default(),
            auth: AuthMode::default(),
            features: Features::default(),
            backends: vec![],
            gpu_paused: None,
            repo_file: None,
            proxy: None,
            pins: vec![],
            escalations: vec![],
            open_incidents: 0,
            inflight: 0,
        };
        let r2 = report.clone();
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(move |req| (vec![ok(req.id, serde_json::to_value(&r2).unwrap())], false)),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        assert_eq!(c.status().await.unwrap(), report);
    }

    #[tokio::test]
    async fn recent_traces_passes_limit_and_skips_other_ids() {
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(|req| {
                let Method::RecentTraces { limit } = req.method else {
                    panic!("unexpected {:?}", req.method)
                };
                let rows: Vec<TraceRecord> = (0..limit).map(|i| trace(&format!("t{i}"))).collect();
                (
                    vec![
                        // An unrelated response and an event come first; the client must
                        // wait for its own id.
                        ok(req.id + 1000, serde_json::json!("noise")),
                        ServerMessage::Event(EventEnvelope {
                            event: Event::ConfigChanged,
                        }),
                        ok(req.id, serde_json::to_value(rows).unwrap()),
                    ],
                    false,
                )
            }),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        let rows = c.recent_traces(2).await.unwrap();
        assert_eq!(rows, vec![trace("t0"), trace("t1")]);
    }

    #[tokio::test]
    async fn set_live_sends_key_and_value() {
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(|req| {
                (
                    vec![ServerMessage::Response(RpcResponse {
                        id: req.id,
                        result: None,
                        error: None,
                    })],
                    false,
                )
            }),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        c.set_live("features.vault", serde_json::json!(true))
            .await
            .unwrap();
        let seen = f.seen.lock().unwrap().clone();
        assert!(seen.contains(&Method::SetLive {
            key: "features.vault".into(),
            value: serde_json::json!(true)
        }));
    }

    #[tokio::test]
    async fn shutdown_sends_shutdown() {
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(|req| (vec![ok(req.id, serde_json::Value::Null)], false)),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        c.shutdown().await.unwrap();
        assert!(f.seen.lock().unwrap().contains(&Method::Shutdown));
    }

    #[tokio::test]
    async fn infer_success_returns_body() {
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(|req| {
                let Method::Infer(r) = &req.method else {
                    panic!("unexpected {:?}", req.method)
                };
                assert_eq!(r.backend, "qwen8b");
                let resp = InferResponse {
                    body: serde_json::json!({"content": [{"type": "text", "text": "hi"}]}),
                    trace_id: "t-1".into(),
                    truncated: false,
                };
                (vec![ok(req.id, serde_json::to_value(resp).unwrap())], false)
            }),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        let resp = c.infer(infer_req()).await.unwrap();
        assert_eq!(resp.trace_id, "t-1");
        assert_eq!(resp.body["content"][0]["text"], "hi");
    }

    #[tokio::test]
    async fn infer_error_maps_to_rpc_failure() {
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(|req| {
                (
                    vec![ServerMessage::Response(RpcResponse {
                        id: req.id,
                        result: None,
                        error: Some(RpcError {
                            code: RpcErrorCode::Paused,
                            message: "local work is paused while another process uses the GPU"
                                .into(),
                        }),
                    })],
                    false,
                )
            }),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        let err = c.infer(infer_req()).await.err().unwrap();
        let failure = err.downcast_ref::<RpcFailure>().unwrap();
        assert_eq!(failure.code, RpcErrorCode::Paused);
        assert_eq!(
            err.root_cause().to_string(),
            "local work is paused while another process uses the GPU"
        );
    }

    fn scorecard() -> crate::probe::Scorecard {
        crate::probe::Scorecard {
            target: "local:qwen8b".parse().unwrap(),
            model: Some("qwen3:8b".into()),
            ts_ms: 5,
            results: vec![],
            passed_classes: vec![RequestClass::Auxiliary],
        }
    }

    fn proposal(state: crate::tuner::ProposalState) -> crate::tuner::Proposal {
        crate::tuner::Proposal {
            id: "p-0123456789ab".into(),
            created_ms: 1,
            title: "t".into(),
            rationale: "r".into(),
            evidence: vec!["t1".into()],
            target_file: crate::tuner::ProposalTarget::User,
            diff: String::new(),
            new_toml: String::new(),
            base_hash: String::new(),
            state,
        }
    }

    #[tokio::test]
    async fn m2_typed_methods_send_their_rpc_and_decode_the_reply() {
        use crate::protocol::WhyReport;
        use crate::tuner::ProposalState;
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(|req| {
                let v = match &req.method {
                    Method::Why { .. } => serde_json::to_value(WhyReport {
                        trace: trace("t1"),
                        explanation: vec!["because".into()],
                    })
                    .unwrap(),
                    Method::Probe { .. } => serde_json::to_value(scorecard()).unwrap(),
                    Method::Scorecards => serde_json::to_value(vec![scorecard()]).unwrap(),
                    Method::Proposals | Method::Tune => {
                        serde_json::to_value(vec![proposal(ProposalState::Open)]).unwrap()
                    }
                    Method::DecideProposal { approve, .. } => {
                        serde_json::to_value(proposal(if *approve {
                            ProposalState::Approved
                        } else {
                            ProposalState::Rejected
                        }))
                        .unwrap()
                    }
                    _ => serde_json::Value::Null,
                };
                (vec![ok(req.id, v)], false)
            }),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        let t: crate::types::Target = "local:qwen8b".parse().unwrap();
        c.pin(Some("s1"), Some(t.clone())).await.unwrap();
        c.pin(None, None).await.unwrap();
        let why = c.why(Some("t1")).await.unwrap();
        assert_eq!(why.trace.id, "t1");
        assert_eq!(why.explanation, ["because"]);
        c.why(None).await.unwrap();
        assert_eq!(c.probe(t.clone()).await.unwrap(), scorecard());
        assert_eq!(c.scorecards().await.unwrap(), vec![scorecard()]);
        assert_eq!(c.proposals().await.unwrap().len(), 1);
        assert_eq!(
            c.decide_proposal("p-0123456789ab", true)
                .await
                .unwrap()
                .state,
            ProposalState::Approved
        );
        assert_eq!(
            c.decide_proposal("p-0123456789ab", false)
                .await
                .unwrap()
                .state,
            ProposalState::Rejected
        );
        assert_eq!(c.tune().await.unwrap().len(), 1);
        c.register_token("secret-token", None).await.unwrap();
        c.register_token("secret-token", Some(std::path::Path::new("/work/repo")))
            .await
            .unwrap();
        c.forget_token("secret-token").await.unwrap();

        let seen: Vec<Method> = f
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|m| !matches!(m, Method::Hello { .. }))
            .cloned()
            .collect();
        // sha256("secret-token"), computed with `printf %s secret-token | sha256sum`.
        let hash = token_hash("secret-token");
        assert_eq!(
            hash,
            "930bbdc51b6aed5c2a5678fd6e28dee7a05e8a4b643cfc0b4427c3efb86c0d94"
        );
        assert_eq!(
            seen,
            vec![
                Method::Pin {
                    session: Some("s1".into()),
                    target: Some(t.clone()),
                    force: false,
                },
                Method::Pin {
                    session: None,
                    target: None,
                    force: false,
                },
                Method::Why {
                    trace_id: Some("t1".into())
                },
                Method::Why { trace_id: None },
                Method::Probe { target: t },
                Method::Scorecards,
                Method::Proposals,
                Method::DecideProposal {
                    id: "p-0123456789ab".into(),
                    approve: true
                },
                Method::DecideProposal {
                    id: "p-0123456789ab".into(),
                    approve: false
                },
                Method::Tune,
                Method::SetLive {
                    key: format!("proxy.tokens.{hash}"),
                    value: serde_json::json!(true)
                },
                Method::SetLive {
                    key: format!("proxy.tokens.{hash}"),
                    value: serde_json::json!(std::path::absolute("/work/repo").unwrap())
                },
                Method::SetLive {
                    key: format!("proxy.tokens.{hash}"),
                    value: serde_json::json!(false)
                },
            ]
        );
    }

    fn incident(state: crate::incident::IncidentState) -> crate::incident::Incident {
        crate::incident::Incident {
            id: "i-0123abcd".into(),
            kind: crate::incident::IncidentKind::GuardFailure,
            signature: "g".into(),
            title: "t".into(),
            first_seen_ms: 1,
            last_seen_ms: 2,
            count: 1,
            versions: crate::incident::Versions::default(),
            fixture: None,
            state,
            trace_id: None,
        }
    }

    fn shadow_run() -> crate::protocol::ShadowRun {
        crate::protocol::ShadowRun {
            id: "s-1".into(),
            target: "local:qwen8b".parse().unwrap(),
            class: RequestClass::Auxiliary,
            ts_ms: 3,
            samples: 1,
            agreed: 1,
            agreement: 1.0,
            details: vec![],
        }
    }

    #[tokio::test]
    async fn m3_typed_methods_send_their_rpc_and_decode_the_reply() {
        use crate::incident::IncidentState;
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(|req| {
                let v = match &req.method {
                    Method::Incidents { .. } => {
                        serde_json::to_value(vec![incident(IncidentState::Open)]).unwrap()
                    }
                    Method::SetIncidentState { state, .. } => {
                        serde_json::to_value(incident(*state)).unwrap()
                    }
                    Method::Shadow { .. } => serde_json::json!("s-1"),
                    Method::ShadowRuns => serde_json::to_value(vec![shadow_run()]).unwrap(),
                    _ => serde_json::Value::Null,
                };
                (vec![ok(req.id, v)], false)
            }),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        let t: crate::types::Target = "local:qwen8b".parse().unwrap();
        assert_eq!(
            c.incidents(None).await.unwrap(),
            vec![incident(IncidentState::Open)]
        );
        c.incidents(Some(IncidentState::Open)).await.unwrap();
        assert_eq!(
            c.set_incident_state("i-0123abcd", IncidentState::Dismissed)
                .await
                .unwrap()
                .state,
            IncidentState::Dismissed
        );
        assert_eq!(
            c.shadow(t.clone(), RequestClass::Auxiliary, Some(4))
                .await
                .unwrap(),
            "s-1"
        );
        c.shadow(t.clone(), RequestClass::Compaction, None)
            .await
            .unwrap();
        assert_eq!(c.shadow_runs().await.unwrap(), vec![shadow_run()]);

        let seen: Vec<Method> = f
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|m| !matches!(m, Method::Hello { .. }))
            .cloned()
            .collect();
        assert_eq!(
            seen,
            vec![
                Method::Incidents { state: None },
                Method::Incidents {
                    state: Some(IncidentState::Open)
                },
                Method::SetIncidentState {
                    id: "i-0123abcd".into(),
                    state: IncidentState::Dismissed
                },
                Method::Shadow {
                    target: t.clone(),
                    class: RequestClass::Auxiliary,
                    n: Some(4)
                },
                Method::Shadow {
                    target: t,
                    class: RequestClass::Compaction,
                    n: None
                },
                Method::ShadowRuns,
            ]
        );
    }

    #[tokio::test]
    async fn m3_methods_surface_the_daemons_bad_request() {
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(|req| {
                (
                    vec![ServerMessage::Response(RpcResponse {
                        id: req.id,
                        result: None,
                        error: Some(RpcError {
                            code: RpcErrorCode::BadRequest,
                            message:
                                "this daemon does not implement that method yet; update turbid"
                                    .into(),
                        }),
                    })],
                    false,
                )
            }),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        let err = c.shadow_runs().await.unwrap_err().to_string();
        assert!(err.contains("does not implement that method yet"), "{err}");
    }

    #[tokio::test]
    async fn subscribe_yields_events_then_closes() {
        let f = fake(
            PROTOCOL_VERSION,
            Arc::new(|req| match req.method {
                Method::Subscribe => (
                    vec![
                        ok(req.id, serde_json::Value::Null),
                        ServerMessage::Event(EventEnvelope {
                            event: Event::GpuPaused {
                                reason: "blender".into(),
                            },
                        }),
                        ServerMessage::Event(EventEnvelope {
                            event: Event::GpuResumed,
                        }),
                    ],
                    true,
                ),
                _ => panic!("unexpected {:?}", req.method),
            }),
        );
        let c = ControlClient::connect(f.socket.clone(), "test")
            .await
            .unwrap();
        let mut rx = c.subscribe().await.unwrap();
        assert_eq!(
            rx.recv().await,
            Some(Event::GpuPaused {
                reason: "blender".into()
            })
        );
        assert_eq!(rx.recv().await, Some(Event::GpuResumed));
        assert_eq!(rx.recv().await, None);
    }
}
