//! `open_draft_pr`, `merge_pr` and `create_issue`: the only ways an auto mode run reaches the outside. The
//! model does not push or run `gh`; it asks for these, and nothing is sent unless every check
//! here passes. Never a merge that skips a check, never a force push, never another branch than the run's own, never
//! a change to an issue or label that exists.

use anyhow::{Context as _, bail, ensure};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use turbid_core::platform::DetachExt as _;

mod merge;
pub use merge::Wait;

/// What `turbid run --auto` sets for its hook and for this server.
pub const WORKTREE_ENV: &str = "TURBID_AUTO_WORKTREE";
/// The commit the run started from.
pub const BASE_ENV: &str = "TURBID_AUTO_BASE";
/// The run's own branch.
pub const BRANCH_ENV: &str = "TURBID_AUTO_BRANCH";
/// The branch the user was on: the PR's base when the remote has it.
pub const BASE_BRANCH_ENV: &str = "TURBID_AUTO_BASE_BRANCH";
/// Where `origin` pushed to when the run started.
pub const REMOTE_ENV: &str = "TURBID_AUTO_REMOTE";

const REMOTE: &str = "origin";
/// For one `git push` or `gh` call; the gates have their own limits.
const NETWORK_LIMIT: Duration = Duration::from_secs(180);

/// `gh` lists 30 unless told otherwise.
const LIST_LIMIT: &str = "1000";

/// A program and the arguments that always come first.
#[derive(Debug, Clone)]
pub struct Program {
    pub exe: PathBuf,
    pub args: Vec<String>,
}

#[derive(Debug)]
pub struct DraftPr {
    pub worktree: PathBuf,
    pub base: String,
    pub branch: String,
    pub base_branch: Option<String>,
    pub remote: Option<String>,
    pub turbid: Program,
    pub gh: Program,
    pub wait: Wait,
    /// The last commit the gates passed on. Held for a whole call: two at once would both open
    /// a PR.
    pub passed: tokio::sync::Mutex<Option<String>>,
    /// The newest commit of the start branch on GitHub that this branch has: what is the run's own
    /// starts there. Kept here because the model can move any ref.
    pub published: std::sync::Mutex<Option<String>>,
}

