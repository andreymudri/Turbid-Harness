//! The full-screen TUI (ADR-008, ADR-022). Plan task T10.
//!
//! [`app`] holds the state and key handling, [`view`] draws it, [`theme`] owns the colours.
//! [`run`] is the only part that touches the terminal or the daemon. The M2 and M3 methods
//! (scorecards, probes, proposals, incidents, shadow runs) go through [`rpc`], a small
//! raw-socket client that speaks the control protocol's JSON lines with the `protocol` types.

pub mod app;
pub mod theme;
pub mod view;

use app::{Action, App};
use crossterm::event::Event as TermEvent;
use crossterm::{cursor, execute, terminal};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use serde::de::DeserializeOwned;
use std::io::{Stdout, stdout};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;
use turbid_core::client::{ControlClient, OPEN_TIMEOUT, REPLY_TIMEOUT};
use turbid_core::incident::{Incident, IncidentState};
use turbid_core::probe::Scorecard;
use turbid_core::protocol::{
    Event, Hello, Method, PROTOCOL_VERSION, RpcRequest, RpcResponse, ServerMessage, ShadowRun,
};
use turbid_core::tuner::Proposal;
use turbid_core::types::Target;

pub struct TuiOptions {
    pub socket: PathBuf,
    /// Force the compact 80x24 layout; `None` picks by terminal size.
    pub compact: Option<bool>,
    /// Honour `NO_COLOR` (set by the caller from the environment).
    pub no_color: bool,
    /// The quality gates' events file, for the Overview's gates line.
    pub gates_events: Option<PathBuf>,
}

/// Below this size the compact layout is used.
pub const COMPACT_BELOW: (u16, u16) = (100, 30);

const TICK: Duration = Duration::from_secs(1);
const RECONNECT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const RECENT: u32 = 200;
const CLIENT_NAME: &str = "turbid-tui";

/// Run until the user quits. Shows onboarding when no daemon answers on `socket`.
pub async fn run(opts: TuiOptions) -> anyhow::Result<()> {
    let mut app = new_app(&opts).await;
    let mut session = TerminalSession::enter()?;
    let mut input = spawn_input_reader();
    let result = event_loop(&mut session.terminal, &mut app, &opts, &mut input).await;
    drop(session);
    result
}

/// The management screens inside another full-screen program (the chat's F2): drawn on its
/// terminal, fed its key events, until the user quits them (q, Ctrl+C or F2). The terminal is
/// left as it was found: raw mode and the alternate screen stay on.
pub async fn embedded(
    opts: &TuiOptions,
    input: &mut mpsc::Receiver<TermEvent>,
) -> anyhow::Result<()> {
    let mut app = new_app(opts).await;
    // A fresh terminal on a cleared screen. Not `Terminal::clear`: it asks the terminal for the
    // cursor position, and the host's key reader would swallow the answer.
    crossterm::execute!(
        std::io::stdout(),
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
    )?;
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    event_loop(&mut terminal, &mut app, opts, input).await
}

async fn new_app(opts: &TuiOptions) -> App {
    let mut app = App::new(opts.no_color);
    app.gates_events = opts.gates_events.clone();
    app.socket = opts.socket.display().to_string();
    app.utc_offset_s = local_utc_offset().await;
    app.config_present = turbid_core::paths::Paths::resolve()
        .ok()
        .map(|p| p.user_config().is_file());
    app.set_day_start(day_start_ms(now_ms(), app.utc_offset_s));
    app.now_ms = now_ms();
    load_plugins(&mut app);
    app
}

/// Whether the compact layout applies at this terminal size, unless forced.
pub fn use_compact(forced: Option<bool>, width: u16, height: u16) -> bool {
    forced.unwrap_or(width < COMPACT_BELOW.0 || height < COMPACT_BELOW.1)
}

struct Connection {
    client: ControlClient,
    events: mpsc::Receiver<Event>,
}

