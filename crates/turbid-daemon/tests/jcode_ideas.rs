//! Integration tests for the jcode-derived checks wired into the proxy (served context and
//! truncation, command risk, schema dialects, prefix-cache monitor): a real daemon `run()`
//! on a temp `TURBID_HOME`, wiremock playing Ollama and Anthropic, and a reqwest client
//! playing Claude Code. Setup follows `tests/proxy.rs`.

// Test helpers outside `#[test]` fns fail loudly on setup errors, as the tests themselves do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::task::JoinHandle;
use turbid_core::incident::{IncidentKind, IncidentLog};
use turbid_core::paths::Paths;
use turbid_core::probe::{Scorecard, ScorecardStore};
use turbid_core::types::RequestClass;
use turbid_daemon::{DaemonOptions, run};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(15);

/// A command with a marker no other text in these tests holds, so its absence from traces
/// and incidents is meaningful.
const DANGER: &str = "rm -rf ~/MARKER_7f3e_HOME";

/// A prompt marker that must never reach a trace or an incident.
const PROMPT_MARKER: &str = "PROMPT_MARKER_c41d";

// ---------------------------------------------------------------------------------------
// Bodies

fn message(content: Value, stop: &str, input_tokens: u32) -> Value {
    json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "qwen3:8b",
        "content": content,
        "stop_reason": stop,
        "stop_sequence": null,
        "usage": {"input_tokens": input_tokens, "output_tokens": 7}
    })
}

fn text_message(input_tokens: u32) -> Value {
    message(
        json!([{"type": "text", "text": "fine"}]),
        "end_turn",
        input_tokens,
    )
}

fn bash_message(command: &str) -> Value {
    message(
        json!([{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": command}}]),
        "tool_use",
        120,
    )
}

fn sse(msg: &Value) -> String {
    turbid_backends::sse::from_message(msg)
        .iter()
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
        .collect()
}

/// An SSE body from `(event, data)` frames written by hand.
fn sse_frames(frames: &[Value]) -> String {
    frames
        .iter()
        .map(|d| format!("event: {}\ndata: {d}\n\n", d["type"].as_str().unwrap()))
        .collect()
}

/// A `tool_use` block for `Bash` at `index` whose input arrives as `partial_json`.
fn streamed_bash(index: u32, partial_json: &str) -> Vec<Value> {
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": format!("toolu_{index}"), "name": "Bash", "input": {}}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": partial_json}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn bash_tool() -> Value {
    json!({
        "name": "Bash",
        "description": "Run a shell command",
        "input_schema": {
            "type": "object",
            "properties": {
                "command": {"type": "string", "maxLength": 4000},
                "env": {"type": "object", "patternProperties": {"^[A-Z_]+$": {"type": "string"}}}
            },
            "required": ["command"]
        }
    })
}

fn body(system: &str, text: &str, stream: bool) -> Value {
    json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 256,
        "stream": stream,
        "system": [{"type": "text", "text": format!("{system}\nPrimary working directory: /home/u/proj")}],
        "tools": [bash_tool()],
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

/// Ollama with `/api/ps` reporting `served` for `qwen3:8b`.
async fn ollama(served: u32) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.12.0"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
            {"name": "qwen3:8b", "model": "qwen3:8b", "context_length": served}
        ]})))
        .mount(&server)
        .await;
    server
}

async fn answers_json(server: &MockServer, msg: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(msg))
        .mount(server)
        .await;
}

async fn answers_sse(server: &MockServer, msg: &Value) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse(msg)),
        )
        .mount(server)
        .await;
}

async fn anthropic_mock() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(text_message(10)))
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

/// How many times `server` was asked for `/api/ps`.
async fn ps_reads(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/api/ps")
        .count()
}

async fn anything_received(server: &MockServer) -> usize {
    server.received_requests().await.unwrap_or_default().len()
}

// ---------------------------------------------------------------------------------------
// The daemon

fn toml(local: &str, upstream: &str, features: &str, extra: &str) -> String {
    format!(
        "auth = \"api-key\"\n\n\
         [features]\ngpu_scheduler = false\nvault = false\n{features}\n\n\
         [proxy]\nlisten = \"127.0.0.1:0\"\nupstream = \"{upstream}\"\napi_key_env = \"PATH\"\n\n\
         [prefix_cache]\nmin_missed_tokens = 1\n\n\
         [backends.qwen]\nkind = \"ollama\"\nurl = \"{local}\"\nmodel = \"qwen3:8b\"\ncontext = 16384\nslots = 1\n\n\
         {extra}\n"
    )
}

