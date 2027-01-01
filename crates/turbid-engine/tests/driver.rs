//! The engine against `fake-claude`: start-up, permission round trip, crash recovery with the
//! journal, giving up, and relaunching into a new chat without carrying anything over.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;
use turbid_engine::protocol::{ControlIn, ControlOut, Inbound, PermissionAnswer, out};
use turbid_engine::{
    EngineConfig, EngineEvent, EngineHandle, HEADLESS_ARGS, Journal, LaunchSpec, start,
};

const WAIT: Duration = Duration::from_secs(20);

struct Fake {
    dir: tempfile::TempDir,
}

impl Fake {
    fn new(scenario: &[Value]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        write_scenario(&dir.path().join("scenario.jsonl"), scenario);
        std::fs::create_dir_all(dir.path().join("state")).expect("state dir");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn spec(&self, args: &[&str]) -> LaunchSpec {
        LaunchSpec {
            program: PathBuf::from(env!("CARGO_BIN_EXE_fake-claude")),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            env: vec![
                (
                    "FAKE_CLAUDE_SCENARIO".into(),
                    self.path("scenario.jsonl").into(),
                ),
                ("FAKE_CLAUDE_LOG".into(), self.path("log.jsonl").into()),
                ("FAKE_CLAUDE_STATE".into(), self.path("state").into()),
            ],
            env_remove: vec![],
            cwd: Some(self.dir.path().to_path_buf()),
            route: "claude".into(),
            fork: false,
        }
    }

    fn start(&self, chat: &str) -> (EngineHandle, UnboundedReceiver<EngineEvent>) {
        start(EngineConfig {
            spec: self.spec(&["--model", "m"]),
            chat: chat.into(),
            journal: Journal::open(&self.path("journal.db")).expect("journal"),
            resume: None,
        })
    }

    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.path("log.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Every argv the fake was started with, in order.
    fn argvs(&self) -> Vec<Vec<String>> {
        self.log()
            .iter()
            .filter_map(|v| v.get("argv").and_then(Value::as_array).cloned())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .collect()
    }

    fn stdin_lines(&self) -> Vec<Value> {
        self.log()
            .iter()
            .filter_map(|v| {
                v.get("stdin")
                    .and_then(Value::as_str)
                    .and_then(|s| serde_json::from_str(s).ok())
            })
            .collect()
    }

    fn echoed(&self) -> Vec<String> {
        self.log()
            .iter()
            .filter_map(|v| v.get("echoed").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }
}

fn write_scenario(path: &Path, steps: &[Value]) {
    let text: String = steps.iter().map(|s| format!("{s}\n")).collect();
    std::fs::write(path, text).expect("write scenario");
}

async fn next(rx: &mut UnboundedReceiver<EngineEvent>) -> EngineEvent {
    tokio::time::timeout(WAIT, rx.recv())
        .await
        .expect("event in time")
        .expect("engine alive")
}

async fn until<T>(
    rx: &mut UnboundedReceiver<EngineEvent>,
    mut f: impl FnMut(&EngineEvent) -> Option<T>,
) -> T {
    loop {
        let e = next(rx).await;
        if let Some(t) = f(&e) {
            return t;
        }
    }
}

fn result_line() -> Value {
    json!({"emit": {"type": "result", "subtype": "success", "session_id": "$SESSION", "usage": {"input_tokens": 1, "output_tokens": 1}}})
}

/// A line that is not UTF-8 ends neither stream: stdout goes on to the next line, and
/// stderr keeps its tail for the crash banner.
#[tokio::test]
async fn invalid_utf8_from_the_child_ends_neither_stream() {
    let fake = Fake::new(&[
        json!({"bad_utf8": "stderr"}),
        json!({"bad_utf8": "stdout"}),
        result_line(),
        json!({"sleep_ms": 100}),
        json!({"die": 3}),
    ]);
    let (h, mut rx) = fake.start("chat-u");
    let garbage = until(&mut rx, |e| match e {
        EngineEvent::Garbage(g) => Some(g.clone()),
        _ => None,
    })
    .await;
    assert_eq!(garbage, "\u{fffd} not utf8");
    until(&mut rx, |e| match e {
        EngineEvent::Line(l) => matches!(l.as_ref(), Inbound::Result(_)).then_some(()),
        _ => None,
    })
    .await;
    let tail = until(&mut rx, |e| match e {
        EngineEvent::Restarting { stderr_tail, .. } | EngineEvent::Dead { stderr_tail } => {
            Some(stderr_tail.clone())
        }
        _ => None,
    })
    .await;
    assert!(tail.contains("\u{fffd} not utf8"), "{tail:?}");
    h.shutdown();
}

#[tokio::test]
async fn starts_headless_initializes_and_streams_a_turn() {
    let fake = Fake::new(&[
        json!({"expect": "control:initialize", "reply": {"commands": [{"name": "compact", "description": "d", "builtin": true}], "models": [{"value": "default", "displayName": "Default"}], "current_permission_mode": "default"}}),
        json!({"expect": "user", "echo": true}),
        json!({"stream_text": {"text": "hello there", "chunk": 3}}),
        result_line(),
    ]);
    let (h, mut rx) = fake.start("chat-a");
    let info = until(&mut rx, |e| match e {
        EngineEvent::Ready(i) => Some(i.clone()),
        _ => None,
    })
    .await;
    assert_eq!(info.commands[0].name, "compact");
    h.send_user(vec![out::text("hi")], "hi");
    let mut text = String::new();
    until(&mut rx, |e| {
        if let EngineEvent::Line(l) = e {
            if let Inbound::StreamEvent(s) = l.as_ref()
                && let turbid_engine::protocol::StreamEvent::TextDelta { text: t, .. } = &s.event
            {
                text.push_str(t);
            }
            if matches!(l.as_ref(), Inbound::Result(_)) {
                return Some(());
            }
        }
        None
    })
    .await;
    assert_eq!(text, "hello there");
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;

    let argv = &fake.argvs()[0];
    for flag in HEADLESS_ARGS {
        assert!(argv.iter().any(|a| a == flag), "missing {flag} in {argv:?}");
    }
    assert!(argv.windows(2).any(|w| w[0] == "--model" && w[1] == "m"));
    assert!(!argv.iter().any(|a| a == "--resume"));
    let j = Journal::open(&fake.path("journal.db")).expect("journal");
    assert!(
        j.unacked("chat-a").expect("unacked").is_empty(),
        "the echo acknowledged it"
    );
    assert_eq!(j.prompts(10).expect("prompts")[0].text, "hi");
}

#[tokio::test]
async fn permission_requests_reach_the_host_and_answers_reach_claude() {
    let fake = Fake::new(&[
        json!({"expect": "user", "echo": true}),
        json!({"emit": {"type": "control_request", "request_id": "perm-1", "request": {"subtype": "can_use_tool", "tool_name": "Write", "input": {"file_path": "a.txt", "content": "x"}, "permission_suggestions": [{"type": "setMode", "mode": "acceptEdits", "destination": "session"}], "tool_use_id": "toolu_1"}}}),
        json!({"expect": "control_response"}),
        json!({"emit": {"type": "control_request", "request_id": "hook-1", "request": {"subtype": "hook_callback", "callback_id": "x"}}}),
        result_line(),
    ]);
    let (h, mut rx) = fake.start("chat-p");
    h.send_user(vec![out::text("write it")], "write it");
    let (id, ask) = until(&mut rx, |e| match e {
        EngineEvent::Line(l) => match l.as_ref() {
            Inbound::ControlRequest(r) => match &r.request {
                ControlIn::CanUseTool(c) => Some((r.request_id.clone(), c.clone())),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    })
    .await;
    assert_eq!(ask.tool_name, "Write");
    h.answer_permission(
        &id,
        PermissionAnswer::Allow {
            updated_input: ask.input.clone(),
            remember: ask.permission_suggestions.clone(),
        },
    );
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Line(l) if matches!(l.as_ref(), Inbound::Result(_))).then_some(())
    })
    .await;
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;

    let stdin = fake.stdin_lines();
    let answer = stdin
        .iter()
        .find(|v| v["type"] == "control_response" && v["response"]["request_id"] == "perm-1")
        .expect("permission answer written");
    assert_eq!(answer["response"]["response"]["behavior"], "allow");
    assert_eq!(
        answer["response"]["response"]["updatedPermissions"][0]["mode"],
        "acceptEdits"
    );
    let hook = stdin
        .iter()
        .find(|v| v["type"] == "control_response" && v["response"]["request_id"] == "hook-1")
        .expect("unhandled request answered");
    assert_eq!(hook["response"]["subtype"], "error");
}

#[tokio::test]
async fn control_requests_resolve_with_claudes_answer() {
    let fake =
        Fake::new(&[json!({"expect": "control:set_permission_mode", "reply": {"mode": "plan"}})]);
    let (h, mut rx) = fake.start("chat-c");
    let answer = tokio::time::timeout(
        WAIT,
        h.request(ControlOut::SetPermissionMode {
            mode: "plan".into(),
        }),
    )
    .await
    .expect("in time")
    .expect("answered");
    assert_eq!(answer.expect("success")["mode"], "plan");
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;
}

/// A deterministic stand-in for random numbers, so the kill points are the same on every run.
fn lcg(seed: &mut u64) -> u64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *seed >> 33
}

#[tokio::test]
async fn twenty_kill_points_lose_and_duplicate_nothing() {
    const MESSAGES: usize = 4;
    // One cycle per message: receive, (maybe die), echo, (maybe die), stream, result.
    let mut seed = 0x7u64;
    for run in 0..20 {
        let message = (lcg(&mut seed) as usize) % MESSAGES;
        let before_echo = lcg(&mut seed).is_multiple_of(2);
        let mut steps = Vec::new();
        for m in 0..MESSAGES {
            steps.push(json!({"expect": "user"}));
            if m == message && before_echo {
                steps.push(json!({"die_once": {"code": 9, "key": format!("k{run}")}}));
            }
            steps.push(json!({"echo_last": true}));
            if m == message && !before_echo {
                steps.push(json!({"die_once": {"code": 9, "key": format!("k{run}")}}));
            }
            steps.push(json!({"stream_text": {"text": "ok", "chunk": 1}}));
            steps.push(result_line());
        }
        let fake = Fake::new(&steps);
        let (h, mut rx) = fake.start("chat-k");
        let mut sent = Vec::new();
        for i in 0..MESSAGES {
            let uuid = h.send_user(vec![out::text(&format!("m{i}"))], &format!("m{i}"));
            sent.push(uuid.clone());
            // This message's turn ends with a result, or with a restart after Claude Code had
            // already taken it (that turn is lost, as it would be in Claude Code); a message
            // it never took is re-sent and ends with a result.
            until(&mut rx, |e| match e {
                EngineEvent::Line(l) if matches!(l.as_ref(), Inbound::Result(_)) => Some(()),
                EngineEvent::Spawned { resumed: Some(_) } if fake.echoed().contains(&uuid) => {
                    Some(())
                }
                _ => None,
            })
            .await;
        }
        h.shutdown();
        until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;

        let echoed = fake.echoed();
        for uuid in &sent {
            let n = echoed.iter().filter(|e| *e == uuid).count();
            assert_eq!(
                n, 1,
                "run {run}: {uuid} echoed {n} times (message {message}, before_echo {before_echo})"
            );
        }
        let argvs = fake.argvs();
        assert_eq!(argvs.len(), 2, "run {run}: one restart");
        assert!(
            argvs[1]
                .windows(2)
                .any(|w| w[0] == "--resume" && w[1] == "fake-session-1"),
            "run {run}: restart resumes the session: {:?}",
            argvs[1]
        );
    }
}

#[tokio::test]
async fn gives_up_after_three_failed_restarts() {
    let fake = Fake::new(&[json!({"die": 2})]);
    let (_h, mut rx) = fake.start("chat-d");
    let mut restarts = 0;
    until(&mut rx, |e| match e {
        EngineEvent::Restarting { .. } => {
            restarts += 1;
            None
        }
        EngineEvent::Dead { .. } => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(restarts, 3);
    assert_eq!(fake.argvs().len(), 4);
}

#[tokio::test]
async fn restarts_wait_200ms_then_1s_then_5s() {
    let fake = Fake::new(&[json!({"die": 2})]);
    let (_h, mut rx) = fake.start("chat-w");
    let mut waits = Vec::new();
    until(&mut rx, |e| match e {
        EngineEvent::Restarting { wait, .. } => {
            waits.push(*wait);
            None
        }
        EngineEvent::Dead { .. } => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        waits,
        [
            Duration::from_millis(200),
            Duration::from_secs(1),
            Duration::from_secs(5)
        ]
    );
}

#[tokio::test]
async fn shutdown_does_not_wait_out_the_backoff() {
    let fake = Fake::new(&[json!({"die": 2})]);
    let (h, mut rx) = fake.start("chat-s");
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Restarting { attempt: 3, .. }).then_some(())
    })
    .await;
    let t = std::time::Instant::now();
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;
    // The third wait is 5 s; a busy CI machine takes over 1 s without any wait.
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
}

#[tokio::test]
async fn a_finished_turn_resets_the_restart_count() {
    // Every run answers one message, then dies once: four crashes, none in a row.
    let mut steps = vec![
        json!({"expect": "user"}),
        json!({"echo_last": true}),
        result_line(),
    ];
    for k in 1..=4 {
        steps.push(json!({"die_once": {"code": 9, "key": format!("r{k}")}}));
    }
    let fake = Fake::new(&steps);
    let (h, mut rx) = fake.start("chat-r");
    for i in 0..5 {
        h.send_user(vec![out::text(&format!("m{i}"))], &format!("m{i}"));
        until(&mut rx, |e| match e {
            EngineEvent::Line(l) if matches!(l.as_ref(), Inbound::Result(_)) => Some(()),
            EngineEvent::Dead { .. } => panic!("gave up after crashes separated by turns"),
            _ => None,
        })
        .await;
    }
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;
    assert_eq!(fake.argvs().len(), 5);
}

#[tokio::test]
async fn a_dead_engine_comes_back_on_relaunch_with_what_was_kept() {
    let fake = Fake::new(&[json!({"die": 2})]);
    let (h, mut rx) = fake.start("chat-x");
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Dead { .. }).then_some(())
    })
    .await;
    let kept = h.send_user(vec![out::text("kept")], "kept");
    write_scenario(
        &fake.path("scenario.jsonl"),
        &[json!({"expect": "user", "echo": true}), result_line()],
    );
    h.relaunch(fake.spec(&["--model", "m"]), None, "chat-x");
    until(&mut rx, |e| match e {
        EngineEvent::Line(l) if matches!(l.as_ref(), Inbound::Result(_)) => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(fake.echoed(), vec![kept]);
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;
}

#[tokio::test]
async fn relaunch_into_the_same_chat_sends_nothing_twice() {
    // The child takes and echoes the message; the relaunch comes before the echo is read.
    let fake = Fake::new(&[json!({"expect": "user", "echo": true})]);
    let (h, mut rx) = fake.start("c");
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Ready(_)).then_some(())
    })
    .await;
    let uuid = h.send_user(vec![out::text("once")], "once");
    h.relaunch(
        fake.spec(&["--model", "m"]),
        Some("fake-session-1".into()),
        "c",
    );
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Spawned { resumed: Some(_) }).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;
    let sent = fake
        .stdin_lines()
        .iter()
        .filter(|v| v["uuid"] == uuid.as_str())
        .count();
    assert_eq!(sent, 1, "message written {sent} times");
}

