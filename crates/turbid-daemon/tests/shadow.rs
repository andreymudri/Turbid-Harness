//! Integration tests for shadow replay and promotion (plan M3 task T8): a real daemon `run()`
//! on a temp `TURBID_HOME`, captures written to its capture store, wiremock playing the local
//! Ollama backend and Anthropic, a fake GPU probe to pause the scheduler, and raw JSON lines
//! over the control socket.

// Test helpers outside `#[test]` fns fail loudly on setup errors, as the tests themselves do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::task::JoinHandle;
use turbid_backends::gpu::{GpuProbe, GpuSnapshot};
use turbid_core::ipc;
use turbid_core::ipc::{ReadHalf as OwnedReadHalf, WriteHalf as OwnedWriteHalf};
use turbid_core::paths::Paths;
use turbid_core::probe::{Scorecard, ScorecardStore};
use turbid_core::protocol::{TraceRecord, Verdict};
use turbid_core::shadow::CaptureStore;
use turbid_core::trace::TraceStore;
use turbid_core::types::RequestClass;
use turbid_daemon::{DaemonOptions, run};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(15);

/// The variable holding the test API key: PATH, which is set in a test run whether it
/// comes from cargo or the test binary is run directly, so no test has to change the
/// process environment (a variable only cargo sets, such as CARGO_PKG_NAME, made the proxy
/// answer a misleading 529 when the binary ran outside cargo).
const KEY_ENV: &str = "PATH";

/// Fails with the reason when [`KEY_ENV`] is unset or empty: the daemon would have no API
/// key and answer Claude-bound requests with errors that look like proxy bugs.
fn assert_key_env() {
    assert!(
        std::env::var_os(KEY_ENV).is_some_and(|v| !v.is_empty()),
        "{KEY_ENV} must be set: these tests use its value as the Anthropic API key"
    );
}

/// Claude's captured answer, and what an agreeing local model says.
const CLAUDE_TEXT: &str = "The config file sets the proxy port to 8080 for local use.";
const AGREEING_TEXT: &str = "The proxy port in the config file is 8080.";
const DISAGREEING_TEXT: &str = "Bananas are yellow and grow in bunches.";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn message(model: &str, text: &str) -> Value {
    json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 120, "output_tokens": 7}
    })
}

/// A captured Claude Code request whose prompt carries `marker`.
fn captured_request(marker: &str) -> Value {
    json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 256,
        "stream": true,
        "system": [{"type": "text", "text": "You are Claude Code."}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": format!("where is the port? {marker}")}]}]
    })
}

/// Saves auxiliary captures oldest first: one the local model will disagree on, then
/// `agreeing` it will agree on.
fn save_captures(paths: &Paths, agreeing: usize) {
    let store = CaptureStore::new(paths.data_dir.join("captures"), 200);
    let answer = message("claude-haiku-4-5", CLAUDE_TEXT);
    store
        .save(
            RequestClass::Auxiliary,
            &captured_request("marker-disagree-0"),
            &answer,
        )
        .unwrap();
    for i in 0..agreeing {
        store
            .save(
                RequestClass::Auxiliary,
                &captured_request(&format!("marker-agree-{i}")),
                &answer,
            )
            .unwrap();
    }
}

fn claude_trace(i: usize) -> TraceRecord {
    TraceRecord {
        id: format!("t-{i}"),
        ts_ms: now_ms() - 1000 - i as i64,
        session: Some("s".into()),
        class: RequestClass::Auxiliary,
        agent_type: None,
        origin: None,
        target: "claude:haiku".into(),
        rule: Some("default".into()),
        reason: "no route matched".into(),
        tokens_in: 100,
        tokens_out: 10,
        ttft_ms: Some(50),
        duration_ms: 100,
        verdict: Verdict::Ok,
        detail: None,
        escalated_to: None,
        cost_avoided_usd: 0.0,
        guard: None,
        signals: Default::default(),
    }
}

/// Everything the tuner needs besides a shadow run to propose auxiliary on local:qwen.
fn tuner_evidence(paths: &Paths) {
    ScorecardStore::new(paths.data_dir.join("scorecards.json"))
        .save(&Scorecard {
            target: "local:qwen".parse().unwrap(),
            model: Some("qwen3:8b".into()),
            ts_ms: now_ms(),
            results: Vec::new(),
            passed_classes: vec![RequestClass::Auxiliary],
        })
        .unwrap();
    let store = TraceStore::open(&paths.traces_db()).unwrap();
    for i in 0..25 {
        store.insert(&claude_trace(i)).unwrap();
    }
}

