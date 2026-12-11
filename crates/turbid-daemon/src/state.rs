//! State shared by every connection and background task of one daemon.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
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
use turbid_core::trust::{self, TrustStore};

/// Capacity of the event channel; slower subscribers get a `ConfigChanged` resync.
const EVENT_CAPACITY: usize = 256;

/// Most per-repo configs kept; the cache is emptied when it grows past this.
const REPO_CONFIGS: usize = 64;

/// Identifies a resolved per-repo config: the repo file (canonical path), its trust
/// fingerprint, and whether that fingerprint was trusted when resolved.
type RepoKey = (Option<PathBuf>, Option<String>, bool);

pub(crate) struct Shared {
    pub paths: Paths,
    pub resolved: RwLock<Resolved>,
    /// Config inputs; `live` changes through `set_live`. Held for the whole of a reload, so
    /// reloads apply in the order they were asked for.
    pub sources: Mutex<Sources>,
    /// The daemon's own config's backends, by name (status and health checks).
    pub backends: RwLock<BTreeMap<String, Arc<dyn Backend>>>,
    /// Backend instances by server identity ([`server_key`]), shared by every config that
    /// names the same server.
    pub instances: Mutex<BTreeMap<String, Arc<dyn Backend>>>,
    /// One scheduler per server identity, created on first use.
    pub schedulers: Mutex<BTreeMap<String, Arc<Scheduler>>>,
    /// Configs resolved for the repos requests came from (`InferRequest::repo_dir`).
    pub repo_configs: Mutex<HashMap<RepoKey, Arc<Resolved>>>,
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
    /// Pins, sticky sessions, quota, proxy tokens and address (in memory only).
    pub routing: crate::routing::RoutingState,
    /// Held while a probe runs, so probes run one at a time.
    pub probe_lock: tokio::sync::Mutex<()>,
    /// Held while the tuner runs or a proposal is decided.
    pub tune_lock: tokio::sync::Mutex<()>,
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
    match config::find_repo_file(start_dir) {
        Some(file) => is_trusted(paths, &file),
        None => false,
    }
}

/// Whether `file`'s current fingerprint is trusted; an unreadable store means no.
pub(crate) fn is_trusted(paths: &Paths, file: &Path) -> bool {
    match TrustStore::new(&paths.trust_store()).is_trusted(file) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "could not read the trust store; treating the repo file as untrusted");
            false
        }
    }
}

