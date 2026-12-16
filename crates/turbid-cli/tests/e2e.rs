//! End-to-end: the `turbid daemon` binary in front of a fake Ollama (wiremock), the
//! `turbid mcp` binary as a child process spoken to over stdio with rmcp's client, one
//! `local_explore` call, then `turbid traces --json` and `turbid daemon stop`.
//!
//! Every process runs with `TURBID_HOME`, `HOME` and `XDG_CONFIG_HOME` inside a temp dir and
//! `PATH` limited to an empty temp folder, so nothing touches the real user files or systemd.
//! The daemon is killed by a guard if a test fails before `turbid daemon stop`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::transport::TokioChildProcess;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use turbid_core::client::ControlClient;
use turbid_core::paths::Paths;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const BIN: &str = env!("CARGO_BIN_EXE_turbid");

/// The temp layout: `t` is `TURBID_HOME`, `home` is `HOME`, `repo` is the cwd of every
/// process (the repo the agent is sandboxed to), `bin` is the whole `PATH`.
struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new(config: &str) -> Self {
        let env = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in [env.home(), env.repo().join("src"), env.bin()] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            env.repo().join("src/lib.rs"),
            "pub fn configure_widgets() {}\n",
        )
        .unwrap();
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
    fn apply(&self, c: &mut Command) {
        c.current_dir(self.repo())
            .env("TURBID_HOME", self.dir.path().join("t"))
            .env("HOME", self.home())
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("PATH", self.bin())
            .env("NO_COLOR", "1")
            .env_remove("RUST_LOG")
            .env_remove("TURBID_CLAUDE_BIN")
            .stdin(Stdio::null());
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args);
        self.apply(&mut c);
        c
    }
    async fn output(&self, args: &[&str]) -> Output {
        let mut cmd = self.cmd(args);
        tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap()
    }
    /// Starts `turbid daemon` and waits for its socket to answer.
    async fn daemon(&self) -> Daemon {
        self.daemon_in(&self.repo()).await
    }
    /// Starts `turbid daemon` with `dir` as its working directory.
    async fn daemon_in(&self, dir: &std::path::Path) -> Daemon {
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
        let deadline = Instant::now() + Duration::from_secs(10);
        while ControlClient::connect(socket.clone(), "e2e").await.is_err() {
            assert!(Instant::now() < deadline, "daemon did not start");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        guard
    }
    /// Spawns `turbid mcp` and completes the MCP handshake over its stdio.
    async fn mcp(&self) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
        self.mcp_in(&self.repo()).await
    }
    /// Spawns `turbid mcp` with `dir` as its working directory.
    async fn mcp_in(
        &self,
        dir: &std::path::Path,
    ) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
        let mut cmd = tokio::process::Command::new(BIN);
        cmd.arg("mcp")
            .current_dir(dir)
            .env("TURBID_HOME", self.dir.path().join("t"))
            .env("HOME", self.home())
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("PATH", self.bin())
            .env_remove("RUST_LOG");
        let (transport, _) = TokioChildProcess::builder(cmd)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        ().serve(transport).await.unwrap()
    }
    async fn stop_daemon(&self, mut daemon: Daemon) {
        let out = self.output(&["daemon", "stop"]).await;
        assert!(
            out.status.success(),
            "daemon stop failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let status = daemon.child.wait().unwrap();
        assert!(status.success(), "daemon exited with {status}");
        assert!(!self.paths().control_socket().exists());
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

fn config(url: &str, model: &str) -> String {
    format!(
        "[features]\nvault = false\ngpu_scheduler = false\n\n\
         [backends.local]\nkind = \"ollama\"\nurl = \"{url}\"\nmodel = \"{model}\"\n\n\
         [agents.explore]\nbackend = \"local\"\n"
    )
}

fn text_of(r: &CallToolResult) -> String {
    r.content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("")
}

async fn explore(env: &Env, question: &str) -> CallToolResult {
    let client = env.mcp().await;
    let tools: Vec<String> = client
        .peer()
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    assert!(tools.iter().any(|t| t == "local_explore"), "{tools:?}");
    let mut args = serde_json::Map::new();
    args.insert("question".into(), json!(question));
    let result = client
        .call_tool(CallToolRequestParams::new("local_explore").with_arguments(args))
        .await
        .unwrap();
    client.cancel().await.unwrap();
    result
}

/// The `local_explore` traces `turbid traces --json` lists.
async fn explore_traces(env: &Env) -> Vec<Value> {
    let out = env
        .output(&["traces", "--json", "--origin", "local_explore"])
        .await;
    assert!(
        out.status.success(),
        "traces failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    rows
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
    // Second step: the request carries the grep result, so the model answers.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("tool_result"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_2",
            "type": "message",
            "role": "assistant",
            "model": "qwen3:8b",
            "content": [{"type": "text", "text": "Answer: widgets are configured in src/lib.rs:1."}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 200, "output_tokens": 20}
        })))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    // First step: the model asks to grep.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "qwen3:8b",
            "content": [{
                "type": "tool_use",
                "id": "toolu_1",
                "name": "grep",
                "input": {"pattern": "configure_widgets"}
            }],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 100, "output_tokens": 10}
        })))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn local_explore_runs_through_daemon_and_mcp_and_is_traced() {
    let server = fake_ollama().await;
    let env = Env::new(&config(&server.uri(), "qwen3:8b"));
    let daemon = env.daemon().await;

    let result = explore(&env, "Where are widgets configured?").await;
    let answer = text_of(&result);
    assert_ne!(result.is_error, Some(true), "{answer}");
    assert!(answer.contains("src/lib.rs:1"), "{answer}");
    assert!(answer.contains("local:local, 2 steps"), "{answer}");

    // The grep tool really ran in the sandbox: its output reached the second request.
    let requests = server.received_requests().await.unwrap();
    let second = requests
        .iter()
        .filter(|r| r.url.path() == "/v1/messages")
        .nth(1)
        .unwrap();
    let body = String::from_utf8_lossy(&second.body);
    assert!(
        body.contains(r"src/lib.rs:\n  1: pub fn configure_widgets"),
        "{body}"
    );

    let traces = explore_traces(&env).await;
    assert_eq!(traces.len(), 2, "{traces:#?}");
    for t in &traces {
        assert_eq!(t["origin"], "local_explore", "{t}");
        assert_eq!(t["verdict"], "ok", "{t}");
    }

    env.stop_daemon(daemon).await;
}

