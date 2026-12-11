//! Real-model end to end for the stream guard (ADR-005): the real `turbid daemon` binary in
//! API-key mode, a real Ollama at `TURBID_E2E_OLLAMA` serving `TURBID_E2E_MODEL`, Anthropic
//! mocked by wiremock, `turbid run --api-key` launching a fake `claude` that hands over the
//! proxy address and token, and a Claude-Code-like client sending one streaming `subagent`
//! request that offers one tool. Whatever the model does, Claude Code must get a well-formed
//! stream: a `tool_use` whose input is valid for the tool (verdict `ok` or `repaired`), plain
//! text (verdict `ok`), or a clean escalation to the Claude mock (verdict `escalated`); never
//! a malformed block.
//!
//! Every process runs with `TURBID_HOME`, `HOME` and `XDG_CONFIG_HOME` inside a temp dir and
//! `PATH` limited to a temp folder holding only the fake `claude`. Run it as
//! `TURBID_E2E_OLLAMA=http://127.0.0.1:11434 TURBID_E2E_MODEL=qwen3:0.6b cargo test -p
//! turbid-cli --test guard_e2e -- --ignored`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use turbid_core::client::ControlClient;
use turbid_core::paths::Paths;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const BIN: &str = env!("CARGO_BIN_EXE_turbid");
/// The variable the daemon reads the Anthropic API key from (`proxy.api_key_env`).
const KEY_ENV: &str = "TURBID_E2E_PROXY_KEY";
const KEY: &str = "sk-ant-e2e-test-key";
const WAIT: Duration = Duration::from_secs(20);
/// How long one proxied answer may take: a real model on a CI CPU can be slow.
const ANSWER_WAIT: Duration = Duration::from_secs(180);
/// What the Claude mock answers.
const FROM_CLAUDE: &str = "from claude";
const SESSION: &str = "guard-e2e-session";

