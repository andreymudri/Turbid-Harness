//! The full-screen TUI (ADR-008, ADR-022). Plan task T10.
//!
//! [`app`] holds the state and key handling, [`view`] draws it, [`theme`] owns the colours.
//! [`run`] is the only part that touches the terminal or the daemon.

pub mod app;
pub mod theme;
pub mod view;

use app::{Action, App};
use crossterm::event::Event as TermEvent;
use crossterm::{cursor, execute, terminal};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{Stdout, stdout};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use turbid_core::client::ControlClient;
use turbid_core::protocol::Event;

pub struct TuiOptions {
    pub socket: PathBuf,
    /// Force the compact 80x24 layout; `None` picks by terminal size.
    pub compact: Option<bool>,
    /// Honour `NO_COLOR` (set by the caller from the environment).
    pub no_color: bool,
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
    let mut app = App::new(opts.no_color);
    app.socket = opts.socket.display().to_string();
    app.utc_offset_s = local_utc_offset().await;
    app.config_present = turbid_core::paths::Paths::resolve()
        .ok()
        .map(|p| p.user_config().is_file());
    app.set_day_start(day_start_ms(now_ms(), app.utc_offset_s));

    let mut session = TerminalSession::enter()?;
    let result = event_loop(&mut session.terminal, &mut app, &opts).await;
    drop(session);
    result
}

/// Whether the compact layout applies at this terminal size, unless forced.
pub fn use_compact(forced: Option<bool>, width: u16, height: u16) -> bool {
    forced.unwrap_or(width < COMPACT_BELOW.0 || height < COMPACT_BELOW.1)
}

struct Connection {
    client: ControlClient,
    events: mpsc::Receiver<Event>,
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    opts: &TuiOptions,
) -> anyhow::Result<()> {
    let mut input = spawn_input_reader();
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let mut tick = tokio::time::interval(TICK);
    let mut retry = tokio::time::interval(RECONNECT);
    let mut conn = connect(&opts.socket, app).await;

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
                        Action::Refresh => {
                            match &conn {
                                Some(c) => refresh(c, app, true).await,
                                None => conn = connect(&opts.socket, app).await,
                            }
                        }
                        Action::Pause => set_local_agents(conn.as_ref(), app, false).await,
                        Action::Resume => set_local_agents(conn.as_ref(), app, true).await,
                    }
                }
            }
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
            Some(conn)
        }
        _ => {
            app.set_status(None);
            None
        }
    }
}

async fn refresh(conn: &Connection, app: &mut App, with_traces: bool) {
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
    }
}

/// `p`: pause or resume local work through the live config layer.
async fn set_local_agents(conn: Option<&Connection>, app: &mut App, on: bool) {
    let Some(conn) = conn else { return };
    let verb = if on { "resume" } else { "pause" };
    match conn
        .client
        .set_live("features.local_agents", serde_json::Value::Bool(on))
        .await
    {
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
async fn local_utc_offset() -> i32 {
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
    fn day_start_is_local_midnight() {
        // 2026-12-10 20:40:00 UTC.
        let now = 1_796_935_200_000;
        assert_eq!(day_start_ms(now, 0), 1_796_860_800_000);
        // At UTC-3 it is 17:40 on the same local day, which began at 03:00 UTC.
        assert_eq!(day_start_ms(now, -10_800), 1_796_860_800_000 + 10_800_000);
        // At UTC+5 it is 01:40 on the 11th, which began at 19:00 UTC on the 10th.
        assert_eq!(day_start_ms(now, 18_000), 1_796_860_800_000 + 68_400_000);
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
