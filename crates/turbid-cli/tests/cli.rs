//! End-to-end tests of the `turbid` binary. Every test runs the built binary with
//! `TURBID_HOME`, `HOME` and `XDG_CONFIG_HOME` inside a temp dir and `PATH` limited to a temp
//! `bin` folder, so nothing touches the real `~/.claude`, `~/.config`, systemd or a GPU.
//! Daemons started here are killed when their guard drops.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
use common::system_tool;

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use turbid_core::client::ControlClient;
use turbid_core::paths::Paths;
use turbid_core::protocol::{TraceRecord, Verdict};
use turbid_core::types::RequestClass;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Ends a process by its pid; Git's `kill` knows only its own programs.
const KILL: &str = if cfg!(windows) {
    "taskkill //F //PID"
} else {
    "kill -9"
};
const BIN: &str = env!("CARGO_BIN_EXE_turbid");

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in [env.home(), env.work(), env.bin(), env.turbid_home()] {
            std::fs::create_dir_all(d).unwrap();
        }
        env
    }
    fn turbid_home(&self) -> PathBuf {
        self.dir.path().join("t")
    }
    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }
    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }
    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }
    fn paths(&self) -> Paths {
        Paths::under(self.turbid_home())
    }
    fn user_config(&self) -> PathBuf {
        self.paths().user_config()
    }
    fn write_user_config(&self, text: &str) {
        let p = self.user_config();
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    /// A config with no network-dependent features.
    fn quiet_config(&self) {
        self.write_user_config("[features]\nvault = false\ngpu_scheduler = false\n");
    }
    /// Writes an executable shell script into the private `bin` folder on PATH.
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let p = self.bin().join(name);
        common::script(&p, &format!("#!/bin/sh\n{body}\n"))
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .current_dir(self.work())
            .env("TURBID_HOME", self.turbid_home())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("PATH", common::path_with(&self.bin()))
            .env("NO_COLOR", "1")
            .env_remove("RUST_LOG")
            .env_remove("TURBID_CLAUDE_BIN")
            .env_remove("OLLAMA_NUM_PARALLEL")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CLAUDE_CODE_PLUGIN_CACHE_DIR")
            .stdin(Stdio::null());
        c
    }
    fn run(&self, args: &[&str]) -> Out {
        Out(self.cmd(args).output().unwrap())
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
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if ControlClient::connect(socket.clone(), "test").await.is_ok() {
                return guard;
            }
            assert!(Instant::now() < deadline, "daemon did not start");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    async fn client(&self) -> ControlClient {
        ControlClient::connect(self.paths().control_socket(), "test")
            .await
            .unwrap()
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

struct Out(Output);

impl Out {
    fn code(&self) -> i32 {
        self.0.status.code().unwrap_or(-1)
    }
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.0.stdout).into_owned()
    }
    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.0.stderr).into_owned()
    }
    fn ok(&self) -> String {
        assert_eq!(
            self.code(),
            0,
            "stdout:\n{}\nstderr:\n{}",
            self.stdout(),
            self.stderr()
        );
        self.stdout()
    }
}

/// Runs a blocking command from async tests without stalling the runtime.
async fn run_async(mut cmd: Command) -> Out {
    tokio::task::spawn_blocking(move || Out(cmd.output().unwrap()))
        .await
        .unwrap()
}

// ---- help and global behaviour ----

#[test]
fn help_lists_every_command() {
    let env = Env::new();
    let out = env.run(&["--help"]).ok();
    for cmd in [
        "run",
        "init",
        "doctor",
        "config",
        "feature",
        "trust",
        "untrust",
        "traces",
        "statusline",
        "daemon",
        "mcp",
    ] {
        assert!(
            out.contains(&format!("  {cmd} ")),
            "{cmd} missing in:\n{out}"
        );
    }
    assert!(out.contains("--verbose"));
}

// ---- config ----

#[test]
fn config_check_passes_a_good_config() {
    let env = Env::new();
    env.write_user_config(
        "[backends.qwen]\nkind = \"ollama\"\nurl = \"http://127.0.0.1:11434\"\n\
         [agents.explore]\nbackend = \"qwen\"\n",
    );
    let out = env.run(&["config", "check"]).ok();
    assert!(out.contains("ok"), "{out}");
    assert!(out.contains("config.toml"), "{out}");
}

#[test]
fn config_check_fails_on_problems() {
    let env = Env::new();
    env.write_user_config("[agents.explore]\nbackend = \"spark2\"\nmax_steps = 99\n");
    let out = env.run(&["config", "check"]);
    assert_eq!(out.code(), 1);
    let text = out.stdout();
    assert!(
        text.contains("agents.explore.backend: unknown backend \"spark2\""),
        "{text}"
    );
    assert!(text.contains("agents.explore.max_steps"), "{text}");
    assert!(out.stderr().contains("2 problems"), "{}", out.stderr());
}

#[test]
fn config_check_fails_on_syntax_and_unknown_keys() {
    let env = Env::new();
    env.write_user_config("[features\n");
    let out = env.run(&["config", "check"]);
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("config.toml"), "{}", out.stderr());

    env.write_user_config("[features]\nwarp_drive = true\n");
    let out = env.run(&["config", "check"]);
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("warp_drive"), "{}", out.stderr());
}

#[test]
fn config_check_accepts_explicit_files() {
    let env = Env::new();
    let good = env.work().join("good.toml");
    std::fs::write(&good, "mode = \"pin\"\n").unwrap();
    let bad = env.work().join("bad.toml");
    std::fs::write(&bad, "[[routes]]\nmatch = {}\nto = [\"local:nope\"]\n").unwrap();
    env.run(&["config", "check", good.to_str().unwrap()]).ok();
    let out = env.run(&[
        "config",
        "check",
        good.to_str().unwrap(),
        bad.to_str().unwrap(),
    ]);
    assert_eq!(out.code(), 1);
    assert!(out.stdout().contains("routes[0].to[0]"), "{}", out.stdout());
}

#[test]
fn config_explain_shows_layers() {
    let env = Env::new();
    env.write_user_config("[features]\nvault = false\n");
    std::fs::write(env.work().join(".turbid.toml"), "mode = \"pin\"\n").unwrap();
    let out = env.run(&["config", "explain"]).ok();
    let line = |key: &str| {
        out.lines()
            .find(|l| l.starts_with(&format!("{key} ")))
            .unwrap_or_else(|| panic!("{key} missing in:\n{out}"))
            .to_owned()
    };
    assert!(line("features.vault").contains("false"));
    assert!(line("features.vault").ends_with("user"));
    assert!(line("mode").contains("\"pin\""));
    assert!(line("mode").ends_with("repo"));
    assert!(line("features.local_agents").ends_with("default"));
    assert!(out.contains("untrusted"), "{out}");
}

#[test]
fn config_schema_prints_json_schema() {
    let env = Env::new();
    let out = env.run(&["config", "schema"]).ok();
    let schema: Value = serde_json::from_str(&out).unwrap();
    assert!(schema["$schema"].as_str().unwrap().contains("json-schema"));
    assert!(schema["properties"]["features"].is_object());
}

// ---- feature ----

#[test]
fn feature_list_shows_values_and_layers() {
    let env = Env::new();
    env.write_user_config("[features]\nvault = false\n");
    let out = env.run(&["feature", "list"]).ok();
    let vault = out.lines().find(|l| l.contains("vault")).unwrap();
    assert!(vault.contains("off") && vault.contains("user"), "{vault}");
    let agents = out.lines().find(|l| l.contains("local_agents")).unwrap();
    assert!(
        agents.contains("on") && agents.contains("default"),
        "{agents}"
    );
    assert_eq!(env.run(&["feature"]).ok(), out);
}

#[test]
fn feature_off_edits_the_file_keeping_comments() {
    let env = Env::new();
    env.write_user_config(
        "# my notes\nmode = \"auto\" # inline\n\n[features]\n# keep this too\ngpu_scheduler = false\n",
    );
    let out = env.run(&["feature", "vault", "off"]).ok();
    assert!(out.contains("vault"), "{out}");
    let text = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(text.contains("# my notes"), "{text}");
    assert!(text.contains("mode = \"auto\" # inline"), "{text}");
    assert!(text.contains("# keep this too"), "{text}");
    assert!(text.contains("gpu_scheduler = false"), "{text}");
    assert!(text.contains("vault = false"), "{text}");
    // And the result is still a valid config.
    env.run(&["config", "check"]).ok();
}

#[test]
fn feature_creates_the_user_config_when_missing() {
    let env = Env::new();
    env.run(&["feature", "tuner", "off"]).ok();
    let text = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(
        text.contains("[features]") && text.contains("tuner = false"),
        "{text}"
    );
}

#[test]
fn feature_rejects_unknown_names_and_states() {
    let env = Env::new();
    let out = env.run(&["feature", "warp_drive", "on"]);
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("warp_drive"), "{}", out.stderr());
    let out = env.run(&["feature", "vault", "maybe"]);
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("on or off"), "{}", out.stderr());
    let out = env.run(&["feature", "self_repair", "scheduled"]);
    assert_eq!(out.code(), 0, "{}", out.stderr());
    let text = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(text.contains("self_repair = \"scheduled\""), "{text}");
    assert!(!env.user_config().with_extension("toml.tmp").exists());
}

#[test]
fn feature_session_only_needs_a_daemon() {
    let env = Env::new();
    let out = env.run(&["feature", "vault", "off", "--session-only"]);
    assert_eq!(out.code(), 1);
    assert!(
        out.stderr().contains("no turbid daemon"),
        "{}",
        out.stderr()
    );
    assert!(!env.user_config().exists());
}

#[tokio::test]
async fn feature_is_set_live_when_a_daemon_answers() {
    let env = Env::new();
    env.write_user_config("[features]\ngpu_scheduler = false\nvault = true\n");
    let _daemon = env.daemon().await;
    assert!(env.client().await.status().await.unwrap().features.vault);

    let out = run_async(env.cmd(&["feature", "vault", "off"])).await;
    assert!(out.ok().contains("live"), "{}", out.stdout());
    assert!(!env.client().await.status().await.unwrap().features.vault);
    let text = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(text.contains("vault = false"), "{text}");

    let before = std::fs::read_to_string(env.user_config()).unwrap();
    let out = run_async(env.cmd(&["feature", "vault", "on", "--session-only"])).await;
    out.ok();
    assert!(env.client().await.status().await.unwrap().features.vault);
    assert_eq!(std::fs::read_to_string(env.user_config()).unwrap(), before);
}

// ---- trust ----

#[test]
fn trust_and_untrust_a_repo() {
    let env = Env::new();
    let repo = env.work().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let file = repo.join(".turbid.toml");
    std::fs::write(&file, "tools = [\"./tools\"]\n").unwrap();
    let store = turbid_core::trust::TrustStore::new(&env.paths().trust_store());

    // From a subdirectory, with no argument: finds the file upwards.
    let out = env.cmd(&["trust"]).current_dir(repo.join("src")).output();
    let out = Out(out.unwrap());
    assert!(out.ok().contains(".turbid.toml"), "{}", out.stdout());
    assert!(store.is_trusted(&file).unwrap());

    let out = env.run(&["untrust", repo.to_str().unwrap()]);
    out.ok();
    assert!(!store.is_trusted(&file).unwrap());

    // A file path works too.
    env.run(&["trust", file.to_str().unwrap()]).ok();
    assert!(store.is_trusted(&file).unwrap());
}

#[test]
fn trust_without_a_repo_file_fails() {
    let env = Env::new();
    let out = env.run(&["trust"]);
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains(".turbid.toml"), "{}", out.stderr());
}

// ---- statusline ----

