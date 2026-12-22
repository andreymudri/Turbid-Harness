//! The chat state machine, fed keys and the lines recorded from claude 2.1.346.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use turbid_chat::state::{ChatState, Effect, EngineState, Msg, PROMPT_ARM_MS, update};
use turbid_chat::transcript::{Kind, ToolStatus};
use turbid_engine::EngineEvent;
use turbid_engine::protocol::{ControlOut, Inbound, PermissionAnswer};
use turbid_tui::theme::ChatTheme;

pub fn fixture(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/../turbid-engine/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["dir"] == "out")
        .map(|v| v["line"].clone())
        // Keep the tests off the real file system: the recorded path may exist here.
        .map(|v| {
            serde_json::from_str(
                &v.to_string()
                    .replace("/tmp/probe3/", "/nonexistent/turbid-test/"),
            )
            .unwrap()
        })
        .collect()
}

fn key(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn ctrl(c: char) -> Msg {
    Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

fn typed(s: &mut ChatState, text: &str) {
    for c in text.chars() {
        update(s, key(KeyCode::Char(c)));
    }
}

fn line(v: Value) -> Msg {
    Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v))))
}

/// Let the arming delay of a permission prompt pass.
fn arm(s: &mut ChatState) {
    let t = s.now_ms + PROMPT_ARM_MS;
    update(s, Msg::Tick(t));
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

#[test]
fn messages_typed_before_the_route_is_ready_are_queued_then_sent() {
    let mut s = ChatState::new(ChatTheme::plain(), "…");
    typed(&mut s, "hello");
    assert!(update(&mut s, key(KeyCode::Enter)).is_empty());
    assert!(matches!(&s.transcript.blocks[0].kind, Kind::Turn(_)));
    assert!(matches!(
        &s.transcript.blocks[1].kind,
        Kind::User { queued: true, .. }
    ));
    let fx = update(
        &mut s,
        Msg::Attached {
            route: "local:qwen".into(),
            notes: vec!["turbid: local-only run".into()],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    assert!(matches!(&fx[..], [Effect::Send(o)] if o.text == "hello"));
    assert!(matches!(
        &s.transcript.blocks[1].kind,
        Kind::User { queued: false, .. }
    ));
    assert_eq!(s.status.route, "local:qwen");
    assert!(s.busy);
}

#[test]
fn a_recorded_turn_builds_the_transcript_and_asks_for_permission() {
    let mut s = ready();
    typed(&mut s, "Create hello.txt with hi");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert!(matches!(&fx[..], [Effect::Send(_)]));
    let mut answered = false;
    for v in fixture("turn_tool.jsonl") {
        let is_result = v["type"] == "result";
        update(&mut s, line(v));
        if !answered && !s.prompts.is_empty() {
            let p = s.prompts.front().unwrap();
            assert_eq!(p.ask.tool_name, "Write");
            assert_eq!(p.choices().len(), 3, "allow, allow and remember, deny");
            arm(&mut s);
            let fx = update(&mut s, key(KeyCode::Enter));
            match &fx[..] {
                [
                    Effect::Permission {
                        answer: PermissionAnswer::Allow { remember, .. },
                        ..
                    },
                ] => assert!(remember.is_empty()),
                other => panic!("{other:?}"),
            }
            answered = true;
        }
        if is_result {
            assert!(!s.busy);
        }
    }
    assert!(answered);
    let kinds: Vec<String> = s
        .transcript
        .blocks
        .iter()
        .map(|b| match &b.kind {
            Kind::User { text, .. } => format!("user:{text}"),
            Kind::Assistant { text, .. } => format!("assistant:{text}"),
            Kind::Tool(t) => format!("tool:{}:{:?}", t.name, t.status),
            Kind::Notice { text, .. } => format!("notice:{text}"),
            Kind::Thinking { .. } => "thinking".into(),
            Kind::TakenBack => "taken back".into(),
            Kind::Unsupported { kind } => format!("unsupported:{kind}"),
            Kind::Turn(t) => format!("turn:{}:{}:{}", t.n, t.label, t.duration_ms.is_some()),
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            "turn:1:claude:true".to_owned(),
            "user:Create hello.txt with hi".to_owned(),
            "assistant:I'll create the file.".to_owned(),
            format!("tool:Write:{:?}", ToolStatus::Done),
            "assistant:Done. **hi** written.".to_owned(),
        ]
    );
    assert_eq!(s.status.model, "claude-sonnet-5-5");
    assert!(s.status.output_tokens > 0);
}

#[test]
fn remember_and_deny_answers() {
    let ask = json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}, "permission_suggestions": [{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "ls"}], "behavior": "allow", "destination": "localSettings"}], "tool_use_id": "t1"}});
    let mut s = ready();
    update(&mut s, line(ask.clone()));
    assert_eq!(
        s.prompts[0].choices()[1],
        "Yes, and don't ask again for Bash(ls)"
    );
    arm(&mut s);
    let fx = update(&mut s, key(KeyCode::Char('2')));
    match &fx[..] {
        [
            Effect::Permission {
                request_id,
                answer: PermissionAnswer::Allow { remember, .. },
            },
        ] => {
            assert_eq!(request_id, "r1");
            assert_eq!(remember.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    update(&mut s, line(ask));
    let fx = update(&mut s, key(KeyCode::Esc));
    assert!(matches!(
        &fx[..],
        [Effect::Permission {
            answer: PermissionAnswer::Deny {
                interrupt: true,
                ..
            },
            ..
        }]
    ));
    assert!(s.prompts.is_empty());
}

#[test]
fn escape_interrupts_a_busy_turn_and_ctrl_c_quits_twice() {
    let mut s = ready();
    typed(&mut s, "go");
    update(&mut s, key(KeyCode::Enter));
    let fx = update(&mut s, key(KeyCode::Esc));
    assert_eq!(fx, vec![Effect::Control(ControlOut::Interrupt)]);
    update(
        &mut s,
        line(json!({"type": "result", "subtype": "success", "session_id": "x"})),
    );
    typed(&mut s, "draft");
    assert!(update(&mut s, ctrl('c')).is_empty());
    assert!(s.input.is_empty(), "first ctrl+c clears the draft");
    assert!(update(&mut s, ctrl('c')).is_empty());
    assert!(s.quit_armed());
    assert_eq!(update(&mut s, ctrl('c')), vec![Effect::Quit]);
}

#[test]
fn shift_tab_cycles_permission_modes() {
    let mut s = ready();
    let back = Msg::Key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    let modes: Vec<String> = (0..3)
        .map(|_| match &update(&mut s, back.clone())[..] {
            [Effect::Control(ControlOut::SetPermissionMode { mode })] => mode.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(modes, vec!["acceptEdits", "plan", "default"]);
}

#[test]
fn unknown_events_show_and_known_noise_does_not() {
    let mut s = ready();
    update(
        &mut s,
        line(json!({"type": "autocompact_state", "value": {}})),
    );
    assert!(s.transcript.blocks.is_empty());
    update(&mut s, line(json!({"type": "brand_new_thing"})));
    assert!(
        matches!(&s.transcript.blocks[0].kind, Kind::Unsupported { kind } if kind == "brand_new_thing")
    );
}

#[test]
fn restarts_and_death_are_reported() {
    let mut s = ready();
    update(
        &mut s,
        Msg::Engine(EngineEvent::Restarting {
            attempt: 1,
            wait: std::time::Duration::ZERO,
            stderr_tail: String::new(),
        }),
    );
    assert_eq!(s.status.engine, EngineState::Restarting { attempt: 1 });
    update(
        &mut s,
        Msg::Engine(EngineEvent::Dead {
            stderr_tail: "boom\nfatal: no auth".into(),
        }),
    );
    assert!(matches!(&s.status.engine, EngineState::Dead(m) if m == "fatal: no auth"));
    assert!(
        s.transcript.blocks.iter().any(
            |b| matches!(&b.kind, Kind::Notice { text, .. } if text.contains("fatal: no auth"))
        )
    );
}

#[test]
fn multiline_input_with_backslash_and_shift_enter() {
    let mut s = ready();
    typed(&mut s, "a\\");
    update(&mut s, key(KeyCode::Enter));
    typed(&mut s, "b");
    update(
        &mut s,
        Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
    );
    typed(&mut s, "c");
    assert_eq!(s.input.text(), "a\nb\nc");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert!(matches!(&fx[..], [Effect::Send(o)] if o.text == "a\nb\nc"));
}

#[test]
fn subagent_messages_nest_under_their_task() {
    let mut s = ready();
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "tool_use", "id": "task1", "name": "Task", "input": {"description": "explore the repo", "prompt": "x"}}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "assistant", "parent_tool_use_id": "task1", "message": {"id": "m2", "content": [{"type": "tool_use", "id": "g1", "name": "Grep", "input": {"pattern": "fn main"}}]}}),
        ),
    );
    update(
        &mut s,
        line(
            json!({"type": "user", "parent_tool_use_id": "task1", "message": {"content": [{"type": "tool_result", "tool_use_id": "g1", "content": "src/main.rs:1"}]}}),
        ),
    );
    assert_eq!(s.transcript.blocks.len(), 1);
    match &s.transcript.blocks[0].kind {
        Kind::Tool(t) => {
            assert_eq!(t.children.len(), 1);
            assert!(matches!(&t.children[0].kind, Kind::Tool(c) if c.status == ToolStatus::Done));
        }
        other => panic!("{other:?}"),
    }
}

