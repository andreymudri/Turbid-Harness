//! The chat as a state machine: [`update`] takes a [`Msg`] (a key, a paste, an engine event)
//! and returns [`Effect`]s for the loop to carry out. Nothing here does I/O, so every behaviour
//! is a plain unit test.

use crate::input::Input;
use crate::transcript::{Kind, Level, ToolStatus, Transcript};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::Value;
use std::collections::VecDeque;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::{
    CanUseTool, ControlIn, ControlOut, Inbound, InitInfo, PERMISSION_MODES, PermissionAnswer, out,
};
use turbid_tui::theme::ChatTheme;

/// Top-level line types Claude Code 2.1.346 writes that the chat has no use for.
const QUIET_TYPES: &[&str] = &[
    "active_goal",
    "autocompact_state",
    "keep_alive",
    "rate_limit_event",
    "tool_progress",
    "auth_status",
    "command_lifecycle",
    "turn_preempted",
    "conversation_reset",
];

/// How long a first Ctrl+C waits for the second one that quits.
const QUIT_WINDOW_MS: u64 = 2000;
/// How long a permission prompt ignores the keys that allow, so a keystroke meant for the
/// input ("y", a digit, Enter) cannot approve a tool that appeared between two keystrokes.
pub const PROMPT_ARM_MS: u64 = 400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineState {
    /// The route is being prepared (daemon, proxy, warm-up) before Claude Code starts.
    Preparing,
    /// Claude Code is starting.
    Booting,
    Ready,
    Restarting {
        attempt: usize,
    },
    Dead(String),
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub route: String,
    pub model: String,
    pub permission_mode: String,
    pub engine: EngineState,
    /// What Claude Code is doing (`thinking`, `compacting`, a task summary).
    pub activity: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub session: Option<String>,
    pub version: Option<String>,
}

/// A permission request waiting for an answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    pub request_id: String,
    pub ask: CanUseTool,
    pub choice: usize,
    /// `now_ms` when the prompt appeared; allow keys work [`PROMPT_ARM_MS`] later.
    pub shown_ms: u64,
}

impl Prompt {
    /// The choices offered: allow once, allow and remember (when Claude Code proposed rules),
    /// and deny.
    pub fn choices(&self) -> Vec<String> {
        let mut c = vec!["Yes".to_owned()];
        if !self.ask.permission_suggestions.is_empty() {
            c.push(format!(
                "Yes, and {}",
                remember_label(&self.ask.permission_suggestions)
            ));
        }
        c.push("No, and tell Claude what to do differently (esc)".to_owned());
        c
    }
}

