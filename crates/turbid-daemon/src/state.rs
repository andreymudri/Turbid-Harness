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
use turbid_core::guard::CooloffMap;
use turbid_core::incident::{Incident, IncidentKind, IncidentLog, IncidentState, Versions};
use turbid_core::paths::Paths;
use turbid_core::protocol::{BackendStatus, Event, IncidentSummary, StatusReport};
use turbid_core::schema_dialect::QuirkStore;
use turbid_core::shadow::CaptureStore;

use crate::otel::{OtelExporter, OtelOptions};
use crate::plugins::PluginHost;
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
    /// The ssh tunnels of backends with `ssh`, by [`server_key`].
    pub tunnels: Mutex<BTreeMap<String, Arc<crate::tunnel::Tunnel>>>,
    /// The ssh program tunnels run (`ssh` from PATH; tests point it at a fake).
    pub ssh_binary: RwLock<PathBuf>,
    /// Keys of schedulers for backends not on this machine: the GPU pause leaves them alone.
    pub remote_keys: Mutex<std::collections::HashSet<String>>,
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
    /// Sessions whose last answer has ended while its request still runs its bookkeeping
    /// (`stream_end` plugins, a cool-off, the sticky target); `true` once it is done. The
    /// session's next request waits for it, so an escalation covers that request.
    pub settling: Mutex<HashMap<String, watch::Receiver<bool>>>,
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
    /// Escalation cool-offs by (session, class), in memory only.
    pub cooloffs: Mutex<CooloffMap>,
    /// Claude-served requests and answers kept for shadow replay (`capture.enabled`).
    pub captures: RwLock<CaptureStore>,
    /// The plugin hooks and OTLP exporter of the daemon's own config.
    pub hooks: RwLock<Hooks>,
    /// The context each local backend really serves, cached (`features.served_context`).
    pub served: crate::served_ctx::ServedContext,
    /// Prompt shapes per (session, local backend) (`features.prefix_monitor`).
    pub prefix: crate::prefix_cache::PrefixMonitor,
    /// Schema keywords each backend was seen to reject (`features.schema_dialects`).
    pub quirks: QuirkStore,
    /// The browser Turbid Navigate is connected to.
    pub browser: crate::navigate::Hub,
}

/// The running plugins and exporter, with the config they were started from.
#[derive(Default)]
pub(crate) struct Hooks {
    plugins: Option<(config::Plugins, PluginHost)>,
    otel: Option<(OtelKey, OtelExporter)>,
}

/// What the exporter was started from: its config and the backend kinds it names.
type OtelKey = (config::OtelConfig, Vec<(String, config::BackendKind)>);

/// `<data_dir>/schema-quirks.json`: the schema keywords each backend rejected.
pub(crate) fn quirks_file(paths: &Paths) -> PathBuf {
    paths.data_dir.join("schema-quirks.json")
}

/// `<data_dir>/captures`: the capture store (ADR-012).
pub(crate) fn captures_dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join("captures")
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
/// The file, in the data directory, listing the pids of the daemon's ssh tunnels.
pub const TUNNELS_PID: &str = "tunnels.pid";

pub(crate) fn server_key(injected: bool, name: &str, cfg: Option<&BackendConfig>) -> String {
    match cfg {
        Some(b) if !injected => {
            let kind = serde_json::to_value(b.kind)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("{:?}", b.kind));
            let tunnel = b
                .ssh
                .as_deref()
                .map_or_else(String::new, |d| format!("|ssh:{d}"));
            format!(
                "{kind}|{}|{}{tunnel}",
                b.url.trim_end_matches('/'),
                b.model.as_deref().unwrap_or("")
            )
        }
        _ => format!("injected|{name}"),
    }
}

