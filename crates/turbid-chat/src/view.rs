//! Draws the chat: transcript on top, then a permission panel when one is pending, the prompt
//! editor, and a one-line status bar.

use crate::diff::{self, Change};
use crate::state::{ChatState, EngineState, Prompt};
use crate::text::{Piece, truncate, width, wrap};
use crate::transcript::tool_arg;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use serde_json::Value;

const SPINNER: [&str; 8] = ["✢", "✳", "✶", "✻", "✽", "✻", "✶", "✳"];
/// The prompt editor grows to this many rows, then scrolls.
const MAX_INPUT_ROWS: usize = 8;
/// The right column opens at this terminal width (with its default width).
pub const SIDE_MIN_WIDTH: usize = 120;

/// The right column's width now: the chosen width, narrowed so the transcript keeps
/// `TRANSCRIPT_MIN` columns; none when hidden, too short, or under `SIDE_MIN_WIDTH`.
fn side_width(s: &ChatState, w: usize, h: usize) -> usize {
    use crate::state::{SIDE_MIN, side_max};
    if s.side_hidden || h < 6 || w < SIDE_MIN_WIDTH {
        return 0;
    }
    let max = side_max(w);
    if max < SIDE_MIN {
        0
    } else {
        s.side_width.clamp(SIDE_MIN, max)
    }
}

pub fn route_style(s: &ChatState) -> Style {
    if s.status.route.starts_with("local") {
        s.theme.base.local
    } else {
        s.theme.base.claude
    }
}

