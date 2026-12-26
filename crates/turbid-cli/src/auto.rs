//! Auto mode on the command line: what a run needs to be started in it, and
//! `turbid hook auto-pre-tool`, which it asks before every tool call. The rules are
//! `turbid_core::command_risk::alone`; this file adds what needs the disk: symlinks, and
//! whether the project declares what a command would install.
//!
//! Claude Code runs the call when a hook crashes, times out or answers nonsense, and blocks it
//! only on a denial or exit code 2. So every failure here ends in exit code 2.

use crate::gates::git;
use anyhow::{Context as _, anyhow};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use turbid_core::command_risk::alone::{Verdict, judge};
use turbid_core::config::{AuthMode, Config};
use turbid_mcp::draft_pr::{BASE_BRANCH_ENV, BASE_ENV, BRANCH_ENV, REMOTE_ENV, WORKTREE_ENV};

/// Claude Code's timeout for the hook. It lets the call through when this runs out, so the hook
/// ends itself well before.
pub const HOOK_TIMEOUT_S: u64 = 60;
const OWN_LIMIT: Duration = Duration::from_secs(20);

pub const NEEDS_WORKTREE: &str =
    "Auto mode works only in a worktree of its own: start `turbid run --auto`";

/// Added to the system prompt.
pub const RULES: &str = "\
# Auto mode
Nobody is at the keyboard until this turn ends. Do the whole task in this turn.
- Do not ask questions. Take the safest option, and list every such assumption in your last message.
- A denied call stays denied: do not look for another way to do the same thing. Do the rest of the \
task, and say in your last message what is left and why.
- Install only packages the project already declares.
- Commit your work on the current branch. Never credit an AI in a commit, a title or a body.
- When the task is done and committed, call the `open_draft_pr` tool. It runs the quality gates, \
pushes and opens the draft PR; when it refuses, fix what it says.
- When the user asked for GitHub issues, call the `create_issue` tool once for each. It also \
creates the labels that are missing.
- Do not push or change anything with `gh` yourself.";

/// The worktree of a run, and what the user's checkout looked like when it was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub worktree: PathBuf,
    pub branch: String,
    pub base: String,
    base_branch: Option<String>,
    remote: Option<String>,
    /// `origin` has the commit the run starts from.
    published: bool,
}

