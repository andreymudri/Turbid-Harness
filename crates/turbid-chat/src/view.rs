//! Draws the chat: transcript on top, then a permission panel when one is pending, the prompt
//! editor, and a one-line status bar.

use crate::diff::{self, Change};
use crate::state::{ChatState, Click, EngineState, Hit, Prompt};
use crate::text::{Piece, truncate, width, wrap};
use crate::transcript::tool_arg;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use serde_json::Value;

/// The widest the conversation wraps, rail included: about 110 characters of text a line.
pub const READ_MAX: usize = 114;

/// What Turbid is, on the welcome card.
const TAGLINE: &str = "Claude Code and local models, one chat";

const SPINNER: [&str; 8] = ["✢", "✳", "✶", "✻", "✽", "✻", "✶", "✳"];
/// The prompt editor grows to this many rows, then scrolls.
const MAX_INPUT_ROWS: usize = 8;
/// The right column opens at this terminal width (with its default width).
pub const SIDE_MIN_WIDTH: usize = 120;

/// The right column's width now: the chosen width, narrowed so the transcript keeps
/// `TRANSCRIPT_MIN` columns; none when hidden, too short, or under `SIDE_MIN_WIDTH`.
fn side_width(s: &ChatState, w: usize, h: usize) -> usize {
    use crate::state::{SIDE_MIN, side_max};
    if s.side_hidden || h < 6 || w < SIDE_MIN_WIDTH || !side_has_content(s) {
        return 0;
    }
    let max = side_max(w);
    if max < SIDE_MIN {
        0
    } else {
        s.side_width.clamp(SIDE_MIN, max)
    }
}

/// The right column can show `rows` tall at the current width (the rule of [`side_width`],
/// content aside).
fn side_can_show(s: &ChatState, rows: usize) -> bool {
    use crate::state::{SIDE_MIN, side_max};
    let w = usize::from(s.size.0);
    !s.side_hidden && rows >= 6 && w >= SIDE_MIN_WIDTH && side_max(w) >= SIDE_MIN
}

pub fn route_style(s: &ChatState) -> Style {
    if s.status.route.starts_with("local") {
        s.theme.base.local
    } else {
        s.theme.base.claude
    }
}

pub fn draw(f: &mut Frame<'_>, s: &mut ChatState) {
    if s.prompts.is_empty()
        && let Some(p) = &s.panel
    {
        draw_panel(f, s, p);
        return;
    }
    draw_screen(f, s);
    if s.prompts.is_empty()
        && let Some(b) = &s.btw
    {
        draw_btw(f, s, b);
    }
    // A selection shows reversed; while it is being made, the screen is kept so the text under
    // it can be copied when the button comes up.
    if let Some(sel) = s.selection.clone().filter(|x| x.moved) {
        let area = f.area();
        let buf = f.buffer_mut();
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if sel.covers(x, y)
                    && let Some(c) = buf.cell_mut(Position::new(x, y))
                {
                    c.modifier |= ratatui::style::Modifier::REVERSED;
                }
            }
        }
    }
    if s.selection.as_ref().is_some_and(|x| !x.done) {
        let area = f.area();
        let buf: &ratatui::buffer::Buffer = f.buffer_mut();
        s.screen = (area.top()..area.bottom())
            .map(|y| screen_row(buf, area, y))
            .collect();
    }
}

/// One row of the screen, one string per cell. The cells a wide glyph covers after its
/// first hold `""` (the buffer keeps a blank there), so copied text gets no extra spaces.
pub fn screen_row(buf: &ratatui::buffer::Buffer, area: Rect, y: u16) -> Vec<String> {
    let mut hidden = 0;
    (area.left()..area.right())
        .map(|x| {
            if hidden > 0 {
                hidden -= 1;
                return String::new();
            }
            let sym = buf
                .cell(Position::new(x, y))
                .map(|c| c.symbol().to_owned())
                .unwrap_or_default();
            hidden = unicode_width::UnicodeWidthStr::width(sym.as_str()).saturating_sub(1);
            sym
        })
        .collect()
}

