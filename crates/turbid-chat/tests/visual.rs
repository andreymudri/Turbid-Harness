//! The C4 look: turn separators, the route rail, folded tool runs and earlier sessions, the
//! streaming cursor, the status bar blocks, the header and the right column.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Modifier;
use serde_json::{Value, json};
use turbid_chat::state::{ChatState, Msg, update};
use turbid_chat::view;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::Inbound;
use turbid_tui::theme::{AMBER, ChatTheme, INLINE_CODE, TEAL};

fn key(code: KeyCode, m: KeyModifiers) -> Msg {
    Msg::Key(KeyEvent::new(code, m))
}

fn line(v: Value) -> Msg {
    Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v))))
}

fn on(theme: ChatTheme, route: &str) -> ChatState {
    let mut s = ChatState::new(theme, route);
    s.routes = vec!["claude".into(), "local:qwen".into()];
    attach(&mut s, route);
    s
}

/// The order a relaunch really takes: the route attaches, the engine drains the old child
/// and lets it go, then the new child starts.
fn attach(s: &mut ChatState, route: &str) {
    attached_only(s, route);
    update(s, Msg::Engine(EngineEvent::Switched));
    update(s, Msg::Engine(EngineEvent::Ready(Box::default())));
}

/// Attached, but the old child's last lines are still being drained.
fn attached_only(s: &mut ChatState, route: &str) {
    update(
        s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
}

fn send(s: &mut ChatState, text: &str) {
    for c in text.chars() {
        update(s, key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    update(s, key(KeyCode::Enter, KeyModifiers::NONE));
}

fn say(s: &mut ChatState, id: &str, text: &str) {
    update(
        s,
        line(
            json!({"type": "assistant", "message": {"id": id, "content": [{"type": "text", "text": text}]}}),
        ),
    );
}

fn result(s: &mut ChatState, ms: u64, cost: f64, out: u64) {
    update(
        s,
        line(
            json!({"type": "result", "subtype": "success", "duration_ms": ms, "total_cost_usd": cost, "usage": {"output_tokens": out}}),
        ),
    );
}

/// Two tool calls, both finished, then the answer.
fn tools_then_answer(s: &mut ChatState) {
    update(
        s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [
                {"type": "tool_use", "id": "t1", "name": "Grep", "input": {"pattern": "split"}},
                {"type": "tool_use", "id": "t2", "name": "Read", "input": {"file_path": "/x/config.rs"}}
            ]}}),
        ),
    );
    update(
        s,
        line(
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "config.rs:12"},
                {"type": "tool_result", "tool_use_id": "t2", "content": "SECRET FILE BODY"}
            ]}}),
        ),
    );
    say(s, "a2", "The key is split on every dot.");
}

/// Claude Code's answer to `get_context_usage` for the current session.
fn context(s: &mut ChatState, total: u64, max: u64) {
    let epoch = s.context_epoch;
    update(
        s,
        Msg::ContextUsage {
            epoch,
            usage: Ok(
                json!({"totalTokens": total, "maxTokens": max, "rawMaxTokens": max,
                "percentage": total as f64 * 100.0 / max as f64,
                "categories": [
                    {"name": "System prompt", "tokens": total / 4, "kind": "used"},
                    {"name": "Messages", "tokens": total - total / 4, "kind": "used"},
                    {"name": "Free space", "tokens": max - total, "kind": "free"}]}),
            ),
        },
    );
}

/// A plan, so the right column has something to show.
fn plan(s: &mut ChatState) {
    update(
        s,
        line(
            json!({"type": "assistant", "message": {"id": "p1", "content": [{"type": "tool_use", "id": "tp", "name": "TodoWrite", "input": {"todos": [
                {"content": "one step", "status": "pending", "activeForm": "Stepping"}]}}]}}),
        ),
    );
}

fn draw(s: &mut ChatState, w: u16, h: u16) -> Buffer {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    update(s, Msg::Resize(w, h));
    t.draw(|f| view::draw(f, s)).unwrap();
    t.backend().buffer().clone()
}

fn text(b: &Buffer) -> String {
    let w = b.area.width as usize;
    b.content
        .chunks(w)
        .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first cell whose row contains `needle`, at column `x`.
fn cell_in_row<'b>(b: &'b Buffer, needle: &str, x: u16) -> &'b ratatui::buffer::Cell {
    let w = b.area.width as usize;
    let rows: Vec<String> = b
        .content
        .chunks(w)
        .map(|r| r.iter().map(|c| c.symbol()).collect())
        .collect();
    let y = rows.iter().position(|r| r.contains(needle)).expect(needle);
    &b[(x, u16::try_from(y).unwrap())]
}

#[test]
fn a_turn_starts_with_its_route_duration_and_cost() {
    let mut s = on(ChatTheme::dark(), "claude");
    send(&mut s, "fix the parser");
    say(&mut s, "m1", "Fixed.");
    result(&mut s, 41_000, 0.04, 120);
    let shown = text(&draw(&mut s, 100, 30));
    assert!(shown.contains("── 1 · claude · 41s · $0.04 ──"), "{shown}");
    assert!(shown.contains("◉ fix the parser"), "{shown}");
}

#[test]
fn a_local_turn_is_free_whatever_price_claude_code_puts_on_it() {
    let mut s = on(ChatTheme::dark(), "local:qwen");
    send(&mut s, "map the config");
    say(&mut s, "m1", "Here.");
    result(&mut s, 2_000, 0.50, 10);
    let shown = text(&draw(&mut s, 100, 30));
    assert!(
        shown.contains("── 1 · local qwen · 2s · free ──"),
        "{shown}"
    );
    assert!(
        shown.contains("$0.00"),
        "the session cost stays at zero: {shown}"
    );
    assert_eq!(s.status.cost_usd, 0.0);
}

#[test]
fn the_rail_takes_the_colour_of_the_route_each_turn_ran_on() {
    let mut s = on(ChatTheme::dark(), "claude");
    send(&mut s, "on claude");
    say(&mut s, "m1", "amber answer");
    result(&mut s, 1_000, 0.01, 5);
    send(&mut s, "/route local:qwen");
    attach(&mut s, "local:qwen");
    send(&mut s, "on local");
    say(&mut s, "m2", "teal answer");
    let b = draw(&mut s, 100, 30);
    assert_eq!(cell_in_row(&b, "amber answer", 0).fg, AMBER);
    assert_eq!(cell_in_row(&b, "teal answer", 0).fg, TEAL);
    assert_eq!(cell_in_row(&b, "on local", 0).symbol(), "◉");
    // Claude -> local keeps the session, and the separator says so.
    assert!(
        text(&b).contains("switched from claude, same session"),
        "{}",
        text(&b)
    );
}

