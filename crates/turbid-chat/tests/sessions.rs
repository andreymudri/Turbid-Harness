//! `/resume`: listing Claude Code's session files and the rule that a session that may hold
//! local prompts is only resumed on a local route.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;
use std::path::Path;
use turbid_chat::RouteChoice;
use turbid_chat::sessions::{self, HistoryItem, SessionRoute};
use turbid_chat::state::{ChatState, Effect, Msg, update};
use turbid_tui::theme::ChatTheme;

fn key(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn session(dir: &Path, id: &str, provider: Option<&str>, user: &str, reply: &str) {
    let mut lines = Vec::new();
    if let Some(p) = provider {
        lines.push(json!({"type": "api-request-route", "provider": p, "sessionId": id}));
    }
    lines.push(json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": "<command-name>/x</command-name>"}}));
    lines.push(json!({"type": "user", "message": {"role": "user", "content": user}}));
    lines.push(json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": reply}, {"type": "tool_use", "id": "t", "name": "Read", "input": {}}]}}));
    lines.push(json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "x"}]}}));
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(dir.join(format!("{id}.jsonl")), text).unwrap();
}

#[test]
fn project_dir_matches_claude_codes_slug() {
    let d = sessions::project_dir(Path::new("/h/.claude"), Path::new("/home/a.b/repo"));
    assert_eq!(d, Path::new("/h/.claude/projects/-home-a-b-repo"));
    assert_eq!(
        sessions::claude_dir(Path::new("/h"), Some(std::ffi::OsStr::new("/cfg"))),
        Path::new("/cfg")
    );
    assert_eq!(
        sessions::claude_dir(Path::new("/h"), Some(std::ffi::OsStr::new(""))),
        Path::new("/h/.claude")
    );
}

#[test]
fn lists_titles_last_messages_and_routes() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    session(d, "s-claude", None, "first question", "an answer");
    session(d, "s-journal-local", None, "local thing", "ok");
    session(d, "s-proxied", Some("customEndpoint"), "via proxy", "ok");
    session(d, "s-direct", Some("firstParty"), "direct", "ok");
    std::fs::write(d.join("empty.jsonl"), "").unwrap();
    std::fs::write(d.join("notes.txt"), "not a session").unwrap();
    std::os::unix::fs::symlink(d.join("s-claude.jsonl"), d.join("link.jsonl")).unwrap();
    let route_of = |id: &str| match id {
        "s-journal-local" => vec!["claude".to_owned(), "local:qwen".to_owned()],
        "s-direct" => vec!["claude".to_owned()],
        _ => Vec::new(),
    };
    let list = sessions::list(d, &route_of);
    let by = |id: &str| list.iter().find(|s| s.id == id).unwrap();
    assert_eq!(list.len(), 4, "{list:?}");
    assert_eq!(by("s-claude").title, "first question");
    assert_eq!(by("s-claude").last, "an answer");
    assert_eq!(by("s-claude").route, SessionRoute::Claude);
    assert_eq!(
        by("s-journal-local").route,
        SessionRoute::Local("local:qwen".into())
    );
    assert_eq!(by("s-proxied").route, SessionRoute::Proxied);
    assert_eq!(by("s-direct").route, SessionRoute::Claude);
    assert_eq!(
        sessions::history(&d.join("s-claude.jsonl"), 10),
        vec![
            HistoryItem::User("first question".into()),
            HistoryItem::Assistant("an answer".into())
        ]
    );
    assert!(sessions::list(&d.join("missing"), &route_of).is_empty());
}

fn chat(route: &str, routes: &[&str]) -> ChatState {
    let mut s = ChatState::new(ChatTheme::plain(), route);
    s.routes = routes.iter().map(|r| (*r).to_owned()).collect();
    update(
        &mut s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
    s
}

fn pick(s: &mut ChatState, id: &str) -> Vec<Effect> {
    let p = s.picker.as_ref().expect("session picker");
    let pos = p
        .visible()
        .iter()
        .position(|&i| p.items[i].value == id)
        .unwrap();
    for _ in 0..pos {
        update(s, key(KeyCode::Down));
    }
    update(s, key(KeyCode::Enter))
}

fn listed(dir: &Path) -> Vec<sessions::SessionInfo> {
    let route_of = |id: &str| match id {
        "s-local" => vec!["local:qwen".to_owned()],
        _ => Vec::new(),
    };
    sessions::list(dir, &route_of)
}

#[test]
fn a_local_session_resumes_only_on_its_local_route() {
    let tmp = tempfile::tempdir().unwrap();
    session(tmp.path(), "s-local", None, "private", "ok");
    let mut s = chat("claude", &["claude", "local:qwen"]);
    update(&mut s, Msg::Sessions(listed(tmp.path())));
    let fx = pick(&mut s, "s-local");
    let req = fx
        .iter()
        .find_map(|e| match e {
            Effect::Relaunch { request, new_chat } => {
                assert!(*new_chat);
                Some(request.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(req.route, RouteChoice::Local("qwen".into()));
    assert_eq!(req.resume.as_deref(), Some("s-local"));
    assert!(fx.iter().any(|e| matches!(e, Effect::LoadHistory(_))));
}

#[test]
fn a_proxied_session_stays_off_claude() {
    let tmp = tempfile::tempdir().unwrap();
    session(
        tmp.path(),
        "s-proxy",
        Some("customEndpoint"),
        "maybe local",
        "ok",
    );
    // With a local backend it resumes there.
    let mut s = chat("claude", &["claude", "local:qwen"]);
    update(&mut s, Msg::Sessions(listed(tmp.path())));
    let fx = pick(&mut s, "s-proxy");
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::Relaunch { request, .. } if request.route == RouteChoice::Local("qwen".into())
    )));
    // Without one it cannot be chosen at all.
    let mut s = chat("claude", &["claude"]);
    update(&mut s, Msg::Sessions(listed(tmp.path())));
    assert!(pick(&mut s, "s-proxy").is_empty());
}

#[test]
fn a_local_only_run_does_not_resume_claude_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    session(tmp.path(), "s-claude", None, "hi", "ok");
    let mut s = chat("local:qwen", &["local:qwen"]);
    s.local_only = true;
    update(&mut s, Msg::Sessions(listed(tmp.path())));
    assert!(pick(&mut s, "s-claude").is_empty());
}

#[test]
fn history_is_shown_after_a_resume() {
    let mut s = chat("claude", &["claude"]);
    update(
        &mut s,
        Msg::History(vec![
            HistoryItem::User("q".into()),
            HistoryItem::Assistant("a".into()),
        ]),
    );
    assert_eq!(s.transcript.blocks.len(), 3);
}
