//! Integration tests for the API-key proxy: a real daemon `run()` on a temp `TURBID_HOME`,
//! wiremock (or a small hand-written HTTP server, for timed streams) playing Ollama,
//! llama.cpp and Anthropic, and a reqwest client playing Claude Code.

// Test helpers outside `#[test]` fns fail loudly on setup errors, as the tests themselves do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use bytes::Bytes;
use futures::StreamExt as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::task::JoinHandle;
use turbid_core::ipc;
use turbid_core::ipc::{ReadHalf as OwnedReadHalf, WriteHalf as OwnedWriteHalf};
use turbid_core::paths::Paths;
use turbid_core::privacy::FingerprintStore;
use turbid_core::probe::{Scorecard, ScorecardStore};
use turbid_core::protocol::{ShadowRun, TraceRecord, Verdict};
use turbid_core::shadow::ShadowRunStore;
use turbid_core::trace::TraceStore;
use turbid_core::types::RequestClass;
use turbid_daemon::{DaemonOptions, run};
use wiremock::matchers::{method, path};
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
/// An environment variable nobody sets: no API key.
const NO_KEY_ENV: &str = "TURBID_TEST_NO_SUCH_KEY_VARIABLE";

fn api_key() -> String {
    std::env::var(KEY_ENV).expect("PATH is set; see assert_key_env")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

// ---------------------------------------------------------------------------------------
// Bodies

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

fn sse_of(model: &str, text: &str) -> String {
    turbid_backends::sse::from_message(&message(model, text))
        .iter()
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
        .collect()
}

fn request_body(model: &str, text: &str, stream: bool) -> Value {
    json!({
        "model": model,
        "max_tokens": 256,
        "stream": stream,
        "system": [{"type": "text", "text": "You are Claude Code."}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": text}]}],
        "metadata": {"user_id": "user_abc_session_s1"}
    })
}

/// Parsed `(event, data)` frames of an SSE body.
fn frames(body: &str) -> Vec<(String, Value)> {
    let mut parser = turbid_backends::sse::SseParser::new();
    parser
        .push(body.as_bytes())
        .into_iter()
        .map(|e| {
            (
                e.event,
                serde_json::from_str(&e.data).unwrap_or(Value::Null),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Mocks

async fn ollama_mock() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.12.0"})))
        .mount(&server)
        .await;
    server
}

async fn local_streams(server: &MockServer, text: &str) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_of("qwen3:8b", text)),
        )
        .mount(server)
        .await;
}

async fn anthropic_mock() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("request-id", "req_upstream_1")
                .set_body_string(sse_of("claude-sonnet-4-5", "from claude")),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

/// Requests a mock received on `/v1/messages`.
async fn messages_received(server: &MockServer) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/v1/messages")
        .collect()
}

/// A hand-written local server whose `/v1/messages` answer streams `frames`, each after its
/// delay, with chunked encoding. `GET` requests get a version JSON.
async fn timed_server(frames: Vec<(Duration, String)>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let frames = Arc::new(frames);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let frames = frames.clone();
            tokio::spawn(async move {
                let mut buf: Vec<u8> = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head_end, len) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break (p + 4, len);
                    }
                };
                while buf.len() < head_end + len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                if buf.starts_with(b"GET") {
                    let body = r#"{"version":"0.12.0"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
                if sock.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for (delay, frame) in frames.iter() {
                    tokio::time::sleep(*delay).await;
                    let chunk = format!("{:x}\r\n{frame}\r\n", frame.len());
                    if sock.write_all(chunk.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = sock.flush().await;
                }
                let _ = sock.write_all(b"0\r\n\r\n").await;
                let _ = sock.flush().await;
            });
        }
    });
    format!("http://{addr}")
}

// ---------------------------------------------------------------------------------------
// The daemon

struct Setup {
    local_url: String,
    local_kind: &'static str,
    upstream: String,
    key_env: &'static str,
    features: String,
    extra: String,
}

impl Setup {
    fn new(local_url: &str, upstream: &str) -> Self {
        Self {
            local_url: local_url.to_owned(),
            local_kind: "ollama",
            upstream: upstream.to_owned(),
            key_env: KEY_ENV,
            features: String::new(),
            extra: String::new(),
        }
    }

    fn toml(&self) -> String {
        format!(
            "auth = \"api-key\"\n\n\
             [features]\ngpu_scheduler = false\nvault = false\n{features}\n\n\
             [proxy]\nlisten = \"127.0.0.1:0\"\nupstream = \"{upstream}\"\napi_key_env = \"{key_env}\"\n\n\
             [backends.qwen]\nkind = \"{kind}\"\nurl = \"{local}\"\nmodel = \"qwen3:8b\"\ncontext = 8192\nslots = 2\n\n\
             {extra}\n",
            features = self.features,
            upstream = self.upstream,
            key_env = self.key_env,
            kind = self.local_kind,
            local = self.local_url,
            extra = self.extra,
        )
    }
}

/// `[[routes]]` sending `classes` to `to`.
fn route(classes: &[&str], to: &[&str]) -> String {
    let classes: Vec<String> = classes.iter().map(|c| format!("\"{c}\"")).collect();
    let to: Vec<String> = to.iter().map(|t| format!("\"{t}\"")).collect();
    format!(
        "[[routes]]\nmatch.class = [{}]\nto = [{}]\n\n",
        classes.join(", "),
        to.join(", ")
    )
}

fn card(target: &str, passed: &[RequestClass]) -> Scorecard {
    Scorecard {
        target: target.parse().unwrap(),
        model: Some("qwen3:8b".into()),
        ts_ms: now_ms(),
        results: Vec::new(),
        passed_classes: passed.to_vec(),
    }
}

fn scorecards(paths: &Paths) -> ScorecardStore {
    ScorecardStore::new(paths.data_dir.join("scorecards.json"))
}

/// Saves a passing shadow run of `target` on `class`, which the tuner needs (with
/// `probes.required`, the default) before it proposes sending that class local.
fn passing_shadow(paths: &Paths, target: &str, class: RequestClass) {
    ShadowRunStore::new(paths.data_dir.join("shadow_runs.json"))
        .save(&ShadowRun {
            id: format!("s-{target}-{class:?}"),
            target: target.parse().unwrap(),
            class,
            ts_ms: now_ms(),
            samples: 20,
            agreed: 20,
            agreement: 1.0,
            details: Vec::new(),
        })
        .unwrap();
}

fn all_classes() -> Vec<RequestClass> {
    vec![
        RequestClass::Main,
        RequestClass::Subagent,
        RequestClass::Workflow,
        RequestClass::Compaction,
        RequestClass::Auxiliary,
    ]
}

