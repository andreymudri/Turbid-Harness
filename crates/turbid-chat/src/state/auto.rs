//! Auto mode in the chat: nobody is there, so prompts are answered no at once, denials are
//! counted, and a run that reaches a limit is stopped and reported. What may run is judged
//! elsewhere: by `turbid hook auto-pre-tool` and by Claude Code's classifier.
//!
//! The rules a run needs (hooks, deny rules, the draft PR tool) are given to Claude Code when it
//! starts. So choosing the mode only marks it as wanted, and the next message restarts Claude
//! Code in it, in the same session.

use super::*;
use std::collections::HashSet;
use turbid_core::config::AutoConfig;

/// The mode's name in Claude Code.
pub const AUTO: &str = "auto";

/// Turbid's own denials start so (`turbid hook auto-pre-tool`).
const OWN_DENIAL: &str = "Turbid auto mode: ";
const HOUR_MS: u64 = 3_600_000;

const NOBODY: &str = "Nobody is here to allow this, so it is denied. Go on without it, or say in your last message what is left to do.";
const DECIDE: &str = "Nobody is here to answer. Take the safest option yourself, go on, and note the assumption in your last message.";

/// What a run needs to know of the worktree it works in.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoOptions {
    pub worktree: std::path::PathBuf,
    pub branch: String,
    /// The commit the worktree started from.
    pub base: String,
    pub limits: AutoConfig,
    /// The folder the reports go to, outside the repository.
    pub reports: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Auto {
    /// Why this chat has no auto mode, when it has none.
    pub support: Result<AutoOptions, String>,
    /// The user chose it.
    pub wanted: bool,
    /// The running Claude Code was started for it.
    pub on: bool,
    /// The launch being prepared is for it.
    launching: bool,
    /// The permission mode to go back to when that launch fails.
    before: String,
    run: Option<Run>,
}

/// From the user's message to the end of the turn.
#[derive(Debug, Clone, PartialEq)]
struct Run {
    began_ms: u64,
    /// The user's last message: the hours count from here.
    since_ms: u64,
    in_a_row: u32,
    total: u32,
    seen: HashSet<String>,
    denied: Vec<String>,
    /// Claude's questions, which nobody answered.
    questions: Vec<String>,
    /// The messages Claude ended on, with the id of each. A gate can send it back to work after
    /// one, so the last alone may only say "as reported above".
    said: Vec<(Option<String>, String)>,
    /// What `open_draft_pr` last answered.
    pr: Option<String>,
    /// What `merge_pr` last answered, and whether it merged.
    merge: Option<(String, bool)>,
    /// The links `create_issue` gave.
    issues: Vec<String>,
    /// Why Turbid stopped it.
    stopped: Option<String>,
}

impl Auto {
    pub fn new(support: Result<AutoOptions, String>) -> Self {
        Self {
            support,
            wanted: false,
            on: false,
            launching: false,
            before: "default".to_owned(),
            run: None,
        }
    }

    /// The first launch is already for auto mode (`turbid run --auto`).
    pub fn starting(support: Result<AutoOptions, String>) -> Self {
        Self {
            wanted: true,
            launching: true,
            ..Self::new(support)
        }
    }

    /// Nobody is there: prompts are answered and denials count.
    pub fn active(&self) -> bool {
        self.wanted && self.on
    }
}

fn idle(s: &ChatState) -> bool {
    s.attached && !s.busy && s.drafts.is_empty() && matches!(s.status.engine, EngineState::Ready)
}

/// Why auto mode cannot be chosen now.
pub(super) fn refusal(s: &ChatState) -> Option<String> {
    if let Err(why) = &s.auto.support {
        return Some(why.clone());
    }
    if maybe_local(s.target_route()) {
        return Some("Auto mode works only with Claude for now, not with a local model".to_owned());
    }
    if !idle(s) {
        return Some("Wait until Claude is idle, then turn auto mode on".to_owned());
    }
    None
}

/// The user chose auto mode, and [`refusal`] had nothing against it.
pub(super) fn choose(s: &mut ChatState, fx: &mut Vec<Effect>) {
    if !s.auto.wanted {
        s.auto.before = std::mem::replace(&mut s.status.permission_mode, AUTO.to_owned());
    }
    s.auto.wanted = true;
    if s.auto.on {
        // It was started for auto mode and left it since: nothing to restart.
        fx.push(Effect::Control(ControlOut::SetPermissionMode {
            mode: AUTO.to_owned(),
        }));
    }
    s.flash = Some((
        "auto mode starts with your next message".to_owned(),
        s.now_ms + 4000,
    ));
}