/// The answer of an RPC that ran in the background so the screen kept drawing.
enum Done {
    Probed(Target, Result<Scorecard, String>),
    Decided {
        id: String,
        approve: bool,
        result: Result<Proposal, String>,
    },
    Dismissed {
        id: String,
        result: Result<Incident, String>,
    },
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    opts: &TuiOptions,
    input: &mut mpsc::Receiver<TermEvent>,
) -> anyhow::Result<()> {
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let mut tick = tokio::time::interval(TICK);
    let mut retry = tokio::time::interval(RECONNECT);
    let mut conn = connect(&opts.socket, app).await;
    let (done_tx, mut done_rx) = mpsc::channel::<Done>(16);

    loop {
        let size = terminal.size()?;
        app.compact = use_compact(opts.compact, size.width, size.height);
        terminal.draw(|frame| view::draw(frame, app))?;

        tokio::select! {
            input_event = input.recv() => {
                let Some(input_event) = input_event else { break };
                if let TermEvent::Key(key) = input_event {
                    match app.on_key(key) {
                        Action::Quit => break,
                        Action::None => {}
                        Action::SetPlugin { list, name, present } => {
                            set_plugin(app, list, &name, present);
                        }
                        Action::Refresh => {
                            load_plugins(app);
                            match &conn {
                                Some(c) => refresh(c, app, true).await,
                                None => conn = connect(&opts.socket, app).await,
                            }
                        }
                        action @ (Action::Pause | Action::Resume) => {
                            set_local_agents(conn.as_ref(), app, &action).await;
                        }
                        Action::Probe(target) => {
                            if conn.is_some()
                                && let Some(method) = method_for(&Action::Probe(target.clone()))
                            {
                                app.probe_started(target.clone());
                                let socket = opts.socket.clone();
                                let tx = done_tx.clone();
                                tokio::spawn(async move {
                                    let result = rpc(&socket, method)
                                        .await
                                        .map_err(|e| format!("{e:#}"));
                                    let _ = tx.send(Done::Probed(target, result)).await;
                                });
                            }
                        }
                        action @ Action::DecideProposal { .. } => {
                            if conn.is_some()
                                && let Some(method) = method_for(&action)
                                && let Action::DecideProposal { id, approve } = action
                            {
                                let socket = opts.socket.clone();
                                let tx = done_tx.clone();
                                tokio::spawn(async move {
                                    let result = rpc(&socket, method).await.map_err(|e| format!("{e:#}"));
                                    let _ = tx.send(Done::Decided { id, approve, result }).await;
                                });
                            }
                        }
                        action @ Action::DismissIncident(_) => {
                            if conn.is_some()
                                && let Some(method) = method_for(&action)
                                && let Action::DismissIncident(id) = action
                            {
                                let socket = opts.socket.clone();
                                let tx = done_tx.clone();
                                tokio::spawn(async move {
                                    let result = rpc(&socket, method).await.map_err(|e| format!("{e:#}"));
                                    let _ = tx.send(Done::Dismissed { id, result }).await;
                                });
                            }
                        }
                    }
                }
            }
            Some(done) = done_rx.recv() => apply_done(app, done),
            event = next_event(&mut conn) => match event {
                Some(event) => {
                    let changed = matches!(event, Event::ConfigChanged);
                    app.on_event(event);
                    if changed && let Some(c) = &conn {
                        refresh(c, app, false).await;
                    }
                }
                None => {
                    conn = None;
                    app.set_status(None);
                }
            },
            _ = tick.tick() => {
                app.now_ms = now_ms();
                app.set_day_start(day_start_ms(now_ms(), app.utc_offset_s));
                if let Some(c) = &conn
                    && let Err(_e) = c.client.status().await.map(|s| app.set_status(Some(s)))
                {
                    conn = None;
                    app.set_status(None);
                }
            }
            _ = retry.tick(), if conn.is_none() => {
                conn = connect(&opts.socket, app).await;
            }
            _ = sigterm.recv() => break,
            _ = sighup.recv() => break,
        }
    }
    Ok(())
}

async fn next_event(conn: &mut Option<Connection>) -> Option<Event> {
    match conn {
        Some(c) => c.events.recv().await,
        None => std::future::pending().await,
    }
}