#[tokio::test]
async fn relaunch_into_a_new_chat_carries_nothing() {
    // The first child takes the message and never echoes it: it is pending in chat "local".
    let fake = Fake::new(&[json!({"expect": "user"}), json!({"sleep_ms": 60000})]);
    let (h, mut rx) = fake.start("local");
    let secret = h.send_user(vec![out::text("local only secret")], "local only secret");
    // Wait until the fake has logged the message.
    for _ in 0..200 {
        if fake
            .stdin_lines()
            .iter()
            .any(|v| v["uuid"] == secret.as_str())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    write_scenario(&fake.path("scenario.jsonl"), &[]);
    let mut spec = fake.spec(&["--model", "m"]);
    spec.route = "claude".into();
    h.relaunch(spec, None, "claude-fresh");
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Spawned { resumed: None }).then_some(())
    })
    .await;
    h.send_user(vec![out::text("hello claude")], "hello claude");
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;

    let argvs = fake.argvs();
    assert_eq!(argvs.len(), 2);
    assert!(!argvs[1].iter().any(|a| a == "--resume"), "{:?}", argvs[1]);
    // Everything the second child read comes after its argv line in the log.
    let log = fake.log();
    let second = log
        .iter()
        .rposition(|v| v.get("argv").is_some())
        .expect("second argv");
    let later: Vec<String> = log[second..]
        .iter()
        .filter_map(|v| v.get("stdin").and_then(Value::as_str).map(str::to_owned))
        .collect();
    assert!(later.iter().any(|l| l.contains("hello claude")));
    assert!(
        !later.iter().any(|l| l.contains("local only secret")),
        "{later:?}"
    );
}