#[test]
fn statusline_without_daemon() {
    let env = Env::new();
    let mut child = env
        .cmd(&["statusline"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(br#"{"session_id":"x"}"#).unwrap();
    }
    let out = Out(child.wait_with_output().unwrap());
    assert_eq!(out.ok(), "turbid: no daemon\n");
}

#[tokio::test]
async fn statusline_with_daemon_reports_today() {
    let env = Env::new();
    env.quiet_config();
    insert_traces(&env, &sample_traces());
    let _daemon = env.daemon().await;
    let out = run_async(env.cmd(&["statusline"])).await;
    let line = out.ok();
    assert!(line.starts_with("turbid ● "), "{line}");
    assert!(line.contains("local today"), "{line}");
    assert!(line.contains("saved"), "{line}");
    assert_eq!(line.lines().count(), 1);
}

// ---- traces and daemon ----

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn trace(id: &str, age_ms: i64, origin: &str, target: &str, verdict: Verdict) -> TraceRecord {
    TraceRecord {
        id: id.into(),
        ts_ms: now_ms() - age_ms,
        session: None,
        class: RequestClass::Mcp,
        agent_type: None,
        origin: Some(origin.into()),
        target: target.into(),
        rule: None,
        reason: format!("requested by {origin}"),
        tokens_in: 1200,
        tokens_out: 300,
        ttft_ms: None,
        duration_ms: 850,
        verdict,
        detail: None,
        escalated_to: None,
        cost_avoided_usd: 0.0081,
        guard: None,
        signals: Default::default(),
    }
}

fn sample_traces() -> Vec<TraceRecord> {
    vec![
        trace("t1", 1_000, "local_explore", "local:qwen", Verdict::Ok),
        trace("t2", 2_000, "local_review", "local:qwen", Verdict::Failed),
        trace("t3", 3_000, "local_explore", "local:spark", Verdict::Ok),
        trace(
            "t4",
            3 * 86_400_000,
            "local_explore",
            "local:qwen",
            Verdict::Ok,
        ),
    ]
}

fn insert_traces(env: &Env, traces: &[TraceRecord]) {
    let paths = env.paths();
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    let store = turbid_core::trace::TraceStore::open(&paths.traces_db()).unwrap();
    for t in traces {
        store.insert(t).unwrap();
    }
}

fn ids(out: &str) -> Vec<String> {
    let v: Vec<Value> = serde_json::from_str(out).unwrap();
    v.iter()
        .map(|t| t["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn traces_filters_client_side() {
    let env = Env::new();
    env.quiet_config();
    // Taken now: the commands before its use take longer than this on a busy machine.
    let since = (now_ms() - 1_500).to_string();
    insert_traces(&env, &sample_traces());
    let _daemon = env.daemon().await;

    let all = run_async(env.cmd(&["traces", "--json"])).await.ok();
    assert_eq!(ids(&all), ["t1", "t2", "t3", "t4"]);
    let q = |args: &'static [&'static str]| {
        let mut full = vec!["traces", "--json"];
        full.extend_from_slice(args);
        run_async(env.cmd(&full))
    };
    assert_eq!(
        ids(&q(&["--origin", "local_explore"]).await.ok()),
        ["t1", "t3", "t4"]
    );
    assert_eq!(ids(&q(&["--target", "local:spark"]).await.ok()), ["t3"]);
    assert_eq!(ids(&q(&["--verdict", "failed"]).await.ok()), ["t2"]);
    assert_eq!(ids(&q(&["--since", "1h"]).await.ok()), ["t1", "t2", "t3"]);
    assert_eq!(
        ids(&q(&["--since", "4d", "--limit", "2"]).await.ok()),
        ["t1", "t2"]
    );
    let mut cmd = env.cmd(&["traces", "--json", "--since", &since]);
    cmd.stdin(Stdio::null());
    assert_eq!(ids(&run_async(cmd).await.ok()), ["t1"]);

    let table = run_async(env.cmd(&["traces"])).await.ok();
    assert!(table.lines().next().unwrap().contains("ORIGIN"), "{table}");
    assert!(
        table.contains("local_review") && table.contains("failed"),
        "{table}"
    );

    let bad = run_async(env.cmd(&["traces", "--since", "yesterday"])).await;
    assert_eq!(bad.code(), 2, "{}", bad.stderr());
    let bad = run_async(env.cmd(&["traces", "--verdict", "great"])).await;
    assert_eq!(bad.code(), 2, "{}", bad.stderr());
}

#[test]
fn traces_without_daemon_fails_clearly() {
    let env = Env::new();
    let out = env.run(&["traces"]);
    assert_eq!(out.code(), 1);
    assert!(
        out.stderr().contains("no turbid daemon"),
        "{}",
        out.stderr()
    );
    assert_eq!(out.stderr().lines().count(), 1, "{}", out.stderr());
}

#[tokio::test]
async fn daemon_status_and_stop() {
    let env = Env::new();
    env.quiet_config();
    let mut daemon = env.daemon().await;
    let out = run_async(env.cmd(&["daemon", "status"])).await.ok();
    assert!(out.contains("running"), "{out}");
    let json = run_async(env.cmd(&["daemon", "status", "--json"]))
        .await
        .ok();
    let v: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["mode"], "auto");

    let out = run_async(env.cmd(&["daemon", "stop"])).await.ok();
    assert!(out.contains("stopped"), "{out}");
    let status = tokio::task::spawn_blocking(move || {
        let s = daemon.child.wait().unwrap();
        (s, daemon)
    })
    .await
    .unwrap()
    .0;
    assert!(status.success());

    let out = run_async(env.cmd(&["daemon", "status"])).await;
    assert_eq!(out.code(), 1);
    assert!(out.stdout().contains("not running"), "{}", out.stdout());
    let out = run_async(env.cmd(&["daemon", "stop"])).await.ok();
    assert!(out.contains("not running"), "{out}");
}

#[tokio::test]
async fn daemon_stop_waits_until_the_daemon_has_exited() {
    use turbid_core::protocol::{InferRequest, Inference as _};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({
                    "id": "m", "type": "message", "role": "assistant", "model": "m",
                    "content": [{"type": "text", "text": "slow"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 1, "output_tokens": 1}
                }))
                .set_delay(Duration::from_millis(2000)),
        )
        .mount(&server)
        .await;
    let env = Env::new();
    env.write_user_config(&format!(
        "[features]\nvault = false\ngpu_scheduler = false\n\n\
         [backends.slow]\nkind = \"ollama\"\nurl = \"{}\"\nmodel = \"m\"\n",
        server.uri()
    ));
    let mut daemon = env.daemon().await;
    let client = env.client().await;
    let inflight = tokio::spawn(async move {
        client
            .infer(InferRequest {
                backend: "slow".into(),
                priority: turbid_core::types::Priority::Interactive,
                class: RequestClass::Mcp,
                session: None,
                origin: None,
                repo_dir: None,
                body: json!({"messages": [{"role": "user", "content": "hi"}], "max_tokens": 5}),
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let out = run_async(env.cmd(&["daemon", "stop"])).await.ok();
    assert!(out.contains("stopped"), "{out}");
    // Allow for process teardown after the socket is gone, far less than the 1.7 s of
    // in-flight work left when `stop` was sent.
    let mut exited = None;
    for _ in 0..10 {
        exited = daemon.child.try_wait().unwrap();
        if exited.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        exited.is_some(),
        "`daemon stop` said stopped while the daemon was still running"
    );
    assert!(!env.paths().control_socket().exists());
    inflight.await.unwrap().unwrap();
}

// ---- run ----

#[test]
fn run_dry_run_prints_argv_and_files() {
    let env = Env::new();
    env.quiet_config();
    let claude = env.script("claude", "exit 0");
    let out = env.run(&["run", "--dry-run", "--", "--version"]).ok();
    let runtime = env.paths().runtime_dir;
    let first = out.lines().next().unwrap();
    // Each launch has its own files: `mcp-<id>.json` and `settings-<id>.json`.
    let words: Vec<&str> = first.split(' ').collect();
    assert_eq!(words[0], common::printed(&claude), "{out}");
    assert_eq!(words[1], "--mcp-config", "{out}");
    assert_eq!(words[3], "--settings", "{out}");
    assert_eq!(words[5], "--append-system-prompt", "{out}");
    let mcp = std::path::PathBuf::from(words[2].trim_matches('\''));
    let settings = std::path::PathBuf::from(words[4].trim_matches('\''));
    for (p, prefix) in [(&mcp, "mcp-"), (&settings, "settings-")] {
        assert_eq!(p.parent(), Some(runtime.as_path()), "{out}");
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(prefix) && name.ends_with(".json"), "{out}");
    }
    assert!(
        out.contains("Delegating to local models with turbid"),
        "{out}"
    );
    assert!(
        !out.contains("name: turbid-delegate"),
        "frontmatter kept:\n{out}"
    );
    // The bundled plugin's --plugin-dir sits between the skill and claude's own arguments.
    let plugin_dir = env.paths().data_dir.join("claude-plugin");
    assert!(
        out.contains(&format!(
            "' --plugin-dir {} --version\n",
            common::printed(&plugin_dir)
        )),
        "{out}"
    );
    assert!(!plugin_dir.exists());
    // Generated files are shown, not written.
    assert!(out.contains(&format!("{}:", mcp.display())), "{out}");
    assert!(out.contains("\"mcpServers\""), "{out}");
    assert!(out.contains("\"statusLine\""), "{out}");
    assert!(!mcp.exists() && !settings.exists());
    assert!(!env.paths().control_socket().exists());
}

#[test]
fn run_claude_ui_dry_run_matches_run() {
    let env = Env::new();
    env.quiet_config();
    env.script("claude", "exit 0");
    let plain = env.run(&["run", "--dry-run", "--", "--version"]).ok();
    let ui = env
        .run(&["run", "--claude-ui", "--dry-run", "--", "--version"])
        .ok();
    // The launch files carry a fresh id each time.
    let ids = |s: &str| {
        let mut out = s.replace('\\', "/");
        for prefix in ["/mcp-", "/settings-"] {
            let mut from = 0;
            while let Some(at) = out[from..].find(prefix) {
                let start = from + at + prefix.len();
                let id = out.get(start..start + 32).unwrap_or("");
                if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    out.replace_range(start..start + 32, "<id>");
                }
                from = start;
            }
        }
        out
    };
    assert_eq!(ids(&plain), ids(&ui));
    // Off a terminal the chat steps aside, so neither names the headless flags.
    assert!(!plain.contains("turbid chat:"), "{plain}");
}

#[test]
fn run_dry_run_skips_the_skill_without_local_agents() {
    let env = Env::new();
    env.write_user_config("[features]\nlocal_agents = false\nvault = false\n");
    env.script("claude", "exit 0");
    let out = env.run(&["run", "--dry-run", "--", "-p", "hi there"]).ok();
    let first = out.lines().next().unwrap();
    assert!(!first.contains("--append-system-prompt"), "{first}");
    assert!(first.ends_with(" -p 'hi there'"), "{first}");
}

#[test]
fn run_honours_turbid_claude_bin_and_reports_a_missing_claude() {
    let env = Env::new();
    env.quiet_config();
    let out = env.run(&["run", "--dry-run"]);
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("claude"), "{}", out.stderr());
    assert!(
        out.stderr().contains("TURBID_CLAUDE_BIN"),
        "{}",
        out.stderr()
    );

    let other = env.dir.path().join("my-claude");
    std::fs::write(&other, "").unwrap();
    let out = Out(env
        .cmd(&["run", "--dry-run"])
        .env("TURBID_CLAUDE_BIN", &other)
        .output()
        .unwrap());
    assert!(out.ok().starts_with(&common::printed(&other)));

    let out = Out(env
        .cmd(&["run", "--dry-run"])
        .env("TURBID_CLAUDE_BIN", env.dir.path().join("missing"))
        .output()
        .unwrap());
    assert_eq!(out.code(), 1);
    assert!(
        out.stderr().contains("TURBID_CLAUDE_BIN"),
        "{}",
        out.stderr()
    );
}

#[tokio::test]
async fn run_uses_a_running_daemon_and_propagates_the_exit_code() {
    let env = Env::new();
    env.quiet_config();
    let _daemon = env.daemon().await;
    let argv_file = env.dir.path().join("argv");
    // The launch files are removed once claude exits: keep copies (with shell builtins
    // only, as PATH holds just the test's bin folder).
    let copies = env.dir.path().join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    env.script(
        "claude",
        &format!(
            "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\n\
             copy() {{ while IFS= read -r l || [ -n \"$l\" ]; do printf '%s\\n' \"$l\"; done < \"$1\" > \"$2\"; }}\n\
             copy \"$2\" '{c}/mcp'\ncopy \"$4\" '{c}/settings'\nexit 7",
            argv_file.display(),
            c = copies.display()
        ),
    );
    let out = run_async(env.cmd(&["run", "--", "--resume", "abc"])).await;
    assert_eq!(out.code(), 7, "{}", out.stderr());
    let argv = std::fs::read_to_string(&argv_file).unwrap();
    let lines: Vec<&str> = argv.lines().collect();
    assert_eq!(lines[0], "--mcp-config");
    assert!(
        !std::path::Path::new(lines[1]).exists(),
        "launch files are removed"
    );
    let mcp: Value =
        serde_json::from_str(&std::fs::read_to_string(copies.join("mcp")).unwrap()).unwrap();
    assert_eq!(
        mcp,
        json!({"mcpServers": {"turbid": {"command": BIN, "args": ["mcp"]}}})
    );
    assert_eq!(lines[2], "--settings");
    let settings: Value =
        serde_json::from_str(&std::fs::read_to_string(copies.join("settings")).unwrap()).unwrap();
    assert_eq!(
        settings,
        json!({"statusLine": {"type": "command", "command": format!("{} statusline", common::sh_path(Path::new(BIN)))}})
    );
    assert_eq!(lines[4], "--append-system-prompt");
    assert_eq!(&lines[lines.len() - 2..], ["--resume", "abc"]);
}

/// Stops whatever daemon answers in `env` when dropped (for daemons `turbid run` starts).
struct StopDaemon<'a>(&'a Env);

impl Drop for StopDaemon<'_> {
    fn drop(&mut self) {
        let _ = self.0.cmd(&["daemon", "stop"]).output();
    }
}