#[test]
fn after_a_switch_to_claude_the_local_turns_fold_and_say_they_were_not_sent() {
    let mut s = on(ChatTheme::dark(), "local:qwen");
    send(&mut s, "a secret prompt");
    say(&mut s, "m1", "LOCAL ANSWER BODY\nsecond line");
    result(&mut s, 3_000, 0.0, 10);
    send(&mut s, "/route claude");
    attach(&mut s, "claude");
    send(&mut s, "next");
    let shown = text(&draw(&mut s, 100, 30));
    assert!(
        shown.contains("2 · claude · … · new session: nothing from the local turns was sent"),
        "{shown}"
    );
    assert!(
        shown.contains("◉ a secret prompt"),
        "the prompt stays visible: {shown}"
    );
    assert!(
        shown.contains("0 tools · 2-line answer · earlier session, not sent"),
        "{shown}"
    );
    assert!(!shown.contains("LOCAL ANSWER BODY"), "folded: {shown}");
    // Opening it shows it again; nothing is sent.
    update(&mut s, key(KeyCode::Up, KeyModifiers::ALT));
    let fx = update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(fx.is_empty(), "{fx:?}");
    assert!(text(&draw(&mut s, 100, 30)).contains("LOCAL ANSWER BODY"));
}

#[test]
fn finished_tool_runs_fold_and_open_with_alt_up_and_enter() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "look");
    tools_then_answer(&mut s);
    let shown = text(&draw(&mut s, 100, 30));
    assert!(shown.contains("┃ ▸ 2 tools  ✓ Grep  ✓ Read"), "{shown}");
    assert!(!shown.contains("SECRET FILE BODY"), "{shown}");
    // Alt+Up selects the run; Enter on the empty input opens it instead of sending.
    update(&mut s, key(KeyCode::Up, KeyModifiers::ALT));
    assert!(text(&draw(&mut s, 100, 30)).contains("⏎ open"));
    let fx = update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(fx.is_empty(), "nothing sent: {fx:?}");
    let shown = text(&draw(&mut s, 100, 30));
    assert!(shown.contains("▾ 2 tools"), "{shown}");
    assert!(shown.contains("SECRET FILE BODY"), "{shown}");
    // Esc lets go of the selection; the next Enter with text sends as usual.
    update(&mut s, key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(s.transcript.selected, None);
    send(&mut s, "x");
    assert!(s.busy);
}

#[test]
fn a_running_tool_run_starts_closed() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "look");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test"}}
            ]}}),
        ),
    );
    // Closed from the start: the header names the tool; Alt+Up and Enter open it.
    let shown = text(&draw(&mut s, 100, 30));
    assert!(shown.contains("▸ 1 tool"), "{shown}");
    assert!(!shown.contains("Bash(cargo test)"), "{shown}");
    update(&mut s, key(KeyCode::Up, KeyModifiers::ALT));
    update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(text(&draw(&mut s, 100, 30)).contains("Bash(cargo test)"));
}

#[test]
fn ctrl_o_opens_every_fold() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "look");
    tools_then_answer(&mut s);
    update(&mut s, key(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(text(&draw(&mut s, 100, 40)).contains("SECRET FILE BODY"));
}

#[test]
fn streaming_text_ends_with_a_cursor_that_goes_when_the_block_ends() {
    let mut s = on(ChatTheme::dark(), "claude");
    send(&mut s, "hi");
    let ev = |e: Value| line(json!({"type": "stream_event", "event": e}));
    update(
        &mut s,
        ev(json!({"type": "message_start", "message": {"id": "m1"}})),
    );
    update(
        &mut s,
        ev(
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        ),
    );
    update(
        &mut s,
        ev(
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}}),
        ),
    );
    let b = draw(&mut s, 80, 20);
    assert!(text(&b).contains("Hello▌"), "{}", text(&b));
    let cur = cell_in_row(&b, "Hello▌", 7);
    assert_eq!(cur.symbol(), "▌");
    assert_eq!(cur.fg, AMBER);
    update(
        &mut s,
        ev(json!({"type": "content_block_stop", "index": 0})),
    );
    assert!(!text(&draw(&mut s, 80, 20)).contains('▌'));
}

#[test]
fn the_status_bar_is_blocks_with_a_context_meter() {
    let mut s = on(ChatTheme::dark(), "claude");
    send(&mut s, "hi");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "model": "claude-sonnet-5-5", "content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 60000, "cache_read_input_tokens": 40000, "output_tokens": 0}}}),
        ),
    );
    // Before Claude Code says how big the window is: the count only, never a guessed percent.
    let shown = text(&draw(&mut s, 120, 30));
    let last = shown.lines().last().unwrap();
    assert!(last.contains(" ctx 100.0k "), "{last}");
    assert!(!last.contains('%'), "{last}");
    context(&mut s, 100_000, 200_000);
    let b = draw(&mut s, 120, 30);
    let shown = text(&b);
    let last = shown.lines().last().unwrap();
    assert!(
        last.starts_with(" CLAUDE  claude-sonnet-5-5  default  ctx ━━━━━━━━━━ 50% of 200.0k "),
        "{last}"
    );
    let badge = &b[(1, 29)];
    assert_eq!(badge.bg, AMBER);
    // Half the meter in the route colour, half empty.
    let x = last.find("ctx").unwrap();
    let meter_start = u16::try_from(last[..x].chars().count() + 4).unwrap();
    assert_eq!(b[(meter_start, 29)].fg, AMBER);
    assert_ne!(b[(meter_start + 9, 29)].fg, AMBER);
}

#[test]
fn a_local_route_shows_no_context_percent_it_cannot_know() {
    let mut s = on(ChatTheme::dark(), "local:qwen");
    send(&mut s, "hi");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 9000, "output_tokens": 0}}}),
        ),
    );
    let shown = text(&draw(&mut s, 120, 30));
    let last = shown.lines().last().unwrap();
    assert!(last.starts_with(" LOCAL QWEN "), "{last}");
    assert!(!last.contains('%'), "{last}");
}

#[test]
fn the_header_names_project_branch_session_and_cost() {
    let mut s = on(ChatTheme::plain(), "claude");
    s.project = "turbid-harness".into();
    s.branch = Some("main".into());
    update(
        &mut s,
        line(
            json!({"type": "system", "subtype": "init", "session_id": "3f9c1a2b-0000", "model": "m"}),
        ),
    );
    send(&mut s, "hi");
    result(&mut s, 1_000, 0.31, 5);
    update(&mut s, Msg::Tick(192_000));
    let shown = text(&draw(&mut s, 100, 30));
    let first = shown.lines().next().unwrap();
    assert!(
        first.starts_with("◆ turbid  turbid-harness · main"),
        "{first}"
    );
    assert!(
        first
            .trim_end()
            .ends_with("session 3f9c1a2b · ↑0 ↓5 · 3m12s · $0.31"),
        "{first}"
    );
    // No header when the terminal is short: the transcript needs the row more.
    assert!(!text(&draw(&mut s, 100, 12)).contains("◆ turbid"));
}