fn remember_label(s: &[Value]) -> String {
    let first = &s[0];
    match first.get("type").and_then(Value::as_str) {
        Some("setMode") => match first.get("mode").and_then(Value::as_str) {
            Some("acceptEdits") => "allow all edits this session".to_owned(),
            Some(m) => format!("switch to {m} mode"),
            None => "remember this".to_owned(),
        },
        Some("addRules") => {
            let rules: Vec<String> = first
                .get("rules")
                .and_then(Value::as_array)
                .map(|r| {
                    r.iter()
                        .filter_map(|x| {
                            let tool = x.get("toolName").and_then(Value::as_str)?;
                            Some(match x.get("ruleContent").and_then(Value::as_str) {
                                Some(c) => format!("{tool}({c})"),
                                None => tool.to_owned(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if rules.is_empty() {
                "don't ask again".to_owned()
            } else {
                format!("don't ask again for {}", rules.join(", "))
            }
        }
        _ => "don't ask again".to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outgoing {
    pub content: Vec<Value>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Key(KeyEvent),
    Paste(String),
    Resize(u16, u16),
    /// Scroll by rows (positive: up, into the past).
    Scroll(i32),
    Engine(EngineEvent),
    /// The clock, in milliseconds; drives the spinner and the quit window.
    Tick(u64),
    /// The route is ready and the engine started on it.
    Attached {
        route: String,
        notes: Vec<String>,
    },
    /// The route could not be prepared.
    AttachFailed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Send(Outgoing),
    Permission {
        request_id: String,
        answer: PermissionAnswer,
    },
    Control(ControlOut),
    Quit,
    Suspend,
}

pub struct ChatState {
    pub theme: ChatTheme,
    pub transcript: Transcript,
    pub input: Input,
    pub status: Status,
    pub prompts: VecDeque<Prompt>,
    pub queue: Vec<Outgoing>,
    pub attached: bool,
    pub busy: bool,
    pub scroll: usize,
    pub size: (u16, u16),
    pub now_ms: u64,
    pub busy_since_ms: u64,
    quit_armed: Option<u64>,
    pub init: Option<InitInfo>,
    /// Unknown line types already shown once.
    unknown_seen: std::collections::HashSet<String>,
}

impl ChatState {
    pub fn new(theme: ChatTheme, route: &str) -> Self {
        Self {
            theme,
            transcript: Transcript::default(),
            input: Input::default(),
            status: Status {
                route: route.to_owned(),
                model: String::new(),
                permission_mode: "default".to_owned(),
                engine: EngineState::Preparing,
                activity: None,
                input_tokens: 0,
                output_tokens: 0,
                cost_usd: 0.0,
                session: None,
                version: None,
            },
            prompts: VecDeque::new(),
            queue: Vec::new(),
            attached: false,
            busy: false,
            scroll: 0,
            size: (80, 24),
            now_ms: 0,
            busy_since_ms: 0,
            quit_armed: None,
            init: None,
            unknown_seen: std::collections::HashSet::new(),
        }
    }

    pub fn quit_armed(&self) -> bool {
        self.quit_armed.is_some()
    }

    /// Whether the screen changes on its own (spinner, quit hint), so the loop keeps ticking.
    pub fn animating(&self) -> bool {
        self.busy
            || self.quit_armed.is_some()
            || !self.prompts.is_empty()
            || matches!(
                self.status.engine,
                EngineState::Preparing | EngineState::Booting | EngineState::Restarting { .. }
            )
    }

    fn send(&mut self, o: Outgoing, effects: &mut Vec<Effect>) {
        let images = o
            .content
            .iter()
            .filter(|c| c.get("type").and_then(Value::as_str) == Some("image"))
            .count();
        self.transcript.push(Kind::User {
            text: o.text.clone(),
            images,
            queued: !self.attached,
        });
        self.scroll = 0;
        if self.attached && matches!(self.status.engine, EngineState::Dead(_)) {
            // Nothing runs: the engine keeps it for the next start of this chat. Not busy, so
            // Ctrl+C still quits.
            effects.push(Effect::Send(o));
            self.transcript.notice(
                "Claude Code is not running; the message is kept and sent when it starts again."
                    .to_owned(),
                Level::Warn,
            );
        } else if self.attached {
            self.busy = true;
            self.busy_since_ms = self.now_ms;
            effects.push(Effect::Send(o));
        } else {
            self.queue.push(o);
        }
    }

    fn submit(&mut self, effects: &mut Vec<Effect>) {
        let text = self.input.take();
        if text.trim().is_empty() {
            return;
        }
        let o = Outgoing {
            content: vec![out::text(&text)],
            text,
        };
        self.send(o, effects);
    }
}

pub fn update(s: &mut ChatState, msg: Msg) -> Vec<Effect> {
    let mut fx = Vec::new();
    match msg {
        Msg::Tick(now) => {
            s.now_ms = now;
            if let Some(at) = s.quit_armed
                && now.saturating_sub(at) > QUIT_WINDOW_MS
            {
                s.quit_armed = None;
            }
        }
        Msg::Resize(w, h) => s.size = (w, h),
        Msg::Scroll(d) => scroll(s, d),
        Msg::Paste(text) => {
            if s.prompts.is_empty() {
                s.input.insert(&text);
            }
        }
        Msg::Key(k) => key(s, k, &mut fx),
        Msg::Attached { route, notes } => {
            s.attached = true;
            s.status.route = route;
            s.status.engine = EngineState::Booting;
            for n in notes {
                s.transcript
                    .notice(n.trim_start_matches("turbid: ").to_owned(), Level::Info);
            }
            for o in std::mem::take(&mut s.queue) {
                s.transcript.sent();
                s.busy = true;
                s.busy_since_ms = s.now_ms;
                fx.push(Effect::Send(o));
            }
        }
        Msg::AttachFailed(e) => {
            s.status.engine = EngineState::Dead(e.clone());
            s.transcript.notice(e, Level::Error);
        }
        Msg::Engine(e) => engine(s, e, &mut fx),
    }
    fx
}

fn scroll(s: &mut ChatState, d: i32) {
    if d > 0 {
        s.scroll = s.scroll.saturating_add(usize::try_from(d).unwrap_or(0));
    } else {
        s.scroll = s.scroll.saturating_sub(usize::try_from(-d).unwrap_or(0));
    }
}

fn key(s: &mut ChatState, k: KeyEvent, fx: &mut Vec<Effect>) {
    if k.kind == KeyEventKind::Release {
        return;
    }
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let shift = k.modifiers.contains(KeyModifiers::SHIFT);

    // Keys that work everywhere.
    match k.code {
        KeyCode::Char('c') if ctrl => {
            if !s.prompts.is_empty() {
                answer(s, false, fx);
            } else if !s.input.is_empty() {
                s.input.clear();
            } else if s.busy {
                interrupt(s, fx);
            } else if s.quit_armed.is_some() {
                fx.push(Effect::Quit);
            } else {
                s.quit_armed = Some(s.now_ms);
            }
            return;
        }
        KeyCode::Char('d') if ctrl && s.input.is_empty() && s.prompts.is_empty() => {
            fx.push(Effect::Quit);
            return;
        }
        KeyCode::Char('z') if ctrl => {
            fx.push(Effect::Suspend);
            return;
        }
        KeyCode::Char('o') if ctrl => {
            s.transcript.toggle_detail();
            return;
        }
        KeyCode::PageUp => {
            scroll(s, i32::from(s.size.1 / 2).max(1));
            return;
        }
        KeyCode::PageDown => {
            scroll(s, -i32::from(s.size.1 / 2).max(1));
            return;
        }
        KeyCode::Up if shift => {
            scroll(s, 1);
            return;
        }
        KeyCode::Down if shift => {
            scroll(s, -1);
            return;
        }
        _ => {}
    }
    s.quit_armed = None;

    if !s.prompts.is_empty() {
        prompt_key(s, k, fx);
        return;
    }

    match k.code {
        KeyCode::Enter if shift || alt => s.input.insert("\n"),
        KeyCode::Char('j') if ctrl => s.input.insert("\n"),
        KeyCode::Enter => {
            if s.input.text()[..s.input.cursor()].ends_with('\\') {
                s.input.backspace();
                s.input.insert("\n");
            } else {
                s.submit(fx);
            }
        }
        KeyCode::Esc => {
            if s.busy {
                interrupt(s, fx);
            }
        }
        KeyCode::BackTab => cycle_mode(s, fx),
        KeyCode::Tab if shift => cycle_mode(s, fx),
        KeyCode::Backspace if alt || ctrl => s.input.delete_word(),
        KeyCode::Backspace => s.input.backspace(),
        KeyCode::Delete => s.input.delete(),
        KeyCode::Left if ctrl || alt => s.input.word_left(),
        KeyCode::Right if ctrl || alt => s.input.word_right(),
        KeyCode::Left => s.input.left(),
        KeyCode::Right => s.input.right(),
        KeyCode::Up => s.input.up(),
        KeyCode::Down => s.input.down(),
        KeyCode::Home => s.input.home(),
        KeyCode::End => s.input.end(),
        KeyCode::Char('a') if ctrl => s.input.home(),
        KeyCode::Char('e') if ctrl => s.input.end(),
        KeyCode::Char('u') if ctrl => s.input.kill_line(),
        KeyCode::Char('w') if ctrl => s.input.delete_word(),
        KeyCode::Char('b') if alt => s.input.word_left(),
        KeyCode::Char('f') if alt => s.input.word_right(),
        KeyCode::Char(c) if !ctrl => {
            let mut b = [0u8; 4];
            s.input.insert(c.encode_utf8(&mut b));
        }
        _ => {}
    }
}

fn interrupt(s: &mut ChatState, fx: &mut Vec<Effect>) {
    fx.push(Effect::Control(ControlOut::Interrupt));
    s.transcript.notice("Interrupted by you", Level::Info);
}

/// Shift+Tab: default → acceptEdits → plan → default (bypass only when already on).
fn cycle_mode(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let cycle: Vec<&str> = PERMISSION_MODES
        .iter()
        .copied()
        .filter(|m| *m != "bypassPermissions" || s.status.permission_mode == "bypassPermissions")
        .collect();
    let i = cycle
        .iter()
        .position(|m| *m == s.status.permission_mode)
        .unwrap_or(0);
    let next = cycle[(i + 1) % cycle.len()];
    s.status.permission_mode = next.to_owned();
    fx.push(Effect::Control(ControlOut::SetPermissionMode {
        mode: next.to_owned(),
    }));
}

fn prompt_key(s: &mut ChatState, k: KeyEvent, fx: &mut Vec<Effect>) {
    let Some(p) = s.prompts.front_mut() else {
        return;
    };
    let n = p.choices().len();
    let armed = s.now_ms.saturating_sub(p.shown_ms) >= PROMPT_ARM_MS;
    let allows = matches!(k.code, KeyCode::Enter | KeyCode::Char('y'))
        || matches!(k.code, KeyCode::Char(c) if c.is_ascii_digit());
    if allows && !armed {
        return;
    }
    match k.code {
        KeyCode::Up | KeyCode::Left | KeyCode::BackTab => p.choice = (p.choice + n - 1) % n,
        KeyCode::Down | KeyCode::Right | KeyCode::Tab => p.choice = (p.choice + 1) % n,
        KeyCode::Char(c) if c.is_ascii_digit() => {
            let i = c
                .to_digit(10)
                .and_then(|d| usize::try_from(d).ok())
                .unwrap_or(0);
            if (1..=n).contains(&i) {
                p.choice = i - 1;
                confirm(s, fx);
            }
        }
        KeyCode::Char('y') => {
            p.choice = 0;
            confirm(s, fx);
        }
        KeyCode::Char('n') | KeyCode::Esc => answer(s, false, fx),
        KeyCode::Enter => confirm(s, fx),
        _ => {}
    }
}

fn confirm(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let Some(p) = s.prompts.front() else {
        return;
    };
    let last = p.choices().len() - 1;
    match p.choice {
        0 => answer(s, true, fx),
        c if c == last => answer(s, false, fx),
        _ => remember(s, fx),
    }
}

fn remember(s: &mut ChatState, fx: &mut Vec<Effect>) {
    if let Some(p) = s.prompts.pop_front() {
        set_tool_status(s, &p, ToolStatus::Running);
        for sug in &p.ask.permission_suggestions {
            if sug.get("type").and_then(Value::as_str) == Some("setMode")
                && let Some(m) = sug.get("mode").and_then(Value::as_str)
            {
                s.status.permission_mode = m.to_owned();
            }
        }
        fx.push(Effect::Permission {
            request_id: p.request_id.clone(),
            answer: PermissionAnswer::Allow {
                updated_input: p.ask.input.clone(),
                remember: p.ask.permission_suggestions.clone(),
            },
        });
    }
}

fn answer(s: &mut ChatState, allow: bool, fx: &mut Vec<Effect>) {
    let Some(p) = s.prompts.pop_front() else {
        return;
    };
    let answer = if allow {
        set_tool_status(s, &p, ToolStatus::Running);
        PermissionAnswer::Allow {
            updated_input: p.ask.input.clone(),
            remember: Vec::new(),
        }
    } else {
        set_tool_status(s, &p, ToolStatus::Denied);
        // Deny and stop the turn, so the next prompt tells Claude what to do instead.
        PermissionAnswer::Deny {
            message: "The user doesn't want to proceed with this tool use. The tool use was rejected. STOP what you are doing and wait for the user to tell you how to proceed.".to_owned(),
            interrupt: true,
        }
    };
    fx.push(Effect::Permission {
        request_id: p.request_id,
        answer,
    });
}

fn set_tool_status(s: &mut ChatState, p: &Prompt, status: ToolStatus) {
    if let Some(id) = &p.ask.tool_use_id
        && let Some(t) = s.transcript.tool_mut(id)
    {
        t.status = status;
    }
}

fn engine(s: &mut ChatState, e: EngineEvent, fx: &mut Vec<Effect>) {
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
            s.status.engine = EngineState::Ready;
            if let Some(m) = &info.current_permission_mode {
                s.status.permission_mode = m.clone();
            }
            s.status.version = info.claude_code_version.clone();
            // Until the first turn's init names the model, show what "default" resolves to.
            if s.status.model.is_empty()
                && let Some(m) = info
                    .models
                    .iter()
                    .find(|m| m.value == "default")
                    .and_then(|m| m.resolved_model.clone())
            {
                s.status.model = m;
            }
            s.init = Some(*info);
        }
        EngineEvent::Line(line) => on_line(s, *line, fx),
        EngineEvent::Garbage(line) => {
            s.transcript.push(Kind::Unsupported {
                kind: format!("non-JSON output: {}", crate::text::truncate(&line, 80)),
            });
        }
        EngineEvent::Restarting { attempt, .. } => {
            s.busy = false;
            drop_prompts(s);
            s.status.engine = EngineState::Restarting { attempt };
            s.transcript.notice(
                format!("Claude Code stopped unexpectedly; restarting it (attempt {attempt} of 3). Unanswered messages will be sent again."),
                Level::Warn,
            );
        }
        EngineEvent::Dead { stderr_tail } => {
            s.busy = false;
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
        }
        EngineEvent::Exited => s.status.engine = EngineState::Stopped,
    }
}

/// Prompts from a child that died can no longer be answered: drop them so they stop taking keys.
fn drop_prompts(s: &mut ChatState) {
    for p in std::mem::take(&mut s.prompts) {
        set_tool_status(s, &p, ToolStatus::Failed);
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn on_line(s: &mut ChatState, line: Inbound, _fx: &mut Vec<Effect>) {
    match line {
        Inbound::System(m) => {
            if let Some(init) = m.init() {
                s.status.model = init.model;
                if !init.permission_mode.is_empty() {
                    s.status.permission_mode = init.permission_mode;
                }
                s.status.session = m.session_id.clone();
                return;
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
                    if let Some(text) = m.message() {
                        s.transcript.notice(text.to_owned(), Level::Info);
                    }
                }
                "compact_boundary" => s.transcript.notice("Conversation compacted", Level::Info),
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
            if let Some(m) = &a.message.model
                && a.parent_tool_use_id.is_none()
                && m != "<synthetic>"
            {
                s.status.model = m.clone();
            }
            s.transcript
                .on_assistant(a.parent_tool_use_id.as_deref(), &a.message);
        }
        Inbound::User(u) => {
            if !u.is_replay {
                s.transcript.on_user(&u);
            }
        }
        Inbound::Result(r) => {
            s.busy = false;
            s.status.activity = None;
            if let Some(u) = &r.usage {
                s.status.input_tokens =
                    u.input_tokens + u.cache_read_input_tokens + u.cache_creation_input_tokens;
                s.status.output_tokens += u.output_tokens;
            }
            if let Some(c) = r.total_cost_usd {
                s.status.cost_usd += c;
            }
            if r.is_error
                && let Some(text) = &r.result
            {
                s.transcript.notice(text.clone(), Level::Error);
            }
        }
        Inbound::ControlRequest(req) => {
            if let ControlIn::CanUseTool(ask) = req.request {
                if let Some(id) = &ask.tool_use_id
                    && let Some(t) = s.transcript.tool_mut(id)
                {
                    t.status = ToolStatus::Asking;
                }
                s.scroll = 0;
                s.prompts.push_back(Prompt {
                    request_id: req.request_id,
                    ask,
                    choice: 0,
                    shown_ms: s.now_ms,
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
            // Each unknown type is shown once, so a chatty new event cannot flood the screen.
            if !QUIET_TYPES.contains(&kind.as_str()) && s.unknown_seen.insert(kind.clone()) {
                s.transcript.push(Kind::Unsupported { kind });
            }
        }
    }
}
