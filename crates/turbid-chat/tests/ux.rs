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

/// Opens every tool group, which start closed.
fn open_tools(s: &mut ChatState) {
    for start in s.transcript.foldables() {
        s.transcript.toggle(start);
    }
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
    open_tools(&mut s);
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
    // A click acts when the button comes up where it went down.
    let mut fx = update(
        s,
        Msg::Mouse {
            kind: MouseKind::Down,
            col: hit.x,
            row: hit.y,
        },
    );
    fx.extend(update(
        s,
        Msg::Mouse {
            kind: MouseKind::Up,
            col: hit.x,
            row: hit.y,
        },
    ));
    fx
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

/// Each code block of an answer has a button that copies its code as written: no indent, no
/// wrapping, no newline at the end.
#[test]
fn a_code_block_has_a_button_that_copies_it() {
    let mut s = on();
    send(&mut s, "how?");
    let long = format!("echo {}", "word ".repeat(40).trim_end());
    let text = format!(
        "Run:\n\n```sh\n{long}\n```\n\n- or\n\n  ```\n  if x:\n      y\n  ```\n\nthe text copy \n\n    indented\n"
    );
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [{"type": "text", "text": text}]}}),
        ),
    );
    let b = draw(&mut s, 80, 40);
    let buttons: Vec<_> = s
        .hits
        .iter()
        .filter(|h| matches!(h.click, Click::CopyCode { .. }))
        .cloned()
        .collect();
    assert_eq!(buttons.len(), 3, "{buttons:?}");
    for (h, want) in buttons
        .iter()
        .zip([long.as_str(), "if x:\n    y", "indented"])
    {
        let shown: String = (h.x..h.x + h.w).map(|x| b[(x, h.y)].symbol()).collect();
        assert_eq!(shown, " copy ");
        let fx = click(&mut s, &h.click);
        assert_eq!(fx, vec![Effect::Copy(want.into())]);
        assert!(s.flash.as_ref().is_some_and(|f| f.0.starts_with("copied ")));
    }
    // With the first button scrolled out of view, the others still copy their own code.
    let b = draw(&mut s, 80, 16);
    let left = s
        .hits
        .iter()
        .filter(|h| matches!(h.click, Click::CopyCode { .. }))
        .cloned()
        .collect::<Vec<_>>();
    assert!(!left.is_empty() && left.len() < 3, "{left:?} {b:?}");
    let fx = click(&mut s, &left[left.len() - 1].click);
    assert_eq!(fx, vec![Effect::Copy("indented".into())]);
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
            json!({"type": "system", "subtype": "init", "session_id": "s1", "model": "claude-opus-5-5", "permissionMode": "acceptEdits"}),
        ),
    );
    draw(&mut s, 120, 30);
    click(&mut s, &Click::Route);
    assert!(s.picker.is_some());
    s.picker = None;
    // The default mode has no block; any other mode's block cycles on a click.
    draw(&mut s, 120, 30);
    let fx = click(&mut s, &Click::Mode);
    assert_eq!(s.status.permission_mode, "plan");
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
    open_tools(&mut s);
    let shown = text(&draw(&mut s, 120, 40));
    assert!(shown.contains("Bash  Run the tests"), "{shown}");
    // The panel shows every step, so the end of the command shows; the conversation keeps
    // one line for it.
    assert!(shown.contains("     tail -5"), "{shown}");
    assert!(shown.contains("\n Run the tests"), "{shown}");
    assert_eq!(shown.matches("make test").count(), 1, "{shown}");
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

fn bash_request(id: &str, cmd: &str) -> Msg {
    line(
        json!({"type": "control_request", "request_id": id, "request": {
        "subtype": "can_use_tool", "tool_name": "Bash",
        "input": {"command": cmd}, "tool_use_id": format!("t{id}")}}),
    )
}

#[test]
fn a_double_click_never_allows_the_next_queued_prompt() {
    let mut s = on();
    send(&mut s, "go");
    update(&mut s, bash_request("r1", "ls"));
    update(&mut s, bash_request("r2", "rm -rf ~/important"));
    update(&mut s, bash_request("r3", "pwd"));
    let t = s.now_ms + 1_000;
    update(&mut s, Msg::Tick(t));
    draw(&mut s, 120, 40);
    let first = click(&mut s, &Click::Choice(0));
    assert!(
        first
            .iter()
            .any(|e| matches!(e, Effect::Permission { request_id, .. } if request_id == "r1")),
        "{first:?}"
    );
    // The second click of the double click, 150 ms later, lands where r2 now is.
    let t = s.now_ms + 150;
    update(&mut s, Msg::Tick(t));
    draw(&mut s, 120, 40);
    let second = click(&mut s, &Click::Choice(0));
    assert!(
        !second
            .iter()
            .any(|e| matches!(e, Effect::Permission { .. })),
        "the next prompt was answered before it could be read: {second:?}"
    );
    // Once it has been on screen long enough, it takes a click.
    let t = s.now_ms + 1_000;
    update(&mut s, Msg::Tick(t));
    draw(&mut s, 120, 40);
    let third = click(&mut s, &Click::Choice(0));
    assert!(
        third
            .iter()
            .any(|e| matches!(e, Effect::Permission { request_id, .. } if request_id == "r2")),
        "{third:?}"
    );
}

#[test]
fn the_picker_leaves_the_input_and_status_bar_on_a_short_terminal() {
    let mut s = on();
    asking(&mut s);
    let b = draw(&mut s, 40, 11);
    let shown = text(&b);
    let rows: Vec<&str> = shown.lines().collect();
    assert!(rows[10].contains("enter pick"), "status bar gone:\n{shown}");
    assert!(rows[9].starts_with('╰'), "input box cut:\n{shown}");
    assert!(
        shown.contains("❯ 1."),
        "the cursor row is off screen:\n{shown}"
    );
    assert!(shown.contains("Claude has a question"), "{shown}");
    assert!(s.hits.iter().all(|h| h.y < 11), "{:?}", s.hits);
    // Moving down keeps the cursor row in view.
    for _ in 0..2 {
        update(&mut s, key(KeyCode::Down));
    }
    let shown = text(&draw(&mut s, 40, 11));
    assert!(shown.contains("❯ 3. Other"), "{shown}");
    assert!(shown.lines().nth(9).unwrap().starts_with('╰'), "{shown}");
}

