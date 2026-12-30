//! What Turbid does itself where Claude Code's headless mode refuses: `/memory`, `/add-dir`,
//! `/export`, `/status`, `/hooks`, `!` commands, Ctrl+G and notifications.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use turbid_chat::parity::Memory;
use turbid_chat::state::{ChatState, Effect, Msg, NOTIFY_AFTER_MS, update};
use turbid_chat::transcript::Kind;
use turbid_chat::{RelaunchRequest, RouteChoice};
use turbid_engine::EngineEvent;
use turbid_engine::protocol::Inbound;
use turbid_tui::theme::ChatTheme;

fn key(code: KeyCode, m: KeyModifiers) -> Msg {
    Msg::Key(KeyEvent::new(code, m))
}

fn line(v: Value) -> Msg {
    Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v))))
}

fn on(route: &str) -> ChatState {
    let mut s = ChatState::new(ChatTheme::plain(), route);
    s.routes = vec!["claude".into(), "local:qwen".into()];
    attach(&mut s, route);
    update(
        &mut s,
        line(json!({"type": "system", "subtype": "init", "session_id": "sess-1", "model": "opus"})),
    );
    s
}

fn attach(s: &mut ChatState, route: &str) {
    update(
        s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
    update(s, Msg::Engine(EngineEvent::Switched));
    update(s, Msg::Engine(EngineEvent::Ready(Box::default())));
}

/// Type `text` and press Enter; the effects of the Enter.
fn enter(s: &mut ChatState, text: &str) -> Vec<Effect> {
    for c in text.chars() {
        update(s, key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    // Commands: a trailing space closes the menu so Enter submits exactly this.
    if text.starts_with('/') {
        update(s, key(KeyCode::Char(' '), KeyModifiers::NONE));
    }
    update(s, key(KeyCode::Enter, KeyModifiers::NONE))
}

fn sent_text(fx: &[Effect]) -> Option<String> {
    fx.iter().find_map(|e| match e {
        Effect::Send(o) => o.content[0]["text"].as_str().map(str::to_owned),
        _ => None,
    })
}

fn notices(s: &ChatState) -> String {
    s.transcript
        .blocks
        .iter()
        .filter_map(|b| match &b.kind {
            Kind::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn result(s: &mut ChatState) -> Vec<Effect> {
    update(
        s,
        line(
            json!({"type": "result", "subtype": "success", "duration_ms": 5, "total_cost_usd": 0.0, "usage": {"output_tokens": 1}}),
        ),
    )
}

#[test]
fn a_bang_command_runs_here_and_its_output_goes_with_the_next_message() {
    let mut s = on("claude");
    let fx = enter(&mut s, "!git status");
    let epoch = match fx.as_slice() {
        [Effect::RunShell { epoch, cmd }] => {
            assert_eq!(cmd, "git status");
            *epoch
        }
        other => panic!("one RunShell, got {other:?}"),
    };
    update(
        &mut s,
        Msg::ShellDone {
            epoch,
            cmd: "git status".into(),
            output: "On branch main\n".into(),
            code: Some(0),
        },
    );
    assert!(notices(&s).contains("On branch main"));
    let fx = enter(&mut s, "what changed?");
    let text = sent_text(&fx).expect("sent");
    assert!(
        text.starts_with(
            "<bash-input>git status</bash-input>\n<bash-stdout>On branch main\n</bash-stdout>"
        ),
        "{text}"
    );
    assert!(text.ends_with("what changed?"));
    // The transcript shows what the user typed, and the context went once.
    assert!(
        s.transcript
            .blocks
            .iter()
            .any(|b| matches!(&b.kind, Kind::User { text, .. } if text == "what changed?"))
    );
    result(&mut s);
    assert_eq!(sent_text(&enter(&mut s, "again")).unwrap(), "again");
}

#[test]
fn bang_output_from_a_local_conversation_never_goes_to_claude() {
    let mut s = on("local:qwen");
    let fx = enter(&mut s, "!cat notes.txt");
    let Effect::RunShell { epoch, .. } = fx[0].clone() else {
        panic!("RunShell")
    };
    // Output that arrived on the local route, then a switch to Claude.
    update(
        &mut s,
        Msg::ShellDone {
            epoch,
            cmd: "cat notes.txt".into(),
            output: "local secret".into(),
            code: Some(0),
        },
    );
    enter(&mut s, "/route claude");
    assert!(
        s.shell_context.is_empty(),
        "dropped with the old conversation"
    );
    attach(&mut s, "claude");
    assert!(!sent_text(&enter(&mut s, "hi")).unwrap().contains("secret"));
    // Output still running when the switch happened: it comes back too late and is dropped.
    let mut s = on("local:qwen");
    let fx = enter(&mut s, "!cat notes.txt");
    let Effect::RunShell { epoch, .. } = fx[0].clone() else {
        panic!("RunShell")
    };
    enter(&mut s, "/route claude");
    attach(&mut s, "claude");
    update(
        &mut s,
        Msg::ShellDone {
            epoch,
            cmd: "cat notes.txt".into(),
            output: "local secret".into(),
            code: Some(0),
        },
    );
    assert!(s.shell_context.is_empty());
    assert!(!sent_text(&enter(&mut s, "hi")).unwrap().contains("secret"));
}

#[test]
fn ctrl_g_edits_the_input_in_the_editor() {
    let mut s = on("claude");
    for c in "draft".chars() {
        update(&mut s, key(KeyCode::Char(c), KeyModifiers::NONE));
    }
    let fx = update(&mut s, key(KeyCode::Char('g'), KeyModifiers::CONTROL));
    assert_eq!(fx, vec![Effect::EditInput("draft".into())]);
    update(&mut s, Msg::Edited("a longer\nmessage".into()));
    assert_eq!(s.input.text(), "a longer\nmessage");
}

#[test]
fn memory_export_hooks_status_and_the_refused_ones() {
    let mut s = on("claude");
    assert_eq!(
        enter(&mut s, "/memory"),
        vec![Effect::EditMemory(Memory::Project)]
    );
    assert_eq!(
        enter(&mut s, "/memory user"),
        vec![Effect::EditMemory(Memory::User)]
    );
    assert!(enter(&mut s, "/memory team").is_empty());
    assert!(notices(&s).contains("Usage: /memory"));
    assert_eq!(enter(&mut s, "/hooks"), vec![Effect::LoadHooks]);

    enter(&mut s, "hello there");
    match enter(&mut s, "/export notes.md").as_slice() {
        [Effect::Export { path, markdown }] => {
            assert_eq!(path.as_deref(), Some("notes.md"));
            assert!(markdown.contains("hello there"), "{markdown}");
        }
        other => panic!("one Export, got {other:?}"),
    }

    assert!(enter(&mut s, "/status").is_empty());
    let n = notices(&s);
    assert!(
        n.contains("route claude") && n.contains("model opus") && n.contains("sess-1"),
        "{n}"
    );

    for c in ["vim", "terminal-setup", "bashes"] {
        let fx = enter(&mut s, &format!("/{c}"));
        assert!(fx.is_empty(), "/{c} is not sent to Claude Code: {fx:?}");
        assert!(notices(&s).contains(&format!("/{c}:")));
    }
    // The menu offers the new commands.
    let names: Vec<String> = turbid_chat::commands::entries(None)
        .into_iter()
        .map(|e| e.name)
        .collect();
    for c in ["memory", "add-dir", "export", "status", "hooks"] {
        assert!(names.iter().any(|n| n == c), "{c} in the menu");
    }
}

#[test]
fn add_dir_restarts_on_the_same_route_and_session_and_sticks() {
    let mut s = on("local:qwen");
    s.routes.push("local:llama".into());
    let fx = enter(&mut s, "/add-dir ../shared");
    let req = fx
        .iter()
        .find_map(|e| match e {
            Effect::Relaunch { request, new_chat } => {
                assert!(!new_chat, "same conversation");
                Some(request.clone())
            }
            _ => None,
        })
        .expect("a relaunch");
    assert_eq!(
        req,
        RelaunchRequest {
            route: RouteChoice::Local("qwen".into()),
            resume: Some("sess-1".into()),
            add_dirs: vec!["../shared".into()],
            fork: false,
            auto: false,
        }
    );
    attach(&mut s, "local:qwen");
    // The same folder twice is passed once.
    let fx = enter(&mut s, "/add-dir ../shared");
    assert_eq!(relaunch_of(&fx).add_dirs, vec!["../shared".to_owned()]);
    attach(&mut s, "local:qwen");
    // Another local route keeps it.
    let fx = enter(&mut s, "/route local:llama");
    assert_eq!(relaunch_of(&fx).add_dirs, vec!["../shared".to_owned()]);
    attach(&mut s, "local:llama");
    // Not while a switch is under way.
    enter(&mut s, "/route claude");
    let fx = enter(&mut s, "/add-dir other");
    assert!(fx.is_empty());
    assert!(notices(&s).contains("Wait until Claude Code is ready"));
}

fn relaunch_of(fx: &[Effect]) -> RelaunchRequest {
    fx.iter()
        .find_map(|e| match e {
            Effect::Relaunch { request, .. } => Some(request.clone()),
            _ => None,
        })
        .expect("a relaunch")
}

/// A folder typed in a local conversation is part of it: Claude never gets it (its path, nor
/// read access to it), whether by a switch, `/clear` or `/resume`.
#[test]
fn a_folder_added_on_a_local_route_never_reaches_claude() {
    let mut s = on("claude");
    enter(&mut s, "/add-dir ../team");
    attach(&mut s, "claude");
    enter(&mut s, "/route local:qwen");
    attach(&mut s, "local:qwen");
    let fx = enter(&mut s, "/add-dir ../private");
    assert_eq!(
        relaunch_of(&fx).add_dirs,
        vec!["../team".to_owned(), "../private".to_owned()]
    );
    attach(&mut s, "local:qwen");
    let fx = enter(&mut s, "/route claude");
    let req = relaunch_of(&fx);
    assert_eq!(req.add_dirs, vec!["../team".to_owned()]);
    assert_eq!(req.resume, None);
    assert!(notices(&s).contains("were not passed on: ../private"));
    assert!(!s.add_dirs.iter().any(|d| d == "../private"));
    // `/resume` of a Claude session from a local route: same.
    let mut s = on("local:qwen");
    enter(&mut s, "/add-dir ../private");
    attach(&mut s, "local:qwen");
    let fx = enter(&mut s, "/clear");
    assert_eq!(relaunch_of(&fx).add_dirs, vec!["../private".to_owned()]);
    attach(&mut s, "local:qwen");
    update(
        &mut s,
        Msg::Sessions(vec![turbid_chat::sessions::SessionInfo {
            id: "c1".into(),
            path: "/nowhere/c1.jsonl".into(),
            title: "claude one".into(),
            last: String::new(),
            modified: std::time::SystemTime::UNIX_EPOCH,
            custom_endpoint: false,
            route: turbid_chat::sessions::SessionRoute::Claude,
            name: None,
            unsent: None,
        }]),
    );
    let fx = update(
        &mut s,
        Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
    );
    let req = relaunch_of(&fx);
    assert_eq!(req.route, RouteChoice::Claude);
    assert!(req.add_dirs.is_empty(), "{req:?}");
}

#[test]
fn add_dir_waits_for_a_running_claude_code() {
    // Before the first launch is ready.
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    update(&mut s, Msg::Resize(100, 30));
    assert!(enter(&mut s, "/add-dir x").is_empty());
    // After the first launch failed.
    update(&mut s, Msg::AttachFailed("no claude".into()));
    assert!(enter(&mut s, "/add-dir x").is_empty());
    assert!(s.add_dirs.is_empty());
    // Attached, a switch prepared: the attached half alone does not let it through.
    let mut s = on("claude");
    enter(&mut s, "/route local:qwen");
    assert!(enter(&mut s, "/add-dir x").is_empty());
}

/// `!` output stays for the next message when the message itself could not go anywhere.
#[test]
fn bang_output_is_kept_when_the_message_is_not_sent() {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    update(&mut s, Msg::Resize(100, 30));
    update(&mut s, Msg::AttachFailed("claude not found".into()));
    let fx = enter(&mut s, "!echo hi");
    let Some(Effect::RunShell { epoch, cmd }) = fx.into_iter().next() else {
        panic!("a shell run")
    };
    update(
        &mut s,
        Msg::ShellDone {
            epoch,
            cmd,
            output: "hi\n".into(),
            code: Some(0),
        },
    );
    assert!(enter(&mut s, "explain").is_empty());
    assert_eq!(s.shell_context.len(), 1);
}

#[test]
fn a_turn_that_ends_while_the_user_is_away_notifies() {
    let notified = |fx: &[Effect]| fx.iter().any(|e| matches!(e, Effect::Notify(_)));
    // Focus lost: notify at the end of any turn, and for a permission request.
    let mut s = on("claude");
    update(&mut s, Msg::Focus(false));
    enter(&mut s, "go");
    assert!(notified(&result(&mut s)));
    let ask = update(
        &mut s,
        line(
            json!({"type": "control_request", "request_id": "r1", "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}}}),
        ),
    );
    assert!(notified(&ask));
    // Focus here: never.
    let mut s = on("claude");
    update(&mut s, Msg::Focus(true));
    update(&mut s, Msg::Tick(0));
    enter(&mut s, "go");
    update(&mut s, Msg::Tick(NOTIFY_AFTER_MS * 2));
    assert!(!notified(&result(&mut s)));
    // Focus never reported: only after a long turn.
    let mut s = on("claude");
    update(&mut s, Msg::Tick(1_000));
    enter(&mut s, "go");
    update(&mut s, Msg::Tick(2_000));
    assert!(!notified(&result(&mut s)));
    enter(&mut s, "go again");
    update(&mut s, Msg::Tick(2_000 + NOTIFY_AFTER_MS + 1));
    assert!(notified(&result(&mut s)));
}

/// A `!` command that outlives its time is stopped with everything it started: nothing it put
/// in the background keeps running after the chat said "stopped".
#[tokio::test]
async fn a_bang_command_past_its_time_is_stopped_with_its_children() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("still-running");
    let cmd = format!(
        "(sleep 2; touch '{}') & echo started; sleep 30",
        marker.display()
    );
    let t = std::time::Instant::now();
    let (out, code) =
        turbid_chat::run::run_shell(&cmd, dir.path(), std::time::Duration::from_millis(700)).await;
    assert_eq!(code, Some(124), "{out}");
    assert!(t.elapsed() < std::time::Duration::from_secs(5));
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    assert!(!marker.exists(), "a child of the ! command survived it");
    // An ordinary command: output and code.
    let (out, code) = turbid_chat::run::run_shell(
        "echo hi; echo err >&2; exit 3",
        dir.path(),
        std::time::Duration::from_secs(5),
    )
    .await;
    assert_eq!((out.as_str(), code), ("hi\nerr\n", Some(3)));
}

/// A `!` command with huge output finishes, and only a bounded part of its output is kept.
#[tokio::test]
async fn a_bang_command_with_huge_output_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let (out, code) = turbid_chat::run::run_shell(
        "yes | head -c 50000000; yes e | head -c 5000000 >&2",
        dir.path(),
        std::time::Duration::from_secs(60),
    )
    .await;
    assert_eq!(code, Some(0), "{}", &out[out.len().saturating_sub(200)..]);
    assert!(
        out.len() <= 2 * turbid_chat::parity::SHELL_MAX + 200,
        "{}",
        out.len()
    );
    assert!(
        out.contains("output cut at 30 KB"),
        "{}",
        &out[out.len() - 200..]
    );
}

/// The window reported for a model: matched to the chat's model by name or prefix, kept when a
/// result reports none, forgotten when the model changes.
#[test]
fn the_reported_context_window_follows_the_model() {
    let mut s = on("claude");
    update(
        &mut s,
        line(
            json!({"type": "system", "subtype": "init", "session_id": "sess-1", "model": "claude-opus-5-5[1m]"}),
        ),
    );
    enter(&mut s, "go");
    update(
        &mut s,
        line(
            json!({"type": "result", "subtype": "success", "duration_ms": 5, "usage": {"output_tokens": 1},
                    "modelUsage": {"claude-haiku-5-5": {"contextWindow": 200000}, "claude-opus-5-5": {"contextWindow": 1000000}}}),
        ),
    );
    assert_eq!(s.status.context_window, Some(1_000_000));
    enter(&mut s, "again");
    result(&mut s);
    assert_eq!(
        s.status.context_window,
        Some(1_000_000),
        "kept without modelUsage"
    );
    enter(&mut s, "/model sonnet");
    assert_eq!(
        s.status.context_window, None,
        "a new model forgets the old window"
    );
}

/// `/export` leaves the model's thinking out, as Claude Code's export does.
#[test]
fn an_export_leaves_thinking_out() {
    let mut s = on("claude");
    enter(&mut s, "go");
    update(
        &mut s,
        line(
            json!({"type": "assistant", "message": {"id": "m1", "role": "assistant", "model": "opus",
                    "content": [{"type": "thinking", "thinking": "PRIVATE-THOUGHT"}, {"type": "text", "text": "the answer"}]}}),
        ),
    );
    let md = turbid_chat::parity::export(&s.transcript);
    assert!(md.contains("the answer"), "{md}");
    assert!(!md.contains("PRIVATE-THOUGHT"), "{md}");
}

/// Local folders held back for a switch to Claude come back when that switch fails.
#[test]
fn local_folders_come_back_when_the_switch_to_claude_fails() {
    let mut s = on("local:qwen");
    enter(&mut s, "/add-dir ../private");
    attach(&mut s, "local:qwen");
    assert!(
        relaunch_of(&enter(&mut s, "/route claude"))
            .add_dirs
            .is_empty()
    );
    update(&mut s, Msg::AttachFailed("no claude".into()));
    assert_eq!(s.add_dirs, vec!["../private".to_owned()]);
    assert_eq!(
        relaunch_of(&enter(&mut s, "/clear")).add_dirs,
        vec!["../private".to_owned()]
    );
    attach(&mut s, "local:qwen");
    // Once on Claude they are gone, and stay out of later Claude launches.
    assert!(
        relaunch_of(&enter(&mut s, "/route claude"))
            .add_dirs
            .is_empty()
    );
    attach(&mut s, "claude");
    assert!(relaunch_of(&enter(&mut s, "/clear")).add_dirs.is_empty());
}

/// `/rewind` by name, as in Claude Code (its headless mode refuses it): the same picker as Esc
/// twice, and never sent to Claude Code.
#[test]
fn rewind_by_name_opens_the_rewind_picker() {
    let mut s = on("claude");
    assert!(enter(&mut s, "/rewind").is_empty());
    assert!(notices(&s).contains("Nothing to rewind to yet"));
    enter(&mut s, "first");
    update(
        &mut s,
        line(
            json!({"type": "user", "isReplay": true, "uuid": "u1", "message": {"role": "user", "content": "first"}}),
        ),
    );
    result(&mut s);
    let fx = enter(&mut s, "/rewind");
    assert!(sent_text(&fx).is_none(), "not sent to Claude Code");
    assert!(s.picker.is_some(), "the rewind picker is open");
}

fn answer(s: &mut ChatState, id: &str, text: &str) {
    update(
        s,
        line(
            json!({"type": "assistant", "message": {"id": id, "role": "assistant", "model": "opus",
                    "content": [{"type": "text", "text": text}]}}),
        ),
    );
    update(
        s,
        line(json!({"type": "result", "subtype": "success", "session_id": "sess-1"})),
    );
}

#[test]
fn copy_puts_an_answer_on_the_clipboard() {
    let mut s = on("claude");
    assert!(enter(&mut s, "/copy").is_empty());
    assert!(notices(&s).contains("Nothing to copy"), "{}", notices(&s));

    enter(&mut s, "first");
    answer(&mut s, "m1", "the **first** answer");
    enter(&mut s, "second");
    answer(&mut s, "m2", "the second answer");

    assert_eq!(
        enter(&mut s, "/copy"),
        vec![Effect::Copy("the second answer".into())]
    );
    assert!(notices(&s).contains("Copied"), "{}", notices(&s));
    assert_eq!(
        enter(&mut s, "/copy 2"),
        vec![Effect::Copy("the **first** answer".into())]
    );
    assert!(enter(&mut s, "/copy 3").is_empty());
    assert!(notices(&s).contains("Usage: /copy"), "{}", notices(&s));
    assert!(enter(&mut s, "/copy x").is_empty());

    let names: Vec<String> = turbid_chat::commands::entries(None)
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(names.contains(&"copy".to_owned()), "{names:?}");
}

#[test]
fn fork_resumes_the_session_into_a_new_one() {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    s.routes = vec!["claude".into()];
    attach(&mut s, "claude");
    assert!(enter(&mut s, "/fork").is_empty());
    assert!(
        notices(&s).contains("Nothing to fork yet"),
        "{}",
        notices(&s)
    );

    let mut s = on("claude");
    enter(&mut s, "first");
    answer(&mut s, "m1", "an answer");
    let fx = enter(&mut s, "/fork");
    let req = relaunch_of(&fx);
    assert!(req.fork, "{req:?}");
    assert_eq!(req.resume.as_deref(), Some("sess-1"));
    assert_eq!(req.route, RouteChoice::Claude);
    assert!(
        matches!(
            fx.as_slice(),
            [Effect::Relaunch {
                new_chat: false,
                ..
            }]
        ),
        "{fx:?}"
    );
    assert!(notices(&s).contains("Forked"), "{}", notices(&s));
    // The conversation stays on screen.
    assert!(
        s.transcript
            .blocks
            .iter()
            .any(|b| matches!(&b.kind, Kind::Assistant { text, .. } if text == "an answer"))
    );
}

#[test]
fn rename_names_the_session() {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    s.routes = vec!["claude".into()];
    attach(&mut s, "claude");
    assert!(enter(&mut s, "/rename later").is_empty());
    assert!(
        notices(&s).contains("Nothing to rename yet"),
        "{}",
        notices(&s)
    );

    let mut s = on("claude");
    assert!(enter(&mut s, "/rename").is_empty());
    assert!(notices(&s).contains("Usage: /rename"), "{}", notices(&s));
    assert_eq!(
        enter(&mut s, "/rename  auth refactor "),
        vec![Effect::Rename {
            session: "sess-1".into(),
            name: "auth refactor".into()
        }]
    );
    assert!(
        notices(&s).contains("Renamed to \"auth refactor\""),
        "{}",
        notices(&s)
    );
    enter(&mut s, "/status");
    assert!(notices(&s).contains("auth refactor"), "{}", notices(&s));
}

use turbid_chat::local::Purpose;

#[test]
fn review_asks_the_local_model_and_prefills_the_findings() {
    let mut s = on("claude");
    assert_eq!(
        enter(&mut s, "/review"),
        vec![Effect::Review {
            base: "HEAD".into()
        }]
    );
    assert!(
        notices(&s).contains("Reviewing the changes against HEAD"),
        "{}",
        notices(&s)
    );
    assert_eq!(
        enter(&mut s, "/review main"),
        vec![Effect::Review {
            base: "main".into()
        }]
    );

    update(
        &mut s,
        Msg::LocalAnswer {
            purpose: Purpose::Review,
            result: Ok("high src/a.rs:3 — unwrap on None — use ?".into()),
        },
    );
    assert!(
        notices(&s).contains("Local review:\nhigh src/a.rs:3"),
        "{}",
        notices(&s)
    );
    assert_eq!(
        s.input.text(),
        "Fix these review findings:\nhigh src/a.rs:3 — unwrap on None — use ?"
    );

    // Nothing found, or something typed already: the input is left alone.
    s.input.clear();
    update(
        &mut s,
        Msg::LocalAnswer {
            purpose: Purpose::Review,
            result: Ok("no findings".into()),
        },
    );
    assert_eq!(s.input.text(), "");
    update(
        &mut s,
        Msg::LocalAnswer {
            purpose: Purpose::Review,
            result: Err("Nothing to review: no changes against HEAD".into()),
        },
    );
    assert!(notices(&s).contains("Nothing to review"), "{}", notices(&s));
}

#[test]
fn recap_sums_up_the_session_on_the_local_model() {
    let mut s = on("claude");
    assert!(enter(&mut s, "/recap").is_empty());
    assert!(
        notices(&s).contains("Nothing to recap yet"),
        "{}",
        notices(&s)
    );

    enter(&mut s, "fix the login bug");
    answer(
        &mut s,
        "m1",
        "Found it in auth.rs; the token check was inverted.",
    );
    match enter(&mut s, "/recap").as_slice() {
        [
            Effect::AskLocal {
                purpose: Purpose::Recap,
                prompt,
                ..
            },
        ] => {
            assert!(prompt.contains("fix the login bug"), "{prompt}");
            assert!(prompt.contains("token check was inverted"), "{prompt}");
        }
        other => panic!("one AskLocal, got {other:?}"),
    }
    update(
        &mut s,
        Msg::LocalAnswer {
            purpose: Purpose::Recap,
            result: Ok("Fixing an inverted token check in auth.rs.".into()),
        },
    );
    assert!(
        notices(&s).contains("Recap: Fixing an inverted token check"),
        "{}",
        notices(&s)
    );
}

/// The daemon's prompt limit (the served window) shrinks the budget of `/btw` and
/// `/recap`; a configured `context` that is smaller still wins.
#[test]
fn the_local_budget_follows_the_daemons_limit() {
    let mut s = on("claude");
    for i in 0..40 {
        enter(&mut s, &format!("question {i} {}", "q".repeat(400)));
        answer(
            &mut s,
            &format!("m{i}"),
            &format!("answer {i} {}", "a".repeat(400)),
        );
    }
    let prompt = |fx: Vec<Effect>| match fx.as_slice() {
        [Effect::AskLocal { prompt, .. }] => prompt.clone(),
        other => panic!("one AskLocal, got {other:?}"),
    };
    let budget = turbid_chat::local::budget_chars(Some(4096));
    let unbounded = prompt(enter(&mut s, "/recap"));
    assert!(unbounded.len() > budget + 1000, "{}", unbounded.len());

    update(&mut s, Msg::LocalLimit(Some(4096)));
    assert_eq!(s.local_budget, budget);
    let recap = prompt(enter(&mut s, "/recap"));
    assert!(recap.len() < budget + 1000, "{}", recap.len());
    assert!(recap.contains("answer 39"), "the latest turns are kept");
    let btw = prompt(enter(&mut s, "/btw what changed?"));
    assert!(btw.len() < budget + 1000, "{}", btw.len());

    // A configured context smaller than the daemon's limit stays the bound.
    s.local_context = Some(2048);
    update(&mut s, Msg::LocalLimit(Some(4096)));
    assert_eq!(s.local_budget, turbid_chat::local::budget_chars(Some(2048)));
    // A configured context larger than what the server serves: the served limit wins.
    s.local_context = Some(65536);
    update(&mut s, Msg::LocalLimit(Some(4096)));
    assert_eq!(s.local_budget, turbid_chat::local::budget_chars(Some(4096)));
    s.local_context = Some(2048);
    // No answer from the daemon: the configured context, as before.
    update(&mut s, Msg::LocalLimit(None));
    assert_eq!(s.local_budget, turbid_chat::local::budget_chars(Some(2048)));
}

#[test]
fn coming_back_after_a_long_time_away_brings_a_recap_once() {
    let mut s = on("claude");
    s.recap_after_ms = 60_000;
    enter(&mut s, "fix the login bug");
    answer(&mut s, "m1", "Done.");
    let recap = |fx: &[Effect]| {
        fx.iter().any(|e| {
            matches!(
                e,
                Effect::AskLocal {
                    purpose: Purpose::Recap,
                    ..
                }
            )
        })
    };

    s.now_ms = 1_000;
    update(&mut s, Msg::Focus(false));
    s.now_ms = 30_000;
    assert!(!recap(&update(&mut s, Msg::Focus(true))), "a short break");

    update(&mut s, Msg::Focus(false));
    s.now_ms = 200_000;
    assert!(recap(&update(&mut s, Msg::Focus(true))));
    // Focus reported again without leaving: no second recap.
    assert!(!recap(&update(&mut s, Msg::Focus(true))));

    // Off.
    s.recap_after_ms = 0;
    update(&mut s, Msg::Focus(false));
    s.now_ms = 900_000;
    assert!(!recap(&update(&mut s, Msg::Focus(true))));
}

#[test]
fn btw_answers_in_a_box_that_esc_closes() {
    let mut s = on("claude");
    assert!(enter(&mut s, "/btw").is_empty());
    assert!(notices(&s).contains("Usage: /btw"), "{}", notices(&s));

    enter(&mut s, "fix the login bug");
    answer(&mut s, "m1", "Found it in auth.rs.");
    let blocks = s.transcript.blocks.len();
    match enter(&mut s, "/btw which file was it?").as_slice() {
        [
            Effect::AskLocal {
                purpose: Purpose::Btw,
                prompt,
                ..
            },
        ] => {
            assert!(prompt.contains("Found it in auth.rs."), "{prompt}");
            assert!(prompt.ends_with("Question: which file was it?"), "{prompt}");
        }
        other => panic!("one AskLocal, got {other:?}"),
    }
    let b = s.btw.as_ref().expect("the box is open");
    assert_eq!(b.question, "which file was it?");
    assert!(b.answer.is_none());
    update(
        &mut s,
        Msg::LocalAnswer {
            purpose: Purpose::Btw,
            result: Ok("auth.rs".into()),
        },
    );
    assert_eq!(
        s.btw.as_ref().and_then(|b| b.answer.clone()),
        Some(Ok("auth.rs".into()))
    );
    // Nothing went into the conversation.
    assert_eq!(s.transcript.blocks.len(), blocks);
    // Esc closes the box, and does nothing else.
    let fx = update(&mut s, key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(fx.is_empty(), "{fx:?}");
    assert!(s.btw.is_none());
    // An answer for a closed box is dropped.
    update(
        &mut s,
        Msg::LocalAnswer {
            purpose: Purpose::Btw,
            result: Ok("late".into()),
        },
    );
    assert!(s.btw.is_none());
}

#[test]
fn handoff_starts_a_new_session_on_the_same_route_with_a_summary() {
    let mut s = on("local:qwen");
    assert!(enter(&mut s, "/handoff").is_empty());
    assert!(
        notices(&s).contains("Nothing to hand off yet"),
        "{}",
        notices(&s)
    );

    enter(&mut s, "fix the login bug");
    answer(
        &mut s,
        "m1",
        "Half done: the check is fixed, tests are left.",
    );
    assert!(matches!(
        enter(&mut s, "/handoff").as_slice(),
        [Effect::AskLocal {
            purpose: Purpose::Handoff,
            ..
        }]
    ));
    let fx = update(
        &mut s,
        Msg::LocalAnswer {
            purpose: Purpose::Handoff,
            result: Ok("Goal: fix login. Left: tests.".into()),
        },
    );
    let req = relaunch_of(&fx);
    assert_eq!(req.route, RouteChoice::Local("qwen".into()));
    assert_eq!(req.resume, None);
    assert!(
        matches!(fx.as_slice(), [Effect::Relaunch { new_chat: true, .. }]),
        "{fx:?}"
    );
    assert_eq!(
        s.input.text(),
        "Continuing from an earlier session:\nGoal: fix login. Left: tests."
    );
    // The old conversation is gone from the screen.
    assert!(
        !s.transcript
            .blocks
            .iter()
            .any(|b| matches!(&b.kind, Kind::Assistant { text, .. } if text.contains("Half done")))
    );
}

use turbid_chat::panels::{DayRow, DiffView, FileDiff, Panel, StatsView};

fn file(path: &str) -> FileDiff {
    FileDiff {
        path: path.into(),
        added: 1,
        removed: 0,
        change: Some(turbid_chat::diff::Change {
            path: path.into(),
            hunks: vec![(String::new(), "x\n".repeat(80))],
            first_line: Some(1),
        }),
        note: None,
    }
}

#[test]
fn diff_and_stats_open_panels_that_esc_closes() {
    let mut s = on("claude");
    assert_eq!(enter(&mut s, "/diff"), vec![Effect::LoadDiff]);
    update(&mut s, Msg::Diff(Err("No changes against HEAD".into())));
    assert!(s.panel.is_none());
    assert!(
        notices(&s).contains("No changes against HEAD"),
        "{}",
        notices(&s)
    );

    update(&mut s, Msg::Diff(Ok(vec![file("a.rs"), file("b.rs")])));
    let sel = |s: &ChatState| match &s.panel {
        Some(Panel::Diff(DiffView { sel, scroll, .. })) => (*sel, *scroll),
        other => panic!("{other:?}"),
    };
    assert_eq!(sel(&s), (0, 0));
    update(&mut s, key(KeyCode::Down, KeyModifiers::NONE));
    update(&mut s, key(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(sel(&s), (1, 0));
    update(&mut s, key(KeyCode::PageDown, KeyModifiers::NONE));
    assert!(sel(&s).1 > 0);
    update(&mut s, key(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(sel(&s), (0, 0), "another file starts at its top");
    // Typing does not reach the input while a panel is open.
    update(&mut s, key(KeyCode::Char('x'), KeyModifiers::NONE));
    assert_eq!(s.input.text(), "");
    let fx = update(&mut s, key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(fx.is_empty() && s.panel.is_none(), "{fx:?}");

    assert_eq!(enter(&mut s, "/stats"), vec![Effect::LoadStats]);
    update(
        &mut s,
        Msg::Stats(StatsView {
            days: vec![DayRow {
                label: "12-15".into(),
                claude_in: 1000,
                claude_out: 200,
                local: None,
            }],
            note: "n".into(),
            gates: None,
            scroll: 0,
        }),
    );
    assert!(matches!(s.panel, Some(Panel::Stats(_))));
    update(&mut s, key(KeyCode::Char('q'), KeyModifiers::NONE));
    assert!(s.panel.is_none());
}

#[test]
fn a_handoff_answer_after_a_route_switch_is_dropped() {
    let mut s = on("local:qwen");
    enter(&mut s, "secret local work");
    answer(&mut s, "m1", "local answer");
    enter(&mut s, "/handoff");
    // Switch to Claude while the local model writes the note.
    update(&mut s, key(KeyCode::Char('t'), KeyModifiers::CONTROL));
    attach(&mut s, "claude");
    let fx = update(
        &mut s,
        Msg::LocalAnswer {
            purpose: Purpose::Handoff,
            result: Ok("SUMMARY OF LOCAL SECRET".into()),
        },
    );
    assert!(fx.is_empty(), "{fx:?}");
    assert_eq!(s.input.text(), "");
    assert!(
        notices(&s).contains("handoff note was dropped"),
        "{}",
        notices(&s)
    );
}
