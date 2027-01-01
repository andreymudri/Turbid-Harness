//! The conversation as blocks, built from engine lines, and drawn bottom-up so only what is on
//! screen is ever laid out. Each block caches its lines per width and version.

use crate::diff::{self, Change};
use crate::markdown;
use crate::text::{Piece, truncate, wrap};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use turbid_engine::protocol::{ApiMessage, ContentBlock, StreamEvent, UserMsg};
use turbid_tui::theme::ChatTheme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    /// Its input is still streaming in.
    Streaming,
    /// Waiting for the user's approval.
    Asking,
    Running,
    Done,
    Failed,
    Denied,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub input: Value,
    pub partial_json: String,
    pub status: ToolStatus,
    pub output: Option<(String, bool)>,
    pub change: Option<Change>,
    /// A subagent's messages (`parent_tool_use_id` = this tool's id).
    pub children: Vec<Block>,
    /// What the user answered, for `AskUserQuestion`.
    pub answer: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    User {
        text: String,
        images: usize,
        queued: bool,
        /// It was queued for a route that never came: it was not sent anywhere.
        dropped: bool,
        /// Claude Code has it, behind the turn it is on.
        waiting: bool,
    },
    /// A message (or its separator) taken back to edit: not drawn. Its place stays, so the
    /// indexes of the blocks after it hold.
    TakenBack,
    Assistant {
        text: String,
        streaming: bool,
    },
    Thinking {
        text: String,
    },
    Tool(Box<Tool>),
    Notice {
        text: String,
        level: Level,
    },
    Unsupported {
        kind: String,
    },
    /// The separator that starts a turn.
    Turn(TurnInfo),
}

/// One turn: a user message and everything until Claude Code's result for it.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnInfo {
    pub n: usize,
    pub local: bool,
    /// `claude` or `local qwen8b`.
    pub label: String,
    pub started_ms: u64,
    pub duration_ms: Option<u64>,
    /// While the turn runs: its elapsed time, in whole seconds (see [`Transcript::tick`]).
    pub live_ms: Option<u64>,
    /// Claude's cost for the turn; never shown for a local turn ("free").
    pub cost: Option<f64>,
    /// No cost in the separator: the session runs on a subscription.
    pub hide_cost: bool,
    pub out_tokens: u64,
    /// The turn will never get a result (its conversation was left).
    pub abandoned: bool,
    /// Said once, in the separator: a route switch before this turn.
    pub note: Option<String>,
}

impl TurnInfo {
    /// Output tokens per second, once the turn is over.
    pub fn tok_per_s(&self) -> Option<f64> {
        let d = self.duration_ms?;
        (d > 0 && self.out_tokens > 0).then(|| self.out_tokens as f64 * 1000.0 / d as f64)
    }
}

/// What the transcript is drawn as: blocks, runs of tool calls, and folded turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Block(usize),
    /// Consecutive tool calls (and the thinking between them) of one turn.
    Group {
        start: usize,
        end: usize,
        open: bool,
    },
    /// A turn of an earlier session, drawn as its separator, its prompt and one summary line.
    Fold {
        start: usize,
        end: usize,
    },
}

impl Unit {
    pub fn start(&self) -> usize {
        match *self {
            Unit::Block(i) => i,
            Unit::Group { start, .. } | Unit::Fold { start, .. } => start,
        }
    }

    fn end(&self) -> usize {
        match *self {
            Unit::Block(i) => i + 1,
            Unit::Group { end, .. } | Unit::Fold { end, .. } => end,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub kind: Kind,
    /// Ran on a local model (teal rail) or on Claude (amber rail).
    pub local: bool,
    /// The turn it belongs to (0: before the first one).
    pub turn: usize,
    version: u64,
    cache: Option<(usize, u64, bool, Vec<Line<'static>>)>,
    /// The closed blocks of an answer still streaming, laid out once.
    stream: markdown::Stream,
    /// How many lines at the start of `cache` are the stream's kept lines with their rail.
    railed: usize,
}

impl Block {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            local: false,
            turn: 0,
            version: 0,
            cache: None,
            stream: markdown::Stream::default(),
            railed: 0,
        }
    }

    fn touch(&mut self) {
        self.version += 1;
    }
}

/// Where a tool block lives: its top-level block and, for a subagent's tool, the index in
/// that block's children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct At(usize, Option<usize>);

/// `fold_below`, `no_ack_before`, `session_start` and `user_ids` before a new session.
type SessionMarks = (usize, usize, usize, Vec<(usize, String)>);

/// Where the live text of a stream goes, keyed by (parent tool, block index).
type LiveKey = (Option<String>, u64);

#[derive(Debug, Default)]
pub struct Transcript {
    pub blocks: Vec<Block>,
    tools: HashMap<String, At>,
    live: HashMap<LiveKey, At>,
    streamed: HashSet<String>,
    /// Draw every tool's full output and every diff (Ctrl+O).
    pub detail: bool,
    detail_version: u64,
    /// User blocks Claude Code confirmed, with the uuid it echoed (for rewind).
    user_ids: Vec<(usize, String)>,
    /// Blocks before this index came from a resumed session's file: no echo is theirs.
    no_ack_before: usize,
    /// The route new blocks run on.
    pub local: bool,
    /// Turns begun so far.
    turns: usize,
    /// Turns numbered below this belong to an earlier session and are folded.
    fold_below: usize,
    /// Folds and tool groups the user opened or closed, by their first block.
    toggles: HashMap<usize, bool>,
    /// The fold or group Alt+Up/Down selected, by its first block.
    pub selected: Option<usize>,
    /// For each line [`Transcript::visible`] last returned: the unit's first block and the
    /// line's index in that unit (`None` for the gaps between units).
    pub owners: Vec<Option<(usize, usize)>>,
    /// Goes into the next turn's separator.
    note: Option<String>,
    /// Blocks from here on belong to the current session: a fold of an earlier turn ends here.
    session_start: usize,
    /// Where each new session began, oldest first: a fold never runs past one.
    boundaries: Vec<usize>,
    /// What `new_session` changed, to put back if the new session never starts.
    undo: Option<SessionMarks>,
    /// Turn separators show no cost (a subscription's cost is not a bill).
    hide_cost: bool,
}

impl Transcript {
    pub fn push(&mut self, kind: Kind) -> usize {
        let mut b = Block::new(kind);
        b.local = self.local;
        b.turn = self.turns;
        self.blocks.push(b);
        self.blocks.len() - 1
    }

    /// Start a turn: its separator goes before the user's message.
    pub fn begin_turn(&mut self, local: bool, label: String, now_ms: u64) {
        self.local = local;
        self.turns += 1;
        let note = self.note.take();
        self.push(Kind::Turn(TurnInfo {
            n: self.turns,
            local,
            label,
            started_ms: now_ms,
            duration_ms: None,
            live_ms: None,
            cost: None,
            hide_cost: self.hide_cost,
            out_tokens: 0,
            abandoned: false,
            note,
        }));
    }

    /// From now on no turn separator shows a cost, the ones already drawn included.
    pub fn hide_cost(&mut self) {
        if self.hide_cost {
            return;
        }
        self.hide_cost = true;
        for b in &mut self.blocks {
            if let Kind::Turn(t) = &mut b.kind {
                t.hide_cost = true;
                b.touch();
            }
        }
    }