impl Place {
    pub fn of(wt: &crate::worktree::Worktree, cwd: &Path) -> Self {
        let ask = |args: &[&str]| {
            git(cwd, args)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        Self {
            worktree: wt.path.clone(),
            branch: wt.branch.clone(),
            base: wt.base.clone(),
            base_branch: ask(&["symbolic-ref", "--short", "-q", "HEAD"]),
            remote: ask(&["remote", "get-url", "--push", "origin"]),
            published: ask(&["for-each-ref", "--contains", "HEAD", "refs/remotes/origin/"])
                .is_some(),
        }
    }

    pub fn vars(&self) -> Vec<(&'static str, String)> {
        let mut out = vec![
            (WORKTREE_ENV, self.worktree.display().to_string()),
            (BASE_ENV, self.base.clone()),
            (BRANCH_ENV, self.branch.clone()),
        ];
        out.extend(self.base_branch.clone().map(|b| (BASE_BRANCH_ENV, b)));
        out.extend(self.remote.clone().map(|r| (REMOTE_ENV, r)));
        out
    }

    /// Why the run cannot end in a PR, said while the user is still there.
    pub fn warnings(&self) -> Vec<String> {
        let why = if self.remote.is_none() {
            "this repository has no `origin` remote"
        } else if !self.published {
            "your current commit is not on `origin` yet, and pushing it is yours to do"
        } else if which::which("gh").is_err() {
            "`gh` is not installed"
        } else {
            return Vec::new();
        };
        vec![format!(
            "turbid: this run cannot open a draft PR: {why}. Its commits will stay in the worktree."
        )]
    }
}

/// Whether this configuration has auto mode, or why not.
pub fn support(config: &Config, args: &crate::run::RunArgs) -> Result<(), String> {
    if args.local.is_some() {
        return Err("Auto mode works only with Claude for now, not with a local model".into());
    }
    if args.api_key || config.auth == AuthMode::ApiKey {
        return Err("Auto mode works only with your Claude subscription for now: it was not tested with an API key".into());
    }
    Ok(())
}

/// What the chat gets: the run's place and limits, or why there is no auto mode.
pub fn options(
    ctx: &crate::run::RunContext,
    args: &crate::run::RunArgs,
) -> Result<turbid_chat::state::AutoOptions, String> {
    support(&ctx.resolved.config, args)?;
    let place = ctx.worktree.as_ref().ok_or(NEEDS_WORKTREE)?;
    let mut limits = ctx.resolved.config.auto.clone();
    if let Some(h) = args.max_hours {
        limits.max_hours = h;
    }
    Ok(turbid_chat::state::AutoOptions {
        worktree: place.worktree.clone(),
        branch: place.branch.clone(),
        base: place.base.clone(),
        limits,
        reports: ctx.paths.data_dir.join("auto"),
    })
}

/// The plain forms of what the hook denies, which hold even when the hook fails. Plan mode is
/// here because Claude Code enters it without asking and would leave auto mode.
pub fn deny_rules() -> Vec<String> {
    let commands = [
        "git push",
        "gh pr create",
        "gh pr merge",
        "gh pr ready",
        "gh release",
        "gh repo delete",
        "npm publish",
        "pnpm publish",
        "yarn publish",
        "cargo publish",
        "twine upload",
    ];
    let mut out = vec!["EnterPlanMode".to_owned()];
    for tool in ["Bash", "PowerShell"] {
        out.extend(commands.iter().map(|c| format!("{tool}({c}:*)")));
    }
    out
}

/// Runs the hook once on a call it must deny: a hook that cannot start would let everything by.
pub fn self_check(exe: &Path, place: &Place) -> anyhow::Result<()> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    use turbid_core::platform::DetachExt as _;
    let run = || -> anyhow::Result<String> {
        let mut child = Command::new(exe)
            .args(["hook", "auto-pre-tool"])
            .envs(place.vars())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .own_group()
            .spawn()?;
        let call = json!({"tool_name": "Bash", "tool_input": {"command": "git push"}});
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(call.to_string().as_bytes())?;
        }
        Ok(String::from_utf8_lossy(&child.wait_with_output()?.stdout).into_owned())
    };
    let denies = run().ok().is_some_and(|out| {
        serde_json::from_str::<Value>(&out)
            .is_ok_and(|v| v["hookSpecificOutput"]["permissionDecision"] == "deny")
    });
    anyhow::ensure!(
        denies,
        "auto mode was not turned on: its check does not work here ({} hook auto-pre-tool)",
        exe.display()
    );
    Ok(())
}

const BLOCKED: i32 = 2;

/// Reads the call on stdin and prints a denial, or nothing.
pub fn hook() -> ExitCode {
    std::panic::set_hook(Box::new(|_| {
        eprintln!("turbid auto mode: the check failed, so the call is denied");
        std::process::exit(BLOCKED);
    }));
    std::thread::spawn(|| {
        std::thread::sleep(OWN_LIMIT);
        eprintln!("turbid auto mode: the check took too long, so the call is denied");
        std::process::exit(BLOCKED);
    });
    match answer() {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(why)) => {
            println!(
                "{}",
                json!({"hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": format!(
                        "Turbid auto mode: {why}. Nobody is here to allow it. Go on without it, or say in your last message what is left to do."
                    ),
                }})
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("turbid auto mode: {e:#}, so the call is denied");
            ExitCode::from(BLOCKED as u8)
        }
    }
}

fn answer() -> anyhow::Result<Option<&'static str>> {
    let var = |name: &str| std::env::var(name).map_err(|_| anyhow!("{name} is not set"));
    let worktree = PathBuf::from(var(WORKTREE_ENV)?);
    let base = var(BASE_ENV)?;
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("could not read the call")?;
    let input: Value = serde_json::from_str(&input).context("the call is not JSON")?;
    let tool = input
        .get("tool_name")
        .and_then(Value::as_str)
        .context("the call names no tool")?;
    let call = input.get("tool_input").unwrap_or(&Value::Null);
    decide(tool, call, &worktree, &base)
}

