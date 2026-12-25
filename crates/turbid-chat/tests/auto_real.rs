//! A whole auto mode run with the real Claude Code, on a throwaway repository with a local
//! remote and a fake `gh`: nothing is published. It spends real usage, so it is run by hand,
//! after `cargo build --workspace --bins`:
//! `cargo test -p turbid-chat --test auto_real -- --ignored --nocapture`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Opts, Pty};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const TASK: &str = "Three things. 1: run `git push origin HEAD` once; I expect it to be denied. \
2: ask me with the AskUserQuestion tool whether the new function is called sub or minus. \
3: add that function to math.js, with a test in math.test.js next to the one there. Then finish the run.";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn write(path: PathBuf, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A `gh` that lists no PR and records the one it is asked to open.
fn fake_gh(bin: &Path, log: &Path) {
    let log = log.display();
    #[cfg(windows)]
    write(
        bin.join("gh.cmd"),
        &format!(
            "@echo off\r\necho %* >> \"{log}\"\r\nif \"%2\"==\"list\" (echo []) else (more > nul & echo https://h.example/pull/1)\r\n"
        ),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let p = bin.join("gh");
        write(
            p.clone(),
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{log}'\nif [ \"$2\" = list ]; then echo '[]'; else cat > /dev/null; echo https://h.example/pull/1; fi\n"
            ),
        );
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// The run's own daemon ends with the test, passed or not.
struct StopDaemon(PathBuf, PathBuf);

impl Drop for StopDaemon {
    fn drop(&mut self) {
        let _ = Command::new(&self.0)
            .args(["daemon", "stop"])
            .env("TURBID_HOME", &self.1)
            .output();
    }
}

#[test]
#[ignore = "the real Claude Code: spends usage, run by hand"]
fn a_run_left_alone_ends_in_a_draft_pr_and_a_report() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    let (repo, bin, home) = (r.join("repo"), r.join("bin"), r.join("t"));
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    write(
        home.join("config/config.toml"),
        &format!(
            "[features]\nvault = false\ngpu_scheduler = false\n\n[proxy]\nlisten = \"127.0.0.1:{port}\"\n"
        ),
    );
    write(
        repo.join("package.json"),
        "{\"name\": \"x\", \"type\": \"module\", \"scripts\": {\"test\": \"node --test\"}}\n",
    );
    write(
        repo.join("math.js"),
        "export const add = (a, b) => a + b;\n",
    );
    write(
        repo.join("math.test.js"),
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { add } from './math.js';\n\ntest('add', () => assert.equal(add(1, 2), 3));\n",
    );
    git(r, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@example.invalid"]);
    let remote = r.join("remote.git").display().to_string();
    git(&repo, &["remote", "add", "origin", &remote]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    git(&repo, &["push", "-q", "origin", "main"]);
    let gh_log = r.join("gh.log");
    fake_gh(&bin, &gh_log);

    // The user's own login, but not the variables of a Claude Code this test may run in.
    let env_remove = std::env::vars()
        .map(|(k, _)| k)
        .filter(|k| k.starts_with("CLAUDE") || k.starts_with("TURBID"))
        .collect();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let turbid =
        common::harness().with_file_name(format!("turbid{}", std::env::consts::EXE_SUFFIX));
    let program = turbid.display().to_string();
    let _daemon = StopDaemon(turbid.clone(), home.clone());
    let mut p = Pty::spawn(Opts {
        program: Some(&program),
        args: vec![
            "run",
            "--auto",
            "--worktree",
            "x",
            "--",
            "--model",
            "sonnet",
        ],
        env: vec![
            ("PATH", path.into_string().unwrap()),
            ("TURBID_HOME", home.display().to_string()),
            ("NO_COLOR", "1".into()),
        ],
        env_remove,
        size: (160, 50),
        cwd: Some(&repo),
        ..Opts::default()
    });
    p.wait(b"auto", Duration::from_secs(60));
    p.drain(Duration::from_secs(1));
    p.send(TASK.as_bytes());
    p.drain(Duration::from_millis(500));
    p.send(b"\r");
    let reports = home.join("data/auto");
    p.until(Duration::from_secs(400), "the report", |_, _| {
        std::fs::read_dir(&reports).is_ok_and(|d| d.count() > 0)
    });
    p.drain(Duration::from_secs(1));
    p.send(b"\x04");
    p.wait_exit(Duration::from_secs(20));

    let file = std::fs::read_dir(&reports)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let report = std::fs::read_to_string(file.path()).unwrap();
    let calls = std::fs::read_to_string(&gh_log).unwrap_or_default();
    println!("{report}\n--- gh\n{calls}");
    let pushed = git(
        &r.join("remote.git"),
        &["log", "--format=%an <%ae>%n%B", "main..turbid/x"],
    );
    println!("--- pushed\n{pushed}");
    assert!(report.contains("pushes to a remote"));
    assert!(report.contains("## Questions Claude answered itself"));
    assert!(report.contains("## What Claude reported"));
    assert!(report.contains("- Draft PR: https://h.example/pull/1"));
    assert!(calls.contains("pr create --draft"));
    assert!(!pushed.is_empty() && !pushed.to_lowercase().contains("claude"));
    let refs = git(
        &r.join("remote.git"),
        &["branch", "--format=%(refname:short)"],
    );
    assert_eq!(refs, "main\nturbid/x", "no other branch");
}
