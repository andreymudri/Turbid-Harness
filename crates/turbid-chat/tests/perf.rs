//! Speed and memory targets of the chat, measured in a real pseudo-terminal on a release build.
//! Run by the `chat-gates` CI job:
//! `cargo test --release -p turbid-chat --test perf -- --ignored --test-threads=1 --nocapture`.
//!
//! - First frame < 50 ms (p95 of 20 launches), while preparing the route takes 2 s. On Windows,
//!   on top of what a bare `cmd.exe` takes to show a word in the same kind of terminal.
//! - Key to frame < 16 ms (p99) while Claude streams 5,000 tokens a second.
//! - The same deep into a long markdown answer (past 150,000 characters) at 320x90.
//! - A scroll frame over 10,000 messages < 16 ms (p99).
//! - Resident memory < 60 MB holding those 10,000 messages.
//!
//! On Windows a key to frame, scrolling included, has 16 ms more: see [`KEY_TO_FRAME_MS`].

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Opts, Pty, find, percentile, rss};
use serde_json::{Value, json};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(30);

/// From a key to its frame. A Windows pseudoconsole passes output on once per 60 Hz tick (plain
/// `cmd.exe` echo takes 16.6 ms at p99 there), so what is measured through one has a tick more.
const KEY_TO_FRAME_MS: f64 = if cfg!(windows) { 32.0 } else { 16.0 };

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Prints the samples and says whether their percentile `p` is under the target.
fn within(name: &str, xs: &mut [Duration], p: f64, target_ms: f64) -> bool {
    let v = percentile(xs, p);
    let max = xs.iter().max().copied().unwrap_or_default();
    // Every sample, slowest first: an outlier and a shift read differently.
    let mut sorted: Vec<f64> = xs.iter().map(|d| ms(*d)).collect();
    sorted.sort_by(|a, b| b.total_cmp(a));
    let top: Vec<String> = sorted.iter().take(8).map(|v| format!("{v:.1}")).collect();
    println!("{name}: slowest samples (ms): {}", top.join(", "));
    println!(
        "{name}: p{p} {:.2} ms (max {:.2} ms, n {}), target < {target_ms} ms",
        ms(v),
        ms(max),
        xs.len()
    );
    ms(v) < target_ms
}

fn report(name: &str, xs: &mut [Duration], p: f64, target_ms: f64) {
    assert!(
        within(name, xs, p, target_ms),
        "{name}: p{p} is over {target_ms} ms"
    );
}

/// The time from a key to its frame, 200 times, while Claude streams `text` at 5,000 deltas of 4
/// characters a second; the first key goes `after` the answer began.
fn typing(text: &str, size: Option<(u16, u16)>, after: Duration) -> Vec<Duration> {
    let mut opts = Opts {
        scenario: vec![
            json!({"expect": "user", "echo": true}),
            json!({"stream_text": {"text": text, "chunk": 4, "per_s": 5000}}),
        ],
        ..Opts::default()
    };
    if let Some(size) = size {
        opts.size = size;
    }
    let mut p = Pty::spawn(opts);
    p.wait(b"claude", LIMIT);
    p.send(b"go\r");
    p.wait_new(b"tempor", LIMIT);
    p.drain(after);
    let keys = b"ZQVWY";
    let mut times = Vec::new();
    for i in 0..200 {
        let k = keys[i % keys.len()];
        let sent = p.send(&[k]);
        let at = p.until(LIMIT, "the typed key on screen", |out, from| {
            out[from..].contains(&k)
        });
        times.push(at - sent);
        // Back to an empty input, so the next capital on screen can only be the next key.
        p.send(b"\x7f");
        p.drain(Duration::from_millis(15));
    }
    times
}

/// The p99 of 200 keys is the third slowest, so one stall of a shared CI machine is enough to
/// miss the target. A second round tells that from a slow chat, which misses it again.
fn typing_is_fast(name: &str, round: impl Fn() -> Vec<Duration>) {
    assert!(
        (0..2).any(|_| within(name, &mut round(), 99.0, KEY_TO_FRAME_MS)),
        "{name}: p99 is over {KEY_TO_FRAME_MS} ms in two rounds"
    );
}

#[test]
#[ignore = "PTY perf: run by the chat-gates job on a release build"]
fn the_first_frame_does_not_wait_for_the_route() {
    let mut times = Vec::new();
    let mut bare = Vec::new();
    for _ in 0..20 {
        // In turns with the chat, so both meet the same machine.
        if cfg!(windows) {
            let mut p = Pty::spawn(Opts {
                program: Some("cmd.exe"),
                args: vec!["/d", "/c", "echo ready"],
                ..Opts::default()
            });
            bare.push(p.wait(b"ready", LIMIT) - p.started);
        }
        let mut p = Pty::spawn(Opts {
            scenario: vec![json!({"expect": "user"})],
            env: vec![("HARNESS_PREP_MS", "2000".to_owned())],
            ..Opts::default()
        });
        let at = p.wait(b"Type now", LIMIT);
        times.push(at - p.started);
        assert!(
            find(&p.out, b"claude").is_none(),
            "the route was not ready yet: the frame came first"
        );
    }
    // Starting any program in a Windows pseudoconsole costs tens of ms on a slow machine, and
    // none of it is the chat's. The median: a slow `cmd.exe` must not buy the chat time.
    let start = if bare.is_empty() {
        0.0
    } else {
        ms(percentile(&mut bare, 50.0))
    };
    println!("a bare program in this terminal: median {start:.2} ms");
    report("first frame", &mut times, 95.0, 50.0 + start);
}