#[test]
fn find_skips_thinking_that_is_not_in_the_conversation() {
    let mut s = on();
    send(&mut s, "hi");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [
            {"type": "thinking", "thinking": "zebraword deep thought"},
            {"type": "text", "text": "hello"}]}}),
        ),
    );
    assert!(turbid_chat::search::hits(&s.transcript, "zebraword").is_empty());
    s.transcript.detail = true;
    assert_eq!(
        turbid_chat::search::hits(&s.transcript, "zebraword").len(),
        1
    );
}

fn tool_use(id: &str, name: &str, input: Value) -> Msg {
    line(
        json!({"type": "assistant", "message": {"id": format!("m{id}"), "content": [
        {"type": "tool_use", "id": id, "name": name, "input": input}]}}),
    )
}

fn tool_result(id: &str, text: &str, structured: Value) -> Msg {
    line(json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": id, "content": text}]},
        "tool_use_result": structured}))
}

/// Claude creates `n` tasks with the task tools, numbered from 558 like a long session.
fn tasks(s: &mut ChatState, n: usize) {
    for i in 0..n {
        let id = format!("c{i}");
        let num = 558 + i;
        update(
            s,
            tool_use(
                &id,
                "TaskCreate",
                json!({"subject": format!("task {num}"), "description": "d",
                       "activeForm": format!("Doing task {num}")}),
            ),
        );
        // Half the results carry the structured output, half only the text.
        let structured = if i % 2 == 0 {
            json!({"task": {"id": num.to_string(), "subject": format!("task {num}")}})
        } else {
            Value::Null
        };
        update(
            s,
            tool_result(
                &id,
                &format!("Task #{num} created successfully: task {num}"),
                structured,
            ),
        );
    }
}

#[test]
fn task_tools_build_the_list_and_todo_write_still_does() {
    let mut s = on();
    send(&mut s, "work");
    tasks(&mut s, 3);
    let ids: Vec<&str> = s.todos.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["558", "559", "560"]);
    update(
        &mut s,
        tool_use(
            "u1",
            "TaskUpdate",
            json!({"taskId": "558", "status": "completed"}),
        ),
    );
    update(
        &mut s,
        tool_use(
            "u2",
            "TaskUpdate",
            json!({"taskId": "559", "status": "in_progress", "subject": "task 559 renamed"}),
        ),
    );
    update(
        &mut s,
        tool_use(
            "u3",
            "TaskUpdate",
            json!({"taskId": "560", "status": "deleted"}),
        ),
    );
    let got: Vec<(&str, &str)> = s
        .todos
        .iter()
        .map(|t| (t.content.as_str(), t.status.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("task 558", "completed"),
            ("task 559 renamed", "in_progress")
        ]
    );
    // A failed create adds nothing.
    update(
        &mut s,
        tool_use(
            "bad",
            "TaskCreate",
            json!({"subject": "x", "description": "y"}),
        ),
    );
    update(
        &mut s,
        line(json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "bad", "content": "boom", "is_error": true}]}})),
    );
    assert_eq!(s.todos.len(), 2);
    // TaskList puts the whole list back as Claude Code has it.
    update(&mut s, tool_use("l1", "TaskList", json!({})));
    update(
        &mut s,
        tool_result(
            "l1",
            "…",
            json!({"tasks": [
            {"id": "559", "subject": "task 559 renamed", "status": "completed", "blockedBy": []},
            {"id": "561", "subject": "from elsewhere", "status": "pending", "blockedBy": []}]}),
        ),
    );
    let got: Vec<(&str, &str)> = s
        .todos
        .iter()
        .map(|t| (t.id.as_str(), t.status.as_str()))
        .collect();
    assert_eq!(got, [("559", "completed"), ("561", "pending")]);
    // TodoWrite replaces it.
    update(
        &mut s,
        tool_use(
            "w1",
            "TodoWrite",
            json!({"todos": [
            {"content": "one", "status": "pending", "activeForm": "Doing one"}]}),
        ),
    );
    assert_eq!(s.todos.len(), 1);
    assert!(s.todos[0].id.is_empty());
}

#[test]
fn the_task_list_sits_under_the_working_line() {
    let mut s = on();
    send(&mut s, "work");
    tasks(&mut s, 12);
    for (id, st) in [
        ("558", "completed"),
        ("559", "completed"),
        ("560", "in_progress"),
    ] {
        update(
            &mut s,
            tool_use(
                &format!("u{id}"),
                "TaskUpdate",
                json!({"taskId": id, "status": st}),
            ),
        );
        update(
            &mut s,
            tool_result(&format!("u{id}"), "Updated task", Value::Null),
        );
    }
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "z", "content": [],
            "usage": {"input_tokens": 1, "output_tokens": 23_600}}}),
        ),
    );
    let t = s.busy_since_ms + 444_000;
    update(&mut s, Msg::Tick(t));
    // No right column at 100 columns: the list is under the working line.
    let shown = text(&draw(&mut s, 100, 40));
    assert!(
        shown.contains("Doing task 560… (7m 24s · ↓ 23.6k tokens)"),
        "{shown}"
    );
    let rows: Vec<&str> = shown.lines().collect();
    let at = rows
        .iter()
        .position(|r| r.contains("Doing task 560…"))
        .unwrap();
    assert!(rows[at + 1].contains("⎿ ✓ #559 task 559"), "{shown}");
    assert!(rows[at + 2].contains("■ #560 task 560"), "{shown}");
    assert!(rows[at + 3].contains("☐ #561 task 561"), "{shown}");
    assert!(shown.contains("… +7 tasks (6 open, 1 done)"), "{shown}");
    // Not twice: the right column and the status bar leave it to the working line.
    assert!(!shown.contains("╭ plan"), "{shown}");
    assert!(!rows[39].contains("Doing"), "{shown}");
    assert!(!shown.contains("working…"), "{shown}");

    // Idle again: the working line goes, the plan goes back to the right column.
    update(
        &mut s,
        line(
            json!({"type": "result", "subtype": "success", "is_error": false,
            "duration_ms": 1, "num_turns": 1, "session_id": "x"}),
        ),
    );
    let shown = text(&draw(&mut s, 120, 40));
    assert!(!shown.contains("Doing task 560…"), "{shown}");
    assert!(shown.contains("╭─ plan"), "{shown}");
}