impl DraftPr {
    /// The run this server belongs to; `None` outside auto mode.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let var = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
        let (Some(worktree), Some(base), Some(branch)) =
            (var(WORKTREE_ENV), var(BASE_ENV), var(BRANCH_ENV))
        else {
            return Ok(None);
        };
        let program = |exe: PathBuf| Program {
            exe,
            args: Vec::new(),
        };
        Ok(Some(Self {
            worktree: PathBuf::from(worktree),
            base,
            branch,
            base_branch: var(BASE_BRANCH_ENV),
            remote: var(REMOTE_ENV),
            turbid: program(std::env::current_exe().context("could not find turbid itself")?),
            // Its full path: a `gh` in the worktree is not the user's.
            gh: program(which::which("gh").unwrap_or_else(|_| PathBuf::from("gh"))),
            wait: Wait::default(),
            passed: tokio::sync::Mutex::new(None),
            published: std::sync::Mutex::new(None),
        }))
    }

    /// The commit that the next PR starts from.
    fn base(&self) -> String {
        let published = self.published.lock().unwrap_or_else(|e| e.into_inner());
        published.clone().unwrap_or_else(|| self.base.clone())
    }

    /// Asks GitHub where the start branch is. A branch brought up to date with it also has what
    /// others merged there, and none of that is the run's to answer for.
    async fn find_base(&self) -> anyhow::Result<()> {
        self.same_remote().await?;
        let start = self.base_branch.iter().map(|b| format!("refs/heads/{b}"));
        let mut theirs = Err(anyhow::anyhow!("no branch to ask for"));
        // The PR goes into the default branch when GitHub does not have the start branch.
        for from in start.chain(["HEAD".to_owned()]) {
            theirs = self.fetch(&from).await;
            if theirs.is_ok() {
                break;
            }
        }
        let common = self.git(&["merge-base", &theirs?, "HEAD"]).await?;
        self.git(&["merge-base", "--is-ancestor", &self.base(), &common])
            .await?;
        *self.published.lock().unwrap_or_else(|e| e.into_inner()) = Some(common);
        Ok(())
    }

    /// The commit that `from` is on the remote.
    async fn fetch(&self, from: &str) -> anyhow::Result<String> {
        // By its address: the one the run started with, which `git config` cannot change.
        let remote = self.remote.as_deref().unwrap_or(REMOTE);
        let fetch = self.git_command(&["fetch", "-q", "--no-tags", remote, from]);
        let fetched = self.run("git", fetch, None, Some(NETWORK_LIMIT)).await?;
        ensure!(fetched.ok, "git fetch failed: {}", fetched.err);
        self.git(&["rev-parse", "FETCH_HEAD"]).await
    }

    /// Checks everything, pushes and opens the PR. The answer is for the model.
    pub async fn open(
        &self,
        title: &str,
        body: &str,
        local_only: &[String],
    ) -> anyhow::Result<String> {
        let mut passed = self.passed.lock().await;
        let title = checked(title, body)?;
        let head = self.commits(local_only).await?;
        let remote = self.same_remote().await?;
        let on_remote = self.remote_branches().await?;
        ensure!(
            !on_remote.is_empty(),
            "the run started from commits that are not on `{REMOTE}` yet; pushing would publish them, and that is the user's to do"
        );
        // Before the gates and the push: without `gh` or a login there is no PR to open.
        let open = self.existing(remote).await?;
        let gates = self.gates().await?;
        ensure!(
            self.git(&["rev-parse", "HEAD"]).await? == head,
            "the branch changed while the gates ran; call again"
        );
        *passed = Some(head.clone());

        // The checked commit, by name, so nothing committed since goes along.
        let refspec = format!("{head}:refs/heads/{}", self.branch);
        let pushed = self
            .run(
                "git",
                self.git_command(&["push", "--no-follow-tags", REMOTE, &refspec]),
                None,
                Some(NETWORK_LIMIT),
            )
            .await?;
        ensure!(
            pushed.ok,
            "git push failed, so there is no PR: {}",
            pushed.err
        );
        if let Some(url) = open {
            return Ok(format!(
                "Pushed to the PR that was already open: {url}\nIts title and body are unchanged.\n{gates}"
            ));
        }
        let (worktree, base) = (self.worktree.clone(), self.base());
        let packages =
            tokio::task::spawn_blocking(move || turbid_core::manifests::added(&worktree, &base))
                .await?;
        let body = &match packages {
            Ok(l) if l.is_empty() => body.to_owned(),
            Ok(l) => format!("{body}\n\n## New packages\n\n- `{}`\n", l.join("`\n- `")),
            Err(_) => format!("{body}\n\n## New packages\n\nThey could not be listed.\n"),
        };
        let mut args = vec![
            "pr",
            "create",
            "--draft",
            "--repo",
            remote,
            "--head",
            &self.branch,
            "--title",
            title,
            "--body-file",
            "-",
        ];
        if let Some(b) = self.base_branch.as_ref().filter(|b| on_remote.contains(*b)) {
            args.extend(["--base", b]);
        }
        let made = self.gh(&args, Some(body)).await?;
        ensure!(
            made.ok,
            "the branch {} was pushed, but gh could not open the PR: {}",
            self.branch,
            made.err
        );
        Ok(format!("Draft PR opened: {}\n{gates}", made.out))
    }

    /// Creates an issue in the run's repository, and the labels it lacks. The answer is for the
    /// model.
    pub async fn create_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> anyhow::Result<String> {
        let _one = self.passed.lock().await;
        let title = checked(title, body)?;
        for l in labels {
            // `gh` splits `--label` at commas, and reads a leading `-` as an option.
            ensure!(
                !l.trim().is_empty() && !l.starts_with('-') && !l.contains([',', '"', '\n', '\r']),
                "the label {l:?} is empty, starts with `-` or has a comma, a quote or a line break"
            );
        }
        let Some(remote) = &self.remote else {
            bail!("this repository has no `{REMOTE}` remote, so there is nowhere to create issues");
        };
        // A call repeated after a timeout must not make a second one.
        let open = self
            .gh_list(&[
                "issue",
                "list",
                "--repo",
                remote,
                "--state",
                "open",
                "--limit",
                LIST_LIMIT,
                "--json",
                "title,url",
            ])
            .await?;
        if let Some(i) = open.iter().find(|i| i["title"] == title) {
            return Ok(format!(
                "An issue with this title is already open, so none was created: {}",
                i["url"].as_str().unwrap_or_default()
            ));
        }
        if !labels.is_empty() {
            let known = self
                .gh_list(&[
                    "label", "list", "--repo", remote, "--limit", LIST_LIMIT, "--json", "name",
                ])
                .await?;
            // GitHub's labels ignore case.
            let mut known: BTreeSet<String> = known
                .iter()
                .filter_map(|l| l["name"].as_str())
                .map(str::to_lowercase)
                .collect();
            for l in labels {
                if known.insert(l.to_lowercase()) {
                    let made = self
                        .gh(&["label", "create", l, "--repo", remote], None)
                        .await?;
                    ensure!(
                        made.ok,
                        "gh could not create the label {l}, so there is no issue: {}",
                        made.err
                    );
                }
            }
        }
        let mut args = vec![
            "issue",
            "create",
            "--repo",
            remote,
            "--title",
            title,
            "--body-file",
            "-",
        ];
        for l in labels {
            args.extend(["--label", l]);
        }
        let made = self.gh(&args, Some(body)).await?;
        ensure!(made.ok, "gh could not create the issue: {}", made.err);
        Ok(format!("Issue created: {}", made.out))
    }

    async fn gh_list(&self, args: &[&str]) -> anyhow::Result<Vec<Value>> {
        let listed = self
            .gh(args, None)
            .await
            .context("gh is needed to create issues")?;
        ensure!(
            listed.ok,
            "gh cannot read this repository, so no issue was created: {}",
            listed.err
        );
        serde_json::from_str(&listed.out).context("gh gave no list")
    }

    /// The run's commits, if all of them may leave this machine: the commit they end in.
    async fn commits(&self, local_only: &[String]) -> anyhow::Result<String> {
        let branch = self.git(&["symbolic-ref", "--short", "HEAD"]).await?;
        ensure!(
            branch == self.branch,
            "the worktree is on {branch}, not on the run's own branch {}; switch back first",
            self.branch
        );
        ensure!(
            self.git(&["status", "--porcelain"]).await?.is_empty(),
            "there are uncommitted files; commit what belongs in the PR, remove the rest, and call again"
        );
        let head = self.git(&["rev-parse", "HEAD"]).await?;
        // Without an answer everything since the start counts as the run's, which is stricter.
        let _ = self.find_base().await;
        let base = self.base();
        let range = format!("{base}..{head}");
        self.git(&["merge-base", "--is-ancestor", &base, &head])
            .await
            .context("the branch no longer contains the commit the run started from")?;
        ensure!(head != base, "there are no commits to open a PR with");
        ensure!(
            base == self.base
                || !self
                    .git(&["diff", "--name-only", &base, &head])
                    .await?
                    .is_empty(),
            "there are no changes to open a PR with"
        );

        let text = self
            .git(&["log", "--format=%an <%ae>%n%cn <%ce>%n%B", &range])
            .await?;
        if let Some(line) = attribution(&text) {
            bail!(
                "a commit credits Claude (\"{line}\"); reword it without that line and call again"
            );
        }
        // Every commit's files, not only the final diff: a file added and then deleted is still
        // pushed. Of a merge, those that it took from neither side.
        let each = self
            .git(&[
                "log",
                "--format=",
                "--name-only",
                "--no-renames",
                "-c",
                "-z",
                &range,
            ])
            .await?;
        // A merge can also leave out what the start branch did to a file.
        let whole = self
            .git(&["diff", "--name-only", "--no-renames", "-z", &base, &head])
            .await?;
        let files = format!("{each}\0{whole}");
        for file in files.split(['\0', '\n']).filter(|f| !f.is_empty()) {
            ensure!(
                !turbid_core::privacy::is_local_only(Path::new(file), local_only),
                "a commit has {file}, which privacy.local_only keeps on this machine; take it out of the branch's commits"
            );
            ensure!(
                !is_settings(file),
                "a commit changes {file}, which auto mode may not change; take it out of the branch's commits"
            );
        }
        Ok(head)
    }

    /// The remote's branches that have the commit the run started from.
    async fn remote_branches(&self) -> anyhow::Result<BTreeSet<String>> {
        let out = self
            .git(&[
                "for-each-ref",
                "--contains",
                &self.base,
                "--format=%(refname)",
                &format!("refs/remotes/{REMOTE}/"),
            ])
            .await?;
        let prefix = format!("refs/remotes/{REMOTE}/");
        Ok(out
            .lines()
            .filter_map(|l| l.strip_prefix(&prefix))
            .map(str::to_owned)
            .collect())
    }

    /// The link of the PR this branch already has open.
    async fn existing(&self, remote: &str) -> anyhow::Result<Option<String>> {
        let listed = self
            .gh(
                &[
                    "pr",
                    "list",
                    "--repo",
                    remote,
                    "--head",
                    &self.branch,
                    "--state",
                    "open",
                    "--json",
                    "url",
                ],
                None,
            )
            .await
            .context("gh is needed to open a PR; the commits stay in the worktree")?;
        ensure!(
            listed.ok,
            "gh cannot reach this repository, so the commits stay in the worktree: {}",
            listed.err
        );
        let list: Value = serde_json::from_str(&listed.out).context("gh gave no PR list")?;
        let url = list.pointer("/0/url").and_then(Value::as_str);
        Ok(url.map(str::to_owned))
    }

    /// Runs the gates here: the end of a turn is no proof that they passed.
    async fn gates(&self) -> anyhow::Result<String> {
        let mut c = command(&self.turbid);
        c.args(["gates", "check", "--strict", "--base", &self.base()]);
        let ran = self.run("the quality gates", c, None, None).await?;
        ensure!(
            ran.ok,
            "the quality gates do not pass, so nothing was pushed. Fix this and call again:\n{}\n{}",
            ran.out,
            ran.err
        );
        Ok(format!("{}\n{}", ran.out, ran.err).trim().to_owned())
    }

    fn git_command(&self, args: &[&str]) -> std::process::Command {
        let mut c = std::process::Command::new("git");
        c.args(["-c", "core.quotePath=false"]).args(args);
        c
    }

    async fn git(&self, args: &[&str]) -> anyhow::Result<String> {
        let ran = self.run("git", self.git_command(args), None, None).await?;
        ensure!(
            ran.ok,
            "git {} failed: {}",
            args.first().copied().unwrap_or_default(),
            ran.err
        );
        Ok(ran.out)
    }

    async fn gh(&self, args: &[&str], stdin: Option<&str>) -> anyhow::Result<Ran> {
        let mut c = command(&self.gh);
        c.args(args);
        self.run("gh", c, stdin, Some(NETWORK_LIMIT)).await
    }

    async fn run(
        &self,
        what: &str,
        mut c: std::process::Command,
        stdin: Option<&str>,
        limit: Option<Duration>,
    ) -> anyhow::Result<Ran> {
        use tokio::io::AsyncWriteExt as _;
        c.current_dir(&self.worktree)
            // Nobody is here to answer a login.
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env("GH_PROMPT_DISABLED", "1")
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .own_group();
        let mut c = tokio::process::Command::from(c);
        let mut child = c
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("could not run {what}"))?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            // A program that ends without reading it says why on stderr.
            let _ = pipe.write_all(text.as_bytes()).await;
        }
        let done = child.wait_with_output();
        let out = match limit {
            Some(l) => tokio::time::timeout(l, done)
                .await
                .with_context(|| format!("{what} took longer than {} s", l.as_secs()))?,
            None => done.await,
        }
        .with_context(|| format!("could not run {what}"))?;
        let text = |b: &[u8]| without_logins(String::from_utf8_lossy(b).trim());
        Ok(Ran {
            ok: out.status.success(),
            out: text(&out.stdout),
            err: text(&out.stderr),
        })
    }
}