/// Connect, subscribe, then load status and recent traces. `None` (and onboarding) when no
/// daemon answers; the caller retries every [`RECONNECT`].
async fn connect(socket: &std::path::Path, app: &mut App) -> Option<Connection> {
    let attempt = async {
        let client = ControlClient::connect(socket.to_path_buf(), CLIENT_NAME).await?;
        // Subscribe first so no trace falls between the snapshot and the stream; the app
        // drops the duplicates.
        let events = client.subscribe().await?;
        let status = client.status().await?;
        let traces = client.recent_traces(RECENT).await?;
        anyhow::Ok((Connection { client, events }, status, traces))
    };
    match tokio::time::timeout(CONNECT_TIMEOUT, attempt).await {
        Ok(Ok((conn, status, traces))) => {
            app.set_status(Some(status));
            app.set_traces(traces);
            load_probes_and_proposals(socket, app).await;
            Some(conn)
        }
        _ => {
            app.set_status(None);
            None
        }
    }
}

/// Today's gates line from the events file (none without events today).
fn load_gates(app: &mut App) {
    let since = u64::try_from(app.day_start_ms).unwrap_or(0);
    app.gates = app
        .gates_events
        .as_ref()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .map(|text| turbid_core::gates::events::summary(&text, since))
        .filter(|s| s.events > 0)
        .map(|s| {
            let pct = (s.first_try * 100).checked_div(s.tasks).unwrap_or(0);
            format!("{} · {pct}% first try", s.tasks)
        });
}

async fn refresh(conn: &Connection, app: &mut App, with_traces: bool) {
    load_gates(app);
    match conn.client.status().await {
        Ok(status) => app.set_status(Some(status)),
        Err(e) => {
            app.error = Some(format!(
                "could not refresh the status: {e}; press r to retry"
            ))
        }
    }
    if with_traces {
        match conn.client.recent_traces(RECENT).await {
            Ok(traces) => app.set_traces(traces),
            Err(e) => {
                app.error = Some(format!(
                    "could not load recent requests: {e}; press r to retry"
                ))
            }
        }
        load_probes_and_proposals(&conn.client.socket, app).await;
    }
}

/// Scorecards, proposals, incidents and shadow runs. A daemon older than M2 (or M3, for
/// the last two) does not answer these, and that is not an error worth a red line: the
/// screens stay empty.
async fn load_probes_and_proposals(socket: &Path, app: &mut App) {
    let rpcs = async {
        let cards = rpc::<Vec<Scorecard>>(socket, Method::Scorecards).await;
        let proposals = rpc::<Vec<Proposal>>(socket, Method::Proposals).await;
        let incidents = rpc::<Vec<Incident>>(socket, Method::Incidents { state: None }).await;
        let shadows = rpc::<Vec<ShadowRun>>(socket, Method::ShadowRuns).await;
        (cards, proposals, incidents, shadows)
    };
    if let Ok((cards, proposals, incidents, shadows)) =
        tokio::time::timeout(CONNECT_TIMEOUT, rpcs).await
    {
        if let Ok(cards) = cards {
            app.set_scorecards(cards);
        }
        if let Ok(proposals) = proposals {
            app.set_proposals(proposals);
        }
        if let Ok(incidents) = incidents {
            app.set_incidents(incidents);
        }
        if let Ok(shadows) = shadows {
            app.set_shadow_runs(shadows);
        }
    }
}

fn apply_done(app: &mut App, done: Done) {
    match done {
        Done::Probed(_, Ok(card)) => app.upsert_scorecard(card),
        Done::Probed(target, Err(e)) => app.probe_failed(&target, e),
        Done::Decided {
            result: Ok(proposal),
            ..
        } => {
            app.error = None;
            app.upsert_proposal(proposal);
        }
        Done::Decided {
            id,
            approve,
            result: Err(e),
        } => {
            let verb = if approve { "approve" } else { "reject" };
            app.error = Some(format!("could not {verb} proposal {id}: {e}"));
        }
        Done::Dismissed {
            result: Ok(incident),
            ..
        } => {
            app.error = None;
            app.upsert_incident(incident);
        }
        Done::Dismissed { id, result: Err(e) } => {
            app.error = Some(format!("could not dismiss incident {id}: {e}"));
        }
    }
}

