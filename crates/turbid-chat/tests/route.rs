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
    update(&mut s, Msg::Engine(EngineEvent::Switched));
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
    let echo = json!({"type": "user", "isReplay": true, "uuid": "u-local", "message": {"role": "user", "content": "a secret prompt"}});
    update(
        &mut s,
        Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(echo)))),
    );
    assert_eq!(
        s.transcript.user_messages().len(),
        1,
        "acknowledged on the local route"
    );
    let fx = command(&mut s, "/route claude");
    let (req, new_chat) = relaunch(&fx);
    assert_eq!(
        req,
        RelaunchRequest {
            route: RouteChoice::Claude,
            resume: None,
            add_dirs: Vec::new(),
            fork: false,
            auto: false,
        }
    );
    assert!(new_chat, "the old chat's pending messages must be dropped");
    // The local turns stay on screen, folded, but belong to no session Claude sees: nothing
    // of them can be rewound to or acknowledged.
    assert!(has_secret(&s), "the local turns stay visible");
    assert!(
        s.transcript
            .user_messages()
            .iter()
            .all(|(_, t)| !t.contains("secret")),
        "no local message is offered to rewind"
    );
    assert!(
        s.transcript
            .units()
            .iter()
            .any(|u| matches!(u, turbid_chat::transcript::Unit::Fold { .. })),
        "the local turn is folded"
    );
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
            resume: Some("claude-session".into()),
            add_dirs: Vec::new(),
            fork: false,
            auto: false,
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
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    let (req, _) = relaunch(&update(&mut s, ctrl('t')));
    assert_eq!(req.route, RouteChoice::Local("llama".into()));
    update(
        &mut s,
        Msg::Attached {
            route: "local:llama".into(),
            notes: vec![],
        },
    );
    update(&mut s, Msg::Engine(EngineEvent::Switched));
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

fn sends(fx: &[Effect]) -> Vec<String> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Send(o) => Some(o.text.clone()),
            _ => None,
        })
        .collect()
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
    fx
}

#[test]
fn a_message_queued_for_a_local_route_never_reaches_claude() {
    // Typed while the pinned local route starts, then Ctrl+T.
    let mut s = ChatState::new(ChatTheme::plain(), "…");
    s.routes = vec!["claude".into(), "local:qwen".into()];
    typed(&mut s, "a secret prompt");
    update(&mut s, key(KeyCode::Enter));
    let (req, new_chat) = relaunch(&update(&mut s, ctrl('t')));
    assert_eq!(req.route, RouteChoice::Claude);
    assert!(new_chat, "the route before was not known to be Claude");
    assert!(s.queue.is_empty());
    assert!(sends(&attach(&mut s, "claude")).is_empty());

    // Typed while switching between local routes, then /route claude.
    let mut s = on("local:qwen", "q");
    command(&mut s, "/route local:llama");
    typed(&mut s, "another secret");
    update(&mut s, key(KeyCode::Enter));
    assert_eq!(s.queue.len(), 1);
    let (req, new_chat) = relaunch(&command(&mut s, "/route claude"));
    assert_eq!(req.route, RouteChoice::Claude);
    assert!(new_chat);
    assert!(sends(&attach(&mut s, "claude")).is_empty());
}

#[test]
fn clear_before_the_first_route_attaches_keeps_the_default_route() {
    let mut s = ChatState::new(ChatTheme::plain(), "…");
    s.routes = vec!["claude".into(), "local:qwen".into()];
    let (req, _) = relaunch(&command(&mut s, "/clear"));
    assert_eq!(req.route, RouteChoice::Default);
    update(&mut s, Msg::AttachFailed("probe failed".into()));
    let (req, _) = relaunch(&command(&mut s, "/clear"));
    assert_eq!(req.route, RouteChoice::Default);
}

#[test]
fn a_pending_switch_can_be_taken_back() {
    let mut s = on("local:qwen", "q");
    command(&mut s, "/route claude");
    let (req, _) = relaunch(&command(&mut s, "/route local:qwen"));
    assert_eq!(req.route, RouteChoice::Local("qwen".into()));
    assert_eq!(s.target_route(), "local:qwen");
}

#[test]
fn a_failed_switch_stays_on_the_old_route_and_sends_nothing_typed_meanwhile() {
    let mut s = on("claude", "c");
    command(&mut s, "/route local:qwen");
    typed(&mut s, "for qwen");
    update(&mut s, key(KeyCode::Enter));
    update(&mut s, Msg::AttachFailed("backend down".into()));
    assert!(s.attached);
    assert_eq!(s.status.engine, EngineState::Ready);
    assert!(s.queue.is_empty());
    assert_eq!(s.target_route(), "claude");
    typed(&mut s, "next");
    assert_eq!(sends(&update(&mut s, key(KeyCode::Enter))), vec!["next"]);
}