pub fn draw(f: &mut Frame<'_>, s: &mut ChatState) {
    let area = f.area();
    f.render_widget(Clear, area);
    let w = usize::from(area.width);
    let h = usize::from(area.height);
    if w < 10 || h < 4 {
        return;
    }

    // Bottom up: status bar, input, permission panel, transcript.
    let (rows, cursor) = s.input.layout(w.saturating_sub(2));
    let first_row = rows.len().saturating_sub(MAX_INPUT_ROWS).min(cursor.0);
    let shown_rows = rows.len().min(MAX_INPUT_ROWS);
    let input_h = shown_rows + 1;
    let panel = s.prompts.front().map(|p| prompt_lines(s, p, w, h * 3 / 5));
    let panel_h = panel.as_ref().map_or(0, Vec::len);
    let below = below_lines(s, w, (h / 3).max(3));
    let below_h = below.len();
    let header_h = usize::from(h >= 16);
    let used = header_h + 1 + input_h + panel_h + below_h;
    let trans_h = h.saturating_sub(used);
    if header_h == 1 {
        f.render_widget(
            Paragraph::new(header_line(s, w)),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }
    let area = Rect::new(
        area.x,
        area.y + u16::try_from(header_h).unwrap_or(0),
        area.width,
        area.height
            .saturating_sub(u16::try_from(header_h).unwrap_or(0)),
    );

    let route = route_style(s);
    let theme = s.theme;
    let todo_w = side_width(s, w, trans_h);
    s.side_at = (todo_w > 0).then(|| area.x + u16::try_from(w - todo_w).unwrap_or(0));
    let tw = w - todo_w;
    if let Some(i) = s.scroll_to.take() {
        // A search hit: the whole block in view, or its top when it is taller than the area.
        let rows = s.transcript.block_rows(i, tw, &theme, route);
        s.scroll = s.transcript.rows_after(i, tw, &theme, route) + rows.saturating_sub(trans_h);
    }
    let (lines, _top) = s.transcript.visible(tw, trans_h, s.scroll, &theme, route);
    if todo_w > 0 {
        let r = Rect::new(
            area.x + u16::try_from(tw).unwrap_or(0),
            area.y,
            u16::try_from(todo_w).unwrap_or(0),
            u16::try_from(trans_h).unwrap_or(0),
        );
        f.render_widget(Paragraph::new(side_lines(s, todo_w, trans_h)), r);
    }
    // Keep the scroll position inside the conversation.
    if lines.len() < trans_h && s.scroll > 0 {
        s.scroll = s.scroll.saturating_sub(trans_h - lines.len());
    }
    let pad = trans_h.saturating_sub(lines.len());
    let mut y = u16::try_from(pad).unwrap_or(0);
    let trans_rect = Rect::new(
        area.x,
        area.y + y,
        u16::try_from(tw).unwrap_or(area.width),
        u16::try_from(lines.len()).unwrap_or(0),
    );
    f.render_widget(Paragraph::new(lines), trans_rect);
    y = u16::try_from(trans_h).unwrap_or(0);

    if let Some(panel) = panel {
        let r = Rect::new(
            area.x,
            area.y + y,
            area.width,
            u16::try_from(panel_h).unwrap_or(0),
        );
        f.render_widget(Paragraph::new(panel), r);
        y += u16::try_from(panel_h).unwrap_or(0);
    }

    // Input: a rule, then the rows with a "> " prompt.
    let rule_style = if s.prompts.is_empty() {
        theme.base.border
    } else {
        theme.base.dim
    };
    let prompt_style = s.theme.side(crate::state::maybe_local(s.target_route()));
    let mut input_lines = vec![Line::from(Span::styled("─".repeat(w), rule_style))];
    for (i, row) in rows.iter().enumerate().skip(first_row).take(shown_rows) {
        let prompt = if i == 0 { "❯ " } else { "  " };
        input_lines.push(Line::from(vec![
            Span::styled(prompt, prompt_style),
            Span::styled(row.clone(), theme.base.text),
        ]));
    }
    if s.input.is_empty() {
        let hint = placeholder(s);
        input_lines[1] = Line::from(vec![
            Span::styled("❯ ", prompt_style),
            Span::styled(hint, theme.base.dim),
        ]);
    }
    let input_rect = Rect::new(
        area.x,
        area.y + y,
        area.width,
        u16::try_from(input_h).unwrap_or(1),
    );
    f.render_widget(Paragraph::new(input_lines), input_rect);
    if s.prompts.is_empty() {
        let cy = input_rect.y + 1 + u16::try_from(cursor.0.saturating_sub(first_row)).unwrap_or(0);
        let cx = area.x + 2 + u16::try_from(cursor.1).unwrap_or(0);
        f.set_cursor_position(Position::new(cx.min(area.right().saturating_sub(1)), cy));
    }
    y += u16::try_from(input_h).unwrap_or(1);

    if below_h > 0 {
        let r = Rect::new(
            area.x,
            area.y + y,
            area.width,
            u16::try_from(below_h).unwrap_or(0),
        );
        f.render_widget(Paragraph::new(below), r);
        y += u16::try_from(below_h).unwrap_or(0);
    }

    let bar = Rect::new(area.x, area.y + y, area.width, 1);
    f.render_widget(Paragraph::new(status_line(s, w)), bar);
}

/// The right column (design P2): boxes for the plan, how the session split between routes,
/// the pace of recent turns and the context, each with its title in the top border.
fn side_lines(s: &ChatState, w: usize, h: usize) -> Vec<Line<'static>> {
    let t = &s.theme;
    // One blank column between the transcript and the boxes.
    let bw = w.saturating_sub(1);
    let inner = bw.saturating_sub(4);
    let mut boxes: Vec<Vec<Line<'static>>> = Vec::new();

    // Plan.
    let done = s.todos.iter().filter(|x| x.status == "completed").count();
    let mut rows: Vec<Line<'static>> = Vec::new();
    if s.todos.is_empty() {
        rows.push(Line::from(Span::styled("no plan yet", t.base.dim)));
    }
    for todo in &s.todos {
        let (mark, mark_style, style, text) = match todo.status.as_str() {
            "completed" => ("✓ ", t.base.ok, t.base.dim, &todo.content),
            "in_progress" => (
                "→ ",
                t.base.warn,
                t.base.bright,
                if todo.active_form.is_empty() {
                    &todo.content
                } else {
                    &todo.active_form
                },
            ),
            _ => ("· ", t.base.dim, t.base.text, &todo.content),
        };
        let text = truncate(text, inner.saturating_sub(2));
        let pad = " ".repeat(inner.saturating_sub(2 + width(&text)));
        let mut line = Line::from(vec![
            Span::styled(mark, mark_style),
            Span::styled(text, style),
            Span::raw(pad),
        ]);
        if todo.status == "in_progress" {
            // On the spans: the box keeps only the spans of a row.
            for sp in &mut line.spans {
                sp.style = sp.style.patch(t.base.selected);
            }
        }
        rows.push(line);
    }
    let plan_right = if s.todos.is_empty() {
        String::new()
    } else {
        format!("{done} of {}", s.todos.len())
    };

    // Routes: the share of output tokens, or of turns before any token is counted.
    let (mut lt, mut ct, mut lo, mut co) = (0usize, 0usize, 0u64, 0u64);
    for turn in s.transcript.turns() {
        if turn.local {
            lt += 1;
            lo += turn.out_tokens;
        } else {
            ct += 1;
            co += turn.out_tokens;
        }
    }
    let mut routes: Vec<Line<'static>> = Vec::new();
    if lt + ct == 0 {
        routes.push(Line::from(Span::styled("no turns yet", t.base.dim)));
    } else {
        let (l, total, by) = if lo + co > 0 {
            (lo, lo + co, "by tokens")
        } else {
            (lt as u64, (lt + ct) as u64, "by turns")
        };
        let lc = usize::try_from((l * inner as u64).div_ceil(total))
            .unwrap_or(0)
            .min(inner);
        // Without colour the two shares still differ: light shade for local.
        let (lg, cg) = if t.syntax {
            ("█", "█")
        } else {
            ("░", "█")
        };
        routes.push(Line::from(vec![
            Span::styled(lg.repeat(lc), t.base.local),
            Span::styled(cg.repeat(inner - lc), t.base.claude),
        ]));
        let lp = l * 100 / total;
        let left = format!("■ local {lp}%");
        let right = format!("■ claude {}%", 100 - lp);
        routes.push(Line::from(vec![
            Span::styled(left.clone(), t.base.local),
            Span::raw(" ".repeat(inner.saturating_sub(width(&left) + width(&right)))),
            Span::styled(right, t.base.claude),
        ]));
        routes.push(Line::from(Span::styled(
            truncate(&format!("{by} · {lt} local, {ct} claude"), inner),
            t.base.dim,
        )));
    }

    // Pace.
    let rates: Vec<(f64, bool)> = s
        .transcript
        .turns()
        .filter_map(|x| x.tok_per_s().map(|r| (r, x.local)))
        .collect();
    let mut pace: Vec<Line<'static>> = Vec::new();
    if rates.is_empty() {
        pace.push(Line::from(Span::styled("no finished turn yet", t.base.dim)));
    } else {
        const BARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
        let label = format!("{:.0} tok/s", rates[rates.len() - 1].0);
        let room = inner.saturating_sub(width(&label) + 1);
        let shown = &rates[rates.len().saturating_sub(room)..];
        let max = shown
            .iter()
            .map(|(r, _)| *r)
            .fold(0.0_f64, f64::max)
            .max(1.0);
        let mut spans: Vec<Span<'static>> = shown
            .iter()
            .map(|(r, l)| {
                let k = ((r / max) * 7.0).round().clamp(0.0, 7.0) as usize;
                // Without colour, local bars are underlined.
                let st = if t.syntax || !*l {
                    t.side(*l)
                } else {
                    t.side(*l)
                        .add_modifier(ratatui::style::Modifier::UNDERLINED)
                };
                Span::styled(BARS[k], st)
            })
            .collect();
        spans.push(Span::raw(
            " ".repeat(inner.saturating_sub(shown.len() + width(&label))),
        ));
        spans.push(Span::styled(label, t.base.bright));
        pace.push(Line::from(spans));
        let a = match shown.len() {
            1 => "last turn".to_owned(),
            n => format!("last {n} turns"),
        };
        let b = format!("peak {max:.0}");
        pace.push(Line::from(Span::styled(
            format!(
                "{a}{}{b}",
                " ".repeat(inner.saturating_sub(width(&a) + width(&b)))
            ),
            t.base.dim,
        )));
    }

    // Context.
    let local = crate::state::maybe_local(&s.status.route);
    let mut ctx: Vec<Line<'static>> = Vec::new();
    match context_window(s) {
        _ if s.status.context_tokens == 0 => {
            ctx.push(Line::from(Span::styled("nothing sent yet", t.base.dim)));
        }
        Some(win) => {
            let pct = (s.status.context_tokens.saturating_mul(100) / win).min(100);
            let full = usize::try_from(pct).unwrap_or(0) * inner / 100;
            ctx.push(Line::from(vec![
                Span::styled("━".repeat(full), t.side(local)),
                Span::styled(meter_empty(t).repeat(inner - full), t.rule),
            ]));
            let a = format!("{pct}% used");
            let b = format!("{} of {}", tokens(s.status.context_tokens), tokens(win));
            ctx.push(Line::from(vec![
                Span::styled(a.clone(), t.base.bright),
                Span::raw(" ".repeat(inner.saturating_sub(width(&a) + width(&b)))),
                Span::styled(b, t.base.dim),
            ]));
        }
        None => {
            ctx.push(Line::from(vec![
                Span::styled(tokens(s.status.context_tokens), t.base.bright),
                Span::styled(" in context", t.base.dim),
            ]));
            ctx.push(Line::from(Span::styled(
                truncate("window not reported", inner),
                t.base.dim,
            )));
        }
    }
    let ctx_right = if local { "local" } else { "claude" }.to_owned();

    // Each box only when it fits whole; the plan gives up rows first.
    let room = h;
    let fixed = [routes.len(), pace.len(), ctx.len()]
        .iter()
        .map(|n| n + 3)
        .sum::<usize>();
    let plan_rows = room.saturating_sub(fixed + 3).max(1).min(rows.len());
    if plan_rows < rows.len() {
        let more = rows.len() - plan_rows + 1;
        rows.truncate(plan_rows.saturating_sub(1));
        rows.push(Line::from(Span::styled(
            format!("… {more} more"),
            t.base.dim,
        )));
    }
    boxes.push(boxed("plan", &plan_right, rows, bw, t));
    boxes.push(boxed("routes", "session", routes, bw, t));
    boxes.push(boxed("pace", "", pace, bw, t));
    boxes.push(boxed("context", &ctx_right, ctx, bw, t));

    let mut out = Vec::new();
    for b in boxes {
        if out.len() + b.len() > h {
            break;
        }
        out.extend(b);
        if out.len() < h {
            out.push(Line::default());
        }
    }
    while out.len() < h {
        out.push(Line::default());
    }
    out.truncate(h);
    // The blank column on the left.
    out.into_iter()
        .map(|l| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(l.spans);
            Line::from(spans)
        })
        .collect()
}