#[tokio::test]
async fn a_fresh_relaunch_drops_any_resume_from_the_command_line() {
    // `turbid run -- --resume <local session>`, then a switch to Claude: no --resume survives.
    let fake = Fake::new(&[]);
    let (h, mut rx) = start(EngineConfig {
        spec: fake.spec(&["--model", "m", "--resume", "local-session", "-c"]),
        chat: "local".into(),
        journal: Journal::open(&fake.path("journal.db")).expect("journal"),
        resume: Some("local-session".into()),
    });
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Ready(_)).then_some(())
    })
    .await;
    h.relaunch(
        fake.spec(&["--model", "m", "--resume", "local-session", "-c"]),
        None,
        "claude-fresh",
    );
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Spawned { resumed: None }).then_some(())
    })
    .await;
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;
    let argvs = fake.argvs();
    assert_eq!(argvs.len(), 2);
    assert!(
        argvs[0]
            .windows(2)
            .any(|w| w == ["--resume", "local-session"])
    );
    for flag in ["--resume", "-c", "--continue", "local-session"] {
        assert!(
            !argvs[1].iter().any(|a| a == flag),
            "{flag} in {:?}",
            argvs[1]
        );
    }
}

/// What the old child wrote after the relaunch was asked for still arrives, but always before
/// `Switched`, and the new child's events always after it.
#[tokio::test]
async fn a_relaunch_marks_where_the_old_childs_lines_end() {
    let fake = Fake::new(&[
        json!({"expect": "control:initialize", "reply": {}}),
        json!({"expect": "user"}),
        json!({"sleep_ms": 400}),
        json!({"echo_last": true}),
        json!({"stream_text": {"text": "OLD ANSWER", "chunk": 50}}),
        result_line(),
        json!({"sleep_ms": 60000}),
    ]);
    let (h, mut rx) = fake.start("old");
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Ready(_)).then_some(())
    })
    .await;
    let old = h.send_user(vec![out::text("old prompt")], "old prompt");
    tokio::time::sleep(Duration::from_millis(150)).await;
    write_scenario(
        &fake.path("scenario.jsonl"),
        &[json!({"expect": "control:initialize", "reply": {}})],
    );
    h.relaunch(fake.spec(&["--model", "m"]), None, "new");
    let mut before = Vec::new();
    loop {
        match next(&mut rx).await {
            EngineEvent::Switched => break,
            EngineEvent::Spawned { .. } | EngineEvent::Ready(_) => {
                panic!("the new child started before Switched")
            }
            e => before.push(e),
        }
    }
    assert!(
        before.iter().any(|e| matches!(e, EngineEvent::Line(l)
            if matches!(&**l, Inbound::User(u) if u.uuid.as_deref() == Some(old.as_str())))),
        "the old echo is drained before Switched"
    );
    assert!(
        before
            .iter()
            .any(|e| matches!(e, EngineEvent::Line(l) if matches!(&**l, Inbound::Result(_)))),
        "the old result is drained before Switched"
    );
    loop {
        match next(&mut rx).await {
            EngineEvent::Ready(_) => break,
            EngineEvent::Line(l) => {
                assert!(
                    !matches!(&*l, Inbound::User(_) | Inbound::Result(_)),
                    "nothing old after Switched: {l:?}"
                );
            }
            _ => {}
        }
    }
    h.shutdown();
}

