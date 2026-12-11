//! OTLP/HTTP trace export (ADR-023): traces become spans ([`turbid_core::otlp`]) posted as
//! JSON to `otel.endpoint`. Spans carry routing metadata only, never prompt or answer text
//! (ADR-009).
//!
//! [`OtelExporter::export`] only queues: the queue holds 1024 traces and drops the oldest
//! when full. A background task sends up to 64 traces at a time, at the latest 2 s after
//! the first one was queued. A batch that gets a 5xx answer, times out or cannot connect is
//! sent once more and then dropped; any other non-2xx answer drops it at once.

use crate::state::lock;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use turbid_core::config::{BackendKind, OtelConfig};
use turbid_core::protocol::TraceRecord;

/// Traces queued before the oldest is dropped.
pub const QUEUE: usize = 1024;
/// Traces per request.
pub const BATCH: usize = 64;

/// Tunables of the exporter; [`OtelOptions::default`] is what the daemon uses.
#[derive(Clone)]
pub struct OtelOptions {
    /// Longest wait between the first queued trace and its batch being sent.
    pub batch_wait: Duration,
    /// Timeout of one POST.
    pub timeout: Duration,
    /// Wait before the one retry of a failed batch.
    pub retry_delay: Duration,
    /// Backend name to kind, for `gen_ai.system`.
    pub kinds: HashMap<String, BackendKind>,
    /// Reads the variable named by `headers_env`; the process environment by default.
    pub env: fn(&str) -> Option<String>,
}

impl Default for OtelOptions {
    fn default() -> Self {
        Self {
            batch_wait: Duration::from_secs(2),
            timeout: Duration::from_secs(10),
            retry_delay: Duration::from_millis(500),
            kinds: HashMap::new(),
            env: |k| std::env::var(k).ok(),
        }
    }
}

/// Exporter counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct OtelStats {
    /// Traces the collector accepted.
    pub exported: u64,
    /// Traces dropped because the queue was full.
    pub dropped_full: u64,
    /// Traces dropped because their batch failed twice (or was refused).
    pub dropped_failed: u64,
    /// Batches that were sent a second time.
    pub retries: u64,
}

/// Handle to the export queue. Cloning shares it; the background task stops when the last
/// clone drops.
#[derive(Clone)]
pub struct OtelExporter {
    inner: Arc<Inner>,
}

struct Inner {
    shared: Arc<Shared>,
    task: AbortHandle,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Shared {
    queue: Mutex<VecDeque<TraceRecord>>,
    notify: Notify,
    stats: Mutex<OtelStats>,
}

impl OtelExporter {
    /// Starts the exporter with the default options. Must be called inside a tokio runtime.
    pub fn start(cfg: &OtelConfig) -> OtelExporter {
        Self::start_with(cfg, OtelOptions::default())
    }

    /// Starts the exporter with `opts`. Must be called inside a tokio runtime.
    pub fn start_with(cfg: &OtelConfig, opts: OtelOptions) -> OtelExporter {
        let headers = match &cfg.headers_env {
            Some(var) => match (opts.env)(var) {
                Some(v) => parse_headers(&v),
                None => {
                    tracing::warn!(
                        var = %var,
                        "otel.headers_env names a variable that is not set; sending no extra headers"
                    );
                    HeaderMap::new()
                }
            },
            None => HeaderMap::new(),
        };
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            stats: Mutex::new(OtelStats::default()),
        });
        let sender = Sender {
            client: reqwest::Client::new(),
            endpoint: cfg.endpoint.clone(),
            service: cfg.service_name.clone(),
            headers,
            opts,
        };
        let task = tokio::spawn(crate::in_panic_scope(run(shared.clone(), sender))).abort_handle();
        OtelExporter {
            inner: Arc::new(Inner { shared, task }),
        }
    }

    /// Queues `trace` for export. Never waits; drops the oldest queued trace when full.
    pub fn export(&self, trace: &TraceRecord) {
        let shared = &self.inner.shared;
        {
            let mut queue = lock(&shared.queue);
            if queue.len() >= QUEUE {
                queue.pop_front();
                lock(&shared.stats).dropped_full += 1;
            }
            queue.push_back(trace.clone());
        }
        shared.notify.notify_one();
    }

    pub fn stats(&self) -> OtelStats {
        lock(&self.inner.shared.stats).clone()
    }
}

