//! The offer to reopen a conversation a crash interrupted, and what comes back with it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::time::{Duration, SystemTime};
use turbid_chat::recover::{Interrupted, Unsent};
use turbid_chat::sessions::{SessionInfo, SessionRoute};
use turbid_chat::state::{ChatState, Effect, Msg, update};
use turbid_chat::{RelaunchRequest, RouteChoice};
use turbid_engine::EngineEvent;
use turbid_tui::theme::ChatTheme;

fn key(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn typed(s: &mut ChatState, text: &str) {
    for c in text.chars() {
        update(s, key(KeyCode::Char(c)));
    }
}

fn attached(s: &mut ChatState, route: &str) -> Vec<Effect> {
    update(
        s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    )
}

fn fresh(routes: &[&str]) -> ChatState {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    s.routes = routes.iter().map(|r| (*r).to_owned()).collect();
    update(&mut s, Msg::Resize(100, 30));
    attached(&mut s, "claude");
    update(&mut s, Msg::Engine(EngineEvent::Switched));
    s
}

fn info(route: SessionRoute) -> SessionInfo {
    SessionInfo {
        id: "s1".into(),
        path: "/nowhere/s1.jsonl".into(),
        title: "fix the gate".into(),
        last: "ok".into(),
        modified: SystemTime::now(),
        custom_endpoint: false,
        route,
        name: None,
        unsent: None,
    }
}

fn unsent() -> Unsent {
    Unsent {
        chats: vec!["old".into()],
        texts: vec!["queued".into(), "half".into()],
        images: 0,
    }
}

fn it(session: Option<SessionRoute>, route: &str) -> Interrupted {
    Interrupted {
        session: session.map(info),
        route: route.into(),
        at: SystemTime::now() - Duration::from_secs(300),
        unsent: unsent(),
    }
}

fn relaunch(fx: &[Effect]) -> Option<(RelaunchRequest, bool)> {
    fx.iter().find_map(|e| match e {
        Effect::Relaunch { request, new_chat } => Some((request.clone(), *new_chat)),
        _ => None,
    })
}

fn sends(fx: &[Effect]) -> bool {
    fx.iter().any(|e| matches!(e, Effect::Send(_)))
}

fn draw(s: &mut ChatState, w: u16, h: u16) -> Vec<String> {
    update(s, Msg::Resize(w, h));
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| turbid_chat::view::draw(f, s)).unwrap();
    let b = t.backend().buffer().clone();
    (0..h)
        .map(|y| (0..w).map(|x| b[(x, y)].symbol()).collect())
        .collect()
}

#[test]
fn enter_reopens_the_conversation_and_the_text_waits_in_the_input() {
    let mut s = fresh(&["claude"]);
    update(
        &mut s,
        Msg::Offer(Box::new(it(Some(SessionRoute::Claude), "claude"))),
    );
    let fx = update(&mut s, key(KeyCode::Enter));
    let (req, new_chat) = relaunch(&fx).unwrap();
    assert_eq!(req.route, RouteChoice::Claude);
    assert_eq!(req.resume.as_deref(), Some("s1"));
    assert!(new_chat);
    assert!(fx.iter().any(|e| matches!(e, Effect::LoadHistory(_))));
    assert!(s.input.is_empty(), "not before it is open");
    assert_eq!(s.unsent_text(), None, "the old chat still holds it");
    typed(&mut s, "more");
    let fx = attached(&mut s, "claude");
    assert_eq!(s.input.text(), "queued\n\nhalf\n\nmore");
    assert!(!sends(&fx));
    assert!(fx.contains(&Effect::Adopt {
        old: vec!["old".into()],
        session: Some("s1".into()),
        text: "queued\n\nhalf".into(),
    }));
    assert_eq!(s.unsent_text().as_deref(), Some("queued\n\nhalf\n\nmore"));
}

#[test]
fn typing_starts_a_new_chat_and_drops_the_offer() {
    let mut s = fresh(&["claude"]);
    update(
        &mut s,
        Msg::Offer(Box::new(it(Some(SessionRoute::Claude), "claude"))),
    );
    typed(&mut s, "a");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert!(sends(&fx) && relaunch(&fx).is_none());
    assert!(s.offer.is_none());
    assert!(relaunch(&update(&mut s, key(KeyCode::Enter))).is_none());
    // One that comes after the user began is not shown.
    update(
        &mut s,
        Msg::Offer(Box::new(it(Some(SessionRoute::Claude), "claude"))),
    );
    assert!(s.offer.is_none());
}

#[test]
fn a_failed_launch_keeps_the_offer_and_adopts_nothing() {
    let mut s = fresh(&["claude"]);
    update(
        &mut s,
        Msg::Offer(Box::new(it(Some(SessionRoute::Claude), "claude"))),
    );
    update(&mut s, key(KeyCode::Enter));
    let fx = update(&mut s, Msg::AttachFailed("no".into()));
    assert!(!fx.iter().any(|e| matches!(e, Effect::Adopt { .. })));
    assert!(s.input.is_empty());
    assert!(s.offer.is_some());
    assert!(relaunch(&update(&mut s, key(KeyCode::Enter))).is_some());
}

