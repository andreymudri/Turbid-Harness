//! What the engine reports: Claude Code's stream turned into transcript lines and status.

use super::*;

pub(super) fn engine(s: &mut ChatState, e: EngineEvent, fx: &mut Vec<Effect>) {
    match e {
        EngineEvent::Spawned { resumed } => {
            if matches!(s.status.engine, EngineState::Restarting { .. }) {
                s.transcript.notice(
                    format!(
                        "Claude Code restarted{}",
                        resumed
                            .map(|r| format!(" (session {})", short(&r)))
                            .unwrap_or_default()
                    ),
                    Level::Info,
                );
            }
            s.status.engine = EngineState::Booting;
        }
        EngineEvent::Ready(info) => {
            s.set_ready();
            if let Some(m) = &info.current_permission_mode {
                s.status.permission_mode = m.clone();
            }
            s.status.version = info.claude_code_version.clone();
            if !s.version_noted
                && let Some(note) = info
                    .claude_code_version
                    .as_deref()
                    .and_then(turbid_engine::untested_claude_note)
            {
                s.version_noted = true;
                s.transcript.notice(note, Level::Warn);
            }
            // Until the first turn's init names the model, show what "default" resolves to.
            if s.status.model.is_empty()
                && let Some(m) = info
                    .models
                    .iter()
                    .find(|m| m.value == "default")
                    .and_then(|m| m.resolved_model.clone())
            {
                set_status_model(s, m);
            }
            s.init = Some(*info);
            // A relaunch (`/clear`, `/resume`, a switch) starts a child with the defaults: the
            // model picked with `/model` and the permission mode carry over, as in Claude Code.
            // Bypassing permissions is never carried: a new child starts asking again.
            if let Some(mode) = s.keep_mode.take()
                && mode != s.status.permission_mode
                && mode != "bypassPermissions"
            {
                fx.push(Effect::Control(ControlOut::SetPermissionMode {
                    mode: mode.clone(),
                }));
                s.status.permission_mode = mode;
            }
            if !maybe_local(&s.status.route) {
                if let Some(m) = s.chosen_model.clone() {
                    fx.push(Effect::Control(ControlOut::SetModel {
                        model: Some(m.clone()),
                    }));
                    set_status_model(s, m);
                }
                fx.push(Effect::AskContextUsage(s.context_epoch));
            }
        }
        EngineEvent::Line(line) => on_line(s, *line, fx),
        EngineEvent::Garbage(line) => {
            s.transcript.push(Kind::Unsupported {
                kind: format!("non-JSON output: {}", crate::text::truncate(&line, 80)),
            });
        }
        EngineEvent::Restarting { attempt, .. } => {
            s.busy = false;
            s.busy_before_switch = false;
            drop_prompts(s);
            s.status.engine = EngineState::Restarting { attempt };
            s.transcript.notice(
                format!("Claude Code stopped unexpectedly; restarting it (attempt {attempt} of 3). Unanswered messages will be sent again."),
                Level::Warn,
            );
        }
        EngineEvent::Dead { stderr_tail } => {
            s.busy = false;
            s.busy_before_switch = false;
            drop_prompts(s);
            let tail: Vec<&str> = stderr_tail
                .lines()
                .rev()
                .take(6)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let detail = if tail.is_empty() {
                String::new()
            } else {
                format!(":\n{}", tail.join("\n"))
            };
            s.status.engine =
                EngineState::Dead(tail.last().map(|l| (*l).to_owned()).unwrap_or_default());
            s.transcript.notice(
                format!("Claude Code could not be kept running{detail}\nUse /route to start it again, or `turbid run --claude-ui`."),
                Level::Error,
            );
            auto::finish(s, "Claude Code could not be kept running", fx);
        }
        EngineEvent::Exited => s.status.engine = EngineState::Stopped,
        EngineEvent::Switched => {
            s.undrained.pop_front();
        }
    }
}

/// Prompts from a child that died can no longer be answered: drop them so they stop taking keys.
/// Whether a line still counts. While a relaunch is prepared, the child talking is the one
/// being left; once handed to the engine, lines are an old child's until its `Switched`.
pub(super) fn old_line_kept(s: &ChatState, l: &Inbound) -> bool {
    if s.undrained.is_empty() && s.pending_route.is_none() {
        return true;
    }
    // An old child's echo belongs to the conversation going on only if no relaunch since it
    // (drained or still being prepared) started a new one: two quick switches, the second to a
    // fresh Claude session, leave the first child's echoes with the conversation left behind.
    let keeps_session = s.undrained.iter().all(|&keeps| keeps)
        && (s.pending_route.is_none() || s.pending_keeps_session);
    match l {
        // Asked before the relaunch went to the engine: the answer still reaches that child.
        Inbound::ControlRequest(_) => s.undrained.is_empty(),
        // The echo of a message of the same session: it says which uuid that message got.
        Inbound::User(u) => keeps_session && u.is_replay,
        _ => false,
    }
}