#[test]
fn the_right_column_shows_plan_routes_pace_and_context_in_boxes() {
    let mut s = on(ChatTheme::dark(), "claude");
    send(&mut s, "one");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 76000, "output_tokens": 0}}}),
        ),
    );
    result(&mut s, 2_000, 0.01, 300);
    send(&mut s, "/route local:qwen");
    attach(&mut s, "local:qwen");
    send(&mut s, "two");
    result(&mut s, 1_000, 0.0, 100);
    send(&mut s, "/route claude");
    attach(&mut s, "claude");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m2", "content": [{"type": "text", "text": "x"}], "usage": {"input_tokens": 76000, "output_tokens": 0}}}),
        ),
    );
    context(&mut s, 76_000, 200_000);
    let b = draw(&mut s, 140, 40);
    let shown = text(&b);
    for want in [
        "╭─ routes ",
        " session ─╮",
        "■ local 25%",
        "■ claude 75%",
        "by tokens · 1 local, 1 claude",
        "╭─ pace ",
        "100 tok/s",
        "peak 100",
        "╭─ context ",
        "76.0k of 200.0k",
        "Messages",
    ] {
        assert!(shown.contains(want), "{want:?} missing:\n{shown}");
    }
    // No plan, no box for it.
    assert!(!shown.contains("╭─ plan"), "{shown}");
    // Every box closes.
    assert_eq!(shown.matches("╭─").count(), shown.matches("╰─").count());
    assert!(!text(&draw(&mut s, 100, 30)).contains("╭─ plan"));
}

#[test]
fn the_current_todo_stands_out_in_the_plan_box() {
    let mut s = on(ChatTheme::dark(), "claude");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "tool_use", "id": "t9", "name": "TodoWrite", "input": {"todos": [
                {"content": "find the split", "status": "completed", "activeForm": "Finding"},
                {"content": "quoted keys", "status": "in_progress", "activeForm": "Testing quoted keys"},
                {"content": "update docs", "status": "pending", "activeForm": "Updating"}
            ]}}]}}),
        ),
    );
    let b = draw(&mut s, 140, 40);
    let shown = text(&b);
    assert!(shown.contains(" 1 of 3 "), "{shown}");
    let cur = cell_in_row(&b, "Testing quoted keys", 110);
    assert_eq!(cur.bg, turbid_tui::theme::SELECTION);
}

fn panel_width(s: &mut ChatState, w: u16) -> usize {
    let b = draw(s, w, 30);
    let row: String = (0..w).map(|x| b[(x, 1)].symbol().to_owned()).collect();
    match row.find('╭') {
        Some(i) => row.chars().count() - row[..i].chars().count() + 1,
        None => 0,
    }
}

#[test]
fn the_panel_widens_narrows_and_hides_with_keys_and_is_saved() {
    let mut s = on(ChatTheme::plain(), "claude");
    plan(&mut s);
    assert_eq!(panel_width(&mut s, 160), 34);
    let fx = update(&mut s, key(KeyCode::Char('.'), KeyModifiers::ALT));
    assert_eq!(panel_width(&mut s, 160), 36);
    assert!(matches!(
        fx[..],
        [turbid_chat::state::Effect::SaveLayout {
            side_width: 36,
            side_hidden: false
        }]
    ));
    for _ in 0..40 {
        update(&mut s, key(KeyCode::Char(','), KeyModifiers::ALT));
    }
    assert_eq!(panel_width(&mut s, 160), turbid_chat::state::SIDE_MIN);
    for _ in 0..80 {
        update(&mut s, key(KeyCode::Char('.'), KeyModifiers::ALT));
    }
    // The transcript keeps 60 columns.
    assert_eq!(panel_width(&mut s, 160), 100);
    // A narrower terminal narrows it without forgetting the choice.
    assert_eq!(panel_width(&mut s, 130), 70);
    update(&mut s, key(KeyCode::Char('p'), KeyModifiers::ALT));
    assert_eq!(panel_width(&mut s, 160), 0);
    update(&mut s, key(KeyCode::Char('p'), KeyModifiers::ALT));
    assert!(panel_width(&mut s, 160) > 0);
}

#[test]
fn dragging_the_panel_edge_resizes_it() {
    use turbid_chat::state::MouseKind;
    let mut s = on(ChatTheme::plain(), "claude");
    plan(&mut s);
    assert_eq!(panel_width(&mut s, 160), 34);
    let edge = s.side_at.unwrap();
    assert_eq!(edge, 160 - 34);
    update(
        &mut s,
        Msg::Mouse {
            kind: MouseKind::Down,
            col: edge + 1,
            row: 0,
        },
    );
    update(
        &mut s,
        Msg::Mouse {
            kind: MouseKind::Drag,
            col: edge - 10,
            row: 0,
        },
    );
    let fx = update(
        &mut s,
        Msg::Mouse {
            kind: MouseKind::Up,
            col: edge - 10,
            row: 0,
        },
    );
    assert_eq!(panel_width(&mut s, 160), 44);
    assert_eq!(fx.len(), 1, "saved once, on release");
    // A drag that did not start on the edge does nothing.
    update(
        &mut s,
        Msg::Mouse {
            kind: MouseKind::Down,
            col: 5,
            row: 0,
        },
    );
    update(
        &mut s,
        Msg::Mouse {
            kind: MouseKind::Drag,
            col: 50,
            row: 0,
        },
    );
    assert_eq!(panel_width(&mut s, 160), 44);
}

#[test]
fn the_layout_file_round_trips_privately_and_ignores_junk() {
    let dir = tempfile::tempdir().unwrap();
    let path = turbid_chat::run::layout_file(&dir.path().join("chat.db"));
    assert_eq!(turbid_chat::run::load_layout(&path), None);
    turbid_chat::run::save_layout(&path, 48, true).unwrap();
    assert_eq!(turbid_chat::run::load_layout(&path), Some((48, true)));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    std::fs::write(&path, "not json").unwrap();
    assert_eq!(turbid_chat::run::load_layout(&path), None);
    std::fs::write(&path, r#"{"side_width": 3}"#).unwrap();
    assert_eq!(
        turbid_chat::run::load_layout(&path),
        Some((turbid_chat::state::SIDE_MIN, false))
    );
}

#[test]
fn without_colour_every_distinction_still_reads() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "one");
    result(&mut s, 2_000, 0.01, 200);
    send(&mut s, "/route local:qwen");
    attach(&mut s, "local:qwen");
    send(&mut s, "two");
    result(&mut s, 1_000, 0.0, 300);
    let b = draw(&mut s, 140, 30);
    for c in &b.content {
        assert_eq!(
            c.fg,
            ratatui::style::Color::Reset,
            "no colour at {:?}",
            c.symbol()
        );
        assert_eq!(c.bg, ratatui::style::Color::Reset);
    }
    let shown = text(&b);
    // The route share by glyph, the route badge by reverse video.
    assert!(shown.contains('░') && shown.contains('█'), "{shown}");
    assert!(b[(1, 29)].modifier.contains(Modifier::REVERSED));
}