#[tokio::test]
async fn run_starts_a_daemon_when_none_answers() {
    let env = Env::new();
    env.quiet_config();
    env.script("claude", "exit 0");
    let _stop = StopDaemon(&env);
    let out = run_async(env.cmd(&["run", "--", "-p", "hi"])).await;
    out.ok();
    // The daemon outlives the claude session and logs to <data_dir>/daemon.log.
    let status = env.client().await.status().await.unwrap();
    assert!(!status.daemon_version.is_empty());
    assert!(env.paths().data_dir.join("daemon.log").is_file());
    run_async(env.cmd(&["daemon", "stop"])).await.ok();
    assert!(
        ControlClient::connect(env.paths().control_socket(), "test")
            .await
            .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn run_never_runs_systemctl_with_socket_activation_off() {
    for (activation, expect_probe) in [(false, false), (true, true)] {
        let env = Env::new();
        env.write_user_config(&format!(
            "[features]\nvault = false\ngpu_scheduler = false\nsocket_activation = {activation}\n"
        ));
        let log = env.dir.path().join("systemctl.log");
        env.script(
            "systemctl",
            &format!("echo \"$@\" >> '{}'\nexit 3", log.display()),
        );
        env.script("claude", "exit 0");
        let _stop = StopDaemon(&env);
        let out = run_async(env.cmd(&["run", "--", "-p", "hi"])).await;
        out.ok();
        let logged = std::fs::read_to_string(&log).unwrap_or_default();
        if expect_probe {
            assert!(
                logged.contains("--user is-active"),
                "socket_activation on: expected an is-active probe, got {logged:?}"
            );
        } else {
            assert!(
                logged.is_empty(),
                "socket_activation off: systemctl ran with {logged:?}"
            );
        }
    }
}

fn panic_incidents(env: &Env) -> Vec<String> {
    let dir = env.paths().incidents_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .filter(|text| text.contains("\"panic\""))
        .collect()
}

#[tokio::test]
async fn concurrent_runs_do_not_supervise_a_daemon_they_do_not_own() {
    // Several rounds: the bind race needs both launches to find no daemon at once.
    for _ in 0..3 {
        let env = Env::new();
        env.quiet_config();
        env.script("claude", &format!("{} 2\nexit 4", system_tool("sleep")));
        let _stop = StopDaemon(&env);
        let a = run_async(env.cmd(&["run", "--", "-p", "a"]));
        let b = run_async(env.cmd(&["run", "--", "-p", "b"]));
        let (a, b) = tokio::join!(a, b);
        assert_eq!(a.code(), 4, "first run: {}", a.stderr());
        assert_eq!(b.code(), 4, "second run: {}", b.stderr());
        let incidents = panic_incidents(&env);
        assert!(
            incidents.is_empty(),
            "a run recorded a crash for a daemon it did not own: {incidents:?}"
        );
    }
}

#[tokio::test]
async fn daemon_status_json_reports_the_pid() {
    let env = Env::new();
    env.quiet_config();
    let daemon = env.daemon().await;
    let json = run_async(env.cmd(&["daemon", "status", "--json"]))
        .await
        .ok();
    let v: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["pid"], json!(daemon.child.id()), "{json}");
    let pidfile = env.paths().runtime_dir.join("turbid.pid");
    let mode = turbid_core::fsutil::mode_of(&std::fs::metadata(&pidfile).unwrap());
    assert!(mode.is_none_or(|m| m == 0o600));
    drop(daemon);
}

#[tokio::test]
async fn second_daemon_exits_with_the_already_running_code() {
    let env = Env::new();
    env.quiet_config();
    let daemon = env.daemon().await;
    let out = run_async(env.cmd(&["daemon"])).await;
    assert_eq!(out.code(), 3, "{}", out.stderr());
    assert!(
        out.stderr().contains("a turbid daemon is already running"),
        "{}",
        out.stderr()
    );
    // The loser leaves the winner's pid file alone.
    let json = run_async(env.cmd(&["daemon", "status", "--json"]))
        .await
        .ok();
    let v: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["pid"], json!(daemon.child.id()), "{json}");
    drop(daemon);
}

#[tokio::test]
async fn run_restarts_its_daemon_when_it_dies() {
    let env = Env::new();
    env.quiet_config();
    let sed = system_tool("sed");
    let sleep = system_tool("sleep");
    let pids = env.dir.path().join("pids");
    env.script(
        "claude",
        &format!(
            "pid_of() {{ '{BIN}' daemon status --json | {sed} -n 's/^  \"pid\": \\([0-9]*\\).*/\\1/p'; }}\n\
             old=$(pid_of)\n\
             [ -n \"$old\" ] || exit 90\n\
             {KILL} \"$old\"\n\
             i=0\n\
             while [ $i -lt 100 ]; do\n\
               new=$(pid_of)\n\
               if [ -n \"$new\" ] && [ \"$new\" != \"$old\" ]; then\n\
                 echo \"$old $new\" > '{}'\n\
                 exit 6\n\
               fi\n\
               {sleep} 0.1\n\
               i=$((i+1))\n\
             done\n\
             exit 91",
            pids.display()
        ),
    );
    let _stop = StopDaemon(&env);
    let out = run_async(env.cmd(&["run", "--", "-p", "hi"])).await;
    assert_eq!(out.code(), 6, "stderr: {}", out.stderr());
    let pids = std::fs::read_to_string(&pids).unwrap();
    assert_eq!(pids.split_whitespace().count(), 2, "{pids}");
    let incidents = panic_incidents(&env);
    assert_eq!(incidents.len(), 1, "{incidents:?}");
    assert!(incidents[0].contains("daemon exit"), "{}", incidents[0]);
}

#[tokio::test]
async fn run_leaves_the_user_claude_settings_untouched() {
    let env = Env::new();
    env.quiet_config();
    let settings = env.home().join(".claude").join("settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let original = b"{\n  \"model\": \"opus\",\n  \"statusLine\": {\"type\": \"command\", \"command\": \"mine\"}\n}  \n";
    std::fs::write(&settings, original).unwrap();
    env.script("claude", "exit 0");
    let _stop = StopDaemon(&env);
    run_async(env.cmd(&["run", "--", "-p", "hi"])).await.ok();
    assert_eq!(std::fs::read(&settings).unwrap(), original);
}

/// Runs `turbid mcp` through initialize and tools/list, then closes stdin.
fn mcp_session(env: &Env) -> String {
    use std::io::{BufRead as _, Write as _};
    let mut child = env
        .cmd(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    ];
    for r in requests {
        writeln!(stdin, "{r}").unwrap();
    }
    stdin.flush().unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let mut seen = String::new();
    for line in lines.by_ref() {
        let line = line.unwrap();
        seen.push_str(&line);
        seen.push('\n');
        if line.contains("\"id\":2") {
            break;
        }
    }
    drop(stdin);
    let _ = child.wait();
    seen
}

#[test]
fn mcp_with_vault_off_never_starts_the_vault_command() {
    for (vault, expect_started) in [(false, false), (true, true)] {
        let env = Env::new();
        let marker = env.dir.path().join("vault-started");
        let script = env.script("fake-vault", &format!(": > '{}'", marker.display()));
        env.write_user_config(&format!(
            "[features]\nvault = {vault}\ngpu_scheduler = false\n\n\
             [vault]\ncommand = ['{}']\n",
            script.display()
        ));
        let out = mcp_session(&env);
        assert!(out.contains("\"tools\""), "no tools/list reply: {out}");
        assert_eq!(
            marker.exists(),
            expect_started,
            "features.vault = {vault}: vault command started = {}",
            marker.exists()
        );
    }
}

// ---- init ----

async fn ollama_mock() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
            {"name": "qwen3:8b", "size": 5_000_000_000u64},
            {"name": "qwen3:32b", "size": 20_000_000_000u64},
            {"name": "tiny:1b", "size": 800_000_000u64}
        ]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn init_writes_a_config_with_the_detected_model() {
    let env = Env::new();
    let server = ollama_mock().await;
    let url = server.uri();
    let out = run_async(env.cmd(&["init", "--yes", "--detect-url", &url])).await;
    let text = out.ok();
    assert!(text.contains("qwen3:32b"), "{text}");
    let config = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(config.contains("model = \"qwen3:32b\""), "{config}");
    assert!(config.contains(&format!("url = \"{url}\"")), "{config}");
    assert!(config.contains("kind = \"ollama\""), "{config}");
    assert!(config.contains("[agents.explore]") && config.contains("[agents.review]"));
    assert!(config.contains("\n# "), "comments expected:\n{config}");
    run_async(env.cmd(&["config", "check"])).await.ok();

    // Refuses to overwrite without --force.
    let again = run_async(env.cmd(&["init", "--yes", "--detect-url", &url])).await;
    assert_eq!(again.code(), 1);
    assert!(again.stderr().contains("--force"), "{}", again.stderr());
    run_async(env.cmd(&["init", "--yes", "--force", "--detect-url", &url]))
        .await
        .ok();
}

#[tokio::test]
async fn init_prefers_a_loaded_model_and_detects_llama_cpp() {
    let env = Env::new();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
            {"id": "gemma-3-27b", "meta": {"size": 1000}}
        ]})))
        .mount(&server)
        .await;
    run_async(env.cmd(&["init", "--yes", "--detect-url", &server.uri()]))
        .await
        .ok();
    let config = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(config.contains("kind = \"llama-cpp\""), "{config}");
    assert!(config.contains("model = \"gemma-3-27b\""), "{config}");

    let env = Env::new();
    let server = ollama_mock().await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
            {"name": "qwen3:8b", "context_length": 32768}
        ]})))
        .with_priority(1)
        .mount(&server)
        .await;
    run_async(env.cmd(&["init", "--yes", "--detect-url", &server.uri()]))
        .await
        .ok();
    let config = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(config.contains("model = \"qwen3:8b\""), "{config}");
    // Ollama's window is followed, not pinned: the detected value is only a comment.
    assert!(config.contains("# context = 32768"), "{config}");
    assert!(!config.contains("\ncontext ="), "{config}");
}

#[test]
fn init_fails_clearly_when_nothing_answers() {
    let env = Env::new();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    let out = env.run(&["init", "--yes", "--detect-url", &url]);
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains(&url), "{}", out.stderr());
    assert_eq!(out.stderr().lines().count(), 1, "{}", out.stderr());
    assert!(!env.user_config().exists());
}

#[tokio::test]
async fn init_extras_write_repo_file_skill_and_units() {
    let env = Env::new();
    let server = ollama_mock().await;
    let out = run_async(env.cmd(&[
        "init",
        "--yes",
        "--detect-url",
        &server.uri(),
        "--repo",
        "--install-skill",
        #[cfg(unix)]
        "--systemd",
    ]))
    .await
    .ok();
    let repo = std::fs::read_to_string(env.work().join(".turbid.toml")).unwrap();
    assert!(repo.contains("[[routes]]"), "{repo}");
    for gated in ["backends", "agents", "tools", "vault", "plugins"] {
        assert!(!repo.contains(&format!("[{gated}")), "{repo}");
    }
    let skill = env.home().join(".claude/skills/turbid-delegate/SKILL.md");
    let skill = std::fs::read_to_string(skill).unwrap();
    assert!(skill.starts_with("---\nname: turbid-delegate"));
    #[cfg(unix)]
    {
        let units = env.home().join(".config/systemd/user");
        let service = std::fs::read_to_string(units.join("turbid.service")).unwrap();
        assert!(
            service.contains(&format!("ExecStart={BIN} daemon")),
            "{service}"
        );
        assert!(units.join("turbid.socket").is_file());
        assert!(
            out.contains("systemctl --user enable --now turbid.socket"),
            "{out}"
        );
    }
    #[cfg(windows)]
    assert!(!out.contains("systemctl"), "{out}");
    // The repo routes resolve against the new user config.
    run_async(env.cmd(&["config", "check"])).await.ok();
}

// ---- doctor ----

fn ollama_config(url: &str) -> String {
    format!(
        "[features]\nvault = false\ngpu_scheduler = false\n\n\
         # the local server\n[backends.qwen]\nkind = \"ollama\"\nurl = \"{url}\"\nmodel = \"qwen3:8b\"\n"
    )
}

