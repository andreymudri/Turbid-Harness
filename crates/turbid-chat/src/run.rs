//! The chat's event loop: the terminal, the engine, route preparation and signals.
//!
//! The first frame is drawn before anything else happens; the route (daemon, proxy, model
//! warm-up) is prepared in the background and the engine starts when it is ready. Messages
//! typed meanwhile are queued and sent then.

use crate::recover::{self, Keep, Keeper};
use crate::sessions::SessionInfo;
use crate::state::{ChatState, Effect, MouseKind, Msg, update};
use crate::view;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind, MouseEventKind,
};
#[cfg(not(windows))]
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use crossterm::{cursor, execute, queue, terminal};
use futures::future::BoxFuture;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{Stdout, stdout};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::mpsc;
use turbid_core::platform::{self, DetachExt as _};
use turbid_core::signal::{self, Kind, Signal};
use turbid_engine::protocol::ControlOut;
use turbid_engine::{EngineConfig, EngineEvent, EngineHandle, Journal, LaunchSpec};
use turbid_tui::theme::ChatTheme;

/// Which route a launch is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteChoice {
    /// What the command line and config say.
    Default,
    Claude,
    Local(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelaunchRequest {
    pub route: RouteChoice,
    /// A Claude Code session to resume on that route.
    pub resume: Option<String>,
    /// Folders added with `/add-dir`, each passed as `--add-dir`.
    pub add_dirs: Vec<String>,
    /// `/fork`: resume `resume` into a new session (`--fork-session`).
    pub fork: bool,
    /// Start Claude Code for auto mode.
    pub auto: bool,
}

/// What must happen when a launch is over (withdraw the proxy token, stop supervising).
pub trait Guard: Send {
    fn finish(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// A prepared launch.
pub struct Launched {
    pub spec: LaunchSpec,
    pub notes: Vec<String>,
    pub guard: Box<dyn Guard>,
}

/// Prepares a launch for a route; the CLI provides it.
pub type Launcher =
    Arc<dyn Fn(RelaunchRequest) -> BoxFuture<'static, Result<Launched, String>> + Send + Sync>;

/// The conversation a chat opens with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    /// A new one; one that a crash interrupted is offered.
    Fresh,
    /// `--continue`: the newest of the folder.
    Newest,
    /// `--resume <id>`: by id, or by the name `/rename` gave it.
    Session(String),
    /// `--resume` alone: a new one, with the list of `/resume` open.
    Pick,
}

pub struct ChatOptions {
    pub no_color: bool,
    /// Where the message journal lives.
    pub journal: PathBuf,
    pub launcher: Launcher,
    /// The first launch of a new conversation (it resumes nothing; `start` says what to open).
    pub initial: RelaunchRequest,
    pub start: Start,
    /// The route `initial` is on: `local:<backend>`, or `claude`.
    pub default_route: String,
    /// Routes `/route` and Ctrl+T offer: `claude` and `local:<backend>` per enabled backend.
    pub routes: Vec<String>,
    /// `turbid run --local`: Claude is never offered.
    pub local_only: bool,
    /// Where Claude Code keeps this folder's sessions (`~/.claude/projects/<slug>`).
    pub sessions_dir: PathBuf,
    /// The daemon's control socket, for the F2 management screens and local answers.
    pub socket: PathBuf,
    /// The local backend that answers `/review` and `/recap`.
    pub local_backend: Option<String>,
    /// That backend's configured context (tokens), which sizes what `/review`, `/recap`,
    /// `/btw` and `/handoff` send; `None`: unknown.
    pub local_context: Option<u32>,
    /// Away from the terminal this long, a local model sums up the session; `None`: off.
    pub recap_after: Option<Duration>,
    /// `[chat] status_items`: which status bar items show, in order.
    pub status_items: Vec<String>,
    /// `[chat.keys]`: keys for chat actions, on top of the defaults.
    pub keys: std::collections::BTreeMap<String, String>,
    /// The quality gates are on (`turbid run --gates` or `features.quality_gates`).
    pub gates: bool,
    /// What auto mode needs, or why this chat has none.
    pub auto: Result<crate::state::AutoOptions, String>,
}

/// Minimum time between two frames.
const FRAME: Duration = Duration::from_millis(16);
/// Tick while something animates.
const TICK: Duration = Duration::from_millis(100);
/// Tick while the welcome logo moves.
const LOGO_TICK: Duration = Duration::from_millis(33);
/// How long after the unsent text first changes it is saved.
const SAVE_AFTER: Duration = Duration::from_secs(1);
/// How long quitting waits for Claude Code to exit.
const EXIT_WAIT: Duration = Duration::from_secs(3);

/// The raw-mode, alternate-screen terminal, restored on drop and on panic.
struct Term {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

fn enter() -> std::io::Result<()> {
    terminal::enable_raw_mode()?;
    let mut out = stdout();
    execute!(
        out,
        terminal::EnterAlternateScreen,
        EnableMouseCapture,
        // Focus reports: a turn that ends while the user is elsewhere notifies them.
        event::EnableFocusChange,
    )?;
    // The Windows console has neither, and crossterm refuses them there: pastes are put back
    // together from keys ([`crate::console`]), and Shift+Enter is reported as it is.
    #[cfg(not(windows))]
    execute!(
        out,
        EnableBracketedPaste,
        // Terminals without the kitty protocol ignore this; those with it report Shift+Enter.
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )?;
    Ok(())
}

/// Put the terminal back the way it was. Safe to call twice.
pub fn restore() {
    let mut out = stdout();
    #[cfg(not(windows))]
    let _ = execute!(out, PopKeyboardEnhancementFlags, DisableBracketedPaste);
    let _ = execute!(
        out,
        event::DisableFocusChange,
        DisableMouseCapture,
        terminal::LeaveAlternateScreen,
        cursor::Show
    );
    let _ = terminal::disable_raw_mode();
}

impl Term {
    fn new() -> anyhow::Result<Self> {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
        }));
        enter()?;
        Ok(Self {
            terminal: Terminal::new(CrosstermBackend::new(stdout()))?,
        })
    }
}

impl Term {
    /// Draw one frame as a synchronized update (DEC mode 2026): terminals that support it show
    /// the whole frame at once instead of half of it while Claude streams; others ignore it.
    fn frame(&mut self, state: &mut ChatState) -> anyhow::Result<()> {
        queue!(self.terminal.backend_mut(), BeginSynchronizedUpdate)?;
        let drawn = self.terminal.draw(|f| view::draw(f, state)).map(|_| ());
        execute!(self.terminal.backend_mut(), EndSynchronizedUpdate)?;
        drawn?;
        Ok(())
    }

    /// Forget what is on screen and clear it, so the next draw paints every cell. Not
    /// `Terminal::clear`: that asks the terminal for the cursor position, and the key reader
    /// thread would swallow the answer (the query times out).
    fn redraw_all(&mut self) -> anyhow::Result<()> {
        execute!(stdout(), terminal::Clear(terminal::ClearType::All))?;
        self.terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
        Ok(())
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        restore();
    }
}

enum Input {
    Term(Event),
    Closed,
}

/// Stops the key reader while another program (the editor) owns the terminal: otherwise the
/// reader would take the keys meant for it.
#[derive(Clone)]
struct ReaderPause {
    paused: Arc<std::sync::atomic::AtomicBool>,
    acked: Arc<std::sync::atomic::AtomicBool>,
}

impl ReaderPause {
    fn new() -> Self {
        Self {
            paused: Arc::new(false.into()),
            acked: Arc::new(false.into()),
        }
    }

