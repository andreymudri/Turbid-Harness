//! The UX pass of 2026-12-14: the question picker, clicks, thinking in the right column, the
//! input box, tool rows and the context meter's source.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use serde_json::{Value, json};
use turbid_chat::state::{ChatState, Click, Effect, MouseKind, Msg, update};
use turbid_chat::transcript::{command_steps, tool_arg, tool_label};
use turbid_chat::view;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::{Inbound, PermissionAnswer};
use turbid_tui::theme::ChatTheme;

fn key(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn line(v: Value) -> Msg {
    Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v))))
}

fn on() -> ChatState {
    let mut s = ChatState::new(ChatTheme::dark(), "claude");
    s.routes = vec!["claude".into(), "local:qwen".into()];
    update(
        &mut s,
        Msg::Attached {
            route: "claude".into(),
            notes: vec![],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    s
}

fn send(s: &mut ChatState, text: &str) {
    for c in text.chars() {
        update(s, key(KeyCode::Char(c)));
    }
    update(s, key(KeyCode::Enter));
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

fn questions() -> Value {
    json!({"questions": [
        {"question": "Which first?", "header": "Next", "multiSelect": false, "options": [
            {"label": "Fix the clock (Recommended)", "description": "the only bug that costs rewards"},
            {"label": "Add the tap", "description": "a new feature"}]},
        {"question": "Which sides?", "header": "Sides", "multiSelect": true, "options": [
            {"label": "Left", "description": ""},
            {"label": "Right", "description": ""}]}]})
}

/// Claude asks with `AskUserQuestion`, and the picker is armed.
fn asking(s: &mut ChatState) {
    send(s, "scan the game");
    update(
        s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [{"type": "tool_use", "id": "q1", "name": "AskUserQuestion", "input": questions()}]}}),
        ),
    );
    update(
        s,
        line(
            json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": questions(), "tool_use_id": "q1"}}),
        ),
    );
    update(s, Msg::Tick(s.now_ms + 1_000));
}

fn allowed(fx: &[Effect]) -> Option<Value> {
    fx.iter().find_map(|e| match e {
        Effect::Permission {
            answer: PermissionAnswer::Allow { updated_input, .. },
            ..
        } => Some(updated_input.clone()),
        _ => None,
    })
}

#[test]
fn a_question_is_a_picker_not_a_permission_and_its_answer_reaches_claude() {
    let mut s = on();
    asking(&mut s);
    let shown = text(&draw(&mut s, 120, 40));
    assert!(shown.contains("Claude has a question"), "{shown}");
    assert!(shown.contains("Fix the clock"), "{shown}");
    assert!(shown.contains("recommended"), "{shown}");
    assert!(shown.contains("the only bug that costs rewards"), "{shown}");
    assert!(shown.contains("Other (type your own answer)"), "{shown}");
    assert!(
        !shown.contains("\"questions\""),
        "raw JSON on screen:\n{shown}"
    );
    assert!(!shown.contains("1. Yes"), "{shown}");

    // Enter takes the recommended option and moves to the next question.
    assert!(update(&mut s, key(KeyCode::Enter)).is_empty());
    update(&mut s, key(KeyCode::Char(' ')));
    update(&mut s, key(KeyCode::Down));
    update(&mut s, key(KeyCode::Char(' ')));
    update(&mut s, key(KeyCode::Enter));
    let shown = text(&draw(&mut s, 120, 40));
    assert!(shown.contains("Review your answers"), "{shown}");
    let fx = update(&mut s, key(KeyCode::Enter));
    let input = allowed(&fx).expect("an allow with the answers");
    assert_eq!(
        input["answers"],
        json!({"Which first?": "Fix the clock (Recommended)", "Which sides?": "Left, Right"})
    );
    assert_eq!(input["questions"], questions()["questions"]);
    assert!(s.prompts.is_empty());
    let shown = text(&draw(&mut s, 120, 40));
    assert!(
        shown.contains("you answered  Next: Fix the clock · Sides: Left, Right"),
        "{shown}"
    );
}

#[test]
fn esc_dismisses_a_question_without_stopping_the_turn() {
    let mut s = on();
    asking(&mut s);
    let fx = update(&mut s, key(KeyCode::Esc));
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::Permission {
            answer: PermissionAnswer::Deny {
                interrupt: false,
                ..
            },
            ..
        }
    )));
}