#[test]
fn no_switch_can_start_while_a_permission_prompt_is_open() {
    let mut s = on("local:qwen", "q");
    update(
        &mut s,
        Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(
            json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}}}),
        )))),
    );
    assert_eq!(s.prompts.len(), 1);
    // Keys belong to the prompt: neither a typed command nor Ctrl+T relaunches.
    let mut fx = command(&mut s, "/route claude");
    fx.extend(update(&mut s, ctrl('t')));
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::Relaunch { .. })),
        "{fx:?}"
    );
}

fn image_blocks(fx: &[Effect]) -> usize {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Send(o) => Some(o.content.iter().filter(|b| b["type"] == "image").count()),
            _ => None,
        })
        .sum()
}

/// Gate finding (C3): an image attached on a local route, its chip cleared with Ctrl+C, rode
/// along hidden and went to Claude when an earlier prompt with `[image 1]` was recalled.
#[test]
fn an_image_attached_on_a_local_route_never_reaches_claude() {
    let block = turbid_chat::images::block("image/png", b"LOCAL-ONLY");
    for recall in ["up", "ctrl_r", "ctrl_c_only"] {
        let mut s = on("local:qwen", "s-local");
        // Ctrl+T goes straight to Claude, with whatever is in the input left there.
        s.routes = vec!["local:qwen".into(), "claude".into()];
        update(&mut s, ctrl('v'));
        update(&mut s, Msg::ClipboardImage(Ok(block.clone())));
        if recall != "ctrl_c_only" {
            update(&mut s, ctrl('c'));
        }
        let fx = update(&mut s, ctrl('t'));
        assert!(relaunch(&fx).1, "local -> claude is a new chat");
        attach(&mut s, "claude");
        update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
        // An earlier prompt that carried a chip, as Up and Ctrl+R find it.
        s.input.set_history(vec!["[image 1] what is this".into()]);
        match recall {
            "up" => {
                update(&mut s, key(KeyCode::Up));
            }
            "ctrl_r" => {
                update(&mut s, ctrl('r'));
                update(&mut s, key(KeyCode::Enter));
            }
            _ => {
                // The chip itself still in the input, sent on Claude.
                typed(&mut s, "look");
            }
        }
        assert!(
            s.input.text().contains("[image 1]"),
            "{recall}: {}",
            s.input.text()
        );
        let fx = update(&mut s, key(KeyCode::Enter));
        assert_eq!(
            image_blocks(&fx),
            0,
            "{recall}: a local image went to Claude"
        );
        assert!(s.images.is_empty(), "{recall}");
    }
}

/// Refutation (C3 gate): a clipboard read started on a local route answered after the switch
/// to Claude, and the image went to Claude.
#[test]
fn a_clipboard_read_started_before_a_switch_to_claude_is_dropped() {
    let block = turbid_chat::images::block("image/png", b"LOCAL-ONLY");
    for answer_after_attach in [true, false] {
        let mut s = on("local:qwen", "s-local");
        s.routes = vec!["local:qwen".into(), "claude".into()];
        let fx = update(&mut s, ctrl('v'));
        assert!(matches!(&fx[..], [Effect::ReadClipboard]), "{fx:?}");
        assert!(relaunch(&update(&mut s, ctrl('t'))).1);
        if answer_after_attach {
            attach(&mut s, "claude");
            update(&mut s, Msg::Engine(EngineEvent::Ready(Box::default())));
        }
        update(&mut s, Msg::ClipboardImage(Ok(block.clone())));
        typed(&mut s, "what");
        let mut fx = update(&mut s, key(KeyCode::Enter));
        if !answer_after_attach {
            fx.extend(attach(&mut s, "claude"));
            fx.extend(update(
                &mut s,
                Msg::Engine(EngineEvent::Ready(Box::default())),
            ));
        }
        assert_eq!(image_blocks(&fx), 0, "after attach: {answer_after_attach}");
    }
}

/// Refutation (C3 gate): images attached for a local route whose start failed went to Claude.
#[test]
fn images_meant_for_a_failed_local_switch_do_not_go_to_claude() {
    let mut s = on("claude", "s-claude");
    s.routes = vec!["claude".into(), "local:qwen".into()];
    update(&mut s, ctrl('t'));
    update(&mut s, ctrl('v'));
    update(
        &mut s,
        Msg::ClipboardImage(Ok(turbid_chat::images::block("image/png", b"FOR-LOCAL"))),
    );
    typed(&mut s, "for local only");
    update(&mut s, Msg::AttachFailed("boom".into()));
    let fx = update(&mut s, key(KeyCode::Enter));
    assert_eq!(image_blocks(&fx), 0);
}