fn draw_screen(f: &mut Frame<'_>, s: &mut ChatState) {
    let area = f.area();
    f.render_widget(Clear, area);
    let w = usize::from(area.width);
    let h = usize::from(area.height);
    s.hits.clear();
    if w < 10 || h < 4 {
        return;
    }

    // Bottom up: status bar, menus, the input box, the permission panel, the transcript.
    // The input sits in a box: `│ ❯ text │`, so its text is 6 columns narrower.
    let boxed_input = h >= 10;
    let inner_w = if boxed_input {
        w.saturating_sub(6)
    } else {
        w.saturating_sub(2)
    };
    let (rows, cursor) = s.input.layout(inner_w);
    let first_row = rows.len().saturating_sub(MAX_INPUT_ROWS).min(cursor.0);
    let shown_rows = rows.len().min(MAX_INPUT_ROWS);
    let input_h = shown_rows + if boxed_input { 2 } else { 1 };
    // A question needs room for its options; a permission keeps the conversation in view.
    let panel = s.prompts.front().map(|p| {
        let max = if p.picker.is_some() {
            h * 3 / 5
        } else {
            h * 2 / 5
        };
        // Never more than leaves the input and the status bar their rows.
        let fits = h.saturating_sub(usize::from(h >= 16) + 1 + input_h);
        prompt_lines(s, p, w, max.max(8).min(fits))
    });
    let (panel, panel_hits) = match panel {
        Some((l, hits)) => (Some(l), hits),
        None => (None, Vec::new()),
    };
    let panel_h = panel.as_ref().map_or(0, Vec::len);
    let (below, below_hits) = below_lines(s, w, (h / 3).max(3));
    let below_h = below.len();
    let header_h = usize::from(h >= 16);
    // While Claude works: what it is doing and its task list, above the input.
    s.work_shown = s.busy
        && s.prompts.is_empty()
        && h >= 12
        && matches!(s.status.engine, crate::state::EngineState::Ready);
    // Never more rows than leaves the rest of the screen its place.
    let work_room = h.saturating_sub(header_h + 1 + input_h + panel_h + below_h);
    s.work_shown &= work_room > 0;
    // With the right column, the task list lives in its plan box: only the working line goes
    // above the input (so the column's height is known before the working area's).
    let side_rows = h.saturating_sub(header_h + 1 + input_h + panel_h + below_h + 1);
    let work = if s.work_shown {
        let max = if side_can_show(s, side_rows) {
            1
        } else {
            (h / 4).clamp(2, 7).min(work_room)
        };
        work_lines(s, w, max)
    } else {
        Vec::new()
    };
    s.work_list_shown = work.len() > 1 && !s.todos.is_empty();
    let work_h = work.len();
    let used = header_h + 1 + input_h + panel_h + below_h + work_h;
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
    // Lines wrap at a reading width: on a wide terminal a 200-column line is hard to follow.
    let rw = tw.min(READ_MAX);
    if let Some(i) = s.scroll_to.take() {
        // A search hit: the whole block in view, or its top when it is taller than the area.
        let rows = s.transcript.block_rows(i, rw, &theme, route);
        s.scroll = s.transcript.rows_after(i, rw, &theme, route) + rows.saturating_sub(trans_h);
    }
    let (mut lines, _top) = s.transcript.visible(rw, trans_h, s.scroll, &theme, route);
    s.logo_shown = false;
    if s.transcript.blocks.is_empty() && trans_h >= 12 {
        // A fresh chat opens on what it runs on and the keys that matter, at the top.
        lines = welcome_lines(s, tw, trans_h);
        lines.resize(trans_h, Line::default());
    } else if s.scroll == 0 && s.transcript.only_notices() {
        // What starting had to say goes under the card, when both fit.
        let room = trans_h.saturating_sub(lines.len());
        let card = welcome_lines(s, tw, room);
        if card.len() <= room {
            let r = Rect::new(
                area.x,
                area.y,
                u16::try_from(tw).unwrap_or(area.width),
                u16::try_from(card.len()).unwrap_or(0),
            );
            f.render_widget(Paragraph::new(card), r);
        } else {
            s.logo_shown = false;
        }
    }
    if todo_w > 0 {
        let r = Rect::new(
            area.x + u16::try_from(tw).unwrap_or(0),
            area.y,
            u16::try_from(todo_w).unwrap_or(0),
            u16::try_from(trans_h).unwrap_or(0),
        );
        let (side, side_hits) = side_lines(s, todo_w, trans_h);
        f.render_widget(Paragraph::new(side), r);
        for (line, click) in side_hits {
            s.hits.push(Hit {
                x: r.x,
                y: r.y + u16::try_from(line).unwrap_or(0),
                w: r.width,
                h: 1,
                click,
            });
        }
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
    transcript_hits(s, &lines, trans_rect);
    f.render_widget(Paragraph::new(lines), trans_rect);
    // On the row above the card, blank otherwise: neither the card nor the logo moves for it.
    if trans_h > 0
        && s.scroll == 0
        && s.transcript.only_notices()
        && let Some(line) = offer_line(s, tw)
    {
        let r = Rect::new(area.x, area.y, u16::try_from(tw).unwrap_or(area.width), 1);
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(line), r);
    }
    // Links and paths look clickable.
    for h in s.hits.iter().filter(|h| matches!(h.click, Click::Open(_))) {
        for x in h.x..h.x + h.w {
            if let Some(c) = f.buffer_mut().cell_mut(Position::new(x, h.y)) {
                c.modifier |= ratatui::style::Modifier::UNDERLINED;
            }
        }
    }
    y = u16::try_from(trans_h).unwrap_or(0);

    if work_h > 0 {
        let r = Rect::new(
            area.x,
            area.y + y,
            area.width,
            u16::try_from(work_h).unwrap_or(0),
        );
        f.render_widget(Paragraph::new(work), r);
        y += u16::try_from(work_h).unwrap_or(0);
    }

    if let Some(panel) = panel {
        let r = Rect::new(
            area.x,
            area.y + y,
            area.width,
            u16::try_from(panel_h).unwrap_or(0),
        );
        f.render_widget(Paragraph::new(panel), r);
        for (line, x0, x1, click) in panel_hits {
            s.hits.push(Hit {
                x: r.x + x0,
                y: r.y + u16::try_from(line).unwrap_or(0),
                w: x1.saturating_sub(x0).min(r.width),
                h: 1,
                click,
            });
        }
        y += u16::try_from(panel_h).unwrap_or(0);
    }

    // The input: a box in the route's colour while it has the keys, dim while a panel does.
    let asking = !s.prompts.is_empty();
    // `!command` runs in the shell: the box says so, in its own colour.
    let bash = !asking && s.input.text().starts_with('!');
    let frame_style = if asking {
        theme.base.border
    } else if bash {
        s.theme.bash
    } else {
        s.theme.side(crate::state::maybe_local(s.target_route()))
    };
    let prompt_style = if bash {
        s.theme.bash
    } else {
        s.theme.side(crate::state::maybe_local(s.target_route()))
    };
    let mut input_lines: Vec<Line<'static>> = Vec::new();
    let inner = w.saturating_sub(2);
    if boxed_input {
        let (label, label_style) = if asking {
            (" answer above ", theme.base.dim)
        } else if bash {
            (" bash mode ", s.theme.bash)
        } else {
            ("", theme.base.dim)
        };
        input_lines.push(Line::from(vec![
            Span::styled("╭", frame_style),
            Span::styled(label.to_owned(), label_style),
            Span::styled("─".repeat(inner.saturating_sub(width(label))), frame_style),
            Span::styled("╮", frame_style),
        ]));
    } else if bash {
        let label = " bash mode ";
        input_lines.push(Line::from(vec![
            Span::styled(label, s.theme.bash),
            Span::styled("─".repeat(w.saturating_sub(width(label))), frame_style),
        ]));
    } else {
        input_lines.push(Line::from(Span::styled("─".repeat(w), frame_style)));
    }
    let edge = |l: Vec<Span<'static>>| -> Line<'static> {
        if !boxed_input {
            return Line::from(l);
        }
        let used: usize = l.iter().map(|x| width(&x.content)).sum();
        let mut spans = vec![Span::styled("│ ", frame_style)];
        spans.extend(l);
        spans.push(Span::raw(" ".repeat(inner.saturating_sub(used + 2))));
        spans.push(Span::styled(" │", frame_style));
        Line::from(spans)
    };
    for (i, row) in rows.iter().enumerate().skip(first_row).take(shown_rows) {
        let prompt = if i == 0 { "❯ " } else { "  " };
        input_lines.push(edge(vec![
            Span::styled(
                prompt,
                prompt_style.add_modifier(ratatui::style::Modifier::BOLD),
            ),
            Span::styled(row.clone(), theme.base.bright),
        ]));
    }
    let text_x = if boxed_input { 4 } else { 2 };
    if s.input.is_empty() {
        // The cursor sits before the hint, never on its first letter. While a panel has the
        // keys, the box's label says so and the hint stays out of the way.
        let hint = if asking {
            String::new()
        } else {
            truncate(&placeholder(s), inner_w.saturating_sub(1))
        };
        input_lines[1] = edge(vec![
            Span::styled(
                "❯ ",
                prompt_style.add_modifier(ratatui::style::Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(hint, theme.base.dim),
        ]);
    }
    if boxed_input {
        input_lines.push(Line::from(vec![
            Span::styled("╰", frame_style),
            Span::styled("─".repeat(inner), frame_style),
            Span::styled("╯", frame_style),
        ]));
    }
    let input_rect = Rect::new(
        area.x,
        area.y + y,
        area.width,
        u16::try_from(input_h).unwrap_or(1),
    );
    f.render_widget(Paragraph::new(input_lines), input_rect);
    if !asking {
        let cy = input_rect.y + 1 + u16::try_from(cursor.0.saturating_sub(first_row)).unwrap_or(0);
        let cx = area.x + text_x + u16::try_from(cursor.1).unwrap_or(0);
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
        for (line, click) in below_hits {
            s.hits.push(Hit {
                x: r.x,
                y: r.y + u16::try_from(line).unwrap_or(0),
                w: r.width,
                h: 1,
                click,
            });
        }
        y += u16::try_from(below_h).unwrap_or(0);
    }

    let bar = Rect::new(area.x, area.y + y, area.width, 1);
    let (bar_line, segs) = status_line(s, w);
    f.render_widget(Paragraph::new(bar_line), bar);
    for (x0, x1, click) in segs {
        s.hits.push(Hit {
            x: bar.x + x0,
            y: bar.y,
            w: x1.saturating_sub(x0),
            h: 1,
            click,
        });
    }
}

/// The offer to reopen the conversation a crash interrupted, or why it cannot be. The title gives
/// way first: how to reopen it always shows.
fn offer_line(s: &ChatState, w: usize) -> Option<Line<'static>> {
    let it = s.offer.as_ref()?;
    let t = &s.theme;
    let age = crate::sessions::age(it.at, std::time::SystemTime::now());
    let head = format!(" Interrupted {age} ago: ");
    let (how, style) = match crate::state::route_for(s, &it.session_route()) {
        Ok(_) if w >= 80 => (
            " · Enter reopens it · /resume lists all".to_owned(),
            t.base.key,
        ),
        Ok(_) => (" · Enter reopens it".to_owned(), t.base.key),
        Err(why) => (format!(" · {why}"), t.base.dim),
    };
    let title = it.title().split_whitespace().collect::<Vec<_>>().join(" ");
    let room = w.saturating_sub(width(&head) + width(&how) + 2).max(8);
    Some(Line::from(vec![
        Span::styled(head, t.base.dim),
        Span::styled(format!("\"{}\"", truncate(&title, room)), t.base.text),
        Span::styled(how, style),
    ]))
}

/// The card a fresh chat opens on: the logo when `room` rows have a place for it, where the
/// chat runs and the first keys to know.
fn welcome_lines(s: &mut ChatState, w: usize, room: usize) -> Vec<Line<'static>> {
    /// Every row but the logo's, with all five fields: one that comes later (the model, once
    /// Claude Code is ready) never changes the logo's size.
    const REST: usize = 13;
    let local = crate::state::maybe_local(s.target_route());
    let bw = w.saturating_sub(2).min(64);
    let inner = bw.saturating_sub(4);
    let water = [crate::logo::ROOMY, crate::logo::SNUG]
        .into_iter()
        .find(|h| inner >= crate::logo::WIDTH && REST + h <= room);
    s.logo_shown = water.is_some();
    let s = &*s;
    let t = &s.theme;
    let accent = t.side(local);
    let folder = if s.project.is_empty() {
        s.status.cwd.clone()
    } else {
        s.project.clone()
    };
    let mut rows: Vec<Line<'static>> = Vec::new();
    if let Some(h) = water {
        for row in crate::logo::frame(inner, h, s.now_ms, s.loaded_for()) {
            rows.push(Line::from_iter(row.into_iter().map(|(ch, tone)| {
                Span::styled(ch.to_string(), t.logo(local, tone))
            })));
        }
        let pad = inner.saturating_sub(width(TAGLINE)) / 2;
        rows.push(Line::from(Span::styled(
            truncate(&format!("{}{TAGLINE}", " ".repeat(pad)), inner),
            t.base.dim,
        )));
    } else {
        rows.push(Line::from(vec![
            Span::styled(
                "◆ Turbid",
                accent.add_modifier(ratatui::style::Modifier::BOLD),
            ),
            Span::styled(format!("  {TAGLINE}"), t.base.dim),
        ]));
    }
    rows.push(Line::default());
    let mut field = |k: &str, v: String, st: Style| {
        if !v.is_empty() {
            rows.push(Line::from(vec![
                Span::styled(format!("{k:<8}"), t.base.dim),
                Span::styled(truncate(&v, inner.saturating_sub(8)), st),
            ]));
        }
    };
    field("folder", folder, t.base.text);
    field("branch", s.branch.clone().unwrap_or_default(), t.base.text);
    field("route", s.target_route().to_owned(), accent);
    // A local route's Claude Code still names a Claude model: the route says the backend.
    if !(local && s.status.model.starts_with("claude")) {
        field("model", s.status.model.clone(), t.base.text);
    }
    field("mode", s.status.permission_mode.clone(), t.base.text);
    rows.push(Line::default());
    for pair in [
        [
            ("/".to_owned(), "commands"),
            ("@".to_owned(), "files"),
            (s.keys.short("route"), "route"),
        ],
        [
            (s.keys.short("details"), "details"),
            (s.keys.short("find"), "find"),
            (s.keys.short("manage"), "manage"),
        ],
    ] {
        let mut spans = Vec::new();
        for (k, what) in pair {
            spans.push(Span::styled(format!("{k:>3} "), t.base.key));
            spans.push(Span::styled(format!("{what:<12}"), t.base.dim));
        }
        rows.push(Line::from(spans));
    }
    let mut out = vec![Line::default()];
    let b = boxed("welcome", "", rows, bw, t);
    out.extend(b.into_iter().map(|l| {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(l.spans);
        Line::from(spans)
    }));
    out
}