#[test]
fn a_fresh_session_starts_its_own_task_list() {
    let mut s = on();
    send(&mut s, "work");
    tasks(&mut s, 2);
    // A create still waiting for its result when the session ends.
    update(
        &mut s,
        tool_use(
            "late",
            "TaskCreate",
            json!({"subject": "late", "description": "d"}),
        ),
    );
    send(&mut s, "/clear");
    update(
        &mut s,
        Msg::Attached {
            route: "claude".into(),
            notes: vec![],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    assert!(s.todos.is_empty(), "{:?}", s.todos);
    send(&mut s, "again");
    update(
        &mut s,
        tool_use(
            "n1",
            "TaskCreate",
            json!({"subject": "fresh", "description": "d"}),
        ),
    );
    update(
        &mut s,
        tool_result(
            "n1",
            "Task #1 created successfully: fresh",
            json!({"task": {"id": "1"}}),
        ),
    );
    update(
        &mut s,
        tool_result("late", "Task #560 created successfully: late", Value::Null),
    );
    let got: Vec<&str> = s.todos.iter().map(|t| t.content.as_str()).collect();
    assert_eq!(got, ["fresh"]);
}

#[test]
fn the_task_list_never_pushes_the_input_off_a_short_screen() {
    let mut s = on();
    send(&mut s, "work");
    tasks(&mut s, 5);
    for _ in 0..400 {
        update(&mut s, key(KeyCode::Char('x')));
    }
    let shown = text(&draw(&mut s, 60, 12));
    let rows: Vec<&str> = shown.lines().collect();
    assert!(rows[10].starts_with('╰'), "{shown}");
    assert!(rows[11].contains("esc to interrupt"), "{shown}");
}

#[test]
fn exit_and_quit_end_the_chat() {
    for cmd in ["/exit", "/quit"] {
        let mut s = on();
        for c in cmd.chars() {
            update(&mut s, key(KeyCode::Char(c)));
        }
        // The menu is open on the typed command; Enter runs it.
        let fx = update(&mut s, key(KeyCode::Enter));
        assert!(
            fx.iter().any(|e| matches!(e, Effect::Quit)),
            "{cmd}: {fx:?}"
        );
    }
}

#[test]
fn the_meter_takes_the_window_its_rows_were_cut_from() {
    // `/context` said 37.5k / 400k while `maxTokens` said 1M: the rows add up to 400k.
    let u = turbid_chat::state::ContextUsage::parse(&json!({
        "totalTokens": 45_400, "maxTokens": 1_000_000, "rawMaxTokens": 1_000_000,
        "percentage": 5,
        "categories": [
            {"name": "System prompt", "tokens": 3_600, "kind": "used"},
            {"name": "System tools", "tokens": 13_200, "kind": "used"},
            {"name": "Messages", "tokens": 20_700, "kind": "used"},
            {"name": "MCP tools (deferred)", "tokens": 7_900, "kind": "deferred"},
            {"name": "Autocompact buffer", "tokens": 33_000, "kind": "buffer"},
            {"name": "Free space", "tokens": 329_500, "kind": "free"}]}))
    .unwrap();
    assert_eq!((u.total, u.max), (37_500, 400_000));
    // Without a free row the answer's own numbers stand.
    let u = turbid_chat::state::ContextUsage::parse(&json!({
        "totalTokens": 45_400, "maxTokens": 1_000_000,
        "categories": [{"name": "Messages", "tokens": 1, "kind": "used"}]}))
    .unwrap();
    assert_eq!((u.total, u.max), (45_400, 1_000_000));
}

fn mouse(s: &mut ChatState, kind: MouseKind, col: u16, row: u16) -> Vec<Effect> {
    update(s, Msg::Mouse { kind, col, row })
}

fn copied(fx: &[Effect]) -> Option<String> {
    fx.iter().find_map(|e| match e {
        Effect::Copy(t) => Some(t.clone()),
        _ => None,
    })
}

#[test]
fn dragging_over_the_conversation_selects_and_copies_its_text() {
    let mut s = on();
    send(&mut s, "hi");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [
            {"type": "text", "text": "first line of the answer\n\nsecond line here"}]}}),
        ),
    );
    let epoch = s.context_epoch;
    update(
        &mut s,
        Msg::ContextUsage {
            epoch,
            usage: Ok(
                json!({"totalTokens": 9000, "maxTokens": 200_000, "categories": [
                {"name": "Messages", "tokens": 9000, "kind": "used"},
                {"name": "Free space", "tokens": 191_000, "kind": "free"}]}),
            ),
        },
    );
    let b = draw(&mut s, 120, 30);
    let shown = text(&b);
    let rows: Vec<&str> = shown.lines().collect();
    let y0 = rows.iter().position(|r| r.contains("first line")).unwrap();
    let y1 = rows.iter().position(|r| r.contains("second line")).unwrap();
    let x0 = u16::try_from(rows[y0].chars().position(|c| c == 'f').unwrap()).unwrap();
    let (y0, y1) = (u16::try_from(y0).unwrap(), u16::try_from(y1).unwrap());
    assert!(s.side_at.is_some(), "the right column is open:\n{shown}");

    assert!(mouse(&mut s, MouseKind::Down, x0, y0).is_empty());
    mouse(&mut s, MouseKind::Drag, 119, y1);
    let b = draw(&mut s, 120, 30);
    // The selection shows reversed, and stops at the right column.
    let side = s.side_at.unwrap();
    let cell = |x: u16, y: u16| b.cell((x, y)).unwrap().modifier;
    assert!(cell(x0, y0).contains(ratatui::style::Modifier::REVERSED));
    assert!(!cell(side + 2, y1).contains(ratatui::style::Modifier::REVERSED));
    let fx = mouse(&mut s, MouseKind::Up, 119, y1);
    let got = copied(&fx).expect("copied");
    assert_eq!(got, "first line of the answer\n\nsecond line here");
    let shown = text(&draw(&mut s, 120, 30));
    assert!(shown.contains("copied 42 characters"), "{shown}");

    // Ctrl+C right after selecting is "copy": a running turn is not interrupted.
    send(&mut s, "next");
    assert!(s.busy);
    mouse(&mut s, MouseKind::Down, x0, y0);
    mouse(&mut s, MouseKind::Drag, x0 + 4, y0);
    draw(&mut s, 120, 30);
    mouse(&mut s, MouseKind::Up, x0 + 4, y0);
    let fx = update(
        &mut s,
        Msg::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
    );
    assert!(fx.is_empty(), "{fx:?}");
    assert!(s.selection.is_none());
    // A click that does not move copies nothing.
    let fx = mouse(&mut s, MouseKind::Down, x0, y0);
    let fx2 = mouse(&mut s, MouseKind::Up, x0, y0);
    assert!(copied(&fx).is_none() && copied(&fx2).is_none());
}