struct Ran {
    ok: bool,
    out: String,
    err: String,
}

fn command(p: &Program) -> std::process::Command {
    let mut c = std::process::Command::new(&p.exe);
    c.args(&p.args);
    c
}

/// The title, trimmed, if it and the body may be published.
fn checked<'a>(title: &'a str, body: &str) -> anyhow::Result<&'a str> {
    let title = title.trim();
    ensure!(
        !title.is_empty() && !title.contains(['\n', '\r']),
        "the title must be one line"
    );
    for (what, text) in [("title", title), ("body", body)] {
        if let Some(line) = attribution(text) {
            bail!("the {what} credits Claude (\"{line}\"); remove that line and call again");
        }
    }
    Ok(title)
}

/// The settings of Turbid and of Claude Code, which the run may not change.
fn is_settings(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        [.., ".turbid.toml" | ".mcp.json"] => true,
        [.., ".claude", file] => file.starts_with("settings") && file.ends_with(".json"),
        _ => parts.contains(&".turbid") || path.contains(".claude/hooks/"),
    }
}

/// The first line that credits Claude for the work.
fn attribution(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| {
        let l = line.to_lowercase();
        let claude = l.contains("claude") || l.contains("anthropic");
        let credits = [
            "co-authored-by",
            "generated with",
            "generated by",
            "written by",
            "written with",
            "created with",
            "assisted-by",
            "signed-off-by",
        ];
        (claude && credits.iter().any(|c| l.contains(c)))
            || l.contains("@anthropic.com")
            || l.contains("claude.com/claude-code")
            || l.contains("claude.ai/code")
            || l.starts_with("claude-session:")
            || l.starts_with("claude <")
    })
}

