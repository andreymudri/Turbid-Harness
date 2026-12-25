//! `turbid hook auto-pre-tool`, as Claude Code calls it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct Run {
    dir: tempfile::TempDir,
    base: String,
}

impl Run {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        git(&wt, &["init", "-q"]);
        std::fs::write(wt.join("package.json"), r#"{"dependencies":{"a":"^1"}}"#).unwrap();
        std::fs::write(wt.join("requirements.txt"), "a\n").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-qm", "base"]);
        let base = git(&wt, &["rev-parse", "HEAD"]);
        Self { dir, base }
    }

    fn wt(&self) -> std::path::PathBuf {
        self.dir.path().join("wt")
    }

    fn raw(&self, stdin: &str, env: bool) -> (Option<i32>, String) {
        let mut c = Command::new(env!("CARGO_BIN_EXE_turbid"));
        c.args(["hook", "auto-pre-tool"])
            .current_dir(self.dir.path())
            .env("TURBID_HOME", self.dir.path().join("home"))
            .env_remove("TURBID_AUTO_WORKTREE")
            .env_remove("TURBID_AUTO_BASE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if env {
            c.env("TURBID_AUTO_WORKTREE", self.wt())
                .env("TURBID_AUTO_BASE", &self.base);
        }
        let mut child = c.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (out.status.code(), String::from_utf8(out.stdout).unwrap())
    }

    /// Whether the call is denied, by an answer Claude Code understands.
    fn denies(&self, tool: &str, input: Value) -> bool {
        let call = json!({"tool_name": tool, "tool_input": input}).to_string();
        let (code, out) = self.raw(&call, true);
        assert_eq!(code, Some(0), "{call}");
        if out.is_empty() {
            return false;
        }
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        true
    }

    fn sh(&self, command: &str) -> bool {
        self.denies("Bash", json!({ "command": command }))
    }
}

#[test]
fn denies_a_push_and_leaves_the_rest_to_the_classifier() {
    let r = Run::new();
    assert!(r.sh("git push"));
    assert!(r.sh("sh -c 'git push'"));
    assert!(!r.sh("git status"));
    assert!(!r.denies("mcp__turbid__browse", json!({"steps": ["click 'Publish'"]})));
}

/// Claude Code runs the call when a hook fails in any way but exit code 2.
#[test]
fn every_failure_blocks_with_exit_code_2() {
    let r = Run::new();
    let ok = json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}).to_string();
    assert_eq!(r.raw(&ok, true).0, Some(0));
    assert_eq!(r.raw(&ok, false).0, Some(2));
    for bad in ["", "{", "[]", r#"{"tool_input":{}}"#] {
        assert_eq!(r.raw(bad, true).0, Some(2), "{bad}");
    }
    std::fs::remove_dir_all(r.wt().join(".git")).unwrap();
    let install = json!({"tool_name": "Bash", "tool_input": {"command": "npm ci"}}).to_string();
    assert_eq!(r.raw(&install, true).0, Some(2));
}

#[test]
fn installs_only_what_the_base_branch_declares() {
    let r = Run::new();
    let write = |name: &str, text: &str| std::fs::write(r.wt().join(name), text).unwrap();
    assert!(!r.sh("npm ci"));
    // A script and a version are no new package.
    write(
        "package.json",
        r#"{"scripts":{"t":"x"},"dependencies":{"a":"^2"}}"#,
    );
    assert!(!r.sh("npm install"));
    write("package.json", r#"{"dependencies":{"a":"^1","evil":"1"}}"#);
    assert!(r.sh("npm install"));
    // Committing it does not make it declared.
    git(&r.wt(), &["commit", "-qam", "x"]);
    assert!(r.sh("npm install"));
    write("package.json", r#"{"dependencies":{"a":"^1"}}"#);
    assert!(!r.sh("npm install"));
    write("requirements.txt", "a\nevil\n");
    assert!(r.sh("pip install -r requirements.txt"));
}

/// A folder outside both the worktree and the temp folder, which the rules allow.
fn elsewhere() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

#[test]
fn edits_stay_in_the_worktree() {
    let r = Run::new();
    let edit = |p: &Path| r.denies("Write", json!({ "file_path": p }));
    assert!(!edit(&r.wt().join("src/new/a.rs")));
    assert!(edit(&elsewhere().path().join("a.rs")));
    assert!(edit(&r.wt().join(".claude/settings.json")));
}

#[test]
fn a_link_out_of_the_worktree_is_followed() {
    let r = Run::new();
    let target = elsewhere();
    let link = r.wt().join("out");
    #[cfg(unix)]
    std::os::unix::fs::symlink(target.path(), &link).unwrap();
    // A junction, which needs no privilege.
    #[cfg(windows)]
    assert!(
        Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            // `mklink` takes no forward slash.
            .arg(target.path().to_string_lossy().replace('/', "\\"))
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    let denied = r.denies("Write", json!({ "file_path": link.join("new/a.txt") }));
    // The link itself, before the folder it is in is cleaned up.
    #[cfg(unix)]
    std::fs::remove_file(&link).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(&link).unwrap();
    assert!(denied);
}
