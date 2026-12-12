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
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    User {
        text: String,
        images: usize,
        queued: bool,
    },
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub kind: Kind,
    version: u64,
    cache: Option<(usize, u64, bool, Vec<Line<'static>>)>,
}

impl Block {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            version: 0,
            cache: None,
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
}

impl Transcript {
    pub fn push(&mut self, kind: Kind) -> usize {
        self.blocks.push(Block::new(kind));
        self.blocks.len() - 1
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
        if let Some(i) = self.blocks.iter().enumerate().position(|(i, b)| {
            i >= self.no_ack_before && matches!(b.kind, Kind::User { .. }) && !taken.contains(&i)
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

    /// Append a block under `parent` (a subagent's tool) or at the top level.
    fn add(&mut self, parent: Option<&str>, kind: Kind) -> At {
        let top = parent.and_then(|p| self.tools.get(p).copied()).map(|a| a.0);
        match top {
            Some(t) => {
                let b = &mut self.blocks[t];
                b.touch();
                if let Kind::Tool(tool) = &mut b.kind {
                    tool.children.push(Block::new(kind));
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

    /// Mark the first queued user message as sent.
    pub fn sent(&mut self) {
        for b in &mut self.blocks {
            if let Kind::User { queued, .. } = &mut b.kind
                && *queued
            {
                *queued = false;
                b.touch();
                return;
            }
        }
    }

    /// The lines to show for a viewport `height` rows tall, `scroll` rows up from the bottom.
    /// Returns the lines and whether the top of the conversation is in view.
    /// Rows the blocks after `index` take at `width`: the scroll that puts block `index` at
    /// the bottom of the view.
    pub fn rows_after(
        &mut self,
        index: usize,
        width: usize,
        theme: &ChatTheme,
        route_style: Style,
    ) -> usize {
        let detail = self.detail;
        let dv = self.detail_version;
        self.blocks
            .iter_mut()
            .skip(index + 1)
            .map(|b| block_lines(b, width, theme, route_style, detail, dv).len() + 1)
            .sum()
    }

    /// How many rows block `index` takes at `width`.
    pub fn block_rows(
        &mut self,
        index: usize,
        width: usize,
        theme: &ChatTheme,
        route_style: Style,
    ) -> usize {
        let detail = self.detail;
        let dv = self.detail_version;
        self.blocks.get_mut(index).map_or(0, |b| {
            block_lines(b, width, theme, route_style, detail, dv).len()
        })
    }

    pub fn visible(
        &mut self,
        width: usize,
        height: usize,
        scroll: usize,
        theme: &ChatTheme,
        route_style: Style,
    ) -> (Vec<Line<'static>>, bool) {
        let need = height + scroll;
        let mut rev: Vec<Line<'static>> = Vec::with_capacity(need);
        let detail = self.detail;
        let dv = self.detail_version;
        let mut reached_top = true;
        for (i, b) in self.blocks.iter_mut().enumerate().rev() {
            let lines = block_lines(b, width, theme, route_style, detail, dv);
            for l in lines.iter().rev() {
                rev.push(l.clone());
            }
            rev.push(Line::default());
            if rev.len() >= need && i > 0 {
                reached_top = false;
                break;
            }
        }
        let total = rev.len();
        let start = scroll.min(total);
        let end = (scroll + height).min(total);
        let mut out: Vec<Line<'static>> = rev[start..end].to_vec();
        out.reverse();
        let top_visible = reached_top && end >= total;
        (out, top_visible)
    }
}

fn result_text(content: &Value) -> String {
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
    route: Style,
    detail: bool,
    dv: u64,
) -> &'b [Line<'static>] {
    let ver = b.version.wrapping_add(dv << 32);
    let fresh = matches!(&b.cache, Some((w, v, d, _)) if *w == width && *v == ver && *d == detail);
    if !fresh {
        let lines = draw(&b.kind, width, theme, route, detail, 0);
        b.cache = Some((width, ver, detail, lines));
    }
    match &b.cache {
        Some((_, _, _, lines)) => lines,
        None => &[],
    }
}

/// One-line summary of a tool's input: the command, path, pattern or description.
pub fn tool_arg(name: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(Value::as_str);
    let arg = match name {
        "Bash" => s("command").map(|c| c.lines().next().unwrap_or_default().to_owned()),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            s("file_path").or(s("notebook_path")).map(str::to_owned)
        }
        "Grep" | "Glob" => s("pattern").map(str::to_owned),
        "WebFetch" => s("url").map(str::to_owned),
        "WebSearch" => s("query").map(str::to_owned),
        "Task" | "Agent" => s("description").map(str::to_owned),
        "TodoWrite" => input
            .get("todos")
            .and_then(Value::as_array)
            .map(|t| format!("{} items", t.len())),
        _ => None,
    };
    arg.unwrap_or_else(|| match input {
        Value::Object(m) if m.is_empty() => String::new(),
        Value::Null => String::new(),
        v => v.to_string(),
    })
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
        } => {
            let mut pieces = vec![Piece::new(text.clone(), base.text)];
            for i in 0..*images {
                pieces.push(Piece::new(format!(" [image {}]", i + 1), base.dim));
            }
            if *queued {
                pieces.push(Piece::new("  (queued)", base.dim));
            }
            wrap(
                &pieces,
                width,
                &[ind.clone(), Span::styled("> ", theme.user)],
                &[ind, Span::raw("  ")],
            )
        }
        Kind::Assistant { text, .. } => markdown::render(
            text,
            width,
            theme,
            &[ind.clone(), Span::styled("● ", route)],
            &[ind, Span::raw("  ")],
        ),
        Kind::Thinking { text } => {
            if detail {
                wrap(
                    &[Piece::new(text.clone(), theme.thinking)],
                    width,
                    &[ind.clone(), Span::styled("✻ ", theme.thinking)],
                    &[ind, Span::raw("  ")],
                )
            } else {
                vec![Line::from(vec![
                    ind,
                    Span::styled("✻ Thinking…", theme.thinking),
                    Span::styled("  (ctrl+o to expand)", base.dim),
                ])]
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
    let arg =
        if t.status == ToolStatus::Streaming && t.input.as_object().is_none_or(|m| m.is_empty()) {
            String::new()
        } else {
            tool_arg(&t.name, &t.input)
        };
    let head_room = width.saturating_sub(pad.len() + t.name.len() + 5);
    let mut out = vec![Line::from(vec![
        Span::raw(pad.clone()),
        Span::styled(dot, style),
        Span::styled(t.name.clone(), base.bright),
        Span::styled(
            if arg.is_empty() {
                String::new()
            } else {
                format!("({})", truncate(&arg, head_room))
            },
            base.text,
        ),
    ])];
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
    if t.status == ToolStatus::Denied {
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
                    format!("… {} more lines (ctrl+o)", all.len() - max),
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
                    ct.name,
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
