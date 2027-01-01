//! End-to-end tests of the M3 commands of the `turbid` binary: `incidents`, `shadow`,
//! `improve`, learnings filed to a fake vault, the bundled Claude Code plugin `turbid run`
//! passes with `--plugin-dir`, and the new `doctor`/`init` checks. Every test runs the built
//! binary with `TURBID_HOME`, `HOME` and `TMPDIR` inside a temp dir; `claude` and vault-mcp
//! are fake scripts, git works on a temp repository, and nothing touches the network.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use turbid_core::client::ControlClient;
use turbid_core::incident::{Incident, IncidentKind, IncidentLog, IncidentState, Versions, redact};
use turbid_core::paths::Paths;
use turbid_core::protocol::{
    Hello, Method, PROTOCOL_VERSION, RpcError, RpcErrorCode, RpcRequest, RpcResponse,
    ServerMessage, ShadowRun, ShadowSample,
};
use turbid_core::types::RequestClass;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const BIN: &str = env!("CARGO_BIN_EXE_turbid");
/// Prompt text that must never reach a fixture, a log or the vault.
const SENTINEL: &str = "SENTINEL-PROMPT-TEXT-never-to-be-written-anywhere";

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in [
            env.home(),
            env.work(),
            env.bin(),
            env.tmp(),
            env.turbid_home(),
        ] {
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
    fn tmp(&self) -> PathBuf {
        self.dir.path().join("tmp")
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
    /// Writes an executable shell script into the private `bin` folder on PATH.
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let p = self.bin().join(name);
        common::script(&p, &format!("#!/bin/sh\n{body}\n"))
    }
    /// The private `bin` folder first, then the system folders (for `git`).
    fn path_var(&self) -> String {
        if cfg!(windows) {
            return common::path_with(&self.bin()).into_string().unwrap();
        }
        format!("{}:/usr/bin:/bin", self.bin().display())
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .current_dir(self.work())
            .env("TURBID_HOME", self.turbid_home())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("TMPDIR", self.tmp())
            .env("PATH", self.path_var())
            .env("NO_COLOR", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("RUST_LOG")
            .env_remove("TURBID_CLAUDE_BIN")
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
    fn incidents(&self) -> IncidentLog {
        IncidentLog::new(&self.paths().incidents_dir())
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
    fn fails(&self) -> String {
        assert_ne!(
            self.code(),
            0,
            "stdout:\n{}\nstderr:\n{}",
            self.stdout(),
            self.stderr()
        );
        self.stderr()
    }
}

/// Runs a blocking command from async tests without stalling the runtime.
async fn run_async(mut cmd: Command) -> Out {
    tokio::task::spawn_blocking(move || Out(cmd.output().unwrap()))
        .await
        .unwrap()
}

fn versions() -> Versions {
    Versions {
        turbid: "0.3.0-test".into(),
        claude_code: Some("2.1.0".into()),
        backend: Some("ollama 0.13".into()),
    }
}

/// Records an `unknown_field` incident whose redacted fixture once held [`SENTINEL`].
fn record_incident(env: &Env, field: &str) -> Incident {
    let body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": SENTINEL}],
        field: true,
    });
    env.incidents()
        .record_traced(
            IncidentKind::UnknownField,
            field,
            &format!("unknown request field `{field}`"),
            versions(),
            Some(redact(&body)),
            Some("t-123"),
        )
        .unwrap()
}

// ---- a fake daemon on the control socket ----

type Handler = Arc<dyn Fn(&Method) -> Result<Value, String> + Send + Sync>;

/// A fake daemon listening on `env`'s control socket: answers `hello`, hands every other
/// method to `handler` and records it.
struct FakeDaemon {
    seen: Arc<Mutex<Vec<Method>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn fake_daemon(env: &Env, handler: Handler) -> FakeDaemon {
    let socket = env.paths().control_socket();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = turbid_core::ipc::Listener::bind(&socket).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let handler = handler.clone();
            let seen = seen2.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: RpcRequest = serde_json::from_str(&line).unwrap();
                    let (result, error) = match &req.method {
                        Method::Hello { .. } => (
                            Some(
                                serde_json::to_value(Hello {
                                    daemon_version: "0.3.0-fake".into(),
                                    protocol: PROTOCOL_VERSION,
                                })
                                .unwrap(),
                            ),
                            None,
                        ),
                        m => {
                            seen.lock().unwrap().push(m.clone());
                            match handler(m) {
                                Ok(v) => (Some(v), None),
                                Err(message) => (
                                    None,
                                    Some(RpcError {
                                        code: RpcErrorCode::BadRequest,
                                        message,
                                    }),
                                ),
                            }
                        }
                    };
                    let msg = ServerMessage::Response(RpcResponse {
                        id: req.id,
                        result,
                        error,
                    });
                    let mut s = serde_json::to_string(&msg).unwrap();
                    s.push('\n');
                    if w.write_all(s.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    FakeDaemon { seen, task }
}

// ---- help ----

#[test]
fn help_lists_the_m3_commands() {
    let env = Env::new();
    let out = env.run(&["--help"]).ok();
    for cmd in ["incidents", "improve", "shadow"] {
        assert!(
            out.contains(&format!("  {cmd} ")),
            "{cmd} missing in:\n{out}"
        );
    }
    let out = env.run(&["run", "--help"]).ok();
    assert!(out.contains("--no-plugin"), "{out}");
}

// ---- incidents ----

#[test]
fn incidents_list_show_and_dismiss_without_a_daemon() {
    let env = Env::new();
    let out = env.run(&["incidents"]).ok();
    assert!(out.contains("no incidents"), "{out}");

    let a = record_incident(&env, "frobnicate");
    let b = record_incident(&env, "zap");
    let out = env.run(&["incidents"]).ok();
    for i in [&a, &b] {
        let row = out
            .lines()
            .find(|l| l.contains(&i.id))
            .unwrap_or_else(|| panic!("{} missing in:\n{out}", i.id));
        assert!(row.contains("open"), "{row}");
        assert!(row.contains("unknown_field"), "{row}");
        assert!(row.contains(&i.title), "{row}");
    }
    assert_eq!(env.run(&["incidents", "list"]).ok(), out);

    let out = env.run(&["incidents", "show", &a.id]).ok();
    assert!(out.contains(&a.title), "{out}");
    assert!(out.contains("0.3.0-test"), "{out}");
    assert!(out.contains("t-123"), "{out}");
    assert!(out.contains("\"frobnicate\": true"), "{out}");
    assert!(out.contains("<redacted"), "{out}");
    assert!(!out.contains(SENTINEL), "{out}");
    assert!(out.contains(&format!("turbid improve {}", a.id)), "{out}");

    let out = env.run(&["incidents", "dismiss", &a.id]).ok();
    assert!(out.contains("dismissed"), "{out}");
    assert_eq!(
        env.incidents().get(&a.id).unwrap().unwrap().state,
        IncidentState::Dismissed
    );
    assert_eq!(
        env.incidents().get(&b.id).unwrap().unwrap().state,
        IncidentState::Open
    );

    let err = env.run(&["incidents", "show", "i-ffffffff"]).fails();
    assert!(err.contains("no incident i-ffffffff"), "{err}");
    let err = env.run(&["incidents", "dismiss", "../etc"]).fails();
    assert!(err.contains("not an incident id"), "{err}");
}

#[tokio::test]
async fn incidents_use_the_daemon_when_one_runs() {
    let env = Env::new();
    let on_disk = record_incident(&env, "frobnicate");
    let mut from_daemon = on_disk.clone();
    from_daemon.id = "i-0badcafe".into();
    from_daemon.title = "only the daemon knows this one".into();
    let listed = from_daemon.clone();
    let fake = fake_daemon(
        &env,
        Arc::new(move |m| match m {
            Method::Incidents { .. } => Ok(serde_json::to_value(vec![listed.clone()]).unwrap()),
            Method::SetIncidentState { id, state } => {
                let mut i = listed.clone();
                i.id = id.clone();
                i.state = *state;
                Ok(serde_json::to_value(i).unwrap())
            }
            other => Err(format!("unexpected {other:?}")),
        }),
    );
    let out = run_async(env.cmd(&["incidents"])).await.ok();
    assert!(out.contains("only the daemon knows this one"), "{out}");
    let out = run_async(env.cmd(&["incidents", "dismiss", "i-0badcafe"]))
        .await
        .ok();
    assert!(out.contains("dismissed i-0badcafe"), "{out}");
    let seen = fake.seen.lock().unwrap().clone();
    assert!(
        seen.contains(&Method::SetIncidentState {
            id: "i-0badcafe".into(),
            state: IncidentState::Dismissed
        }),
        "{seen:?}"
    );
    // The file of the incident the daemon handled is left to the daemon.
    assert_eq!(
        env.incidents().get(&on_disk.id).unwrap().unwrap().state,
        IncidentState::Open
    );
}

#[tokio::test]
async fn incidents_fall_back_to_the_folder_when_the_daemon_cannot_answer() {
    let env = Env::new();
    let a = record_incident(&env, "frobnicate");
    let _fake = fake_daemon(
        &env,
        Arc::new(|_| Err("this daemon does not implement that method yet; update turbid".into())),
    );
    let out = run_async(env.cmd(&["incidents"])).await.ok();
    assert!(out.contains(&a.id), "{out}");
    run_async(env.cmd(&["incidents", "dismiss", &a.id]))
        .await
        .ok();
    assert_eq!(
        env.incidents().get(&a.id).unwrap().unwrap().state,
        IncidentState::Dismissed
    );
}

// ---- shadow ----

fn shadow_run(id: &str) -> ShadowRun {
    ShadowRun {
        id: id.into(),
        target: "local:qwen8b".parse().unwrap(),
        class: RequestClass::Auxiliary,
        ts_ms: 1_700_000_000_000,
        samples: 2,
        agreed: 1,
        agreement: 0.5,
        details: vec![
            ShadowSample {
                capture_id: "c-1".into(),
                agreed: true,
                reason: "similar text".into(),
            },
            ShadowSample {
                capture_id: "c-2".into(),
                agreed: false,
                reason: "empty answer".into(),
            },
        ],
    }
}

#[tokio::test]
async fn shadow_starts_a_run_and_prints_its_agreement_table() {
    let env = Env::new();
    let polls = Arc::new(Mutex::new(0u32));
    let polls2 = polls.clone();
    let fake = fake_daemon(
        &env,
        Arc::new(move |m| match m {
            Method::Shadow { .. } => Ok(json!("s-42")),
            Method::ShadowRuns => {
                // The run shows up on the second poll, as if it finished in the background.
                let mut n = polls2.lock().unwrap();
                *n += 1;
                let runs = if *n < 2 {
                    vec![shadow_run("s-old")]
                } else {
                    vec![shadow_run("s-42"), shadow_run("s-old")]
                };
                Ok(serde_json::to_value(runs).unwrap())
            }
            other => Err(format!("unexpected {other:?}")),
        }),
    );
    let out = run_async(env.cmd(&["shadow", "local:qwen8b", "--class", "auxiliary", "-n", "2"]))
        .await
        .ok();
    assert!(out.contains("s-42"), "{out}");
    assert!(out.contains("1/2"), "{out}");
    assert!(out.contains("50%"), "{out}");
    assert!(out.contains("c-1") && out.contains("similar text"), "{out}");
    assert!(out.contains("c-2") && out.contains("empty answer"), "{out}");
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(
        seen[0],
        Method::Shadow {
            target: "local:qwen8b".parse().unwrap(),
            class: RequestClass::Auxiliary,
            n: Some(2)
        }
    );
    assert!(*polls.lock().unwrap() >= 2);
}

#[tokio::test]
async fn shadow_runs_lists_every_run() {
    let env = Env::new();
    let _fake = fake_daemon(
        &env,
        Arc::new(|m| match m {
            Method::ShadowRuns => {
                Ok(serde_json::to_value(vec![shadow_run("s-1"), shadow_run("s-2")]).unwrap())
            }
            other => Err(format!("unexpected {other:?}")),
        }),
    );
    let out = run_async(env.cmd(&["shadow", "runs"])).await.ok();
    for id in ["s-1", "s-2"] {
        let row = out
            .lines()
            .find(|l| l.contains(id))
            .unwrap_or_else(|| panic!("{id} missing in:\n{out}"));
        assert!(row.contains("local:qwen8b"), "{row}");
        assert!(row.contains("auxiliary"), "{row}");
        assert!(row.contains("50%"), "{row}");
    }
}

#[test]
fn shadow_needs_a_daemon_and_a_known_class() {
    let env = Env::new();
    let err = env
        .run(&["shadow", "local:qwen8b", "--class", "auxiliary"])
        .fails();
    assert!(err.contains("no turbid daemon"), "{err}");
    let err = env
        .run(&["shadow", "local:qwen8b", "--class", "nonsense"])
        .fails();
    assert!(err.contains("not a request class"), "{err}");
    let err = env.run(&["shadow", "local:qwen8b"]).fails();
    assert!(err.contains("--class"), "{err}");
}

// ---- improve ----

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A temp git repository shaped like a Turbid-Harness checkout, on branch `main`.
fn turbid_checkout(env: &Env) -> PathBuf {
    let repo = env.dir.path().join("turbid-harness");
    std::fs::create_dir_all(repo.join("crates/turbid-daemon/tests")).unwrap();
    std::fs::write(repo.join("CLAUDE.md"), "# rules\n").unwrap();
    std::fs::write(repo.join("crates/turbid-daemon/tests/keep"), "").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "chore: init"]);
    repo
}

/// A fake `claude` that records its argv (one per line) and working directory, prints a
/// pull request URL like `gh pr create` would, and exits with `code`.
fn fake_claude(env: &Env, code: i32) -> (PathBuf, PathBuf) {
    fake_claude_saying(
        env,
        code,
        "opened https://github.com/andreymudri/Turbid-Harness/pull/42",
    )
}

/// A fake claude that records its argv and cwd, prints `line` and exits with `code`.
fn fake_claude_saying(env: &Env, code: i32, line: &str) -> (PathBuf, PathBuf) {
    let record = env.dir.path().join("claude-argv");
    let script = env.script(
        "fake-claude",
        &format!(
            "{{ pwd -W 2>/dev/null || pwd; }} > '{rec}.cwd'\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{rec}'\n\
             echo '{line}'\nexit {code}",
            rec = record.display()
        ),
    );
    (script, record)
}

/// The worktree `improve` printed (`  worktree  <path>`), checked to be a fresh name in the
/// private `<data_dir>/improve` for `id`.
fn worktree_in(env: &Env, out: &str, id: &str) -> PathBuf {
    let line = out
        .lines()
        .find_map(|l| l.trim_start().strip_prefix("worktree"))
        .unwrap_or_else(|| panic!("no worktree line in {out}"));
    let path = PathBuf::from(line.trim());
    assert_eq!(
        path.parent(),
        Some(env.paths().data_dir.join("improve").as_path()),
        "{out}"
    );
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with(&format!("improve-{id}-")), "{name}");
    path
}