/// `╭─ title ─────── right ─╮`, the rows between `│ ` and ` │`, then `╰──╯`.
fn boxed(
    title: &str,
    right: &str,
    rows: Vec<Line<'static>>,
    bw: usize,
    t: &turbid_tui::theme::ChatTheme,
) -> Vec<Line<'static>> {
    let border = t.base.border;
    let inner = bw.saturating_sub(4);
    let mut top = vec![
        Span::styled("╭─ ", border),
        Span::styled(title.to_owned(), t.heading),
        Span::raw(" "),
    ];
    let right = if right.is_empty() {
        String::new()
    } else {
        format!(" {right} ")
    };
    let used = 4 + width(title) + width(&right) + 2;
    top.push(Span::styled("─".repeat(bw.saturating_sub(used)), border));
    top.push(Span::styled(right, t.base.dim));
    top.push(Span::styled("─╮", border));
    let mut out = vec![Line::from(top)];
    for r in rows {
        let w: usize = r.spans.iter().map(|s| width(&s.content)).sum();
        let mut spans = vec![Span::styled("│ ", border)];
        spans.extend(r.spans);
        spans.push(Span::raw(" ".repeat(inner.saturating_sub(w))));
        spans.push(Span::styled(" │", border));
        out.push(Line::from(spans));
    }
    out.push(Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(bw.saturating_sub(2))),
        border,
    )));
    out
}

