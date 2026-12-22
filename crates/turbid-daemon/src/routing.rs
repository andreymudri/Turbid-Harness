//! The router's view of the daemon (ADR-003, ADR-019, ADR-020): backend health, GPU pause,
//! scorecards, the Anthropic quota snapshot, cache-sticky sessions and live pins.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use turbid_backends::backend::Backend;
use turbid_backends::scheduler::Scheduler;
use turbid_core::config::Config;
use turbid_core::privacy::FingerprintStore;
use turbid_core::probe::Scorecard;
use turbid_core::router::{self, Decision, RouteError, RouteInput, RouteView};
use turbid_core::types::{RequestClass, Target, TargetKind};

use crate::state::{Shared, lock, now_ms, read, server_key};

/// How long a session's prompt cache stays warm at Anthropic, so how long it keeps its
/// target for a class.
pub(crate) const STICKY_TTL: Duration = Duration::from_secs(5 * 60);

/// The live-layer key prefix under which `turbid run` registers a per-run proxy token:
/// `proxy.tokens.<lowercase hex sha256 of the token>` set to the directory the run started
/// in (a string, or `{"repo_dir": "<dir>"}`), to `true` for no directory (the daemon's own
/// config), or to `false` to forget it. These keys are kept in memory only, never in the
/// config.
pub(crate) const TOKEN_KEY_PREFIX: &str = "proxy.tokens.";

/// How long Anthropic's model list is reused, and how long a failure to read it is.
const MODELS_TTL: Duration = Duration::from_secs(60 * 60);
const MODELS_RETRY: Duration = Duration::from_secs(5 * 60);

/// Anthropic's model ids for an upstream id, read at an instant; `None` ids when reading
/// them failed.
type ModelList = (String, Instant, Option<Vec<String>>);

/// Most sticky entries kept; expired ones are dropped first, then everything.
const STICKY_MAX: usize = 4096;

/// Fraction of Anthropic's rate-limit window used, by limit kind (`requests`, `tokens`,
/// `input-tokens`, `output-tokens`), from the latest response that carried it.
#[derive(Debug, Default)]
pub(crate) struct Quota {
    used: BTreeMap<String, f64>,
}

impl Quota {
    /// The most used of the known limits.
    fn used(&self) -> Option<f64> {
        self.used.values().copied().reduce(f64::max)
    }
}

/// Routing state kept by the daemon, in memory only.
#[derive(Default)]
pub(crate) struct RoutingState {
    /// Live pins: `None` is the global pin.
    pub pins: Mutex<BTreeMap<Option<String>, Target>>,
    /// `(session, class) -> (target, last used)`.
    pub sticky: Mutex<HashMap<(String, RequestClass), (Target, Instant)>>,
    pub quota: Mutex<Quota>,
    /// sha256 (hex) of the per-run tokens the proxy accepts, each with what its run
    /// registered: the directory it started in and whether it is local-only.
    pub tokens: Mutex<HashMap<String, RunToken>>,
    /// Where the proxy listens, while it runs.
    pub proxy_addr: Mutex<Option<SocketAddr>>,
    /// The Anthropic upstream, built for `(upstream, key env, key hash)`.
    anthropic: Mutex<Option<(String, Arc<dyn Backend>)>>,
    fingerprints: Mutex<Option<Arc<FingerprintStore>>>,
    /// Anthropic's model ids (newest first) for an upstream id, when read; `None` when
    /// reading them failed.
    claude_models: tokio::sync::Mutex<Option<ModelList>>,
}

/// What a `turbid run` registered with its proxy token.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RunToken {
    /// The directory the run started in, whose config its requests get.
    pub repo_dir: Option<String>,
    /// `turbid run --local`: every request of this run goes to this local target and
    /// nothing is ever sent to Anthropic, whatever pins, cool-offs or rules say.
    pub local_only: Option<Target>,
}

pub(crate) fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether `hash` is a lowercase hex sha256.
pub(crate) fn is_token_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