async fn doctor_mock(context: u32) -> MockServer {
    let server = ollama_mock().await;
    Mock::given(method("GET"))
        .and(path("/api/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.13.0"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [
            {"name": "qwen3:8b", "context_length": context}
        ]})))
        .with_priority(1)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn doctor_reports_pass_warn_and_fail_lines() {
    let env = Env::new();
    let server = doctor_mock(4096).await;
    env.write_user_config(&ollama_config(&server.uri()));
    std::fs::create_dir_all(env.home().join(".claude")).unwrap();
    std::fs::write(
        env.home().join(".claude/settings.json"),
        r#"{"env": {"ANTHROPIC_BASE_URL": "http://localhost:9999"}}"#,
    )
    .unwrap();

    let out = run_async(env.cmd(&["doctor"])).await;
    assert_eq!(out.code(), 1, "claude is missing, so doctor fails");
    let text = out.stdout();
    let line = |needle: &str| {
        text.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{text}"))
            .to_owned()
    };
    assert!(line("config").starts_with("ok "), "{text}");
    assert!(line("backend qwen: healthy").starts_with("ok "), "{text}");
    assert!(line("qwen3:8b").starts_with("ok "), "{text}");
    assert!(line("4k context").starts_with("warn "), "{text}");
    assert!(text.contains("OLLAMA_CONTEXT_LENGTH"), "{text}");
    assert!(line("claude").starts_with("FAIL "), "{text}");
    assert!(line("ANTHROPIC_BASE_URL").starts_with("warn "), "{text}");
    assert!(
        text.contains(r#""ANTHROPIC_BASE_URL": "http://localhost:9999""#),
        "the exact line to remove is printed:\n{text}"
    );
    assert!(line("daemon").starts_with("warn "), "{text}");
    assert!(text.contains("fix:"), "{text}");
    // Never edits Claude Code's settings.
    let settings = std::fs::read_to_string(env.home().join(".claude/settings.json")).unwrap();
    assert!(settings.contains("ANTHROPIC_BASE_URL"));
}

#[tokio::test]
async fn doctor_passes_when_everything_is_healthy() {
    let env = Env::new();
    let server = doctor_mock(32768).await;
    env.write_user_config(&ollama_config(&server.uri()));
    env.script("claude", "echo '2.1.0 (Claude Code)'");
    let _daemon = env.daemon().await;
    let out = run_async(env.cmd(&["doctor"])).await;
    let text = out.ok();
    assert!(!text.contains("FAIL"), "{text}");
    assert!(text.contains("2.1.0 (Claude Code)"), "{text}");
    assert!(
        text.lines()
            .any(|l| l.starts_with("ok ") && l.contains("daemon")),
        "{text}"
    );
}

#[tokio::test]
async fn doctor_fails_on_an_unhealthy_backend_and_missing_model() {
    let env = Env::new();
    let server = ollama_mock().await; // no /api/version
    env.write_user_config(&ollama_config(&server.uri()).replace("qwen3:8b", "llama4:400b"));
    env.script("claude", "echo 2.1.0");
    let out = run_async(env.cmd(&["doctor"])).await;
    assert_eq!(out.code(), 1);
    let text = out.stdout();
    assert!(
        text.lines()
            .any(|l| l.starts_with("FAIL ") && l.contains("backend qwen")),
        "{text}"
    );
}

#[tokio::test]
async fn doctor_fix_never_lowers_a_context_to_a_smaller_served_window() {
    let env = Env::new();
    let server = doctor_mock(4096).await;
    // The server serves less than the cap: the fix belongs on the server, not in the config.
    let config = format!("{}context = 16384\n", ollama_config(&server.uri()));
    env.write_user_config(&config);
    env.script("claude", "echo 2.1.0");
    let out = run_async(env.cmd(&["doctor", "--fix", "--yes"])).await;
    let text = out.stdout();
    assert!(text.contains("OLLAMA_CONTEXT_LENGTH=16384"), "{text}");
    assert_eq!(std::fs::read_to_string(env.user_config()).unwrap(), config);
}

#[tokio::test]
async fn doctor_fix_lifts_a_context_that_caps_what_ollama_serves() {
    let env = Env::new();
    let server = doctor_mock(40960).await;
    env.write_user_config(&format!(
        "{}context = 32768\nslots = 1\n",
        ollama_config(&server.uri())
    ));
    env.script("claude", "echo 2.1.0");
    let out = run_async(env.cmd(&["doctor"])).await;
    let text = out.stdout();
    assert!(
        text.lines().any(|l| l.starts_with("warn ")
            && l.contains("serves 40960 tokens")
            && l.contains("context says 32768")),
        "{text}"
    );
    let out = run_async(env.cmd(&["doctor", "--fix", "--yes"])).await;
    let text = out.stdout();
    assert!(text.contains("removed backends.qwen.context"), "{text}");
    let config = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(!config.contains("context ="), "{config}");
    assert!(config.contains("slots = 1"), "{config}");
    assert!(config.contains("# the local server"), "{config}");
    // Without --yes and with no answer on stdin, nothing is applied.
    let capped = format!("{}context = 32768\n", ollama_config(&server.uri()));
    let env2 = Env::new();
    env2.write_user_config(&capped);
    let out = run_async(env2.cmd(&["doctor", "--fix"])).await;
    assert!(out.stdout().contains("[y/N]"), "{}", out.stdout());
    assert_eq!(std::fs::read_to_string(env2.user_config()).unwrap(), capped);
    // Unset, the whole served window is followed and nothing more is offered.
    let out = run_async(env.cmd(&["doctor"])).await;
    let text = out.stdout();
    assert!(
        text.lines()
            .any(|l| l.starts_with("ok ") && l.contains("backend qwen: context 40960 tokens")),
        "{text}"
    );
    assert!(!text.contains("safe fix"), "{text}");
}

#[tokio::test]
async fn doctor_fix_trusts_a_repo_file_after_showing_it() {
    let env = Env::new();
    let server = doctor_mock(32768).await;
    env.write_user_config(&ollama_config(&server.uri()));
    let file = env.work().join(".turbid.toml");
    std::fs::write(&file, "tools = [\"./my-tools\"]\n").unwrap();
    let out = run_async(env.cmd(&["doctor", "--fix", "--yes"])).await;
    let text = out.stdout();
    assert!(text.contains("tools = [\"./my-tools\"]"), "{text}");
    let store = turbid_core::trust::TrustStore::new(&env.paths().trust_store());
    assert!(store.is_trusted(&file).unwrap());
}

#[test]
fn doctor_without_config_offers_init() {
    let env = Env::new();
    let out = env.run(&["doctor"]);
    let text = out.stdout();
    let config = text.lines().find(|l| l.contains("config")).unwrap();
    assert!(config.starts_with("warn "), "{text}");
    assert!(text.contains("turbid init"), "{text}");
}

// ---- API-key mode ----

/// Config for API-key tests: the proxy on a free loopback port, a backend that is never
/// reached, and no network-dependent features.
fn api_key_config(auth: bool) -> String {
    format!(
        "{}[features]\nvault = false\ngpu_scheduler = false\ntuner = false\n\n\
         [proxy]\nlisten = \"127.0.0.1:0\"\nhaiku_model = \"claude-haiku-test\"\n\n\
         [backends.qwen]\nkind = \"ollama\"\nurl = \"http://127.0.0.1:9\"\nmodel = \"qwen3:8b\"\n",
        if auth { "auth = \"api-key\"\n" } else { "" }
    )
}

/// A fake claude that writes the env turbid gives it and its argv to `out`, then waits
/// (up to 10 s) for the file `go` before exiting 0.
fn env_printing_claude(env: &Env, out: &std::path::Path, go: &std::path::Path) {
    env.script(
        "claude",
        &format!(
            "{{ printf 'BASE=%s\\n' \"$ANTHROPIC_BASE_URL\"\n\
               printf 'TOKEN=%s\\n' \"$ANTHROPIC_AUTH_TOKEN\"\n\
               printf 'HINTS=%s\\n' \"$CLAUDE_CODE_GATEWAY_HINT_HEADERS\"\n\
               printf 'HAIKU=%s\\n' \"$ANTHROPIC_DEFAULT_HAIKU_MODEL\"\n\
               printf 'KEY=%s\\n' \"${{ANTHROPIC_API_KEY-UNSET}}\"\n\
               printf 'ARG=%s\\n' \"$@\"; }} > '{out}.tmp'\n\
             {mv} '{out}.tmp' '{out}'\n\
             i=0\n\
             while [ ! -e '{go}' ] && [ $i -lt 200 ]; do {sleep} 0.05; i=$((i+1)); done\n\
             exit 0",
            out = out.display(),
            go = go.display(),
            mv = system_tool("mv"),
            sleep = system_tool("sleep"),
        ),
    );
}

/// `NAME=value` lines written by [`env_printing_claude`].
fn launched_env(out: &std::path::Path) -> Vec<(String, String)> {
    std::fs::read_to_string(out)
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn env_value(vars: &[(String, String)], name: &str) -> String {
    vars.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| panic!("{name} missing in {vars:?}"))
}

/// Status code of `POST /v1/messages/count_tokens` on the proxy at `base`
/// (`http://host:port`), sending `token` as a bearer token when given.
async fn proxy_status(base: &str, token: Option<&str>) -> u16 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let addr = base.strip_prefix("http://").unwrap();
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = r#"{"model":"claude-haiku-test","messages":[{"role":"user","content":"hi"}]}"#;
    let auth = token
        .map(|t| format!("authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST /v1/messages/count_tokens HTTP/1.1\r\nhost: {addr}\r\n{auth}\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).await.unwrap();
    resp.split_whitespace().nth(1).unwrap().parse().unwrap()
}

async fn wait_for_file(p: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !p.exists() {
        assert!(Instant::now() < deadline, "{} never appeared", p.display());
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[test]
fn run_api_key_needs_the_key_env_var() {
    let env = Env::new();
    env.write_user_config(&api_key_config(false));
    let marker = env.dir.path().join("claude-ran");
    env.script("claude", &format!("echo > '{}'", marker.display()));
    let out = Out(env
        .cmd(&["run", "--api-key", "--", "-p", "hi"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap());
    assert_eq!(out.code(), 1, "{}", out.stderr());
    assert!(
        out.stderr().contains("ANTHROPIC_API_KEY"),
        "{}",
        out.stderr()
    );
    assert!(!marker.exists(), "claude ran without a key");
    assert!(
        !env.paths().control_socket().exists(),
        "a daemon was started"
    );

    // An empty value counts as missing, and `proxy.api_key_env` names the variable.
    env.write_user_config(&format!(
        "{}\n[proxy]\napi_key_env = \"MY_KEY\"\n",
        "auth = \"api-key\"\n[features]\nvault = false\ngpu_scheduler = false\n"
    ));
    let out = Out(env
        .cmd(&["run", "--", "-p", "hi"])
        .env("MY_KEY", "")
        .output()
        .unwrap());
    assert_eq!(out.code(), 1, "{}", out.stderr());
    assert!(out.stderr().contains("MY_KEY"), "{}", out.stderr());
    assert!(!marker.exists(), "claude ran without a key");
}

#[tokio::test]
async fn run_api_key_launches_claude_through_the_proxy() {
    let env = Env::new();
    env.write_user_config(&api_key_config(false));
    let out_file = env.dir.path().join("launched");
    let go = env.dir.path().join("go");
    env_printing_claude(&env, &out_file, &go);
    let _stop = StopDaemon(&env);
    let user_settings = env.home().join(".claude/settings.json");
    assert!(!user_settings.exists());
    let mut cmd = env.cmd(&["run", "--api-key", "--", "--resume", "abc"]);
    cmd.env("ANTHROPIC_API_KEY", "sk-ant-test-key");
    let run = run_async(cmd);
    let check = async {
        wait_for_file(&out_file).await;
        let vars = launched_env(&out_file);
        let base = env_value(&vars, "BASE");
        let token = env_value(&vars, "TOKEN");
        // The proxy's real address: the configured port 0 was resolved by the bind.
        let status = env.client().await.status().await.unwrap();
        let proxy = status.proxy.clone().expect("the proxy is listening");
        assert_eq!(base, format!("http://{proxy}"));
        assert!(!proxy.ends_with(":0"), "{proxy}");
        assert_eq!(token.len(), 64, "{token}");
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()), "{token}");
        assert_eq!(env_value(&vars, "HINTS"), "1");
        assert_eq!(env_value(&vars, "HAIKU"), "claude-haiku-test");
        assert_eq!(
            env_value(&vars, "KEY"),
            "UNSET",
            "the API key reached claude"
        );
        let args: Vec<String> = vars
            .iter()
            .filter(|(k, _)| k == "ARG")
            .map(|(_, v)| v.clone())
            .collect();
        assert_eq!(args[0], "--mcp-config", "MCP registration stays: {args:?}");
        assert_eq!(&args[args.len() - 2..], ["--resume", "abc"]);

        // The proxy accepts this run's token and nothing else.
        assert_eq!(proxy_status(&base, None).await, 401);
        assert_eq!(proxy_status(&base, Some("not-the-token")).await, 401);
        assert_ne!(proxy_status(&base, Some(&token)).await, 401);
        std::fs::write(&go, "").unwrap();
        (base, token)
    };
    let (out, (base, token)) = tokio::join!(run, check);
    out.ok();
    // Once claude has exited, its token is forgotten.
    assert_eq!(proxy_status(&base, Some(&token)).await, 401);
    // Claude Code's own settings were never created.
    assert!(
        !user_settings.exists(),
        "{} was created",
        user_settings.display()
    );
    assert!(!env.home().join(".claude").exists());
}

#[tokio::test]
async fn run_uses_api_key_mode_from_the_config() {
    let env = Env::new();
    // Anthropic's model list, newest first: the Haiku alias gets the newest Haiku.
    let anthropic = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/v1/models"))
        .and(wiremock::matchers::header("x-api-key", "sk-ant-test-key"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "claude-sonnet-4-6"},
                    {"id": "claude-haiku-4-7-20261201"},
                    {"id": "claude-haiku-4-5-20251001"}
                ]
            })),
        )
        .mount(&anthropic)
        .await;
    env.write_user_config(&api_key_config(true).replace(
        "haiku_model = \"claude-haiku-test\"\n",
        &format!(
            "api_key_env = \"MY_ANTHROPIC_KEY\"\nupstream = \"{}\"\n",
            anthropic.uri()
        ),
    ));
    let out_file = env.dir.path().join("launched");
    let go = env.dir.path().join("go");
    std::fs::write(&go, "").unwrap();
    env_printing_claude(&env, &out_file, &go);
    let _stop = StopDaemon(&env);
    // Claude Code's own settings, odd bytes and all, must come out untouched.
    let user_settings = env.home().join(".claude/settings.json");
    std::fs::create_dir_all(user_settings.parent().unwrap()).unwrap();
    let original: &[u8] = b"{\n  \"model\": \"opus\",\n  \"env\": {\"X\": \"1\"}\n}  \n\n";
    std::fs::write(&user_settings, original).unwrap();
    let mut cmd = env.cmd(&["run", "--", "-p", "hi"]);
    cmd.env("MY_ANTHROPIC_KEY", "sk-ant-test-key")
        .env("ANTHROPIC_API_KEY", "sk-ant-other");
    run_async(cmd).await.ok();
    assert_eq!(
        std::fs::read(&user_settings).unwrap(),
        original,
        "{} changed",
        user_settings.display()
    );
    let vars = launched_env(&out_file);
    assert!(env_value(&vars, "BASE").starts_with("http://127.0.0.1:"));
    assert_eq!(env_value(&vars, "HINTS"), "1");
    // Without `proxy.models.haiku`, Claude Code's Haiku alias gets the newest listed Haiku.
    assert_eq!(
        env_value(&vars, "HAIKU"),
        "claude-haiku-4-7-20261201",
        "{vars:?}"
    );
    assert_eq!(env_value(&vars, "KEY"), "UNSET");
    assert!(
        !std::fs::read_to_string(&out_file)
            .unwrap()
            .contains("sk-ant"),
        "a key reached claude"
    );
}