/// A relaunch that arrives while the engine waits out a restart says `Switched` too.
#[tokio::test]
async fn a_relaunch_during_a_restart_wait_says_switched() {
    let fake = Fake::new(&[json!({"die": 2})]);
    let (h, mut rx) = fake.start("chat-b");
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Restarting { attempt: 3, .. }).then_some(())
    })
    .await;
    write_scenario(
        &fake.path("scenario.jsonl"),
        &[json!({"expect": "control:initialize", "reply": {}})],
    );
    h.relaunch(fake.spec(&["--model", "m"]), None, "chat-new");
    let switched_first = until(&mut rx, |e| match e {
        EngineEvent::Switched => Some(true),
        EngineEvent::Spawned { .. } | EngineEvent::Ready(_) => Some(false),
        _ => None,
    })
    .await;
    h.shutdown();
    assert!(switched_first, "the new child started with no Switched");
}

#[tokio::test]
async fn a_fork_passes_fork_session_until_the_new_session_is_known() {
    let fake = Fake::new(&[]);
    let (h, mut rx) = fake.start("c");
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Ready(_)).then_some(())
    })
    .await;
    // The forked child dies once after taking a message; its restart resumes, without forking
    // again.
    write_scenario(
        &fake.path("scenario.jsonl"),
        &[
            json!({"expect": "user"}),
            json!({"die_once": {"code": 9, "key": "fork"}}),
        ],
    );
    let mut spec = fake.spec(&["--model", "m"]);
    spec.fork = true;
    h.relaunch(spec, Some("fake-session-1".into()), "c");
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Ready(_)).then_some(())
    })
    .await;
    h.send_user(vec![out::text("after the fork")], "after the fork");
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Spawned { resumed: Some(_) }).then_some(())
    })
    .await;
    let mut argvs = fake.argvs();
    for _ in 0..200 {
        if argvs.len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        argvs = fake.argvs();
    }
    h.shutdown();
    until(&mut rx, |e| matches!(e, EngineEvent::Exited).then_some(())).await;
    assert!(
        !argvs[0].iter().any(|a| a == "--fork-session"),
        "{:?}",
        argvs[0]
    );
    assert!(
        argvs[1].iter().any(|a| a == "--fork-session")
            && argvs[1]
                .windows(2)
                .any(|w| w[0] == "--resume" && w[1] == "fake-session-1"),
        "{:?}",
        argvs[1]
    );
    assert_eq!(argvs.len(), 3, "{argvs:?}");
    assert!(
        !argvs[2].iter().any(|a| a == "--fork-session"),
        "{:?}",
        argvs[2]
    );
}

