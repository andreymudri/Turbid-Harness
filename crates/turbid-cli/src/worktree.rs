//! `turbid run --worktree [name]`: the run works in a new git worktree at
//! `<repo>/.turbid/worktrees/<name>`, on the branch `turbid/<name>`. A worktree left with no
//! changes and no new commits is removed at the end; any other is kept, and `turbid worktrees`
//! lists those and removes the ones with nothing to lose.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use turbid_core::paths::Paths;
use turbid_core::platform::native;

use anyhow::Context as _;

/// Where the worktrees go, under the repository's top folder.
const DIR: &str = ".turbid/worktrees";

/// Ignored folders that a build, a test run or an install makes again.
const MADE_AGAIN: &[&str] = &[
    "target",
    "node_modules",
    ".venv",
    "venv",
    "dist",
    "build",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".parcel-cache",
    ".gradle",
];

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

/// The folder of the main checkout that `cwd`, in a Turbid worktree, stands for. The daemon works
/// from there: it outlives the run, and on Windows nothing deletes the folder a program is in.
pub fn main_folder(cwd: &Path) -> Option<PathBuf> {
    let worktree = cwd
        .ancestors()
        .find(|a| a.parent().is_some_and(|p| p.ends_with(DIR)))?;
    let top = worktree.ancestors().nth(3)?;
    let same = top.join(cwd.strip_prefix(worktree).ok()?);
    Some(if same.is_dir() {
        same
    } else {
        top.to_path_buf()
    })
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

/// The files of a worktree that its removal would lose: the uncommitted ones, then the ignored
/// ones that no build makes again.
fn own_files(path: &Path) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    // `-z`: names as they are, and a rename's old name in an entry of its own.
    let status = git(path, &["status", "--porcelain", "--ignored", "-z"])?;
    let (mut changed, mut ignored) = (Vec::new(), Vec::new());
    for entry in status.split('\0').filter(|e| !e.is_empty()) {
        match entry.strip_prefix("!! ") {
            Some(f) if made_again(f) => {}
            Some(f) => ignored.push(f.to_owned()),
            None => changed.push(entry.to_owned()),
        }
    }
    Ok((changed, ignored))
}

fn made_again(file: &str) -> bool {
    match file.strip_suffix('/') {
        Some(dir) => {
            let name = dir.rsplit('/').next().unwrap_or(dir);
            MADE_AGAIN.contains(&name) || name.ends_with(".egg-info")
        }
        None => file.ends_with(".pyc") || file.rsplit('/').next() == Some(".coverage"),
    }
}

/// Deletes the folder of a worktree and what git knows of it; its branch stays.
fn delete(top: &Path, path: &Path) -> anyhow::Result<()> {
    // Renamed first: on Windows that fails while a program works in it, before anything is
    // lost. Not `git worktree remove`, which stops at paths too long for it.
    let mut gone = path.as_os_str().to_owned();
    gone.push(".removing");
    let gone = PathBuf::from(gone);
    std::fs::rename(path, &gone)
        .with_context(|| format!("could not move {}; is it in use?", path.display()))?;
    let p = path.to_string_lossy().into_owned();
    if let Err(e) = git(top, &["worktree", "remove", "--force", &p]) {
        let _ = std::fs::rename(&gone, path);
        return Err(e);
    }
    let long = turbid_core::fsutil::canonicalize(&gone).unwrap_or_else(|_| gone.clone());
    std::fs::remove_dir_all(long)
        .with_context(|| format!("could not delete all of {}", gone.display()))
}

/// `turbid worktrees`.
#[derive(Debug, clap::Subcommand)]
pub enum WorktreesCmd {
    /// List this repository's Turbid worktrees and what each would lose (the default)
    List,
    /// Delete those with nothing to lose, with their branches
    Clean {
        /// Do not ask first
        #[arg(long)]
        yes: bool,
    },
}