/// Claude's task tools: `TodoWrite` replaces the list, `TaskCreate` waits for its id,
/// `TaskUpdate` changes or removes a task, `TaskList` waits for the list.
pub(super) fn on_task_tool(s: &mut ChatState, id: &str, name: &str, input: &Value) {
    let text = |k: &str| {
        input
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match name {
        "TodoWrite" => s.todos = Todo::list(input),
        "TaskCreate" => s.task_creates.push((
            id.to_owned(),
            Todo {
                id: String::new(),
                content: text("subject"),
                status: "pending".to_owned(),
                active_form: text("activeForm"),
            },
        )),
        "TaskUpdate" => {
            let task = input
                .get("taskId")
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned))
                .unwrap_or_default()
                .trim_start_matches('#')
                .to_owned();
            let Some(at) = s
                .todos
                .iter()
                .position(|t| !t.id.is_empty() && t.id == task)
            else {
                return;
            };
            match input.get("status").and_then(Value::as_str) {
                Some("deleted") => {
                    s.todos.remove(at);
                    return;
                }
                Some(st) => s.todos[at].status = st.to_owned(),
                None => {}
            }
            let t = &mut s.todos[at];
            if let Some(v) = input.get("subject").and_then(Value::as_str) {
                v.clone_into(&mut t.content);
            }
            if let Some(v) = input.get("activeForm").and_then(Value::as_str) {
                v.clone_into(&mut t.active_form);
            }
        }
        "TaskList" => s.task_lists.push(id.to_owned()),
        _ => {}
    }
}