    /// Ask the reader to stop and wait until it no longer reads (at most one poll interval).
    async fn pause(&self) {
        use std::sync::atomic::Ordering;
        self.acked.store(false, Ordering::SeqCst);
        self.paused.store(true, Ordering::SeqCst);
        for _ in 0..50 {
            if self.acked.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn resume(&self) {
        self.paused
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// What the terminal has to say, once it has something.
#[cfg(not(windows))]
fn read_events() -> std::io::Result<Vec<Event>> {
    event::read().map(|e| vec![e])
}

/// Everything the console has now, and the rest of a paste while it keeps coming.
#[cfg(windows)]
fn read_events() -> std::io::Result<Vec<Event>> {
    /// A pause this long ends a paste.
    const PASTE_GAP: Duration = Duration::from_millis(15);
    let mut events = vec![event::read()?];
    loop {
        let wait = if crate::console::may_be_paste(&events) {
            PASTE_GAP
        } else {
            Duration::ZERO
        };
        if !event::poll(wait)? {
            return Ok(crate::console::translate(events));
        }
        events.push(event::read()?);
    }
}

fn spawn_reader(pause: ReaderPause) -> mpsc::UnboundedReceiver<Input> {
    use std::sync::atomic::Ordering;
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        loop {
            if pause.paused.load(Ordering::SeqCst) {
                pause.acked.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            match event::poll(Duration::from_millis(50)) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(_) => {
                    let _ = tx.send(Input::Closed);
                    break;
                }
            }
            match read_events() {
                Ok(events) => {
                    if events.into_iter().any(|e| tx.send(Input::Term(e)).is_err()) {
                        break;
                    }
                }
                Err(_) => {
                    let _ = tx.send(Input::Closed);
                    break;
                }
            }
        }
    });
    rx
}

/// The signals the chat handles itself, which matter while another program owns the terminal.
struct JobSignals {
    tstp: Signal,
    cont: Signal,
    /// Ctrl+C is a key in raw mode; SIGINT only comes from `kill`, or from the terminal while
    /// an editor owns it (then it is the editor's). Handled, so the terminal is always restored.
    int: Signal,
}

/// Stop this process like any job (`fg` sends SIGCONT). SIGSTOP, not SIGTSTP: this process
/// handles SIGTSTP itself.
fn stop_self() {
    platform::signal_process(std::process::id(), "STOP");
}

/// Whether Ctrl+C ended the program.
fn interrupted(st: std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        /// The same everywhere.
        const SIGINT: i32 = 2;
        std::os::unix::process::ExitStatusExt::signal(&st) == Some(SIGINT)
    }
    #[cfg(windows)]
    {
        // STATUS_CONTROL_C_EXIT, as the signed number `code` gives.
        st.code() == Some(0xC000_013A_u32.cast_signed())
    }
}

/// Run `argv` (an editor) on the real terminal, the chat stepped aside; whether it ran.
/// Ctrl+C there is the editor's (SIGINT is handled, not fatal, while it runs), and Ctrl+Z stops
/// the whole job, chat included, so the shell gets the terminal back and `fg` resumes both.
async fn hand_terminal(
    pause: &ReaderPause,
    sigs: &mut JobSignals,
    argv: &[String],
    file: &Path,
) -> Result<bool, String> {
    let Some((prog, args)) = argv.split_first() else {
        return Err("no editor".to_owned());
    };
    pause.pause().await;
    restore();
    if cfg!(windows) {
        // Often a window of its own (Notepad): say what the empty terminal waits for.
        println!(
            "Editing in {}; close it to come back.",
            editor_name(prog, args)
        );
    }
    let status = match tokio::process::Command::new(prog)
        .args(args)
        .arg(file)
        .spawn()
    {
        Err(e) => Err(format!("could not run {prog}: {e}")),
        Ok(mut child) => loop {
            tokio::select! {
                st = child.wait() => {
                    // Ctrl+C reached the editor and the chat at once; the editor may be reaped
                    // before the chat's own SIGINT is seen, which would then quit the chat.
                    // Take it here.
                    if let Ok(st) = &st
                        && interrupted(*st)
                    {
                        let _ = tokio::time::timeout(Duration::from_millis(300), sigs.int.recv()).await;
                    }
                    break st.map_err(|e| e.to_string());
                }
                // The terminal's Ctrl+C, meant for the editor.
                _ = sigs.int.recv() => {}
                _ = sigs.tstp.recv() => {
                    // The editor was stopped with the rest of the group; stop with it.
                    if job_control() {
                        stop_self();
                        let _ = tokio::time::timeout(Duration::from_millis(300), sigs.cont.recv()).await;
                    }
                }
            }
        },
    };
    let entered = enter();
    pause.resume();
    entered.map_err(|e| e.to_string())?;
    status.map(|st| st.success())
}

/// `cmd` for the user's shell, kept away from the chat's terminal: in a session of its own
/// (`setsid`), so it cannot open /dev/tty and read the keys meant for the chat; where there is
/// no `setsid`, in a process group of its own; on Windows, on a console of its own.
fn shell_job(cmd: &str) -> tokio::process::Command {
    let setsid = ["/usr/bin/setsid", "/bin/setsid"]
        .into_iter()
        .map(Path::new)
        .find(|p| p.exists())
        .filter(|_| cfg!(unix));
    match setsid {
        Some(bin) => {
            let mut c = tokio::process::Command::new(bin);
            c.args(["sh", "-c", cmd]);
            c
        }
        None => {
            let mut c = tokio::process::Command::from(platform::shell().command(cmd));
            c.own_group();
            c
        }
    }
}

/// A `!` command, run by [`platform::shell`]. At `limit` it is killed with everything it
/// started. Output and exit code.
pub async fn run_shell(cmd: &str, dir: &Path, limit: Duration) -> (String, Option<i32>) {
    use std::process::Stdio;
    let mut c = shell_job(cmd);
    c.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match c.spawn() {
        Ok(c) => c,
        Err(e) => return (format!("could not run: {e}"), Some(127)),
    };
    // It leads its session or group.
    let mut group = platform::Group::of_tokio(&child);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let done = async move {
        let (out, err, status) =
            tokio::join!(read_capped(stdout), read_capped(stderr), child.wait());
        status.map(|st| {
            let mut text = out;
            text.push_str(&err);
            (text, platform::exit_code(st.code()))
        })
    };
    match tokio::time::timeout(limit, done).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => (format!("could not run: {e}"), Some(127)),
        Err(_) => {
            group.kill();
            (format!("stopped after {} s", limit.as_secs()), Some(124))
        }
    }
}

/// Read a pipe to its end, keeping its first [`crate::parity::SHELL_MAX`] bytes and draining
/// the rest, so a command with huge output is neither blocked nor kept whole in memory.
async fn read_capped(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> String {
    use tokio::io::AsyncReadExt as _;
    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let max = crate::parity::SHELL_MAX;
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut cut = false;
    while let Ok(n) = pipe.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let room = max.saturating_sub(kept.len());
        kept.extend_from_slice(&chunk[..n.min(room)]);
        cut |= n > room;
    }
    let mut text = String::from_utf8_lossy(&kept).into_owned();
    if cut {
        text.push_str(&format!("\n… output cut at {} KB", max / 1000));
    }
    text
}

/// What a click on a link or a path does.
#[derive(Debug, PartialEq)]
enum OpenPlan {
    Url(String),
    File(PathBuf, Option<u32>),
    Missing(String),
}

/// Writes an auto mode run's report, with its commits, outside the repository.
fn write_report(o: &crate::state::AutoOptions, mut markdown: String) -> anyhow::Result<PathBuf> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&o.worktree)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map_or_else(
                || "(git could not say)".to_owned(),
                |out| String::from_utf8_lossy(&out.stdout).trim().to_owned(),
            )
    };
    let or_none = |s: String| if s.is_empty() { "none".to_owned() } else { s };
    // After `merge_pr` the branch also holds what others merged, which is not this run's.
    let commits = git(&[
        "log",
        "--first-parent",
        "--oneline",
        &format!("{}..HEAD", o.base),
    ]);
    let left = git(&["status", "--short"]);
    let packages = turbid_core::manifests::added(&o.worktree, &o.base)
        .map_or_else(|_| "(could not be listed)".to_owned(), |l| l.join("\n"));
    markdown.push_str(&format!(
        "\n## New packages\n\n```\n{}\n```\n\n## Commits\n\n```\n{}\n```\n\n## Not committed\n\n```\n{}\n```\n\nWorktree: {}\n",
        or_none(packages),
        or_none(commits),
        or_none(left),
        o.worktree.display()
    ));
    turbid_core::fsutil::create_private_dir(&o.reports)?;
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let name = o.branch.replace(['/', '\\'], "-");
    let mut path = o.reports.join(format!("{name}-{ms}.md"));
    let mut n = 1;
    loop {
        match crate::parity::write_new_private(&path, markdown.as_bytes()) {
            // Another run ended in the same millisecond.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => {
                n += 1;
                path = o.reports.join(format!("{name}-{ms}-{n}.md"));
            }
            done => return Ok(done.map(|()| path)?),
        }
    }
}

/// Writes `.turbid/task.toml` at the top of the git repo holding `cwd` (where the gate hooks
/// look for it), or in `cwd` outside one.
fn write_task(cwd: &Path, toml: &str) -> std::io::Result<PathBuf> {
    let root = cwd
        .ancestors()
        .find(|d| d.join(".git").exists())
        .unwrap_or(cwd);
    let dir = root.join(".turbid");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("task.toml");
    std::fs::write(&path, toml)?;
    Ok(path)
}

/// The part of `path` after `~/` (or `~\` on Windows).
fn under_home(path: &str) -> Option<&str> {
    path.strip_prefix("~/")
        .or_else(|| path.strip_prefix("~\\").filter(|_| cfg!(windows)))
}