/// The plain text of a line.
fn line_text(l: &Line<'_>) -> String {
    l.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Clickable parts of the transcript as drawn: copy buttons, links and paths, "… more lines", and the
/// heads of tool groups and folds.
fn transcript_hits(s: &mut ChatState, lines: &[Line<'static>], r: Rect) {
    let foldables = s.transcript.foldables();
    let units = s.transcript.units();
    let owners = s.transcript.owners.clone();
    for (row, line) in lines.iter().enumerate() {
        let y = r.y + u16::try_from(row).unwrap_or(0);
        if crate::markdown::has_copy(line)
            && let Some(Some((block, j))) = owners.get(row).copied()
            && let Some(nth) = s.transcript.copy_button(block, j)
        {
            let w = width(crate::markdown::COPY);
            s.hits.push(Hit {
                x: r.x + u16::try_from(line.width() - w).unwrap_or(u16::MAX),
                y,
                w: u16::try_from(w).unwrap_or(0),
                h: 1,
                click: Click::CopyCode { block, nth },
            });
            continue;
        }
        let text = line_text(line);
        for (x0, x1, target) in links(&text) {
            s.hits.push(Hit {
                x: r.x + x0,
                y,
                w: x1.saturating_sub(x0),
                h: 1,
                click: Click::Open(target),
            });
        }
        if text.contains(" more lines (click") || text.contains(" more steps") {
            s.hits.push(Hit {
                x: r.x,
                y,
                w: r.width,
                h: 1,
                click: Click::Detail,
            });
            continue;
        }
        let Some(Some((start, j))) = owners.get(row).copied() else {
            continue;
        };
        let fold = units
            .iter()
            .any(|u| matches!(u, crate::transcript::Unit::Fold { start: st, .. } if *st == start));
        if foldables.contains(&start) && (j == 0 || fold) {
            s.hits.push(Hit {
                x: r.x,
                y,
                w: r.width,
                h: 1,
                click: Click::Toggle(start),
            });
        }
    }
}

/// URLs and file paths in a line of text: `(from column, to column, target)`.
pub fn links(text: &str) -> Vec<(u16, u16, String)> {
    let mut out = Vec::new();
    let mut col = 0usize;
    let mut tok = String::new();
    let mut tok_col = 0usize;
    let flush = |tok: &mut String, tok_col: usize, out: &mut Vec<(u16, u16, String)>| {
        let t = tok.trim_end_matches(['.', ',', ':', ';', ')', ']', '…']);
        if is_link(t) {
            let start = u16::try_from(tok_col).unwrap_or(u16::MAX);
            let end = u16::try_from(tok_col + width(t)).unwrap_or(u16::MAX);
            out.push((start, end, t.to_owned()));
        }
        tok.clear();
    };
    for c in text.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if c.is_whitespace() || matches!(c, '(' | '`' | '"' | '\'' | '[' | '<' | '>' | '│' | '┃')
        {
            flush(&mut tok, tok_col, &mut out);
            tok_col = col + cw;
        } else {
            if tok.is_empty() {
                tok_col = col;
            }
            tok.push(c);
        }
        col += cw;
    }
    flush(&mut tok, tok_col, &mut out);
    out
}

fn is_link(t: &str) -> bool {
    if t.starts_with("https://") || t.starts_with("http://") {
        return t.len() > 10;
    }
    // A path: has a slash, a file name with an extension, maybe `:line`.
    let slashed;
    let t = if cfg!(windows) {
        slashed = t.replace('\\', "/");
        // The colon of a drive is not the one before a line.
        slashed
            .get(2..)
            .filter(|_| slashed.get(1..3) == Some(":/"))
            .unwrap_or(&slashed)
    } else {
        t
    };
    let path = t.split(':').next().unwrap_or_default();
    let name = path.rsplit('/').next().unwrap_or_default();
    path.contains('/')
        && !path.contains("//")
        && name.contains('.')
        && !name.starts_with('.')
        && name.rsplit('.').next().is_some_and(|e| {
            !e.is_empty() && e.len() <= 6 && e.chars().all(|c| c.is_ascii_alphanumeric())
        })
        && path
            .chars()
            .all(|c| c.is_alphanumeric() || "/._-~+@".contains(c))
}

/// The right column (design P2): boxes for the plan, how the session split between routes,
/// the pace of recent turns and the context, each with its title in the top border.
/// The latest thinking of the conversation, and whether Claude is still writing it.
pub fn latest_thinking(s: &ChatState) -> Option<(String, bool)> {
    use crate::transcript::Kind;
    let blocks = &s.transcript.blocks;
    let last_turn = blocks.iter().rev().find_map(|b| match b.kind {
        Kind::Turn(_) => Some(b.turn),
        _ => None,
    })?;
    let (i, text) = blocks
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, b)| match &b.kind {
            Kind::Thinking { text } if b.turn == last_turn && !text.trim().is_empty() => {
                Some((i, text.clone()))
            }
            _ => None,
        })?;
    let live = s.busy && i + 1 == blocks.len();
    Some((text, live))
}

/// Whether the right column has anything to show: it closes when it has nothing.
/// `7m 24s`, `45s`.
fn elapsed(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, secs % 3600 / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// The working line and the task list under it, the way Claude Code shows them:
/// `✻ Running the tests… (7m 24s · ↓ 23.6k tokens · thinking)`, then the last task done, the
/// one in progress and the next ones, and `… +N tasks (X open, Y done)` for the rest.
pub fn work_lines(s: &ChatState, w: usize, max: usize) -> Vec<Line<'static>> {
    use ratatui::style::Modifier;
    let t = &s.theme;
    let route = route_style(s);
    let spin = SPINNER[usize::try_from(s.now_ms / 120).unwrap_or(0) % SPINNER.len()];
    let current = s.todos.iter().find(|x| x.status == "in_progress");
    // A tool still running (the oldest): Claude waits on it, so it is what the line says.
    let tool = s.running_tools.first().map(|(_, what, since)| {
        (
            what.clone(),
            elapsed(s.now_ms.saturating_sub(*since) / 1000),
        )
    });
    let activity = if tool.is_some() {
        None
    } else {
        s.status.activity.clone()
    };
    let cap = |a: &str| {
        let mut c = a.chars();
        c.next()
            .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
            .unwrap_or_default()
    };
    let (what, extra) = match (current, &tool) {
        (Some(c), _) if !c.active_form.is_empty() => (
            c.active_form.clone(),
            tool.as_ref()
                .map(|(t, e)| format!("running {} {e}", truncate(t, 40)))
                .or(activity),
        ),
        (_, Some((t, e))) => (format!("Running {t}"), Some(format!("for {e}"))),
        _ => (cap(&activity.unwrap_or_else(|| "working".to_owned())), None),
    };
    let mut facts = vec![elapsed(s.now_ms.saturating_sub(s.busy_since_ms) / 1000)];
    if s.turn_out_tokens > 0 {
        facts.push(format!("↓ {} tokens", tokens(s.turn_out_tokens)));
    }
    facts.extend(extra);
    let what = truncate(
        &format!("{}…", what.trim_end_matches('…')),
        w.saturating_sub(4),
    );
    let facts = format!(" ({})", facts.join(" · "));
    let mut out = vec![Line::from(vec![
        Span::styled(format!("{spin} "), route),
        Span::styled(what.clone(), route.add_modifier(Modifier::BOLD)),
        Span::styled(
            truncate(&facts, w.saturating_sub(2 + width(&what))),
            t.base.dim,
        ),
    ])];
    if s.todos.is_empty() || max < 2 {
        return out;
    }
    let n = s.todos.len();
    // A window over the list: the last one done before the task at hand, then onwards.
    let focus = s
        .todos
        .iter()
        .position(|x| x.status == "in_progress")
        .or_else(|| s.todos.iter().position(|x| x.status != "completed"))
        .unwrap_or(n.saturating_sub(1));
    let rows = (max - 1).min(n);
    let rows = if rows < n {
        rows.saturating_sub(1).max(1)
    } else {
        rows
    };
    let start = focus.saturating_sub(1).min(n - rows);
    let shown = &s.todos[start..start + rows];
    for (i, todo) in shown.iter().enumerate() {
        let lead = if i == 0 { "  ⎿ " } else { "    " };
        let (mark, mark_style, style) = match todo.status.as_str() {
            "completed" => (
                "✓ ",
                t.base.ok,
                t.base.dim.add_modifier(Modifier::CROSSED_OUT),
            ),
            "in_progress" => ("■ ", route, t.base.bright.add_modifier(Modifier::BOLD)),
            _ => ("☐ ", t.base.dim, t.base.text),
        };
        let id = if todo.id.is_empty() {
            String::new()
        } else {
            format!("#{} ", todo.id)
        };
        let room = w.saturating_sub(width(lead) + 2);
        out.push(Line::from(vec![
            Span::styled(lead, t.base.dim),
            Span::styled(mark, mark_style),
            Span::styled(truncate(&format!("{id}{}", todo.content), room), style),
        ]));
    }
    let hidden: Vec<_> = s.todos[..start]
        .iter()
        .chain(&s.todos[start + rows..])
        .collect();
    if !hidden.is_empty() {
        let done = hidden.iter().filter(|x| x.status == "completed").count();
        let open = hidden.len() - done;
        let lead = if shown.is_empty() { "  ⎿ " } else { "    " };
        out.push(Line::from(vec![
            Span::styled(lead, t.base.dim),
            Span::styled(
                format!(
                    "… +{} task{} ({open} open, {done} done)",
                    hidden.len(),
                    if hidden.len() == 1 { "" } else { "s" }
                ),
                t.base.dim,
            ),
        ]));
    }
    out
}

