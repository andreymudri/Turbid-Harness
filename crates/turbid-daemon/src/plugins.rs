//! Plugin host (ADR-007): starts each configured plugin executable once and speaks
//! newline-delimited JSON-RPC 2.0 to it over stdio, with the types of
//! [`turbid_core::plugin`].
//!
//! Every hook call has a `plugins.budget_ms` timeout and fails open: a timeout, a crashed or
//! missing plugin, a reply that is not JSON-RPC, an error reply or a result the hook rejects
//! means that plugin's answer is ignored, logged at warn and counted in [`PluginStats`].
//! A plugin whose process exits is started again after 1 s, 2 s, 4 s … (capped at 60 s; the
//! wait goes back to 1 s once a process has run for 60 s). Plugin stderr goes to the daemon
//! log, one line per entry, tagged with the plugin name. Bodies and prompts are never logged.

use crate::state::lock;
use futures::StreamExt as _;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt as _;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio_util::codec::{FramedRead, LinesCodec, LinesCodecError};
use turbid_core::config::Plugins;
use turbid_core::plugin::{
    EVENT, EventParams, REQUEST, ROUTE, RequestParams, RequestResult, RouteParams, RouteResult,
    RpcCall, RpcReply, STREAM_END, StreamEndParams, StreamEndResult, apply_route,
};
use turbid_core::protocol::TraceRecord;
use turbid_core::types::Target;