/// `https://…` opens in the browser; `path` or `path:line`, relative to the project folder
/// or absolute (`~/` too), opens in the editor when it is a file.
fn open_plan(target: &str, cwd: &Path) -> OpenPlan {
    if target.starts_with("https://") || target.starts_with("http://") {
        return OpenPlan::Url(target.to_owned());
    }
    let digits = |n: &str| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit());
    // `path:line:col` (rustc, tsc, grep -n with a column): the line counts, the column not.
    let target_nocol = match target.rsplit_once(':') {
        Some((head, col)) if digits(col) => match head.rsplit_once(':') {
            Some((_, n)) if digits(n) => head,
            _ => target,
        },
        _ => target,
    };
    let (path, line) = match target_nocol.rsplit_once(':') {
        Some((p, n)) if digits(n) => (p, n.parse().ok()),
        _ => (target_nocol, None),
    };
    let p = if let Some(rest) = under_home(path) {
        platform::home_dir().map_or_else(|| PathBuf::from(path), |h| h.join(rest))
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cwd.join(path)
    };
    if p.is_file() {
        OpenPlan::File(p, line)
    } else {
        OpenPlan::Missing(target.to_owned())
    }
}

/// Editors that take `+N` to open at line N.
fn takes_plus_line(prog: &str) -> bool {
    let name = Path::new(prog)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(prog);
    matches!(
        name,
        "vi" | "vim" | "nvim" | "nano" | "emacs" | "micro" | "kak" | "mg" | "joe"
    )
}

/// The editor `argv` runs, for a message: what `sh -c` was given, or the program.
fn editor_name(prog: &str, args: &[String]) -> String {
    match args {
        [flag, script, ..] if flag == "-c" => script.trim_end_matches(" \"$1\"").to_owned(),
        _ => prog.to_owned(),
    }
}

fn editor_argv() -> Vec<String> {
    let v = std::env::var("VISUAL").ok();
    let e = std::env::var("EDITOR").ok();
    crate::parity::editor(v.as_deref(), e.as_deref())
}

/// Claude Code's config folder: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
fn claude_config_dir() -> PathBuf {
    let home = platform::home_dir().unwrap_or_default();
    let config = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty());
    crate::sessions::claude_dir(&home, config.as_deref())
}

/// `/stats`: Claude tokens per day from this folder's sessions, local use per day from the
/// daemon's traces.
async fn load_stats(
    socket: PathBuf,
    sessions_dir: PathBuf,
    journal: PathBuf,
) -> crate::panels::StatsView {
    use crate::panels::{DayRow, StatsView, claude_usage, day_label, day_starts};
    let offset = turbid_tui::local_utc_offset().await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let (starts, end) = day_starts(now, offset);
    // The gate events sit beside the journal, in the data folder.
    let gates_file = journal.parent().map(|d| d.join("gates/events.jsonl"));
    let s2 = starts.clone();
    let claude =
        tokio::task::spawn_blocking(move || claude_usage(&sessions_dir, &journal, &s2, end))
            .await
            .unwrap_or_default();
    let local = match turbid_core::client::ControlClient::connect(socket, "turbid-chat").await {
        Ok(c) => c
            .day_totals(starts.clone(), end)
            .await
            .map_err(|e| format!("{e:#}")),
        Err(e) => Err(format!("{e:#}")),
    };
    let mut note = "Claude: this folder's sessions that ran only on Claude, from Claude Code's \
        files. Local: every request the daemon served."
        .to_owned();
    if let Err(e) = &local {
        note.push_str(&format!(
            " The daemon could not be asked ({e}); local use is not shown."
        ));
    }
    let local = local.ok();
    let mut days: Vec<DayRow> = starts
        .iter()
        .enumerate()
        .map(|(i, start)| DayRow {
            label: day_label(*start, offset),
            claude_in: claude.get(i).map_or(0, |c| c.0),
            claude_out: claude.get(i).map_or(0, |c| c.1),
            local: local.as_ref().and_then(|l| l.get(i).cloned()),
        })
        .collect();
    days.reverse();
    let since = starts.first().map_or(0, |s| u64::try_from(*s).unwrap_or(0));
    let gates = gates_file
        .and_then(|f| std::fs::read_to_string(f).ok())
        .and_then(|text| turbid_core::gates::events::summary(&text, since).line());
    StatsView {
        days,
        note,
        gates,
        scroll: 0,
    }
}

/// Put text on the clipboard: through the terminal (OSC 52, which also reaches a local
/// clipboard over ssh and in most terminals), and through `wl-copy` or `xclip` when they are
/// there (PowerShell on Windows), for terminals that ignore OSC 52.
fn copy_to_clipboard(text: &str) {
    use base64::Engine as _;
    use std::io::Write;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let mut out = stdout();
    let _ = write!(out, "\x1b]52;c;{b64}\x07");
    let _ = out.flush();
    #[cfg(windows)]
    let child = powershell_with("[System.Windows.Forms.Clipboard]::SetText($t)", text);
    #[cfg(not(windows))]
    let child = {
        let tools: [(&str, &[&str]); 2] = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            [("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])]
        } else {
            [("xclip", &["-selection", "clipboard"]), ("wl-copy", &[])]
        };
        tools
            .into_iter()
            .find_map(|(prog, args)| feed(std::process::Command::new(prog).args(args), text))
    };
    // xclip and wl-copy stay to serve the selection; reap them in the background.
    if let Some(mut c) = child {
        std::thread::spawn(move || {
            let _ = c.wait();
        });
    }
}

/// Start `cmd` with `text` as its whole input; `None` when it does not start.
fn feed(cmd: &mut std::process::Command, text: &str) -> Option<std::process::Child> {
    use std::io::Write;
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    Some(child)
}

/// Run the PowerShell statement `sink` with `text` in `$t`. Not `clip.exe`: it leaves the
/// UTF-16 mark on the clipboard, where it is pasted before the text and breaks a command, and
/// without the mark it guesses the encoding and garbles some text.
#[cfg(windows)]
fn powershell_with(sink: &str, text: &str) -> Option<std::process::Child> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $r = New-Object System.IO.StreamReader([Console]::OpenStandardInput(), \
         [System.Text.Encoding]::UTF8); $t = $r.ReadToEnd(); {sink}"
    );
    feed(
        std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW),
        text,
    )
}

/// A notification through the terminal (see [`crate::parity::notification`]).
fn notify(text: &str) {
    use std::io::Write;
    let term = std::env::var("TERM").unwrap_or_default();
    let mut out = stdout();
    let _ = out.write_all(crate::parity::notification(text, &term).as_bytes());
    let _ = out.flush();
}

/// Where the draft goes: `$XDG_RUNTIME_DIR` (private to the user) when it names a folder,
/// else the temporary folder.
fn input_dir(xdg_runtime: Option<std::ffi::OsString>) -> PathBuf {
    xdg_runtime
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// What Ctrl+G does with the outcome of writing the draft, running the editor and reading
/// the draft back: the input changes only when all three went well.
fn edited_input(
    write: std::io::Result<()>,
    editor: Result<bool, String>,
    read: std::io::Result<String>,
) -> Msg {
    if let Err(e) = write {
        return Msg::Notice(format!(
            "Ctrl+G: could not write the draft ({e}); the input is unchanged"
        ));
    }
    match editor {
        Err(e) => return Msg::Notice(format!("Ctrl+G: {e}")),
        Ok(false) => {
            return Msg::Notice(
                "Ctrl+G: the editor exited with an error; the input is unchanged".to_owned(),
            );
        }
        Ok(true) => {}
    }
    match read {
        Ok(t) => Msg::Edited(t.trim_end_matches('\n').to_owned()),
        Err(e) => Msg::Notice(format!(
            "Ctrl+G: could not read the draft back ({e}); the input is unchanged"
        )),
    }
}

/// Ctrl+G's round on the draft at `path`: write `text` through `f`, run the editor (`open`)
/// only when that worked (never on a half-written draft), then read the draft back.
async fn edit_draft<F>(
    text: &str,
    path: &Path,
    mut f: impl std::io::Write,
    open: impl FnOnce() -> F,
) -> Msg
where
    F: std::future::Future<Output = Result<bool, String>>,
{
    let written = f.write_all(text.as_bytes()).and_then(|()| f.flush());
    drop(f);
    if written.is_err() {
        return edited_input(written, Ok(false), Ok(String::new()));
    }
    let r = open().await;
    edited_input(written, r, std::fs::read_to_string(path))
}

/// The daemon's prompt limit for `backend` with `repo`'s config; `None` when the daemon is
/// not reachable or does not know.
async fn local_limit(socket: PathBuf, backend: &str, repo: &Path) -> Option<u32> {
    use turbid_core::protocol::Inference as _;
    let c = turbid_core::client::ControlClient::connect(socket, "turbid-chat")
        .await
        .ok()?;
    c.context_limit(backend, Some(repo.display().to_string()))
        .await
}

/// The answer to a rewind request as the message the state takes; a dropped request (the
/// engine went away) is "no answer".
fn rewound<T, E>(answer: Result<Result<T, String>, E>) -> Msg {
    Msg::Rewound(
        answer
            .unwrap_or_else(|_| Err("no answer".to_owned()))
            .map(|_| ()),
    )
}

/// What Claude Code said about a message asked back.
fn withdrawn<E>(answer: Result<Result<serde_json::Value, String>, E>) -> Result<bool, String> {
    answer
        .unwrap_or_else(|_| Err("no answer".to_owned()))?
        .get("cancelled")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| "this Claude Code cannot".to_owned())
}

