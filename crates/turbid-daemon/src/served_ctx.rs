//! Served context: the context a local server really serves (Ollama's `/api/ps`
//! `context_length`, llama.cpp's `/props` `n_ctx`, read through
//! [`Backend::served_context`]), cached per backend, so the up-front prompt limit becomes
//! `min(configured, served)` (the last known value, even past the TTL, see
//! [`ServedContext::last_known`]); and the check that flags an answer whose input tokens suggest
//! the server truncated the prompt.
//! Idea from jcode (MIT, (c) 2025 Jeremy Huang).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use turbid_backends::backend::Backend;

/// How long a learned served context is trusted before the server is asked again.
pub const TTL: Duration = Duration::from_secs(60);

/// How long [`ServedContext::refresh`] waits for the server.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

/// An answer whose input tokens come this close to the served context was probably cut.
const NEAR_LIMIT: u32 = 32;

/// Below this many estimated prompt tokens, the char/4 estimate is too noisy to compare.
const MIN_ESTIMATE: u64 = 1024;

/// One backend's cache entry.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// What the last read answered (`None`: unknown, e.g. the model was not loaded).
    served: Option<u32>,
    /// When that read happened.
    at: Instant,
    /// The latest value a read did answer, kept across stale entries and empty or failed
    /// reads until [`ServedContext::invalidate`].
    last_known: Option<u32>,
}

/// Served-context cache, per backend name. Refreshed at most every `TTL` and after a
/// request that suggested truncation.
#[derive(Debug, Default)]
pub struct ServedContext {
    entries: Mutex<HashMap<String, Entry>>,
}

impl ServedContext {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The cached entry when it is younger than [`TTL`] at `now`.
    fn fresh_at(&self, backend: &str, now: Instant) -> Option<Option<u32>> {
        self.lock()
            .get(backend)
            .filter(|e| now.saturating_duration_since(e.at) < TTL)
            .map(|e| e.served)
    }

    /// Cached value, without I/O; `None` when unknown or stale.
    pub fn get(&self, backend: &str) -> Option<u32> {
        self.get_at(backend, Instant::now())
    }

    fn get_at(&self, backend: &str, now: Instant) -> Option<u32> {
        self.fresh_at(backend, now).flatten()
    }

    /// The last value the server answered, even when stale, without I/O, and whether a
    /// refresh is due (the entry is older than [`TTL`] or missing). A request after a long
    /// pause still gets the limit last seen instead of none.
    pub fn last_known(&self, backend: &str) -> (Option<u32>, bool) {
        self.last_known_at(backend, Instant::now())
    }

    fn last_known_at(&self, backend: &str, now: Instant) -> (Option<u32>, bool) {
        match self.lock().get(backend) {
            Some(e) => (e.last_known, now.saturating_duration_since(e.at) >= TTL),
            None => (None, true),
        }
    }

    pub fn set(&self, backend: &str, served: Option<u32>) {
        self.set_at(backend, served, Instant::now());
    }

    fn set_at(&self, backend: &str, served: Option<u32>, now: Instant) {
        let mut entries = self.lock();
        let last_known = served.or_else(|| entries.get(backend).and_then(|e| e.last_known));
        entries.insert(
            backend.to_owned(),
            Entry {
                served,
                at: now,
                last_known,
            },
        );
    }

    /// Forget the backend's entry, last known value included, so the next `refresh` asks
    /// the server.
    pub fn invalidate(&self, backend: &str) {
        self.lock().remove(backend);
    }

    /// Ask the backend when stale (5 s timeout, errors logged and treated as unknown).
    pub async fn refresh(&self, backend: &str, b: &dyn Backend) -> Option<u32> {
        if let Some(served) = self.fresh_at(backend, Instant::now()) {
            return served;
        }
        let served = match tokio::time::timeout(REFRESH_TIMEOUT, b.served_context()).await {
            Ok(Ok(served)) => served,
            Ok(Err(e)) => {
                tracing::warn!(backend, error = %e, "could not read the served context");
                None
            }
            Err(_) => {
                tracing::warn!(backend, "reading the served context took longer than 5 s");
                None
            }
        };
        self.set(backend, served);
        served
    }

    /// The served context for a caller sizing a prompt ahead of time: a fresh known value
    /// as is, else a read of the server that is kept only when it answers. A miss (the model
    /// not loaded yet) falls back to the last known value and is not cached, so it does not
    /// stop the proxy's next [`refresh`](Self::refresh) from learning the window.
    pub async fn peek(&self, backend: &str, b: &dyn Backend) -> Option<u32> {
        let (known, stale) = self.last_known(backend);
        if known.is_some() && !stale {
            return known;
        }
        match tokio::time::timeout(REFRESH_TIMEOUT, b.served_context()).await {
            Ok(Ok(Some(served))) => {
                self.set(backend, Some(served));
                Some(served)
            }
            _ => known,
        }
    }
}

/// `min(configured, served)`, either side optional.
pub fn effective_limit(configured: Option<u32>, served: Option<u32>) -> Option<u32> {
    match (configured, served) {
        (Some(c), Some(s)) => Some(c.min(s)),
        (c, s) => c.or(s),
    }
}