/// A fake Ollama whose `/v1/messages` always answers `answer`.
async fn answering_ollama(answer: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "m",
            "content": [{"type": "text", "text": answer}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .mount(&server)
        .await;
    server
}

async fn call(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tool: &str,
    args: Value,
) -> CallToolResult {
    let Value::Object(args) = args else {
        panic!("arguments must be an object")
    };
    client
        .call_tool(CallToolRequestParams::new(tool.to_owned()).with_arguments(args))
        .await
        .unwrap()
}

#[tokio::test]
async fn repo_backends_work_when_the_daemon_started_elsewhere() {
    let server = answering_ollama("from the repo backend").await;
    let env = Env::new("[features]\nvault = false\ngpu_scheduler = false\n");
    std::fs::write(
        env.repo().join(".turbid.toml"),
        format!(
            "[backends.rb]\nkind = \"ollama\"\nurl = \"{}\"\nmodel = \"m\"\n",
            server.uri()
        ),
    )
    .unwrap();
    let out = env.output(&["trust"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let elsewhere = env.dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let daemon = env.daemon_in(&elsewhere).await;

    // From a subdirectory of the repo: the repo root is found and its backend used.
    let client = env.mcp_in(&env.repo().join("src")).await;
    let r = call(&client, "local_ask", json!({"prompt": "hello?"})).await;
    let t = text_of(&r);
    assert_ne!(r.is_error, Some(true), "{t}");
    assert!(t.contains("from the repo backend"), "{t}");
    // Reading a file at the repo root works from the subdirectory too.
    std::fs::write(env.repo().join("README.md"), "# readme\n").unwrap();
    let r = call(&client, "local_summarize", json!({"path": "README.md"})).await;
    assert_ne!(r.is_error, Some(true), "{}", text_of(&r));
    client.cancel().await.unwrap();

    env.stop_daemon(daemon).await;
}

#[tokio::test]
async fn live_pause_reaches_the_mcp_tools() {
    let server = answering_ollama("local answer").await;
    let env = Env::new(&config(&server.uri(), "m"));
    let daemon = env.daemon().await;
    let client = env.mcp().await;

    let out = env
        .output(&["feature", "local_agents", "off", "--session-only"])
        .await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for (tool, args) in [
        ("local_ask", json!({"prompt": "hi"})),
        ("local_explore", json!({"question": "where?"})),
    ] {
        let r = call(&client, tool, args).await;
        let t = text_of(&r);
        assert_eq!(r.is_error, Some(true), "{tool}: {t}");
        assert!(t.contains("do this step yourself"), "{tool}: {t}");
    }
    assert_eq!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/v1/messages")
            .count(),
        0
    );

    let out = env
        .output(&["feature", "local_agents", "on", "--session-only"])
        .await;
    assert!(out.status.success());
    let r = call(&client, "local_ask", json!({"prompt": "hi"})).await;
    let t = text_of(&r);
    assert_ne!(r.is_error, Some(true), "{t}");
    assert!(t.contains("local answer"), "{t}");
    client.cancel().await.unwrap();

    env.stop_daemon(daemon).await;
}

/// Copies `daemon.log` and `turbid traces --json` into `$TURBID_E2E_ARTIFACTS` (when set) on
/// drop, so CI can upload them after a failure. Drop it while the daemon still runs.
struct Artifacts<'a>(&'a Env);

impl Drop for Artifacts<'_> {
    fn drop(&mut self) {
        let Some(dir) = std::env::var_os("TURBID_E2E_ARTIFACTS").map(PathBuf::from) else {
            return;
        };
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::copy(self.0.dir.path().join("daemon.log"), dir.join("daemon.log"));
        if let Ok(out) = self.0.cmd(&["traces", "--json"]).output() {
            let _ = std::fs::write(dir.join("traces.json"), &out.stdout);
            let _ = std::fs::write(dir.join("traces.stderr"), &out.stderr);
        }
    }
}