// ---------------------------------------------------------------------------------------
// The environment

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new(config: &str) -> Self {
        let env = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in [env.home(), env.repo(), env.bin()] {
            std::fs::create_dir_all(d).unwrap();
        }
        let cfg = env.paths().user_config();
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(cfg, config).unwrap();
        env
    }
    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }
    fn repo(&self) -> PathBuf {
        self.dir.path().join("repo")
    }
    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }
    fn paths(&self) -> Paths {
        Paths::under(self.dir.path().join("t"))
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .current_dir(self.repo())
            .env("TURBID_HOME", self.dir.path().join("t"))
            .env("HOME", self.home())
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("PATH", self.bin())
            .env("NO_COLOR", "1")
            .env(KEY_ENV, KEY)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("RUST_LOG")
            .env_remove("TURBID_CLAUDE_BIN")
            .stdin(Stdio::null());
        c
    }
    async fn output(&self, args: &[&str]) -> Output {
        let mut cmd = self.cmd(args);
        tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap()
    }
    /// Runs a turbid command that must succeed; its stdout.
    async fn ok(&self, args: &[&str]) -> String {
        let out = self.output(args).await;
        assert!(
            out.status.success(),
            "turbid {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
    /// Starts `turbid daemon` and waits for its socket to answer.
    async fn daemon(&self) -> Daemon {
        let log = std::fs::File::create(self.dir.path().join("daemon.log")).unwrap();
        let child = self
            .cmd(&["daemon"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let guard = Daemon { child };
        let socket = self.paths().control_socket();
        let deadline = Instant::now() + WAIT;
        while ControlClient::connect(socket.clone(), "e2e").await.is_err() {
            assert!(Instant::now() < deadline, "daemon did not start");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        guard
    }
    async fn stop_daemon(&self, mut daemon: Daemon) {
        self.ok(&["daemon", "stop"]).await;
        let status = daemon.child.wait().unwrap();
        assert!(status.success(), "daemon exited with {status}");
    }
    /// A fake `claude` that writes the proxy address and token `turbid run` gives it to
    /// `<dir>/launched`, then waits (up to 120 s) for `<dir>/go` before exiting 0.
    fn fake_claude(&self) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let out = self.dir.path().join("launched");
        let go = self.dir.path().join("go");
        let script = format!(
            "#!/bin/sh\n\
             {{ printf 'BASE=%s\\n' \"$ANTHROPIC_BASE_URL\"\n\
                printf 'TOKEN=%s\\n' \"$ANTHROPIC_AUTH_TOKEN\"; }} > '{out}.tmp'\n\
             {mv} '{out}.tmp' '{out}'\n\
             i=0\n\
             while [ ! -e '{go}' ] && [ $i -lt 2400 ]; do {sleep} 0.05; i=$((i+1)); done\n\
             exit 0\n",
            out = out.display(),
            go = go.display(),
            mv = system_tool("mv"),
            sleep = system_tool("sleep"),
        );
        let p = self.bin().join("claude");
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        (out, go)
    }
    /// Starts `turbid run --api-key` with the fake claude and waits until claude got its
    /// environment. The returned session ends when `go` is created.
    async fn run_api_key(&self) -> Session {
        let (out, go) = self.fake_claude();
        let mut cmd = self.cmd(&["run", "--api-key", "--no-plugin", "--", "-p", "hi"]);
        cmd.stdout(Stdio::null()).stderr(Stdio::piped());
        let child = cmd.spawn().unwrap();
        let deadline = Instant::now() + WAIT;
        while !out.exists() {
            assert!(
                Instant::now() < deadline,
                "turbid run never launched claude"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let vars: BTreeMap<String, String> = std::fs::read_to_string(&out)
            .unwrap()
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        Session {
            addr: vars["BASE"].strip_prefix("http://").unwrap().to_owned(),
            token: vars["TOKEN"].clone(),
            go,
            child: Some(child),
        }
    }
}

/// Kills the daemon when dropped, so a failing test never leaves one running.
struct Daemon {
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One `turbid run --api-key` session: the proxy address and token claude was given.
struct Session {
    addr: String,
    token: String,
    go: PathBuf,
    child: Option<Child>,
}

impl Session {
    /// Lets the fake claude exit and waits for `turbid run` to finish.
    async fn end(mut self) {
        std::fs::write(&self.go, "").unwrap();
        let child = self.child.take().unwrap();
        let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "turbid run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.go, "");
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Copies `daemon.log` and `turbid traces --json` into `$TURBID_E2E_ARTIFACTS` (when set)
/// on drop, so CI can upload them after a failure. Drop it while the daemon still runs.
struct Artifacts<'a>(&'a Env);

impl Drop for Artifacts<'_> {
    fn drop(&mut self) {
        let Some(dir) = std::env::var_os("TURBID_E2E_ARTIFACTS").map(PathBuf::from) else {
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::copy(
            self.0.dir.path().join("daemon.log"),
            dir.join("guard-daemon.log"),
        );
        if let Ok(out) = self.0.cmd(&["traces", "--json"]).output() {
            let _ = std::fs::write(dir.join("guard-traces.json"), &out.stdout);
        }
    }
}

fn system_tool(name: &str) -> String {
    for dir in ["/usr/bin", "/bin"] {
        let p = Path::new(dir).join(name);
        if p.is_file() {
            return p.display().to_string();
        }
    }
    panic!("{name} not found in /usr/bin or /bin");
}

// ---------------------------------------------------------------------------------------
// A Claude-Code-like client: HTTP/1.1 over a plain TCP socket, one request per connection.

/// An answer from the proxy: status and the (de-chunked) body.
struct Answer {
    status: u16,
    body: String,
}

async fn post(session: &Session, body: &Value) -> Answer {
    let mut s = tokio::net::TcpStream::connect(&session.addr).await.unwrap();
    let body = body.to_string();
    let head = format!(
        "POST /v1/messages?beta=true HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {}\r\n\
         anthropic-version: 2023-06-01\r\nanthropic-beta: claude-code-20250219\r\n\
         x-claude-code-request-class: subagent\r\nx-claude-code-agent-type: Explore\r\n\
         x-claude-code-session-id: {SESSION}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        session.addr,
        session.token,
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(body.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(ANSWER_WAIT, s.read_to_end(&mut raw))
        .await
        .expect("the proxy did not finish its answer in time")
        .unwrap();
    parse_answer(&raw)
}

fn parse_answer(raw: &[u8]) -> Answer {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no end of headers");
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .expect("no status line");
    let chunked = lines.any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.trim().eq_ignore_ascii_case("chunked")
        })
    });
    let rest = &raw[split + 4..];
    let body = if chunked {
        dechunk(rest)
    } else {
        rest.to_vec()
    };
    Answer {
        status,
        body: String::from_utf8(body).unwrap(),
    }
}

fn dechunk(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let nl = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("bad chunk size line");
        let size_line = String::from_utf8_lossy(&rest[..nl]).to_string();
        let size = usize::from_str_radix(size_line.split(';').next().unwrap().trim(), 16).unwrap();
        rest = &rest[nl + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

/// The events of an SSE body, in order, `ping` frames left out.
fn events(body: &str) -> Vec<(String, Value)> {
    let mut parser = turbid_backends::sse::SseParser::new();
    parser
        .push(body.as_bytes())
        .into_iter()
        .filter(|e| e.event != "ping")
        .map(|e| {
            (
                e.event,
                serde_json::from_str(&e.data).unwrap_or(Value::Null),
            )
        })
        .collect()
}

/// What a well-formed stream carried.
#[derive(Debug, Default)]
struct Stream {
    text: String,
    /// `(name, input)` of every `tool_use` block.
    tools: Vec<(String, Value)>,
    /// The `error.type` of a final `error` event.
    error: Option<String>,
}

/// Checks that `body` is a well-formed Messages stream: `message_start` first, every content
/// block started, fed and stopped under one index, every `tool_use` input valid JSON, and
/// either `message_delta` + `message_stop` or a final `error` event. Panics otherwise.
fn well_formed(body: &str) -> Stream {
    let ev = events(body);
    let names: Vec<&str> = ev.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(names.first(), Some(&"message_start"), "{body}");
    let mut out = Stream::default();
    // Open blocks: index -> (type, name, accumulated partial JSON).
    let mut open: BTreeMap<u64, (String, String, String)> = BTreeMap::new();
    let mut done = false;
    for (i, (name, data)) in ev.iter().enumerate().skip(1) {
        assert!(!done, "an event after the end of the stream: {body}");
        let index = data["index"].as_u64();
        match name.as_str() {
            "content_block_start" => {
                let index = index.expect("content_block_start without an index");
                let block = &data["content_block"];
                let kind = block["type"].as_str().unwrap_or_default().to_owned();
                let tool = block["name"].as_str().unwrap_or_default().to_owned();
                assert!(
                    open.insert(index, (kind, tool, String::new())).is_none(),
                    "block {index} started twice: {body}"
                );
            }
            "content_block_delta" => {
                let index = index.expect("content_block_delta without an index");
                let entry = open
                    .get_mut(&index)
                    .unwrap_or_else(|| panic!("a delta for block {index}, not open: {body}"));
                let delta = &data["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => out.text.push_str(delta["text"].as_str().unwrap()),
                    Some("input_json_delta") => {
                        assert_eq!(entry.0, "tool_use", "{body}");
                        entry.2.push_str(delta["partial_json"].as_str().unwrap());
                    }
                    Some("thinking_delta" | "signature_delta") => {}
                    other => panic!("an unknown delta {other:?}: {body}"),
                }
            }
            "content_block_stop" => {
                let index = index.expect("content_block_stop without an index");
                let (kind, tool, json) = open
                    .remove(&index)
                    .unwrap_or_else(|| panic!("block {index} stopped but not open: {body}"));
                if kind == "tool_use" {
                    let input: Value = if json.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&json)
                            .unwrap_or_else(|e| panic!("tool input is not JSON ({e}): {body}"))
                    };
                    out.tools.push((tool, input));
                }
            }
            "message_delta" => assert!(open.is_empty(), "message_delta with open blocks: {body}"),
            "message_stop" => {
                assert_eq!(names[i - 1], "message_delta", "{body}");
                done = true;
            }
            "error" => {
                out.error = data["error"]["type"].as_str().map(str::to_owned);
                done = true;
            }
            other => panic!("an unexpected event {other}: {body}"),
        }
    }
    assert!(
        done,
        "the stream ended without message_stop or error: {body}"
    );
    out
}

// ---------------------------------------------------------------------------------------
// Mocks

fn message(model: &str, text: &str) -> Value {
    json!({
        "id": "msg_e2e",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 120, "output_tokens": 7}
    })
}

async fn fake_anthropic() -> MockServer {
    let sse: String =
        turbid_backends::sse::from_message(&message("claude-sonnet-4-5", FROM_CLAUDE))
            .iter()
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

/// `POST /v1/messages` requests the mock received.
async fn received(server: &MockServer) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/v1/messages")
        .collect()
}

/// API-key mode on an ephemeral port: Explore subagents go to the real model first, Claude
/// second.
fn config(ollama: &str, upstream: &str, model: &str) -> String {
    format!(
        "auth = \"api-key\"\n\n\
         [features]\nvault = false\ngpu_scheduler = false\ntuner = false\nsocket_activation = false\n\n\
         [proxy]\nlisten = \"127.0.0.1:0\"\nupstream = \"{upstream}\"\napi_key_env = \"{KEY_ENV}\"\n\n\
         [probes]\nrequired = false\n\n\
         [backends.local]\nkind = \"ollama\"\nurl = \"{ollama}\"\nmodel = \"{model}\"\n\n\
         [[routes]]\nmatch.class = \"subagent\"\nto = [\"local:local\", \"claude:sonnet\"]\n"
    )
}

/// A subagent request with one tool, shaped like Claude Code's.
fn request() -> Value {
    json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 512,
        "stream": true,
        "system": [{"type": "text", "text": "You are a file search agent. Use the read tool to read files."}],
        "tools": [{
            "name": "read",
            "description": "Read a file from the repository and return its text.",
            "input_schema": {
                "type": "object",
                "required": ["path"],
                "properties": {"path": {"type": "string", "description": "Path of the file"}}
            }
        }],
        "messages": [{"role": "user", "content": [{"type": "text", "text": "Read the file src/main.rs with the read tool. /no_think"}]}],
        "metadata": {"user_id": "user_e2e_account__session_guard-e2e-session"}
    })
}

/// The newest proxy trace.
async fn newest_trace(env: &Env) -> Value {
    let deadline = Instant::now() + WAIT;
    loop {
        let out = env
            .ok(&["traces", "--json", "--origin", "proxy", "-n", "5"])
            .await;
        let rows: Vec<Value> = serde_json::from_str(&out).unwrap();
        if let Some(t) = rows.into_iter().next() {
            return t;
        }
        assert!(Instant::now() < deadline, "no proxy trace");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a real Ollama"]
async fn a_real_model_tool_call_reaches_claude_code_valid_or_escalates_cleanly() {
    let url = std::env::var("TURBID_E2E_OLLAMA").expect("set TURBID_E2E_OLLAMA to an Ollama URL");
    let model = std::env::var("TURBID_E2E_MODEL").expect("set TURBID_E2E_MODEL to a model name");
    let anthropic = fake_anthropic().await;
    let env = Env::new(&config(&url, &anthropic.uri(), &model));
    let daemon = env.daemon().await;
    let artifacts = Artifacts(&env);
    let session = env.run_api_key().await;

    let a = post(&session, &request()).await;
    eprintln!("proxy answer:\n{}", a.body);
    assert_eq!(a.status, 200, "{}", a.body);
    let s = well_formed(&a.body);
    let t = newest_trace(&env).await;
    eprintln!("trace: {t}");
    assert_eq!(t["target"], "local:local", "{t}");
    let verdict = t["verdict"].as_str().unwrap_or_default().to_owned();
    match verdict.as_str() {
        "ok" | "repaired" => {
            assert!(s.error.is_none(), "{}", a.body);
            for (name, input) in &s.tools {
                assert_eq!(
                    name, "read",
                    "an unknown tool reached Claude Code: {}",
                    a.body
                );
                assert!(
                    input["path"].is_string(),
                    "an invalid read input reached Claude Code: {}",
                    a.body
                );
            }
            assert!(
                received(&anthropic).await.is_empty(),
                "a local answer also went to Anthropic"
            );
            eprintln!(
                "outcome: {verdict}, {} tool call(s), text {:?}",
                s.tools.len(),
                s.text
            );
        }
        "escalated" => {
            if s.error.is_some() {
                // The guard failed after content went out: the turn ends with an
                // overloaded error and the session's next turn goes to Claude.
                assert_eq!(s.error.as_deref(), Some("overloaded_error"), "{}", a.body);
                let again = post(&session, &request()).await;
                assert_eq!(again.status, 200, "{}", again.body);
                let s2 = well_formed(&again.body);
                assert_eq!(s2.text, FROM_CLAUDE, "{}", again.body);
                eprintln!("outcome: escalated mid-stream, next turn served by Claude");
            } else {
                assert_eq!(s.text, FROM_CLAUDE, "{}", a.body);
                assert!(s.tools.is_empty(), "{}", a.body);
                eprintln!("outcome: escalated before content, served by Claude");
            }
            assert!(!received(&anthropic).await.is_empty());
        }
        other => panic!("verdict {other}: neither a valid answer nor an escalation: {t}"),
    }

    session.end().await;
    drop(artifacts);
    env.stop_daemon(daemon).await;
}
