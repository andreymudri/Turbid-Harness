//! The chat as a state machine: [`update`] takes a [`Msg`] (a key, a paste, an engine event)
//! and returns [`Effect`]s for the loop to carry out. Nothing here does I/O, so every behaviour
//! is a plain unit test.

use crate::commands::{self, Entry, PickItem, PickKind, Picker};
use crate::input::Input;
use crate::run::{RelaunchRequest, RouteChoice};
use crate::sessions::{HistoryItem, SessionInfo, SessionRoute};
use crate::transcript::{Kind, Level, ToolStatus, Transcript};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::Value;
use std::collections::VecDeque;
use turbid_engine::EngineEvent;
use turbid_engine::protocol::{
    CanUseTool, ContentBlock, ControlIn, ControlOut, Inbound, InitInfo, PERMISSION_MODES,
    PermissionAnswer, out,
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
    /// Tokens in the context at the last answer (prompt, cache and output).
    pub context_tokens: u64,
    /// The context window Claude Code reported for the model on the last result, if any.
    pub context_window: Option<u64>,
    pub session: Option<String>,
    pub version: Option<String>,
    /// The folder Claude Code runs in (`system/init`), for the risk of a command.
    pub cwd: String,
    /// What Claude Code says fills the context (`get_context_usage`, the source of its own
    /// `/context`): the only window and total the chat trusts.
    pub context_usage: Option<ContextUsage>,
}

/// Claude Code's answer to `get_context_usage`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ContextUsage {
    pub total: u64,
    pub max: u64,
    pub percentage: f64,
    pub parts: Vec<ContextPart>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextPart {
    pub name: String,
    pub tokens: u64,
    /// `used`, `free`, `buffer` or `deferred`.
    pub kind: String,
}

impl ContextUsage {
    /// `None` when the answer does not have a window.
    pub fn parse(v: &Value) -> Option<Self> {
        let n = |k: &str| v.get(k).and_then(Value::as_u64);
        let max = n("maxTokens").filter(|m| *m > 0)?;
        let total = n("totalTokens").unwrap_or(0);
        let parts: Vec<ContextPart> = v
            .get("categories")
            .and_then(Value::as_array)
            .map(|cs| {
                cs.iter()
                    .filter_map(|c| {
                        let name = c.get("name").and_then(Value::as_str)?.to_owned();
                        let tokens = c.get("tokens").and_then(Value::as_u64).unwrap_or(0);
                        let kind = c
                            .get("kind")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                // An older Claude Code: classify by the name it uses.
                                let l = name.to_lowercase();
                                if l.contains("free") {
                                    "free"
                                } else if l.contains("buffer") {
                                    "buffer"
                                } else {
                                    "used"
                                }
                                .to_owned()
                            });
                        Some(ContextPart { name, tokens, kind })
                    })
                    .collect()
            })
            .unwrap_or_default();
        // The rows say which window they were cut from: what is used, the compaction reserve
        // and the free space add up to it. `/context` prints that window, which can be lower
        // than `maxTokens` (a window the CLI gives the next request); so the meter takes the
        // rows whenever they add up to something.
        let sum = |k: &str| -> u64 { parts.iter().filter(|p| p.kind == k).map(|p| p.tokens).sum() };
        let used = sum("used");
        let window = used + sum("buffer") + sum("free");
        let has_free = parts.iter().any(|p| p.kind == "free");
        let (total, max) = if has_free && window > 0 {
            (used, window)
        } else {
            (total, max)
        };
        let percentage = total as f64 * 100.0 / max as f64;
        Some(Self {
            total,
            max,
            percentage,
            parts,
        })
    }
}

/// What a mouse click on a part of the screen does.
#[derive(Debug, Clone, PartialEq)]
pub enum Click {
    /// A permission choice.
    Choice(usize),
    /// A row of the question picker's current tab.
    AskRow(usize),
    /// A tab of the question picker.
    AskTab(usize),
    /// Open or close the tool group or fold starting at this block.
    Toggle(usize),
    /// Show or hide every detail (Ctrl+O).
    Detail,
    /// The status bar's route, model, mode and context blocks.
    Route,
    Model,
    Mode,
    Context,
    /// An item of the `/` or `@` menu.
    Menu(usize),
    /// A file or URL to open.
    Open(String),
    /// The right column's thinking box: show it whole or not.
    Thinking,
}

/// A clickable area, drawn this frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub click: Click,
}

impl Hit {
    pub fn contains(&self, col: u16, row: u16) -> bool {
        col >= self.x && col < self.x + self.w && row >= self.y && row < self.y + self.h
    }
}

/// Text being selected with the mouse, in screen cells: from where the button went down to
/// where it is now, within the columns of the area it started in (the conversation or the
/// right column).
#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    pub from: (u16, u16),
    pub to: (u16, u16),
    /// The first and last-plus-one column it may cover.
    pub cols: (u16, u16),
    /// The pointer moved with the button down: a selection, not a click.
    pub moved: bool,
    /// The button came up: the text was copied, the highlight stays until the next key or click.
    pub done: bool,
}

impl Selection {
    /// Start and end in reading order, each `(col, row)`.
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let (a, b) = (self.from, self.to);
        if (a.1, a.0) <= (b.1, b.0) {
            (a, b)
        } else {
            (b, a)
        }
    }

    /// Whether the cell at `(col, row)` is inside.
    pub fn covers(&self, col: u16, row: u16) -> bool {
        let (a, b) = self.ordered();
        if col < self.cols.0 || col >= self.cols.1 || row < a.1 || row > b.1 {
            return false;
        }
        (row > a.1 || col >= a.0) && (row < b.1 || col <= b.0)
    }

    /// The selected text out of the screen's rows (one string per cell), each line's trailing
    /// blanks dropped and the conversation's rail left out.
    pub fn text(&self, screen: &[Vec<String>]) -> String {
        let (a, b) = self.ordered();
        let mut lines = Vec::new();
        for row in a.1..=b.1 {
            let Some(cells) = screen.get(usize::from(row)) else {
                break;
            };
            let lo = if row == a.1 { a.0 } else { self.cols.0 }.max(self.cols.0);
            let hi = if row == b.1 { b.0 + 1 } else { self.cols.1 }.min(self.cols.1);
            let mut line: String = (lo..hi)
                .filter_map(|c| cells.get(usize::from(c)))
                .map(String::as_str)
                .collect();
            if self.cols.0 == 0 && lo == 0 {
                for rail in ["┃ ", "│ ", "┃", "│"] {
                    if let Some(rest) = line.strip_prefix(rail) {
                        line = rest.to_owned();
                        break;
                    }
                }
            }
            lines.push(line.trim_end().to_owned());
        }
        lines.join("\n")
    }
}

/// A permission request waiting for an answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    pub request_id: String,
    pub ask: CanUseTool,
    pub choice: usize,
    /// `now_ms` when the prompt appeared; allow keys work [`PROMPT_ARM_MS`] later.
    pub shown_ms: u64,
    /// `AskUserQuestion`: the picker that answers it, instead of allow and deny.
    pub picker: Option<crate::ask::Ask>,
}

impl Prompt {
    /// Claude asks to leave plan mode with a plan.
    pub fn is_plan(&self) -> bool {
        self.ask.tool_name == "ExitPlanMode"
    }