async fn ollama_mock() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.12.0"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("marker-agree-"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message("qwen3:8b", AGREEING_TEXT)))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(message("qwen3:8b", DISAGREEING_TEXT)),
        )
        .with_priority(2)
        .mount(&server)
        .await;
    server
}

async fn anthropic_mock() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(message("claude-haiku-4-5", CLAUDE_TEXT)),
        )
        .mount(&server)
        .await;
    server
}

async fn messages_received(server: &MockServer) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/v1/messages")
        .collect()
}

struct FakeGpu {
    busy: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl GpuProbe for FakeGpu {
    async fn snapshot(&self) -> anyhow::Result<Option<GpuSnapshot>> {
        let foreign = if self.busy.load(Ordering::SeqCst) {
            vec![("blender".to_string(), 4096)]
        } else {
            Vec::new()
        };
        Ok(Some(GpuSnapshot {
            name: Some("Fake GPU".into()),
            total_mb: 24576,
            free_mb: 10000,
            foreign,
        }))
    }
}

struct Setup {
    local: String,
    upstream: String,
    min_samples: u32,
    min_agreement: f64,
    gpu: Option<Arc<dyn GpuProbe>>,
}

impl Setup {
    fn new(local: &MockServer, upstream: &MockServer) -> Self {
        Self {
            local: local.uri(),
            upstream: upstream.uri(),
            min_samples: 4,
            min_agreement: 0.75,
            gpu: None,
        }
    }

    fn toml(&self) -> String {
        format!(
            "auth = \"api-key\"\n\n\
             [features]\ngpu_scheduler = {gpu}\nvault = false\ntuner = true\n\n\
             [proxy]\nlisten = \"127.0.0.1:0\"\nupstream = \"{upstream}\"\napi_key_env = \"{KEY_ENV}\"\n\n\
             [backends.qwen]\nkind = \"ollama\"\nurl = \"{local}\"\nmodel = \"qwen3:8b\"\ncontext = 8192\nslots = 1\n\n\
             [shadow]\nmin_samples = {min_samples}\nmin_agreement = {min_agreement:?}\n",
            gpu = self.gpu.is_some(),
            upstream = self.upstream,
            local = self.local,
            min_samples = self.min_samples,
            min_agreement = self.min_agreement,
        )
    }
}

struct Daemon {
    home: tempfile::TempDir,
    paths: Paths,
    handle: JoinHandle<anyhow::Result<()>>,
}

async fn start(setup: Setup, prep: impl FnOnce(&Paths)) -> Daemon {
    assert_key_env();
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::write(paths.user_config(), setup.toml()).unwrap();
    prep(&paths);
    let handle = tokio::spawn(run(DaemonOptions {
        paths: paths.clone(),
        start_dir: home.path().to_path_buf(),
        listener: None,
        gpu: setup.gpu,
        backends: None,
        idle_exit: None,
    }));
    let deadline = Instant::now() + WAIT;
    while ipc::connect(&paths.control_socket()).await.is_err() {
        assert!(Instant::now() < deadline, "daemon socket never came up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Daemon {
        home,
        paths,
        handle,
    }
}

impl Daemon {
    async fn conn(&self) -> Conn {
        let mut c = Conn::open(&self.paths.control_socket()).await;
        c.hello().await;
        c
    }

    async fn stop(self) {
        let mut c = self.conn().await;
        let _ = c.call(json!({"method": "shutdown"})).await;
        let out = tokio::time::timeout(WAIT, self.handle)
            .await
            .expect("daemon did not stop in time")
            .unwrap();
        out.unwrap();
        drop(self.home);
    }
}

struct Conn {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl Conn {
    async fn open(path: &Path) -> Conn {
        let s = ipc::connect(path).await.unwrap();
        let (r, w) = s.into_split();
        Conn {
            lines: BufReader::new(r).lines(),
            writer: w,
            next_id: 1,
        }
    }

    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(WAIT, self.lines.next_line())
            .await
            .expect("no message from the daemon in time")
            .unwrap()
            .expect("daemon closed the connection");
        serde_json::from_str(&line).unwrap()
    }

    async fn call(&mut self, method: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"id": id, "method": method}).to_string();
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
        loop {
            let msg = self.recv().await;
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }

    async fn hello(&mut self) -> Value {
        let r = self
            .call(json!({"method": "hello", "params": {"client": "test", "protocol": 1}}))
            .await;
        r["result"].clone()
    }

    async fn event_of_kind(&mut self, kind: &str) -> Value {
        loop {
            let msg = self.recv().await;
            if let Some(e) = msg.get("event")
                && e["kind"] == kind
            {
                return e.clone();
            }
        }
    }
}

/// Starts a shadow run on a subscribed connection and waits for its `shadow_finished`.
async fn shadow(d: &Daemon, n: Option<u32>) -> Value {
    let mut events = d.conn().await;
    events.call(json!({"method": "subscribe"})).await;
    let mut c = d.conn().await;
    let mut params = json!({"target": "local:qwen", "class": "auxiliary"});
    if let Some(n) = n {
        params["n"] = json!(n);
    }
    let r = c.call(json!({"method": "shadow", "params": params})).await;
    let id = r["result"]
        .as_str()
        .unwrap_or_else(|| panic!("{r}"))
        .to_owned();
    assert!(id.starts_with("s-"), "{id}");
    let e = events.event_of_kind("shadow_finished").await;
    assert_eq!(e["id"], id.as_str(), "{e}");
    e
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_error_body_never_reaches_the_sample_reason() {
    let ollama = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.12.0"})))
        .mount(&ollama)
        .await;
    // The error body quotes the prompt back, as some servers do.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "cannot parse 'where is the port? marker-error-0' near token 3"}
        })))
        .mount(&ollama)
        .await;
    let anthropic = anthropic_mock().await;
    let d = start(Setup::new(&ollama, &anthropic), |paths| {
        let store = CaptureStore::new(paths.data_dir.join("captures"), 200);
        store
            .save(
                RequestClass::Auxiliary,
                &captured_request("marker-error-0"),
                &message("claude-haiku-4-5", CLAUDE_TEXT),
            )
            .unwrap();
    })
    .await;
    let run = shadow(&d, None).await;
    assert_eq!(run["samples"], 1, "{run}");
    let reason = run["details"][0]["reason"].as_str().unwrap();
    assert_eq!(
        reason, "the local backend failed: backend returned 400",
        "{run}"
    );
    let text = run.to_string();
    for secret in ["where is the port", "marker-error", "cannot parse"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    d.stop().await;
}

