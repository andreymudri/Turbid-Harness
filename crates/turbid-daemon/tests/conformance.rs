//! Conformance suite (ADR-011): every `*.json` in `tests/fixtures/conformance/` is replayed
//! through the real API-key proxy (a daemon `run()` on a temp `TURBID_HOME`) against wiremock
//! playing the local backend and Anthropic, and its `expect` block is checked. The fixture
//! format is described in `tests/fixtures/conformance/README.md`. `incident-*.json` files that
//! `turbid improve` writes run here too; one that has not been completed into the fixture
//! format yet fails, naming the file.

// Test helpers outside `#[test]` fns fail loudly on setup errors, as the tests themselves do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::task::JoinHandle;
use turbid_core::ipc;
use turbid_core::ipc::{ReadHalf as OwnedReadHalf, WriteHalf as OwnedWriteHalf};
use turbid_core::paths::Paths;
use turbid_core::trace::TraceStore;
use turbid_daemon::{DaemonOptions, run};
use wiremock::matchers::{body_partial_json, method, path};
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

/// The text the Claude mock answers with when a local fixture falls back to Claude.
const FROM_CLAUDE: &str = "from claude";

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/conformance")
}

/// Every `*.json` in the fixture directory, sorted by name.
fn fixture_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(fixture_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    files
}

// ---------------------------------------------------------------------------------------
// Fixture format

/// What the mock backend answers.
enum Answer {
    /// `(event, data)` frames; a string `data` goes out verbatim, anything else as JSON.
    Sse(Vec<(String, Value)>),
    Json(Value),
}

struct Backend {
    /// `"local"` (the local Ollama backend, with Claude as its fallback) or `"claude"`.
    kind: String,
    status: u16,
    answer: Answer,
    delay_ms: u64,
}

struct Expect {
    status: u16,
    events: Option<Vec<String>>,
    error_type: Option<String>,
    verdict: Option<String>,
    incident_kind: Option<String>,
    target: Option<String>,
    json_keys: Vec<String>,
    /// The `messages` and `tools` the backend received equal the fixture request's.
    forwarded: bool,
    /// How many requests the fixture's backend got on the request path.
    backend_requests: Option<usize>,
}

struct Fixture {
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
    backend: Backend,
    expect: Expect,
}

fn opt_str(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Parses a fixture file. An error names what is missing; an `incident-*.json` that
/// `turbid improve` wrote and nobody completed yet fails here.
fn parse(file: &Path) -> Result<Fixture, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("not JSON: {e}"))?;
    let missing: Vec<&str> = ["request", "backend", "expect"]
        .into_iter()
        .filter(|k| v.get(*k).is_none())
        .collect();
    if !missing.is_empty() {
        let incident = file
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("incident-"));
        let hint = if incident {
            "an incident fixture from `turbid improve` that has not been completed into the \
             conformance format yet (see tests/fixtures/conformance/README.md)"
        } else {
            "not a conformance fixture (see tests/fixtures/conformance/README.md)"
        };
        return Err(format!("lacks {}: {hint}", missing.join(", ")));
    }
    let request = &v["request"];
    let body = request.get("body").cloned().ok_or("request lacks body")?;
    let headers = request
        .get("headers")
        .and_then(Value::as_object)
        .map(|h| {
            h.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                .collect()
        })
        .unwrap_or_default();
    let path = opt_str(request, "path").unwrap_or_else(|| "/v1/messages".to_owned());

    let b = &v["backend"];
    let kind = opt_str(b, "kind").ok_or("backend lacks kind")?;
    if kind != "local" && kind != "claude" {
        return Err(format!("backend.kind must be local or claude, not {kind}"));
    }
    let answer = if let Some(sse) = b.get("sse").and_then(Value::as_array) {
        let mut frames = Vec::new();
        for f in sse {
            let pair = f
                .as_array()
                .filter(|a| a.len() == 2)
                .ok_or_else(|| format!("backend.sse entries are [event, data] pairs, not {f}"))?;
            let event = pair[0]
                .as_str()
                .ok_or("an sse event name is not a string")?;
            frames.push((event.to_owned(), pair[1].clone()));
        }
        Answer::Sse(frames)
    } else if let Some(j) = b.get("json") {
        Answer::Json(j.clone())
    } else {
        return Err("backend needs sse or json".to_owned());
    };
    let backend = Backend {
        kind,
        status: b
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(200),
        answer,
        delay_ms: b.get("delay_ms").and_then(Value::as_u64).unwrap_or(0),
    };

    let e = &v["expect"];
    let status = e
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
        .ok_or("expect lacks status")?;
    let events = e.get("events").and_then(Value::as_array).map(|a| {
        a.iter()
            .map(|x| x.as_str().unwrap_or_default().to_owned())
            .collect()
    });
    let error_type = opt_str(e, "error_type");
    if events.is_none() && error_type.is_none() && e.get("json_keys").is_none() {
        return Err("expect needs events, error_type or json_keys".to_owned());
    }
    let expect = Expect {
        status,
        events,
        error_type,
        verdict: opt_str(e, "verdict"),
        incident_kind: opt_str(e, "incident_kind"),
        target: opt_str(e, "target"),
        json_keys: e
            .get("json_keys")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        forwarded: e.get("forwarded").and_then(Value::as_bool).unwrap_or(false),
        backend_requests: e
            .get("backend_requests")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()),
    };
    Ok(Fixture {
        path,
        headers,
        body,
        backend,
        expect,
    })
}

