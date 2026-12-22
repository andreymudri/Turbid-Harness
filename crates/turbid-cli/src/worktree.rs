//! `turbid run --worktree [name]`: the run works in a new git worktree at
//! `<repo>/.turbid/worktrees/<name>`, on the branch `turbid/<name>`. A worktree left with no
//! changes and no new commits is removed at the end; any other is kept.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use turbid_core::platform::native;

use anyhow::Context as _;

/// Where the worktrees go, under the repository's top folder.
const DIR: &str = ".turbid/worktrees";

/// A worktree this run made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    /// The main checkout's top folder.
    pub top: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    /// The commit it started from.
    pub base: String,
}

/// What happened to the worktree at the end of the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Removed,
    /// It has changes or commits; the reason says which.
    Kept(String),
}

/// Checks a worktree name: 1–64 of `A-Z a-z 0-9 . _ -`, not starting with `.` or `-`.
pub fn check_name(name: &str) -> anyhow::Result<()> {
    let ok = (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !name.starts_with(['.', '-'])
        && !name.contains("..")
        && !name.ends_with(".lock");
    if ok {
        Ok(())
    } else {
        anyhow::bail!(
            "\"{name}\" is not a worktree name: use 1 to 64 letters, digits, '.', '_' or '-', not starting with '.' or '-'"
        )
    }
}

/// A name for a worktree the user did not name: `wt-` and 8 hex digits.
pub fn random_name() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("wt-{}", &id[..8])
}

/// The given name, or a random one when it is empty.
pub fn pick_name(given: &str) -> anyhow::Result<String> {
    if given.is_empty() {
        Ok(random_name())
    } else {
        check_name(given)?;
        Ok(given.to_owned())
    }
}

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("could not run git; is it installed?")?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The repository's top folder, the worktree's path and its branch, without creating
/// anything.
pub fn plan(cwd: &Path, name: &str) -> anyhow::Result<(PathBuf, PathBuf, String)> {
    let top = git(cwd, &["rev-parse", "--show-toplevel"]).map_err(|_| {
        anyhow::anyhow!(
            "--worktree needs a git repository, and {} is not in one",
            cwd.display()
        )
    })?;
    // From inside a worktree, the new one still goes under the main checkout, not nested in
    // the current worktree: the common git dir is the main checkout's `.git`.
    let common = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()
    .map(|p| native(&p));
    let top = native(&top);
    let top = match common {
        Some(c) if c.file_name().is_some_and(|n| n == ".git") => {
            c.parent().map_or_else(|| top.clone(), Path::to_path_buf)
        }
        _ => top,
    };
    Ok((
        top.clone(),
        top.join(DIR).join(name),
        format!("turbid/{name}"),
    ))
}

/// Creates the worktree from `HEAD`.
pub fn create(cwd: &Path, name: &str) -> anyhow::Result<Worktree> {
    let (top, path, branch) = plan(cwd, name)?;
    let base = git(&top, &["rev-parse", "--verify", "HEAD^{commit}"]).map_err(|_| {
        anyhow::anyhow!("--worktree needs a commit to start from; this repository has none")
    })?;
    if path.exists() {
        anyhow::bail!(
            "{} already exists; pick another name or remove it with `git worktree remove`",
            path.display()
        );
    }
    if git(
        &top,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok()
    {
        anyhow::bail!("the branch {branch} already exists; pick another name or delete it");
    }
    let parent = top.join(DIR);
    std::fs::create_dir_all(&parent)
        .with_context(|| format!("could not create {}", parent.display()))?;
    // The main checkout's `git status` stays clean without touching its .gitignore.
    let ignore = parent.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(&ignore, "*\n")
            .with_context(|| format!("could not write {}", ignore.display()))?;
    }
    let p = path.to_string_lossy().into_owned();
    git(
        &top,
        &["worktree", "add", "--quiet", "-b", &branch, &p, &base],
    )?;
    Ok(Worktree {
        top,
        path,
        branch,
        base,
    })
}

impl Worktree {
    /// The folder to work in: the same subfolder of the worktree as `cwd` is of the
    /// repository, when it exists there, else the worktree's top.
    pub fn work_dir(&self, cwd: &Path) -> PathBuf {
        let top = turbid_core::fsutil::canonicalize(&self.top).unwrap_or_else(|_| self.top.clone());
        let cwd = turbid_core::fsutil::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        cwd.strip_prefix(&top)
            .ok()
            .filter(|rel| !rel.as_os_str().is_empty())
            .map(|rel| self.path.join(rel))
            .filter(|d| d.is_dir())
            .unwrap_or_else(|| self.path.clone())
    }

    /// Removes the worktree and its branch when nothing changed in it; keeps it otherwise.
    pub fn finish(&self) -> anyhow::Result<Outcome> {
        let status = git(&self.path, &["status", "--porcelain", "--ignored"])?;
        let head = git(&self.path, &["rev-parse", "HEAD"])?;
        if !status.is_empty() {
            return Ok(Outcome::Kept(
                "it has uncommitted or ignored files".to_owned(),
            ));
        }
        if head != self.base {
            return Ok(Outcome::Kept(format!("{} has new commits", self.branch)));
        }
        let p = self.path.to_string_lossy().into_owned();
        git(&self.top, &["worktree", "remove", &p])?;
        git(&self.top, &["branch", "-D", &self.branch])?;
        Ok(Outcome::Removed)
    }

