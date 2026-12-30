//! A chat killed in a real terminal is offered by the next one, with what was not sent. Run by
//! the `chat-gates` and `windows` CI jobs after `cargo build -p turbid-engine -p turbid-chat
//! --bins`: `cargo test -p turbid-chat --test recover_pty -- --ignored --test-threads=1`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Opts, Pty, find};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(20);
/// Longer than the chat waits to save what is typed.
const SAVED: Duration = Duration::from_millis(1800);

fn idle() -> Vec<Value> {
    vec![json!({"expect": "user"})]
}

/// Answers the first message and is then busy for a while.
fn busy() -> Vec<Value> {
    vec![
        json!({"expect": "user", "echo": true}),
        json!({"stream_text": {"text": "WORKING", "chunk": 8, "per_s": 200}}),
        json!({"sleep_ms": 10_000}),
    ]
}

/// A chat over `dir`, whose sessions folder holds the session `fake-claude` says it has.
fn chat(dir: tempfile::TempDir, scenario: Vec<Value>, env: &[(&'static str, &str)]) -> Pty {
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let lines = [
        json!({"type": "user", "message": {"role": "user", "content": "THE-TITLE"}}),
        json!({"type": "assistant", "message": {"role": "assistant",
            "content": [{"type": "text", "text": "EARLIER-ANSWER"}]}}),
    ];
    std::fs::write(
        sessions.join("fake-session-1.jsonl"),
        format!("{}\n{}\n", lines[0], lines[1]),
    )
    .unwrap();
    let _ = std::fs::remove_file(dir.path().join("log.jsonl"));
    let mut all = vec![("HARNESS_SESSIONS_DIR", sessions.display().to_string())];
    all.extend(env.iter().map(|(k, v)| (*k, (*v).to_owned())));
    let mut p = Pty::spawn(Opts {
        scenario,
        env: all,
        dir: Some(dir),
        ..Opts::default()
    });
    p.wait(b"claude", LIMIT);
    p
}

fn new_dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// A turn is running, one message is queued and another is half typed.
fn in_the_middle(env: &[(&'static str, &str)]) -> Pty {
    let mut p = chat(new_dir(), busy(), env);
    p.drain(Duration::from_millis(500));
    p.send(b"hi\r");
    p.wait_new(b"WORKING", LIMIT);
    p.send(b"QUEUED-ONE\r");
    p.drain(Duration::from_millis(300));
    p.send(b"HALF-TYPED");
    p.drain(SAVED);
    p
}

/// What this run's `fake-claude` was given.
fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("log.jsonl")).unwrap_or_default()
}

fn no_offer(p: &mut Pty) {
    p.drain(Duration::from_millis(1500));
    assert!(find(&p.out, b"Interrupted").is_none(), "offered");
}

fn exit(mut p: Pty) -> tempfile::TempDir {
    p.send(b"\x03");
    p.drain(Duration::from_millis(300));
    p.send(b"/exit \r");
    assert!(p.wait_exit(LIMIT).success());
    p.into_dir()
}

#[test]
#[ignore = "PTY: run by the chat-gates and windows jobs"]
fn a_killed_chat_comes_back_with_what_was_not_sent() {
    let dir = in_the_middle(&[]).crash();
    let mut p = chat(dir, idle(), &[]);
    p.wait(b"Interrupted", LIMIT);
    p.drain(Duration::from_millis(300));
    p.send(b"\r");
    p.wait(b"EARLIER-ANSWER", LIMIT);
    p.wait(b"QUEUED-ONE", LIMIT);
    p.wait(b"HALF-TYPED", LIMIT);
    p.drain(Duration::from_millis(1000));
    let log = log(p.dir.path());
    assert!(log.contains(r#""--resume","fake-session-1""#), "{log}");
    assert!(
        !log.contains("QUEUED-ONE") && !log.contains("HALF-TYPED"),
        "{log}"
    );
    // A second crash loses nothing either.
    p.drain(SAVED);
    let mut p = chat(p.crash(), idle(), &[]);
    p.wait(b"Interrupted", LIMIT);
    p.drain(Duration::from_millis(300));
    p.send(b"\r");
    p.wait(b"QUEUED-ONE", LIMIT);
    p.wait(b"HALF-TYPED", LIMIT);
    no_offer(&mut chat(exit(p), idle(), &[]));
}

#[test]
#[ignore = "PTY: run by the chat-gates and windows jobs"]
fn continue_brings_the_unsent_text_back_and_exit_ends_it() {
    let dir = in_the_middle(&[]).crash();
    let mut p = chat(dir, idle(), &[("HARNESS_START", "continue")]);
    p.wait(b"EARLIER-ANSWER", LIMIT);
    p.wait(b"HALF-TYPED", LIMIT);
    p.drain(Duration::from_millis(500));
    assert!(log(p.dir.path()).contains(r#""--resume","fake-session-1""#));
    no_offer(&mut chat(exit(p), idle(), &[]));
}

#[test]
#[ignore = "PTY: run by the chat-gates and windows jobs"]
fn a_clear_that_fails_leaves_the_conversation_recoverable() {
    let mut p = in_the_middle(&[("HARNESS_FAIL_LAUNCH", "2")]);
    p.send(b"\x03");
    p.drain(Duration::from_millis(300));
    p.send(b"/clear \r");
    p.wait(b"forced", LIMIT);
    p.drain(SAVED);
    let mut p = chat(p.crash(), idle(), &[]);
    p.wait(b"Interrupted", LIMIT);
    p.wait(b"THE-TITLE", LIMIT);
}

#[test]
#[ignore = "PTY: run by the chat-gates and windows jobs"]
fn a_chat_still_open_is_not_offered() {
    let first = in_the_middle(&[]);
    let mut second = Pty::spawn(Opts {
        scenario: idle(),
        env: vec![
            ("HARNESS_DIR", first.dir.path().display().to_string()),
            (
                "HARNESS_SESSIONS_DIR",
                first.dir.path().join("sessions").display().to_string(),
            ),
        ],
        cwd: Some(first.dir.path()),
        ..Opts::default()
    });
    second.wait(b"claude", LIMIT);
    no_offer(&mut second);
}

/// What a terminal that crashes sends.
#[cfg(unix)]
#[test]
#[ignore = "PTY: run by the chat-gates and windows jobs"]
fn a_hangup_leaves_the_chat_on_offer() {
    let mut p = in_the_middle(&[]);
    p.signal("HUP");
    p.wait_exit(LIMIT);
    let mut p = chat(p.into_dir(), idle(), &[]);
    p.wait(b"Interrupted", LIMIT);
}
