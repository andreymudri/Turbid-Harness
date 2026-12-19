//! The Turbid daemon (ADR-003, ADR-021): control socket, backends, GPU scheduler, traces,
//! incidents (plan M1 task T6); and, from M2, the API-key proxy with per-request routing,
//! admission probes and the Tuner (plan M2 task T3).
//!
//! Files the daemon keeps under the data directory besides traces and incidents:
//! `scorecards.json` (probe results), `proposals/` (Tuner proposals) and `fingerprints.db`
//! (fingerprints of local-only content, read by the proxy for privacy routing).
//!
//! From M3: [`plugins::PluginHost`] runs the plugin hooks (ADR-007),
//! [`otel::OtelExporter`] exports traces as OTLP/HTTP JSON spans (ADR-023), and shadow
//! replay (ADR-012) keeps its runs in `shadow_runs.json` under the data directory.

mod infer;
pub mod otel;
pub mod plugins;
pub mod prefix_cache;
mod probes;
mod proxy;
mod routing;
pub mod served_ctx;
mod server;
mod shadow;
mod state;
mod tuning;
pub mod tunnel;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use turbid_backends::backend::{Backend, Health};
use turbid_backends::gpu::GpuProbe;
use turbid_core::incident::{IncidentKind, IncidentLog};
use turbid_core::paths::Paths;
use turbid_core::protocol::Event;

use state::{Shared, lock};

pub struct DaemonOptions {
    pub paths: Paths,
    /// Directory used to find the repo `.turbid.toml` (usually the cwd at start).
    pub start_dir: PathBuf,
    /// Pre-bound listener (systemd socket activation); `None` binds `paths.control_socket()`.
    pub listener: Option<std::os::unix::net::UnixListener>,
    /// `None` uses the nvidia-smi probe when `features.gpu_scheduler` is on.
    pub gpu: Option<Arc<dyn GpuProbe>>,
    /// Test hook: use these backends instead of building them from config.
    pub backends: Option<BTreeMap<String, Arc<dyn Backend>>>,
    /// Exit after this long with no connected clients and no in-flight work.
    pub idle_exit: Option<Duration>,
}

/// `run` failed because another daemon already answers on the control socket. The CLI maps
/// it to [`ALREADY_RUNNING_EXIT`] so `turbid run` can tell a lost start race from a crash.
#[derive(Debug)]
pub struct AlreadyRunning {
    pub socket: PathBuf,
}

impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a turbid daemon is already running on {}; stop it with `turbid daemon stop` first",
            self.socket.display()
        )
    }
}

impl std::error::Error for AlreadyRunning {}

/// Exit code of `turbid daemon` when another daemon already runs.
pub const ALREADY_RUNNING_EXIT: u8 = 3;

const GPU_POLL: Duration = Duration::from_secs(3);
const HEALTH_POLL: Duration = Duration::from_secs(10);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const TRACE_DAYS: u32 = 30;
/// A foreign process holding at least this much VRAM pauses local work.
const FOREIGN_THRESHOLD_MB: u64 = 512;

/// Run until `shutdown` is requested, a signal arrives, or `idle_exit` elapses.
pub async fn run(opts: DaemonOptions) -> anyhow::Result<()> {
    install_panic_hook();
    let scope = PanicScope::Daemon(Arc::new(opts.paths.incidents_dir()));
    PANIC_SCOPE.scope(scope, run_daemon(opts)).await
}

async fn run_daemon(opts: DaemonOptions) -> anyhow::Result<()> {
    let DaemonOptions {
        paths,
        start_dir,
        listener,
        gpu,
        backends,
        idle_exit,
    } = opts;
    let from_systemd = listener.is_some();
    let socket = paths.control_socket();
    let listener = match listener {
        Some(l) => server::adopt(l)?,
        None => server::bind(&socket)?,
    };
    // Remove the socket file on every exit path once it is ours (not systemd's), and only
    // while it is still the file this daemon bound.
    let _socket_guard = if from_systemd {
        None
    } else {
        Some(SocketFile::bound(socket.clone())?)
    };

    let _pid_guard = PidFile::write(paths.pid_file());
    // Before any backend starts: ssh forwards an earlier daemon left would hold its ports.
    tunnel::kill_stale(&paths.data_dir.join(state::TUNNELS_PID));
    let shared = Shared::new(paths, &start_dir, backends, gpu)?;
    tracing::info!(socket = %socket.display(), "turbid daemon listening");

    spawn_task(&shared, health_poller(shared.clone()));
    spawn_task(&shared, trace_pruner(shared.clone()));
    spawn_task(&shared, probes::reprober(shared.clone()));
    spawn_task(&shared, tuning::tuner_loop(shared.clone()));
    ensure_gpu_watcher(&shared);
    // API-key mode: a proxy that cannot start is reported, not fatal; the control socket
    // still serves and `status` shows no proxy address.
    if let Err(e) = proxy::ensure(&shared) {
        tracing::warn!(error = %e, "the API-key proxy did not start");
    }

    let result = server::serve(shared.clone(), listener, idle_exit).await;
    shared.abort_tasks();
    tracing::info!("turbid daemon stopped");
    result
}