#[test]
fn run_api_key_dry_run_shows_the_environment() {
    let env = Env::new();
    env.write_user_config(&api_key_config(false));
    env.script("claude", "exit 0");
    let out = env
        .cmd(&["run", "--api-key", "--dry-run"])
        .env("ANTHROPIC_API_KEY", "sk-ant-test-key")
        .output()
        .unwrap();
    let text = Out(out).ok();
    assert!(
        text.contains("ANTHROPIC_BASE_URL=http://127.0.0.1:0"),
        "{text}"
    );
    assert!(
        text.contains("CLAUDE_CODE_GATEWAY_HINT_HEADERS=1"),
        "{text}"
    );
    assert!(
        text.contains("ANTHROPIC_DEFAULT_HAIKU_MODEL=claude-haiku-test"),
        "{text}"
    );
    assert!(text.contains("ANTHROPIC_AUTH_TOKEN="), "{text}");
    // `proxy.models.haiku` wins over the older `proxy.haiku_model`.
    env.write_user_config(&api_key_config(false).replace(
        "haiku_model = \"claude-haiku-test\"\n",
        "models.haiku = \"claude-haiku-pinned\"\n",
    ));
    let out = env
        .cmd(&["run", "--api-key", "--dry-run"])
        .env("ANTHROPIC_API_KEY", "sk-ant-test-key")
        .output()
        .unwrap();
    let text = Out(out).ok();
    assert!(
        text.contains("ANTHROPIC_DEFAULT_HAIKU_MODEL=claude-haiku-pinned"),
        "{text}"
    );
    assert!(!text.contains("sk-ant"), "{text}");
    assert!(!env.paths().control_socket().exists());
}

// ---- routing commands ----

#[test]
fn help_lists_the_routing_commands() {
    let env = Env::new();
    let out = env.run(&["--help"]).ok();
    for cmd in ["route", "why", "probe", "probes", "tune", "proposals"] {
        assert!(
            out.contains(&format!("  {cmd} ")),
            "{cmd} missing in:\n{out}"
        );
    }
    let out = env.run(&["run", "--help"]).ok();
    assert!(out.contains("--api-key"), "{out}");
}

#[tokio::test]
async fn route_pin_and_auto_change_the_live_pins() {
    let env = Env::new();
    env.write_user_config(&api_key_config(false));
    let _daemon = env.daemon().await;
    let pins = || async { env.client().await.status().await.unwrap().pins };

    let out = run_async(env.cmd(&["route", "pin", "local:qwen"]))
        .await
        .ok();
    assert!(out.contains("local:qwen"), "{out}");
    assert_eq!(pins().await, vec![(None, "local:qwen".parse().unwrap())]);

    // s1 falls under the global local pin: leaving it needs --force.
    let out = run_async(env.cmd(&["route", "pin", "claude:opus", "--session", "s1"])).await;
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("--force"), "{}", out.stderr());
    run_async(env.cmd(&["route", "pin", "claude:opus", "--session", "s1", "--force"]))
        .await
        .ok();
    let mut got = pins().await;
    got.sort_by_key(|(s, _)| s.clone());
    assert_eq!(
        got,
        vec![
            (None, "local:qwen".parse().unwrap()),
            (Some("s1".into()), "claude:opus".parse().unwrap()),
        ]
    );

    let out = run_async(env.cmd(&["route", "auto", "--session", "s1"]))
        .await
        .ok();
    assert!(out.contains("s1"), "{out}");
    assert_eq!(pins().await, vec![(None, "local:qwen".parse().unwrap())]);
    // A live local pin is neither cleared nor replaced by a Claude pin without --force.
    let out = run_async(env.cmd(&["route", "auto"])).await;
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("--force"), "{}", out.stderr());
    let out = run_async(env.cmd(&["route", "pin", "claude:opus"])).await;
    assert_eq!(out.code(), 1);
    assert_eq!(pins().await, vec![(None, "local:qwen".parse().unwrap())]);
    run_async(env.cmd(&["route", "auto", "--force"])).await.ok();
    assert!(pins().await.is_empty());
    // `route local` with one backend needs no name.
    let out = run_async(env.cmd(&["route", "local"])).await.ok();
    assert!(out.contains("local:qwen"), "{out}");
    run_async(env.cmd(&["route", "auto", "--force"])).await.ok();

    let out = run_async(env.cmd(&["route", "pin", "local:nope"])).await;
    assert_eq!(out.code(), 1);
    assert!(
        out.stderr().contains("no backend named nope"),
        "{}",
        out.stderr()
    );
    let out = run_async(env.cmd(&["route", "pin", "qwen"])).await;
    assert_eq!(out.code(), 2, "a malformed target is a usage error");
    assert!(out.stderr().contains("local:<backend>"), "{}", out.stderr());
}

#[test]
fn routing_commands_without_a_daemon_fail_clearly() {
    let env = Env::new();
    env.quiet_config();
    for args in [
        &["route", "auto"][..],
        &["why"],
        &["probes"],
        &["tune"],
        &["proposals"],
    ] {
        let out = env.run(args);
        assert_eq!(out.code(), 1, "{args:?}");
        assert!(
            out.stderr().contains("no turbid daemon"),
            "{args:?}: {}",
            out.stderr()
        );
    }
}

#[tokio::test]
async fn why_explains_a_trace() {
    let env = Env::new();
    env.quiet_config();
    let mut t1 = trace("t1", 5_000, "proxy", "local:qwen", Verdict::Ok);
    t1.class = RequestClass::Auxiliary;
    t1.rule = Some("routes[0]".into());
    t1.reason = "routes[0] matched class auxiliary".into();
    let t2 = trace("t2", 1_000, "proxy", "claude:opus", Verdict::Ok);
    insert_traces(&env, &[t1, t2]);
    let _daemon = env.daemon().await;

    let out = run_async(env.cmd(&["why", "t1"])).await.ok();
    assert!(out.contains("t1"), "{out}");
    assert!(out.contains("local:qwen"), "{out}");
    assert!(out.contains("routes[0]"), "{out}");
    let out = run_async(env.cmd(&["why"])).await.ok();
    assert!(out.contains("t2") && out.contains("claude:opus"), "{out}");
    let out = run_async(env.cmd(&["why", "nope"])).await;
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("no trace nope"), "{}", out.stderr());
}

fn sample_scorecard(target: &str, age_ms: i64) -> turbid_core::probe::Scorecard {
    use turbid_core::probe::ProbeResult;
    let result = |name: &str, class, passed| ProbeResult {
        name: name.into(),
        class,
        passed,
        detail: if passed { "ok" } else { "answer was empty" }.into(),
        ms: 120,
    };
    turbid_core::probe::Scorecard {
        target: target.parse().unwrap(),
        model: Some("qwen3:8b".into()),
        ts_ms: now_ms() - age_ms,
        results: vec![
            result("echo", RequestClass::Auxiliary, true),
            result("summary", RequestClass::Compaction, false),
        ],
        passed_classes: vec![RequestClass::Auxiliary],
    }
}

#[tokio::test]
async fn probes_lists_scorecards() {
    let env = Env::new();
    env.write_user_config(&api_key_config(false));
    let _daemon = env.daemon().await;
    let out = run_async(env.cmd(&["probes"])).await.ok();
    assert!(out.contains("no scorecards"), "{out}");
    assert!(out.contains("turbid probe"), "{out}");

    let store =
        turbid_core::probe::ScorecardStore::new(env.paths().data_dir.join("scorecards.json"));
    store.save(&sample_scorecard("local:qwen", 1_000)).unwrap();
    let out = run_async(env.cmd(&["probes"])).await.ok();
    let row = out
        .lines()
        .find(|l| l.contains("local:qwen"))
        .unwrap_or_else(|| panic!("no row in:\n{out}"));
    assert!(row.contains("qwen3:8b"), "{row}");
    assert!(row.contains("auxiliary"), "{row}");
    assert!(row.contains("1/2"), "{row}");
}

#[tokio::test]
async fn probe_runs_the_suite_and_prints_the_scorecard() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m", "type": "message", "role": "assistant", "model": "qwen3:8b",
            "content": [{"type": "text", "text": "Paris"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}
        })))
        .mount(&server)
        .await;
    let env = Env::new();
    env.write_user_config(&format!(
        "[features]\nvault = false\ngpu_scheduler = false\ntuner = false\n\n\
         [backends.qwen]\nkind = \"ollama\"\nurl = \"{}\"\nmodel = \"qwen3:8b\"\n",
        server.uri()
    ));
    let _daemon = env.daemon().await;
    let out = run_async(env.cmd(&["probe", "local:qwen"])).await.ok();
    let echo = out
        .lines()
        .find(|l| l.contains("echo"))
        .unwrap_or_else(|| panic!("no echo row in:\n{out}"));
    assert!(echo.contains("pass"), "{echo}");
    assert!(echo.contains("auxiliary"), "{echo}");
    assert!(out.contains("FAIL") || out.contains("fail"), "{out}");
    let cards =
        turbid_core::probe::ScorecardStore::new(env.paths().data_dir.join("scorecards.json"))
            .all()
            .unwrap();
    assert_eq!(cards.len(), 1);

    let out = run_async(env.cmd(&["probe", "claude:opus"])).await;
    assert_eq!(out.code(), 1);
    assert!(
        out.stderr().contains("only local targets"),
        "{}",
        out.stderr()
    );
}

fn save_proposal(env: &Env, id: &str, new_toml: &str) {
    use turbid_core::tuner::{Proposal, ProposalState, ProposalStore, ProposalTarget, toml_hash};
    let current = std::fs::read_to_string(env.user_config()).unwrap();
    ProposalStore::new(env.paths().data_dir.join("proposals"))
        .save(&Proposal {
            id: id.into(),
            created_ms: now_ms(),
            title: format!("route auxiliary locally ({id})"),
            rationale: "auxiliary requests succeeded locally 40 times".into(),
            evidence: vec!["t1".into(), "t2".into()],
            target_file: ProposalTarget::User,
            diff: "-cache_sticky = true\n+cache_sticky = false\n".into(),
            new_toml: new_toml.into(),
            base_hash: toml_hash(&current),
            state: ProposalState::Open,
        })
        .unwrap();
}

#[tokio::test]
async fn proposals_list_show_approve_and_reject() {
    let env = Env::new();
    let original = "[features]\nvault = false\ngpu_scheduler = false\ntuner = false\n";
    env.write_user_config(original);
    let changed = format!("{original}cache_sticky = false\n");
    save_proposal(&env, "p-0123456789ab", &changed);
    save_proposal(&env, "p-ba9876543210", &changed);
    let _daemon = env.daemon().await;

    let out = run_async(env.cmd(&["proposals"])).await.ok();
    for id in ["p-0123456789ab", "p-ba9876543210"] {
        let row = out
            .lines()
            .find(|l| l.contains(id))
            .unwrap_or_else(|| panic!("{id} missing in:\n{out}"));
        assert!(row.contains("open"), "{row}");
        assert!(row.contains("route auxiliary locally"), "{row}");
    }
    assert_eq!(run_async(env.cmd(&["proposals", "list"])).await.ok(), out);

    let out = run_async(env.cmd(&["proposals", "show", "p-0123456789ab"]))
        .await
        .ok();
    assert!(out.contains("succeeded locally 40 times"), "{out}");
    assert!(out.contains("+cache_sticky = false"), "{out}");
    assert!(out.contains("t1") && out.contains("t2"), "{out}");
    assert!(out.contains("config.toml"), "{out}");

    let out = run_async(env.cmd(&["proposals", "reject", "p-ba9876543210"]))
        .await
        .ok();
    assert!(out.contains("rejected"), "{out}");
    assert_eq!(
        std::fs::read_to_string(env.user_config()).unwrap(),
        original
    );

    let out = run_async(env.cmd(&["proposals", "approve", "p-0123456789ab"]))
        .await
        .ok();
    assert!(out.contains("approved"), "{out}");
    assert_eq!(std::fs::read_to_string(env.user_config()).unwrap(), changed);

    let out = run_async(env.cmd(&["proposals", "approve", "p-ba9876543210"])).await;
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("rejected"), "{}", out.stderr());
    let out = run_async(env.cmd(&["proposals", "show", "p-ffffffffffff"])).await;
    assert_eq!(out.code(), 1);
    assert!(
        out.stderr().contains("no proposal p-ffffffffffff"),
        "{}",
        out.stderr()
    );
}

