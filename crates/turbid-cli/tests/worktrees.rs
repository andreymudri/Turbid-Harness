//! `turbid worktrees` and the end of `turbid run --worktree`, against a real repository.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use turbid_chat::recover;
use turbid_core::paths::Paths;
use turbid_core::platform::slashed;
use turbid_engine::Journal;

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    /// A repository with one commit, pushed to a bare remote.
    fn new() -> Self {
        let env = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for d in ["home", "bin", "repo"] {
            std::fs::create_dir(env.path(d)).unwrap();
        }
        common::link_tools(&env.path("bin"), &["git", "sh"]);
        let repo = env.path("repo");
        env.git(env.dir.path(), &["init", "-q", "--bare", "remote.git"]);
        env.git(&repo, &["init", "-q", "-b", "main"]);
        let remote = slashed(&env.path("remote.git"));
        env.git(&repo, &["remote", "add", "origin", &remote]);
        std::fs::write(repo.join(".gitignore"), "target\n.env\n").unwrap();
        env.commit(&repo, "a.txt");
        env.git(&repo, &["push", "-q", "origin", "main"]);
        env
    }
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    fn git(&self, dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }
    fn commit(&self, dir: &Path, file: &str) {
        std::fs::write(dir.join(file), "x\n").unwrap();
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-qm", file]);
    }
    /// A worktree that an earlier run left.
    fn left(&self, name: &str) -> PathBuf {
        let p = self.path("repo").join(".turbid").join("worktrees");
        let p = p.join(name);
        let branch = format!("turbid/{name}");
        let args = ["worktree", "add", "-q", "-b", &branch, p.to_str().unwrap()];
        self.git(&self.path("repo"), &args);
        p
    }
    fn turbid(&self, dir: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_turbid"))
            .args(args)
            .current_dir(dir)
            .env("TURBID_HOME", self.path("t"))
            .env("HOME", self.path("home"))
            .env("USERPROFILE", self.path("home"))
            .env("PATH", common::path_with(&self.path("bin")))
            .env("NO_COLOR", "1")
            .env_remove("RUST_LOG")
            .env_remove("TURBID_CLAUDE_BIN")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
    fn worktrees(&self, args: &[&str]) -> String {
        let out = self.turbid(&self.path("repo"), &[&["worktrees"], args].concat());
        let text = [&out.stdout[..], &out.stderr[..]].concat();
        String::from_utf8_lossy(&text).into_owned()
    }
    fn has_branch(&self, name: &str) -> bool {
        let refs = self.path("repo/.git/refs/heads/turbid").join(name);
        refs.exists()
    }
}

#[test]
fn clean_deletes_only_what_loses_nothing() {
    let env = Env::new();
    assert!(env.worktrees(&[]).contains("No Turbid worktrees"));

    let built = env.left("built");
    std::fs::create_dir(built.join("target")).unwrap();
    std::fs::write(built.join("target/x.o"), vec![0; 3_000_000]).unwrap();
    let pushed = env.left("pushed");
    env.commit(&pushed, "p.txt");
    env.git(&pushed, &["push", "-q", "origin", "HEAD:refs/heads/other"]);
    env.git(&env.path("repo"), &["fetch", "-q", "origin"]);

    let changed = env.left("changed");
    std::fs::write(changed.join("new.txt"), "x\n").unwrap();
    let secret = env.left("secret");
    std::fs::write(secret.join(".env"), "x\n").unwrap();
    // Two with the same commit: neither may vouch for the other.
    let twin = env.left("twin");
    env.commit(&twin, "t.txt");
    let twin2 = env.left("twin2");
    env.git(&twin2, &["reset", "-q", "--hard", "turbid/twin"]);
    let locked = env.left("locked");
    env.git(&locked, &["worktree", "lock", "."]);
    // In use, as a running chat marks it.
    let busy = env.left("busy");
    let db = Paths::under(env.path("t")).data_dir.join("chat.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    Journal::open(&db)
        .unwrap()
        .open_chat("c1", &busy.display().to_string(), "claude")
        .unwrap();
    let chat = recover::hold(&recover::lock_dir(&db), "c1").unwrap();

    let list = env.worktrees(&[]);
    let says = |name: &str| {
        list.lines()
            .find(|l| l.split_whitespace().any(|w| w == name))
            .unwrap_or_else(|| panic!("{name}: {list}"))
    };
    assert!(says("built").contains("3.0 MB"), "{list}");
    for (name, what) in [
        ("built", "nothing to lose"),
        ("pushed", "nothing to lose"),
        ("changed", "1 uncommitted"),
        ("secret", ".env"),
        ("twin", "1 commits that no remote"),
        ("twin2", "1 commits that no remote"),
        ("locked", "locked"),
        ("busy", "a chat is open"),
    ] {
        assert!(says(name).contains(what), "{name}: {list}");
    }
    assert!(list.contains("deletes 2 "), "{list}");

    // No answer is a no.
    env.worktrees(&["clean"]);
    assert!(built.exists());
    let out = env.worktrees(&["clean", "--yes"]);
    for p in [&built, &pushed] {
        assert!(!p.exists(), "{out}");
    }
    assert!(!env.has_branch("built") && !env.has_branch("pushed"));
    for p in [&changed, &secret, &twin, &twin2, &locked, &busy] {
        assert!(p.join("a.txt").exists(), "{}: {out}", p.display());
    }
    assert!(env.has_branch("twin"));

    // The chat ended; from inside the worktree it still stays.
    drop(chat);
    let out = env.turbid(&busy, &["worktrees"]);
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.contains("you are in it"), "{out}");
    assert!(env.worktrees(&["clean", "--yes"]).contains("deleted"));
    assert!(!busy.exists());
}

/// What a link in the worktree points to is not the worktree's.
#[test]
fn a_link_out_of_the_worktree_is_not_followed() {
    let env = Env::new();
    let outside = env.path("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "x").unwrap();
    let wt = env.left("linked");
    std::fs::create_dir(wt.join("target")).unwrap();
    let link = wt.join("target").join("link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    // A junction: a symbolic link needs a privilege, and pnpm makes these.
    #[cfg(windows)]
    assert!(
        Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&link, &outside])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(env.worktrees(&["clean", "--yes"]).contains("deleted"));
    assert!(!wt.exists());
    assert!(outside.join("keep.txt").exists());
}

/// Turbid works inside the worktree, and Windows does not delete a folder that is in use.
#[test]
fn a_run_removes_its_own_clean_worktree() {
    let env = Env::new();
    let config = Paths::under(env.path("t")).user_config();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "[features]\nvault = false\ngpu_scheduler = false\n").unwrap();
    let claude = env.path("bin").join("claude");
    common::script(&claude, "#!/bin/sh\nexit 0\n");
    let args = ["run", "--worktree", "clean", "--", "-p", "hi"];
    let out = env.turbid(&env.path("repo"), &args);
    env.turbid(&env.path("repo"), &["daemon", "stop"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("removed the worktree"), "{err}");
    assert!(!env.path("repo/.turbid/worktrees/clean").exists());
    assert!(!env.has_branch("clean"));
}