async fn tune(d: &Daemon) -> Vec<Value> {
    let mut c = d.conn().await;
    let r = c.call(json!({"method": "tune"})).await;
    r["result"]
        .as_array()
        .unwrap_or_else(|| panic!("{r}"))
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_scores_local_answers_against_claude_and_never_calls_anthropic() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let d = start(Setup::new(&ollama, &anthropic), |paths| {
        save_captures(paths, 3);
    })
    .await;

    let run = shadow(&d, None).await;
    assert_eq!(run["target"], "local:qwen", "{run}");
    assert_eq!(run["class"], "auxiliary", "{run}");
    assert_eq!(run["samples"], 4, "{run}");
    assert_eq!(run["agreed"], 3, "{run}");
    assert_eq!(run["agreement"], 0.75, "{run}");
    let details = run["details"].as_array().unwrap();
    assert_eq!(details.len(), 4);
    // Newest capture first; the oldest is the one the local model disagrees on.
    assert!(details[..3].iter().all(|s| s["agreed"] == true), "{run}");
    assert_eq!(details[3]["agreed"], false, "{run}");
    let reason = details[3]["reason"].as_str().unwrap();
    assert!(reason.starts_with("text similarity"), "{reason}");
    // No prompt or answer text in the run.
    let text = run.to_string();
    for secret in ["where is the port", "8080", "Bananas"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }

    // Each capture went to the local backend, non-streaming, as the target's model.
    let sent = messages_received(&ollama).await;
    assert_eq!(sent.len(), 4);
    for r in &sent {
        let body: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(body["model"], "qwen3:8b", "{body}");
        assert_ne!(body["stream"], true, "{body}");
    }
    assert!(messages_received(&anthropic).await.is_empty());

    // The run is stored; `n` replays only the newest captures.
    let mut c = d.conn().await;
    let r = c.call(json!({"method": "shadow_runs"})).await;
    let runs = r["result"].as_array().unwrap_or_else(|| panic!("{r}"));
    assert_eq!(runs.len(), 1, "{r}");
    assert_eq!(runs[0]["id"], run["id"]);

    let two = shadow(&d, Some(2)).await;
    assert_eq!(two["samples"], 2, "{two}");
    assert_eq!(two["agreed"], 2, "{two}");
    let r = c.call(json!({"method": "shadow_runs"})).await;
    let runs = r["result"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "{r}");
    assert_eq!(runs[0]["id"], two["id"], "newest first: {r}");
    assert!(messages_received(&anthropic).await.is_empty());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_passing_run_with_enough_samples_leads_to_a_promotion_proposal() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let d = start(Setup::new(&ollama, &anthropic), |paths| {
        save_captures(paths, 3);
        tuner_evidence(paths);
    })
    .await;

    // Probes are required by default: no shadow run, no proposal.
    assert!(tune(&d).await.is_empty());

    // The newest 3 captures all agree, but 3 is under shadow.min_samples (4).
    let few = shadow(&d, Some(3)).await;
    assert_eq!(few["agreement"], 1.0, "{few}");
    assert!(tune(&d).await.is_empty());

    // 3 of 4 is 0.75, which meets shadow.min_agreement.
    let run = shadow(&d, None).await;
    assert_eq!(run["samples"], 4, "{run}");
    let made = tune(&d).await;
    assert_eq!(made.len(), 1, "{made:?}");
    let p = &made[0];
    assert_eq!(p["title"], "Send auxiliary to local:qwen first", "{p}");
    let rationale = p["rationale"].as_str().unwrap();
    assert!(
        rationale.contains("shadow replay matched Claude on 3 of 4 captured requests"),
        "{rationale}"
    );
    let evidence: Vec<&str> = p["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(evidence.contains(&run["id"].as_str().unwrap()), "{p}");
    assert!(messages_received(&anthropic).await.is_empty());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_proposal_when_agreement_is_below_the_minimum() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama, &anthropic);
    setup.min_agreement = 0.9;
    let d = start(setup, |paths| {
        save_captures(paths, 3);
        tuner_evidence(paths);
    })
    .await;
    let run = shadow(&d, None).await;
    assert_eq!(run["agreement"], 0.75, "{run}");
    assert!(tune(&d).await.is_empty());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_is_skipped_while_the_scheduler_is_paused() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let busy = Arc::new(AtomicBool::new(true));
    let mut setup = Setup::new(&ollama, &anthropic);
    setup.gpu = Some(Arc::new(FakeGpu { busy: busy.clone() }));
    let d = start(setup, |paths| {
        save_captures(paths, 3);
        tuner_evidence(paths);
    })
    .await;
    let mut c = d.conn().await;
    let deadline = Instant::now() + WAIT;
    loop {
        let s = c.call(json!({"method": "status"})).await;
        if s["result"]["gpu_paused"].is_string() {
            break;
        }
        assert!(Instant::now() < deadline, "the GPU never paused: {s}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Skipped, not failed: nothing is counted and nothing reaches any backend.
    let run = shadow(&d, None).await;
    assert_eq!(run["samples"], 0, "{run}");
    assert_eq!(run["agreed"], 0, "{run}");
    assert_eq!(run["details"], json!([]), "{run}");
    assert!(messages_received(&ollama).await.is_empty());
    assert!(messages_received(&anthropic).await.is_empty());
    assert!(tune(&d).await.is_empty());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_refuses_what_it_cannot_replay() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let d = start(Setup::new(&ollama, &anthropic), |_| {}).await;
    let mut c = d.conn().await;
    let r = c
        .call(
            json!({"method": "shadow", "params": {"target": "claude:haiku", "class": "auxiliary"}}),
        )
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    let r = c
        .call(json!({"method": "shadow", "params": {"target": "local:nope", "class": "auxiliary"}}))
        .await;
    assert_eq!(r["error"]["code"], "unknown_backend", "{r}");
    let r = c
        .call(json!({"method": "shadow", "params": {"target": "local:qwen", "class": "auxiliary"}}))
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    assert_eq!(
        r["error"]["message"],
        "there are no captured auxiliary requests to replay; turn on capture.enabled and let Claude serve some first",
        "{r}"
    );
    let r = c.call(json!({"method": "shadow_runs"})).await;
    assert_eq!(r["result"], json!([]), "{r}");
    d.stop().await;
}
