//! The chat in a real Windows console (ConPTY). Run by the `windows` CI job after
//! `cargo build -p turbid-engine -p turbid-chat --bins`:
//! `cargo test -p turbid-chat --test pty_windows -- --ignored --test-threads=1`.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Opts, Pty, find};
use serde_json::json;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(20);

fn chat(scenario: Vec<serde_json::Value>, env: Vec<(&str, String)>) -> Pty {
    let mut p = Pty::spawn(Opts {
        scenario,
        env,
        ..Opts::default()
    });
    p.wait(b"claude", LIMIT);
    p.drain(Duration::from_millis(500));
    p
}

/// Ctrl+C clears the input, then Ctrl+D quits.
fn quit(mut p: Pty) {
    p.send(b"\x03");
    p.drain(Duration::from_millis(300));
    p.send(b"\x04");
    assert!(p.wait_exit(LIMIT).success());
}

#[test]
#[ignore = "PTY: run by the windows job"]
fn a_message_goes_out_and_ctrl_d_quits() {
    let mut p = chat(
        vec![
            json!({"expect": "user"}),
            json!({"stream_text": {"text": "ANSWERED", "chunk": 8, "per_s": 200}}),
            json!({"expect": "user"}),
        ],
        vec![],
    );
    p.send(b"hi\r");
    p.wait_new(b"ANSWERED", LIMIT);
    quit(p);
}

/// The console gives a paste as keys, Enter included: the lines go to the input, not to Claude.
#[test]
#[ignore = "PTY: run by the windows job"]
fn a_pasted_paragraph_stays_in_the_input() {
    let mut p = chat(
        vec![
            json!({"expect": "user"}),
            json!({"stream_text": {"text": "ANSWERED", "chunk": 8, "per_s": 200}}),
            json!({"expect": "user"}),
        ],
        vec![],
    );
    p.burst(b"first line\rsecond line\rthird line\r");
    p.until(LIMIT, "the pasted text", |out, _| {
        find(out, b"third").is_some()
    });
    p.drain(Duration::from_millis(1000));
    assert!(find(&p.out, b"ANSWERED").is_none(), "the paste was sent");
    p.send(b"\r");
    p.wait_new(b"ANSWERED", LIMIT);
    quit(p);
}

#[test]
#[ignore = "PTY: run by the windows job"]
fn a_bang_command_runs_in_the_shell() {
    let mut p = chat(vec![json!({"expect": "user"})], vec![]);
    p.send(b"!echo SUM$((20+22))\r");
    p.wait_new(b"SUM42", LIMIT);
    quit(p);
}

#[test]
#[ignore = "PTY: run by the windows job"]
fn ctrl_z_undoes_and_the_chat_goes_on() {
    let mut p = chat(vec![json!({"expect": "user"})], vec![]);
    p.send(b"draft");
    p.drain(Duration::from_millis(300));
    p.send(b"\x1a");
    p.drain(Duration::from_millis(500));
    assert!(p.child.try_wait().unwrap().is_none(), "still running");
    assert!(find(&p.out, b"job control").is_none());
    quit(p);
}

#[test]
#[ignore = "PTY: run by the windows job"]
fn the_editor_gives_its_text_back() {
    let dir = tempfile::tempdir().unwrap();
    let editor = dir.path().join("editor.sh");
    std::fs::write(&editor, "echo \"edited words\" > \"$1\"\n").unwrap();
    let mut p = chat(
        vec![json!({"expect": "user"})],
        vec![
            (
                "EDITOR",
                format!("sh '{}'", editor.display().to_string().replace('\\', "/")),
            ),
            ("VISUAL", String::new()),
        ],
    );
    p.send(b"\x07");
    p.until(LIMIT, "the edited input", |out, _| {
        find(out, b"edited words").is_some()
    });
    p.drain(Duration::from_millis(300));
    quit(p);
}

#[test]
#[ignore = "PTY: run by the windows job"]
fn up_edits_the_queued_message() {
    let mut p = chat(
        vec![
            json!({"expect": "user"}),
            json!({"stream_text": {"text": "WORKING", "chunk": 8, "per_s": 200}}),
            json!({"expect": "user"}),
            json!({"expect": "control:cancel_async_message", "reply": {"cancelled": true}}),
            json!({"expect": "user"}),
            json!({"stream_text": {"text": "ANSWERED", "chunk": 8, "per_s": 200}}),
        ],
        vec![],
    );
    p.send(b"go\r");
    p.wait_new(b"WORKING", LIMIT);
    p.send(b"fix it\r");
    p.wait_new(b"(queued)", LIMIT);
    p.send(b"\x1b[A");
    p.drain(Duration::from_millis(500));
    p.send(b" now\r");
    p.wait_new(b"ANSWERED", LIMIT);
    p.wait(b"fix it now", LIMIT);
    quit(p);
}