#[test]
fn a_switch_to_claude_during_a_local_recovery_gets_none_of_its_text() {
    let mut s = fresh(&["claude", "local:q"]);
    update(&mut s, Msg::Offer(Box::new(it(None, "local:q"))));
    let fx = update(&mut s, key(KeyCode::Enter));
    let (req, _) = relaunch(&fx).unwrap();
    assert_eq!(req.route, RouteChoice::Local("q".into()));
    assert_eq!(req.resume, None);
    typed(&mut s, "/route claude ");
    let fx = update(&mut s, key(KeyCode::Enter));
    assert_eq!(relaunch(&fx).unwrap().0.route, RouteChoice::Claude);
    let fx = attached(&mut s, "claude");
    assert!(s.input.is_empty());
    assert!(!fx.iter().any(|e| matches!(e, Effect::Adopt { .. })));
}

#[test]
fn what_may_be_local_never_opens_on_claude() {
    let cases = [
        (Some(SessionRoute::Local("local:q".into())), "claude"),
        (Some(SessionRoute::Proxied), "claude"),
        (Some(SessionRoute::Claude), "local:q"),
        (None, "local:q"),
    ];
    for (session, route) in cases {
        let offer = it(session, route);
        let mut s = fresh(&["claude", "local:q"]);
        update(&mut s, Msg::Offer(Box::new(offer.clone())));
        let fx = update(&mut s, key(KeyCode::Enter));
        assert_eq!(
            relaunch(&fx).unwrap().0.route,
            RouteChoice::Local("q".into())
        );
        // No local backend: it says why, and Enter does nothing.
        let mut s = fresh(&["claude"]);
        update(&mut s, Msg::Offer(Box::new(offer.clone())));
        assert!(relaunch(&update(&mut s, key(KeyCode::Enter))).is_none());
        let top = draw(&mut s, 160, 30).remove(1);
        assert!(top.contains("Interrupted 5m ago") && !top.contains("Enter"));
        // From the command line: the same rule, and a new chat instead.
        if let Some(mut si) = offer.session {
            si.route = offer_route(&si, route);
            let fx = update(
                &mut s,
                Msg::OpenAtStart {
                    session: Box::new(si),
                    auto: false,
                },
            );
            assert!(relaunch(&fx).is_none());
            assert!(fx.contains(&Effect::StartFresh));
        }
    }
}

/// What `recover::mark` leaves on a session.
fn offer_route(si: &SessionInfo, route: &str) -> SessionRoute {
    if route == "claude" {
        si.route.clone()
    } else {
        SessionRoute::Local(route.into())
    }
}

#[test]
fn a_session_from_the_command_line_opens_with_its_text_and_keeps_what_was_queued() {
    let mut s = ChatState::new(ChatTheme::plain(), "…");
    typed(&mut s, "early");
    update(&mut s, key(KeyCode::Enter));
    let mut si = info(SessionRoute::Claude);
    si.unsent = Some(unsent());
    let fx = update(
        &mut s,
        Msg::OpenAtStart {
            session: Box::new(si),
            auto: false,
        },
    );
    let (req, new_chat) = relaunch(&fx).unwrap();
    assert_eq!(req.resume.as_deref(), Some("s1"));
    assert!(!new_chat);
    let fx = attached(&mut s, "claude");
    assert!(sends(&fx), "what the user sent meanwhile still goes");
    assert!(fx.iter().any(|e| matches!(e, Effect::Adopt { .. })));
    assert_eq!(s.input.text(), "queued\n\nhalf");
}

/// `turbid run --local`, and a folder pinned to a local model.
#[test]
fn a_run_that_starts_local_opens_any_session_on_its_own_route() {
    let mut s = ChatState::new(ChatTheme::plain(), "…");
    s.default_route = "local:q".into();
    s.routes = vec!["claude".into(), "local:a".into(), "local:q".into()];
    let fx = update(
        &mut s,
        Msg::OpenAtStart {
            session: Box::new(info(SessionRoute::Claude)),
            auto: false,
        },
    );
    assert_eq!(
        relaunch(&fx).unwrap().0.route,
        RouteChoice::Local("q".into())
    );
}

#[test]
fn resume_marks_an_interrupted_session_and_restores_its_text() {
    let mut s = fresh(&["claude"]);
    let mut si = info(SessionRoute::Claude);
    si.unsent = Some(unsent());
    update(&mut s, Msg::Sessions(vec![si]));
    assert!(
        s.picker.as_ref().unwrap().items[0]
            .detail
            .contains("interrupted")
    );
    update(&mut s, key(KeyCode::Enter));
    attached(&mut s, "claude");
    assert_eq!(s.input.text(), "queued\n\nhalf");
}

#[test]
fn what_is_unsent_is_the_queue_and_the_input_but_no_shell_command() {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    assert_eq!(s.unsent_text().as_deref(), Some(""));
    typed(&mut s, "first");
    update(&mut s, key(KeyCode::Enter));
    typed(&mut s, "second");
    assert_eq!(s.unsent_text().as_deref(), Some("first\n\nsecond"));
    s.input.set("!export TOKEN=x");
    assert_eq!(s.unsent_text().as_deref(), Some("first"));
}

#[test]
fn the_offer_moves_nothing_on_the_card() {
    for (w, h) in [(80, 24), (100, 30), (60, 12)] {
        let mut s = fresh(&["claude"]);
        let before = draw(&mut s, w, h);
        update(
            &mut s,
            Msg::Offer(Box::new(it(Some(SessionRoute::Claude), "claude"))),
        );
        let mut after = draw(&mut s, w, h);
        let row = after
            .iter()
            .position(|l| l.contains("Interrupted 5m ago"))
            .unwrap_or_else(|| panic!("{w}x{h}: {after:#?}"));
        assert!(before[row].trim().is_empty(), "{w}x{h}: {}", before[row]);
        after[row].clone_from(&before[row]);
        assert_eq!(before, after, "{w}x{h}");
    }
}