struct Proxy {
    home: tempfile::TempDir,
    paths: Paths,
    handle: JoinHandle<anyhow::Result<()>>,
    base: String,
    token: String,
    http: reqwest::Client,
}

async fn start(setup: &Setup, prep: impl FnOnce(&Paths)) -> Proxy {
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
        gpu: None,
        backends: None,
        idle_exit: None,
    }));
    let deadline = Instant::now() + WAIT;
    while ipc::connect(&paths.control_socket()).await.is_err() {
        assert!(Instant::now() < deadline, "daemon socket never came up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut c = Conn::open(&paths.control_socket()).await;
    c.hello().await;
    let addr = loop {
        let s = c.call(json!({"method": "status"})).await;
        if let Some(a) = s["result"]["proxy"].as_str() {
            break a.to_owned();
        }
        assert!(Instant::now() < deadline, "proxy never came up: {s}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let token = format!("tok-{}", uuid::Uuid::new_v4().simple());
    let hash = hex(&Sha256::digest(token.as_bytes()));
    let r = c
        .call(json!({"method": "set_live", "params": {"key": format!("proxy.tokens.{hash}"), "value": true}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    Proxy {
        home,
        paths,
        handle,
        base: format!("http://{addr}"),
        token,
        http: reqwest::Client::new(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Proxy {
    async fn conn(&self) -> Conn {
        let mut c = Conn::open(&self.paths.control_socket()).await;
        c.hello().await;
        c
    }

    fn post(&self, path: &str, class: &str) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}{path}", self.base))
            .header("authorization", format!("Bearer {}", self.token))
            .header("x-claude-code-request-class", class)
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "claude-code-20250219")
    }

    async fn send(&self, class: &str, body: &Value) -> reqwest::Response {
        self.post("/v1/messages?beta=true", class)
            .json(body)
            .send()
            .await
            .unwrap()
    }

    /// Sends and reads the whole answer: `(status, body text)`.
    async fn ask(&self, class: &str, body: &Value) -> (u16, String) {
        let r = self.send(class, body).await;
        let status = r.status().as_u16();
        (status, r.text().await.unwrap())
    }

    /// Waits until at least `n` traces exist; newest first.
    async fn traces(&self, n: usize) -> Vec<TraceRecord> {
        let deadline = Instant::now() + WAIT;
        loop {
            let store = TraceStore::open(&self.paths.traces_db()).unwrap();
            let t = store.recent(100).unwrap();
            if t.len() >= n {
                return t;
            }
            assert!(Instant::now() < deadline, "only {} traces", t.len());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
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
        self.call(json!({"method": "hello", "params": {"client": "test", "protocol": 1}}))
            .await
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

// ---------------------------------------------------------------------------------------
// Authentication

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_without_the_run_token_get_an_anthropic_401() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;

    for auth in [None, Some("Bearer wrong-token")] {
        let mut req = p
            .http
            .post(format!("{}/v1/messages", p.base))
            .json(&request_body("claude-sonnet-4-5", "hi", false));
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        let r = req.send().await.unwrap();
        assert_eq!(r.status().as_u16(), 401);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["type"], "error", "{v}");
        assert_eq!(v["error"]["type"], "authentication_error", "{v}");
        assert!(v["error"]["message"].as_str().unwrap().len() > 10, "{v}");
    }
    assert!(messages_received(&anthropic).await.is_empty());
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Local streaming

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auxiliary_streams_locally_event_by_event_with_the_model_rewritten() {
    let all = sse_of("qwen3:8b", "a short title");
    // Split after the first delta, then hold the rest for 1.5 s.
    let cut = all.find("event: content_block_stop").unwrap();
    let (first, rest) = all.split_at(cut);
    let local = timed_server(vec![
        (Duration::ZERO, first.to_owned()),
        (Duration::from_millis(1500), rest.to_owned()),
    ])
    .await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&local, &anthropic.uri());
    setup.extra = route(&["auxiliary"], &["local:qwen", "claude:haiku"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;

    let started = Instant::now();
    let r = p
        .send(
            "auxiliary",
            &request_body("claude-haiku-4-5", "title please", true),
        )
        .await;
    assert_eq!(r.status().as_u16(), 200);
    assert!(
        r.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut stream = r.bytes_stream();
    let mut seen = String::new();
    let mut first_at = None;
    while let Some(chunk) = stream.next().await {
        let chunk: Bytes = chunk.unwrap();
        seen.push_str(&String::from_utf8_lossy(&chunk));
        if first_at.is_none() && seen.contains("content_block_delta") {
            first_at = Some(started.elapsed());
        }
    }
    let total = started.elapsed();
    let first_at = first_at.expect("no delta arrived");
    assert!(
        first_at < Duration::from_millis(1200),
        "first event came after {first_at:?}"
    );
    assert!(
        total >= Duration::from_millis(1400),
        "stream ended at {total:?}"
    );

    let f = frames(&seen);
    assert_eq!(f[0].0, "message_start", "{seen}");
    assert_eq!(f[0].1["message"]["model"], "claude-haiku-4-5", "{seen}");
    assert_eq!(f.last().unwrap().0, "message_stop", "{seen}");
    assert!(messages_received(&anthropic).await.is_empty());

    let t = &p.traces(1).await[0];
    assert_eq!(t.target, "local:qwen");
    assert_eq!(t.class, RequestClass::Auxiliary);
    assert_eq!(t.rule.as_deref(), Some("routes[0]"));
    assert_eq!(t.verdict, Verdict::Ok);
    assert_eq!(t.tokens_in, 120);
    assert_eq!(t.tokens_out, 7);
    assert!(t.ttft_ms.is_some());
    assert!(t.cost_avoided_usd > 0.0);
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_targets_get_the_backend_model_and_non_streaming_json_is_rewritten() {
    let ollama = ollama_mock().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message("qwen3:8b", "ok")))
        .mount(&ollama)
        .await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["compaction"], &["local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;

    let (status, body) = p
        .ask(
            "compaction",
            &request_body("claude-sonnet-4-5", "summarise", false),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["model"], "claude-sonnet-4-5");
    let got = messages_received(&ollama).await;
    assert_eq!(got.len(), 1);
    let sent: Value = serde_json::from_slice(&got[0].body).unwrap();
    assert_eq!(sent["model"], "qwen3:8b");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pings_flow_while_a_local_backend_is_silent() {
    let ollama = ollama_mock().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_of("qwen3:8b", "late"))
                .set_delay(Duration::from_millis(5600)),
        )
        .mount(&ollama)
        .await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["auxiliary"], &["local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;

    let (status, body) = p
        .ask("auxiliary", &request_body("claude-haiku-4-5", "hi", true))
        .await;
    assert_eq!(status, 200);
    let f = frames(&body);
    assert_eq!(f[0].0, "ping", "{body}");
    let start_at = f.iter().position(|(e, _)| e == "message_start").unwrap();
    assert!(start_at >= 1, "{body}");
    assert_eq!(f.last().unwrap().0, "message_stop");
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Claude upstream

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn main_goes_to_claude_with_the_api_key_and_never_the_incoming_credential() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;

    let body = request_body("claude-sonnet-4-5", "write code", true);
    let r = p.send("main", &body).await;
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(r.headers()["request-id"], "req_upstream_1");
    let text = r.text().await.unwrap();
    let f = frames(&text);
    assert_eq!(f[0].1["message"]["model"], "claude-sonnet-4-5");

    let got = messages_received(&anthropic).await;
    assert_eq!(got.len(), 1);
    let h = &got[0].headers;
    assert_eq!(h["x-api-key"], api_key().as_str());
    assert!(
        h.get("authorization").is_none(),
        "authorization was forwarded"
    );
    assert_eq!(h["anthropic-beta"], "claude-code-20250219");
    let sent: Value = serde_json::from_slice(&got[0].body).unwrap();
    assert_eq!(sent, body);
    assert!(messages_received(&ollama).await.is_empty());

    let t = &p.traces(1).await[0];
    assert_eq!(t.target, "claude:sonnet");
    assert_eq!(t.rule.as_deref(), Some("default"));
    assert_eq!(t.cost_avoided_usd, 0.0);
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Errors and fallback

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_context_overflow_is_reworded_for_claude_code() {
    let ollama = ollama_mock().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "type": "error",
            "error": {"type": "invalid_request_error", "message": "prompt too long: 9000 tokens, context length 8192"}
        })))
        .mount(&ollama)
        .await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["compaction"], &["local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;

    let (status, body) = p
        .ask(
            "compaction",
            &request_body("claude-sonnet-4-5", "long", true),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["type"], "error");
    assert_eq!(v["error"]["type"], "invalid_request_error");
    assert_eq!(
        v["error"]["message"],
        "prompt is too long: 9000 tokens > 8192 maximum"
    );
    let t = &p.traces(1).await[0];
    assert_eq!(t.verdict, Verdict::Failed);
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unavailable_local_model_is_a_529_overloaded_error() {
    let ollama = ollama_mock().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(500).set_body_string("model crashed"))
        .mount(&ollama)
        .await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["auxiliary"], &["local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;
    let (status, body) = p
        .ask("auxiliary", &request_body("claude-haiku-4-5", "x", true))
        .await;
    assert_eq!(status, 529, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["type"], "overloaded_error");
    assert_eq!(v["error"]["message"], "local model qwen is unavailable");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_500_falls_back_to_the_next_target_transparently() {
    let ollama = ollama_mock().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&ollama)
        .await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["auxiliary"], &["local:qwen", "claude:haiku"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;

    let (status, body) = p
        .ask("auxiliary", &request_body("claude-haiku-4-5", "x", true))
        .await;
    assert_eq!(status, 200, "{body}");
    let f = frames(&body);
    assert_eq!(f[0].0, "message_start");
    assert_eq!(f.last().unwrap().0, "message_stop");
    assert_eq!(messages_received(&ollama).await.len(), 1);
    assert_eq!(messages_received(&anthropic).await.len(), 1);

    let t = &p.traces(1).await[0];
    assert_eq!(t.target, "local:qwen");
    assert_eq!(t.verdict, Verdict::Escalated);
    assert_eq!(t.escalated_to.as_deref(), Some("claude:haiku"));
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// count_tokens

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn count_tokens_asks_a_local_backend_that_can_count() {
    let llama = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
        .mount(&llama)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 4321})))
        .mount(&llama)
        .await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&llama.uri(), &anthropic.uri());
    setup.local_kind = "llama-cpp";
    setup.extra = route(&["auxiliary"], &["local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;
    let r = p
        .post("/v1/messages/count_tokens?beta=true", "auxiliary")
        .json(&request_body("claude-haiku-4-5", "count me", false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v, json!({"input_tokens": 4321}));
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn count_tokens_falls_back_to_anthropic_with_a_key() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 77})))
        .mount(&anthropic)
        .await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;
    let r = p
        .post("/v1/messages/count_tokens", "main")
        .json(&request_body("claude-sonnet-4-5", "count me", false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v, json!({"input_tokens": 77}));
    let got = anthropic.received_requests().await.unwrap();
    let counted = got
        .iter()
        .find(|r| r.url.path() == "/v1/messages/count_tokens")
        .unwrap();
    assert_eq!(counted.headers["x-api-key"], api_key().as_str());
    assert!(counted.headers.get("authorization").is_none());
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn count_tokens_estimates_without_a_key_or_a_counting_backend() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.key_env = NO_KEY_ENV;
    let p = start(&setup, |_| {}).await;
    let body = json!({
        "model": "claude-sonnet-4-5",
        "system": "abcd",
        "messages": [
            {"role": "user", "content": "efghijkl"},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "mn"}]}
        ]
    });
    let r = p
        .post("/v1/messages/count_tokens", "main")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let v: Value = r.json().await.unwrap();
    // 4 + 8 + 2 = 14 characters -> ceil(14 / 4) = 4.
    assert_eq!(v, json!({"input_tokens": 4}));
    assert!(
        anthropic
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method.as_str() != "POST")
    );
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Routing

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_target_whose_probe_failed_is_skipped() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local").await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["auxiliary"], &["local:qwen", "claude:haiku"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &[RequestClass::Compaction]))
            .unwrap();
    })
    .await;
    let (status, _) = p
        .ask("auxiliary", &request_body("claude-haiku-4-5", "x", true))
        .await;
    assert_eq!(status, 200);
    assert!(messages_received(&ollama).await.is_empty());
    assert_eq!(messages_received(&anthropic).await.len(), 1);
    let t = &p.traces(1).await[0];
    assert_eq!(t.target, "claude:haiku");
    assert!(
        t.reason
            .contains("local:qwen skipped: probe not passed for auxiliary"),
        "{}",
        t.reason
    );
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pin_set_over_rpc_overrides_the_rules_until_cleared() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local").await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;
    let mut c = p.conn().await;

    let r = c
        .call(json!({"method": "pin", "params": {"session": null, "target": "local:qwen"}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let s = c.call(json!({"method": "status"})).await;
    assert_eq!(s["result"]["pins"], json!([[null, "local:qwen"]]), "{s}");

    let (status, _) = p
        .ask("main", &request_body("claude-sonnet-4-5", "x", true))
        .await;
    assert_eq!(status, 200);
    assert_eq!(messages_received(&ollama).await.len(), 1);
    let t = &p.traces(1).await[0];
    assert_eq!(t.rule.as_deref(), Some("pin"));
    assert_eq!(t.target, "local:qwen");

    // Leaving a local pin needs force.
    let r = c
        .call(json!({"method": "pin", "params": {"session": null, "target": null}}))
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    let r = c
        .call(json!({"method": "pin", "params": {"session": null, "target": null, "force": true}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let (status, _) = p
        .ask("main", &request_body("claude-sonnet-4-5", "x", true))
        .await;
    assert_eq!(status, 200);
    assert_eq!(messages_received(&anthropic).await.len(), 1);

    let r = c
        .call(json!({"method": "pin", "params": {"session": "s1", "target": "local:nope"}}))
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shadow_methods_answer_and_status_carries_m3_fields() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;
    let mut c = p.conn().await;
    // Shadow replay is answered since T8 (tests/shadow.rs covers runs).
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
    // Incidents are answered since T7.
    let r = c
        .call(json!({"method": "incidents", "params": {"state": "open"}}))
        .await;
    assert_eq!(r["result"], json!([]), "{r}");
    let r = c
        .call(json!({"method": "set_incident_state", "params": {"id": "i-0123abcd", "state": "dismissed"}}))
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    let s = c.call(json!({"method": "status"})).await;
    assert_eq!(s["result"]["escalations"], json!([]), "{s}");
    assert_eq!(s["result"]["open_incidents"], json!(0), "{s}");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_keeps_its_target_while_the_cache_is_warm() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local").await;
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(529).set_body_json(json!({
            "type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}
        })))
        .mount(&anthropic)
        .await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["auxiliary"], &["claude:haiku", "local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;

    let send = |p: &Proxy| {
        p.post("/v1/messages", "auxiliary")
            .header("x-claude-code-session-id", "sess-1")
            .json(&request_body("claude-haiku-4-5", "x", true))
            .send()
    };
    let r = send(&p).await.unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let _ = r.text().await.unwrap();
    p.traces(1).await;
    let r = send(&p).await.unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let _ = r.text().await.unwrap();

    let t = p.traces(2).await;
    assert_eq!(t[0].target, "local:qwen");
    assert_eq!(t[0].rule.as_deref(), Some("sticky"), "{}", t[0].reason);
    assert_eq!(t[0].session.as_deref(), Some("sess-1"));
    assert_eq!(messages_received(&anthropic).await.len(), 1);
    assert_eq!(messages_received(&ollama).await.len(), 2);
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nearly_spent_quota_sends_auxiliary_local_first() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local").await;
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("anthropic-ratelimit-tokens-limit", "1000")
                .insert_header("anthropic-ratelimit-tokens-remaining", "50")
                .set_body_string(sse_of("claude-sonnet-4-5", "x")),
        )
        .mount(&anthropic)
        .await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["auxiliary"], &["claude:haiku", "local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;

    let r = p
        .send("main", &request_body("claude-sonnet-4-5", "x", true))
        .await;
    assert_eq!(r.headers()["anthropic-ratelimit-tokens-remaining"], "50");
    let _ = r.text().await.unwrap();
    p.traces(1).await;
    let (status, _) = p
        .ask("auxiliary", &request_body("claude-haiku-4-5", "x", true))
        .await;
    assert_eq!(status, 200);
    let t = p.traces(2).await;
    assert_eq!(t[0].target, "local:qwen");
    assert_eq!(t[0].rule.as_deref(), Some("quota"), "{}", t[0].reason);
    assert_eq!(messages_received(&anthropic).await.len(), 1);
    p.stop().await;
}

const SECRET: &str = "the launch codes for project nightjar are kept in the blue binder on the third shelf of the archive room and must never leave this building under any circumstances";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_only_content_never_reaches_anthropic() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local").await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.features = "privacy_routing = true".into();
    setup.extra = route(&["auxiliary"], &["claude:haiku", "local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
        FingerprintStore::open(&paths.data_dir.join("fingerprints.db"))
            .unwrap()
            .record("secrets/plan.md", SECRET)
            .unwrap();
    })
    .await;

    // Main has no local target: refused with the router's words.
    let (status, body) = p
        .ask(
            "main",
            &request_body("claude-sonnet-4-5", &format!("look: {SECRET}"), true),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["error"]["type"], "invalid_request_error");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("local-only content"),
        "{v}"
    );

    // Auxiliary can go local: it does, although Claude comes first in the rule.
    let (status, _) = p
        .ask(
            "auxiliary",
            &request_body("claude-haiku-4-5", &format!("title for: {SECRET}"), true),
        )
        .await;
    assert_eq!(status, 200);
    assert!(messages_received(&anthropic).await.is_empty());
    assert_eq!(messages_received(&ollama).await.len(), 1);
    let t = p.traces(2).await;
    assert_eq!(t[0].rule.as_deref(), Some("privacy"));
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Traces and RPCs

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn traces_carry_rule_and_reason_and_why_explains_them() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;
    let mut c = p.conn().await;
    let r = c.call(json!({"method": "why", "params": {}})).await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");

    let (status, _) = p
        .ask("main", &request_body("claude-opus-4-1", "x", false))
        .await;
    assert_eq!(status, 200);
    let t = p.traces(1).await[0].clone();
    assert_eq!(t.rule.as_deref(), Some("default"));
    assert!(
        t.reason.contains("no route matched class main"),
        "{}",
        t.reason
    );

    let r = c
        .call(json!({"method": "why", "params": {"trace_id": null}}))
        .await;
    assert_eq!(r["result"]["trace"]["id"], t.id, "{r}");
    let lines = r["result"]["explanation"].as_array().unwrap();
    assert!(
        lines
            .iter()
            .any(|l| l.as_str().unwrap().contains("claude:opus")),
        "{r}"
    );
    let r = c
        .call(json!({"method": "why", "params": {"trace_id": t.id}}))
        .await;
    assert_eq!(r["result"]["trace"]["id"], t.id, "{r}");
    let r = c
        .call(json!({"method": "why", "params": {"trace_id": "nope"}}))
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_runs_the_suite_stores_a_scorecard_and_broadcasts_it() {
    let ollama = ollama_mock().await;
    // One answer for every case: passes the text cases, fails the tool cases.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(message("qwen3:8b", "Paris: BLUEHERON, 6543, Marisol")),
        )
        .mount(&ollama)
        .await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;
    let mut events = p.conn().await;
    let r = events.call(json!({"method": "subscribe"})).await;
    assert!(r.get("error").is_none(), "{r}");

    let mut c = p.conn().await;
    let r = c
        .call(json!({"method": "probe", "params": {"target": "local:qwen"}}))
        .await;
    let card = &r["result"];
    assert_eq!(card["target"], "local:qwen", "{r}");
    assert_eq!(card["results"].as_array().unwrap().len(), 6, "{r}");
    let passed = card["passed_classes"].as_array().unwrap();
    assert!(passed.contains(&json!("auxiliary")), "{r}");
    assert!(passed.contains(&json!("compaction")), "{r}");
    assert!(!passed.contains(&json!("subagent")), "{r}");

    let e = events.event_of_kind("probe_finished").await;
    assert_eq!(e["target"], "local:qwen");

    let r = c.call(json!({"method": "scorecards"})).await;
    assert_eq!(r["result"].as_array().unwrap().len(), 1, "{r}");
    let stored = scorecards(&p.paths).all().unwrap();
    assert_eq!(stored.len(), 1);

    let r = c
        .call(json!({"method": "probe", "params": {"target": "local:missing"}}))
        .await;
    assert_eq!(r["error"]["code"], "unknown_backend", "{r}");
    p.stop().await;
}

fn claude_trace(i: usize) -> TraceRecord {
    TraceRecord {
        id: format!("t{i:03}"),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tune_proposes_and_approval_writes_the_file_and_reloads() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local").await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
        passing_shadow(paths, "local:qwen", RequestClass::Auxiliary);
        let store = TraceStore::open(&paths.traces_db()).unwrap();
        for i in 0..25 {
            store.insert(&claude_trace(i)).unwrap();
        }
    })
    .await;
    let mut events = p.conn().await;
    events.call(json!({"method": "subscribe"})).await;
    let mut c = p.conn().await;

    let r = c.call(json!({"method": "tune"})).await;
    let made = r["result"].as_array().unwrap_or_else(|| panic!("{r}"));
    assert_eq!(made.len(), 1, "{r}");
    let proposal = &made[0];
    assert_eq!(proposal["state"], "open");
    assert_eq!(proposal["target_file"], "user");
    let id = proposal["id"].as_str().unwrap().to_owned();
    let e = events.event_of_kind("proposal_created").await;
    assert_eq!(e["id"], id.as_str());

    // A second run finds the same change and creates nothing.
    let r = c.call(json!({"method": "tune"})).await;
    assert_eq!(r["result"], json!([]), "{r}");
    let r = c.call(json!({"method": "proposals"})).await;
    assert_eq!(r["result"].as_array().unwrap().len(), 1, "{r}");

    // Nothing changed live before approval.
    let before = std::fs::read_to_string(p.paths.user_config()).unwrap();
    assert!(!before.contains("routes"));

    let r = c
        .call(json!({"method": "decide_proposal", "params": {"id": id, "approve": true}}))
        .await;
    assert_eq!(r["result"]["state"], "approved", "{r}");
    let after = std::fs::read_to_string(p.paths.user_config()).unwrap();
    assert!(after.contains("local:qwen"), "{after}");

    // The reloaded config routes auxiliary locally now.
    let (status, _) = p
        .ask("auxiliary", &request_body("claude-haiku-4-5", "x", true))
        .await;
    assert_eq!(status, 200);
    let t = p.traces(26).await;
    assert_eq!(t[0].target, "local:qwen", "{}", t[0].reason);
    assert_eq!(t[0].rule.as_deref(), Some("routes[0]"));

    let r = c
        .call(json!({"method": "decide_proposal", "params": {"id": id, "approve": false}}))
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_proposal_whose_file_changed_is_stale_and_not_applied() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
        passing_shadow(paths, "local:qwen", RequestClass::Auxiliary);
        let store = TraceStore::open(&paths.traces_db()).unwrap();
        for i in 0..25 {
            store.insert(&claude_trace(i)).unwrap();
        }
    })
    .await;
    let mut c = p.conn().await;
    let r = c.call(json!({"method": "tune"})).await;
    let id = r["result"][0]["id"].as_str().unwrap().to_owned();

    let mut text = std::fs::read_to_string(p.paths.user_config()).unwrap();
    text.push_str("\n# edited by hand\n");
    std::fs::write(p.paths.user_config(), &text).unwrap();

    let r = c
        .call(json!({"method": "decide_proposal", "params": {"id": id, "approve": true}}))
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    assert!(
        r["error"]["message"].as_str().unwrap().contains("stale"),
        "{r}"
    );
    assert_eq!(
        std::fs::read_to_string(p.paths.user_config()).unwrap(),
        text
    );
    let r = c.call(json!({"method": "proposals"})).await;
    assert_eq!(r["result"][0]["state"], "stale", "{r}");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_proxy_refuses_a_non_loopback_address() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = String::new();
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::write(
        paths.user_config(),
        setup
            .toml()
            .replace("127.0.0.1:0", "0.0.0.0:0")
            .replace("auth = \"api-key\"", ""),
    )
    .unwrap();
    let handle = tokio::spawn(run(DaemonOptions {
        paths: paths.clone(),
        start_dir: home.path().to_path_buf(),
        listener: None,
        gpu: None,
        backends: None,
        idle_exit: None,
    }));
    let deadline = Instant::now() + WAIT;
    while ipc::connect(&paths.control_socket()).await.is_err() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut c = Conn::open(&paths.control_socket()).await;
    c.hello().await;
    let s = c.call(json!({"method": "status"})).await;
    assert_eq!(s["result"]["proxy"], Value::Null, "{s}");
    let r = c
        .call(json!({"method": "set_live", "params": {"key": "auth", "value": "api-key"}}))
        .await;
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("loopback"),
        "{r}"
    );
    let r = c
        .call(
            json!({"method": "set_live", "params": {"key": "proxy.tokens.nothex", "value": true}}),
        )
        .await;
    assert_eq!(r["error"]["code"], "bad_request", "{r}");
    let _ = c.call(json!({"method": "shutdown"})).await;
    tokio::time::timeout(WAIT, handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

// ---------------------------------------------------------------------------------------
// Per-repo config for run tokens

impl Proxy {
    /// Registers a fresh token with `value` (`true`, or the run's repo directory) and
    /// returns it.
    async fn register(&self, value: Value) -> String {
        let token = format!("tok-{}", uuid::Uuid::new_v4().simple());
        let hash = hex(&Sha256::digest(token.as_bytes()));
        let mut c = self.conn().await;
        let r = c
            .call(json!({"method": "set_live", "params": {"key": format!("proxy.tokens.{hash}"), "value": value}}))
            .await;
        assert!(r.get("error").is_none(), "{r}");
        token
    }

    async fn ask_as(&self, token: &str, class: &str, body: &Value) -> (u16, String) {
        let r = self
            .http
            .post(format!("{}/v1/messages", self.base))
            .header("authorization", format!("Bearer {token}"))
            .header("x-claude-code-request-class", class)
            .json(body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.text().await.unwrap())
    }

    /// A directory under the test home holding `.turbid.toml` with `text`.
    fn repo(&self, name: &str, text: &str) -> String {
        let dir = self.home.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".turbid.toml"), text).unwrap();
        dir.display().to_string()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_token_gets_the_privacy_and_routes_of_its_repo() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local").await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
        FingerprintStore::open(&paths.data_dir.join("fingerprints.db"))
            .unwrap()
            .record("secrets/plan.md", SECRET)
            .unwrap();
    })
    .await;
    let repo = p.repo(
        "private-repo",
        "[features]\nprivacy_routing = true\n\n[privacy]\nlocal_only = [\"secrets/**\"]\n\n\
         [[routes]]\nmatch.class = [\"auxiliary\"]\nto = [\"local:qwen\"]\n",
    );
    let token = p.register(json!(repo)).await;

    // The repo's privacy routing applies although the daemon's own config has it off.
    let (status, body) = p
        .ask_as(
            &token,
            "main",
            &request_body("claude-sonnet-4-5", &format!("look: {SECRET}"), true),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("local-only content"), "{body}");
    assert!(messages_received(&anthropic).await.is_empty());

    // The repo's routes apply too.
    let (status, _) = p
        .ask_as(
            &token,
            "auxiliary",
            &request_body("claude-haiku-4-5", "title", true),
        )
        .await;
    assert_eq!(status, 200);
    let t = p.traces(2).await;
    assert_eq!(t[0].target, "local:qwen", "{}", t[0].reason);
    assert_eq!(t[0].rule.as_deref(), Some("routes[0]"));
    assert!(messages_received(&anthropic).await.is_empty());

    // The test token (registered with `true`) keeps the daemon's config.
    let (status, _) = p
        .ask(
            "main",
            &request_body("claude-sonnet-4-5", &format!("look: {SECRET}"), true),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(messages_received(&anthropic).await.len(), 1);
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn privacy_is_checked_when_any_layer_turns_it_on() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local").await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.features = "privacy_routing = true".into();
    let p = start(&setup, |paths| {
        FingerprintStore::open(&paths.data_dir.join("fingerprints.db"))
            .unwrap()
            .record("secrets/plan.md", SECRET)
            .unwrap();
    })
    .await;
    // The repo turns privacy routing off; the user file's `true` still counts.
    let repo = p.repo("lax-repo", "[features]\nprivacy_routing = false\n");
    let token = p.register(json!(repo)).await;
    let (status, body) = p
        .ask_as(
            &token,
            "main",
            &request_body("claude-sonnet-4-5", &format!("look: {SECRET}"), true),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(messages_received(&anthropic).await.is_empty());
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_local_only_secret_never_reaches_anthropic() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.features = "privacy_routing = true".into();
    let p = start(&setup, |paths| {
        FingerprintStore::open(&paths.data_dir.join("fingerprints.db"))
            .unwrap()
            .record(
                "secrets/prod.env",
                "DB_PASSWORD=hunter2-prod-Xk29 owner=payments team\n",
            )
            .unwrap();
    })
    .await;
    let (status, body) = p
        .ask(
            "main",
            &request_body(
                "claude-sonnet-4-5",
                "why does DB_PASSWORD=hunter2-prod-Xk29 fail?",
                true,
            ),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(messages_received(&anthropic).await.is_empty());
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_inside_an_earlier_tool_call_or_thinking_never_reaches_anthropic() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.features = "privacy_routing = true".into();
    let p = start(&setup, |paths| {
        FingerprintStore::open(&paths.data_dir.join("fingerprints.db"))
            .unwrap()
            .record("secrets/plan.md", SECRET)
            .unwrap();
    })
    .await;
    for block in [
        json!({"type": "tool_use", "id": "tu_1", "name": "Write",
               "input": {"file_path": "notes.md", "content": SECRET}}),
        json!({"type": "thinking", "thinking": format!("recall: {SECRET}"), "signature": "s"}),
    ] {
        let body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 64,
            "stream": true,
            "messages": [
                {"role": "user", "content": "write the notes"},
                {"role": "assistant", "content": [block]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": "ok"}
                ]}
            ]
        });
        let (status, out) = p.ask("main", &body).await;
        assert_eq!(status, 400, "{out}");
    }
    assert!(messages_received(&anthropic).await.is_empty());
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Anthropic errors inside a 200 stream

