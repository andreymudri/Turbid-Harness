//! `turbid hook` against temporary git repos: Claude Code-shaped stdin, the answers checked
//! field by field, fake tools as `sh` scripts on a `PATH` the test controls.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use serde_json::{Value, json};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Seconds a slow fake command takes, and a limit under it that a quick one keeps: Windows takes
/// a second to start a few programs.
const SLEEP_S: u32 = if cfg!(windows) { 10 } else { 3 };
const SHORT_S: u32 = if cfg!(windows) { 5 } else { 1 };

const BIN: &str = env!("CARGO_BIN_EXE_turbid");

struct Env {
    dir: tempfile::TempDir,
    gates: bool,
}

impl Env {
    /// A Python repo with one commit (`app/a.py`, `tests/test_a.py`), a fake `ruff` whose lint
    /// output is `lint.txt`, and the gates on through `TURBID_GATES=1`.
    fn new() -> Self {
        let env = Self {
            dir: tempfile::tempdir().unwrap(),
            gates: true,
        };
        for d in [env.home(), env.repo(), env.bin(), env.turbid_home()] {
            std::fs::create_dir_all(d).unwrap();
        }
        common::link_tools(&env.bin(), &["git", "sh", "nice", "kill", "sleep", "cat"]);
        env.write_user_config("");
        env.file("pyproject.toml", "[project]\nname = \"x\"\n");
        env.file("app/a.py", "import os\n\ndef f():\n    return 1\n");
        env.file("tests/test_a.py", "def test_f():\n    assert True\n");
        env.file("clippy.toml", "");
        env.git(&["init", "-q"]);
        env.git(&["add", "-A"]);
        env.git(&["commit", "-qm", "init"]);
        let d = env.dir.path().display();
        env.script(
            "ruff",
            &format!(
                "case \"$1\" in\n\
                 format) if [ -f {d}/fmt_fail ]; then echo 'error: Failed to parse app/a.py:1:5' >&2; exit 2; fi; exit 0;;\n\
                 check) if [ -f {d}/lint_sleep ]; then sleep 3; fi; cat {d}/lint.txt; [ -s {d}/lint.txt ] && exit 1; exit 0;;\n\
                 esac"
            ),
        );
        env.lint("");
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
    fn turbid_home(&self) -> PathBuf {
        self.dir.path().join("t")
    }
    fn data(&self) -> PathBuf {
        self.turbid_home().join("data")
    }
    fn write_user_config(&self, extra: &str) {
        let p = self.turbid_home().join("config/config.toml");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(
            p,
            format!("[features]\nvault = false\ngpu_scheduler = false\n{extra}"),
        )
        .unwrap();
    }
    fn file(&self, rel: &str, body: &str) {
        let p = self.repo().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    fn lint(&self, out: &str) {
        std::fs::write(self.dir.path().join("lint.txt"), out).unwrap();
    }
    fn flag(&self, name: &str) {
        std::fs::write(self.dir.path().join(name), "").unwrap();
    }
    fn script(&self, name: &str, body: &str) {
        let p = self.bin().join(name);
        common::script(&p, &format!("#!/bin/sh\n{body}\n"));
    }
    fn git(&self, args: &[&str]) {
        let ok = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(self.repo())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    /// Runs `turbid hook <event>` with `input` on stdin; the parsed stdout (`Null` when empty).
    fn hook(&self, event: &str, input: Value) -> Value {
        let mut c = Command::new(BIN);
        c.args(["hook", event])
            .current_dir(self.repo())
            .env("TURBID_HOME", self.turbid_home())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("PATH", common::path_with(&self.bin()))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("TURBID_TASK")
            .env_remove("RUST_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if self.gates {
            c.env("TURBID_GATES", "1");
        } else {
            c.env_remove("TURBID_GATES");
        }
        let mut child = c.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        if stdout.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"))
        }
    }

    fn tool(&self, event: &str, session: &str, tool: &str, rel: &str, extra: Value) -> Value {
        let mut tool_input = json!({"file_path": self.repo().join(rel)});
        if let (Some(t), Some(e)) = (tool_input.as_object_mut(), extra.as_object()) {
            t.extend(e.clone());
        }
        let name = if event == "pre-tool" {
            "PreToolUse"
        } else {
            "PostToolUse"
        };
        self.hook(
            event,
            json!({
                "session_id": session,
                "transcript_path": "/dev/null",
                "cwd": self.repo(),
                "hook_event_name": name,
                "tool_name": tool,
                "tool_input": tool_input,
                "tool_response": {"success": true},
            }),
        )
    }

    fn events(&self) -> Vec<Value> {
        std::fs::read_to_string(self.data().join("gates/events.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn decision(out: &Value) -> Option<&str> {
    out.pointer("/hookSpecificOutput/permissionDecision")
        .and_then(Value::as_str)
}

fn context(out: &Value) -> String {
    out.pointer("/hookSpecificOutput/additionalContext")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

#[test]
fn pre_tool_denies_out_of_scope_existing_tests_and_rule_configs() {
    let env = Env::new();
    // No task: existing tests and rule configs are guarded, new tests are fine.
    let out = env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "tests/test_a.py",
        json!({"new_string": "x"}),
    );
    assert_eq!(decision(&out), Some("deny"), "{out}");
    let out = env.tool(
        "pre-tool",
        "s1",
        "Write",
        "tests/test_b.py",
        json!({"content": "x"}),
    );
    assert_ne!(decision(&out), Some("deny"), "{out}");
    let out = env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "clippy.toml",
        json!({"new_string": "x"}),
    );
    assert_eq!(decision(&out), Some("deny"), "{out}");
    // A task scoping docs/** refuses app/.
    env.file(".turbid/task.toml", "files = [\"docs/**\"]\n");
    let out = env.tool(
        "pre-tool",
        "s1",
        "Write",
        "app/x.py",
        json!({"content": "x"}),
    );
    assert_eq!(decision(&out), Some("deny"), "{out}");
    let reason = out
        .pointer("/hookSpecificOutput/permissionDecisionReason")
        .and_then(Value::as_str)
        .unwrap();
    assert!(
        reason.contains("gate:") && reason.contains("task"),
        "{reason}"
    );
    // Every decision is one event line.
    let events = env.events();
    assert_eq!(events.len(), 4, "{events:?}");
    assert!(events.iter().all(|e| e["hook"] == "pre-tool"));
    assert_eq!(events[0]["result"], "deny");
    assert_eq!(events[1]["result"], "allow");
}

#[test]
fn a_new_file_gets_its_neighbors_as_context() {
    let env = Env::new();
    let out = env.tool(
        "pre-tool",
        "s1",
        "Write",
        "app/new.py",
        json!({"content": "x"}),
    );
    assert_ne!(decision(&out), Some("deny"), "{out}");
    let ctx = context(&out);
    assert!(
        ctx.contains("app/a.py") && ctx.contains("def f():"),
        "{ctx}"
    );
    // Editing an existing file gets none.
    let out = env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    assert!(!context(&out).contains("def f():"), "{out}");
}

#[test]
fn gates_off_answers_nothing() {
    let mut env = Env::new();
    env.gates = false;
    let out = env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "tests/test_a.py",
        json!({"new_string": "x"}),
    );
    assert_eq!(out, Value::Null);
    assert!(env.events().is_empty());
    // The feature in the user config turns them on.
    env.write_user_config("quality_gates = true\n");
    let out = env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "tests/test_a.py",
        json!({"new_string": "x"}),
    );
    assert_eq!(decision(&out), Some("deny"), "{out}");
}

#[test]
fn the_first_edit_takes_the_baseline_and_post_tool_blocks_only_new_findings() {
    let env = Env::new();
    env.lint("app/a.py:1:8: F401 [*] `os` imported but unused\n");
    env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    let baselines: Vec<PathBuf> = std::fs::read_dir(env.data().join("gates/baselines"))
        .unwrap()
        .flat_map(|d| std::fs::read_dir(d.unwrap().path()).unwrap())
        .map(|f| f.unwrap().path())
        // The suite's baseline is the sibling `<tree>.suite.v2.json`.
        .filter(|p| !p.to_string_lossy().ends_with(".suite.v2.json"))
        .collect();
    assert_eq!(baselines.len(), 1, "{baselines:?}");
    let base: Value =
        serde_json::from_str(&std::fs::read_to_string(&baselines[0]).unwrap()).unwrap();
    assert_eq!(base["ruff\tF401\tapp/a.py"], 1, "{base}");

    // The edit adds one finding; the old one does not block.
    env.lint(
        "app/a.py:1:8: F401 [*] `os` imported but unused\n\
         app/a.py:3:1: E711 Comparison to `None` should be `cond is None`\n",
    );
    let out = env.tool(
        "post-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    assert_eq!(out["decision"], "block", "{out}");
    let reason = out["reason"].as_str().unwrap();
    assert!(
        reason.contains("E711") && !reason.contains("F401"),
        "{reason}"
    );
    // Back to the baseline's count: nothing blocks.
    env.lint("app/a.py:1:8: F401 [*] `os` imported but unused\n");
    let out = env.tool(
        "post-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    assert_ne!(out["decision"], "block", "{out}");
    let posts: Vec<Value> = env
        .events()
        .into_iter()
        .filter(|e| e["hook"] == "post-tool")
        .collect();
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert_eq!(posts[0]["result"], "block");
}

#[test]
fn a_failing_format_blocks_with_its_output() {
    let env = Env::new();
    env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    env.flag("fmt_fail");
    let out = env.tool(
        "post-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    assert_eq!(out["decision"], "block", "{out}");
    assert!(
        out["reason"].as_str().unwrap().contains("Failed to parse"),
        "{out}"
    );
}

#[test]
fn a_slow_lint_only_warns() {
    let env = Env::new();
    env.write_user_config("[gates]\npost_timeout_s = 1\n");
    env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    env.flag("lint_sleep");
    env.lint("app/a.py:3:1: E711 new\n");
    let out = env.tool(
        "post-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    assert_ne!(out["decision"], "block", "{out}");
    assert!(context(&out).contains("longer than"), "{out}");
}

#[test]
fn a_missing_tool_is_named_once_per_session() {
    let env = Env::new();
    std::fs::remove_file(
        env.bin()
            .join(format!("ruff{}", std::env::consts::EXE_SUFFIX)),
    )
    .unwrap();
    let out = env.tool(
        "post-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    assert_ne!(out["decision"], "block", "{out}");
    assert!(context(&out).contains("ruff"), "{out}");
    let out = env.tool(
        "post-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    assert!(!context(&out).contains("ruff"), "{out}");
    // A new session hears it again.
    let out = env.tool(
        "post-tool",
        "s2",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    assert!(context(&out).contains("ruff"), "{out}");
}

// ---- Stop and `turbid gates check` ----

impl Env {
    fn stop(&self, session: &str) -> Value {
        self.hook(
            "stop",
            json!({
                "session_id": session,
                "transcript_path": "/dev/null",
                "cwd": self.repo(),
                "hook_event_name": "Stop",
                "stop_hook_active": false,
            }),
        )
    }
    /// `turbid gates check <args>`: exit code and stdout.
    fn check(&self, args: &[&str]) -> (i32, String) {
        let out = Command::new(BIN)
            .args(["gates", "check"])
            .args(args)
            .current_dir(self.repo())
            .env("TURBID_HOME", self.turbid_home())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("PATH", common::path_with(&self.bin()))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("TURBID_TASK")
            .env_remove("TURBID_GATES")
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stdout).unwrap(),
        )
    }
    /// A fake test command counting its runs in `test_runs`: it sleeps while `test_sleep`
    /// exists; while `test_out` exists it prints it and fails, else it fails while `test_fail`
    /// exists.
    fn fake_tests(&self, extra: &str) {
        let d = self.dir.path().display();
        self.script(
            "faketest",
            &format!(
                "echo run >> {d}/test_runs\n\
                 if [ -f {d}/test_sleep ]; then sleep {SLEEP_S}; fi\n\
                 if [ -f {d}/test_out ]; then cat {d}/test_out; exit 1; fi\n\
                 if [ -f {d}/test_fail ]; then echo 'FAILED tests/test_a.py::test_f'; exit 1; fi\n\
                 echo '1 passed'"
            ),
        );
        self.write_user_config(&format!(
            "[gates]\nreviewer = \"off\"\n{extra}\n[gates.python]\ntest = \"faketest\"\n"
        ));
    }
    fn test_runs(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("test_runs"))
            .unwrap_or_default()
            .lines()
            .count()
    }
    fn test_out(&self, out: &str) {
        std::fs::write(self.dir.path().join("test_out"), out).unwrap();
    }
    fn unflag(&self, name: &str) {
        std::fs::remove_file(self.dir.path().join(name)).unwrap();
    }
    fn incidents(&self) -> Vec<String> {
        std::fs::read_dir(self.data().join("incidents"))
            .map(|d| {
                d.map(|f| f.unwrap().path())
                    .filter(|p| p.extension().is_some_and(|e| e == "json"))
                    .map(|p| std::fs::read_to_string(p).unwrap())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn blocked(out: &Value) -> &str {
    assert_eq!(out["decision"], "block", "{out}");
    out["reason"].as_str().unwrap()
}

fn message(out: &Value) -> String {
    out["systemMessage"].as_str().unwrap_or("").to_string()
}

#[test]
fn stop_blocks_a_bare_suppression_until_the_forced_release() {
    let env = Env::new();
    env.fake_tests("");
    env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    env.file("app/a.py", "import os  # noqa\n\ndef f():\n    return 1\n");
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(
        reason.contains("gate:")
            && reason.contains("Instead:")
            && reason.contains("See: app/a.py:1"),
        "{reason}"
    );
    blocked(&env.stop("s1"));
    assert!(env.incidents().is_empty());
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(message(&out).contains("released"), "{out}");
    let incidents = env.incidents();
    assert_eq!(incidents.len(), 1);
    assert!(
        incidents[0].contains("gate_forced_release"),
        "{incidents:?}"
    );
    let stops: Vec<Value> = env
        .events()
        .into_iter()
        .filter(|e| e["hook"] == "stop")
        .collect();
    assert_eq!(stops.len(), 3);
    assert_eq!(stops[0]["gate"], "patterns");
    assert_eq!(stops[2]["result"], "forced_release");
}

#[test]
fn stop_reads_the_diff_whatever_the_git_config_says() {
    for key in ["diff.noprefix", "diff.mnemonicPrefix"] {
        let env = Env::new();
        env.git(&["config", key, "true"]);
        env.file("app/a.py", "import os  # noqa\n\ndef f():\n    return 1\n");
        let reason = blocked(&env.stop("s1")).to_string();
        assert!(reason.contains("See: app/a.py:1"), "{key}: {reason}");
    }
}

#[test]
fn stop_blocks_over_budget_and_releases_within_it() {
    let env = Env::new();
    env.fake_tests("");
    env.file(
        ".turbid/task.toml",
        "files = [\"app/**\"]\nestimate_lines = 2\n",
    );
    env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    let body: String = (0..10).map(|i| format!("x{i} = {i}\n")).collect();
    env.file(
        "app/a.py",
        &format!("import os\n\ndef f():\n    return 1\n{body}"),
    );
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(reason.contains("estimate"), "{reason}");
    env.file(
        ".turbid/task.toml",
        "files = [\"app/**\"]\nestimate_lines = 100\n",
    );
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    let stops: Vec<Value> = env
        .events()
        .into_iter()
        .filter(|e| e["hook"] == "stop")
        .collect();
    assert_eq!(stops[1]["result"], "release");
    assert_eq!(stops[1]["diff_lines"], 10);
    assert_eq!(stops[1]["first_try"], false);
}

#[test]
fn stop_runs_the_tests_once_per_tree() {
    let env = Env::new();
    env.fake_tests("");
    env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.flag("test_fail");
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(
        reason.contains("FAILED tests/test_a.py::test_f"),
        "{reason}"
    );
    env.unflag("test_fail");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    // One run is the baseline before the first edit.
    assert_eq!(env.test_runs(), 3);
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert_eq!(env.test_runs(), 3, "the same tree ran the tests again");
}

/// Blocking again over files that did not change only repeats the blocks it gave up on.
#[test]
fn after_a_forced_release_the_same_files_are_not_checked_again() {
    let env = Env::new();
    env.fake_tests("");
    env.bash("s1", "ls");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.flag("test_fail");
    blocked(&env.stop("s1"));
    blocked(&env.stop("s1"));
    assert!(message(&env.stop("s1")).contains("released after 3 blocks"));
    let (runs, events) = (env.test_runs(), env.events().len());
    for _ in 0..2 {
        let out = env.stop("s1");
        assert_ne!(out["decision"], "block", "{out}");
        assert!(message(&out).contains("has not changed since"), "{out}");
    }
    assert_eq!(env.test_runs(), runs);
    assert_eq!(env.events().len(), events, "no task of its own");
    assert_eq!(env.incidents().len(), 1);
    // Any edit has it checked again.
    env.file("app/a.py", "import os\n\ndef f():\n    return 3\n");
    blocked(&env.stop("s1"));
    assert_eq!(env.test_runs(), runs + 1);
}

/// With a full disk nothing compiles, and no change to the code helps.
#[test]
fn a_full_disk_blocks_once_and_is_not_blamed_on_the_code() {
    const FULL: &str = "error: failed to write x.rmeta: No space left on device (os error 28)\n\
                        error: could not compile `x` (test \"t\")\n";
    let env = Env::new();
    env.fake_tests("");
    // The baseline is taken with the disk full already.
    env.test_out(FULL);
    env.edit_a("import os\n\ndef f():\n    return 2\n");
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(reason.contains("the disk is full"), "{reason}");
    assert!(!reason.contains("fix the code"), "{reason}");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(message(&out).contains("not checked"), "{out}");
    assert!(env.incidents().is_empty());
    let (code, said) = env.check(&["--strict"]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("the disk is full"), "{said}");
    // With room again the same files are checked, and what fails is new.
    env.test_out("error: could not compile `x` (test \"t\")\n");
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(reason.contains("fix the code"), "{reason}");
}

#[test]
fn stop_blocks_only_new_dead_code_and_duplication() {
    let env = Env::new();
    let d = env.dir.path().display().to_string();
    env.script("vulture", &format!("cat {d}/vulture.txt"));
    env.script("jscpd", &format!("cat {d}/jscpd.txt"));
    std::fs::write(
        env.dir.path().join("vulture.txt"),
        "app/a.py:1: unused import 'os' (90% confidence)\n",
    )
    .unwrap();
    std::fs::write(env.dir.path().join("jscpd.txt"), "").unwrap();
    env.fake_tests("duplication_command = \"jscpd --reporters console {files}\"");
    env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    env.file(
        "app/a.py",
        "import os\n\ndef f():\n    return 1\n\ndef g():\n    return 2\n",
    );
    std::fs::write(
        env.dir.path().join("vulture.txt"),
        "app/a.py:1: unused import 'os' (90% confidence)\n\
         app/a.py:6: unused function 'g' (60% confidence)\n",
    )
    .unwrap();
    std::fs::write(
        env.dir.path().join("jscpd.txt"),
        "Clone found (python):\n - app/a.py [1:1 - 7:2] (6 lines, 40 tokens)\n   tests/test_a.py [1:1 - 7:2]\n",
    )
    .unwrap();
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(
        reason.contains("unused function") && reason.contains("duplication"),
        "{reason}"
    );
    assert!(!reason.contains("unused import"), "{reason}");
    // tests/test_a.py was not touched: its side of the clone does not count.
    assert!(!reason.contains("in tests/test_a.py"), "{reason}");
}

#[test]
fn stop_names_skipped_tools_once() {
    let env = Env::new();
    env.fake_tests("");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    let m = message(&out);
    assert!(m.contains("jscpd") && m.contains("vulture"), "{m}");
    assert!(!message(&env.stop("s1")).contains("jscpd"));
}

#[test]
fn a_held_lock_releases_with_a_warning() {
    let env = Env::new();
    env.fake_tests("stop_timeout_s = 1");
    let repo = turbid_core::fsutil::canonicalize(env.repo()).unwrap();
    let key = turbid_core::gates::repo_key(&repo.display().to_string());
    std::fs::create_dir_all(env.data().join("gates")).unwrap();
    std::fs::write(
        env.data().join(format!("gates/{key}.lock")),
        std::process::id().to_string(),
    )
    .unwrap();
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.flag("test_fail");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(message(&out).contains("another"), "{out}");
    assert_eq!(env.test_runs(), 0);
}

#[test]
fn the_reviewer_asks_once_per_task() {
    let env = Env::new();
    env.script("faketest", "echo ok");
    env.write_user_config("[gates]\nreviewer = \"claude\"\n[gates.python]\ntest = \"faketest\"\n");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(
        reason.contains("subagent") && reason.contains("deleted"),
        "{reason}"
    );
    // Following its advice changes the tree; the review does not ask again for this task.
    env.file("app/a.py", "def f():\n    return 2\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    // A question answered since: the same diff is not reviewed again.
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    // The next task (after a release) is reviewed again.
    env.file("app/a.py", "def f():\n    return 3\n");
    blocked(&env.stop("s1"));
    // Local with no daemon to ask: skipped. Off: nothing.
    for mode in ["local", "off"] {
        env.write_user_config(&format!(
            "[gates]\nreviewer = \"{mode}\"\n[gates.python]\ntest = \"faketest\"\n"
        ));
        env.file(
            "app/a.py",
            &format!("import os\n\ndef f():\n    return \"{mode}\"\n"),
        );
        let out = env.stop("s2");
        assert_ne!(out["decision"], "block", "{mode}: {out}");
    }
}

#[test]
fn gates_check_gives_the_stop_verdict() {
    let env = Env::new();
    env.fake_tests("");
    let (code, out) = env.check(&[]);
    assert_eq!(code, 0, "{out}");
    env.file("app/a.py", "import os  # noqa\n\ndef f():\n    return 1\n");
    let stop_reason = blocked(&env.stop("s1")).to_string();
    let (code, out) = env.check(&[]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains(&stop_reason), "{out}\n---\n{stop_reason}");
    // Committed, the diff against HEAD is empty; against the commit before, it is not.
    env.git(&["add", "-A"]);
    env.git(&["commit", "-qm", "noqa"]);
    assert_eq!(env.check(&[]).0, 0);
    assert_eq!(env.check(&["--base", "HEAD~1"]).0, 1);
}

/// What ran nothing proves nothing: `--strict` says so, and the plain check lets it through.
#[test]
fn a_strict_check_fails_when_the_tests_did_not_run() {
    let env = Env::new();
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.write_user_config("[gates.python]\ncheck = \"no-such-check\"\ntest = \"no-such-test\"\n");
    assert_eq!(env.check(&[]).0, 0);
    let (code, out) = env.check(&["--strict"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("`no-such-test` is not installed"), "{out}");
    env.fake_tests("");
    let (code, out) = env.check(&["--strict"]);
    assert_eq!(code, 0, "{out}");
}

/// As a phase gate runs it: on a branch whose work is committed, after `main` moved on.
#[test]
fn a_diff_only_check_reads_what_the_branch_added_and_runs_no_tests() {
    let env = Env::new();
    env.fake_tests("");
    env.git(&["branch", "-M", "main"]);
    env.git(&["switch", "-qc", "work"]);
    let args = ["--diff-only", "--strict", "--merge-base", "--base", "main"];
    let (code, out) = env.check(&args);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("nothing to check"), "{out}");
    assert_eq!(env.check(&args[..1]).0, 0, "only --strict fails on it");

    env.file("app/a.py", "import os  # noqa\n\ndef f():\n    return 1\n");
    env.git(&["commit", "-qam", "bare noqa"]);
    let (code, out) = env.check(&args);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("noqa"), "{out}");

    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.git(&["commit", "-qam", "fixed"]);
    // What came into main since is not the branch's.
    env.git(&["switch", "-q", "main"]);
    env.file("app/b.py", "import os  # noqa\n");
    env.git(&["add", "-A"]);
    env.git(&["commit", "-qm", "theirs"]);
    env.git(&["switch", "-q", "work"]);
    let (code, out) = env.check(&args);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("the diff passes (2 lines changed)"), "{out}");
    assert_eq!(env.test_runs(), 0);
}

/// Auto mode installs Python tools in the worktree's `.venv`, which is on no `PATH`.
#[test]
fn a_strict_check_runs_the_tools_of_the_repos_virtual_environment() {
    let env = Env::new();
    env.write_user_config("[gates]\nreviewer = \"off\"\n");
    env.file(".gitignore", ".venv/\n");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let (code, out) = env.check(&["--strict"]);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("no check or test command for Python") && out.contains(".venv"),
        "{out}"
    );
    env.file(".venv/pyvenv.cfg", "");
    let bin = env
        .repo()
        .join(".venv")
        .join(if cfg!(windows) { "Scripts" } else { "bin" });
    std::fs::create_dir_all(&bin).unwrap();
    let d = env.dir.path().display();
    common::script(
        &bin.join("pytest"),
        &format!(
            "#!/bin/sh\necho run >> {d}/test_runs\n\
             if [ -f {d}/test_fail ]; then echo 'FAILED tests/test_a.py::test_f'; exit 1; fi\n"
        ),
    );
    let (code, out) = env.check(&["--strict"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(env.test_runs(), 1);
    env.flag("test_fail");
    let (code, out) = env.check(&["--strict"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("FAILED tests/test_a.py::test_f"), "{out}");
}

impl Env {
    fn turbid(&self, args: &[&str]) -> String {
        let out = Command::new(BIN)
            .args(args)
            .current_dir(self.repo())
            .env("TURBID_HOME", self.turbid_home())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("PATH", common::path_with(&self.bin()))
            .env("NO_COLOR", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("TURBID_GATES")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }
}

#[test]
fn gates_report_sums_up_the_events() {
    let env = Env::new();
    let out = env.turbid(&["gates", "report"]);
    assert!(out.contains("No gate events"), "{out}");
    env.fake_tests("");
    env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "tests/test_a.py",
        json!({"new_string": "x"}),
    );
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.stop("s1");
    let out = env.turbid(&["gates", "report", "--days", "1"]);
    assert!(
        out.contains("Gates: 1 tasks, 100% first try")
            && out.contains("pre-tool existing_test (1)"),
        "{out}"
    );
}

#[test]
fn doctor_lists_the_missing_gate_tools() {
    let env = Env::new();
    env.write_user_config("quality_gates = true\n");
    let out = env.turbid(&["doctor"]);
    assert!(
        out.contains("gates (python): pyright, pytest, vulture not installed"),
        "{out}"
    );
    env.write_user_config("");
    assert!(!env.turbid(&["doctor"]).contains("gates ("));
}

#[test]
fn files_there_before_the_session_are_not_its_changes() {
    let env = Env::new();
    env.fake_tests("");
    env.file("notes/old.md", "untracked before the session\n");
    env.file(".turbid/task.toml", "files = [\"docs/**\"]\n");
    let start = env.hook(
        "session-start",
        json!({"session_id": "s1", "cwd": env.repo(), "hook_event_name": "SessionStart", "source": "startup"}),
    );
    assert_eq!(start, Value::Null);
    // The first edit is denied, so no baseline is taken: the Stop still diffs against the
    // session's start.
    let out = env.tool(
        "pre-tool",
        "s1",
        "Write",
        "app/x.py",
        json!({"content": "x"}),
    );
    assert_eq!(decision(&out), Some("deny"), "{out}");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
}

#[test]
fn a_lints_edit_is_judged_by_where_it_lands() {
    let env = Env::new();
    env.file(
        "Cargo.toml",
        "[package]\nname = \"x\"\n\n[lints.clippy]\nunwrap_used = \"deny\"\n\n[dependencies]\nserde = \"1\"\n",
    );
    let edit = |old: &str, new: &str| {
        env.tool(
            "pre-tool",
            "s1",
            "Edit",
            "Cargo.toml",
            json!({"old_string": old, "new_string": new}),
        )
    };
    // The new text has no `lints` header, but it lands in the lint table.
    let out = edit("unwrap_used = \"deny\"", "unwrap_used = \"allow\"");
    assert_eq!(decision(&out), Some("deny"), "{out}");
    let out = edit("serde = \"1\"", "serde = \"2\"");
    assert_ne!(decision(&out), Some("deny"), "{out}");
    let out = env.tool(
        "pre-tool",
        "s1",
        "MultiEdit",
        "Cargo.toml",
        json!({"edits": [
            {"old_string": "serde = \"1\"", "new_string": "serde = \"2\""},
            {"old_string": "\"deny\"", "new_string": "\"warn\""},
        ]}),
    );
    assert_eq!(decision(&out), Some("deny"), "{out}");
    // A whole-file write that drops the lint table.
    let out = env.tool(
        "pre-tool",
        "s1",
        "Write",
        "Cargo.toml",
        json!({"content": "[package]\nname = \"x\"\n\n[dependencies]\nserde = \"1\"\n"}),
    );
    assert_eq!(decision(&out), Some("deny"), "{out}");
}

#[test]
fn dot_dot_in_a_path_does_not_escape_the_scope() {
    let env = Env::new();
    env.file(".turbid/task.toml", "files = [\"app/**\"]\n");
    let out = env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/../pyproject.toml",
        json!({"old_string": "x", "new_string": "y"}),
    );
    assert_eq!(decision(&out), Some("deny"), "{out}");
}

#[test]
fn a_non_ascii_file_name_is_in_scope() {
    let env = Env::new();
    env.fake_tests("");
    env.file(".turbid/task.toml", "files = [\"app/**\"]\n");
    env.file("app/ação.py", "def g():\n    return 1\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
}

#[test]
fn a_stop_with_no_changes_runs_no_tests() {
    let env = Env::new();
    env.fake_tests("");
    env.flag("test_fail");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert_eq!(env.test_runs(), 0);
}

#[test]
fn a_lock_left_by_a_dead_hook_is_taken() {
    let env = Env::new();
    env.fake_tests(&format!("stop_timeout_s = {SHORT_S}"));
    let repo = turbid_core::fsutil::canonicalize(env.repo()).unwrap();
    let key = turbid_core::gates::repo_key(&repo.display().to_string());
    let mut gone = Command::new("git").arg("version").spawn().unwrap();
    gone.wait().unwrap();
    std::fs::create_dir_all(env.data().join("gates")).unwrap();
    std::fs::write(
        env.data().join(format!("gates/{key}.lock")),
        gone.id().to_string(),
    )
    .unwrap();
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.flag("test_fail");
    blocked(&env.stop("s1"));
    assert_eq!(env.test_runs(), 1);
}

#[test]
fn the_stop_keeps_to_one_overall_deadline() {
    let env = Env::new();
    env.write_user_config(
        "[gates]\nreviewer = \"off\"\nstop_timeout_s = 2\n\
         [gates.python]\ncheck = \"sleep 1.5\"\ntest = \"sleep 1.5\"\n",
    );
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let started = std::time::Instant::now();
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(reason.contains("took longer"), "{reason}");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(2800),
        "{:?}",
        started.elapsed()
    );
}

// ---- The suite's baseline ----

impl Env {
    /// The first edit of session `s1` (takes the baselines), then a change to `app/a.py`.
    fn edit_a(&self, body: &str) {
        self.tool(
            "pre-tool",
            "s1",
            "Edit",
            "app/a.py",
            json!({"new_string": "x"}),
        );
        self.file("app/a.py", body);
    }
    fn stop_events(&self) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|e| e["hook"] == "stop")
            .collect()
    }
}

#[test]
fn a_suite_red_before_the_session_passes_with_a_note() {
    let env = Env::new();
    env.fake_tests("");
    env.test_out("FAILED tests/test_a.py::test_old - assert 1\n");
    env.edit_a("import os\n\ndef f():\n    return 2\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(
        message(&out).contains("already failing before this session"),
        "{out}"
    );
    let stops = env.stop_events();
    assert_eq!(stops[0]["result"], "release", "{stops:?}");
    assert_eq!(stops[0]["old_failures"], 1, "{stops:?}");
    // Another change in the same session: the suite runs again, the note is not repeated.
    env.file("app/a.py", "import os\n\ndef f():\n    return 3\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(
        !message(&out).contains("already failing before this session"),
        "{out}"
    );
}

#[test]
fn a_new_failure_blocks_and_is_listed_first() {
    let env = Env::new();
    env.fake_tests("");
    env.test_out("FAILED tests/test_a.py::test_old - assert 1\n");
    env.edit_a("import os\n\ndef f():\n    return 2\n");
    env.test_out(
        "FAILED tests/test_a.py::test_old - assert 1\nFAILED tests/test_a.py::test_new - assert 2\n",
    );
    let reason = blocked(&env.stop("s1")).to_string();
    let new = reason.find("test_new").expect(&reason);
    let old = reason.find("test_old").expect(&reason);
    assert!(new < old, "{reason}");
}

#[test]
fn an_old_error_that_moved_does_not_block() {
    let env = Env::new();
    env.fake_tests("");
    env.test_out("app/a.py:4: error: Name x\n");
    env.edit_a("\n\n\n\n\n\n\n\n\n\nimport os\n\ndef f():\n    return 2\n");
    env.test_out("app/a.py:14: error: Name x\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    // The baseline and the Stop both ran the suite: the pass is not a skipped run.
    assert_eq!(env.test_runs(), 2);
}

#[test]
fn no_suite_baseline_blocks_as_before() {
    let env = Env::new();
    env.fake_tests("");
    env.test_out("FAILED tests/test_a.py::test_old - assert 1\n");
    // No Edit went through the hook (the session changed files through Bash): no baseline.
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(reason.contains("test_old"), "{reason}");
}

// ---- The baseline from the first Bash call (0.4.2) ----

impl Env {
    fn bash(&self, session: &str, command: &str) -> Value {
        self.hook(
            "pre-tool",
            json!({
                "session_id": session,
                "transcript_path": "/dev/null",
                "cwd": self.repo(),
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "tool_input": {"command": command},
            }),
        )
    }
    fn suite_baselines(&self) -> Vec<Value> {
        std::fs::read_dir(self.data().join("gates/baselines"))
            .map(|d| {
                d.flat_map(|r| std::fs::read_dir(r.unwrap().path()).unwrap())
                    .map(|f| f.unwrap().path())
                    .filter(|p| p.to_string_lossy().ends_with(".suite.v2.json"))
                    .map(|p| serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap())
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[test]
fn a_bash_only_session_gets_a_baseline() {
    let env = Env::new();
    env.fake_tests("");
    env.test_out("FAILED tests/test_a.py::test_old - assert 1\n");
    env.bash("s1", "ls");
    // The session writes through Bash only.
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(
        message(&out).contains("already failing before this session"),
        "{out}"
    );
}

#[test]
fn a_bash_call_after_the_baseline_runs_nothing() {
    let env = Env::new();
    env.fake_tests("");
    let first = env.bash("s1", "sed -i s/1/2/ app/a.py");
    assert_eq!(env.test_runs(), 1, "{first}");
    // The first call changed the tree: a second baseline would run the suite on the new one.
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let out = env.bash("s1", "ls");
    assert_eq!(env.test_runs(), 1);
    assert_eq!(context(&out), "", "{out}");
    // An edit after it takes no second baseline either.
    env.tool(
        "pre-tool",
        "s1",
        "Edit",
        "app/a.py",
        json!({"new_string": "x"}),
    );
    assert_eq!(env.test_runs(), 1);
}

#[test]
fn a_timed_out_baseline_command_blocks_and_a_later_session_retries_it() {
    let env = Env::new();
    env.fake_tests(&format!("stop_timeout_s = {SHORT_S}"));
    env.test_out("FAILED tests/test_a.py::test_old - assert 1\n");
    env.flag("test_sleep");
    let out = env.bash("s1", "ls");
    assert!(context(&out).contains("timed out"), "{out}");
    let base = env.suite_baselines();
    assert_eq!(base.len(), 1, "{base:?}");
    assert_eq!(base[0]["incomplete"], json!(["faketest"]), "{base:?}");
    assert!(base[0]["commands"].get("faketest").is_none(), "{base:?}");
    env.unflag("test_sleep");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    // No entry for the command: its old failure blocks, as without a baseline.
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(reason.contains("test_old"), "{reason}");

    // A later session on the same untouched tree runs the command again.
    env.git(&["checkout", "-q", "--", "app/a.py"]);
    env.bash("s2", "ls");
    let base = env.suite_baselines();
    assert_eq!(base[0]["incomplete"], json!([]), "{base:?}");
    assert_eq!(base[0]["commands"]["faketest"]["code"], 1, "{base:?}");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let out = env.stop("s2");
    assert_ne!(out["decision"], "block", "{out}");
}

#[test]
fn gates_check_outside_a_session_uses_a_cached_baseline_of_the_base() {
    let env = Env::new();
    env.fake_tests("");
    env.test_out("FAILED tests/test_a.py::test_old - assert 1\n");
    // A session on the untouched HEAD tree leaves its baseline behind.
    env.bash("s1", "ls");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let (code, out) = env.check(&[]);
    assert_eq!(code, 0, "{out}");
    // Without that baseline the same failure blocks.
    std::fs::remove_dir_all(env.data().join("gates/baselines")).unwrap();
    let (code, out) = env.check(&[]);
    assert_eq!(code, 1, "{out}");
}

#[test]
fn a_same_size_edit_in_the_index_timestamp_changes_the_tree() {
    // git skips a file whose stat matches its index entry, unless the entry is "racily clean"
    // (not older than the index file). The temp index the tree hash uses must keep the index's
    // mtime, or that check never fires. Made deterministic: equal mtimes, ctime ignored.
    let env = Env::new();
    env.fake_tests("");
    env.flag("test_fail");
    env.git(&["config", "core.trustctime", "false"]);
    let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let a = env.repo().join("app/a.py");
    let set = |p: &Path| {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(then)
            .unwrap();
    };
    set(&a);
    env.git(&["add", "app/a.py"]);
    set(&env.repo().join(".git/index"));
    env.hook(
        "session-start",
        json!({"session_id": "s1", "cwd": env.repo(), "hook_event_name": "SessionStart"}),
    );
    // Same size, same inode, same mtime: only the content differs.
    std::fs::write(&a, "import os\n\ndef f():\n    return 9\n").unwrap();
    set(&a);
    set(&env.repo().join(".git/index"));
    blocked(&env.stop("s1"));
    assert_eq!(env.test_runs(), 1, "the edit was missed");
}

#[test]
fn failed_tests_that_could_not_run_before_the_session_do_not_block() {
    let env = Env::new();
    env.fake_tests("");
    // Before the session pytest stops at collection: no test runs.
    env.test_out(
        "ERROR tests/test_a.py - TypeError: x\n\
         !!! Interrupted: 1 error during collection !!!\n\
         ==== 1 error in 0.50s ====\n",
    );
    env.bash("s1", "ls");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    // The change fixes collection; a test that could not run before now fails.
    env.test_out(
        "FAILED tests/test_b.py::test_leap - IERSStaleWarning\n\
         ==== 1 failed, 99 passed in 3.00s ====\n",
    );
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(message(&out).contains("stopped at collection"), "{out}");
    assert!(message(&out).contains("test_b.py::test_leap"), "{out}");
    assert!(
        !message(&out).contains("already failing"),
        "the unknown test is not an old failure: {out}"
    );
    // A later Stop with the test still failing lists it again.
    env.file("app/a.py", "import os\n\ndef f():\n    return 4\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(message(&out).contains("test_b.py::test_leap"), "{out}");
    // A new collection error still blocks.
    env.file("app/a.py", "import os\n\ndef f():\n    return 3\n");
    env.test_out("ERROR tests/test_c.py - ImportError: y\n==== 1 error in 0.50s ====\n");
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(reason.contains("test_c.py"), "{reason}");
}

#[test]
fn a_large_lint_output_keeps_every_baseline_finding() {
    let env = Env::new();
    env.write_user_config("[gates]\nreviewer = \"off\"\n");
    // A repo-wide lint run longer than 64 KiB, with app/a.py's finding first.
    let mut out = String::from("app/a.py:1:8: F401 [*] `os` imported but unused\n");
    for i in 0..4000 {
        out.push_str(&format!(
            "lib/m{i}.py:1:1: E501 Line too long (120 > 88) in a file far away from here\n"
        ));
    }
    env.lint(&out);
    env.bash("s1", "ls");
    // The Stop lints only the touched file, which still has its one old finding.
    env.lint("app/a.py:1:8: F401 [*] `os` imported but unused\n");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
}

#[test]
fn dead_code_at_the_stop_sees_the_same_files_as_the_baseline() {
    let env = Env::new();
    env.write_user_config("[gates]\nreviewer = \"off\"\n");
    env.file("app/b.py", "from app.a import f\n\nf()\n");
    env.git(&["add", "-A"]);
    env.git(&["commit", "-qm", "b"]);
    // A whole-program checker: `f` in app/a.py is unused unless app/b.py is analysed too.
    env.script(
        "vulture",
        "case \" $* \" in *app/b.py*) exit 0;; esac\n\
         echo \"app/a.py:3: unused function 'f' (60% confidence)\"; exit 3",
    );
    env.bash("s1", "ls");
    // Only app/a.py changes; the Stop must still give vulture app/b.py.
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
}

// ---- 0.4.3 ----

#[test]
fn a_bash_only_session_blocks_a_new_lint_finding() {
    let env = Env::new();
    env.write_user_config("[gates]\nreviewer = \"off\"\n");
    env.bash("s1", "ls");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.lint("app/a.py:1:8: F401 [*] `os` imported but unused\n");
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(reason.contains("F401"), "{reason}");
}

#[test]
fn the_already_failing_note_counts_only_old_lines() {
    let env = Env::new();
    env.fake_tests("");
    env.test_out(
        "ERROR tests/test_a.py - TypeError: x\n\
         !!! Interrupted: 1 error during collection !!!\n",
    );
    env.bash("s1", "ls");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.test_out(
        "ERROR tests/test_a.py - TypeError: x\n\
         FAILED tests/test_b.py::test_leap - x\nFAILED tests/test_b.py::test_day - x\n",
    );
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(message(&out).contains("(1 failure lines)"), "{out}");
    assert!(message(&out).contains("these 2 failing tests"), "{out}");
    // A later Stop: the old-failures note is not repeated, the unknown tests are.
    env.file("app/a.py", "import os\n\ndef f():\n    return 3\n");
    let out = env.stop("s1");
    assert_ne!(out["decision"], "block", "{out}");
    assert!(!message(&out).contains("already failing"), "{out}");
    assert!(message(&out).contains("these 2 failing tests"), "{out}");
    assert!(message(&out).contains("test_b.py::test_leap"), "{out}");
}

#[cfg(unix)]
#[test]
fn a_bash_call_that_changes_nothing_leaves_the_state_alone() {
    let env = Env::new();
    env.fake_tests("");
    env.bash("s1", "ls");
    let state = env.data().join("gates/s1.json");
    let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    let before = ino(&state);
    env.bash("s1", "ls");
    // The state is written by rename: an unchanged inode means it was not written.
    assert_eq!(ino(&state), before);
}

#[test]
fn parallel_first_bash_calls_take_one_baseline() {
    let env = std::sync::Arc::new(Env::new());
    env.fake_tests("");
    env.flag("test_sleep");
    let calls: Vec<_> = (0..3)
        .map(|_| {
            let env = env.clone();
            std::thread::spawn(move || env.bash("s1", "ls"))
        })
        .collect();
    for c in calls {
        c.join().unwrap();
    }
    assert_eq!(env.test_runs(), 1);
}

#[test]
fn unknown_failures_keep_the_suite_running_at_every_stop() {
    let env = Env::new();
    env.fake_tests("");
    env.test_out(
        "ERROR tests/test_a.py - TypeError: x\n\
         !!! Interrupted: 1 error during collection !!!\n",
    );
    env.bash("s1", "ls");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.test_out("FAILED tests/test_b.py::test_leap - x\n");
    let out = env.stop("s1");
    assert!(message(&out).contains("test_b.py::test_leap"), "{out}");
    let runs = env.test_runs();
    // No edit since: the tree is not green, so the suite and its note run again.
    let out = env.stop("s1");
    assert_eq!(env.test_runs(), runs + 1, "{out}");
    assert!(message(&out).contains("test_b.py::test_leap"), "{out}");
}

#[test]
fn a_baseline_does_not_wait_for_another_hooks_stop_lock() {
    let env = Env::new();
    env.fake_tests(&format!("stop_timeout_s = {}", 2 * SHORT_S));
    let repo = turbid_core::fsutil::canonicalize(env.repo()).unwrap();
    let key = turbid_core::gates::repo_key(&repo.display().to_string());
    // A live process holds the repo's Stop lock (another session's Stop, or `gates check`).
    let mut holder = Command::new("sleep").arg("30").spawn().unwrap();
    std::fs::create_dir_all(env.data().join("gates")).unwrap();
    let lock = env.data().join(format!("gates/{key}.lock"));
    std::fs::write(&lock, holder.id().to_string()).unwrap();
    let out = env.bash("s1", "ls");
    holder.kill().unwrap();
    holder.wait().unwrap();
    std::fs::remove_file(&lock).unwrap();
    assert!(!context(&out).contains("timed out"), "{out}");
    assert!(!context(&out).contains("no findings baseline"), "{out}");
    env.file("app/a.py", "import os\n\ndef f():\n    return 2\n");
    env.lint("app/a.py:1:8: F401 [*] `os` imported but unused\n");
    let reason = blocked(&env.stop("s1")).to_string();
    assert!(reason.contains("F401"), "{reason}");
}
