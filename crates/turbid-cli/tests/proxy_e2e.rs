//! End-to-end for API-key mode: the real `turbid daemon` binary with its proxy on an
//! ephemeral loopback port, wiremock playing Ollama and Anthropic, `turbid run --api-key`
//! launching a fake `claude` that hands over the proxy address and per-run token, and a
//! scripted Claude-Code-like client sending one recorded-shape request per class (main, an
//! Explore subagent, auxiliary, compaction, count_tokens). Then `turbid traces --json` and
//! `turbid why` read back what happened.
//!
//! Every process runs with `TURBID_HOME`, `HOME` and `XDG_CONFIG_HOME` inside a temp dir and
//! `PATH` limited to a temp folder holding only the fake `claude`. The daemon is killed by a
//! guard if a test fails before `turbid daemon stop`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use turbid_core::client::ControlClient;
use turbid_core::paths::Paths;
use turbid_core::probe::{Scorecard, ScorecardStore};
use turbid_core::types::RequestClass;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const BIN: &str = env!("CARGO_BIN_EXE_turbid");
/// The variable the daemon reads the Anthropic API key from (`proxy.api_key_env`).
const KEY_ENV: &str = "TURBID_E2E_PROXY_KEY";
const KEY: &str = "sk-ant-e2e-test-key";
const WAIT: Duration = Duration::from_secs(20);
/// How long one proxied answer may take: a real model on a CI CPU can be slow.
const ANSWER_WAIT: Duration = Duration::from_secs(180);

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
        self.daemon_in(&self.repo()).await
    }
    /// Starts `turbid daemon` from `dir` and waits for its socket to answer.
    async fn daemon_in(&self, dir: &Path) -> Daemon {
        let log = std::fs::File::create(self.dir.path().join("daemon.log")).unwrap();
        let child = self
            .cmd(&["daemon"])
            .current_dir(dir)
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
                printf 'TOKEN=%s\\n' \"$ANTHROPIC_AUTH_TOKEN\"\n\
                printf 'KEY=%s\\n' \"${{{KEY_ENV}-UNSET}}\"; }} > '{out}.tmp'\n\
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
        let mut cmd = self.cmd(&["run", "--api-key", "--", "-p", "hi"]);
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
        let vars: Vec<(String, String)> = std::fs::read_to_string(&out)
            .unwrap()
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let get = |name: &str| {
            vars.iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert_eq!(get("KEY"), "UNSET", "the API key reached claude");
        let base = get("BASE");
        Session {
            addr: base.strip_prefix("http://").unwrap().to_owned(),
            token: get("TOKEN"),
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

/// An answer from the proxy: status, lowercase headers and the (de-chunked) body.
struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// What Claude Code sends with every request through a gateway.
struct Hints<'a> {
    class: &'a str,
    agent_type: Option<&'a str>,
}

async fn post(session: &Session, path: &str, hints: &Hints<'_>, body: &Value) -> Answer {
    let mut s = tokio::net::TcpStream::connect(&session.addr).await.unwrap();
    let body = body.to_string();
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nhost: {}\r\nauthorization: Bearer {}\r\n\
         anthropic-version: 2023-06-01\r\nanthropic-beta: claude-code-20250219\r\n\
         x-claude-code-request-class: {}\r\nx-claude-code-session-id: e2e-session\r\n",
        session.addr, session.token, hints.class
    );
    if let Some(a) = hints.agent_type {
        head.push_str(&format!("x-claude-code-agent-type: {a}\r\n"));
    }
    head.push_str(&format!(
        "content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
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
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let rest = &raw[split + 4..];
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.eq_ignore_ascii_case("chunked"));
    let body = if chunked {
        dechunk(rest)
    } else {
        rest.to_vec()
    };
    Answer {
        status,
        headers,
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

/// The event names of an SSE body, in order, `ping` frames left out, and their data.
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

/// A request body shaped like Claude Code's.
fn request(model: &str, system: &str, text: &str, stream: bool) -> Value {
    json!({
        "model": model,
        "max_tokens": 512,
        "stream": stream,
        "system": [{"type": "text", "text": system}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": text}]}],
        "metadata": {"user_id": "user_e2e_account__session_e2e-session"}
    })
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

fn sse_of(model: &str, text: &str) -> String {
    turbid_backends::sse::from_message(&message(model, text))
        .iter()
        .map(|b| String::from_utf8(b.to_vec()).unwrap())
        .collect()
}

async fn fake_ollama() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.13.0"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"models": [{"name": "qwen3:8b", "size": 5_000_000_000u64}]})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            sse_of("qwen3:8b", "from the local model"),
            "text/event-stream",
        ))
        .mount(&server)
        .await;
    server
}

async fn fake_anthropic() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("request-id", "req_e2e_upstream")
                .set_body_raw(
                    sse_of("claude-sonnet-4-5", "from claude"),
                    "text/event-stream",
                ),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 4242})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

/// `POST` requests a mock received on `path`.
async fn received(server: &MockServer, p: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path() == p)
        .collect()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// API-key mode on an ephemeral port: auxiliary and compaction to the local model first,
/// Explore subagents too, everything else by the default rule (Claude).
fn config(ollama: &str, upstream: &str, model: &str, extra: &str) -> String {
    format!(
        "auth = \"api-key\"\n\n\
         [features]\nvault = false\ngpu_scheduler = false\ntuner = false\nsocket_activation = false\n\n\
         [proxy]\nlisten = \"127.0.0.1:0\"\nupstream = \"{upstream}\"\napi_key_env = \"{KEY_ENV}\"\n\n\
         [backends.local]\nkind = \"ollama\"\nurl = \"{ollama}\"\nmodel = \"{model}\"\n\n\
         {extra}"
    )
}

const ROUTES: &str = "[[routes]]\nmatch.class = [\"auxiliary\", \"compaction\"]\nto = [\"local:local\", \"claude:haiku\"]\n\n\
                      [[routes]]\nmatch.class = \"subagent\"\nmatch.agent_type = \"Explore\"\nto = [\"local:local\", \"claude:sonnet\"]\n";

/// Waits until the trace store holds `n` proxy traces; newest first.
async fn proxy_traces(env: &Env, n: usize) -> Vec<Value> {
    let deadline = Instant::now() + WAIT;
    loop {
        let out = env
            .ok(&["traces", "--json", "--origin", "proxy", "-n", "50"])
            .await;
        let rows: Vec<Value> = serde_json::from_str(&out).unwrap();
        if rows.len() >= n {
            return rows;
        }
        assert!(
            Instant::now() < deadline,
            "only {} proxy traces: {rows:#?}",
            rows.len()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

const SSE_ORDER: [&str; 6] = [
    "message_start",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "message_delta",
    "message_stop",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_request_class_is_routed_streamed_traced_and_explained() {
    let ollama = fake_ollama().await;
    let anthropic = fake_anthropic().await;
    let env = Env::new(&config(&ollama.uri(), &anthropic.uri(), "qwen3:8b", ROUTES));
    // The local model passed its probes for every class it is routed.
    ScorecardStore::new(env.paths().data_dir.join("scorecards.json"))
        .save(&Scorecard {
            target: "local:local".parse().unwrap(),
            model: Some("qwen3:8b".into()),
            ts_ms: now_ms(),
            results: Vec::new(),
            passed_classes: vec![
                RequestClass::Auxiliary,
                RequestClass::Compaction,
                RequestClass::Subagent,
            ],
        })
        .unwrap();
    let daemon = env.daemon().await;
    let session = env.run_api_key().await;
    assert!(!session.addr.ends_with(":0"), "{}", session.addr);
    assert_eq!(session.token.len(), 64, "{}", session.token);

    // (class, agent type, requested model, where it must go)
    let cases = [
        (
            "main",
            None,
            "claude-sonnet-4-5",
            "claude:sonnet",
            "default",
        ),
        (
            "subagent",
            Some("Explore"),
            "claude-haiku-4-5",
            "local:local",
            "routes[1]",
        ),
        (
            "auxiliary",
            None,
            "claude-haiku-4-5",
            "local:local",
            "routes[0]",
        ),
        (
            "compaction",
            None,
            "claude-sonnet-4-5",
            "local:local",
            "routes[0]",
        ),
    ];
    for (class, agent_type, model, target, _) in cases {
        let hints = Hints { class, agent_type };
        let body = request(
            model,
            "You are Claude Code.",
            &format!("a {class} turn"),
            true,
        );
        let a = post(&session, "/v1/messages?beta=true", &hints, &body).await;
        assert_eq!(a.status, 200, "{class}: {}", a.body);
        if target.starts_with("claude:") {
            // Anthropic's own headers come through.
            assert_eq!(a.header("request-id"), Some("req_e2e_upstream"), "{class}");
        }
        assert!(
            a.header("content-type")
                .is_some_and(|c| c.starts_with("text/event-stream")),
            "{class}: {:?}",
            a.headers
        );
        let ev = events(&a.body);
        let names: Vec<&str> = ev.iter().map(|(e, _)| e.as_str()).collect();
        assert_eq!(names, SSE_ORDER, "{class}: {}", a.body);
        // Claude Code sees the model it asked for, whoever answered.
        assert_eq!(ev[0].1["message"]["model"], model, "{class}: {}", a.body);
    }

    // count_tokens for the main thread goes to Anthropic with the key.
    let a = post(
        &session,
        "/v1/messages/count_tokens?beta=true",
        &Hints {
            class: "main",
            agent_type: None,
        },
        &request(
            "claude-sonnet-4-5",
            "You are Claude Code.",
            "count me",
            false,
        ),
    )
    .await;
    assert_eq!(a.status, 200, "{}", a.body);
    let v: Value = serde_json::from_str(&a.body).unwrap();
    assert_eq!(v["input_tokens"], 4242, "{v}");

    // Anthropic got the main request and the count, with the API key and never the token.
    let upstream: Vec<Request> = received(&anthropic, "/v1/messages")
        .await
        .into_iter()
        .chain(received(&anthropic, "/v1/messages/count_tokens").await)
        .collect();
    assert_eq!(upstream.len(), 2, "{upstream:#?}");
    for r in &upstream {
        assert_eq!(r.headers["x-api-key"], KEY);
        assert!(r.headers.get("authorization").is_none(), "token forwarded");
        let body = String::from_utf8_lossy(&r.body);
        assert!(!body.contains(&session.token), "token in the body");
    }
    let main: Value =
        serde_json::from_slice(&received(&anthropic, "/v1/messages").await[0].body).unwrap();
    assert_eq!(main["model"], "claude-sonnet-4-5");
    assert!(main.to_string().contains("a main turn"), "{main}");

    // The local model got the other three, with its own model name.
    let local = received(&ollama, "/v1/messages").await;
    assert_eq!(local.len(), 3, "{local:#?}");
    for (r, class) in local.iter().zip(["subagent", "auxiliary", "compaction"]) {
        let sent: Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(sent["model"], "qwen3:8b", "{class}");
        assert!(
            sent.to_string().contains(&format!("a {class} turn")),
            "{sent}"
        );
        assert!(r.headers.get("authorization").is_none(), "{class}");
    }

    // One trace per request, newest first, with class, target, rule and a reason.
    let traces = proxy_traces(&env, cases.len()).await;
    assert_eq!(traces.len(), cases.len(), "{traces:#?}");
    for (t, (class, agent_type, _, target, rule)) in traces.iter().rev().zip(cases) {
        assert_eq!(t["class"], class, "{t}");
        assert_eq!(t["target"], target, "{t}");
        assert_eq!(t["rule"], rule, "{t}");
        assert_eq!(t["verdict"], "ok", "{t}");
        assert_eq!(t["agent_type"].as_str(), agent_type, "{t}");
        assert_eq!(t["session"], "e2e-session", "{t}");
        assert_eq!(t["tokens_in"], 120, "{t}");
        assert!(t["reason"].as_str().unwrap().contains("using"), "{t}");
        // Metadata only: no prompt or answer text in a trace.
        let text = t.to_string();
        for secret in [
            "a main turn",
            "from claude",
            "from the local model",
            "You are Claude Code",
        ] {
            assert!(!text.contains(secret), "trace holds {secret:?}: {t}");
        }
    }

    // `turbid why` explains the latest request (compaction), and one by id (main).
    let why = env.ok(&["why"]).await;
    assert!(why.contains("compaction · local:local · ok"), "{why}");
    assert!(why.contains("rule routes[0]"), "{why}");
    assert!(
        why.contains(
            "A compaction request in session e2e-session went to local:local by rule routes[0]."
        ),
        "{why}"
    );
    let main_id = traces.last().unwrap()["id"].as_str().unwrap().to_owned();
    let why = env.ok(&["why", &main_id]).await;
    assert!(why.contains(&format!("trace {main_id}")), "{why}");
    assert!(why.contains("main · claude:sonnet · ok"), "{why}");
    assert!(
        why.contains("no route matched class main; default claude:sonnet"),
        "{why}"
    );
    let explore_id = traces[2]["id"].as_str().unwrap().to_owned();
    let why = env.ok(&["why", &explore_id]).await;
    assert!(
        why.contains("routes[1] matched class subagent and agent type Explore"),
        "{why}"
    );

    // When claude exits, its token stops working.
    let addr = session.addr.clone();
    let token = session.token.clone();
    session.end().await;
    let gone = Session {
        addr,
        token,
        go: env.dir.path().join("go"),
        child: None,
    };
    let a = post(
        &gone,
        "/v1/messages",
        &Hints {
            class: "main",
            agent_type: None,
        },
        &request("claude-sonnet-4-5", "s", "after the run", true),
    )
    .await;
    assert_eq!(a.status, 401, "{}", a.body);
    let v: Value = serde_json::from_str(&a.body).unwrap();
    assert_eq!(v["error"]["type"], "authentication_error", "{v}");

    env.stop_daemon(daemon).await;
}

const PRIVATE_TEXT: &str = "the launch codes for project nightjar are kept in the blue binder on the third shelf of the archive room and must never leave this building under any circumstances";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_in_a_private_repo_keeps_local_only_content_from_anthropic() {
    let ollama = fake_ollama().await;
    let anthropic = fake_anthropic().await;
    // The user config has privacy routing off; only the repo turns it on.
    let env = Env::new(&config(&ollama.uri(), &anthropic.uri(), "qwen3:8b", ""));
    std::fs::write(
        env.repo().join(".turbid.toml"),
        "[features]\nprivacy_routing = true\n\n[privacy]\nlocal_only = [\"secrets/**\"]\n",
    )
    .unwrap();
    std::fs::create_dir_all(&env.paths().data_dir).unwrap();
    turbid_core::privacy::FingerprintStore::open(&env.paths().data_dir.join("fingerprints.db"))
        .unwrap()
        .record("secrets/plan.md", PRIVATE_TEXT)
        .unwrap();
    // The daemon starts elsewhere, so its own config is not the repo's.
    let daemon = env.daemon_in(&env.home()).await;
    let session = env.run_api_key().await;

    let a = post(
        &session,
        "/v1/messages",
        &Hints {
            class: "main",
            agent_type: None,
        },
        &request(
            "claude-sonnet-4-5",
            "You are Claude Code.",
            &format!("summarise: {PRIVATE_TEXT}"),
            true,
        ),
    )
    .await;
    assert_eq!(a.status, 400, "{}", a.body);
    assert!(a.body.contains("local-only content"), "{}", a.body);
    assert!(
        received(&anthropic, "/v1/messages").await.is_empty(),
        "local-only content reached Anthropic"
    );
    session.end().await;
    env.stop_daemon(daemon).await;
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
            dir.join("proxy-daemon.log"),
        );
        if let Ok(out) = self.0.cmd(&["traces", "--json"]).output() {
            let _ = std::fs::write(dir.join("proxy-traces.json"), &out.stdout);
        }
    }
}

/// The real-model flow: `turbid probe` against a real Ollama, then an auxiliary streaming
/// request routed through the proxy to it (Anthropic mocked, never reached). The probe's
/// verdict on a tiny model is not judged: `probes.required = false` here, so the request
/// reaches the model whatever its scorecard says. The answer is judged by structure only: a
/// well-formed SSE stream from `message_start` to `message_stop` with no `error` event. Run
/// it as `TURBID_E2E_OLLAMA=http://127.0.0.1:11434 TURBID_E2E_MODEL=qwen3:0.6b cargo test -p
/// turbid-cli --test proxy_e2e -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a real Ollama at TURBID_E2E_OLLAMA"]
async fn auxiliary_streams_through_the_proxy_from_a_real_ollama() {
    let url = std::env::var("TURBID_E2E_OLLAMA").expect("set TURBID_E2E_OLLAMA to an Ollama URL");
    let model = std::env::var("TURBID_E2E_MODEL").expect("set TURBID_E2E_MODEL to a model name");
    let anthropic = fake_anthropic().await;
    let env = Env::new(&config(
        &url,
        &anthropic.uri(),
        &model,
        "[probes]\nrequired = false\n\n\
         [[routes]]\nmatch.class = \"auxiliary\"\nto = [\"local:local\"]\n",
    ));
    let daemon = env.daemon().await;
    let artifacts = Artifacts(&env);

    let probe = env.ok(&["probe", "local:local"]).await;
    eprintln!("turbid probe:\n{probe}");
    assert!(probe.contains("routable for:"), "{probe}");
    let probes = env.ok(&["probes"]).await;
    assert!(probes.contains("local:local"), "{probes}");

    let session = env.run_api_key().await;
    let body = json!({
        "model": "claude-haiku-4-5",
        "max_tokens": 64,
        "stream": true,
        "messages": [{"role": "user", "content": "Write a five-word title for a chat about fixing a database migration. /no_think"}]
    });
    let a = post(
        &session,
        "/v1/messages?beta=true",
        &Hints {
            class: "auxiliary",
            agent_type: None,
        },
        &body,
    )
    .await;
    eprintln!("proxy answer:\n{}", a.body);
    assert_eq!(a.status, 200, "{}", a.body);
    let ev = events(&a.body);
    let names: Vec<&str> = ev.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(names.first(), Some(&"message_start"), "{names:?}");
    assert_eq!(names.last(), Some(&"message_stop"), "{names:?}");
    assert!(!names.contains(&"error"), "{names:?}");
    assert_eq!(ev[0].1["message"]["model"], "claude-haiku-4-5");
    assert!(
        received(&anthropic, "/v1/messages").await.is_empty(),
        "an auxiliary request reached Anthropic"
    );

    let traces = proxy_traces(&env, 1).await;
    assert_eq!(traces[0]["target"], "local:local", "{}", traces[0]);
    assert_eq!(traces[0]["class"], "auxiliary", "{}", traces[0]);
    assert_eq!(traces[0]["verdict"], "ok", "{}", traces[0]);

    session.end().await;
    drop(artifacts);
    env.stop_daemon(daemon).await;
}