/// The results of `TaskCreate` (the new id) and `TaskList` (the whole list).
pub(super) fn on_task_results(s: &mut ChatState, u: &turbid_engine::protocol::UserMsg) {
    for b in &u.message.content {
        let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = b
        else {
            continue;
        };
        if let Some(at) = s.task_creates.iter().position(|(i, _)| i == tool_use_id) {
            let (_, mut todo) = s.task_creates.remove(at);
            if *is_error {
                continue;
            }
            // The structured result says the id; else the text (`Task #3 created …`); else
            // the next number, the way Claude Code counts.
            todo.id = u
                .tool_use_result
                .as_ref()
                .and_then(|r| r.pointer("/task/id"))
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .or_else(|| task_number(&result_text(content)))
                .unwrap_or_else(|| {
                    let top = s
                        .todos
                        .iter()
                        .filter_map(|t| t.id.parse::<u64>().ok())
                        .max();
                    (top.unwrap_or(0) + 1).to_string()
                });
            // A `TodoWrite` list and a task list do not mix.
            s.todos.retain(|t| !t.id.is_empty());
            s.todos.push(todo);
        } else if let Some(at) = s.task_lists.iter().position(|i| i == tool_use_id) {
            s.task_lists.remove(at);
            let Some(tasks) = u
                .tool_use_result
                .as_ref()
                .and_then(|r| r.get("tasks"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            let old = std::mem::take(&mut s.todos);
            s.todos = tasks
                .iter()
                .filter_map(|t| {
                    let id = t.get("id").and_then(Value::as_str)?.to_owned();
                    let active_form = old
                        .iter()
                        .find(|o| o.id == id)
                        .map(|o| o.active_form.clone())
                        .unwrap_or_default();
                    Some(Todo {
                        content: t
                            .get("subject")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        status: t
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("pending")
                            .to_owned(),
                        id,
                        active_form,
                    })
                })
                .collect();
        }
    }
}

pub(super) fn result_text(content: &Value) -> String {
    match content {
        Value::String(t) => t.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The `N` of the first `#N` in a text.
pub(super) fn task_number(text: &str) -> Option<String> {
    let at = text.find('#')?;
    let n: String = text[at + 1..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (!n.is_empty()).then_some(n)
}

pub(super) fn drop_prompts(s: &mut ChatState) {
    for p in std::mem::take(&mut s.prompts) {
        set_tool_status(s, &p, ToolStatus::Failed);
    }
}

pub(super) fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

pub(super) fn on_line(s: &mut ChatState, line: Inbound, fx: &mut Vec<Effect>) {
    match line {
        Inbound::System(m) => {
            if let Some(init) = m.init() {
                set_status_model(s, init.model);
                s.status.cwd = init.cwd;
                if !init.permission_mode.is_empty() {
                    auto::mode_seen(s, &init.permission_mode, fx);
                    s.status.permission_mode = init.permission_mode;
                }
                s.status.session = m.session_id.clone();
                return;
            }
            if let Some(mode) = m.mode() {
                auto::mode_seen(s, mode, fx);
            }
            if let Some(st) = m.status() {
                s.status.activity = st.map(|a| match a.as_str() {
                    "requesting" => "thinking".to_owned(),
                    other => other.to_owned(),
                });
                return;
            }
            match m.subtype.as_str() {
                "permission_denied" | "informational" => {
                    if m.subtype == "permission_denied" {
                        auto::denied_event(s, &m, fx);
                    }
                    if let Some(text) = m.message() {
                        s.transcript.notice(text.to_owned(), Level::Info);
                    }
                }
                "compact_boundary" => {
                    s.transcript.notice("Conversation compacted", Level::Info);
                    if !maybe_local(&s.status.route) {
                        fx.push(Effect::AskContextUsage(s.context_epoch));
                    }
                }
                "task_summary" => {
                    s.status.activity = m
                        .rest
                        .get("detail")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                _ => {}
            }
        }
        Inbound::StreamEvent(ev) => s
            .transcript
            .on_stream(ev.parent_tool_use_id.as_deref(), &ev.event),
        Inbound::Assistant(a) => {
            auto::said(s, &a);
            if a.parent_tool_use_id.is_none() {
                for b in &a.message.content {
                    if let ContentBlock::ToolUse { id, name, input } = b {
                        on_task_tool(s, id, name, input);
                        if !s.running_tools.iter().any(|(i, _, _)| i == id) {
                            let what = input
                                .get("description")
                                .and_then(Value::as_str)
                                .filter(|d| !d.trim().is_empty())
                                .map_or_else(
                                    || {
                                        let arg = crate::transcript::tool_arg(name, input);
                                        let label = crate::transcript::tool_label(name);
                                        if arg.is_empty() {
                                            label
                                        } else {
                                            format!("{label} {arg}")
                                        }
                                    },
                                    str::to_owned,
                                );
                            s.running_tools.push((id.clone(), what, s.now_ms));
                        }
                    }
                }
            }
            if let Some(u) = &a.message.usage
                && a.parent_tool_use_id.is_none()
            {
                s.turn_out_tokens += u.output_tokens;
                // What the next request starts from; Claude Code's own count replaces it at
                // the end of the turn.
                s.status.context_tokens =
                    u.input_tokens + u.cache_read_input_tokens + u.cache_creation_input_tokens;
            }
            if let Some(m) = &a.message.model
                && a.parent_tool_use_id.is_none()
                && m != "<synthetic>"
            {
                set_status_model(s, m.clone());
            }
            s.transcript
                .on_assistant(a.parent_tool_use_id.as_deref(), &a.message);
        }
        Inbound::User(u) => {
            if !u.is_replay {
                if u.parent_tool_use_id.is_none() {
                    on_task_results(s, &u);
                    for b in &u.message.content {
                        if let ContentBlock::ToolResult { tool_use_id, .. } = b {
                            s.running_tools.retain(|(i, _, _)| i != tool_use_id);
                        }
                    }
                }
                for b in &u.message.content {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } = b
                    {
                        let text = crate::transcript::result_text(content);
                        auto::tool_result(s, tool_use_id, &text, *is_error, fx);
                    }
                }
                s.transcript.on_user(&u);
            } else if u.parent_tool_use_id.is_none()
                && let Some(id) = &u.uuid
            {
                s.transcript.ack_user(id);
                s.started(id);
            }
        }
        Inbound::Result(r) => {
            s.busy = false;
            // The turn may have made or removed files: the next `@` lists them again.
            s.files = None;
            s.running_tools.clear();
            s.status.activity = None;
            let out = r.usage.as_ref().map_or(0, |u| u.output_tokens);
            if let Some(u) = &r.usage {
                s.status.input_tokens =
                    u.input_tokens + u.cache_read_input_tokens + u.cache_creation_input_tokens;
                s.status.output_tokens += u.output_tokens;
            }
            // A local model costs nothing, whatever price Claude Code put on its name.
            let cost = r.total_cost_usd.filter(|_| !maybe_local(&s.status.route));
            // The window of the model this chat talks to; subagents' models are listed too.
            let model = &s.status.model;
            s.status.context_window = r
                .model_usage
                .get(model)
                .or_else(|| {
                    r.model_usage
                        .iter()
                        .find(|(k, _)| {
                            model.starts_with(k.as_str()) || k.starts_with(model.as_str())
                        })
                        .map(|(_, v)| v)
                })
                .and_then(|m| m.context_window)
                .or(s.status.context_window);
            if let Some(c) = cost {
                s.status.cost_usd += c;
            }
            if !maybe_local(&s.status.route) {
                fx.push(Effect::AskContextUsage(s.context_epoch));
            }
            s.transcript.end_turn(r.duration_ms, cost, out, s.now_ms);
            // Away from the terminal, or a long turn where focus is not reported: say so.
            let long = s.now_ms.saturating_sub(s.busy_since_ms) >= NOTIFY_AFTER_MS;
            if s.focused == Some(false) || (s.focused.is_none() && long) {
                fx.push(Effect::Notify("Claude finished".to_owned()));
            }
            let error = r.is_error.then(|| r.result.as_deref().unwrap_or_default());
            auto::turn_ended(s, error, fx);
            if r.is_error
                && let Some(text) = &r.result
            {
                s.transcript.notice(text.clone(), Level::Error);
            }
        }
        Inbound::ControlRequest(req) => {
            if let ControlIn::CanUseTool(ask) = req.request {
                if auto::answer_prompt(s, &req.request_id, &ask, fx) {
                    return;
                }
                if let Some(id) = &ask.tool_use_id
                    && let Some(t) = s.transcript.tool_mut(id)
                {
                    t.status = ToolStatus::Asking;
                }
                s.scroll = 0;
                if s.focused == Some(false) {
                    fx.push(Effect::Notify(format!(
                        "Claude asks to use {}",
                        ask.tool_name
                    )));
                }
                let picker = (ask.tool_name == "AskUserQuestion")
                    .then(|| crate::ask::Ask::parse(&ask.input))
                    .flatten();
                let run_local = (ask.tool_name == "ExitPlanMode"
                    && !crate::state::maybe_local(s.target_route()))
                .then(|| s.routes.iter().find(|r| r.starts_with("local:")).cloned())
                .flatten();
                s.prompts.push_back(Prompt {
                    request_id: req.request_id,
                    ask,
                    choice: 0,
                    shown_ms: s.now_ms,
                    picker,
                    run_local,
                });
            }
        }
        Inbound::ControlResponse(_) => {}
        Inbound::Unknown(v) => {
            let kind = v
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("(no type)")
                .to_owned();
            if kind == "rate_limit_event" {
                usage_limit(s, &v["rate_limit_info"]);
                s.status.subscription = true;
                s.transcript.hide_cost();
            }
            // Sooner than the echo, which waits for the first words of the answer.
            if kind == "command_lifecycle"
                && v["state"] == "started"
                && let Some(id) = v["command_uuid"].as_str()
            {
                s.started(id);
            }
            if kind == "active_goal" {
                s.status.goal = crate::state::Goal::parse(&v["value"]);
                return;
            }
            // Each unknown type is shown once, so a chatty new event cannot flood the screen.
            if !QUIET_TYPES.contains(&kind.as_str()) && s.unknown_seen.insert(kind.clone()) {
                s.transcript.push(Kind::Unsupported { kind });
            }
        }
    }
}

/// Keep the usage limit for the status bar; reaching it on Claude says once that Ctrl+T
/// continues on a local model. Nothing switches by itself.
fn usage_limit(s: &mut ChatState, info: &Value) {
    let Some(status) = info.get("status").and_then(Value::as_str) else {
        return;
    };
    let wall_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let resets_at_ms = info
        .get("resetsAt")
        .and_then(Value::as_u64)
        .map(|at| s.now_ms + at.saturating_sub(wall_secs).saturating_mul(1000));
    let was_rejected = s
        .status
        .usage
        .as_ref()
        .is_some_and(|u| u.status == "rejected");
    s.status.usage = Some(crate::state::UsageLimit {
        status: status.to_owned(),
        utilization: info.get("utilization").and_then(Value::as_f64),
        resets_at_ms,
    });
    if status == "rejected" && !was_rejected && !crate::state::maybe_local(&s.status.route) {
        let when = resets_at_ms.map_or_else(String::new, |at| {
            format!("; resets in {}", until(at.saturating_sub(s.now_ms)))
        });
        let local = s.routes.iter().any(|r| r.starts_with("local:"));
        s.transcript.notice(
            if local {
                format!("Claude usage limit reached{when} · Ctrl+T continues on a local model")
            } else {
                format!("Claude usage limit reached{when}")
            },
            Level::Warn,
        );
    }
}

/// `2h 5m`, `12m`: time left until a reset.
pub fn until(ms: u64) -> String {
    let mins = ms.div_ceil(60_000);
    if mins >= 60 {
        format!("{}h {}m", mins / 60, mins % 60)
    } else {
        format!("{mins}m")
    }
}

/// A new model forgets the window reported for the old one.
pub(super) fn set_status_model(s: &mut ChatState, model: String) {
    if s.status.model != model {
        s.status.context_window = None;
        s.status.context_usage = None;
    }
    s.status.model = model;
}