/// A worktree of an earlier run.
struct Found {
    path: PathBuf,
    /// `turbid/<name>`, when it is still on that branch.
    branch: Option<String>,
    /// Why it has to stay.
    keep: Option<String>,
    bytes: u64,
}

pub fn worktrees(action: Option<WorktreesCmd>) -> anyhow::Result<ExitCode> {
    let cwd = crate::commands::cwd()?;
    let journal = Paths::resolve()?.data_dir.join("chat.db");
    let (top, ..) = plan(&cwd, "x")?;
    let found = find(&top, &cwd, &journal)?;
    if found.is_empty() {
        println!("No Turbid worktrees in {}", top.join(DIR).display());
        return Ok(ExitCode::SUCCESS);
    }
    for w in &found {
        println!(
            "{:>9}  {}  {}",
            size(w.bytes),
            w.path.file_name().unwrap_or_default().to_string_lossy(),
            w.keep.as_deref().unwrap_or("nothing to lose")
        );
    }
    let free: Vec<&Found> = found.iter().filter(|w| w.keep.is_none()).collect();
    let total = size(free.iter().map(|w| w.bytes).sum());
    let Some(WorktreesCmd::Clean { yes }) = action else {
        if !free.is_empty() {
            println!(
                "\n`turbid worktrees clean` deletes {} ({total}).",
                free.len()
            );
        }
        return Ok(ExitCode::SUCCESS);
    };
    if free.is_empty() {
        println!("\nNothing to delete.");
        return Ok(ExitCode::SUCCESS);
    }
    let question = format!(
        "\nDelete the {} with nothing to lose ({total}) and their branches? Close what still works in them first.",
        free.len()
    );
    if !yes && !crate::commands::confirm(&question) {
        return Ok(ExitCode::from(1));
    }
    let mut failed = false;
    for w in free {
        // Asked again: the question may have waited for long.
        let done = match what_keeps(&top, &w.path, &cwd, &journal)? {
            Some(why) => Err(anyhow::anyhow!("{why}")),
            None => delete(&top, &w.path).and_then(|()| match &w.branch {
                Some(b) => git(&top, &["branch", "-D", b]).map(drop),
                None => Ok(()),
            }),
        };
        match done {
            Ok(()) => println!("deleted {}", w.path.display()),
            Err(e) => {
                failed = true;
                eprintln!("kept {}: {e:#}", w.path.display());
            }
        }
    }
    Ok(ExitCode::from(u8::from(failed)))
}

/// The worktrees under [`DIR`] that git knows.
fn find(top: &Path, cwd: &Path, journal: &Path) -> anyhow::Result<Vec<Found>> {
    let real = |p: &Path| turbid_core::fsutil::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let dir = real(&top.join(DIR));
    let list = git(top, &["worktree", "list", "--porcelain", "-z"])?;
    let mut found = Vec::new();
    for entry in list.split("\0\0") {
        let field = |name: &str| entry.split('\0').find_map(|l| l.strip_prefix(name));
        let Some(path) = field("worktree ").map(native) else {
            continue;
        };
        if real(&path).parent() != Some(&dir) || !path.is_dir() {
            continue;
        }
        let own = format!(
            "turbid/{}",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
        let locked = entry.split('\0').any(|l| l.starts_with("locked"));
        found.push(Found {
            branch: (field("branch refs/heads/") == Some(&own)).then_some(own),
            keep: if locked {
                Some("locked with `git worktree lock`".to_owned())
            } else {
                what_keeps(top, &path, cwd, journal)?
            },
            bytes: 0,
            path,
        });
    }
    // They can have hundreds of thousands of files each.
    std::thread::scope(|s| {
        for w in &mut found {
            s.spawn(|| w.bytes = bytes_in(&w.path));
        }
    });
    Ok(found)
}

/// Why the worktree at `path` has to stay, if it does.
fn what_keeps(
    top: &Path,
    path: &Path,
    cwd: &Path,
    journal: &Path,
) -> anyhow::Result<Option<String>> {
    let real = |p: &Path| turbid_core::fsutil::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if real(cwd).starts_with(real(path)) {
        return Ok(Some("you are in it".to_owned()));
    }
    if turbid_chat::recover::in_use(journal, path)? {
        return Ok(Some("a chat is open in it".to_owned()));
    }
    let (changed, ignored) = own_files(path)?;
    if !changed.is_empty() {
        return Ok(Some(format!("{} uncommitted files", changed.len())));
    }
    let head = git(path, &["rev-parse", "HEAD"])?;
    // The branches of the other worktrees do not count: they may go too.
    let only_here = git(
        top,
        &[
            "rev-list",
            "--count",
            &head,
            "--not",
            "--remotes",
            "--tags",
            "--exclude=turbid/*",
            "--branches",
        ],
    )?;
    if only_here != "0" {
        return Ok(Some(format!(
            "{only_here} commits that no remote and no other branch has"
        )));
    }
    Ok((!ignored.is_empty()).then(|| {
        let more = if ignored.len() > 3 { ", …" } else { "" };
        let some = ignored.iter().take(3).cloned().collect::<Vec<_>>();
        format!("ignored files: {}{more}", some.join(", "))
    }))
}

fn bytes_in(dir: &Path) -> u64 {
    let mut total = 0;
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            // Of the link, not of what it points to.
            match e.metadata() {
                Ok(m) if m.is_dir() => dirs.push(e.path()),
                Ok(m) => total += m.len(),
                Err(_) => {}
            }
        }
    }
    total
}