fn bash_ask(id: &str) -> Msg {
    line(
        json!({"type": "control_request", "request_id": id, "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "rm -rf build"}, "tool_use_id": "t1"}}),
    )
}

#[test]
fn keys_meant_for_the_input_never_allow_a_prompt_that_just_appeared() {
    let mut s = ready();
    update(&mut s, Msg::Tick(10_000));
    typed(&mut s, "is this ok? ");
    update(&mut s, bash_ask("r1"));
    for k in [KeyCode::Char('y'), KeyCode::Char('1'), KeyCode::Enter] {
        assert!(update(&mut s, key(k)).is_empty(), "{k:?} allowed at once");
    }
    assert_eq!(s.prompts.len(), 1);
    update(&mut s, Msg::Tick(10_000 + PROMPT_ARM_MS));
    let fx = update(&mut s, key(KeyCode::Char('y')));
    assert!(
        matches!(
            &fx[..],
            [Effect::Permission {
                answer: PermissionAnswer::Allow { .. },
                ..
            }]
        ),
        "{fx:?}"
    );
}

#[test]
fn deny_works_at_once() {
    let mut s = ready();
    update(&mut s, bash_ask("r1"));
    let fx = update(&mut s, key(KeyCode::Esc));
    assert!(
        matches!(
            &fx[..],
            [Effect::Permission {
                answer: PermissionAnswer::Deny { .. },
                ..
            }]
        ),
        "{fx:?}"
    );
}

#[test]
fn a_restart_drops_prompts_from_the_child_that_died() {
    let mut s = ready();
    update(&mut s, bash_ask("r1"));
    update(
        &mut s,
        Msg::Engine(EngineEvent::Restarting {
            attempt: 1,
            wait: std::time::Duration::from_millis(200),
            stderr_tail: String::new(),
        }),
    );
    assert!(s.prompts.is_empty());
    typed(&mut s, "hello");
    assert_eq!(s.input.text(), "hello");
}

#[test]
fn a_message_to_a_dead_engine_is_kept_and_ctrl_c_still_quits() {
    let mut s = ready();
    update(
        &mut s,
        Msg::Engine(EngineEvent::Dead {
            stderr_tail: "boom".into(),
        }),
    );
    typed(&mut s, "hi");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert!(
        matches!(&fx[..], [Effect::Send(_)]),
        "kept by the engine: {fx:?}"
    );
    assert!(!s.busy);
    update(&mut s, ctrl('c'));
    let fx = update(&mut s, ctrl('c'));
    assert!(fx.contains(&Effect::Quit), "{fx:?}");
}

#[test]
fn a_failed_attach_kills_the_engine_state_with_a_notice() {
    let mut s = ChatState::new(ChatTheme::plain(), "…");
    update(&mut s, Msg::AttachFailed("pin is not trusted".into()));
    assert!(matches!(s.status.engine, EngineState::Dead(_)));
    assert!(s.transcript.blocks.iter().any(|b| matches!(
        &b.kind,
        Kind::Notice { text, .. } if text.contains("not trusted")
    )));
}

#[test]
fn when_the_first_launch_fails_nothing_stays_queued_forever() {
    let mut s = ChatState::new(ChatTheme::plain(), "…");
    // Typed while the route is being prepared: queued, as usual.
    typed(&mut s, "before");
    update(&mut s, key(KeyCode::Enter));
    assert_eq!(s.queue.len(), 1);
    update(
        &mut s,
        Msg::AttachFailed("could not find `claude` on PATH".into()),
    );
    assert!(
        s.queue.is_empty(),
        "the queue waits for a launch that is not coming"
    );
    // Typed after the failure: shown as not sent at once, never queued.
    typed(&mut s, "after");
    update(&mut s, key(KeyCode::Enter));
    assert!(s.queue.is_empty());
    let users: Vec<(bool, bool)> = s
        .transcript
        .blocks
        .iter()
        .filter_map(|b| match &b.kind {
            Kind::User {
                queued, dropped, ..
            } => Some((*queued, *dropped)),
            _ => None,
        })
        .collect();
    assert_eq!(
        users,
        vec![(false, true), (false, true)],
        "both shown as not sent"
    );
    assert!(s.transcript.blocks.iter().any(|b| matches!(
        &b.kind,
        Kind::Notice { text, .. } if text.contains("not sent")
    )));
}

#[test]
fn paste_goes_to_the_input_but_not_while_a_prompt_is_open() {
    let mut s = ready();
    update(&mut s, Msg::Paste("pasted".into()));
    assert_eq!(s.input.text(), "pasted");
    update(&mut s, bash_ask("r1"));
    update(&mut s, Msg::Paste("y\n".into()));
    assert_eq!(s.input.text(), "pasted");
    assert_eq!(s.prompts.len(), 1);
}

#[test]
fn the_quit_window_expires() {
    let mut s = ready();
    update(&mut s, Msg::Tick(1_000));
    update(&mut s, ctrl('c'));
    assert!(s.quit_armed());
    update(&mut s, Msg::Tick(1_000 + 2_001));
    assert!(!s.quit_armed());
}

fn notices(s: &ChatState) -> Vec<String> {
    s.transcript
        .blocks
        .iter()
        .filter_map(|b| match &b.kind {
            Kind::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn ready_with_version(s: &mut ChatState, version: &str) {
    let info = turbid_engine::protocol::InitInfo {
        claude_code_version: Some(version.to_owned()),
        ..Default::default()
    };
    update(s, Msg::Engine(EngineEvent::Ready(Box::new(info))));
}

#[test]
fn an_untested_claude_version_is_noted_once() {
    let mut s = ready();
    ready_with_version(&mut s, "2.1.400");
    assert!(
        !notices(&s).iter().any(|n| n.contains("tested")),
        "{:?}",
        notices(&s)
    );
    ready_with_version(&mut s, "2.0.1");
    ready_with_version(&mut s, "2.0.1");
    let warned: Vec<String> = notices(&s)
        .into_iter()
        .filter(|n| n.contains("2.0.1"))
        .collect();
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(warned[0].contains(">=2.1.346,<2.2"), "{warned:?}");
}

#[test]
fn help_lists_exit_and_quit() {
    let mut s = ready();
    typed(&mut s, "/help");
    update(&mut s, key(KeyCode::Enter));
    let help = notices(&s).join("\n");
    assert!(help.contains("/exit"), "{help}");
    assert!(help.contains("/quit"), "{help}");
}

#[test]
fn copying_wide_characters_adds_no_spaces() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    let area = Rect::new(0, 0, 12, 1);
    let mut buf = Buffer::empty(area);
    buf.set_string(0, 0, "日本語 ok", ratatui::style::Style::default());
    let row = turbid_chat::view::screen_row(&buf, area, 0);
    let text: String = row.concat();
    assert_eq!(text.trim_end(), "日本語 ok");
}

fn goal(value: Value) -> Msg {
    line(json!({"type": "active_goal", "value": value, "session_id": "s1"}))
}

#[test]
fn an_active_goal_line_sets_and_clears_the_goal() {
    let mut s = ready();
    update(
        &mut s,
        goal(json!({"condition": "tests pass", "iterations": 2,
            "last_reason": "3 tests fail"})),
    );
    let g = s.status.goal.clone().unwrap();
    assert_eq!(g.condition.as_deref(), Some("tests pass"));
    assert_eq!(g.checks, 2);
    assert_eq!(g.last_reason.as_deref(), Some("3 tests fail"));
    assert!(!g.paused);
    update(&mut s, goal(Value::Null));
    assert!(s.status.goal.is_none());
    // Never an "unsupported event" row.
    assert!(
        !s.transcript
            .blocks
            .iter()
            .any(|b| matches!(&b.kind, Kind::Unsupported { kind } if kind == "active_goal"))
    );
}

#[test]
fn a_goal_of_an_unknown_shape_still_counts_and_paused_is_read() {
    let mut s = ready();
    update(&mut s, goal(json!({"something": 1})));
    assert_eq!(s.status.goal.clone().unwrap().condition, None);
    update(&mut s, goal(json!({"goal": "ship it", "paused": true})));
    assert!(s.status.goal.clone().unwrap().paused);
    update(&mut s, goal(json!({"text": "ship it", "status": "paused"})));
    assert!(s.status.goal.clone().unwrap().paused);
    update(&mut s, goal(json!("bare condition")));
    assert_eq!(
        s.status.goal.clone().unwrap().condition.as_deref(),
        Some("bare condition")
    );
}

#[test]
fn a_relaunch_forgets_the_goal() {
    let mut s = ready();
    update(&mut s, goal(json!({"condition": "x"})));
    update(
        &mut s,
        Msg::Attached {
            route: "local:qwen".into(),
            notes: vec![],
        },
    );
    assert!(s.status.goal.is_none());
}