impl RoutingState {
    /// Registers the token whose sha256 is `hash`: with the run's directory (a string or
    /// `{"repo_dir": "<dir>", "local_only": "local:<backend>"}`), without one (`true`), or
    /// forgets it (`false`).
    pub fn set_token(&self, hash: &str, value: &Value) -> anyhow::Result<()> {
        if !is_token_hash(hash) {
            anyhow::bail!(
                "proxy.tokens.<hash> takes the lowercase hex sha256 of the token (64 characters)"
            );
        }
        let mut local_only = None;
        let dir = match value {
            Value::Bool(false) => {
                lock(&self.tokens).remove(hash);
                return Ok(());
            }
            Value::Bool(true) => None,
            Value::String(d) => Some(d.clone()),
            Value::Object(o) => {
                local_only = match o.get("local_only") {
                    Some(Value::String(t)) => {
                        let t: Target = t
                            .parse()
                            .map_err(|e| anyhow::anyhow!("proxy.tokens.<hash>.local_only: {e}"))?;
                        if t.kind != TargetKind::Local {
                            anyhow::bail!(
                                "proxy.tokens.<hash>.local_only takes a local target (local:<backend>), not {t}"
                            );
                        }
                        Some(t)
                    }
                    Some(Value::Null) | None => None,
                    Some(_) => {
                        anyhow::bail!("proxy.tokens.<hash>.local_only takes \"local:<backend>\"")
                    }
                };
                match o.get("repo_dir") {
                    Some(Value::String(d)) => Some(d.clone()),
                    Some(Value::Null) | None => None,
                    Some(_) => {
                        anyhow::bail!("proxy.tokens.<hash>.repo_dir takes a directory path")
                    }
                }
            }
            _ => anyhow::bail!(
                "proxy.tokens.<hash> takes true, false, the run's directory, or {{\"repo_dir\": \"<dir>\"}}"
            ),
        };
        if let Some(d) = &dir
            && !std::path::Path::new(d).is_absolute()
        {
            anyhow::bail!("proxy.tokens.<hash> needs an absolute directory, not {d}");
        }
        lock(&self.tokens).insert(
            hash.to_owned(),
            RunToken {
                repo_dir: dir,
                local_only,
            },
        );
        Ok(())
    }

    /// `None` when `token` is not registered, else what its run registered.
    pub fn token_run(&self, token: &str) -> Option<RunToken> {
        lock(&self.tokens).get(&sha256_hex(token)).cloned()
    }

    #[cfg(test)]
    pub fn token_ok(&self, token: &str) -> bool {
        self.token_run(token).is_some()
    }

    /// Sets or clears a pin, and forgets the stickiness it would leave behind: that
    /// session's sticky entries, or every session's for the global pin.
    pub fn set_pin(&self, session: Option<String>, target: Option<Target>) {
        {
            let mut sticky = lock(&self.sticky);
            match &session {
                Some(s) => sticky.retain(|(k, _), _| k != s),
                None => sticky.clear(),
            }
        }
        let mut pins = lock(&self.pins);
        match target {
            Some(t) => {
                pins.insert(session, t);
            }
            None => {
                pins.remove(&session);
            }
        }
    }

    /// Writes the live pins to `path`, so a daemon that restarts (`turbid run` restarts a
    /// crashed one) keeps them instead of silently routing by the rules.
    /// The snapshot and the write happen under the pins lock, so saves never interleave; the
    /// file is private to the user (it names sessions).
    pub fn save_pins(&self, path: &std::path::Path) -> anyhow::Result<()> {
        let pins = lock(&self.pins);
        let list: Vec<Value> = pins
            .iter()
            .map(|(s, t)| serde_json::json!({"session": s, "target": t.to_string()}))
            .collect();
        turbid_core::fsutil::write_atomic(
            path,
            &serde_json::to_vec_pretty(&list)?,
            turbid_core::fsutil::PRIVATE_FILE,
        )
    }