impl Shared {
    /// Where the live pins are kept across daemon restarts.
    pub fn pins_file(&self) -> PathBuf {
        self.paths.data_dir.join("pins.json")
    }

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
        let paths_for_captures = paths.clone();
        let navigate_files = paths.navigate_files();
        let this = Arc::new(Self {
            incidents: IncidentLog::new(&paths.incidents_dir()),
            paths,
            sources: Mutex::new(sources),
            backends: RwLock::new(injected.unwrap_or_default()),
            instances: Mutex::new(BTreeMap::new()),
            schedulers: Mutex::new(BTreeMap::new()),
            remote_keys: Mutex::new(std::collections::HashSet::new()),
            tunnels: Mutex::new(BTreeMap::new()),
            ssh_binary: RwLock::new(PathBuf::from("ssh")),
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
            settling: Mutex::new(HashMap::new()),
            stop,
            browser: crate::navigate::Hub::new(navigate_files),
            tasks: Mutex::new(Vec::new()),
            routing: crate::routing::RoutingState::default(),
            probe_lock: tokio::sync::Mutex::new(()),
            tune_lock: tokio::sync::Mutex::new(()),
            cooloffs: Mutex::new(CooloffMap::new()),
            captures: RwLock::new(CaptureStore::new(
                captures_dir(&paths_for_captures),
                resolved.config.capture.max_per_class,
            )),
            hooks: RwLock::new(Hooks::default()),
            served: crate::served_ctx::ServedContext::new(),
            prefix: crate::prefix_cache::PrefixMonitor::new(),
            quirks: QuirkStore::open(quirks_file(&paths_for_captures)),
            resolved: RwLock::new(Resolved::default()),
        });
        if built_from_config {
            this.install_backends(&resolved.config);
        }
        *write(&this.resolved) = resolved;
        if let Err(e) = this.routing.load_pins(&this.pins_file()) {
            tracing::warn!(error = %e, "could not read the saved pins; starting without them");
        }
        this.restart_hooks();
        Ok(this)
    }

    /// (Re)starts the plugin host and the OTLP exporter when the parts of the daemon's
    /// config they read changed. Must be called inside a tokio runtime.
    pub fn restart_hooks(&self) {
        let cfg = self.config();
        write(&self.captures).max_per_class = cfg.capture.max_per_class;
        let mut hooks = write(&self.hooks);
        if hooks.plugins.as_ref().map(|(c, _)| c) != Some(&cfg.plugins) {
            // The resolved config already dropped plugins of an untrusted repo file.
            hooks.plugins = Some((cfg.plugins.clone(), PluginHost::start(&cfg.plugins, true)));
        }
        if cfg.features.otel {
            let kinds: Vec<(String, config::BackendKind)> = cfg
                .backends
                .iter()
                .map(|(n, b)| (n.clone(), b.kind))
                .collect();
            let key: OtelKey = (cfg.otel.clone(), kinds);
            if hooks.otel.as_ref().map(|(k, _)| k) != Some(&key) {
                let opts = OtelOptions {
                    kinds: key.1.iter().cloned().collect(),
                    ..OtelOptions::default()
                };
                let exporter = OtelExporter::start_with(&cfg.otel, opts);
                hooks.otel = Some((key, exporter));
            }
        } else {
            hooks.otel = None;
        }
    }

    /// The running plugin host, when plugins are configured.
    pub fn plugins(&self) -> Option<PluginHost> {
        read(&self.hooks).plugins.as_ref().map(|(_, h)| h.clone())
    }

    /// The capture store.
    pub fn capture_store(&self) -> CaptureStore {
        read(&self.captures).clone()
    }

    /// The instance serving backend `name` as `cfg` describes it, built on first use and
    /// shared with every other config naming the same server. A backend with `ssh` gets its
    /// tunnel started here and talks to the forwarded port.
    pub fn instance(&self, name: &str, cfg: &BackendConfig) -> anyhow::Result<Arc<dyn Backend>> {
        let key = server_key(false, name, Some(cfg));
        let mut pool = lock(&self.instances);
        if let Some(b) = pool.get(&key) {
            return Ok(b.clone());
        }
        let b = match &cfg.ssh {
            Some(dest) => {
                let tunnel = self.tunnel(&key, dest, &cfg.url)?;
                let mut via = cfg.clone();
                via.url = tunnel.local_url();
                turbid_backends::backend::from_config(name, &via)?
            }
            None => turbid_backends::backend::from_config(name, cfg)?,
        };
        pool.insert(key, b.clone());
        Ok(b)
    }

    /// The running tunnel for `key`, started when there is none.
    fn tunnel(
        &self,
        key: &str,
        dest: &str,
        url: &str,
    ) -> anyhow::Result<Arc<crate::tunnel::Tunnel>> {
        let mut tunnels = lock(&self.tunnels);
        if let Some(t) = tunnels.get(key) {
            return Ok(t.clone());
        }
        let t = Arc::new(crate::tunnel::Tunnel::start_with(
            read(&self.ssh_binary).clone(),
            dest,
            url,
            self.paths.data_dir.join(TUNNELS_PID),
            crate::tunnel::FIRST_BACKOFF,
        )?);
        tunnels.insert(key.to_owned(), t.clone());
        Ok(t)
    }

    /// The tunnel state of backend `name`, when it has `ssh` and its tunnel runs.
    pub fn tunnel_state(&self, name: &str) -> Option<crate::tunnel::TunnelState> {
        let cfg = self.config();
        let b = cfg.backends.get(name).filter(|b| b.ssh.is_some())?;
        let key = server_key(false, name, Some(b));
        lock(&self.tunnels).get(&key).map(|t| t.state())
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
        // Stop tunnels no enabled backend names any more, in this config or in a repo's
        // cached one (a request may be using it), and forget their instances.
        let repos: Vec<Arc<Resolved>> = lock(&self.repo_configs).values().cloned().collect();
        let keep: std::collections::HashSet<String> = std::iter::once(&cfg.backends)
            .chain(repos.iter().map(|r| &r.config.backends))
            .flatten()
            .filter(|(_, b)| b.enabled && b.ssh.is_some())
            .map(|(n, b)| server_key(false, n, Some(b)))
            .collect();
        let gone: Vec<String> = lock(&self.tunnels)
            .keys()
            .filter(|k| !keep.contains(*k))
            .cloned()
            .collect();
        for key in gone {
            lock(&self.tunnels).remove(&key);
            lock(&self.instances).remove(&key);
        }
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
                    Some(turbid_core::fsutil::canonicalize(f).unwrap_or_else(|_| f.clone())),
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

    /// Sends an event to subscribers; having none is fine. A trace also goes to the
    /// `event` plugins and, with `features.otel`, to the OTLP exporter.
    pub fn broadcast(&self, event: Event) {
        if let Event::Trace(t) = &event {
            let hooks = read(&self.hooks);
            if let Some((_, plugins)) = &hooks.plugins {
                plugins.event(t);
            }
            if let Some((_, exporter)) = &hooks.otel {
                exporter.export(t);
            }
        }
        let _ = self.events.send(event);
    }

    /// The scheduler for the server identified by `key`, created with `slots` and, for a
    /// server on this machine (`on_machine`), the current GPU pause applied.
    pub fn scheduler(&self, key: &str, slots: u32, on_machine: bool) -> Arc<Scheduler> {
        let mut map = lock(&self.schedulers);
        if let Some(s) = map.get(key) {
            return s.clone();
        }
        let s = Scheduler::new(slots);
        if on_machine {
            if let Some(reason) = lock(&self.gpu_paused).clone() {
                s.pause(reason);
            }
        } else {
            lock(&self.remote_keys).insert(key.to_owned());
        }
        map.insert(key.to_owned(), s.clone());
        s
    }

    /// Pauses (`Some`) or resumes (`None`) the schedulers of servers on this machine and
    /// broadcasts the change.
    pub fn set_gpu_pause(&self, reason: Option<String>) {
        let mut current = lock(&self.gpu_paused);
        if *current == reason {
            return;
        }
        *current = reason.clone();
        drop(current);
        let remote = lock(&self.remote_keys).clone();
        let scheds: Vec<_> = lock(&self.schedulers)
            .iter()
            .filter(|(k, _)| !remote.contains(*k))
            .map(|(_, s)| s.clone())
            .collect();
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
            tunnel: cfg.ssh.as_ref().map(|dest| {
                // Tunnels are keyed as the instances are, whatever `injected` says.
                let state = lock(&self.tunnels)
                    .get(&server_key(false, name, Some(cfg)))
                    .map_or_else(|| "not started".to_owned(), |t| t.state().describe());
                format!("via ssh {dest}: {state}")
            }),
            remote: !cfg.on_this_machine(),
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
            escalations: lock(&self.cooloffs).views(),
            open_incidents: self.open_incidents(),
            inflight: self.inflight.load(Ordering::SeqCst),
        }
    }

    /// Incidents in the `open` state; an unreadable folder counts none.
    fn open_incidents(&self) -> u32 {
        match self.incidents.list() {
            Ok(all) => {
                let open = all
                    .iter()
                    .filter(|i| i.state == IncidentState::Open)
                    .count();
                u32::try_from(open).unwrap_or(u32::MAX)
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not read the incidents");
                0
            }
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
        self.record_incident_traced(kind, signature, title, move || fixture, None);
    }

    /// [`Shared::record_incident`] naming the trace that hit it. A repeat of a signature
    /// only bumps its count.
    /// `fixture` is built only when the incident is new: a repeat only bumps its count.
    pub fn record_incident_traced(
        &self,
        kind: IncidentKind,
        signature: &str,
        title: &str,
        fixture: impl FnOnce() -> Option<serde_json::Value>,
        trace_id: Option<&str>,
    ) -> Option<Incident> {
        match self.incidents.record_traced_with(
            kind,
            signature,
            title,
            versions(),
            fixture,
            trace_id,
        ) {
            Ok(i) => {
                self.broadcast(Event::Incident(IncidentSummary {
                    id: i.id.clone(),
                    title: i.title.clone(),
                    count: i.count,
                }));
                self.broadcast(Event::IncidentRecorded {
                    incident: i.clone(),
                });
                Some(i)
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not record an incident");
                None
            }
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
        self.restart_hooks();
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
        self.restart_hooks();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_gpu_pause_leaves_remote_schedulers_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = turbid_core::paths::Paths::under(dir.path().to_path_buf());
        let shared = Shared::new(paths, dir.path(), Some(BTreeMap::new()), None).unwrap();
        let local = shared.scheduler("local", 1, true);
        let remote = shared.scheduler("remote", 1, false);
        shared.set_gpu_pause(Some("a game holds the GPU".into()));
        assert!(local.paused().is_some());
        assert!(remote.paused().is_none());
        let late_remote = shared.scheduler("late", 1, false);
        let late_local = shared.scheduler("late-local", 1, true);
        assert!(late_remote.paused().is_none(), "created while paused");
        assert!(late_local.paused().is_some());
        shared.set_gpu_pause(None);
        assert!(local.paused().is_none());
    }

    #[cfg(unix)]
    /// A fake `ssh` that forwards the `-L` port to `target_port` on this machine, whatever
    /// host the arguments name, so a request can only arrive through it.
    fn forwarding_ssh(dir: &Path, target_port: u16) -> PathBuf {
        let script = dir.join("ssh");
        let body = format!(
            r#"#!/bin/sh
port=""
prev=""
for a in "$@"; do
  if [ "$prev" = "-L" ]; then port="${{a#127.0.0.1:}}"; port="${{port%%:*}}"; fi
  prev="$a"
done
exec python3 -c '
import socket, sys, threading
lp, tp = int(sys.argv[1]), int(sys.argv[2])
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", lp)); s.listen()
def pipe(a, b):
    try:
        while True:
            d = a.recv(65536)
            if not d: break
            b.sendall(d)
    except Exception: pass
    finally:
        try: b.shutdown(socket.SHUT_WR)
        except Exception: pass
while True:
    c, _ = s.accept()
    try: u = socket.create_connection(("127.0.0.1", tp))
    except Exception: c.close(); continue
    threading.Thread(target=pipe, args=(c, u), daemon=True).start()
    threading.Thread(target=pipe, args=(u, c), daemon=True).start()
' "$port" {target_port}
"#
        );
        std::fs::write(&script, body).unwrap();
        turbid_core::fsutil::set_mode(&script, 0o755).unwrap();
        script
    }

    /// A backend with `ssh` is served through the tunnel (its url is not reachable here),
    /// its status shows the tunnel, and a reload without it stops ssh.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ssh_backend_goes_through_its_tunnel_and_a_reload_stops_it() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data": [{"id": "m"}]})),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = turbid_core::paths::Paths::under(dir.path().to_path_buf());
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let shared = Shared::new(paths, dir.path(), Some(BTreeMap::new()), None).unwrap();
        *write(&shared.ssh_binary) = forwarding_ssh(dir.path(), server.address().port());
        // Port 1: nothing listens there on this machine.
        let cfg: BackendConfig = serde_json::from_value(serde_json::json!({
            "kind": "openai", "url": "http://127.0.0.1:1", "ssh": "dgx", "model": "m"
        }))
        .unwrap();
        let backend = shared.instance("dgx", &cfg).unwrap();
        let start = std::time::Instant::now();
        let health = loop {
            match backend.health().await {
                Ok(h) if h.ok => break h,
                other => {
                    assert!(
                        start.elapsed() < std::time::Duration::from_secs(10),
                        "never healthy through the tunnel: {other:?}"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        };
        assert!(health.ok);
        assert!(!server.received_requests().await.unwrap().is_empty());
        let start = std::time::Instant::now();
        while shared.backend_status("dgx", &cfg).tunnel.as_deref() != Some("via ssh dgx: up") {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(10),
                "{:?}",
                shared.backend_status("dgx", &cfg).tunnel
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(shared.backend_status("dgx", &cfg).remote);
        let pidfile = shared.paths.data_dir.join(TUNNELS_PID);
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        drop(backend);
        // A repo's config still names the box: its tunnel stays.
        let mut repo = config::Resolved::default();
        repo.config.backends.insert("dgx".into(), cfg.clone());
        lock(&shared.repo_configs).insert((None, None, true), Arc::new(repo));
        shared.install_backends(&config::Config::default());
        assert_eq!(lock(&shared.tunnels).len(), 1, "a repo's tunnel is kept");
        lock(&shared.repo_configs).clear();
        shared.install_backends(&config::Config::default());
        assert!(lock(&shared.tunnels).is_empty());
        let start = std::time::Instant::now();
        while std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.split_whitespace().nth(2) != Some("Z"))
        {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(10),
                "ssh {pid} still runs after the reload"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            !std::fs::read_to_string(&pidfile)
                .unwrap()
                .contains(&pid.to_string())
        );
    }

    #[test]
    fn server_key_tells_a_tunnel_from_a_local_server() {
        let local: BackendConfig =
            serde_json::from_str(r#"{"kind":"vllm","url":"http://127.0.0.1:8000"}"#).unwrap();
        let mut tunnel = local.clone();
        tunnel.ssh = Some("dgx".into());
        assert_ne!(
            server_key(false, "a", Some(&local)),
            server_key(false, "a", Some(&tunnel))
        );
    }
}