    /// The open turn's elapsed time: its separator is drawn again once a second, and nothing
    /// else.
    pub fn tick(&mut self, now_ms: u64) {
        // The running turn is the oldest open one (as for `end_turn`); later open ones are
        // messages queued behind it. Walk back only to the last turn that ended.
        let mut running = None;
        for (i, b) in self.blocks.iter().enumerate().rev() {
            if let Kind::Turn(t) = &b.kind {
                if t.duration_ms.is_some() || t.abandoned {
                    break;
                }
                running = Some(i);
            }
        }
        let Some(b) = running.and_then(|i| self.blocks.get_mut(i)) else {
            return;
        };
        if let Kind::Turn(t) = &mut b.kind {
            let ms = now_ms.saturating_sub(t.started_ms) / 1000 * 1000;
            if t.live_ms != Some(ms) {
                t.live_ms = Some(ms);
                b.touch();
            }
        }
    }

    /// Claude Code's result for the oldest turn still open.
    pub fn end_turn(
        &mut self,
        duration_ms: Option<u64>,
        cost: Option<f64>,
        out_tokens: u64,
        now_ms: u64,
    ) {
        for b in &mut self.blocks {
            if let Kind::Turn(t) = &mut b.kind
                && t.duration_ms.is_none()
                && !t.abandoned
            {
                t.duration_ms = Some(duration_ms.unwrap_or(now_ms.saturating_sub(t.started_ms)));
                t.cost = if t.local { None } else { cost };
                t.out_tokens = out_tokens;
                b.touch();
                return;
            }
        }
    }

    /// The conversation goes on in a new session (local to Claude): what is on screen stays,
    /// folded, but nothing of it is ever acknowledged, rewound to or answered again.
    pub fn new_session(&mut self, note: impl Into<String>) {
        self.undo = Some((
            self.fold_below,
            self.no_ack_before,
            self.session_start,
            std::mem::take(&mut self.user_ids),
        ));
        self.leave(note);
        self.fold_below = self.turns + 1;
        self.no_ack_before = self.blocks.len();
        self.session_start = self.blocks.len();
        self.boundaries.push(self.blocks.len());
    }

    /// The new session started: there is nothing to put back any more.
    pub fn session_started(&mut self) {
        self.undo = None;
    }

    /// The new session never started and the old one goes on: its turns unfold and its
    /// messages can be rewound to again.
    pub fn session_failed(&mut self) {
        if let Some((fold_below, no_ack_before, session_start, user_ids)) = self.undo.take() {
            self.fold_below = fold_below;
            self.no_ack_before = no_ack_before;
            self.session_start = session_start;
            self.user_ids = user_ids;
            self.boundaries.pop();
        }
    }

    /// Open turns will get no result now; the next separator says why.
    pub fn leave(&mut self, note: impl Into<String>) {
        self.abandon(true);
        self.live.clear();
        self.note = Some(note.into());
    }

    /// The same session goes on after a restart: the turn being answered is cut, queued
    /// turns are still sent and answered.
    pub fn leave_sent(&mut self, note: impl Into<String>) {
        self.abandon(false);
        self.live.clear();
        self.note = Some(note.into());
    }

    fn abandon(&mut self, queued_too: bool) {
        let n = self.blocks.len();
        for i in 0..n {
            let open = matches!(&self.blocks[i].kind, Kind::Turn(t) if t.duration_ms.is_none() && !t.abandoned);
            if !open {
                continue;
            }
            // One waiting behind the cut turn is sent again to the next child.
            let queued = (i + 1..n)
                .take_while(|&j| !matches!(self.blocks[j].kind, Kind::Turn(_)))
                .any(|j| {
                    matches!(
                        self.blocks[j].kind,
                        Kind::User { queued: true, .. } | Kind::User { waiting: true, .. }
                    )
                });
            if queued_too || !queued {
                if let Kind::Turn(t) = &mut self.blocks[i].kind {
                    t.abandoned = true;
                }
                self.blocks[i].touch();
            }
        }
    }

    /// Every turn's separator data, oldest first.
    pub fn turns(&self) -> impl Iterator<Item = &TurnInfo> {
        self.blocks.iter().filter_map(|b| match &b.kind {
            Kind::Turn(t) => Some(t),
            _ => None,
        })
    }

    pub fn notice(&mut self, text: impl Into<String>, level: Level) {
        self.push(Kind::Notice {
            text: text.into(),
            level,
        });
    }

    pub fn toggle_detail(&mut self) {
        self.detail = !self.detail;
        self.detail_version += 1;
    }

    /// The blocks so far are a resumed session's history, not messages sent now.
    pub fn history_loaded(&mut self) {
        self.no_ack_before = self.blocks.len();
    }

    /// Claude Code echoed a user message: the oldest user block sent in this run without an id
    /// is that one.
    pub fn ack_user(&mut self, uuid: &str) {
        if self.user_ids.iter().any(|(_, u)| u == uuid) {
            return;
        }
        let taken: HashSet<usize> = self.user_ids.iter().map(|(i, _)| *i).collect();
        // Never a message still waiting or dropped: its echo cannot have come yet.
        if let Some(i) = self.blocks.iter().enumerate().position(|(i, b)| {
            i >= self.no_ack_before
                && matches!(
                    b.kind,
                    Kind::User {
                        queued: false,
                        dropped: false,
                        ..
                    }
                )
                && !taken.contains(&i)
        }) {
            self.user_ids.push((i, uuid.to_owned()));
        }
    }

    /// Confirmed user messages, oldest first: (uuid, text).
    pub fn user_messages(&self) -> Vec<(String, String)> {
        self.user_ids
            .iter()
            .filter_map(|(i, u)| match &self.blocks.get(*i)?.kind {
                Kind::User { text, .. } => Some((u.clone(), text.clone())),
                _ => None,
            })
            .collect()
    }

    pub fn clear(&mut self) {
        *self = Self {
            detail: self.detail,
            local: self.local,
            hide_cost: self.hide_cost,
            ..Self::default()
        };
    }

    fn at_mut(&mut self, at: At) -> Option<&mut Block> {
        let top = self.blocks.get_mut(at.0)?;
        match at.1 {
            None => Some(top),
            Some(c) => {
                top.touch();
                match &mut top.kind {
                    Kind::Tool(t) => t.children.get_mut(c),
                    _ => None,
                }
            }
        }
    }

    pub fn tool_mut(&mut self, id: &str) -> Option<&mut Tool> {
        let at = *self.tools.get(id)?;
        let b = self.at_mut(at)?;
        b.touch();
        match &mut b.kind {
            Kind::Tool(t) => Some(t),
            _ => None,
        }
    }

    /// Record what the user answered to an `AskUserQuestion`.
    pub fn set_answer(&mut self, id: &str, answer: String) {
        if let Some(t) = self.tool_mut(id) {
            t.answer = Some(answer);
        }
    }

    /// Append a block under `parent` (a subagent's tool) or at the top level.
    fn add(&mut self, parent: Option<&str>, kind: Kind) -> At {
        let top = parent.and_then(|p| self.tools.get(p).copied()).map(|a| a.0);
        match top {
            Some(t) => {
                let b = &mut self.blocks[t];
                b.touch();
                if let Kind::Tool(tool) = &mut b.kind {
                    let mut child = Block::new(kind);
                    child.local = b.local;
                    child.turn = b.turn;
                    tool.children.push(child);
                    return At(t, Some(tool.children.len() - 1));
                }
                At(self.push(kind), None)
            }
            None => At(self.push(kind), None),
        }
    }

    fn add_tool(
        &mut self,
        parent: Option<&str>,
        id: String,
        name: String,
        input: Value,
        status: ToolStatus,
    ) -> At {
        let change = Change::from_tool(&name, &input);
        let at = self.add(
            parent,
            Kind::Tool(Box::new(Tool {
                id: id.clone(),
                name,
                input,
                partial_json: String::new(),
                status,
                output: None,
                change,
                children: Vec::new(),
                answer: None,
            })),
        );
        self.tools.insert(id, at);
        at
    }