/// The real-model flow: `turbid daemon` in front of a real Ollama, `turbid mcp` over stdio,
/// then `local_ask` and `local_explore`, and their traces. A tiny model's answers are judged
/// by structure only (non-empty text, the agent footer, one trace per model call), except that
/// `local_explore` must run at least one tool and leave no tool-call markup in its answer; a
/// protocol or transport error fails the test. Run it as
/// `TURBID_E2E_OLLAMA=http://127.0.0.1:11434 TURBID_E2E_MODEL=qwen3:0.6b cargo test -p turbid-cli --test e2e -- --ignored`.
#[tokio::test]
#[ignore = "needs a real Ollama at TURBID_E2E_OLLAMA"]
async fn local_tools_against_a_real_ollama() {
    let url = std::env::var("TURBID_E2E_OLLAMA").expect("set TURBID_E2E_OLLAMA to an Ollama URL");
    let model = std::env::var("TURBID_E2E_MODEL").expect("set TURBID_E2E_MODEL to a model name");
    let env = Env::new(&config(&url, &model));
    let daemon = env.daemon().await;
    let artifacts = Artifacts(&env);

    // The daemon sees the real server as a healthy backend.
    let status = ControlClient::connect(env.paths().control_socket(), "e2e")
        .await
        .unwrap()
        .status()
        .await
        .unwrap();
    assert!(
        status.backends.iter().any(|b| b.name == "local"),
        "{status:?}"
    );

    let client = env.mcp().await;
    let tools: Vec<String> = client
        .peer()
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    for tool in ["local_ask", "local_explore"] {
        assert!(tools.iter().any(|t| t == tool), "{tool} missing: {tools:?}");
    }

    // `call` unwraps the MCP result, so a protocol error fails here.
    let r = call(
        &client,
        "local_ask",
        json!({"prompt": "Reply with one short sentence: what is 2 + 2? /no_think"}),
    )
    .await;
    let answer = text_of(&r);
    eprintln!("local_ask answer:\n{answer}");
    assert_ne!(r.is_error, Some(true), "local_ask failed: {answer}");
    assert!(!answer.trim().is_empty(), "local_ask returned no text");

    let r = call(
        &client,
        "local_explore",
        json!({"question": "Which function does src/lib.rs define? /no_think"}),
    )
    .await;
    let answer = text_of(&r);
    eprintln!("local_explore answer:\n{answer}");
    assert_ne!(r.is_error, Some(true), "local_explore failed: {answer}");
    assert!(!answer.trim().is_empty(), "local_explore returned no text");
    let footer = answer
        .lines()
        .rev()
        .find(|l| l.starts_with("— local:local, "))
        .unwrap_or_else(|| panic!("no agent footer: {answer}"));
    // The agent must have run at least one tool (a `tool_use` block or a call repaired from
    // text), so it took at least two steps; the answer's wording is not judged.
    let steps: u32 = footer
        .strip_prefix("— local:local, ")
        .and_then(|rest| rest.split(" steps").next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no step count in footer: {footer}"));
    assert!(steps >= 2, "local_explore ran no tool: {answer}");
    for markup in ["<tools>", "<tool_call>"] {
        assert!(
            !answer.contains(markup),
            "tool call markup left in the answer: {answer}"
        );
    }
    client.cancel().await.unwrap();

    for origin in ["local_ask", "local_explore"] {
        let out = env.output(&["traces", "--json", "--origin", origin]).await;
        assert!(
            out.status.success(),
            "traces failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!rows.is_empty(), "no {origin} traces");
        for t in &rows {
            assert_eq!(t["origin"], origin, "{t}");
            assert_eq!(t["target"], "local:local", "{t}");
            assert!(t["verdict"].is_string(), "{t}");
        }
    }

    drop(artifacts);
    env.stop_daemon(daemon).await;
}

/// Runs `turbid hook stop` for `session` in the repo with the gates on; its parsed answer.
async fn gates_stop(env: &Env, session: &str) -> Value {
    let mut cmd = env.cmd(&["hook", "stop"]);
    cmd.env("TURBID_GATES", "1")
        .env_remove("TURBID_TASK")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let input = json!({"session_id": session, "cwd": env.repo(), "hook_event_name": "Stop"});
    let out = tokio::task::spawn_blocking(move || {
        use std::io::Write as _;
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    if stdout.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&stdout).unwrap()
    }
}

/// The repo as a git repo with one commit, and the programs the gates run on `PATH`.
fn gates_repo(env: &Env) {
    for tool in ["git", "sh", "nice", "kill"] {
        let found = ["/usr/bin", "/bin"]
            .iter()
            .map(|d| std::path::Path::new(d).join(tool))
            .find(|p| p.is_file())
            .unwrap();
        std::os::unix::fs::symlink(found, env.bin().join(tool)).unwrap();
    }
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "init",
        ],
    ] {
        let ok = Command::new("git")
            .args(args)
            .current_dir(env.repo())
            .env("HOME", env.home())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_local_reviewer_blocks_on_what_it_names_and_passes_on_nothing() {
    // Starts with "No", and still names a line: a finding.
    let names = "No caller uses `unused` (src/lib.rs:2): delete it.";
    let server = answering_ollama(names).await;
    let env = Env::new(&format!(
        "{}\n[gates]\nreviewer = \"local\"\n",
        config(&server.uri(), "m")
    ));
    gates_repo(&env);
    let daemon = env.daemon().await;
    std::fs::write(
        env.repo().join("src/lib.rs"),
        "pub fn configure_widgets() {}\npub fn unused() {}\n",
    )
    .unwrap();

    let out = gates_stop(&env, "s1").await;
    assert_eq!(out["decision"], "block", "{out}");
    let reason = out["reason"].as_str().unwrap();
    assert!(
        reason.contains("local reviewer") && reason.contains(names),
        "{reason}"
    );
    // The model was asked the question about this diff.
    let requests = server.received_requests().await.unwrap();
    let asked = requests
        .iter()
        .filter(|r| r.url.path() == "/v1/messages")
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .find(|b| b.contains("What can be deleted"))
        .expect("the reviewer was not asked");
    assert!(asked.contains("pub fn unused"), "{asked}");

    // An answer that names no line passes.
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_2", "type": "message", "role": "assistant", "model": "m",
            "content": [{"type": "text", "text": "Nothing here can go without breaking a test."}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .mount(&server)
        .await;
    let out = gates_stop(&env, "s2").await;
    assert_ne!(out["decision"], "block", "{out}");

    env.stop_daemon(daemon).await;
}
