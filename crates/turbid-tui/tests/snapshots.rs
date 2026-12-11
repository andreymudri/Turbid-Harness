//! Screen snapshots: every screen drawn into a `TestBackend` and compared as text.
//!
//! Snapshots are inline so the expected screens are readable next to the fixtures that
//! produce them. Colour is not part of a text snapshot, so the colour rules (teal local,
//! amber Claude, nothing at all under `NO_COLOR`) are asserted on the buffer cells.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use turbid_core::config::{AuthMode, BackendKind, Features, Mode};
use turbid_core::protocol::{BackendStatus, StatusReport, TraceRecord, Verdict};
use turbid_core::types::RequestClass;
use turbid_tui::app::{App, Screen};
use turbid_tui::theme;
use turbid_tui::view::draw;

const SOCKET: &str = "/run/user/1000/turbid/turbid.sock";
/// 2026-12-10 20:40:00 UTC.
const T0: i64 = 1_796_935_200_000;

fn render(app: &App, width: u16, height: u16) -> (String, Buffer) {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| draw(frame, app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let mut text = String::new();
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            line.push_str(buffer[(x, y)].symbol());
        }
        text.push_str(line.trim_end());
        text.push('\n');
    }
    (text, buffer)
}

fn app() -> App {
    let mut app = App::new(false);
    app.socket = SOCKET.to_owned();
    app.utc_offset_s = 0;
    app
}

fn backend(name: &str, kind: BackendKind, model: &str) -> BackendStatus {
    BackendStatus {
        name: name.to_owned(),
        kind,
        healthy: true,
        enabled: true,
        model: Some(model.to_owned()),
        context: Some(32768),
        slots: 1,
        busy: 0,
        queued: 0,
        detail: None,
    }
}

fn status(backends: Vec<BackendStatus>) -> StatusReport {
    StatusReport {
        daemon_version: "0.1.0".to_owned(),
        uptime_s: 2 * 3600 + 14 * 60 + 9,
        mode: Mode::Auto,
        auth: AuthMode::Subscription,
        features: Features::default(),
        backends,
        gpu_paused: None,
        repo_file: Some("/home/andrey/code/turbid/.turbid.toml".to_owned()),
        proxy: None,
        pins: vec![],
    }
}

fn two_backends_one_paused() -> StatusReport {
    let mut qwen = backend("qwen8b", BackendKind::Ollama, "qwen3-8b-abliterated:Q4_K_M");
    qwen.busy = 1;
    qwen.queued = 2;
    let mut spark = backend("spark", BackendKind::LlamaCpp, "qwen3.6-27b");
    spark.slots = 4;
    spark.context = Some(131072);
    spark.detail = Some("paused: GPU held by steam (6.1 GB)".to_owned());
    status(vec![qwen, spark])
}

#[allow(clippy::too_many_arguments)]
fn trace(
    n: i64,
    origin: &str,
    target: &str,
    verdict: Verdict,
    tokens: (u32, u32),
    ms: u32,
    rule: Option<&str>,
    detail: Option<&str>,
) -> TraceRecord {
    TraceRecord {
        id: format!("7f3a9c0e{n:02}"),
        ts_ms: T0 + n * 37_000,
        session: Some("a41f".to_owned()),
        class: RequestClass::Mcp,
        agent_type: None,
        origin: Some(origin.to_owned()),
        target: target.to_owned(),
        rule: rule.map(str::to_owned),
        reason: format!("requested by {origin}"),
        tokens_in: tokens.0,
        tokens_out: tokens.1,
        ttft_ms: matches!(verdict, Verdict::Ok | Verdict::Repaired).then_some(380),
        duration_ms: ms,
        verdict,
        detail: detail.map(str::to_owned),
        escalated_to: None,
        cost_avoided_usd: f64::from(tokens.0) * 3.0 / 1e6 + f64::from(tokens.1) * 15.0 / 1e6,
    }
}

/// Five traces, oldest first, as the daemon would stream them.
fn five_traces() -> Vec<TraceRecord> {
    vec![
        trace(
            0,
            "local_ask",
            "local:qwen8b",
            Verdict::Ok,
            (1_900, 210),
            2_400,
            None,
            None,
        ),
        trace(
            1,
            "local_explore",
            "local:qwen8b",
            Verdict::Ok,
            (22_700, 1_350),
            18_900,
            Some("agents.explore"),
            Some("9 steps · 14 files read"),
        ),
        trace(
            2,
            "local_review",
            "local:spark",
            Verdict::Paused,
            (0, 0),
            3,
            Some("agents.review"),
            Some("GPU held by steam; Claude can do this instead"),
        ),
        trace(
            3,
            "local_summarize",
            "local:qwen8b",
            Verdict::Repaired,
            (6_100, 480),
            4_150,
            None,
            Some("malformed tool call repaired"),
        ),
        trace(
            4,
            "local_review",
            "local:qwen8b",
            Verdict::Failed,
            (61_000, 0),
            512,
            Some("agents.review"),
            Some("request 61.0k tokens > served context 32k"),
        ),
    ]
}