/// `◆ turbid  project · branch` and, on the right, `session 3f9c1a2b · 3m12s · $0.31`.
fn header_line(s: &ChatState, w: usize) -> Line<'static> {
    let t = &s.theme;
    let local = crate::state::maybe_local(s.target_route());
    let mut left = vec![Span::styled("◆ turbid", t.side(local).patch(t.heading))];
    if !s.project.is_empty() {
        left.push(Span::styled(format!("  {}", s.project), t.base.text));
    }
    if let Some(b) = &s.branch {
        left.push(Span::styled(format!(" · {b}"), t.base.dim));
    }
    let mut right = Vec::new();
    if let Some(id) = &s.status.session {
        right.push(format!("session {}", id.get(..8).unwrap_or(id)));
    }
    if s.status.input_tokens > 0 || s.status.output_tokens > 0 {
        right.push(format!(
            "↑{} ↓{}",
            tokens(s.status.input_tokens),
            tokens(s.status.output_tokens)
        ));
    }
    right.push(crate::transcript::duration(s.now_ms));
    right.push(format!("${:.2}", s.status.cost_usd));
    let right = right.join(" · ");
    let lw: usize = left.iter().map(|x| width(&x.content)).sum();
    let right = truncate(&right, w.saturating_sub(lw + 2));
    left.push(Span::raw(" ".repeat(w.saturating_sub(lw + width(&right)))));
    left.push(Span::styled(right, t.base.dim));
    Line::from(left)
}