/// A new private file for the input being edited (0600, created only if absent).
fn input_file() -> std::io::Result<(PathBuf, std::fs::File)> {
    use turbid_core::fsutil::OpenOptionsExt as _;
    let dir = input_dir(std::env::var_os("XDG_RUNTIME_DIR"));
    for _ in 0..8 {
        let p = dir.join(format!("turbid-input-{}.md", uuid::Uuid::new_v4()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&p)
        {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("no free temporary file name"))
}

fn to_msg(e: Event) -> Option<Msg> {
    match e {
        // The Windows console reports keys going up too.
        Event::Key(k) if k.kind == KeyEventKind::Release => None,
        Event::Key(k) => Some(Msg::Key(k)),
        Event::Paste(p) => Some(Msg::Paste(p)),
        Event::Resize(w, h) => Some(Msg::Resize(w, h)),
        Event::FocusGained => Some(Msg::Focus(true)),
        Event::FocusLost => Some(Msg::Focus(false)),
        Event::Mouse(m) => match m.kind {
            MouseEventKind::ScrollUp => Some(Msg::Scroll(3)),
            MouseEventKind::ScrollDown => Some(Msg::Scroll(-3)),
            MouseEventKind::Down(_) => Some(Msg::Mouse {
                kind: MouseKind::Down,
                col: m.column,
                row: m.row,
            }),
            MouseEventKind::Drag(_) => Some(Msg::Mouse {
                kind: MouseKind::Drag,
                col: m.column,
                row: m.row,
            }),
            MouseEventKind::Up(_) => Some(Msg::Mouse {
                kind: MouseKind::Up,
                col: m.column,
                row: m.row,
            }),
            _ => None,
        },
    }
}

struct Engine {
    handle: EngineHandle,
    events: mpsc::UnboundedReceiver<EngineEvent>,
}

async fn next_engine(e: &mut Option<Engine>) -> Option<EngineEvent> {
    match e {
        Some(e) => e.events.recv().await,
        None => std::future::pending().await,
    }
}

/// One process as `/proc/<pid>/stat` describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub pgrp: u32,
    pub sid: u32,
}

fn proc_stat(text: &str) -> Option<Proc> {
    // `pid (comm) state ppid pgrp session …`; comm may hold spaces and parentheses.
    let pid = text.split(' ').next()?.parse().ok()?;
    let mut f = text.get(text.rfind(')')? + 2..)?.split(' ');
    let _state = f.next()?;
    Some(Proc {
        pid,
        ppid: f.next()?.parse().ok()?,
        pgrp: f.next()?.parse().ok()?,
        sid: f.next()?.parse().ok()?,
    })
}

/// Whether a shell can resume the process group `pgrp` after it stops: the group is not
/// orphaned, i.e. some member has a parent in another group of the same session (a shell
/// running it as a job, even through wrappers such as `sh -c` or `cargo run`).
pub fn resumable(pgrp: u32, sid: u32, procs: &[Proc]) -> bool {
    procs.iter().filter(|p| p.pgrp == pgrp).any(|m| {
        procs
            .iter()
            .any(|parent| parent.pid == m.ppid && parent.pgrp != pgrp && parent.sid == sid)
    })
}

/// [`resumable`] for this process, from `/proc`. Unknown (no `/proc`) counts as no: a chat
/// stopped with nothing to resume it is worse than one that refuses to stop.
pub fn job_control() -> bool {
    let Some(me) = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|t| proc_stat(&t))
    else {
        return false;
    };
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return false;
    };
    let procs: Vec<Proc> = dir
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
        .filter_map(|t| proc_stat(&t))
        .filter(|p| p.sid == me.sid)
        .collect();
    resumable(me.pgrp, me.sid, &procs)
}

/// A new launch: a later generation, and with `new_chat` a new chat id, so the engine drops
/// whatever the old chat still had pending (the local → Claude rule depends on it).
pub fn next_launch(chat_id: &mut String, generation: &mut u64, new_chat: bool) {
    if new_chat {
        *chat_id = uuid::Uuid::new_v4().to_string();
    }
    *generation += 1;
}

/// A prepared launch from an earlier generation lost to a later switch and is not used.
pub fn superseded(launch_generation: u64, current: u64) -> bool {
    launch_generation != current
}