/// Every feature this file covers turned off.
const ALL_OFF: &str =
    "served_context = false\ncommand_risk = false\nschema_dialects = false\nprefix_monitor = false";

struct Proxy {
    home: tempfile::TempDir,
    paths: Paths,
    handle: JoinHandle<anyhow::Result<()>>,
    base: String,
    http: reqwest::Client,
    /// A connection subscribed to the daemon's events.
    events: Conn,
    /// A local-only run token (`local:qwen`).
    token: String,
    /// A plain token: requests go where `[[routes]]` sends their class.
    routed_token: String,
}

async fn start(config: String) -> Proxy {
    start_with(config, |_| {}).await
}

/// [`start`], with `prep` run on the data directory before the daemon starts.
async fn start_with(config: String, prep: impl FnOnce(&Paths)) -> Proxy {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::write(paths.user_config(), config).unwrap();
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
    while UnixStream::connect(paths.control_socket()).await.is_err() {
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
    let hash: String = Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let r = c
        .call(json!({"method": "set_live", "params": {"key": format!("proxy.tokens.{hash}"), "value": {"local_only": "local:qwen"}}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let routed_token = format!("tok-{}", uuid::Uuid::new_v4().simple());
    let hash: String = Sha256::digest(routed_token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let r = c
        .call(json!({"method": "set_live", "params": {"key": format!("proxy.tokens.{hash}"), "value": true}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    let mut events = Conn::open(&paths.control_socket()).await;
    events.hello().await;
    let r = events.call(json!({"method": "subscribe"})).await;
    assert!(r.get("error").is_none(), "{r}");
    Proxy {
        home,
        paths,
        handle,
        base: format!("http://{addr}"),
        http: reqwest::Client::new(),
        events,
        token,
        routed_token,
    }
}

impl Proxy {
    /// Sends `body` as the local-only run and reads the whole answer: `(status, text)`.
    async fn ask(&self, body: &Value) -> (u16, String) {
        let r = self
            .http
            .post(format!("{}/v1/messages", self.base))
            .header("authorization", format!("Bearer {}", self.token))
            .header("x-claude-code-request-class", "main")
            .json(body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.text().await.unwrap())
    }

    /// Sends `body` as an `auxiliary` request routed by `[[routes]]`: `(status, text)`.
    async fn ask_routed(&self, body: &Value) -> (u16, String) {
        let r = self
            .http
            .post(format!("{}/v1/messages", self.base))
            .header("authorization", format!("Bearer {}", self.routed_token))
            .header("x-claude-code-request-class", "auxiliary")
            .json(body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        (status, r.text().await.unwrap())
    }

    /// The next trace the daemon broadcast, as JSON.
    async fn trace(&mut self) -> Value {
        self.events.event_of_kind("trace").await
    }

    /// Sends small requests until a trace knows the served context; returns that trace.
    /// The proxy reads `/api/ps` in the background, so after a request that did not know
    /// it this waits until `local` has been asked at least once before sending the next
    /// one, instead of guessing a delay. Fails with the traces seen when it never comes.
    async fn warm_up(&mut self, local: &MockServer, text: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        let mut seen = Vec::new();
        loop {
            let (status, answer) = self.ask(&body("You are Claude Code.", text, false)).await;
            assert_eq!(status, 200, "{answer}");
            let t = self.trace().await;
            if !t["signals"]["served_context"].is_null() {
                return t;
            }
            seen.push(t);
            while ps_reads(local).await == 0 {
                assert!(
                    Instant::now() < deadline,
                    "the proxy never read /api/ps: {seen:?}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // The read is recorded before its answer reaches the cache: a request sent in
            // between misses it, the next one does not.
            assert!(
                Instant::now() < deadline,
                "the served context was never learned: {seen:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn incidents(&self) -> Vec<turbid_core::incident::Incident> {
        IncidentLog::new(&self.paths.incidents_dir())
            .list()
            .unwrap()
    }

    async fn stop(self) {
        let mut c = Conn::open(&self.paths.control_socket()).await;
        c.hello().await;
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
        let s = UnixStream::connect(path).await.unwrap();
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
// Served context and truncation

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_over_the_served_context_is_too_long_up_front() {
    let local = ollama(4096).await;
    answers_json(&local, text_message(120)).await;
    let anthropic = anthropic_mock().await;
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;
    let warm = p.warm_up(&local, "hi").await;
    assert_eq!(warm["signals"]["served_context"], 4096, "{warm}");
    assert_eq!(warm["signals"]["served_below_config"], true, "{warm}");
    let before = messages_received(&local).await.len();

    // About 5 000 tokens: under the configured 16384, over the served 4096.
    let big = "x".repeat(20_000);
    let (status, text) = p.ask(&body("You are Claude Code.", &big, true)).await;
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("prompt is too long"), "{text}");
    assert!(text.contains("4096"), "{text}");
    assert_eq!(messages_received(&local).await.len(), before);
    let t = p.trace().await;
    assert_eq!(t["signals"]["served_context"], 4096, "{t}");
    assert_eq!(t["signals"]["served_below_config"], true, "{t}");
    assert_eq!(anything_received(&anthropic).await, 0);
    p.stop().await;
}

/// `context_limit` answers the limit `infer` enforces (the served window here, below the
/// configured 16384), so callers can size their prompts to it; `infer` refuses past it,
/// and an answer whose prompt was cut makes the daemon read the served window again.
/// A read while the model is not loaded (Ollama lists nothing) is not kept as the answer:
/// the next `context_limit` asks again and learns the window.
#[tokio::test]
async fn context_limit_does_not_keep_a_miss() {
    let local = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.12.0"})))
        .mount(&local)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&local)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
            {"name": "qwen3:8b", "model": "qwen3:8b", "context_length": 4096}
        ]})))
        .mount(&local)
        .await;
    let anthropic = anthropic_mock().await;
    let p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;
    let mut c = Conn::open(&p.paths.control_socket()).await;
    c.hello().await;
    let ask = json!({"method": "context_limit", "params": {"backend": "qwen"}});
    let first = c.call(ask.clone()).await;
    assert_eq!(first["result"], 16384, "{first}");
    let second = c.call(ask).await;
    assert_eq!(second["result"], 4096, "{second}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn infer_and_context_limit_follow_the_served_window() {
    let local = ollama(4096).await;
    answers_json(&local, text_message(4090)).await;
    let anthropic = anthropic_mock().await;
    let p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;
    let mut c = Conn::open(&p.paths.control_socket()).await;
    c.hello().await;
    let limit = |m: Value| m["result"].clone();
    let got = c
        .call(json!({"method": "context_limit", "params": {"backend": "qwen"}}))
        .await;
    assert_eq!(limit(got.clone()), 4096, "{got}");
    let unknown = c
        .call(json!({"method": "context_limit", "params": {"backend": "nope"}}))
        .await;
    assert!(limit(unknown.clone()).is_null(), "{unknown}");

    let infer = |text: String| {
        json!({"method": "infer", "params": {
            "backend": "qwen", "priority": "interactive", "class": "mcp",
            "body": {"max_tokens": 64, "messages": [{"role": "user", "content": text}]}
        }})
    };
    // About 5 000 tokens: under the configured 16384, over the served 4096.
    let before = messages_received(&local).await.len();
    let refused = c.call(infer("x".repeat(20_000))).await;
    assert_eq!(refused["error"]["code"], "bad_request", "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("4096"),
        "{refused}"
    );
    assert_eq!(messages_received(&local).await.len(), before);

    // An answer at the served limit was cut: the window is read again.
    let reads = ps_reads(&local).await;
    let cut = c.call(infer("y".repeat(8_000))).await;
    assert_eq!(cut["result"]["truncated"], true, "{cut}");
    c.call(json!({"method": "context_limit", "params": {"backend": "qwen"}}))
        .await;
    assert!(
        ps_reads(&local).await > reads,
        "the served window was not read again"
    );
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_tokens_at_the_served_limit_mark_truncation_and_an_incident() {
    let local = ollama(4096).await;
    answers_json(&local, text_message(4090)).await;
    let anthropic = anthropic_mock().await;
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;
    // The first answers come before the served context is known: nothing to compare.
    let t = p.warm_up(&local, PROMPT_MARKER).await;
    assert_eq!(t["signals"]["truncation_suspected"], true, "{t}");
    assert!(!t.to_string().contains(PROMPT_MARKER), "{t}");
    let found: Vec<_> = p
        .incidents()
        .into_iter()
        .filter(|i| i.kind == IncidentKind::ContextTruncated)
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    let i = &found[0];
    // Only the request that first knew the served context was flagged.
    assert_eq!(i.count, 1, "{i:?}");
    assert_eq!(i.trace_id.as_deref(), t["id"].as_str(), "{i:?}");
    let all = serde_json::to_string(i).unwrap();
    assert!(!all.contains(PROMPT_MARKER), "{all}");
    assert!(!all.contains("Claude Code"), "{all}");
    let fx = i.fixture.as_ref().unwrap();
    assert_eq!(fx["input_tokens"], 4090, "{fx}");
    assert_eq!(fx["served"], 4096, "{fx}");
    assert_eq!(fx["configured"], 16384, "{fx}");
    assert!(fx["estimate"].as_u64().is_some(), "{fx}");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_served_from_the_cache_is_not_mistaken_for_a_truncated_one() {
    let local = ollama(16384).await;
    // Anthropic usage: `input_tokens` counts only the uncached part of the prompt.
    let mut msg = text_message(200);
    msg["usage"]["cache_read_input_tokens"] = json!(9800);
    answers_json(&local, msg).await;
    let anthropic = anthropic_mock().await;
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;

    // About 10 000 tokens: under the configured 16384 and the served 16384.
    let big = "x".repeat(40_000);
    for _ in 0..2 {
        let (status, text) = p.ask(&body("You are Claude Code.", &big, false)).await;
        assert_eq!(status, 200, "{text}");
        let t = p.trace().await;
        assert_eq!(t["signals"]["truncation_suspected"], false, "{t}");
    }
    assert!(
        !p.incidents()
            .iter()
            .any(|i| i.kind == IncidentKind::ContextTruncated),
        "{:?}",
        p.incidents()
    );
    p.stop().await;
}

/// A local attempt that failed says nothing about the Claude answer that replaced it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fallback_to_claude_does_not_carry_the_local_attempts_signals() {
    let local = ollama(16384).await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&local)
        .await;
    let anthropic = anthropic_mock().await;
    let routes =
        "[[routes]]\nmatch.class = [\"auxiliary\"]\nto = [\"local:qwen\", \"claude:haiku\"]\n";
    let mut p = start_with(toml(&local.uri(), &anthropic.uri(), "", routes), |paths| {
        ScorecardStore::new(paths.data_dir.join("scorecards.json"))
            .save(&Scorecard {
                target: "local:qwen".parse().unwrap(),
                model: Some("qwen3:8b".into()),
                ts_ms: chrono_now_ms(),
                results: Vec::new(),
                passed_classes: vec![RequestClass::Auxiliary],
            })
            .unwrap();
    })
    .await;

    let mut req = body("You are Claude Code.", "hi", false);
    req["model"] = json!("claude-haiku-4-5");
    let (status, text) = p.ask_routed(&req).await;
    assert_eq!(status, 200, "{text}");
    // The local attempt really happened, with a schema keyword dropped for it.
    assert_eq!(messages_received(&local).await.len(), 1);
    assert_eq!(messages_received(&anthropic).await.len(), 1);
    let t = p.trace().await;
    assert_eq!(t["escalated_to"], "claude:haiku", "{t}");
    assert_eq!(
        t["signals"],
        serde_json::to_value(turbid_core::protocol::Signals::default()).unwrap(),
        "{t}"
    );
    p.stop().await;
}

fn chrono_now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

// ---------------------------------------------------------------------------------------
// Command risk

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_streamed_destructive_bash_call_is_blocked_and_the_turn_ends() {
    let local = ollama(16384).await;
    answers_sse(&local, &bash_message(DANGER)).await;
    let anthropic = anthropic_mock().await;
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;

    let (status, text) = p.ask(&body("You are Claude Code.", "clean up", true)).await;
    assert_eq!(status, 200, "{text}");
    let f = frames(&text);
    assert!(
        !f.iter()
            .any(|(_, d)| d["content_block"]["type"] == "tool_use"),
        "{text}"
    );
    let notice: String = f
        .iter()
        .filter_map(|(_, d)| d["delta"]["text"].as_str())
        .collect();
    assert!(
        notice.starts_with("[turbid] Blocked a destructive shell command"),
        "{text}"
    );
    let stop = f
        .iter()
        .find(|(e, _)| e == "message_delta")
        .map(|(_, d)| d["delta"]["stop_reason"].clone());
    assert_eq!(stop, Some(json!("end_turn")), "{text}");

    let t = p.trace().await;
    let risk = t["signals"]["command_risk"].as_str().unwrap();
    assert!(risk.starts_with("blocked destructive: "), "{risk}");
    assert!(risk.contains("(h:"), "{risk}");
    assert!(!t.to_string().contains("MARKER_7f3e"), "{t}");
    p.stop().await;
}

/// The guard failing later in the same stream does not lose the record of the block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_call_stays_in_the_trace_when_a_later_call_is_malformed() {
    let local = ollama(16384).await;
    let mut frames = vec![json!({"type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": "qwen3:8b",
        "content": [], "stop_reason": null, "stop_sequence": null,
        "usage": {"input_tokens": 120, "output_tokens": 1}
    }})];
    frames.extend(streamed_bash(0, &json!({"command": DANGER}).to_string()));
    frames.extend(streamed_bash(1, "{\"command\": "));
    frames.push(json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null}, "usage": {"output_tokens": 9}}));
    frames.push(json!({"type": "message_stop"}));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_frames(&frames)),
        )
        .mount(&local)
        .await;
    let anthropic = anthropic_mock().await;
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;

    let _ = p.ask(&body("You are Claude Code.", "clean up", true)).await;
    let t = p.trace().await;
    assert!(
        t["guard"].as_str().unwrap_or_default().contains("Bash"),
        "the second call failed the guard: {t}"
    );
    let risk = t["signals"]["command_risk"].as_str().unwrap_or_default();
    assert!(risk.starts_with("blocked destructive: "), "{t}");
    assert!(!t.to_string().contains("MARKER_7f3e"), "{t}");
    assert_eq!(anything_received(&anthropic).await, 0);
    p.stop().await;
}

/// `action = "warn"`: the call goes through and the trace says it was rated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warned_destructive_call_is_forwarded_and_marked() {
    let local = ollama(16384).await;
    answers_sse(&local, &bash_message(DANGER)).await;
    let anthropic = anthropic_mock().await;
    let extra = "[command_risk]\naction = \"warn\"\n";
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", extra)).await;

    let (status, text) = p.ask(&body("You are Claude Code.", "clean up", true)).await;
    assert_eq!(status, 200, "{text}");
    let f = frames(&text);
    assert!(
        f.iter()
            .any(|(_, d)| d["content_block"]["type"] == "tool_use"),
        "{text}"
    );
    let t = p.trace().await;
    let risk = t["signals"]["command_risk"].as_str().unwrap_or_default();
    assert!(risk.starts_with("warned destructive: "), "{t}");
    assert!(risk.contains("(h:"), "{risk}");
    assert!(!t.to_string().contains("MARKER_7f3e"), "{t}");
    p.stop().await;
}

/// `action = "off"`: the call goes through and nothing is rated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_command_risk_off_a_destructive_call_is_forwarded_unrated() {
    let local = ollama(16384).await;
    answers_sse(&local, &bash_message(DANGER)).await;
    let anthropic = anthropic_mock().await;
    let extra = "[command_risk]\naction = \"off\"\n";
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", extra)).await;

    let (status, text) = p.ask(&body("You are Claude Code.", "clean up", true)).await;
    assert_eq!(status, 200, "{text}");
    let f = frames(&text);
    assert!(
        f.iter()
            .any(|(_, d)| d["content_block"]["type"] == "tool_use"),
        "{text}"
    );
    let t = p.trace().await;
    assert!(t["signals"]["command_risk"].is_null(), "{t}");
    p.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_only_run_with_a_destructive_call_never_contacts_anthropic() {
    let local = ollama(16384).await;
    answers_json(&local, bash_message(DANGER)).await;
    let anthropic = anthropic_mock().await;
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;

    let (status, text) = p
        .ask(&body("You are Claude Code.", "clean up", false))
        .await;
    assert_eq!(status, 200, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["stop_reason"], "end_turn", "{v}");
    assert_eq!(v["content"][0]["type"], "text", "{v}");
    let t = p.trace().await;
    assert_eq!(t["rule"], "local-only", "{t}");
    assert!(
        t["signals"]["command_risk"]
            .as_str()
            .unwrap()
            .starts_with("blocked destructive"),
        "{t}"
    );
    assert!(!t.to_string().contains("MARKER_7f3e"), "{t}");
    assert_eq!(anything_received(&anthropic).await, 0);
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Schema dialects

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_schema_keyword_is_retried_once_then_dropped_up_front() {
    let local = ollama(16384).await;
    // Ollama's dialect keeps `maxLength`; this server rejects it.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("maxLength"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "type": "error",
            "error": {"type": "invalid_request_error", "message": "Unsupported JSON schema keyword: 'maxLength'"}
        })))
        .with_priority(1)
        .mount(&local)
        .await;
    answers_json(&local, text_message(120)).await;
    let anthropic = anthropic_mock().await;
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;

    let (status, text) = p.ask(&body("You are Claude Code.", "hi", false)).await;
    assert_eq!(status, 200, "{text}");
    let got = messages_received(&local).await;
    assert_eq!(got.len(), 2, "one rejected request and one retry");
    let retried = String::from_utf8_lossy(&got[1].body).into_owned();
    assert!(!retried.contains("maxLength"), "{retried}");
    // `patternProperties` is outside Ollama's dialect: never sent at all.
    assert!(
        !String::from_utf8_lossy(&got[0].body).contains("patternProperties"),
        "dropped up front"
    );
    let t = p.trace().await;
    let dropped = t["signals"]["schema_dropped"].as_array().unwrap();
    assert!(dropped.contains(&json!("maxLength")), "{t}");
    assert!(dropped.contains(&json!("patternProperties")), "{t}");

    let file = p.paths.data_dir.join("schema-quirks.json");
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("maxLength")
    );

    // Learned: the next request drops it before sending.
    let (status, text) = p.ask(&body("You are Claude Code.", "again", false)).await;
    assert_eq!(status, 200, "{text}");
    let got = messages_received(&local).await;
    assert_eq!(got.len(), 3);
    assert!(!String::from_utf8_lossy(&got[2].body).contains("maxLength"));
    let t = p.trace().await;
    assert!(
        t["signals"]["schema_dropped"]
            .as_array()
            .unwrap()
            .contains(&json!("maxLength")),
        "{t}"
    );
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Prefix cache

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_system_prompt_is_a_system_changed_miss() {
    let local = ollama(16384).await;
    answers_json(&local, text_message(120)).await;
    let anthropic = anthropic_mock().await;
    let mut p = start(toml(&local.uri(), &anthropic.uri(), "", "")).await;

    let (status, _) = p.ask(&body("You are Claude Code.", "hi", false)).await;
    assert_eq!(status, 200);
    let t = p.trace().await;
    assert_eq!(t["signals"]["prefix"]["cause"], "first_request", "{t}");
    let (status, _) = p.ask(&body("You are Claude Code, v2.", "hi", false)).await;
    assert_eq!(status, 200);
    let t = p.trace().await;
    let prefix = &t["signals"]["prefix"];
    assert_eq!(prefix["cause"], "system_changed", "{t}");
    assert!(
        prefix["reused_tokens"].as_u64().unwrap() < prefix["total_tokens"].as_u64().unwrap(),
        "{t}"
    );
    p.stop().await;
}