#[test]
fn other_takes_typed_text() {
    let mut s = on();
    asking(&mut s);
    update(&mut s, key(KeyCode::Char('3')));
    for c in "both".chars() {
        update(&mut s, key(KeyCode::Char(c)));
    }
    update(&mut s, key(KeyCode::Enter));
    // On to the second question; answer it and submit.
    update(&mut s, key(KeyCode::Char('1')));
    update(&mut s, key(KeyCode::Enter));
    let fx = update(&mut s, key(KeyCode::Enter));
    let input = allowed(&fx).unwrap();
    assert_eq!(input["answers"]["Which first?"], "both");
}

fn click(s: &mut ChatState, want: &Click) -> Vec<Effect> {
    let hit = s
        .hits
        .iter()
        .find(|h| &h.click == want)
        .cloned()
        .unwrap_or_else(|| panic!("no hit for {want:?}: {:?}", s.hits));
    update(
        s,
        Msg::Mouse {
            kind: MouseKind::Down,
            col: hit.x,
            row: hit.y,
        },
    )
}

#[test]
fn options_tabs_and_permission_choices_answer_to_a_click() {
    let mut s = on();
    asking(&mut s);
    draw(&mut s, 120, 40);
    click(&mut s, &Click::AskTab(1));
    assert_eq!(s.prompts[0].picker.as_ref().unwrap().tab, 1);
    draw(&mut s, 120, 40);
    click(&mut s, &Click::AskTab(0));
    draw(&mut s, 120, 40);
    assert!(click(&mut s, &Click::AskRow(1)).is_empty());
    let a = s.prompts[0].picker.as_ref().unwrap();
    assert_eq!(a.picked[0], vec![1]);

    // A permission's choices are clickable too.
    let mut s = on();
    send(&mut s, "x");
    update(
        &mut s,
        line(
            json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}, "tool_use_id": "t1"}}),
        ),
    );
    let t = s.now_ms + 1_000;
    update(&mut s, Msg::Tick(t));
    draw(&mut s, 120, 40);
    let fx = click(&mut s, &Click::Choice(0));
    assert!(allowed(&fx).is_some());
}

#[test]
fn a_click_folds_a_tool_group_and_shows_more_lines() {
    let mut s = on();
    send(&mut s, "go");
    let out: String = (0..20).map(|i| format!("line {i}\n")).collect();
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "seq 20"}},
                {"type": "tool_use", "id": "t2", "name": "Read", "input": {"file_path": "/x/a.rs"}}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": out},
                {"type": "tool_result", "tool_use_id": "t2", "content": "x"}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a2", "content": [{"type": "text", "text": "done"}]}}),
        ),
    );
    draw(&mut s, 120, 40);
    let toggle = s
        .hits
        .iter()
        .find_map(|h| match h.click {
            Click::Toggle(i) => Some(i),
            _ => None,
        })
        .expect("the tool group's line is clickable");
    click(&mut s, &Click::Toggle(toggle));
    let shown = text(&draw(&mut s, 120, 40));
    assert!(shown.contains("more lines (click"), "{shown}");
    click(&mut s, &Click::Detail);
    assert!(s.transcript.detail);
}