/// Run the chat until the user quits.
pub async fn run(opts: ChatOptions) -> anyhow::Result<()> {
    let started = Instant::now();
    let now = move || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut term = Term::new()?;
    let size = term.terminal.size()?;
    let mut state = ChatState::new(ChatTheme::pick(opts.no_color), "…");
    state.routes = opts.routes.clone();
    state.local_only = opts.local_only;
    state.default_route = opts.default_route.clone();
    state.local_context = opts.local_context;
    state.gates = opts.gates;
    if opts.initial.auto {
        state.auto = crate::state::Auto::starting(opts.auto.clone());
        state.status.permission_mode = crate::state::AUTO.to_owned();
    } else {
        state.auto = crate::state::Auto::new(opts.auto.clone());
    }
    state.local_budget = crate::local::budget_chars(opts.local_context);
    // With no local backend the automatic recap could only fail: it stays off.
    state.recap_after_ms = opts
        .recap_after
        .filter(|_| opts.local_backend.is_some())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    // A config problem leaves the defaults in place and says so; `turbid config check` names it too.
    let (keys, mut problems) = crate::keys::Keys::from_config(&opts.keys);
    state.keys = keys;
    problems.extend(turbid_core::chat_keys::check_status_items(
        &opts.status_items,
    ));
    state.status_items = opts
        .status_items
        .iter()
        .filter(|i| turbid_core::chat_keys::STATUS_ITEMS.contains(&i.as_str()))
        .cloned()
        .collect();
    for p in problems {
        state
            .transcript
            .notice(format!("Config: {p}"), crate::transcript::Level::Warn);
    }
    let layout_path = layout_file(&opts.journal);
    if let Some((w, hidden)) = load_layout(&layout_path) {
        state.side_width = w;
        state.side_hidden = hidden;
    }
    if let Ok(dir) = std::env::current_dir() {
        state.project = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        state.branch = git_branch(&dir);
    }
    update(&mut state, Msg::Resize(size.width, size.height));
    term.frame(&mut state)?;
    let mut last_draw = Instant::now();
    // After the first frame, which does not show it: opening the database waits for the disk.
    // Before the first key is read, so ↑ always has it.
    if let Ok(j) = Journal::open(&opts.journal)
        && let Ok(prompts) = j.prompts(500)
    {
        state
            .input
            .set_history(prompts.into_iter().rev().map(|p| p.text).collect());
    }

    // A prepared launch: generation, chat id, session to resume, result.
    type Prep = (u64, String, Option<String>, Result<Launched, String>);
    let (prep_tx, mut prep_rx) = mpsc::unbounded_channel::<Prep>();
    let launch =
        |generation: u64, chat: String, req: RelaunchRequest, tx: mpsc::UnboundedSender<Prep>| {
            let fut = (opts.launcher)(req.clone());
            let fork = req.fork;
            tokio::spawn(async move {
                let r = fut.await.map(|mut l| {
                    l.spec.fork = fork;
                    l
                });
                let _ = tx.send((generation, chat, req.resume, r));
            });
        };
    let mut chat_id = uuid::Uuid::new_v4().to_string();
    let mut generation: u64 = 0;
    // Answers to effects done off the loop (session list, history).
    let (aux_tx, mut aux_rx) = mpsc::unbounded_channel::<Msg>();
    let cwd = std::env::current_dir().unwrap_or_default();
    // The chat saved for recovery: the one Claude Code runs, or the first while it loads.
    let mut kept = chat_id.clone();
    let mut saved = String::new();
    let mut save_due: Option<Instant> = None;
    let keeper = Keeper::start(opts.journal.clone(), cwd.display().to_string());
    keeper.send(Keep::Open {
        chat: kept.clone(),
        route: opts.default_route.clone(),
    });
    let found = {
        let (journal, dir, cwd) = (
            opts.journal.clone(),
            opts.sessions_dir.clone(),
            cwd.display().to_string(),
        );
        move || recover::interrupted(&journal, &dir, &cwd, SystemTime::now())
    };
    match &opts.start {
        Start::Fresh | Start::Pick => {
            launch(
                generation,
                chat_id.clone(),
                opts.initial.clone(),
                prep_tx.clone(),
            );
            if opts.start == Start::Pick {
                load_sessions(&opts, found.clone(), aux_tx.clone());
            } else if !opts.initial.auto {
                // Nobody is there to take an offer in auto mode.
                let (found, tx) = (found.clone(), aux_tx.clone());
                tokio::task::spawn_blocking(move || {
                    if let Some(it) = found().into_iter().next() {
                        let _ = tx.send(Msg::Offer(Box::new(it)));
                    }
                });
            }
        }
        start @ (Start::Newest | Start::Session(_)) => {
            let (start, found, tx) = (start.clone(), found.clone(), aux_tx.clone());
            let (dir, journal) = (opts.sessions_dir.clone(), opts.journal.clone());
            let auto = opts.initial.auto;
            tokio::task::spawn_blocking(move || {
                let _ = tx.send(match find_start(&start, &dir, &journal) {
                    Ok(mut si) => {
                        recover::mark(std::slice::from_mut(&mut si), &found());
                        Msg::OpenAtStart {
                            session: Box::new(si),
                            auto,
                        }
                    }
                    Err(why) => Msg::NothingToOpen(why),
                });
            });
        }
    }
    let reader_pause = ReaderPause::new();
    let mut keys = spawn_reader(reader_pause.clone());
    // The daemon knows the context the local server really serves, which a config often
    // leaves out: ask it off the loop and size local prompts to it.
    if let Some(backend) = opts.local_backend.clone() {
        let (socket, tx, repo) = (opts.socket.clone(), aux_tx.clone(), cwd.clone());
        tokio::spawn(async move {
            let _ = tx.send(Msg::LocalLimit(local_limit(socket, &backend, &repo).await));
        });
    }
    let mut engine: Option<Engine> = None;
    let mut guards: Vec<Box<dyn Guard>> = Vec::new();
    let mut term_sig = signal::listen(Kind::Terminate)?;
    let mut hup_sig = signal::listen(Kind::Hangup)?;
    // An external `kill -TSTP` would stop the chat with the terminal still raw; handled, it
    // suspends like Ctrl+Z.
    let mut job = JobSignals {
        tstp: signal::listen(Kind::Suspend)?,
        cont: signal::listen(Kind::Continue)?,
        int: signal::listen(Kind::Interrupt)?,
    };
    let mut urgent = false;
    let mut dirty = false;
    let mut quit = false;
    // The user asked to quit: the chat is over, and not offered again.
    let mut asked = false;

    // Every way out of the loop, an error included, restores the terminal and then stops
    // the engine and retires the launch tokens below.
    let outcome: anyhow::Result<()> = async {
        while !quit {
            let wait = if dirty {
                FRAME.saturating_sub(last_draw.elapsed())
            } else if state.logo_moving() {
                LOGO_TICK
            } else if state.animating() {
                TICK
            } else {
                Duration::from_secs(3600)
            };
            let wait = save_due.map_or(wait, |t| {
                wait.min(t.saturating_duration_since(Instant::now()))
            });
            let wait = state.loop_due_in(now()).map_or(wait, |d| wait.min(d));
            let mut effects = Vec::new();
            tokio::select! {
                k = keys.recv() => match k {
                    Some(Input::Term(e)) => if let Some(m) = to_msg(e) {
                        // Keys and clicks are judged against the time they arrived (the arming delay).
                        state.now_ms = now();
                        effects = update(&mut state, m);
                        dirty = true;
                        // What the user typed shows at once; only the stream waits for the frame.
                        urgent = true;
                    },
                    Some(Input::Closed) | None => quit = true,
                },
                m = aux_rx.recv() => if let Some(m) = m {
                    effects = update(&mut state, m);
                    dirty = true;
                },
                p = prep_rx.recv() => if let Some((g, chat, resume, r)) = p {
                    if superseded(g, generation) {
                        // A later switch superseded this launch.
                        if let Ok(l) = r {
                            l.guard.finish().await;
                        }
                        continue;
                    }
                    match r {
                        Ok(l) => {
                            // The previous launch's token and supervision end with it.
                            for old in guards.drain(..) {
                                tokio::spawn(old.finish());
                            }
                            let route = l.spec.route.clone();
                            // Only now: a launch that fails leaves the old conversation running.
                            if chat != kept {
                                keeper.send(Keep::Close { chat: std::mem::replace(&mut kept, chat.clone()) });
                                keeper.send(Keep::Open { chat: chat.clone(), route: route.clone() });
                                saved.clear();
                            }
                            let mut fresh = false;
                            match &engine {
                                None => {
                                    let journal = Journal::open(&opts.journal).or_else(|_| Journal::in_memory())?;
                                    let (handle, events) = turbid_engine::start(EngineConfig {
                                        spec: l.spec,
                                        chat: chat.clone(),
                                        journal,
                                        resume,
                                    });
                                    engine = Some(Engine { handle, events });
                                    fresh = true;
                                }
                                Some(e) => e.handle.relaunch(l.spec, resume, &chat),
                            }
                            guards.push(l.guard);
                            effects = update(&mut state, Msg::Attached { route, notes: l.notes });
                            if fresh {
                                // No earlier child: nothing old is left to drop.
                                let _ = update(&mut state, Msg::Engine(EngineEvent::Switched));
                            }
                        }
                        Err(e) => effects = update(&mut state, Msg::AttachFailed(e)),
                    }
                    dirty = true;
                },
                ev = next_engine(&mut engine) => {
                    match ev {
                        Some(e) => {
                            // A prompt is armed from when it arrived, not from the last frame.
                            state.now_ms = now();
                            effects = update(&mut state, Msg::Engine(e));
                        }
                        None => engine = None,
                    }
                    dirty = true;
                },
                _ = term_sig.recv() => quit = true,
                _ = hup_sig.recv() => quit = true,
                _ = job.tstp.recv() => effects = vec![Effect::Suspend],
                _ = job.int.recv() => quit = true,
                () = tokio::time::sleep(wait) => {
                    effects = update(&mut state, Msg::Tick(now()));
                    dirty = dirty || state.animating();
                },
            }
            // Effects can lead to more (an editor's answer updates the state).
            let mut pending: std::collections::VecDeque<Effect> = effects.into();
            while let Some(fx) = pending.pop_front() {
                let mut effects_after: Vec<Effect> = Vec::new();
                match fx {
                    Effect::Send(o) => {
                        if let Some(e) = &engine {
                            e.handle.send_user_as(&o.id, o.content, &o.text);
                        }
                    }
                    Effect::TakeBack(id) => {
                        if let Some(e) = &engine {
                            let rx = e.handle.withdraw(&id);
                            let tx = aux_tx.clone();
                            tokio::spawn(async move {
                                let taken = withdrawn(rx.await);
                                let _ = tx.send(Msg::TakenBack { id, taken });
                            });
                        } else {
                            effects_after.extend(update(
                                &mut state,
                                Msg::TakenBack {
                                    id,
                                    taken: Err("Claude Code is not running".to_owned()),
                                },
                            ));
                        }
                    }
                    Effect::Permission { request_id, answer } => {
                        if let Some(e) = &engine {
                            e.handle.answer_permission(&request_id, answer);
                        }
                    }
                    Effect::Control(c) => {
                        if let Some(e) = &engine {
                            drop(e.handle.request(c));
                        }
                    }
                    Effect::Rewind { user_message_id } => {
                        if let Some(e) = &engine {
                            let rx = e.handle.request(ControlOut::RewindFiles { user_message_id });
                            let tx = aux_tx.clone();
                            tokio::spawn(async move {
                                let _ = tx.send(rewound(rx.await));
                            });
                        } else {
                            effects_after.extend(update(
                                &mut state,
                                Msg::Rewound(Err("Claude Code is not running".to_owned())),
                            ));
                        }
                    }
                    Effect::AskContextUsage(epoch) => {
                        if let Some(e) = &engine {
                            // `full` counts like `/context` does; `summary` only estimates, and its
                            // total can be thousands of tokens off what `/context` says.
                            let rx = e.handle.request(ControlOut::GetContextUsage {
                                detail: Some("full".to_owned()),
                            });
                            let tx = aux_tx.clone();
                            let dump = layout_file(&opts.journal).with_file_name("context-usage.json");
                            tokio::spawn(async move {
                                let usage = rx.await.unwrap_or_else(|_| Err("no answer".to_owned()));
                                // The last answer, kept for a look when the meter and `/context`
                                // disagree (the grid is left out: it only repeats the rows).
                                if let Ok(v) = &usage {
                                    let mut v = v.clone();
                                    if let Some(o) = v.as_object_mut() {
                                        o.remove("gridRows");
                                    }
                                    let _ = write_private(&dump, &v.to_string());
                                }
                                let _ = tx.send(Msg::ContextUsage { epoch, usage });
                            });
                        }
                    }
                    Effect::Open(target) => match open_plan(&target, &cwd) {
                        OpenPlan::Url(url) => {
                            // On Windows not `start`: cmd would read the `&` of a URL.
                            let (opener, first): (&str, &[&str]) = if cfg!(windows) {
                                ("rundll32.exe", &["url.dll,FileProtocolHandler"])
                            } else if cfg!(target_os = "macos") {
                                ("open", &[])
                            } else {
                                ("xdg-open", &[])
                            };
                            let spawned = std::process::Command::new(opener)
                                .args(first)
                                .arg(&url)
                                .stdin(std::process::Stdio::null())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .spawn();
                            if let Err(e) = spawned {
                                effects_after
                                    .extend(update(&mut state, Msg::Notice(format!("{opener}: {e}"))));
                            }
                        }
                        OpenPlan::File(path, line) => {
                            let mut argv = editor_argv();
                            if let Some(n) = line
                                && argv.first().is_some_and(|p| takes_plus_line(p))
                            {
                                argv.push(format!("+{n}"));
                            }
                            if let Err(e) = hand_terminal(&reader_pause, &mut job, &argv, &path).await {
                                effects_after.extend(update(&mut state, Msg::Notice(e)));
                            }
                            term.redraw_all()?;
                            dirty = true;
                        }
                        OpenPlan::Missing(what) => {
                            effects_after.extend(update(
                                &mut state,
                                Msg::Notice(format!("{what} is not a file here")),
                            ));
                        }
                    },
                    Effect::Quit => {
                        quit = true;
                        asked = true;
                    }
                    Effect::SaveLayout {
                        side_width,
                        side_hidden,
                    } => {
                        if let Err(e) = save_layout(&layout_path, side_width, side_hidden) {
                            update(
                                &mut state,
                                Msg::Notice(format!("Panel width not saved: {e}")),
                            );
                        }
                    }
                    Effect::Manage => {
                        // The management screens take the terminal and the keys until closed.
                        let (btx, mut brx) = mpsc::channel(64);
                        let topts = turbid_tui::TuiOptions {
                            socket: opts.socket.clone(),
                            compact: None,
                            no_color: opts.no_color,
                            gates_events: opts
                                .journal
                                .parent()
                                .map(|d| d.join("gates/events.jsonl")),
                        };
                        let forward = async {
                            while let Some(Input::Term(e)) = keys.recv().await {
                                if btx.send(e).await.is_err() {
                                    break;
                                }
                            }
                        };
                        tokio::select! {
                            r = turbid_tui::embedded(&topts, &mut brx) => {
                                if let Err(e) = r {
                                    tracing::warn!("management screens: {e:#}");
                                }
                            }
                            () = forward => quit = true,
                        }
                        term.redraw_all()?;
                        dirty = true;
                    }
                    Effect::EditMemory(which) => {
                        let path = which.path(&cwd, &claude_config_dir());
                        if let Some(dir) = path.parent() {
                            let _ = std::fs::create_dir_all(dir);
                        }
                        let before = std::fs::read(&path).ok();
                        let r = hand_terminal(&reader_pause, &mut job, &editor_argv(), &path).await;
                        let after = std::fs::read(&path).ok();
                        let m = match r {
                            Err(e) => Msg::Notice(format!("/memory: {e}")),
                            Ok(_) if before != after => Msg::Info(format!(
                                "Saved {}. Claude Code reads memory files when it starts: /clear or a route switch picks it up.",
                                path.display()
                            )),
                            Ok(_) => Msg::Info(format!("{} unchanged", path.display())),
                        };
                        effects_after.extend(update(&mut state, m));
                        term.redraw_all()?;
                        dirty = true;
                    }
                    Effect::EditInput(text) => {
                        let m = match input_file() {
                            Err(e) => Msg::Notice(format!("Ctrl+G: {e}")),
                            Ok((path, f)) => {
                                let argv = editor_argv();
                                let m = edit_draft(&text, &path, f, || {
                                    hand_terminal(&reader_pause, &mut job, &argv, &path)
                                })
                                .await;
                                let _ = std::fs::remove_file(&path);
                                m
                            }
                        };
                        effects_after.extend(update(&mut state, m));
                        term.redraw_all()?;
                        dirty = true;
                    }
                    Effect::RunShell { epoch, cmd } => {
                        let tx = aux_tx.clone();
                        let dir = cwd.clone();
                        tokio::spawn(async move {
                            let (output, code) = run_shell(&cmd, &dir, Duration::from_secs(120)).await;
                            let _ = tx.send(Msg::ShellDone {
                                epoch,
                                cmd,
                                output,
                                code,
                            });
                        });
                    }
                    Effect::Export { path, markdown } => {
                        let target = path.map_or_else(
                            || {
                                let secs = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs())
                                    .unwrap_or_default();
                                cwd.join(format!("turbid-export-{secs}.md"))
                            },
                            |p| crate::parity::resolve_path(&cwd, platform::home_dir().as_deref(), &p),
                        );
                        let m = match crate::parity::write_new_private(&target, markdown.as_bytes()) {
                            Ok(()) => Msg::Info(format!(
                                "Exported to {} (readable by you only)",
                                target.display()
                            )),
                            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                                Msg::Notice(format!(
                                    "/export: {} already exists; give another file name",
                                    target.display()
                                ))
                            }
                            Err(e) => Msg::Notice(format!("/export: {}: {e}", target.display())),
                        };
                        effects_after.extend(update(&mut state, m));
                        dirty = true;
                    }
                    Effect::AutoReport { options, markdown } => {
                        let tx = aux_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = tx.send(match write_report(&options, markdown) {
                                Ok(p) => Msg::Info(format!("Auto mode report: {}", p.display())),
                                Err(e) => Msg::Notice(format!(
                                    "The auto mode report could not be written: {e}"
                                )),
                            });
                        });
                    }
                    Effect::LoadHooks => {
                        let read = |p: PathBuf| {
                            std::fs::read_to_string(p)
                                .ok()
                                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                        };
                        let files = vec![
                            (
                                "user".to_owned(),
                                read(claude_config_dir().join("settings.json")),
                            ),
                            (
                                "project".to_owned(),
                                read(cwd.join(".claude/settings.json")),
                            ),
                            (
                                "local".to_owned(),
                                read(cwd.join(".claude/settings.local.json")),
                            ),
                        ];
                        effects_after
                            .extend(update(&mut state, Msg::Info(crate::parity::hooks(&files))));
                        dirty = true;
                    }
                    Effect::Notify(text) => notify(&text),
                    Effect::Copy(text) => copy_to_clipboard(&text),
                    Effect::WriteTask(toml) => {
                        let m = match write_task(&cwd, &toml) {
                            Ok(path) => Msg::Info(format!(
                                "The gates hold this run to the plan's files and estimate ({})",
                                path.display()
                            )),
                            Err(e) => Msg::Notice(format!("could not write the task file: {e}")),
                        };
                        effects_after.extend(update(&mut state, m));
                        dirty = true;
                    }
                    Effect::AskLocal {
                        purpose,
                        system,
                        prompt,
                    } => {
                        let tx = aux_tx.clone();
                        let socket = opts.socket.clone();
                        let backend = opts.local_backend.clone();
                        let repo = Some(cwd.clone());
                        tokio::spawn(async move {
                            let result = crate::local::ask(
                                socket.clone(),
                                backend.clone(),
                                purpose,
                                &system,
                                prompt,
                                repo.clone(),
                            )
                            .await;
                            let _ = tx.send(Msg::LocalAnswer { purpose, result });
                            // The model is loaded now: its served window may be known where
                            // it was not at start-up.
                            if let (Some(b), Some(dir)) = (backend, repo) {
                                let _ = tx.send(Msg::LocalLimit(local_limit(socket, &b, &dir).await));
                            }
                        });
                    }
                    Effect::LoadDiff => {
                        let tx = aux_tx.clone();
                        let dir = cwd.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = tx.send(Msg::Diff(crate::panels::load_diff(&dir)));
                        });
                    }
                    Effect::LoadStats => {
                        let tx = aux_tx.clone();
                        let socket = opts.socket.clone();
                        let dir = opts.sessions_dir.clone();
                        let journal = opts.journal.clone();
                        tokio::spawn(async move {
                            let _ = tx.send(Msg::Stats(load_stats(socket, dir, journal).await));
                        });
                    }
                    Effect::Review { base } => {
                        let tx = aux_tx.clone();
                        let socket = opts.socket.clone();
                        let backend = opts.local_backend.clone();
                        let budget = state.local_budget;
                        let dir = cwd.clone();
                        tokio::spawn(async move {
                            let purpose = crate::local::Purpose::Review;
                            let d = dir.clone();
                            let b = base.clone();
                            let diff = tokio::task::spawn_blocking(move || {
                                crate::local::git_diff(&d, &b)
                            })
                            .await
                            .unwrap_or_else(|e| Err(format!("git diff failed: {e}")));
                            let result = match diff {
                                Ok(diff) => {
                                    crate::local::ask(
                                        socket,
                                        backend,
                                        purpose,
                                        crate::local::REVIEW_SYSTEM,
                                        crate::local::review_prompt(&diff, &base, budget),
                                        Some(dir),
                                    )
                                    .await
                                }
                                Err(e) => Err(e),
                            };
                            let _ = tx.send(Msg::LocalAnswer { purpose, result });
                        });
                    }
                    Effect::Rename { session, name } => {
                        let journal = opts.journal.clone();
                        tokio::task::spawn_blocking(move || {
                            match Journal::open(&journal).and_then(|j| j.set_name(&session, &name)) {
                                Ok(()) => {}
                                Err(e) => tracing::warn!(error = %e, "could not save the session name"),
                            }
                        });
                    }
                    Effect::Relaunch { request, new_chat } => {
                        next_launch(&mut chat_id, &mut generation, new_chat);
                        launch(generation, chat_id.clone(), request, prep_tx.clone());
                    }
                    Effect::Adopt { old, session, text } => {
                        saved.clone_from(&text);
                        keeper.send(Keep::Adopt {
                            old,
                            new: kept.clone(),
                            session,
                            text,
                        });
                    }
                    Effect::StartFresh => {
                        launch(
                            generation,
                            chat_id.clone(),
                            opts.initial.clone(),
                            prep_tx.clone(),
                        );
                    }
                    Effect::LoadSessions => {
                        load_sessions(&opts, found.clone(), aux_tx.clone());
                    }
                    Effect::LoadHistory(path) => {
                        let tx = aux_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = tx.send(Msg::History(crate::sessions::history(&path, 200)));
                        });
                    }
                    Effect::LoadFiles => {
                        let tx = aux_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            // Claude Code runs in this folder and resolves `@path` against it.
                            let files = std::env::current_dir()
                                .map(|d| crate::mentions::files(&d))
                                .unwrap_or_default();
                            let _ = tx.send(Msg::Files(files));
                        });
                    }
                    Effect::ReadClipboard => {
                        let tx = aux_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let r = crate::images::clipboard_png()
                                .map(|b| crate::images::block("image/png", &b))
                                .ok_or_else(|| {
                                    if cfg!(windows) {
                                        "No image on the clipboard"
                                    } else {
                                        "No image on the clipboard (needs wl-paste or xclip)"
                                    }
                                    .to_owned()
                                });
                            let _ = tx.send(Msg::ClipboardImage(r));
                        });
                    }
                    Effect::Suspend => {
                        restore();
                        if job_control() {
                            // Stop like any job; `fg` sends SIGCONT and the chat comes back. SIGSTOP,
                            // not SIGTSTP: this process handles SIGTSTP itself.
                            stop_self();
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_millis(300),
                                job.cont.recv(),
                            )
                            .await;
                        } else {
                            // An orphaned process group (`tmux new 'turbid run'`, `kitty turbid
                            // run`): nothing could ever continue a stopped chat.
                            update(&mut state, Msg::Notice(
                                "Not suspended: this terminal has no job control (nothing could resume the chat)".to_owned(),
                            ));
                        }
                        enter()?;
                        term.redraw_all()?;
                        dirty = true;
                    }
                }
                pending.extend(effects_after);
            }
            // Saved a second after it first changed: steady typing is saved too.
            if save_due.is_some_and(|t| t <= Instant::now()) {
                save_due = None;
                if let Some(text) = state.unsent_text()
                    && text != saved
                {
                    saved.clone_from(&text);
                    keeper.send(Keep::Draft {
                        chat: kept.clone(),
                        text,
                    });
                }
            } else if save_due.is_none() && state.unsent_text().is_some_and(|t| t != saved) {
                save_due = Some(Instant::now() + SAVE_AFTER);
            }
            if dirty && (urgent || last_draw.elapsed() >= FRAME) {
                state.now_ms = now();
                term.frame(&mut state)?;
                last_draw = Instant::now();
                dirty = false;
                urgent = false;
            }
        }
        Ok(())
    }
    .await;

    // The terminal first: nothing below may leave the user in raw mode.
    drop(term);
    // Before the wait below: a console that closes gives the chat a few seconds at most. A hangup
    // or a kill is not the user ending the chat (a terminal that crashes sends one too).
    if asked {
        keeper.send(Keep::Close { chat: kept });
    } else if let Some(text) = state.unsent_text() {
        keeper.send(Keep::Draft { chat: kept, text });
    }
    if let Some(mut e) = engine {
        e.handle.shutdown();
        let _ = tokio::time::timeout(EXIT_WAIT, async {
            while let Some(ev) = e.events.recv().await {
                if matches!(ev, EngineEvent::Exited) {
                    break;
                }
            }
        })
        .await;
    }
    for g in guards {
        g.finish().await;
    }
    keeper.finish();
    outcome
}