/// What opens under the input: a picker, or the `/` menu.
fn below_lines(s: &ChatState, w: usize, max: usize) -> Vec<Line<'static>> {
    let theme = &s.theme;
    if let Some(p) = &s.picker {
        let mut out = vec![Line::from(vec![
            Span::styled(format!(" {} ", p.title), theme.heading),
            Span::styled(
                if p.query.is_empty() {
                    "type to filter · enter choose · esc close".to_owned()
                } else {
                    format!("filter: {}", p.query)
                },
                theme.base.dim,
            ),
        ])];
        let vis = p.visible();
        if vis.is_empty() {
            out.push(Line::from(Span::styled("  no match", theme.base.dim)));
            return out;
        }
        let rows = max.saturating_sub(1).max(1);
        let start = p.selected.saturating_sub(rows.saturating_sub(1));
        for (k, &i) in vis.iter().enumerate().skip(start).take(rows) {
            let it = &p.items[i];
            let sel = k == p.selected;
            let mark = if sel { "› " } else { "  " };
            let label_style = if it.disabled {
                theme.base.dim
            } else if sel {
                theme.user
            } else {
                theme.base.text
            };
            // Marked in text too: dim is invisible without colour.
            let label = if it.disabled {
                format!("{} (unavailable)", it.label)
            } else {
                it.label.clone()
            };
            let label = truncate(&label, w.saturating_sub(4) / 2);
            let room = w.saturating_sub(4 + width(&label));
            out.push(Line::from(vec![
                Span::styled(mark, theme.user),
                Span::styled(label, label_style),
                Span::raw("  "),
                Span::styled(truncate(&it.detail, room), theme.base.dim),
            ]));
        }
        return out;
    }
    if let Some(q) = &s.search {
        let count = if q.query.is_empty() {
            String::new()
        } else if q.hits.is_empty() {
            "  no match".to_owned()
        } else {
            format!("  {}/{}", q.current + 1, q.hits.len())
        };
        return vec![Line::from(vec![
            Span::styled(" find ", theme.heading),
            Span::styled(truncate(&q.query, w / 2), theme.user),
            Span::styled(count, theme.base.dim),
            Span::styled(
                "  · enter older · shift+enter newer · esc close",
                theme.base.dim,
            ),
        ])];
    }
    if let Some((_, matches)) = s.mentions() {
        let files = s.files.as_deref().unwrap_or_default();
        if matches.is_empty() {
            return vec![Line::from(Span::styled(
                "  no matching file",
                theme.base.dim,
            ))];
        }
        let sel = s.mention_sel.min(matches.len() - 1);
        let rows = max.min(matches.len());
        let start = sel.saturating_sub(rows.saturating_sub(1));
        return matches
            .iter()
            .enumerate()
            .skip(start)
            .take(rows)
            .map(|(k, &i)| {
                let selected = k == sel;
                Line::from(vec![
                    Span::styled(if selected { "› " } else { "  " }, theme.user),
                    Span::styled(
                        truncate(&files[i], w.saturating_sub(4)),
                        if selected {
                            theme.user
                        } else {
                            theme.base.text
                        },
                    ),
                ])
            })
            .collect();
    }
    let Some((entries, matches)) = s.menu() else {
        return Vec::new();
    };
    if matches.is_empty() {
        return vec![Line::from(Span::styled(
            "  no matching command; Enter sends it to Claude Code as typed",
            theme.base.dim,
        ))];
    }
    let sel = s.menu_sel.min(matches.len() - 1);
    let rows = max.min(matches.len());
    let start = sel.saturating_sub(rows.saturating_sub(1));
    let name_w = matches
        .iter()
        .skip(start)
        .take(rows)
        .map(|&i| width(&entries[i].name) + 1)
        .max()
        .unwrap_or(0)
        .min(w / 3);
    matches
        .iter()
        .enumerate()
        .skip(start)
        .take(rows)
        .map(|(k, &i)| {
            let e = &entries[i];
            let selected = k == sel;
            let name = truncate(&format!("/{}", e.name), name_w);
            let pad = " ".repeat(name_w.saturating_sub(width(&name)) + 2);
            let mut spans = vec![
                Span::styled(if selected { "› " } else { "  " }, theme.user),
                Span::styled(
                    name,
                    if selected {
                        theme.user
                    } else {
                        theme.base.text
                    },
                ),
                Span::raw(pad),
            ];
            let tag = if e.tag.is_empty() {
                String::new()
            } else {
                format!(" ({})", e.tag)
            };
            let hint = if e.hint.is_empty() {
                String::new()
            } else {
                format!("{} ", e.hint)
            };
            let room = w.saturating_sub(name_w + 4);
            let text = truncate(&format!("{hint}{}{tag}", e.description), room);
            spans.push(Span::styled(text, theme.base.dim));
            Line::from(spans)
        })
        .collect()
}