#[test]
fn a_search_hit_inside_a_folded_turn_opens_it() {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    send(&mut s, "first");
    say(&mut s, "m1", "NEEDLE deep in the local answer");
    result(&mut s, 1_000, 0.0, 5);
    send(&mut s, "/route claude");
    attach(&mut s, "claude");
    assert!(!text(&draw(&mut s, 100, 30)).contains("NEEDLE"));
    update(&mut s, key(KeyCode::Char('f'), KeyModifiers::CONTROL));
    for c in "needle".chars() {
        update(&mut s, key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    assert!(text(&draw(&mut s, 100, 30)).contains("NEEDLE deep"));
}

/// Writes the C+ scene as HTML (cell colours kept) to `$SHOT_DIR`, for a screenshot.
#[test]
#[ignore = "writes a picture for people, run by hand"]
fn scene_to_html() {
    let Ok(dir) = std::env::var("SHOT_DIR") else {
        return;
    };
    let mut s = on(ChatTheme::dark(), "local:qwen3-8b");
    s.project = "turbid-harness".into();
    s.branch = Some("main".into());
    update(
        &mut s,
        line(
            json!({"type": "system", "subtype": "init", "session_id": "3f9c1a2b-77", "model": "qwen3-8b"}),
        ),
    );
    send(&mut s, "mapeia onde a config é lida");
    tools_then_answer(&mut s);
    result(&mut s, 41_000, 0.0, 900);
    send(&mut s, "/route claude");
    attach(&mut s, "claude");
    send(
        &mut s,
        "o parser quebra com ponto na chave. corrige e roda os testes",
    );
    say(
        &mut s,
        "c1",
        "## Causa\n\nA chave é dividida em todo ponto: `key.split('.')` ignora aspas.\n\n| entrada | antes | depois |\n|---|---|---|\n| `a.\"b.c\"` | 3 partes | 2 partes |\n",
    );
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "c2", "content": [
                {"type": "tool_use", "id": "e1", "name": "Edit", "input": {"file_path": "/nonexistent/config.rs", "old_string": "let parts = key.split('.');", "new_string": "// \"a.\\\"b.c\\\"\" é uma chave só\nlet parts = split_quoted(key, '.');"}}
            ]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "e1", "content": "ok"}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "c3", "model": "claude-sonnet-5-5", "content": [{"type": "tool_use", "id": "b1", "name": "Bash", "input": {"command": "cargo test -p turbid-core config"}}], "usage": {"input_tokens": 76000, "output_tokens": 0}}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "b1", "content": "test result: ok. 14 passed"}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "c5", "content": [{"type": "tool_use", "id": "td", "name": "TodoWrite", "input": {"todos": [
                {"content": "achar o split", "status": "completed", "activeForm": "Achando"},
                {"content": "rodar os testes", "status": "completed", "activeForm": "Rodando"},
                {"content": "teste com aspas escapadas", "status": "in_progress", "activeForm": "teste com aspas escapadas"},
                {"content": "atualizar docs", "status": "pending", "activeForm": "Atualizando"}
            ]}}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "td", "content": "ok"}]}}),
        ),
    );
    let ev = |e: Value| line(json!({"type": "stream_event", "event": e}));
    update(
        &mut s,
        ev(json!({"type": "message_start", "message": {"id": "c4"}})),
    );
    update(
        &mut s,
        ev(
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "Os 14 testes de config passaram. Falta o caso com aspas escapadas"}}),
        ),
    );
    update(&mut s, Msg::Tick(192_000));
    let b = draw(&mut s, 150, 45);
    let hex = |c: ratatui::style::Color, d: &str| match c {
        ratatui::style::Color::Rgb(r, g, b) => format!("#{r:02X}{g:02X}{b:02X}"),
        _ => d.to_owned(),
    };
    let mut html = String::from(
        "<!doctype html><meta charset=utf-8><body style=\"margin:0;background:#0E1116\"><pre style=\"margin:0;padding:12px;font:13px/18px 'JetBrains Mono','DejaVu Sans Mono',monospace;color:#C9D1D9;background:#0E1116\">",
    );
    let w = b.area.width as usize;
    for row in b.content.chunks(w) {
        for c in row {
            let mut style = format!(
                "color:{};background:{}",
                hex(c.fg, "#C9D1D9"),
                hex(c.bg, "transparent")
            );
            if c.modifier.contains(Modifier::BOLD) {
                style.push_str(";font-weight:700");
            }
            let sym = c
                .symbol()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            html.push_str(&format!("<span style=\"{style}\">{sym}</span>"));
        }
        html.push('\n');
    }
    html.push_str("</pre>");
    std::fs::write(format!("{dir}/scene.html"), html).unwrap();
}

fn turn_states(s: &ChatState) -> Vec<(usize, bool, Option<u64>)> {
    s.transcript
        .turns()
        .map(|t| (t.n, t.abandoned, t.duration_ms))
        .collect()
}

#[test]
fn a_same_session_switch_cuts_the_answer_in_flight_but_answers_queued_turns() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "in flight");
    send(&mut s, "/route local:qwen");
    // Typed while the local route starts: queued, sent to the same session later.
    send(&mut s, "queued");
    attach(&mut s, "local:qwen");
    result(&mut s, 5_000, 0.0, 10);
    assert_eq!(
        turn_states(&s),
        vec![(1, true, None), (2, false, Some(5_000))]
    );
    let shown = text(&draw(&mut s, 100, 30));
    assert!(shown.contains("── 1 · claude · not answered"), "{shown}");
    assert!(
        shown.contains("── 2 · local qwen · 5s · free · switched from claude, same session"),
        "{shown}"
    );
}

#[test]
fn a_failed_switch_goes_back_to_the_old_route_colour_and_says_so() {
    let mut s = on(ChatTheme::dark(), "claude");
    send(&mut s, "one");
    result(&mut s, 1_000, 0.01, 5);
    send(&mut s, "/route local:qwen");
    send(&mut s, "typed for local");
    update(&mut s, Msg::AttachFailed("no backend".into()));
    assert!(!s.transcript.local, "back on claude");
    send(&mut s, "after");
    let b = draw(&mut s, 100, 30);
    let shown = text(&b);
    assert!(
        shown.contains("── 2 · local qwen · not answered"),
        "{shown}"
    );
    assert!(
        shown.contains("── 3 · claude · … · could not switch to local:qwen"),
        "{shown}"
    );
    assert_eq!(cell_in_row(&b, "after", 0).fg, AMBER);
}

// Phase gate (C4) findings, each with the test that failed before its fix.

fn echo(s: &mut ChatState, uuid: &str, text: &str) {
    update(
        s,
        line(
            json!({"type": "user", "isReplay": true, "uuid": uuid, "message": {"role": "user", "content": text}}),
        ),
    );
}