/// The session `--continue` or `--resume <id>` names, or why there is none.
fn find_start(
    start: &Start,
    dir: &std::path::Path,
    journal: &std::path::Path,
) -> Result<SessionInfo, String> {
    match start {
        Start::Session(id) => crate::sessions::one(dir, journal, id).ok_or_else(|| {
            format!(
                "Session {id} is not in this folder, so where it ran is not known. Starting a new session."
            )
        }),
        _ => crate::sessions::newest(dir, journal)
            .ok_or_else(|| "No earlier session in this folder. Starting a new one.".to_owned()),
    }
}

/// List the sessions for `/resume`, the interrupted ones marked.
fn load_sessions(
    opts: &ChatOptions,
    found: impl FnOnce() -> Vec<recover::Interrupted> + Send + 'static,
    tx: mpsc::UnboundedSender<Msg>,
) {
    let (dir, journal) = (opts.sessions_dir.clone(), opts.journal.clone());
    tokio::task::spawn_blocking(move || {
        let mut list = crate::sessions::list_with_journal(&dir, &journal);
        recover::mark(&mut list, &found());
        let _ = tx.send(Msg::Sessions(list));
    });
}

/// Where the chat remembers its layout: beside the journal.
pub fn layout_file(journal: &std::path::Path) -> PathBuf {
    journal
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("chat-layout.json")
}