/// `text` without the `user:password@` of its links, which `git` prints as they are.
fn without_logins(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (before, after) = rest.split_at(i + 3);
        out.push_str(before);
        let end = after
            .find(|c: char| c == '/' || c.is_whitespace() || c == '\'' || c == '"')
            .unwrap_or(after.len());
        let host = after[..end].rfind('@').map_or(0, |at| at + 1);
        rest = &after[host..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_credits_and_leaves_the_subject_alone() {
        for line in [
            "Co-Authored-By: Claude Opus <noreply@anthropic.com>",
            "co-authored-by: claude <x@y.z>",
            "Generated with [Claude Code](https://claude.com/claude-code)",
            "Claude-Session: https://claude.ai/code/s",
            "Claude <c@example.com>",
        ] {
            assert!(
                attribution(&format!("Fix it\n\n{line}")).is_some(),
                "{line}"
            );
        }
        for line in [
            "Deny the call when Claude Code's hook fails",
            "Co-authored-by: Ana <ana@example.com>",
            "Generated with protoc",
        ] {
            assert_eq!(attribution(line), None, "{line}");
        }
    }

    #[test]
    fn links_lose_their_logins() {
        assert_eq!(
            without_logins("fatal: 'https://u:tok@h.example/o/r' and https://h/a@b"),
            "fatal: 'https://h.example/o/r' and https://h/a@b"
        );
    }

    #[test]
    fn knows_the_settings_files() {
        for f in [
            ".turbid.toml",
            "a/.mcp.json",
            ".claude/settings.local.json",
            ".claude/hooks/x.sh",
            ".turbid/task.toml",
        ] {
            assert!(is_settings(f), "{f}");
        }
        for f in [
            "src/settings.json",
            ".claude/skills/a.md",
            "docs/turbid.toml",
        ] {
            assert!(!is_settings(f), "{f}");
        }
    }
}
