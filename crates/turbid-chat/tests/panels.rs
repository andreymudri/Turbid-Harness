//! Plan approval, the todo list, F2 and rewind.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use turbid_chat::commands::PickKind;
use turbid_chat::state::{ChatState, Effect, Msg, PROMPT_ARM_MS, update};
use turbid_chat::transcript::Kind;
use turbid_chat::view;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::{ControlOut, Inbound, PermissionAnswer};
use turbid_tui::theme::ChatTheme;

fn key(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn line(v: Value) -> Msg {
    Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v))))
}

fn ready() -> ChatState {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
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

fn plan_ask(s: &mut ChatState) {
    update(
        s,
        line(
            json!({"type": "control_request", "request_id": "p1", "request": {"subtype": "can_use_tool", "tool_name": "ExitPlanMode", "input": {"plan": "# Plan\n\n1. do it"}, "tool_use_id": "t1"}}),
        ),
    );
    let t = s.now_ms + PROMPT_ARM_MS;
    update(s, Msg::Tick(t));
}

fn screen(s: &mut ChatState, w: u16, h: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| view::draw(f, s)).unwrap();
    let b = t.backend().buffer().clone();
    (0..h)
        .map(|y| (0..w).map(|x| b[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn approving_a_plan_sets_the_edit_mode() {
    let mut s = ready();
    s.status.permission_mode = "plan".into();
    plan_ask(&mut s);
    assert_eq!(s.prompts[0].choices()[0], "Yes, and auto-accept edits");
    let text = screen(&mut s, 80, 24);
    assert!(text.contains("Ready to code?"), "{text}");
    assert!(text.contains("1. do it"), "{text}");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert!(matches!(
        &fx[0],
        Effect::Permission {
            answer: PermissionAnswer::Allow { .. },
            ..
        }
    ));
    assert_eq!(
        fx[1],
        Effect::Control(ControlOut::SetPermissionMode {
            mode: "acceptEdits".into()
        })
    );
    assert_eq!(s.status.permission_mode, "acceptEdits");

    plan_ask(&mut s);
    let fx = update(&mut s, key(KeyCode::Char('2')));
    assert_eq!(
        fx[1],
        Effect::Control(ControlOut::SetPermissionMode {
            mode: "default".into()
        })
    );
}

#[test]
fn keep_planning_denies_without_leaving_plan_mode() {
    let mut s = ready();
    s.status.permission_mode = "plan".into();
    plan_ask(&mut s);
    let fx = update(&mut s, key(KeyCode::Esc));
    match &fx[..] {
        [
            Effect::Permission {
                answer: PermissionAnswer::Deny { message, interrupt },
                ..
            },
        ] => {
            assert!(message.contains("keep planning"));
            assert!(interrupt);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(s.status.permission_mode, "plan");
}

fn todos(s: &mut ChatState) {
    update(
        s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "tool_use", "id": "t9", "name": "TodoWrite", "input": {"todos": [
                {"content": "Read the code", "status": "completed", "activeForm": "Reading the code"},
                {"content": "Write the fix", "status": "in_progress", "activeForm": "Writing the fix"},
                {"content": "Run the tests", "status": "pending", "activeForm": "Running the tests"}
            ]}}]}}),
        ),
    );
}

#[test]
fn todos_show_beside_the_transcript_when_wide_and_as_a_count_when_narrow() {
    let mut s = ready();
    todos(&mut s);
    assert_eq!(s.todos.len(), 3);
    let wide = screen(&mut s, 120, 30);
    assert!(wide.contains("plan"), "{wide}");
    assert!(wide.contains("1 of 3"), "{wide}");
    assert!(wide.contains("✓ Read the code"), "{wide}");
    assert!(wide.contains("→ Writing the fix"), "{wide}");
    assert!(wide.contains("· Run the tests"), "{wide}");
    let narrow = screen(&mut s, 80, 24);
    assert!(!narrow.contains("→ Writing the fix"), "{narrow}");
    assert!(narrow.contains("☐ 2 todos"), "{narrow}");
}