#[test]
fn links_and_paths_are_clickable_and_underlined() {
    let mut s = on();
    send(&mut s, "where?");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [{"type": "text", "text": "See src/state.rs:42 and https://example.com/x for it."}]}}),
        ),
    );
    let b = draw(&mut s, 120, 30);
    let opens: Vec<String> = s
        .hits
        .iter()
        .filter_map(|h| match &h.click {
            Click::Open(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(opens, vec!["src/state.rs:42", "https://example.com/x"]);
    let h = s
        .hits
        .iter()
        .find(|h| matches!(&h.click, Click::Open(t) if t.starts_with("https")))
        .unwrap()
        .clone();
    assert!(
        b[(h.x, h.y)]
            .modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    );
    let fx = click(&mut s, &Click::Open("https://example.com/x".into()));
    assert_eq!(fx, vec![Effect::Open("https://example.com/x".into())]);
}

#[test]
fn link_detection_skips_words_and_dotfiles() {
    let got: Vec<String> = view::links("a.b end. ~/x/.env 1.5 ./run.sh (crates/a/b.rs) http://")
        .into_iter()
        .map(|(_, _, t)| t)
        .collect();
    assert_eq!(got, vec!["./run.sh", "crates/a/b.rs"]);
}

#[test]
fn thinking_leaves_the_chat_for_the_right_column() {
    let mut s = on();
    send(&mut s, "think");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [{"type": "thinking", "thinking": "weighing the clock against the wave index"}]}}),
        ),
    );
    let shown = text(&draw(&mut s, 160, 40));
    assert!(!shown.contains("Thinking…"), "{shown}");
    assert!(shown.contains("╭─ thinking"), "{shown}");
    assert!(shown.contains("live"), "{shown}");
    assert!(shown.contains("weighing the clock"), "{shown}");
    // Ctrl+O still brings it back into the chat.
    update(
        &mut s,
        Msg::Key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
    );
    let w = 160u16;
    let b = draw(&mut s, w, 40);
    let side = s.side_at.unwrap_or(w);
    let chat: String = (0..40)
        .map(|y| {
            (0..side)
                .map(|x| b[(x, y)].symbol().to_owned())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(chat.contains("weighing the clock"), "{chat}");
}

#[test]
fn the_right_column_closes_when_it_has_nothing_to_show() {
    let mut s = on();
    draw(&mut s, 160, 40);
    assert_eq!(s.side_at, None);
    let shown = text(&draw(&mut s, 160, 40));
    assert!(!shown.contains("no plan yet"), "{shown}");
    assert!(shown.contains("╭─ welcome"), "{shown}");
}

#[test]
fn the_input_is_a_box_and_the_cursor_never_covers_the_hint() {
    let mut s = on();
    let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
    update(&mut s, Msg::Resize(100, 30));
    t.draw(|f| view::draw(f, &mut s)).unwrap();
    let b = t.backend().buffer().clone();
    let shown = text(&b);
    let rows: Vec<&str> = shown.lines().collect();
    let at = rows
        .iter()
        .position(|r| r.contains("Message Claude"))
        .unwrap();
    assert!(rows[at - 1].starts_with('╭'), "{shown}");
    assert!(rows[at + 1].starts_with('╰'), "{shown}");
    assert!(rows[at].starts_with('│'), "{shown}");
    let cur = t.get_cursor_position().unwrap();
    let hint_x = u16::try_from(rows[at].chars().position(|c| c == 'M').unwrap()).unwrap();
    assert!(cur.x < hint_x, "cursor at {cur:?} on the hint at {hint_x}");
}

#[test]
fn a_status_bar_click_opens_the_route_and_model_pickers_and_cycles_the_mode() {
    let mut s = on();
    update(
        &mut s,
        line(
            json!({"type": "system", "subtype": "init", "session_id": "s1", "model": "claude-opus-5-5", "permissionMode": "default"}),
        ),
    );
    draw(&mut s, 120, 30);
    click(&mut s, &Click::Route);
    assert!(s.picker.is_some());
    s.picker = None;
    draw(&mut s, 120, 30);
    let fx = click(&mut s, &Click::Mode);
    assert_eq!(s.status.permission_mode, "acceptEdits");
    assert_eq!(fx.len(), 1);
}

#[test]
fn bash_rows_say_what_the_command_is_for_and_show_its_steps() {
    assert_eq!(
        command_steps("cd /a && grep -n \"x|y\" f.cs | head -30; echo ---"),
        vec![
            "cd /a &&",
            "grep -n \"x|y\" f.cs |",
            "head -30;",
            "echo ---"
        ]
    );
    let mut s = on();
    send(&mut s, "go");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cd /a && make test | tail -5", "description": "Run the tests"}}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "cd /a && git stash && make test | tail -5", "description": "Run the tests"}, "tool_use_id": "t1"}}),
        ),
    );
    let shown = text(&draw(&mut s, 120, 40));
    assert!(shown.contains("Bash  Run the tests"), "{shown}");
    assert!(
        shown.contains("$ tail -5"),
        "the end of the command shows:\n{shown}"
    );
    assert!(
        shown.contains("Claude wants to run Run the tests"),
        "{shown}"
    );
    // The command shows once in the panel, not again in its title.
    assert_eq!(shown.matches("git stash").count(), 1, "{shown}");
}

#[test]
fn tools_without_a_summary_never_show_raw_json() {
    assert_eq!(tool_arg("AskUserQuestion", &questions()), "Next +1");
    assert_eq!(
        tool_label("mcp__vault__vault_search"),
        "vault › vault_search"
    );
    assert_eq!(
        tool_arg(
            "mcp__vault__vault_search",
            &json!({"query": "pinball", "limit": 5})
        ),
        "limit: 5, query: pinball"
    );
    let nested = tool_arg("Unknown", &json!({"a": {"b": 1}, "c": [1, 2]}));
    assert_eq!(nested, "a: 1 field, c: 2 items");
}
