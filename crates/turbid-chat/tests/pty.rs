//! The terminal comes back after SIGTERM, SIGHUP and a panic, and suspending works with and
//! without job control. Run by the `chat-gates` CI job:
//! `cargo test --release -p turbid-chat --test pty -- --ignored --test-threads=1`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{LEAVE_ALT, Opts, Pty, SHOW_CURSOR, cooked, find, rfind};
use serde_json::json;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(15);

/// A chat that waits for the user: drawn, attached and idle.
fn idle(env: Vec<(&str, String)>) -> Pty {
    let mut p = Pty::spawn(Opts {
        scenario: vec![json!({"expect": "user"})],
        env,
        ..Opts::default()
    });
    p.wait(b"claude", LIMIT);
    p.drain(Duration::from_millis(300));
    assert!(!cooked(&p.stty()), "the chat runs in raw mode");
    p
}

fn assert_restored(p: &mut Pty) {
    let out = &p.out;
    let leave = rfind(out, LEAVE_ALT).expect("left the alternate screen");
    assert!(
        rfind(out, SHOW_CURSOR).is_some_and(|i| i > leave),
        "cursor shown after leaving the alternate screen"
    );
    let stty = p.stty();
    assert!(cooked(&stty), "terminal left raw:\n{stty}");
}

#[test]
#[ignore = "PTY: run by the chat-gates job"]
fn sigterm_restores_the_terminal() {
    let mut p = idle(vec![]);
    p.signal("TERM");
    p.wait_exit(LIMIT);
    assert_restored(&mut p);
}

#[test]
#[ignore = "PTY: run by the chat-gates job"]
fn sighup_restores_the_terminal() {
    let mut p = idle(vec![]);
    p.signal("HUP");
    p.wait_exit(LIMIT);
    assert_restored(&mut p);
}

#[test]
#[ignore = "PTY: run by the chat-gates job"]
fn a_panic_restores_the_terminal() {
    let mut p = idle(vec![("HARNESS_PANIC_MS", "1500".to_owned())]);
    let st = p.wait_exit(LIMIT);
    assert!(!st.success(), "the harness panicked");
    // The hook restores the terminal before the message, so the message is visible: the first
    // exit from the alternate screen comes before it.
    let enter = find(&p.out, common::ENTER_ALT).expect("entered the alternate screen");
    let first_leave = enter + find(&p.out[enter..], LEAVE_ALT).expect("left it");
    let message = find(&p.out, b"forced panic").expect("the panic message is printed");
    assert!(
        first_leave < message,
        "the panic message went to the alternate screen"
    );
    assert_restored(&mut p);
}

#[test]
#[ignore = "PTY: run by the chat-gates job"]
fn without_job_control_a_stop_signal_is_refused_with_a_notice() {
    // Spawned straight into the PTY, the chat leads its own session: an orphaned process
    // group, like `tmux new 'turbid run'`. Stopping would freeze it for good.
    let mut p = idle(vec![]);
    p.signal("TSTP");
    p.wait_new(b"no job control", LIMIT);
    p.drain(Duration::from_millis(200));
    assert!(p.child.try_wait().unwrap().is_none(), "still running");
    assert!(!cooked(&p.stty()), "back in raw mode");
    // Ctrl+Z (a key in raw mode) takes the same path.
    p.send(b"\x1a");
    p.drain(Duration::from_millis(500));
    assert!(p.child.try_wait().unwrap().is_none(), "still running");
    p.send(b"\x04");
    assert!(p.wait_exit(LIMIT).success());
}

#[test]
#[ignore = "PTY: run by the chat-gates job"]
fn ctrl_z_under_a_shell_stops_cooked_and_fg_redraws() {
    let harness = common::harness();
    let mut p = Pty::spawn(Opts {
        scenario: vec![json!({"expect": "user"})],
        program: Some("bash"),
        args: vec!["--norc", "--noprofile", "--noediting", "-i"],
        env: vec![("PS1", "PROMPT$ ".to_owned())],
        ..Opts::default()
    });
    p.wait(b"PROMPT$ ", LIMIT);
    p.send(format!("{}\r", harness.display()).as_bytes());
    p.wait_new(b"claude", LIMIT);
    p.drain(Duration::from_millis(300));
    p.send(b"\x1a");
    p.wait_new(b"Stopped", LIMIT);
    let stopped_at = p.out.len();
    let leave = rfind(&p.out, LEAVE_ALT).expect("left the alternate screen");
    let stopped = rfind(&p.out, b"Stopped").unwrap();
    assert!(
        leave < stopped,
        "terminal restored before the shell took over"
    );
    // The shell often prints its prompt in the same read as "Stopped".
    p.until(LIMIT, "the prompt after Stopped", |out, _| {
        find(&out[stopped..], b"PROMPT$ ").is_some()
    });
    assert!(cooked(&p.stty()), "cooked while stopped");
    p.send(b"fg\r");
    p.until(LIMIT, "the chat redrawn after fg", |out, _| {
        let tail = &out[stopped_at..];
        find(tail, common::ENTER_ALT).is_some() && find(tail, b"claude").is_some()
    });
    p.drain(Duration::from_millis(300));
    assert!(!cooked(&p.stty()), "raw again after fg");
    p.send(b"\x04");
    p.wait_new(b"PROMPT$ ", LIMIT);
    p.send(b"exit\r");
    p.wait_exit(LIMIT);
}

/// Every frame goes out as one synchronized update (DEC mode 2026), so terminals that support
/// it never show half a frame while Claude streams; others ignore the mode.
#[test]
#[ignore = "PTY: run by the chat-gates job"]
fn every_frame_is_a_synchronized_update() {
    const BEGIN: &[u8] = b"\x1b[?2026h";
    const END: &[u8] = b"\x1b[?2026l";
    let mut p = Pty::spawn(Opts {
        scenario: vec![
            json!({"expect": "user", "echo": true}),
            json!({"stream_text": {"text": "word ".repeat(2000), "chunk": 4, "per_s": 2000}}),
            json!({"expect": "user"}),
        ],
        ..Opts::default()
    });
    p.wait(b"claude", LIMIT);
    p.drain(Duration::from_millis(300));
    let start = p.out.len();
    p.send(b"go\r");
    p.drain(Duration::from_millis(1500));
    let out = &p.out[start..];
    let begins = out.windows(BEGIN.len()).filter(|w| *w == BEGIN).count();
    let ends = out.windows(END.len()).filter(|w| *w == END).count();
    assert!(
        begins >= 10,
        "only {begins} synchronized frames while streaming"
    );
    assert!(
        begins.abs_diff(ends) <= 1,
        "{begins} begins and {ends} ends"
    );
    // Nothing is drawn outside a frame: every byte after an end waits for the next begin.
    let mut i = 0;
    let mut inside = false;
    while i < out.len() {
        if out[i..].starts_with(BEGIN) {
            inside = true;
            i += BEGIN.len();
        } else if out[i..].starts_with(END) {
            inside = false;
            i += END.len();
        } else {
            assert!(
                inside,
                "drawn outside a synchronized update at byte {i}: {:?}",
                String::from_utf8_lossy(&out[i..(i + 40).min(out.len())])
            );
            i += 1;
        }
    }
    p.signal("TERM");
    p.wait_exit(LIMIT);
}