    pub fn on_stream(&mut self, parent: Option<&str>, ev: &StreamEvent) {
        let key = |i: u64| (parent.map(str::to_owned), i);
        match ev {
            StreamEvent::MessageStart { id } => {
                if let Some(id) = id {
                    self.streamed.insert(id.clone());
                }
                self.live.retain(|(p, _), _| p.as_deref() != parent);
            }
            StreamEvent::BlockStart { index, block } => {
                let at = match block {
                    ContentBlock::Text(t) => self.add(
                        parent,
                        Kind::Assistant {
                            text: t.clone(),
                            streaming: true,
                        },
                    ),
                    ContentBlock::Thinking(t) => {
                        self.add(parent, Kind::Thinking { text: t.clone() })
                    }
                    ContentBlock::ToolUse { id, name, input } => self.add_tool(
                        parent,
                        id.clone(),
                        name.clone(),
                        input.clone(),
                        ToolStatus::Streaming,
                    ),
                    _ => return,
                };
                self.live.insert(key(*index), at);
            }
            StreamEvent::TextDelta { index, text } | StreamEvent::ThinkingDelta { index, text } => {
                if let Some(at) = self.live.get(&key(*index)).copied()
                    && let Some(b) = self.at_mut(at)
                {
                    match &mut b.kind {
                        Kind::Assistant { text: t, .. } | Kind::Thinking { text: t } => {
                            t.push_str(text)
                        }
                        _ => {}
                    }
                    b.touch();
                }
            }
            StreamEvent::InputJsonDelta {
                index,
                partial_json,
            } => {
                if let Some(at) = self.live.get(&key(*index)).copied()
                    && let Some(b) = self.at_mut(at)
                {
                    if let Kind::Tool(t) = &mut b.kind {
                        t.partial_json.push_str(partial_json);
                    }
                    b.touch();
                }
            }
            StreamEvent::BlockStop { index } => {
                if let Some(at) = self.live.get(&key(*index)).copied()
                    && let Some(b) = self.at_mut(at)
                {
                    match &mut b.kind {
                        Kind::Assistant { streaming, .. } => *streaming = false,
                        Kind::Tool(t) => {
                            if let Ok(v) = serde_json::from_str::<Value>(&t.partial_json) {
                                t.change = Change::from_tool(&t.name, &v);
                                t.input = v;
                            }
                            t.status = ToolStatus::Running;
                        }
                        _ => {}
                    }
                    b.touch();
                }
            }
            _ => {}
        }
    }

    /// A complete assistant message. Text already streamed is skipped; tool calls take their
    /// final input. Messages that were not streamed (a subagent's) are added whole.
    pub fn on_assistant(&mut self, parent: Option<&str>, msg: &ApiMessage) {
        let streamed = msg.id.as_ref().is_some_and(|id| self.streamed.contains(id));
        for block in &msg.content {
            match block {
                ContentBlock::ToolUse { id, name, input } => {
                    if let Some(t) = self.tool_mut(id) {
                        t.input = input.clone();
                        t.change = Change::from_tool(name, input);
                        if t.status == ToolStatus::Streaming {
                            t.status = ToolStatus::Running;
                        }
                    } else {
                        self.add_tool(
                            parent,
                            id.clone(),
                            name.clone(),
                            input.clone(),
                            ToolStatus::Running,
                        );
                    }
                }
                ContentBlock::Text(t) if !streamed && !t.trim().is_empty() => {
                    self.add(
                        parent,
                        Kind::Assistant {
                            text: t.clone(),
                            streaming: false,
                        },
                    );
                }
                ContentBlock::Thinking(t) if !streamed && !t.trim().is_empty() => {
                    self.add(parent, Kind::Thinking { text: t.clone() });
                }
                _ => {}
            }
        }
    }

    /// Tool results from a user message (Claude Code's side of a tool call).
    pub fn on_user(&mut self, u: &UserMsg) {
        for block in &u.message.content {
            if let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } = block
                && let Some(t) = self.tool_mut(tool_use_id)
            {
                let text = result_text(content);
                t.status = if t.status == ToolStatus::Denied {
                    ToolStatus::Denied
                } else if *is_error {
                    ToolStatus::Failed
                } else {
                    ToolStatus::Done
                };
                t.output = Some((text, *is_error));
            }
        }
    }

    /// The queue was thrown away: its messages were never sent, and say so.
    pub fn drop_queued(&mut self) {
        for b in &mut self.blocks {
            if let Kind::User {
                queued, dropped, ..
            } = &mut b.kind
                && *queued
            {
                *queued = false;
                *dropped = true;
                b.touch();
            }
        }
    }

    /// Mark the first queued user message as sent.
    pub fn sent(&mut self) {
        // Only this session's messages: an earlier one's queue was dropped, not sent.
        for b in self.blocks.iter_mut().skip(self.session_start) {
            if let Kind::User { queued, .. } = &mut b.kind
                && *queued
            {
                *queued = false;
                b.touch();
                return;
            }
        }
    }

    /// Whether user block `i` waits behind the turn Claude is on.
    pub fn set_waiting(&mut self, i: usize, on: bool) {
        if let Some(b) = self.blocks.get_mut(i)
            && let Kind::User { waiting, .. } = &mut b.kind
            && *waiting != on
        {
            *waiting = on;
            b.touch();
        }
    }

    /// User block `i` was taken back before Claude got it: it and its separator go away, and
    /// what came after belongs to the turn before.
    pub fn take_back(&mut self, i: usize) {
        let Some(b) = self.blocks.get_mut(i) else {
            return;
        };
        if !matches!(b.kind, Kind::User { .. }) {
            return;
        }
        let turn = b.turn;
        b.kind = Kind::TakenBack;
        b.touch();
        if let Some(sep) = i.checked_sub(1).and_then(|p| self.blocks.get_mut(p))
            && let Kind::Turn(t) = &mut sep.kind
        {
            // Why the turn began here (a route switch) is said by the next one.
            let note = t.note.take();
            self.note = self.note.take().or(note);
            sep.kind = Kind::TakenBack;
            sep.touch();
        }
        for b in &mut self.blocks {
            if b.turn == turn {
                b.turn = turn.saturating_sub(1);
            }
        }
        if self.turns == turn {
            self.turns = turn.saturating_sub(1);
        }
    }

    /// How the blocks are drawn right now: folds, tool groups and single blocks, in order.
    pub fn units(&self) -> Vec<Unit> {
        let n = self.blocks.len();
        let mut out = Vec::new();
        let mut i = 0;
        while i < n {
            let b = &self.blocks[i];
            match &b.kind {
                Kind::Turn(t) => {
                    let mut end = (i + 1..n)
                        .find(|&j| matches!(self.blocks[j].kind, Kind::Turn(_)))
                        .unwrap_or(n);
                    // What came after the session ended (its notices) is never folded away.
                    if let Some(&b) = self.boundaries.iter().find(|&&b| b > i) {
                        end = end.min(b);
                    }
                    let open = self.detail || self.toggles.get(&i).copied().unwrap_or(false);
                    if t.n < self.fold_below && !open {
                        out.push(Unit::Fold { start: i, end });
                        i = end;
                    } else {
                        out.push(Unit::Block(i));
                        i += 1;
                    }
                }
                Kind::Tool(_) => {
                    let mut j = i;
                    let mut last = i;
                    while j < n && self.blocks[j].turn == b.turn {
                        match self.blocks[j].kind {
                            Kind::Tool(_) => last = j,
                            Kind::Thinking { .. } | Kind::TakenBack => {}
                            _ => break,
                        }
                        j += 1;
                    }
                    let end = last + 1;
                    // Closed from the start: the header line names each tool and its status.
                    let open = self.detail || self.toggles.get(&i).copied().unwrap_or(false);
                    out.push(Unit::Group {
                        start: i,
                        end,
                        open,
                    });
                    i = end;
                }
                // Thinking lives in the right column unless every detail is shown.
                Kind::Thinking { .. } if !self.detail => i += 1,
                Kind::TakenBack => i += 1,
                _ => {
                    out.push(Unit::Block(i));
                    i += 1;
                }
            }
        }
        out
    }