/// Take a listener passed by systemd (`LISTEN_FDS`), if any.
pub fn listener_from_env() -> anyhow::Result<Option<std::os::unix::net::UnixListener>> {
    let mut fds = listenfd::ListenFd::from_env();
    fds.take_unix_listener(0).map_err(|e| {
        anyhow::anyhow!(
            "could not take the socket passed by systemd ({e}); check that turbid.socket is a Unix stream socket"
        )
    })
}

/// Deletes the control socket file when dropped, unless another daemon has replaced it
/// since (compared by device and inode recorded at bind time).
struct SocketFile {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl SocketFile {
    fn bound(path: PathBuf) -> anyhow::Result<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(&path).map_err(|e| {
            anyhow::anyhow!(
                "could not read the socket {} just bound ({e}); check the runtime directory",
                path.display()
            )
        })?;
        Ok(Self {
            path,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt as _;
        match std::fs::symlink_metadata(&self.path) {
            Ok(m) if m.dev() == self.dev && m.ino() == self.ino => {}
            Ok(_) => {
                tracing::info!(socket = %self.path.display(), "socket now belongs to another daemon; leaving it");
                return;
            }
            Err(_) => return,
        }
        if let Err(e) = std::fs::remove_file(&self.path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(socket = %self.path.display(), error = %e, "could not remove the socket file");
        }
    }
}

/// `<runtime_dir>/turbid.pid` (mode 0600) holding this process id while the daemon runs.
/// Removed on drop only while it still holds this process id, so a daemon that replaced
/// this one keeps its record.
struct PidFile {
    path: PathBuf,
    pid: String,
}

impl PidFile {
    /// Best effort: a daemon that cannot write its pid file still serves.
    fn write(path: PathBuf) -> Option<Self> {
        let pid = std::process::id().to_string();
        match turbid_core::fsutil::write_atomic(
            &path,
            format!("{pid}\n").as_bytes(),
            turbid_core::fsutil::PRIVATE_FILE,
        )
        .and_then(|()| turbid_core::fsutil::set_mode(&path, turbid_core::fsutil::PRIVATE_FILE))
        {
            Ok(()) => Some(Self { path, pid }),
            Err(e) => {
                tracing::warn!(error = %e, "could not write the pid file");
                None
            }
        }
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        let ours = std::fs::read_to_string(&self.path).is_ok_and(|t| t.trim() == self.pid);
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The pid recorded in `<runtime_dir>/turbid.pid`, if the file exists and parses.
pub fn read_pid_file(paths: &Paths) -> Option<u32> {
    std::fs::read_to_string(paths.pid_file())
        .ok()
        .and_then(|t| t.trim().parse().ok())
}

pub(crate) fn spawn_task<F>(shared: &Shared, fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let handle = tokio::spawn(in_panic_scope(fut));
    lock(&shared.tasks).push(handle.abort_handle());
}

/// Starts the GPU watcher when `features.gpu_scheduler` is on and it is not running yet.
pub(crate) fn ensure_gpu_watcher(shared: &Arc<Shared>) {
    if !shared.config().features.gpu_scheduler {
        return;
    }
    if shared.gpu_watcher_running.swap(true, Ordering::SeqCst) {
        return;
    }
    spawn_task(shared, gpu_watcher(shared.clone()));
}

/// Every 3 s, pauses local work while a foreign process holds the GPU. Stops (and lifts its
/// pause) when the toggle is turned off.
async fn gpu_watcher(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(GPU_POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if !shared.config().features.gpu_scheduler {
            shared.set_gpu_pause(None);
            shared.gpu_watcher_running.store(false, Ordering::SeqCst);
            return;
        }
        match shared.gpu_probe.snapshot().await {
            Ok(Some(snap)) => {
                shared.set_gpu_pause(turbid_backends::gpu::pause_reason(
                    &snap,
                    FOREIGN_THRESHOLD_MB,
                ));
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "GPU probe failed"),
        }
    }
}

/// Every 10 s, checks each backend and broadcasts the ones whose health changed.
async fn health_poller(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(HEALTH_POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let backends: Vec<_> = state::read(&shared.backends)
            .iter()
            .map(|(n, b)| (n.clone(), b.clone()))
            .collect();
        for (name, backend) in backends {
            let health = match tokio::time::timeout(HEALTH_TIMEOUT, backend.health()).await {
                Ok(Ok(h)) => h,
                Ok(Err(e)) => Health {
                    ok: false,
                    version: None,
                    detail: Some(e.to_string()),
                },
                Err(_) => Health {
                    ok: false,
                    version: None,
                    detail: Some("health check timed out after 5 s".into()),
                },
            };
            // A tunnel that is down says why better than the refused connection does.
            let health = match shared.tunnel_state(&name) {
                Some(state @ tunnel::TunnelState::Down { .. }) => Health {
                    ok: false,
                    version: None,
                    detail: Some(format!("ssh tunnel {}", state.describe())),
                },
                _ => health,
            };
            let changed = lock(&shared.health).insert(name.clone(), health.clone()) != Some(health);
            if changed {
                let cfg = state::read(&shared.resolved)
                    .config
                    .backends
                    .get(&name)
                    .cloned();
                if let Some(cfg) = cfg {
                    shared.broadcast(Event::Backend(shared.backend_status(&name, &cfg)));
                }
            }
        }
    }
}

/// Daily, deletes traces older than 30 days.
async fn trace_pruner(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(PRUNE_EVERY);
    loop {
        tick.tick().await;
        match lock(&shared.traces).prune(TRACE_DAYS) {
            Ok(n) if n > 0 => tracing::info!(removed = n, "pruned old traces"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "could not prune traces"),
        }
    }
}

tokio::task_local! {
    /// Which daemon a task belongs to, for the panic hook.
    static PANIC_SCOPE: PanicScope;
}

/// What the panic hook does with a panic in a task.
#[derive(Debug, Clone)]
pub(crate) enum PanicScope {
    /// A task of the daemon whose incidents live in this folder: record it there.
    Daemon(Arc<PathBuf>),
    /// A task whose panic its owner records (a proxy request handler, through its join
    /// error, with the trace id): the hook records nothing.
    Handled,
}

static HOOK: std::sync::Once = std::sync::Once::new();

/// Max characters of a panic message kept in the incident.
const PANIC_MESSAGE_CHARS: usize = 300;

/// Installs, once per process, the hook that records a daemon task's panic as an incident.
/// Panics outside any daemon task (other threads, tests) and in [`PanicScope::Handled`]
/// tasks are not recorded.
fn install_panic_hook() {
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            record_panic(info);
            previous(info);
        }));
    });
}

