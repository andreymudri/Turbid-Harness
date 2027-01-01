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
use turbid_core::gates::failures;
use turbid_core::gates::lang;
use turbid_core::gates::ratchet::{self, Finding};
use turbid_core::gates::{self, Decision, Message, Task};
use turbid_core::paths::Paths;
use turbid_core::platform::{self, DetachExt as _};

#[derive(Debug, Clone, Copy, clap::Subcommand)]
pub enum HookEvent {
    /// When a session starts: remember the tree, so files already there are not its changes
    SessionStart,
    /// Before Edit, Write, MultiEdit and NotebookEdit: scope, tests, rule configs
    PreTool,
    /// After a write: format and lint the file, blocking only new findings
    PostTool,
    /// When Claude Code is about to stop: the whole diff's checks
    Stop,
    /// Auto mode, before every tool call: deny what nobody is there to allow
    AutoPreTool,
}

/// Reads the hook input on stdin and prints the answer; always exits 0, but for auto mode's.
pub fn hook(event: HookEvent) -> ExitCode {
    if matches!(event, HookEvent::AutoPreTool) {
        return crate::auto::hook();
    }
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
    /// The working tree when the session started: the Stop's diff base.
    pub start_tree: Option<String>,
    pub last_green_tree: Option<String>,
    /// The current task (until a Stop releases) had its simplification review.
    pub reviewed: bool,
    /// The files as the last Stop that went through left them.
    pub released: Option<Released>,
    /// The tree hash the findings baseline was taken on.
    pub baseline: Option<String>,
    /// A baseline command could not run: findings warn instead of blocking.
    pub baseline_failed: bool,
    /// Tools already reported missing.
    pub skipped_warned: Vec<String>,
    /// Suite commands already noted as failing before the session.
    pub old_noted: Vec<String>,
}

/// What a Stop let through: on the same files the next one has nothing new to say.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Released {
    pub tree: String,
    /// What still failed, when the Stop gave up after `gates.max_blocks`.
    pub failed: Option<String>,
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
    /// When this hook's time is up: its commands share it, so the hook ends before Claude Code
    /// kills it (and leaves its lock and its commands behind). `None` outside a hook.
    pub until: Option<Instant>,
}

impl Ctx {
    /// `timeout`, cut to what is left of the hook's time.
    pub fn left(&self, timeout: Duration) -> Duration {
        match self.until {
            Some(u) => timeout.min(u.saturating_duration_since(Instant::now())),
            None => timeout,
        }
    }
}

fn answer(event: HookEvent, input: &str) -> anyhow::Result<Option<Value>> {
    let input: HookInput = serde_json::from_str(input).context("the hook input is not JSON")?;
    let Some(mut ctx) = context(&input)? else {
        return Ok(None);
    };
    // The share of the hook's timeout (set in `run.rs`) its commands may use.
    let g = &ctx.cfg.gates;
    let budget = match event {
        HookEvent::PostTool => Some(2 * g.post_timeout_s),
        HookEvent::PreTool | HookEvent::Stop => Some(g.stop_timeout_s),
        HookEvent::SessionStart | HookEvent::AutoPreTool => None,
    };
    ctx.until = budget.map(|s| Instant::now() + Duration::from_secs(s));
    let loaded = serde_json::to_vec(&ctx.state)?;
    let out = match event {
        HookEvent::PreTool => pre_tool(&mut ctx, &input)?,
        HookEvent::PostTool => post_tool(&mut ctx, &input)?,
        HookEvent::Stop => stop(&mut ctx)?,
        HookEvent::AutoPreTool => None,
        HookEvent::SessionStart => {
            if ctx.git && ctx.state.start_tree.is_none() {
                ctx.state.start_tree = Some(tree_hash(&ctx)?);
            }
            None
        }
    };
    // A hook that changed nothing does not write: a parallel hook (a Stop counting its blocks)
    // may have saved since this one loaded the state.
    if serde_json::to_vec(&ctx.state)? != loaded {
        save_state(&ctx)?;
    }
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
        Some(t) => (platform::native(t.trim()), true),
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
        until: None,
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
    turbid_core::fsutil::rename(&tmp, path)?;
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

/// What the write puts in the file.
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

/// What an edit changes in the rules: for a file whose rules sit in tables beside other
/// settings (`Cargo.toml`, `pyproject.toml`), its rule tables before and after the edit, or
/// nothing when the edit leaves them alone; for any other file, what the edit writes.
fn rule_text(input: &HookInput, rel: &str, abs: &Path) -> String {
    let text = edit_text(input);
    if !gates::paths::has_rule_tables(rel) {
        return text;
    }
    let before = match std::fs::read_to_string(abs) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return text,
    };
    let Some(after) = applied(input, &before) else {
        return text;
    };
    let (b, a) = (
        gates::paths::rule_tables(&before),
        gates::paths::rule_tables(&after),
    );
    if a == b {
        String::new()
    } else {
        format!("{b}{a}")
    }
}

/// The file after the write, or `None` when that cannot be worked out (an `old_string` that is
/// not there: Claude Code refuses that edit anyway).
fn applied(input: &HookInput, before: &str) -> Option<String> {
    let t = &input.tool_input;
    match input.tool_name.as_str() {
        "Write" => t.get("content")?.as_str().map(str::to_string),
        "Edit" => replaced(before, t),
        "MultiEdit" => t
            .get("edits")?
            .as_array()?
            .iter()
            .try_fold(before.to_string(), |text, e| replaced(&text, e)),
        _ => None,
    }
}

/// `text` with one `old_string` → `new_string` edit made, as the Edit tool makes it.
fn replaced(text: &str, edit: &Value) -> Option<String> {
    let old = edit.get("old_string")?.as_str()?;
    let new = edit.get("new_string")?.as_str()?;
    if old.is_empty() || !text.contains(old) {
        return None;
    }
    let all = edit
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(if all {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    })
}

