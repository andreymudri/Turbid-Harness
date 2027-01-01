//! A stand-in for `claude -p --input-format stream-json --output-format stream-json`, for tests
//! and benchmarks. It plays a scenario and records what it was given.
//!
//! Environment:
//! - `FAKE_CLAUDE_SCENARIO`: path of a JSONL scenario (one step per line, see below). With
//!   `--resume <id>` on the command line, `FAKE_CLAUDE_SCENARIO_RESUME` is used instead when set.
//! - `FAKE_CLAUDE_LOG`: appends `{"argv": [...]}` once, then `{"stdin": <line>}` per line read.
//! - `FAKE_CLAUDE_STATE`: a directory for `die_once` markers (survives restarts).
//!
//! Steps:
//! - `{"expect": "user"}` waits for the next user message; `"echo": true` replays it like
//!   `--replay-user-messages` does.
//! - `{"expect": "control:<subtype>", "reply": {...}}` waits for that control request and
//!   answers it with `reply` (default `{}`).
//! - `{"expect": "control_response"}` waits for the host's answer to a request we sent.
//! - `{"emit": <json>}` writes one line; the string `"$SESSION"` anywhere becomes the session id.
//! - `{"stream_text": {"text": "...", "chunk": 8, "per_s": 5000}}` streams text deltas.
//! - `{"sleep_ms": n}`, `{"die": code}`, `{"die_once": {"code": n, "key": "k"}}`,
//!   `{"garbage": "text"}`, `{"repeat": n, "steps": [...]}`.
//! - `{"bad_utf8": "stdout"}` (or `"stderr"`) writes the line `\xff not utf8` there.
//! - `{"echo_last": true}` replays the last user message received (an `expect` without echo
//!   followed later by this one lets a test kill the process in between).
//!
//! Every echo is also logged as `{"echoed": <uuid>}`.
//!
//! Control requests the scenario does not expect are answered with success and `{}`, so the
//! host's `initialize` never stalls a scenario that does not care about it. After the last step
//! the process reads stdin to its end and exits 0.

use serde_json::{Value, json};
use std::io::{BufRead as _, Write as _};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version") {
        println!("2.1.346 (Claude Code)");
        return;
    }
    let resume = args
        .windows(2)
        .find(|w| w[0] == "--resume")
        .map(|w| w[1].clone());
    let session = resume
        .clone()
        .or_else(|| std::env::var("FAKE_CLAUDE_SESSION").ok())
        .unwrap_or_else(|| "fake-session-1".to_owned());
    let scenario_var =
        if resume.is_some() && std::env::var_os("FAKE_CLAUDE_SCENARIO_RESUME").is_some() {
            "FAKE_CLAUDE_SCENARIO_RESUME"
        } else {
            "FAKE_CLAUDE_SCENARIO"
        };
    let steps: Vec<Value> = std::env::var(scenario_var)
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| {
            s.lines()
                .filter(|l| !l.trim().is_empty())
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect()
        })
        .unwrap_or_default();

    let log = std::env::var_os("FAKE_CLAUDE_LOG").map(PathBuf::from);
    record(log.as_ref(), &json!({"argv": args[1..]}));

    let (tx, rx) = mpsc::channel::<String>();
    let log_reader = log.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            record(log_reader.as_ref(), &json!({"stdin": line}));
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut player = Player {
        log: log.clone(),
        last_user: None,
        session,
        rx,
        out: std::io::stdout(),
        state: std::env::var_os("FAKE_CLAUDE_STATE").map(PathBuf::from),
    };
    emit_line(
        &mut player.out,
        &json!({"type": "system", "subtype": "init", "session_id": player.session, "cwd": std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default(), "model": "claude-sonnet-5-5", "permissionMode": "default", "tools": ["Read", "Edit", "Write", "Bash"], "slash_commands": ["compact"]}),
    );
    player.play(&steps);
    // Drain until the host closes stdin, answering stray control requests.
    while let Ok(line) = player.rx.recv() {
        player.auto_answer(&line);
    }
}

fn record(log: Option<&PathBuf>, v: &Value) {
    if let Some(path) = log
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        // In one write: a process that ends between the line and its break would join it to the
        // next one's first line.
        let _ = f.write_all(format!("{v}\n").as_bytes());
    }
}

fn emit_line(out: &mut std::io::Stdout, v: &Value) {
    let mut lock = out.lock();
    let _ = writeln!(lock, "{v}");
    let _ = lock.flush();
}

struct Player {
    log: Option<PathBuf>,
    last_user: Option<Value>,
    session: String,
    rx: mpsc::Receiver<String>,
    out: std::io::Stdout,
    state: Option<PathBuf>,
}

impl Player {
    fn play(&mut self, steps: &[Value]) {
        for step in steps {
            self.step(step);
        }
    }

    fn emit(&mut self, v: &Value) {
        let v = substitute(v, &self.session);
        emit_line(&mut self.out, &v);
    }

