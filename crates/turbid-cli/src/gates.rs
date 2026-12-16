//! `turbid hook pre-tool | post-tool | stop`: the quality gates the Claude Code that
//! `turbid run --gates` launches calls around its writes (docs/gates.md). The decisions live in
//! `turbid_core::gates`; this file reads the hook input, runs the commands and keeps the
//! session's state. Infrastructure errors warn and allow: a Turbid bug never traps a session.

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};
use turbid_core::config::Config;
use turbid_core::gates::lang;
use turbid_core::gates::ratchet::{self, Finding};
use turbid_core::gates::{self, Decision, Message, Task};
use turbid_core::paths::Paths;

#[derive(Debug, Clone, Copy, clap::Subcommand)]
pub enum HookEvent {
    /// Before Edit, Write, MultiEdit and NotebookEdit: scope, tests, rule configs
    PreTool,
    /// After a write: format and lint the file, blocking only new findings
    PostTool,
    /// When Claude Code is about to stop: the whole diff's checks
    Stop,
}

/// Reads the hook input on stdin and prints the answer; always exits 0.
pub fn hook(event: HookEvent) -> ExitCode {
    let mut input = String::new();
    let answer = std::io::stdin()
        .read_to_string(&mut input)
        .context("could not read the hook input")
        .and_then(|_| answer(event, &input));
    match answer {
        Ok(Some(out)) => println!("{out}"),
        Ok(None) => {}
        Err(e) => eprintln!("turbid gates: {e:#} (allowing)"),
    }
    ExitCode::SUCCESS
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct HookInput {
    session_id: String,
    cwd: Option<PathBuf>,
    tool_name: String,
    tool_input: Value,
}

/// What the gates remember about one Claude Code session.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SessionState {
    /// Consecutive Stop blocks.
    pub blocks: u32,
    /// Whether any Stop of this session blocked (a task that never did passed first try).
    pub ever_blocked: bool,
    pub last_green_tree: Option<String>,
    pub reviewed_tree: Option<String>,
    /// The tree hash the findings baseline was taken on.
    pub baseline: Option<String>,
    /// A baseline command could not run: findings warn instead of blocking.
    pub baseline_failed: bool,
    /// Tools already reported missing.
    pub skipped_warned: Vec<String>,
}

/// Everything one hook call works with.
pub(crate) struct Ctx {
    pub paths: Paths,
    pub cfg: Config,
    /// The git top level (or the working directory outside git).
    pub repo: PathBuf,
    pub git: bool,
    pub session: String,
    pub task: Task,
    pub state: SessionState,
}

fn answer(event: HookEvent, input: &str) -> anyhow::Result<Option<Value>> {
    let input: HookInput = serde_json::from_str(input).context("the hook input is not JSON")?;
    let Some(mut ctx) = context(&input)? else {
        return Ok(None);
    };
    let out = match event {
        HookEvent::PreTool => pre_tool(&mut ctx, &input)?,
        HookEvent::PostTool => post_tool(&mut ctx, &input)?,
        HookEvent::Stop => None,
    };
    save_state(&ctx)?;
    Ok(out)
}

/// Whether the gates are on: the feature, or `TURBID_GATES=1` from `turbid run --gates`.
pub(crate) fn gates_on(cfg: &Config) -> bool {
    cfg.features.quality_gates || std::env::var("TURBID_GATES").is_ok_and(|v| v == "1")
}

fn context(input: &HookInput) -> anyhow::Result<Option<Ctx>> {
    let paths = Paths::resolve()?;
    let cwd = match &input.cwd {
        Some(c) => c.clone(),
        None => crate::commands::cwd()?,
    };
    let cfg = crate::commands::load_config(&paths, &cwd)?.config;
    if !gates_on(&cfg) {
        return Ok(None);
    }
    let top = git(&cwd, &["rev-parse", "--show-toplevel"]).ok();
    let (repo, git) = match top {
        Some(t) => (PathBuf::from(t.trim()), true),
        None => (cwd, false),
    };
    let task = load_task(&repo)?;
    let session = safe_name(&input.session_id);
    let state = load_state(&paths, &session);
    Ok(Some(Ctx {
        paths,
        cfg,
        repo,
        git,
        session,
        task,
        state,
    }))
}