/// `fut` in the panic scope of the task spawning it, so a spawned task's panic is recorded
/// for the same daemon.
pub(crate) fn in_panic_scope<F: std::future::Future>(
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    let scope = PANIC_SCOPE.try_with(Clone::clone).ok();
    async move {
        match scope {
            Some(scope) => PANIC_SCOPE.scope(scope, fut).await,
            None => fut.await,
        }
    }
}

/// `fut` in a scope whose panics the hook leaves to its owner.
pub(crate) fn panic_handled<F: std::future::Future>(
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    PANIC_SCOPE.scope(PanicScope::Handled, fut)
}

/// Records a `panic` incident with the message and location only.
fn record_panic(info: &std::panic::PanicHookInfo<'_>) {
    let Ok(PanicScope::Daemon(dir)) = PANIC_SCOPE.try_with(Clone::clone) else {
        return;
    };
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic with a non-text payload".to_owned());
    let message: String = message.chars().take(PANIC_MESSAGE_CHARS).collect();
    let (signature, location) = match info.location() {
        Some(l) => (
            format!("{}:{}", l.file(), l.line()),
            format!("{}:{}:{}", l.file(), l.line(), l.column()),
        ),
        None => ("unknown".to_owned(), "unknown".to_owned()),
    };
    let fixture = serde_json::json!({"message": message, "location": location});
    let _ = IncidentLog::new(&dir).record(
        IncidentKind::Panic,
        &signature,
        &format!("the daemon panicked at {location}"),
        state::versions(),
        Some(fixture),
    );
}