    /// The first blocks of what Alt+Up/Down can select: tool groups, folds and opened folds.
    pub fn foldables(&self) -> Vec<usize> {
        self.units()
            .into_iter()
            .filter_map(|u| match u {
                Unit::Group { start, .. } | Unit::Fold { start, .. } => Some(start),
                Unit::Block(i) => match &self.blocks[i].kind {
                    Kind::Turn(t) if t.n < self.fold_below => Some(i),
                    _ => None,
                },
            })
            .collect()
    }

    /// Open or close the fold or group starting at block `start`. Returns the last block it
    /// covers, to keep in view.
    pub fn toggle(&mut self, start: usize) -> usize {
        let unit = self.units().into_iter().find(|u| u.start() == start);
        let (open, last) = match unit {
            Some(Unit::Group { open, end, .. }) => (open, end - 1),
            Some(Unit::Fold { end, .. }) => (false, end - 1),
            // An opened fold: its turn runs to the next separator.
            _ => (
                true,
                (start + 1..self.blocks.len())
                    .find(|&j| matches!(self.blocks[j].kind, Kind::Turn(_)))
                    .unwrap_or(self.blocks.len())
                    - 1,
            ),
        };
        self.toggles.insert(start, !open);
        if open { start } else { last }
    }

    /// Open whatever hides block `index` (a group inside a folded turn too), so it can be
    /// scrolled to.
    pub fn reveal(&mut self, index: usize) {
        for _ in 0..2 {
            self.reveal_once(index);
        }
    }

    fn reveal_once(&mut self, index: usize) {
        for u in self.units() {
            match u {
                // A fold's first block is its separator, always shown; a closed group hides
                // all of its blocks.
                Unit::Fold { start, end } if (start + 1..end).contains(&index) => {
                    self.toggles.insert(start, true);
                }
                Unit::Group {
                    start,
                    end,
                    open: false,
                } if (start..end).contains(&index) => {
                    self.toggles.insert(start, true);
                }
                _ => {}
            }
        }
    }

    /// Rows below the unit holding block `index`: the scroll that puts its last line at the
    /// bottom of the view.
    pub fn rows_after(
        &mut self,
        index: usize,
        width: usize,
        theme: &ChatTheme,
        _route: Style,
    ) -> usize {
        let units = self.units();
        let Some(k) = units
            .iter()
            .position(|u| (u.start()..u.end()).contains(&index))
        else {
            return 0;
        };
        let own_gap = usize::from(self.gap(&units, k, theme).is_some());
        let rest: usize = (k + 1..units.len())
            .map(|j| {
                self.unit_lines(&units, j, width, theme).len()
                    + usize::from(self.gap(&units, j, theme).is_some())
            })
            .sum();
        own_gap + rest
    }

    /// How many rows the unit holding block `index` takes at `width`.
    pub fn block_rows(
        &mut self,
        index: usize,
        width: usize,
        theme: &ChatTheme,
        _route: Style,
    ) -> usize {
        let units = self.units();
        units
            .iter()
            .position(|u| (u.start()..u.end()).contains(&index))
            .map_or(0, |k| self.unit_lines(&units, k, width, theme).len())
    }

    /// The lines to show for a viewport `height` rows tall, `scroll` rows up from the bottom.
    /// Returns the lines and whether the top of the conversation is in view.
    /// Nothing but notices so far: no conversation has started.
    pub fn only_notices(&self) -> bool {
        self.blocks
            .iter()
            .all(|b| matches!(b.kind, Kind::Notice { .. }))
    }

    pub fn visible(
        &mut self,
        width: usize,
        height: usize,
        scroll: usize,
        theme: &ChatTheme,
        _route: Style,
    ) -> (Vec<Line<'static>>, bool) {
        let need = height + scroll;
        let units = self.units();
        let mut rev: Vec<Line<'static>> = Vec::with_capacity(need);
        let mut owners: Vec<Option<(usize, usize)>> = Vec::with_capacity(need);
        let mut reached_top = true;
        for k in (0..units.len()).rev() {
            if let Some(g) = self.gap(&units, k, theme) {
                rev.push(g);
                owners.push(None);
            }
            let start = units[k].start();
            match units[k] {
                // A block (a long answer, say) is not copied past what the view needs.
                Unit::Block(i) if self.selected != Some(i) => {
                    let room = need.saturating_sub(rev.len());
                    let lines = block_lines(
                        &mut self.blocks[i],
                        width,
                        theme,
                        self.detail,
                        self.detail_version,
                    );
                    let n = lines.len();
                    let from = n.saturating_sub(room);
                    rev.extend(lines[from..].iter().rev().cloned());
                    owners.extend((from..n).rev().map(|j| Some((start, j))));
                    if n > room {
                        reached_top = false;
                        break;
                    }
                }
                _ => {
                    let lines = self.unit_lines(&units, k, width, theme);
                    owners.extend((0..lines.len()).rev().map(|j| Some((start, j))));
                    rev.extend(lines.into_iter().rev());
                }
            }
            if rev.len() >= need && k > 0 {
                reached_top = false;
                break;
            }
        }
        let total = rev.len();
        let start = scroll.min(total);
        let end = (scroll + height).min(total);
        let mut out: Vec<Line<'static>> = rev[start..end].to_vec();
        out.reverse();
        let mut own = owners[start.min(owners.len())..end.min(owners.len())].to_vec();
        own.reverse();
        self.owners = own;
        let top_visible = reached_top && end >= total;
        (out, top_visible)
    }

    /// Which code block of the answer at `block` has its copy button on line `line`, as last
    /// laid out.
    pub fn copy_button(&self, block: usize, line: usize) -> Option<usize> {
        let b = self.blocks.get(block)?;
        let Kind::Assistant { .. } = b.kind else {
            return None;
        };
        let (_, _, _, lines) = b.cache.as_ref()?;
        if !markdown::has_copy(lines.get(line)?) {
            return None;
        }
        Some(
            lines[..line]
                .iter()
                .filter(|l| markdown::has_copy(l))
                .count(),
        )
    }

