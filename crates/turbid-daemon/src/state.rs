//! State shared by every connection and background task of one daemon.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

use anyhow::Context as _;
use tokio::sync::{broadcast, watch};
use turbid_backends::backend::{Backend, Health};
use turbid_backends::gpu::{GpuProbe, NvidiaSmi};
use turbid_backends::scheduler::Scheduler;
use turbid_core::config::{self, BackendConfig, Resolved, Sources};
use turbid_core::incident::{IncidentKind, IncidentLog, Versions};
use turbid_core::paths::Paths;
use turbid_core::protocol::{BackendStatus, Event, IncidentSummary, StatusReport};
use turbid_core::trace::TraceStore;
use turbid_core::trust::TrustStore;

/// Capacity of the event channel; slower subscribers get a `ConfigChanged` resync.
const EVENT_CAPACITY: usize = 256;

pub(crate) struct Shared {
    pub paths: Paths,
    pub resolved: RwLock<Resolved>,
    /// Config inputs; `live` changes through `set_live`.
    pub sources: Mutex<Sources>,
    pub backends: RwLock<BTreeMap<String, Arc<dyn Backend>>>,
    /// One scheduler per backend, created on first use.
    pub schedulers: Mutex<BTreeMap<String, Arc<Scheduler>>>,
    pub traces: Mutex<TraceStore>,
    pub incidents: IncidentLog,
    pub events: broadcast::Sender<Event>,
    pub started: Instant,
    pub inflight: AtomicU32,
    /// Open control connections.
    pub clients: AtomicU32,
    /// Last time a connection opened or closed or a request finished (for `idle_exit`).
    pub last_active: Mutex<Instant>,
    /// Last health check result per backend, and build errors for backends that failed.
    pub health: Mutex<BTreeMap<String, Health>>,
    pub gpu_paused: Mutex<Option<String>>,
    pub gpu_probe: Arc<dyn GpuProbe>,
    pub gpu_watcher_running: AtomicBool,
    /// Backends came from `DaemonOptions.backends` (tests); config changes do not rebuild them.
    pub injected: bool,
    /// Unknown response fields already recorded as incidents.
    pub seen_unknown_fields: Mutex<HashSet<String>>,
    /// Set to `true` to ask the accept loop to stop.
    pub stop: watch::Sender<bool>,
    /// Background tasks, aborted when the daemon exits.
    pub tasks: Mutex<Vec<tokio::task::AbortHandle>>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn read<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn write<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub(crate) fn versions() -> Versions {
    Versions {
        turbid: env!("CARGO_PKG_VERSION").to_owned(),
        claude_code: None,
        backend: None,
    }
}

/// Whether the repo file found from `start_dir` is trusted in its current content.
fn repo_trusted(paths: &Paths, start_dir: &Path) -> bool {
    let Some(file) = config::find_repo_file(start_dir) else {
        return false;
    };
    match TrustStore::new(&paths.trust_store()).is_trusted(&file) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "could not read the trust store; treating the repo file as untrusted");
            false
        }
    }
}

/// Builds every enabled backend; failures are returned as health details.
fn build_backends(
    cfg: &config::Config,
) -> (BTreeMap<String, Arc<dyn Backend>>, BTreeMap<String, Health>) {
    let mut built = BTreeMap::new();
    let mut failed = BTreeMap::new();
    for (name, b) in &cfg.backends {
        if !b.enabled {
            continue;
        }
        match turbid_backends::backend::from_config(name, b) {
            Ok(backend) => {
                built.insert(name.clone(), backend);
            }
            Err(e) => {
                tracing::warn!(backend = %name, error = %e, "backend not started");
                failed.insert(
                    name.clone(),
                    Health {
                        ok: false,
                        version: None,
                        detail: Some(e.to_string()),
                    },
                );
            }
        }
    }
    (built, failed)
}

impl Shared {
    pub fn new(
        paths: Paths,
        start_dir: &Path,
        injected: Option<BTreeMap<String, Arc<dyn Backend>>>,
        gpu: Option<Arc<dyn GpuProbe>>,
    ) -> anyhow::Result<Arc<Self>> {
        let sources = Sources {
            user_file: Some(paths.user_config()),
            start_dir: Some(start_dir.to_path_buf()),
            live: Default::default(),
            repo_trusted: repo_trusted(&paths, start_dir),
        };
        let resolved = config::load(&sources)?;
        let is_injected = injected.is_some();
        let (backends, health) = match injected {
            Some(map) => (map, BTreeMap::new()),
            None => build_backends(&resolved.config),
        };
        let traces = TraceStore::open(&paths.traces_db()).with_context(|| {
            format!(
                "could not open the trace store {}; check that the data directory is writable",
                paths.traces_db().display()
            )
        })?;
        let gpu_probe = gpu.unwrap_or_else(|| {
            Arc::new(NvidiaSmi {
                binary: "nvidia-smi".into(),
            })
        });
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (stop, _) = watch::channel(false);
        Ok(Arc::new(Self {
            incidents: IncidentLog::new(&paths.incidents_dir()),
            paths,
            resolved: RwLock::new(resolved),
            sources: Mutex::new(sources),
            backends: RwLock::new(backends),
            schedulers: Mutex::new(BTreeMap::new()),
            traces: Mutex::new(traces),
            events,
            started: Instant::now(),
            inflight: AtomicU32::new(0),
            clients: AtomicU32::new(0),
            last_active: Mutex::new(Instant::now()),
            health: Mutex::new(health),
            gpu_paused: Mutex::new(None),
            gpu_probe,
            gpu_watcher_running: AtomicBool::new(false),
            injected: is_injected,
            seen_unknown_fields: Mutex::new(HashSet::new()),
            stop,
            tasks: Mutex::new(Vec::new()),
        }))
    }