const SSE_ERROR: &str = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";

async fn anthropic_streaming(body: String) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_200_stream_that_starts_with_an_error_falls_back() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local answer").await;
    let anthropic = anthropic_streaming(format!(
        "event: ping\ndata: {{\"type\":\"ping\"}}\n\n{SSE_ERROR}"
    ))
    .await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["auxiliary"], &["claude:haiku", "local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;
    let (status, body) = p
        .ask("auxiliary", &request_body("claude-haiku-4-5", "x", true))
        .await;
    assert_eq!(status, 200, "{body}");
    let f = frames(&body);
    assert!(f.iter().all(|(e, _)| e != "error"), "{body}");
    assert_eq!(f.last().unwrap().0, "message_stop", "{body}");
    assert_eq!(messages_received(&ollama).await.len(), 1);
    let t = &p.traces(1).await[0];
    assert_eq!(t.verdict, Verdict::Escalated, "{t:?}");
    assert_eq!(t.target, "claude:haiku");
    assert_eq!(t.escalated_to.as_deref(), Some("local:qwen"));
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_event_from_the_last_candidate_passes_through_as_failed() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_streaming(SSE_ERROR.to_owned()).await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;
    let (status, body) = p
        .ask("main", &request_body("claude-sonnet-4-5", "x", true))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(frames(&body)[0].0, "error", "{body}");
    let t = &p.traces(1).await[0];
    assert_eq!(t.verdict, Verdict::Failed, "{t:?}");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_event_mid_stream_is_traced_failed() {
    let ollama = ollama_mock().await;
    let all = sse_of("claude-sonnet-4-5", "partial");
    let cut = all.find("event: content_block_stop").unwrap();
    let anthropic = anthropic_streaming(format!("{}{SSE_ERROR}", &all[..cut])).await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;
    let (status, body) = p
        .ask("main", &request_body("claude-sonnet-4-5", "x", true))
        .await;
    assert_eq!(status, 200, "{body}");
    let f = frames(&body);
    assert_eq!(f[0].0, "message_start", "{body}");
    assert_eq!(f.last().unwrap().0, "error", "{body}");
    let t = &p.traces(1).await[0];
    assert_eq!(t.verdict, Verdict::Failed, "{t:?}");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approving_a_proposal_keeps_routes_and_comments_added_by_hand() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
        passing_shadow(paths, "local:qwen", RequestClass::Auxiliary);
        let store = TraceStore::open(&paths.traces_db()).unwrap();
        for i in 0..25 {
            store.insert(&claude_trace(i)).unwrap();
        }
    })
    .await;
    // Edited by hand after the daemon loaded the file.
    let mut text = std::fs::read_to_string(p.paths.user_config()).unwrap();
    text.insert_str(0, "# tuned by hand, keep this\n");
    text.push_str(&route(&["main"], &["claude:opus"]));
    std::fs::write(p.paths.user_config(), &text).unwrap();

    let mut c = p.conn().await;
    let r = c.call(json!({"method": "tune"})).await;
    let id = r["result"][0]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{r}"))
        .to_owned();
    let r = c
        .call(json!({"method": "decide_proposal", "params": {"id": id, "approve": true}}))
        .await;
    assert_eq!(r["result"]["state"], "approved", "{r}");
    let after = std::fs::read_to_string(p.paths.user_config()).unwrap();
    assert!(after.starts_with("# tuned by hand, keep this\n"), "{after}");
    let cfg = turbid_core::config::load(&turbid_core::config::Sources {
        user_file: Some(p.paths.user_config()),
        ..Default::default()
    })
    .unwrap()
    .config;
    assert!(
        cfg.routes
            .iter()
            .any(|r| r.matcher.class == [RequestClass::Main]
                && r.to == ["claude:opus".parse().unwrap()]),
        "{after}"
    );
    assert!(
        cfg.routes
            .iter()
            .any(|r| r.matcher.class == [RequestClass::Auxiliary]),
        "{after}"
    );
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cleared_pin_leaves_no_stickiness_behind() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local").await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["auxiliary"], &["claude:haiku", "local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;
    let send = |p: &Proxy| {
        p.post("/v1/messages", "auxiliary")
            .header("x-claude-code-session-id", "sess-pin")
            .json(&request_body("claude-haiku-4-5", "x", true))
            .send()
    };
    let mut c = p.conn().await;
    for (session, n) in [(Value::Null, 2), (json!("sess-pin"), 4)] {
        let r = c
            .call(json!({"method": "pin", "params": {"session": session, "target": "local:qwen"}}))
            .await;
        assert!(r.get("error").is_none(), "{r}");
        let _ = send(&p).await.unwrap().text().await.unwrap();
        let t = p.traces(n - 1).await;
        assert_eq!(t[0].rule.as_deref(), Some("pin"));
        assert_eq!(t[0].target, "local:qwen");
        // `turbid route auto`.
        let r = c
            .call(json!({"method": "pin", "params": {"session": session, "target": null, "force": true}}))
            .await;
        assert!(r.get("error").is_none(), "{r}");
        let _ = send(&p).await.unwrap().text().await.unwrap();
        let t = p.traces(n).await;
        assert_eq!(t[0].target, "claude:haiku", "{}", t[0].reason);
        assert_eq!(t[0].rule.as_deref(), Some("routes[0]"), "{}", t[0].reason);
    }
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Model ids for cross-family Claude targets