// ---------------------------------------------------------------------------------------
// Mocks

fn sse_body(frames: &[(String, Value)]) -> String {
    frames
        .iter()
        .map(|(event, data)| {
            let data = match data {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            format!("event: {event}\ndata: {data}\n\n")
        })
        .collect()
}

fn answer_template(b: &Backend) -> ResponseTemplate {
    let t = match &b.answer {
        Answer::Sse(frames) => {
            ResponseTemplate::new(b.status).set_body_raw(sse_body(frames), "text/event-stream")
        }
        Answer::Json(v) => ResponseTemplate::new(b.status).set_body_json(v),
    };
    t.set_delay(Duration::from_millis(b.delay_ms))
}

fn claude_message() -> Value {
    json!({
        "id": "msg_c",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4-5",
        "content": [{"type": "text", "text": FROM_CLAUDE}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 120, "output_tokens": 3}
    })
}

/// A local Ollama mock: its version endpoint, plus the fixture's answer when it is local.
async fn ollama_mock(f: &Fixture) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.12.0"})))
        .mount(&server)
        .await;
    if f.backend.kind == "local" {
        Mock::given(method("POST"))
            .and(path(f.path.as_str()))
            .respond_with(answer_template(&f.backend))
            .mount(&server)
            .await;
    }
    server
}