    fn step(&mut self, step: &Value) {
        if let Some(kind) = step.get("expect").and_then(Value::as_str) {
            self.expect(kind, step);
        } else if step.get("echo_last").is_some() {
            if let Some(u) = self.last_user.clone() {
                self.echo(&u);
            }
        } else if let Some(v) = step.get("emit") {
            self.emit(v);
        } else if let Some(s) = step.get("stream_text") {
            self.stream_text(s);
        } else if let Some(ms) = step.get("sleep_ms").and_then(Value::as_u64) {
            std::thread::sleep(Duration::from_millis(ms));
        } else if let Some(code) = step.get("die").and_then(Value::as_i64) {
            std::process::exit(i32::try_from(code).unwrap_or(1));
        } else if let Some(d) = step.get("die_once") {
            let key = d.get("key").and_then(Value::as_str).unwrap_or("die");
            let code = d.get("code").and_then(Value::as_i64).unwrap_or(1);
            if let Some(dir) = &self.state {
                let marker = dir.join(format!("die_once-{key}"));
                if !marker.exists() {
                    let _ = std::fs::write(&marker, b"");
                    std::process::exit(i32::try_from(code).unwrap_or(1));
                }
            }
        } else if let Some(text) = step.get("garbage").and_then(Value::as_str) {
            let mut lock = self.out.lock();
            let _ = writeln!(lock, "{text}");
            let _ = lock.flush();
        } else if let Some(to) = step.get("bad_utf8").and_then(Value::as_str) {
            let line = b"\xff not utf8\n";
            if to == "stderr" {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(line);
                let _ = err.flush();
            } else {
                let mut lock = self.out.lock();
                let _ = lock.write_all(line);
                let _ = lock.flush();
            }
        } else if let Some(n) = step.get("repeat").and_then(Value::as_u64) {
            let inner: Vec<Value> = step
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for _ in 0..n {
                self.play(&inner);
            }
        }
    }

    fn expect(&mut self, kind: &str, step: &Value) {
        loop {
            let Ok(line) = self.rx.recv_timeout(Duration::from_secs(30)) else {
                eprintln!("fake-claude: timed out waiting for {kind}");
                std::process::exit(3);
            };
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let t = v.get("type").and_then(Value::as_str).unwrap_or_default();
            let sub = v
                .pointer("/request/subtype")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let matched = match kind {
                "user" => t == "user",
                "control_response" => t == "control_response",
                k => k
                    .strip_prefix("control:")
                    .is_some_and(|s| t == "control_request" && s == sub),
            };
            if !matched {
                self.auto_answer(&line);
                continue;
            }
            if t == "user" {
                self.last_user = Some(v.clone());
                if step.get("echo").and_then(Value::as_bool).unwrap_or(false) {
                    self.echo(&v);
                }
            }
            if t == "control_request" {
                let id = v.get("request_id").cloned().unwrap_or(Value::Null);
                let reply = step.get("reply").cloned().unwrap_or_else(|| json!({}));
                self.emit(&json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": reply}}));
            }
            return;
        }
    }

    fn echo(&mut self, user: &Value) {
        let mut echo = user.clone();
        echo["session_id"] = json!(self.session);
        echo["isReplay"] = json!(true);
        record(self.log.as_ref(), &json!({"echoed": user.get("uuid")}));
        self.emit(&echo);
    }

    fn auto_answer(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if v.get("type").and_then(Value::as_str) == Some("control_request") {
            let id = v.get("request_id").cloned().unwrap_or(Value::Null);
            self.emit(&json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": {}}}));
        }
    }

    fn stream_text(&mut self, s: &Value) {
        let text = s.get("text").and_then(Value::as_str).unwrap_or_default();
        let chunk = usize::try_from(s.get("chunk").and_then(Value::as_u64).unwrap_or(8))
            .unwrap_or(8)
            .max(1);
        let per_s = s.get("per_s").and_then(Value::as_u64).unwrap_or(0);
        self.emit(&json!({"type": "stream_event", "session_id": "$SESSION", "parent_tool_use_id": null, "event": {"type": "message_start", "message": {"id": "msg_fake"}}}));
        self.emit(&json!({"type": "stream_event", "session_id": "$SESSION", "parent_tool_use_id": null, "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}}));
        let chars: Vec<char> = text.chars().collect();
        let start = std::time::Instant::now();
        let mut sent = 0usize;
        for piece in chars.chunks(chunk) {
            let t: String = piece.iter().collect();
            self.emit(&json!({"type": "stream_event", "session_id": "$SESSION", "parent_tool_use_id": null, "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": t}}}));
            // Nobody reads it any more: a long answer must not go on under the next test.
            if std::io::stdout().flush().is_err() {
                std::process::exit(0);
            }
            sent += 1;
            if per_s > 0 {
                // `per_s` counts deltas per second (one delta stands for one token).
                let due = Duration::from_secs_f64(sent as f64 / per_s as f64);
                if let Some(wait) = due.checked_sub(start.elapsed()) {
                    std::thread::sleep(wait);
                }
            }
        }
        self.emit(&json!({"type": "stream_event", "session_id": "$SESSION", "parent_tool_use_id": null, "event": {"type": "content_block_stop", "index": 0}}));
        self.emit(&json!({"type": "assistant", "session_id": "$SESSION", "parent_tool_use_id": null, "message": {"id": "msg_fake", "model": "claude-sonnet-5-5", "content": [{"type": "text", "text": text}]}}));
    }
}

fn substitute(v: &Value, session: &str) -> Value {
    match v {
        Value::String(s) if s == "$SESSION" => Value::String(session.to_owned()),
        Value::Array(a) => Value::Array(a.iter().map(|x| substitute(x, session)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), substitute(x, session)))
                .collect(),
        ),
        other => other.clone(),
    }
}