    /// Reads the pins [`Self::save_pins`] wrote; a missing file is no pins.
    pub fn load_pins(&self, path: &std::path::Path) -> anyhow::Result<()> {
        let text = match std::fs::read(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let pins: Vec<Value> = serde_json::from_slice(&text)?;
        let mut map = lock(&self.pins);
        for p in pins {
            let session = p.get("session").and_then(Value::as_str).map(str::to_owned);
            let Some(target) = p
                .get("target")
                .and_then(Value::as_str)
                .and_then(|t| t.parse::<Target>().ok())
            else {
                continue;
            };
            map.insert(session, target);
        }
        Ok(())
    }

    pub fn pins(&self) -> Vec<(Option<String>, Target)> {
        lock(&self.pins)
            .iter()
            .map(|(s, t)| (s.clone(), t.clone()))
            .collect()
    }

    /// Remembers that `session` used `target` for `class` just now.
    pub fn touch_sticky(&self, session: &str, class: RequestClass, target: &Target) {
        let mut map = lock(&self.sticky);
        if map.len() >= STICKY_MAX {
            map.retain(|_, (_, at)| at.elapsed() < STICKY_TTL);
            if map.len() >= STICKY_MAX {
                map.clear();
            }
        }
        map.insert(
            (session.to_owned(), class),
            (target.clone(), Instant::now()),
        );
    }

    fn sticky(&self, session: &str, class: RequestClass) -> Option<Target> {
        let map = lock(&self.sticky);
        map.get(&(session.to_owned(), class))
            .filter(|(_, at)| at.elapsed() < STICKY_TTL)
            .map(|(t, _)| t.clone())
    }

    /// Updates the quota snapshot from an Anthropic response's
    /// `anthropic-ratelimit-<kind>-limit` / `-remaining` headers.
    pub fn update_quota(&self, headers: &[(String, String)]) {
        let get = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .and_then(|(_, v)| v.trim().parse::<f64>().ok())
        };
        let mut quota = lock(&self.quota);
        for (k, _) in headers {
            let k = k.to_ascii_lowercase();
            let Some(kind) = k
                .strip_prefix("anthropic-ratelimit-")
                .and_then(|r| r.strip_suffix("-limit"))
            else {
                continue;
            };
            let limit = get(&k);
            let remaining = get(&format!("anthropic-ratelimit-{kind}-remaining"));
            if let (Some(limit), Some(remaining)) = (limit, remaining)
                && limit > 0.0
            {
                let used = (1.0 - remaining / limit).clamp(0.0, 1.0);
                quota.used.insert(kind.to_owned(), used);
            }
        }
    }

    /// The fingerprint store, opened on first use.
    pub fn fingerprints(&self, shared: &Shared) -> anyhow::Result<Arc<FingerprintStore>> {
        let mut slot = lock(&self.fingerprints);
        if let Some(s) = slot.as_ref() {
            return Ok(s.clone());
        }
        let store = Arc::new(FingerprintStore::open(&fingerprints_db(shared))?);
        *slot = Some(store.clone());
        Ok(store)
    }

    /// The Anthropic upstream for `cfg.proxy`, or `None` when the API-key variable is
    /// unset or empty.
    pub fn anthropic(&self, cfg: &Config) -> Option<Arc<dyn Backend>> {
        let key = api_key(cfg)?;
        let id = format!(
            "{}|{}|{}",
            cfg.proxy.upstream,
            cfg.proxy.api_key_env,
            sha256_hex(&key)
        );
        let mut slot = lock(&self.anthropic);
        if let Some((have, b)) = slot.as_ref()
            && *have == id
        {
            return Some(b.clone());
        }
        match turbid_backends::anthropic::AnthropicBackend::new(
            "anthropic",
            &cfg.proxy.upstream,
            key,
        ) {
            Ok(b) => {
                let b: Arc<dyn Backend> = Arc::new(b);
                *slot = Some((id, b.clone()));
                Some(b)
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not set up the Anthropic upstream");
                None
            }
        }
    }
}