#[test]
fn clear_keeps_the_model_and_the_permission_mode() {
    use turbid_engine::protocol::ControlOut;
    let mut s = on();
    send(&mut s, "/model claude-opus-5-5[400k]");
    update(&mut s, key(KeyCode::BackTab));
    let mode = s.status.permission_mode.clone();
    assert_ne!(mode, "default");
    send(&mut s, "/clear");
    update(
        &mut s,
        Msg::Attached {
            route: "claude".into(),
            notes: vec![],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    // The new child starts in its default mode.
    let mut info: Box<turbid_engine::protocol::InitInfo> = Box::default();
    info.current_permission_mode = Some("default".into());
    let fx = update(&mut s, Msg::Engine(EngineEvent::Ready(info)));
    let model_at = fx.iter().position(|e| {
        matches!(e, Effect::Control(ControlOut::SetModel { model: Some(m) }) if m == "claude-opus-5-5[400k]")
    });
    let usage_at = fx
        .iter()
        .position(|e| matches!(e, Effect::AskContextUsage(_)));
    assert!(model_at.is_some(), "{fx:?}");
    // The meter asks after the model is back, so it reads that model's window.
    assert!(model_at < usage_at, "{fx:?}");
    assert!(
        fx.iter().any(|e| matches!(e, Effect::Control(ControlOut::SetPermissionMode { mode: m }) if *m == mode)),
        "{fx:?}"
    );
    assert_eq!(s.status.permission_mode, mode);
    assert_eq!(s.status.model, "claude-opus-5-5[400k]");
}

#[test]
fn a_bash_call_takes_one_line_until_details_are_on() {
    let mut s = on();
    send(&mut s, "go");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command":
                "cd /home/andrey/Projects/pinball-rpg && gh pr merge 41 --merge && git checkout -q main && git pull -q"}}]}}),
        ),
    );
    open_tools(&mut s);
    let shown = text(&draw(&mut s, 120, 30));
    let rows: Vec<&str> = shown.lines().filter(|r| r.contains("● Bash(")).collect();
    assert_eq!(rows.len(), 1, "{shown}");
    assert!(
        rows[0].contains("Bash(cd /home/andrey/Projects/pinball-rpg &&)  +3 steps"),
        "{shown}"
    );
    assert!(!shown.contains("$ gh pr merge"), "{shown}");
    s.transcript.detail = true;
    let shown = text(&draw(&mut s, 120, 30));
    assert!(shown.contains("$ gh pr merge 41 --merge &&"), "{shown}");
    assert!(shown.contains("$ git pull -q"), "{shown}");
}

#[test]
fn answers_wrap_at_a_reading_width_on_a_wide_terminal() {
    let mut s = on();
    send(&mut s, "hi");
    let long = "word ".repeat(80);
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [
            {"type": "text", "text": long}]}}),
        ),
    );
    let shown = text(&draw(&mut s, 240, 40));
    let widest = shown
        .lines()
        .filter(|r| r.contains("word"))
        .map(|r| r.trim_end().chars().count())
        .max()
        .unwrap();
    assert!(widest <= view::READ_MAX, "{widest}\n{shown}");
    assert!(widest > 80, "{widest}");
}

#[test]
fn the_working_line_names_the_command_claude_waits_on() {
    let mut s = on();
    send(&mut s, "sim");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "a1", "content": [
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {
                "command": "gh pr merge 41 --merge && gh run watch", "description": "Merge PR 41 and watch main CI"}}]}}),
        ),
    );
    let t = s.now_ms + 119_000;
    update(&mut s, Msg::Tick(t));
    let shown = text(&draw(&mut s, 120, 30));
    assert!(
        shown.contains("Running Merge PR 41 and watch main CI… (1m 59s · for 1m 59s)"),
        "{shown}"
    );
    assert!(!shown.contains("Thinking"), "{shown}");
    update(
        &mut s,
        line(json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": "merged"}]}})),
    );
    let shown = text(&draw(&mut s, 120, 30));
    assert!(!shown.contains("Running Merge"), "{shown}");
}

fn rate_limit(status: &str, in_secs: i64, utilization: f64) -> Msg {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    line(
        json!({"type": "rate_limit_event", "session_id": "s1", "rate_limit_info": {
        "status": status, "resetsAt": now + in_secs, "utilization": utilization,
        "rateLimitType": "five_hour"}}),
    )
}

fn notice_count(s: &ChatState, needle: &str) -> usize {
    s.transcript
        .blocks
        .iter()
        .filter(|b| {
            matches!(&b.kind, turbid_chat::transcript::Kind::Notice { text, .. } if text.contains(needle))
        })
        .count()
}

#[test]
fn the_usage_limit_shows_in_the_bar_and_offers_the_local_route_once() {
    let mut s = on();
    update(&mut s, rate_limit("allowed", 9000, 0.2));
    let bar = text(&draw(&mut s, 140, 20));
    assert!(!bar.contains("usage"), "{bar}");

    update(&mut s, rate_limit("allowed_warning", 9000, 0.85));
    let bar = text(&draw(&mut s, 140, 20));
    assert!(bar.contains("usage 85%"), "{bar}");

    update(&mut s, rate_limit("rejected", 7230, 1.0));
    update(&mut s, rate_limit("rejected", 7200, 1.0));
    let bar = text(&draw(&mut s, 140, 20));
    assert!(bar.contains("limit · resets in 2h 0m"), "{bar}");
    assert_eq!(notice_count(&s, "Claude usage limit reached"), 1);
    assert_eq!(notice_count(&s, "Ctrl+T continues on a local model"), 1);
    // Nothing switched by itself.
    assert_eq!(s.status.route, "claude");
    // No "unsupported event" row.
    assert_eq!(notice_count(&s, "rate_limit_event"), 0);

    // Back under the limit, then over again: a new notice.
    update(&mut s, rate_limit("allowed", 9000, 0.1));
    let bar = text(&draw(&mut s, 140, 20));
    assert!(!bar.contains("limit ·"), "{bar}");
    update(&mut s, rate_limit("rejected", 7200, 1.0));
    assert_eq!(notice_count(&s, "Claude usage limit reached"), 2);
}