fn local_turn_then_switch_to_claude() -> ChatState {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    send(&mut s, "a secret prompt");
    echo(&mut s, "u-local", "a secret prompt");
    say(&mut s, "m1", "LOCAL ANSWER");
    result(&mut s, 3_000, 0.0, 10);
    send(&mut s, "/route claude");
    s
}

#[test]
fn gate_the_switch_notices_are_not_folded_away() {
    let mut s = local_turn_then_switch_to_claude();
    let shown = text(&draw(&mut s, 100, 30));
    assert!(
        shown.contains("Now on Claude, in a fresh session"),
        "{shown}"
    );
    assert!(shown.contains("kept on this machine (not sent)"), "{shown}");
}

#[test]
fn gate_a_failed_switch_to_claude_gives_the_local_session_back() {
    let mut s = local_turn_then_switch_to_claude();
    update(&mut s, Msg::AttachFailed("no backend".into()));
    let shown = text(&draw(&mut s, 100, 30));
    assert!(shown.contains("Could not switch to claude"), "{shown}");
    assert!(
        shown.contains("LOCAL ANSWER"),
        "the local turns are this session again: {shown}"
    );
    assert!(!shown.contains("earlier session, not sent"), "{shown}");
    assert_eq!(
        s.transcript.user_messages(),
        vec![("u-local".to_owned(), "a secret prompt".to_owned())],
        "the running local session can be rewound again"
    );
}

#[test]
fn gate_claudes_first_echo_never_binds_to_a_local_prompt() {
    let mut s = local_turn_then_switch_to_claude();
    attach(&mut s, "claude");
    send(&mut s, "next");
    echo(&mut s, "u-claude", "next");
    assert_eq!(
        s.transcript.user_messages(),
        vec![("u-claude".to_owned(), "next".to_owned())]
    );
}

#[test]
fn gate_a_search_hit_in_a_one_tool_run_opens_it() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "look");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [{"type": "tool_use", "id": "t1", "name": "Grep", "input": {"pattern": "split"}}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "zqxw found here"}]}}),
        ),
    );
    say(&mut s, "a2", "answer");
    result(&mut s, 1_000, 0.01, 5);
    assert!(!text(&draw(&mut s, 100, 30)).contains("zqxw found"));
    update(&mut s, key(KeyCode::Char('f'), KeyModifiers::CONTROL));
    for c in "zqxw".chars() {
        update(&mut s, key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    assert!(text(&draw(&mut s, 100, 30)).contains("zqxw found"));
}

#[test]
fn gate_a_dropped_local_queue_is_not_marked_sent_by_claude() {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    s.routes.push("local:llama".into());
    send(&mut s, "/route local:llama");
    send(&mut s, "old local queued");
    send(&mut s, "/route claude");
    send(&mut s, "new for claude");
    attach(&mut s, "claude");
    let queued = |s: &ChatState, want: &str| {
        s.transcript.blocks.iter().find_map(|b| match &b.kind {
            turbid_chat::transcript::Kind::User { text, queued, .. } if text == want => {
                Some(*queued)
            }
            _ => None,
        })
    };
    assert_eq!(
        queued(&s, "new for claude"),
        Some(false),
        "this one was sent"
    );
    let dropped = s.transcript.blocks.iter().find_map(|b| match &b.kind {
        turbid_chat::transcript::Kind::User { text, dropped, .. } if text == "old local queued" => {
            Some(*dropped)
        }
        _ => None,
    });
    assert_eq!(dropped, Some(true), "this one never was sent");
    assert!(text(&draw(&mut s, 100, 30)).contains("(not sent)"));
}

#[test]
fn gate_a_queued_turn_survives_a_same_session_switch() {
    let mut s = on(ChatTheme::plain(), "claude");
    s.routes.push("local:llama".into());
    send(&mut s, "in flight");
    send(&mut s, "/route local:qwen");
    send(&mut s, "typed during switch");
    send(&mut s, "/route local:llama");
    let states = turn_states(&s);
    assert_eq!(states, vec![(1, true, None), (2, false, None)]);
    attach(&mut s, "local:llama");
    result(&mut s, 2_000, 0.0, 5);
    assert_eq!(
        turn_states(&s),
        vec![(1, true, None), (2, false, Some(2_000))]
    );
}

#[test]
fn gate_git_branch_reads_only_small_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    let git = dir.path().join(".git");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\r\n").unwrap();
    assert_eq!(
        turbid_chat::run::git_branch(dir.path()).as_deref(),
        Some("main")
    );
    std::fs::write(git.join("HEAD"), "ref: refs/heads/.invalid\n").unwrap();
    assert_eq!(
        turbid_chat::run::git_branch(dir.path()),
        None,
        "reftable placeholder"
    );
    std::fs::write(git.join("HEAD"), "x".repeat(10_000)).unwrap();
    assert_eq!(turbid_chat::run::git_branch(dir.path()), None, "too big");
    #[cfg(unix)]
    {
        std::fs::remove_file(git.join("HEAD")).unwrap();
        let ok = std::process::Command::new("mkfifo")
            .arg(git.join("HEAD"))
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            let (tx, rx) = std::sync::mpsc::channel();
            let p = dir.path().to_owned();
            std::thread::spawn(move || {
                let _ = tx.send(turbid_chat::run::git_branch(&p));
            });
            let got = rx.recv_timeout(std::time::Duration::from_secs(3));
            assert_eq!(got, Ok(None), "a FIFO must not hang the start");
        }
    }
}

#[test]
fn gate_without_colour_meters_and_pace_still_read() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "one");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 100000, "output_tokens": 0}}}),
        ),
    );
    result(&mut s, 1_000, 0.01, 100);
    context(&mut s, 100_000, 200_000);
    let shown = text(&draw(&mut s, 140, 40));
    let ctx_row = shown
        .lines()
        .find(|l| l.contains("│ █") && l.contains('─'))
        .unwrap_or_default();
    assert!(
        !ctx_row.is_empty(),
        "filled and empty parts differ: {shown}"
    );
    let bar = shown.lines().last().unwrap();
    assert!(bar.contains("ctx ━━━━━─────"), "{bar}");
    send(&mut s, "/route local:qwen");
    attach(&mut s, "local:qwen");
    send(&mut s, "two");
    result(&mut s, 1_000, 0.0, 300);
    let b = draw(&mut s, 140, 40);
    let shown = text(&b);
    // Pace is for local turns only, and without colour its bars are underlined.
    let pace_row = shown.lines().position(|l| l.contains("tok/s")).unwrap();
    let y = u16::try_from(pace_row).unwrap();
    let marks: Vec<bool> = (0..140)
        .map(|x| &b[(x, y)])
        .filter(|c| "▁▂▃▄▅▆▇█".contains(c.symbol()))
        .map(|c| c.modifier.contains(Modifier::UNDERLINED))
        .collect();
    assert_eq!(marks, vec![true], "{shown}");
}