/// One control-protocol call on its own connection: `hello`, then `method`, then the
/// response carrying its id (events and other lines are skipped). An RPC error becomes an
/// `Err` with the daemon's message. Connecting and `hello` must finish within
/// [`OPEN_TIMEOUT`], and the reply within [`REPLY_TIMEOUT`] unless `method` runs a model
/// (`probe`).
async fn rpc<T: DeserializeOwned>(socket: &Path, method: Method) -> anyhow::Result<T> {
    let reply_limit = (!matches!(method, Method::Probe { .. })).then_some(REPLY_TIMEOUT);
    let silent = |limit: std::time::Duration| {
        anyhow::anyhow!(
            "the turbid daemon on {} did not answer within {} s; it may be stuck: restart it with `turbid stop` and `turbid daemon`",
            socket.display(),
            limit.as_secs()
        )
    };
    let opened = tokio::time::timeout(OPEN_TIMEOUT, async {
        check_socket_owner(socket)?;
        let stream = tokio::net::UnixStream::connect(socket).await.map_err(|_| {
            anyhow::anyhow!(
                "no turbid daemon on {}; start one with `turbid daemon` or `turbid run`",
                socket.display()
            )
        })?;
        let (read, write) = stream.into_split();
        anyhow::Ok((BufReader::new(read).lines(), write))
    })
    .await
    .map_err(|_| silent(OPEN_TIMEOUT))??;
    let (mut lines, mut write) = opened;
    let hello = Method::Hello {
        client: CLIENT_NAME.to_owned(),
        protocol: PROTOCOL_VERSION,
    };
    let mut answers = Vec::with_capacity(2);
    for (id, method) in [(1, hello), (2, method)] {
        let mut line = serde_json::to_string(&RpcRequest { id, method })?;
        line.push('\n');
        write.write_all(line.as_bytes()).await?;
        let limit = if id == 1 {
            Some(OPEN_TIMEOUT)
        } else {
            reply_limit
        };
        let answer = async {
            loop {
                let line = lines.next_line().await?.ok_or_else(|| {
                    anyhow::anyhow!("the turbid daemon hung up; check that it is still running")
                })?;
                let Ok(ServerMessage::Response(RpcResponse {
                    id: got,
                    result,
                    error,
                })) = serde_json::from_str::<ServerMessage>(&line)
                else {
                    continue;
                };
                if got != id {
                    continue;
                }
                if let Some(e) = error {
                    anyhow::bail!(e.message);
                }
                return Ok(result.unwrap_or(serde_json::Value::Null));
            }
        };
        let answer = match limit {
            Some(limit) => tokio::time::timeout(limit, answer)
                .await
                .map_err(|_| silent(limit))??,
            None => answer.await?,
        };
        answers.push(answer);
        if id == 1 {
            let hello: Hello = serde_json::from_value(answers[0].clone())?;
            if hello.protocol != PROTOCOL_VERSION {
                anyhow::bail!(
                    "daemon speaks protocol {}, this turbid speaks {PROTOCOL_VERSION}; restart the daemon",
                    hello.protocol
                );
            }
        }
    }
    let result = answers.pop().unwrap_or(serde_json::Value::Null);
    serde_json::from_value(result).map_err(|e| {
        anyhow::anyhow!(
            "the daemon's reply did not match this turbid's protocol ({e}); restart the daemon"
        )
    })
}

/// Refuse a socket another user owns (compared with the owner of `$HOME`): talking to it
/// would hand them every request.
fn check_socket_owner(socket: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = std::fs::metadata(socket) else {
        return Ok(());
    };
    let me = std::env::var_os("HOME")
        .and_then(|h| std::fs::metadata(h).ok())
        .map(|m| m.uid());
    match me {
        Some(me) if me != meta.uid() => anyhow::bail!(
            "the socket {} belongs to another user (uid {}); refusing to connect",
            socket.display(),
            meta.uid()
        ),
        _ => Ok(()),
    }
}