    /// The choices offered: allow once, allow and remember (when Claude Code proposed rules),
    /// and deny.
    pub fn choices(&self) -> Vec<String> {
        if self.is_plan() {
            return vec![
                "Yes, and auto-accept edits".to_owned(),
                "Yes, and manually approve edits".to_owned(),
                "No, keep planning (esc)".to_owned(),
            ];
        }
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
    /// The sessions `/resume` offers, newest first.
    Sessions(Vec<SessionInfo>),
    /// The messages of a resumed session, to show again.
    History(Vec<HistoryItem>),
    /// The project's files, for `@`.
    Files(Vec<String>),
    /// A warning from the event loop itself.
    Notice(String),
    /// Information from the event loop itself (an export written, the hooks listed).
    Info(String),
    /// The clipboard's image as a block, or why there is none.
    ClipboardImage(Result<Value, String>),
    /// A mouse button pressed, dragged or released at a cell.
    Mouse {
        kind: MouseKind,
        col: u16,
        row: u16,
    },
    /// Claude Code's answer to `get_context_usage`, for the session it was asked in.
    ContextUsage {
        epoch: u64,
        usage: Result<Value, String>,
    },
    /// The input as the editor left it (Ctrl+G).
    Edited(String),
    /// A `!` command finished.
    ShellDone {
        epoch: u64,
        cmd: String,
        output: String,
        code: Option<i32>,
    },
    /// The terminal gained (`true`) or lost focus.
    Focus(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Down,
    Drag,
    Up,
}

/// The right column's width bounds; the transcript keeps at least `TRANSCRIPT_MIN` columns.
pub const SIDE_MIN: usize = 24;
pub const SIDE_DEFAULT: usize = 34;
pub const TRANSCRIPT_MIN: usize = 60;

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    Send(Outgoing),
    Permission {
        request_id: String,
        answer: PermissionAnswer,
    },
    Control(ControlOut),
    /// Ask Claude Code what fills the context (answered with [`Msg::ContextUsage`]).
    AskContextUsage(u64),
    /// Open a file in the editor (`path` or `path:line`) or a URL in the browser.
    Open(String),
    Quit,
    /// Put text on the clipboard.
    Copy(String),
    Suspend,
    /// Prepare `request` and restart Claude Code on it. With `new_chat`, the engine drops
    /// whatever the old chat still had pending (a local → Claude switch, `/clear`, a resume).
    Relaunch {
        request: RelaunchRequest,
        new_chat: bool,
    },
    /// List the sessions for `/resume` (answered with [`Msg::Sessions`]).
    LoadSessions,
    /// Read a resumed session's messages (answered with [`Msg::History`]).
    LoadHistory(std::path::PathBuf),
    /// Open the management screens (F2).
    Manage,
    /// List the project's files for `@` (answered with [`Msg::Files`]).
    LoadFiles,
    /// Read an image from the clipboard (answered with [`Msg::ClipboardImage`]).
    ReadClipboard,
    /// Remember the right column's width and whether it is hidden, for the next run.
    SaveLayout {
        side_width: usize,
        side_hidden: bool,
    },
    /// Open a CLAUDE.md in the editor (`/memory`).
    EditMemory(crate::parity::Memory),
    /// Open the input in the editor (Ctrl+G); answered with [`Msg::Edited`].
    EditInput(String),
    /// Run a `!` command in the project folder; answered with [`Msg::ShellDone`].
    RunShell {
        epoch: u64,
        cmd: String,
    },
    /// Write the conversation (`/export`); no path: a dated file in the project folder.
    Export {
        path: Option<String>,
        markdown: String,
    },
    /// List the hooks of Claude Code's settings files (`/hooks`), answered with a notice.
    LoadHooks,
    /// Tell the user, through the terminal (bell and OSC 9), that something needs them.
    Notify(String),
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
    /// A Claude Code version outside the tested range was already pointed out.
    version_noted: bool,
    /// Unknown line types already shown once.
    unknown_seen: std::collections::HashSet<String>,
    /// An open picker (model, permission mode, route, session).
    pub picker: Option<Picker>,
    /// The highlighted row of the `/` menu.
    pub menu_sel: usize,
    /// Esc closed the menu; it opens again when the input changes.
    menu_dismissed: bool,
    /// Routes Ctrl+T and `/route` switch between: `claude` (unless local-only) and
    /// `local:<backend>` for each enabled backend.
    pub routes: Vec<String>,
    /// A `turbid run --local` run: Claude is never offered.
    pub local_only: bool,
    /// The sessions last listed for `/resume`.
    sessions: Vec<SessionInfo>,
    /// Claude's task list: as its last `TodoWrite` left it, or built from `TaskCreate`,
    /// `TaskUpdate` and `TaskList`.
    pub todos: Vec<Todo>,
    /// `TaskCreate` calls waiting for their result, which says the new task's id.
    task_creates: Vec<(String, Todo)>,
    /// `TaskList` calls waiting for their result, which holds the whole list.
    task_lists: Vec<String>,
    /// Output tokens of the running turn, from each message's usage.
    pub turn_out_tokens: u64,
    /// Tools Claude called that have no result yet: id, what to call them, since when.
    pub running_tools: Vec<(String, String, u64)>,
    /// Esc was pressed on an empty, idle input; a second Esc opens the rewind list.
    esc_armed: bool,
    /// The route a relaunch asked for, until it attaches or fails.
    pub pending_route: Option<String>,
    /// A route has attached at least once, so an engine is running.
    ever_attached: bool,
    /// Whether the relaunch being prepared (`pending_route`) continues the same session.
    pending_keeps_session: bool,
    /// Whether a turn was running when the pending relaunch was asked for: a failed switch
    /// leaves that child running, so the turn still is.
    busy_before_switch: bool,
    /// Relaunches handed to the engine whose `EngineEvent::Switched` has not come yet, oldest
    /// first: whether each continues the same session. Until the front one's `Switched`, the
    /// lines are the old child's.
    undrained: std::collections::VecDeque<bool>,
    /// Folders added with `/add-dir`, passed to every later launch as `--add-dir`.
    pub add_dirs: Vec<String>,
    /// Those of [`Self::add_dirs`] added on a route that may be local: never passed to a
    /// launch that is not known to be local (the privacy rule).
    local_dirs: Vec<String>,
    /// Local folders taken out for a launch that may be Claude's, until it attaches: a switch
    /// that fails, or goes back to a local route meanwhile, gets them back.
    held_dirs: Vec<String>,
    /// `!` command output waiting to go with the next message.
    pub shell_context: Vec<String>,
    /// Bumped when a new conversation starts: a `!` command's output from before is dropped.
    shell_epoch: u64,
    /// Whether the terminal has focus, once it said (focus reporting); `None` before.
    pub focused: Option<bool>,
    /// The project's files for `@`, once listed.
    pub files: Option<Vec<String>>,
    pub mention_sel: usize,
    mention_dismissed: bool,
    /// Image blocks attached to the message being typed; `[image N]` in the text is the Nth.
    pub images: Vec<Value>,
    /// An open transcript search (Ctrl+F).
    pub search: Option<crate::search::Search>,
    /// A clipboard read (Ctrl+V) is under way for this conversation and route; a relaunch
    /// voids it, so an answer arriving after a switch is not attached to the new route.
    clipboard_pending: bool,
    /// A block to bring into view at the next draw.
    pub scroll_to: Option<usize>,
    /// The working directory's name and git branch, for the header.
    pub project: String,
    pub branch: Option<String>,
    /// The right column's chosen width (Alt+, and Alt+. or dragging its edge) and Alt+P.
    pub side_width: usize,
    pub side_hidden: bool,
    /// Where the right column starts on screen, as last drawn (for the mouse).
    pub side_at: Option<u16>,
    side_drag: bool,
    /// What can be clicked, as last drawn.
    pub hits: Vec<Hit>,
    /// The model picked with `/model`, kept for every later Claude launch of this chat (`/clear`,
    /// `/resume`, a switch back from local), as Claude Code's own `/clear` keeps it.
    pub chosen_model: Option<String>,
    /// The permission mode when a relaunch was asked for, put back once the new child is ready.
    keep_mode: Option<String>,
    /// Text being selected with the mouse, or the last one copied.
    pub selection: Option<Selection>,
    /// The screen as last drawn, one string per cell; kept only while selecting.
    pub screen: Vec<Vec<String>>,
    /// A short note in the status bar until the given time (`copied 120 characters`).
    pub flash: Option<(String, u64)>,
    /// The last frame showed the working line and the task list above the input, so the
    /// status bar does not repeat it.
    pub work_shown: bool,
    /// Bumped on every relaunch, so a context answer for an old child is dropped.
    pub context_epoch: u64,
    /// The right column's thinking box shows the whole text (a click toggles it).
    pub thinking_open: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Todo {
    /// The task's id from `TaskCreate` (`#3`); empty for a `TodoWrite` item.
    pub id: String,
    pub content: String,
    /// `pending`, `in_progress` or `completed`.
    pub status: String,
    pub active_form: String,
}

impl Todo {
    /// The `todos` of a `TodoWrite` input.
    pub fn list(input: &Value) -> Vec<Self> {
        let get = |t: &Value, k: &str| {
            t.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        input
            .get("todos")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|t| Self {
                        id: String::new(),
                        content: get(t, "content"),
                        status: get(t, "status"),
                        active_form: get(t, "activeForm"),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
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
                context_tokens: 0,
                context_window: None,
                session: None,
                version: None,
                cwd: String::new(),
                context_usage: None,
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
            version_noted: false,
            unknown_seen: std::collections::HashSet::new(),
            picker: None,
            menu_sel: 0,
            menu_dismissed: false,
            routes: vec!["claude".to_owned()],
            local_only: false,
            sessions: Vec::new(),
            todos: Vec::new(),
            task_creates: Vec::new(),
            task_lists: Vec::new(),
            turn_out_tokens: 0,
            running_tools: Vec::new(),
            esc_armed: false,
            pending_route: None,
            ever_attached: false,
            pending_keeps_session: false,
            busy_before_switch: false,
            undrained: std::collections::VecDeque::new(),
            add_dirs: Vec::new(),
            local_dirs: Vec::new(),
            held_dirs: Vec::new(),
            shell_context: Vec::new(),
            shell_epoch: 0,
            focused: None,
            files: None,
            mention_sel: 0,
            mention_dismissed: false,
            images: Vec::new(),
            search: None,
            scroll_to: None,
            clipboard_pending: false,
            project: String::new(),
            branch: None,
            side_width: SIDE_DEFAULT,
            side_hidden: false,
            side_at: None,
            hits: Vec::new(),
            chosen_model: None,
            keep_mode: None,
            selection: None,
            screen: Vec::new(),
            flash: None,
            work_shown: false,
            context_epoch: 0,
            thinking_open: false,
            side_drag: false,
        }
    }

    /// The `@` menu when the word at the cursor starts with `@`: where the word starts and the
    /// matching files.
    pub fn mentions(&self) -> Option<(usize, Vec<usize>)> {
        if self.mention_dismissed || self.picker.is_some() || !self.prompts.is_empty() {
            return None;
        }
        let (start, tok) = self.input.token_at_cursor('@')?;
        let files = self.files.as_ref()?;
        let q = tok.trim_start_matches('@').trim_start_matches('"');
        Some((start, crate::mentions::matches(files, q)))
    }

    /// The route the conversation is on, or is about to be on.
    pub fn target_route(&self) -> &str {
        self.pending_route.as_deref().unwrap_or(&self.status.route)
    }

    /// The `/` menu, when it is open: every command and the indexes matching what is typed.
    pub fn menu(&self) -> Option<(Vec<Entry>, Vec<usize>)> {
        if self.menu_dismissed || self.picker.is_some() || !self.prompts.is_empty() {
            return None;
        }
        let text = self.input.text();
        let query = text.strip_prefix('/')?;
        if query.chars().any(char::is_whitespace) || query.contains('/') {
            return None;
        }
        let entries = commands::entries(self.init.as_ref());
        let matches = commands::filter(&entries, query);
        Some((entries, matches))
    }

    pub fn quit_armed(&self) -> bool {
        self.quit_armed.is_some()
    }

    /// Whether the screen changes on its own (spinner, quit hint), so the loop keeps ticking.
    pub fn animating(&self) -> bool {
        self.busy
            || self.quit_armed.is_some()
            || self
                .flash
                .as_ref()
                .is_some_and(|(_, until)| self.now_ms < *until)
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
        let route = self.target_route().to_owned();
        // No Claude Code started yet and none is coming (the first launch failed): a queued
        // message would wait forever, so it is shown as not sent.
        let nowhere = !self.attached && matches!(self.status.engine, EngineState::Dead(_));
        self.transcript
            .begin_turn(maybe_local(&route), route_label(&route), self.now_ms);
        self.transcript.push(Kind::User {
            text: o.text.clone(),
            images,
            queued: !self.attached && !nowhere,
            dropped: nowhere,
        });
        if nowhere {
            self.scroll = 0;
            self.transcript.notice(
                "Message not sent: Claude Code is not running. Fix the error above, then /route to start it.",
                Level::Warn,
            );
            return;
        }
        self.scroll = 0;
        if self.attached && matches!(self.status.engine, EngineState::Dead(_)) {
            // Nothing runs: the engine keeps it for the next start of this chat. Not busy, so
            // Ctrl+C still quits.
            self.busy_since_ms = self.now_ms;
            effects.push(Effect::Send(o));
            self.transcript.notice(
                "Claude Code is not running; the message is kept and sent when it starts again."
                    .to_owned(),
                Level::Warn,
            );
        } else if self.attached {
            if !self.busy {
                self.turn_out_tokens = 0;
            }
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
        if let Some((name, args)) = commands::parse(&text)
            && commands::NATIVE.iter().any(|(n, _, _)| *n == name)
        {
            native(self, name, args, effects);
            return;
        }
        if let Some((name, _)) = commands::parse(&text)
            && let Some((_, why)) = crate::parity::NOT_IN_TURBID
                .iter()
                .find(|(n, _)| *n == name)
        {
            self.transcript
                .notice(format!("/{name}: {why}"), Level::Info);
            return;
        }
        // `!command`: run it here; its output goes with the next message.
        if let Some(cmd) = text.strip_prefix('!').map(str::trim)
            && !cmd.is_empty()
        {
            self.transcript.notice(format!("! {cmd}"), Level::Info);
            effects.push(Effect::RunShell {
                epoch: self.shell_epoch,
                cmd: cmd.to_owned(),
            });
            return;
        }
        // A Claude Code command: no trailing blank left by the menu.
        let text = if text.starts_with('/') {
            text.trim_end().to_owned()
        } else {
            text
        };
        // Output of `!` commands run since the last message goes first, as Claude Code does.
        // Kept for later when nothing runs to take the message (it is shown as not sent).
        let nowhere = !self.attached && matches!(self.status.engine, EngineState::Dead(_));
        let sent_text = if self.shell_context.is_empty() || nowhere {
            text.clone()
        } else {
            let ctx = std::mem::take(&mut self.shell_context).join("\n\n");
            format!("{ctx}\n\n{text}")
        };
        let mut content = vec![out::text(&sent_text)];
        // Each `[image N]` still in the text sends the Nth attached image.
        for (i, block) in std::mem::take(&mut self.images).into_iter().enumerate() {
            if text.contains(&format!("[image {}]", i + 1)) {
                content.push(block);
            }
        }
        let o = Outgoing { content, text };
        self.send(o, effects);
    }
}

/// Take the prompt at the front off the queue. The next one is armed from now: it only now
/// takes the place where the user's eyes and pointer are, so a double click or a repeated key
/// meant for the answered prompt never answers it.
fn pop_prompt(s: &mut ChatState) -> Option<Prompt> {
    let p = s.prompts.pop_front();
    if let Some(next) = s.prompts.front_mut() {
        next.shown_ms = s.now_ms;
    }
    p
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
        Msg::Scroll(d) => {
            // The text moves under a selection: it ends.
            s.selection = None;
            s.screen.clear();
            scroll(s, d);
        }
        Msg::Paste(text) => {
            if s.prompts.is_empty() && s.picker.is_none() {
                match crate::images::pasted_path(&text).map(|p| crate::images::load(&p)) {
                    Some(Ok(block)) => attach_image(s, block),
                    Some(Err(e)) => s
                        .transcript
                        .notice(format!("Image not attached: {e}"), Level::Warn),
                    None => s.input.insert(&text),
                }
            }
        }
        Msg::Key(k) => {
            // A key ends a selection's highlight. Ctrl+C right after selecting means "copy",
            // as in a terminal: the text is already on the clipboard, so it interrupts nothing.
            let copied = s.selection.take().is_some_and(|x| x.done);
            s.screen.clear();
            let ctrl_c =
                k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
            if !(copied && ctrl_c) {
                key(s, k, &mut fx);
            }
        }

        Msg::Attached { route, notes } => {
            // A question the old child asked can no longer be answered: the answer would go
            // to the new one.
            drop_prompts(s);
            // On a route that may be Claude's, folders held back stay out for good.
            if !route.starts_with("local:") {
                s.held_dirs.clear();
            }
            // Tool calls of the old child get no result now; a new session starts its own
            // task list (Claude Code numbers it from 1 again).
            s.task_creates.clear();
            s.task_lists.clear();
            s.running_tools.clear();
            if s.pending_route.is_none() || !s.pending_keeps_session {
                s.todos.clear();
            }
            // run.rs relaunches the engine (or starts one and says Switched at once) here.
            if s.pending_route.is_some() {
                s.undrained.push_back(s.pending_keeps_session);
            } else {
                s.undrained.push_back(false);
            }
            s.attached = true;
            s.ever_attached = true;
            s.pending_route = None;
            s.transcript.local = maybe_local(&route);
            s.transcript.session_started();
            s.status.route = route;
            s.status.context_window = None;
            s.status.context_usage = None;
            s.context_epoch += 1;
            s.status.engine = EngineState::Booting;
            for n in notes {
                s.transcript
                    .notice(n.trim_start_matches("turbid: ").to_owned(), Level::Info);
            }
            for o in std::mem::take(&mut s.queue) {
                s.transcript.sent();
                if !s.busy {
                    s.turn_out_tokens = 0;
                }
                s.busy = true;
                s.busy_since_ms = s.now_ms;
                fx.push(Effect::Send(o));
            }
        }
        Msg::AttachFailed(e) => {
            let wanted = s.pending_route.take();
            s.transcript.notice(e.clone(), Level::Error);
            if s.ever_attached {
                // The switch failed; the earlier Claude Code is still running on its route.
                // What was typed for the new route is not sent anywhere else.
                let dropped = std::mem::take(&mut s.queue).len();
                s.transcript.drop_queued();
                if !s.images.is_empty() {
                    s.images.clear();
                    s.transcript.notice(
                        "Images attached for the route that failed were dropped",
                        Level::Info,
                    );
                }
                // Still on a local route: its folders are its own again.
                if s.status.route.starts_with("local:") {
                    restore_held_dirs(s);
                }
                // `!` output run for the route that failed (or still running) goes nowhere.
                s.shell_epoch += 1;
                if !std::mem::take(&mut s.shell_context).is_empty() {
                    s.transcript.notice(
                        "Output of ! commands run for the route that failed was dropped",
                        Level::Info,
                    );
                }
                s.attached = true;
                s.busy = s.busy_before_switch;
                // Unless the old child crashed or died meanwhile, it is still up.
                if matches!(s.status.engine, EngineState::Preparing) {
                    s.status.engine = EngineState::Ready;
                }
                s.transcript.local = maybe_local(&s.status.route);
                // A switch to a new session that failed: the old session goes on.
                s.transcript.session_failed();
                s.transcript.leave(format!(
                    "could not switch to {}",
                    wanted.as_deref().unwrap_or("the new route")
                ));
                s.transcript.notice(
                    format!(
                        "Could not switch to {}; still on {}{}",
                        wanted.as_deref().unwrap_or("the new route"),
                        s.status.route,
                        if dropped > 0 {
                            format!(" ({dropped} message(s) typed meanwhile were not sent)")
                        } else {
                            String::new()
                        }
                    ),
                    Level::Warn,
                );
            } else {
                s.status.engine = EngineState::Dead(e);
                // Nothing will take what was typed while the route was being prepared.
                let dropped = std::mem::take(&mut s.queue).len();
                s.transcript.drop_queued();
                s.images.clear();
                if dropped > 0 {
                    s.transcript.notice(
                        format!("{dropped} message(s) typed meanwhile were not sent."),
                        Level::Warn,
                    );
                }
            }
        }
        Msg::Sessions(list) => open_sessions(s, list),
        Msg::Files(f) => s.files = Some(f),
        Msg::ClipboardImage(r) if s.clipboard_pending => {
            s.clipboard_pending = false;
            match r {
                Ok(block) => attach_image(s, block),
                Err(e) => s.transcript.notice(e, Level::Warn),
            }
        }
        // Read before a switch: not for this route.
        Msg::ClipboardImage(_) => {}
        Msg::Notice(t) => s.transcript.notice(t, Level::Warn),
        Msg::Info(t) => s.transcript.notice(t, Level::Info),
        Msg::Edited(text) => s.input.set(&text),
        Msg::ShellDone {
            epoch,
            cmd,
            output,
            code,
        } => {
            if epoch == s.shell_epoch {
                let shown: Vec<&str> = output.lines().take(20).collect();
                let more = output.lines().count().saturating_sub(shown.len());
                let mut text = shown.join("\n");
                if more > 0 {
                    text.push_str(&format!("\n… {more} more lines"));
                }
                if text.is_empty() {
                    text = "(no output)".to_owned();
                }
                let exit = code
                    .filter(|c| *c != 0)
                    .map(|c| format!(" (exit {c})"))
                    .unwrap_or_default();
                s.transcript.notice(
                    format!("{text}\n↳ goes with your next message{exit}"),
                    if exit.is_empty() {
                        Level::Info
                    } else {
                        Level::Warn
                    },
                );
                s.shell_context.push(crate::parity::shell_context(
                    &cmd,
                    &crate::parity::cap(&output),
                    code,
                ));
            }
        }
        Msg::Focus(f) => s.focused = Some(f),
        Msg::ContextUsage { epoch, usage } => {
            if epoch == s.context_epoch
                && let Ok(v) = usage
                && let Some(u) = ContextUsage::parse(&v)
            {
                s.status.context_tokens = u.total;
                s.status.context_window = Some(u.max);
                s.status.context_usage = Some(u);
            }
        }
        Msg::Mouse { kind, col, row } => match kind {
            // The panel's edge: its blank column or the box border next to it.
            MouseKind::Down => {
                s.side_drag = s.side_at.is_some_and(|x| col == x || col == x + 1);
                s.selection = None;
                s.screen.clear();
                if !s.side_drag {
                    // A click acts when the button comes up without moving; moving selects.
                    let w = s.size.0.max(1);
                    let cols = match s.side_at {
                        Some(x) if col < x => (0, x),
                        Some(x) => (x, w),
                        None => (0, w),
                    };
                    s.selection = Some(Selection {
                        from: (col, row),
                        to: (col, row),
                        cols,
                        moved: false,
                        done: false,
                    });
                }
            }
            MouseKind::Drag if s.side_drag => {
                set_side_width(s, usize::from(s.size.0).saturating_sub(usize::from(col)));
            }
            MouseKind::Drag => {
                if let Some(sel) = s.selection.as_mut().filter(|x| !x.done) {
                    sel.to = (col, row);
                    sel.moved |= sel.to != sel.from;
                }
            }
            MouseKind::Up if s.side_drag => {
                s.side_drag = false;
                fx.push(save_layout(s));
            }
            MouseKind::Up => {
                let Some(mut sel) = s.selection.take().filter(|x| !x.done) else {
                    return fx;
                };
                if sel.moved {
                    sel.to = (col, row);
                    sel.done = true;
                    let text = sel.text(&s.screen);
                    s.screen.clear();
                    if !text.trim().is_empty() {
                        let n = text.chars().count();
                        s.flash = Some((
                            format!("copied {n} character{}", if n == 1 { "" } else { "s" }),
                            s.now_ms + 3_000,
                        ));
                        fx.push(Effect::Copy(text));
                    }
                    s.selection = Some(sel);
                } else {
                    s.screen.clear();
                    let (x, y) = sel.from;
                    if let Some(hit) = s.hits.iter().find(|h| h.contains(x, y)).cloned() {
                        click(s, hit.click, &mut fx);
                    }
                }
            }
        },
        Msg::History(items) => {
            let n = items.len();
            for it in items {
                match it {
                    HistoryItem::User(text) => s.transcript.push(Kind::User {
                        text,
                        images: 0,
                        queued: false,
                        dropped: false,
                    }),
                    HistoryItem::Assistant(text) => s.transcript.push(Kind::Assistant {
                        text,
                        streaming: false,
                    }),
                };
            }
            s.transcript.history_loaded();
            s.transcript
                .notice(format!("{n} earlier messages shown"), Level::Info);
        }
        // Until the engine lets go of the old Claude Code (after the new route attached and
        // the old child's last lines were drained), what it says belongs to the conversation
        // being left, never to the one starting.
        Msg::Engine(EngineEvent::Line(l)) if !old_line_kept(s, &l) => {
            // The child being left finished its turn while the switch was prepared: if the
            // switch fails, nothing is running any more.
            if s.undrained.is_empty() && matches!(*l, Inbound::Result(_)) {
                s.busy_before_switch = false;
            }
        }
        Msg::Engine(EngineEvent::Switched) => {
            s.undrained.pop_front();
        }
        Msg::Engine(e) => engine(s, e, &mut fx),
    }
    // Images go with the text that names them; an empty input names none.
    if s.input.is_empty() {
        s.images.clear();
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
        KeyCode::F(2) => {
            fx.push(Effect::Manage);
            return;
        }
        KeyCode::Char(',' | '<') if alt && !ctrl => {
            set_side_width(s, s.side_width.saturating_sub(2));
            s.side_hidden = false;
            fx.push(save_layout(s));
            return;
        }
        KeyCode::Char('.' | '>') if alt && !ctrl => {
            set_side_width(s, s.side_width + 2);
            s.side_hidden = false;
            fx.push(save_layout(s));
            return;
        }
        KeyCode::Char('p') if alt && !ctrl => {
            s.side_hidden = !s.side_hidden;
            fx.push(save_layout(s));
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
    if s.picker.is_some() {
        picker_key(s, k, fx);
        return;
    }
    if s.search.is_some() {
        search_key(s, k);
        return;
    }
    if k.code == KeyCode::Char('t') && ctrl {
        cycle_route(s, fx);
        return;
    }
    if k.code == KeyCode::Char('g') && ctrl {
        fx.push(Effect::EditInput(s.input.text().to_owned()));
        return;
    }
    if k.code == KeyCode::Char('r') && ctrl {
        open_history(s);
        return;
    }
    if k.code == KeyCode::Char('f') && ctrl {
        s.search = Some(crate::search::Search::default());
        return;
    }
    if k.code == KeyCode::Char('v') && ctrl {
        s.clipboard_pending = true;
        fx.push(Effect::ReadClipboard);
        return;
    }
    if let Some((start, matches)) = s.mentions() {
        let n = matches.len();
        match k.code {
            KeyCode::Up if n > 0 => {
                s.mention_sel = (s.mention_sel + n - 1) % n;
                return;
            }
            KeyCode::Down if n > 0 => {
                s.mention_sel = (s.mention_sel + 1) % n;
                return;
            }
            KeyCode::Esc => {
                s.mention_dismissed = true;
                return;
            }
            KeyCode::Tab | KeyCode::Enter if n > 0 && !shift && !alt => {
                let path = s
                    .files
                    .as_ref()
                    .and_then(|f| f.get(matches[s.mention_sel.min(n - 1)]))
                    .cloned()
                    .unwrap_or_default();
                s.input
                    .replace_token(start, &crate::mentions::mention(&path));
                s.mention_sel = 0;
                return;
            }
            _ => {}
        }
    }
    if let Some((entries, matches)) = s.menu() {
        let n = matches.len();
        match k.code {
            KeyCode::Up if n > 0 => {
                s.menu_sel = (s.menu_sel + n - 1) % n;
                return;
            }
            KeyCode::Down if n > 0 => {
                s.menu_sel = (s.menu_sel + 1) % n;
                return;
            }
            KeyCode::Esc => {
                s.menu_dismissed = true;
                return;
            }
            KeyCode::Tab | KeyCode::Enter if n > 0 && !shift && !alt => {
                let e = &entries[matches[s.menu_sel.min(n - 1)]];
                s.input.clear();
                s.input.insert(&format!("/{} ", e.name));
                s.menu_sel = 0;
                // Enter runs it, unless it wants arguments Turbid cannot ask for.
                if k.code == KeyCode::Enter && (e.native || e.hint.is_empty()) {
                    s.submit(fx);
                }
                return;
            }
            _ => {}
        }
    }
    let before = s.input.text().to_owned();
    if k.code != KeyCode::Esc {
        s.esc_armed = false;
    }

    // Folded tool runs and turns: Alt+Up/Down select one, Enter opens or closes it, Esc lets go.
    match k.code {
        KeyCode::Up | KeyCode::Down if alt => {
            select_fold(s, k.code == KeyCode::Up);
            return;
        }
        KeyCode::Enter if !shift && !alt && s.input.is_empty() => {
            if let Some(i) = s.transcript.selected {
                s.scroll_to = Some(s.transcript.toggle(i));
                return;
            }
        }
        KeyCode::Esc if s.transcript.selected.is_some() => {
            s.transcript.selected = None;
            return;
        }
        _ => {}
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
            } else if s.input.is_empty() && s.esc_armed {
                s.esc_armed = false;
                open_rewind(s);
            } else if s.input.is_empty() {
                s.esc_armed = true;
                return;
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
        KeyCode::Up | KeyCode::Down => {
            let before = s.input.text().to_owned();
            if k.code == KeyCode::Up {
                s.input.up();
            } else {
                s.input.down();
            }
            // A recalled prompt is other text: chips in it name nothing attached now.
            if s.input.text() != before {
                s.images.clear();
            }
        }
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
    if s.input.text() != before {
        s.menu_dismissed = false;
        s.menu_sel = 0;
        s.mention_dismissed = false;
        s.mention_sel = 0;
        if s.files.is_none() && s.input.token_at_cursor('@').is_some() {
            // Listed once, the first time an @ is typed.
            s.files = Some(Vec::new());
            fx.push(Effect::LoadFiles);
        }
        // An image chip deleted from the text drops its image.
        let text = s.input.text().to_owned();
        if !s.images.is_empty() && !text.contains("[image ") {
            s.images.clear();
        }
    }
}

/// A turn this long ends with a notification when the terminal does not report focus.
pub const NOTIFY_AFTER_MS: u64 = 30_000;

const HELP: &str = "Keys: Enter send · Shift+Enter or Ctrl+J or \\ newline · Esc interrupt · \
Ctrl+C clear, interrupt, then twice to quit · Ctrl+D quit · Ctrl+O details · Shift+Tab permission \
mode · Ctrl+T switch route · PgUp/PgDn scroll · Ctrl+Z suspend · @ attach a file · Ctrl+V paste \
an image · Ctrl+R earlier prompts · Ctrl+F find in the conversation · Ctrl+G edit the input in \
$EDITOR · !command runs it here and sends its output with the next message.\n\
Commands: /model, /permissions, /resume, /route claude|local[:backend], /clear, /memory, \
/add-dir, /export, /status, /hooks, /rewind, /help, /exit or /quit; any other /command goes to Claude Code (built-ins, \
your commands, plugin skills).\n\
Privacy: switching from a local route to Claude starts a fresh session; nothing from the local \
session is sent.";

/// One of Turbid's own commands.
fn native(s: &mut ChatState, name: &str, args: &str, fx: &mut Vec<Effect>) {
    match name {
        "help" => s.transcript.notice(HELP, Level::Info),
        // Claude Code's own `/exit` ends nothing in a headless child: the chat is what quits.
        "exit" | "quit" => fx.push(Effect::Quit),
        "clear" => {
            let route = s.target_route().to_owned();
            s.transcript.clear();
            relaunch(s, &route, None, true, fx);
            s.transcript.notice("Fresh session", Level::Info);
        }
        "model" if !args.is_empty() => set_model(s, args, fx),
        "model" => {
            let items: Vec<PickItem> = s
                .init
                .as_ref()
                .map(|i| {
                    i.models
                        .iter()
                        .map(|m| PickItem {
                            label: if m.display_name.is_empty() {
                                m.value.clone()
                            } else {
                                m.display_name.clone()
                            },
                            detail: m.description.clone(),
                            value: m.value.clone(),
                            disabled: false,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if items.is_empty() {
                s.transcript
                    .notice("No model list yet; type /model <name>", Level::Warn);
            } else {
                s.picker = Some(Picker::new(PickKind::Model, "Model", items));
            }
        }
        "permissions" if !args.is_empty() => set_mode(s, args, fx),
        "permissions" => {
            let items = PERMISSION_MODES
                .iter()
                .map(|m| PickItem {
                    label: mode_label(m).to_owned(),
                    detail: (*m).to_owned(),
                    value: (*m).to_owned(),
                    disabled: false,
                })
                .collect();
            s.picker = Some(Picker::new(PickKind::Permission, "Permission mode", items));
        }
        "route" if !args.is_empty() => match resolve_route(s, args) {
            Ok(r) => switch_route(s, &r, fx),
            Err(e) => s.transcript.notice(e, Level::Error),
        },
        "route" => {
            let items = s
                .routes
                .iter()
                .map(|r| PickItem {
                    label: r.clone(),
                    detail: if *r == s.status.route {
                        "current".to_owned()
                    } else {
                        String::new()
                    },
                    value: r.clone(),
                    disabled: false,
                })
                .collect();
            s.picker = Some(Picker::new(PickKind::Route, "Route", items));
        }
        "resume" => fx.push(Effect::LoadSessions),
        "memory" => match crate::parity::Memory::parse(args) {
            Some(m) => fx.push(Effect::EditMemory(m)),
            None => s
                .transcript
                .notice("Usage: /memory [project | local | user]", Level::Warn),
        },
        "export" => fx.push(Effect::Export {
            path: (!args.trim().is_empty()).then(|| args.trim().to_owned()),
            markdown: crate::parity::export(&s.transcript),
        }),
        "hooks" => fx.push(Effect::LoadHooks),
        "rewind" => open_rewind(s),
        "status" => s.transcript.notice(status_text(s), Level::Info),
        "add-dir" => add_dir(s, args.trim(), fx),
        _ => {}
    }
}

/// `/status`: what Claude Code's own status screen shows that the chat knows.
fn status_text(s: &ChatState) -> String {
    let version = s
        .status
        .version
        .clone()
        .or_else(|| s.init.as_ref().and_then(|i| i.claude_code_version.clone()))
        .unwrap_or_else(|| "unknown".to_owned());
    let window = s
        .status
        .context_window
        .map_or_else(|| "unknown".to_owned(), |w| w.to_string());
    let dirs = if s.add_dirs.is_empty() {
        "none".to_owned()
    } else {
        s.add_dirs.join(", ")
    };
    format!(
        "Claude Code {version} · route {} · model {} · mode {}\nsession {} · context {} of {window} tokens · cost ${:.2}\nadded folders: {dirs}",
        s.status.route,
        if s.status.model.is_empty() {
            "default"
        } else {
            &s.status.model
        },
        s.status.permission_mode,
        s.status.session.as_deref().unwrap_or("none yet"),
        s.status.context_tokens,
        s.status.cost_usd,
    )
}

/// `/add-dir <path>`: restart Claude Code on the same route and session with one more folder.
fn add_dir(s: &mut ChatState, dir: &str, fx: &mut Vec<Effect>) {
    if dir.is_empty() {
        s.transcript.notice("Usage: /add-dir <path>", Level::Warn);
        return;
    }
    if s.pending_route.is_some() || !s.attached {
        s.transcript.notice(
            "Wait until Claude Code is ready, then /add-dir again",
            Level::Warn,
        );
        return;
    }
    let route = s.status.route.clone();
    if !s.add_dirs.iter().any(|d| d == dir) {
        s.add_dirs.push(dir.to_owned());
        if maybe_local(&route) {
            s.local_dirs.push(dir.to_owned());
        }
    }
    let resume = s.status.session.clone();
    s.transcript
        .leave_sent(format!("added folder {dir}, same session"));
    relaunch(s, &route, resume, false, fx);
    s.transcript.notice(
        format!("Restarting Claude Code with {dir}; the conversation continues"),
        Level::Info,
    );
}

fn mode_label(m: &str) -> &'static str {
    match m {
        "acceptEdits" => "Accept edits",
        "plan" => "Plan mode",
        "bypassPermissions" => "Bypass permissions",
        _ => "Ask before tools (default)",
    }
}

fn set_model(s: &mut ChatState, model: &str, fx: &mut Vec<Effect>) {
    s.chosen_model = Some(model.to_owned());
    fx.push(Effect::Control(ControlOut::SetModel {
        model: Some(model.to_owned()),
    }));
    set_status_model(s, model.to_owned());
    s.transcript
        .notice(format!("Model set to {model}"), Level::Info);
}

fn set_mode(s: &mut ChatState, mode: &str, fx: &mut Vec<Effect>) {
    if !PERMISSION_MODES.contains(&mode) {
        s.transcript.notice(
            format!(
                "Unknown permission mode {mode}; one of {}",
                PERMISSION_MODES.join(", ")
            ),
            Level::Error,
        );
        return;
    }
    s.status.permission_mode = mode.to_owned();
    fx.push(Effect::Control(ControlOut::SetPermissionMode {
        mode: mode.to_owned(),
    }));
}

/// `claude`, `local`, `local:<backend>` or a bare backend name, as a route name.
fn resolve_route(s: &ChatState, arg: &str) -> Result<String, String> {
    let locals: Vec<&String> = s
        .routes
        .iter()
        .filter(|r| r.starts_with("local:"))
        .collect();
    let want = match arg {
        "claude" => "claude".to_owned(),
        "local" => match locals.first() {
            Some(r) => (*r).clone(),
            None => return Err("No local backend is enabled".to_owned()),
        },
        a if a.starts_with("local:") => a.to_owned(),
        a => format!("local:{a}"),
    };
    if want == "claude" && s.local_only {
        return Err(
            "This is a local-only run (turbid run --local): Claude is not available here. Start \
             `turbid run` for Claude."
                .to_owned(),
        );
    }
    if !s.routes.contains(&want) {
        return Err(format!(
            "No route {want}; available: {}",
            s.routes.join(", ")
        ));
    }
    Ok(want)
}

/// A route name as a launch request. Anything but `claude` and `local:<backend>` (the
/// placeholder before the first launch attaches) is the default route, never Claude.
fn choice(route: &str) -> RouteChoice {
    match route.strip_prefix("local:") {
        Some(b) => RouteChoice::Local(b.to_owned()),
        None if route == "claude" => RouteChoice::Claude,
        None => RouteChoice::Default,
    }
}

/// The widest the right column may be at the current terminal width.
pub fn side_max(term_width: usize) -> usize {
    term_width.saturating_sub(TRANSCRIPT_MIN)
}

fn set_side_width(s: &mut ChatState, w: usize) {
    let max = side_max(usize::from(s.size.0)).max(SIDE_MIN);
    s.side_width = w.clamp(SIDE_MIN, max);
}

fn save_layout(s: &ChatState) -> Effect {
    Effect::SaveLayout {
        side_width: s.side_width,
        side_hidden: s.side_hidden,
    }
}

/// Alt+Up: the next older foldable thing; Alt+Down: the next newer one, then none.
fn select_fold(s: &mut ChatState, older: bool) {
    let all = s.transcript.foldables();
    let next = match (s.transcript.selected, older) {
        (None, true) => all.last().copied(),
        (None, false) => None,
        (Some(c), true) => all.iter().rev().find(|&&i| i < c).copied().or(Some(c)),
        (Some(c), false) => all.iter().find(|&&i| i > c).copied(),
    };
    s.transcript.selected = next;
    if let Some(i) = next {
        s.scroll_to = Some(i);
    } else {
        s.scroll = 0;
    }
}

/// `claude`, or `local qwen8b` for `local:qwen8b`.
fn route_label(route: &str) -> String {
    match route.strip_prefix("local:") {
        Some(b) => format!("local {b}"),
        None => route.to_owned(),
    }
}

/// For the privacy rule, a route that is not known to be Claude counts as local.
pub fn maybe_local(route: &str) -> bool {
    route != "claude"
}

/// Restart Claude Code on `route`. Messages typed until it is ready are queued for it.
fn relaunch(
    s: &mut ChatState,
    route: &str,
    resume: Option<String>,
    new_chat: bool,
    fx: &mut Vec<Effect>,
) {
    drop_prompts(s);
    s.clipboard_pending = false;
    if new_chat {
        // A new conversation: nothing typed or run for the old one may go to it.
        s.shell_epoch += 1;
        if !s.shell_context.is_empty() {
            s.shell_context.clear();
            s.transcript.notice(
                "Output of ! commands for the old conversation was dropped",
                Level::Info,
            );
        }
        if !s.images.is_empty() {
            s.images.clear();
            s.transcript.notice(
                "Images attached for the old conversation were dropped",
                Level::Info,
            );
        }
        let dropped = std::mem::take(&mut s.queue).len();
        s.transcript.drop_queued();
        if dropped > 0 {
            s.transcript.notice(
                format!("{dropped} unsent message(s) of the old conversation dropped"),
                Level::Info,
            );
        }
    }
    // Folders added on a local route are not given to a launch that may be Claude's.
    if !route.starts_with("local:") && !s.local_dirs.is_empty() {
        let local = std::mem::take(&mut s.local_dirs);
        s.add_dirs.retain(|d| !local.contains(d));
        s.transcript.notice(
            format!(
                "Folders added on the local route were not passed on: {}",
                local.join(", ")
            ),
            Level::Info,
        );
        s.held_dirs.extend(local);
    } else if route.starts_with("local:") {
        restore_held_dirs(s);
    }
    s.busy_before_switch = s.busy;
    s.busy = false;
    s.attached = false;
    s.status.engine = EngineState::Preparing;
    s.status.session = resume.clone();
    s.pending_route = Some(route.to_owned());
    s.pending_keeps_session = !new_chat;
    s.keep_mode = Some(s.status.permission_mode.clone());
    fx.push(Effect::Relaunch {
        request: RelaunchRequest {
            route: choice(route),
            resume,
            add_dirs: s.add_dirs.clone(),
        },
        new_chat,
    });
}

/// Local folders held back for a launch that may be Claude's come back for a local one.
fn restore_held_dirs(s: &mut ChatState) {
    for d in std::mem::take(&mut s.held_dirs) {
        if !s.add_dirs.contains(&d) {
            s.add_dirs.push(d.clone());
        }
        if !s.local_dirs.contains(&d) {
            s.local_dirs.push(d);
        }
    }
}

/// Switch the conversation to another route, keeping the privacy rule: a local conversation
/// never goes to Claude. Claude → local (and local → local) continues the same session.
fn switch_route(s: &mut ChatState, to: &str, fx: &mut Vec<Effect>) {
    let from = s.target_route().to_owned();
    if to == from {
        s.transcript.notice(format!("Already on {to}"), Level::Info);
        return;
    }
    // The conversation may hold local text if either where it runs or where it is going was
    // (or may be) local.
    let local_before = maybe_local(&s.status.route) || maybe_local(&from);
    if to == "claude" && local_before {
        let n = s
            .transcript
            .blocks
            .iter()
            .filter(|b| matches!(b.kind, Kind::User { .. } | Kind::Assistant { .. }))
            .count();
        // What is on screen stays, folded; none of it reaches the new session.
        s.transcript
            .new_session("new session: nothing from the local turns was sent");
        s.status.context_tokens = 0;
        s.transcript.notice(
            format!("{from} session: {n} messages, kept on this machine (not sent)"),
            Level::Info,
        );
        relaunch(s, to, None, true, fx);
        s.transcript.notice(
            "Now on Claude, in a fresh session. Nothing from the local session was sent.",
            Level::Warn,
        );
    } else {
        let resume = s.status.session.clone();
        // The answer in flight is cut by the restart; queued messages still go, to this session.
        s.transcript
            .leave_sent(format!("switched from {from}, same session"));
        relaunch(s, to, resume, false, fx);
        s.transcript.notice(
            format!("Switching to {to}; the conversation continues"),
            Level::Info,
        );
    }
}

/// Ctrl+T: the next route in the list.
fn cycle_route(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let routes: Vec<String> = s
        .routes
        .iter()
        .filter(|r| !(s.local_only && *r == "claude"))
        .cloned()
        .collect();
    if routes.len() < 2 {
        s.transcript
            .notice("No other route to switch to", Level::Info);
        return;
    }
    let current = s.target_route().to_owned();
    let i = routes.iter().position(|r| *r == current);
    let next = routes[i.map_or(0, |i| (i + 1) % routes.len())].clone();
    switch_route(s, &next, fx);
}

fn open_sessions(s: &mut ChatState, list: Vec<SessionInfo>) {
    let now = std::time::SystemTime::now();
    let has_local = s.routes.iter().any(|r| r.starts_with("local:"));
    let items: Vec<PickItem> = list
        .iter()
        .map(|si| {
            let (tag, disabled) = match &si.route {
                SessionRoute::Claude => ("claude".to_owned(), s.local_only),
                SessionRoute::Local(r) => (r.clone(), !s.routes.contains(r)),
                SessionRoute::Proxied => ("proxied: treated as local".to_owned(), !has_local),
            };
            let title = if si.title.is_empty() {
                si.id.clone()
            } else {
                crate::text::truncate(&si.title, 60)
            };
            PickItem {
                label: title,
                detail: format!(
                    "{} ago · {tag} · {}",
                    crate::sessions::age(si.modified, now),
                    crate::text::truncate(&si.last, 50)
                ),
                value: si.id.clone(),
                disabled,
            }
        })
        .collect();
    if items.is_empty() {
        s.transcript
            .notice("No earlier sessions in this folder", Level::Info);
        return;
    }
    s.sessions = list;
    s.picker = Some(Picker::new(PickKind::Session, "Resume a session", items));
}

/// Resume a session on the route it may run on: a local (or maybe-local) session only on a
/// local route.
fn resume_session(s: &mut ChatState, id: &str, fx: &mut Vec<Effect>) {
    let Some(si) = s.sessions.iter().find(|x| x.id == id).cloned() else {
        return;
    };
    let route = match &si.route {
        SessionRoute::Claude if s.local_only => {
            s.transcript.notice(
                "That session ran on Claude; this run is local-only",
                Level::Error,
            );
            return;
        }
        SessionRoute::Claude => "claude".to_owned(),
        SessionRoute::Local(r) => r.clone(),
        SessionRoute::Proxied => {
            // Stay on the current local route if there is one, else the first local one.
            match (
                s.status.route.starts_with("local:"),
                s.routes.iter().find(|r| r.starts_with("local:")),
            ) {
                (true, _) => s.status.route.clone(),
                (false, Some(r)) => r.clone(),
                (false, None) => {
                    s.transcript.notice(
                        "That session went through a custom endpoint and may be local; no local backend is enabled to resume it on",
                        Level::Error,
                    );
                    return;
                }
            }
        }
    };
    if route != "claude" && !s.routes.contains(&route) {
        s.transcript.notice(
            format!("That session ran on {route}, which is not enabled"),
            Level::Error,
        );
        return;
    }
    s.transcript.clear();
    relaunch(s, &route, Some(si.id.clone()), true, fx);
    fx.push(Effect::LoadHistory(si.path.clone()));
    s.transcript.notice(
        format!("Resuming session {} on {route}", short(&si.id)),
        Level::Info,
    );
}

fn picker_key(s: &mut ChatState, k: KeyEvent, fx: &mut Vec<Effect>) {
    let Some(p) = s.picker.as_mut() else {
        return;
    };
    match k.code {
        KeyCode::Esc => s.picker = None,
        KeyCode::Up => p.up(),
        KeyCode::Down | KeyCode::Tab => p.down(),
        KeyCode::Backspace => p.backspace(),
        KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => p.type_char(c),
        KeyCode::Enter => {
            let Some(item) = p.current().cloned() else {
                return;
            };
            if item.disabled {
                s.transcript
                    .notice(format!("Not available: {}", item.detail), Level::Warn);
                return;
            }
            let kind = p.kind.clone();
            s.picker = None;
            match kind {
                PickKind::Model => set_model(s, &item.value, fx),
                PickKind::Permission => set_mode(s, &item.value, fx),
                PickKind::Route => match resolve_route(s, &item.value) {
                    Ok(r) => switch_route(s, &r, fx),
                    Err(e) => s.transcript.notice(e, Level::Error),
                },
                PickKind::Session => resume_session(s, &item.value, fx),
                PickKind::Rewind => rewind(s, &item.value, fx),
                PickKind::History => {
                    s.images.clear();
                    s.input.clear();
                    s.input.insert(&item.value);
                }
            }
        }
        _ => {}
    }
}

fn attach_image(s: &mut ChatState, block: Value) {
    s.images.push(block);
    let chip = format!("[image {}] ", s.images.len());
    s.input.insert(&chip);
}

/// Ctrl+R: every earlier prompt (all sessions, newest first) to put back in the input.
fn open_history(s: &mut ChatState) {
    let mut seen = std::collections::HashSet::new();
    let items: Vec<PickItem> = s
        .input
        .history()
        .iter()
        .rev()
        .filter(|h| seen.insert((*h).clone()))
        .map(|h| PickItem {
            label: crate::text::truncate(&h.replace('\n', " ⏎ "), 100),
            detail: String::new(),
            value: h.clone(),
            disabled: false,
        })
        .collect();
    if items.is_empty() {
        s.transcript.notice("No earlier prompts", Level::Info);
        return;
    }
    s.picker = Some(Picker::new(PickKind::History, "Search prompts", items));
}

/// Keys while the transcript search is open: type to search, Enter for the next older hit,
/// Shift+Enter for the next newer one, Esc to close.
fn search_key(s: &mut ChatState, k: KeyEvent) {
    let Some(se) = s.search.as_mut() else {
        return;
    };
    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
    let mut moved = false;
    match k.code {
        KeyCode::Esc => {
            s.search = None;
            return;
        }
        KeyCode::Enter if shift => {
            se.current = se.current.saturating_sub(1);
            moved = true;
        }
        KeyCode::Enter => {
            if se.current + 1 < se.hits.len() {
                se.current += 1;
            }
            moved = true;
        }
        KeyCode::Backspace => {
            se.query.pop();
        }
        KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
            se.query.push(c);
        }
        _ => return,
    }
    if !moved {
        se.hits = crate::search::hits(&s.transcript, &se.query);
        se.current = 0;
    }
    // Hits are oldest first; `current` counts from the newest.
    if let Some(&block) = se
        .hits
        .len()
        .checked_sub(se.current + 1)
        .and_then(|i| se.hits.get(i))
    {
        s.transcript.reveal(block);
        s.scroll_to = Some(block);
    }
}

/// Double Esc: the earlier messages, newest first, to rewind the files to.
fn open_rewind(s: &mut ChatState) {
    let items: Vec<PickItem> = s
        .transcript
        .user_messages()
        .into_iter()
        .rev()
        .map(|(uuid, text)| PickItem {
            label: crate::text::truncate(text.lines().next().unwrap_or_default(), 70),
            detail: String::new(),
            value: uuid,
            disabled: false,
        })
        .collect();
    if items.is_empty() {
        s.transcript.notice("Nothing to rewind to yet", Level::Info);
        return;
    }
    s.picker = Some(Picker::new(
        PickKind::Rewind,
        "Rewind files to before",
        items,
    ));
}

/// Rewind the files to before an earlier user message and drop the turns after it.
fn rewind(s: &mut ChatState, uuid: &str, fx: &mut Vec<Effect>) {
    fx.push(Effect::Control(ControlOut::RewindFiles {
        user_message_id: uuid.to_owned(),
    }));
    // Only the files go back: Claude Code still has the conversation after that message, so
    // the transcript stays as it is.
    s.transcript.notice(
        "Files rewound to before that message. Claude still remembers what came after it; /clear for a fresh start.",
        Level::Info,
    );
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
    if p.picker.is_some() {
        ask_key(s, k, fx);
        return;
    }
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
        KeyCode::Char('n') | KeyCode::Esc => {
            if s.prompts.front().is_some_and(Prompt::is_plan) {
                keep_planning(s, fx);
            } else {
                answer(s, false, fx);
            }
        }
        KeyCode::Enter => confirm(s, fx),
        _ => {}
    }
}

fn confirm(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let Some(p) = s.prompts.front() else {
        return;
    };
    let last = p.choices().len() - 1;
    if p.is_plan() {
        let mode = match p.choice {
            0 => "acceptEdits",
            1 => "default",
            _ => {
                keep_planning(s, fx);
                return;
            }
        };
        answer(s, true, fx);
        s.status.permission_mode = mode.to_owned();
        fx.push(Effect::Control(ControlOut::SetPermissionMode {
            mode: mode.to_owned(),
        }));
        return;
    }
    match p.choice {
        0 => answer(s, true, fx),
        c if c == last => answer(s, false, fx),
        _ => remember(s, fx),
    }
}

/// What a click does.
fn click(s: &mut ChatState, c: Click, fx: &mut Vec<Effect>) {
    match c {
        Click::Choice(i) => {
            let armed = s
                .prompts
                .front()
                .is_some_and(|p| s.now_ms.saturating_sub(p.shown_ms) >= PROMPT_ARM_MS);
            if let Some(p) = s.prompts.front_mut()
                && armed
                && i < p.choices().len()
            {
                p.choice = i;
                confirm(s, fx);
            }
        }
        Click::AskRow(i) => {
            let armed = s
                .prompts
                .front()
                .is_some_and(|p| s.now_ms.saturating_sub(p.shown_ms) >= PROMPT_ARM_MS);
            let outcome = match s.prompts.front_mut().and_then(|p| p.picker.as_mut()) {
                Some(a) if armed => {
                    if a.on_submit() {
                        a.enter()
                    } else {
                        a.choose(i)
                    }
                }
                _ => return,
            };
            finish_ask(s, outcome, fx);
        }
        Click::AskTab(i) => {
            if let Some(a) = s.prompts.front_mut().and_then(|p| p.picker.as_mut())
                && i < a.tabs()
            {
                a.tab = i;
                a.typing = false;
            }
        }
        Click::Toggle(start) => {
            s.transcript.toggle(start);
        }
        Click::Detail => s.transcript.toggle_detail(),
        Click::Route => native(s, "route", "", fx),
        Click::Model => native(s, "model", "", fx),
        Click::Mode => cycle_mode(s, fx),
        Click::Context => {
            if !maybe_local(&s.status.route) {
                fx.push(Effect::AskContextUsage(s.context_epoch));
            }
        }
        Click::Thinking => s.thinking_open = !s.thinking_open,
        Click::Open(target) => fx.push(Effect::Open(target)),
        Click::Menu(k) => {
            if let Some(p) = s.picker.as_mut() {
                p.selected = k;
            } else if s.mentions().is_some() {
                s.mention_sel = k;
            } else {
                s.menu_sel = k;
            }
            key(s, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), fx);
        }
    }
}

/// Keys on an `AskUserQuestion` picker.
fn ask_key(s: &mut ChatState, k: KeyEvent, fx: &mut Vec<Effect>) {
    use crate::ask::Outcome;
    let Some(p) = s.prompts.front_mut() else {
        return;
    };
    let armed = s.now_ms.saturating_sub(p.shown_ms) >= PROMPT_ARM_MS;
    let Some(a) = p.picker.as_mut() else {
        return;
    };
    let outcome = if a.typing {
        match k.code {
            KeyCode::Char(c) => {
                a.type_char(c);
                Outcome::Stay
            }
            KeyCode::Backspace => {
                a.backspace();
                Outcome::Stay
            }
            KeyCode::Enter if armed => a.enter(),
            KeyCode::Esc => {
                a.typing = false;
                Outcome::Stay
            }
            KeyCode::Up => {
                a.up();
                Outcome::Stay
            }
            KeyCode::Down => {
                a.down();
                Outcome::Stay
            }
            KeyCode::Tab => {
                a.next_tab();
                Outcome::Stay
            }
            KeyCode::BackTab => {
                a.prev_tab();
                Outcome::Stay
            }
            _ => Outcome::Stay,
        }
    } else {
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => {
                a.up();
                Outcome::Stay
            }
            KeyCode::Down | KeyCode::Char('j') => {
                a.down();
                Outcome::Stay
            }
            KeyCode::Right | KeyCode::Tab | KeyCode::Char('l') => {
                a.next_tab();
                Outcome::Stay
            }
            KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h') => {
                a.prev_tab();
                Outcome::Stay
            }
            KeyCode::Char(' ') if armed && !a.on_submit() => {
                let row = a.cursor[a.tab];
                if a.questions[a.tab].multi {
                    a.choose(row)
                } else {
                    Outcome::Stay
                }
            }
            KeyCode::Char(c) if armed && c.is_ascii_digit() => {
                let i = c
                    .to_digit(10)
                    .and_then(|d| usize::try_from(d).ok())
                    .unwrap_or(0);
                if (1..=a.rows()).contains(&i) {
                    a.choose(i - 1)
                } else {
                    Outcome::Stay
                }
            }
            KeyCode::Enter if armed => a.enter(),
            KeyCode::Esc => Outcome::Dismiss,
            _ => Outcome::Stay,
        }
    };
    finish_ask(s, outcome, fx);
}

/// Answer the picker's request when it is submitted or dismissed.
pub(crate) fn finish_ask(s: &mut ChatState, outcome: crate::ask::Outcome, fx: &mut Vec<Effect>) {
    use crate::ask::Outcome;
    match outcome {
        Outcome::Stay => {}
        Outcome::Dismiss => {
            let Some(p) = pop_prompt(s) else {
                return;
            };
            set_tool_status(s, &p, ToolStatus::Denied);
            fx.push(Effect::Permission {
                request_id: p.request_id,
                answer: PermissionAnswer::Deny {
                    message: "The user dismissed the question without answering. Ask in plain text if you still need the answer, or go on with your best judgement and say which you chose.".to_owned(),
                    interrupt: false,
                },
            });
        }
        Outcome::Submit => {
            let Some(p) = pop_prompt(s) else {
                return;
            };
            set_tool_status(s, &p, ToolStatus::Running);
            let Some(a) = &p.picker else {
                return;
            };
            if let Some(id) = &p.ask.tool_use_id {
                s.transcript.set_answer(id, a.summary());
            }
            fx.push(Effect::Permission {
                request_id: p.request_id.clone(),
                answer: PermissionAnswer::Allow {
                    updated_input: a.updated_input(&p.ask.input),
                    remember: Vec::new(),
                },
            });
        }
    }
}

/// Reject the plan: Claude stays in plan mode and waits for what to change.
fn keep_planning(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let Some(p) = pop_prompt(s) else {
        return;
    };
    set_tool_status(s, &p, ToolStatus::Denied);
    fx.push(Effect::Permission {
        request_id: p.request_id,
        answer: PermissionAnswer::Deny {
            message: "The user wants to keep planning. Stay in plan mode and wait for their feedback on the plan.".to_owned(),
            interrupt: true,
        },
    });
}

fn remember(s: &mut ChatState, fx: &mut Vec<Effect>) {
    if let Some(p) = pop_prompt(s) {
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
    let Some(p) = pop_prompt(s) else {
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
fn old_line_kept(s: &ChatState, l: &Inbound) -> bool {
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
fn on_task_tool(s: &mut ChatState, id: &str, name: &str, input: &Value) {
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
fn on_task_results(s: &mut ChatState, u: &turbid_engine::protocol::UserMsg) {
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

fn result_text(content: &Value) -> String {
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
fn task_number(text: &str) -> Option<String> {
    let at = text.find('#')?;
    let n: String = text[at + 1..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (!n.is_empty()).then_some(n)
}

fn drop_prompts(s: &mut ChatState) {
    for p in std::mem::take(&mut s.prompts) {
        set_tool_status(s, &p, ToolStatus::Failed);
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn on_line(s: &mut ChatState, line: Inbound, fx: &mut Vec<Effect>) {
    match line {
        Inbound::System(m) => {
            if let Some(init) = m.init() {
                set_status_model(s, init.model);
                s.status.cwd = init.cwd;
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
                s.transcript.on_user(&u);
            } else if u.parent_tool_use_id.is_none()
                && let Some(id) = &u.uuid
            {
                s.transcript.ack_user(id);
            }
        }
        Inbound::Result(r) => {
            s.busy = false;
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
                if s.focused == Some(false) {
                    fx.push(Effect::Notify(format!(
                        "Claude asks to use {}",
                        ask.tool_name
                    )));
                }
                let picker = (ask.tool_name == "AskUserQuestion")
                    .then(|| crate::ask::Ask::parse(&ask.input))
                    .flatten();
                s.prompts.push_back(Prompt {
                    request_id: req.request_id,
                    ask,
                    choice: 0,
                    shown_ms: s.now_ms,
                    picker,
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

/// A new model forgets the window reported for the old one.
fn set_status_model(s: &mut ChatState, model: String) {
    if s.status.model != model {
        s.status.context_window = None;
        s.status.context_usage = None;
    }
    s.status.model = model;
}
