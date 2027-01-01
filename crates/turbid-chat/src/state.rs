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
    AssistantMsg, CanUseTool, ContentBlock, ControlIn, ControlOut, Inbound, InitInfo,
    PERMISSION_MODES, PermissionAnswer, SystemMsg, out,
};
use turbid_tui::theme::ChatTheme;

mod auto;
mod engine;
mod repeat;
mod route;
pub use auto::{AUTO, Auto, AutoOptions};
pub use repeat::{Repeat, span};

pub use engine::until;
use engine::*;
pub use route::maybe_local;
use route::*;

/// Top-level line types Claude Code 2.1.346 writes that the chat has no use for.
const QUIET_TYPES: &[&str] = &[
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
    /// The Claude subscription's usage limit, from Claude Code's `rate_limit_event`.
    pub usage: Option<UsageLimit>,
    /// Claude Code sent a `rate_limit_event`, which only subscriptions get: its dollar amounts
    /// are not a bill, and are not shown.
    pub subscription: bool,
    /// The session's `/goal`, from Claude Code's `active_goal` (None when there is none).
    pub goal: Option<Goal>,
}

/// A `/btw` question and its answer (`None` while the local model thinks).
#[derive(Debug, Clone, PartialEq)]
pub struct Btw {
    pub question: String,
    pub answer: Option<Result<String, String>>,
}

/// Claude Code's `active_goal` value. Its fields are read defensively: Claude Code documents
/// `iterations` and `last_reason`; any non-null value is a goal, even of an unknown shape.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Goal {
    pub condition: Option<String>,
    /// How many times the goal's Stop hook found it not met yet.
    pub checks: u64,
    pub last_reason: Option<String>,
    pub paused: bool,
}

impl Goal {
    /// `None` for a `null` value (no goal).
    pub fn parse(v: &Value) -> Option<Self> {
        if v.is_null() {
            return None;
        }
        let text = |x: &Value| {
            x.as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        let field = |k: &str| v.get(k).and_then(text);
        let condition = ["condition", "goal", "text"]
            .iter()
            .find_map(|k| field(k))
            .or_else(|| text(v));
        let paused = v.get("paused").and_then(Value::as_bool) == Some(true)
            || ["status", "state"]
                .iter()
                .any(|k| v.get(*k).and_then(Value::as_str) == Some("paused"));
        Some(Self {
            condition,
            checks: v.get("iterations").and_then(Value::as_u64).unwrap_or(0),
            last_reason: field("last_reason"),
            paused,
        })
    }
}

/// Claude Code's `rate_limit_info`: how much of the current window is used.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageLimit {
    /// `allowed`, `allowed_warning` or `rejected`.
    pub status: String,
    /// The fraction of the window used (0 to 1, above 1 past the cap).
    pub utilization: Option<f64>,
    /// When the window resets, on the [`ChatState::now_ms`] clock.
    pub resets_at_ms: Option<u64>,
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
    /// The status bar's loop block: say what it sends.
    Loop,
    /// A file or URL to open.
    Open(String),
    /// Copy the `nth` code block of the answer at `block`.
    CopyCode {
        block: usize,
        nth: usize,
    },
    /// The right column's thinking box: show it whole or not.
    Thinking,
    /// The status bar's goal block or the goal box: show the goal whole, or say it in the
    /// conversation when the right column cannot show.
    Goal,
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
    /// A plan asked for on Claude: the local route its approval can switch to, to run it there.
    pub run_local: Option<String>,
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
            ]
            .into_iter()
            .chain(
                self.run_local
                    .as_ref()
                    .map(|r| format!("Yes, and run it on {r}")),
            )
            .chain(["No, keep planning (esc)".to_owned()])
            .collect();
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
    /// The uuid Claude Code gets it under, to take it back by.
    pub id: String,
    pub content: Vec<Value>,
    pub text: String,
}