#[test]
fn subagent_todos_do_not_replace_the_main_list() {
    let mut s = ready();
    todos(&mut s);
    update(
        &mut s,
        line(
            json!({"type": "assistant", "parent_tool_use_id": "task1", "message": {"id": "m2", "content": [{"type": "tool_use", "id": "t10", "name": "TodoWrite", "input": {"todos": []}}]}}),
        ),
    );
    assert_eq!(s.todos.len(), 3);
}

#[test]
fn f2_opens_the_management_screens() {
    let mut s = ready();
    assert_eq!(update(&mut s, key(KeyCode::F(2))), vec![Effect::Manage]);
}

#[test]
fn double_esc_rewinds_the_files_to_before_a_message() {
    let mut s = ready();
    for (i, text) in ["first", "second"].iter().enumerate() {
        for c in text.chars() {
            update(&mut s, key(KeyCode::Char(c)));
        }
        update(&mut s, key(KeyCode::Enter));
        update(
            &mut s,
            line(
                json!({"type": "user", "isReplay": true, "uuid": format!("u{i}"), "message": {"role": "user", "content": text}}),
            ),
        );
        update(
            &mut s,
            line(json!({"type": "result", "subtype": "success", "is_error": false})),
        );
    }
    // One Esc arms and opens nothing; another key disarms.
    update(&mut s, key(KeyCode::Esc));
    assert!(s.picker.is_none());
    update(&mut s, key(KeyCode::Char('x')));
    update(&mut s, key(KeyCode::Backspace));
    update(&mut s, key(KeyCode::Esc));
    assert!(s.picker.is_none());
    update(&mut s, key(KeyCode::Esc));
    let p = s.picker.as_ref().expect("rewind list");
    assert_eq!(p.kind, PickKind::Rewind);
    assert_eq!(p.current().unwrap().label, "second", "newest first");
    update(&mut s, key(KeyCode::Down));
    let fx = update(&mut s, key(KeyCode::Enter));
    assert_eq!(
        fx,
        vec![Effect::Rewind {
            user_message_id: "u0".into()
        }]
    );
    // Nothing is claimed until Claude Code answers.
    assert!(!screen(&mut s, 100, 20).contains("Files rewound"));
    update(&mut s, Msg::Rewound(Err("no checkpoint for u0".into())));
    let shown = screen(&mut s, 100, 20);
    assert!(
        shown.contains("Rewind failed: no checkpoint for u0"),
        "{shown}"
    );
    assert!(!shown.contains("Files rewound"), "{shown}");
    update(&mut s, Msg::Rewound(Ok(())));
    assert!(screen(&mut s, 100, 20).contains("Files rewound to before that message"));
}

