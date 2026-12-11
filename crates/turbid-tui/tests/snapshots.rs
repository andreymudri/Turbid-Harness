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
use turbid_core::probe::{ProbeResult, Scorecard};
use turbid_core::protocol::{BackendStatus, StatusReport, TraceRecord, Verdict};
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
 1 Overview   2 Traffic   3 Probes   4 Proposals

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
1-4 screens  p pause local  r refresh  ? help  q quit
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
 1 Overview   2 Traffic   3 Probes   4 Proposals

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
1-4 screens  ↑↓ select  / filter  p pause local  r refresh  ? help  q quit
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










1-4 screens  p pause local  ? help  q quit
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
    for k in ["1", "2", "3", "4", "/", "p", "r", "a x", "?", "q"] {
        assert!(text.contains(k), "{k} missing in help");
    }
    insta::assert_snapshot!(text, @r#"
 turbid  v0.1.0  mode AUTO  auth subscription  repo /home/andrey/code/turbid/.turbid.toml            ● daemon up 2h14m
 1 Overview   2 Traffic   3 Probes   4 Proposals

╭ Backends ─────────────────────────────────────────────────────────────────────╮ ╭ Today ───────────────────────────╮
│  backend   kind      model                           ctx  slots queue state   │ │ requests      5                  │
│● qwen8b    ollama    qwen3-8b-abliterated:Q4_K_M     32k  1/1   2     busy    │ │ kept local    3 / 5 · 60%        │
│◐ spark     llama.cpp qwen3.6-27b                     128k 0/4   –     paused  │ │ ■■■■■■■■■■■■■■■■■■■■□□□□□□□□□□□□ │
│                      GPU held╭ Keys ────────────────────────────────────────────────╮ens local  32.7k              │
╰──────────────────────────────│  1       Overview                                    │t avoided  $0.12              │
╭ Recent traffic ──────────────│  2       Traffic                                     │──────────────────────────────╯
│  time     origin             │  3       Probes                                      │tures ────────────────────────╮
│  20:42:28 local_review       │  4       Proposals                                   │ocal_agents                   │
│  20:41:51 local_summarize    │  tab     switch screen                               │ault                          │
│  20:41:14 local_review       │  ↑↓ j k  select a row                                │pu_scheduler                  │
│  20:40:37 local_explore      │  /       filter requests (Traffic)                   │epo_trust                     │
│  20:40:00 local_ask          │  p       pause local models; Claude does the work    │ache_sticky                   │
│                              │  r       refresh now                                 │uota_routing                  │
│                              │  r       re-probe the selected target (Probes)       │uner                          │
│                              │  a x     approve / reject, then y (Proposals)        │rivacy_routing                │
│                              │  esc     dismiss an error                            │ocket_activation              │
│                              │  ?       this help                                   │tel                           │
│                              │  q       quit                                        │elf_repair       manual       │
│                              │                                                      │elf_update       notify       │
│                              │  Any key closes this help.                           │                              │
│                              ╰──────────────────────────────────────────────────────╯                              │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
│                                                                               │ │                                  │
╰───────────────────────────────────────────────────────────────────────────────╯ ╰──────────────────────────────────╯
1-4 screens  p pause local  r refresh  ? help  q quit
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








1-4 screens  / filter  p pause local  ? help  q quit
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
 1 Overview   2 Traffic   3 Probes   4 Proposals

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
1-4 screens  ↑↓ select  r re-probe  p pause local  ? help  q quit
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
 1 Overview   2 Traffic   3 Probes   4 Proposals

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
1-4 screens  ↑↓ select  r re-probe  p pause local  ? help  q quit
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








1-4 screens  ↑↓ select  r re-probe  p pause local  ? help  q quit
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
 1 Overview   2 Traffic   3 Probes   4 Proposals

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
1-4 screens  ↑↓ select  a approve  x reject  p pause local  r refresh  ? help  q quit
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








1-4 screens  ↑↓ select  a approve  x reject  p pause local  ? help  q quit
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
 1 Overview   2 Traffic   3 Probes   4 Proposals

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
1-4 screens  ↑↓ select  / filter  p pause local  r refresh  ? help  q quit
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
 1 Overview   2 Traffic   3 Probes   4 Proposals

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
1-4 screens  p pause local  r refresh  ? help  q quit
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









1-4 screens  p pause local  ? help  q quit
"#);
}