    /// The line under unit `k`: blank before a new turn or around notices, the rail inside a
    /// turn.
    fn gap(&self, units: &[Unit], k: usize, theme: &ChatTheme) -> Option<Line<'static>> {
        let Some(next) = units.get(k + 1) else {
            return Some(Line::default());
        };
        let here = &self.blocks[units[k].start()];
        let there = &self.blocks[next.start()];
        let railed = |b: &Block| {
            !matches!(
                b.kind,
                Kind::Turn(_) | Kind::Notice { .. } | Kind::Unsupported { .. }
            )
        };
        if matches!(here.kind, Kind::Turn(_)) && matches!(units[k], Unit::Block(_)) {
            // A separator sits right on its prompt.
            return None;
        }
        Some(
            if railed(there) && railed(here) && there.turn == here.turn && there.turn > 0 {
                Line::from(Span::styled("┃", theme.side(there.local)))
            } else {
                Line::default()
            },
        )
    }

    /// The lines of unit `k` (separators of a turn have no blank under them: see `gap`).
    fn unit_lines(
        &mut self,
        units: &[Unit],
        k: usize,
        width: usize,
        theme: &ChatTheme,
    ) -> Vec<Line<'static>> {
        let detail = self.detail;
        let dv = self.detail_version;
        let selected = self.selected == Some(units[k].start());
        let mut out: Vec<Line<'static>> = match units[k] {
            Unit::Block(i) => block_lines(&mut self.blocks[i], width, theme, detail, dv).to_vec(),
            Unit::Group { start, end, open } => {
                let tools = self.blocks[start..end]
                    .iter()
                    .filter(|b| matches!(b.kind, Kind::Tool(_)))
                    .count();
                let local = self.blocks[start].local;
                let mut lines = Vec::new();
                if !open || tools > 1 || selected || self.toggles.contains_key(&start) {
                    lines.push(group_line(
                        &self.blocks[start..end],
                        open,
                        selected,
                        local,
                        width,
                        theme,
                    ));
                }
                if open {
                    for i in start..end {
                        lines.extend_from_slice(block_lines(
                            &mut self.blocks[i],
                            width,
                            theme,
                            detail,
                            dv,
                        ));
                    }
                }
                lines
            }
            Unit::Fold { start, end } => {
                let mut lines =
                    block_lines(&mut self.blocks[start], width, theme, detail, dv).to_vec();
                if let Some(u) =
                    (start + 1..end).find(|&i| matches!(self.blocks[i].kind, Kind::User { .. }))
                {
                    lines.extend_from_slice(block_lines(
                        &mut self.blocks[u],
                        width,
                        theme,
                        detail,
                        dv,
                    ));
                }
                lines.push(fold_line(&self.blocks[start..end], selected, width, theme));
                lines
            }
        };
        if selected
            && let Unit::Block(_) = units[k]
            && let Some(first) = out.first_mut()
        {
            *first = std::mem::take(first).patch_style(theme.base.selected);
        }
        out
    }
}

/// The rail mark and its style for the first line of a block.
fn rail(kind: &Kind, local: bool, theme: &ChatTheme) -> Option<(&'static str, Style)> {
    let side = theme.side(local);
    match kind {
        Kind::User { .. } => Some(("◉ ", side)),
        Kind::Assistant { .. } | Kind::Thinking { .. } => Some(("┃ ", side)),
        Kind::Tool(t) if t.status == ToolStatus::Asking => Some(("◆ ", theme.base.warn)),
        Kind::Tool(t) if matches!(t.name.as_str(), "Task" | "Agent") => Some(("◇ ", side)),
        Kind::Tool(_) => Some(("┃ ", side)),
        Kind::Turn(_) | Kind::Notice { .. } | Kind::Unsupported { .. } | Kind::TakenBack => None,
    }
}

fn mark(t: &Tool, theme: &ChatTheme) -> (&'static str, Style) {
    let base = &theme.base;
    match t.status {
        ToolStatus::Done => ("✓", base.ok),
        ToolStatus::Failed => ("✗", base.fail),
        ToolStatus::Denied => ("○", base.dim),
        ToolStatus::Asking => ("?", base.warn),
        ToolStatus::Streaming | ToolStatus::Running => ("●", base.warn),
    }
}

/// `▸ 3 tools  ✓ Grep  ✓ Read  ✓ Edit config.rs +2 −1`, under the rail.
fn group_line(
    blocks: &[Block],
    open: bool,
    selected: bool,
    local: bool,
    width: usize,
    theme: &ChatTheme,
) -> Line<'static> {
    let base = &theme.base;
    let tools: Vec<&Tool> = blocks
        .iter()
        .filter_map(|b| match &b.kind {
            Kind::Tool(t) => Some(t.as_ref()),
            _ => None,
        })
        .collect();
    let head = format!(
        "{} {} tool{}",
        if open { "▾" } else { "▸" },
        tools.len(),
        if tools.len() == 1 { "" } else { "s" }
    );
    let mut spans = vec![
        Span::styled("┃ ", theme.side(local)),
        Span::styled(head, base.bright),
    ];
    let hint = if selected {
        if open { "  ⏎ close" } else { "  ⏎ open" }
    } else {
        ""
    };
    let mut room = width.saturating_sub(
        spans
            .iter()
            .map(|s| crate::text::width(&s.content))
            .sum::<usize>()
            + crate::text::width(hint),
    );
    for t in &tools {
        let (m, st) = mark(t, theme);
        let mut label = tool_label(&t.name);
        if let Some(c) = &t.change {
            let file = tool_arg(&t.name, &t.input);
            let file = file
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or_default()
                .to_owned();
            let (a, d) = c.stats();
            label = format!("{label} {file} +{a} −{d}");
        }
        let piece = format!("  {m} {label}");
        let w = crate::text::width(&piece);
        if w > room {
            if room >= 3 {
                spans.push(Span::styled("  …", base.dim));
            }
            break;
        }
        room -= w;
        spans.push(Span::styled(format!("  {m} "), st));
        spans.push(Span::styled(label, base.text));
    }
    if !hint.is_empty() {
        spans.push(Span::styled(hint, base.key));
    }
    let line = Line::from(spans);
    if selected {
        line.patch_style(base.selected)
    } else {
        line
    }
}

/// `▸ 6 tools · 12-line answer` for a folded turn.
fn fold_line(blocks: &[Block], selected: bool, width: usize, theme: &ChatTheme) -> Line<'static> {
    let base = &theme.base;
    let local = blocks.first().is_some_and(|b| b.local);
    let tools = blocks
        .iter()
        .filter(|b| matches!(b.kind, Kind::Tool(_)))
        .count();
    let lines: usize = blocks
        .iter()
        .map(|b| match &b.kind {
            Kind::Assistant { text, .. } => text.lines().count(),
            _ => 0,
        })
        .sum();
    let mut text = format!(
        "▸ {tools} tool{} · {lines}-line answer · earlier session, not sent",
        if tools == 1 { "" } else { "s" }
    );
    if selected {
        text.push_str("  ⏎ open");
    }
    let line = Line::from(vec![
        Span::styled("┃ ", theme.side(local)),
        Span::styled(truncate(&text, width.saturating_sub(2)), base.dim),
    ]);
    if selected {
        line.patch_style(base.selected)
    } else {
        line
    }
}