#[test]
fn gate_altgr_characters_do_not_resize_the_panel() {
    let mut s = on(ChatTheme::plain(), "claude");
    plan(&mut s);
    let before = panel_width(&mut s, 160);
    let fx = update(
        &mut s,
        key(
            KeyCode::Char('>'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ),
    );
    assert!(fx.is_empty());
    assert_eq!(panel_width(&mut s, 160), before);
}

#[test]
fn gate_narrow_status_keeps_the_permission_hint() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "x");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "model": "claude-sonnet-5-5", "content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 1000, "output_tokens": 0}}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}, "tool_use_id": "t1"}}),
        ),
    );
    let shown = text(&draw(&mut s, 80, 24));
    assert!(
        shown.lines().last().unwrap().contains("esc to deny"),
        "{shown}"
    );
}

#[test]
fn gate_the_local_context_box_says_the_window_is_unknown() {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    send(&mut s, "hi");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 9000, "output_tokens": 0}}}),
        ),
    );
    // Claude Code does not know a local model's window: the count, never a percent.
    let shown = text(&draw(&mut s, 140, 40));
    let bar = shown.lines().last().unwrap();
    assert!(bar.contains("ctx 9.0k"), "{shown}");
    assert!(!bar.contains('%'), "{shown}");
    assert!(!shown.contains("╭─ context"), "{shown}");
}

#[test]
fn gate_a_long_plan_is_cut_and_the_other_boxes_stay() {
    let mut s = on(ChatTheme::plain(), "claude");
    let todos: Vec<Value> = (0..30)
        .map(|i| json!({"content": format!("step {i}"), "status": "pending", "activeForm": "x"}))
        .collect();
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "tool_use", "id": "t9", "name": "TodoWrite", "input": {"todos": todos}}]}}),
        ),
    );
    context(&mut s, 50_000, 200_000);
    let shown = text(&draw(&mut s, 140, 30));
    assert!(shown.contains("more"), "{shown}");
    assert!(shown.contains("╭─ context"), "{shown}");
}

#[test]
fn gate_a_drag_saves_only_on_release() {
    use turbid_chat::state::MouseKind;
    let mut s = on(ChatTheme::plain(), "claude");
    plan(&mut s);
    panel_width(&mut s, 160);
    let edge = s.side_at.unwrap();
    assert!(
        update(
            &mut s,
            Msg::Mouse {
                kind: MouseKind::Down,
                col: edge,
                row: 0,
            }
        )
        .is_empty()
    );
    assert!(
        update(
            &mut s,
            Msg::Mouse {
                kind: MouseKind::Drag,
                col: edge - 4,
                row: 0,
            }
        )
        .is_empty()
    );
    assert!(
        update(
            &mut s,
            Msg::Mouse {
                kind: MouseKind::Drag,
                col: edge - 8,
                row: 0,
            }
        )
        .is_empty()
    );
    assert_eq!(
        update(
            &mut s,
            Msg::Mouse {
                kind: MouseKind::Up,
                col: edge - 8,
                row: 0,
            }
        )
        .len(),
        1
    );
}

#[test]
fn gate_the_cursor_takes_the_local_colour_too() {
    let mut s = on(ChatTheme::dark(), "local:qwen");
    send(&mut s, "hi");
    let ev = |e: Value| line(json!({"type": "stream_event", "event": e}));
    update(
        &mut s,
        ev(json!({"type": "message_start", "message": {"id": "m1"}})),
    );
    update(
        &mut s,
        ev(
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": "Hello"}}),
        ),
    );
    let b = draw(&mut s, 80, 20);
    assert_eq!(cell_in_row(&b, "Hello▌", 7).fg, TEAL);
}

#[test]
fn gate_inline_code_is_highlighted_or_bold_without_colour() {
    for (theme, plain) in [(ChatTheme::dark(), false), (ChatTheme::plain(), true)] {
        let mut s = on(theme, "claude");
        send(&mut s, "hi");
        say(&mut s, "m1", "run `zz` now");
        let b = draw(&mut s, 80, 20);
        let w = b.area.width;
        let row: Vec<String> = b
            .content
            .chunks(w as usize)
            .map(|r| r.iter().map(|c| c.symbol()).collect())
            .collect();
        let y = row.iter().position(|r| r.contains("run zz now")).unwrap();
        let x = row[y].chars().position(|c| c == 'z').unwrap();
        let c = &b[(u16::try_from(x).unwrap(), u16::try_from(y).unwrap())];
        if plain {
            assert!(c.modifier.contains(Modifier::BOLD));
        } else {
            assert_eq!(c.fg, turbid_tui::theme::INLINE_CODE);
            assert_eq!(c.bg, turbid_tui::theme::INLINE_CODE_BG);
        }
    }
}