impl RoutingState {
    /// The model id sent to Anthropic for Claude `family` under `cfg`: `proxy.models`, else
    /// the newest id of that family in Anthropic's `GET /v1/models` (read through `backend`,
    /// cached for an hour), else the fallback alias.
    pub async fn claude_model(
        &self,
        cfg: &Config,
        backend: &Arc<dyn Backend>,
        family: &str,
    ) -> Option<String> {
        if let Some(m) = cfg.proxy.model_for(family) {
            return Some(m);
        }
        let fallback = turbid_core::config::fallback_claude_model(family)?;
        let id = upstream_id(cfg);
        let mut slot = self.claude_models.lock().await;
        let fresh = slot.as_ref().is_some_and(|(have, at, ids)| {
            *have == id
                && at.elapsed()
                    < if ids.is_some() {
                        MODELS_TTL
                    } else {
                        MODELS_RETRY
                    }
        });
        if !fresh {
            let ids =
                match tokio::time::timeout(Duration::from_secs(10), backend.list_models()).await {
                    Ok(Ok(models)) => Some(models.into_iter().map(|m| m.name).collect()),
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e, "could not read Anthropic's model list");
                        None
                    }
                    Err(_) => {
                        tracing::warn!("Anthropic's model list did not come in time");
                        None
                    }
                };
            *slot = Some((id, Instant::now(), ids));
        }
        let listed = slot
            .as_ref()
            .and_then(|(_, _, ids)| ids.as_deref())
            .and_then(|ids| turbid_backends::anthropic::newest_of_family(ids, family));
        Some(listed.unwrap_or_else(|| fallback.to_owned()))
    }
}

/// Identifies the Anthropic upstream `cfg` talks to (URL, key variable and key hash).
fn upstream_id(cfg: &Config) -> String {
    format!(
        "{}|{}|{}",
        cfg.proxy.upstream,
        cfg.proxy.api_key_env,
        api_key(cfg).as_deref().map(sha256_hex).unwrap_or_default()
    )
}

/// The API key from the variable named in `proxy.api_key_env`, when set and not empty.
pub(crate) fn api_key(cfg: &Config) -> Option<String> {
    std::env::var(&cfg.proxy.api_key_env)
        .ok()
        .filter(|k| !k.trim().is_empty())
}

/// `<data_dir>/fingerprints.db`: fingerprints of local-only content (ADR-019).
pub(crate) fn fingerprints_db(shared: &Shared) -> std::path::PathBuf {
    shared.paths.data_dir.join("fingerprints.db")
}

/// The scheduler priority a proxied request of `class` runs at on a local backend.
pub(crate) fn priority(class: RequestClass) -> turbid_core::types::Priority {
    use turbid_core::types::Priority;
    match class {
        RequestClass::Compaction => Priority::Compaction,
        RequestClass::Auxiliary => Priority::Background,
        _ => Priority::Interactive,
    }
}

/// The backend instance and scheduler for local backend `name` in `cfg`.
pub(crate) fn local_backend(
    shared: &Shared,
    cfg: &Config,
    name: &str,
) -> Result<(Arc<dyn Backend>, Arc<Scheduler>), String> {
    let bcfg = cfg.backends.get(name);
    if bcfg.is_some_and(|b| !b.enabled) {
        return Err(format!(
            "backend {name} is disabled; enable it in the turbid config"
        ));
    }
    let backend = if shared.injected {
        read(&shared.backends).get(name).cloned()
    } else {
        match bcfg {
            Some(b) => Some(
                shared
                    .instance(name, b)
                    .map_err(|e| format!("backend {name} could not be started: {e}"))?,
            ),
            None => None,
        }
    };
    let backend = backend
        .ok_or_else(|| format!("no backend named {name}; check `backends` in the turbid config"))?;
    let key = server_key(shared.injected, name, bcfg);
    let slots = bcfg.map_or_else(|| backend.capabilities().slots, |b| b.slots);
    let on_machine = bcfg.is_none_or(turbid_core::config::BackendConfig::on_this_machine);
    Ok((backend, shared.scheduler(&key, slots, on_machine)))
}

/// The session a proxied request belongs to: the `x-claude-code-session-id` header, else
/// the body's `metadata.user_id`.
pub(crate) fn session_id(headers: &[(String, String)], body: &Value) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-claude-code-session-id"))
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            body.pointer("/metadata/user_id")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        })
}