pub(crate) fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|i| {
                i.get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        (i.get("type").and_then(Value::as_str) == Some("image"))
                            .then(|| "[image]".to_owned())
                    })
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn block_lines<'b>(
    b: &'b mut Block,
    width: usize,
    theme: &ChatTheme,
    detail: bool,
    dv: u64,
) -> &'b [Line<'static>] {
    let ver = b.version.wrapping_add(dv << 32);
    let fresh = matches!(&b.cache, Some((w, v, d, _)) if *w == width && *v == ver && *d == detail);
    if !fresh {
        let accent = theme.side(b.local);
        let railed = rail(&b.kind, b.local, theme);
        let inner = if railed.is_some() {
            width.saturating_sub(2)
        } else {
            width
        };
        // Put the rail in front of line `i` of the block.
        let with_rail = |i: usize, l: Line<'static>| match railed {
            Some((first, style)) => {
                let mut spans = vec![if i == 0 {
                    Span::styled(first, style)
                } else {
                    Span::styled("┃ ", accent)
                }];
                spans.extend(l.spans);
                Line::from(spans).style(l.style)
            }
            None => l,
        };
        let old = b.cache.take();
        let lines = match &b.kind {
            // An answer still arriving: only what changed since the last frame is laid out.
            Kind::Assistant {
                text,
                streaming: true,
            } => {
                let f =
                    markdown::render_stream(&mut b.stream, text, inner.saturating_sub(1), theme);
                let mut lines = match old {
                    Some((w, _, d, l)) if w == width && d == detail && !f.reset => l,
                    _ => {
                        b.railed = 0;
                        Vec::new()
                    }
                };
                let keep = b.railed.min(f.kept);
                lines.truncate(keep);
                let kept = &b.stream.lines()[keep..f.kept];
                lines.extend(
                    kept.iter()
                        .cloned()
                        .enumerate()
                        .map(|(j, l)| with_rail(keep + j, l)),
                );
                lines.extend(
                    f.tail
                        .into_iter()
                        .enumerate()
                        .map(|(j, l)| with_rail(f.kept + j, l)),
                );
                streaming_cursor(&mut lines, accent);
                // The last line carries the cursor: it is not a kept line any more.
                b.railed = f.kept.min(lines.len() - 1);
                lines
            }
            kind => {
                b.stream = markdown::Stream::default();
                b.railed = 0;
                draw(kind, inner, theme, accent, detail, 0)
                    .into_iter()
                    .enumerate()
                    .map(|(i, l)| with_rail(i, l))
                    .collect()
            }
        };
        b.cache = Some((width, ver, detail, lines));
    }
    match &b.cache {
        Some((_, _, _, lines)) => lines,
        None => &[],
    }
}

/// A tool that runs commands: Claude Code has `PowerShell` too on Windows.
pub fn is_shell(tool: &str) -> bool {
    matches!(tool, "Bash" | "PowerShell")
}

/// One-line summary of a tool's input: the command, path, pattern or description.
pub fn tool_arg(name: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(Value::as_str);
    let arg = match name {
        "Bash" | "PowerShell" => {
            s("command").map(|c| c.lines().next().unwrap_or_default().to_owned())
        }
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            s("file_path").or(s("notebook_path")).map(str::to_owned)
        }
        "Grep" | "Glob" => s("pattern").map(str::to_owned),
        "WebFetch" => s("url").map(str::to_owned),
        "WebSearch" => s("query").map(str::to_owned),
        "Task" | "Agent" => s("description").map(str::to_owned),
        "TaskCreate" => s("subject").map(str::to_owned),
        "TaskUpdate" | "TaskGet" => input.get("taskId").map(|id| {
            let id = id.as_str().map_or_else(|| id.to_string(), str::to_owned);
            match s("status") {
                Some(st) => format!("#{} → {}", id.trim_start_matches('#'), st.replace('_', " ")),
                None => format!("#{}", id.trim_start_matches('#')),
            }
        }),
        "TaskList" => Some(String::new()),
        "TodoWrite" => input
            .get("todos")
            .and_then(Value::as_array)
            .map(|t| format!("{} items", t.len())),
        "AskUserQuestion" => input.get("questions").and_then(Value::as_array).map(|qs| {
            let first = qs.first().map_or(String::new(), |q| {
                q.get("header")
                    .and_then(Value::as_str)
                    .filter(|h| !h.is_empty())
                    .or_else(|| q.get("question").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_owned()
            });
            match qs.len() {
                0 | 1 => first,
                n => format!("{first} +{}", n - 1),
            }
        }),
        "ExitPlanMode" => Some("plan ready".to_owned()),
        _ => None,
    };
    arg.unwrap_or_else(|| {
        input_fields(input)
            .into_iter()
            .take(2)
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// A tool's name as shown: `mcp__server__tool` becomes `server › tool`.
pub fn tool_label(name: &str) -> String {
    match name.strip_prefix("mcp__").and_then(|r| r.split_once("__")) {
        Some((server, tool)) => format!("{server} › {tool}"),
        None => name.to_owned(),
    }
}

/// An input's fields as `(key, value)`: strings as they are (first line), anything else as
/// compact JSON, each cut to 200 characters.
pub fn input_fields(input: &Value) -> Vec<(String, String)> {
    let Some(m) = input.as_object() else {
        return match input {
            Value::Null => Vec::new(),
            v => vec![("input".to_owned(), truncate(&v.to_string(), 200))],
        };
    };
    m.iter()
        .map(|(k, v)| {
            let text = match v {
                Value::String(s) => s.lines().next().unwrap_or_default().to_owned(),
                Value::Array(a) if a.len() == 1 => "1 item".to_owned(),
                Value::Array(a) => format!("{} items", a.len()),
                Value::Object(o) if o.len() == 1 => "1 field".to_owned(),
                Value::Object(o) => format!("{} fields", o.len()),
                other => other.to_string(),
            };
            (k.clone(), truncate(&text, 200))
        })
        .collect()
}

/// A shell command cut into its steps, at `&&`, `||`, `;`, `|` and new lines outside quotes;
/// each step keeps the operator that ends it, so the steps read back as the command.
pub fn command_steps(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    let push = |cur: &mut String, out: &mut Vec<String>| {
        let t = cur.trim();
        if !t.is_empty() {
            out.push(t.to_owned());
        }
        cur.clear();
    };
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), _) if c == q => {
                quote = None;
                cur.push(c);
            }
            (Some(_), '\\') => {
                cur.push(c);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            (Some(_), _) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                cur.push(c);
            }
            (None, '\\') => {
                cur.push(c);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            (None, '\n') => push(&mut cur, &mut out),
            (None, ';') => {
                cur.push(';');
                push(&mut cur, &mut out);
            }
            (None, '&') if chars.peek() == Some(&'&') => {
                chars.next();
                let t = cur.trim_end().len();
                cur.truncate(t);
                cur.push_str(" &&");
                push(&mut cur, &mut out);
            }
            (None, '|') if chars.peek() == Some(&'|') => {
                chars.next();
                let t = cur.trim_end().len();
                cur.truncate(t);
                cur.push_str(" ||");
                push(&mut cur, &mut out);
            }
            (None, '|') => {
                let t = cur.trim_end().len();
                cur.truncate(t);
                cur.push_str(" |");
                push(&mut cur, &mut out);
            }
            _ => cur.push(c),
        }
    }
    push(&mut cur, &mut out);
    out
}

fn draw(
    kind: &Kind,
    width: usize,
    theme: &ChatTheme,
    route: Style,
    detail: bool,
    depth: usize,
) -> Vec<Line<'static>> {
    let base = &theme.base;
    let ind = Span::raw("  ".repeat(depth));
    match kind {
        Kind::User {
            text,
            images,
            queued,
            dropped,
            waiting,
        } => {
            let mut pieces = vec![Piece::new(text.clone(), theme.user)];
            for i in 0..*images {
                pieces.push(Piece::new(format!(" [image {}]", i + 1), base.dim));
            }
            if *queued || *waiting {
                pieces.push(Piece::new("  (queued)", base.dim));
            }
            if *dropped {
                pieces.push(Piece::new("  (not sent)", base.dim));
            }
            if depth == 0 {
                wrap(&pieces, width, &[], &[])
            } else {
                wrap(
                    &pieces,
                    width,
                    &[ind.clone(), Span::styled("> ", theme.user)],
                    &[ind, Span::raw("  ")],
                )
            }
        }
        Kind::Assistant { text, streaming } => {
            let mut lines = if depth == 0 {
                markdown::render_answer(text, width.saturating_sub(1), theme)
            } else {
                markdown::render(
                    text,
                    width,
                    theme,
                    &[ind.clone(), Span::styled("● ", route)],
                    &[ind, Span::raw("  ")],
                )
            };
            if *streaming {
                streaming_cursor(&mut lines, route);
            }
            lines
        }
        Kind::Turn(t) => vec![turn_line(t, width, theme)],
        Kind::TakenBack => Vec::new(),
        Kind::Thinking { text } => {
            if detail {
                wrap(
                    &[Piece::new(text.clone(), theme.thinking)],
                    width,
                    &[ind.clone(), Span::styled("✻ ", theme.thinking)],
                    &[ind, Span::raw("  ")],
                )
            } else {
                // Shown live in the right column; Ctrl+O brings it back here.
                Vec::new()
            }
        }
        Kind::Notice { text, level } => {
            let (mark, style) = match level {
                Level::Info => ("· ", base.dim),
                Level::Warn => ("⚠ ", base.warn),
                Level::Error => ("✗ ", base.fail),
            };
            wrap(
                &[Piece::new(text.clone(), style)],
                width,
                &[ind.clone(), Span::styled(mark, style)],
                &[ind, Span::raw("  ")],
            )
        }
        Kind::Unsupported { kind } => vec![Line::from(vec![
            ind,
            Span::styled(format!("· unsupported event: {kind}"), base.dim),
        ])],
        Kind::Tool(t) => draw_tool(t, width, theme, detail, depth),
    }
}