/// The plan box: the task list lives in the right column whenever it can show; without the
/// column, the list goes under the working line while Claude works.
fn plan_in_side(s: &ChatState) -> bool {
    !s.todos.is_empty() && !s.work_list_shown
}

pub fn side_has_content(s: &ChatState) -> bool {
    let (mut l, mut c, mut local_rate) = (false, false, false);
    for t in s.transcript.turns() {
        if t.local {
            l = true;
            local_rate |= t.tok_per_s().is_some();
        } else {
            c = true;
        }
    }
    plan_in_side(s)
        || (l && c)
        || local_rate
        || s.status.context_usage.is_some()
        || latest_thinking(s).is_some()
        || s.status.goal.is_some()
}

/// The right column: boxes for Claude's thinking, the plan, how the session split between
/// routes, the pace of local turns and what fills the context. A box shows only when it has
/// something to say.
fn side_lines(s: &ChatState, w: usize, h: usize) -> (Vec<Line<'static>>, Vec<(usize, Click)>) {
    let t = &s.theme;
    // One blank column between the transcript and the boxes.
    let bw = w.saturating_sub(1);
    let inner = bw.saturating_sub(4);
    let mut boxes: Vec<(Vec<Line<'static>>, Option<Click>)> = Vec::new();

    // Plan: each task on up to two lines.
    let done = s.todos.iter().filter(|x| x.status == "completed").count();
    let mut rows: Vec<Line<'static>> = Vec::new();
    let plan: &[crate::state::Todo] = if plan_in_side(s) { &s.todos } else { &[] };
    for todo in plan {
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
        let mut lines = wrap(
            &[Piece::new(text.clone(), style)],
            inner,
            &[Span::styled(mark, mark_style)],
            &[Span::raw("  ")],
        );
        if lines.len() > 2 {
            lines.truncate(2);
            if let Some(last) = lines.last_mut() {
                let txt = line_text(last);
                *last = Line::from(vec![
                    Span::raw("  "),
                    Span::styled(truncate(txt.trim_start(), inner.saturating_sub(2)), style),
                ]);
            }
        }
        if todo.status == "in_progress" {
            // The task at hand stands out: its rows on the selection colour, full width.
            for l in &mut lines {
                let used: usize = l.spans.iter().map(|x| width(&x.content)).sum();
                l.spans
                    .push(Span::raw(" ".repeat(inner.saturating_sub(used))));
                for sp in &mut l.spans {
                    sp.style = sp.style.patch(t.base.selected);
                }
            }
        }
        rows.extend(lines);
    }
    let plan_right = if plan.is_empty() {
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
    if lt > 0 && ct > 0 {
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
        .filter(|x| x.local)
        .filter_map(|x| x.tok_per_s().map(|r| (r, x.local)))
        .collect();
    let mut pace: Vec<Line<'static>> = Vec::new();
    if !rates.is_empty() {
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

    // Context: what fills it, by category, when Claude Code reported it.
    let mut ctx: Vec<Line<'static>> = Vec::new();
    let mut ctx_right = String::new();
    if let Some(u) = &s.status.context_usage {
        ctx_right = format!("{} of {}", tokens(u.total), tokens(u.max));
        let used: Vec<&crate::state::ContextPart> = u
            .parts
            .iter()
            .filter(|p| p.kind == "used" && p.tokens > 0)
            .collect();
        // One bar, a segment per category, in the order Claude Code lists them.
        let mut bar: Vec<Span<'static>> = Vec::new();
        let mut cells = 0usize;
        let palette = [
            t.base.claude,
            t.base.local,
            t.base.ok,
            t.base.warn,
            t.base.bright,
            t.base.text,
        ];
        for (k, p) in used.iter().enumerate() {
            let n = usize::try_from(p.tokens.saturating_mul(inner as u64) / u.max.max(1))
                .unwrap_or(0)
                .max(1)
                .min(inner.saturating_sub(cells));
            bar.push(Span::styled("█".repeat(n), palette[k % palette.len()]));
            cells += n;
        }
        bar.push(Span::styled(
            meter_empty(t).repeat(inner.saturating_sub(cells)),
            t.rule,
        ));
        ctx.push(Line::from(bar));
        for (k, p) in used.iter().enumerate() {
            let a = truncate(&p.name, inner.saturating_sub(10));
            let b = tokens(p.tokens);
            ctx.push(Line::from(vec![
                Span::styled("■ ", palette[k % palette.len()]),
                Span::styled(a.clone(), t.base.text),
                Span::raw(" ".repeat(inner.saturating_sub(2 + width(&a) + width(&b)))),
                Span::styled(b, t.base.dim),
            ]));
        }
        if let Some(free) = u.parts.iter().find(|p| p.kind == "free") {
            let a = "free".to_owned();
            let b = tokens(free.tokens);
            ctx.push(Line::from(vec![
                Span::styled("□ ", t.base.dim),
                Span::styled(a.clone(), t.base.dim),
                Span::raw(" ".repeat(inner.saturating_sub(2 + width(&a) + width(&b)))),
                Span::styled(b, t.base.dim),
            ]));
        }
    }

    // Goal: what Claude Code keeps working towards, and what its last check said.
    if let Some(g) = &s.status.goal {
        let cond = g
            .condition
            .clone()
            .unwrap_or_else(|| "Claude Code did not say the condition".to_owned());
        let cap = if s.goal_open { usize::MAX } else { 4 };
        let mut lines = wrap(&[Piece::new(cond, t.base.bright)], inner, &[], &[]);
        if lines.len() > cap {
            lines.truncate(cap);
            if let Some(last) = lines.last_mut() {
                let txt = line_text(last);
                *last = Line::from(Span::styled(
                    truncate(&format!("{txt}…"), inner),
                    t.base.bright,
                ));
            }
        }
        if let Some(r) = &g.last_reason {
            let mut why = wrap(
                &[Piece::new(format!("last check: {r}"), t.base.dim)],
                inner,
                &[],
                &[],
            );
            why.truncate(if s.goal_open { usize::MAX } else { 2 });
            lines.extend(why);
        }
        // Open, it still fits the column (borders and the gap below), or no box shows at all.
        let room = h.saturating_sub(3).max(1);
        if lines.len() > room {
            let more = lines.len() - room + 1;
            lines.truncate(room - 1);
            lines.push(Line::from(Span::styled(
                format!("… {more} more lines"),
                t.base.dim,
            )));
        }
        let right = if g.paused {
            "paused".to_owned()
        } else if g.checks > 0 {
            checks(g.checks)
        } else if s.goal_open {
            "click to fold".to_owned()
        } else {
            String::new()
        };
        boxes.push((boxed("goal", &right, lines, bw, t), Some(Click::Goal)));
    }
    let goal_rows: usize = boxes.iter().map(|(b, _)| b.len() + 1).sum();

    // Thinking: the end of the latest, live while Claude writes it; a click shows it whole.
    if let Some((text, live)) = latest_thinking(s) {
        let all = wrap(&[Piece::new(text, t.thinking)], inner, &[], &[]);
        let others: usize = [rows.len(), routes.len(), pace.len(), ctx.len()]
            .iter()
            .filter(|n| **n > 0)
            .map(|n| n + 3)
            .sum::<usize>()
            + goal_rows;
        let cap = if s.thinking_open {
            h.saturating_sub(others + 3).max(4)
        } else {
            6
        };
        let mut shown: Vec<Line<'static>> = all[all.len().saturating_sub(cap)..].to_vec();
        if all.len() > cap {
            shown.insert(
                0,
                Line::from(Span::styled(
                    format!("… {} lines above", all.len() - cap + 1),
                    t.base.dim,
                )),
            );
            shown.remove(1);
        }
        let right = if live {
            "live"
        } else if s.thinking_open {
            "click to fold"
        } else if all.len() > cap {
            "click to open"
        } else {
            ""
        };
        boxes.push((
            boxed("thinking", right, shown, bw, t),
            Some(Click::Thinking),
        ));
    }

    // Each box only when it fits whole; the plan gives up rows first.
    let fixed: usize = boxes.iter().map(|(b, _)| b.len() + 1).sum::<usize>()
        + [routes.len(), pace.len(), ctx.len()]
            .iter()
            .filter(|n| **n > 0)
            .map(|n| n + 3)
            .sum::<usize>();
    let plan_rows = h.saturating_sub(fixed + 3).max(1).min(rows.len());
    if plan_rows < rows.len() {
        let more = rows.len() - plan_rows + 1;
        rows.truncate(plan_rows.saturating_sub(1));
        rows.push(Line::from(Span::styled(
            format!("… {more} more"),
            t.base.dim,
        )));
    }
    if !rows.is_empty() {
        boxes.push((boxed("plan", &plan_right, rows, bw, t), None));
    }
    if !routes.is_empty() {
        boxes.push((boxed("routes", "session", routes, bw, t), None));
    }
    if !pace.is_empty() {
        boxes.push((boxed("pace", "local", pace, bw, t), None));
    }
    if !ctx.is_empty() {
        boxes.push((
            boxed("context", &ctx_right, ctx, bw, t),
            Some(Click::Context),
        ));
    }

    let mut out = Vec::new();
    let mut hits = Vec::new();
    for (b, click) in boxes {
        if out.len() + b.len() > h {
            break;
        }
        if let Some(c) = click {
            hits.extend((out.len()..out.len() + b.len()).map(|l| (l, c.clone())));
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
    let out = out
        .into_iter()
        .map(|l| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(l.spans);
            Line::from(spans)
        })
        .collect();
    (out, hits)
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
    if s.transcript.turns().next().is_some() {
        right.push(crate::transcript::duration(s.now_ms));
        if !s.status.subscription {
            right.push(format!("${:.2}", s.status.cost_usd));
        }
    }
    let right = right.join(" · ");
    let lw: usize = left.iter().map(|x| width(&x.content)).sum();
    let right = truncate(&right, w.saturating_sub(lw + 2));
    left.push(Span::raw(" ".repeat(w.saturating_sub(lw + width(&right)))));
    left.push(Span::styled(right, t.base.dim));
    Line::from(left)
}

/// What opens under the input: a picker, or the `/` menu.
fn below_lines(s: &ChatState, w: usize, max: usize) -> (Vec<Line<'static>>, Vec<(usize, Click)>) {
    let (lines, rows) = below_inner(s, w, max);
    let hits = rows
        .into_iter()
        .enumerate()
        .filter_map(|(line, k)| k.map(|k| (line, Click::Menu(k))))
        .collect();
    (lines, hits)
}

/// [`below_lines`], with the item index each line shows (for clicks).
fn below_inner(s: &ChatState, w: usize, max: usize) -> (Vec<Line<'static>>, Vec<Option<usize>>) {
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
        let mut idx = vec![None];
        if vis.is_empty() {
            out.push(Line::from(Span::styled("  no match", theme.base.dim)));
            return (out, vec![None, None]);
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
            idx.push(Some(k));
        }
        return (out, idx);
    }
    if let Some(q) = &s.search {
        let count = if q.query.is_empty() {
            String::new()
        } else if q.hits.is_empty() {
            "  no match".to_owned()
        } else {
            format!("  {}/{}", q.current + 1, q.hits.len())
        };
        return (
            vec![Line::from(vec![
                Span::styled(" find ", theme.heading),
                Span::styled(truncate(&q.query, w / 2), theme.user),
                Span::styled(count, theme.base.dim),
                Span::styled(
                    "  · enter older · shift+enter newer · esc close",
                    theme.base.dim,
                ),
            ])],
            vec![None],
        );
    }
    if let Some((_, matches)) = s.mentions() {
        let files = s.files.as_deref().unwrap_or_default();
        if matches.is_empty() {
            return (
                vec![Line::from(Span::styled(
                    "  no matching file",
                    theme.base.dim,
                ))],
                vec![None],
            );
        }
        let sel = s.mention_sel.min(matches.len() - 1);
        let rows = max.min(matches.len());
        let start = sel.saturating_sub(rows.saturating_sub(1));
        let idx = (start..(start + rows).min(matches.len()))
            .map(Some)
            .collect();
        let lines = matches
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
        return (lines, idx);
    }
    let Some((entries, matches)) = s.menu() else {
        return (Vec::new(), Vec::new());
    };
    if matches.is_empty() {
        return (
            vec![Line::from(Span::styled(
                "  no matching command; Enter sends it to Claude Code as typed",
                theme.base.dim,
            ))],
            vec![None],
        );
    }
    let sel = s.menu_sel.min(matches.len() - 1);
    let rows = max.min(matches.len());
    let start = sel.saturating_sub(rows.saturating_sub(1));
    let shown: Vec<usize> = matches.iter().skip(start).take(rows).copied().collect();
    let name_w = shown
        .iter()
        .map(|&i| width(&entries[i].name) + 1)
        .max()
        .unwrap_or(0)
        .min(w / 4);
    let hint_w = shown
        .iter()
        .map(|&i| width(&entries[i].hint))
        .max()
        .unwrap_or(0)
        .min(w / 4);
    let mut lines: Vec<Line<'static>> = shown
        .iter()
        .enumerate()
        .map(|(k, &i)| {
            let e = &entries[i];
            let selected = start + k == sel;
            let name = truncate(&format!("/{}", e.name), name_w);
            let pad = " ".repeat(name_w.saturating_sub(width(&name)) + 2);
            let hint = truncate(&e.hint, hint_w);
            let hint_pad =
                " ".repeat(hint_w.saturating_sub(width(&hint)) + usize::from(hint_w > 0) * 2);
            // Turbid's own commands are the default; anything else says where it comes from.
            let tag = if e.tag.is_empty() || e.tag == "turbid" {
                String::new()
            } else {
                format!("  {}", e.tag)
            };
            let room = w.saturating_sub(name_w + hint_w + 8 + width(&tag));
            Line::from(vec![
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
                Span::styled(hint, theme.base.local),
                Span::raw(hint_pad),
                Span::styled(
                    truncate(&e.description, room),
                    if selected {
                        theme.base.text
                    } else {
                        theme.base.dim
                    },
                ),
                Span::styled(tag, theme.base.claude),
            ])
        })
        .collect();
    let mut idx: Vec<Option<usize>> = (start..start + lines.len()).map(Some).collect();
    if matches.len() > rows {
        lines.push(Line::from(Span::styled(
            format!(
                "  {}–{} of {} · ↑↓ more",
                start + 1,
                start + rows,
                matches.len()
            ),
            theme.base.dim,
        )));
        idx.push(None);
    }
    (lines, idx)
}

fn placeholder(s: &ChatState) -> String {
    if !s.drafts.is_empty() {
        return "Type the next message · ↑ to edit the queued one".to_owned();
    }
    match &s.status.engine {
        EngineState::Preparing | EngineState::Booting if !s.attached || s.queue.is_empty() => {
            "Type now; it is sent as soon as Claude Code is ready".to_owned()
        }
        _ if s.busy => "Type the next message".to_owned(),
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

/// A line of the panel and what clicking it does: `(line, x from, x to, click)`.
type RowHit = (usize, u16, u16, Click);

fn prompt_lines(
    s: &ChatState,
    p: &Prompt,
    w: usize,
    max_h: usize,
) -> (Vec<Line<'static>>, Vec<RowHit>) {
    if let Some(a) = &p.picker {
        let (lines, hits) = ask_lines(s, a, w, max_h);
        return fit_picker(lines, hits, a, max_h);
    }
    let t = &s.theme;
    let mut hits: Vec<RowHit> = Vec::new();
    let name = p
        .ask
        .display_name
        .clone()
        .unwrap_or_else(|| p.ask.tool_name.clone());
    let change = Change::from_tool(&p.ask.tool_name, &p.ask.input);
    let title = format!(
        "─ {} ",
        if p.is_plan() {
            "Ready to code?"
        } else if change.is_some() {
            "Edit file"
        } else if crate::transcript::is_shell(&p.ask.tool_name) {
            "Run a command"
        } else {
            "Permission"
        }
    );
    let mut out = vec![Line::from(vec![
        Span::styled(title.clone(), t.base.warn),
        Span::styled("─".repeat(w.saturating_sub(width(&title))), t.base.warn),
    ])];
    let bash = crate::transcript::is_shell(&p.ask.tool_name);
    let cmd = p
        .ask
        .input
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // What the call is for: Claude's own description of it, when it gave one.
    let purpose = p
        .ask
        .input
        .get("description")
        .and_then(Value::as_str)
        .filter(|d| !d.trim().is_empty())
        .map(str::to_owned);
    if p.is_plan() {
        out.push(Line::from(Span::styled(
            " Here is Claude's plan:",
            t.base.text,
        )));
    } else if bash {
        let mut head = vec![
            Span::raw(" "),
            Span::styled(
                purpose
                    .clone()
                    .unwrap_or_else(|| "Claude wants to run a command".to_owned()),
                t.base.bright,
            ),
        ];
        let risk = turbid_core::command_risk::assess_tool(
            &p.ask.tool_name,
            &cmd,
            (!s.status.cwd.is_empty()).then(|| std::path::Path::new(&s.status.cwd)),
        );
        use turbid_core::command_risk::RiskLevel;
        let badge = match risk.level {
            RiskLevel::Safe => None,
            RiskLevel::Caution => Some((format!(" ⚠ {} ", risk.category), t.base.warn)),
            RiskLevel::Destructive => Some((format!(" ✖ {} ", risk.category), t.base.fail)),
        };
        if let Some((b, st)) = badge {
            head.push(Span::raw("  "));
            head.push(Span::styled(
                b,
                st.add_modifier(ratatui::style::Modifier::REVERSED),
            ));
        }
        out.push(Line::from(head));
    } else {
        let arg = tool_arg(&p.ask.tool_name, &p.ask.input);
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
    let arg = tool_arg(&p.ask.tool_name, &p.ask.input);
    if let Some(d) = &p.ask.description
        && !d.is_empty()
        && *d != arg
        && Some(d) != purpose.as_ref()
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
    if let Some(change) = change {
        body.extend(
            diff::render(&change, w.saturating_sub(2), t, room.saturating_sub(1))
                .into_iter()
                .map(|l| {
                    let mut spans = vec![Span::raw(" ")];
                    spans.extend(l.spans);
                    Line::from(spans)
                }),
        );
    } else if bash {
        // One step of the command per line, so its end (often what matters) shows.
        for (i, step) in crate::transcript::command_steps(&cmd)
            .into_iter()
            .enumerate()
        {
            let lead = if i == 0 { "   $ " } else { "     " };
            body.extend(wrap(
                &[Piece::new(step, t.code)],
                w.saturating_sub(2),
                &[Span::styled(lead, t.base.dim)],
                &[Span::raw("       ")],
            ));
        }
    } else if let Some(plan) = p.ask.input.get("plan").and_then(Value::as_str) {
        body.extend(crate::markdown::render(
            plan,
            w.saturating_sub(2),
            t,
            &[Span::raw("   ")],
            &[Span::raw("   ")],
        ));
    } else {
        for (k, v) in crate::transcript::input_fields(&p.ask.input) {
            body.extend(wrap(
                &[
                    Piece::new(format!("{k}: "), t.base.dim),
                    Piece::new(v, t.base.text),
                ],
                w.saturating_sub(2),
                &[Span::raw("   ")],
                &[Span::raw("     ")],
            ));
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
        hits.push((
            out.len(),
            0,
            u16::try_from(w).unwrap_or(u16::MAX),
            Click::Choice(i),
        ));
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
    (out, hits)
}

/// The `AskUserQuestion` picker: tabs, the question, its options with their descriptions,
/// and "Other"; or, on the last tab, the answers to send.
/// The picker cut to `max_h` rows on a short terminal, so the input and the status bar keep
/// their place: the title and tabs stay, and the rest scrolls to keep the cursor in view.
fn fit_picker(
    lines: Vec<Line<'static>>,
    hits: Vec<RowHit>,
    a: &crate::ask::Ask,
    max_h: usize,
) -> (Vec<Line<'static>>, Vec<RowHit>) {
    if lines.len() <= max_h || max_h == 0 {
        return (lines, hits);
    }
    let keep = if a.tabs() > 1 { 2 } else { 1 }.min(max_h);
    let room = max_h - keep;
    let row = if a.on_submit() { 0 } else { a.cursor[a.tab] };
    let at = hits
        .iter()
        .find(|h| h.3 == Click::AskRow(row))
        .map_or(lines.len() - 1, |h| h.0);
    // The window over the scrolling part: ends at the cursor's row when it would not show.
    let start = if room == 0 {
        lines.len()
    } else {
        (at + 1)
            .saturating_sub(room)
            .max(keep)
            .min(lines.len() - room)
    };
    let mut out: Vec<Line<'static>> = lines[..keep].to_vec();
    out.extend(
        lines[start..(start + room).min(lines.len())]
            .iter()
            .cloned(),
    );
    let hits = hits
        .into_iter()
        .filter_map(|(r, x0, x1, c)| {
            if r < keep {
                Some((r, x0, x1, c))
            } else if r >= start && r < start + room {
                Some((r - start + keep, x0, x1, c))
            } else {
                None
            }
        })
        .collect();
    (out, hits)
}

fn ask_lines(
    s: &ChatState,
    a: &crate::ask::Ask,
    w: usize,
    max_h: usize,
) -> (Vec<Line<'static>>, Vec<RowHit>) {
    use ratatui::style::Modifier;
    let t = &s.theme;
    let mut hits: Vec<RowHit> = Vec::new();
    let title = "─ Claude has a question ";
    let mut out = vec![Line::from(vec![
        Span::styled(title, t.base.warn.add_modifier(Modifier::BOLD)),
        Span::styled("─".repeat(w.saturating_sub(width(title))), t.base.warn),
    ])];
    let n = a.questions.len();
    if a.tabs() > 1 {
        let mut spans = vec![Span::raw(" ")];
        let mut x = 1usize;
        for i in 0..a.tabs() {
            let label = if i < n {
                let mark = if a.answered(i) { "✓" } else { "○" };
                let h = if a.questions[i].header.is_empty() {
                    format!("Question {}", i + 1)
                } else {
                    a.questions[i].header.clone()
                };
                format!(" {mark} {h} ")
            } else {
                " Submit ".to_owned()
            };
            let st = if i == a.tab {
                t.base.tab_active
            } else if i < n && a.answered(i) {
                t.base.ok
            } else {
                t.base.dim
            };
            let lw = width(&label);
            hits.push((
                out.len(),
                u16::try_from(x).unwrap_or(0),
                u16::try_from(x + lw).unwrap_or(0),
                Click::AskTab(i),
            ));
            spans.push(Span::styled(label, st));
            spans.push(Span::raw(" "));
            x += lw + 1;
        }
        out.push(Line::from(spans));
    }
    out.push(Line::default());
    if a.on_submit() {
        out.push(Line::from(Span::styled(
            " Review your answers",
            t.base.bright,
        )));
        out.push(Line::default());
        for i in 0..n {
            let ans = a.shown_answer(i);
            out.extend(wrap(
                &[
                    Piece::new(format!("{} ", a.questions[i].question), t.base.text),
                    Piece::new(
                        if ans.is_empty() {
                            "(not answered)".to_owned()
                        } else {
                            format!("→ {ans}")
                        },
                        if ans.is_empty() {
                            t.base.warn
                        } else {
                            t.base.ok
                        },
                    ),
                ],
                w.saturating_sub(2),
                &[Span::styled("  • ", t.base.dim)],
                &[Span::raw("    ")],
            ));
        }
        out.push(Line::default());
        hits.push((
            out.len(),
            0,
            u16::try_from(w).unwrap_or(u16::MAX),
            Click::AskRow(0),
        ));
        out.push(Line::from(vec![
            Span::styled(" ❯ ", t.base.warn),
            Span::styled(
                if a.all_answered() {
                    "Submit answers"
                } else {
                    "Answer the rest first"
                },
                t.base.bright,
            ),
        ]));
        return (out, hits);
    }
    let q = &a.questions[a.tab];
    out.extend(wrap(
        &[Piece::new(q.question.clone(), t.base.bright)],
        w.saturating_sub(2),
        &[Span::raw(" ")],
        &[Span::raw(" ")],
    ));
    if q.multi {
        out.push(Line::from(Span::styled(
            " Pick any (space), then enter",
            t.base.dim,
        )));
    }
    out.push(Line::default());
    let cursor = a.cursor[a.tab];
    // Descriptions go when the panel would not fit them.
    let full: usize = q
        .options
        .iter()
        .map(|o| 1 + usize::from(!o.description.is_empty()))
        .sum::<usize>()
        + 1;
    let room = max_h.saturating_sub(out.len());
    let describe = full <= room;
    for (i, o) in q.options.iter().enumerate() {
        let here = i == cursor;
        let picked = a.picked[a.tab].contains(&i);
        let mark = if q.multi {
            if picked { "[✓] " } else { "[ ] " }
        } else if picked {
            "✓ "
        } else {
            ""
        };
        let label_style = if here {
            t.base.bright
        } else if picked {
            t.base.ok
        } else {
            t.base.text
        };
        let first = out.len();
        let mut spans = vec![
            Span::styled(if here { " ❯ " } else { "   " }, t.base.warn),
            Span::styled(format!("{}. ", i + 1), t.base.dim),
            Span::styled(mark.to_owned(), t.base.ok),
            Span::styled(o.short().to_owned(), label_style),
        ];
        if o.recommended() {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                " recommended ",
                t.base.ok.add_modifier(Modifier::REVERSED),
            ));
        }
        out.push(Line::from(spans));
        if describe && !o.description.is_empty() {
            out.extend(wrap(
                &[Piece::new(o.description.clone(), t.base.dim)],
                w.saturating_sub(2),
                &[Span::raw("      ")],
                &[Span::raw("      ")],
            ));
        }
        hits.push((
            first,
            0,
            u16::try_from(w).unwrap_or(u16::MAX),
            Click::AskRow(i),
        ));
        for line in first + 1..out.len() {
            hits.push((
                line,
                0,
                u16::try_from(w).unwrap_or(u16::MAX),
                Click::AskRow(i),
            ));
        }
    }
    let other = q.options.len();
    let here = cursor == other;
    let text = &a.other[a.tab];
    let mut spans = vec![
        Span::styled(if here { " ❯ " } else { "   " }, t.base.warn),
        Span::styled(format!("{}. ", other + 1), t.base.dim),
    ];
    if a.typing && here {
        spans.push(Span::styled("Other: ", t.base.bright));
        spans.push(Span::styled(text.clone(), t.base.text));
        spans.push(Span::styled("▏", t.base.warn));
    } else if text.trim().is_empty() {
        spans.push(Span::styled(
            "Other (type your own answer)",
            if here { t.base.bright } else { t.base.dim },
        ));
    } else {
        spans.push(Span::styled(format!("Other: {text}"), t.base.ok));
    }
    hits.push((
        out.len(),
        0,
        u16::try_from(w).unwrap_or(u16::MAX),
        Click::AskRow(other),
    ));
    out.push(Line::from(spans));
    (out, hits)
}

/// The key hints that fit in `room` columns, whole, joined by two spaces.
fn fit_hints(parts: &[String], room: usize) -> String {
    let mut out = String::new();
    for p in parts {
        let next = if out.is_empty() {
            p.clone()
        } else {
            format!("{out}  {p}")
        };
        if width(&next) > room {
            break;
        }
        out = next;
    }
    out
}

/// `1 check`, `3 checks`.
fn checks(n: u64) -> String {
    format!("{n} check{}", if n == 1 { "" } else { "s" })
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

/// The model's context window: only what Claude Code itself reported for this session
/// (`get_context_usage`, the numbers of its `/context`). Never a guess from the model's name.
fn context_window(s: &ChatState) -> Option<u64> {
    if crate::state::maybe_local(&s.status.route) {
        None
    } else {
        s.status
            .context_usage
            .as_ref()
            .map(|u| u.max)
            .filter(|m| *m > 0)
    }
}

/// `/diff` or `/stats`, over the whole screen.
fn draw_panel(f: &mut Frame<'_>, s: &ChatState, p: &crate::panels::Panel) {
    use crate::panels::Panel;
    let area = f.area();
    f.render_widget(Clear, area);
    let t = &s.theme;
    let h = usize::from(area.height);
    let w = usize::from(area.width);
    let dim = t.base.dim;
    match p {
        Panel::Diff(d) => {
            let head = format!(
                " /diff · {} file{} against HEAD · ↑↓ file · PgUp/PgDn scroll · esc close",
                d.files.len(),
                if d.files.len() == 1 { "" } else { "s" }
            );
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(truncate(&head, w), dim))),
                Rect::new(area.x, area.y, area.width, 1),
            );
            let list_w = (w / 3).clamp(16, 48).min(w);
            let rows = h.saturating_sub(1);
            // The list scrolls to keep the selection in view.
            let first = d.sel.saturating_sub(rows.saturating_sub(1));
            let list: Vec<Line<'static>> = d
                .files
                .iter()
                .enumerate()
                .skip(first)
                .take(rows)
                .map(|(i, fd)| {
                    let stat = match &fd.note {
                        Some(n) => format!(" {n}"),
                        None => format!(" +{} −{}", fd.added, fd.removed),
                    };
                    let name_w = list_w.saturating_sub(width(&stat) + 1);
                    let mut style = Style::default();
                    if i == d.sel {
                        style = style.add_modifier(ratatui::style::Modifier::REVERSED);
                    }
                    Line::from(vec![
                        Span::styled(format!(" {:<name_w$}", truncate(&fd.path, name_w)), style),
                        Span::styled(stat, dim),
                    ])
                })
                .collect();
            let list_w16 = u16::try_from(list_w).unwrap_or(area.width);
            f.render_widget(
                Paragraph::new(list),
                Rect::new(area.x, area.y + 1, list_w16, area.height.saturating_sub(1)),
            );
            let right_w = w.saturating_sub(list_w + 1);
            let right: Vec<Line<'static>> = match d.files.get(d.sel) {
                Some(fd) => match &fd.change {
                    Some(c) => crate::diff::render(c, right_w, t, usize::MAX)
                        .into_iter()
                        .skip(d.scroll)
                        .take(rows)
                        .collect(),
                    None => vec![Line::from(Span::styled(
                        format!("{}: {}", fd.path, fd.note.clone().unwrap_or_default()),
                        dim,
                    ))],
                },
                None => Vec::new(),
            };
            f.render_widget(
                Paragraph::new(right),
                Rect::new(
                    area.x + list_w16 + 1,
                    area.y + 1,
                    u16::try_from(right_w).unwrap_or(0),
                    area.height.saturating_sub(1),
                ),
            );
        }
        Panel::Stats(v) => {
            let mut lines: Vec<Line<'static>> = vec![
                Line::from(Span::styled(
                    " /stats · last 14 days · ↑↓ scroll · esc close",
                    dim,
                )),
                Line::default(),
                Line::from(Span::styled(
                    format!(
                        " {:<6} {:>9} {:>9} {:>9} {:>9} {:>8}  {}",
                        "day",
                        "claude in",
                        "out",
                        "local req",
                        "tokens",
                        "saved",
                        "claude ▮ local ▮"
                    ),
                    t.heading,
                )),
            ];
            let (mut ci, mut co, mut lr, mut lt, mut saved) = (0, 0, 0, 0, 0.0);
            let bar_w = w.saturating_sub(66).clamp(4, 30);
            for d in &v.days {
                let claude = d.claude_in + d.claude_out;
                let (req, tok, usd) = d.local.as_ref().map_or((None, None, None), |l| {
                    (
                        Some(l.local_requests),
                        Some(l.local_tokens),
                        Some(l.cost_avoided_usd),
                    )
                });
                ci += d.claude_in;
                co += d.claude_out;
                lr += req.unwrap_or(0);
                lt += tok.unwrap_or(0);
                saved += usd.unwrap_or(0.0);
                let total = claude + tok.unwrap_or(0);
                let cl = claude
                    .saturating_mul(bar_w as u64)
                    .checked_div(total)
                    .map_or(0, |c| usize::try_from(c).unwrap_or(0));
                let lo = if total == 0 { 0 } else { bar_w - cl };
                let dash = |o: Option<String>| o.unwrap_or_else(|| "—".to_owned());
                lines.push(Line::from(vec![
                    Span::raw(format!(
                        " {:<6} {:>9} {:>9} {:>9} {:>9} {:>8}  ",
                        d.label,
                        tokens(d.claude_in),
                        tokens(d.claude_out),
                        dash(req.map(|r| r.to_string())),
                        dash(tok.map(tokens)),
                        dash(usd.map(|u| format!("${u:.2}"))),
                    )),
                    Span::styled("▮".repeat(cl), t.base.warn),
                    Span::styled("▮".repeat(lo), t.base.local),
                ]));
            }
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                format!(
                    " {:<6} {:>9} {:>9} {:>9} {:>9} {:>8}",
                    "total",
                    tokens(ci),
                    tokens(co),
                    lr,
                    tokens(lt),
                    format!("${saved:.2}")
                ),
                t.heading,
            )));
            lines.push(Line::default());
            if let Some(g) = &v.gates {
                lines.push(Line::raw(format!(" {g}")));
                lines.push(Line::default());
            }
            for l in crate::markdown::render(&v.note, w.saturating_sub(2).max(10), t, &[], &[]) {
                lines.push(l.patch_style(dim));
            }
            let lines: Vec<Line<'static>> = lines.into_iter().skip(v.scroll).take(h).collect();
            f.render_widget(Paragraph::new(lines), area);
        }
    }
}