#[tokio::test]
async fn tune_reports_the_tuner_state_and_new_proposals() {
    let env = Env::new();
    env.write_user_config("[features]\nvault = false\ngpu_scheduler = false\ntuner = false\n");
    let _daemon = env.daemon().await;
    let out = run_async(env.cmd(&["tune"])).await;
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("tuner is off"), "{}", out.stderr());

    run_async(env.cmd(&["feature", "tuner", "on", "--session-only"]))
        .await
        .ok();
    let out = run_async(env.cmd(&["tune"])).await.ok();
    assert!(out.contains("no new proposals"), "{out}");
}

// ---- doctor in API-key mode ----

#[tokio::test]
async fn doctor_checks_the_key_proxy_and_probes_in_api_key_mode() {
    let env = Env::new();
    let server = doctor_mock(32768).await;
    env.write_user_config(&format!(
        "auth = \"api-key\"\n{}\n[proxy]\nlisten = \"127.0.0.1:0\"\n\n\
         [[routes]]\nmatch = {{ class = \"auxiliary\" }}\nto = [\"local:qwen\", \"claude:haiku\"]\n",
        ollama_config(&server.uri())
    ));
    env.script("claude", "echo '2.1.0 (Claude Code)'");

    // No key and no daemon.
    let out = run_async({
        let mut c = env.cmd(&["doctor"]);
        c.env_remove("ANTHROPIC_API_KEY");
        c
    })
    .await;
    assert_eq!(out.code(), 1);
    let text = out.stdout();
    let line = |text: &str, needle: &str| {
        text.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{text}"))
            .to_owned()
    };
    assert!(
        line(&text, "ANTHROPIC_API_KEY").starts_with("FAIL "),
        "{text}"
    );
    assert!(line(&text, "proxy:").starts_with("warn "), "{text}");

    // Key set, daemon with its proxy, but no scorecard for the routed local target.
    let _daemon = {
        // The daemon reads the key from its own environment.
        let log = std::fs::File::create(env.dir.path().join("daemon.log")).unwrap();
        let child = env
            .cmd(&["daemon"])
            .env("ANTHROPIC_API_KEY", "sk-ant-test-key")
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let guard = Daemon { child };
        let deadline = Instant::now() + Duration::from_secs(10);
        while ControlClient::connect(env.paths().control_socket(), "test")
            .await
            .is_err()
        {
            assert!(Instant::now() < deadline, "daemon did not start");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        guard
    };
    let doctor = || {
        let mut c = env.cmd(&["doctor"]);
        c.env("ANTHROPIC_API_KEY", "sk-ant-test-key");
        run_async(c)
    };
    let text = doctor().await.stdout();
    assert!(
        line(&text, "ANTHROPIC_API_KEY").starts_with("ok "),
        "{text}"
    );
    assert!(
        !text.contains("sk-ant-test-key"),
        "the key was printed:\n{text}"
    );
    let proxy = line(&text, "proxy:");
    assert!(
        proxy.starts_with("ok ") && proxy.contains("127.0.0.1:"),
        "{text}"
    );
    let probes = line(&text, "probes:");
    assert!(probes.starts_with("warn "), "{text}");
    assert!(probes.contains("local:qwen"), "{text}");
    assert!(text.contains("turbid probe local:qwen"), "{text}");

    // A stale scorecard is still a warning; a fresh one passes.
    let store =
        turbid_core::probe::ScorecardStore::new(env.paths().data_dir.join("scorecards.json"));
    store
        .save(&sample_scorecard("local:qwen", 30 * 86_400_000))
        .unwrap();
    let text = doctor().await.stdout();
    assert!(line(&text, "probes:").starts_with("warn "), "{text}");
    store.save(&sample_scorecard("local:qwen", 1_000)).unwrap();
    let text = doctor().await.stdout();
    assert!(line(&text, "probes:").starts_with("ok "), "{text}");
}

#[test]
fn doctor_skips_api_key_checks_in_subscription_mode() {
    let env = Env::new();
    env.quiet_config();
    let out = env
        .cmd(&["doctor"])
        .env_remove("ANTHROPIC_API_KEY")
        .output();
    let text = Out(out.unwrap()).stdout();
    assert!(!text.contains("ANTHROPIC_API_KEY"), "{text}");
    assert!(!text.lines().any(|l| l.contains("proxy:")), "{text}");
}

#[tokio::test]
async fn run_api_key_reopens_the_proxy_when_its_daemon_restarts() {
    let env = Env::new();
    // A fixed port, so claude's ANTHROPIC_BASE_URL stays right across the restart.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    env.write_user_config(
        &api_key_config(false).replace("127.0.0.1:0", &format!("127.0.0.1:{port}")),
    );
    let out_file = env.dir.path().join("launched");
    let restarted = env.dir.path().join("restarted");
    let go = env.dir.path().join("go");
    let (sed, sleep) = (system_tool("sed"), system_tool("sleep"));
    env.script(
        "claude",
        &format!(
            "printf 'BASE=%s\\nTOKEN=%s\\n' \"$ANTHROPIC_BASE_URL\" \"$ANTHROPIC_AUTH_TOKEN\" > '{out}'\n\
             pid_of() {{ '{BIN}' daemon status --json | {sed} -n 's/^  \"pid\": \\([0-9]*\\).*/\\1/p'; }}\n\
             old=$(pid_of)\n\
             [ -n \"$old\" ] || exit 90\n\
             {KILL} \"$old\"\n\
             i=0\n\
             while [ $i -lt 100 ]; do\n\
               new=$(pid_of)\n\
               if [ -n \"$new\" ] && [ \"$new\" != \"$old\" ]; then break; fi\n\
               {sleep} 0.1; i=$((i+1))\n\
             done\n\
             echo > '{restarted}'\n\
             i=0\n\
             while [ ! -e '{go}' ] && [ $i -lt 300 ]; do {sleep} 0.05; i=$((i+1)); done\n\
             exit 0",
            out = out_file.display(),
            restarted = restarted.display(),
            go = go.display(),
        ),
    );
    let _stop = StopDaemon(&env);
    let mut cmd = env.cmd(&["run", "--api-key", "--", "-p", "hi"]);
    cmd.env("ANTHROPIC_API_KEY", "sk-ant-test-key");
    let run = run_async(cmd);
    let check = async {
        wait_for_file(&restarted).await;
        let vars = launched_env(&out_file);
        let base = env_value(&vars, "BASE");
        let token = env_value(&vars, "TOKEN");
        assert_eq!(base, format!("http://127.0.0.1:{port}"));
        // The new daemon reopens the proxy and accepts the token again, shortly.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ok = match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                Ok(_) => proxy_status(&base, Some(&token)).await != 401,
                Err(_) => false,
            };
            if ok {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the restarted daemon never accepted the token"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(proxy_status(&base, None).await, 401);
        std::fs::write(&go, "").unwrap();
    };
    let (out, ()) = tokio::join!(run, check);
    out.ok();
}

// ---- turbid run --local ----

fn local_config(extra_backend: bool, upstream: &str) -> String {
    format!(
        "[features]\nvault = false\ngpu_scheduler = false\ntuner = false\n\n\
         [proxy]\nlisten = \"127.0.0.1:0\"\nupstream = \"{upstream}\"\n\n\
         [backends.qwen]\nkind = \"ollama\"\nurl = \"http://127.0.0.1:9\"\nmodel = \"qwen3:8b\"\ncontext = 16384\n{}",
        if extra_backend {
            "\n[backends.big]\nkind = \"vllm\"\nurl = \"http://127.0.0.1:9\"\n"
        } else {
            ""
        }
    )
}

#[test]
fn run_local_dry_run_needs_no_key_and_is_lean() {
    let env = Env::new();
    env.write_user_config(&local_config(false, "http://127.0.0.1:9"));
    env.script("claude", "exit 0");
    let out = env
        .cmd(&["run", "--local", "--dry-run"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    let text = Out(out).ok();
    for want in [
        "TURBID_LOCAL_ONLY=local:qwen",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1",
        "CLAUDE_CODE_MAX_CONTEXT_TOKENS=16384",
        "--strict-mcp-config",
        "--disallowedTools=WebFetch,WebSearch",
        "\"mcpServers\": {}",
    ] {
        assert!(text.contains(want), "missing {want}: {text}");
    }
    assert!(!text.contains("--append-system-prompt"), "{text}");

    // Two backends: the name is needed; a wrong one is named back.
    env.write_user_config(&local_config(true, "http://127.0.0.1:9"));
    let out = env.cmd(&["run", "--local", "--dry-run"]).output().unwrap();
    let out = Out(out);
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("big, qwen"), "{}", out.stderr());
    let out = env
        .cmd(&["run", "--local", "nope", "--dry-run"])
        .output()
        .unwrap();
    let out = Out(out);
    assert_eq!(out.code(), 1);
    assert!(
        out.stderr().contains("no backend named nope"),
        "{}",
        out.stderr()
    );
    let text = Out(env
        .cmd(&["run", "--local", "big", "--dry-run"])
        .output()
        .unwrap())
    .ok();
    assert!(text.contains("TURBID_LOCAL_ONLY=local:big"), "{text}");
}

#[test]
fn a_local_mode_pin_in_the_config_makes_a_local_only_run() {
    let env = Env::new();
    env.write_user_config(&format!(
        "mode = \"pin\"\npin = \"local:qwen\"\n{}",
        local_config(true, "http://127.0.0.1:9")
    ));
    env.script("claude", "exit 0");
    let text = Out(env.cmd(&["run", "--dry-run"]).output().unwrap()).ok();
    assert!(text.contains("TURBID_LOCAL_ONLY=local:qwen"), "{text}");
}

#[tokio::test]
async fn run_local_binds_the_token_to_the_local_model() {
    let anthropic = wiremock::MockServer::start().await;
    let env = Env::new();
    env.write_user_config(&local_config(false, &anthropic.uri()));
    let out_file = env.dir.path().join("launched");
    let go = env.dir.path().join("go");
    env_printing_claude(&env, &out_file, &go);
    let _stop = StopDaemon(&env);
    let mut cmd = env.cmd(&["run", "--local", "--no-plugin", "--", "-p", "hi"]);
    cmd.env("ANTHROPIC_API_KEY", "sk-ant-test-key");
    let run = run_async(cmd);
    let check = async {
        wait_for_file(&out_file).await;
        let vars = launched_env(&out_file);
        let base = env_value(&vars, "BASE");
        let token = env_value(&vars, "TOKEN");
        assert_eq!(
            env_value(&vars, "KEY"),
            "UNSET",
            "the API key reached claude"
        );
        let args: Vec<String> = vars
            .iter()
            .filter(|(k, _)| k == "ARG")
            .map(|(_, v)| v.clone())
            .collect();
        assert_eq!(&args[args.len() - 2..], ["-p", "hi"], "{args:?}");
        // The proxy address is also in the --settings file's env, which beats an
        // ANTHROPIC_BASE_URL in the user's or the repo's Claude Code settings.
        // claude still runs (it waits for `go`), so its launch's own file is still there.
        let settings_path = args[args.iter().position(|a| a == "--settings").unwrap() + 1].clone();
        assert!(
            settings_path.starts_with(&env.paths().runtime_dir.display().to_string()),
            "{settings_path}"
        );
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(
            settings["env"]["ANTHROPIC_BASE_URL"],
            base.as_str(),
            "{settings}"
        );
        assert_eq!(
            settings["env"]["CLAUDE_CODE_USE_BEDROCK"], "0",
            "{settings}"
        );
        assert_eq!(
            settings["env"]["TURBID_LOCAL_ONLY"], "local:qwen",
            "{settings}"
        );
        // A global pin to Claude from another window changes nothing for this run.
        env.client()
            .await
            .pin(None, Some("claude:opus".parse().unwrap()))
            .await
            .unwrap();
        // The local backend is down: the request fails, and Anthropic sees nothing.
        let status = proxy_message_status(&base, &token).await;
        assert!(status >= 500, "{status}");
        assert_eq!(proxy_status(&base, Some(&token)).await, 200);
        std::fs::write(&go, "").unwrap();
    };
    let (out, ()) = tokio::join!(run, check);
    out.ok();
    assert!(
        anthropic.received_requests().await.unwrap().is_empty(),
        "a local-only run reached Anthropic"
    );
}

async fn proxy_message_status(base: &str, token: &str) -> u16 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let addr = base.strip_prefix("http://").unwrap();
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = r#"{"model":"claude-sonnet-4-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;
    let req = format!(
        "POST /v1/messages HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {token}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).await.unwrap();
    resp.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[test]
fn init_local_makes_a_trusted_local_only_directory() {
    let env = Env::new();
    env.write_user_config(&local_config(false, "http://127.0.0.1:9"));
    env.script("claude", "exit 0");
    let repo = env.dir.path().join("secret-work");
    std::fs::create_dir_all(&repo).unwrap();
    let text = Out(env
        .cmd(&["init", "--local"])
        .current_dir(&repo)
        .output()
        .unwrap())
    .ok();
    assert!(text.contains("local:qwen"), "{text}");
    let file = std::fs::read_to_string(repo.join(".turbid.toml")).unwrap();
    assert!(file.contains("mode = \"pin\""), "{file}");
    // `turbid run` there is local-only without any flag.
    let text = Out(env
        .cmd(&["run", "--dry-run"])
        .current_dir(&repo)
        .output()
        .unwrap())
    .ok();
    assert!(text.contains("TURBID_LOCAL_ONLY=local:qwen"), "{text}");
    let text = Out(env.cmd(&["doctor"]).current_dir(&repo).output().unwrap());
    assert!(text.stdout().contains("local-only"), "{}", text.stdout());
    // Untrusted, it refuses to start instead of falling back to Claude.
    Out(env.cmd(&["untrust"]).current_dir(&repo).output().unwrap()).ok();
    let out = Out(env
        .cmd(&["run", "--dry-run"])
        .current_dir(&repo)
        .output()
        .unwrap());
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("turbid trust"), "{}", out.stderr());
}

#[test]
fn an_untrusted_local_pin_refuses_even_with_a_claude_pin_elsewhere() {
    let env = Env::new();
    // The user's own config pins Claude; the directory's untrusted file pins local.
    env.write_user_config(&format!(
        "pin = \"claude:opus\"\n{}",
        local_config(false, "http://127.0.0.1:9")
    ));
    env.script("claude", "exit 0");
    let repo = env.dir.path().join("secret-work");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join(".turbid.toml"),
        "mode = \"pin\"\npin = \"local:qwen\"\n",
    )
    .unwrap();
    let out = Out(env
        .cmd(&["run", "--dry-run"])
        .current_dir(&repo)
        .output()
        .unwrap());
    assert_eq!(out.code(), 1, "{}", out.stdout());
    assert!(out.stderr().contains("turbid trust"), "{}", out.stderr());
    // `--local` with a flag right after it says where claude's arguments go.
    let out = Out(env
        .cmd(&["run", "--local", "-p", "hi", "--dry-run"])
        .output()
        .unwrap());
    assert_eq!(out.code(), 1);
    assert!(out.stderr().contains("after `--`"), "{}", out.stderr());
}