/// Reads the Claude Code plugins from disk and `[claude_plugins]` from the user config
/// (the file the Plugins screen writes), plus the smallest configured local window.
pub fn load_plugins(app: &mut App) {
    let Some(home) = turbid_core::claude_plugins::claude_home() else {
        return;
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let inv = turbid_core::claude_plugins::discover(&home, &cwd);
    // The same layers `turbid run` reads: the user file, then a trusted repo file.
    let config = match effective_config(&cwd) {
        Ok(r) => r.config,
        Err(e) => {
            app.error = Some(format!("could not read the config: {e:#}"));
            turbid_core::config::Config::default()
        }
    };
    app.local_window = config
        .backends
        .values()
        .filter(|b| b.enabled)
        .filter_map(|b| b.context)
        .min();
    app.set_plugins(inv, config.claude_plugins);
}

/// The user file and the repo file found from `cwd`, the latter only when trusted.
fn effective_config(cwd: &std::path::Path) -> anyhow::Result<turbid_core::config::Resolved> {
    let paths = turbid_core::paths::Paths::resolve()?;
    let repo_trusted = match turbid_core::config::find_repo_file(cwd) {
        Some(file) => {
            turbid_core::trust::TrustStore::new(&paths.trust_store()).is_trusted(&file)?
        }
        None => false,
    };
    turbid_core::config::load(&turbid_core::config::Sources {
        user_file: Some(paths.user_config()),
        start_dir: Some(cwd.to_path_buf()),
        live: Default::default(),
        repo_trusted,
    })
}

/// `l`, `c` or `m` on the Plugins screen: writes the user config, then reads it back and
/// says so when a repo file keeps the old state.
fn set_plugin(
    app: &mut App,
    list: turbid_core::claude_plugins::PluginList,
    id: &str,
    present: bool,
) {
    let Some(p) = app.plugins.find(id).cloned() else {
        return;
    };
    let inv = app.plugins.clone();
    let result = turbid_core::paths::Paths::resolve().and_then(|paths| {
        turbid_core::claude_plugins::set_in_config(&paths.user_config(), list, &p, present, &inv)
    });
    match result {
        Ok(_) => {
            load_plugins(app);
            let cwd = std::env::current_dir().unwrap_or_default();
            if let Ok(r) = effective_config(&cwd)
                && let Some(why) =
                    turbid_core::claude_plugins::shadowed(&r, list, &p, present, &app.plugins)
            {
                app.error = Some(format!("saved, but {why}"));
            }
        }
        Err(e) => app.error = Some(format!("could not save the plugin setting: {e:#}")),
    }
}

/// The RPC an action sends to the daemon, if any.
pub fn method_for(action: &Action) -> Option<Method> {
    match action {
        Action::None | Action::Quit | Action::Refresh | Action::SetPlugin { .. } => None,
        Action::Pause | Action::Resume => Some(Method::SetLive {
            key: "features.local_agents".to_owned(),
            value: serde_json::Value::Bool(matches!(action, Action::Resume)),
        }),
        Action::Probe(target) => Some(Method::Probe {
            target: target.clone(),
        }),
        Action::DecideProposal { id, approve } => Some(Method::DecideProposal {
            id: id.clone(),
            approve: *approve,
        }),
        Action::DismissIncident(id) => Some(Method::SetIncidentState {
            id: id.clone(),
            state: IncidentState::Dismissed,
        }),
    }
}

/// [`Action::Pause`] or [`Action::Resume`]: sets `features.local_agents` live.
async fn set_local_agents(conn: Option<&Connection>, app: &mut App, action: &Action) {
    let Some(conn) = conn else { return };
    let Some(Method::SetLive { key, value }) = method_for(action) else {
        return;
    };
    let verb = if matches!(action, Action::Resume) {
        "resume"
    } else {
        "pause"
    };
    match conn.client.set_live(&key, value).await {
        Ok(()) => {
            app.error = None;
            refresh(conn, app, false).await;
        }
        Err(e) => {
            app.error = Some(format!(
                "could not {verb} local work: {e}; press r to retry"
            ))
        }
    }
}

/// Reads terminal input on a thread (crossterm's reader blocks) and forwards it.
fn spawn_input_reader() -> mpsc::Receiver<TermEvent> {
    let (tx, rx) = mpsc::channel(64);
    std::thread::spawn(move || {
        while !tx.is_closed() {
            match crossterm::event::poll(Duration::from_millis(200)) {
                Ok(true) => match crossterm::event::read() {
                    Ok(event) => {
                        if tx.blocking_send(event).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });
    rx
}

type PanicHook = Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

/// Raw mode plus the alternate screen, undone on drop and on panic.
struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    previous_hook: PanicHook,
}

impl TerminalSession {
    fn enter() -> anyhow::Result<Self> {
        let previous_hook: PanicHook = Arc::from(std::panic::take_hook());
        let chained = Arc::clone(&previous_hook);
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            chained(info);
        }));
        let setup = || -> anyhow::Result<Terminal<CrosstermBackend<Stdout>>> {
            terminal::enable_raw_mode()?;
            execute!(stdout(), terminal::EnterAlternateScreen, cursor::Hide)?;
            Ok(Terminal::new(CrosstermBackend::new(stdout()))?)
        };
        match setup() {
            Ok(terminal) => Ok(Self {
                terminal,
                previous_hook,
            }),
            Err(e) => {
                restore_terminal();
                let hook = Arc::clone(&previous_hook);
                std::panic::set_hook(Box::new(move |info| hook(info)));
                Err(anyhow::anyhow!(
                    "could not open the terminal UI: {e}; run turbid in an interactive terminal"
                ))
            }
        }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        restore_terminal();
        let hook = Arc::clone(&self.previous_hook);
        std::panic::set_hook(Box::new(move |info| hook(info)));
    }
}

fn restore_terminal() {
    let _ = terminal::disable_raw_mode();
    let _ = execute!(stdout(), terminal::LeaveAlternateScreen, cursor::Show);
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Unix ms of the most recent local midnight.
pub fn day_start_ms(now_ms: i64, utc_offset_s: i32) -> i64 {
    let local_s = now_ms.div_euclid(1000) + i64::from(utc_offset_s);
    (local_s - local_s.rem_euclid(86_400) - i64::from(utc_offset_s)) * 1000
}

/// The local UTC offset from `date +%z`; 0 (UTC) when that fails.
pub async fn local_utc_offset() -> i32 {
    let output = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::process::Command::new("date").arg("+%z").output(),
    )
    .await;
    match output {
        Ok(Ok(out)) if out.status.success() => {
            parse_utc_offset(&String::from_utf8_lossy(&out.stdout)).unwrap_or(0)
        }
        _ => 0,
    }
}

/// Parse `+hhmm` / `-hhmm` into seconds.
pub fn parse_utc_offset(s: &str) -> Option<i32> {
    let s = s.trim();
    let (sign, digits) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = digits[..2].parse().ok()?;
    let minutes: i32 = digits[2..].parse().ok()?;
    Some(sign * (hours * 3600 + minutes * 60))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_parse() {
        assert_eq!(parse_utc_offset("+0000\n"), Some(0));
        assert_eq!(parse_utc_offset("-0300"), Some(-10_800));
        assert_eq!(parse_utc_offset("+0530"), Some(19_800));
        assert_eq!(parse_utc_offset("UTC"), None);
        assert_eq!(parse_utc_offset("+05"), None);
    }

    #[test]
    fn todays_gates_come_from_the_events_file() {
        let dir = std::env::temp_dir().join(format!("turbid-tui-gates-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("events.jsonl");
        std::fs::write(
            &file,
            "{\"time_ms\":5,\"hook\":\"stop\",\"gate\":\"all\",\"result\":\"release\",\"first_try\":true}\n\
             {\"time_ms\":20,\"hook\":\"stop\",\"gate\":\"all\",\"result\":\"release\",\"first_try\":true}\n\
             {\"time_ms\":30,\"hook\":\"stop\",\"gate\":\"all\",\"result\":\"release\",\"first_try\":false}\n",
        )
        .unwrap();
        let mut app = App::new(true);
        app.day_start_ms = 10;
        app.gates_events = Some(file);
        load_gates(&mut app);
        // The release before the day started does not count.
        assert_eq!(app.gates.as_deref(), Some("2 · 50% first try"));
        // No events today, or no file: no line.
        app.day_start_ms = 100;
        load_gates(&mut app);
        assert_eq!(app.gates, None);
        app.gates_events = Some(dir.join("missing.jsonl"));
        load_gates(&mut app);
        assert_eq!(app.gates, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn day_start_is_local_midnight() {
        // 2026-12-10 20:40:00 UTC.
        let now = 1_796_935_200_000;
        assert_eq!(day_start_ms(now, 0), 1_796_860_800_000);
        // At UTC-3 it is 17:40 on the same local day, which began at 03:00 UTC.
        assert_eq!(day_start_ms(now, -10_800), 1_796_860_800_000 + 10_800_000);
        // At UTC+5 it is 01:40 on the 11th, which began at 19:00 UTC on the 10th.
        assert_eq!(day_start_ms(now, 18_000), 1_796_860_800_000 + 68_400_000);
    }

    /// A one-connection fake daemon: answers `hello`, then sends an event and `reply` for the
    /// second request, and returns the request lines it read.
    async fn fake_daemon(
        reply: serde_json::Value,
    ) -> (PathBuf, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let socket = std::env::temp_dir().join(format!(
            "turbid-tui-rpc-{}-{}.sock",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            let mut seen = Vec::new();
            let hello: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            seen.push(hello);
            w.write_all(b"{\"id\":1,\"result\":{\"daemon_version\":\"0.2.0\",\"protocol\":1}}\n")
                .await
                .unwrap();
            let req: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            seen.push(req);
            w.write_all(b"{\"event\":{\"kind\":\"config_changed\"}}\n")
                .await
                .unwrap();
            let mut line = serde_json::to_string(&reply).unwrap();
            line.push('\n');
            w.write_all(line.as_bytes()).await.unwrap();
            seen
        });
        (socket, handle)
    }

    #[tokio::test]
    async fn rpc_says_hello_then_returns_the_matching_result() {
        let card = serde_json::json!({
            "target": "local:qwen8b",
            "model": null,
            "ts_ms": 5,
            "results": [],
            "passed_classes": ["auxiliary"]
        });
        let (socket, daemon) = fake_daemon(serde_json::json!({"id": 2, "result": card})).await;
        let target: Target = "local:qwen8b".parse().unwrap();
        let got: Scorecard = rpc(
            &socket,
            Method::Probe {
                target: target.clone(),
            },
        )
        .await
        .unwrap();
        assert_eq!(got.target, target);
        assert_eq!(got.ts_ms, 5);
        let seen = daemon.await.unwrap();
        assert_eq!(seen[0]["method"]["method"], "hello");
        assert_eq!(seen[0]["method"]["params"]["client"], "turbid-tui");
        assert_eq!(seen[1]["id"], 2);
        assert_eq!(seen[1]["method"]["method"], "probe");
        assert_eq!(seen[1]["method"]["params"]["target"], "local:qwen8b");
        let _ = std::fs::remove_file(socket);
    }

    #[tokio::test]
    async fn rpc_errors_carry_the_daemons_message() {
        let (socket, daemon) = fake_daemon(serde_json::json!({
            "id": 2,
            "error": {"code": "bad_request", "message": "proposal p-1 is stale"}
        }))
        .await;
        let e = rpc::<Proposal>(
            &socket,
            Method::DecideProposal {
                id: "p-1".into(),
                approve: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(e.to_string(), "proposal p-1 is stale");
        let seen = daemon.await.unwrap();
        assert_eq!(seen[1]["method"]["method"], "decide_proposal");
        assert_eq!(
            seen[1]["method"]["params"],
            serde_json::json!({"id": "p-1", "approve": true})
        );
        let _ = std::fs::remove_file(socket);
    }

    #[tokio::test]
    async fn rpc_to_a_daemon_that_never_answers_times_out() {
        let socket =
            std::env::temp_dir().join(format!("turbid-tui-mute-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let started = std::time::Instant::now();
        let e = rpc::<Vec<Scorecard>>(&socket, Method::Scorecards)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("did not answer"), "{e}");
        assert!(started.elapsed() < OPEN_TIMEOUT + std::time::Duration::from_secs(2));
        let _ = std::fs::remove_file(socket);
    }

    #[tokio::test]
    async fn rpc_without_a_daemon_says_how_to_start_one() {
        let e = rpc::<Vec<Scorecard>>(Path::new("/nonexistent/turbid.sock"), Method::Scorecards)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("turbid daemon"), "{e}");
    }

    #[test]
    fn actions_map_to_the_right_rpc() {
        let json = |a: Action| method_for(&a).map(|m| serde_json::to_value(m).unwrap());
        assert_eq!(
            json(Action::DecideProposal {
                id: "p-1".into(),
                approve: true
            }),
            Some(serde_json::json!({
                "method": "decide_proposal",
                "params": {"id": "p-1", "approve": true}
            }))
        );
        assert_eq!(
            json(Action::DecideProposal {
                id: "p-2".into(),
                approve: false
            }),
            Some(serde_json::json!({
                "method": "decide_proposal",
                "params": {"id": "p-2", "approve": false}
            }))
        );
        assert_eq!(
            json(Action::Probe("local:qwen8b".parse().unwrap())),
            Some(serde_json::json!({
                "method": "probe",
                "params": {"target": "local:qwen8b"}
            }))
        );
        assert_eq!(
            json(Action::Pause),
            Some(serde_json::json!({
                "method": "set_live",
                "params": {"key": "features.local_agents", "value": false}
            }))
        );
        assert_eq!(
            json(Action::Resume),
            Some(serde_json::json!({
                "method": "set_live",
                "params": {"key": "features.local_agents", "value": true}
            }))
        );
        for a in [Action::None, Action::Quit, Action::Refresh] {
            assert_eq!(method_for(&a), None);
        }
    }

    #[test]
    fn dismissing_an_incident_sets_its_state_through_the_daemon() {
        let json = |a: Action| method_for(&a).map(|m| serde_json::to_value(m).unwrap());
        assert_eq!(
            json(Action::DismissIncident("i-0123abcd".into())),
            Some(serde_json::json!({
                "method": "set_incident_state",
                "params": {"id": "i-0123abcd", "state": "dismissed"}
            }))
        );
    }

    #[tokio::test]
    async fn rpc_decodes_incidents_and_shadow_runs() {
        let incident = serde_json::json!({
            "id": "i-0123abcd", "kind": "guard_failure", "signature": "g",
            "title": "tool input failed its schema", "first_seen_ms": 1, "last_seen_ms": 2,
            "count": 3, "versions": {"turbid": "0.3.0", "claude_code": null, "backend": null},
            "fixture": null, "state": "open"
        });
        let (socket, daemon) =
            fake_daemon(serde_json::json!({"id": 2, "result": [incident]})).await;
        let got: Vec<turbid_core::incident::Incident> =
            rpc(&socket, Method::Incidents { state: None })
                .await
                .unwrap();
        assert_eq!(got[0].count, 3);
        assert_eq!(got[0].trace_id, None);
        let seen = daemon.await.unwrap();
        assert_eq!(seen[1]["method"]["method"], "incidents");
        let _ = std::fs::remove_file(socket);

        let run = serde_json::json!({
            "id": "s-1", "target": "local:qwen8b", "class": "auxiliary", "ts_ms": 5,
            "samples": 2, "agreed": 1, "agreement": 0.5,
            "details": [{"capture_id": "c-1", "agreed": true, "reason": "same tools"}]
        });
        let (socket, daemon) = fake_daemon(serde_json::json!({"id": 2, "result": [run]})).await;
        let got: Vec<ShadowRun> = rpc(&socket, Method::ShadowRuns).await.unwrap();
        assert_eq!(got[0].details.len(), 1);
        let seen = daemon.await.unwrap();
        assert_eq!(seen[1]["method"]["method"], "shadow_runs");
        let _ = std::fs::remove_file(socket);
    }

    #[test]
    fn compact_below_100x30_unless_forced() {
        assert!(use_compact(None, 80, 24));
        assert!(use_compact(None, 120, 29));
        assert!(!use_compact(None, 100, 30));
        assert!(!use_compact(Some(false), 80, 24));
        assert!(use_compact(Some(true), 200, 60));
    }
}
