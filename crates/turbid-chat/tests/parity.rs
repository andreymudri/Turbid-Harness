//! What Turbid does itself where Claude Code's headless mode refuses: `/memory`, `/add-dir`,
//! `/export`, `/status`, `/hooks`, `!` commands, Ctrl+G and notifications.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use turbid_chat::parity::Memory;
use turbid_chat::state::{ChatState, Effect, Msg, NOTIFY_AFTER_MS, update};
use turbid_chat::transcript::Kind;
use turbid_chat::{RelaunchRequest, RouteChoice};
use turbid_engine::EngineEvent;
use turbid_engine::protocol::Inbound;
use turbid_tui::theme::ChatTheme;

fn key(code: KeyCode, m: KeyModifiers) -> Msg {
    Msg::Key(KeyEvent::new(code, m))
}

fn line(v: Value) -> Msg {
    Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v))))
}

fn on(route: &str) -> ChatState {
    let mut s = ChatState::new(ChatTheme::plain(), route);
    s.routes = vec!["claude".into(), "local:qwen".into()];
    attach(&mut s, route);
    update(
        &mut s,
        line(json!({"type": "system", "subtype": "init", "session_id": "sess-1", "model": "opus"})),
    );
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
    update(s, Msg::Engine(EngineEvent::Switched));
    update(s, Msg::Engine(EngineEvent::Ready(Box::default())));
}