#[test]
fn init_local_takes_a_backend_name() {
    let env = Env::new();
    env.write_user_config(&local_config(true, "http://127.0.0.1:9"));
    let repo = env.dir.path().join("w");
    std::fs::create_dir_all(&repo).unwrap();
    let text = Out(env
        .cmd(&["init", "--local", "big"])
        .current_dir(&repo)
        .output()
        .unwrap())
    .ok();
    assert!(text.contains("local:big"), "{text}");
}

#[test]
fn the_status_line_shows_a_local_only_run_without_a_daemon() {
    let env = Env::new();
    env.quiet_config();
    let out = Out(env
        .cmd(&["statusline"])
        .env("TURBID_LOCAL_ONLY", "local:qwen")
        .output()
        .unwrap())
    .ok();
    assert!(out.contains("[LOCAL-ONLY local:qwen]"), "{out}");
}

/// A Claude Code home with one installed plugin (with an MCP server) and two synced ones,
/// one of them turned off in Claude Code's settings.
fn claude_plugins_home(env: &Env) -> PathBuf {
    let claude = env.home().join(".claude");
    let write = |p: PathBuf, text: &str| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    let installed = claude.join("plugins/cache/mk/fleet/1.0.0");
    write(
        installed.join(".claude-plugin/plugin.json"),
        r#"{"name":"fleet"}"#,
    );
    write(
        installed.join("skills/plan/SKILL.md"),
        &format!("---\nname: plan\ndescription: {}\n---\n", "x".repeat(4000)),
    );
    write(
        installed.join(".mcp.json"),
        r#"{"mcpServers":{"srv":{"command":"${CLAUDE_PLUGIN_ROOT}/srv"}}}"#,
    );
    write(
        claude.join("plugins/installed_plugins.json"),
        &json!({"version": 2, "plugins": {"fleet@mk": [{"scope": "user", "installPath": installed}]}})
            .to_string(),
    );
    for name in ["seo", "legal"] {
        let dir = claude.join("plugins/synced/bucket").join(name);
        write(
            dir.join(".claude-plugin/plugin.json"),
            &json!({"name": name}).to_string(),
        );
        write(
            dir.join("skills/s/SKILL.md"),
            "---\nname: s\ndescription: d\n---\n",
        );
    }
    write(
        claude.join("settings.json"),
        r#"{"enabledPlugins":{"legal@synced":false}}"#,
    );
    claude
}

#[test]
fn plugins_lists_and_sets_routes() {
    let env = Env::new();
    env.write_user_config(&local_config(false, "http://127.0.0.1:9"));
    claude_plugins_home(&env);
    let text = env.run(&["plugins"]).ok();
    assert!(
        text.contains("fleet") && text.contains("seo") && text.contains("off in Claude"),
        "{text}"
    );

    env.run(&["plugins", "local", "seo", "off"]).ok();
    env.run(&["plugins", "mcp", "fleet", "on"]).ok();
    let config = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(config.contains("local_off = [\"seo\"]"), "{config}");
    assert!(config.contains("local_mcp = [\"fleet\"]"), "{config}");
    // Setting it twice changes nothing; turning it back on removes it.
    let again = env.run(&["plugins", "local", "seo", "off"]).ok();
    assert!(again.contains("already set"), "{again}");
    env.run(&["plugins", "local", "seo", "on"]).ok();
    let config = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(config.contains("local_off = []"), "{config}");

    let out = env.run(&["plugins", "local", "nope", "off"]);
    assert_eq!(out.code(), 1);
    assert!(
        out.stderr().contains("fleet, legal, seo"),
        "{}",
        out.stderr()
    );

    let json: Value = serde_json::from_str(&env.run(&["plugins", "list", "--json"]).ok()).unwrap();
    let fleet = json
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "fleet")
        .unwrap();
    assert_eq!(fleet["local_mcp"], true);
    assert_eq!(fleet["mcp_servers"], json!(["srv"]));
}

#[test]
fn run_loads_claude_plugins_per_route() {
    let env = Env::new();
    let mut config = local_config(false, "http://127.0.0.1:9");
    config.push_str("\n[claude_plugins]\nlocal_off = [\"seo\"]\nlocal_mcp = [\"fleet\"]\nclaude_off = [\"fleet\"]\n");
    env.write_user_config(&config);
    env.script("claude", "exit 0");
    let claude = claude_plugins_home(&env);

    // Local-only: the synced plugin that is not left out loads by --plugin-dir, the opted-in
    // MCP server starts under Claude Code's name for it, and the long listing is capped.
    let out = Out(env.cmd(&["run", "--local", "--dry-run"]).output().unwrap());
    let text = out.ok();
    let err = out.stderr();
    let seo = common::native(&claude.join("plugins/synced/bucket/seo"));
    let legal = common::native(&claude.join("plugins/synced/bucket/legal"));
    assert!(!text.contains(&seo) && !text.contains(&legal), "{text}");
    assert!(text.contains("\"plugin_fleet_srv\""), "{text}");
    assert!(
        text.contains(&format!(
            "{}/srv",
            // As JSON writes it.
            claude
                .join("plugins/cache/mk/fleet/1.0.0")
                .display()
                .to_string()
                .replace('\\', r"\\")
        )),
        "{text}"
    );
    // 5% of 16384 tokens at four characters a token.
    assert!(
        text.contains("SLASH_COMMAND_TOOL_CHAR_BUDGET=3276"),
        "{text}"
    );
    assert!(err.contains("plugins: fleet"), "{err}");
    assert!(
        err.contains("left out by claude_plugins.local_off: seo"),
        "{err}"
    );
    assert!(
        err.contains("plugin MCP servers: plugin_fleet_srv"),
        "{err}"
    );

    // API-key routing: Claude Code skips synced plugins behind a proxy, so turbid passes
    // them; the installed one left out of Claude runs is turned off; MCP stays as it was.
    let out = env
        .cmd(&["run", "--api-key", "--dry-run"])
        .env("ANTHROPIC_API_KEY", "sk-test")
        .output()
        .unwrap();
    let text = Out(out).ok();
    assert!(
        text.contains(&format!(
            "--plugin-dir {}",
            common::printed(Path::new(&seo))
        )),
        "{text}"
    );
    assert!(!text.contains(&legal), "{text}");
    assert!(text.contains("\"fleet@mk\": false"), "{text}");
    assert!(!text.contains("plugin_fleet_srv"), "{text}");
    assert!(!text.contains("SLASH_COMMAND_TOOL_CHAR_BUDGET"), "{text}");
}

#[test]
fn plugins_claude_show_and_shadowed_toggles() {
    let env = Env::new();
    env.write_user_config(&local_config(false, "http://127.0.0.1:9"));
    claude_plugins_home(&env);
    env.run(&["plugins", "claude", "fleet", "off"]).ok();
    let config = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(config.contains("claude_off = [\"fleet\"]"), "{config}");
    assert!(!config.contains("local_off"), "{config}");

    let show = env.run(&["plugins", "show", "fleet"]).ok();
    assert!(show.contains("claude   left out"), "{show}");
    assert!(show.contains("local    loads"), "{show}");
    assert!(
        show.contains("MCP servers (stay off in local-only runs)"),
        "{show}"
    );

    // A plugin Claude Code itself has off: the toggle is saved, with a warning.
    let out = env.run(&["plugins", "local", "legal", "on"]);
    assert!(
        out.stdout().contains("off in Claude Code's own settings")
            || out.stderr().contains("off in Claude Code's own settings"),
        "{}{}",
        out.stdout(),
        out.stderr()
    );

    // A trusted repo file that sets the same list wins: the toggle says so and fails.
    std::fs::write(
        env.work().join(".turbid.toml"),
        "[claude_plugins]\nlocal_mcp = [\"fleet\"]\n",
    )
    .unwrap();
    env.run(&["trust"]).ok();
    let out = env.run(&["plugins", "mcp", "fleet", "off"]);
    assert_eq!(out.code(), 1, "{}{}", out.stdout(), out.stderr());
    let said = format!("{}{}", out.stdout(), out.stderr());
    assert!(said.contains("wins over your user config"), "{said}");
    assert!(said.contains(".turbid.toml"), "{said}");
}

