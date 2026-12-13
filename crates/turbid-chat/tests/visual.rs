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
use turbid_tui::theme::{AMBER, ChatTheme, TEAL};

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

fn attach(s: &mut ChatState, route: &str) {
    update(
        s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
    update(s, Msg::Engine(EngineEvent::Ready(Box::default())));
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
fn a_running_tool_run_stays_open() {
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
    let shown = text(&draw(&mut s, 100, 30));
    assert!(shown.contains("Bash(cargo test)"), "{shown}");
    assert!(!shown.contains("▸"), "{shown}");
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
    let b = draw(&mut s, 120, 30);
    let shown = text(&b);
    let last = shown.lines().last().unwrap();
    assert!(
        last.starts_with(" CLAUDE  claude-sonnet-5-5  default  ctx ━━━━━━━━━━ 50% "),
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
    assert!(!last.contains("ctx"), "{last}");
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
    let b = draw(&mut s, 140, 40);
    let shown = text(&b);
    for want in [
        "╭─ plan ",
        "no plan yet",
        "╭─ routes ",
        " session ─╮",
        "■ local 25%",
        "■ claude 75%",
        "by tokens · 1 local, 1 claude",
        "╭─ pace ",
        "100 tok/s",
        "peak 150",
        "╭─ context ",
        "38% used",
        "76.0k of 200.0k",
    ] {
        assert!(shown.contains(want), "{want:?} missing:\n{shown}");
    }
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
    assert_eq!(panel_width(&mut s, 160), 34);
    let edge = s.side_at.unwrap();
    assert_eq!(edge, 160 - 34);
    update(
        &mut s,
        Msg::Mouse {
            kind: MouseKind::Down,
            col: edge + 1,
        },
    );
    update(
        &mut s,
        Msg::Mouse {
            kind: MouseKind::Drag,
            col: edge - 10,
        },
    );
    let fx = update(
        &mut s,
        Msg::Mouse {
            kind: MouseKind::Up,
            col: edge - 10,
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
        },
    );
    update(
        &mut s,
        Msg::Mouse {
            kind: MouseKind::Drag,
            col: 50,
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