/// Another mode was chosen, or Claude Code is about to restart without it.
pub(super) fn leave(s: &mut ChatState, why: &str, fx: &mut Vec<Effect>) {
    if !s.auto.wanted {
        return;
    }
    s.auto.wanted = false;
    s.auto.launching = false;
    if s.status.permission_mode == AUTO {
        s.status.permission_mode = "default".to_owned();
    }
    finish(s, why, fx);
}

/// Before a message goes out: restart Claude Code when it was not started for the mode chosen.
pub(super) fn before_send(s: &mut ChatState, fx: &mut Vec<Effect>) {
    if s.auto.wanted && !s.auto.on && !s.auto.launching && !idle(s) {
        leave(s, "", fx);
        s.transcript.notice(
            "Auto mode is off again: Claude Code is not ready to restart in it",
            Level::Warn,
        );
    }
    if s.auto.wanted != s.auto.on && idle(s) {
        let route = s.status.route.clone();
        let resume = s.status.session.clone();
        let enter = s.auto.wanted;
        s.transcript.leave_sent(if enter {
            "auto mode, same session"
        } else {
            "auto mode is off, same session"
        });
        relaunch_as(s, &route, resume, false, enter, fx);
        s.auto.launching = enter;
    }
    if s.auto.wanted {
        let now = s.now_ms;
        s.auto.run.get_or_insert_with(|| Run::new(now)).since_ms = now;
    }
}

impl Run {
    fn new(now_ms: u64) -> Self {
        Self {
            began_ms: now_ms,
            since_ms: now_ms,
            in_a_row: 0,
            total: 0,
            seen: HashSet::new(),
            denied: Vec::new(),
            questions: Vec::new(),
            said: Vec::new(),
            pr: None,
            merge: None,
            issues: Vec::new(),
            stopped: None,
        }
    }
}

pub(super) fn attached(s: &mut ChatState) {
    s.auto.on = std::mem::take(&mut s.auto.launching);
}

/// The launch failed: the Claude Code from before still runs, in its old mode.
pub(super) fn attach_failed(s: &mut ChatState) {
    if std::mem::take(&mut s.auto.launching) {
        s.auto.wanted = false;
        s.auto.run = None;
        s.status.permission_mode = s.auto.before.clone();
        s.keep_mode = None;
    }
}

/// A mode Claude Code reports. It starts in `auto` with any model, and says a moment later that
/// it went back to `default` when the model has no auto mode.
pub(super) fn mode_seen(s: &mut ChatState, mode: &str, fx: &mut Vec<Effect>) {
    if !s.auto.active() || mode == AUTO {
        return;
    }
    s.auto.wanted = false;
    s.status.permission_mode = mode.to_owned();
    stop(
        s,
        format!(
            "Claude Code left auto mode ({mode} now); the model may not support it: {}",
            s.status.model
        ),
        fx,
    );
}

