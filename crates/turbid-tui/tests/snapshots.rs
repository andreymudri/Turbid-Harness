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
use turbid_core::incident::{Incident, IncidentKind, IncidentState, Versions};
use turbid_core::probe::{ProbeResult, Scorecard};
use turbid_core::protocol::{
    BackendStatus, EscalationView, Event, ShadowRun, ShadowSample, StatusReport, TraceRecord,
    Verdict,
};
use turbid_core::tuner::{Proposal, ProposalState, ProposalTarget};
use turbid_core::types::{RequestClass, Target, TargetKind};
use turbid_tui::app::{Action, App, Screen};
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
        tunnel: None,
        remote: false,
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
        escalations: vec![],
        open_incidents: 0,
        inflight: 0,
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
        guard: None,
        signals: Default::default(),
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
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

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
1-6 screens  p pause local  r refresh  ? help  q quit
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
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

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
1-6 screens  ↑↓ select  / filter  p pause local  r refresh  ? help  q quit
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










1-6 screens  p pause local  ? help  q quit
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
    for k in [
        "1",
        "2",
        "3",
        "4",
        "5",
        "6",
        "/",
        "p",
        "r",
        "a x",
        "l c m",
        "d ",
        "i ",
        "pgup pgdn",
        "?",
        "q",
    ] {
        assert!(text.contains(k), "{k} missing in help");
    }
    insta::assert_snapshot!(text, @"
     turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
     1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

    ╭ Backends ─────────────────────────────────────────────────────────────────────╮ ╭ Today ───────────────────────────╮
    │  backend   kind      model ╭ Keys ────────────────────────────────────────────────────╮sts      5                  │
    │● qwen8b    ollama    qwen3-│  1         Overview                                      │local    3 / 5 · 60%        │
    │◐ spark     llama.cpp qwen3.│  2         Traffic                                       │■■■■■■■■■■■■■■■□□□□□□□□□□□□ │
    │                      GPU he│  3         Probes                                        │s local  32.7k              │
    ╰────────────────────────────│  4         Proposals                                     │avoided  $0.12              │
    ╭ Recent traffic ────────────│  5         Incidents                                     │────────────────────────────╯
    │  time     origin           │  6         Plugins                                       │res ────────────────────────╮
    │  20:42:28 local_review     │  tab       switch screen                                 │al_agents                   │
    │  20:41:51 local_summarize  │  ↑↓ j k    select a row                                  │lt                          │
    │  20:41:14 local_review     │  /         filter requests (Traffic)                     │_scheduler                  │
    │  20:40:37 local_explore    │  p         pause local models; Claude does the work      │o_trust                     │
    │  20:40:00 local_ask        │  r         refresh now                                   │he_sticky                   │
    │                            │  r         re-probe the selected target (Probes)         │ta_routing                  │
    │                            │  a x       approve / reject, then y (Proposals)          │er                          │
    │                            │  d         dismiss, then y (Incidents)                   │vacy_routing                │
    │                            │  i         show the turbid improve command (Incidents)   │ket_activation              │
    │                            │  pgup pgdn scroll the incident detail                    │l                           │
    │                            │  l c m     toggle local / Claude / MCP (Plugins)         │f_repair       manual       │
    │                            │  esc       dismiss an error                              │f_update       notify       │
    │                            │  ?         this help                                     │                            │
    │                            │  q         quit                                          │                            │
    │                            │                                                          │                            │
    │                            │  Any key closes this help.                               │                            │
    │                            ╰──────────────────────────────────────────────────────────╯                            │
    │                                                                               │ │                                  │
    │                                                                               │ │                                  │
    ╰───────────────────────────────────────────────────────────────────────────────╯ ╰──────────────────────────────────╯
    1-6 screens  p pause local  r refresh  ? help  q quit
    ");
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








1-6 screens  / filter  p pause local  ? help  q quit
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

// ---------------------------------------------------------------------------------------
// M2: Probes, Proposals, routing detail

fn local(name: &str) -> Target {
    Target {
        kind: TargetKind::Local,
        name: name.to_owned(),
    }
}

fn result(name: &str, class: RequestClass, passed: bool, detail: &str, ms: u32) -> ProbeResult {
    ProbeResult {
        name: name.to_owned(),
        class,
        passed,
        detail: detail.to_owned(),
        ms,
    }
}

/// qwen8b passed auxiliary and compaction, failed subagent; probed 2h14m before `now_ms`.
fn qwen_card() -> Scorecard {
    Scorecard {
        target: local("qwen8b"),
        model: Some("qwen3:8b".to_owned()),
        ts_ms: T0 - (2 * 3600 + 14 * 60) * 1000,
        results: vec![
            result("echo", RequestClass::Auxiliary, true, "", 420),
            result("title", RequestClass::Auxiliary, true, "", 380),
            result("summary", RequestClass::Compaction, true, "", 2_900),
            result("long_context", RequestClass::Compaction, true, "", 9_800),
            result(
                "tool_call",
                RequestClass::Subagent,
                false,
                "no tool_use block or embedded call in the reply",
                1_200,
            ),
            result("json_args", RequestClass::Subagent, true, "", 1_100),
        ],
        passed_classes: vec![RequestClass::Auxiliary, RequestClass::Compaction],
    }
}

fn probes_app() -> App {
    let mut app = overview_app();
    app.now_ms = T0;
    app.set_scorecards(vec![qwen_card()]);
    app.on_key(key(KeyCode::Char('3')));
    assert_eq!(app.screen, Screen::Probes);
    app
}

const DIFF: &str = "--- config.toml\n+++ config.toml\n@@ -4,3 +4,3 @@\n [[routes]]\n class = [\"auxiliary\"]\n-to = [\"claude:haiku\"]\n+to = [\"local:qwen8b\", \"claude:haiku\"]\n";

fn proposals_list() -> Vec<Proposal> {
    vec![
        Proposal {
            id: "p-3f9a1c2b7d10".to_owned(),
            created_ms: T0 - 40 * 60 * 1000,
            title: "Send auxiliary to local:qwen8b first".to_owned(),
            rationale: "auxiliary went to Claude 41 times in 7 days; local:qwen8b passed its \
                        auxiliary probes and failed 0 of 23 requests elsewhere."
                .to_owned(),
            evidence: (0..23).map(|i| format!("t{i}")).collect(),
            target_file: ProposalTarget::User,
            diff: DIFF.to_owned(),
            new_toml: String::new(),
            base_hash: String::new(),
            state: ProposalState::Open,
        },
        Proposal {
            id: "p-0b2e44aa9c01".to_owned(),
            created_ms: T0 - 3 * 86_400_000,
            title: "Stop sending compaction to local:spark".to_owned(),
            rationale: "local:spark failed 6 of 31 compaction requests.".to_owned(),
            evidence: (0..31).map(|i| format!("u{i}")).collect(),
            target_file: ProposalTarget::Repo,
            diff: "-to = [\"local:spark\"]\n+to = [\"claude:haiku\"]\n".to_owned(),
            new_toml: String::new(),
            base_hash: String::new(),
            state: ProposalState::Approved,
        },
    ]
}

fn proposals_app() -> App {
    let mut app = overview_app();
    app.now_ms = T0;
    app.set_proposals(proposals_list());
    app.on_key(key(KeyCode::Char('4')));
    assert_eq!(app.screen, Screen::Proposals);
    app
}

fn assert_no_colour(buffer: &Buffer) {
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
}

#[test]
fn probes_screen_shows_per_class_results() {
    let app = probes_app();
    let (text, buffer) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

╭ Probes · 2 targets ────────────────────────────────────────────────╮ ╭ Results · local:qwen8b ─────────────────────╮
│  target        model        auxiliary  compaction subagent age     │ │   model    qwen3:8b                         │
│▸ local:qwen8b  qwen3:8b     ✓ pass     ✓ pass     ✗ fail   2h14m   │ │   probed   2h14m ago                        │
│  local:spark   –            –          –          –        never   │ │                                             │
│                                                                    │ │ ✓ echo         auxiliary  420ms             │
│                                                                    │ │ ✓ title        auxiliary  380ms             │
│                                                                    │ │ ✓ summary      compaction 2.9s              │
│                                                                    │ │ ✓ long_context compaction 9.8s              │
│                                                                    │ │ ✗ tool_call    subagent   1.2s              │
│                                                                    │ │            no tool_use block or embedded    │
│                                                                    │ │            call in the reply                │
│                                                                    │ │ ✓ json_args    subagent   1.1s              │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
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
1-6 screens  ↑↓ select  r re-probe  p pause local  ? help  q quit
"#);
    assert!(has_fg(&buffer, theme::RED), "the failed class is red");
    assert!(has_fg(&buffer, theme::GREEN), "passed classes are green");
    assert!(has_fg(&buffer, theme::TEAL), "local targets are teal");
}

#[test]
fn probes_r_re_probes_the_selected_target() {
    let mut app = probes_app();
    app.on_key(key(KeyCode::Down));
    let spark: Target = "local:spark".parse().unwrap();
    assert_eq!(
        app.on_key(key(KeyCode::Char('r'))),
        Action::Probe(spark.clone())
    );
    app.probe_started(spark);
    let (text, _) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

╭ Probes · 2 targets ────────────────────────────────────────────────╮ ╭ Results · local:spark ──────────────────────╮
│  target        model        auxiliary  compaction subagent age     │ │ Probing… the scorecard appears when the run │
│  local:qwen8b  qwen3:8b     ✓ pass     ✓ pass     ✗ fail   2h14m   │ │ finishes.                                   │
│▸ local:spark   –            –          –          –        probing…│ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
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
1-6 screens  ↑↓ select  r re-probe  p pause local  ? help  q quit
"#);
}

#[test]
fn compact_probes_at_80x24() {
    let mut app = probes_app();
    app.compact = true;
    let (text, _) = render(&app, 80, 24);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  AUTO · subscription                                  ● up 2h14m
─ Probes · 2 targets ───────────────────────────────────────────────────────────
▸local:qwen8b      aux ✓ pass  compact ✓ pass  sub ✗ fail  2h14m
 local:spark       aux –       compact –       sub –       never
─ results · local:qwen8b ───────────────────────────────────────────────────────
  model    qwen3:8b
  probed   2h14m ago

✓ echo         auxiliary  420ms
✓ title        auxiliary  380ms
✓ summary      compaction 2.9s
✓ long_context compaction 9.8s
✗ tool_call    subagent   1.2s
           no tool_use block or embedded call in the reply
✓ json_args    subagent   1.1s








1-6 screens  ↑↓ select  r re-probe  p pause local  ? help  q quit
"#);
}

#[test]
fn no_color_probes_has_no_colour_styles() {
    let mut app = probes_app();
    app.no_color = true;
    let (text, buffer) = render(&app, 120, 32);
    let (coloured, _) = render(&probes_app(), 120, 32);
    assert_eq!(text, coloured, "NO_COLOR changes colour, not content");
    assert_no_colour(&buffer);
    let mut compact = probes_app();
    compact.compact = true;
    compact.no_color = true;
    let (_, buffer) = render(&compact, 80, 24);
    assert_no_colour(&buffer);
}

#[test]
fn proposals_screen_shows_rationale_evidence_and_diff() {
    let app = proposals_app();
    let (text, buffer) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

╭ Proposals · 2 ──────────────────────────────────────────╮ ╭ Proposal p-3f9a1c2b7d10 ───────────────────────────────╮
│  state    title                          evidence    age│ │ Send auxiliary to local:qwen8b first                   │
│▸ open     Send auxiliary to local:qwen8b       23    40m│ │ open · user config · 23 traces of evidence             │
│  approved Stop sending compaction to loc       31   3d0h│ │                                                        │
│                                                         │ │ auxiliary went to Claude 41 times in 7 days;           │
│                                                         │ │ local:qwen8b passed its auxiliary probes and failed 0  │
│                                                         │ │ of 23 requests elsewhere.                              │
│                                                         │ │                                                        │
│                                                         │ │ --- config.toml                                        │
│                                                         │ │ +++ config.toml                                        │
│                                                         │ │ @@ -4,3 +4,3 @@                                        │
│                                                         │ │  [[routes]]                                            │
│                                                         │ │  class = ["auxiliary"]                                 │
│                                                         │ │ -to = ["claude:haiku"]                                 │
│                                                         │ │ +to = ["local:qwen8b", "claude:haiku"]                 │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
╰─────────────────────────────────────────────────────────╯ ╰────────────────────────────────────────────────────────╯
1-6 screens  ↑↓ select  a approve  x reject  p pause local  r refresh  ? help  q quit
"#);
    assert!(has_fg(&buffer, theme::GREEN), "added lines are green");
    assert!(has_fg(&buffer, theme::AMBER), "removed lines are amber");
    assert!(
        !has_fg(&buffer, theme::RED),
        "nothing failed, so nothing is red"
    );
}

#[test]
fn proposals_approve_asks_for_confirmation() {
    let mut app = proposals_app();
    assert_eq!(app.on_key(key(KeyCode::Char('a'))), Action::None);
    let (text, _) = render(&app, 120, 32);
    let footer = text.lines().last().unwrap();
    assert_eq!(
        footer,
        // Column 0 is the layout's margin; the banner starts with a space of its own.
        "  approve p-3f9a1c2b7d10 and write it to the user config?   y confirm  any other key cancels"
    );
    assert_eq!(
        app.on_key(key(KeyCode::Char('y'))),
        Action::DecideProposal {
            id: "p-3f9a1c2b7d10".to_owned(),
            approve: true
        }
    );
    app.on_key(key(KeyCode::Char('x')));
    let (text, _) = render(&app, 120, 32);
    assert!(
        text.lines()
            .last()
            .unwrap()
            .starts_with("  reject p-3f9a1c2b7d10? "),
        "{text}"
    );
}

#[test]
fn compact_proposals_at_80x24() {
    let mut app = proposals_app();
    app.compact = true;
    let (text, _) = render(&app, 80, 24);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  AUTO · subscription                                  ● up 2h14m
─ Proposals · 2 ────────────────────────────────────────────────────────────────
▸open     Send auxiliary to local:qwen8b first                             23 ev
 approved Stop sending compaction to local:spark                           31 ev
─ Send auxiliary to local:qwen8b first ─────────────────────────────────────────
p-3f9a1c2b7d10 · open · user config · 23 traces of evidence
auxiliary went to Claude 41 times in 7 days; local:qwen8b passed its auxiliary
probes and failed 0 of 23 requests elsewhere.
--- config.toml
+++ config.toml
@@ -4,3 +4,3 @@
 [[routes]]
 class = ["auxiliary"]
-to = ["claude:haiku"]
+to = ["local:qwen8b", "claude:haiku"]








1-6 screens  ↑↓ select  a approve  x reject  p pause local  ? help  q quit
"#);
}

#[test]
fn no_color_proposals_has_no_colour_styles() {
    let mut app = proposals_app();
    app.no_color = true;
    let (text, buffer) = render(&app, 120, 32);
    let (coloured, _) = render(&proposals_app(), 120, 32);
    assert_eq!(text, coloured, "NO_COLOR changes colour, not content");
    assert_no_colour(&buffer);
    let mut compact = proposals_app();
    compact.compact = true;
    compact.no_color = true;
    let (_, buffer) = render(&compact, 80, 24);
    assert_no_colour(&buffer);
}

#[test]
fn empty_probes_and_proposals_say_what_fills_them() {
    let mut app = app();
    app.set_status(Some(status(vec![])));
    // Without backends the onboarding shows; give the status one disabled backend.
    let mut b = backend("qwen8b", BackendKind::Ollama, "qwen3:8b");
    b.enabled = false;
    app.set_status(Some(status(vec![b])));
    app.on_key(key(KeyCode::Char('4')));
    let (text, _) = render(&app, 120, 32);
    assert!(text.contains("No proposals yet."), "{text}");
    app.set_status(Some(status(vec![])));
    app.status.as_mut().unwrap().backends = vec![];
    app.on_key(key(KeyCode::Char('3')));
    let (text, _) = render(&app, 120, 32);
    assert!(
        text.contains("first run"),
        "no backend still means onboarding: {text}"
    );
}

fn proxied_trace() -> TraceRecord {
    TraceRecord {
        id: "9c1d22ab07".to_owned(),
        ts_ms: T0 + 300_000,
        session: Some("a41f".to_owned()),
        class: RequestClass::Auxiliary,
        agent_type: None,
        origin: None,
        target: "claude:haiku".to_owned(),
        rule: Some("routes[0]".to_owned()),
        reason: "routes[0] matched class auxiliary; local:qwen8b skipped: probe not passed for auxiliary; using claude:haiku".to_owned(),
        tokens_in: 1_200,
        tokens_out: 40,
        ttft_ms: Some(610),
        duration_ms: 900,
        verdict: Verdict::Ok,
        detail: None,
        escalated_to: None,
        cost_avoided_usd: 0.0,
        guard: None,
        signals: Default::default(),
    }
}

#[test]
fn traffic_why_shows_proxy_rule_reason_and_class() {
    let mut app = overview_app();
    app.on_event(turbid_core::protocol::Event::Trace(proxied_trace()));
    app.on_key(key(KeyCode::Char('2')));
    let (text, buffer) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

╭ Requests · 6 of 6 ─────────────────────────────────────────────────╮ ╭ Why · request 20:45:00 ─────────────────────╮
│  time     origin          target          verdict     tokens     ms│ │ 1 · request                                 │
│▸ 20:45:00 –               claude:haiku    ok            1.2k  900ms│ │   class    auxiliary · session a41f         │
│  20:42:28 local_review    local:qwen8b    ✗ failed     61.0k  512ms│ │   origin   –                                │
│  20:41:51 local_summarize local:qwen8b    ⚠ repaired    6.6k   4.2s│ │   tokens   1.2k in · 40 out · ttft 610ms ·  │
│  20:41:14 local_review    local:spark     ‖ paused         0    3ms│ │            900ms                            │
│  20:40:37 local_explore   local:qwen8b    ok           24.1k  18.9s│ │                                             │
│  20:40:00 local_ask       local:qwen8b    ok            2.1k   2.4s│ │ 2 · route                                   │
│                                                                    │ │   rule     routes[0]                        │
│                                                                    │ │   reason   routes[0] matched class          │
│                                                                    │ │            auxiliary; local:qwen8b skipped: │
│                                                                    │ │            probe not passed for auxiliary;  │
│                                                                    │ │            using claude:haiku               │
│                                                                    │ │   target   claude:haiku                     │
│                                                                    │ │                                             │
│                                                                    │ │ 3 · outcome                                 │
│                                                                    │ │   verdict  ok                               │
│                                                                    │ │   saved    – not answered locally           │
│                                                                    │ │                                             │
│                                                                    │ │ id 9c1d22ab07                               │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
╰────────────────────────────────────────────────────────────────────╯ ╰─────────────────────────────────────────────╯
1-6 screens  ↑↓ select  / filter  p pause local  r refresh  ? help  q quit
"#);
    assert!(has_fg(&buffer, theme::AMBER), "the Claude target is amber");
}

fn routed_status() -> StatusReport {
    let mut s = two_backends_one_paused();
    s.auth = AuthMode::ApiKey;
    s.proxy = Some("127.0.0.1:4791".to_owned());
    s.pins = vec![
        (None, local("qwen8b")),
        (
            Some("a41f".to_owned()),
            Target {
                kind: TargetKind::Claude,
                name: "opus".to_owned(),
            },
        ),
    ];
    s
}

#[test]
fn overview_shows_proxy_and_pins() {
    let mut app = overview_app();
    app.set_status(Some(routed_status()));
    let (text, _) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth api-key  repo /home/andrey/code/turbid/.turbid.toml                 ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

╭ Backends ─────────────────────────────────────────────────────────────────────╮ ╭ Today ───────────────────────────╮
│  backend   kind      model                           ctx  slots queue state   │ │ requests      5                  │
│● qwen8b    ollama    qwen3-8b-abliterated:Q4_K_M     32k  1/1   2     busy    │ │ kept local    3 / 5 · 60%        │
│◐ spark     llama.cpp qwen3.6-27b                     128k 0/4   –     paused  │ │ ■■■■■■■■■■■■■■■■■■■■□□□□□□□□□□□□ │
│                      GPU held by steam (6.1 GB)                               │ │ tokens local  32.7k              │
╰───────────────────────────────────────────────────────────────────────────────╯ │ cost avoided  $0.12              │
╭ Recent traffic ───────────────────────────────────────────────────────────────╮ ╰──────────────────────────────────╯
│  time     origin                target               verdict     tokens     ms│ ╭ Routing ─────────────────────────╮
│  20:42:28 local_review          local:qwen8b         ✗ failed     61.0k  512ms│ │ proxy         127.0.0.1:4791     │
│  20:41:51 local_summarize       local:qwen8b         ⚠ repaired    6.6k   4.2s│ │ pin all       local:qwen8b       │
│  20:41:14 local_review          local:spark          ‖ paused         0    3ms│ │ pin a41f      claude:opus        │
│  20:40:37 local_explore         local:qwen8b         ok           24.1k  18.9s│ ╰──────────────────────────────────╯
│  20:40:00 local_ask             local:qwen8b         ok            2.1k   2.4s│ ╭ Features ────────────────────────╮
│                                                                               │ │ ● local_agents                   │
│                                                                               │ │ ● vault                          │
│                                                                               │ │ ● gpu_scheduler                  │
│                                                                               │ │ ● repo_trust                     │
│                                                                               │ │ ● cache_sticky                   │
│                                                                               │ │ ● quota_routing                  │
│                                                                               │ │ ● tuner                          │
│                                                                               │ │ ○ privacy_routing                │
│                                                                               │ │ ● socket_activation              │
│                                                                               │ │ ○ otel                           │
│                                                                               │ │   self_repair       manual       │
│                                                                               │ │   self_update       notify       │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
╰───────────────────────────────────────────────────────────────────────────────╯ ╰──────────────────────────────────╯
1-6 screens  p pause local  r refresh  ? help  q quit
"#);
}

#[test]
fn compact_overview_shows_proxy_and_pins() {
    let mut app = overview_app();
    app.set_status(Some(routed_status()));
    app.compact = true;
    let (text, _) = render(&app, 80, 24);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  AUTO · api-key                                       ● up 2h14m
─ backends ─────────────────────────────────────────────────────────────────────
● qwen8b   ollama    1/1 busy     q2  qwen3-8b-abliterated:Q4_K_M
◐ spark    llama.cpp 0/4 paused       qwen3.6-27b
─ today ────────────────────────────────────────────────────────────────────────
5 requests · 3 kept local (60%) · 32.7k tokens · $0.12 avoided
─ routing ──────────────────────────────────────────────────────────────────────
proxy 127.0.0.1:4791 · pin local:qwen8b (all) · pin claude:opus (a41f)
─ traffic ──────────────────────────────────────────────────────────────────────
 20:42:28 local_review    local:qwen8b  ✗ failed     61.0k  512ms
 20:41:51 local_summarize local:qwen8b  ⚠ repaired    6.6k   4.2s
 20:41:14 local_review    local:spark   ‖ paused         0    3ms
 20:40:37 local_explore   local:qwen8b  ok           24.1k  18.9s
 20:40:00 local_ask       local:qwen8b  ok            2.1k   2.4s









1-6 screens  p pause local  ? help  q quit
"#);
}

// ---------------------------------------------------------------------------------------
// M3: incidents, escalations, guard verdicts, shadow evidence

fn incidents_list() -> Vec<Incident> {
    vec![
        Incident {
            id: "i-3f2a9c1e".to_owned(),
            kind: IncidentKind::GuardFailure,
            signature: "guard_failure:Read:schema".to_owned(),
            title: "tool input failed its schema (Read.file_path missing)".to_owned(),
            first_seen_ms: T0 - 3_600_000,
            last_seen_ms: T0 + 300_000,
            count: 4,
            versions: Versions {
                turbid: "0.3.0".to_owned(),
                claude_code: Some("2.1.3".to_owned()),
                backend: Some("ollama 0.12.6".to_owned()),
            },
            fixture: Some(serde_json::json!({
                "model": "qwen3:8b",
                "messages": [{"role": "user", "content": "<redacted 412 chars>"}],
                "tools": [{"name": "Read"}],
                "stream": true
            })),
            state: IncidentState::Open,
            trace_id: Some("7f3a9c0e04".to_owned()),
        },
        Incident {
            id: "i-0c11d2e3".to_owned(),
            kind: IncidentKind::UnknownField,
            signature: "context_hint".to_owned(),
            title: "unknown request field context_hint".to_owned(),
            first_seen_ms: T0 - 7_200_000,
            last_seen_ms: T0 - 7_200_000,
            count: 1,
            versions: Versions {
                turbid: "0.3.0".to_owned(),
                claude_code: None,
                backend: None,
            },
            fixture: None,
            state: IncidentState::Dismissed,
            trace_id: None,
        },
    ]
}

fn incidents_app() -> App {
    let mut app = overview_app();
    app.now_ms = T0 + 600_000;
    let mut s = two_backends_one_paused();
    s.open_incidents = 1;
    app.set_status(Some(s));
    app.set_incidents(incidents_list());
    app.on_key(key(KeyCode::Char('5')));
    assert_eq!(app.screen, Screen::Incidents);
    app
}

#[test]
fn incidents_screen_lists_and_details_the_selected_incident() {
    let app = incidents_app();
    let (text, buffer) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins   1 open

╭ Incidents · 2 · 1 open ──────────────────────────────────────╮ ╭ Incident i-3f2a9c1e ──────────────────────────────╮
│  kind            title                 count   seen state    │ │ tool input failed its schema (Read.file_path      │
│▸ guard_failure   tool input failed its    ×4     5m open     │ │ missing)                                          │
│  unknown_field   unknown request field    ×1  2h10m dismissed│ │ guard_failure · open · ×4                         │
│                                                              │ │                                                   │
│                                                              │ │   seen     first 1h10m ago · last 5m ago          │
│                                                              │ │   trace    7f3a9c0e04                             │
│                                                              │ │   versions turbid 0.3.0 · claude 2.1.3 · backend  │
│                                                              │ │            ollama 0.12.6                          │
│                                                              │ │   sig      guard_failure:Read:schema              │
│                                                              │ │                                                   │
│                                                              │ │ fixture (redacted)                                │
│                                                              │ │ {                                                 │
│                                                              │ │   "messages": [                                   │
│                                                              │ │     {                                             │
│                                                              │ │       "content": "<redacted 412 chars>",          │
│                                                              │ │       "role": "user"                              │
│                                                              │ │     }                                             │
│                                                              │ │   ],                                              │
│                                                              │ │   "model": "qwen3:8b",                            │
│                                                              │ │   "stream": true,                                 │
│                                                              │ │   "tools": [                                      │
│                                                              │ │     {                                             │
│                                                              │ │       "name": "Read"                              │
│                                                              │ │     }                                             │
│                                                              │ │   ]                                               │
│                                                              │ │ }                                                 │
╰──────────────────────────────────────────────────────────────╯ ╰───────────────────────────────────────────────────╯
1-6 screens  ↑↓ select  pgup pgdn scroll  d dismiss  i improve  p pause local  r refresh  ? help  q quit
"#);
    assert!(
        text.contains("<redacted 412 chars>"),
        "the fixture is shown"
    );
    assert!(
        !text.contains("turbid improve"),
        "the command shows only after i"
    );
    assert!(has_fg(&buffer, theme::AMBER), "open is amber");
}

#[test]
fn incidents_d_confirms_and_i_shows_the_improve_command() {
    let mut app = incidents_app();
    assert_eq!(app.on_key(key(KeyCode::Char('d'))), Action::None);
    let (text, _) = render(&app, 120, 32);
    assert_eq!(
        text.lines().last().unwrap(),
        "  dismiss incident i-3f2a9c1e?   y confirm  any other key cancels"
    );
    assert_eq!(
        app.on_key(key(KeyCode::Char('y'))),
        Action::DismissIncident("i-3f2a9c1e".to_owned())
    );
    assert_eq!(app.on_key(key(KeyCode::Char('i'))), Action::None);
    let (text, _) = render(&app, 120, 32);
    assert_eq!(
        text.lines().last().unwrap(),
        " to draft a fix, run turbid improve i-3f2a9c1e  (the TUI does not start it)"
    );
    app.on_key(key(KeyCode::Down));
    let (text, _) = render(&app, 120, 32);
    assert!(!text.contains("turbid improve"), "{text}");
    assert!(text.contains("Incident i-0c11d2e3"), "{text}");
    assert!(text.contains("no fixture recorded"), "{text}");
}

#[test]
fn incident_detail_scrolls_with_page_keys() {
    let mut app = incidents_app();
    let (before, _) = render(&app, 120, 32);
    assert!(before.contains("guard_failure · open · ×4"), "{before}");
    app.on_key(key(KeyCode::PageDown));
    let (after, _) = render(&app, 120, 32);
    assert!(!after.contains("guard_failure · open · ×4"), "{after}");
    assert!(after.contains("\"stream\": true"), "{after}");
    app.on_key(key(KeyCode::PageUp));
    let (back, _) = render(&app, 120, 32);
    assert_eq!(back, before);
}

#[test]
fn compact_incidents_at_80x24() {
    let mut app = incidents_app();
    app.compact = true;
    let (text, _) = render(&app, 80, 24);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  AUTO · subscription                                  ● up 2h14m
─ Incidents · 2 · 1 open ───────────────────────────────────────────────────────
▸guard_failure  tool input failed its schema (Read.file_path mi…   ×4 open
 unknown_field  unknown request field context_hint                 ×1 dismissed
─ tool input failed its schema (Read.file_path missing) ────────────────────────
guard_failure · open · ×4
  seen     first 1h10m ago · last 5m ago
  trace    7f3a9c0e04
  versions turbid 0.3.0 · claude 2.1.3 · backend ollama 0.12.6
{
  "messages": [
    {
      "content": "<redacted 412 chars>",
      "role": "user"
    }
  ],
  "model": "qwen3:8b",
  "stream": true,
  "tools": [
    {
      "name": "Read"
    }
  ]
1-6 screens  ↑↓ select  d dismiss  i improve  p pause local  ? help  q quit
"#);
}

#[test]
fn no_color_incidents_has_no_colour_styles() {
    let mut app = incidents_app();
    app.no_color = true;
    let (text, buffer) = render(&app, 120, 32);
    let (coloured, _) = render(&incidents_app(), 120, 32);
    assert_eq!(text, coloured, "NO_COLOR changes colour, not content");
    assert_no_colour(&buffer);
    app.compact = true;
    let (_, buffer) = render(&app, 80, 24);
    assert_no_colour(&buffer);
}

#[test]
fn empty_incidents_say_what_fills_them() {
    let mut app = overview_app();
    app.on_key(key(KeyCode::Char('5')));
    let (text, _) = render(&app, 120, 32);
    assert!(text.contains("No incidents."), "{text}");
    app.compact = true;
    let (text, _) = render(&app, 80, 24);
    assert!(text.contains("No incidents."), "{text}");
}

fn sonnet() -> Target {
    Target {
        kind: TargetKind::Claude,
        name: "sonnet".to_owned(),
    }
}

fn escalated_app() -> App {
    let mut app = overview_app();
    let mut s = two_backends_one_paused();
    s.open_incidents = 2;
    s.escalations = vec![EscalationView {
        session: "a41f".to_owned(),
        class: RequestClass::Subagent,
        turns_left: 2,
        to: sonnet(),
    }];
    app.set_status(Some(s));
    app.on_event(Event::Escalated {
        session: Some("a41f".to_owned()),
        class: RequestClass::Subagent,
        from: local("qwen8b"),
        to: sonnet(),
        reason: "guard: tool input failed its schema".to_owned(),
    });
    app
}

#[test]
fn overview_shows_escalations_and_the_open_incident_badge() {
    let app = escalated_app();
    let (text, _) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins   2 open

╭ Backends ─────────────────────────────────────────────────────────────────────╮ ╭ Today ───────────────────────────╮
│  backend   kind      model                           ctx  slots queue state   │ │ requests      5                  │
│● qwen8b    ollama    qwen3-8b-abliterated:Q4_K_M     32k  1/1   2     busy    │ │ kept local    3 / 5 · 60%        │
│◐ spark     llama.cpp qwen3.6-27b                     128k 0/4   –     paused  │ │ ■■■■■■■■■■■■■■■■■■■■□□□□□□□□□□□□ │
│                      GPU held by steam (6.1 GB)                               │ │ tokens local  32.7k              │
╰───────────────────────────────────────────────────────────────────────────────╯ │ cost avoided  $0.12              │
╭ Recent traffic ───────────────────────────────────────────────────────────────╮ │                                  │
│  time     origin                target               verdict     tokens     ms│ │ ↑ subagent to claude:sonnet      │
│  20:42:28 local_review          local:qwen8b         ✗ failed     61.0k  512ms│ ╰──────────────────────────────────╯
│  20:41:51 local_summarize       local:qwen8b         ⚠ repaired    6.6k   4.2s│ ╭ Escalations ─────────────────────╮
│  20:41:14 local_review          local:spark          ‖ paused         0    3ms│ │ ↑ a41f   subagent   2 turns left │
│  20:40:37 local_explore         local:qwen8b         ok           24.1k  18.9s│ ╰──────────────────────────────────╯
│  20:40:00 local_ask             local:qwen8b         ok            2.1k   2.4s│ ╭ Features ────────────────────────╮
│                                                                               │ │ ● local_agents                   │
│                                                                               │ │ ● vault                          │
│                                                                               │ │ ● gpu_scheduler                  │
│                                                                               │ │ ● repo_trust                     │
│                                                                               │ │ ● cache_sticky                   │
│                                                                               │ │ ● quota_routing                  │
│                                                                               │ │ ● tuner                          │
│                                                                               │ │ ○ privacy_routing                │
│                                                                               │ │ ● socket_activation              │
│                                                                               │ │ ○ otel                           │
│                                                                               │ │   self_repair       manual       │
│                                                                               │ │   self_update       notify       │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
╰───────────────────────────────────────────────────────────────────────────────╯ ╰──────────────────────────────────╯
1-6 screens  p pause local  r refresh  ? help  q quit
"#);
}

#[test]
fn compact_overview_shows_escalations_and_open_incidents() {
    let mut app = escalated_app();
    app.compact = true;
    let (text, _) = render(&app, 80, 24);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  AUTO · subscription                                  ● up 2h14m
─ backends ─────────────────────────────────────────────────────────────────────
● qwen8b   ollama    1/1 busy     q2  qwen3-8b-abliterated:Q4_K_M
◐ spark    llama.cpp 0/4 paused       qwen3.6-27b
─ today ────────────────────────────────────────────────────────────────────────
5 requests · 3 kept local (60%) · 32.7k tokens · $0.12 avoided
 2 open incidents  press 5 to see them
─ escalations ──────────────────────────────────────────────────────────────────
↑ a41f   subagent   2 turns left
─ traffic ──────────────────────────────────────────────────────────────────────
 20:42:28 local_review    local:qwen8b  ✗ failed     61.0k  512ms
 20:41:51 local_summarize local:qwen8b  ⚠ repaired    6.6k   4.2s
 20:41:14 local_review    local:spark   ‖ paused         0    3ms
 20:40:37 local_explore   local:qwen8b  ok           24.1k  18.9s
 20:40:00 local_ask       local:qwen8b  ok            2.1k   2.4s








1-6 screens  p pause local  ? help  q quit
"#);
}

fn guarded_trace() -> TraceRecord {
    let mut t = trace(
        5,
        "proxy",
        "local:qwen8b",
        Verdict::Failed,
        (3_200, 90),
        1_400,
        Some("routes[1]"),
        Some("escalated after a guard failure"),
    );
    t.class = RequestClass::Subagent;
    t.guard = Some("tool_use Read: input failed its schema: missing file_path".to_owned());
    t.escalated_to = Some("claude:sonnet".to_owned());
    t
}

#[test]
fn traffic_why_shows_the_guard_verdict() {
    let mut app = overview_app();
    app.on_event(Event::Trace(guarded_trace()));
    app.on_key(key(KeyCode::Char('2')));
    let (text, buffer) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

╭ Requests · 6 of 6 ─────────────────────────────────────────────────╮ ╭ Why · request 20:43:05 ─────────────────────╮
│  time     origin          target          verdict     tokens     ms│ │ 1 · request                                 │
│▸ 20:43:05 proxy           local:qwen8b    ✗ failed      3.3k   1.4s│ │   class    subagent · session a41f          │
│  20:42:28 local_review    local:qwen8b    ✗ failed     61.0k  512ms│ │   origin   proxy                            │
│  20:41:51 local_summarize local:qwen8b    ⚠ repaired    6.6k   4.2s│ │   tokens   3.2k in · 90 out · 1.4s          │
│  20:41:14 local_review    local:spark     ‖ paused         0    3ms│ │                                             │
│  20:40:37 local_explore   local:qwen8b    ok           24.1k  18.9s│ │ 2 · route                                   │
│  20:40:00 local_ask       local:qwen8b    ok            2.1k   2.4s│ │   rule     routes[1]                        │
│                                                                    │ │   reason   requested by proxy               │
│                                                                    │ │   target   local:qwen8b                     │
│                                                                    │ │                                             │
│                                                                    │ │ 3 · outcome                                 │
│                                                                    │ │   verdict  ✗ failed                         │
│                                                                    │ │   detail   escalated after a guard failure  │
│                                                                    │ │   guard    tool_use Read: input failed its  │
│                                                                    │ │            schema: missing file_path        │
│                                                                    │ │   moved to claude:sonnet                    │
│                                                                    │ │   saved    – not answered locally           │
│                                                                    │ │                                             │
│                                                                    │ │ id 7f3a9c0e05                               │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
│                                                                    │ │                                             │
╰────────────────────────────────────────────────────────────────────╯ ╰─────────────────────────────────────────────╯
1-6 screens  ↑↓ select  / filter  p pause local  r refresh  ? help  q quit
"#);
    assert!(has_fg(&buffer, theme::RED), "a failed guard verdict is red");
    app.compact = true;
    let (text, _) = render(&app, 80, 24);
    assert!(text.contains("guard    tool_use Read"), "{text}");
}

fn shadow_proposal() -> Proposal {
    Proposal {
        id: "p-77aa01c2e9f0".to_owned(),
        created_ms: T0,
        title: "Send auxiliary to local:qwen8b first".to_owned(),
        rationale: "shadow replay matched Claude on 18 of 20 captured requests".to_owned(),
        evidence: vec!["s-5e0d".to_owned(), "7f3a9c0e01".to_owned()],
        target_file: ProposalTarget::User,
        diff: "-to = [\"claude:haiku\"]\n+to = [\"local:qwen8b\", \"claude:haiku\"]\n".to_owned(),
        new_toml: String::new(),
        base_hash: String::new(),
        state: ProposalState::Open,
    }
}

fn shadow_run() -> ShadowRun {
    let sample = |id: &str, agreed: bool, reason: &str| ShadowSample {
        capture_id: id.to_owned(),
        agreed,
        reason: reason.to_owned(),
    };
    ShadowRun {
        id: "s-5e0d".to_owned(),
        target: local("qwen8b"),
        class: RequestClass::Auxiliary,
        ts_ms: T0,
        samples: 20,
        agreed: 18,
        agreement: 0.9,
        details: vec![
            sample("c-01", true, "jaccard 0.61"),
            sample("c-02", false, "jaccard 0.12 below 0.35"),
            sample("c-03", false, "cut off at max_tokens"),
        ],
    }
}

#[test]
fn proposals_detail_shows_the_cited_shadow_run() {
    let mut app = overview_app();
    app.now_ms = T0 + 60_000;
    app.set_proposals(vec![shadow_proposal()]);
    app.on_key(key(KeyCode::Char('4')));
    let (text, _) = render(&app, 120, 32);
    assert!(
        text.contains("shadow run not loaded; press r to refresh"),
        "{text}"
    );
    app.on_event(Event::ShadowFinished(shadow_run()));
    let (text, _) = render(&app, 120, 32);
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals   5 Incidents   6 Plugins

╭ Proposals · 1 ──────────────────────────────────────────╮ ╭ Proposal p-77aa01c2e9f0 ───────────────────────────────╮
│  state    title                          evidence    age│ │ Send auxiliary to local:qwen8b first                   │
│▸ open     Send auxiliary to local:qwen8b        2     1m│ │ open · user config · 2 traces of evidence              │
│                                                         │ │                                                        │
│                                                         │ │ shadow replay matched Claude on 18 of 20 captured      │
│                                                         │ │ requests                                               │
│                                                         │ │                                                        │
│                                                         │ │   shadow   s-5e0d · local:qwen8b · auxiliary           │
│                                                         │ │   agreed   18 of 20 (90%)                              │
│                                                         │ │   ✗ c-02   jaccard 0.12 below 0.35                     │
│                                                         │ │   ✗ c-03   cut off at max_tokens                       │
│                                                         │ │                                                        │
│                                                         │ │ -to = ["claude:haiku"]                                 │
│                                                         │ │ +to = ["local:qwen8b", "claude:haiku"]                 │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
│                                                         │ │                                                        │
╰─────────────────────────────────────────────────────────╯ ╰────────────────────────────────────────────────────────╯
1-6 screens  ↑↓ select  a approve  x reject  p pause local  r refresh  ? help  q quit
"#);
    app.compact = true;
    let (text, _) = render(&app, 80, 24);
    assert!(text.contains("agreed   18 of 20 (90%)"), "{text}");
}

fn plugins_app() -> App {
    use turbid_core::claude_plugins::{ClaudePlugin, Component, Inventory, McpServer, Origin};
    let comp = |n: &str| Component {
        name: n.to_owned(),
        description: "Use when it fits".to_owned(),
    };
    let plugin = |name: &str, origin: Origin, skills: &[&str], mcp: bool| ClaudePlugin {
        name: name.to_owned(),
        key_name: name.to_owned(),
        origin,
        version: Some("1.0.0".to_owned()),
        description: Some(format!("The {name} plugin.")),
        root: format!("/home/andrey/.claude/plugins/{name}").into(),
        enabled: true,
        skills: skills.iter().map(|s| comp(s)).collect(),
        commands: vec![],
        agents: vec![],
        hook_events: if name == "fleetmates" {
            vec!["SessionStart".to_owned()]
        } else {
            vec![]
        },
        mcp: if mcp {
            vec![McpServer {
                name: "docs".to_owned(),
                config: serde_json::json!({"command": "node"}),
            }]
        } else {
            vec![]
        },
        notes: vec![],
    };
    let mut legal = plugin("legal", Origin::Synced, &["triage-nda"], false);
    legal.enabled = false;
    let mut app = overview_app();
    app.screen = Screen::Plugins;
    app.local_window = Some(40960);
    app.set_plugins(
        Inventory {
            plugins: vec![
                plugin(
                    "fleetmates",
                    Origin::Marketplace("fleetmates".to_owned()),
                    &["brainstorming", "writing-plans", "phase-gate"],
                    false,
                ),
                legal,
                plugin("productivity", Origin::Synced, &["start", "update"], true),
            ],
            problems: vec![],
        },
        turbid_core::config::ClaudePluginsConfig {
            local_mcp: vec!["productivity".to_owned()],
            claude_off: vec!["productivity".to_owned()],
            ..Default::default()
        },
    );
    app
}

#[test]
fn plugins_screen_shows_routes_mcp_and_cost() {
    let mut app = plugins_app();
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Down));
    let (text, buffer) = render(&app, 120, 24);
    for want in [
        "6 Plugins",
        "local listing ~53 tokens (0% of 40960)",
        "fleetmates",
        "fleetmates",
        "left out",
        "1 on",
        "starts in local-only runs",
        "l local  c claude  m local MCP",
    ] {
        assert!(text.contains(want), "missing {want}:\n{text}");
    }
    assert!(has_fg(&buffer, theme::TEAL), "local routes are teal");
    app.compact = true;
    let (compact, _) = render(&app, 80, 24);
    app.compact = false;
    for want in [
        "fleetmates",
        "productivity",
        "left out",
        "l local  c claude  m MCP",
    ] {
        assert!(
            compact.contains(want),
            "missing {want} in compact:\n{compact}"
        );
    }
    let (plain, buffer) = render(
        &App {
            no_color: true,
            ..app
        },
        120,
        24,
    );
    assert!(plain.contains("fleetmates"));
    assert_no_colour(&buffer);
}

#[test]
fn plugins_title_counts_only_what_loads_locally() {
    let mut app = plugins_app();
    app.local_window = Some(400);
    app.plugin_config.local_off = vec!["fleetmates".to_owned()];
    let (text, _) = render(&app, 120, 24);
    assert!(
        text.contains("local listing ~20 tokens (5% of 400)"),
        "{text}"
    );
}

#[test]
fn overview_shows_todays_gates() {
    let mut app = overview_app();
    let (text, _) = render(&app, 120, 32);
    assert!(!text.contains("gates"), "{text}");
    app.gates = Some("3 · 67% first try".into());
    let (text, _) = render(&app, 120, 32);
    assert!(text.contains("│ gates         3 · 67% first try"), "{text}");
    // The Today panel grew by the line: cost avoided is still inside it.
    assert!(text.contains("│ cost avoided"), "{text}");
}

/// With the desktop GPU paused, a backend on another host stays ready, and a tunnelled one
/// shows how it is reached.
#[test]
fn a_remote_backend_is_not_paused_and_shows_its_tunnel() {
    let mut app = app();
    let qe = backend("qe", BackendKind::Qe, "qe");
    let mut dgx = backend("dgx", BackendKind::Vllm, "qwen3-32b");
    dgx.remote = true;
    dgx.tunnel = Some("via ssh dgx: up".to_owned());
    let mut s = status(vec![qe, dgx]);
    s.gpu_paused = Some("steam is using 6144 MB of VRAM".to_owned());
    app.set_status(Some(s));
    let (text, _) = render(&app, 120, 32);
    let line = |name: &str| {
        text.lines()
            .find(|l| l.contains(&format!(" {name} ")) && l.contains('│'))
            .unwrap_or_else(|| panic!("no row for {name}:\n{text}"))
            .to_owned()
    };
    assert!(line("qe").contains("paused"), "{text}");
    assert!(line("dgx").contains("ready"), "{text}");
    assert!(text.contains("via ssh dgx: up"), "{text}");
}