fn decide(
    tool: &str,
    call: &Value,
    worktree: &Path,
    base: &str,
) -> anyhow::Result<Option<&'static str>> {
    match judge(tool, call, worktree) {
        Verdict::Deny(why) => return Ok(Some(why)),
        Verdict::IfDeclared => {
            return Ok(adds_packages(worktree, base)?
                .then_some("the project's manifests name a package its base branch does not"));
        }
        Verdict::Pass => {}
    }
    // The rules read paths as text; a link can lead elsewhere.
    for key in ["file_path", "notebook_path"] {
        let Some(path) = call.get(key).and_then(Value::as_str) else {
            continue;
        };
        if !matches!(tool, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
            continue;
        }
        let real = real_path(&worktree.join(path))?;
        let root = plain(&worktree.canonicalize().context("the worktree is gone")?);
        let call = json!({ "file_path": real });
        if let Verdict::Deny(why) = judge("Edit", &call, &root) {
            return Ok(Some(why));
        }
    }
    Ok(None)
}

/// `path` with the links of its existing part followed.
fn real_path(path: &Path) -> anyhow::Result<PathBuf> {
    let mut missing = Vec::new();
    let mut at = path;
    loop {
        // Also true for a link to nowhere, which `canonicalize` then refuses.
        if at.symlink_metadata().is_ok() {
            let mut real = plain(&at.canonicalize().context("a path that leads nowhere")?);
            real.extend(missing.iter().rev());
            return Ok(real);
        }
        missing.push(at.file_name().context("a path it cannot resolve")?);
        at = at.parent().context("a path it cannot resolve")?;
    }
}

/// Without the `\\?\` Windows puts before a canonical path.
fn plain(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => p.to_path_buf(),
    }
}

/// Files that name packages to install. A change to one that is not read by [`packages`]
/// counts as a new package.
const MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    ".npmrc",
    ".yarnrc.yml",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "uv.lock",
    "poetry.lock",
    "pdm.lock",
    "Pipfile",
    "Pipfile.lock",
    "go.mod",
    "go.sum",
    "Gemfile",
    "Gemfile.lock",
    "composer.json",
    "composer.lock",
    "nuget.config",
    "Directory.Packages.props",
];

fn is_manifest(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    MANIFESTS.iter().any(|m| m.eq_ignore_ascii_case(name))
        || name.ends_with(".csproj")
        || (name.contains("requirements") && name.ends_with(".txt"))
        || path.ends_with(".cargo/config.toml")
}