fn placeholder(s: &ChatState) -> String {
    match &s.status.engine {
        EngineState::Preparing | EngineState::Booting if !s.attached || s.queue.is_empty() => {
            "Type now; it is sent as soon as Claude Code is ready".to_owned()
        }
        _ if s.busy => "Esc to interrupt · type the next message".to_owned(),
        _ => {
            // Who the message goes to: a local model is not "Claude".
            let to = match s.target_route().strip_prefix("local:") {
                Some(b) => format!("local {b}"),
                None if s.target_route() == "claude" => "Claude".to_owned(),
                None => "the model".to_owned(),
            };
            format!("Message {to} · / for commands · @ for files · shift+tab for modes")
        }
    }
}

fn prompt_lines(s: &ChatState, p: &Prompt, w: usize, max_h: usize) -> Vec<Line<'static>> {
    let t = &s.theme;
    let name = p
        .ask
        .display_name
        .clone()
        .unwrap_or_else(|| p.ask.tool_name.clone());
    let title = format!(
        "─ {} ",
        if p.is_plan() {
            "Ready to code?"
        } else if Change::from_tool(&p.ask.tool_name, &p.ask.input).is_some() {
            "Edit file"
        } else {
            "Permission"
        }
    );
    let mut out = vec![Line::from(vec![
        Span::styled(title.clone(), t.base.warn),
        Span::styled("─".repeat(w.saturating_sub(width(&title))), t.base.warn),
    ])];
    let arg = tool_arg(&p.ask.tool_name, &p.ask.input);
    if p.is_plan() {
        out.push(Line::from(Span::styled(
            " Here is Claude's plan:",
            t.base.text,
        )));
    } else {
        out.push(Line::from(vec![
            Span::styled(" Claude wants to use ", t.base.text),
            Span::styled(name, t.base.bright),
            Span::styled(
                if arg.is_empty() {
                    String::new()
                } else {
                    format!("({})", truncate(&arg, w.saturating_sub(30)))
                },
                t.base.text,
            ),
        ]));
    }
    if let Some(d) = &p.ask.description
        && !d.is_empty()
        && *d != arg
    {
        out.extend(wrap(
            &[Piece::new(d.clone(), t.base.dim)],
            w,
            &[Span::raw(" ")],
            &[Span::raw(" ")],
        ));
    }
    let choices = p.choices();
    let reserve = choices.len() + 2;
    let room = max_h.saturating_sub(out.len() + reserve).max(3);
    let mut body: Vec<Line<'static>> = Vec::new();
    if let Some(change) = Change::from_tool(&p.ask.tool_name, &p.ask.input) {
        body.extend(
            diff::render(&change, w.saturating_sub(2), t, room.saturating_sub(1))
                .into_iter()
                .map(|l| {
                    let mut spans = vec![Span::raw(" ")];
                    spans.extend(l.spans);
                    Line::from(spans)
                }),
        );
    } else if p.ask.tool_name == "Bash" {
        let cmd = p
            .ask
            .input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default();
        body.extend(wrap(
            &[Piece::new(cmd.to_owned(), t.code)],
            w.saturating_sub(2),
            &[Span::raw("   ")],
            &[Span::raw("   ")],
        ));
    } else if let Some(plan) = p.ask.input.get("plan").and_then(Value::as_str) {
        body.extend(crate::markdown::render(
            plan,
            w.saturating_sub(2),
            t,
            &[Span::raw("   ")],
            &[Span::raw("   ")],
        ));
    } else {
        let pretty = serde_json::to_string_pretty(&p.ask.input).unwrap_or_default();
        for l in pretty.lines() {
            body.push(Line::from(vec![
                Span::raw("   "),
                Span::styled(truncate(l, w.saturating_sub(4)), t.base.dim),
            ]));
        }
    }
    if body.len() > room {
        let more = body.len() - room + 1;
        body.truncate(room - 1);
        body.push(Line::from(Span::styled(
            format!("   … {more} more lines"),
            t.base.dim,
        )));
    }
    out.extend(body);
    out.push(Line::default());
    for (i, c) in choices.iter().enumerate() {
        let sel = i == p.choice;
        let marker = if sel { "❯ " } else { "  " };
        let style = if sel { t.base.bright } else { t.base.text };
        out.push(Line::from(vec![
            Span::styled(format!(" {marker}"), t.base.warn),
            Span::styled(format!("{}. ", i + 1), t.base.dim),
            Span::styled(truncate(c, w.saturating_sub(8)), style),
        ]));
    }
    if s.prompts.len() > 1 {
        out.push(Line::from(Span::styled(
            format!("   {} more requests waiting", s.prompts.len() - 1),
            t.base.dim,
        )));
    }
    out
}