/// The rule name of a request of a local-only run (`turbid run --local`).
pub(crate) const LOCAL_ONLY_RULE: &str = "local-only";

/// The rule name of a turn sent to Claude by an escalation cool-off.
pub(crate) const ESCALATION_RULE: &str = "escalation";

/// [`router::decide`] for one proxied request, with escalation cool-offs (ADR-005): a live
/// cool-off for the request's (session, class) sends it to the cool-off's Claude target
/// with rule `escalation`, ahead of the rules and stickiness. Pins still win (even a pin
/// whose target is down, and `mode = "pin"`), and a request
/// carrying local-only content is never sent to Claude this way. `turn` uses up one turn of
/// the cool-off; requests that are not turns (`count_tokens`) pass false and see no
/// cool-off. The other candidates of the route stay as fallbacks.
pub(crate) fn decide(
    shared: &Shared,
    cfg: &Config,
    input: &RouteInput,
    turn: bool,
    local_only: Option<&Target>,
) -> Result<Decision, RouteError> {
    let view = View::new(shared, cfg);
    // A local-only run (`turbid run --local`): its local target alone, no fallback, no
    // cool-off, no pin or rule can change it.
    if let Some(t) = local_only {
        let known = cfg.backends.contains_key(&t.name)
            || (shared.injected && read(&shared.backends).contains_key(&t.name));
        if !known {
            return Err(RouteError::Config(format!(
                "this run is local-only (turbid run --local) but there is no backend named {}; nothing is sent to Claude",
                t.name
            )));
        }
        // The user chose this backend for the run, but local-only content still never
        // leaves the machine.
        if cfg.features.privacy_routing
            && input.private
            && cfg
                .backends
                .get(&t.name)
                .and_then(|b| b.leaves_machine())
                .is_some()
        {
            return Err(RouteError::PrivacyBlocked);
        }
        if !view.available(t) {
            return Err(RouteError::NoTarget {
                class: input.class,
                detail: format!(
                    "{t} is not available and this run is local-only (turbid run --local), so nothing is sent to Claude; check the backend and retry"
                ),
            });
        }
        return Ok(Decision {
            target: t.clone(),
            fallbacks: Vec::new(),
            rule: LOCAL_ONLY_RULE.to_owned(),
            reason: format!("this run is local-only (turbid run --local): {t}"),
        });
    }
    let base = router::decide(cfg, input, &view);
    let pinned = input.session.is_some_and(|s| view.pin(Some(s)).is_some())
        || view.pin(None).is_some()
        || cfg.mode == turbid_core::config::Mode::Pin;
    if !turn || input.private || pinned {
        return base;
    }
    let Some(to) = lock(&shared.cooloffs).take(input.session, input.class) else {
        return base;
    };
    if !view.available(&to) {
        tracing::warn!(target = %to, "a cool-off target is not available; routing as usual");
        return base;
    }
    let fallbacks = match &base {
        Ok(d) => std::iter::once(&d.target)
            .chain(&d.fallbacks)
            .filter(|t| **t != to)
            .cloned()
            .collect(),
        Err(_) => Vec::new(),
    };
    let left = lock(&shared.cooloffs)
        .views()
        .into_iter()
        .find(|v| Some(v.session.as_str()) == input.session && v.class == input.class)
        .map_or(0, |v| v.turns_left);
    Ok(Decision {
        reason: format!(
            "this session is cooling off on {to} after a local model failed; {left} more turn(s) after this one"
        ),
        target: to,
        fallbacks,
        rule: ESCALATION_RULE.to_owned(),
    })
}

/// [`RouteView`] over the daemon's state, for one request under `cfg`.
pub(crate) struct View<'a> {
    pub shared: &'a Shared,
    pub cfg: &'a Config,
    pub cards: Vec<Scorecard>,
    pub now_ms: i64,
}

impl<'a> View<'a> {
    pub fn new(shared: &'a Shared, cfg: &'a Config) -> Self {
        let cards = match crate::probes::store(shared).all() {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "could not read the scorecards; treating local targets as never probed");
                Vec::new()
            }
        };
        Self {
            shared,
            cfg,
            cards,
            now_ms: now_ms(),
        }
    }
}