/// `/btw`: a box over the lower half of the conversation, closed with Esc.
fn draw_btw(f: &mut Frame<'_>, s: &ChatState, b: &crate::state::Btw) {
    let area = f.area();
    if area.width < 20 || area.height < 8 {
        return;
    }
    let t = &s.theme;
    let w = area.width.saturating_sub(4).min(100);
    let inner = usize::from(w.saturating_sub(4));
    let mut body: Vec<Line<'static>> = vec![
        Line::from(Span::styled(
            truncate(&format!("btw: {}", b.question), inner),
            t.base.dim,
        )),
        Line::default(),
    ];
    match &b.answer {
        None => body.push(Line::from(Span::styled(
            "the local model is thinking…",
            t.base.dim,
        ))),
        Some(Ok(text)) => body.extend(crate::markdown::render(text, inner, t, &[], &[])),
        Some(Err(e)) => body.push(Line::from(Span::styled(e.clone(), t.base.warn))),
    }
    let max_h = area.height / 2;
    let h = u16::try_from(body.len() + 3)
        .unwrap_or(u16::MAX)
        .min(max_h)
        .max(5);
    // Above the input and the status bar.
    let y = area.height.saturating_sub(h + 4);
    let r = Rect::new(area.x + (area.width - w) / 2, y, w, h);
    let rows = usize::from(h.saturating_sub(3));
    let mut lines: Vec<Line<'static>> = body.into_iter().take(rows).collect();
    lines.push(Line::from(Span::styled("esc closes", t.base.dim)));
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines).block(
            ratatui::widgets::Block::bordered()
                .border_style(t.base.local)
                .title(" btw · local model "),
        ),
        r,
    );
}