/// Type `text` and press Enter; the effects of the Enter.
fn enter(s: &mut ChatState, text: &str) -> Vec<Effect> {
    for c in text.chars() {
        update(s, key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    // Commands: a trailing space closes the menu so Enter submits exactly this.
    if text.starts_with('/') {
        update(s, key(KeyCode::Char(' '), KeyModifiers::NONE));
    }
    update(s, key(KeyCode::Enter, KeyModifiers::NONE))
}

fn sent_text(fx: &[Effect]) -> Option<String> {
    fx.iter().find_map(|e| match e {
        Effect::Send(o) => o.content[0]["text"].as_str().map(str::to_owned),
        _ => None,
    })
}

fn notices(s: &ChatState) -> String {
    s.transcript
        .blocks
        .iter()
        .filter_map(|b| match &b.kind {
            Kind::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn result(s: &mut ChatState) -> Vec<Effect> {
    update(
        s,
        line(
            json!({"type": "result", "subtype": "success", "duration_ms": 5, "total_cost_usd": 0.0, "usage": {"output_tokens": 1}}),
        ),
    )
}

#[test]
fn a_bang_command_runs_here_and_its_output_goes_with_the_next_message() {
    let mut s = on("claude");
    let fx = enter(&mut s, "!git status");
    let epoch = match fx.as_slice() {
        [Effect::RunShell { epoch, cmd }] => {
            assert_eq!(cmd, "git status");
            *epoch
        }
        other => panic!("one RunShell, got {other:?}"),
    };
    update(
        &mut s,
        Msg::ShellDone {
            epoch,
            cmd: "git status".into(),
            output: "On branch main\n".into(),
            code: Some(0),
        },
    );
    assert!(notices(&s).contains("On branch main"));
    let fx = enter(&mut s, "what changed?");
    let text = sent_text(&fx).expect("sent");
    assert!(
        text.starts_with(
            "<bash-input>git status</bash-input>\n<bash-stdout>On branch main\n</bash-stdout>"
        ),
        "{text}"
    );
    assert!(text.ends_with("what changed?"));
    // The transcript shows what the user typed, and the context went once.
    assert!(
        s.transcript
            .blocks
            .iter()
            .any(|b| matches!(&b.kind, Kind::User { text, .. } if text == "what changed?"))
    );
    result(&mut s);
    assert_eq!(sent_text(&enter(&mut s, "again")).unwrap(), "again");
}

#[test]
fn bang_output_from_a_local_conversation_never_goes_to_claude() {
    let mut s = on("local:qwen");
    let fx = enter(&mut s, "!cat notes.txt");
    let Effect::RunShell { epoch, .. } = fx[0].clone() else {
        panic!("RunShell")
    };
    // Output that arrived on the local route, then a switch to Claude.
    update(
        &mut s,
        Msg::ShellDone {
            epoch,
            cmd: "cat notes.txt".into(),
            output: "local secret".into(),
            code: Some(0),
        },
    );
    enter(&mut s, "/route claude");
    assert!(
        s.shell_context.is_empty(),
        "dropped with the old conversation"
    );
    attach(&mut s, "claude");
    assert!(!sent_text(&enter(&mut s, "hi")).unwrap().contains("secret"));
    // Output still running when the switch happened: it comes back too late and is dropped.
    let mut s = on("local:qwen");
    let fx = enter(&mut s, "!cat notes.txt");
    let Effect::RunShell { epoch, .. } = fx[0].clone() else {
        panic!("RunShell")
    };
    enter(&mut s, "/route claude");
    attach(&mut s, "claude");
    update(
        &mut s,
        Msg::ShellDone {
            epoch,
            cmd: "cat notes.txt".into(),
            output: "local secret".into(),
            code: Some(0),
        },
    );
    assert!(s.shell_context.is_empty());
    assert!(!sent_text(&enter(&mut s, "hi")).unwrap().contains("secret"));
}

#[test]
fn ctrl_g_edits_the_input_in_the_editor() {
    let mut s = on("claude");
    for c in "draft".chars() {
        update(&mut s, key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    let fx = update(&mut s, key(KeyCode::Char('g'), KeyModifiers::CONTROL));
    assert_eq!(fx, vec![Effect::EditInput("draft".into())]);
    update(&mut s, Msg::Edited("a longer\nmessage".into()));
    assert_eq!(s.input.text(), "a longer\nmessage");
}

#[test]
fn memory_export_hooks_status_and_the_refused_ones() {
    let mut s = on("claude");
    assert_eq!(
        enter(&mut s, "/memory"),
        vec![Effect::EditMemory(Memory::Project)]
    );
    assert_eq!(
        enter(&mut s, "/memory user"),
        vec![Effect::EditMemory(Memory::User)]
    );
    assert!(enter(&mut s, "/memory team").is_empty());
    assert!(notices(&s).contains("Usage: /memory"));
    assert_eq!(enter(&mut s, "/hooks"), vec![Effect::LoadHooks]);

    enter(&mut s, "hello there");
    match enter(&mut s, "/export notes.md").as_slice() {
        [Effect::Export { path, markdown }] => {
            assert_eq!(path.as_deref(), Some("notes.md"));
            assert!(markdown.contains("hello there"), "{markdown}");
        }
        other => panic!("one Export, got {other:?}"),
    }

    assert!(enter(&mut s, "/status").is_empty());
    let n = notices(&s);
    assert!(
        n.contains("route claude") && n.contains("model opus") && n.contains("sess-1"),
        "{n}"
    );

    for c in ["vim", "statusline", "terminal-setup", "bashes"] {
        let fx = enter(&mut s, &format!("/{c}"));
        assert!(fx.is_empty(), "/{c} is not sent to Claude Code: {fx:?}");
        assert!(notices(&s).contains(&format!("/{c}:")));
    }
    // The menu offers the new commands.
    let names: Vec<String> = turbid_chat::commands::entries(None)
        .into_iter()
        .map(|e| e.name)
        .collect();
    for c in ["memory", "add-dir", "export", "status", "hooks"] {
        assert!(names.iter().any(|n| n == c), "{c} in the menu");
    }
}

#[test]
fn add_dir_restarts_on_the_same_route_and_session_and_sticks() {
    let mut s = on("local:qwen");
    let fx = enter(&mut s, "/add-dir ../shared");
    let req = fx
        .iter()
        .find_map(|e| match e {
            Effect::Relaunch { request, new_chat } => {
                assert!(!new_chat, "same conversation");
                Some(request.clone())
            }
            _ => None,
        })
        .expect("a relaunch");
    assert_eq!(
        req,
        RelaunchRequest {
            route: RouteChoice::Local("qwen".into()),
            resume: Some("sess-1".into()),
            add_dirs: vec!["../shared".into()],
        }
    );
    attach(&mut s, "local:qwen");
    // Later launches keep the folder, and the privacy rule still holds.
    let fx = enter(&mut s, "/route claude");
    let req = fx
        .iter()
        .find_map(|e| match e {
            Effect::Relaunch { request, .. } => Some(request.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(req.add_dirs, vec!["../shared".to_owned()]);
    assert_eq!(req.resume, None);
    // Not while a switch is under way.
    let fx = enter(&mut s, "/add-dir other");
    assert!(fx.is_empty());
    assert!(notices(&s).contains("Wait until Claude Code is ready"));
}

#[test]
fn a_turn_that_ends_while_the_user_is_away_notifies() {
    let notified = |fx: &[Effect]| fx.iter().any(|e| matches!(e, Effect::Notify(_)));
    // Focus lost: notify at the end of any turn, and for a permission request.
    let mut s = on("claude");
    update(&mut s, Msg::Focus(false));
    enter(&mut s, "go");
    assert!(notified(&result(&mut s)));
    let ask = update(
        &mut s,
        line(
            json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}}}),
        ),
    );
    assert!(notified(&ask));
    // Focus here: never.
    let mut s = on("claude");
    update(&mut s, Msg::Focus(true));
    update(&mut s, Msg::Tick(0));
    enter(&mut s, "go");
    update(&mut s, Msg::Tick(NOTIFY_AFTER_MS * 2));
    assert!(!notified(&result(&mut s)));
    // Focus never reported: only after a long turn.
    let mut s = on("claude");
    update(&mut s, Msg::Tick(1_000));
    enter(&mut s, "go");
    update(&mut s, Msg::Tick(2_000));
    assert!(!notified(&result(&mut s)));
    enter(&mut s, "go again");
    update(&mut s, Msg::Tick(2_000 + NOTIFY_AFTER_MS + 1));
    assert!(notified(&result(&mut s)));
}