/// The saved right column width and hidden flag, if the file is there and readable.
pub fn load_layout(path: &std::path::Path) -> Option<(usize, bool)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 4096 {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let w = usize::try_from(v.get("side_width")?.as_u64()?).ok()?;
    let hidden = v
        .get("side_hidden")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Some((w.clamp(crate::state::SIDE_MIN, 400), hidden))
}

/// Write the layout, readable by the user only, replacing the file in one rename.
pub fn save_layout(
    path: &std::path::Path,
    side_width: usize,
    side_hidden: bool,
) -> std::io::Result<()> {
    let body =
        serde_json::json!({"side_width": side_width, "side_hidden": side_hidden}).to_string();
    write_private(path, &body)
}

/// Write a file readable by the user only, replacing it in one rename.
fn write_private(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    turbid_core::fsutil::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(body.as_bytes())?;
    f.sync_all()?;
    turbid_core::fsutil::rename(&tmp, path)
}

/// The checked-out branch, read from `.git/HEAD` (a worktree's `.git` file is followed).
/// Only small regular files are read: a FIFO or a huge file in an untrusted folder must not
/// hang or bloat the start.
pub fn git_branch(dir: &std::path::Path) -> Option<String> {
    for d in dir.ancestors() {
        let git = d.join(".git");
        let head = if git.is_dir() {
            git.join("HEAD")
        } else if git.is_file() {
            let text = small_file(&git)?;
            let path = text.strip_prefix("gitdir:")?.trim();
            d.join(path).join("HEAD")
        } else {
            continue;
        };
        let text = small_file(&head)?;
        let text = text.trim();
        return match text.strip_prefix("ref: refs/heads/") {
            // A reftable repository keeps a placeholder here.
            Some(".invalid") => None,
            Some(b) => Some(b.to_owned()),
            None => Some(text.get(..7).unwrap_or(text).to_owned()),
        };
    }
    None
}