#[test]
fn gate_alt_up_and_down_walk_the_groups_and_a_fold_closes_again() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "look");
    tools_then_answer(&mut s);
    send(&mut s, "again");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "b1", "content": [{"type": "tool_use", "id": "t3", "name": "Glob", "input": {"pattern": "*.rs"}}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t3", "content": "a.rs"}]}}),
        ),
    );
    assert!(text(&draw(&mut s, 100, 40)).contains("▸ 1 tool"));
    say(&mut s, "b2", "done");
    let groups = s.transcript.foldables();
    assert_eq!(groups.len(), 2);
    update(&mut s, key(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(s.transcript.selected, Some(groups[1]));
    update(&mut s, key(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(s.transcript.selected, Some(groups[0]));
    update(&mut s, key(KeyCode::Down, KeyModifiers::ALT));
    assert_eq!(s.transcript.selected, Some(groups[1]));
    update(&mut s, key(KeyCode::Down, KeyModifiers::ALT));
    assert_eq!(s.transcript.selected, None);
}

#[test]
fn gate_an_opened_earlier_turn_closes_again() {
    let mut s = local_turn_then_switch_to_claude();
    attach(&mut s, "claude");
    update(&mut s, key(KeyCode::Up, KeyModifiers::ALT));
    update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(text(&draw(&mut s, 100, 30)).contains("LOCAL ANSWER"));
    update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!text(&draw(&mut s, 100, 30)).contains("LOCAL ANSWER"));
}

#[test]
fn gate_the_layout_file_refuses_links_and_big_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = turbid_chat::run::layout_file(&dir.path().join("chat.db"));
    std::fs::write(&path, r#"{"side_width": 9999}"#).unwrap();
    assert_eq!(turbid_chat::run::load_layout(&path), Some((400, false)));
    std::fs::write(&path, " ".repeat(5000)).unwrap();
    assert_eq!(turbid_chat::run::load_layout(&path), None);
    #[cfg(unix)]
    {
        let real = dir.path().join("real.json");
        std::fs::write(&real, r#"{"side_width": 40}"#).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert_eq!(turbid_chat::run::load_layout(&path), None);
    }
    assert!(turbid_chat::run::save_layout(&dir.path().join("missing/x.json"), 30, false).is_err());
}

// Refutation round (C4): what the first fixes still let through.

#[test]
fn gate_a_local_echo_during_a_switch_never_becomes_a_claude_rewind_point() {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    send(&mut s, "local in flight");
    send(&mut s, "/route claude");
    send(&mut s, "for claude");
    // The old local engine still echoes its message while Claude starts.
    echo(&mut s, "u-local", "local in flight");
    attach(&mut s, "claude");
    echo(&mut s, "u-claude", "for claude");
    let ids: Vec<String> = s
        .transcript
        .user_messages()
        .into_iter()
        .map(|(u, _)| u)
        .collect();
    assert!(!ids.contains(&"u-local".to_owned()), "{ids:?}");
    assert_eq!(ids, vec!["u-claude".to_owned()]);
}

#[test]
fn gate_an_old_result_during_a_switch_does_not_close_the_queued_turn() {
    let mut s = on(ChatTheme::plain(), "claude");
    s.routes.push("local:llama".into());
    send(&mut s, "in flight");
    send(&mut s, "/route local:qwen");
    send(&mut s, "typed during switch");
    // The old engine finishes before the new one attaches.
    result(&mut s, 9_000, 0.02, 5);
    attach(&mut s, "local:qwen");
    result(&mut s, 5_000, 0.0, 5);
    assert_eq!(
        turn_states(&s),
        vec![(1, true, None), (2, false, Some(5_000))]
    );
}

#[test]
fn gate_a_dropped_message_never_takes_an_echo() {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    s.routes.push("local:llama".into());
    send(&mut s, "/route local:llama");
    send(&mut s, "queued then dropped");
    send(&mut s, "/route claude");
    attach(&mut s, "claude");
    send(&mut s, "real one");
    echo(&mut s, "u1", "real one");
    let msgs = s.transcript.user_messages();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0], ("u1".to_owned(), "real one".to_owned()));
}

#[test]
fn gate_two_new_sessions_keep_both_switch_notices_visible() {
    let mut s = local_turn_then_switch_to_claude();
    attach(&mut s, "claude");
    send(&mut s, "claude q");
    say(&mut s, "c1", "claude answer");
    result(&mut s, 1_000, 0.01, 5);
    send(&mut s, "/route local:qwen");
    attach(&mut s, "local:qwen");
    send(&mut s, "/route claude");
    attach(&mut s, "claude");
    let shown = text(&draw(&mut s, 100, 60));
    assert_eq!(shown.matches("kept on this machine").count(), 2, "{shown}");
}

#[test]
fn gate_a_message_dropped_by_a_failed_switch_never_takes_the_next_echo() {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    send(&mut s, "/route claude");
    send(&mut s, "typed for claude");
    update(&mut s, Msg::AttachFailed("claude down".into()));
    send(&mut s, "next local");
    echo(&mut s, "u1", "next local");
    assert_eq!(
        s.transcript.user_messages(),
        vec![("u1".to_owned(), "next local".to_owned())]
    );
}

fn ask_permission(s: &mut ChatState) {
    update(
        s,
        line(
            json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}, "tool_use_id": "t1"}}),
        ),
    );
}

#[test]
fn gate_narrow_status_keeps_the_hint_whatever_else_is_on_it() {
    let cases: [(&str, &str, bool); 3] = [
        ("claude", "default", true),
        ("claude", "acceptEdits", false),
        (
            "local:a-really-long-local-backend-name-for-testing",
            "plan",
            true,
        ),
    ];
    for (route, mode, todos) in cases {
        let mut s = on(ChatTheme::plain(), route);
        send(&mut s, "x");
        update(
            &mut s,
            line(
                json!({"type": "assistant", "message": {"id": "m1", "model": "claude-sonnet-5-5-with-a-long-suffix", "content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 1000, "output_tokens": 0}}}),
            ),
        );
        s.status.permission_mode = mode.into();
        if todos {
            s.todos = (0..3)
                .map(|i| turbid_chat::state::Todo {
                    id: String::new(),
                    content: format!("step {i}"),
                    status: "pending".into(),
                    active_form: String::new(),
                })
                .collect();
        }
        ask_permission(&mut s);
        let shown = text(&draw(&mut s, 80, 24));
        assert!(
            shown
                .lines()
                .last()
                .unwrap()
                .contains("enter to choose · esc to deny"),
            "{route} {mode} {todos}:\n{shown}"
        );
    }
}

// Refutation round 2 (C4): the old child's lines arrive after Attached, until Switched.

#[test]
fn gate_a_local_echo_drained_after_attach_never_becomes_a_claude_rewind_point() {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    send(&mut s, "local in flight");
    send(&mut s, "/route claude");
    send(&mut s, "for claude");
    attached_only(&mut s, "claude");
    send(&mut s, "typed after attach");
    echo(&mut s, "u-local", "local in flight");
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    echo(&mut s, "u-claude", "for claude");
    let ids: Vec<String> = s
        .transcript
        .user_messages()
        .into_iter()
        .map(|(u, _)| u)
        .collect();
    assert_eq!(ids, vec!["u-claude".to_owned()]);
}

#[test]
fn gate_an_old_result_drained_after_attach_neither_closes_nor_costs_the_new_turn() {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    send(&mut s, "local in flight");
    send(&mut s, "/route claude");
    send(&mut s, "for claude");
    attached_only(&mut s, "claude");
    say(&mut s, "m-local", "LOCAL ANSWER TEXT");
    result(&mut s, 9_000, 0.50, 5);
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    assert!(turn_states(&s).iter().all(|t| t.2 != Some(9_000)));
    assert!(s.status.cost_usd.abs() < f64::EPSILON);
    assert!(s.busy, "Claude is still answering");
    assert!(!text(&draw(&mut s, 100, 40)).contains("LOCAL ANSWER TEXT"));
}

#[test]
fn gate_a_local_permission_prompt_is_never_answered_into_the_claude_child() {
    use turbid_chat::state::Effect;
    let mut s = on(ChatTheme::plain(), "local:qwen");
    send(&mut s, "local in flight");
    send(&mut s, "/route claude");
    // Asked during the switch (and once more as the old child is drained).
    update(
        &mut s,
        line(
            json!({"type": "control_request", "request_id": "local-req-1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "cat LOCAL_SECRET_FILE"}, "tool_use_id": "t1"}}),
        ),
    );
    attached_only(&mut s, "claude");
    update(
        &mut s,
        line(
            json!({"type": "control_request", "request_id": "local-req-2", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "cat LOCAL_SECRET_FILE"}, "tool_use_id": "t2"}}),
        ),
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    assert!(s.prompts.is_empty());
    let t = s.now_ms + 10_000;
    update(&mut s, Msg::Tick(t));
    let fx = update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::Permission { .. })),
        "{fx:?}"
    );
}

#[test]
fn gate_a_same_session_switch_still_binds_the_in_flight_echo() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "in flight");
    send(&mut s, "/route local:qwen");
    send(&mut s, "typed during switch");
    echo(&mut s, "u-inflight", "in flight");
    attach(&mut s, "local:qwen");
    echo(&mut s, "u-queued", "typed during switch");
    assert_eq!(
        s.transcript.user_messages(),
        vec![
            ("u-inflight".to_owned(), "in flight".to_owned()),
            ("u-queued".to_owned(), "typed during switch".to_owned()),
        ]
    );
}