fn tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

/// The empty part of a meter: a thinner line without colour, where both parts look alike.
fn meter_empty(t: &turbid_tui::theme::ChatTheme) -> &'static str {
    if t.syntax { "━" } else { "─" }
}

/// How many tokens the model's context holds, when known: what Claude Code reported on the last
/// result, else a guess from the name for Claude's models; a local route's window is not
/// reported by Claude Code.
fn context_window(s: &ChatState) -> Option<u64> {
    if crate::state::maybe_local(&s.status.route) {
        None
    } else if let Some(w) = s.status.context_window.filter(|w| *w > 0) {
        Some(w)
    } else if s.status.model.contains("[1m]") {
        Some(1_000_000)
    } else {
        Some(200_000)
    }
}

/// Blocks: `[ CLAUDE ][ model ][ mode ][ ctx ━━━━── 38% ]`, the engine's state, then hints.
fn status_line(s: &ChatState, w: usize) -> Line<'static> {
    let t = &s.theme;
    let route = route_style(s);
    let local = crate::state::maybe_local(&s.status.route);
    let mut left = vec![Span::styled(
        format!(
            " {} ",
            s.status.route.replace("local:", "local ").to_uppercase()
        ),
        t.side_badge(local),
    )];
    if !s.status.model.is_empty() {
        left.push(Span::styled(format!(" {} ", s.status.model), t.seg_model));
    }
    let (mode, mode_style) = match s.status.permission_mode.as_str() {
        "acceptEdits" => ("⏵⏵ accept edits", t.seg_mode.patch(t.base.warn)),
        "plan" => ("⏸ plan", t.seg_mode.patch(t.base.local)),
        "bypassPermissions" => ("⏵⏵ bypass", t.seg_mode.patch(t.base.fail)),
        _ => ("default", t.seg_mode),
    };
    if w >= 100 || mode != "default" {
        left.push(Span::styled(format!(" {mode} "), mode_style));
    }
    // Narrow: the hints matter more than the meter.
    if let Some(win) = context_window(s)
        && s.status.context_tokens > 0
        && w >= 100
    {
        let pct = (s.status.context_tokens.saturating_mul(100) / win).min(100);
        let cells = 10usize;
        let full = usize::try_from(pct).unwrap_or(0) * cells / 100;
        left.push(Span::styled(" ctx ", t.seg_ctx));
        left.push(Span::styled("━".repeat(full), t.seg_ctx.patch(route)));
        left.push(Span::styled(
            meter_empty(t).repeat(cells - full),
            t.meter_empty,
        ));
        left.push(Span::styled(format!(" {pct}% "), t.seg_ctx));
    }
    let spin = SPINNER[usize::try_from(s.now_ms / 120).unwrap_or(0) % SPINNER.len()];
    let state: Option<(String, Style)> = match &s.status.engine {
        EngineState::Preparing => Some((format!("{spin} preparing route"), t.base.dim)),
        EngineState::Booting => Some((format!("{spin} starting Claude Code"), t.base.dim)),
        EngineState::Restarting { attempt } => {
            Some((format!("{spin} restarting ({attempt}/3)"), t.base.warn))
        }
        EngineState::Dead(_) => Some(("Claude Code stopped".to_owned(), t.base.fail)),
        EngineState::Stopped => Some(("stopped".to_owned(), t.base.dim)),
        EngineState::Ready if s.busy => {
            let secs = s.now_ms.saturating_sub(s.busy_since_ms) / 1000;
            let what = s
                .status
                .activity
                .clone()
                .unwrap_or_else(|| "working".to_owned());
            Some((format!("{spin} {what}… {secs}s"), route))
        }
        EngineState::Ready => None,
    };
    if let Some((text, st)) = state {
        left.push(Span::raw(" "));
        left.push(Span::styled(text, st));
    }
    let hint = if s.quit_armed() {
        "ctrl+c again to quit".to_owned()
    } else if !s.prompts.is_empty() {
        "enter to choose · esc to deny".to_owned()
    } else if s.transcript.selected.is_some() {
        "⏎ open/close · alt+↑↓ move · esc done".to_owned()
    } else if s.busy {
        "esc to interrupt".to_owned()
    } else if s.scroll > 0 {
        "pgdn to follow".to_owned()
    } else {
        "^T route  ^R history  ^F find  alt+↑ tools  alt+,/. alt+p panel  F2 manage".to_owned()
    };
    // A hint that says what a key does right now is never cut: the left blocks give way
    // first, from the end, then the badge shrinks.
    let urgent =
        s.quit_armed() || !s.prompts.is_empty() || s.transcript.selected.is_some() || s.busy;
    let mut left_w: usize = left.iter().map(|sp| width(&sp.content)).sum();
    if urgent {
        while left_w + width(&hint) + 1 > w && left.len() > 1 {
            left.pop();
            left_w = left.iter().map(|sp| width(&sp.content)).sum();
        }
        if left_w + width(&hint) + 1 > w
            && let Some(badge) = left.first_mut()
        {
            let room = w.saturating_sub(width(&hint) + 1).max(1);
            badge.content = truncate(&badge.content, room).into();
            left_w = width(&badge.content);
        }
    }
    let mut right = String::new();
    let open = s.todos.iter().filter(|x| x.status != "completed").count();
    let todos = format!("☐ {open} todo{}  ", if open == 1 { "" } else { "s" });
    if open > 0 && w < SIDE_MIN_WIDTH && (!urgent || left_w + width(&todos) + width(&hint) < w) {
        right.push_str(&todos);
    }
    right.push_str(&hint);
    let room = w.saturating_sub(left_w + 1);
    let right = truncate(&right, room);
    let gap = w.saturating_sub(left_w + width(&right));
    left.push(Span::raw(" ".repeat(gap)));
    left.push(Span::styled(
        right,
        if s.quit_armed() {
            t.base.warn
        } else {
            t.base.dim
        },
    ));
    Line::from(left)
}