/// A regular file of at most 4 KiB, as text.
fn small_file(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    let meta = std::fs::metadata(path).ok()?;
    // Size 0 is how procfs and sysfs files look (and reading some of them blocks); a git
    // file is never empty.
    if !meta.is_file() || meta.len() == 0 || meta.len() > 4096 {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(4096)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stats_read_the_gate_events_beside_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("gates")).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        std::fs::write(
            dir.path().join("gates/events.jsonl"),
            format!(
                "{{\"time_ms\":{now},\"hook\":\"stop\",\"gate\":\"all\",\"result\":\"release\",\"first_try\":true}}\n"
            ),
        )
        .unwrap();
        let view = load_stats(
            dir.path().join("no-daemon.sock"),
            dir.path().join("sessions"),
            dir.path().join("chat.db"),
        )
        .await;
        let line = view.gates.expect("a gates line");
        assert!(
            line.contains("1 task") && line.contains("100% first try"),
            "{line}"
        );
    }

    /// Short turns can end in the same millisecond, each with a report of its own.
    #[test]
    fn reports_written_at_once_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let o = crate::state::AutoOptions {
            worktree: dir.path().join("gone"),
            branch: "turbid/x".into(),
            base: "abc".into(),
            limits: Default::default(),
            reports: dir.path().join("auto"),
        };
        std::thread::scope(|s| {
            let all: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        for _ in 0..20 {
                            write_report(&o, "# Report\n".into()).unwrap();
                        }
                    })
                })
                .collect();
            for t in all {
                t.join().unwrap();
            }
        });
        assert_eq!(std::fs::read_dir(&o.reports).unwrap().count(), 160);
    }

    #[test]
    fn the_task_file_goes_to_the_top_of_the_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("crates/x")).unwrap();
        let path = write_task(&repo.join("crates/x"), "files = [\"a\"]\n").unwrap();
        assert_eq!(path, repo.join(".turbid/task.toml"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "files = [\"a\"]\n");
        // Outside a git repo: the chat's own folder.
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            write_task(&plain, "x").unwrap(),
            plain.join(".turbid/task.toml")
        );
    }

    #[test]
    fn ctrl_g_keeps_the_input_unless_the_editor_saved_cleanly() {
        let err = || std::io::Error::other("disk full");
        let notice = |m: Msg| match m {
            Msg::Notice(n) => n,
            other => panic!("{other:?}"),
        };
        let n = notice(edited_input(Err(err()), Ok(true), Ok("x".into())));
        assert_eq!(
            n,
            "Ctrl+G: could not write the draft (disk full); the input is unchanged"
        );
        let n = notice(edited_input(Ok(()), Ok(false), Ok("x".into())));
        assert_eq!(
            n,
            "Ctrl+G: the editor exited with an error; the input is unchanged"
        );
        let n = notice(edited_input(Ok(()), Err("no vi".into()), Ok("x".into())));
        assert_eq!(n, "Ctrl+G: no vi");
        let n = notice(edited_input(Ok(()), Ok(true), Err(err())));
        assert_eq!(
            n,
            "Ctrl+G: could not read the draft back (disk full); the input is unchanged"
        );
        assert!(matches!(
            edited_input(Ok(()), Ok(true), Ok("new text\n\n".into())),
            Msg::Edited(t) if t == "new text"
        ));
    }

    /// The editor never opens on a draft that failed to write; on a good write it opens
    /// once and what it saved becomes the input.
    #[tokio::test]
    async fn ctrl_g_opens_the_editor_only_on_a_written_draft() {
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("draft");
        let opened = std::cell::Cell::new(0);
        let m = edit_draft("hi", &path, Full, || async {
            opened.set(opened.get() + 1);
            Ok(true)
        })
        .await;
        assert_eq!(opened.get(), 0, "the editor opened on a failed write");
        assert!(matches!(m, Msg::Notice(n) if n.contains("could not write the draft")));

        let f = std::fs::File::create(&path).unwrap();
        let m = edit_draft("hi", &path, f, || async {
            opened.set(opened.get() + 1);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "hi");
            std::fs::write(&path, "edited\n").unwrap();
            Ok(true)
        })
        .await;
        assert_eq!(opened.get(), 1);
        assert!(matches!(m, Msg::Edited(t) if t == "edited"));
    }

    #[test]
    fn a_rewind_answer_becomes_rewound_and_a_dropped_one_no_answer() {
        let ok: Result<Result<serde_json::Value, String>, ()> = Ok(Ok(serde_json::json!({})));
        assert!(matches!(rewound(ok), Msg::Rewound(Ok(()))));
        let refused: Result<Result<(), String>, ()> = Ok(Err("no checkpoint".to_owned()));
        assert!(matches!(rewound(refused), Msg::Rewound(Err(e)) if e == "no checkpoint"));
        let dropped: Result<Result<(), String>, ()> = Err(());
        assert!(matches!(rewound(dropped), Msg::Rewound(Err(e)) if e == "no answer"));
    }

    #[test]
    fn the_draft_goes_in_the_runtime_dir_when_there_is_one() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            input_dir(Some(dir.path().as_os_str().to_owned())),
            dir.path()
        );
        assert_eq!(input_dir(None), std::env::temp_dir());
        assert_eq!(input_dir(Some("".into())), std::env::temp_dir());
        assert_eq!(
            input_dir(Some(dir.path().join("missing").into_os_string())),
            std::env::temp_dir()
        );
    }

    #[test]
    fn a_path_with_line_and_column_opens_at_the_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn main() {}").unwrap();
        let want = OpenPlan::File(dir.path().join("src/a.rs"), Some(12));
        assert_eq!(open_plan("src/a.rs:12:5", dir.path()), want);
        assert_eq!(open_plan("src/a.rs:12", dir.path()), want);
        assert_eq!(
            open_plan("src/a.rs", dir.path()),
            OpenPlan::File(dir.path().join("src/a.rs"), None)
        );
    }

    #[test]
    fn small_file_refuses_empty_and_proc_files() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("empty");
        std::fs::write(&f, "").unwrap();
        assert_eq!(small_file(&f), None);
        #[cfg(target_os = "linux")]
        assert_eq!(small_file(std::path::Path::new("/proc/self/status")), None);
    }

    #[test]
    fn stat_lines_with_odd_command_names_parse() {
        let p = proc_stat("42 (we ird) name)) S 7 42 3 34816 42 0").unwrap();
        assert_eq!(
            p,
            Proc {
                pid: 42,
                ppid: 7,
                pgrp: 42,
                sid: 3
            }
        );
        assert_eq!(proc_stat("garbage"), None);
    }

    #[test]
    fn a_job_is_resumable_and_an_orphaned_group_is_not() {
        let p = |pid, ppid, pgrp, sid| Proc {
            pid,
            ppid,
            pgrp,
            sid,
        };
        // bash (10, its own group) runs the chat (20) as a job.
        let shell = [p(10, 1, 10, 10), p(20, 10, 20, 10)];
        assert!(resumable(20, 10, &shell));
        // Through a wrapper in the same job: `sh -c 'turbid run'` (20) -> chat (21).
        let wrapped = [p(10, 1, 10, 10), p(21, 20, 20, 10), p(20, 10, 20, 10)];
        assert!(resumable(20, 10, &wrapped));
        // `tmux new 'turbid run'`: the chat leads its own session; its parent is elsewhere.
        let orphan = [p(5, 1, 5, 5), p(30, 5, 30, 30)];
        assert!(!resumable(30, 30, &orphan));
        // Parent in the same group only.
        assert!(!resumable(20, 10, &[p(20, 1, 20, 10), p(21, 20, 20, 10)]));
    }

    #[test]
    fn a_new_chat_gets_a_new_id_and_every_launch_a_new_generation() {
        let mut id = "old".to_owned();
        let mut g = 0;
        next_launch(&mut id, &mut g, false);
        assert_eq!((id.as_str(), g), ("old", 1));
        next_launch(&mut id, &mut g, true);
        assert_ne!(id, "old");
        assert_eq!(g, 2);
        assert!(superseded(1, g));
        assert!(!superseded(2, g));
    }

    /// A mark before the text would be pasted with it, and a shell then finds no such command.
    /// Written to a file here, so the test leaves the clipboard alone.
    #[cfg(windows)]
    #[test]
    fn copied_text_arrives_whole_and_without_a_mark() {
        let dir = tempfile::tempdir().unwrap();
        for (i, text) in ["git status", "ação →\r\nls", "你好"].iter().enumerate() {
            let file = dir.path().join(i.to_string());
            let sink = format!("[System.IO.File]::WriteAllText('{}', $t)", file.display());
            assert!(
                powershell_with(&sink, text)
                    .unwrap()
                    .wait()
                    .unwrap()
                    .success()
            );
            assert_eq!(std::fs::read(&file).unwrap(), text.as_bytes(), "{text}");
        }
    }
}