fn improve_config(repo: &Path, claude: &Path, extra: &str) -> String {
    format!(
        "[features]\nvault = false\ngpu_scheduler = false\n\n[self_repair]\nrepo = {}\nclaude = [{}]\n{extra}",
        toml::Value::String(repo.display().to_string()),
        toml::Value::String(claude.display().to_string()),
    )
}

#[test]
fn improve_refuses_when_self_repair_is_off_or_has_no_checkout() {
    let env = Env::new();
    let (claude, _) = fake_claude(&env, 0);
    let repo = turbid_checkout(&env);
    record_incident(&env, "frobnicate");

    env.write_user_config(&format!("{}\n[features]\nself_repair = \"off\"\n", "# off"));
    let err = env.run(&["improve"]).fails();
    assert!(err.contains("self_repair"), "{err}");
    assert!(err.contains("off"), "{err}");

    env.write_user_config("[features]\nvault = false\n");
    let err = env.run(&["improve"]).fails();
    assert!(err.contains("self_repair.repo"), "{err}");

    let not_turbid = env.dir.path().join("elsewhere");
    std::fs::create_dir_all(&not_turbid).unwrap();
    git(&not_turbid, &["init", "-q"]);
    env.write_user_config(&improve_config(&not_turbid, &claude, ""));
    let err = env.run(&["improve"]).fails();
    assert!(err.contains("Turbid-Harness"), "{err}");

    let not_git = env.dir.path().join("plain");
    std::fs::create_dir_all(not_git.join("crates/turbid-daemon")).unwrap();
    env.write_user_config(&improve_config(&not_git, &claude, ""));
    let err = env.run(&["improve"]).fails();
    assert!(err.contains("git checkout"), "{err}");

    // The repo exists and is a checkout: nothing to do without open incidents.
    env.write_user_config(&improve_config(&repo, &claude, ""));
    for i in env.incidents().list().unwrap() {
        env.incidents()
            .set_state(&i.id, IncidentState::Dismissed)
            .unwrap();
    }
    let out = env.run(&["improve"]).ok();
    assert!(out.contains("no open incidents"), "{out}");
}