/// The physical server a backend config points at: kind, URL and model. Injected test
/// backends are identified by name.
pub(crate) fn server_key(injected: bool, name: &str, cfg: Option<&BackendConfig>) -> String {
    match cfg {
        Some(b) if !injected => {
            let kind = serde_json::to_value(b.kind)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("{:?}", b.kind));
            format!(
                "{kind}|{}|{}",
                b.url.trim_end_matches('/'),
                b.model.as_deref().unwrap_or("")
            )
        }
        _ => format!("injected|{name}"),
    }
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
        let built_from_config = injected.is_none();
        let this = Arc::new(Self {
            incidents: IncidentLog::new(&paths.incidents_dir()),
            paths,
            sources: Mutex::new(sources),
            backends: RwLock::new(injected.unwrap_or_default()),
            instances: Mutex::new(BTreeMap::new()),
            schedulers: Mutex::new(BTreeMap::new()),
            repo_configs: Mutex::new(HashMap::new()),
            traces: Mutex::new(traces),
            events,
            started: Instant::now(),
            inflight: AtomicU32::new(0),
            clients: AtomicU32::new(0),
            last_active: Mutex::new(Instant::now()),
            health: Mutex::new(BTreeMap::new()),
            gpu_paused: Mutex::new(None),
            gpu_probe,
            gpu_watcher_running: AtomicBool::new(false),
            injected: is_injected,
            seen_unknown_fields: Mutex::new(HashSet::new()),
            stop,
            tasks: Mutex::new(Vec::new()),
            routing: crate::routing::RoutingState::default(),
            probe_lock: tokio::sync::Mutex::new(()),
            tune_lock: tokio::sync::Mutex::new(()),
            resolved: RwLock::new(Resolved::default()),
        });
        if built_from_config {
            this.install_backends(&resolved.config);
        }
        *write(&this.resolved) = resolved;
        Ok(this)
    }

    /// The instance serving backend `name` as `cfg` describes it, built on first use and
    /// shared with every other config naming the same server.
    pub fn instance(&self, name: &str, cfg: &BackendConfig) -> anyhow::Result<Arc<dyn Backend>> {
        let key = server_key(false, name, Some(cfg));
        let mut pool = lock(&self.instances);
        if let Some(b) = pool.get(&key) {
            return Ok(b.clone());
        }
        let b = turbid_backends::backend::from_config(name, cfg)?;
        pool.insert(key, b.clone());
        Ok(b)
    }

    /// Points the daemon's own backends at the instances for `cfg` (enabled ones only);
    /// build failures become health details.
    fn install_backends(&self, cfg: &config::Config) {
        let mut built = BTreeMap::new();
        let mut failed = BTreeMap::new();
        for (name, b) in &cfg.backends {
            if !b.enabled {
                continue;
            }
            match self.instance(name, b) {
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
        *write(&self.backends) = built;
        let mut health = lock(&self.health);
        for (name, h) in failed {
            health.insert(name, h);
        }
    }

    /// The config a request from `repo_dir` sees: user file, that repo's file (its gated
    /// keys only when its current fingerprint is trusted, checked now) and the daemon's live
    /// layer. `None` is the daemon's own config.
    pub fn config_for(&self, repo_dir: Option<&str>) -> anyhow::Result<Arc<Resolved>> {
        let Some(dir) = repo_dir else {
            return Ok(Arc::new(read(&self.resolved).clone()));
        };
        let dir = PathBuf::from(dir);
        let repo_file = config::find_repo_file(&dir);
        let (file, fingerprint, trusted) = match &repo_file {
            Some(f) => {
                let fp = trust::fingerprint(f).ok();
                let trusted = fp.is_some() && is_trusted(&self.paths, f);
                (
                    Some(std::fs::canonicalize(f).unwrap_or_else(|_| f.clone())),
                    fp,
                    trusted,
                )
            }
            None => (None, None, false),
        };
        let key: RepoKey = (file, fingerprint, trusted);
        let sources = lock(&self.sources);
        if let Some(r) = lock(&self.repo_configs).get(&key) {
            return Ok(r.clone());
        }
        let resolved = Arc::new(config::load(&Sources {
            user_file: sources.user_file.clone(),
            start_dir: Some(dir.clone()),
            live: sources.live.clone(),
            repo_trusted: trusted,
        })?);
        drop(sources);
        // The file must not have changed between the trust check and the load.
        if let Some(f) = &repo_file
            && trust::fingerprint(f).ok() != key.1
        {
            anyhow::bail!("{} changed while it was being read; retry", f.display());
        }
        let mut cache = lock(&self.repo_configs);
        if cache.len() >= REPO_CONFIGS {
            cache.clear();
        }
        cache.insert(key, resolved.clone());
        Ok(resolved)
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

    /// The scheduler for the server identified by `key`, created with `slots` and the
    /// current GPU pause applied.
    pub fn scheduler(&self, key: &str, slots: u32) -> Arc<Scheduler> {
        let mut map = lock(&self.schedulers);
        if let Some(s) = map.get(key) {
            return s.clone();
        }
        let s = Scheduler::new(slots);
        if let Some(reason) = lock(&self.gpu_paused).clone() {
            s.pause(reason);
        }
        map.insert(key.to_owned(), s.clone());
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
        let key = server_key(self.injected, name, Some(cfg));
        let sched = lock(&self.schedulers).get(&key).cloned();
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
            proxy: lock(&self.routing.proxy_addr).map(|a| a.to_string()),
            pins: self.routing.pins(),
            // Filled once the daemon tracks cool-offs and incidents (T7).
            escalations: Vec::new(),
            open_incidents: 0,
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

    /// Sets a live-layer key and reloads the config, re-checking the repo file's trust.
    /// The config lock is held until everything is stored, so concurrent calls apply in
    /// order. On error nothing changes.
    pub fn set_live(&self, key: &str, value: &serde_json::Value) -> anyhow::Result<()> {
        let v = config::json_to_toml(value)?;
        let mut sources = lock(&self.sources);
        let mut next = sources.clone();
        config::set_dotted(&mut next.live, key, v)?;
        next.repo_trusted = next
            .start_dir
            .as_deref()
            .is_some_and(|d| repo_trusted(&self.paths, d));
        let resolved = config::load(&next)?;
        *sources = next;
        if !self.injected {
            self.install_backends(&resolved.config);
        }
        *write(&self.resolved) = resolved;
        lock(&self.repo_configs).clear();
        drop(sources);
        self.broadcast(Event::ConfigChanged);
        Ok(())
    }

    /// Reloads the config from its files (after an approved proposal wrote one), re-checking
    /// the repo file's trust. On error nothing changes.
    pub fn reload(&self) -> anyhow::Result<()> {
        let mut sources = lock(&self.sources);
        let mut next = sources.clone();
        next.repo_trusted = next
            .start_dir
            .as_deref()
            .is_some_and(|d| repo_trusted(&self.paths, d));
        let resolved = config::load(&next)?;
        *sources = next;
        if !self.injected {
            self.install_backends(&resolved.config);
        }
        *write(&self.resolved) = resolved;
        lock(&self.repo_configs).clear();
        drop(sources);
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