/// Whether an answer looks truncated: `input_tokens + 32 >= served`, or
/// `input_tokens * 2 < estimate` (only when `estimate >= 1024`).
pub fn truncation_suspected(input_tokens: u32, served: Option<u32>, estimate: u64) -> bool {
    let near_limit = served.is_some_and(|s| input_tokens.saturating_add(NEAR_LIMIT) >= s);
    let below_half = estimate >= MIN_ESTIMATE && u64::from(input_tokens) * 2 < estimate;
    near_limit || below_half
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use turbid_backends::backend::{BackendError, Capabilities, Health, ModelInfo};

    #[test]
    fn effective_limit_is_the_smaller_known_side() {
        assert_eq!(effective_limit(None, None), None);
        assert_eq!(effective_limit(Some(8192), None), Some(8192));
        assert_eq!(effective_limit(None, Some(4096)), Some(4096));
        assert_eq!(effective_limit(Some(8192), Some(4096)), Some(4096));
        assert_eq!(effective_limit(Some(4096), Some(8192)), Some(4096));
        // An unset context follows the whole served window; a matching one keeps it.
        assert_eq!(effective_limit(None, Some(40960)), Some(40960));
        assert_eq!(effective_limit(Some(40960), Some(40960)), Some(40960));
    }

    #[test]
    fn truncation_near_the_served_limit() {
        assert!(truncation_suspected(4064, Some(4096), 0));
        assert!(!truncation_suspected(4063, Some(4096), 0));
        assert!(truncation_suspected(4096, Some(4096), 0));
        assert!(!truncation_suspected(4064, None, 0));
        assert!(truncation_suspected(u32::MAX, Some(4096), 0));
    }

    #[test]
    fn truncation_below_half_the_estimate_only_for_big_prompts() {
        assert!(truncation_suspected(511, None, 1024));
        assert!(!truncation_suspected(512, None, 1024));
        assert!(!truncation_suspected(10, None, 1023));
        assert!(!truncation_suspected(2000, Some(32768), 3000));
    }

    #[test]
    fn entries_expire_after_the_ttl() {
        let c = ServedContext::new();
        let t0 = Instant::now();
        c.set_at("qwen", Some(4096), t0);
        assert_eq!(c.get_at("qwen", t0), Some(4096));
        assert_eq!(
            c.get_at("qwen", t0 + TTL - Duration::from_millis(1)),
            Some(4096)
        );
        assert_eq!(c.get_at("qwen", t0 + TTL), None);
        assert_eq!(c.get_at("other", t0), None);
        c.invalidate("qwen");
        assert_eq!(c.get_at("qwen", t0), None);
    }

    #[test]
    fn the_last_known_value_outlives_the_ttl_and_says_it_is_stale() {
        let c = ServedContext::new();
        let t0 = Instant::now();
        assert_eq!(c.last_known_at("qwen", t0), (None, true), "unknown is due");
        c.set_at("qwen", Some(4096), t0);
        assert_eq!(c.last_known_at("qwen", t0), (Some(4096), false));
        // A pause longer than the TTL: still the last value, marked for a refresh.
        assert_eq!(
            c.last_known_at("qwen", t0 + TTL + Duration::from_secs(600)),
            (Some(4096), true)
        );
        assert_eq!(c.get_at("qwen", t0 + TTL), None, "get keeps the TTL");
    }

    #[test]
    fn an_empty_read_keeps_the_last_known_value_until_invalidated() {
        let c = ServedContext::new();
        let t0 = Instant::now();
        c.set_at("qwen", Some(4096), t0);
        // The model was unloaded, so the server reported nothing: the fresh entry says
        // unknown, the last known value stays.
        let t1 = t0 + TTL + Duration::from_secs(1);
        c.set_at("qwen", None, t1);
        assert_eq!(c.get_at("qwen", t1), None);
        assert_eq!(c.last_known_at("qwen", t1), (Some(4096), false));
        c.set_at("qwen", Some(8192), t1);
        assert_eq!(c.last_known_at("qwen", t1), (Some(8192), false));
        c.invalidate("qwen");
        assert_eq!(c.last_known_at("qwen", t1), (None, true));
    }

    /// A backend whose `served_context` answers `served` and counts the calls.
    struct Fake {
        served: Result<Option<u32>, ()>,
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Backend for Fake {
        fn name(&self) -> &str {
            "fake"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn health(&self) -> Result<Health, BackendError> {
            unreachable!()
        }
        async fn list_models(&self) -> Result<Vec<ModelInfo>, BackendError> {
            unreachable!()
        }
        async fn messages(
            &self,
            _body: serde_json::Value,
        ) -> Result<serde_json::Value, BackendError> {
            unreachable!()
        }
        async fn load(&self, _keep_alive: Option<Duration>) -> Result<(), BackendError> {
            unreachable!()
        }
        async fn unload(&self) -> Result<(), BackendError> {
            unreachable!()
        }
        async fn served_context(&self) -> Result<Option<u32>, BackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.served
                .map_err(|()| BackendError::Unreachable("down".to_owned()))
        }
    }

    fn fake(served: Result<Option<u32>, ()>) -> Fake {
        Fake {
            served,
            calls: AtomicUsize::new(0),
        }
    }

    #[tokio::test]
    async fn refresh_asks_only_when_stale() {
        let c = ServedContext::new();
        let b = fake(Ok(Some(4096)));
        assert_eq!(c.refresh("qwen", &b).await, Some(4096));
        assert_eq!(c.get("qwen"), Some(4096));
        assert_eq!(c.refresh("qwen", &b).await, Some(4096));
        assert_eq!(
            b.calls.load(Ordering::SeqCst),
            1,
            "a fresh entry needs no I/O"
        );
        c.invalidate("qwen");
        assert_eq!(c.refresh("qwen", &b).await, Some(4096));
        assert_eq!(
            b.calls.load(Ordering::SeqCst),
            2,
            "invalidate forces a new ask"
        );
    }

    #[tokio::test]
    async fn refresh_treats_errors_as_unknown() {
        let c = ServedContext::new();
        let b = fake(Err(()));
        assert_eq!(c.refresh("qwen", &b).await, None);
        assert_eq!(c.get("qwen"), None);
        c.set("qwen", Some(2048));
        assert_eq!(c.get("qwen"), Some(2048));
    }
}