/// A permission request while nobody is there. `false`: not auto mode, ask the user.
pub(super) fn answer_prompt(
    s: &mut ChatState,
    request_id: &str,
    ask: &CanUseTool,
    fx: &mut Vec<Effect>,
) -> bool {
    if !s.auto.active() {
        return false;
    }
    let question = matches!(ask.tool_name.as_str(), "AskUserQuestion" | "ExitPlanMode");
    fx.push(Effect::Permission {
        request_id: request_id.to_owned(),
        answer: PermissionAnswer::Deny {
            message: if question { DECIDE } else { NOBODY }.to_owned(),
            interrupt: false,
        },
    });
    if let Some(t) = ask
        .tool_use_id
        .as_deref()
        .and_then(|id| s.transcript.tool_mut(id))
    {
        t.status = ToolStatus::Denied;
    }
    let id = ask.tool_use_id.clone().unwrap_or_default();
    if question {
        let asked: Vec<String> = ask.input["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|q| q["question"].as_str().map(str::to_owned))
            .collect();
        let run = run(s);
        run.seen.insert(id);
        run.questions.extend(asked);
    } else {
        let what = named(&ask.tool_name, &ask.input);
        denied(
            s,
            id,
            &ask.tool_name,
            &what,
            "nobody was there to allow it",
            fx,
        );
    }
    true
}

/// `system/permission_denied`: the classifier or a deny rule.
pub(super) fn denied_event(s: &mut ChatState, m: &SystemMsg, fx: &mut Vec<Effect>) {
    if !s.auto.active() {
        return;
    }
    let get = |k: &str| m.rest.get(k).and_then(Value::as_str).unwrap_or_default();
    let (id, tool) = (get("tool_use_id").to_owned(), get("tool_name").to_owned());
    let by = match get("decision_reason_type") {
        "classifier" => "Claude Code's classifier",
        _ => "a deny rule",
    };
    let what = called(s, &id).map_or_else(|| tool.clone(), |(_, what)| what);
    denied(s, id, &tool, &what, by, fx);
}

/// A tool's result: a denial by Turbid's hook, or a call that went through and ends the streak.
pub(super) fn tool_result(
    s: &mut ChatState,
    id: &str,
    text: &str,
    is_error: bool,
    fx: &mut Vec<Effect>,
) {
    if !s.auto.active() {
        return;
    }
    let (tool, what) = called(s, id).unwrap_or_default();
    if is_error && let Some((_, why)) = text.split_once(OWN_DENIAL) {
        let why = why.split_once(". ").map_or(why, |(w, _)| w).to_owned();
        let what = denied_part(s, id).unwrap_or(what);
        denied(s, id.to_owned(), &tool, &what, &why, fx);
        return;
    }
    if tool.ends_with("__open_draft_pr") {
        run(s).pr = Some(text.to_owned());
    }
    if tool.ends_with("__merge_pr") {
        let merged = !is_error && text.starts_with("PR merged");
        run(s).merge = Some((text.to_owned(), merged));
    }
    if tool.ends_with("__create_issue")
        && !is_error
        && let Some(url) = text.split_whitespace().find(|w| w.starts_with("https://"))
    {
        run(s).issues.push(url.to_owned());
    }
    let run = run(s);
    // Neither a gate's block nor a call Claude Code put off is a call that went through.
    let not_run =
        is_error && (text.contains(" hook error: ") || text.starts_with("[Tool call skipped"));
    if !run.seen.contains(id) && !not_run && !is_navigate(&tool) {
        run.in_a_row = 0;
    }
}

pub(super) fn tick(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let (Ok(o), Some(r), true) = (&s.auto.support, &s.auto.run, s.auto.active() && s.busy) else {
        return;
    };
    let hours = u64::from(o.limits.max_hours.get());
    if s.now_ms.saturating_sub(r.since_ms) >= hours * HOUR_MS {
        stop(s, format!("it reached its limit of {hours} h"), fx);
    }
}

/// The turn ended, with what Claude Code says went wrong, if anything: the run did too.
pub(super) fn turn_ended(s: &mut ChatState, error: Option<&str>, fx: &mut Vec<Effect>) {
    let why = match error.map(|e| e.lines().next().unwrap_or_default().trim()) {
        None => "Claude finished".to_owned(),
        Some("") => "Claude ended with an error".to_owned(),
        Some(e) => format!(
            "Claude ended with an error: {}",
            crate::text::truncate(e, 200)
        ),
    };
    finish(s, &why, fx);
}

/// The user interrupted the turn. Claude Code ends it as an error, which it is not.
pub(super) fn interrupted(s: &mut ChatState) {
    if let Some(run) = &mut s.auto.run {
        run.stopped
            .get_or_insert_with(|| "you stopped it".to_owned());
    }
}

/// A message of Claude's. It may answer a user message that was waiting: a run of its own.
pub(super) fn said(s: &mut ChatState, a: &AssistantMsg) {
    if !s.auto.active() {
        return;
    }
    let run = run(s);
    if a.parent_tool_use_id.is_some() {
        return;
    }
    let id = &a.message.id;
    for b in &a.message.content {
        match b {
            ContentBlock::Text(t) if !t.trim().is_empty() => {
                run.said.push((id.clone(), t.trim().to_owned()));
            }
            // Words before a tool call are not what it ended on. The blocks of one message come
            // in lines of their own, with the same id.
            ContentBlock::ToolUse { .. } => run.said.retain(|(m, _)| m != id),
            _ => {}
        }
    }
}

fn run(s: &mut ChatState) -> &mut Run {
    let now = s.now_ms;
    s.auto.run.get_or_insert_with(|| Run::new(now))
}

/// The tool a call used, and the call in a few words.
fn called(s: &mut ChatState, id: &str) -> Option<(String, String)> {
    let t = s.transcript.tool_mut(id)?;
    Some((t.name.clone(), named(&t.name, &t.input)))
}

/// The part of a command that Turbid's rules deny: its first line may have nothing to do with it.
fn denied_part(s: &mut ChatState, id: &str) -> Option<String> {
    let worktree = s.auto.support.as_ref().ok()?.worktree.clone();
    let t = s.transcript.tool_mut(id)?;
    let command = t.input.get("command").and_then(Value::as_str)?;
    let part = turbid_core::command_risk::alone::culprit(&t.name, command, &worktree, &worktree)?;
    Some(crate::text::truncate(&format!("{} {part}", t.name), 200))
}

fn named(tool: &str, input: &Value) -> String {
    let arg = crate::transcript::tool_arg(tool, input);
    let label = crate::transcript::tool_label(tool);
    crate::text::truncate(format!("{label} {arg}").trim(), 200)
}

/// Turbid Navigate has refusals of its own, which say nothing about the run.
fn is_navigate(tool: &str) -> bool {
    matches!(tool, "mcp__turbid__browse" | "mcp__turbid__local_browse")
}

fn denied(s: &mut ChatState, id: String, tool: &str, what: &str, why: &str, fx: &mut Vec<Effect>) {
    let run = run(s);
    // One call can be denied by an event and again by its result.
    if !id.is_empty() && !run.seen.insert(id) {
        return;
    }
    run.denied.push(format!("{what}: {why}"));
    if is_navigate(tool) {
        return;
    }
    run.total += 1;
    run.in_a_row += 1;
    let (in_a_row, total) = (run.in_a_row, run.total);
    let Ok(o) = &s.auto.support else { return };
    let (max_row, max) = (
        o.limits.max_denials_in_a_row.get(),
        o.limits.max_denials.get(),
    );
    if in_a_row >= max_row {
        stop(s, format!("{in_a_row} calls in a row were denied"), fx);
    } else if total >= max {
        stop(s, format!("{total} calls were denied"), fx);
    }
}

/// Interrupts the turn; its result brings the report.
fn stop(s: &mut ChatState, why: String, fx: &mut Vec<Effect>) {
    let run = run(s);
    if run.stopped.is_some() {
        return;
    }
    run.stopped = Some(why.clone());
    fx.push(Effect::Control(ControlOut::Interrupt));
    s.transcript
        .notice(format!("Auto mode is stopping: {why}"), Level::Warn);
}

/// Reports the run, if there is one.
pub(super) fn finish(s: &mut ChatState, why: &str, fx: &mut Vec<Effect>) {
    let (Some(run), Ok(o)) = (s.auto.run.take(), &s.auto.support) else {
        return;
    };
    let why = run.stopped.as_deref().unwrap_or(why);
    let mins = s.now_ms.saturating_sub(run.began_ms) / 60_000;
    let time = format!("{} h {:02} min", mins / 60, mins % 60);
    let answer = match &run.merge {
        Some((t, true)) => Some(t.as_str()),
        _ => run.pr.as_deref(),
    };
    let link = answer.and_then(|t| {
        t.split_whitespace()
            .find(|w| w.starts_with("https://") && !t.contains("nothing was pushed"))
    });
    let merged = run.merge.as_ref().is_some_and(|(_, m)| *m);
    let mut md = format!(
        "# Auto mode: {}\n\n- Ended: {why}\n- Time: {time}\n- Denied calls: {}\n- {}: {}\n",
        o.branch,
        run.denied.len(),
        if merged { "Merged PR" } else { "Draft PR" },
        link.unwrap_or("none"),
    );
    if !run.issues.is_empty() {
        md.push_str("\n## Issues\n\n");
        for i in &run.issues {
            md.push_str(&format!("- {i}\n"));
        }
    }
    if !run.questions.is_empty() {
        md.push_str("\n## Questions Claude answered itself\n\n");
        for q in &run.questions {
            md.push_str(&format!("- {}\n", q.replace('\n', " ")));
        }
    }
    if !run.said.is_empty() {
        let said: Vec<&str> = run.said.iter().map(|(_, t)| t.as_str()).collect();
        md.push_str(&format!(
            "\n## What Claude reported\n\n{}\n",
            said.join("\n\n---\n\n")
        ));
    }
    if !run.denied.is_empty() {
        md.push_str("\n## Denied\n\n");
        for d in &run.denied {
            md.push_str(&format!("- {}\n", d.replace('\n', " ")));
        }
    }
    md.push_str(&format!(
        "\n## Draft PR and quality gates\n\n{}\n",
        run.pr
            .as_deref()
            .unwrap_or("Claude did not ask for a draft PR, so the final gates check did not run.")
    ));
    if let Some((answer, _)) = &run.merge {
        md.push_str(&format!("\n## Merge\n\n{answer}\n"));
    }
    fx.push(Effect::AutoReport {
        options: o.clone(),
        markdown: md,
    });
    let kind = if merged { "merged" } else { "draft" };
    let pr = link.map_or_else(String::new, |l| format!(" · {kind} PR {l}"));
    s.transcript.notice(
        format!(
            "Auto mode: {why} · {time} · {} denied{pr}",
            run.denied.len()
        ),
        Level::Info,
    );
}