#[test]
fn improve_dry_run_prints_the_plan_and_runs_nothing() {
    let env = Env::new();
    let (claude, record) = fake_claude(&env, 0);
    let repo = turbid_checkout(&env);
    env.write_user_config(&improve_config(&repo, &claude, ""));
    let incident = record_incident(&env, "frobnicate");

    let out = env.run(&["improve", "--dry-run"]).ok();
    let branch = format!("improve/{}", incident.id);
    let worktree = worktree_in(&env, &out, &incident.id);
    assert!(out.contains(&branch), "{out}");
    assert!(
        out.contains(&format!(
            "crates/turbid-daemon/tests/fixtures/conformance/incident-{}.json",
            incident.id
        )),
        "{out}"
    );
    assert!(out.contains("worktree add -b"), "{out}");
    assert!(out.contains("--permission-mode acceptEdits"), "{out}");
    assert!(out.contains("--max-turns 40"), "{out}");
    assert!(out.contains(&claude.display().to_string()), "{out}");
    assert!(!worktree.exists());
    assert!(!record.exists());
    assert!(git(&repo, &["branch", "--list", &branch]).trim().is_empty());
    assert_eq!(
        env.incidents().get(&incident.id).unwrap().unwrap().state,
        IncidentState::Open
    );
}

#[test]
fn improve_drafts_a_fix_in_a_new_worktree() {
    let env = Env::new();
    let (claude, record) = fake_claude(&env, 0);
    let repo = turbid_checkout(&env);
    env.write_user_config(&improve_config(&repo, &claude, "max_turns = 7\n"));
    let incident = record_incident(&env, "frobnicate");

    let out = env.run(&["improve", &incident.id]).ok();
    let branch = format!("improve/{}", incident.id);
    let worktree = worktree_in(&env, &out, &incident.id);
    // Its parent is private to this user.
    let mode =
        turbid_core::fsutil::mode_of(&std::fs::metadata(worktree.parent().unwrap()).unwrap());
    assert!(mode.is_none_or(|m| m == 0o700), "{mode:?}");

    // The worktree is on the new branch, made from main, and left for review.
    assert!(worktree.is_dir(), "{out}");
    assert_eq!(
        git(&worktree, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        branch
    );
    assert_eq!(
        git(&worktree, &["rev-parse", "HEAD"]),
        git(&repo, &["rev-parse", "main"])
    );
    // The redacted fixture is in the worktree, without prompt text.
    let fixture = worktree.join(format!(
        "crates/turbid-daemon/tests/fixtures/conformance/incident-{}.json",
        incident.id
    ));
    let text = std::fs::read_to_string(&fixture).unwrap();
    assert!(!text.contains(SENTINEL), "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["name"], format!("incident-{}", incident.id));
    assert_eq!(v["incident"]["id"], incident.id);
    assert_eq!(v["incident"]["kind"], "unknown_field");
    assert_eq!(v["fixture"]["frobnicate"], true);

    // claude ran headless in the worktree with the prompt and the limits.
    let cwd = std::fs::read_to_string(record.with_extension("cwd")).unwrap();
    assert_eq!(
        std::fs::canonicalize(cwd.trim()).unwrap(),
        std::fs::canonicalize(&worktree).unwrap()
    );
    let argv = std::fs::read_to_string(&record).unwrap();
    let argv: Vec<&str> = argv.lines().collect();
    assert_eq!(argv[0], "-p");
    let rest = argv.join("\n");
    assert!(rest.contains(&incident.id), "{rest}");
    assert!(rest.contains("CLAUDE.md"), "{rest}");
    assert!(rest.contains("fail"), "{rest}");
    assert!(rest.to_lowercase().contains("draft"), "{rest}");
    assert!(rest.contains("never merge"), "{rest}");
    assert!(rest.contains("Co-Authored-By"), "{rest}");
    let tail = &argv[argv.len() - 4..];
    assert_eq!(
        tail,
        ["--max-turns", "7", "--permission-mode", "acceptEdits"]
    );

    assert!(
        out.contains("https://github.com/andreymudri/Turbid-Harness/pull/42"),
        "{out}"
    );
    assert!(
        out.contains("exited with 0") || out.contains("exit 0"),
        "{out}"
    );
    assert_eq!(
        env.incidents().get(&incident.id).unwrap().unwrap().state,
        IncidentState::Drafted
    );
}

#[test]
fn improve_keeps_the_incident_open_when_claude_fails() {
    let env = Env::new();
    let (claude, _) = fake_claude(&env, 3);
    let repo = turbid_checkout(&env);
    env.write_user_config(&improve_config(&repo, &claude, ""));
    let incident = record_incident(&env, "frobnicate");
    let out = env.run(&["improve"]);
    assert_eq!(out.code(), 1, "{}", out.stdout());
    assert!(out.stderr().contains("exited with 3"), "{}", out.stderr());
    assert_eq!(
        env.incidents().get(&incident.id).unwrap().unwrap().state,
        IncidentState::Open
    );
    // The worktree stays for a look at what happened.
    assert!(worktree_in(&env, &out.stdout(), &incident.id).is_dir());
}

#[test]
fn improve_keeps_the_incident_open_when_claude_opens_no_pull_request() {
    let env = Env::new();
    let (claude, _) = fake_claude_saying(&env, 0, "I gave up; nothing was pushed");
    let repo = turbid_checkout(&env);
    let vault = fake_vault(&env, "vault_search,vault_learn", true);
    let extra = vault
        .as_ref()
        .map(|(v, _)| format!("\n{v}"))
        .unwrap_or_default();
    env.write_user_config(&improve_config(&repo, &claude, &extra));
    let incident = record_incident(&env, "frobnicate");
    let out = env.run(&["improve", &incident.id, "--yes"]);
    assert_ne!(out.code(), 0, "{}", out.stdout());
    let all = format!("{}{}", out.stdout(), out.stderr());
    assert!(all.contains("no pull request"), "{all}");
    let worktree = all
        .lines()
        .find(|l| l.contains("worktree") && l.contains("improve-"))
        .unwrap_or_default();
    assert!(!worktree.is_empty(), "the worktree is not named: {all}");
    assert_eq!(
        env.incidents().get(&incident.id).unwrap().unwrap().state,
        IncidentState::Open
    );
    if let Some((_, log)) = vault {
        let calls = vault_calls(&log);
        assert!(
            calls.iter().all(|c| c["name"] != "vault_learn"),
            "{calls:?}"
        );
    }
}

#[test]
fn improve_takes_one_incident_unless_all() {
    let env = Env::new();
    let (claude, _) = fake_claude(&env, 0);
    let repo = turbid_checkout(&env);
    env.write_user_config(&improve_config(&repo, &claude, ""));
    let a = record_incident(&env, "frobnicate");
    let b = record_incident(&env, "zap");

    let out = env.run(&["improve", "--dry-run"]).ok();
    let planned = [&a, &b]
        .iter()
        .filter(|i| out.contains(&format!("improve/{}", i.id)))
        .count();
    assert_eq!(planned, 1, "{out}");
    assert!(out.contains("--all"), "{out}");

    let out = env.run(&["improve", "--dry-run", "--all"]).ok();
    for i in [&a, &b] {
        assert!(out.contains(&format!("improve/{}", i.id)), "{out}");
    }
    let err = env.run(&["improve", "--dry-run", &a.id, &b.id]).fails();
    assert!(err.contains("--all"), "{err}");
    let err = env.run(&["improve", "--dry-run", "i-ffffffff"]).fails();
    assert!(err.contains("no incident i-ffffffff"), "{err}");
}

// ---- learnings ----

/// The `python3` this test process sees, for the fake vault-mcp.
fn python3() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let name = if cfg!(windows) {
        "python.exe"
    } else {
        "python3"
    };
    // The Microsoft Store's stand-in for a missing Python starts nothing.
    std::env::split_paths(&path)
        .filter(|d| !d.ends_with("WindowsApps"))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// A fake vault-mcp speaking MCP over stdio: offers `tools`, logs `started` and every
/// `tools/call` params object to `log`, and answers a preview with "PREVIEW: <title>". Like the
/// real one it refuses a `vault_learn` whose arguments do not fit its schema.
const FAKE_VAULT: &str = r#"
import json, sys
LEARN = json.loads(r'''LEARN_SCHEMA''')
log, tools = sys.argv[1], [t for t in sys.argv[2].split(",") if t]
with open(log, "a") as f:
    f.write("started\n")
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    if mid is None:
        continue
    m = msg.get("method")
    if m == "initialize":
        result = {"protocolVersion": msg["params"]["protocolVersion"],
                  "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fake-vault", "version": "0"}}
    elif m == "tools/list":
        result = {"tools": [{"name": t, "description": "fake",
                             "inputSchema": LEARN if t == "vault_learn" else {"type": "object"}}
                            for t in tools]}
    elif m == "tools/call":
        p = msg["params"]
        with open(log, "a") as f:
            f.write(json.dumps(p) + "\n")
        a = p.get("arguments") or {}
        text = ("PREVIEW: " if a.get("preview") else "filed: ") + str(a.get("title"))
        bad = p["name"] == "vault_learn" and (
            [k + ": required field" for k in LEARN["required"] if not a.get(k)]
            + ["unknown argument: " + k for k in a if k not in LEARN["properties"]]
            + ([] if a.get("confirm_new_domain") is True else ["the domain does not exist"]))
        if bad:
            text = "; ".join(bad)
        result = {"content": [{"type": "text", "text": text}], "isError": bool(bad)}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": mid,
                          "error": {"code": -32601, "message": "unknown"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)
"#;

/// `[vault]` config for the fake vault offering `tools`; the log path is returned.
fn fake_vault(env: &Env, tools: &str, learn: bool) -> Option<(String, PathBuf)> {
    let Some(python) = python3() else {
        // Under CI a missing python3 must fail, not pass the test without checking anything.
        assert!(
            std::env::var_os("CI").is_none(),
            "python3 is not on PATH, and CI is set: the fake vault-mcp needs python3 in CI (install it in the job)"
        );
        eprintln!("skipping: python3 is not on PATH (set CI to make this a failure)");
        return None;
    };
    let script = env.dir.path().join("fake_vault.py");
    let schema = include_str!("../../turbid-mcp/tests/fixtures/vault_learn.schema.json");
    std::fs::write(&script, FAKE_VAULT.replace("LEARN_SCHEMA", schema)).unwrap();
    let log = env.dir.path().join("vault.log");
    let command = json!([python, script, log, tools]);
    Some((
        format!("[vault]\ncommand = {command}\nlearn = {learn}\nlearn_domain = \"turbid-test\"\n"),
        log,
    ))
}

/// The `tools/call` params the fake vault received.
fn vault_calls(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn improve_files_a_learning_after_a_preview_only_with_yes() {
    let env = Env::new();
    let (claude, _) = fake_claude(&env, 0);
    let repo = turbid_checkout(&env);
    let Some((vault, log)) = fake_vault(&env, "vault_search,vault_learn", true) else {
        return;
    };
    env.write_user_config(&improve_config(&repo, &claude, &format!("\n{vault}")));
    let a = record_incident(&env, "frobnicate");

    // Without --yes and with no terminal to ask, only the preview is made.
    let out = env.run(&["improve", &a.id]).ok();
    assert!(out.contains("PREVIEW: "), "{out}");
    let calls = vault_calls(&log);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["name"], "vault_learn");
    assert_eq!(calls[0]["arguments"]["preview"], true);
    assert_eq!(calls[0]["arguments"]["domain"], "turbid-test");
    let body = calls[0]["arguments"]["insight"].as_str().unwrap();
    assert!(body.contains(&format!("improve/{}", a.id)), "{body}");
    assert!(!body.contains(SENTINEL), "{body}");

    let b = record_incident(&env, "zap");
    let out = env.run(&["improve", &b.id, "--yes"]).ok();
    assert!(out.contains("filed: "), "{out}");
    let calls = vault_calls(&log);
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[1]["arguments"]["preview"], true);
    assert_eq!(calls[2]["arguments"]["preview"], false);
    assert_eq!(
        calls[2]["arguments"]["title"],
        calls[1]["arguments"]["title"]
    );
    // Named by the incident's id and kind, never its (possibly model-made) title.
    let title = calls[2]["arguments"]["title"].as_str().unwrap();
    assert!(title.contains(&b.id), "{title}");
    assert!(!title.contains(&b.title), "{title}");
}