/// `k=v,k2=v2` (the OTEL_EXPORTER_OTLP_HEADERS style). Pairs without `=` or with an invalid
/// name or value are skipped with a warning naming the key only (values may be secrets).
pub fn parse_headers(text: &str) -> HeaderMap {
    let mut out = HeaderMap::new();
    for pair in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let Some((k, v)) = pair.split_once('=') else {
            tracing::warn!("an otel header entry has no `=`; skipping it");
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            (Ok(name), Ok(mut value)) => {
                value.set_sensitive(true);
                out.insert(name, value);
            }
            _ => tracing::warn!(header = k, "an otel header is not valid; skipping it"),
        }
    }
    out
}

struct Sender {
    client: reqwest::Client,
    endpoint: String,
    service: String,
    headers: HeaderMap,
    opts: OtelOptions,
}

enum Outcome {
    Sent,
    Retry(String),
    Drop(String),
}

impl Sender {
    async fn post(&self, body: &serde_json::Value) -> Outcome {
        let request = self
            .client
            .post(&self.endpoint)
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .timeout(self.opts.timeout)
            .json(body);
        match request.send().await {
            Ok(r) if r.status().is_success() => Outcome::Sent,
            Ok(r) if r.status().is_server_error() => {
                Outcome::Retry(format!("the collector answered {}", r.status()))
            }
            Ok(r) => Outcome::Drop(format!("the collector answered {}", r.status())),
            Err(e) if e.is_timeout() || e.is_connect() => Outcome::Retry(e.to_string()),
            Err(e) => Outcome::Drop(e.to_string()),
        }
    }

    async fn send(&self, shared: &Shared, batch: &[TraceRecord]) {
        let body = turbid_core::otlp::spans_with_kinds(&self.service, batch, &self.opts.kinds);
        let n = batch.len() as u64;
        let mut outcome = self.post(&body).await;
        if let Outcome::Retry(_) = outcome {
            lock(&shared.stats).retries += 1;
            tokio::time::sleep(self.opts.retry_delay).await;
            outcome = self.post(&body).await;
        }
        match outcome {
            Outcome::Sent => lock(&shared.stats).exported += n,
            Outcome::Retry(why) | Outcome::Drop(why) => {
                lock(&shared.stats).dropped_failed += n;
                tracing::warn!(traces = n, reason = %why, "could not export traces to the OTLP endpoint; dropped them");
            }
        }
    }
}

