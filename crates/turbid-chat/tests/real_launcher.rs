//! The route-switch privacy rule end to end, through the real `turbid run` (its launcher, the
//! daemon and the run directory) with `fake-claude` standing in for Claude Code. Run by the
//! `chat-gates` CI job, which builds `turbid` first:
//! `cargo test --release -p turbid-chat --test real_launcher -- --ignored`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Opts, Pty};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(20);

fn turbid() -> PathBuf {
    let p = common::harness().with_file_name(format!("turbid{}", std::env::consts::EXE_SUFFIX));
    assert!(
        p.exists(),
        "{} is missing: build it with `cargo build [--release] -p turbid-cli`",
        p.display()
    );
    p
}

/// A loopback port nothing listens on now, for this run's proxy.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One Claude Code process as `fake-claude` logged it: its arguments and its stdin lines.
struct Proc {
    argv: Vec<String>,
    stdin: Vec<String>,
}

fn procs(log: &Path) -> Vec<Proc> {
    let mut out: Vec<Proc> = Vec::new();
    for l in std::fs::read_to_string(log).unwrap_or_default().lines() {
        let v: Value = serde_json::from_str(l).unwrap();
        if let Some(a) = v.get("argv") {
            out.push(Proc {
                argv: serde_json::from_value(a.clone()).unwrap(),
                stdin: Vec::new(),
            });
        } else if let Some(s) = v.get("stdin").and_then(Value::as_str)
            && let Some(p) = out.last_mut()
        {
            p.stdin.push(s.to_owned());
        }
    }
    out
}

fn command(p: &mut Pty, text: &str) {
    // The trailing space closes the `/` menu so Enter submits exactly this.
    p.send(format!("{text} ").as_bytes());
    p.drain(Duration::from_millis(200));
    p.send(b"\r");
}

#[test]
#[ignore = "PTY and the real turbid binary: run by the chat-gates job"]
fn turbid_run_never_sends_a_local_conversation_to_claude() {
    let home = tempfile::tempdir().unwrap();
    let t = home.path().join("t");
    std::fs::create_dir_all(t.join("config")).unwrap();
    std::fs::write(
        t.join("config/config.toml"),
        format!(
            "[features]\nvault = false\ngpu_scheduler = false\n\n[proxy]\nlisten = \"127.0.0.1:{}\"\n\n\
             [backends.qwen]\nkind = \"ollama\"\nurl = \"http://127.0.0.1:9\"\nmodel = \"qwen3:8b\"\ncontext = 40960\n",
            free_port()
        ),
    )
    .unwrap();
    let scenario = home.path().join("claude.jsonl");
    let lines = [
        json!({"emit": {"type": "system", "subtype": "init", "session_id": "$SESSION", "model": "m"}}),
        json!({"repeat": 20, "steps": [
            {"expect": "user", "echo": true},
            {"emit": {"type": "result", "subtype": "success", "session_id": "$SESSION", "is_error": false,
                "result": "", "duration_ms": 1, "num_turns": 1, "total_cost_usd": 0.0,
                "usage": {"input_tokens": 1, "output_tokens": 1}}}
        ]}),
    ];
    std::fs::write(
        &scenario,
        lines.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
    let log = home.path().join("claude.log");
    let env = |p: &Path| p.display().to_string();
    let vars = vec![
        ("TURBID_HOME", env(&t)),
        ("HOME", env(&home.path().join("home"))),
        ("USERPROFILE", env(&home.path().join("home"))),
        ("XDG_CONFIG_HOME", env(&home.path().join("home/.config"))),
        ("TURBID_CLAUDE_BIN", env(&common::fake_claude())),
        ("FAKE_CLAUDE_SCENARIO", env(&scenario)),
        ("FAKE_CLAUDE_LOG", env(&log)),
        ("FAKE_CLAUDE_STATE", env(home.path())),
        ("NO_COLOR", "1".to_owned()),
        (
            "PATH",
            if cfg!(windows) {
                std::env::var("PATH").unwrap()
            } else {
                "/usr/bin:/bin".to_owned()
            },
        ),
    ];
    let program = turbid().display().to_string();
    let mut p = Pty::spawn(Opts {
        program: Some(&program),
        args: vec!["run"],
        env: vars.clone(),
        size: (120, 40),
        ..Opts::default()
    });
    p.wait(b"CLAUDE", LIMIT);
    p.drain(Duration::from_millis(500));

    command(&mut p, "/route local:qwen");
    p.wait_new(b"LOCAL", LIMIT);
    p.drain(Duration::from_millis(800));
    p.send(b"SECRETLOCAL one\r");
    p.drain(Duration::from_millis(800));
    command(&mut p, "/route claude");
    p.wait_new(b"Nothing from the local session was sent", LIMIT);
    p.drain(Duration::from_millis(800));
    p.send(b"hello claude\r");
    p.drain(Duration::from_millis(800));
    p.end();
    p.wait_exit(LIMIT);
    let ps = procs(&log);

    // Opened again from the command line, the session that ran on local stays there.
    let dir = p.into_dir();
    let sessions =
        turbid_chat::sessions::project_dir(&home.path().join("home/.claude"), dir.path());
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("fake-session-1.jsonl"),
        format!(
            "{}\n",
            json!({"type": "user", "message": {"role": "user", "content": "REOPENED"}})
        ),
    )
    .unwrap();
    for (i, args) in [&["--resume", "fake-session-1"][..], &["--continue"]]
        .iter()
        .enumerate()
    {
        let mut all = vec!["run", "--"];
        all.extend(*args);
        let mut p = Pty::spawn(Opts {
            program: Some(&program),
            args: all,
            env: vars.clone(),
            size: (120, 40),
            cwd: Some(dir.path()),
            ..Opts::default()
        });
        p.wait(b"REOPENED", LIMIT);
        p.wait(b"LOCAL", LIMIT);
        p.drain(Duration::from_millis(800));
        p.end();
        p.wait_exit(LIMIT);
        let again = procs(&log);
        assert_eq!(again.len(), ps.len() + i + 1, "{args:?}: one launch, local");
        assert!(
            again
                .last()
                .unwrap()
                .argv
                .windows(2)
                .any(|w| w == ["--resume", "fake-session-1"])
        );
    }

    let mut stop = std::process::Command::new(turbid());
    stop.args(["daemon", "stop"]);
    for (k, v) in &vars {
        stop.env(k, v);
    }
    let _ = stop.output();

    assert_eq!(ps.len(), 3, "claude, then local, then claude again");
    let sent = |p: &Proc, s: &str| p.stdin.iter().any(|l| l.contains(s));
    let local = &ps[1];
    assert!(
        local.argv.iter().any(|a| a == "--resume"),
        "Claude -> local continues the session: {:?}",
        local.argv
    );
    assert!(
        sent(local, "SECRETLOCAL"),
        "the local child got the message"
    );
    let claude = &ps[2];
    assert!(
        !claude
            .argv
            .iter()
            .any(|a| a == "--resume" || a.starts_with("--resume=")),
        "local -> Claude must start fresh: {:?}",
        claude.argv
    );
    assert!(
        !sent(claude, "SECRETLOCAL"),
        "the local message reached Claude"
    );
    assert!(sent(claude, "hello claude"));
    assert!(!sent(&ps[0], "SECRETLOCAL"));
}