/// A status bar span and what a click on it does.
type StatusSpan = (Span<'static>, Option<Click>);

/// Blocks: `[ CLAUDE ][ model ][ mode ][ ctx ━━━━── 38% ]`, the engine's state, then hints.
fn status_line(s: &ChatState, w: usize) -> (Line<'static>, Vec<(u16, u16, Click)>) {
    let t = &s.theme;
    let route = route_style(s);
    let local = crate::state::maybe_local(&s.status.route);
    // Each item's spans, with what a click on a span does; drawn in `status_items` order.
    let mut items: Vec<(&str, Vec<StatusSpan>)> = Vec::new();
    items.push((
        "route",
        vec![(
            Span::styled(
                format!(
                    " {} ",
                    s.status.route.replace("local:", "local ").to_uppercase()
                ),
                t.side_badge(local),
            ),
            Some(Click::Route),
        )],
    ));
    // On a local route Claude Code (and the proxy, which puts the requested name back) still
    // says a Claude model; the route badge already names the backend.
    if !s.status.model.is_empty() && !(local && s.status.model.starts_with("claude")) {
        items.push((
            "model",
            vec![(
                Span::styled(format!(" {} ", s.status.model), t.seg_model),
                Some(Click::Model),
            )],
        ));
    }
    let (mode, mode_style) = match s.status.permission_mode.as_str() {
        "acceptEdits" => ("⏵⏵ accept edits", t.seg_mode.patch(t.base.warn)),
        "plan" => ("⏸ plan", t.seg_mode.patch(t.base.local)),
        "auto" => ("⏵⏵ auto", t.seg_mode.patch(t.base.warn)),
        "bypassPermissions" => ("⏵⏵ bypass", t.seg_mode.patch(t.base.fail)),
        _ => ("default", t.seg_mode),
    };
    if mode != "default" {
        items.push((
            "mode",
            vec![(
                Span::styled(format!(" {mode} "), mode_style),
                Some(Click::Mode),
            )],
        ));
    }
    if let Some(g) = &s.status.goal {
        let (text, style) = if g.paused {
            (" ⏸ goal paused ".to_owned(), t.seg_mode.patch(t.base.warn))
        } else if g.checks > 0 {
            (
                format!(" ◎ goal · {} ", checks(g.checks)),
                t.seg_mode.patch(t.base.ok),
            )
        } else {
            (" ◎ goal ".to_owned(), t.seg_mode.patch(t.base.ok))
        };
        items.push(("goal", vec![(Span::styled(text, style), Some(Click::Goal))]));
    }
    if let Some(r) = &s.repeat {
        items.push((
            "loop",
            vec![(
                Span::styled(
                    format!(" ↻ loop {} ", crate::state::span(r.every_ms)),
                    t.seg_mode.patch(t.base.ok),
                ),
                Some(Click::Loop),
            )],
        ));
    }
    // Narrow: the hints matter more than the meter.
    if w >= 100 {
        match context_window(s) {
            Some(win) => {
                let used = s
                    .status
                    .context_usage
                    .as_ref()
                    .map_or(s.status.context_tokens, |u| {
                        u.total.max(s.status.context_tokens)
                    });
                let pct = (used.saturating_mul(100) / win).min(100);
                let cells = 10usize;
                let full = usize::try_from(pct).unwrap_or(0) * cells / 100;
                let c = Some(Click::Context);
                items.push((
                    "context",
                    vec![
                        (Span::styled(" ctx ", t.seg_ctx), c.clone()),
                        (
                            Span::styled("━".repeat(full), t.seg_ctx.patch(route)),
                            c.clone(),
                        ),
                        (
                            Span::styled(meter_empty(t).repeat(cells - full), t.meter_empty),
                            c.clone(),
                        ),
                        (
                            Span::styled(format!(" {pct}% of {} ", tokens(win)), t.seg_ctx),
                            c,
                        ),
                    ],
                ));
            }
            // Until Claude Code says how big the window is, only the count.
            None if s.status.context_tokens > 0 => {
                items.push((
                    "context",
                    vec![(
                        Span::styled(
                            format!(" ctx {} ", tokens(s.status.context_tokens)),
                            t.seg_ctx,
                        ),
                        Some(Click::Context),
                    )],
                ));
            }
            None => {}
        }
    }
    if let Some(u) = &s.status.usage {
        match u.status.as_str() {
            "rejected" => {
                let when = u.resets_at_ms.map_or_else(String::new, |at| {
                    format!(
                        " · resets in {}",
                        crate::state::until(at.saturating_sub(s.now_ms))
                    )
                });
                items.push((
                    "usage",
                    vec![(Span::styled(format!(" limit{when} "), t.base.fail), None)],
                ));
            }
            "allowed_warning" => {
                let pct = u
                    .utilization
                    .map_or_else(String::new, |f| format!(" {:.0}%", f * 100.0));
                items.push((
                    "usage",
                    vec![(Span::styled(format!(" usage{pct} "), t.base.warn), None)],
                ));
            }
            _ => {}
        }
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
        EngineState::Ready if !s.prompts.is_empty() => {
            Some(("waiting for you".to_owned(), t.base.warn))
        }
        EngineState::Ready if s.busy && !s.work_shown => {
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
        items.push((
            "activity",
            vec![(Span::raw(" "), None), (Span::styled(text, st), None)],
        ));
    }
    // What a click on each left block does, by its index in `left`.
    let mut tags: Vec<(usize, Click)> = Vec::new();
    let mut left: Vec<Span<'static>> = Vec::new();
    for name in &s.status_items {
        if let Some((_, spans)) = items.iter_mut().find(|(n, _)| n == name) {
            for (sp, click) in std::mem::take(spans) {
                if let Some(c) = click {
                    tags.push((left.len(), c));
                }
                left.push(sp);
            }
        }
    }
    let flash = s
        .flash
        .as_ref()
        .filter(|(_, until)| s.now_ms < *until)
        .map(|(t, _)| t.clone());
    // The default key hints, dropped whole from the end when the row is short.
    let mut parts: Vec<String> = Vec::new();
    let hint = if let Some(f) = flash {
        f
    } else if s.quit_armed() {
        "ctrl+c again to quit".to_owned()
    } else if s.prompts.front().is_some_and(|p| p.picker.is_some()) {
        "↑↓ move · enter pick · ←→ questions · esc dismiss".to_owned()
    } else if !s.prompts.is_empty() {
        "enter to choose · esc to deny".to_owned()
    } else if s.transcript.selected.is_some() {
        "⏎ open/close · alt+↑↓ move · esc done".to_owned()
    } else if s.busy {
        "esc to interrupt".to_owned()
    } else if s.scroll > 0 {
        "pgdn to follow".to_owned()
    } else {
        let k = |a| s.keys.short(a);
        if s.status_items.iter().any(|i| i == "hints") {
            parts = vec![
                format!("{} route", k("route")),
                format!("{} history", k("history")),
                format!("{} find", k("find")),
                format!("{} details", k("details")),
                "alt+↑ tools".to_owned(),
                format!("{} panel", k("panel")),
                format!("{} manage", k("manage")),
            ];
            parts.join("  ")
        } else {
            String::new()
        }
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
    // Only when no list is on screen: not under the working line, no right column.
    let list_on_screen = s.work_list_shown || s.side_at.is_some();
    if open > 0 && !list_on_screen && (!urgent || left_w + width(&todos) + width(&hint) < w) {
        right.push_str(&todos);
    }
    let room = w.saturating_sub(left_w + 1);
    if parts.is_empty() {
        right.push_str(&hint);
    } else {
        right.push_str(&fit_hints(&parts, room.saturating_sub(width(&right))));
    }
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
    let mut segs = Vec::new();
    let mut x = 0usize;
    for (i, sp) in left.iter().enumerate() {
        let sw = width(&sp.content);
        if let Some((_, c)) = tags.iter().find(|(k, _)| *k == i) {
            segs.push((
                u16::try_from(x).unwrap_or(u16::MAX),
                u16::try_from(x + sw).unwrap_or(u16::MAX),
                c.clone(),
            ));
        }
        x += sw;
    }
    (Line::from(left), segs)
}