impl RouteView for View<'_> {
    fn available(&self, t: &Target) -> bool {
        match t.kind {
            TargetKind::Claude => api_key(self.cfg).is_some(),
            TargetKind::Local => {
                if !self.cfg.features.local_agents {
                    return false;
                }
                // The GPU pause holds only servers on this machine's GPU.
                let paused = lock(&self.shared.gpu_paused).is_some();
                if paused
                    && self
                        .cfg
                        .backends
                        .get(&t.name)
                        .is_none_or(turbid_core::config::BackendConfig::on_this_machine)
                {
                    return false;
                }
                let Some(b) = self.cfg.backends.get(&t.name) else {
                    return self.shared.injected
                        && read(&self.shared.backends).contains_key(&t.name);
                };
                if !b.enabled {
                    return false;
                }
                // Not checked yet counts as healthy; a failure falls back anyway.
                lock(&self.shared.health).get(&t.name).is_none_or(|h| h.ok)
            }
        }
    }

    fn busy(&self, t: &Target) -> bool {
        if t.kind != TargetKind::Local {
            return false;
        }
        let bcfg = self.cfg.backends.get(&t.name);
        let key = server_key(self.shared.injected, &t.name, bcfg);
        let Some(s) = lock(&self.shared.schedulers).get(&key).cloned() else {
            return false;
        };
        let slots = bcfg.map_or(1, |b| b.slots).max(1);
        s.busy() >= slots && s.queued() > 0
    }

    fn probe_passed(&self, t: &Target, class: RequestClass) -> Option<bool> {
        self.cards
            .iter()
            .find(|c| &c.target == t)
            .filter(|c| c.is_fresh(self.cfg.probes.max_age_days, self.now_ms))
            .map(|c| c.passes(class))
    }

    fn quota_used(&self) -> Option<f64> {
        lock(&self.shared.routing.quota).used()
    }

    fn sticky(&self, session: &str, class: RequestClass) -> Option<Target> {
        self.shared.routing.sticky(session, class)
    }

    fn pin(&self, session: Option<&str>) -> Option<Target> {
        lock(&self.shared.routing.pins)
            .get(&session.map(str::to_owned))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn quota_takes_the_most_used_limit() {
        let r = RoutingState::default();
        assert_eq!(lock(&r.quota).used(), None);
        r.update_quota(&h(&[
            ("anthropic-ratelimit-requests-limit", "100"),
            ("anthropic-ratelimit-requests-remaining", "90"),
            ("Anthropic-RateLimit-Tokens-Limit", "1000"),
            ("anthropic-ratelimit-tokens-remaining", "250"),
        ]));
        let used = lock(&r.quota).used().unwrap();
        assert!((used - 0.75).abs() < 1e-9, "{used}");
        // A later answer replaces the kind it carries.
        r.update_quota(&h(&[
            ("anthropic-ratelimit-tokens-limit", "1000"),
            ("anthropic-ratelimit-tokens-remaining", "1000"),
        ]));
        let used = lock(&r.quota).used().unwrap();
        assert!((used - 0.1).abs() < 1e-9, "{used}");
    }

    #[test]
    fn pins_round_trip_through_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pins.json");
        let r = RoutingState::default();
        r.load_pins(&file).unwrap();
        assert!(r.pins().is_empty());
        r.set_pin(None, Some("local:qwen".parse().unwrap()));
        r.set_pin(Some("s1".into()), Some("claude:opus".parse().unwrap()));
        r.save_pins(&file).unwrap();
        let again = RoutingState::default();
        again.load_pins(&file).unwrap();
        assert_eq!(again.pins(), r.pins());
    }

    #[test]
    fn tokens_are_kept_by_hash() {
        let r = RoutingState::default();
        let hash = sha256_hex("secret-token");
        assert!(!r.token_ok("secret-token"));
        r.set_token(&hash, &Value::Bool(true)).unwrap();
        assert!(r.token_ok("secret-token"));
        assert!(!r.token_ok("other"));
        assert_eq!(r.token_run("secret-token"), Some(RunToken::default()));
        r.set_token(&hash, &Value::Bool(false)).unwrap();
        assert!(!r.token_ok("secret-token"));
        assert!(r.set_token("abc", &Value::Bool(true)).is_err());
        assert!(r.set_token(&hash, &Value::from(1)).is_err());
        assert!(r.set_token(&hash, &Value::from("relative/dir")).is_err());
        // `C:\work` on Windows, where `/work` is not absolute.
        let abs = |p: &str| std::path::absolute(p).unwrap().display().to_string();
        r.set_token(&hash, &serde_json::json!(abs("/work/repo")))
            .unwrap();
        assert_eq!(
            r.token_run("secret-token").unwrap().repo_dir,
            Some(abs("/work/repo"))
        );
        r.set_token(&hash, &serde_json::json!({"repo_dir": abs("/work/other")}))
            .unwrap();
        assert_eq!(
            r.token_run("secret-token").unwrap().repo_dir,
            Some(abs("/work/other"))
        );
        r.set_token(
            &hash,
            &serde_json::json!({"repo_dir": abs("/work/other"), "local_only": "local:qwen"}),
        )
        .unwrap();
        let run = r.token_run("secret-token").unwrap();
        assert_eq!(run.local_only, Some("local:qwen".parse().unwrap()));
        assert!(
            r.set_token(&hash, &serde_json::json!({"local_only": "claude:opus"}))
                .is_err()
        );
        assert!(
            r.set_token(&hash, &serde_json::json!({"local_only": 3}))
                .is_err()
        );
    }

    #[test]
    fn session_comes_from_the_header_then_the_body() {
        let body = serde_json::json!({"metadata": {"user_id": "u1"}});
        assert_eq!(
            session_id(&h(&[("X-Claude-Code-Session-Id", "s9")]), &body).as_deref(),
            Some("s9")
        );
        assert_eq!(session_id(&[], &body).as_deref(), Some("u1"));
        assert_eq!(session_id(&[], &serde_json::json!({})), None);
    }

    #[test]
    fn sticky_entries_expire_and_pins_clear() {
        let r = RoutingState::default();
        let t: Target = "local:q".parse().unwrap();
        r.touch_sticky("s", RequestClass::Auxiliary, &t);
        assert_eq!(r.sticky("s", RequestClass::Auxiliary), Some(t.clone()));
        assert_eq!(r.sticky("s", RequestClass::Main), None);
        if let Some(long_ago) = Instant::now().checked_sub(STICKY_TTL + Duration::from_secs(1)) {
            lock(&r.sticky).insert(("old".into(), RequestClass::Main), (t.clone(), long_ago));
        }
        assert_eq!(r.sticky("old", RequestClass::Main), None);

        r.set_pin(None, Some(t.clone()));
        r.set_pin(Some("s".into()), Some(t.clone()));
        assert_eq!(r.pins().len(), 2);
        r.set_pin(None, None);
        assert_eq!(r.pins(), vec![(Some("s".to_owned()), t.clone())]);

        // Setting or clearing a pin forgets the stickiness of that session (all for global).
        r.touch_sticky("s", RequestClass::Auxiliary, &t);
        r.touch_sticky("other", RequestClass::Auxiliary, &t);
        r.set_pin(Some("s".into()), None);
        assert_eq!(r.sticky("s", RequestClass::Auxiliary), None);
        assert_eq!(r.sticky("other", RequestClass::Auxiliary), Some(t.clone()));
        r.set_pin(None, Some(t.clone()));
        assert_eq!(r.sticky("other", RequestClass::Auxiliary), None);
    }
}

