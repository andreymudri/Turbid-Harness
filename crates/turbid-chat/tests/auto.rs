//! Auto mode in the chat, fed the lines Claude Code 2.1.358 was seen to send.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use std::num::NonZeroU32;
use turbid_chat::state::{Auto, AutoOptions, ChatState, Effect, Msg, update};
use turbid_core::config::AutoConfig;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::{ControlOut, Inbound, PermissionAnswer};
use turbid_tui::theme::ChatTheme;

const HOUR: u64 = 3_600_000;

fn options() -> AutoOptions {
    AutoOptions {
        worktree: "wt".into(),
        branch: "turbid/x".into(),
        base: "abc".into(),
        limits: AutoConfig {
            max_denials: NonZeroU32::new(5).unwrap(),
            ..AutoConfig::default()
        },
        reports: "reports".into(),
    }
}

fn line(s: &mut ChatState, v: Value) -> Vec<Effect> {
    update(
        s,
        Msg::Engine(EngineEvent::Line(Box::new(Inbound::from_value(v)))),
    )
}

fn attach(s: &mut ChatState, route: &str) -> Vec<Effect> {
    let mut fx = update(
        s,
        Msg::Attached {
            route: route.into(),
            notes: vec![],
        },
    );
    fx.extend(update(s, Msg::Engine(EngineEvent::Switched)));
    fx.extend(update(s, Msg::Engine(EngineEvent::Ready(Box::default()))));
    fx
}

/// An idle Claude session in a worktree, in the default mode.
fn idle() -> ChatState {
    let mut s = ChatState::new(ChatTheme::plain(), "claude");
    s.routes = vec!["claude".into(), "local:qwen".into()];
    s.auto = Auto::new(Ok(options()));
    attach(&mut s, "claude");
    s
}