// Refutation round 3 (C4): more than one relaunch in flight.

#[test]
fn gate_a_second_switch_before_the_first_is_drained_leaks_nothing_of_the_middle_child() {
    use turbid_chat::state::Effect;
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "/route local:qwen");
    attached_only(&mut s, "local:qwen");
    send(&mut s, "/route claude");
    send(&mut s, "for claude");
    attached_only(&mut s, "claude");
    // The engine lets go of the first Claude child, runs the local child, then drains it.
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(
        &mut s,
        line(
            json!({"type": "system", "subtype": "init", "session_id": "LOCAL-SESSION", "model": "qwen-local", "permissionMode": "default"}),
        ),
    );
    echo(&mut s, "u-local", "for claude");
    say(&mut s, "m-local", "LOCAL ANSWER TEXT");
    update(
        &mut s,
        line(
            json!({"type": "control_request", "request_id": "local-req-9", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "cat LOCAL_SECRET"}, "tool_use_id": "t9"}}),
        ),
    );
    result(&mut s, 9_000, 0.50, 5);
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    let t = s.now_ms + 10_000;
    update(&mut s, Msg::Tick(t));
    let fx = update(&mut s, key(KeyCode::Enter, KeyModifiers::NONE));
    assert_ne!(s.status.session.as_deref(), Some("LOCAL-SESSION"));
    assert_ne!(s.status.model, "qwen-local");
    assert!(s.transcript.user_messages().is_empty());
    assert!(s.busy, "the Claude turn is still open");
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::Permission { .. })),
        "{fx:?}"
    );
    // The new child is heard again.
    echo(&mut s, "u-claude", "for claude");
    result(&mut s, 1_000, 0.01, 5);
    assert!(!s.busy);
    assert_eq!(s.transcript.user_messages().len(), 1);
}

#[test]
fn gate_a_failed_second_switch_does_not_unguard_the_first() {
    let mut s = on(ChatTheme::plain(), "local:qwen");
    send(&mut s, "local in flight");
    send(&mut s, "/route claude");
    send(&mut s, "for claude");
    attached_only(&mut s, "claude");
    send(&mut s, "/route local:qwen");
    update(&mut s, Msg::AttachFailed("no backend".into()));
    echo(&mut s, "u-local", "local in flight");
    say(&mut s, "m-local", "LOCAL ANSWER TEXT");
    result(&mut s, 9_000, 0.50, 5);
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    assert!(s.transcript.user_messages().is_empty());
    assert!(s.busy);
    assert!(s.status.cost_usd.abs() < f64::EPSILON);
}

#[test]
fn gate_a_failed_switch_is_not_busy_when_the_old_turn_ended_meanwhile() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "question");
    send(&mut s, "/route local:qwen");
    say(&mut s, "m1", "CLAUDE ANSWER");
    result(&mut s, 1_000, 0.01, 5);
    update(&mut s, Msg::AttachFailed("no backend".into()));
    assert!(!s.busy);
}

#[test]
fn gate_a_failed_switch_after_the_engine_died_says_so_and_is_not_busy() {
    let mut s = on(ChatTheme::plain(), "claude");
    send(&mut s, "question");
    send(&mut s, "/route local:qwen");
    update(
        &mut s,
        Msg::Engine(EngineEvent::Dead {
            stderr_tail: "boom".into(),
        }),
    );
    update(&mut s, Msg::AttachFailed("no backend".into()));
    assert!(!s.busy);
    assert!(matches!(
        s.status.engine,
        turbid_chat::state::EngineState::Dead(_)
    ));
}

/// The meter shows only what Claude Code's `get_context_usage` (its own `/context`) reports:
/// never a window guessed from the model's name, nor `modelUsage.contextWindow`, which is the
/// model's maximum and not the session's window (Andrey saw 200k, then 1M, while `/context`
/// said 400k).
#[test]
fn the_context_meter_follows_the_window_claude_code_reports() {
    use turbid_chat::state::Effect;
    let mut s = on(ChatTheme::dark(), "claude");
    update(
        &mut s,
        line(
            json!({"type": "system", "subtype": "init", "session_id": "s1", "model": "claude-opus-5-5"}),
        ),
    );
    send(&mut s, "one");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 100000, "output_tokens": 0}}}),
        ),
    );
    let fx = update(
        &mut s,
        line(
            json!({"type": "result", "subtype": "success", "duration_ms": 10, "total_cost_usd": 0.0,
            "usage": {"output_tokens": 1},
            "modelUsage": {
                "claude-haiku-5-5": {"contextWindow": 200000},
                "claude-opus-5-5": {"contextWindow": 1000000, "maxOutputTokens": 128000}
            }}),
        ),
    );
    // The result asks Claude Code; until it answers, no window is shown.
    assert!(fx.iter().any(|e| matches!(e, Effect::AskContextUsage(_))));
    let shown = text(&draw(&mut s, 140, 40));
    assert!(
        !shown.contains("1.0M"),
        "modelUsage taken as the window:\n{shown}"
    );
    assert!(!shown.contains("200.0k"), "window guessed:\n{shown}");
    context(&mut s, 100_000, 400_000);
    let shown = text(&draw(&mut s, 140, 40));
    assert!(shown.contains("100.0k of 400.0k"), "{shown}");
    assert!(
        shown.lines().last().unwrap().contains("25% of 400.0k"),
        "{shown}"
    );
    // An answer for the session before a relaunch is dropped, and the window is forgotten.
    let old = s.context_epoch;
    send(&mut s, "/route local:qwen");
    attach(&mut s, "local:qwen");
    send(&mut s, "/route claude");
    attach(&mut s, "claude");
    update(
        &mut s,
        Msg::ContextUsage {
            epoch: old,
            usage: Ok(json!({"totalTokens": 1, "maxTokens": 400000})),
        },
    );
    let shown = text(&draw(&mut s, 140, 40));
    assert!(!shown.contains("of 400.0k"), "stale window kept:\n{shown}");
}

#[test]
fn a_leading_bang_puts_the_input_in_bash_mode() {
    let mut s = on(ChatTheme::dark(), "claude");
    for c in "!ls".chars() {
        update(&mut s, key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    let b = draw(&mut s, 80, 24);
    let all = text(&b);
    assert!(all.contains("bash mode"), "{all}");
    assert_eq!(cell_in_row(&b, "bash mode", 0).fg, INLINE_CODE);
    for _ in 0..3 {
        update(&mut s, key(KeyCode::Backspace, KeyModifiers::NONE));
    }
    let all = text(&draw(&mut s, 80, 24));
    assert!(!all.contains("bash mode"), "{all}");
}