/// `p` with `.` and `..` worked out on the text alone, so `src/../Cargo.toml` is `Cargo.toml`.
fn normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `path` relative to the repo, or `None` outside it (symlinks in either path resolved).
fn relative(repo: &Path, path: &Path) -> Option<String> {
    let abs = normalize(&if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo.join(path)
    });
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
            let real = turbid_core::fsutil::canonicalize(existing).ok()?.join(rest);
            let repo = turbid_core::fsutil::canonicalize(repo).ok()?;
            real.strip_prefix(repo).ok()?.to_path_buf()
        }
    };
    let rel = platform::slashed(&rel).trim_end_matches('/').to_string();
    (!rel.is_empty()).then_some(rel)
}

fn pre_tool(ctx: &mut Ctx, input: &HookInput) -> anyhow::Result<Option<Value>> {
    // A Bash call can edit too, so the session's first one takes the baselines before it runs;
    // after that, Bash passes without checks.
    if matches!(input.tool_name.as_str(), "Bash" | "PowerShell") {
        let mut notes = Vec::new();
        if ctx.git && ctx.state.baseline.is_none() {
            take_baseline(ctx, &mut notes);
        }
        return Ok(context_answer("PreToolUse", None, &notes));
    }
    let Some(path) = target(input) else {
        return Ok(None);
    };
    let Some(rel) = relative(&ctx.repo, &path) else {
        return Ok(None);
    };
    let abs = ctx.repo.join(&rel);
    let exists = abs.exists();
    if let Decision::Deny(m) =
        gates::pre_write(&ctx.task, &rel, exists, &rule_text(input, &rel, &abs))
    {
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
                platform::slashed(&name),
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

/// What a command's stdout or stderr keeps (its tail). Findings and failure lines are parsed
/// from the whole output: a lint run over a large repo prints megabytes, and a 64 KiB cap lost
/// the baseline's findings for most files, so old findings looked new at the Stop.
const OUTPUT_CAP: usize = 32 * 1024 * 1024;

/// `cmd` for the shell, at the lowest priority.
fn quiet_job(cmd: &str) -> Command {
    let shell = platform::shell();
    if cfg!(unix) && which::which("nice").is_ok() {
        let mut c = Command::new("nice");
        c.args(["-n", "19", "sh", "-c", cmd]);
        c
    } else {
        shell.command(cmd)
    }
}

/// The programs of the repo's Python virtual environment (`.venv`, else `venv`), if it has one.
fn venv_bin(repo: &Path) -> Option<PathBuf> {
    [".venv", "venv"]
        .iter()
        .map(|d| repo.join(d))
        .find(|d| d.join("pyvenv.cfg").is_file())
        .map(|d| d.join(if cfg!(windows) { "Scripts" } else { "bin" }))
}

/// Puts the repo's virtual environment first on the `PATH` of `c`, as activating it does.
fn in_venv(c: &mut Command, repo: &Path) {
    let Some(bin) = venv_bin(repo) else {
        return;
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin.clone()).chain(std::env::split_paths(&path));
    // A folder whose name has the separator cannot be on a `PATH`.
    if let Ok(path) = std::env::join_paths(dirs) {
        c.env("PATH", path);
        if let Some(venv) = bin.parent() {
            c.env("VIRTUAL_ENV", venv);
        }
    }
}

/// Runs `cmd` with [`platform::shell`] in `repo`, under `nice -n 19` where there is one,
/// killing its process group after `timeout`; stdout then stderr, the last 64 KB of each.
pub(crate) fn run_cmd(repo: &Path, cmd: &str, timeout: Duration) -> anyhow::Result<Ran> {
    let mut job = quiet_job(cmd);
    in_venv(&mut job, repo);
    let mut child = job
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .own_group()
        .spawn()
        .with_context(|| format!("could not run `{cmd}`"))?;
    let mut group = platform::Group::of(&child);
    // Each reader sends its text; a background process the command left holding the pipes
    // keeps a reader open, so the readers get a grace period, then the group is killed.
    let (tx, rx) = std::sync::mpsc::channel::<(usize, String)>();
    let drain = |at: usize, r: Option<Box<dyn std::io::Read + Send>>| {
        let tx = tx.clone();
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
            let _ = tx.send((at, String::from_utf8_lossy(&kept).into_owned()));
        });
    };
    drain(
        0,
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
    );
    drain(
        1,
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
    );
    drop(tx);
    let deadline = Instant::now() + timeout;
    let code = loop {
        if let Some(status) = child.try_wait()? {
            break Some(platform::exit_code(status.code()).unwrap_or(-1));
        }
        if Instant::now() >= deadline {
            group.kill();
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut parts = [String::new(), String::new()];
    let (mut got, mut group_killed) = (0, false);
    while got < 2 {
        let grace = Duration::from_secs(if group_killed { 1 } else { 2 });
        match rx.recv_timeout(grace) {
            Ok((at, text)) => {
                parts[at] = text;
                got += 1;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !group_killed => {
                group.kill();
                group_killed = true;
            }
            Err(_) => break,
        }
    }
    let [mut output, err] = parts;
    output.push_str(&err);
    Ok(Ran { code, output })
}

/// `'s'` for `sh`.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Bytes of quoted file names one command may carry: Linux refuses a single argument (the
/// `sh -c` string) over 128 KiB, and Windows a whole command line over 32 KiB.
const ARG_BUDGET: usize = if cfg!(windows) { 24 } else { 96 } * 1024;

/// `files` cut into runs whose quoted names fit in `budget` bytes, in order.
fn batches(files: &[String], budget: usize) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut size = 0;
    for f in files {
        let len = quote(f).len() + 1;
        match out.last_mut() {
            Some(last) if size + len <= budget => last.push(f.clone()),
            _ => {
                out.push(vec![f.clone()]);
                size = 0;
            }
        }
        size += len;
    }
    out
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

/// Whether a program is installed: on `PATH`, in the repo's `node_modules/.bin`, or in its
/// virtual environment.
pub(crate) fn has_tool(repo: &Path) -> impl Fn(&str) -> bool + '_ {
    let venv = venv_bin(repo);
    move |name: &str| {
        which::which(name).is_ok()
            || repo.join("node_modules/.bin").join(name).is_file()
            || venv
                .as_ref()
                .is_some_and(|bin| which::which_in(name, Some(bin), repo).is_ok())
    }
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    git_with_index(dir, args, None)
}

fn git_with_index(dir: &Path, args: &[&str], index: Option<&Path>) -> anyhow::Result<String> {
    let mut c = Command::new("git");
    // Paths come back as they are, not quoted and octal-escaped when not ASCII.
    c.args(["-c", "core.quotePath=false"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null());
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
        // git trusts an entry whose size and mtime match the file unless the entry is as new as
        // the index file itself ("racily clean"). A copy with a fresh mtime hides that, so a
        // same-size edit in the same timestamp tick as the index write would be missed.
        let mtime = std::fs::metadata(&index)?.modified()?;
        std::fs::File::options()
            .write(true)
            .open(&tmp)?
            .set_modified(mtime)?;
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
/// its files (only those in `only` when given), and duplication over all code files.
pub(crate) fn finding_commands(ctx: &Ctx, only: Option<&[String]>) -> (Vec<String>, Vec<String>) {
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
        let touched: Vec<String> = match only {
            Some(only) => mine.iter().filter(|f| only.contains(f)).cloned().collect(),
            None => mine.clone(),
        };
        let lint = c.cmds.lint.map(|cmd| (cmd, &touched));
        // Dead code is whole-program: whether a name is used depends on the other files, so it
        // runs over the same files as the baseline (the Stop keeps the touched files' findings).
        let dead = c.cmds.dead_code.map(|cmd| (cmd, &mine));
        for (cmd, files) in [lint, dead].into_iter().flatten() {
            let uses_files = cmd.contains("{file}") || cmd.contains("{files}");
            if uses_files && touched.is_empty() {
                continue;
            }
            // `{file}` over the whole repo means every file of the language, in runs that
            // fit one command line.
            let cmd = cmd.replace("{file}", "{files}");
            if uses_files {
                for part in batches(files, ARG_BUDGET) {
                    cmds.push(substitute(&cmd, None, &part));
                }
            } else {
                cmds.push(cmd);
            }
        }
    }
    match lang::duplication(&ctx.cfg.gates, &has) {
        Some(cmd) if !all_code.is_empty() => {
            // Clones across two runs go unseen; the baseline and the Stop cut the same way.
            for part in batches(&all_code, ARG_BUDGET) {
                cmds.push(substitute(&cmd, None, &part));
            }
        }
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
) -> anyhow::Result<(Vec<Finding>, Vec<String>)> {
    let mut all = Vec::new();
    let mut lines = Vec::new();
    for cmd in cmds {
        let ran = run_cmd(&ctx.repo, cmd, ctx.left(timeout))?;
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
        lines.extend(ran.output.lines().map(str::to_string));
    }
    Ok((all, lines))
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

/// Takes the findings and suite baselines on the tree before the session's first edit or Bash
/// call (reused when a baseline of that tree exists). A findings command that cannot run makes
/// findings warn, not block.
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
    let timeout = Duration::from_secs(ctx.cfg.gates.stop_timeout_s);
    // Claude Code runs a turn's read-only Bash calls in parallel, and each first call gets here:
    // one runs the suite while the others wait, then find its files. The lock is the tree's
    // baseline lock, not the Stop's, so a Stop or `gates check` elsewhere does not hold it up.
    let held = lock_at(ctx, &format!("{tree}.baseline"), ctx.left(timeout));
    if held.is_none() {
        notes.push(
            "turbid gates: another hook was still taking this tree's baseline; the Stop uses \
             what it saved"
                .into(),
        );
        return;
    }
    if !baseline_file(ctx, &tree).is_file() {
        findings_baseline(ctx, &tree, timeout, notes);
    }
    let suite = read_suite(ctx, &tree);
    if suite.as_ref().is_none_or(|s| !s.incomplete.is_empty()) {
        take_suite_baseline(ctx, &tree, suite, timeout, notes);
    }
}

fn findings_baseline(ctx: &mut Ctx, tree: &str, timeout: Duration, notes: &mut Vec<String>) {
    let file = baseline_file(ctx, tree);
    let (cmds, _) = finding_commands(ctx, None);
    match findings(ctx, &cmds, timeout) {
        Ok((found, _)) => {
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

/// The suite baseline file. `v2`: lines are taken after colour codes are stripped, so 0.4.1's
/// files (without the suffix) are not read.
fn suite_file(ctx: &Ctx, tree: &str) -> PathBuf {
    baseline_file(ctx, tree).with_extension("suite.v2.json")
}

/// The suite baseline of one tree.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct SuiteBaseline {
    /// What each command (its template) did on the tree.
    commands: BTreeMap<String, failures::Baseline>,
    /// Commands that timed out or could not run: the next session on this tree tries again.
    incomplete: Vec<String>,
}

/// Each detected language's check then test command, before `{file}`/`{files}` substitution:
/// the suite's commands, and the keys of its baseline.
fn suite_templates(ctx: &Ctx) -> Vec<(lang::Lang, String)> {
    let has = has_tool(&ctx.repo);
    lang::detect(&ctx.repo)
        .into_iter()
        .flat_map(|l| {
            let c = lang::commands(l, &ctx.cfg.gates, &ctx.repo, &has);
            [c.cmds.check, c.cmds.test]
                .into_iter()
                .flatten()
                .map(move |cmd| (l, cmd))
        })
        .collect()
}

/// Runs the suite on the untouched tree and records each command's exit code and failure lines.
/// With an earlier, incomplete baseline of the tree, only its incomplete commands run again. A
/// command that takes too long or cannot run gets no entry, so its failures block as before, and
/// is marked incomplete for the next session.
fn take_suite_baseline(
    ctx: &Ctx,
    tree: &str,
    earlier: Option<SuiteBaseline>,
    timeout: Duration,
    notes: &mut Vec<String>,
) {
    let retry = earlier.as_ref().map(|e| e.incomplete.clone());
    let mut out = earlier.unwrap_or_default();
    out.incomplete.clear();
    for (_, template) in suite_templates(ctx) {
        if retry.as_ref().is_some_and(|r| !r.contains(&template)) {
            continue;
        }
        let cmd = substitute(&template, None, &[]);
        let ran = match run_cmd(&ctx.repo, &cmd, ctx.left(timeout)) {
            Ok(r) => r,
            Err(e) => {
                notes.push(format!(
                    "turbid gates: `{}` not run for the baseline ({e:#})",
                    short(&cmd)
                ));
                out.incomplete.push(template);
                continue;
            }
        };
        if ran.missing() {
            continue;
        }
        let Some(code) = ran.code else {
            notes.push(format!(
                "turbid gates: `{}` timed out on the untouched tree, so its failures will block",
                short(&cmd)
            ));
            out.incomplete.push(template);
            continue;
        };
        // Its errors would pass for old ones.
        if code != 0
            && let Some(why) = failures::machine(&ran.output)
        {
            notes.push(format!(
                "turbid gates: {why}, so `{}` has no baseline and its failures will block",
                short(&cmd)
            ));
            out.incomplete.push(template);
            continue;
        }
        out.commands
            .insert(template, failures::Baseline::of(code, &ran.output));
    }
    let written = serde_json::to_vec(&out)
        .map_err(anyhow::Error::from)
        .and_then(|b| write_atomic(&suite_file(ctx, tree), &b));
    if let Err(e) = written {
        notes.push(format!(
            "turbid gates: could not save the suite baseline ({e:#})"
        ));
    }
}

fn read_suite(ctx: &Ctx, tree: &str) -> Option<SuiteBaseline> {
    let text = std::fs::read_to_string(suite_file(ctx, tree)).ok()?;
    serde_json::from_str(&text).ok()
}

/// The suite baseline of `tree`; empty when there is none.
fn suite_baseline(ctx: &Ctx, tree: &str) -> BTreeMap<String, failures::Baseline> {
    read_suite(ctx, tree)
        .map(|s| s.commands)
        .unwrap_or_default()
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
        let ran = run_cmd(&ctx.repo, &cmd, ctx.left(timeout))?;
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
    let ran = run_cmd(&ctx.repo, &cmd, ctx.left(timeout))?;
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

// ---- Stop and `turbid gates check` ----

/// How the Stop checks ended: the first failing gate, or none.
pub(crate) struct Outcome {
    pub failed: Option<(&'static str, Message)>,
    pub notes: Vec<String>,
    pub diff_lines: u32,
    pub skipped: Vec<String>,
    /// Failure lines the suite printed that were there before the session.
    pub old_failures: u32,
    /// Checks and tests that say nothing, because they did not run.
    pub unrun: Vec<String>,
    /// The files that were checked.
    pub tree: String,
    /// Every check had its turn.
    pub complete: bool,
    /// It failed for want of disk or memory, which says nothing about the code.
    pub machine: bool,
}

/// The tree the diff is taken against: `rev` as a tree, the empty tree for a repo with no
/// commits yet.
fn base_tree(ctx: &Ctx, rev: &str) -> anyhow::Result<String> {
    if let Ok(t) = git(
        &ctx.repo,
        &["rev-parse", "--verify", "-q", &format!("{rev}^{{tree}}")],
    ) {
        return Ok(t.trim().to_string());
    }
    if rev != "HEAD" {
        bail!("{rev} is not a commit or tree in this repo");
    }
    Ok(git(&ctx.repo, &["hash-object", "-t", "tree", "--stdin"])?
        .trim()
        .to_string())
}

/// Whether a path belongs to Turbid itself (the task file), not to the change.
fn own_file(path: &str) -> bool {
    path.starts_with(".turbid/")
}

/// Every missing default tool of the detected languages, and jscpd.
fn all_skipped(ctx: &Ctx) -> Vec<String> {
    let has = has_tool(&ctx.repo);
    let mut skipped: Vec<String> = lang::detect(&ctx.repo)
        .into_iter()
        .flat_map(|l| lang::commands(l, &ctx.cfg.gates, &ctx.repo, &has).skipped)
        .collect();
    if ctx.cfg.gates.duplication && lang::duplication(&ctx.cfg.gates, &has).is_none() {
        skipped.push("jscpd".into());
    }
    skipped
}

/// What [`stop_checks`] is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Checks {
    /// The Stop of a session.
    Session,
    /// The same, with no session: no review.
    All,
    /// Only what the diff itself says: patterns, scope and budget.
    Diff,
}

/// The Stop's checks in order, stopping at the first failure: forbidden patterns, the budget,
/// check and tests (in a session, only when it changed something and the tree changed since
/// the last green run), new findings in touched files, then (in a session) the reviewer once
/// per task.
pub(crate) fn stop_checks(ctx: &mut Ctx, base: &str, what: Checks) -> anyhow::Result<Outcome> {
    let session = what == Checks::Session;
    let tree = tree_hash(ctx)?;
    let mut out = Outcome {
        failed: None,
        notes: Vec::new(),
        diff_lines: 0,
        skipped: if what == Checks::Diff {
            Vec::new()
        } else {
            all_skipped(ctx)
        },
        old_failures: 0,
        unrun: Vec::new(),
        tree: tree.clone(),
        complete: false,
        machine: false,
    };
    let numstat: String = git(
        &ctx.repo,
        &["diff", "--no-renames", "--numstat", base, &tree],
    )?
    .lines()
    .filter(|l| !l.splitn(3, '\t').nth(2).is_some_and(own_file))
    .map(|l| format!("{l}\n"))
    .collect();
    let unified = git(
        &ctx.repo,
        &[
            "diff",
            "--no-renames",
            "--no-color",
            "--no-ext-diff",
            // `diff.noprefix` and `diff.mnemonicPrefix` would hide the paths.
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "-U0",
            base,
            &tree,
        ],
    )?;
    let added: Vec<_> = gates::diff::added_lines(&unified)
        .into_iter()
        .filter(|a| !own_file(&a.path))
        .collect();
    let touched = gates::diff::touched_paths(&numstat);
    out.diff_lines = gates::diff::changed_lines(&numstat);

    let found = gates::patterns::scan_all(&added, &ctx.task);
    if let Some(first) = found.first() {
        let mut m = first.clone();
        if found.len() > 1 {
            m.what = format!("{} (and {} more like it)", m.what, found.len() - 1);
        }
        out.failed = Some(("patterns", m));
        return Ok(out);
    }
    if let Decision::Deny(m) = gates::budget(
        &ctx.task,
        out.diff_lines,
        ctx.cfg.gates.budget_factor,
        &touched,
    ) {
        out.failed = Some(("budget", m));
        return Ok(out);
    }
    if what == Checks::Diff {
        if touched.is_empty() {
            out.unrun.push("the diff is empty".into());
        }
        return Ok(out);
    }

    let timeout = Duration::from_secs(ctx.cfg.gates.stop_timeout_s);
    let code: Vec<String> = touched
        .iter()
        .filter(|p| lang::for_path(p).is_some())
        .cloned()
        .collect();
    // A session that changed nothing (a question answered) is not held to the suite.
    let run_suite = !session
        || (!touched.is_empty() && ctx.state.last_green_tree.as_deref() != Some(tree.as_str()));
    if run_suite || !code.is_empty() {
        let Some(_lock) = lock(ctx, ctx.left(timeout)) else {
            out.notes.push(format!(
                "turbid gates: another gates run in this repo held its lock for {} s, so this \
                 Stop was not checked",
                timeout.as_secs()
            ));
            out.unrun.push("another gates run held the lock".into());
            return Ok(out);
        };
        if run_suite {
            let baseline_tree = if session {
                ctx.state.baseline.clone().filter(|t| !t.is_empty())
            } else {
                Some(base.to_string())
            };
            let run = suite(
                ctx,
                &touched,
                baseline_tree.as_deref(),
                timeout,
                &mut out.notes,
            )?;
            out.old_failures = run.old;
            out.unrun = run.unrun;
            out.machine = run.machine;
            if let Some(m) = run.failed {
                out.failed = Some(("check", m));
                return Ok(out);
            }
            // A suite that passed only on old or unknown failures is not green: the next Stop runs
            // it again.
            if session && run.old == 0 && run.unknown == 0 {
                ctx.state.last_green_tree = Some(tree.clone());
            }
        }
        if !code.is_empty()
            && let Some(m) = new_touched_findings(ctx, &code, base, session, &mut out.notes)?
        {
            out.failed = Some(("findings", m));
            return Ok(out);
        }
    }

    if session
        && !touched.is_empty()
        && !ctx.state.reviewed
        && ctx.state.released.as_ref().is_none_or(|r| r.tree != tree)
        && let Some(m) = review(ctx, &unified, &mut out.notes)
    {
        ctx.state.reviewed = true;
        out.failed = Some(("reviewer", m));
    }
    out.complete = true;
    Ok(out)
}

/// What the suite did at a Stop.
struct SuiteRun {
    failed: Option<Message>,
    /// `failed` is for want of disk or memory.
    machine: bool,
    /// Failure lines that were already there on the baseline tree.
    old: u32,
    /// Failed tests that could not run on the baseline tree (it stopped at collection).
    unknown: u32,
    /// Commands that are not installed, and touched languages without one.
    unrun: Vec<String>,
}

/// Each detected language's check and test commands; the first failure that is new against
/// the suite baseline of `baseline_tree`. A command failing only with old lines does not block.
fn suite(
    ctx: &mut Ctx,
    touched: &[String],
    baseline_tree: Option<&str>,
    timeout: Duration,
    notes: &mut Vec<String>,
) -> anyhow::Result<SuiteRun> {
    let baseline = baseline_tree
        .map(|t| suite_baseline(ctx, t))
        .unwrap_or_default();
    let mut run = SuiteRun {
        failed: None,
        machine: false,
        old: 0,
        unknown: 0,
        unrun: Vec::new(),
    };
    let templates = suite_templates(ctx);
    for l in lang::detect(&ctx.repo) {
        if touched.iter().any(|f| lang::for_path(f) == Some(l))
            && !templates.iter().any(|(t, _)| *t == l)
        {
            let hint = if l == lang::Lang::Python {
                " (install pytest, pyright or mypy in the project's .venv)"
            } else {
                ""
            };
            run.unrun
                .push(format!("no check or test command for {l:?}{hint}"));
        }
    }
    for (l, template) in templates {
        let mine: Vec<String> = touched
            .iter()
            .filter(|f| lang::for_path(f) == Some(l))
            .cloned()
            .collect();
        let cmd = substitute(&template, None, &mine);
        let ran = run_cmd(&ctx.repo, &cmd, ctx.left(timeout))?;
        match ran.code {
            None => {
                run.failed = Some(Message::new(
                    format!("`{}` took longer than {} s", short(&cmd), timeout.as_secs()),
                    "make it finish in time (a hung test?), or raise gates.stop_timeout_s",
                    ran.tail(40),
                ));
                return Ok(run);
            }
            Some(_) if ran.missing() => {
                notes.push(format!("turbid gates: `{}` could not run", short(&cmd)));
                run.unrun
                    .push(format!("`{}` is not installed", short(&cmd)));
            }
            Some(0) => {}
            Some(_) => {
                if let Some(why) = failures::machine(&ran.output) {
                    run.machine = true;
                    run.failed = Some(Message::new(
                        format!("`{}` could not finish: {why}", short(&cmd)),
                        "this says nothing about the code, so do not change it for this. Free what \
                         this task used (such as the build output of this worktree), or say in your \
                         answer that the checks could not run",
                        ran.tail(10),
                    ));
                    return Ok(run);
                }
                let now = failures::lines(&ran.output);
                let entry = baseline.get(&template);
                if let Some(b) = entry
                    && failures::is_old(b, &now)
                {
                    let unknown = failures::split_new(b, &now).1;
                    let old = now.len() - unknown.len();
                    run.old += u32::try_from(old).unwrap_or(u32::MAX);
                    run.unknown += u32::try_from(unknown.len()).unwrap_or(u32::MAX);
                    if old > 0 && !ctx.state.old_noted.contains(&template) {
                        notes.push(format!(
                            "turbid gates: `{}` was already failing before this session ({old} \
                             failure lines); only new failures block",
                            short(&cmd),
                        ));
                        ctx.state.old_noted.push(template);
                    }
                    // Repeated at every Stop: these may be the session's own failures.
                    if !unknown.is_empty() {
                        notes.push(format!(
                            "turbid gates: before this session `{}` stopped at collection, so \
                             these {} failing tests could not run then and do not block; check \
                             whether your change caused them:\n{}",
                            short(&cmd),
                            unknown.len(),
                            unknown
                                .iter()
                                .take(20)
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("\n")
                        ));
                    }
                    continue;
                }
                let new = match entry {
                    Some(b) => failures::split_new(b, &now).0,
                    None => now,
                };
                let see = if new.is_empty() {
                    ran.tail(40)
                } else {
                    format!("{}\n\n{}", new.join("\n"), ran.tail(40))
                };
                run.failed = Some(Message::new(
                    format!("`{}` failed", short(&cmd)),
                    "fix the code until it passes; never skip or weaken a test to get there",
                    see,
                ));
                return Ok(run);
            }
        }
    }
    Ok(run)
}

/// Lint, dead code and duplication on the touched code files, compared with the baseline: the
/// session's, or (outside a session) a cached one of the base tree.
fn new_touched_findings(
    ctx: &Ctx,
    code: &[String],
    base: &str,
    session: bool,
    notes: &mut Vec<String>,
) -> anyhow::Result<Option<Message>> {
    let counts = if session {
        baseline(ctx)
    } else {
        std::fs::read_to_string(baseline_file(ctx, base))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
    };
    let Some(counts) = counts else {
        notes.push(
            "turbid gates: no findings baseline for this diff, so lint, dead code and \
             duplication were not compared"
                .into(),
        );
        return Ok(None);
    };
    let (cmds, _) = finding_commands(ctx, Some(code));
    let timeout = Duration::from_secs(ctx.cfg.gates.stop_timeout_s);
    let (found, lines) = match findings(ctx, &cmds, timeout) {
        Ok(f) => f,
        Err(e) => {
            notes.push(format!("turbid gates: findings not checked ({e:#})"));
            return Ok(None);
        }
    };
    let mine: Vec<Finding> = found
        .into_iter()
        .filter(|f| code.contains(&f.file))
        .collect();
    let new = ratchet::new_findings(&counts, &mine);
    Ok((!new.is_empty()).then(|| findings_message(&new, &lines)))
}

/// The repo's Stop lock, removed when dropped.
struct Lock(Option<PathBuf>);

impl Drop for Lock {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Takes `<data_dir>/gates/<repo>.lock`, waiting up to `wait`. A lock is stale when the process
/// it names is gone (a hook Claude Code killed), or when it is older than the Stop's whole time
/// plus two minutes. A lock that cannot be made at all does not stop the checks.
fn lock(ctx: &Ctx, wait: Duration) -> Option<Lock> {
    lock_at(ctx, "", wait)
}

/// `lock` on `<data_dir>/gates/<repo>[.<name>].lock`.
fn lock_at(ctx: &Ctx, name: &str, wait: Duration) -> Option<Lock> {
    let dir = gates_dir(&ctx.paths);
    let key = gates::repo_key(&ctx.repo.display().to_string());
    let path = if name.is_empty() {
        dir.join(format!("{key}.lock"))
    } else {
        dir.join(format!("{key}.{name}.lock"))
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return Some(Lock(None));
    }
    let stale = Duration::from_secs(ctx.cfg.gates.stop_timeout_s + 120);
    let deadline = Instant::now() + wait;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                let _ = write!(f, "{}", std::process::id());
                return Some(Lock(Some(path)));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let age = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok());
                // Where that can be told; elsewhere the age alone decides.
                let holder_gone = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|t| t.trim().parse::<u32>().ok())
                    .and_then(platform::is_running)
                    == Some(false);
                if holder_gone || age.is_some_and(|a| a > stale) {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
            }
            Err(_) => return Some(Lock(None)),
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

const REVIEW_QUESTION: &str = "What can be deleted from this diff without breaking a test or a \
                               requirement? List each with file:line, or say nothing.";

/// The simplification review, once per tree: the local model's suggestions, or a request for a
/// clean-context Claude subagent. `None` passes.
fn review(ctx: &Ctx, diff: &str, notes: &mut Vec<String>) -> Option<Message> {
    use turbid_core::config::ReviewerMode;
    let local = match ctx.cfg.gates.reviewer {
        ReviewerMode::Off => return None,
        ReviewerMode::Local => true,
        ReviewerMode::Claude => false,
        ReviewerMode::Auto => crate::chat::chat_backend(&ctx.cfg).is_some(),
    };
    if !local {
        return Some(Message::new(
            "this diff has not had its simplification review",
            format!(
                "start a subagent with a clean context (the Agent tool), give it `git diff` and \
                 exactly this question: \"{REVIEW_QUESTION}\" Delete what it finds that is \
                 right, then finish"
            ),
            "gates.reviewer in the config",
        ));
    }
    match local_review(ctx, diff) {
        Ok(Some(text)) => Some(Message::new(
            "the local reviewer found what this diff could delete",
            "delete what it is right about and finish; where it is wrong, say why in your answer",
            text,
        )),
        Ok(None) => None,
        Err(e) => {
            notes.push(format!("turbid gates: review skipped ({e:#})"));
            None
        }
    }
}

/// Asks the local backend through the daemon; `Ok(None)` when it names nothing to delete.
fn local_review(ctx: &Ctx, diff: &str) -> anyhow::Result<Option<String>> {
    use turbid_core::client::ControlClient;
    use turbid_core::protocol::{InferRequest, Inference as _};
    use turbid_core::types::{Priority, RequestClass};
    let backend = crate::chat::chat_backend(&ctx.cfg).context("no local backend is enabled")?;
    let socket = ctx.paths.control_socket();
    if !socket.exists() {
        bail!("the daemon is not running");
    }
    let repo = ctx.repo.display().to_string();
    let timeout = ctx.left(Duration::from_secs(ctx.cfg.gates.stop_timeout_s));
    let session = ctx.session.clone();
    let diff = diff.to_string();
    let ask = async move {
        let client = ControlClient::connect(socket, "turbid-gates").await?;
        let limit = client.context_limit(&backend, Some(repo.clone())).await;
        let budget = turbid_core::budget::budget_chars(limit).saturating_sub(REVIEW_QUESTION.len());
        let cut: String = diff.chars().take(budget).collect();
        let resp = client
            .infer(InferRequest {
                backend,
                priority: Priority::Interactive,
                class: RequestClass::Mcp,
                session: Some(session),
                origin: Some("gates_reviewer".into()),
                repo_dir: Some(repo),
                body: json!({
                    "messages": [{"role": "user", "content": format!("{REVIEW_QUESTION}\n\n```diff\n{cut}\n```")}],
                    "max_tokens": 2048,
                }),
            })
            .await?;
        let text: String = resp.body["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        anyhow::Ok(text)
    };
    let text = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(async { tokio::time::timeout(timeout, ask).await })
    })
    .map_err(|_| anyhow::anyhow!("the local model took longer than {} s", timeout.as_secs()))??;
    Ok(review_finding(&text))
}

/// The review's answer when it names at least one `file:line` (what the question asks for);
/// `None` for "nothing", in whatever words.
fn review_finding(text: &str) -> Option<String> {
    let names_a_line = text
        .split(|c: char| c.is_whitespace() || "()[]`'\",".contains(c))
        .any(|token| {
            token.match_indices(':').any(|(at, _)| {
                let file = &token[..at];
                file.chars().any(|c| c.is_ascii_alphabetic())
                    && token[at + 1..].starts_with(|c: char| c.is_ascii_digit())
            })
        });
    let t = text.trim();
    names_a_line.then(|| t.to_string())
}

/// The session's diff base: the tree when it started, else the tree before its first edit,
/// else `HEAD` (which counts files untracked before the session as its changes).
fn session_base(ctx: &Ctx) -> anyhow::Result<String> {
    let recorded = [&ctx.state.start_tree, &ctx.state.baseline]
        .into_iter()
        .flatten()
        .find(|t| !t.is_empty());
    match recorded {
        Some(t) => Ok(t.clone()),
        None => base_tree(ctx, "HEAD"),
    }
}

fn stop(ctx: &mut Ctx) -> anyhow::Result<Option<Value>> {
    use turbid_core::gates::stop::{StopStep, StopVerdict, decide};
    if !ctx.git {
        return Ok(None);
    }
    if let Some(Released {
        tree,
        failed: Some(what),
    }) = &ctx.state.released
        && *tree == tree_hash(ctx)?
    {
        let note = format!(
            "turbid gates: not checked. The code has not changed since the gates gave up on this: {what}"
        );
        return Ok(Some(json!({ "systemMessage": note })));
    }
    let base = session_base(ctx)?;
    let outcome = stop_checks(ctx, &base, Checks::Session)?;
    let mut notes = outcome.notes;
    notes.extend(skipped_note(ctx, outcome.skipped.clone()));
    let gate = outcome.failed.as_ref().map_or("all", |(g, _)| *g);
    let step = match outcome.failed.clone() {
        Some((_, m)) => StopStep::Failed(m),
        None => StopStep::AllGreen,
    };
    let blocks_before = ctx.state.blocks;
    // What the machine lacks, Claude often cannot give it: it hears of it once.
    let max_blocks = if outcome.machine {
        ctx.cfg.gates.max_blocks.min(2)
    } else {
        ctx.cfg.gates.max_blocks
    };
    let verdict = decide(&mut ctx.state.blocks, step, max_blocks);
    let extra = |first_try: Option<bool>| json!({"diff_lines": outcome.diff_lines, "first_try": first_try, "skipped": outcome.skipped, "old_failures": outcome.old_failures});
    let mut answer = serde_json::Map::new();
    match verdict {
        StopVerdict::Block(m) => {
            ctx.state.ever_blocked = true;
            event(ctx, "stop", gate, "block", extra(None));
            answer.insert("decision".into(), json!("block"));
            answer.insert("reason".into(), json!(m.to_string()));
        }
        StopVerdict::Release => {
            let first_try = !ctx.state.ever_blocked;
            ctx.state.ever_blocked = false;
            ctx.state.reviewed = false;
            if outcome.complete {
                ctx.state.released = Some(Released {
                    tree: outcome.tree.clone(),
                    failed: None,
                });
            }
            event(ctx, "stop", gate, "release", extra(Some(first_try)));
        }
        // Not given up on: the same files are checked again once there is room.
        StopVerdict::ForcedRelease(m) if outcome.machine => {
            ctx.state.ever_blocked = false;
            event(ctx, "stop", gate, "release", extra(Some(false)));
            notes.insert(0, format!("turbid gates: not checked. {}", m.what));
        }
        StopVerdict::ForcedRelease(m) => {
            ctx.state.ever_blocked = false;
            ctx.state.reviewed = false;
            ctx.state.released = Some(Released {
                tree: outcome.tree.clone(),
                failed: Some(m.what.clone()),
            });
            event(ctx, "stop", gate, "forced_release", extra(Some(false)));
            let recorded = turbid_core::incident::IncidentLog::new(&ctx.paths.incidents_dir())
                .record(
                    turbid_core::incident::IncidentKind::GateForcedRelease,
                    &format!(
                        "gate_forced_release:{}:{gate}",
                        gates::repo_key(&ctx.repo.display().to_string())
                    ),
                    &format!(
                        "gates released a Stop after {} blocks: {}",
                        blocks_before + 1,
                        m.what
                    ),
                    turbid_core::incident::Versions {
                        turbid: env!("CARGO_PKG_VERSION").into(),
                        claude_code: None,
                        backend: None,
                    },
                    None,
                );
            let incident = match recorded {
                Ok(_) => "recorded as an incident; see `turbid incidents`".to_string(),
                Err(e) => format!("the incident could not be recorded: {e:#}"),
            };
            notes.insert(
                0,
                format!(
                    "turbid gates: released after {} blocks in a row ({incident}). The last \
                     reason:\n{m}",
                    blocks_before + 1
                ),
            );
        }
    }
    if !notes.is_empty() {
        answer.insert("systemMessage".into(), json!(notes.join("\n\n")));
    }
    Ok((!answer.is_empty()).then_some(Value::Object(answer)))
}

/// The flags of `turbid gates check`.
#[derive(Debug, Clone, Copy)]
pub struct CheckOptions {
    pub strict: bool,
    pub merge_base: bool,
    pub diff_only: bool,
}

/// `turbid gates check`: the Stop's checks on the working tree against `base`, with no session
/// (no reviewer, no block counting). Exit 1 on a block.
pub fn check(
    base: &str,
    task: Option<PathBuf>,
    options: &CheckOptions,
) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let cwd = crate::commands::cwd()?;
    let cfg = crate::commands::load_config(&paths, &cwd)?.config;
    let top = git(&cwd, &["rev-parse", "--show-toplevel"])
        .context("`turbid gates check` runs inside a git repo")?;
    let repo = platform::native(top.trim());
    let task = match task {
        Some(f) => {
            let text = std::fs::read_to_string(&f)
                .with_context(|| format!("could not read {}", f.display()))?;
            if f.extension().is_some_and(|e| e == "md") {
                Task::from_markdown(&text)
            } else {
                Task::parse_toml(&text).map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?
            }
        }
        None => load_task(&repo)?,
    };
    let mut ctx = Ctx {
        paths,
        cfg,
        repo,
        git: true,
        session: "check".into(),
        task,
        state: SessionState::default(),
        until: None,
    };
    let left = if options.merge_base {
        git(&ctx.repo, &["merge-base", base, "HEAD"])
            .with_context(|| format!("{base} and HEAD have no commit in common"))?
    } else {
        base.to_owned()
    };
    let tree = base_tree(&ctx, left.trim())?;
    let what = if options.diff_only {
        Checks::Diff
    } else {
        Checks::All
    };
    let outcome = stop_checks(&mut ctx, &tree, what)?;
    for n in &outcome.notes {
        eprintln!("{n}");
    }
    let mut skipped = outcome.skipped.clone();
    skipped.sort();
    skipped.dedup();
    if !skipped.is_empty() {
        eprintln!(
            "turbid gates: not installed, so skipped: {}",
            skipped.join(", ")
        );
    }
    match outcome.failed {
        Some((_, m)) => {
            println!("{m}");
            Ok(ExitCode::from(1))
        }
        None if options.diff_only && !outcome.unrun.is_empty() => {
            println!("gates: nothing to check: no change since {base}");
            Ok(ExitCode::from(u8::from(options.strict)))
        }
        None if options.diff_only => {
            println!(
                "gates: the diff passes ({} lines changed); no check, test or linter ran",
                outcome.diff_lines
            );
            Ok(ExitCode::SUCCESS)
        }
        None if options.strict && !outcome.unrun.is_empty() => {
            println!("gates: not checked: {}", outcome.unrun.join("; "));
            Ok(ExitCode::from(1))
        }
        None => {
            println!(
                "gates: all checks pass ({} lines changed)",
                outcome.diff_lines
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// `turbid gates report`: what the gates did in the last `days` days.
pub fn report(days: u32) -> anyhow::Result<ExitCode> {
    let paths = Paths::resolve()?;
    let file = gates_dir(&paths).join("events.jsonl");
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => bail!("could not read {} ({e})", file.display()),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let since = now.saturating_sub(u64::from(days) * 86_400_000);
    match gates::events::summary(&text, since).line() {
        Some(line) => println!("{line} (last {days} days)"),
        None => println!(
            "No gate events in the last {days} days; turn the gates on with `turbid run --gates`"
        ),
    }
    Ok(ExitCode::SUCCESS)
}

/// For `turbid doctor`: each detected language and the default gate tools it is missing.
pub(crate) fn tool_report(cfg: &Config, cwd: &Path) -> Vec<(String, Vec<String>)> {
    let repo = git(cwd, &["rev-parse", "--show-toplevel"])
        .map_or_else(|_| cwd.to_path_buf(), |t| platform::native(t.trim()));
    let has = has_tool(&repo);
    lang::detect(&repo)
        .into_iter()
        .map(|l| {
            let mut missing = lang::commands(l, &cfg.gates, &repo, &has).skipped;
            missing.dedup();
            (format!("{l:?}").to_lowercase(), missing)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_lists_are_cut_under_the_argument_limit() {
        let files: Vec<String> = (0..3000)
            .map(|i| format!("app/some_package/submodule_directory/module_number_{i}.py"))
            .collect();
        let parts = batches(&files, ARG_BUDGET);
        assert!(parts.len() > 1);
        assert_eq!(parts.concat(), files, "every file once, in order");
        for p in &parts {
            let len: usize = p.iter().map(|f| quote(f).len() + 1).sum();
            assert!(len <= ARG_BUDGET, "{len}");
        }
        assert_eq!(batches(&files[..2], ARG_BUDGET), vec![files[..2].to_vec()]);
        assert!(batches(&[], ARG_BUDGET).is_empty());
    }

    #[test]
    fn a_background_process_holding_the_pipes_does_not_hang_a_command() {
        let started = Instant::now();
        let ran = run_cmd(
            Path::new("."),
            "sleep 30 & echo hi",
            Duration::from_secs(20),
        )
        .unwrap();
        assert_eq!(ran.code, Some(0));
        assert!(ran.output.contains("hi"), "{}", ran.output);
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_review_counts_only_when_it_names_a_line() {
        for t in [
            "",
            "Nothing.",
            "None",
            "No deletions.",
            "n/a",
            "Nothing can be deleted without breaking a test or a requirement.",
            "Version 2.0: no changes needed.",
        ] {
            assert_eq!(review_finding(t), None, "{t}");
        }
        for t in [
            "No-op wrapper at src/a.rs:12 can go",
            "Delete `g` (app/a.py:6), it is unused.",
            "1. crates/x/src/lib.rs:40-52: a dead branch",
            "Makefile:3 repeats the target above",
        ] {
            assert_eq!(review_finding(t).as_deref(), Some(t), "{t}");
        }
    }
}