async fn anthropic_with_models(models: Option<Value>) -> MockServer {
    let server = anthropic_mock().await;
    let reply = match models {
        Some(m) => ResponseTemplate::new(200).set_body_json(json!({ "data": m })),
        None => ResponseTemplate::new(500),
    };
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(reply)
        .mount(&server)
        .await;
    server
}

async fn models_listed(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.method.as_str() == "GET" && r.url.path() == "/v1/models")
        .count()
}

async fn sent_model(server: &MockServer, n: usize) -> String {
    let sent: Value = serde_json::from_slice(&messages_received(server).await[n].body).unwrap();
    sent["model"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cross_family_target_gets_the_newest_listed_model_cached() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_with_models(Some(json!([
        {"id": "claude-sonnet-4-6"},
        {"id": "claude-opus-4-7-20261001"},
        {"id": "claude-opus-4-5-20251101"},
        {"id": "claude-haiku-4-5-20251001"}
    ])))
    .await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["main"], &["claude:opus"]);
    let p = start(&setup, |_| {}).await;
    for _ in 0..2 {
        let (status, body) = p
            .ask("main", &request_body("claude-sonnet-4-5", "x", true))
            .await;
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(sent_model(&anthropic, 0).await, "claude-opus-4-7-20261001");
    assert_eq!(sent_model(&anthropic, 1).await, "claude-opus-4-7-20261001");
    assert_eq!(models_listed(&anthropic).await, 1, "the list is cached");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_models_win_and_an_unreadable_list_falls_back_to_the_alias() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_with_models(None).await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = format!(
        "[proxy.models]\nopus = \"my-opus-id\"\n\n{}{}",
        route(&["main"], &["claude:opus"]),
        route(&["auxiliary"], &["claude:sonnet"])
    );
    let p = start(&setup, |_| {}).await;
    let (status, body) = p
        .ask("main", &request_body("claude-sonnet-4-5", "x", true))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(sent_model(&anthropic, 0).await, "my-opus-id");
    let (status, body) = p
        .ask("auxiliary", &request_body("claude-haiku-4-5", "x", true))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(sent_model(&anthropic, 1).await, "claude-sonnet-4-5");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn count_tokens_for_a_local_target_never_reaches_anthropic() {
    // Ollama cannot count tokens; a request pinned to it is estimated, not sent to Claude.
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 77})))
        .mount(&anthropic)
        .await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = route(&["main"], &["local:qwen"]);
    let p = start(&setup, |paths| {
        scorecards(paths)
            .save(&card("local:qwen", &all_classes()))
            .unwrap();
    })
    .await;
    let r = p
        .post("/v1/messages/count_tokens", "main")
        .json(&request_body("claude-sonnet-4-5", "count me", false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let v: Value = r.json().await.unwrap();
    assert_ne!(v, json!({"input_tokens": 77}));
    assert!(v["input_tokens"].as_u64().is_some(), "{v}");
    let got = anthropic.received_requests().await.unwrap();
    assert!(
        got.iter()
            .all(|r| r.url.path() != "/v1/messages/count_tokens"),
        "count_tokens went to Anthropic"
    );
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Local-only runs (`turbid run --local`)

impl Proxy {
    async fn count_as(&self, token: &str, body: &Value) -> Value {
        self.http
            .post(format!("{}/v1/messages/count_tokens", self.base))
            .header("authorization", format!("Bearer {token}"))
            .header("x-claude-code-request-class", "main")
            .json(body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

/// Every request Anthropic's mock received, on any path.
async fn anything_received(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.url.path() != "/")
        .count()
}

const DISABLED_BACKEND: &str =
    "[backends.off]\nkind = \"ollama\"\nurl = \"http://127.0.0.1:9\"\nenabled = false\n\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_only_run_never_reaches_anthropic_whatever_pins_and_rules_say() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "local answer").await;
    let anthropic = anthropic_mock().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 77})))
        .mount(&anthropic)
        .await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = format!(
        "{DISABLED_BACKEND}{}",
        route(&["main", "auxiliary"], &["claude:sonnet"])
    );
    let p = start(&setup, |_| {}).await;
    // A global pin to Claude, set from some other window.
    let mut c = p.conn().await;
    let r = c
        .call(json!({"method": "pin", "params": {"session": null, "target": "claude:opus"}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");

    let local = p.register(json!({"local_only": "local:qwen"})).await;
    for class in ["main", "auxiliary"] {
        let (status, body) = p
            .ask_as(&local, class, &request_body("claude-sonnet-4-5", "x", true))
            .await;
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(messages_received(&ollama).await.len(), 2);
    let t = &p.traces(2).await[0];
    assert_eq!(t.rule.as_deref(), Some("local-only"), "{t:?}");
    assert_eq!(t.target, "local:qwen");
    let v = p
        .count_as(
            &local,
            &request_body("claude-sonnet-4-5", "count me", false),
        )
        .await;
    assert!(v["input_tokens"].as_u64().is_some(), "{v}");
    assert_ne!(v, json!({"input_tokens": 77}));

    // Its backend down: an error, and still nothing for Anthropic.
    let down = p.register(json!({"local_only": "local:off"})).await;
    let (status, body) = p
        .ask_as(&down, "main", &request_body("claude-sonnet-4-5", "x", true))
        .await;
    assert_eq!(status, 529, "{body}");
    assert!(body.contains("local-only"), "{body}");
    let _ = p
        .count_as(&down, &request_body("claude-sonnet-4-5", "count me", false))
        .await;
    // A backend that does not exist is a configuration error, not worth retrying.
    let nope = p.register(json!({"local_only": "local:nope"})).await;
    let (status, body) = p
        .ask_as(&nope, "main", &request_body("claude-sonnet-4-5", "x", true))
        .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(anything_received(&anthropic).await, 0);
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_only_run_on_a_cloud_model_keeps_local_only_content_here() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "cloud answer").await;
    let anthropic = anthropic_mock().await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.features = "privacy_routing = true".into();
    setup.extra = format!(
        "[backends.cloudy]\nkind = \"ollama\"\nurl = \"{}\"\nmodel = \"gpt-oss:cloud\"\n\n",
        ollama.uri()
    );
    let p = start(&setup, |paths| {
        FingerprintStore::open(&paths.data_dir.join("fingerprints.db"))
            .unwrap()
            .record("secrets/plan.md", SECRET)
            .unwrap();
    })
    .await;
    let run = p.register(json!({"local_only": "local:cloudy"})).await;
    // The user chose this backend: ordinary requests go there.
    let (status, body) = p
        .ask_as(
            &run,
            "main",
            &request_body("claude-sonnet-4-5", "hello", true),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    // Local-only content does not leave the machine, even in a local-only run.
    let (status, body) = p
        .ask_as(
            &run,
            "main",
            &request_body("claude-sonnet-4-5", &format!("look: {SECRET}"), true),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("local-only content"), "{body}");
    assert_eq!(messages_received(&ollama).await.len(), 1);
    assert_eq!(anything_received(&anthropic).await, 0);
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn count_tokens_for_a_pin_that_cannot_route_stays_local() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 77})))
        .mount(&anthropic)
        .await;
    let mut setup = Setup::new(&ollama.uri(), &anthropic.uri());
    setup.extra = DISABLED_BACKEND.to_owned();
    let p = start(&setup, |_| {}).await;
    let mut c = p.conn().await;
    let r = c
        .call(json!({"method": "pin", "params": {"session": null, "target": "local:off"}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let r = p
        .post("/v1/messages/count_tokens", "main")
        .json(&request_body("claude-sonnet-4-5", "count me", false))
        .send()
        .await
        .unwrap();
    let v: Value = r.json().await.unwrap();
    assert_ne!(v, json!({"input_tokens": 77}));
    assert_eq!(anything_received(&anthropic).await, 0);
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pins_are_saved_for_a_daemon_restart() {
    let ollama = ollama_mock().await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;
    let mut c = p.conn().await;
    let r = c
        .call(json!({"method": "pin", "params": {"session": "s1", "target": "local:qwen"}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let file = p.paths.data_dir.join("pins.json");
    {
        let mode = turbid_core::fsutil::mode_of(&std::fs::metadata(&file).unwrap());
        assert!(
            mode.is_none_or(|m| m == 0o600),
            "pins.json names sessions: it must be private"
        );
    }
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(
        saved.contains("local:qwen") && saved.contains("s1"),
        "{saved}"
    );
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_too_big_for_the_local_window_fails_before_the_backend() {
    let ollama = ollama_mock().await;
    local_streams(&ollama, "never").await;
    let anthropic = anthropic_mock().await;
    let p = start(&Setup::new(&ollama.uri(), &anthropic.uri()), |_| {}).await;
    let local = p.register(json!({"local_only": "local:qwen"})).await;
    // The test backend has context = 8192; this is about 10 000 tokens.
    let big = "word ".repeat(8_000);
    let (status, body) = p
        .ask_as(
            &local,
            "main",
            &request_body("claude-sonnet-4-5", &big, true),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("prompt is too long"), "{body}");
    assert!(messages_received(&ollama).await.is_empty());
    assert!(messages_received(&anthropic).await.is_empty());
    p.stop().await;
}