fn adds_packages(worktree: &Path, base: &str) -> anyhow::Result<bool> {
    // `-z`: names as they are, without quotes.
    let mut changed = git(worktree, &["diff", "--name-only", "-z", base, "--"])?;
    changed.push_str(&git(worktree, &["ls-files", "-o", "-z"])?);
    let changed: Vec<&str> = changed
        .split('\0')
        .filter(|p| is_manifest(p) && !vendored(p) && worktree.join(p).exists())
        .collect();
    if changed.is_empty() {
        return Ok(false);
    }
    let tree = git(worktree, &["ls-tree", "-r", "-z", "--name-only", base])?;
    for path in changed {
        let text = std::fs::read_to_string(worktree.join(path)).context("a manifest")?;
        let Some(now) = packages(path, &text) else {
            return Ok(true);
        };
        let name = path.rsplit('/').next().unwrap_or(path);
        let mut before = BTreeSet::new();
        for old in tree
            .split('\0')
            .filter(|p| p.rsplit('/').next() == Some(name) && !vendored(p))
        {
            let text = git(worktree, &["show", &format!("{base}:{old}")])?;
            before.extend(packages(old, &text).unwrap_or_default());
        }
        if !now.is_subset(&before) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Installed code, not the project's own manifests.
fn vendored(path: &str) -> bool {
    path.split('/')
        .any(|d| matches!(d, "node_modules" | "target" | ".venv" | "venv" | "vendor"))
}

/// The packages a manifest names, with where they come from when that is not the usual
/// registry. A new version of a package already named is not a new package. `None` when the
/// file is of a kind not read here, or does not parse.
fn packages(path: &str, text: &str) -> Option<BTreeSet<String>> {
    match path.rsplit('/').next()? {
        "package.json" => {
            let v: Value = serde_json::from_str(text).ok()?;
            let mut out = BTreeSet::new();
            for (key, list) in v.as_object()? {
                if !key.to_ascii_lowercase().ends_with("dependencies") {
                    // These can point a known name at other code.
                    if matches!(key.as_str(), "overrides" | "resolutions" | "pnpm") {
                        out.insert(format!("{key}={list}"));
                    }
                    continue;
                }
                let Some(list) = list.as_object() else {
                    continue;
                };
                for (name, spec) in list {
                    let spec = spec.as_str()?;
                    let elsewhere = spec.contains([':', '/']);
                    out.insert(if elsewhere {
                        format!("{name}={spec}")
                    } else {
                        name.clone()
                    });
                }
            }
            Some(out)
        }
        "Cargo.toml" => {
            let mut out = BTreeSet::new();
            cargo_tables(&text.parse::<toml::Table>().ok()?, &mut out);
            Some(out)
        }
        "Cargo.lock" => {
            let lock = text.parse::<toml::Table>().ok()?;
            let list = lock.get("package")?.as_array()?;
            Some(
                list.iter()
                    // Without a source it is a crate of this workspace.
                    .filter_map(|p| {
                        let source = p.get("source")?.as_str()?;
                        Some(format!("{}={source}", p.get("name")?.as_str()?))
                    })
                    .collect(),
            )
        }
        _ => None,
    }
}

fn cargo_tables(table: &toml::Table, out: &mut BTreeSet<String>) {
    for (key, value) in table {
        let Some(inner) = value.as_table() else {
            continue;
        };
        if matches!(key.as_str(), "patch" | "replace") {
            out.insert(format!("{key}={inner}"));
        } else if key.ends_with("dependencies") {
            for (name, spec) in inner {
                let from = |k: &str| spec.get(k).and_then(toml::Value::as_str);
                // A crate of the project; its path is judged when it is edited.
                if from("path").is_some_and(|p| !Path::new(p).is_absolute()) {
                    continue;
                }
                let name = from("package").unwrap_or(name);
                let source = ["git", "registry", "registry-index", "path"]
                    .iter()
                    .find_map(|k| from(k));
                out.insert(match source {
                    Some(s) => format!("{name}={s}"),
                    None => name.to_owned(),
                });
            }
        } else {
            cargo_tables(inner, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(path: &str, text: &str) -> Vec<String> {
        packages(path, text).unwrap().into_iter().collect()
    }

    #[test]
    fn a_manifest_lists_its_packages_and_odd_sources() {
        let cargo = "[package]\nname = \"a\"\n[dependencies]\nserde = \"1\"\nb = { path = \"../b\" }\nx = { package = \"y\", version = \"1\" }\ng = { git = \"https://h/g\" }\n[target.'cfg(unix)'.dev-dependencies]\nlibc = \"0.2\"\n";
        assert_eq!(
            set("c/Cargo.toml", cargo),
            ["g=https://h/g", "libc", "serde", "y"]
        );
        let npm = r#"{"scripts":{"t":"x"},"dependencies":{"a":"^1"},"devDependencies":{"b":"git+https://h/b"}}"#;
        assert_eq!(set("package.json", npm), ["a", "b=git+https://h/b"]);
        let lock =
            "[[package]]\nname = \"me\"\n[[package]]\nname = \"serde\"\nsource = \"registry+x\"\n";
        assert_eq!(set("Cargo.lock", lock), ["serde=registry+x"]);
        assert!(packages("go.mod", "").is_none());
        assert!(packages("package.json", "{").is_none());
    }
}