/// A message taken back before Claude Code started on it is not sent again after a crash; one
/// it already took is.
#[tokio::test]
async fn a_message_taken_back_is_never_sent_again() {
    let fake = Fake::new(&[
        json!({"expect": "user"}),
        json!({"expect": "user"}),
        json!({"expect": "control:cancel_async_message", "reply": {"cancelled": true}}),
        json!({"expect": "control:cancel_async_message", "reply": {"cancelled": false}}),
        // Its session is known, so the restart resumes it with the other scenario.
        json!({"emit": {"type": "system", "subtype": "init", "session_id": "$SESSION"}}),
        json!({"die": 1}),
    ]);
    write_scenario(
        &fake.path("resumed.jsonl"),
        &[json!({"expect": "user", "echo": true}), result_line()],
    );
    let mut spec = fake.spec(&[]);
    spec.env.push((
        "FAKE_CLAUDE_SCENARIO_RESUME".into(),
        fake.path("resumed.jsonl").into(),
    ));
    let (h, mut rx) = start(EngineConfig {
        spec,
        chat: "chat-w".into(),
        journal: Journal::open(&fake.path("journal.db")).unwrap(),
        resume: None,
    });
    let kept = h.send_user(vec![out::text("kept")], "kept");
    h.send_user_as("back", vec![out::text("back")], "back");
    let taken = h.withdraw("back").await.unwrap().unwrap();
    assert_eq!(taken["cancelled"], true);
    let taken = h.withdraw(&kept).await.unwrap().unwrap();
    assert_eq!(taken["cancelled"], false);
    until(&mut rx, |e| match e {
        EngineEvent::Line(l) => matches!(**l, Inbound::Result(_)).then_some(()),
        _ => None,
    })
    .await;
    let sent: Vec<String> = fake
        .stdin_lines()
        .iter()
        .filter(|l| l["type"] == "user")
        .map(|l| {
            l["message"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(sent, ["kept", "back", "kept"]);
    assert_eq!(fake.echoed(), [kept]);
    let ask = fake
        .stdin_lines()
        .into_iter()
        .find(|l| l["request"]["subtype"] == "cancel_async_message")
        .unwrap();
    assert_eq!(ask["request"]["message_uuid"], "back");
    h.shutdown();
}

/// With nothing running, the journal alone decides.
#[tokio::test]
async fn a_message_kept_for_a_dead_child_can_be_taken_back() {
    let fake = Fake::new(&[]);
    let mut spec = fake.spec(&[]);
    spec.program = fake.path("missing");
    let (h, mut rx) = start(EngineConfig {
        spec,
        chat: "chat-d".into(),
        journal: Journal::open(&fake.path("journal.db")).unwrap(),
        resume: None,
    });
    until(&mut rx, |e| {
        matches!(e, EngineEvent::Dead { .. }).then_some(())
    })
    .await;
    let id = h.send_user(vec![out::text("x")], "x");
    assert_eq!(h.withdraw(&id).await.unwrap().unwrap()["cancelled"], true);
    assert_eq!(h.withdraw(&id).await.unwrap().unwrap()["cancelled"], false);
    let j = Journal::open(&fake.path("journal.db")).unwrap();
    assert!(j.unacked("chat-d").unwrap().is_empty());
    h.shutdown();
}