async fn run(shared: Arc<Shared>, sender: Sender) {
    loop {
        while lock(&shared.queue).is_empty() {
            shared.notify.notified().await;
        }
        let deadline = tokio::time::Instant::now() + sender.opts.batch_wait;
        while lock(&shared.queue).len() < BATCH {
            tokio::select! {
                () = shared.notify.notified() => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        let batch: Vec<TraceRecord> = {
            let mut queue = lock(&shared.queue);
            let n = queue.len().min(BATCH);
            queue.drain(..n).collect()
        };
        if !batch.is_empty() {
            sender.send(&shared, &batch).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::time::Instant;
    use turbid_core::protocol::Verdict;
    use turbid_core::types::RequestClass;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn trace(id: &str) -> TraceRecord {
        TraceRecord {
            id: id.into(),
            ts_ms: 1_700_000_000_000,
            session: Some("s".into()),
            class: RequestClass::Main,
            agent_type: None,
            origin: None,
            target: "local:qwen".into(),
            rule: None,
            reason: "rule".into(),
            tokens_in: 10,
            tokens_out: 20,
            ttft_ms: None,
            duration_ms: 30,
            verdict: Verdict::Ok,
            detail: None,
            escalated_to: None,
            cost_avoided_usd: 0.0,
            guard: None,
            signals: Default::default(),
        }
    }

    fn cfg(server: &MockServer) -> OtelConfig {
        OtelConfig {
            endpoint: format!("{}/v1/traces", server.uri()),
            headers_env: None,
            service_name: "turbid-test".into(),
        }
    }

    fn fast() -> OtelOptions {
        OtelOptions {
            batch_wait: Duration::from_millis(100),
            timeout: Duration::from_millis(500),
            retry_delay: Duration::from_millis(10),
            ..OtelOptions::default()
        }
    }

    async fn wait_for(mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < deadline, "condition not reached in time");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn span_count(body: &Value) -> usize {
        body["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .map_or(0, Vec::len)
    }

    #[test]
    fn headers_parse_otel_style_and_skip_bad_pairs() {
        let h = parse_headers("authorization=Bearer abc, x-team = core,broken,bad name=v,");
        assert_eq!(h.len(), 2);
        assert_eq!(h["authorization"], "Bearer abc");
        assert_eq!(h["x-team"], "core");
        assert!(parse_headers("").is_empty());
    }

    #[tokio::test]
    async fn traces_are_batched_as_otlp_json_with_env_headers() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/traces"))
            .and(header("content-type", "application/json"))
            .and(header("authorization", "Bearer t0k"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let mut c = cfg(&server);
        c.headers_env = Some("TURBID_TEST_OTEL_HEADERS".into());
        let opts = OtelOptions {
            env: |k| (k == "TURBID_TEST_OTEL_HEADERS").then(|| "authorization=Bearer t0k".into()),
            ..fast()
        };
        let exp = OtelExporter::start_with(&c, opts);
        for i in 0..70 {
            exp.export(&trace(&format!("tr{i}")));
        }
        wait_for(|| exp.stats().exported == 70).await;
        let reqs = server.received_requests().await.unwrap_or_default();
        let counts: Vec<usize> = reqs
            .iter()
            .map(|r| span_count(&serde_json::from_slice(&r.body).unwrap_or_default()))
            .collect();
        assert_eq!(counts, [64, 6]);
        let body: Value = serde_json::from_slice(&reqs[0].body).unwrap_or_default();
        assert_eq!(
            body["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
            "turbid-test"
        );
        assert_eq!(exp.stats().retries, 0);
    }

    #[tokio::test]
    async fn a_5xx_batch_is_retried_once_then_dropped() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let exp = OtelExporter::start_with(&cfg(&server), fast());
        exp.export(&trace("a"));
        wait_for(|| exp.stats().dropped_failed == 1).await;
        assert_eq!(
            server.received_requests().await.unwrap_or_default().len(),
            2
        );
        let s = exp.stats();
        assert_eq!((s.exported, s.retries), (0, 1));
    }

    #[tokio::test]
    async fn a_5xx_then_success_exports_the_batch() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(502))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let exp = OtelExporter::start_with(&cfg(&server), fast());
        exp.export(&trace("a"));
        wait_for(|| exp.stats().exported == 1).await;
        assert_eq!(exp.stats().retries, 1);
    }

    #[tokio::test]
    async fn a_4xx_is_dropped_without_retry() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let exp = OtelExporter::start_with(&cfg(&server), fast());
        exp.export(&trace("a"));
        wait_for(|| exp.stats().dropped_failed == 1).await;
        assert_eq!(
            server.received_requests().await.unwrap_or_default().len(),
            1
        );
        assert_eq!(exp.stats().retries, 0);
    }

    #[tokio::test]
    async fn a_timeout_is_retried_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;
        let exp = OtelExporter::start_with(&cfg(&server), fast());
        exp.export(&trace("a"));
        wait_for(|| exp.stats().dropped_failed == 1).await;
        assert_eq!(exp.stats().retries, 1);
    }

    #[tokio::test]
    async fn export_never_blocks_and_drops_the_oldest_when_full() {
        // An endpoint nothing listens on, and a long batch wait: everything stays queued.
        let c = OtelConfig {
            endpoint: "http://127.0.0.1:9/v1/traces".into(),
            headers_env: None,
            service_name: "t".into(),
        };
        let opts = OtelOptions {
            batch_wait: Duration::from_secs(3600),
            ..fast()
        };
        let exp = OtelExporter::start_with(&c, opts);
        // Keep the background task from taking a batch: the queue is filled synchronously.
        let started = Instant::now();
        for i in 0..(QUEUE + 10) {
            exp.export(&trace(&format!("tr{i}")));
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(exp.stats().dropped_full, 10);
        let queue = lock(&exp.inner.shared.queue);
        assert_eq!(queue.len(), QUEUE);
        assert_eq!(queue.front().map(|t| t.id.as_str()), Some("tr10"));
    }
}