    /// What `turbid run` prints at the end.
    pub fn report(&self, outcome: &anyhow::Result<Outcome>) -> String {
        match outcome {
            Ok(Outcome::Removed) => format!(
                "turbid: removed the worktree {} (no changes)",
                self.path.display()
            ),
            Ok(Outcome::Kept(why)) => format!(
                "turbid: kept the worktree {} on branch {} ({why}).\n\
                 Merge the branch, or remove both with: git worktree remove --force {} && git branch -D {}",
                self.path.display(),
                self.branch,
                self.path.display(),
                self.branch
            ),
            Err(e) => format!(
                "turbid: left the worktree {} on branch {} as it is: {e:#}",
                self.path.display(),
                self.branch
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/a.txt"), "a\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "first"]);
        dir
    }

    #[test]
    fn names() {
        for ok in ["fix-login", "a", "v1.2_x"] {
            assert!(check_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-x",
            ".x",
            "a/b",
            "a..b",
            "a b",
            "x.lock",
            &"a".repeat(65),
        ] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        let r = random_name();
        assert!(
            r.starts_with("wt-") && r.len() == 11 && check_name(&r).is_ok(),
            "{r}"
        );
        assert_ne!(random_name(), random_name());
        assert_eq!(pick_name("x").unwrap(), "x");
        assert!(pick_name("").unwrap().starts_with("wt-"));
    }

    #[test]
    fn a_clean_worktree_is_removed() {
        let dir = repo();
        let wt = create(&dir.path().join("sub"), "clean").unwrap();
        assert!(wt.path.join("sub/a.txt").is_file());
        assert_eq!(wt.branch, "turbid/clean");
        assert_eq!(wt.work_dir(&dir.path().join("sub")), wt.path.join("sub"));
        assert_eq!(wt.work_dir(dir.path()), wt.path);
        // The main checkout stays clean.
        assert_eq!(git(dir.path(), &["status", "--porcelain"]).unwrap(), "");
        // The same name twice is refused.
        assert!(create(dir.path(), "clean").is_err());

        assert_eq!(wt.finish().unwrap(), Outcome::Removed);
        assert!(!wt.path.exists());
        assert!(
            git(
                dir.path(),
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "refs/heads/turbid/clean"
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn a_worktree_made_from_inside_a_worktree_goes_under_the_main_checkout() {
        let dir = repo();
        let first = create(dir.path(), "first").unwrap();
        let (top, path, _) = plan(&first.path.join("sub"), "second").unwrap();
        let main = dir.path().canonicalize().unwrap();
        assert_eq!(top.canonicalize().unwrap(), main);
        assert_eq!(path, top.join(DIR).join("second"));
        let second = create(&first.path, "second").unwrap();
        assert!(second.path.starts_with(&top), "{}", second.path.display());
        assert!(!first.path.join(DIR).exists());
    }

    #[test]
    fn a_changed_worktree_is_kept() {
        let dir = repo();
        let wt = create(dir.path(), "busy").unwrap();
        std::fs::write(wt.path.join("new.txt"), "x\n").unwrap();
        let out = wt.finish();
        assert!(
            matches!(&out, Ok(Outcome::Kept(why)) if why.contains("uncommitted")),
            "{out:?}"
        );
        assert!(wt.path.exists());
        assert!(wt.report(&out).contains("git branch -D turbid/busy"));
    }

    /// Runs git with a test identity and no signing.
    fn git_t(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn a_worktree_with_only_ignored_files_is_kept() {
        let dir = repo();
        std::fs::write(dir.path().join(".gitignore"), "*.log\n").unwrap();
        git_t(dir.path(), &["add", ".gitignore"]);
        git_t(dir.path(), &["commit", "-qm", "ignore logs"]);
        let wt = create(dir.path(), "logs").unwrap();
        std::fs::write(wt.path.join("run.log"), "x\n").unwrap();
        assert!(matches!(wt.finish(), Ok(Outcome::Kept(_))));
        assert!(
            wt.path.join("run.log").exists(),
            "an ignored file is not deleted"
        );
    }

    #[test]
    fn a_worktree_with_new_commits_is_kept() {
        let dir = repo();
        let wt = create(dir.path(), "done").unwrap();
        std::fs::write(wt.path.join("b.txt"), "b\n").unwrap();
        git_t(&wt.path, &["add", "b.txt"]);
        git_t(&wt.path, &["commit", "-qm", "work"]);
        let out = wt.finish();
        assert!(
            matches!(&out, Ok(Outcome::Kept(why)) if why.contains("new commits")),
            "{out:?}"
        );
        assert!(wt.path.exists());
        assert!(
            git(
                dir.path(),
                &["rev-parse", "--verify", "--quiet", "refs/heads/turbid/done"]
            )
            .is_ok(),
            "the branch stays"
        );
    }

    #[test]
    fn outside_a_repository_it_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let e = create(dir.path(), "x").unwrap_err();
        assert!(format!("{e:#}").contains("needs a git repository"), "{e:#}");
    }
}