/// The task: `TURBID_TASK` (a `.toml` task or a `.md` plan), else `<repo>/.turbid/task.toml`,
/// else none (no scope and no budget).
pub(crate) fn load_task(repo: &Path) -> anyhow::Result<Task> {
    let file = match std::env::var_os("TURBID_TASK") {
        Some(f) => PathBuf::from(f),
        None => repo.join(".turbid/task.toml"),
    };
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Task::default()),
        Err(e) => bail!("could not read {} ({e})", file.display()),
    };
    if file.extension().is_some_and(|e| e == "md") {
        Ok(Task::from_markdown(&text))
    } else {
        Task::parse_toml(&text).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))
    }
}

fn safe_name(s: &str) -> String {
    let name: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(80)
        .collect();
    if name.is_empty() {
        "unknown".into()
    } else {
        name
    }
}

pub(crate) fn gates_dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join("gates")
}

fn state_file(paths: &Paths, session: &str) -> PathBuf {
    gates_dir(paths).join(format!("{session}.json"))
}

/// A missing or unreadable state starts over: the gates fail open.
fn load_state(paths: &Paths, session: &str) -> SessionState {
    std::fs::read_to_string(state_file(paths, session))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_state(ctx: &Ctx) -> anyhow::Result<()> {
    write_atomic(
        &state_file(&ctx.paths, &ctx.session),
        &serde_json::to_vec(&ctx.state)?,
    )
}

fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().context("no parent directory")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Appends one gate event (no prompt or code text) to `<data_dir>/gates/events.jsonl`.
pub(crate) fn event(ctx: &Ctx, hook: &str, gate: &str, result: &str, extra: Value) {
    let mut line = json!({
        "time_ms": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
        "session": ctx.session,
        "repo": ctx.repo.display().to_string(),
        "hook": hook,
        "gate": gate,
        "result": result,
    });
    if let (Some(l), Some(e)) = (line.as_object_mut(), extra.as_object()) {
        l.extend(e.clone());
    }
    let file = gates_dir(&ctx.paths).join("events.jsonl");
    let written = std::fs::create_dir_all(gates_dir(&ctx.paths)).and_then(|()| {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file)?;
        f.write_all(format!("{line}\n").as_bytes())
    });
    if let Err(e) = written {
        eprintln!("turbid gates: could not write {} ({e})", file.display());
    }
}

// ---- pre-tool ----

const WRITE_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// The file a write tool targets.
fn target(input: &HookInput) -> Option<PathBuf> {
    if !WRITE_TOOLS.contains(&input.tool_name.as_str()) {
        return None;
    }
    let t = &input.tool_input;
    let p = t
        .get("file_path")
        .or_else(|| t.get("notebook_path"))?
        .as_str()?;
    Some(PathBuf::from(p))
}

/// What the write puts in the file (tells a `[lints]` change from a dependency bump).
fn edit_text(input: &HookInput) -> String {
    let t = &input.tool_input;
    let mut parts: Vec<&str> = ["content", "new_string", "new_source"]
        .iter()
        .filter_map(|k| t.get(*k).and_then(Value::as_str))
        .collect();
    if let Some(edits) = t.get("edits").and_then(Value::as_array) {
        parts.extend(
            edits
                .iter()
                .filter_map(|e| e.get("new_string").and_then(Value::as_str)),
        );
    }
    parts.join("\n")
}

/// `path` relative to the repo, or `None` outside it (symlinks in either path resolved).
fn relative(repo: &Path, path: &Path) -> Option<String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo.join(path)
    };
    let rel = match abs.strip_prefix(repo) {
        Ok(r) => r.to_path_buf(),
        Err(_) => {
            // The nearest existing ancestor resolves; the rest may not exist yet.
            let mut existing = abs.as_path();
            let mut rest = PathBuf::new();
            while !existing.exists() {
                rest = Path::new(existing.file_name()?).join(&rest);
                existing = existing.parent()?;
            }
            let real = std::fs::canonicalize(existing).ok()?.join(rest);
            let repo = std::fs::canonicalize(repo).ok()?;
            real.strip_prefix(repo).ok()?.to_path_buf()
        }
    };
    let rel = rel.to_string_lossy().trim_end_matches('/').to_string();
    (!rel.is_empty()).then_some(rel)
}

