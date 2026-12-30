//! `/resume`: listing Claude Code's session files and the rule that a session that may hold
//! local prompts is only resumed on a local route.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;
use std::path::Path;
use turbid_chat::RouteChoice;
use turbid_chat::sessions::{self, HistoryItem, SessionRoute};
use turbid_chat::state::{ChatState, Effect, Msg, update};
use turbid_engine::EngineEvent;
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

#[cfg(unix)]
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
    update(&mut s, Msg::Engine(EngineEvent::Switched));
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

#[test]
fn slugs_follow_claude_code() {
    let s = |p: &str| sessions::slug(Path::new(p));
    assert_eq!(s("/tmp/a b_c.d+é~x"), "-tmp-a-b-c-d---x");
    assert_eq!(s("/tmp/emo😀x"), "-tmp-emo--x");
    let tmp = tempfile::tempdir().unwrap();
    let long = format!("/{}", "a".repeat(232));
    let cut = &sessions::slug(Path::new(&long))[..200];
    std::fs::create_dir_all(tmp.path().join("projects").join(format!("{cut}-siz52x"))).unwrap();
    assert_eq!(
        sessions::project_dir(tmp.path(), Path::new(&long)),
        tmp.path().join("projects").join(format!("{cut}-siz52x"))
    );
}

#[test]
fn a_custom_endpoint_session_is_proxied_even_if_the_chat_only_saw_claude() {
    let tmp = tempfile::tempdir().unwrap();
    session(tmp.path(), "s", Some("customEndpoint"), "then local", "ok");
    let list = sessions::list(tmp.path(), &|_| vec!["claude".to_owned()]);
    assert_eq!(list[0].route, SessionRoute::Proxied);
}

#[test]
fn a_file_too_big_to_read_counts_as_maybe_local() {
    let tmp = tempfile::tempdir().unwrap();
    session(tmp.path(), "big", None, "hello", "ok");
    let list = sessions::list_capped(tmp.path(), &|_| Vec::new(), 10);
    assert_eq!(list[0].route, SessionRoute::Proxied);
}

#[test]
fn listing_reads_the_routes_from_the_journal() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("projects");
    std::fs::create_dir_all(&dir).unwrap();
    session(&dir, "s-local", None, "private", "ok");
    let jp = tmp.path().join("chat.db");
    let j = turbid_engine::Journal::open(&jp).unwrap();
    j.set_chat("c", Some("s-local"), "local:qwen").unwrap();
    drop(j);
    let list = sessions::list_with_journal(&dir, &jp);
    assert_eq!(list[0].route, SessionRoute::Local("local:qwen".into()));
}

#[test]
fn resuming_clears_the_screen_and_echoes_never_land_on_history() {
    let tmp = tempfile::tempdir().unwrap();
    session(tmp.path(), "s-claude", None, "hi", "ok");
    let mut s = chat("claude", &["claude"]);
    for c in "current".chars() {
        update(&mut s, key(KeyCode::Char(c)));
    }
    update(&mut s, key(KeyCode::Enter));
    update(&mut s, Msg::Sessions(listed(tmp.path())));
    pick(&mut s, "s-claude");
    assert!(!s.transcript.blocks.iter().any(|b| matches!(
        &b.kind,
        turbid_chat::transcript::Kind::User { text, .. } if text == "current"
    )));
    update(
        &mut s,
        Msg::History(vec![HistoryItem::User("old one".into())]),
    );
    s.transcript.ack_user("u-new");
    assert!(
        s.transcript.user_messages().is_empty(),
        "history has no echo id"
    );
}

#[test]
fn a_renamed_session_is_listed_by_its_name() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    session(d, "s-named", None, "first question", "an answer");
    session(d, "s-plain", None, "other question", "ok");
    let journal = d.join("journal.db");
    turbid_engine::Journal::open(&journal)
        .unwrap()
        .set_name("s-named", "auth refactor")
        .unwrap();
    let list = sessions::list_with_journal(d, &journal);
    let by = |id: &str| list.iter().find(|s| s.id == id).unwrap();
    assert_eq!(by("s-named").title, "auth refactor");
    assert_eq!(by("s-named").name.as_deref(), Some("auth refactor"));
    assert_eq!(by("s-plain").title, "other question");
    assert_eq!(by("s-plain").name, None);
}

#[test]
fn one_session_is_found_by_id_or_name_and_never_outside_the_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("projects");
    std::fs::create_dir_all(&dir).unwrap();
    session(&dir, "s1", None, "hello", "ok");
    session(tmp.path(), "outside", None, "secret", "ok");
    let jp = tmp.path().join("chat.db");
    let j = turbid_engine::Journal::open(&jp).unwrap();
    j.set_chat("c", Some("s1"), "local:qwen").unwrap();
    j.set_name("s1", "auth refactor").unwrap();
    for id in ["s1", "auth refactor"] {
        let si = sessions::one(&dir, &jp, id).unwrap();
        assert_eq!(si.id, "s1");
        assert_eq!(si.title, "auth refactor");
        assert_eq!(si.route, SessionRoute::Local("local:qwen".into()));
    }
    assert_eq!(sessions::newest(&dir, &jp).unwrap().id, "s1");
    assert!(sessions::newest(&tmp.path().join("none"), &jp).is_none());
    for id in ["../outside", "nope", ""] {
        assert!(sessions::one(&dir, &jp, id).is_none(), "{id}");
    }
}