#[test]
fn the_btw_box_draws_over_the_conversation() {
    let mut s = on();
    s.btw = Some(turbid_chat::state::Btw {
        question: "which file?".into(),
        answer: None,
    });
    let screen = text(&draw(&mut s, 100, 30));
    assert!(screen.contains("btw · local model"), "{screen}");
    assert!(screen.contains("the local model is thinking"), "{screen}");
    s.btw = Some(turbid_chat::state::Btw {
        question: "which file?".into(),
        answer: Some(Ok("It was **auth.rs**.".into())),
    });
    let screen = text(&draw(&mut s, 100, 30));
    assert!(screen.contains("It was auth.rs."), "{screen}");
    assert!(screen.contains("esc closes"), "{screen}");
}

#[test]
fn the_diff_and_stats_panels_fill_the_screen() {
    use turbid_chat::panels::{DayRow, DiffView, FileDiff, Panel, StatsView};
    let mut s = on();
    s.panel = Some(Panel::Diff(DiffView {
        files: vec![
            FileDiff {
                path: "src/a.rs".into(),
                added: 1,
                removed: 1,
                change: Some(turbid_chat::diff::Change {
                    path: "src/a.rs".into(),
                    hunks: vec![("let x = 1;\n".into(), "let x = 2;\n".into())],
                    first_line: Some(1),
                }),
                note: None,
            },
            FileDiff {
                path: "logo.png".into(),
                added: 0,
                removed: 0,
                change: None,
                note: Some("binary".into()),
            },
        ],
        sel: 0,
        scroll: 0,
    }));
    let screen = text(&draw(&mut s, 100, 20));
    assert!(screen.contains("/diff · 2 files against HEAD"), "{screen}");
    assert!(
        screen.contains("src/a.rs") && screen.contains("+1 −1"),
        "{screen}"
    );
    assert!(
        screen.contains("logo.png") && screen.contains("binary"),
        "{screen}"
    );
    assert!(screen.contains("let x = 2;"), "{screen}");

    let local = turbid_core::trace::Totals {
        requests: 4,
        local_requests: 3,
        local_tokens: 9000,
        cost_avoided_usd: 0.25,
        escalations: 0,
        repaired: 0,
    };
    s.panel = Some(Panel::Stats(StatsView {
        days: vec![
            DayRow {
                label: "12-15".into(),
                claude_in: 12_000,
                claude_out: 3_000,
                local: Some(local),
            },
            DayRow {
                label: "12-14".into(),
                claude_in: 0,
                claude_out: 0,
                local: None,
            },
        ],
        note: "Claude: this folder only.".into(),
        gates: Some("Gates: 2 tasks, 50% first try".into()),
        scroll: 0,
    }));
    let screen = text(&draw(&mut s, 120, 20));
    assert!(screen.contains("/stats · last 14 days"), "{screen}");
    assert!(
        screen.contains("12-15") && screen.contains("12.0k") && screen.contains("$0.25"),
        "{screen}"
    );
    assert!(screen.contains("12-14") && screen.contains("—"), "{screen}");
    assert!(screen.contains("total"), "{screen}");
    assert!(screen.contains("Claude: this folder only."), "{screen}");
    assert!(screen.contains("Gates: 2 tasks, 50% first try"), "{screen}");
    if let Some(Panel::Stats(v)) = &mut s.panel {
        v.gates = None;
    }
    let screen = text(&draw(&mut s, 120, 20));
    assert!(!screen.contains("Gates:"), "{screen}");
}

#[test]
fn remapped_keys_move_the_action_and_free_the_old_key() {
    let mut s = on();
    let over = std::collections::BTreeMap::from([
        ("route".to_owned(), "f5".to_owned()),
        ("stash".to_owned(), "alt+s".to_owned()),
    ]);
    let (keys, problems) = turbid_chat::keys::Keys::from_config(&over);
    assert!(problems.is_empty(), "{problems:?}");
    s.keys = keys;
    let screen = text(&draw(&mut s, 140, 30));
    assert!(
        screen.contains("F5 route"),
        "the hints name the new key: {screen}"
    );

    let ctrl_t = Msg::Key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    update(&mut s, ctrl_t);
    assert_eq!(s.target_route(), "claude", "ctrl+t no longer switches");
    update(&mut s, key(KeyCode::F(5)));
    assert_eq!(s.target_route(), "local:qwen", "f5 switches");

    for c in "draft".chars() {
        update(&mut s, key(KeyCode::Char(c)));
    }
    update(
        &mut s,
        Msg::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
    );
    assert_eq!(s.input.text(), "draft", "ctrl+s no longer stashes");
    update(
        &mut s,
        Msg::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT)),
    );
    assert_eq!(s.input.text(), "", "alt+s stashes");

    // /help names the new keys.
    send(&mut s, "/help");
    let screen = text(&draw(&mut s, 200, 40));
    assert!(screen.contains("f5 switch route"), "{screen}");
}

#[test]
fn the_status_bar_follows_status_items() {
    let mut s = on();
    update(
        &mut s,
        line(
            json!({"type": "system", "subtype": "init", "model": "opus-test",
            "permissionMode": "default", "session_id": "s1"}),
        ),
    );
    let bar = |s: &mut ChatState| {
        let t = text(&draw(s, 140, 30));
        t.lines().last().unwrap_or_default().to_owned()
    };
    let full = bar(&mut s);
    assert!(
        full.contains("CLAUDE") && full.contains("opus-test"),
        "{full}"
    );
    assert!(full.contains("history"), "{full}");
    assert!(full.find("CLAUDE") < full.find("opus-test"), "{full}");

    s.status_items = vec!["model".into(), "route".into()];
    let custom = bar(&mut s);
    assert!(
        custom.find("opus-test") < custom.find("CLAUDE"),
        "model first: {custom}"
    );
    assert!(!custom.contains("history"), "no hints: {custom}");
    assert!(!custom.contains("default"), "no mode: {custom}");

    send(&mut s, "/statusline");
    let screen = text(&draw(&mut s, 200, 40));
    assert!(screen.contains("Status bar: model, route"), "{screen}");
}