    pub fn config(&self) -> config::Config {
        read(&self.resolved).config.clone()
    }

    pub fn touch(&self) {
        *lock(&self.last_active) = Instant::now();
    }

    pub fn request_stop(&self) {
        self.stop.send_replace(true);
    }

    /// Sends an event to subscribers; having none is fine.
    pub fn broadcast(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// The scheduler for `name`, created with the configured slots (or the backend's own
    /// count) and the current GPU pause applied.
    pub fn scheduler(&self, name: &str, backend: &dyn Backend) -> Arc<Scheduler> {
        let mut map = lock(&self.schedulers);
        if let Some(s) = map.get(name) {
            return s.clone();
        }
        let slots = read(&self.resolved)
            .config
            .backends
            .get(name)
            .map(|b| b.slots)
            .unwrap_or_else(|| backend.capabilities().slots);
        let s = Scheduler::new(slots);
        if let Some(reason) = lock(&self.gpu_paused).clone() {
            s.pause(reason);
        }
        map.insert(name.to_owned(), s.clone());
        s
    }

    /// Pauses (`Some`) or resumes (`None`) every scheduler and broadcasts the change.
    pub fn set_gpu_pause(&self, reason: Option<String>) {
        let mut current = lock(&self.gpu_paused);
        if *current == reason {
            return;
        }
        *current = reason.clone();
        drop(current);
        let scheds: Vec<_> = lock(&self.schedulers).values().cloned().collect();
        match reason {
            Some(r) => {
                for s in &scheds {
                    s.pause(r.clone());
                }
                tracing::info!(reason = %r, "local work paused");
                self.broadcast(Event::GpuPaused { reason: r });
            }
            None => {
                for s in &scheds {
                    s.resume();
                }
                tracing::info!("local work resumed");
                self.broadcast(Event::GpuResumed);
            }
        }
    }

    pub fn backend_status(&self, name: &str, cfg: &BackendConfig) -> BackendStatus {
        let health = lock(&self.health).get(name).cloned();
        let sched = lock(&self.schedulers).get(name).cloned();
        let (healthy, detail) = match (&health, cfg.enabled) {
            (_, false) => (false, Some("disabled in config".to_owned())),
            (Some(h), true) => (h.ok, h.detail.clone()),
            (None, true) => (false, Some("not checked yet".to_owned())),
        };
        BackendStatus {
            name: name.to_owned(),
            kind: cfg.kind,
            healthy,
            enabled: cfg.enabled,
            model: cfg.model.clone(),
            context: cfg.context,
            slots: cfg.slots,
            busy: sched.as_ref().map_or(0, |s| s.busy()),
            queued: sched.as_ref().map_or(0, |s| s.queued()),
            detail,
        }
    }

    pub fn status(&self) -> StatusReport {
        let resolved = read(&self.resolved).clone();
        let cfg = &resolved.config;
        StatusReport {
            daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
            uptime_s: self.started.elapsed().as_secs(),
            mode: cfg.mode,
            auth: cfg.auth,
            features: cfg.features.clone(),
            backends: cfg
                .backends
                .iter()
                .map(|(name, b)| self.backend_status(name, b))
                .collect(),
            gpu_paused: lock(&self.gpu_paused).clone(),
            repo_file: resolved.repo_file.map(|p| p.display().to_string()),
        }
    }

    /// Records an incident and tells subscribers; a failure to write is only logged.
    pub fn record_incident(
        &self,
        kind: IncidentKind,
        signature: &str,
        title: &str,
        fixture: Option<serde_json::Value>,
    ) {
        match self
            .incidents
            .record(kind, signature, title, versions(), fixture)
        {
            Ok(i) => self.broadcast(Event::Incident(IncidentSummary {
                id: i.id,
                title: i.title,
                count: i.count,
            })),
            Err(e) => tracing::warn!(error = %e, "could not record an incident"),
        }
    }

    /// Sets a live-layer key and reloads the config. On error nothing changes.
    pub fn set_live(&self, key: &str, value: &serde_json::Value) -> anyhow::Result<()> {
        let v = config::json_to_toml(value)?;
        let mut sources = lock(&self.sources);
        let mut next = sources.clone();
        config::set_dotted(&mut next.live, key, v)?;
        let resolved = config::load(&next)?;
        *sources = next;
        drop(sources);
        if !self.injected {
            let (built, failed) = build_backends(&resolved.config);
            *write(&self.backends) = built;
            let mut health = lock(&self.health);
            for (name, h) in failed {
                health.insert(name, h);
            }
        }
        *write(&self.resolved) = resolved;
        self.broadcast(Event::ConfigChanged);
        Ok(())
    }

    /// Whether the daemon has had no clients and no work for at least `idle`.
    pub fn idle_for(&self, idle: std::time::Duration) -> bool {
        self.clients.load(Ordering::SeqCst) == 0
            && self.inflight.load(Ordering::SeqCst) == 0
            && lock(&self.last_active).elapsed() >= idle
    }

    pub fn abort_tasks(&self) {
        for t in lock(&self.tasks).drain(..) {
            t.abort();
        }
    }
}

/// Counts one open connection while alive.
pub(crate) struct ClientGuard(Arc<Shared>);

impl ClientGuard {
    pub fn new(shared: &Arc<Shared>) -> Self {
        shared.clients.fetch_add(1, Ordering::SeqCst);
        shared.touch();
        Self(shared.clone())
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

/// Counts one in-flight request while alive.
pub(crate) struct InflightGuard(Arc<Shared>);

impl InflightGuard {
    pub fn new(shared: &Arc<Shared>) -> Self {
        shared.inflight.fetch_add(1, Ordering::SeqCst);
        Self(shared.clone())
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}
