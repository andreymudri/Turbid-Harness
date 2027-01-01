//! `open_draft_pr` and `create_issue` against a local bare remote, a fake `gh` and fake gates.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use turbid_core::platform::{Shell, shell, slashed};
use turbid_mcp::draft_pr::{DraftPr, Program, Wait};

const BRANCH: &str = "turbid/x";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct Env {
    dir: tempfile::TempDir,
    run: DraftPr,
}

impl Env {
    /// A clone of a bare remote, on the run's branch with one commit.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        git(d, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        git(d, &["init", "-q", "-b", "main", "wt"]);
        let wt = d.join("wt");
        let remote = slashed(&d.join("remote.git"));
        git(&wt, &["remote", "add", "origin", &remote]);
        // For the commits that no helper here makes: CI has no identity of its own.
        git(&wt, &["config", "user.name", "t"]);
        git(&wt, &["config", "user.email", "t@example.invalid"]);
        git(&wt, &["config", "commit.gpgsign", "false"]);
        std::fs::write(wt.join("a.txt"), "a\n").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-qm", "base"]);
        git(&wt, &["push", "-q", "origin", "main"]);
        let base = git(&wt, &["rev-parse", "HEAD"]);
        git(&wt, &["switch", "-qc", BRANCH]);
        let log = slashed(&d.join("log"));
        let here = slashed(d);
        let gates = Self::program(
            d,
            "turbid.sh",
            &format!(
                "echo \"turbid $*\" >> '{log}'; [ -f '{here}/red' ] && echo 'a test failed' && exit 1; [ -f '{here}/late' ] && sh '{here}/late'; echo 'gates: all checks pass'"
            ),
        );
        let gh = Self::program(
            d,
            "gh.sh",
            &format!(
                "echo \"gh $*\" >> '{log}'; [ -f '{here}/logged-out' ] && echo 'not logged in' >&2 && exit 4\nif [ \"$1 $2\" = 'label list' ]; then cat '{here}/labels' 2>/dev/null || echo '[]'; elif [ \"$1 $2\" = 'issue list' ]; then cat '{here}/issues' 2>/dev/null || echo '[]'; elif [ \"$1\" = issue ]; then cat > '{here}/body'; echo https://h.example/issues/7; elif [ \"$1 $2\" = 'repo view' ]; then cat '{here}/repo'; elif [ \"$1 $2\" = 'pr view' ]; then cat '{here}/view'; [ -f '{here}/view2' ] && mv '{here}/view2' '{here}/view' && [ -f '{here}/view3' ] && mv '{here}/view3' '{here}/view2'; true; elif [ \"$1 $2\" = 'pr ready' ]; then true; elif [ \"$1 $2\" = 'pr merge' ]; then [ -f '{here}/onmerge' ] && sh '{here}/onmerge' >&2; sed -i.bak 's/OPEN/MERGED/' '{here}/view'; elif [ \"$2\" = list ]; then cat '{here}/open' 2>/dev/null || echo '[]'; else cat > '{here}/body'; echo https://h.example/pull/1; fi"
            ),
        );
        let env = Self {
            run: DraftPr {
                worktree: wt,
                base,
                branch: BRANCH.into(),
                base_branch: Some("main".into()),
                remote: Some(remote),
                turbid: gates,
                gh,
                wait: Wait {
                    every: Duration::from_millis(10),
                    settle: Duration::ZERO,
                    limit: Duration::from_secs(20),
                },
                passed: Default::default(),
                published: Default::default(),
            },
            dir,
        };
        env.commit("b.txt", "Add b");
        env
    }

    fn program(dir: &Path, name: &str, body: &str) -> Program {
        let path = dir.join(name);
        std::fs::write(&path, format!("{body}\n")).unwrap();
        let Shell::Posix(sh) = shell() else {
            panic!("needs sh");
        };
        Program {
            exe: sh.clone(),
            args: vec![slashed(&path)],
        }
    }

    fn wt(&self) -> &Path {
        &self.run.worktree
    }
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    fn write(&self, file: &str) {
        let p = self.wt().join(file);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x\n").unwrap();
    }
    fn commit(&self, file: &str, message: &str) {
        self.write(file);
        git(self.wt(), &["add", "-f", "."]);
        git(self.wt(), &["commit", "-qm", message]);
    }
    fn log(&self) -> String {
        std::fs::read_to_string(self.path("log")).unwrap_or_default()
    }
    /// The branch on the remote, if any.
    fn pushed(&self) -> Option<String> {
        let refs = git(
            &self.path("remote.git"),
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        refs.lines()
            .find_map(|l| l.strip_prefix("refs/heads/turbid/x "))
            .map(str::to_owned)
    }
    async fn open(&self) -> Result<String, String> {
        self.open_with("Add b", "It adds b.").await
    }
    async fn open_with(&self, title: &str, body: &str) -> Result<String, String> {
        self.run
            .open(title, body, &["secret/**".into()])
            .await
            .map_err(|e| format!("{e:#}"))
    }
    /// What GitHub says of the PR: its one check, with `conclusion` empty while it runs.
    fn pr(&self, file: &str, conclusion: &str, draft: bool) {
        let head = git(self.wt(), &["rev-parse", "HEAD"]);
        let status = if conclusion.is_empty() {
            "IN_PROGRESS"
        } else {
            "COMPLETED"
        };
        std::fs::write(
            self.path(file),
            format!(
                r#"{{"state":"OPEN","isDraft":{draft},"headRefOid":"{head}","baseRefName":"main","mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":"","statusCheckRollup":[{{"name":"ci","status":"{status}","conclusion":"{conclusion}"}}]}}"#
            ),
        )
        .unwrap();
        std::fs::write(self.path("open"), r#"[{"url":"https://h.example/pull/1"}]"#).unwrap();
        std::fs::write(
            self.path("repo"),
            r#"{"viewerDefaultMergeMethod":"SQUASH","squashMergeAllowed":false,"mergeCommitAllowed":false,"rebaseMergeAllowed":true}"#,
        )
        .unwrap();
    }
    async fn merge(&self) -> Result<String, String> {
        self.run
            .merge(&["secret/**".into()])
            .await
            .map_err(|e| format!("{e:#}"))
    }
    /// It refuses and says why, and the PR stays open.
    async fn leaves_open(&self, why: &str) {
        let e = self.merge().await.unwrap_err();
        assert!(e.contains(why), "{e}");
        assert!(!self.log().contains("pr merge"), "{why}");
    }
    /// It refuses, says why, and nothing left the machine.
    async fn refuses(&self, why: &str) {
        let e = self.open().await.unwrap_err();
        assert!(e.contains(why), "{e}");
        assert_eq!(self.pushed(), None, "{why}");
        assert!(!self.log().contains("pr create"), "{why}");
    }
}

#[tokio::test]
async fn pushes_the_branch_and_opens_a_draft() {
    let env = Env::new();
    let out = env.open().await.unwrap();
    assert!(out.contains("https://h.example/pull/1"), "{out}");
    assert_eq!(env.pushed(), Some(git(env.wt(), &["rev-parse", "HEAD"])));
    let log = env.log();
    assert!(
        log.contains(&format!("gates check --strict --base {}", env.run.base)),
        "{log}"
    );
    assert!(log.contains("pr create --draft"), "{log}");
    assert!(
        log.contains("--head turbid/x") && log.contains("--base main"),
        "{log}"
    );
    let body = std::fs::read_to_string(env.path("body")).unwrap();
    assert_eq!(body, "It adds b.");

    // More work goes to the same PR.
    std::fs::write(env.path("open"), r#"[{"url":"https://h.example/pull/1"}]"#).unwrap();
    env.commit("c.txt", "Add c");
    assert!(env.open().await.unwrap().contains("already open"));
    assert_eq!(env.log().matches("pr create").count(), 1);
    assert_eq!(env.pushed(), Some(git(env.wt(), &["rev-parse", "HEAD"])));

    // Rewritten history would need force, which it never uses.
    let before = env.pushed();
    git(env.wt(), &["commit", "-q", "--amend", "-m", "Other"]);
    assert!(env.open().await.unwrap_err().contains("git push failed"));
    assert_eq!(env.pushed(), before);
}

#[tokio::test]
async fn refuses_what_may_not_leave() {
    let env = Env::new();
    env.write("loose.txt");
    env.refuses("uncommitted").await;
    std::fs::remove_file(env.wt().join("loose.txt")).unwrap();

    std::fs::write(env.path("red"), "").unwrap();
    env.refuses("a test failed").await;
    std::fs::remove_file(env.path("red")).unwrap();

    std::fs::write(env.path("logged-out"), "").unwrap();
    env.refuses("not logged in").await;
    std::fs::remove_file(env.path("logged-out")).unwrap();

    let e = env.open_with("Add b", "Generated with Claude Code").await;
    assert!(e.unwrap_err().contains("the body credits Claude"));
    let e = env.open_with("a\nb", "x").await;
    assert!(e.unwrap_err().contains("one line"));
    assert_eq!(env.pushed(), None);

    git(env.wt(), &["switch", "-qc", "other"]);
    env.refuses("not on the run's own branch").await;
}

#[tokio::test]
async fn refuses_commits_that_may_not_leave() {
    let env = Env::new();
    env.commit(
        "d.txt",
        "Add d\n\nCo-Authored-By: Claude <noreply@anthropic.com>",
    );
    env.refuses("a commit credits Claude").await;

    // Deleted again, it is still in the history that would be pushed.
    let env = Env::new();
    env.commit("secret/k.txt", "Add k");
    git(env.wt(), &["rm", "-q", "secret/k.txt"]);
    git(env.wt(), &["commit", "-qm", "Remove k"]);
    env.refuses("privacy.local_only").await;

    let env = Env::new();
    env.commit(".turbid.toml", "Settings");
    env.refuses("auto mode may not change").await;

    let env = Env::new();
    git(env.wt(), &["reset", "-q", "--hard", &env.run.base]);
    env.refuses("no commits").await;
}

#[tokio::test]
async fn refuses_another_remote_and_unpublished_history() {
    let mut env = Env::new();
    git(
        env.wt(),
        &["remote", "set-url", "origin", "https://elsewhere.example/r"],
    );
    env.refuses("does not point where it did").await;
    env.run.remote = None;
    env.refuses("no `origin` remote").await;

    // Started from a commit the user never pushed.
    let mut env = Env::new();
    env.run.base = git(env.wt(), &["rev-parse", "HEAD"]);
    env.commit("c.txt", "Add c");
    env.refuses("not on `origin` yet").await;
}

#[tokio::test]
async fn refuses_a_branch_that_moved_while_the_gates_ran() {
    let env = Env::new();
    std::fs::write(
        env.path("late"),
        "git -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty -m late\n",
    )
    .unwrap();
    env.refuses("changed while the gates ran").await;
}

#[tokio::test]
async fn creates_an_issue_with_its_labels() {
    let env = Env::new();
    // An issue is not about the commits: loose files do not matter.
    env.write("loose.txt");
    std::fs::write(env.path("labels"), r#"[{"name":"Bug"}]"#).unwrap();
    let labels = ["bug".to_owned(), "audit-1".to_owned()];
    let out = env
        .run
        .create_issue("It crashes", "Steps.", &labels)
        .await
        .unwrap();
    assert!(out.contains("https://h.example/issues/7"), "{out}");
    let log = env.log();
    let remote = env.run.remote.as_deref().unwrap();
    assert!(
        log.contains(&format!("issue create --repo {remote} --title It crashes")),
        "{log}"
    );
    assert!(log.contains("--label bug --label audit-1"), "{log}");
    // Only the label that was missing.
    assert_eq!(log.matches("label create").count(), 1, "{log}");
    assert!(log.contains("label create audit-1"), "{log}");
    let body = std::fs::read_to_string(env.path("body")).unwrap();
    assert_eq!(body, "Steps.");
    assert_eq!(env.pushed(), None);
}

#[tokio::test]
async fn an_open_issue_is_not_created_twice() {
    let env = Env::new();
    std::fs::write(
        env.path("issues"),
        r#"[{"title":"It crashes","url":"https://h.example/issues/3"}]"#,
    )
    .unwrap();
    let out = env.run.create_issue("It crashes", "x", &[]).await.unwrap();
    assert!(
        out.contains("already open") && out.contains("/issues/3"),
        "{out}"
    );
    assert!(!env.log().contains("issue create"));
}

#[tokio::test]
async fn refuses_an_issue_that_may_not_leave() {
    let mut env = Env::new();
    for (title, body, label, why) in [
        ("a\nb", "x", "bug", "one line"),
        ("a", "Generated with Claude Code", "bug", "credits Claude"),
        ("a", "x", "a,b", "label"),
        ("a", "x", "--force", "label"),
    ] {
        let e = env.run.create_issue(title, body, &[label.into()]).await;
        let e = format!("{:#}", e.unwrap_err());
        assert!(e.contains(why), "{e}");
    }
    std::fs::write(env.path("logged-out"), "").unwrap();
    let e = env.run.create_issue("a", "x", &[]).await.unwrap_err();
    assert!(format!("{e:#}").contains("not logged in"), "{e:#}");
    env.run.remote = None;
    let e = env.run.create_issue("a", "x", &[]).await.unwrap_err();
    assert!(format!("{e:#}").contains("no `origin` remote"), "{e:#}");
    assert!(!env.log().contains("create"), "{}", env.log());
}

#[tokio::test]
async fn merges_the_checked_commit_once_github_is_green() {
    let env = Env::new();
    env.open().await.unwrap();
    env.pr("view", "", true);
    env.pr("view2", "SUCCESS", false);
    let out = env.merge().await.unwrap();
    assert!(
        out.contains("merged into main: https://h.example/pull/1"),
        "{out}"
    );
    let log = env.log();
    let head = git(env.wt(), &["rev-parse", "HEAD"]);
    assert!(
        log.contains("pr ready https://h.example/pull/1")
            && log.contains(&format!(
                "pr merge https://h.example/pull/1 --rebase --match-head-commit {head}"
            )),
        "{log}"
    );
    assert!(!log.contains("--admin"), "{log}");
    // They passed on this commit when the PR was opened.
    assert_eq!(log.matches("gates check").count(), 1, "{log}");
}

#[tokio::test]
async fn does_not_merge_what_is_not_checked() {
    let mut env = Env::new();
    env.leaves_open("no open PR").await;

    env.pr("view", "FAILURE", false);
    env.leaves_open("did not pass on GitHub").await;

    // Another server never saw the gates pass: they run again.
    env.pr("view", "SUCCESS", false);
    std::fs::write(env.path("red"), "").unwrap();
    env.run.passed = Default::default();
    env.leaves_open("a test failed").await;
    std::fs::remove_file(env.path("red")).unwrap();

    env.run.wait.limit = Duration::ZERO;
    env.pr("view", "", false);
    env.leaves_open("still running: ci").await;

    env.pr("view", "SUCCESS", false);
    env.write("loose.txt");
    env.leaves_open("uncommitted").await;
    std::fs::remove_file(env.wt().join("loose.txt")).unwrap();

    // Committed after the push.
    env.commit("c.txt", "Add c");
    env.leaves_open("latest commits").await;

    env.pr("view", "SUCCESS", false);
    let view = std::fs::read_to_string(env.path("view")).unwrap();
    std::fs::write(
        env.path("view"),
        view.replace(r#""baseRefName":"main""#, r#""baseRefName":"prod""#),
    )
    .unwrap();
    env.leaves_open("where the run started").await;
}

/// `gh` opens such a PR against the default branch, which is not where the user was.
#[tokio::test]
async fn does_not_merge_when_the_start_branch_is_not_on_the_remote() {
    for start in [None, Some("work".to_owned())] {
        let mut env = Env::new();
        env.open().await.unwrap();
        env.pr("view", "SUCCESS", true);
        env.run.base_branch = start;
        env.leaves_open("the user's to do").await;
        assert!(!env.log().contains("pr ready"), "{}", env.log());
    }
}

/// Jobs that need others are created only after those end.
#[tokio::test]
async fn one_green_look_is_not_enough() {
    let env = Env::new();
    env.open().await.unwrap();
    env.pr("view", "SUCCESS", false);
    env.pr("view2", "SUCCESS", false);
    let later = std::fs::read_to_string(env.path("view2")).unwrap().replace(
        r#""statusCheckRollup":["#,
        r#""statusCheckRollup":[{"name":"deploy","status":"COMPLETED","conclusion":"FAILURE"},"#,
    );
    // The first look is `merge`'s own; the script swaps the file in after it.
    std::fs::write(env.path("view3"), later).unwrap();
    env.leaves_open("deploy").await;
}

#[tokio::test]
async fn does_not_merge_a_branch_that_moved_while_the_gates_ran() {
    let mut env = Env::new();
    env.pr("view", "SUCCESS", false);
    env.run.passed = Default::default();
    std::fs::write(
        env.path("late"),
        "echo y > late.txt; git add late.txt; git commit -qm late",
    )
    .unwrap();
    env.leaves_open("changed while the gates ran").await;
}

impl Env {
    /// Someone pushes two commits to `main`: one that credits Claude and one that changes the
    /// settings. This clone does not know them yet.
    fn others_push(&self) -> String {
        let (remote, clone) = (self.path("remote.git"), self.path("others"));
        let d = self.dir.path();
        git(d, &["clone", "-q", &slashed(&remote), &slashed(&clone)]);
        for (file, message) in [
            (
                "o.txt",
                "Other\n\nCo-Authored-By: Claude <noreply@anthropic.com>",
            ),
            (".turbid.toml", "Settings"),
        ] {
            std::fs::write(clone.join(file), "o\n").unwrap();
            git(&clone, &["add", "-f", "."]);
            git(&clone, &["commit", "-qm", message]);
        }
        git(&clone, &["push", "-q", "origin", "main"]);
        git(&clone, &["rev-parse", "HEAD"])
    }
}

/// What the start branch has on GitHub is not the run's, however it came into the branch.
#[tokio::test]
async fn commits_of_the_start_branch_are_not_the_runs() {
    // Before the first commit, so nothing is merged.
    let env = Env::new();
    let main = env.others_push();
    git(env.wt(), &["reset", "-q", "--hard", &env.run.base]);
    git(env.wt(), &["pull", "-q", "--ff-only", "origin", "main"]);
    env.refuses("no commits").await;
    env.commit("c.txt", "Add c");
    env.open().await.unwrap();
    let base = format!("gates check --strict --base {main}");
    assert!(env.log().contains(&base), "{}", env.log());

    // After one.
    let env = Env::new();
    let main = env.others_push();
    git(env.wt(), &["fetch", "-q", "origin"]);
    git(env.wt(), &["merge", "-q", "--no-edit", "origin/main"]);
    env.open().await.unwrap();
    let base = format!("gates check --strict --base {main}");
    assert!(env.log().contains(&base), "{}", env.log());
}

#[tokio::test]
async fn a_merge_hides_nothing() {
    // It drops what `main` did to the settings.
    let env = Env::new();
    env.others_push();
    git(env.wt(), &["fetch", "-q", "origin"]);
    git(
        env.wt(),
        &["merge", "-q", "-s", "ours", "--no-edit", "origin/main"],
    );
    env.refuses("auto mode may not change").await;

    // It adds a file that neither side has.
    let env = Env::new();
    env.others_push();
    git(env.wt(), &["fetch", "-q", "origin"]);
    git(env.wt(), &["merge", "-q", "--no-commit", "origin/main"]);
    env.write("secret/k.txt");
    git(env.wt(), &["add", "-f", "."]);
    git(env.wt(), &["commit", "-qm", "Merge"]);
    env.refuses("privacy.local_only").await;

    // The model can move the ref that says where `main` is on GitHub.
    let env = Env::new();
    env.commit(
        "d.txt",
        "Add d\n\nCo-Authored-By: Claude <noreply@anthropic.com>",
    );
    git(
        env.wt(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    env.commit("e.txt", "Add e");
    env.refuses("a commit credits Claude").await;
}

impl Env {
    /// GitHub squashes the branch into `main`, where someone else then changes `file`.
    fn squashes(&self, file: &str) {
        let (remote, clone) = (
            slashed(&self.path("remote.git")),
            slashed(&self.path("github")),
        );
        std::fs::write(
            self.path("onmerge"),
            format!(
                "set -e\ngit clone -q '{remote}' '{clone}'\ncd '{clone}'\ngit config user.name O\ngit config user.email o@example.com\n\
                 git merge -q --squash origin/{BRANCH}\ngit commit -qm 'Add b (#1)'\necho other > {file}\ngit add .\n\
                 git commit -qm 'Other work' -m 'Co-Authored-By: Claude <noreply@anthropic.com>'\ngit push -q origin main\n"
            ),
        )
        .unwrap();
    }
}

/// A run can go on after its PR is merged. The next one has only what is new.
#[tokio::test]
async fn the_next_pr_after_a_squash_has_only_the_new_work() {
    let env = Env::new();
    env.open().await.unwrap();
    env.pr("view", "SUCCESS", false);
    env.squashes("other.txt");
    let out = env.merge().await.unwrap();
    assert!(out.contains("merged into main"), "{out}");
    std::fs::remove_file(env.path("open")).unwrap();

    let e = env.open().await.unwrap_err();
    assert!(e.contains("no changes"), "{e}");

    env.commit("c.txt", "Add c");
    env.open().await.unwrap();
    let main = git(&env.path("remote.git"), &["rev-parse", "main"]);
    let pushed = env.pushed().unwrap();
    assert_eq!(
        git(
            env.wt(),
            &["diff", "--name-only", &format!("{main}...{pushed}")]
        ),
        "c.txt"
    );
    assert!(
        env.log()
            .contains(&format!("gates check --strict --base {main}")),
        "{}",
        env.log()
    );
}

/// It merged, and says that this branch cannot go on; the worktree stays as it was.
#[tokio::test]
async fn a_merge_that_cannot_come_back_leaves_the_branch_alone() {
    let env = Env::new();
    env.open().await.unwrap();
    env.pr("view", "SUCCESS", false);
    env.squashes("b.txt");
    let head = git(env.wt(), &["rev-parse", "HEAD"]);
    let out = env.merge().await.unwrap();
    assert!(
        out.starts_with("PR merged into main") && out.contains("new run"),
        "{out}"
    );
    assert_eq!(git(env.wt(), &["rev-parse", "HEAD"]), head);
    assert_eq!(git(env.wt(), &["status", "--porcelain"]), "");
}