#[test]
fn keep_planning_by_choice_stays_in_plan_mode() {
    let mut s = ready();
    s.status.permission_mode = "plan".into();
    plan_ask(&mut s);
    update(&mut s, key(KeyCode::Down));
    update(&mut s, key(KeyCode::Down));
    let fx = update(&mut s, key(KeyCode::Enter));
    match &fx[..] {
        [
            Effect::Permission {
                answer: PermissionAnswer::Deny { message, .. },
                ..
            },
        ] => {
            assert!(message.contains("keep planning"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(s.status.permission_mode, "plan");
}

#[test]
fn the_menu_and_pickers_are_drawn() {
    let mut s = ready();
    for c in "/".chars() {
        update(&mut s, key(KeyCode::Char(c)));
    }
    let text = screen(&mut s, 80, 24);
    assert!(text.contains("› /model"), "{text}");
    assert!(text.contains("/resume"), "{text}");
    update(&mut s, key(KeyCode::Backspace));
    for c in "/resume ".chars() {
        update(&mut s, key(KeyCode::Char(c)));
    }
    update(&mut s, key(KeyCode::Enter));
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("p.jsonl"),
        "{\"type\":\"api-request-route\",\"provider\":\"customEndpoint\"}\n{\"type\":\"user\",\"message\":{\"content\":\"maybe local\"}}\n",
    )
    .unwrap();
    update(
        &mut s,
        Msg::Sessions(turbid_chat::sessions::list(tmp.path(), &|_| Vec::new())),
    );
    let text = screen(&mut s, 80, 24);
    assert!(text.contains("Resume a session"), "{text}");
    assert!(text.contains("maybe local (unavailable)"), "{text}");
}

#[test]
fn a_plan_can_be_approved_to_run_on_a_local_model() {
    // Without a local route there is no such choice.
    let mut s = ready();
    s.status.permission_mode = "plan".into();
    plan_ask(&mut s);
    assert_eq!(s.prompts[0].choices().len(), 3);

    let mut s = ready();
    s.routes = vec!["claude".into(), "local:qwen".into()];
    s.status.permission_mode = "plan".into();
    update(
        &mut s,
        line(json!({"type": "system", "subtype": "init", "session_id": "sess-1", "model": "opus"})),
    );
    plan_ask(&mut s);
    assert_eq!(
        s.prompts[0].choices(),
        vec![
            "Yes, and auto-accept edits".to_owned(),
            "Yes, and manually approve edits".to_owned(),
            "Yes, and run it on local:qwen".to_owned(),
            "No, keep planning (esc)".to_owned(),
        ]
    );
    let fx = update(&mut s, key(KeyCode::Char('3')));
    assert!(matches!(
        &fx[0],
        Effect::Permission {
            answer: PermissionAnswer::Allow { .. },
            ..
        }
    ));
    let relaunch = fx
        .iter()
        .find_map(|e| match e {
            Effect::Relaunch { request, new_chat } => Some((request.clone(), *new_chat)),
            _ => None,
        })
        .expect("a route switch");
    assert_eq!(
        relaunch.0.route,
        turbid_chat::RouteChoice::Local("qwen".into())
    );
    assert_eq!(relaunch.0.resume.as_deref(), Some("sess-1"));
    assert!(!relaunch.1, "the same conversation goes on");
    assert_eq!(s.status.permission_mode, "acceptEdits");
    // The plan goes on with a queued message once the local child is up.
    let queued = s.transcript.blocks.iter().any(|b| {
        matches!(&b.kind, Kind::User { text, queued: true, .. } if text == "Go ahead with the plan.")
    });
    assert!(queued);

    // Keep planning is still the last choice.
    let mut s = ready();
    s.routes = vec!["claude".into(), "local:qwen".into()];
    s.status.permission_mode = "plan".into();
    plan_ask(&mut s);
    let fx = update(&mut s, key(KeyCode::Char('4')));
    assert!(matches!(
        &fx[..],
        [Effect::Permission {
            answer: PermissionAnswer::Deny { .. },
            ..
        }]
    ));
}

#[test]
fn a_plan_run_on_local_with_gates_writes_its_task() {
    let ask = |s: &mut ChatState, plan: &str| {
        update(
            s,
            line(
                json!({"type": "control_request", "request_id": "p1", "request": {"subtype": "can_use_tool", "tool_name": "ExitPlanMode", "input": {"plan": plan}, "tool_use_id": "t1"}}),
            ),
        );
        let t = s.now_ms + PROMPT_ARM_MS;
        update(s, Msg::Tick(t));
        update(s, key(KeyCode::Char('3')))
    };
    let plan =
        "# Plan\n\n1. do it\n\nFiles:\n- `src/a.rs`\n- `tests/a.rs`\n\nEstimate: ~40 lines\n";
    let setup = |gates: bool| {
        let mut s = ready();
        s.routes = vec!["claude".into(), "local:qwen".into()];
        s.status.permission_mode = "plan".into();
        s.gates = gates;
        s
    };
    let task = |fx: &[Effect]| {
        fx.iter().find_map(|e| match e {
            Effect::WriteTask(t) => Some(t.clone()),
            _ => None,
        })
    };
    let fx = ask(&mut setup(true), plan);
    let toml = task(&fx).expect("a task file");
    let parsed = turbid_core::gates::Task::parse_toml(&toml).unwrap();
    assert_eq!(parsed.files, vec!["src/a.rs", "tests/a.rs"], "{toml}");
    assert_eq!(parsed.estimate_lines, Some(40), "{toml}");
    // Gates off, or a plan with no Files: or Estimate:, writes nothing.
    assert_eq!(task(&ask(&mut setup(false), plan)), None);
    assert_eq!(task(&ask(&mut setup(true), "# Plan\n\n1. do it")), None);
}