#[cfg(test)]
mod pause_scope_tests {
    use super::*;
    use std::collections::BTreeMap;
    use turbid_core::config::BackendConfig;

    fn backend(url: &str, ssh: Option<&str>) -> BackendConfig {
        let mut b: BackendConfig =
            serde_json::from_value(serde_json::json!({"kind": "vllm", "url": url})).unwrap();
        b.ssh = ssh.map(str::to_owned);
        b
    }

    #[tokio::test]
    async fn the_gpu_pause_holds_only_backends_on_this_machine() {
        let dir = tempfile::tempdir().unwrap();
        let paths = turbid_core::paths::Paths::under(dir.path().to_path_buf());
        let shared = Shared::new(paths, dir.path(), Some(BTreeMap::new()), None).unwrap();
        let mut cfg = Config::default();
        cfg.backends
            .insert("desk".into(), backend("http://127.0.0.1:8000", None));
        cfg.backends
            .insert("lan".into(), backend("http://10.0.0.2:8000", None));
        cfg.backends
            .insert("dgx".into(), backend("http://127.0.0.1:8000", Some("dgx")));
        let t = |n: &str| -> Target { format!("local:{n}").parse().unwrap() };
        shared.set_gpu_pause(Some("a game holds the GPU".into()));
        let view = View::new(&shared, &cfg);
        assert!(!view.available(&t("desk")));
        assert!(view.available(&t("lan")));
        assert!(view.available(&t("dgx")));
        shared.set_gpu_pause(None);
        assert!(View::new(&shared, &cfg).available(&t("desk")));
    }