fn key(s: &mut ChatState, code: KeyCode) -> Vec<Effect> {
    update(s, Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}

fn say(s: &mut ChatState, text: &str) -> Vec<Effect> {
    for c in text.chars() {
        key(s, KeyCode::Char(c));
    }
    key(s, KeyCode::Enter)
}

/// A session at work in auto mode.
fn running() -> ChatState {
    let mut s = idle();
    say(&mut s, "/permissions auto");
    say(&mut s, "do it");
    attach(&mut s, "claude");
    line(
        &mut s,
        json!({"type": "system", "subtype": "init", "permissionMode": "auto", "model": "m"}),
    );
    assert!(s.auto.active() && s.busy);
    s
}

fn call(s: &mut ChatState, id: &str, tool: &str, input: Value) {
    line(
        s,
        json!({"type": "assistant", "message": {"id": id, "content": [
            {"type": "tool_use", "id": id, "name": tool, "input": input}]}}),
    );
}

fn result(s: &mut ChatState, id: &str, text: &str, is_error: bool) -> Vec<Effect> {
    line(
        s,
        json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": id, "content": text, "is_error": is_error}]}}),
    )
}

fn bash(s: &mut ChatState, id: &str) {
    call(s, id, "Bash", json!({"command": format!("cmd-{id}")}));
}

/// A denial by the classifier: the event, then the call's result.
fn classifier(s: &mut ChatState, id: &str) -> Vec<Effect> {
    bash(s, id);
    let mut fx = line(
        s,
        json!({"type": "system", "subtype": "permission_denied", "tool_name": "Bash",
            "tool_use_id": id, "decision_reason_type": "classifier", "message": "denied"}),
    );
    fx.extend(result(s, id, "Permission for this action was denied", true));
    fx
}

fn hook(s: &mut ChatState, id: &str) -> Vec<Effect> {
    bash(s, id);
    let text = "PreToolUse:Bash hook error: Turbid auto mode: pushes to a remote. Nobody is here.";
    result(s, id, text, true)
}

fn ask(s: &mut ChatState, id: &str, tool: &str) -> Vec<Effect> {
    call(s, id, tool, json!({"command": "x"}));
    line(
        s,
        json!({"type": "control_request", "request_id": format!("r-{id}"), "request": {
            "subtype": "can_use_tool", "tool_name": tool, "tool_use_id": id,
            "input": {"command": "x"}}}),
    )
}

fn end(s: &mut ChatState) -> Vec<Effect> {
    line(
        s,
        json!({"type": "result", "subtype": "success", "is_error": false, "result": "x"}),
    )
}

fn interrupts(fx: &[Effect]) -> bool {
    fx.contains(&Effect::Control(ControlOut::Interrupt))
}

fn report(fx: &[Effect]) -> Option<String> {
    fx.iter().find_map(|e| match e {
        Effect::AutoReport { markdown, .. } => Some(markdown.clone()),
        _ => None,
    })
}

fn relaunch(fx: &[Effect]) -> Option<(bool, bool)> {
    fx.iter().find_map(|e| match e {
        Effect::Relaunch { request, new_chat } => Some((request.auto, *new_chat)),
        _ => None,
    })
}

fn sent(fx: &[Effect]) -> usize {
    fx.iter().filter(|e| matches!(e, Effect::Send(_))).count()
}

#[test]
fn it_exists_only_in_a_worktree_with_claude() {
    let mut s = idle();
    s.auto = Auto::new(Err("Auto mode works only in a worktree".into()));
    for _ in 0..4 {
        key(&mut s, KeyCode::BackTab);
        assert_ne!(s.status.permission_mode, "auto");
    }
    say(&mut s, "/permissions auto");
    assert!(!s.auto.wanted);
    assert_ne!(s.status.permission_mode, "auto");

    let mut s = idle();
    attach(&mut s, "local:qwen");
    say(&mut s, "/permissions auto");
    assert!(!s.auto.wanted);
}

#[test]
fn the_next_message_restarts_claude_in_it_and_only_then_goes_out() {
    let mut s = idle();
    let mut seen = vec![];
    for _ in 0..4 {
        let fx = key(&mut s, KeyCode::BackTab);
        assert!(relaunch(&fx).is_none());
        seen.push(s.status.permission_mode.clone());
    }
    assert_eq!(seen, ["acceptEdits", "plan", "auto", "default"]);
    say(&mut s, "/permissions auto");
    let fx = say(&mut s, "do it");
    assert_eq!(relaunch(&fx), Some((true, false)));
    assert_eq!(sent(&fx), 0);
    assert!(!s.auto.active());
    assert_eq!(sent(&attach(&mut s, "claude")), 1);
    assert!(s.auto.active());
    assert_eq!(s.status.permission_mode, "auto");

    // The mode stays for the next message, with no restart.
    end(&mut s);
    let fx = say(&mut s, "more");
    assert_eq!((relaunch(&fx), sent(&fx)), (None, 1));

    // Left, the next message restarts Claude Code without its rules.
    end(&mut s);
    say(&mut s, "/permissions default");
    let fx = say(&mut s, "hello");
    assert_eq!(relaunch(&fx), Some((false, false)));
    attach(&mut s, "claude");
    assert!(!s.auto.on);
}

#[test]
fn a_failed_start_goes_back_to_the_old_mode() {
    let mut s = idle();
    say(&mut s, "/permissions acceptEdits");
    say(&mut s, "/permissions auto");
    say(&mut s, "do it");
    let fx = update(&mut s, Msg::AttachFailed("the check does not work".into()));
    assert_eq!(sent(&fx), 0);
    assert!(!s.auto.wanted && !s.auto.on);
    assert_eq!(s.status.permission_mode, "acceptEdits");
}

/// What a model without auto mode does: `init` says auto, then a status says default.
#[test]
fn a_model_without_auto_mode_is_stopped() {
    let mut s = running();
    let fx = line(
        &mut s,
        json!({"type": "system", "subtype": "status", "status": null, "permissionMode": "default"}),
    );
    assert!(interrupts(&fx));
    assert!(!s.auto.wanted);
    assert_eq!(s.status.permission_mode, "default");
    // The user is asked again, as in any session.
    ask(&mut s, "a", "Bash");
    assert_eq!(s.prompts.len(), 1);
    assert!(report(&end(&mut s)).unwrap().contains("left auto mode"));
}

#[test]
fn prompts_are_denied_and_questions_are_not_denials() {
    let mut s = running();
    let answer = |fx: &[Effect]| {
        fx.iter()
            .find_map(|e| match e {
                Effect::Permission {
                    answer: PermissionAnswer::Deny { message, interrupt },
                    ..
                } => Some((message.clone(), *interrupt)),
                _ => None,
            })
            .unwrap()
    };
    for i in 0..4 {
        let id = format!("q{i}");
        let fx = ask(&mut s, &id, "AskUserQuestion");
        let (message, interrupt) = answer(&fx);
        assert!(message.contains("safest option") && !interrupt);
        assert!(!interrupts(&fx));
        result(&mut s, &id, &message, true);
    }
    let fx = ask(&mut s, "p", "Bash");
    assert!(answer(&fx).0.contains("Nobody is here to allow this"));
    assert!(s.prompts.is_empty());
    let md = report(&end(&mut s)).unwrap();
    assert!(md.contains("Denied calls: 1"), "{md}");
}

#[test]
fn three_denials_in_a_row_stop_it_whoever_denied() {
    let mut s = running();
    assert!(!interrupts(&classifier(&mut s, "a")));
    assert!(!interrupts(&hook(&mut s, "b")));
    // A call that ran ends the streak; one the gates blocked, or that was put off, does not.
    bash(&mut s, "ok");
    result(&mut s, "ok", "exit code 1", true);
    classifier(&mut s, "c");
    bash(&mut s, "g");
    result(
        &mut s,
        "g",
        "PreToolUse:Edit hook error: out of scope",
        true,
    );
    bash(&mut s, "k");
    result(&mut s, "k", "[Tool call skipped: the turn paused]", true);
    assert!(!interrupts(&hook(&mut s, "d")));
    // Claude Code turns the third into a prompt.
    let fx = ask(&mut s, "e", "Bash");
    assert!(interrupts(&fx));
    // Once is enough.
    assert!(!interrupts(&classifier(&mut s, "f")));

    let fx = end(&mut s);
    let md = report(&fx).unwrap();
    assert!(md.contains("Ended: 3 calls in a row were denied"), "{md}");
    assert!(md.contains("Bash cmd-b: pushes to a remote"), "{md}");
    assert!(md.contains("Bash cmd-a: Claude Code's classifier"), "{md}");
    assert!(report(&end(&mut s)).is_none(), "one report per run");
}

#[test]
fn the_total_stops_it_too() {
    let mut s = running();
    for i in 0..5 {
        let fx = classifier(&mut s, &format!("d{i}"));
        assert_eq!(interrupts(&fx), i == 4, "{i}");
        let id = format!("ok{i}");
        bash(&mut s, &id);
        result(&mut s, &id, "", false);
    }
    assert!(
        report(&end(&mut s))
            .unwrap()
            .contains("5 calls were denied")
    );
}

#[test]
fn navigate_refusals_do_not_count() {
    let mut s = running();
    classifier(&mut s, "a");
    classifier(&mut s, "b");
    for i in 0..6 {
        let fx = ask(&mut s, &format!("n{i}"), "mcp__turbid__browse");
        assert!(!interrupts(&fx));
    }
    // Nor do they end a streak.
    assert!(interrupts(&classifier(&mut s, "c")));
}

#[test]
fn the_hours_count_from_the_last_message() {
    let mut s = running();
    assert!(!interrupts(&update(&mut s, Msg::Tick(7 * HOUR))));
    say(&mut s, "also this");
    assert!(!interrupts(&update(&mut s, Msg::Tick(14 * HOUR))));
    assert!(interrupts(&update(&mut s, Msg::Tick(15 * HOUR))));
    assert!(report(&end(&mut s)).unwrap().contains("limit of 8 h"));
    // The mode stays on for whoever comes back.
    assert!(s.auto.active());
}

#[test]
fn the_draft_pr_is_in_the_report() {
    let mut s = running();
    call(
        &mut s,
        "p",
        "mcp__turbid__open_draft_pr",
        json!({"title": "t"}),
    );
    let text = "Draft PR opened: https://h.example/pull/1\ngates: all checks pass";
    result(&mut s, "p", text, false);
    let md = report(&end(&mut s)).unwrap();
    assert!(md.contains("- Draft PR: https://h.example/pull/1"), "{md}");
    assert!(md.contains("gates: all checks pass"), "{md}");
    assert!(md.contains("Ended: Claude finished"), "{md}");
}

/// Claude Code ends an interrupted turn as an error, like one that failed.
#[test]
fn the_report_tells_an_interrupt_from_an_error() {
    let failed = |s: &mut ChatState, result: Value| {
        let end = json!({"type": "result", "subtype": "error_during_execution",
            "is_error": true, "result": result});
        report(&line(s, end)).unwrap()
    };
    let mut s = running();
    bash(&mut s, "a");
    assert!(interrupts(&key(&mut s, KeyCode::Esc)));
    let md = failed(&mut s, Value::Null);
    assert!(md.contains("- Ended: you stopped it\n"), "{md}");

    let mut s = running();
    let md = failed(&mut s, json!("API Error: 529 overloaded\nmore"));
    assert!(
        md.contains("- Ended: Claude ended with an error: API Error: 529 overloaded\n"),
        "{md}"
    );
    let mut s = running();
    let md = failed(&mut s, Value::Null);
    assert!(md.contains("- Ended: Claude ended with an error\n"), "{md}");

    // What stopped it first is the reason.
    let mut s = running();
    for id in ["a", "b", "c"] {
        classifier(&mut s, id);
    }
    key(&mut s, KeyCode::Esc);
    let md = failed(&mut s, Value::Null);
    assert!(md.contains("3 calls in a row were denied"), "{md}");
}

#[test]
fn a_merge_is_in_the_report() {
    for (text, is_error, want) in [
        (
            "PR merged into main: https://h.example/pull/1",
            false,
            "- Merged PR: https://h.example/pull/1",
        ),
        (
            "these checks did not pass on GitHub: ci",
            true,
            "- Draft PR:",
        ),
    ] {
        let mut s = running();
        call(&mut s, "m", "mcp__turbid__merge_pr", json!({}));
        result(&mut s, "m", text, is_error);
        let md = report(&end(&mut s)).unwrap();
        assert!(md.contains(want) && md.contains(text), "{md}");
    }
}

/// The first line of a script says nothing about why it was denied.
#[test]
fn the_report_names_the_denied_part_of_a_command() {
    let mut s = running();
    call(
        &mut s,
        "b",
        "Bash",
        json!({"command": "mkdir -p out\necho 'a; b' > out/x && git push -u origin x; ls"}),
    );
    let text = "Turbid auto mode: pushes to a remote; use the open_draft_pr tool. Nobody is here to allow it.";
    result(&mut s, "b", text, true);
    let md = report(&end(&mut s)).unwrap();
    assert!(
        md.contains("- Bash git push -u origin x: pushes to a remote"),
        "{md}"
    );
}

#[test]
fn the_issues_are_in_the_report() {
    let mut s = running();
    for (id, text, is_error) in [
        ("i1", "Issue created: https://h.example/issues/7", false),
        ("i2", "Issue created: https://h.example/issues/8", false),
        ("i3", "gh failed: see https://h.example/help", true),
    ] {
        call(
            &mut s,
            id,
            "mcp__turbid__create_issue",
            json!({"title": "t"}),
        );
        result(&mut s, id, text, is_error);
    }
    let md = report(&end(&mut s)).unwrap();
    assert!(md.contains("- https://h.example/issues/7\n"), "{md}");
    assert!(md.contains("- https://h.example/issues/8\n"), "{md}");
    assert!(!md.contains("h.example/help"), "{md}");
}

/// A gate's Stop hook sends Claude back to work after a message that ended the turn.
#[test]
fn the_report_keeps_every_closing_message_and_question() {
    let mut s = running();
    let mut text = |id: &str, t: &str| {
        line(
            &mut s,
            json!({"type": "assistant", "message": {"id": id, "content": [{"type": "text", "text": t}]}}),
        );
    };
    text("m1", "Done. I assumed the name is sub.");
    text("m2", "Let me look again.");
    call(&mut s, "m2", "Read", json!({"file_path": "a"}));
    result(&mut s, "m2", "x", false);
    line(
        &mut s,
        json!({"type": "assistant", "message": {"id": "m3", "content": [
            {"type": "text", "text": "Nothing to change; as reported above."}]}}),
    );
    line(
        &mut s,
        json!({"type": "control_request", "request_id": "q", "request": {
            "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "q",
            "input": {"questions": [{"question": "sub or minus?"}]}}}),
    );
    let md = report(&end(&mut s)).unwrap();
    assert!(md.contains("I assumed the name is sub."), "{md}");
    assert!(md.contains("as reported above"), "{md}");
    assert!(md.contains("- sub or minus?"), "{md}");
    assert!(!md.contains("Let me look again"), "{md}");
}

#[test]
fn a_restart_or_another_route_ends_it_with_a_report() {
    let mut s = running();
    let fx = say(&mut s, "/clear");
    assert_eq!(relaunch(&fx).map(|r| r.0), Some(false));
    assert!(report(&fx).is_some());
    assert!(!s.auto.wanted);
    assert_ne!(s.status.permission_mode, "auto");

    let mut s = running();
    let fx = say(&mut s, "/route local:qwen");
    assert_eq!(relaunch(&fx).map(|r| r.0), Some(false));
    assert!(report(&fx).is_some());
    assert!(!s.auto.wanted);
}