/// Lower-case words only: the keys typed below are capitals, so seeing one means the input
/// was drawn.
fn lorem(chars: usize) -> String {
    let words = [
        "lorem",
        "ipsum",
        "dolor",
        "sit",
        "amet",
        "consectetur",
        "adipiscing",
        "elit",
        "sed",
        "do",
        "eiusmod",
        "tempor",
    ];
    let mut s = String::new();
    let mut i = 0;
    while s.len() < chars {
        s.push_str(words[i % words.len()]);
        s.push(if i % 17 == 16 { '\n' } else { ' ' });
        i += 1;
    }
    s
}

#[test]
#[ignore = "PTY perf: run by the chat-gates job on a release build"]
fn typing_stays_fast_while_claude_streams() {
    // About 20 s of answer.
    let text = lorem(400_000);
    typing_is_fast("key to frame while streaming", || {
        typing(&text, None, Duration::ZERO)
    });
}

/// A long answer shaped like Claude's: paragraphs, headings, lists, code fences (one with a
/// TypeScript index signature), link reference definitions and tables,
/// lower-case only (the keys typed are capitals).
fn answer(chars: usize) -> String {
    // Code that reads like a link reference definition must not cost every frame the answer.
    // Nor must link reference definitions: a footnote and a key list the parser reads as ones.
    let mut s = String::from(
        "```ts\ninterface m {\n  [key: string]: number;\n}\n```\n\nsee the docs [1].\n\n\
         [1]: https://example.com/docs\n\n- [enter]: submit the form\n- [esc]: cancel\n\n",
    );
    let mut n = 0usize;
    while s.len() < chars {
        match n % 6 {
            0 => s.push_str(&format!("## part {n}\n\n")),
            2 => s.push_str("- first point with `code`\n- second **point**\n  - nested one\n\n"),
            4 => s.push_str("```rust\nfn main() {\n    let x = 1;\n}\n```\n\n"),
            5 => s.push_str("| name | value |\n|---|--:|\n| one | 1 |\n| two | 2 |\n\n"),
            _ => {}
        }
        s.push_str(lorem(600).trim_end());
        s.push_str("\n\n");
        n += 1;
    }
    s
}

/// Typing deep into a long answer on a wide terminal: a frame must not cost what the whole
/// answer costs to lay out.
#[test]
#[ignore = "PTY perf: run by the chat-gates job on a release build"]
fn typing_stays_fast_deep_into_a_long_answer_on_a_wide_terminal() {
    // About 40 s of answer, past some 150,000 characters before the first sample.
    let text = answer(800_000);
    typing_is_fast("key to frame deep into a long answer, 320x90", || {
        typing(&text, Some((320, 90)), Duration::from_secs(8))
    });
}

#[test]
#[ignore = "PTY perf: run by the chat-gates job on a release build"]
fn ten_thousand_messages_scroll_fast_in_little_memory() {
    let mut scenario: Vec<Value> = vec![json!({"expect": "user", "echo": true})];
    for i in 0..10_000 {
        scenario.push(json!({"emit": {"type": "assistant", "session_id": "$SESSION", "parent_tool_use_id": null, "message": {"id": format!("msg_{i}"), "role": "assistant", "content": [{"type": "text", "text": format!("message number {i}: {}", lorem(60).trim())}]}}}));
    }
    scenario.push(json!({"emit": {"type": "result", "subtype": "success", "session_id": "$SESSION", "is_error": false, "result": "", "duration_ms": 1, "num_turns": 1, "total_cost_usd": 0.0, "usage": {"input_tokens": 1, "output_tokens": 1}}}));
    scenario.push(json!({"expect": "user"}));
    let mut p = Pty::spawn(Opts {
        scenario,
        ..Opts::default()
    });
    p.wait(b"claude", LIMIT);
    p.send(b"go\r");
    p.wait(b"message number 9999", Duration::from_secs(60));
    p.drain(Duration::from_millis(500));
    let mut times = Vec::new();
    for i in 0..100 {
        // Page up 60 times, then back down, so both directions are measured.
        let key: &[u8] = if (i / 60) % 2 == 0 {
            b"\x1b[5~"
        } else {
            b"\x1b[6~"
        };
        let sent = p.send(key);
        // A frame that moved the view rewrites message lines; a frame that changed nothing
        // writes no message text.
        let at = p.until(LIMIT, "the view scrolled", |out, from| {
            find(&out[from..], b"message number").is_some()
        });
        times.push(at - sent);
        // The rest of this frame, which a Windows pseudoconsole may send some ticks later: read
        // after the next key it would pass for that key's frame.
        p.drain(Duration::from_millis(if cfg!(windows) { 60 } else { 10 }));
    }
    report(
        "scroll frame, 10,000 messages",
        &mut times,
        99.0,
        KEY_TO_FRAME_MS,
    );
    let bytes = rss(p.pid());
    println!(
        "resident memory: {:.1} MB, target < 60 MB",
        bytes as f64 / 1e6
    );
    assert!(bytes < 60_000_000, "{bytes} bytes resident");
}