fn goal(value: Value) -> Msg {
    line(json!({"type": "active_goal", "value": value, "session_id": "s1"}))
}

#[test]
fn an_active_goal_shows_in_the_bar_and_the_right_column() {
    let mut s = on();
    let shown = text(&draw(&mut s, 140, 30));
    assert!(!shown.contains("goal"), "{shown}");
    update(
        &mut s,
        goal(json!({"condition": "all tests in crates/turbid-chat pass",
            "iterations": 3, "last_reason": "two snapshots differ"})),
    );
    let shown = text(&draw(&mut s, 140, 30));
    assert!(shown.contains("◎ goal · 3 checks"), "{shown}");
    // The box is narrow: the condition and the reason wrap.
    assert!(shown.contains("│ all tests in "), "{shown}");
    assert!(shown.contains("│ crates/turbid-chat pass "), "{shown}");
    assert!(shown.contains("│ last check: two snapshots "), "{shown}");
    update(&mut s, goal(json!({"condition": "x", "paused": true})));
    let shown = text(&draw(&mut s, 140, 30));
    assert!(shown.contains("⏸ goal paused"), "{shown}");
    update(&mut s, goal(Value::Null));
    let shown = text(&draw(&mut s, 140, 30));
    assert!(!shown.contains("goal"), "{shown}");
}

#[test]
fn a_click_on_the_goal_opens_it_or_says_it_when_narrow() {
    let mut s = on();
    update(
        &mut s,
        goal(json!({"condition": "ship the goal indicator"})),
    );
    s.side_hidden = true;
    draw(&mut s, 140, 30);
    click(&mut s, &Click::Goal);
    assert!(!s.side_hidden);
    assert!(s.goal_open);
    draw(&mut s, 80, 24);
    click(&mut s, &Click::Goal);
    assert_eq!(notice_count(&s, "Goal: ship the goal indicator"), 1);
}

#[test]
fn the_bar_waits_for_you_while_a_prompt_is_open() {
    let mut s = on();
    send(&mut s, "Create hello.txt with hi");
    update(
        &mut s,
        line(
            json!({"type": "control_request", "request_id": "r1", "request": {
            "subtype": "can_use_tool", "tool_name": "Write", "tool_use_id": "t1",
            "input": {"file_path": "/nonexistent/turbid-test/hello.txt", "content": "hi"}}}),
        ),
    );
    let shown = text(&draw(&mut s, 80, 24));
    let bar = shown.lines().last().unwrap();
    assert!(bar.contains("waiting for you"), "{shown}");
    assert!(!bar.contains("thinking"), "{shown}");
}

#[test]
fn hints_are_dropped_whole_and_default_mode_is_not_shown() {
    for w in [80u16, 100, 120, 140] {
        let mut s = on();
        let b = draw(&mut s, w, 24);
        let shown = text(&b);
        let bar = shown.lines().last().unwrap();
        assert!(!bar.trim_end().ends_with('…'), "{w}: {bar}");
        assert!(!bar.contains(" default "), "{w}: {bar}");
    }
}

#[test]
fn a_running_turn_says_esc_to_interrupt_once() {
    let mut s = on();
    send(&mut s, "hi");
    let shown = text(&draw(&mut s, 80, 24));
    assert_eq!(
        shown.to_lowercase().matches("esc to interrupt").count(),
        1,
        "{shown}"
    );
}

#[test]
fn a_local_route_never_shows_a_claude_model_name() {
    let mut s = on();
    s.status.route = "local:qwen".into();
    s.status.model = "claude-sonnet-5-5".into();
    let shown = text(&draw(&mut s, 140, 24));
    assert!(!shown.contains("claude-sonnet"), "{shown}");
}

#[test]
fn a_running_turn_shows_its_elapsed_time() {
    let mut s = on();
    send(&mut s, "hi");
    let t0 = s.now_ms;
    update(&mut s, Msg::Tick(t0 + 12_400));
    let shown = text(&draw(&mut s, 80, 24));
    assert!(shown.contains("1 · claude · 12s"), "{shown}");
}

#[test]
fn a_subscription_hides_dollar_amounts() {
    let mut s = on();
    send(&mut s, "hi");
    update(
        &mut s,
        line(
            json!({"type": "result", "subtype": "success", "is_error": false,
            "duration_ms": 1000, "num_turns": 1, "total_cost_usd": 0.42, "session_id": "s1",
            "result": "ok", "usage": {"input_tokens": 1, "output_tokens": 1}}),
        ),
    );
    let shown = text(&draw(&mut s, 120, 24));
    assert!(shown.contains("$0.42"), "{shown}");
    update(&mut s, rate_limit("allowed", 9000, 0.2));
    let shown = text(&draw(&mut s, 120, 24));
    assert!(!shown.contains('$'), "{shown}");
    send(&mut s, "/status");
    let shown = text(&draw(&mut s, 120, 24));
    assert!(
        shown.contains("cost included in the subscription"),
        "{shown}"
    );
    assert!(!shown.contains('$'), "{shown}");
}

fn result(cost: f64) -> Msg {
    line(
        json!({"type": "result", "subtype": "success", "is_error": false,
        "duration_ms": 1000, "num_turns": 1, "total_cost_usd": cost, "session_id": "s1",
        "result": "ok", "usage": {"input_tokens": 1, "output_tokens": 1}}),
    )
}

const MIN: u64 = 60_000;

fn at(s: &mut ChatState, min: u64) -> Vec<String> {
    update(s, Msg::Tick(min * MIN))
        .into_iter()
        .filter_map(|e| match e {
            Effect::Send(o) => Some(o.text),
            _ => None,
        })
        .collect()
}