#[test]
fn run_plugin_dirs_order_direct_runs_and_listing_caps() {
    let env = Env::new();
    let base = local_config(false, "http://127.0.0.1:9");
    env.write_user_config(&format!(
        "{base}\n[claude_plugins]\nclaude_off = [\"fleet\"]\n"
    ));
    env.script("claude", "exit 0");
    let claude = claude_plugins_home(&env);
    let seo = common::native(&claude.join("plugins/synced/bucket/seo"));

    // The plugin directories go before the user's own arguments.
    let out = env
        .cmd(&["run", "--api-key", "--dry-run", "--", "--foo", "bar"])
        .env("ANTHROPIC_API_KEY", "sk-test")
        .output()
        .unwrap();
    let text = Out(out).ok();
    let dir_at = text
        .find(&format!(
            "--plugin-dir {}",
            common::printed(Path::new(&seo))
        ))
        .expect(&text);
    let foo_at = text.find("--foo bar\n").expect(&text);
    assert!(dir_at < foo_at, "{text}");

    // Subscription: Claude Code loads synced plugins itself; the left-out one is off.
    let out = env
        .cmd(&["run", "--dry-run"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    let text = Out(out).ok();
    assert!(!text.contains(&seo), "{text}");
    assert!(text.contains("\"fleet@mk\": false"), "{text}");

    // Local-only, auto cap: in claude's environment and in the --settings env.
    let out = env
        .cmd(&["run", "--local", "--dry-run"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    let out = Out(out);
    let text = out.ok();
    assert!(
        text.contains("SLASH_COMMAND_TOOL_CHAR_BUDGET=3276"),
        "{text}"
    );
    assert!(
        text.contains("\"SLASH_COMMAND_TOOL_CHAR_BUDGET\": \"3276\""),
        "{text}"
    );
    assert!(out.stderr().contains("capped at 3276"), "{}", out.stderr());

    // An explicit size wins, and the hint says how to lift it.
    env.write_user_config(&format!(
        "{base}\n[claude_plugins]\nskill_listing = \"full\"\nlisting_chars = 1234\n"
    ));
    let out = Out(env
        .cmd(&["run", "--local", "--dry-run"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap());
    assert!(out.ok().contains("SLASH_COMMAND_TOOL_CHAR_BUDGET=1234"));
    assert!(
        out.stderr()
            .contains("removing claude_plugins.listing_chars"),
        "{}",
        out.stderr()
    );

    // A remote MCP server: the start line warns and shows the host without credentials;
    // a name that is not installed gets a note.
    std::fs::write(
        claude.join("plugins/cache/mk/fleet/1.0.0/.mcp.json"),
        r#"{"mcpServers":{"r":{"type":"http","url":"https://u:hunter2@h.example/x"}}}"#,
    )
    .unwrap();
    env.write_user_config(&format!(
        "{base}\n[claude_plugins]\nlocal_mcp = [\"fleet\", \"missing\"]\n"
    ));
    let out = Out(env
        .cmd(&["run", "--local", "--dry-run"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap());
    let err = out.stderr();
    assert!(
        err.contains("leaves this machine: plugin_fleet_r (h.example)"),
        "{err}"
    );
    assert!(!err.contains("hunter2"), "{err}");
    assert!(
        err.contains("missing, which is not installed or synced"),
        "{err}"
    );

    // `full` without a size: no cap at all.
    env.write_user_config(&format!(
        "{base}\n[claude_plugins]\nskill_listing = \"full\"\n"
    ));
    let out = Out(env
        .cmd(&["run", "--local", "--dry-run"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap());
    assert!(!out.ok().contains("SLASH_COMMAND_TOOL_CHAR_BUDGET"));
}

#[test]
fn doctor_reports_claude_plugins() {
    let env = Env::new();
    let base = local_config(false, "http://127.0.0.1:9");
    env.write_user_config(&format!(
        "{base}\n[claude_plugins]\nlocal_mcp = [\"nope\"]\n"
    ));
    let claude = claude_plugins_home(&env);
    // A big synced plugin: its listing alone is over 15% of the 16384-token window.
    let big = claude.join("plugins/synced/bucket/big");
    std::fs::create_dir_all(big.join(".claude-plugin")).unwrap();
    std::fs::write(big.join(".claude-plugin/plugin.json"), r#"{"name":"big"}"#).unwrap();
    std::fs::create_dir_all(big.join("skills/s")).unwrap();
    std::fs::write(
        big.join("skills/s/SKILL.md"),
        format!("---\ndescription: {}\n---\n", "y".repeat(12_000)),
    )
    .unwrap();
    let out = env.run(&["doctor"]);
    let text = out.stdout();
    assert!(
        text.lines()
            .any(|l| l.starts_with("warn ") && l.contains("local_mcp names nope")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("ok ") && l.contains("Claude Code plugins:")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("warn ") && l.contains("of qwen's 16384-token window")),
        "{text}"
    );
    assert!(text.contains("largest: big"), "{text}");
}

// ---------------------------------------------------------------------------------------
// turbid update

/// A fake npm install of turbid: an executable under `node_modules/@andreymudri/turbid`
/// that reports `version`.
fn npm_install(env: &Env, version: &str) -> PathBuf {
    let dir = env
        .dir
        .path()
        .join("prefix/lib/node_modules/@andreymudri/turbid/bin");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("turbid");
    common::script(&exe, &format!("#!/bin/sh\necho turbid {version}\n"))
}

/// A fake `npm` whose registry has `latest`; `install` logs its arguments and, when
/// `install_ok`, rewrites `exe` to report `latest`.
fn fake_npm(env: &Env, latest: &str, exe: &Path, install_ok: bool) -> PathBuf {
    let log = env.dir.path().join("npm.log");
    let install = if install_ok {
        // On Windows the program is a copy of any shim, and its script is beside it.
        let (script, copy) = if cfg!(windows) {
            let npm = env.bin().join("npm.exe");
            (
                exe.with_extension("sh"),
                format!("cp '{}' '{}'; ", npm.display(), exe.display()),
            )
        } else {
            (exe.to_path_buf(), String::new())
        };
        format!(
            "{copy}printf '#!/bin/sh\\necho turbid {latest}\\n' > '{}'; exit 0",
            script.display()
        )
    } else {
        "echo 'npm error code EACCES' >&2; exit 243".to_owned()
    };
    env.script(
        "npm",
        &format!(
            "echo \"$@\" >> '{}'\ncase \"$1\" in\n  view) echo {latest} ;;\n  install) {install} ;;\nesac",
            log.display()
        ),
    );
    log
}

#[test]
fn update_says_up_to_date_when_npm_has_nothing_newer() {
    let env = Env::new();
    let exe = npm_install(&env, "0.0.1");
    fake_npm(&env, "0.0.1", &exe, true);
    let out = env
        .cmd(&["update"])
        .env("TURBID_UPDATE_EXE", &exe)
        .output()
        .unwrap();
    let out = Out(out);
    assert_eq!(out.code(), 0, "{}{}", out.stdout(), out.stderr());
    assert!(out.stdout().contains("up to date"), "{}", out.stdout());
}

#[test]
fn update_check_reports_a_newer_version_without_installing() {
    let env = Env::new();
    let exe = npm_install(&env, "0.0.1");
    let log = fake_npm(&env, "99.0.0", &exe, true);
    let out = Out(env
        .cmd(&["update", "--check"])
        .env("TURBID_UPDATE_EXE", &exe)
        .output()
        .unwrap());
    assert_eq!(out.code(), 0, "{}{}", out.stdout(), out.stderr());
    assert!(out.stdout().contains("-> 99.0.0"), "{}", out.stdout());
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(!calls.contains("install"), "{calls}");
}

#[test]
fn update_leaves_a_binary_npm_does_not_own_alone() {
    let env = Env::new();
    let exe = env.script("turbid-from-cargo", "echo turbid 0.0.1");
    let log = fake_npm(&env, "99.0.0", &exe, true);
    let out = Out(env
        .cmd(&["update"])
        .env("TURBID_UPDATE_EXE", &exe)
        .output()
        .unwrap());
    assert_eq!(out.code(), 1, "{}{}", out.stdout(), out.stderr());
    assert!(
        out.stdout().contains("npm i -g @andreymudri/turbid"),
        "{}",
        out.stdout()
    );
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(!calls.contains("install"), "{calls}");
}

#[test]
fn update_without_npm_fails_with_a_reason() {
    let env = Env::new();
    let exe = npm_install(&env, "0.0.1");
    let out = Out(env
        .cmd(&["update"])
        .env("TURBID_UPDATE_EXE", &exe)
        .output()
        .unwrap());
    assert_eq!(out.code(), 1, "{}{}", out.stdout(), out.stderr());
    assert!(
        out.stdout().contains("npm is not installed"),
        "{}",
        out.stdout()
    );
}

#[test]
fn update_reports_a_failed_install() {
    let env = Env::new();
    let exe = npm_install(&env, "0.0.1");
    fake_npm(&env, "99.0.0", &exe, false);
    let out = Out(env
        .cmd(&["update"])
        .env("TURBID_UPDATE_EXE", &exe)
        .output()
        .unwrap());
    assert_eq!(out.code(), 1, "{}{}", out.stdout(), out.stderr());
    assert!(out.stdout().contains("never"), "{}", out.stdout());
    assert_eq!(out.stdout().contains("EBUSY"), cfg!(windows));
    assert!(out.stderr().contains("EACCES"), "{}", out.stderr());
}

#[test]
fn update_installs_the_latest_version_from_npm() {
    let env = Env::new();
    let exe = npm_install(&env, "0.0.1");
    let log = fake_npm(&env, "99.0.0", &exe, true);
    let out = Out(env
        .cmd(&["update"])
        .env("TURBID_UPDATE_EXE", &exe)
        .output()
        .unwrap());
    assert_eq!(out.code(), 0, "{}{}", out.stdout(), out.stderr());
    assert!(
        out.stdout().contains("updated turbid to 99.0.0"),
        "{}",
        out.stdout()
    );
    let calls = std::fs::read_to_string(log).unwrap();
    assert!(
        calls.contains("install -g @andreymudri/turbid@99.0.0"),
        "{calls}"
    );
}

#[tokio::test]
async fn update_stops_an_idle_daemon_after_installing() {
    let env = Env::new();
    env.quiet_config();
    let mut daemon = env.daemon().await;
    let exe = npm_install(&env, "0.0.1");
    fake_npm(&env, "99.0.0", &exe, true);
    let mut cmd = env.cmd(&["update"]);
    cmd.env("TURBID_UPDATE_EXE", &exe);
    let out = run_async(cmd).await.ok();
    assert!(out.contains("stopping the idle daemon"), "{out}");
    let status = tokio::task::spawn_blocking(move || {
        let s = daemon.child.wait().unwrap();
        (s, daemon)
    })
    .await
    .unwrap()
    .0;
    assert!(status.success());
}

// ---- quality gates ----

/// The `--settings` file a dry run prints.
fn dry_run_settings(out: &str) -> Value {
    let argv = out
        .lines()
        .find(|l| l.contains(" --settings "))
        .unwrap_or_else(|| panic!("{out}"));
    let words: Vec<&str> = argv.split(' ').collect();
    let at = words.iter().position(|w| *w == "--settings").unwrap();
    let marker = format!("{}:\n", words[at + 1].trim_matches('\''));
    let start = out.find(&marker).unwrap() + marker.len();
    let rest = &out[start..];
    let end = rest.find("\n\n").unwrap_or(rest.len());
    serde_json::from_str(&rest[..end]).unwrap_or_else(|e| panic!("{e}: {rest}"))
}

#[test]
fn run_gates_adds_hooks_env_and_coding_rules() {
    let env = Env::new();
    env.write_user_config(
        "[features]\nvault = false\ngpu_scheduler = false\n[gates]\nstop_timeout_s = 100\n",
    );
    env.script("claude", "exit 0");
    std::fs::write(env.work().join("plan.md"), "Files:\n- `src/a.rs`\n").unwrap();
    // The project's own hooks: Claude Code adds `--settings` hooks to them (checked against
    // Claude Code 2.1.346 by hand), so the run must leave them in place.
    let project = env.work().join(".claude/settings.json");
    std::fs::create_dir_all(project.parent().unwrap()).unwrap();
    let theirs = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"make lint"}]}]}}"#;
    std::fs::write(&project, theirs).unwrap();
    let out = env
        .run(&[
            "run",
            "--gates",
            "--task",
            "plan.md",
            "--dry-run",
            "--",
            "-p",
            "hi",
        ])
        .ok();
    let settings = dry_run_settings(&out);
    let hooks = &settings["hooks"];
    for (event, arg, matcher) in [
        // Bash can edit too: its first call takes the baselines.
        (
            "PreToolUse",
            "pre-tool",
            "Edit|Write|MultiEdit|NotebookEdit|Bash|PowerShell",
        ),
        (
            "PostToolUse",
            "post-tool",
            "Edit|Write|MultiEdit|NotebookEdit",
        ),
    ] {
        let entry = &hooks[event][0];
        assert_eq!(entry["matcher"], matcher, "{settings}");
        let h = &entry["hooks"][0];
        assert_eq!(h["type"], "command");
        assert!(
            h["command"]
                .as_str()
                .unwrap()
                .ends_with(&format!(" hook {arg}")),
            "{settings}"
        );
    }
    assert!(
        hooks["SessionStart"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .ends_with(" hook session-start"),
        "{settings}"
    );
    let stop = &hooks["Stop"][0]["hooks"][0];
    assert!(stop["command"].as_str().unwrap().ends_with(" hook stop"));
    assert_eq!(stop["timeout"], 160, "{settings}");
    assert_eq!(settings["env"]["TURBID_GATES"], "1", "{settings}");
    assert_eq!(std::fs::read_to_string(&project).unwrap(), theirs);
    assert!(settings.get("disableAllHooks").is_none(), "{settings}");
    let task = env.work().join("plan.md");
    assert_eq!(
        settings["env"]["TURBID_TASK"],
        turbid_core::fsutil::canonicalize(&task)
            .unwrap()
            .display()
            .to_string(),
        "{settings}"
    );
    assert!(out.contains("<coding_rules>"), "{out}");
    // One system prompt addition: the delegation skill, then the rules.
    assert_eq!(out.matches("--append-system-prompt").count(), 1, "{out}");
    assert!(
        out.find("Delegating to local models").unwrap() < out.find("<coding_rules>").unwrap(),
        "{out}"
    );

    // Off: none of it.
    let out = env.run(&["run", "--dry-run", "--", "-p", "hi"]).ok();
    let settings = dry_run_settings(&out);
    assert!(settings.get("hooks").is_none(), "{settings}");
    assert!(
        !out.contains("<coding_rules>") && !out.contains("TURBID_GATES"),
        "{out}"
    );

    // The feature turns them on too, also in a local-only run.
    env.write_user_config(&local_config(false, "http://127.0.0.1:9").replacen(
        "[features]\n",
        "[features]\nquality_gates = true\n",
        1,
    ));
    let out = env
        .cmd(&["run", "--local", "--dry-run"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    let out = Out(out).ok();
    assert!(dry_run_settings(&out)["hooks"]["Stop"].is_array(), "{out}");
    assert!(
        out.contains("--append-system-prompt") && out.contains("<coding_rules>"),
        "{out}"
    );
}
