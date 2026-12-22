//! ↑ on an empty input takes back the latest message Claude has not started on.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use serde_json::{Value, json};
use turbid_chat::state::{ChatState, Effect, Msg, Outgoing, update};
use turbid_engine::EngineEvent;
use turbid_engine::protocol::Inbound;
use turbid_tui::theme::ChatTheme;

fn press(s: &mut ChatState, code: KeyCode) -> Vec<Effect> {
    update(s, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}

fn typed(s: &mut ChatState, text: &str) {
    for c in text.chars() {
        press(s, KeyCode::Char(c));
    }
}

fn send(s: &mut ChatState, text: &str) -> Vec<Effect> {
    typed(s, text);
    press(s, KeyCode::Enter)
}

fn sent(fx: &[Effect]) -> Outgoing {
    match fx {
        [Effect::Send(o)] => o.clone(),
        other => panic!("{other:?}"),
    }
}

fn line(s: &mut ChatState, v: Value) {
    update(
        s,
        Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v)))),
    );
}

fn attach(s: &mut ChatState, route: &str) -> Vec<Effect> {
    let fx = update(
        s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
    update(s, Msg::Engine(EngineEvent::Switched));
    update(s, Msg::Engine(EngineEvent::Ready(Box::default())));
    fx
}

/// Claude on its first turn, and `next` sent behind it.
fn busy(next: &[&str]) -> (ChatState, Vec<Outgoing>) {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    s.routes = vec!["claude".into(), "local:qwen".into()];
    attach(&mut s, "claude");
    let mut out = vec![sent(&send(&mut s, "first"))];
    for t in next {
        out.push(sent(&send(&mut s, t)));
    }
    (s, out)
}

fn answer(s: &mut ChatState, o: &Outgoing, taken: Result<bool, String>) {
    update(
        s,
        Msg::TakenBack {
            id: o.id.clone(),
            taken,
        },
    );
}

fn screen(s: &mut ChatState) -> String {
    let theme = s.theme;
    let (lines, _) = s.transcript.visible(80, 200, 0, &theme, Style::default());
    lines.iter().map(|l| format!("{l}\n")).collect()
}

#[test]
fn up_takes_the_latest_waiting_message_back_once_claude_lets_go() {
    let (mut s, o) = busy(&["second", "third"]);
    assert_eq!(screen(&mut s).matches("(queued)").count(), 2);
    assert_eq!(
        press(&mut s, KeyCode::Up),
        [Effect::TakeBack(o[2].id.clone())]
    );
    // Until Claude Code answers, nothing moves and nothing is asked twice.
    assert_eq!(s.input.text(), "");
    assert!(press(&mut s, KeyCode::Up).is_empty());
    answer(&mut s, &o[2], Ok(true));
    assert_eq!(s.input.text(), "third");
    let shown = screen(&mut s);
    assert!(!shown.contains("third"), "{shown}");
    assert!(shown.contains("second  (queued)"), "{shown}");
    // Edited and sent again: a new message, at the end, on a turn of its own.
    typed(&mut s, "!");
    let again = sent(&press(&mut s, KeyCode::Enter));
    assert_eq!(again.text, "third!");
    assert_ne!(again.id, o[2].id);
    let turns: Vec<usize> = s.transcript.turns().map(|t| t.n).collect();
    assert_eq!(turns, [1, 2, 3]);
}

#[test]
fn a_message_claude_already_has_stays_sent() {
    let (mut s, o) = busy(&["second"]);
    press(&mut s, KeyCode::Up);
    answer(&mut s, &o[1], Ok(false));
    assert_eq!(s.input.text(), "");
    let shown = screen(&mut s);
    assert!(
        shown.contains("second") && !shown.contains("queued"),
        "{shown}"
    );
    assert!(s.flash.as_ref().unwrap().0.contains("already has"));
    // Nothing waits any more: ↑ is the history again.
    assert!(press(&mut s, KeyCode::Up).is_empty());
    assert_eq!(s.input.text(), "second");
}

#[test]
fn an_unknown_answer_keeps_the_message_queued() {
    let (mut s, o) = busy(&["second"]);
    press(&mut s, KeyCode::Up);
    answer(&mut s, &o[1], Err("Claude Code exited".into()));
    assert_eq!(s.input.text(), "");
    assert!(screen(&mut s).contains("second  (queued)"));
    assert_eq!(
        press(&mut s, KeyCode::Up),
        [Effect::TakeBack(o[1].id.clone())]
    );
}

#[test]
fn a_message_claude_started_on_is_no_longer_queued() {
    for started in [
        json!({"type": "command_lifecycle", "state": "started"}),
        json!({"type": "user", "isReplay": true, "message": {"role": "user", "content": "x"}}),
    ] {
        let (mut s, o) = busy(&["second"]);
        let mut v = started.clone();
        v["command_uuid"] = json!(o[1].id);
        v["uuid"] = json!(o[1].id);
        line(&mut s, v);
        assert!(!screen(&mut s).contains("queued"), "{started}");
        assert!(press(&mut s, KeyCode::Up).is_empty());
    }
}

/// The message Claude is answering is not a queued one.
#[test]
fn up_during_the_first_turn_is_the_history() {
    let (mut s, _) = busy(&[]);
    assert!(press(&mut s, KeyCode::Up).is_empty());
    assert_eq!(s.input.text(), "first");
}

#[test]
fn before_claude_is_up_the_message_comes_back_at_once_and_is_not_sent() {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    send(&mut s, "one");
    send(&mut s, "two");
    assert!(press(&mut s, KeyCode::Up).is_empty());
    assert_eq!(s.input.text(), "two");
    let fx = attach(&mut s, "claude");
    let texts: Vec<_> = fx
        .iter()
        .filter_map(|e| match e {
            Effect::Send(o) => Some(o.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["one"]);
}

#[test]
fn images_and_shell_output_come_back_and_text_typed_meanwhile_stays() {
    let (mut s, _) = busy(&[]);
    let dir = tempfile::tempdir().unwrap();
    let paste = |s: &mut ChatState, n: &str| {
        let p = dir.path().join(format!("{n}.png"));
        std::fs::write(&p, [b"\x89PNG\r\n\x1a\n", n.as_bytes()].concat()).unwrap();
        update(s, Msg::Paste(p.to_string_lossy().into_owned()));
        s.images.last().unwrap().clone()
    };
    send(&mut s, "!ls");
    let epoch = 0;
    update(
        &mut s,
        Msg::ShellDone {
            epoch,
            cmd: "ls".into(),
            output: "a.txt".into(),
            code: Some(0),
        },
    );
    let a = paste(&mut s, "A");
    let o = sent(&send(&mut s, "look"));
    assert_eq!(o.content.len(), 2);
    let with_shell = o.content[0]["text"].as_str().unwrap().to_owned();
    assert!(with_shell.contains("a.txt"), "{with_shell}");
    press(&mut s, KeyCode::Up);
    let b = paste(&mut s, "B");
    typed(&mut s, "more");
    answer(&mut s, &o, Ok(true));
    assert_eq!(s.input.text(), "[image 1] look\n[image 2] more");
    let again = sent(&press(&mut s, KeyCode::Enter));
    assert_eq!(again.content[1..], [a, b]);
    assert!(again.content[0]["text"].as_str().unwrap().contains("a.txt"));
}

/// Privacy: a message asked back on a local route does not land in the new Claude chat.
#[test]
fn an_answer_that_comes_after_a_new_chat_began_is_ignored() {
    let mut s = ChatState::new(ChatTheme::plain(), "local:qwen");
    s.routes = vec!["claude".into(), "local:qwen".into()];
    attach(&mut s, "local:qwen");
    send(&mut s, "first");
    let o = sent(&send(&mut s, "secret"));
    press(&mut s, KeyCode::Up);
    send(&mut s, "/route claude");
    answer(&mut s, &o, Ok(true));
    assert_eq!(s.input.text(), "");
    assert!(s.drafts.is_empty());
}

/// Blocks after a message taken back keep their place, and its turn number is used again.
#[test]
fn the_answer_goes_on_after_a_message_is_taken_back() {
    let (mut s, o) = busy(&["second"]);
    line(
        &mut s,
        json!({"type": "assistant", "message": {"id": "m", "content": [{"type": "text", "text": "ANSWER"}]}}),
    );
    press(&mut s, KeyCode::Up);
    answer(&mut s, &o[1], Ok(true));
    line(
        &mut s,
        json!({"type": "result", "subtype": "success", "duration_ms": 5}),
    );
    let shown = screen(&mut s);
    assert!(
        shown.contains("ANSWER") && !shown.contains("second"),
        "{shown}"
    );
    let turns: Vec<_> = s.transcript.turns().map(|t| (t.n, t.duration_ms)).collect();
    assert_eq!(turns, [(1, Some(5))]);
}