fn ready(s: &mut ChatState, route: &str) {
    update(
        s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
    update(s, Msg::Engine(EngineEvent::Switched));
    update(s, Msg::Engine(EngineEvent::Ready(Box::default())));
}

/// Claude's answers, an interrupt, `/clear` and another `/loop` leave it running.
#[test]
fn only_loop_clear_ends_a_loop() {
    let mut s = on();
    send(&mut s, "/loop 5m check it");
    assert!(s.busy, "the first round goes at once");
    assert!(text(&draw(&mut s, 120, 24)).contains("loop 5m"));
    // A round longer than the interval: the next one counts from its end.
    assert!(at(&mut s, 7).is_empty());
    update(&mut s, result(0.1));
    assert!(at(&mut s, 7).is_empty());
    assert_eq!(
        s.loop_due_in(8 * MIN),
        Some(std::time::Duration::from_secs(240))
    );
    assert!(at(&mut s, 11).is_empty());
    assert_eq!(at(&mut s, 12), ["check it"]);
    // Interrupted: still there, a whole interval later.
    update(&mut s, key(KeyCode::Esc));
    update(&mut s, result(0.1));
    assert!(at(&mut s, 13).is_empty());
    send(&mut s, "/loop 1m other");
    assert!(at(&mut s, 17).is_empty());
    assert_eq!(at(&mut s, 18), ["check it"]);
    update(&mut s, result(0.1));
    at(&mut s, 18);
    // A fresh session: it waits for it, then goes on. What is being typed stays.
    send(&mut s, "/clear");
    assert!(at(&mut s, 30).is_empty());
    ready(&mut s, "claude");
    for c in "draft".chars() {
        update(&mut s, key(KeyCode::Char(c)));
    }
    assert_eq!(at(&mut s, 30), ["check it"]);
    assert_eq!(s.input.text(), "draft");
    s.input.take();
    update(&mut s, result(0.1));
    send(&mut s, "/loop clear");
    assert!(s.repeat.is_none() && s.loop_due_in(0).is_none());
    assert!(at(&mut s, 500).is_empty());
}

#[test]
fn a_loop_started_on_a_local_route_never_goes_to_claude() {
    let mut s = on();
    send(&mut s, "/route local:qwen");
    ready(&mut s, "local:qwen");
    send(&mut s, "/loop 1m private");
    update(&mut s, result(0.0));
    at(&mut s, 0);
    send(&mut s, "/route claude");
    ready(&mut s, "claude");
    assert!(at(&mut s, 5).is_empty());
    let waits = s.transcript.blocks.iter().any(|b| {
        matches!(&b.kind, turbid_chat::transcript::Kind::Notice { text, .. }
            if text.contains("waits for a local route"))
    });
    assert!(waits);
    // Nothing to wake up for until the route changes.
    assert!(s.loop_due_in(5 * MIN).is_none());
    send(&mut s, "/route local:qwen");
    ready(&mut s, "local:qwen");
    assert_eq!(at(&mut s, 6), ["private"]);
}

/// Before the first launch lands, the configured route may still turn out to be a local one.
#[test]
fn a_loop_typed_before_the_route_is_known_stays_off_claude_after_a_switch() {
    let mut s = ChatState::new(ChatTheme::plain(), "…");
    s.routes = vec!["claude".into(), "local:qwen".into()];
    send(&mut s, "/loop 1m private");
    send(&mut s, "/route claude");
    ready(&mut s, "claude");
    assert!(at(&mut s, 5).is_empty());
    send(&mut s, "/route local:qwen");
    ready(&mut s, "local:qwen");
    assert_eq!(at(&mut s, 6), ["private"]);

    // Without a switch it goes where the configured route leads.
    let mut s = ChatState::new(ChatTheme::plain(), "…");
    send(&mut s, "/loop 1m check it");
    ready(&mut s, "claude");
    assert_eq!(at(&mut s, 0), ["check it"]);
}

#[test]
fn turns_after_the_subscription_is_seen_and_after_clear_show_no_cost() {
    let mut s = on();
    update(&mut s, rate_limit("allowed", 9000, 0.2));
    send(&mut s, "first");
    update(&mut s, result(0.31));
    let shown = text(&draw(&mut s, 120, 24));
    assert!(!shown.contains('$'), "{shown}");
    send(&mut s, "/clear");
    update(
        &mut s,
        Msg::Attached {
            route: "claude".into(),
            notes: vec![],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    send(&mut s, "second");
    update(&mut s, result(0.57));
    let shown = text(&draw(&mut s, 120, 24));
    assert!(!shown.contains('$'), "{shown}");
}

#[test]
fn the_running_turn_keeps_its_clock_when_a_message_is_queued() {
    let mut s = on();
    let t0 = s.now_ms;
    send(&mut s, "first");
    update(&mut s, Msg::Tick(t0 + 3_000));
    send(&mut s, "second");
    update(&mut s, Msg::Tick(t0 + 20_000));
    let shown = text(&draw(&mut s, 80, 30));
    assert!(shown.contains("1 · claude · 20s"), "{shown}");
    assert!(!shown.contains("2 · claude · 1"), "{shown}");
}

#[test]
fn a_goal_without_checks_says_only_goal() {
    let mut s = on();
    update(&mut s, goal(json!({"condition": "ship"})));
    let shown = text(&draw(&mut s, 140, 30));
    let bar = shown.lines().last().unwrap();
    assert!(bar.contains(" ◎ goal "), "{bar}");
    assert!(!bar.contains("check"), "{bar}");
}

#[test]
fn an_opened_goal_shows_whole_and_never_blanks_the_column() {
    let mut s = on();
    let cond = format!(
        "{}zenith",
        "keep every test green and the frames fast ".repeat(4)
    );
    // "zenith" is the last word: shown only when the box is open.
    update(
        &mut s,
        goal(
            json!({"condition": cond, "last_reason": "two snapshots differ and the perf \
            test is slow on the scroll case, which needs a look"}),
        ),
    );
    let closed = text(&draw(&mut s, 140, 40));
    assert!(closed.contains("…"), "{closed}");
    assert!(!closed.contains("zenith"), "{closed}");
    draw(&mut s, 140, 40);
    // The status bar's goal block (the box's left edge is the column's drag handle).
    let bar = s
        .hits
        .iter()
        .filter(|h| h.click == Click::Goal)
        .max_by_key(|h| h.y)
        .cloned()
        .unwrap();
    for kind in [MouseKind::Down, MouseKind::Up] {
        update(
            &mut s,
            Msg::Mouse {
                kind,
                col: bar.x + 1,
                row: bar.y,
            },
        );
    }
    assert!(s.goal_open);
    let open = text(&draw(&mut s, 140, 40));
    assert!(open.contains("zenith"), "{open}");
    assert!(open.contains("needs a look"), "{open}");
    // Far longer than the column: the box is cut, the column is not blank.
    update(
        &mut s,
        goal(json!({"condition": "make every test pass ".repeat(80)})),
    );
    let tall = text(&draw(&mut s, 140, 30));
    assert!(tall.contains("╭─ goal"), "{tall}");
    assert!(tall.contains("more"), "{tall}");
}

#[test]
fn the_task_list_lives_in_the_right_column_while_claude_works() {
    let mut s = on();
    send(&mut s, "work");
    tasks(&mut s, 3);
    let shown = text(&draw(&mut s, 140, 30));
    assert!(s.busy);
    assert!(shown.contains("╭─ plan"), "{shown}");
    assert!(shown.contains("task 558"), "{shown}");
    // The working line stays above the input, without a second copy of the list.
    assert!(shown.contains("Working…"), "{shown}");
    assert!(!shown.contains("⎿"), "{shown}");
    // Hidden column (Alt+P): the list goes back under the working line.
    s.side_hidden = true;
    let shown = text(&draw(&mut s, 140, 30));
    assert!(shown.contains("⎿ ☐ #558 task 558"), "{shown}");
}

#[test]
fn a_cramped_screen_never_loses_the_task_list() {
    let mut s = on();
    send(&mut s, "work");
    tasks(&mut s, 3);
    // A tall draft leaves the working area a single row.
    for _ in 0..20 {
        for c in "line".chars() {
            update(&mut s, key(KeyCode::Char(c)));
        }
        update(
            &mut s,
            Msg::Key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL)),
        );
    }
    for (w, h) in [(140u16, 12u16), (100, 12)] {
        let shown = text(&draw(&mut s, w, h));
        assert!(
            shown.contains("task 558") || shown.contains("3 todos"),
            "{w}x{h}\n{shown}"
        );
    }
}

/// The logo, at rest.
const LOGO: [&str; 5] = [
    r" _____ _   _ ____  ____ ___ ____",
    r"|_   _| | | |  _ \| __ )_ _|  _ \",
    r"  | | | | | | |_) |  _ \| || | | |",
    r"  | | | |_| |  _ <| |_) | || |_| |",
    r"  |_|  \___/|_| \_\____/___|____/",
];

fn has_logo(shown: &str) -> bool {
    LOGO.iter().all(|l| shown.contains(l))
}

/// A chat whose card has every field, so it is as tall as it gets.
fn full_card(mut s: ChatState) -> ChatState {
    s.project = "proj".into();
    s.branch = Some("main".into());
    s.status.model = "claude-opus-5-6".into();
    s.status.permission_mode = "default".into();
    s
}

#[test]
fn the_logo_moves_while_loading_and_rests_when_ready() {
    let mut s = full_card(ChatState::new(ChatTheme::dark(), "claude"));
    update(&mut s, Msg::Tick(1000));
    let a = draw(&mut s, 100, 30);
    assert!(text(&a).contains("╭─ welcome"), "{}", text(&a));
    update(&mut s, Msg::Tick(1200));
    assert_ne!(a, draw(&mut s, 100, 30), "nothing moved");
    assert!(s.logo_moving());

    let mut s = full_card(on());
    update(&mut s, Msg::Tick(1000));
    let ring = draw(&mut s, 100, 30);
    assert!(s.logo_moving(), "the last ring still runs");
    update(&mut s, Msg::Tick(4000));
    let rest = draw(&mut s, 100, 30);
    assert_ne!(ring, rest);
    assert!(has_logo(&text(&rest)), "{}", text(&rest));
    assert!(!s.logo_moving() && !s.animating());
    update(&mut s, Msg::Tick(9000));
    assert_eq!(rest, draw(&mut s, 100, 30));
}

#[test]
fn the_logo_gives_way_on_a_small_terminal() {
    let mut s = full_card(on());
    update(&mut s, Msg::Tick(4000));
    let shown = text(&draw(&mut s, 80, 24));
    assert!(has_logo(&shown), "{shown}");
    assert!(shown.contains("manage") && shown.contains("╰"), "{shown}");
    for (w, h) in [(80, 23), (36, 40)] {
        let shown = text(&draw(&mut s, w, h));
        assert!(!has_logo(&shown), "{shown}");
        assert!(shown.contains("◆ Turbid"), "{shown}");
        assert!(w < 80 || shown.contains("manage"), "{shown}");
    }
    // Every size draws, in every phase.
    for now in [0, 700, 2500] {
        let mut s = full_card(ChatState::new(ChatTheme::dark(), "claude"));
        update(&mut s, Msg::Tick(now));
        for w in (1..130).step_by(7) {
            for h in 1..40 {
                draw(&mut s, w, h);
            }
        }
    }
}

#[test]
fn startup_notes_show_under_the_welcome_card() {
    let mut s = full_card(ChatState::new(ChatTheme::dark(), "local:qwen"));
    draw(&mut s, 100, 30);
    update(
        &mut s,
        Msg::Attached {
            route: "local:qwen".into(),
            notes: vec!["turbid: nothing is sent to Anthropic".into()],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    update(&mut s, Msg::Tick(4000));
    let shown = text(&draw(&mut s, 100, 30));
    assert!(has_logo(&shown), "{shown}");
    assert!(shown.contains("nothing is sent to Anthropic"), "{shown}");
    // The notes come first when there is no room for both.
    let shown = text(&draw(&mut s, 100, 14));
    assert!(!shown.contains("╭─ welcome"), "{shown}");
    assert!(shown.contains("nothing is sent to Anthropic"), "{shown}");
    // The conversation takes the card's place.
    send(&mut s, "hi");
    let shown = text(&draw(&mut s, 100, 40));
    assert!(!shown.contains("╭─ welcome"), "{shown}");
    assert!(!s.logo_moving());
}

#[test]
fn the_logo_has_no_colour_with_no_color() {
    let mut s = full_card(ChatState::new(ChatTheme::plain(), "claude"));
    for now in [0, 900, 1800] {
        update(&mut s, Msg::Tick(now));
        let b = draw(&mut s, 100, 30);
        assert!(
            b.content
                .iter()
                .all(|c| c.fg == ratatui::style::Color::Reset
                    && c.bg == ratatui::style::Color::Reset)
        );
    }
}