#[test]
fn nothing_reaches_the_vault_while_learn_is_off() {
    let env = Env::new();
    let (claude, _) = fake_claude(&env, 0);
    let repo = turbid_checkout(&env);
    let Some((vault, log)) = fake_vault(&env, "vault_search,vault_learn", false) else {
        return;
    };
    env.write_user_config(&improve_config(&repo, &claude, &format!("\n{vault}")));
    let a = record_incident(&env, "frobnicate");
    env.run(&["improve", &a.id, "--yes"]).ok();
    assert!(!log.exists(), "the vault was started");
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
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
async fn an_approved_proposal_is_filed_as_a_learning() {
    let env = Env::new();
    let Some((vault, log)) = fake_vault(&env, "vault_search,vault_learn", true) else {
        return;
    };
    let original =
        format!("[features]\nvault = false\ngpu_scheduler = false\ntuner = false\n\n{vault}");
    env.write_user_config(&original);
    let changed = original.replace("tuner = false\n", "tuner = false\ncache_sticky = false\n");
    save_proposal(&env, "p-0123456789ab", &changed);
    let _daemon = env.daemon().await;

    let out = run_async(env.cmd(&["proposals", "approve", "p-0123456789ab", "--yes"]))
        .await
        .ok();
    assert!(out.contains("approved"), "{out}");
    assert!(out.contains("PREVIEW: "), "{out}");
    let calls = vault_calls(&log);
    assert_eq!(calls.len(), 2, "{calls:?}");
    let args = &calls[1]["arguments"];
    assert_eq!(args["preview"], false);
    assert_eq!(
        args["title"],
        "Turbid: route auxiliary locally (p-0123456789ab)"
    );
    let body = args["insight"].as_str().unwrap();
    assert!(body.contains("succeeded locally 40 times"), "{body}");
    assert!(body.contains("2 traces"), "{body}");
    assert!(body.contains("+cache_sticky = false"), "{body}");
}

#[tokio::test]
async fn probing_a_first_seen_model_files_a_learning_after_a_preview() {
    let env = Env::new();
    let Some((vault, log)) = fake_vault(&env, "vault_search,vault_learn", true) else {
        return;
    };
    let server = MockServer::start().await;
    for (p, body) in [
        ("/health", json!({})),
        ("/version", json!({"version": "0.11.0"})),
        (
            "/v1/models",
            json!({"object": "list", "data": [{"id": "qwen3-probe", "object": "model"}]}),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "qwen3-probe",
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn", "stop_sequence": null,
            "usage": {"input_tokens": 5, "output_tokens": 1}
        })))
        .mount(&server)
        .await;
    env.write_user_config(&format!(
        "[features]\nvault = false\ngpu_scheduler = false\ntuner = false\n\n\
         [backends.gpu]\nkind = \"vllm\"\nurl = \"{}\"\nmodel = \"qwen3-probe\"\ncontext = 8192\n\n{vault}",
        server.uri()
    ));
    let _daemon = env.daemon().await;

    let out = run_async(env.cmd(&["probe", "local:gpu", "--yes"]))
        .await
        .ok();
    assert!(out.contains("PREVIEW: "), "{out}");
    assert!(out.contains("filed: "), "{out}");
    let calls = vault_calls(&log);
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        calls.iter().all(|c| c["name"] == "vault_learn"),
        "{calls:?}"
    );
    assert_eq!(calls[0]["arguments"]["preview"], true);
    assert_eq!(calls[1]["arguments"]["preview"], false);
    assert_eq!(
        calls[1]["arguments"]["title"],
        "Turbid: probe of qwen3-probe on local:gpu"
    );
    assert_eq!(
        calls[0]["arguments"]["title"],
        calls[1]["arguments"]["title"]
    );
    let body = calls[1]["arguments"]["insight"].as_str().unwrap();
    assert!(body.contains("for the first time"), "{body}");
    assert!(body.contains("cases passed"), "{body}");

    // The same model probed again is not news: nothing more is filed.
    run_async(env.cmd(&["probe", "local:gpu", "--yes"]))
        .await
        .ok();
    assert_eq!(vault_calls(&log).len(), 2);
}