/// The cursor at the end of what has arrived so far.
fn streaming_cursor(lines: &mut Vec<Line<'static>>, route: Style) {
    match lines.last_mut() {
        Some(l) => l.spans.push(Span::styled("▌", route)),
        None => lines.push(Line::from(Span::styled("▌", route))),
    }
}

fn draw_tool(
    t: &Tool,
    width: usize,
    theme: &ChatTheme,
    detail: bool,
    depth: usize,
) -> Vec<Line<'static>> {
    let base = &theme.base;
    let pad = "  ".repeat(depth);
    let (dot, style) = match t.status {
        ToolStatus::Streaming | ToolStatus::Running => ("● ", base.warn),
        ToolStatus::Asking => ("? ", base.warn),
        ToolStatus::Done => ("● ", base.ok),
        ToolStatus::Failed => ("● ", base.fail),
        ToolStatus::Denied => ("○ ", base.dim),
    };
    let label = tool_label(&t.name);
    let empty =
        t.status == ToolStatus::Streaming && t.input.as_object().is_none_or(|m| m.is_empty());
    let purpose = t
        .input
        .get("description")
        .and_then(Value::as_str)
        .filter(|d| !d.trim().is_empty());
    let cmd = is_shell(&t.name)
        .then(|| t.input.get("command").and_then(Value::as_str))
        .flatten();
    let mut out = Vec::new();
    if let (Some(cmd), false) = (cmd, empty) {
        // A command: one line, what it is for (or its first step); its steps, one per line,
        // only with details on (Ctrl+O), so a long `cd … && … | tail` does not fill the screen.
        let steps = command_steps(cmd);
        let head_room = width.saturating_sub(pad.len() + label.len() + 4);
        let mut head = vec![
            Span::raw(pad.clone()),
            Span::styled(dot, style),
            Span::styled(label.clone(), base.bright),
        ];
        let more = |n: usize| {
            Span::styled(
                format!("  +{n} step{}", if n == 1 { "" } else { "s" }),
                base.dim,
            )
        };
        if let Some(p) = purpose {
            head.push(Span::styled(
                format!("  {}", truncate(p, head_room)),
                base.text,
            ));
        } else if let Some(first) = steps.first() {
            let tail = if steps.len() > 1 { 10 } else { 0 };
            head.push(Span::styled(
                format!("({})", truncate(first, head_room.saturating_sub(tail))),
                base.text,
            ));
            if steps.len() > 1 && !detail {
                head.push(more(steps.len() - 1));
            }
        }
        out.push(Line::from(head));
        if detail {
            let inner = width.saturating_sub(pad.len() + 6);
            let rest = if purpose.is_some() {
                &steps[..]
            } else {
                steps.get(1..).unwrap_or_default()
            };
            for st in rest {
                out.push(Line::from(vec![
                    Span::raw(format!("{pad}    ")),
                    Span::styled("$ ", base.dim),
                    Span::styled(truncate(st, inner), theme.code),
                ]));
            }
        }
    } else {
        let arg = if empty {
            String::new()
        } else {
            tool_arg(&t.name, &t.input)
        };
        let head_room = width.saturating_sub(pad.len() + label.len() + 5);
        out.push(Line::from(vec![
            Span::raw(pad.clone()),
            Span::styled(dot, style),
            Span::styled(label, base.bright),
            Span::styled(
                if arg.is_empty() {
                    String::new()
                } else {
                    format!("({})", truncate(&arg, head_room))
                },
                base.text,
            ),
        ]));
    }
    let elbow = || vec![Span::raw(format!("{pad}  ")), Span::styled("⎿ ", base.dim)];
    let cont = || vec![Span::raw(format!("{pad}    "))];
    let inner = width.saturating_sub(pad.len() + 4);

    if let Some(change) = &t.change {
        // While asking, the permission panel shows the diff; the card stays one line.
        let open = detail || matches!(t.status, ToolStatus::Streaming | ToolStatus::Running);
        if open && t.status != ToolStatus::Denied {
            let rows = if detail { 400 } else { 40 };
            for (i, l) in diff::render(change, inner, theme, rows)
                .into_iter()
                .enumerate()
            {
                let mut spans = if i == 0 { elbow() } else { cont() };
                spans.extend(l.spans);
                out.push(Line::from(spans));
            }
        } else {
            let mut spans = elbow();
            spans.push(Span::styled(change.summary(), base.dim));
            out.push(Line::from(spans));
        }
    }
    if let Some(answer) = &t.answer {
        let mut spans = elbow();
        spans.push(Span::styled("you answered  ", base.dim));
        spans.push(Span::styled(
            truncate(answer, inner.saturating_sub(14)),
            base.ok,
        ));
        out.push(Line::from(spans));
    } else if t.status == ToolStatus::Denied {
        let mut spans = elbow();
        spans.push(Span::styled("denied", base.dim));
        out.push(Line::from(spans));
    } else if let Some((text, err)) = &t.output
        && (t.change.is_none() || *err)
    {
        let style = if *err { base.fail } else { base.dim };
        let all: Vec<&str> = text.lines().collect();
        let max = if detail { 400 } else { 4 };
        if all.is_empty() {
            let mut spans = elbow();
            spans.push(Span::styled("(no output)", base.dim));
            out.push(Line::from(spans));
        }
        for (i, line) in all.iter().take(max).enumerate() {
            let mut spans = if i == 0 { elbow() } else { cont() };
            spans.push(Span::styled(truncate(line, inner), style));
            out.push(Line::from(spans));
        }
        if all.len() > max {
            out.push(Line::from(vec![
                Span::raw(format!("{pad}    ")),
                Span::styled(
                    format!("… {} more lines (click · ctrl+o)", all.len() - max),
                    base.dim,
                ),
            ]));
        }
    }
    if !t.children.is_empty() {
        if detail {
            for c in &t.children {
                out.extend(draw(&c.kind, width, theme, base.text, detail, depth + 2));
            }
        } else {
            let tools = t
                .children
                .iter()
                .filter(|c| matches!(c.kind, Kind::Tool(_)))
                .count();
            let last = t.children.iter().rev().find_map(|c| match &c.kind {
                Kind::Tool(ct) => Some(format!(
                    "{}({})",
                    tool_label(&ct.name),
                    truncate(&tool_arg(&ct.name, &ct.input), 40)
                )),
                _ => None,
            });
            let mut spans = elbow();
            spans.push(Span::styled(
                match last {
                    Some(l) => format!("{tools} tool uses · {l}"),
                    None => format!("{} messages", t.children.len()),
                },
                base.dim,
            ));
            out.push(Line::from(spans));
        }
    }
    out
}

