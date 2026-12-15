//! The `/` menu and Turbid's own commands, through the state machine.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use turbid_chat::commands::PickKind;
use turbid_chat::state::{ChatState, Effect, Msg, update};
use turbid_chat::transcript::Kind;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::{CommandInfo, ControlOut, InitInfo, ModelInfo};
use turbid_tui::theme::ChatTheme;

fn key(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn typed(s: &mut ChatState, text: &str) -> Vec<Effect> {
    let mut fx = Vec::new();
    for c in text.chars() {
        fx.extend(update(s, key(KeyCode::Char(c))));
    }
    fx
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
    let init = InitInfo {
        commands: vec![
            CommandInfo {
                name: "compact".into(),
                description: "Compact".into(),
                builtin: true,
                ..CommandInfo::default()
            },
            CommandInfo {
                name: "phase-gate".into(),
                description: "Run the gate".into(),
                argument_hint: "<target>".into(),
                description_ending: Some(" (fleetmates)".into()),
                ..CommandInfo::default()
            },
        ],
        models: vec![
            ModelInfo {
                value: "default".into(),
                display_name: "Default".into(),
                ..ModelInfo::default()
            },
            ModelInfo {
                value: "opus".into(),
                display_name: "Opus".into(),
                ..ModelInfo::default()
            },
        ],
        ..InitInfo::default()
    };
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::new(init))));
    s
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

fn menu_names(s: &ChatState) -> Vec<String> {
    let (entries, matches) = s.menu().expect("menu open");
    matches.iter().map(|&i| entries[i].name.clone()).collect()
}

#[test]
fn slash_opens_the_menu_with_turbid_and_claude_code_commands() {
    let mut s = ready();
    assert!(s.menu().is_none());
    typed(&mut s, "/");
    let names = menu_names(&s);
    assert_eq!(names[0], "model");
    assert!(names.contains(&"compact".to_owned()));
    assert!(names.contains(&"phase-gate".to_owned()));
    typed(&mut s, "gat");
    assert_eq!(menu_names(&s)[0], "phase-gate");
    // A space ends the command name: the menu closes.
    typed(&mut s, " ");
    assert!(s.menu().is_none());
}

#[test]
fn enter_runs_a_command_without_arguments_and_completes_one_with() {
    let mut s = ready();
    typed(&mut s, "/comp");
    let fx = update(&mut s, key(KeyCode::Enter));
    match &fx[..] {
        [Effect::Send(o)] => assert_eq!(o.text.trim(), "/compact"),
        other => panic!("{other:?}"),
    }
    typed(&mut s, "/phase");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert!(fx.is_empty(), "{fx:?}");
    assert_eq!(s.input.text(), "/phase-gate ");
}

#[test]
fn arrows_tab_and_esc_in_the_menu() {
    let mut s = ready();
    typed(&mut s, "/");
    update(&mut s, key(KeyCode::Down));
    assert_eq!(s.menu_sel, 1);
    update(&mut s, key(KeyCode::Up));
    update(&mut s, key(KeyCode::Up));
    let n = s.menu().unwrap().1.len();
    assert_eq!(s.menu_sel, n - 1);
    update(&mut s, key(KeyCode::Esc));
    assert!(s.menu().is_none());
    typed(&mut s, "h");
    assert!(s.menu().is_some(), "typing opens it again");
    update(&mut s, key(KeyCode::Tab));
    assert_eq!(s.input.text(), "/help ");
}

#[test]
fn model_picker_and_argument() {
    let mut s = ready();
    typed(&mut s, "/model");
    update(&mut s, key(KeyCode::Enter));
    let p = s.picker.as_ref().expect("picker");
    assert_eq!(p.kind, PickKind::Model);
    update(&mut s, key(KeyCode::Down));
    let fx = update(&mut s, key(KeyCode::Enter));
    assert_eq!(
        fx,
        vec![Effect::Control(ControlOut::SetModel {
            model: Some("opus".into())
        })]
    );
    assert_eq!(s.status.model, "opus");
    assert!(s.picker.is_none());
    typed(&mut s, "/model sonnet ");
    // The menu closed at the space, so Enter submits.
    let fx = update(&mut s, key(KeyCode::Enter));
    assert_eq!(
        fx,
        vec![Effect::Control(ControlOut::SetModel {
            model: Some("sonnet".into())
        })]
    );
}

#[test]
fn permissions_by_argument_and_unknown_modes_refused() {
    let mut s = ready();
    typed(&mut s, "/permissions plan");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert_eq!(
        fx,
        vec![Effect::Control(ControlOut::SetPermissionMode {
            mode: "plan".into()
        })]
    );
    typed(&mut s, "/permissions yolo");
    assert!(update(&mut s, key(KeyCode::Enter)).is_empty());
    assert!(
        notices(&s)
            .iter()
            .any(|n| n.contains("Unknown permission mode"))
    );
}

#[test]
fn help_and_unknown_commands() {
    let mut s = ready();
    typed(&mut s, "/help ");
    assert!(update(&mut s, key(KeyCode::Enter)).is_empty());
    assert!(
        notices(&s)
            .iter()
            .any(|n| n.contains("ctrl+t switch route"))
    );
    typed(&mut s, "/no-such-thing ");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert!(
        matches!(&fx[..], [Effect::Send(_)]),
        "goes to Claude Code: {fx:?}"
    );
}

#[test]
fn picker_esc_closes_and_typing_filters() {
    let mut s = ready();
    typed(&mut s, "/permissions ");
    update(&mut s, key(KeyCode::Enter));
    typed(&mut s, "plan");
    assert_eq!(s.picker.as_ref().unwrap().current().unwrap().value, "plan");
    update(&mut s, key(KeyCode::Esc));
    assert!(s.picker.is_none());
    assert_eq!(s.input.text(), "");
}

#[test]
fn resume_asks_for_the_session_list() {
    let mut s = ready();
    typed(&mut s, "/resume ");
    assert_eq!(
        update(&mut s, key(KeyCode::Enter)),
        vec![Effect::LoadSessions]
    );
}