    /// With the desktop GPU paused, a route through it moves on to the box behind the
    /// tunnel, and the reason says where that box is.
    #[tokio::test]
    async fn a_paused_desktop_routes_to_the_ssh_box() {
        use turbid_core::config::{Route, RouteMatch};
        use turbid_core::types::RequestClass;
        let dir = tempfile::tempdir().unwrap();
        let paths = turbid_core::paths::Paths::under(dir.path().to_path_buf());
        let shared = Shared::new(paths, dir.path(), Some(BTreeMap::new()), None).unwrap();
        let mut cfg = Config::default();
        cfg.probes.required = false;
        cfg.backends
            .insert("desk".into(), backend("http://127.0.0.1:8000", None));
        cfg.backends
            .insert("dgx".into(), backend("http://127.0.0.1:8000", Some("dgx")));
        cfg.routes = vec![Route {
            matcher: RouteMatch {
                class: vec![RequestClass::Auxiliary],
                agent_type: None,
            },
            to: vec!["local:desk".parse().unwrap(), "local:dgx".parse().unwrap()],
        }];
        shared.set_gpu_pause(Some("a game holds the GPU".into()));
        let input = RouteInput {
            class: RequestClass::Auxiliary,
            agent_type: None,
            session: None,
            model: "haiku",
            private: false,
        };
        let d = decide(&shared, &cfg, &input, true, None).unwrap();
        assert_eq!(d.target, "local:dgx".parse::<Target>().unwrap());
        assert!(d.reason.contains("(via ssh dgx)"), "{}", d.reason);
    }

    #[tokio::test]
    async fn busy_reads_the_schedulers_slots_and_queue() {
        let dir = tempfile::tempdir().unwrap();
        let paths = turbid_core::paths::Paths::under(dir.path().to_path_buf());
        let shared = Shared::new(paths, dir.path(), Some(BTreeMap::new()), None).unwrap();
        let mut cfg = Config::default();
        cfg.backends
            .insert("qe".into(), backend("http://127.0.0.1:8090", None));
        let t: Target = "local:qe".parse().unwrap();
        assert!(!View::new(&shared, &cfg).busy(&t), "no scheduler yet");
        let key = server_key(shared.injected, "qe", cfg.backends.get("qe"));
        let s = shared.scheduler(&key, 1, true);
        let held = s
            .acquire(turbid_core::types::Priority::Interactive, None)
            .await
            .unwrap();
        assert!(!View::new(&shared, &cfg).busy(&t), "full but nothing waits");
        let s2 = s.clone();
        let waiter = tokio::spawn(async move {
            s2.acquire(turbid_core::types::Priority::Interactive, None)
                .await
                .map(drop)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while s.queued() == 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(View::new(&shared, &cfg).busy(&t));
        drop(held);
        waiter.await.unwrap().unwrap();
    }
}