/// `── 2 · claude · 12s · $0.04 ───`
fn turn_line(t: &TurnInfo, width: usize, theme: &ChatTheme) -> Line<'static> {
    let base = &theme.base;
    let mut spans = vec![
        Span::styled("── ", theme.rule),
        Span::styled(format!("{} · ", t.n), base.dim),
        Span::styled(t.label.clone(), theme.side(t.local)),
    ];
    let mut meta = Vec::new();
    match t.duration_ms {
        Some(d) => meta.push(duration(d)),
        None if t.abandoned => meta.push("not answered".to_owned()),
        None => meta.push(t.live_ms.map_or_else(|| "…".to_owned(), duration)),
    }
    if t.duration_ms.is_some() && (t.local || !t.hide_cost) {
        meta.push(match (t.local, t.cost) {
            (true, _) => "free".to_owned(),
            (false, Some(c)) => format!("${c:.2}"),
            (false, None) => "$0.00".to_owned(),
        });
    }
    spans.push(Span::styled(format!(" · {}", meta.join(" · ")), base.dim));
    if let Some(n) = &t.note {
        spans.push(Span::styled(" · ", base.dim));
        spans.push(Span::styled(n.clone(), base.warn));
    }
    spans.push(Span::raw(" "));
    let used: usize = spans.iter().map(|s| crate::text::width(&s.content)).sum();
    if used > width {
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        return Line::from(Span::styled(truncate(&text, width), base.dim));
    }
    spans.push(Span::styled("─".repeat(width - used), theme.rule));
    Line::from(spans)
}

/// `41s`, `3m12s`, `1h04m`.
pub fn duration(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIECES: &[&str] = &[
        "",
        "",
        "words that wrap around the edge of a narrow view",
        "*open emphasis",
        "- item",
        "  - nested",
        "1. one",
        "```",
        "```rust",
        "    indented",
        "> quote",
        "# heading",
        "---",
        "| a | b |",
        "|---|---|",
        "<div>",
        "[r]: https://x.y",
        "中文 text",
    ];

    fn shown(t: &mut Transcript, width: usize, height: usize, scroll: usize) -> Vec<String> {
        let theme = ChatTheme::dark();
        let (lines, _) = t.visible(width, height, scroll, &theme, Style::default());
        lines.iter().map(|l| format!("{l:?}")).collect()
    }

    /// A notice and a question above the answer, so the view holds more than one block.
    fn streaming(text: &str) -> Transcript {
        let mut t = Transcript::default();
        t.notice("route ready", Level::Info);
        t.push(Kind::User {
            text: "a question".into(),
            images: 0,
            queued: false,
            dropped: false,
            waiting: false,
        });
        t.on_stream(
            None,
            &StreamEvent::BlockStart {
                index: 0,
                block: ContentBlock::Text(String::new()),
            },
        );
        if !text.is_empty() {
            t.on_stream(
                None,
                &StreamEvent::TextDelta {
                    index: 0,
                    text: text.to_owned(),
                },
            );
        }
        t
    }

    /// The cursor sits on a kept line when nothing follows it: that line is drawn again once
    /// text arrives, not reused with the cursor still on it.
    #[test]
    fn the_cursor_does_not_stay_behind_on_a_kept_line() {
        let mut live = streaming("");
        for (i, part) in ["para\n\n```\n", "code"].iter().enumerate() {
            live.on_stream(
                None,
                &StreamEvent::TextDelta {
                    index: 0,
                    text: (*part).to_owned(),
                },
            );
            let text: String = ["para\n\n```\n", "code"][..=i].concat();
            assert_eq!(
                shown(&mut live, 40, 100, 0),
                shown(&mut streaming(&text), 40, 100, 0),
                "{text:?}"
            );
        }
    }

    /// A view shorter than the only block in it does not show the top of the conversation.
    #[test]
    fn a_long_answer_alone_hides_its_top() {
        let theme = ChatTheme::dark();
        let mut t = Transcript::default();
        t.push(Kind::Assistant {
            text: "one\n\ntwo\n\nthree\n\nfour".into(),
            streaming: false,
        });
        let all = t.visible(40, 1000, 0, &theme, Style::default()).0.len();
        let (_, top) = t.visible(40, all - 1, 0, &theme, Style::default());
        assert!(!top, "{all} lines in a view of {}", all - 1);
        let (_, top) = t.visible(40, all, 0, &theme, Style::default());
        assert!(top, "{all} lines in a view of {all}");
    }

    /// A selected block keeps its highlight: the short path in `visible` leaves it alone.
    #[test]
    fn a_selected_block_is_highlighted() {
        let mut t = Transcript::default();
        t.begin_turn(false, "claude".into(), 0);
        t.push(Kind::User {
            text: "q".into(),
            images: 0,
            queued: false,
            dropped: false,
            waiting: false,
        });
        t.push(Kind::Assistant {
            text: "a".into(),
            streaming: false,
        });
        t.end_turn(Some(10), None, 1, 10);
        t.new_session("new");
        t.session_started();
        let start = t.foldables()[0];
        t.toggle(start);
        assert!(t.units().contains(&Unit::Block(start)), "{:?}", t.units());
        let plain = shown(&mut t, 60, 100, 0);
        t.selected = Some(start);
        assert_ne!(shown(&mut t, 60, 100, 0), plain);
    }

    /// A finished answer drops the second copy of its lines the stream kept.
    #[test]
    fn a_finished_answer_lets_the_stream_copy_go() {
        let mut t = streaming("one\n\ntwo\n\nthree");
        shown(&mut t, 40, 100, 0);
        let i = t.blocks.len() - 1;
        assert!(!t.blocks[i].stream.lines().is_empty());
        t.on_stream(None, &StreamEvent::BlockStop { index: 0 });
        shown(&mut t, 40, 100, 0);
        assert!(t.blocks[i].stream.lines().is_empty());
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(300))]
        /// An answer drawn frame by frame while it streams (resizes and scrolls included)
        /// shows what the same text drawn in one go shows.
        #[test]
        fn a_streaming_answer_draws_as_if_drawn_once(
            picks in proptest::collection::vec(0..PIECES.len(), 1..30),
            steps in proptest::collection::vec((1usize..30, 0usize..3, 0usize..4), 1..40),
        ) {
            let md: String = picks.iter().map(|&i| PIECES[i]).collect::<Vec<_>>().join("\n");
            let mut live = streaming("");
            let mut at = 0;
            let widths = [24usize, 50, 90];
            for (len, w, scroll) in steps.iter().cycle() {
                let mut end = (at + len).min(md.len());
                while !md.is_char_boundary(end) {
                    end += 1;
                }
                live.on_stream(
                    None,
                    &StreamEvent::TextDelta { index: 0, text: md[at..end].to_owned() },
                );
                at = end;
                let width = widths[*w];
                let mut once = streaming(&md[..at]);
                let all = shown(&mut once, width, 10_000, 0);
                proptest::prop_assert_eq!(&shown(&mut live, width, 10_000, 0), &all);
                // A short view scrolled up shows that part of the whole.
                let h = 5;
                let s = (*scroll * 3).min(all.len().saturating_sub(1));
                let got = shown(&mut live, width, h, s);
                let top = all.len().saturating_sub(s + h);
                let bottom = all.len() - s.min(all.len());
                proptest::prop_assert_eq!(&got[..], &all[top..bottom]);
                if at == md.len() {
                    break;
                }
            }
        }
    }
}