fn pre_tool(ctx: &mut Ctx, input: &HookInput) -> anyhow::Result<Option<Value>> {
    let Some(path) = target(input) else {
        return Ok(None);
    };
    let Some(rel) = relative(&ctx.repo, &path) else {
        return Ok(None);
    };
    let abs = ctx.repo.join(&rel);
    let exists = abs.exists();
    if let Decision::Deny(m) = gates::pre_write(&ctx.task, &rel, exists, &edit_text(input)) {
        event(ctx, "pre-tool", gate_of(&m), "deny", json!({}));
        return Ok(Some(json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": m.to_string(),
        }})));
    }
    let mut notes = Vec::new();
    if ctx.git && ctx.state.baseline.is_none() {
        take_baseline(ctx, &mut notes);
    }
    if !exists && input.tool_name == "Write" {
        notes.extend(neighbors(&ctx.repo, &rel));
    }
    event(ctx, "pre-tool", "pre_write", "allow", json!({}));
    Ok(context_answer("PreToolUse", None, &notes))
}

/// A short gate name for events, from what a pre-write message says.
fn gate_of(m: &Message) -> &'static str {
    if m.what.contains("scope") {
        "scope"
    } else if m.what.contains("existing test") {
        "existing_test"
    } else {
        "rule_config"
    }
}

/// An answer with an optional block reason and the notes as `additionalContext`.
fn context_answer(hook_event: &str, block: Option<&Message>, notes: &[String]) -> Option<Value> {
    let mut out = serde_json::Map::new();
    if let Some(m) = block {
        out.insert("decision".into(), json!("block"));
        out.insert("reason".into(), json!(m.to_string()));
    }
    if !notes.is_empty() {
        out.insert(
            "hookSpecificOutput".into(),
            json!({"hookEventName": hook_event, "additionalContext": notes.join("\n\n")}),
        );
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// One or two files beside a new one (same folder, same suffix), so its style matches.
fn neighbors(repo: &Path, rel: &str) -> Option<String> {
    let path = Path::new(rel);
    let ext = path.extension()?;
    let dir = path.parent().unwrap_or(Path::new(""));
    let mut names: Vec<PathBuf> = std::fs::read_dir(repo.join(dir))
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension() == Some(ext))
        .collect();
    names.sort();
    let shown: Vec<String> = names
        .iter()
        .take(2)
        .filter_map(|p| {
            let text = std::fs::read_to_string(p).ok()?;
            let head: Vec<&str> = text.lines().take(60).collect();
            let name = dir.join(p.file_name()?);
            Some(format!(
                "--- {} ---\n{}",
                name.to_string_lossy(),
                head.join("\n")
            ))
        })
        .collect();
    (!shown.is_empty()).then(|| {
        format!(
            "turbid gates: {rel} is new; match the style of its neighbors:\n{}",
            shown.join("\n")
        )
    })
}

// ---- commands ----

/// A command's result; `code` is `None` when it was killed for taking too long.
pub(crate) struct Ran {
    pub code: Option<i32>,
    pub output: String,
}

impl Ran {
    /// The shell could not find the program.
    pub fn missing(&self) -> bool {
        self.code == Some(127)
    }
    pub fn tail(&self, lines: usize) -> String {
        let all: Vec<&str> = self.output.lines().collect();
        all[all.len().saturating_sub(lines)..].join("\n")
    }
}

const OUTPUT_CAP: usize = 64 * 1024;

/// Runs `cmd` with `sh -c` in `repo`, under `nice -n 19`, killing its process group after
/// `timeout`; stdout then stderr, the last 64 KB of each.
pub(crate) fn run_cmd(repo: &Path, cmd: &str, timeout: Duration) -> anyhow::Result<Ran> {
    use std::os::unix::process::CommandExt as _;
    let mut c = if which::which("nice").is_ok() {
        let mut c = Command::new("nice");
        c.args(["-n", "19", "sh", "-c", cmd]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    let mut child = c
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("could not run `{cmd}`"))?;
    let drain = |r: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            if let Some(mut r) = r {
                let mut buf = [0u8; 8192];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    kept.extend_from_slice(&buf[..n]);
                    if kept.len() > OUTPUT_CAP {
                        kept.drain(..kept.len() - OUTPUT_CAP);
                    }
                }
            }
            String::from_utf8_lossy(&kept).into_owned()
        })
    };
    let out = drain(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
    );
    let err = drain(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let code = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status.code().unwrap_or(-1));
        }
        if Instant::now() >= deadline {
            let _ = Command::new("kill")
                .args(["-KILL", &format!("-{}", child.id())])
                .status();
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut output = out.join().unwrap_or_default();
    output.push_str(&err.join().unwrap_or_default());
    Ok(Ran { code, output })
}