// ---- turbid run and the bundled plugin ----

const PLUGIN_FILES: [&str; 7] = [
    ".claude-plugin/plugin.json",
    "commands/status.md",
    "commands/why.md",
    "commands/pin.md",
    "commands/local.md",
    "commands/auto.md",
    "commands/proposals.md",
];

/// `npm install -g` leaves the daemon from before running.
#[tokio::test(flavor = "multi_thread")]
async fn another_versions_daemon_is_named_by_run_and_doctor() {
    for (version, told) in [("0.0.1", true), (env!("CARGO_PKG_VERSION"), false)] {
        let env = Env::new();
        env.write_user_config("[features]\nvault = false\ngpu_scheduler = false\n");
        env.script("claude", "exit 0");
        let status = json!({"daemon_version": version, "uptime_s": 1, "mode": "auto",
            "auth": "subscription", "features": {}, "backends": [], "gpu_paused": null,
            "repo_file": null});
        let _daemon = fake_daemon(
            &env,
            Arc::new(move |m| match m {
                Method::Status => Ok(status.clone()),
                _ => Err("not here".into()),
            }),
        );
        let out = run_async(env.cmd(&["run", "--", "-p", "hi"])).await;
        let said = format!("{}{}", out.stdout(), out.stderr());
        assert_eq!(said.contains("turbid daemon stop"), told, "{said}");
        let out = run_async(env.cmd(&["doctor"])).await.stdout();
        let line = out.lines().find(|l| l.contains("daemon: ")).unwrap();
        assert_eq!(line.starts_with("warn"), told, "{out}");
        assert_eq!(out.contains("turbid daemon stop"), told, "{out}");
    }
}