fn size(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss, reason = "shown with one decimal")]
    let mb = bytes as f64 / 1e6;
    if mb >= 1000.0 {
        format!("{:.1} GB", mb / 1000.0)
    } else {
        format!("{mb:.1} MB")
    }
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
        let (changed, ignored) = own_files(&self.path)?;
        let head = git(&self.path, &["rev-parse", "HEAD"])?;
        if !changed.is_empty() || !ignored.is_empty() {
            return Ok(Outcome::Kept(
                "it has uncommitted or ignored files".to_owned(),
            ));
        }
        if head != self.base {
            return Ok(Outcome::Kept(format!("{} has new commits", self.branch)));
        }
        delete(&self.top, &self.path)?;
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
                 Merge the branch, or remove both with: git worktree remove --force {} && git branch -D {}\n\
                 `turbid worktrees` lists those that earlier runs left.",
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
    fn the_daemon_works_outside_the_worktree() {
        let dir = repo();
        let wt = create(dir.path(), "x").unwrap();
        assert_eq!(main_folder(&wt.path).unwrap(), wt.top);
        assert_eq!(
            main_folder(&wt.path.join("sub")).unwrap(),
            wt.top.join("sub")
        );
        assert_eq!(main_folder(&wt.path.join("new")).unwrap(), wt.top);
        assert_eq!(main_folder(&wt.top.join("sub")), None);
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
    fn a_build_alone_does_not_keep_a_worktree() {
        let dir = repo();
        std::fs::write(dir.path().join(".gitignore"), "target\n*.pyc\n").unwrap();
        git_t(dir.path(), &["add", ".gitignore"]);
        git_t(dir.path(), &["commit", "-qm", "ignore builds"]);
        let wt = create(dir.path(), "built").unwrap();
        // Longer than Windows' old limit, as a build's paths are in a worktree.
        let deep = wt
            .path
            .join("target")
            .join("d".repeat(100))
            .join("e".repeat(100));
        let deep = turbid_core::fsutil::canonicalize(&wt.path)
            .unwrap()
            .join(deep.strip_prefix(&wt.path).unwrap());
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("x.o"), "x").unwrap();
        std::fs::write(wt.path.join("sub/a.pyc"), "x").unwrap();
        assert_eq!(wt.finish().unwrap(), Outcome::Removed);
        let left: Vec<_> = std::fs::read_dir(dir.path().join(DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, [".gitignore"]);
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