/// An Anthropic mock: the fixture's answer when it is a Claude fixture, otherwise a plain
/// "from claude" answer for fallbacks and escalations.
async fn anthropic_mock(f: &Fixture) -> MockServer {
    let server = MockServer::start().await;
    if f.backend.kind == "claude" {
        Mock::given(method("POST"))
            .and(path(f.path.as_str()))
            .respond_with(answer_template(&f.backend))
            .mount(&server)
            .await;
        return server;
    }
    let sse: String = turbid_backends::sse::from_message(&claude_message())
        .iter()
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
        .collect();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_partial_json(json!({"stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(claude_message()))
        .mount(&server)
        .await;
    server
}

async fn posts(server: &MockServer, to: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == to)
        .collect()
}

// ---------------------------------------------------------------------------------------
// The daemon

fn class_of(f: &Fixture) -> String {
    f.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-claude-code-request-class"))
        .map_or_else(|| "main".to_owned(), |(_, v)| v.clone())
}

fn config(f: &Fixture, local: &str, upstream: &str) -> String {
    let to = if f.backend.kind == "local" {
        "\"local:qwen\", \"claude:sonnet\""
    } else {
        "\"claude:sonnet\""
    };
    format!(
        "auth = \"api-key\"\n\n\
         [features]\ngpu_scheduler = false\nvault = false\ncache_sticky = false\n\n\
         [proxy]\nlisten = \"127.0.0.1:0\"\nupstream = \"{upstream}\"\napi_key_env = \"{KEY_ENV}\"\n\n\
         [probes]\nrequired = false\n\n\
         [backends.qwen]\nkind = \"ollama\"\nurl = \"{local}\"\nmodel = \"qwen3:8b\"\ncontext = 8192\nslots = 2\n\n\
         [[routes]]\nmatch.class = [\"{class}\"]\nto = [{to}]\n",
        class = class_of(f),
    )
}

struct Daemon {
    home: tempfile::TempDir,
    paths: Paths,
    handle: JoinHandle<anyhow::Result<()>>,
    base: String,
    token: String,
}

async fn start(toml: &str) -> Daemon {
    assert_key_env();
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path().to_path_buf());
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::write(paths.user_config(), toml).unwrap();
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
        .call(json!({"method": "set_live", "params": {"key": format!("proxy.tokens.{hash}"), "value": true}}))
        .await;
    assert!(r.get("error").is_none(), "{r}");
    Daemon {
        home,
        paths,
        handle,
        base: format!("http://{addr}"),
        token,
    }
}

impl Daemon {
    async fn stop(self) {
        let mut c = Conn::open(&self.paths.control_socket()).await;
        let _ = c.call(json!({"method": "shutdown"})).await;
        let out = tokio::time::timeout(WAIT, self.handle)
            .await
            .expect("daemon did not stop in time")
            .unwrap();
        out.unwrap();
        drop(self.home);
    }

    /// The newest trace's `(verdict, target)`, waiting for one to exist.
    async fn trace(&self) -> Result<(String, String), String> {
        let deadline = Instant::now() + WAIT;
        loop {
            let store = TraceStore::open(&self.paths.traces_db()).map_err(|e| e.to_string())?;
            if let Some(t) = store.recent(1).map_err(|e| e.to_string())?.first() {
                let verdict = serde_json::to_value(t.verdict).map_err(|e| e.to_string())?;
                return Ok((
                    verdict.as_str().unwrap_or_default().to_owned(),
                    t.target.clone(),
                ));
            }
            if Instant::now() > deadline {
                return Err("no trace was recorded".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits for an incident of `kind`.
    async fn incident(&self, kind: &str) -> Result<(), String> {
        let deadline = Instant::now() + WAIT;
        let mut c = Conn::open(&self.paths.control_socket()).await;
        loop {
            let r = c.call(json!({"method": "incidents", "params": {}})).await;
            let all = r["result"].as_array().cloned().unwrap_or_default();
            if all.iter().any(|i| i["kind"] == kind) {
                return Ok(());
            }
            if Instant::now() > deadline {
                let kinds: Vec<&Value> = all.iter().map(|i| &i["kind"]).collect();
                return Err(format!("no {kind} incident; incidents: {kinds:?}"));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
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
        let mut c = Conn {
            lines: BufReader::new(r).lines(),
            writer: w,
            next_id: 1,
        };
        c.call(json!({"method": "hello", "params": {"client": "test", "protocol": 1}}))
            .await;
        c
    }
    async fn call(&mut self, method: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"id": id, "method": method}).to_string();
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
        loop {
            let line = tokio::time::timeout(WAIT, self.lines.next_line())
                .await
                .expect("no message from the daemon in time")
                .unwrap()
                .expect("daemon closed the connection");
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Replay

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

/// Replays one fixture; an error says which expectation failed and shows the answer.
async fn replay(file: &Path) -> Result<(), String> {
    let f = parse(file)?;
    let ollama = ollama_mock(&f).await;
    let anthropic = anthropic_mock(&f).await;
    let d = start(&config(&f, &ollama.uri(), &anthropic.uri())).await;
    let result = check(&f, &d, &ollama, &anthropic).await;
    d.stop().await;
    result
}

async fn check(
    f: &Fixture,
    d: &Daemon,
    ollama: &MockServer,
    anthropic: &MockServer,
) -> Result<(), String> {
    let mut r = reqwest::Client::new()
        .post(format!("{}{}", d.base, f.path))
        .header("authorization", format!("Bearer {}", d.token));
    for (k, v) in &f.headers {
        r = r.header(k.as_str(), v.as_str());
    }
    let resp = r.json(&f.body).send().await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let body = resp.text().await.map_err(|e| e.to_string())?;
    let e = &f.expect;
    if status != e.status {
        return Err(format!("status {status}, expected {}: {body}", e.status));
    }
    let sse = frames(&body);
    if let Some(want) = &e.events {
        let got: Vec<&str> = sse.iter().map(|(n, _)| n.as_str()).collect();
        if got != *want {
            return Err(format!("events {got:?}, expected {want:?}: {body}"));
        }
    }
    if let Some(want) = &e.error_type {
        let got = match sse.last() {
            Some((n, data)) if n == "error" => data.pointer("/error/type").cloned(),
            Some(_) => None,
            None => serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.pointer("/error/type").cloned()),
        };
        if got.as_ref().and_then(Value::as_str) != Some(want.as_str()) {
            return Err(format!("error type {got:?}, expected {want}: {body}"));
        }
    }
    if !e.json_keys.is_empty() {
        let v: Value =
            serde_json::from_str(&body).map_err(|err| format!("not JSON ({err}): {body}"))?;
        for k in &e.json_keys {
            if v.get(k).is_none() {
                return Err(format!("answer lacks {k}: {body}"));
            }
        }
    }
    if e.verdict.is_some() || e.target.is_some() {
        let (verdict, target) = d.trace().await?;
        if let Some(want) = &e.verdict
            && verdict != *want
        {
            return Err(format!("verdict {verdict}, expected {want}"));
        }
        if let Some(want) = &e.target
            && target != *want
        {
            return Err(format!("target {target}, expected {want}"));
        }
    }
    if let Some(kind) = &e.incident_kind {
        d.incident(kind).await?;
    }
    let server = if f.backend.kind == "local" {
        ollama
    } else {
        anthropic
    };
    let sent = posts(server, &f.path).await;
    if let Some(want) = e.backend_requests
        && sent.len() != want
    {
        return Err(format!(
            "the {} backend got {} requests on {}, expected {want}",
            f.backend.kind,
            sent.len(),
            f.path
        ));
    }
    if e.forwarded {
        let first = sent.first().ok_or("the backend received no request")?;
        let got: Value = serde_json::from_slice(&first.body).map_err(|e| e.to_string())?;
        for key in ["messages", "tools"] {
            if got.get(key) != f.body.get(key) {
                return Err(format!(
                    "{key} changed on the way to the backend: sent {}, received {}",
                    f.body.get(key).unwrap_or(&Value::Null),
                    got.get(key).unwrap_or(&Value::Null)
                ));
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_fixture_replays_through_the_proxy() {
    let files = fixture_files();
    assert!(
        !files.is_empty(),
        "no fixtures in {}",
        fixture_dir().display()
    );
    let mut failures = Vec::new();
    for file in &files {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        match replay(file).await {
            Ok(()) => eprintln!("conformance {name}: ok"),
            Err(e) => failures.push(format!("{name}: {e}")),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} conformance fixtures failed:\n{}",
        failures.len(),
        files.len(),
        failures.join("\n")
    );
}

#[test]
fn an_incomplete_incident_fixture_fails_naming_itself() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("incident-0123.json");
    std::fs::write(
        &file,
        json!({"name": "incident-0123", "kind": "unparsed_event", "fixture": {"event": "x"}})
            .to_string(),
    )
    .unwrap();
    let Err(e) = parse(&file) else {
        panic!("an incomplete incident fixture parsed");
    };
    assert!(e.contains("request, backend, expect"), "{e}");
    assert!(e.contains("turbid improve"), "{e}");
}

// ---------------------------------------------------------------------------------------
// The same answers from an OpenAI-compatible backend

/// The fixture's Anthropic SSE answer as OpenAI chat-completion chunks, the way an
/// OpenAI-compatible server would stream it.
fn to_openai_sse(frames: &[(String, Value)]) -> String {
    let mut out = String::new();
    let mut push = |v: Value| out.push_str(&format!("data: {v}\n\n"));
    let mut kinds: std::collections::BTreeMap<u64, (String, u64)> = Default::default();
    let mut tools = 0u64;
    let chunk = |delta: Value| json!({"id": "c1", "choices": [{"index": 0, "delta": delta, "finish_reason": null}]});
    for (event, data) in frames {
        match event.as_str() {
            "content_block_start" => {
                let i = data["index"].as_u64().unwrap();
                let block = &data["content_block"];
                let kind = block["type"].as_str().unwrap().to_owned();
                if kind == "tool_use" {
                    push(chunk(
                        json!({"tool_calls": [{"index": tools, "id": block["id"], "type": "function",
                        "function": {"name": block["name"], "arguments": ""}}]}),
                    ));
                    kinds.insert(i, (kind, tools));
                    tools += 1;
                } else {
                    kinds.insert(i, (kind, 0));
                }
            }
            "content_block_delta" => {
                let i = data["index"].as_u64().unwrap();
                let d = &data["delta"];
                match d["type"].as_str().unwrap() {
                    "text_delta" => push(chunk(json!({"content": d["text"]}))),
                    "thinking_delta" => push(chunk(json!({"reasoning_content": d["thinking"]}))),
                    "input_json_delta" => {
                        let tool = kinds[&i].1;
                        push(chunk(json!({"tool_calls": [{"index": tool,
                            "function": {"arguments": d["partial_json"]}}]})));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                let finish = match data["delta"]["stop_reason"].as_str() {
                    Some("tool_use") => "tool_calls",
                    Some("max_tokens") => "length",
                    _ => "stop",
                };
                push(
                    json!({"id": "c1", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}),
                );
                let out_tokens = data["usage"]["output_tokens"].as_u64().unwrap_or(1);
                push(
                    json!({"id": "c1", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": out_tokens}}),
                );
            }
            _ => {}
        }
    }
    out.push_str("data: [DONE]\n\n");
    out
}

/// The `type` of each content block an SSE answer opens, in order.
fn block_types(frames: &[(String, Value)]) -> Vec<String> {
    frames
        .iter()
        .filter(|(e, _)| e == "content_block_start")
        .map(|(_, d)| d["content_block"]["type"].as_str().unwrap_or("").to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_local_fixtures_replay_through_an_openai_backend() {
    let mut failures = Vec::new();
    let mut ran = 0;
    for file in fixture_files() {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        let Ok(f) = parse(&file) else { continue };
        let Answer::Sse(answer) = &f.backend.answer else {
            continue;
        };
        if f.backend.kind != "local"
            || f.backend.status != 200
            || f.expect.verdict.as_deref() != Some("ok")
            || answer.iter().any(|(e, _)| e == "ping" || e == "error")
        {
            continue;
        }
        ran += 1;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "m"}]})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(to_openai_sse(answer), "text/event-stream"),
            )
            .mount(&server)
            .await;
        let anthropic = anthropic_mock(&f).await;
        let toml = config(&f, &server.uri(), &anthropic.uri())
            .replace("kind = \"ollama\"", "kind = \"openai\"")
            .replace("model = \"qwen3:8b\"", "model = \"m\"");
        let d = start(&toml).await;
        let result = async {
            let mut r = reqwest::Client::new()
                .post(format!("{}{}", d.base, f.path))
                .header("authorization", format!("Bearer {}", d.token));
            for (k, v) in &f.headers {
                r = r.header(k.as_str(), v.as_str());
            }
            let resp = r.json(&f.body).send().await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let body = resp.text().await.map_err(|e| e.to_string())?;
            if status != 200 {
                return Err(format!("status {status}: {body}"));
            }
            let got = frames(&body);
            let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
            if names.first() != Some(&"message_start") || names.last() != Some(&"message_stop") {
                return Err(format!("events {names:?}: {body}"));
            }
            if block_types(&got) != block_types(answer) {
                return Err(format!(
                    "blocks {:?}, expected {:?}",
                    block_types(&got),
                    block_types(answer)
                ));
            }
            let (verdict, target) = d.trace().await?;
            if verdict != "ok" || target != "local:qwen" {
                return Err(format!("verdict {verdict} target {target}"));
            }
            if posts(&server, "/v1/chat/completions").await.len() != 1 {
                return Err("the backend did not get exactly one request".into());
            }
            Ok(())
        }
        .await;
        d.stop().await;
        match result {
            Ok(()) => eprintln!("openai conformance {name}: ok"),
            Err(e) => failures.push(format!("{name}: {e}")),
        }
    }
    assert!(ran >= 3, "only {ran} fixtures were eligible");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