/// A message Claude has not started on yet, as it was in the input: ↑ on an empty input takes
/// the latest one back.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub id: String,
    /// Its block in the transcript.
    block: usize,
    text: String,
    images: Vec<Value>,
    /// Output of `!` commands that went with it.
    shell: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    /// The changes `/diff` shows, or why there are none.
    Diff(Result<Vec<crate::panels::FileDiff>, String>),
    /// What `/stats` shows.
    Stats(crate::panels::StatsView),
    /// A local model's answer to an [`Effect::AskLocal`] or [`Effect::Review`].
    LocalAnswer {
        purpose: crate::local::Purpose,
        result: Result<String, String>,
    },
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
    /// A conversation a crash interrupted, to offer on the welcome card.
    Offer(Box<crate::recover::Interrupted>),
    /// The session the command line asked for (`--resume`, `--continue`); nothing runs yet.
    OpenAtStart {
        session: Box<SessionInfo>,
        auto: bool,
    },
    /// It was not found, and this says so: start a new one.
    NothingToOpen(String),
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
    /// The prompt limit the daemon enforces for the chat backend (its configured `context`
    /// and the context its server serves), in tokens; `None` when it could not say.
    LocalLimit(Option<u32>),
    /// Claude Code's answer to a `/rewind` (Double Esc) of the files.
    Rewound(Result<(), String>),
    /// A `!` command finished.
    ShellDone {
        epoch: u64,
        cmd: String,
        output: String,
        code: Option<i32>,
    },
    /// The terminal gained (`true`) or lost focus.
    Focus(bool),
    /// The answer to [`Effect::TakeBack`]: whether Claude never got the message, or why that
    /// is not known.
    TakenBack {
        id: String,
        taken: Result<bool, String>,
    },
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
    /// Take back a message Claude has not started on; answered with [`Msg::TakenBack`].
    TakeBack(String),
    Permission {
        request_id: String,
        answer: PermissionAnswer,
    },
    Control(ControlOut),
    /// Ask Claude Code what fills the context (answered with [`Msg::ContextUsage`]).
    AskContextUsage(u64),
    /// Rewind the files to before a user message; answered with [`Msg::Rewound`].
    Rewind {
        user_message_id: String,
    },
    /// Open a file in the editor (`path` or `path:line`) or a URL in the browser.
    Open(String),
    Quit,
    /// Put text on the clipboard.
    Copy(String),
    /// Write `.turbid/task.toml` (this TOML) for the quality gates.
    WriteTask(String),
    /// Write the report of an auto mode run, with the commits it made.
    AutoReport {
        options: AutoOptions,
        markdown: String,
    },
    /// `/diff`: gather the changes against `HEAD` (answered with [`Msg::Diff`]).
    LoadDiff,
    /// `/stats`: gather 14 days of use (answered with [`Msg::Stats`]).
    LoadStats,
    /// `/review`: diff against `base` and ask a local model to review it (answered with
    /// [`Msg::LocalAnswer`]).
    Review {
        base: String,
    },
    /// Ask a local model, through the daemon (answered with [`Msg::LocalAnswer`]).
    AskLocal {
        purpose: crate::local::Purpose,
        system: String,
        prompt: String,
    },
    /// `/rename`: record a name for a Claude Code session in the journal.
    Rename {
        session: String,
        name: String,
    },
    Suspend,
    /// Prepare `request` and restart Claude Code on it. With `new_chat`, the engine drops
    /// whatever the old chat still had pending (a local → Claude switch, `/clear`, a resume).
    Relaunch {
        request: RelaunchRequest,
        new_chat: bool,
    },
    /// The running chat took over from the interrupted chats `old`, with their unsent text.
    Adopt {
        old: Vec<String>,
        session: Option<String>,
        text: String,
    },
    /// The session the command line asked for cannot be opened: start a new one.
    StartFresh,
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
    /// The messages Claude has not started on, oldest first: those in `queue`, and those Claude
    /// Code holds behind the turn it is on.
    pub drafts: Vec<Draft>,
    /// The message asked back, until the answer comes.
    taking_back: Option<String>,
    pub attached: bool,
    pub busy: bool,
    pub scroll: usize,
    pub size: (u16, u16),
    pub now_ms: u64,
    /// When Claude Code was last ready: the welcome logo settles from here.
    ready_ms: u64,
    /// The welcome logo is on the screen, as last drawn.
    pub logo_shown: bool,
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
    /// Characters of session or diff the local model's context takes
    /// ([`crate::local::budget_chars`]).
    pub local_budget: usize,
    /// The chat backend's configured `context`, in tokens.
    pub local_context: Option<u32>,
    /// The quality gates are on: a plan approved to run on local writes its task file.
    pub gates: bool,
    pub auto: Auto,
    /// A conversation a crash interrupted: Enter on the empty input of a fresh chat reopens it.
    pub offer: Option<crate::recover::Interrupted>,
    /// The running `/loop`: only `/loop clear` ends it.
    pub repeat: Option<Repeat>,
    /// The one being reopened, until its launch attaches. Its old chat holds its text till then.
    recovering: Option<crate::recover::Interrupted>,
    /// The route this run starts on: `local:<backend>` with `--local` or a local pin.
    pub default_route: String,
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
    /// Session names from `/rename` and the session list, for `/status`.
    session_names: std::collections::HashMap<String, String>,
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
    /// Away for this long (focus lost, then gained), a local model sums up the session; 0: off.
    pub recap_after_ms: u64,
    /// When the terminal lost focus, until it comes back.
    away_since: Option<u64>,
    /// The keys of the remappable actions (`[chat.keys]`).
    pub keys: crate::keys::Keys,
    /// Which status bar items show, in order (`[chat] status_items`).
    pub status_items: Vec<String>,
    /// `/btw`: a side question and the local model's answer, in a box Esc closes.
    pub btw: Option<Btw>,
    /// `/handoff` asked and not answered yet: the route and session it sums up. An answer
    /// that comes after either changed is dropped, so a local session's note never lands in
    /// a Claude input.
    handoff_from: Option<(String, Option<String>)>,
    /// `/diff` or `/stats`, over the conversation until Esc.
    pub panel: Option<crate::panels::Panel>,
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
    /// The last frame showed the task list under the working line; otherwise the right
    /// column's plan box (or the status bar) shows it.
    pub work_list_shown: bool,
    /// Bumped on every relaunch, so a context answer for an old child is dropped.
    pub context_epoch: u64,
    /// The right column's thinking box shows the whole text (a click toggles it).
    pub thinking_open: bool,
    /// The right column's goal box shows the whole goal (a click toggles it).
    pub goal_open: bool,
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
                usage: None,
                subscription: false,
                goal: None,
            },
            prompts: VecDeque::new(),
            queue: Vec::new(),
            drafts: Vec::new(),
            taking_back: None,
            attached: false,
            busy: false,
            scroll: 0,
            size: (80, 24),
            now_ms: 0,
            ready_ms: 0,
            logo_shown: false,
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
            local_budget: crate::local::MAX_DIFF,
            local_context: None,
            gates: false,
            auto: Auto::new(Err("Auto mode is not available here".to_owned())),
            offer: None,
            repeat: None,
            recovering: None,
            default_route: "claude".to_owned(),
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
            session_names: std::collections::HashMap::new(),
            local_dirs: Vec::new(),
            held_dirs: Vec::new(),
            shell_context: Vec::new(),
            shell_epoch: 0,
            focused: None,
            recap_after_ms: 0,
            away_since: None,
            keys: crate::keys::Keys::default(),
            status_items: turbid_core::chat_keys::STATUS_ITEMS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            btw: None,
            handoff_from: None,
            panel: None,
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
            work_list_shown: false,
            context_epoch: 0,
            thinking_open: false,
            goal_open: false,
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

    /// What the user wrote and no Claude Code has, to be saved in case of a crash. `None` while
    /// an interrupted chat is being reopened: its own record still holds the text.
    pub fn unsent_text(&self) -> Option<String> {
        if self.recovering.is_some() {
            return None;
        }
        let typed = Some(self.input.text()).filter(|t| !t.trim().is_empty() && !t.starts_with('!'));
        let all: Vec<&str> = self
            .queue
            .iter()
            .map(|o| o.text.as_str())
            .chain(typed)
            .collect();
        Some(all.join("\n\n"))
    }

    pub fn quit_armed(&self) -> bool {
        self.quit_armed.is_some()
    }

    /// Claude Code is up (or up again).
    fn set_ready(&mut self) {
        self.status.engine = EngineState::Ready;
        self.ready_ms = self.now_ms;
    }

    /// How long the chat has been past loading; `None` while it loads.
    pub fn loaded_for(&self) -> Option<u64> {
        match self.status.engine {
            EngineState::Preparing | EngineState::Booting | EngineState::Restarting { .. } => None,
            EngineState::Ready => Some(self.now_ms.saturating_sub(self.ready_ms)),
            // Nothing is coming: the logo rests.
            EngineState::Dead(_) | EngineState::Stopped => Some(u64::MAX),
        }
    }

    /// Whether the welcome logo is on the screen and moving.
    pub fn logo_moving(&self) -> bool {
        self.logo_shown
            && self
                .loaded_for()
                .is_none_or(|ms| ms < crate::logo::SETTLE_MS)
    }

    /// Whether the screen changes on its own (spinner, quit hint), so the loop keeps ticking.
    /// How long from `now_ms` until a `/loop` round is due, when nothing else holds it.
    pub fn loop_due_in(&self, now_ms: u64) -> Option<std::time::Duration> {
        repeat::wake_at(self).map(|at| std::time::Duration::from_millis(at.saturating_sub(now_ms)))
    }

    pub fn animating(&self) -> bool {
        self.busy
            || self.logo_moving()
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

    /// `images` and `shell`: what was attached in the input, to put back if it is taken back.
    fn send(
        &mut self,
        o: Outgoing,
        attached: (Vec<Value>, Vec<String>),
        effects: &mut Vec<Effect>,
    ) {
        self.offer = None;
        let images = o
            .content
            .iter()
            .filter(|c| c.get("type").and_then(Value::as_str) == Some("image"))
            .count();
        auto::before_send(self, effects);
        let route = self.target_route().to_owned();
        // No Claude Code started yet and none is coming (the first launch failed): a queued
        // message would wait forever, so it is shown as not sent.
        let nowhere = !self.attached && matches!(self.status.engine, EngineState::Dead(_));
        self.transcript
            .begin_turn(maybe_local(&route), route_label(&route), self.now_ms);
        // It waits when Claude is on another turn, or not up to take it.
        let waiting = self.attached
            && (self.busy
                || !self.drafts.is_empty()
                || matches!(
                    self.status.engine,
                    EngineState::Dead(_) | EngineState::Restarting { .. }
                ));
        let block = self.transcript.push(Kind::User {
            text: o.text.clone(),
            images,
            queued: !self.attached && !nowhere,
            dropped: nowhere,
            waiting,
        });
        if waiting || (!self.attached && !nowhere) {
            let (images, shell) = attached;
            self.drafts.push(Draft {
                id: o.id.clone(),
                block,
                text: o.text.clone(),
                images,
                shell,
            });
        }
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
        let shell = if nowhere {
            Vec::new()
        } else {
            std::mem::take(&mut self.shell_context)
        };
        let sent_text = if shell.is_empty() {
            text.clone()
        } else {
            format!("{}\n\n{text}", shell.join("\n\n"))
        };
        let mut content = vec![out::text(&sent_text)];
        // Each `[image N]` still in the text sends the Nth attached image.
        let images = std::mem::take(&mut self.images);
        for (i, block) in images.iter().enumerate() {
            if text.contains(&format!("[image {}]", i + 1)) {
                content.push(block.clone());
            }
        }
        let o = Outgoing {
            id: uuid::Uuid::new_v4().to_string(),
            content,
            text,
        };
        self.send(o, (images, shell), effects);
    }

    /// Claude has message `id`: it can no longer be taken back.
    fn started(&mut self, id: &str) {
        if let Some(i) = self.drafts.iter().position(|d| d.id == id) {
            let d = self.drafts.remove(i);
            self.transcript.set_waiting(d.block, false);
        }
    }

    /// The messages not given to any Claude Code yet are thrown away. Returns how many.
    fn drop_queue(&mut self) -> usize {
        let dropped = std::mem::take(&mut self.queue);
        self.drafts
            .retain(|d| !dropped.iter().any(|o| o.id == d.id));
        self.transcript.drop_queued();
        dropped.len()
    }

    /// ↑ on an empty input: take the latest message Claude has not started on back to the input.
    /// False when there is none.
    fn edit_queued(&mut self, effects: &mut Vec<Effect>) -> bool {
        let Some(id) = self.drafts.last().map(|d| d.id.clone()) else {
            return false;
        };
        if self.taking_back.is_some() {
            return true;
        }
        if let Some(i) = self.queue.iter().position(|o| o.id == id) {
            self.queue.remove(i);
            self.put_back(&id);
        } else {
            self.taking_back = Some(id.clone());
            effects.push(Effect::TakeBack(id));
        }
        true
    }

    /// Message `id`, which Claude never got, goes back to the input with what was attached to it,
    /// before anything typed since.
    fn put_back(&mut self, id: &str) {
        let Some(i) = self.drafts.iter().position(|d| d.id == id) else {
            return;
        };
        let d = self.drafts.remove(i);
        self.transcript.take_back(d.block);
        let mut typed = self.input.text().to_owned();
        // The images attached since come after the message's own, and their chips follow.
        for n in (1..=self.images.len()).rev() {
            typed = typed.replace(
                &format!("[image {n}]"),
                &format!("[image {}]", n + d.images.len()),
            );
        }
        self.images.splice(0..0, d.images);
        self.shell_context.splice(0..0, d.shell);
        let text = if typed.is_empty() {
            d.text
        } else {
            format!("{}\n{typed}", d.text)
        };
        self.input.set(&text);
        self.scroll = 0;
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
            s.transcript.tick(now);
            auto::tick(s, &mut fx);
            repeat::tick(s, &mut fx);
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
            auto::attached(s);
            repeat::attached(s, &route);
            s.pending_route = None;
            s.transcript.local = maybe_local(&route);
            s.transcript.session_started();
            s.status.route = route;
            s.status.context_window = None;
            s.status.context_usage = None;
            s.status.goal = None;
            s.context_epoch += 1;
            s.status.engine = EngineState::Booting;
            for n in notes {
                s.transcript
                    .notice(n.trim_start_matches("turbid: ").to_owned(), Level::Info);
            }
            for o in std::mem::take(&mut s.queue) {
                s.transcript.sent();
                // The first one starts at once, the others wait behind it.
                match s.drafts.iter().position(|d| d.id == o.id) {
                    Some(0) => s.started(&o.id),
                    Some(i) => s.transcript.set_waiting(s.drafts[i].block, true),
                    None => {}
                }
                if !s.busy {
                    s.turn_out_tokens = 0;
                }
                s.busy = true;
                s.busy_since_ms = s.now_ms;
                fx.push(Effect::Send(o));
            }
            recovered(s, &mut fx);
        }
        Msg::AttachFailed(e) => {
            // It is still interrupted, and can be tried again.
            s.offer = s.recovering.take();
            let wanted = s.pending_route.take();
            auto::attach_failed(s);
            s.transcript.notice(e.clone(), Level::Error);
            if s.ever_attached {
                // The switch failed; the earlier Claude Code is still running on its route.
                // What was typed for the new route is not sent anywhere else.
                let dropped = s.drop_queue();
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
                    s.set_ready();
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
                let dropped = s.drop_queue();
                s.images.clear();
                if dropped > 0 {
                    s.transcript.notice(
                        format!("{dropped} message(s) typed meanwhile were not sent."),
                        Level::Warn,
                    );
                }
            }
        }
        Msg::Offer(it) => {
            // Too late once the user is in a conversation.
            if s.transcript.only_notices() && s.recovering.is_none() {
                s.offer = Some(*it);
            }
        }
        Msg::OpenAtStart { session, auto } => open_at_start(s, *session, auto, &mut fx),
        Msg::NothingToOpen(why) => {
            s.transcript.notice(why, Level::Warn);
            fx.push(Effect::StartFresh);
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
        Msg::LocalLimit(live) => {
            let limit = match (s.local_context, live) {
                (Some(c), Some(l)) => Some(c.min(l)),
                (c, l) => c.or(l),
            };
            s.local_budget = crate::local::budget_chars(limit);
        }
        // Only the files go back: Claude Code still has the conversation after that message,
        // so the transcript stays as it is.
        Msg::Rewound(Ok(())) => s.transcript.notice(
            "Files rewound to before that message. Claude still remembers what came after it; /clear for a fresh start.",
            Level::Info,
        ),
        Msg::Rewound(Err(e)) => s
            .transcript
            .notice(format!("Rewind failed: {e}"), Level::Error),
        Msg::TakenBack { id, taken } => {
            // Only the answer to the last question: a new chat has forgotten the message.
            if s.taking_back.as_deref() == Some(id.as_str()) {
                s.taking_back = None;
                match taken {
                    Ok(true) => s.put_back(&id),
                    Ok(false) => {
                        s.started(&id);
                        s.flash = Some((
                            "Claude already has that message · Esc interrupts".into(),
                            s.now_ms + 3_000,
                        ));
                    }
                    Err(e) => {
                        s.flash = Some((
                            format!("could not take the message back: {e}"),
                            s.now_ms + 3_000,
                        ));
                    }
                }
            }
        }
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
        Msg::Focus(f) => {
            s.focused = Some(f);
            if !f {
                s.away_since.get_or_insert(s.now_ms);
            } else if let Some(since) = s.away_since.take()
                && s.recap_after_ms > 0
                && s.now_ms.saturating_sub(since) >= s.recap_after_ms
                && !s.busy
            {
                recap(s, false, &mut fx);
            }
        }
        Msg::Diff(Ok(files)) => {
            s.panel = Some(crate::panels::Panel::Diff(crate::panels::DiffView {
                files,
                ..Default::default()
            }));
        }
        Msg::Diff(Err(e)) => s.transcript.notice(e, Level::Info),
        Msg::Stats(v) => s.panel = Some(crate::panels::Panel::Stats(v)),
        Msg::LocalAnswer { purpose, result } => local_answer(s, purpose, result, &mut fx),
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
                        copy_text(s, text, &mut fx);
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
                        waiting: false,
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

    // An open panel takes the keys, but Ctrl and Alt chords still work.
    if s.panel.is_some() && s.prompts.is_empty() && !ctrl && !alt {
        panel_key(s, k);
        return;
    }

    // Windows has no job control to suspend with; there Ctrl+Z means undo. And the terminals
    // there that let Ctrl+V through mean what it does elsewhere.
    let undo = cfg!(windows) && ctrl && !alt && k.code == KeyCode::Char('z');
    let paste = cfg!(windows) && ctrl && !alt && k.code == KeyCode::Char('v');
    let action = match s.keys.action(&k) {
        _ if undo => Some("undo"),
        None if paste => Some("image"),
        a => a,
    };

    // Keys that work everywhere.
    match action {
        Some("details") => {
            s.transcript.toggle_detail();
            return;
        }
        Some("manage") => {
            fx.push(Effect::Manage);
            return;
        }
        Some("panel") => {
            s.side_hidden = !s.side_hidden;
            fx.push(save_layout(s));
            return;
        }
        _ => {}
    }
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
        KeyCode::Char('z') if ctrl && !undo => {
            fx.push(Effect::Suspend);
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

    if k.code == KeyCode::Esc && s.btw.is_some() && s.prompts.is_empty() {
        s.btw = None;
        return;
    }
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
    match action {
        Some("route") => {
            cycle_route(s, fx);
            return;
        }
        Some("editor") => {
            fx.push(Effect::EditInput(s.input.text().to_owned()));
            return;
        }
        Some("history") => {
            open_history(s);
            return;
        }
        Some("find") => {
            s.search = Some(crate::search::Search::default());
            return;
        }
        Some("image") => {
            s.clipboard_pending = true;
            fx.push(Effect::ReadClipboard);
            return;
        }
        _ => {}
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
            if s.transcript.only_notices()
                && let Some(it) = s.offer.clone()
            {
                match route_for(s, &it.session_route()) {
                    Ok(route) => recover(s, it, &route, fx),
                    Err(why) => s.transcript.notice(why, Level::Warn),
                }
                return;
            }
        }
        KeyCode::Esc if s.transcript.selected.is_some() => {
            s.transcript.selected = None;
            return;
        }
        _ => {}
    }

    match action {
        Some("cut_to_end") => s.input.kill_to_end(),
        Some("paste_cut") => s.input.yank(),
        Some("undo") => s.input.undo(),
        Some("stash") => {
            if s.input.unstash() {
                s.flash = Some(("draft restored".into(), s.now_ms + 3_000));
            } else if s.input.stash() {
                let key = s.keys.key("stash");
                s.flash = Some((
                    format!("draft stashed · {key} on an empty input restores it"),
                    s.now_ms + 3_000,
                ));
            }
        }
        _ => match k.code {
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
            KeyCode::Up if s.input.is_empty() && s.edit_queued(fx) => {}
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
        },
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
Ctrl+C clear, interrupt, then twice to quit · Ctrl+D quit · Shift+Tab permission mode · \
PgUp/PgDn scroll · Ctrl+Z suspend · ↑ edit the queued message, or an earlier one · @ attach a file · !command runs it here and sends its \
output with the next message.\n\
Commands: /model, /permissions, /resume, /route claude|local[:backend], /clear, /memory, \
/add-dir, /copy, /loop [interval] <message>, /loop clear, /fork, /rename, /review [ref], /recap, /btw, /handoff, /diff, /stats, /export, /status, /hooks, /rewind, /help, /exit or /quit; any other /command goes to Claude Code (built-ins, \
your commands, plugin skills).\n\
Privacy: switching from a local route to Claude starts a fresh session; nothing from the local \
session is sent.";

/// One of Turbid's own commands.
fn native(s: &mut ChatState, name: &str, args: &str, fx: &mut Vec<Effect>) {
    match name {
        "help" => {
            let (keys, rest) = HELP.split_once('\n').unwrap_or((HELP, ""));
            // Windows has nothing to suspend to.
            let keys = if cfg!(windows) {
                keys.replace("Ctrl+Z suspend", "Ctrl+Z undo")
            } else {
                keys.to_owned()
            };
            let text = format!(
                "{keys}\nYour keys ([chat.keys]): {}\n{rest}",
                s.keys.listing()
            );
            s.transcript.notice(&text, Level::Info);
        }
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
        "copy" => copy_answer(s, args.trim(), fx),
        "loop" => repeat::command(s, args, fx),
        "fork" => fork(s, fx),
        "rename" => rename(s, args.trim(), fx),
        "review" => {
            let base = match args.trim() {
                "" => "HEAD",
                b => b,
            };
            s.transcript.notice(
                format!("Reviewing the changes against {base} on the local model…"),
                Level::Info,
            );
            fx.push(Effect::Review {
                base: base.to_owned(),
            });
        }
        "recap" => recap(s, true, fx),
        "diff" => fx.push(Effect::LoadDiff),
        "stats" => fx.push(Effect::LoadStats),
        "statusline" => {
            let text = format!(
                "Status bar: {}.\nItems: {}.\nChange it in the config: [chat] status_items = \
                 [\"route\", \"model\", …] (turbid config check validates it). Claude Code's \
                 status line command does not run in the chat.",
                s.status_items.join(", "),
                turbid_core::chat_keys::STATUS_ITEMS.join(", ")
            );
            s.transcript.notice(text, Level::Info);
        }
        "btw" => {
            let q = args.trim();
            if q.is_empty() {
                s.transcript.notice("Usage: /btw <question>", Level::Warn);
            } else {
                s.btw = Some(Btw {
                    question: q.to_owned(),
                    answer: None,
                });
                fx.push(Effect::AskLocal {
                    purpose: crate::local::Purpose::Btw,
                    system: crate::local::BTW_SYSTEM.to_owned(),
                    prompt: crate::local::btw_prompt(&s.transcript, q, s.local_budget),
                });
            }
        }
        "handoff" => match crate::local::recap_prompt(&s.transcript, s.local_budget) {
            Some(prompt) => {
                s.handoff_from = Some((s.target_route().to_owned(), s.status.session.clone()));
                s.transcript
                    .notice("Writing a handoff note on the local model…", Level::Info);
                fx.push(Effect::AskLocal {
                    purpose: crate::local::Purpose::Handoff,
                    system: crate::local::HANDOFF_SYSTEM.to_owned(),
                    prompt,
                });
            }
            None => s.transcript.notice("Nothing to hand off yet", Level::Info),
        },
        "hooks" => fx.push(Effect::LoadHooks),
        "rewind" => open_rewind(s),
        "status" => s.transcript.notice(status_text(s), Level::Info),
        "add-dir" => add_dir(s, args.trim(), fx),
        _ => {}
    }
}

/// `/recap`, or coming back after a while away: a local model sums up the session.
fn recap(s: &mut ChatState, asked: bool, fx: &mut Vec<Effect>) {
    match crate::local::recap_prompt(&s.transcript, s.local_budget) {
        Some(prompt) => fx.push(Effect::AskLocal {
            purpose: crate::local::Purpose::Recap,
            system: crate::local::RECAP_SYSTEM.to_owned(),
            prompt,
        }),
        None if asked => s.transcript.notice("Nothing to recap yet", Level::Info),
        None => {}
    }
}

/// A local model answered `/review` or `/recap`.
fn local_answer(
    s: &mut ChatState,
    purpose: crate::local::Purpose,
    result: Result<String, String>,
    fx: &mut Vec<Effect>,
) {
    use crate::local::Purpose;
    match (purpose, result) {
        // Closed before the answer came: dropped.
        (Purpose::Btw, result) => {
            if let Some(b) = &mut s.btw {
                b.answer = Some(result);
            }
        }
        (Purpose::Handoff, Ok(text)) => {
            let route = s.target_route().to_owned();
            let asked = s.handoff_from.take();
            if asked != Some((route.clone(), s.status.session.clone())) {
                s.transcript.notice(
                    "The handoff note was dropped: the route or session changed while it was written",
                    Level::Info,
                );
                return;
            }
            s.transcript.clear();
            relaunch(s, &route, None, true, fx);
            s.transcript.notice(
                "Fresh session: the handoff note is in the input; send it or edit it",
                Level::Info,
            );
            s.input
                .set(&format!("Continuing from an earlier session:\n{text}"));
        }
        (Purpose::Handoff, Err(e)) => {
            s.handoff_from = None;
            s.transcript.notice(format!("Handoff: {e}"), Level::Warn);
        }
        (Purpose::Review, Ok(text)) => {
            s.transcript
                .notice(format!("Local review:\n{text}"), Level::Info);
            let found = !text.trim().eq_ignore_ascii_case("no findings");
            if found && s.input.is_empty() {
                s.input.set(&format!("Fix these review findings:\n{text}"));
            }
        }
        (Purpose::Recap, Ok(text)) => s.transcript.notice(format!("Recap: {text}"), Level::Info),
        (Purpose::Review, Err(e)) => s
            .transcript
            .notice(format!("Local review: {e}"), Level::Warn),
        (Purpose::Recap, Err(e)) => s.transcript.notice(format!("Recap: {e}"), Level::Warn),
    }
}

/// `/rename <name>`: name this session; `/resume` lists it by that name.
fn rename(s: &mut ChatState, name: &str, fx: &mut Vec<Effect>) {
    let Some(session) = s.status.session.clone().filter(|id| !id.is_empty()) else {
        s.transcript.notice("Nothing to rename yet", Level::Warn);
        return;
    };
    if name.is_empty() {
        s.transcript.notice("Usage: /rename <name>", Level::Warn);
        return;
    }
    let name = crate::text::truncate(name, 80);
    s.session_names.insert(session.clone(), name.clone());
    s.transcript
        .notice(format!("Renamed to \"{name}\""), Level::Info);
    fx.push(Effect::Rename { session, name });
}

/// `/fork`: continue this conversation in a new session, on the same route; the original
/// session stays as it was, in `/resume`.
fn fork(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let Some(session) = s.status.session.clone().filter(|id| !id.is_empty()) else {
        s.transcript.notice("Nothing to fork yet", Level::Warn);
        return;
    };
    let route = s.target_route().to_owned();
    relaunch(s, &route, Some(session), false, fx);
    for e in fx.iter_mut() {
        if let Effect::Relaunch { request, .. } = e {
            request.fork = true;
        }
    }
    s.transcript.notice(
        "Forked: this conversation goes on in a new session; the original is still in /resume",
        Level::Info,
    );
}

/// Copies `text`; the status bar says how much.
fn copy_text(s: &mut ChatState, text: String, fx: &mut Vec<Effect>) {
    let n = text.chars().count();
    s.flash = Some((
        format!("copied {n} character{}", if n == 1 { "" } else { "s" }),
        s.now_ms + 3_000,
    ));
    fx.push(Effect::Copy(text));
}

/// `/copy [N]`: the Nth latest answer (1: the last), as the Markdown it arrived in.
fn copy_answer(s: &mut ChatState, args: &str, fx: &mut Vec<Effect>) {
    let n = if args.is_empty() {
        Some(1)
    } else {
        args.parse::<usize>().ok().filter(|n| *n > 0)
    };
    let answers = s
        .transcript
        .blocks
        .iter()
        .rev()
        .filter_map(|b| match &b.kind {
            Kind::Assistant { text, .. } if !text.trim().is_empty() => Some(text),
            _ => None,
        });
    match n.and_then(|n| answers.clone().nth(n - 1)) {
        Some(text) => {
            let text = text.clone();
            let lines = text.lines().count();
            fx.push(Effect::Copy(text));
            s.transcript.notice(
                format!("Copied the answer to the clipboard ({lines} lines)"),
                Level::Info,
            );
        }
        None if answers.clone().next().is_none() => {
            s.transcript.notice("Nothing to copy yet", Level::Warn);
        }
        None => s.transcript.notice(
            format!("Usage: /copy [N], N from 1 to {}", answers.count()),
            Level::Warn,
        ),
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
    let cost = if s.status.subscription {
        "cost included in the subscription".to_owned()
    } else {
        format!("cost ${:.2}", s.status.cost_usd)
    };
    format!(
        "Claude Code {version} · route {} · model {} · mode {}\nsession {} · context {} of {window} tokens · {cost}\nadded folders: {dirs}",
        s.status.route,
        if s.status.model.is_empty() {
            "default"
        } else {
            &s.status.model
        },
        s.status.permission_mode,
        match s.status.session.as_deref() {
            Some(id) => match s.session_names.get(id) {
                Some(n) => format!("{id} \"{n}\""),
                None => id.to_owned(),
            },
            None => "none yet".to_owned(),
        },
        s.status.context_tokens,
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
        "auto" => "Auto: nobody present (only in a worktree)",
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
    if mode == AUTO {
        match auto::refusal(s) {
            Some(why) => s.transcript.notice(why, Level::Warn),
            None => auto::choose(s, fx),
        }
        return;
    }
    auto::leave(s, "you chose another permission mode", fx);
    s.status.permission_mode = mode.to_owned();
    fx.push(Effect::Control(ControlOut::SetPermissionMode {
        mode: mode.to_owned(),
    }));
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

fn open_sessions(s: &mut ChatState, list: Vec<SessionInfo>) {
    for si in &list {
        if let Some(n) = &si.name {
            s.session_names.insert(si.id.clone(), n.clone());
        }
    }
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
                    "{} ago · {tag}{} · {}",
                    crate::sessions::age(si.modified, now),
                    if si.unsent.is_some() {
                        " · interrupted"
                    } else {
                        ""
                    },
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

/// Where a session may be reopened, or why it may not: a local (or maybe-local) one only on a
/// local route.
pub fn route_for(s: &ChatState, route: &SessionRoute) -> Result<String, String> {
    let route = match route {
        SessionRoute::Claude if s.local_only => {
            return Err("That session ran on Claude; this run is local-only".to_owned());
        }
        SessionRoute::Claude => "claude".to_owned(),
        SessionRoute::Local(r) => r.clone(),
        // Stay on the current local route if there is one, else the first local one.
        SessionRoute::Proxied => [&s.status.route, &s.default_route]
            .into_iter()
            .chain(&s.routes)
            .find(|r| r.starts_with("local:"))
            .cloned()
            .ok_or("That session went through a custom endpoint and may be local; no local backend is enabled to resume it on")?,
    };
    if route != "claude" && !s.routes.contains(&route) {
        return Err(format!("That session ran on {route}, which is not enabled"));
    }
    Ok(route)
}

/// Resume a session picked in `/resume`.
fn resume_session(s: &mut ChatState, id: &str, fx: &mut Vec<Effect>) {
    let Some(si) = s.sessions.iter().find(|x| x.id == id).cloned() else {
        return;
    };
    match route_for(s, &si.route) {
        Ok(route) => {
            s.transcript.clear();
            relaunch(s, &route, Some(si.id.clone()), true, fx);
            opening(s, si, &route, fx);
        }
        Err(why) => s.transcript.notice(why, Level::Error),
    }
}

/// `si` is being opened on `route`: show its messages, and expect its unsent text if a crash
/// interrupted it.
fn opening(s: &mut ChatState, si: SessionInfo, route: &str, fx: &mut Vec<Effect>) {
    fx.push(Effect::LoadHistory(si.path.clone()));
    s.transcript.notice(
        format!("Resuming session {} on {route}", short(&si.id)),
        Level::Info,
    );
    if let Some(unsent) = si.unsent.clone() {
        s.recovering = Some(crate::recover::Interrupted {
            at: si.modified,
            session: Some(si),
            route: route.to_owned(),
            unsent,
        });
    }
}

/// Reopen the interrupted conversation on offer, on `route`.
fn recover(s: &mut ChatState, it: crate::recover::Interrupted, route: &str, fx: &mut Vec<Effect>) {
    s.transcript.clear();
    let id = it.session.as_ref().map(|si| si.id.clone());
    relaunch(s, route, id, true, fx);
    if let Some(si) = it.session.clone() {
        opening(s, si, route, fx);
    }
    s.recovering = Some(it);
}

/// Open the session the command line asked for. A run that starts local (`--local`, or a folder
/// pinned to a local model) opens any of them on its own route: nothing leaves the machine.
fn open_at_start(s: &mut ChatState, si: SessionInfo, auto: bool, fx: &mut Vec<Effect>) {
    let route = if s.default_route.starts_with("local:") {
        Ok(s.default_route.clone())
    } else {
        route_for(s, &si.route)
    };
    match route {
        Ok(route) => {
            // The same chat: what was typed while the session was looked up still goes.
            route::relaunch_as(s, &route, Some(si.id.clone()), false, auto, fx);
            opening(s, si, &route, fx);
        }
        Err(why) => {
            s.transcript
                .notice(format!("{why}. Starting a new session."), Level::Error);
            fx.push(Effect::StartFresh);
        }
    }
}

/// The interrupted conversation is open again: its unsent text goes to the input, before
/// anything typed since. Nothing is sent.
fn recovered(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let Some(it) = s.recovering.take() else {
        return;
    };
    let text = it.unsent.texts.join("\n\n");
    if !text.is_empty() {
        let typed = s.input.text().to_owned();
        s.input.set(&if typed.is_empty() {
            text.clone()
        } else {
            format!("{text}\n\n{typed}")
        });
        let mut note = match it.unsent.texts.len() {
            1 => "1 unsent message is back in the input".to_owned(),
            n => format!("{n} unsent messages are back in the input"),
        };
        match it.unsent.images {
            0 => {}
            1 => note.push_str("; 1 image was not kept"),
            n => note.push_str(&format!("; {n} images were not kept")),
        }
        s.transcript.notice(note, Level::Info);
    }
    fx.push(Effect::Adopt {
        old: it.unsent.chats,
        session: it.session.map(|si| si.id),
        text,
    });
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
/// The notice comes with Claude Code's answer ([`Msg::Rewound`]), not before it.
fn rewind(_s: &mut ChatState, uuid: &str, fx: &mut Vec<Effect>) {
    fx.push(Effect::Rewind {
        user_message_id: uuid.to_owned(),
    });
}

fn interrupt(s: &mut ChatState, fx: &mut Vec<Effect>) {
    fx.push(Effect::Control(ControlOut::Interrupt));
    auto::interrupted(s);
    s.transcript.notice("Interrupted by you", Level::Info);
}

/// Shift+Tab: default → acceptEdits → plan → auto (where it can be chosen) → default (bypass
/// only when already on).
fn cycle_mode(s: &mut ChatState, fx: &mut Vec<Effect>) {
    let cycle: Vec<&str> = PERMISSION_MODES
        .iter()
        .copied()
        .filter(|m| match *m {
            "bypassPermissions" => s.status.permission_mode == *m,
            AUTO => s.status.permission_mode == AUTO || auto::refusal(s).is_none(),
            _ => true,
        })
        .collect();
    let i = cycle
        .iter()
        .position(|m| *m == s.status.permission_mode)
        .unwrap_or(0);
    set_mode(s, cycle[(i + 1) % cycle.len()], fx);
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
        let run_local = p.run_local.clone().filter(|_| p.choice == 2);
        if let Some(route) = run_local {
            plan_on_local(s, &route, fx);
            return;
        }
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

/// Keys while `/diff` or `/stats` is open: Esc or q closes, the arrows move, PgUp/PgDn scroll.
fn panel_key(s: &mut ChatState, k: KeyEvent) {
    use crate::panels::Panel;
    let page = usize::from(s.size.1 / 2).max(1);
    match (&mut s.panel, k.code) {
        (_, KeyCode::Esc | KeyCode::Char('q')) => s.panel = None,
        (Some(Panel::Diff(d)), KeyCode::Up) => {
            d.sel = d.sel.saturating_sub(1);
            d.scroll = 0;
        }
        (Some(Panel::Diff(d)), KeyCode::Down) => {
            d.sel = (d.sel + 1).min(d.files.len().saturating_sub(1));
            d.scroll = 0;
        }
        (Some(Panel::Diff(d)), KeyCode::PageDown) => d.scroll += page,
        (Some(Panel::Diff(d)), KeyCode::PageUp) => d.scroll = d.scroll.saturating_sub(page),
        (Some(Panel::Stats(v)), KeyCode::Down | KeyCode::PageDown) => v.scroll += 1,
        (Some(Panel::Stats(v)), KeyCode::Up | KeyCode::PageUp) => {
            v.scroll = v.scroll.saturating_sub(1);
        }
        _ => {}
    }
}

/// A plan approved to run on a local model: allow it with edits accepted, switch to the local
/// route in the same session, and queue the message that carries the work on there (the
/// relaunch cuts whatever Claude was still writing).
fn plan_on_local(s: &mut ChatState, route: &str, fx: &mut Vec<Effect>) {
    // With the gates on, the plan's `Files:` and `Estimate:` become the task they hold the
    // local run to.
    let plan = s
        .prompts
        .front()
        .and_then(|p| p.ask.input.get("plan"))
        .and_then(serde_json::Value::as_str)
        .map(turbid_core::gates::Task::from_markdown)
        .filter(|t| s.gates && (t.has_scope() || t.estimate_lines.is_some()));
    answer(s, true, fx);
    if let Some(task) = plan {
        fx.push(Effect::WriteTask(task.to_toml()));
    }
    s.status.permission_mode = "acceptEdits".to_owned();
    switch_route(s, route, fx);
    s.transcript.notice(
        format!("Plan approved; it runs on {route} with edits accepted"),
        Level::Info,
    );
    let text = "Go ahead with the plan.".to_owned();
    s.send(
        Outgoing {
            id: uuid::Uuid::new_v4().to_string(),
            content: vec![out::text(&text)],
            text,
        },
        (Vec::new(), Vec::new()),
        fx,
    );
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
        Click::Loop => repeat::show(s),
        Click::CopyCode { block, nth } => {
            let code = match s.transcript.blocks.get(block).map(|b| &b.kind) {
                Some(Kind::Assistant { text, .. }) => crate::markdown::code_block(text, nth),
                _ => None,
            };
            if let Some(code) = code.filter(|c| !c.is_empty()) {
                copy_text(s, code, fx);
            }
        }
        Click::Route => native(s, "route", "", fx),
        Click::Model => native(s, "model", "", fx),
        Click::Mode => cycle_mode(s, fx),
        Click::Context => {
            if !maybe_local(&s.status.route) {
                fx.push(Effect::AskContextUsage(s.context_epoch));
            }
        }
        Click::Thinking => s.thinking_open = !s.thinking_open,
        Click::Goal => {
            if usize::from(s.size.0) >= crate::view::SIDE_MIN_WIDTH {
                s.goal_open = !s.goal_open;
                if s.side_hidden {
                    s.side_hidden = false;
                    s.goal_open = true;
                    fx.push(save_layout(s));
                }
            } else if let Some(g) = &s.status.goal {
                let mut text = format!(
                    "Goal: {}",
                    g.condition
                        .as_deref()
                        .unwrap_or("(Claude Code did not say)")
                );
                if let Some(r) = &g.last_reason {
                    text.push_str("\nLast check: ");
                    text.push_str(r);
                }
                s.transcript.notice(text, Level::Info);
            }
        }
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