/// `'s'` for `sh`.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `cmd` with `{file}` and `{files}` replaced, shell-quoted.
pub(crate) fn substitute(cmd: &str, file: Option<&str>, files: &[String]) -> String {
    let all: Vec<String> = files.iter().map(|f| quote(f)).collect();
    let mut out = cmd.replace("{files}", &all.join(" "));
    if let Some(f) = file {
        out = out.replace("{file}", &quote(f));
    }
    out
}

/// Whether a program is installed: on `PATH`, or in the repo's `node_modules/.bin`.
pub(crate) fn has_tool(repo: &Path) -> impl Fn(&str) -> bool + '_ {
    move |name: &str| {
        which::which(name).is_ok() || repo.join("node_modules/.bin").join(name).is_file()
    }
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    git_with_index(dir, args, None)
}

fn git_with_index(dir: &Path, args: &[&str], index: Option<&Path>) -> anyhow::Result<String> {
    let mut c = Command::new("git");
    c.args(args).current_dir(dir).stdin(Stdio::null());
    if let Some(i) = index {
        c.env("GIT_INDEX_FILE", i);
    }
    let out = c
        .output()
        .with_context(|| format!("could not run git {args:?}"))?;
    if !out.status.success() {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The hash of the working tree as git would commit it (untracked files included, ignored ones
/// not), through a temporary index so the real one is untouched.
pub(crate) fn tree_hash(ctx: &Ctx) -> anyhow::Result<String> {
    let index = git(&ctx.repo, &["rev-parse", "--git-path", "index"])?;
    let index = ctx.repo.join(index.trim());
    let dir = gates_dir(&ctx.paths);
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!("index-{}", std::process::id()));
    if index.is_file() {
        std::fs::copy(&index, &tmp)?;
    }
    let hash = git_with_index(&ctx.repo, &["add", "-A"], Some(&tmp))
        .and_then(|_| git_with_index(&ctx.repo, &["write-tree"], Some(&tmp)));
    let _ = std::fs::remove_file(&tmp);
    Ok(hash?.trim().to_string())
}

/// The tracked and untracked (not ignored) files of the repo.
pub(crate) fn repo_files(ctx: &Ctx) -> Vec<String> {
    git(
        &ctx.repo,
        &["ls-files", "--cached", "--others", "--exclude-standard"],
    )
    .map(|out| out.lines().map(str::to_string).collect())
    .unwrap_or_default()
}

/// The finding commands of the baseline and the Stop: each language's lint and dead code over
/// its files, and duplication over all of them.
pub(crate) fn finding_commands(ctx: &Ctx) -> (Vec<String>, Vec<String>) {
    let files = repo_files(ctx);
    let has = has_tool(&ctx.repo);
    let mut cmds = Vec::new();
    let mut skipped = Vec::new();
    let mut all_code = Vec::new();
    for l in lang::detect(&ctx.repo) {
        let c = lang::commands(l, &ctx.cfg.gates, &ctx.repo, &has);
        skipped.extend(c.skipped);
        let mine: Vec<String> = files
            .iter()
            .filter(|f| lang::for_path(f) == Some(l))
            .cloned()
            .collect();
        all_code.extend(mine.iter().cloned());
        for cmd in [c.cmds.lint, c.cmds.dead_code].into_iter().flatten() {
            let uses_files = cmd.contains("{file}") || cmd.contains("{files}");
            if uses_files && mine.is_empty() {
                continue;
            }
            // `{file}` over the whole repo means every file of the language.
            cmds.push(substitute(&cmd.replace("{file}", "{files}"), None, &mine));
        }
    }
    match lang::duplication(&ctx.cfg.gates, &has) {
        Some(cmd) if !all_code.is_empty() => cmds.push(substitute(&cmd, None, &all_code)),
        Some(_) => {}
        None if ctx.cfg.gates.duplication => skipped.push("jscpd".into()),
        None => {}
    }
    (cmds, skipped)
}

/// Runs the finding commands; `Err` when one could not run (not when it reported findings).
pub(crate) fn findings(
    ctx: &Ctx,
    cmds: &[String],
    timeout: Duration,
) -> anyhow::Result<Vec<Finding>> {
    let mut all = Vec::new();
    for cmd in cmds {
        let ran = run_cmd(&ctx.repo, cmd, timeout)?;
        if ran.code.is_none() {
            bail!("`{}` took longer than {} s", short(cmd), timeout.as_secs());
        }
        if ran.missing() {
            bail!("`{}` could not find its program", short(cmd));
        }
        all.extend(relative_findings(
            ctx,
            ratchet::parse(&ratchet::tool_of(cmd), &ran.output),
        ));
    }
    Ok(all)
}

/// A command cut to one readable line for messages.
fn short(cmd: &str) -> String {
    let mut s: String = cmd.chars().take(80).collect();
    if s.len() < cmd.len() {
        s.push('…');
    }
    s
}

fn relative_findings(ctx: &Ctx, found: Vec<Finding>) -> Vec<Finding> {
    let prefix = format!("{}/", ctx.repo.display());
    found
        .into_iter()
        .map(|mut f| {
            if let Some(rest) = f.file.strip_prefix(&prefix) {
                f.file = rest.to_string();
            }
            f
        })
        .collect()
}

fn baseline_file(ctx: &Ctx, tree: &str) -> PathBuf {
    gates_dir(&ctx.paths)
        .join("baselines")
        .join(gates::repo_key(&ctx.repo.display().to_string()))
        .join(format!("{tree}.json"))
}

/// Takes the findings baseline on the tree before the session's first edit (reused when a
/// baseline of that tree exists). A command that cannot run makes findings warn, not block.
fn take_baseline(ctx: &mut Ctx, notes: &mut Vec<String>) {
    let tree = match tree_hash(ctx) {
        Ok(t) => t,
        Err(e) => {
            notes.push(format!("turbid gates: no findings baseline ({e:#})"));
            ctx.state.baseline_failed = true;
            ctx.state.baseline = Some(String::new());
            return;
        }
    };
    ctx.state.baseline = Some(tree.clone());
    let file = baseline_file(ctx, &tree);
    if file.is_file() {
        return;
    }
    let (cmds, _) = finding_commands(ctx);
    let timeout = Duration::from_secs(ctx.cfg.gates.stop_timeout_s);
    match findings(ctx, &cmds, timeout) {
        Ok(found) => {
            let written = serde_json::to_vec(&ratchet::counts(&found))
                .map_err(anyhow::Error::from)
                .and_then(|b| write_atomic(&file, &b));
            if let Err(e) = written {
                notes.push(format!("turbid gates: could not save the baseline ({e:#})"));
            }
        }
        Err(e) => {
            ctx.state.baseline_failed = true;
            notes.push(format!(
                "turbid gates: no findings baseline ({e:#}); new findings will only warn"
            ));
        }
    }
}

/// The session's baseline counts, or `None` when there is none to compare with.
pub(crate) fn baseline(ctx: &Ctx) -> Option<BTreeMap<String, u32>> {
    if ctx.state.baseline_failed {
        return None;
    }
    let tree = ctx.state.baseline.as_deref()?;
    let text = std::fs::read_to_string(baseline_file(ctx, tree)).ok()?;
    serde_json::from_str(&text).ok()
}

/// The tools newly found missing, as a note once per session.
pub(crate) fn skipped_note(ctx: &mut Ctx, skipped: Vec<String>) -> Option<String> {
    let mut new: Vec<String> = Vec::new();
    for s in skipped {
        if !ctx.state.skipped_warned.contains(&s) && !new.contains(&s) {
            new.push(s);
        }
    }
    if new.is_empty() {
        return None;
    }
    ctx.state.skipped_warned.extend(new.iter().cloned());
    Some(format!(
        "turbid gates: not installed, so skipped: {} (install them, or set their commands \
         under [gates.<language>] in the config)",
        new.join(", ")
    ))
}

/// The block message for findings above the baseline, with the tool's lines about them.
pub(crate) fn findings_message(new: &[Finding], output_lines: &[String]) -> Message {
    let counts = ratchet::counts(new);
    let listed: Vec<String> = counts
        .keys()
        .filter_map(|k| {
            let mut parts = k.split('\t');
            let (tool, rule, file) = (parts.next()?, parts.next()?, parts.next()?);
            Some(format!("{tool} {rule} in {file}"))
        })
        .collect();
    // Lines naming a new finding's rule and file; multi-line formats (clippy) put the rule
    // elsewhere, so then the lines naming its file.
    let pick = |both: bool| -> Vec<&str> {
        output_lines
            .iter()
            .map(String::as_str)
            .filter(|l| {
                new.iter()
                    .any(|f| l.contains(&f.file) && (!both || l.contains(&f.rule)))
            })
            .take(40)
            .collect()
    };
    let mut see = pick(true);
    if see.is_empty() {
        see = pick(false);
    }
    Message::new(
        format!("new findings since your first edit: {}", listed.join("; ")),
        "fix them, or add a suppression that states its reason; findings the repo already had \
         do not block",
        if see.is_empty() {
            "the tool's output".to_string()
        } else {
            see.join("\n")
        },
    )
}

// ---- post-tool ----

fn post_tool(ctx: &mut Ctx, input: &HookInput) -> anyhow::Result<Option<Value>> {
    let Some(path) = target(input) else {
        return Ok(None);
    };
    let Some(rel) = relative(&ctx.repo, &path) else {
        return Ok(None);
    };
    let Some(l) = lang::for_path(&rel) else {
        return Ok(None);
    };
    let cmds = lang::commands(l, &ctx.cfg.gates, &ctx.repo, &has_tool(&ctx.repo));
    let mut notes: Vec<String> = skipped_note(ctx, cmds.skipped).into_iter().collect();
    let timeout = Duration::from_secs(ctx.cfg.gates.post_timeout_s);
    let mut block = None;
    if let Some(fmt) = &cmds.cmds.fmt {
        let cmd = substitute(fmt, Some(&rel), &[]);
        let ran = run_cmd(&ctx.repo, &cmd, timeout)?;
        match ran.code {
            None => notes.push(format!(
                "turbid gates: `{}` took longer than {} s; not checked",
                short(&cmd),
                timeout.as_secs()
            )),
            Some(_) if ran.missing() => {
                notes.push(format!("turbid gates: `{}` could not run", short(&cmd)));
            }
            Some(0) => {}
            Some(_) => {
                block = Some(Message::new(
                    format!("`{}` failed on {rel}", short(&cmd)),
                    "fix what it reports (usually a syntax error) in this file",
                    ran.tail(40),
                ));
            }
        }
    }
    if block.is_none()
        && let Some(lint) = &cmds.cmds.lint
    {
        block = lint_file(ctx, lint, &rel, timeout, &mut notes)?;
    }
    let result = if block.is_some() { "block" } else { "pass" };
    let gate = match &block {
        Some(m) if m.what.contains("failed on") => "fmt",
        _ => "lint",
    };
    event(
        ctx,
        "post-tool",
        gate,
        result,
        json!({"file_lang": format!("{l:?}")}),
    );
    Ok(context_answer("PostToolUse", block.as_ref(), &notes))
}

/// Lints one file and compares with the baseline: new findings block, or warn without one.
fn lint_file(
    ctx: &Ctx,
    lint: &str,
    rel: &str,
    timeout: Duration,
    notes: &mut Vec<String>,
) -> anyhow::Result<Option<Message>> {
    let cmd = substitute(lint, Some(rel), &[rel.to_string()]);
    let ran = run_cmd(&ctx.repo, &cmd, timeout)?;
    if ran.code.is_none() {
        notes.push(format!(
            "turbid gates: `{}` took longer than {} s; not checked",
            short(&cmd),
            timeout.as_secs()
        ));
        return Ok(None);
    }
    if ran.missing() {
        notes.push(format!("turbid gates: `{}` could not run", short(&cmd)));
        return Ok(None);
    }
    let found = relative_findings(ctx, ratchet::parse(&ratchet::tool_of(&cmd), &ran.output));
    let Some(base) = baseline(ctx) else {
        if !found.is_empty() {
            notes.push(format!(
                "turbid gates: {} lint findings (no baseline to compare with, so not blocking)",
                found.len()
            ));
        }
        return Ok(None);
    };
    let new = ratchet::new_findings(&base, &found);
    if new.is_empty() {
        return Ok(None);
    }
    let lines: Vec<String> = ran.output.lines().map(str::to_string).collect();
    Ok(Some(findings_message(&new, &lines)))
}