fn overview_app() -> App {
    let mut app = app();
    app.set_status(Some(two_backends_one_paused()));
    app.set_traces(five_traces().into_iter().rev().collect());
    app
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn has_fg(buffer: &Buffer, color: Color) -> bool {
    buffer.content().iter().any(|c| c.fg == color)
}

#[test]
fn onboarding_without_daemon() {
    let mut app = app();
    app.config_present = Some(false);
    let (text, _) = render(&app, 100, 30);
    insta::assert_snapshot!(text, @r#"




  turbid   first run

 Three steps until Claude Code can use your local models.

  ▸ 1 · Write a config with your local model
        $ turbid init
        Finds Ollama or llama.cpp on this machine and writes ~/.config/turbid/config.toml.

  · 2 · Start the daemon
        $ turbid daemon
        No daemon answers on /run/user/1000/turbid/turbid.sock. Retrying every 2 s.

  · 3 · Launch Claude Code through Turbid
        $ turbid run
        Claude Code then hands codebase exploration and first-pass reviews to your local model.










r retry now  ? help  q quit
"#);
}

#[test]
fn onboarding_with_daemon_but_no_backends() {
    let mut app = app();
    app.config_present = Some(true);
    app.set_status(Some(status(vec![])));
    let (text, _) = render(&app, 100, 30);
    insta::assert_snapshot!(text, @r#"




  turbid   first run

 Three steps until Claude Code can use your local models.

  ▸ 1 · Write a config with your local model
        $ turbid init
        The daemon is up but has no backend. After init, restart it so it loads the config.

  ✓ 2 · Start the daemon
        $ turbid daemon
        Daemon v0.1.0 is running.

  · 3 · Launch Claude Code through Turbid
        $ turbid run
        Claude Code then hands codebase exploration and first-pass reviews to your local model.










r retry now  ? help  q quit
"#);
}

#[test]
fn overview_two_backends_one_paused() {
    let app = overview_app();
    let (text, buffer) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic

╭ Backends ─────────────────────────────────────────────────────────────────────╮ ╭ Today ───────────────────────────╮
│  backend   kind      model                           ctx  slots queue state   │ │ requests      5                  │
│● qwen8b    ollama    qwen3-8b-abliterated:Q4_K_M     32k  1/1   2     busy    │ │ kept local    3 / 5 · 60%        │
│◐ spark     llama.cpp qwen3.6-27b                     128k 0/4   –     paused  │ │ ■■■■■■■■■■■■■■■■■■■■□□□□□□□□□□□□ │
│                      GPU held by steam (6.1 GB)                               │ │ tokens local  32.7k              │
╰───────────────────────────────────────────────────────────────────────────────╯ │ cost avoided  $0.12              │
╭ Recent traffic ───────────────────────────────────────────────────────────────╮ ╰──────────────────────────────────╯
│  time     origin                target               verdict     tokens     ms│ ╭ Features ────────────────────────╮
│  20:42:28 local_review          local:qwen8b         ✗ failed     61.0k  512ms│ │ ● local_agents                   │
│  20:41:51 local_summarize       local:qwen8b         ⚠ repaired    6.6k   4.2s│ │ ● vault                          │
│  20:41:14 local_review          local:spark          ‖ paused         0    3ms│ │ ● gpu_scheduler                  │
│  20:40:37 local_explore         local:qwen8b         ok           24.1k  18.9s│ │ ● repo_trust                     │
│  20:40:00 local_ask             local:qwen8b         ok            2.1k   2.4s│ │ ● cache_sticky                   │
│                                                                               │ │ ● quota_routing                  │
│                                                                               │ │ ● tuner                          │
│                                                                               │ │ ○ privacy_routing                │
│                                                                               │ │ ● socket_activation              │
│                                                                               │ │ ○ otel                           │
│                                                                               │ │   self_repair       manual       │
│                                                                               │ │   self_update       notify       │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
╰───────────────────────────────────────────────────────────────────────────────╯ ╰──────────────────────────────────╯
1 Overview  2 Traffic  p pause local  r refresh  ? help  q quit
"#);
    assert!(has_fg(&buffer, theme::TEAL), "local is teal");
    assert!(has_fg(&buffer, theme::AMBER), "paused is amber");
    assert!(has_fg(&buffer, theme::RED), "the failed trace is red");
}

#[test]
fn traffic_with_selected_trace_shows_why() {
    let mut app = overview_app();
    app.on_key(key(KeyCode::Char('2')));
    assert_eq!(app.screen, Screen::Traffic);
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Down));
    let (text, buffer) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic

╭ Requests · 5 of 5 ─────────────────────────────────────────────────╮ ╭ Why · request 20:41:14 ─────────────────────╮
│  time     origin          target          verdict     tokens     ms│ │ 1 · request                                 │
│  20:42:28 local_review    local:qwen8b    ✗ failed     61.0k  512ms│ │   class    mcp · session a41f               │
│  20:41:51 local_summarize local:qwen8b    ⚠ repaired    6.6k   4.2s│ │   origin   local_review                     │
│▸ 20:41:14 local_review    local:spark     ‖ paused         0    3ms│ │   tokens   0 in · 0 out · 3ms               │
│  20:40:37 local_explore   local:qwen8b    ok           24.1k  18.9s│ │                                             │
│  20:40:00 local_ask       local:qwen8b    ok            2.1k   2.4s│ │ 2 · route                                   │
│                                                                    │ │   rule     agents.review                    │
│                                                                    │ │   reason   requested by local_review        │
│                                                                    │ │   target   local:spark                      │
│                                                                    │ │                                             │
│                                                                    │ │ 3 · outcome                                 │
│                                                                    │ │   verdict  ‖ paused                         │
│                                                                    │ │   detail   GPU held by steam; Claude can do │
│                                                                    │ │            this instead                     │
│                                                                    │ │   saved    – not answered locally           │
│                                                                    │ │                                             │
│                                                                    │ │ id 7f3a9c0e02                               │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
╰────────────────────────────────────────────────────────────────────╯ ╰─────────────────────────────────────────────╯
1 Overview  2 Traffic  ↑↓ select  / filter  p pause local  r refresh  ? help  q quit
"#);
    let selected = buffer
        .content()
        .iter()
        .any(|c| c.bg == theme::SELECTION && c.symbol() == "▸");
    assert!(selected, "the selected row is highlighted");
}

#[test]
fn compact_overview_at_80x24() {
    let mut app = overview_app();
    let mut status = two_backends_one_paused();
    status.gpu_paused = Some("steam is using 6144 MB of VRAM".to_owned());
    app.set_status(Some(status));
    app.compact = true;
    let (text, _) = render(&app, 80, 24);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  AUTO · subscription                                  ● up 2h14m
 ! local paused: steam is using 6144 MB of VRAM · Claude takes the work
─ backends ─────────────────────────────────────────────────────────────────────
◐ qwen8b   ollama    1/1 paused   q2  qwen3-8b-abliterated:Q4_K_M
◐ spark    llama.cpp 0/4 paused       qwen3.6-27b
─ today ────────────────────────────────────────────────────────────────────────
5 requests · 3 kept local (60%) · 32.7k tokens · $0.12 avoided
─ traffic ──────────────────────────────────────────────────────────────────────
 20:42:28 local_review    local:qwen8b  ✗ failed     61.0k  512ms
 20:41:51 local_summarize local:qwen8b  ⚠ repaired    6.6k   4.2s
 20:41:14 local_review    local:spark   ‖ paused         0    3ms
 20:40:37 local_explore   local:qwen8b  ok           24.1k  18.9s
 20:40:00 local_ask       local:qwen8b  ok            2.1k   2.4s










1 Overview  2 Traffic  p pause local  ? help  q quit
"#);
}

#[test]
fn no_color_overview_has_no_colour_styles() {
    let mut app = overview_app();
    app.no_color = true;
    let (text, buffer) = render(&app, 120, 32);
    let (coloured, _) = render(&overview_app(), 120, 32);
    assert_eq!(text, coloured, "NO_COLOR changes colour, not content");
    for cell in buffer.content() {
        assert_eq!(
            cell.fg,
            Color::Reset,
            "{:?} has a foreground",
            cell.symbol()
        );
        assert_eq!(
            cell.bg,
            Color::Reset,
            "{:?} has a background",
            cell.symbol()
        );
    }
    let reversed = buffer
        .content()
        .iter()
        .any(|c| c.modifier.contains(Modifier::REVERSED));
    assert!(reversed, "the badge and active tab still stand out");
}

#[test]
fn help_overlay_lists_every_key() {
    let mut app = overview_app();
    app.on_key(key(KeyCode::Char('?')));
    let (text, _) = render(&app, 120, 32);
    for k in ["1", "2", "/", "p", "r", "?", "q"] {
        assert!(text.contains(k), "{k} missing in help");
    }
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic

╭ Backends ─────────────────────────────────────────────────────────────────────╮ ╭ Today ───────────────────────────╮
│  backend   kind      model                           ctx  slots queue state   │ │ requests      5                  │
│● qwen8b    ollama    qwen3-8b-abliterated:Q4_K_M     32k  1/1   2     busy    │ │ kept local    3 / 5 · 60%        │
│◐ spark     llama.cpp qwen3.6-27b                     128k 0/4   –     paused  │ │ ■■■■■■■■■■■■■■■■■■■■□□□□□□□□□□□□ │
│                      GPU held by steam (6.1 GB)                               │ │ tokens local  32.7k              │
╰───────────────────────────────────────────────────────────────────────────────╯ │ cost avoided  $0.12              │
╭ Recent traffic ──────────────╭ Keys ────────────────────────────────────────────────╮──────────────────────────────╯
│  time     origin             │  1       Overview                                    │tures ────────────────────────╮
│  20:42:28 local_review       │  2       Traffic                                     │ocal_agents                   │
│  20:41:51 local_summarize    │  tab     switch screen                               │ault                          │
│  20:41:14 local_review       │  ↑↓ j k  select a request (Traffic)                  │pu_scheduler                  │
│  20:40:37 local_explore      │  /       filter requests (Traffic)                   │epo_trust                     │
│  20:40:00 local_ask          │  p       pause local models; Claude does the work    │ache_sticky                   │
│                              │  r       refresh now                                 │uota_routing                  │
│                              │  esc     dismiss an error                            │uner                          │
│                              │  ?       this help                                   │rivacy_routing                │
│                              │  q       quit                                        │ocket_activation              │
│                              │                                                      │tel                           │
│                              │  Any key closes this help.                           │elf_repair       manual       │
│                              ╰──────────────────────────────────────────────────────╯elf_update       notify       │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
╰───────────────────────────────────────────────────────────────────────────────╯ ╰──────────────────────────────────╯
1 Overview  2 Traffic  p pause local  r refresh  ? help  q quit
"#);
}

#[test]
fn traffic_filter_narrows_the_table() {
    let mut app = overview_app();
    app.on_key(key(KeyCode::Char('2')));
    app.on_key(key(KeyCode::Char('/')));
    for c in "review".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    app.on_key(key(KeyCode::Enter));
    let (text, _) = render(&app, 120, 32);
    assert!(text.contains("Requests · 2 of 5"), "{text}");
    assert!(!text.contains("local_ask"), "{text}");
}

#[test]
fn compact_traffic_at_80x24() {
    let mut app = overview_app();
    app.compact = true;
    app.on_key(key(KeyCode::Char('2')));
    let (text, _) = render(&app, 80, 24);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  AUTO · subscription                                  ● up 2h14m
─ Requests · 5 of 5 ────────────────────────────────────────────────────────────
▸20:42:28 local_review    local:qwen8b  ✗ failed     61.0k  512ms
 20:41:51 local_summarize local:qwen8b  ⚠ repaired    6.6k   4.2s
 20:41:14 local_review    local:spark   ‖ paused         0    3ms
 20:40:37 local_explore   local:qwen8b  ok           24.1k  18.9s
 20:40:00 local_ask       local:qwen8b  ok            2.1k   2.4s
─ why ──────────────────────────────────────────────────────────────────────────
  class    mcp · session a41f
  origin   local_review
  rule     agents.review
  reason   requested by local_review
  target   local:qwen8b
  verdict  ✗ failed
  detail   request 61.0k tokens > served context 32k








1 Overview  2 Traffic  / filter  p pause local  ? help  q quit
"#);
}

#[test]
fn error_line_is_red() {
    let mut app = overview_app();
    app.error = Some("could not pause local work: daemon hung up; press r to retry".to_owned());
    let (text, buffer) = render(&app, 120, 32);
    assert!(text.contains("could not pause local work"), "{text}");
    assert!(has_fg(&buffer, theme::RED));
}