#[tokio::test]
async fn run_writes_the_bundled_plugin_and_passes_its_dir() {
    let env = Env::new();
    env.write_user_config("[features]\nvault = false\ngpu_scheduler = false\n");
    let _daemon = env.daemon().await;
    let argv_file = env.dir.path().join("argv");
    env.script(
        "claude",
        &format!(
            "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\nexit 0",
            argv_file.display()
        ),
    );
    let plugin_dir = env.paths().data_dir.join("claude-plugin");

    // A dry run shows the flag but writes nothing.
    let out = run_async(env.cmd(&["run", "--dry-run"])).await.ok();
    assert!(
        out.contains(&format!(
            "' --plugin-dir {}\n",
            common::printed(&plugin_dir)
        )),
        "{out}"
    );
    assert!(!plugin_dir.exists());

    run_async(env.cmd(&["run", "--", "-p", "hi"])).await.ok();
    let argv = std::fs::read_to_string(&argv_file).unwrap();
    let lines: Vec<&str> = argv.lines().collect();
    let at = lines.iter().position(|a| *a == "--plugin-dir").unwrap();
    assert_eq!(lines[at + 1], plugin_dir.display().to_string());
    assert_eq!(&lines[lines.len() - 2..], ["-p", "hi"]);
    for f in PLUGIN_FILES {
        let p = plugin_dir.join(f);
        let mode = turbid_core::fsutil::mode_of(&std::fs::metadata(&p).unwrap());
        assert!(mode.is_none_or(|m| m == 0o644), "{f}");
    }
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(plugin_dir.join(".claude-plugin/plugin.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["name"], "turbid");
    assert_eq!(manifest["version"], "0.3.0");
    // The commands run this turbid by its absolute path, so they work with turbid off PATH.
    let exe = turbid_core::fsutil::canonicalize(Path::new(env!("CARGO_BIN_EXE_turbid"))).unwrap();
    let exe = common::sh_path(&exe);
    assert!(Path::new(&exe).is_absolute());
    for f in PLUGIN_FILES.iter().filter(|f| f.starts_with("commands/")) {
        let text = std::fs::read_to_string(plugin_dir.join(f)).unwrap();
        assert!(
            text.contains(&format!("allowed-tools: Bash({exe}:*)\n")),
            "{f}: {text}"
        );
        assert!(text.contains(&format!("!`{exe} ")), "{f}: {text}");
        assert!(!text.contains("!`turbid "), "{f}: {text}");
    }

    // A changed file is put back on the next run.
    let status = plugin_dir.join("commands/status.md");
    let shipped = std::fs::read_to_string(&status).unwrap();
    std::fs::write(&status, "tampered").unwrap();
    run_async(env.cmd(&["run", "--", "-p", "hi"])).await.ok();
    assert_eq!(std::fs::read_to_string(&status).unwrap(), shipped);

    // --no-plugin leaves it out.
    run_async(env.cmd(&["run", "--no-plugin", "--", "-p", "hi"]))
        .await
        .ok();
    let argv = std::fs::read_to_string(&argv_file).unwrap();
    assert!(!argv.lines().any(|a| a == "--plugin-dir"), "{argv}");
}

#[test]
fn run_api_key_mode_passes_the_plugin_dir_too() {
    let env = Env::new();
    env.write_user_config("auth = \"api-key\"\n[features]\nvault = false\n");
    env.script("claude", "exit 0");
    let out = Out(env
        .cmd(&["run", "--dry-run"])
        .env("ANTHROPIC_API_KEY", "sk-test")
        .output()
        .unwrap());
    let out = out.ok();
    assert!(out.contains("ANTHROPIC_BASE_URL="), "{out}");
    assert!(out.contains("--plugin-dir "), "{out}");
}

// ---- doctor and init ----

#[test]
fn doctor_checks_self_repair_plugins_otel_and_vault_learn() {
    let env = Env::new();
    let not_a_checkout = env.dir.path().join("nowhere");
    let plain = env.dir.path().join("plugin-not-executable");
    std::fs::write(&plain, "#!/bin/sh\n").unwrap();
    turbid_core::fsutil::set_mode(&plain, 0o644).unwrap();
    let good = env.script("good-plugin", "exit 0");
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let otel = format!("http://{}/v1/traces", l.local_addr().unwrap());
    drop(l);
    let vault = fake_vault(&env, "vault_search,vault_status", true)
        .map(|(v, _)| v)
        .unwrap_or_default();
    env.write_user_config(&format!(
        "[features]\ngpu_scheduler = false\nsocket_activation = false\notel = true\n\n\
         [self_repair]\nrepo = {repo}\n\n[otel]\nendpoint = {otel}\n\n\
         [plugins]\nroute = [{good}, {plain}, {missing}]\n\n{vault}",
        repo = toml::Value::String(not_a_checkout.display().to_string()),
        otel = toml::Value::String(otel.clone()),
        good = toml::Value::String(good.display().to_string()),
        plain = toml::Value::String(plain.display().to_string()),
        missing = toml::Value::String("/nonexistent/turbid-plugin".into()),
    ));
    let out = env.run(&["doctor"]);
    let text = out.stdout();
    let line = |needle: &str| -> String {
        text.lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line with {needle} in:\n{text}"))
            .to_owned()
    };
    assert!(line("self_repair").starts_with("FAIL"), "{text}");
    assert!(line(&otel).starts_with("warn"), "{text}");
    assert!(
        line(&good.display().to_string()).starts_with("ok"),
        "{text}"
    );
    assert!(
        line(&plain.display().to_string()).starts_with("FAIL"),
        "{text}"
    );
    assert!(
        line("/nonexistent/turbid-plugin").starts_with("FAIL"),
        "{text}"
    );
    if !vault.is_empty() {
        assert!(line("vault_learn").starts_with("warn"), "{text}");
    }
    assert_eq!(out.code(), 1);
}

/// The `doctor` line about learnings, for a vault that answers as the real one or, with
/// `other`, one that wants a field turbid does not send.
fn doctor_on_learnings(other: bool) -> Option<(String, Vec<Value>)> {
    let env = Env::new();
    let (vault, log) = fake_vault(&env, "vault_search,vault_learn", true)?;
    if other {
        let script = env.dir.path().join("fake_vault.py");
        let text = std::fs::read_to_string(&script).unwrap();
        std::fs::write(&script, text.replace("\"insight\"", "\"lesson\"")).unwrap();
    }
    env.write_user_config(&format!("[features]\ngpu_scheduler = false\n\n{vault}"));
    let text = env.run(&["doctor"]).stdout();
    let line = text.lines().find(|l| l.contains("vault.learn"));
    let line = line.unwrap_or_else(|| panic!("nothing on learnings in:\n{text}"));
    Some((line.to_owned(), vault_calls(&log)))
}

#[test]
fn doctor_tries_a_learning_with_a_preview() {
    let Some((line, calls)) = doctor_on_learnings(false) else {
        return;
    };
    assert!(line.starts_with("ok"), "{line}");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["arguments"]["preview"], true);
}

#[test]
fn doctor_warns_when_the_vault_refuses_learnings() {
    let Some((line, _)) = doctor_on_learnings(true) else {
        return;
    };
    assert!(line.starts_with("warn"), "{line}");
    assert!(line.contains("lesson: required field"), "{line}");
}

#[test]
fn doctor_passes_a_turbid_checkout_for_self_repair() {
    let env = Env::new();
    let repo = turbid_checkout(&env);
    env.write_user_config(&format!(
        "[features]\nvault = false\ngpu_scheduler = false\nsocket_activation = false\n\n\
         [self_repair]\nrepo = {}\n",
        toml::Value::String(repo.display().to_string())
    ));
    let out = env.run(&["doctor"]).stdout();
    let line = out
        .lines()
        .find(|l| l.contains("self_repair"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(line.starts_with("ok"), "{out}");
}

#[test]
fn doctor_checks_a_compat_backend_instead_of_skipping_it() {
    let env = Env::new();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    env.write_user_config(&format!(
        "[features]\nvault = false\ngpu_scheduler = false\nsocket_activation = false\n\n\
         [backends.big]\nkind = \"vllm\"\nurl = \"{url}\"\nmodel = \"Qwen/Qwen3-32B\"\n"
    ));
    let out = env.run(&["doctor"]).stdout();
    assert!(!out.contains("later milestone"), "{out}");
    let line = out
        .lines()
        .find(|l| l.contains("backend big"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(line.starts_with("FAIL"), "{out}");
    assert!(line.contains("vLLM"), "{out}");
}

#[tokio::test]
async fn init_detects_a_vllm_server() {
    let env = Env::new();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/health"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version": "0.11.0"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [{"id": "Qwen/Qwen3-32B", "object": "model", "owned_by": "vllm",
                      "max_model_len": 32768}]
        })))
        .mount(&server)
        .await;
    let out = run_async(env.cmd(&["init", "--yes", "--detect-url", &server.uri()]))
        .await
        .ok();
    assert!(out.contains("vLLM"), "{out}");
    let config = std::fs::read_to_string(env.user_config()).unwrap();
    assert!(config.contains("kind = \"vllm\""), "{config}");
    assert!(config.contains("model = \"Qwen/Qwen3-32B\""), "{config}");
    let checked = env.run(&["config", "check"]);
    checked.ok();
}

#[test]
fn improve_leaves_out_incidents_of_requests_kept_local() {
    let env = Env::new();
    let (claude, _) = fake_claude(&env, 0);
    let repo = turbid_checkout(&env);
    env.write_user_config(&improve_config(&repo, &claude, ""));
    let local = env
        .incidents()
        .record_traced(
            IncidentKind::GuardFailure,
            "qwen: invalid tool call",
            "local model qwen: invalid tool call",
            versions(),
            Some(json!({"request": {}, "local_only": true})),
            Some("t-9"),
        )
        .unwrap();
    let out = env.run(&["improve", "--dry-run"]).ok();
    assert!(out.contains("no open incidents to draft"), "{out}");
    assert!(out.contains("local-only"), "{out}");
    // Named, it is drafted all the same.
    let out = env.run(&["improve", "--dry-run", &local.id]).ok();
    assert!(out.contains(&format!("improve/{}", local.id)), "{out}");
}