/// Longest line read from a plugin's stdout or stderr; longer lines are skipped.
const MAX_LINE: usize = 1024 * 1024;
/// Lines (calls and events) queued for one plugin before events are dropped.
const QUEUE: usize = 256;
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// Wait before trying a busy (ETXTBSY) executable again.
const ETXTBSY_RETRY: Duration = Duration::from_millis(20);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Counters for one plugin executable, for `status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PluginStats {
    /// The executable as written in config.
    pub name: String,
    /// Whether its process is up.
    pub running: bool,
    /// Hook calls made (`route`, `request`, `stream_end`).
    pub calls: u64,
    /// Calls whose answer was ignored for a reason other than a timeout.
    pub failures: u64,
    /// Calls that took longer than `budget_ms`.
    pub timeouts: u64,
    /// Times the process was started again after it exited or could not start.
    pub restarts: u64,
    /// Stdout lines that were not a JSON-RPC reply.
    pub bad_lines: u64,
    /// `event` notifications not sent because the plugin was down or its queue was full.
    pub dropped_events: u64,
}

/// The running plugins. Cloning shares them; the processes stop when the last clone drops.
#[derive(Clone)]
pub struct PluginHost {
    inner: Arc<Inner>,
}

struct Inner {
    route: Vec<Arc<Plugin>>,
    request: Vec<Arc<Plugin>>,
    stream_end: Vec<Arc<Plugin>>,
    event: Vec<Arc<Plugin>>,
    /// Each distinct executable once, in config order.
    all: Vec<Arc<Plugin>>,
    budget: Duration,
    tasks: Vec<AbortHandle>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

struct Plugin {
    name: String,
    out: mpsc::Sender<String>,
    pending: Mutex<HashMap<u64, oneshot::Sender<RpcReply>>>,
    next_id: AtomicU64,
    running: AtomicBool,
    stats: Mutex<PluginStats>,
}

enum CallError {
    Timeout,
    Failed(String),
}

impl PluginHost {
    /// Starts every executable named in `cfg` once (a leading `~` is the home directory).
    /// `trusted` says whether the config these lists come from may start programs; when it
    /// is false nothing is started and every hook leaves its input alone. Must be called
    /// inside a tokio runtime.
    pub fn start(cfg: &Plugins, trusted: bool) -> PluginHost {
        let budget = Duration::from_millis(u64::from(cfg.budget_ms.max(1)));
        if !trusted {
            let configured = cfg.route.len() + cfg.request.len() + cfg.stream_end.len();
            if configured + cfg.event.len() > 0 {
                tracing::warn!("plugins are configured in an untrusted file; none were started");
            }
            return Self::empty(budget);
        }
        let home = turbid_core::platform::home_dir();
        let mut by_name: HashMap<String, Arc<Plugin>> = HashMap::new();
        let mut all = Vec::new();
        let mut tasks = Vec::new();
        let mut resolve = |list: &[String]| -> Vec<Arc<Plugin>> {
            list.iter()
                .map(|name| {
                    by_name
                        .entry(name.clone())
                        .or_insert_with(|| {
                            let (tx, rx) = mpsc::channel(QUEUE);
                            let plugin = Arc::new(Plugin {
                                name: name.clone(),
                                out: tx,
                                pending: Mutex::new(HashMap::new()),
                                next_id: AtomicU64::new(1),
                                running: AtomicBool::new(false),
                                stats: Mutex::new(PluginStats {
                                    name: name.clone(),
                                    ..PluginStats::default()
                                }),
                            });
                            let path = expand_home(name, home.as_deref());
                            let handle = tokio::spawn(crate::in_panic_scope(supervise(
                                plugin.clone(),
                                path,
                                Arc::new(tokio::sync::Mutex::new(rx)),
                            )));
                            tasks.push(handle.abort_handle());
                            all.push(plugin.clone());
                            plugin
                        })
                        .clone()
                })
                .collect()
        };
        let route = resolve(&cfg.route);
        let request = resolve(&cfg.request);
        let stream_end = resolve(&cfg.stream_end);
        let event = resolve(&cfg.event);
        PluginHost {
            inner: Arc::new(Inner {
                route,
                request,
                stream_end,
                event,
                all,
                budget,
                tasks,
            }),
        }
    }

    fn empty(budget: Duration) -> PluginHost {
        PluginHost {
            inner: Arc::new(Inner {
                route: Vec::new(),
                request: Vec::new(),
                stream_end: Vec::new(),
                event: Vec::new(),
                all: Vec::new(),
                budget,
                tasks: Vec::new(),
            }),
        }
    }

    /// Waits up to `timeout` for every plugin process to be up; false if one is not.
    pub async fn ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self
                .inner
                .all
                .iter()
                .all(|p| p.running.load(Ordering::SeqCst))
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Counters for each distinct plugin executable, in config order.
    pub fn stats(&self) -> Vec<PluginStats> {
        self.inner
            .all
            .iter()
            .map(|p| {
                let mut s = lock(&p.stats).clone();
                s.running = p.running.load(Ordering::SeqCst);
                s
            })
            .collect()
    }

    /// Runs the `route` plugins in config order, each seeing the list the previous one left.
    /// A veto returns an empty list at once. A result naming a target that was not a
    /// candidate, or an empty list without a veto, is ignored.
    pub async fn route(&self, params: RouteParams) -> Vec<Target> {
        let mut candidates = params.candidates.clone();
        for plugin in &self.inner.route {
            let call = RouteParams {
                candidates: candidates.clone(),
                ..params.clone()
            };
            let Some(result) = self.call::<RouteResult, _>(plugin, ROUTE, &call).await else {
                continue;
            };
            match apply_route(&candidates, &result) {
                Ok(_) if result.veto.is_some() => {
                    tracing::info!(
                        plugin = %plugin.name,
                        reason = result.veto.as_deref().unwrap_or_default(),
                        "a route plugin vetoed the candidates"
                    );
                    return Vec::new();
                }
                Ok(list) if list.is_empty() => {
                    plugin.reject("it returned no candidates without a veto");
                }
                Ok(list) => candidates = list,
                Err(e) => plugin.reject(&e),
            }
        }
        candidates
    }

    /// Runs the `request` plugins in config order, each seeing the body the previous one
    /// left. `None` when no plugin changed it. A body that is not a JSON object is ignored.
    pub async fn request(&self, params: RequestParams) -> Option<Value> {
        let mut body = params.body;
        let mut changed = false;
        for plugin in &self.inner.request {
            let call = RequestParams {
                class: params.class,
                body: body.clone(),
            };
            let Some(result) = self.call::<RequestResult, _>(plugin, REQUEST, &call).await else {
                continue;
            };
            match result.body {
                Some(new) if new.is_object() => {
                    if new != body {
                        body = new;
                        changed = true;
                    }
                }
                Some(_) => plugin.reject("the rewritten body is not a JSON object"),
                None => {}
            }
        }
        changed.then_some(body)
    }

    /// Runs every `stream_end` plugin; true when at least one asks to escalate.
    pub async fn stream_end(&self, params: StreamEndParams) -> bool {
        let mut escalate = false;
        for plugin in &self.inner.stream_end {
            if let Some(r) = self
                .call::<StreamEndResult, _>(plugin, STREAM_END, &params)
                .await
            {
                escalate |= r.escalate;
            }
        }
        escalate
    }

    /// Sends `trace` to the `event` plugins as a notification, without waiting. A plugin
    /// that is down or has a full queue misses it (counted in `dropped_events`).
    pub fn event(&self, trace: &TraceRecord) {
        if self.inner.event.is_empty() {
            return;
        }
        let params = match serde_json::to_value(EventParams {
            trace: trace.clone(),
        }) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "could not encode a trace for the event plugins");
                return;
            }
        };
        let line = match serde_json::to_string(&RpcCall::notification(EVENT, params)) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "could not encode a trace for the event plugins");
                return;
            }
        };
        for plugin in &self.inner.event {
            let sent =
                plugin.running.load(Ordering::SeqCst) && plugin.out.try_send(line.clone()).is_ok();
            if !sent {
                lock(&plugin.stats).dropped_events += 1;
            }
        }
    }

    /// One hook call with the budget; `None` (logged and counted) when its answer is ignored.
    async fn call<T: DeserializeOwned, P: Serialize>(
        &self,
        plugin: &Plugin,
        method: &str,
        params: &P,
    ) -> Option<T> {
        lock(&plugin.stats).calls += 1;
        let params = match serde_json::to_value(params) {
            Ok(v) => v,
            Err(e) => {
                plugin.reject(&format!("the call could not be encoded: {e}"));
                return None;
            }
        };
        match plugin.call(method, params, self.inner.budget).await {
            Ok(reply) => match reply.into_result::<T>() {
                Ok(r) => Some(r),
                Err(e) => {
                    plugin.reject(&e);
                    None
                }
            },
            Err(CallError::Timeout) => {
                lock(&plugin.stats).timeouts += 1;
                tracing::warn!(
                    plugin = %plugin.name,
                    method,
                    budget_ms = self.inner.budget.as_millis() as u64,
                    "plugin did not answer within the budget; ignoring it"
                );
                None
            }
            Err(CallError::Failed(e)) => {
                plugin.reject(&e);
                None
            }
        }
    }
}

impl Plugin {
    fn reject(&self, why: &str) {
        lock(&self.stats).failures += 1;
        tracing::warn!(plugin = %self.name, reason = why, "ignoring the plugin's answer");
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<RpcReply, CallError> {
        if !self.running.load(Ordering::SeqCst) {
            return Err(CallError::Failed("the plugin is not running".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let line = serde_json::to_string(&RpcCall::new(id, method, params))
            .map_err(|e| CallError::Failed(format!("the call could not be encoded: {e}")))?;
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        let result = tokio::time::timeout(budget, async {
            self.out
                .send(line)
                .await
                .map_err(|_| "the plugin is not running".to_owned())?;
            rx.await
                .map_err(|_| "the plugin exited before it answered".to_owned())
        })
        .await;
        lock(&self.pending).remove(&id);
        match result {
            Err(_) => Err(CallError::Timeout),
            Ok(Err(e)) => Err(CallError::Failed(e)),
            Ok(Ok(reply)) => Ok(reply),
        }
    }

    /// Hands a stdout line to the call waiting for its id.
    fn dispatch(&self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let reply = match serde_json::from_str::<RpcReply>(line) {
            Ok(r) => r,
            Err(e) => {
                lock(&self.stats).bad_lines += 1;
                tracing::warn!(plugin = %self.name, error = %e, "plugin wrote a line that is not a JSON-RPC reply");
                return;
            }
        };
        let waiter = reply.id.and_then(|id| lock(&self.pending).remove(&id));
        if let Some(tx) = waiter {
            let _ = tx.send(reply);
        }
    }
}

/// `~` and `~/…` resolved against `home`; anything else as written.
fn expand_home(entry: &str, home: Option<&Path>) -> PathBuf {
    match (entry, home) {
        ("~", Some(h)) => h.to_path_buf(),
        (e, Some(h)) if e.starts_with("~/") => h.join(&e[2..]),
        (e, _) => PathBuf::from(e),
    }
}

/// The wait before the next start: 1 s after a process that ran for 60 s or more (or on the
/// first failure), otherwise double the previous wait, at most 60 s.
fn next_backoff(previous: Option<Duration>, ran_for: Duration) -> Duration {
    match previous {
        Some(p) if ran_for < MAX_BACKOFF => (p * 2).min(MAX_BACKOFF),
        _ => FIRST_BACKOFF,
    }
}

/// Keeps one plugin process running for as long as the host lives.
async fn supervise(
    plugin: Arc<Plugin>,
    path: PathBuf,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<String>>>,
) {
    let mut backoff = None;
    let mut first = true;
    loop {
        if !first {
            lock(&plugin.stats).restarts += 1;
        }
        first = false;
        let started = Instant::now();
        match spawn(&path).await {
            Ok(child) => serve(&plugin, child, &rx).await,
            Err(e) => {
                tracing::warn!(plugin = %plugin.name, error = %e, "could not start the plugin");
            }
        }
        let wait = next_backoff(backoff, started.elapsed());
        backoff = Some(wait);
        tracing::warn!(
            plugin = %plugin.name,
            retry_in_s = wait.as_secs(),
            "the plugin is not running; starting it again later"
        );
        tokio::time::sleep(wait).await;
        // Lines queued while it was down were for a process that is gone.
        let mut queue = rx.lock().await;
        while queue.try_recv().is_ok() {}
    }
}

/// Starts the plugin. An executable just written may still be open for writing in another
/// process (a fork racing the write inherits the descriptor) and fail with ETXTBSY; that is
/// tried once more after `ETXTBSY_RETRY`. Windows says the file is in use, also while a virus
/// scanner reads it.
async fn spawn(path: &Path) -> std::io::Result<Child> {
    let start = || {
        Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    };
    match start() {
        Err(e)
            if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                || (cfg!(windows) && e.raw_os_error() == Some(32)) =>
        {
            tokio::time::sleep(ETXTBSY_RETRY).await;
            start()
        }
        other => other,
    }
}

/// Serves one process until it exits or its pipes break, then kills it.
async fn serve(
    plugin: &Arc<Plugin>,
    mut child: Child,
    rx: &Arc<tokio::sync::Mutex<mpsc::Receiver<String>>>,
) {
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        tracing::warn!(plugin = %plugin.name, "the plugin started without stdio pipes");
        let _ = child.kill().await;
        return;
    };
    if let Some(stderr) = child.stderr.take() {
        let name = plugin.name.clone();
        tokio::spawn(crate::in_panic_scope(async move {
            let mut lines = FramedRead::new(stderr, LinesCodec::new_with_max_length(MAX_LINE));
            while let Some(line) = lines.next().await {
                match line {
                    Ok(l) => tracing::info!(plugin = %name, "{l}"),
                    Err(LinesCodecError::MaxLineLengthExceeded) => {}
                    Err(LinesCodecError::Io(_)) => break,
                }
            }
        }));
    }
    let mut writer = tokio::spawn(crate::in_panic_scope(write_lines(rx.clone(), stdin)));
    plugin.running.store(true, Ordering::SeqCst);
    let mut lines = FramedRead::new(stdout, LinesCodec::new_with_max_length(MAX_LINE));
    loop {
        tokio::select! {
            line = lines.next() => match line {
                Some(Ok(l)) => plugin.dispatch(&l),
                Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                    lock(&plugin.stats).bad_lines += 1;
                }
                Some(Err(LinesCodecError::Io(_))) | None => break,
            },
            _ = &mut writer => break,
        }
    }
    plugin.running.store(false, Ordering::SeqCst);
    writer.abort();
    // Waiting calls fail now instead of at their timeout.
    lock(&plugin.pending).clear();
    let _ = child.start_kill();
    match child.wait().await {
        Ok(status) => tracing::warn!(plugin = %plugin.name, %status, "the plugin exited"),
        Err(e) => tracing::warn!(plugin = %plugin.name, error = %e, "the plugin exited"),
    }
}

/// Writes queued lines to the plugin's stdin until a write fails or the host is gone.
async fn write_lines(rx: Arc<tokio::sync::Mutex<mpsc::Receiver<String>>>, mut stdin: ChildStdin) {
    let mut rx = rx.lock().await;
    while let Some(mut line) = rx.recv().await {
        line.push('\n');
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_is_expanded_only_at_the_start() {
        let home = Path::new("/home/me");
        assert_eq!(
            expand_home("~/plugins/x", Some(home)),
            Path::new("/home/me/plugins/x")
        );
        assert_eq!(expand_home("~", Some(home)), home);
        assert_eq!(expand_home("/opt/~/x", Some(home)), Path::new("/opt/~/x"));
        assert_eq!(expand_home("~other/x", Some(home)), Path::new("~other/x"));
        assert_eq!(expand_home("~/x", None), Path::new("~/x"));
    }

    #[test]
    fn backoff_doubles_to_a_minute_and_resets_after_a_long_run() {
        let short = Duration::from_millis(10);
        let mut wait = None;
        let mut seen = Vec::new();
        for _ in 0..9 {
            let w = next_backoff(wait, short);
            seen.push(w.as_secs());
            wait = Some(w);
        }
        assert_eq!(seen, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(
            next_backoff(Some(MAX_BACKOFF), Duration::from_secs(61)),
            FIRST_BACKOFF
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_freshly_written_executable_still_busy_is_tried_again() {
        use std::io::Write as _;
        use turbid_core::fsutil::OpenOptionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin");
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&path)
            .unwrap();
        f.write_all(b"#!/bin/sh\nexit 0\n").unwrap();
        // Still open for writing: exec fails with ETXTBSY until it is closed, 5 ms from now.
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            drop(f);
        });
        let child = spawn(&path).await;
        closer.join().unwrap();
        let mut child = child.unwrap();
        assert!(child.wait().await.unwrap().success());
    }
}
