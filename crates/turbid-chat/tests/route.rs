//! Route switching and its privacy rule: a local conversation never goes to Claude.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;
use turbid_chat::state::{ChatState, Effect, EngineState, Msg, update};
use turbid_chat::transcript::Kind;
use turbid_chat::{RelaunchRequest, RouteChoice};
use turbid_engine::EngineEvent;
use turbid_engine::protocol::Inbound;
use turbid_tui::theme::ChatTheme;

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

fn command(s: &mut ChatState, text: &str) -> Vec<Effect> {
    typed(s, text);
    // A trailing space closes the menu so Enter submits exactly this.
    typed(s, " ");
    update(s, key(KeyCode::Enter))
}

/// A chat on `route` that has exchanged one message in session `sess`.
fn on(route: &str, sess: &str) -> ChatState {
    let mut s = ChatState::new(ChatTheme::plain(), route);
    s.routes = vec!["claude".into(), "local:qwen".into(), "local:llama".into()];
    update(
        &mut s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
    let init = json!({"type": "system", "subtype": "init", "session_id": sess, "model": "m"});
    update(
        &mut s,
        Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(init)))),
    );
    typed(&mut s, "a secret prompt");
    update(&mut s, key(KeyCode::Enter));
    s
}

fn relaunch(fx: &[Effect]) -> (RelaunchRequest, bool) {
    fx.iter()
        .find_map(|e| match e {
            Effect::Relaunch { request, new_chat } => Some((request.clone(), *new_chat)),
            _ => None,
        })
        .expect("a relaunch")
}

fn has_secret(s: &ChatState) -> bool {
    s.transcript.blocks.iter().any(|b| match &b.kind {
        Kind::User { text, .. } => text.contains("secret"),
        _ => false,
    })
}

#[test]
fn local_to_claude_starts_fresh_and_carries_nothing() {
    let mut s = on("local:qwen", "local-session");
    let fx = command(&mut s, "/route claude");
    let (req, new_chat) = relaunch(&fx);
    assert_eq!(
        req,
        RelaunchRequest {
            route: RouteChoice::Claude,
            resume: None
        }
    );
    assert!(new_chat, "the old chat's pending messages must be dropped");
    assert!(!has_secret(&s), "the local transcript is put away");
    assert!(!s.attached, "messages typed now wait for Claude");
    assert_eq!(s.status.engine, EngineState::Preparing);
    // Something typed while Claude starts is queued, not sent to the old local child.
    typed(&mut s, "next");
    assert!(update(&mut s, key(KeyCode::Enter)).is_empty());
    assert_eq!(s.queue.len(), 1);
}

#[test]
fn claude_to_local_continues_the_session() {
    let mut s = on("claude", "claude-session");
    let fx = command(&mut s, "/route local:qwen");
    let (req, new_chat) = relaunch(&fx);
    assert_eq!(
        req,
        RelaunchRequest {
            route: RouteChoice::Local("qwen".into()),
            resume: Some("claude-session".into())
        }
    );
    assert!(!new_chat);
    assert!(has_secret(&s));
}

#[test]
fn local_to_local_continues_and_bare_names_resolve() {
    let mut s = on("local:qwen", "q");
    let (req, new_chat) = relaunch(&command(&mut s, "/route llama"));
    assert_eq!(req.route, RouteChoice::Local("llama".into()));
    assert_eq!(req.resume.as_deref(), Some("q"));
    assert!(!new_chat);
}

#[test]
fn ctrl_t_cycles_routes_with_the_same_rule() {
    let mut s = on("claude", "c1");
    let (req, _) = relaunch(&update(&mut s, ctrl('t')));
    assert_eq!(req.route, RouteChoice::Local("qwen".into()));
    update(
        &mut s,
        Msg::Attached {
            route: "local:qwen".into(),
            notes: vec![],
        },
    );
    let (req, _) = relaunch(&update(&mut s, ctrl('t')));
    assert_eq!(req.route, RouteChoice::Local("llama".into()));
    update(
        &mut s,
        Msg::Attached {
            route: "local:llama".into(),
            notes: vec![],
        },
    );
    let (req, new_chat) = relaunch(&update(&mut s, ctrl('t')));
    assert_eq!(req.route, RouteChoice::Claude);
    assert_eq!(req.resume, None);
    assert!(new_chat);
}

#[test]
fn a_local_only_run_never_offers_claude() {
    let mut s = on("local:qwen", "q");
    s.local_only = true;
    assert!(command(&mut s, "/route claude").is_empty());
    s.routes = vec!["local:qwen".into()];
    assert!(update(&mut s, ctrl('t')).is_empty());
    assert!(has_secret(&s));
}

#[test]
fn unknown_routes_and_the_current_route_do_nothing() {
    let mut s = on("claude", "c");
    assert!(command(&mut s, "/route nope").is_empty());
    assert!(command(&mut s, "/route claude").is_empty());
}

#[test]
fn clear_starts_a_fresh_chat_on_the_same_route() {
    let mut s = on("local:qwen", "q");
    let (req, new_chat) = relaunch(&command(&mut s, "/clear"));
    assert_eq!(req.route, RouteChoice::Local("qwen".into()));
    assert_eq!(req.resume, None);
    assert!(new_chat);
    assert!(!has_secret(&s));
}