// ---------------------------------------------------------------------------------------
// Feature flags

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_every_feature_off_there_are_no_signals_and_the_old_behaviour() {
    let local = ollama(4096).await;
    answers_sse(&local, &bash_message(DANGER)).await;
    let anthropic = anthropic_mock().await;
    let mut p = start(toml(&local.uri(), &anthropic.uri(), ALL_OFF, "")).await;

    for _ in 0..2 {
        // About 5 000 tokens: over the served 4096, which is not checked.
        let big = "x".repeat(20_000);
        let (status, text) = p.ask(&body("You are Claude Code.", &big, true)).await;
        assert_eq!(status, 200, "{text}");
        let f = frames(&text);
        assert!(
            f.iter()
                .any(|(_, d)| d["content_block"]["type"] == "tool_use"),
            "{text}"
        );
        let t = p.trace().await;
        assert_eq!(
            t["signals"],
            serde_json::to_value(turbid_core::protocol::Signals::default()).unwrap(),
            "{t}"
        );
    }
    let got = messages_received(&local).await;
    let sent = String::from_utf8_lossy(&got[0].body).into_owned();
    assert!(sent.contains("patternProperties"), "schema untouched");
    let asked_ps = local
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .any(|r| r.url.path() == "/api/ps");
    assert!(
        !asked_ps,
        "the served context is not read with the feature off"
    );
    assert!(
        !p.incidents()
            .iter()
            .any(|i| i.kind == IncidentKind::ContextTruncated)
    );
    p.stop().await;
}
