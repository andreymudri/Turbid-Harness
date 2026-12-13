//! Markdown to terminal lines: headings, emphasis, inline code, links, lists (nested,
//! ordered, task), block quotes, code fences with syntax colours, tables and rules.

use crate::highlight;
use crate::text::{Piece, truncate, width, wrap};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use turbid_tui::theme::ChatTheme;

/// Render `md` to lines at most `width` columns wide. `first` prefixes the first line, `rest`
/// every other line (the transcript passes its gutter here).
pub fn render(
    md: &str,
    width: usize,
    theme: &ChatTheme,
    first: &[Span<'static>],
    rest: &[Span<'static>],
) -> Vec<Line<'static>> {
    let gutter = first
        .iter()
        .map(|s| crate::text::width(&s.content))
        .sum::<usize>()
        .max(rest.iter().map(|s| crate::text::width(&s.content)).sum());
    let mut r = Renderer {
        theme,
        width: width.saturating_sub(gutter).max(8),
        out: Vec::new(),
        pieces: Vec::new(),
        styles: vec![theme.base.text],
        lists: Vec::new(),
        quote: 0,
        item_marker: None,
        code: None,
        table: None,
        link: None,
    };
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for ev in Parser::new_ext(md, opts) {
        r.event(ev);
    }
    r.flush();
    while r.out.last().is_some_and(|l: &Line<'_>| l.width() == 0) {
        r.out.pop();
    }
    if r.out.is_empty() {
        r.out.push(Line::default());
    }
    // Put the gutter in front of every line.
    r.out
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let mut spans = if i == 0 {
                first.to_vec()
            } else {
                rest.to_vec()
            };
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect()
}

struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Vec<Piece>>>,
    cell: Vec<Piece>,
    row: Vec<Vec<Piece>>,
}

struct Renderer<'t> {
    theme: &'t ChatTheme,
    width: usize,
    out: Vec<Line<'static>>,
    pieces: Vec<Piece>,
    styles: Vec<Style>,
    /// One entry per open list: the next number of an ordered list.
    lists: Vec<Option<u64>>,
    quote: usize,
    item_marker: Option<String>,
    code: Option<(String, String)>,
    table: Option<Table>,
    link: Option<String>,
}

impl Renderer<'_> {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or(self.theme.base.text)
    }

    fn push_style(&mut self, f: impl FnOnce(Style) -> Style) {
        let s = f(self.style());
        self.styles.push(s);
    }

    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    fn indent(&self) -> usize {
        self.lists.len().saturating_sub(1) * 3 + if self.lists.is_empty() { 0 } else { 3 }
    }

    fn prefixes(&mut self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let mut first = Vec::new();
        let mut rest = Vec::new();
        for _ in 0..self.quote {
            first.push(Span::styled("│ ", self.theme.quote));
            rest.push(Span::styled("│ ", self.theme.quote));
        }
        let ind = self.indent();
        match self.item_marker.take() {
            Some(m) => {
                let pad = ind.saturating_sub(width(&m));
                first.push(Span::raw(" ".repeat(pad)));
                first.push(Span::styled(m, self.theme.base.dim));
            }
            None => first.push(Span::raw(" ".repeat(ind))),
        }
        rest.push(Span::raw(" ".repeat(ind)));
        (first, rest)
    }

    fn blank(&mut self) {
        if self.out.last().is_some_and(|l| l.width() > 0) {
            self.out.push(Line::default());
        }
    }

    /// Wrap and emit the pending inline text as one block.
    fn flush(&mut self) {
        if self.pieces.is_empty() {
            return;
        }
        let pieces = std::mem::take(&mut self.pieces);
        let (first, rest) = self.prefixes();
        let lines = wrap(&pieces, self.width, &first, &rest);
        self.out.extend(lines);
    }

    fn text(&mut self, t: &str) {
        if let Some(table) = &mut self.table {
            let st = self.styles.last().copied().unwrap_or_default();
            table.cell.push(Piece::new(t.to_owned(), st));
            return;
        }
        if let Some((_, buf)) = &mut self.code {
            buf.push_str(t);
            return;
        }
        let st = self.style();
        self.pieces.push(Piece::new(t.to_owned(), st));
    }

    fn event(&mut self, ev: Event<'_>) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t),
            Event::Code(t) => {
                let code = self.theme.inline_code;
                if let Some(table) = &mut self.table {
                    table.cell.push(Piece::new(t.to_string(), code));
                } else {
                    self.pieces.push(Piece::new(t.to_string(), code));
                }
            }
            Event::SoftBreak => self.text(" "),
            Event::HardBreak => self.text("\n"),
            Event::Rule => {
                self.flush();
                self.blank();
                let w = self.width.saturating_sub(self.indent()).max(1);
                self.out.push(Line::from(Span::styled(
                    "─".repeat(w),
                    self.theme.base.border,
                )));
                self.out.push(Line::default());
            }
            Event::TaskListMarker(done) => {
                // The checkbox takes the bullet's place.
                self.item_marker = Some(if done { "☑ " } else { "☐ " }.to_owned());
            }
            Event::Html(h) | Event::InlineHtml(h) => self.text(&h),
            Event::FootnoteReference(f) => self.text(&format!("[{f}]")),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                self.flush();
                self.blank();
                let h = self.theme.heading;
                // H1 is underlined, H2 bold, deeper levels bold and dim-free.
                let h = if level == HeadingLevel::H1 {
                    h.add_modifier(Modifier::UNDERLINED)
                } else {
                    h
                };
                self.push_style(|_| h);
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.blank();
                self.quote += 1;
                let q = self.theme.quote;
                self.push_style(|s| s.patch(q).add_modifier(Modifier::ITALIC));
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.blank();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => {
                        l.split([' ', ',']).next().unwrap_or_default().to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::List(start) => {
                self.flush();
                if self.lists.is_empty() {
                    self.blank();
                }
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => match self.lists.len() {
                        1 => "• ".to_owned(),
                        2 => "◦ ".to_owned(),
                        _ => "▪ ".to_owned(),
                    },
                };
                self.item_marker = Some(marker);
            }
            Tag::Emphasis => self.push_style(|s| s.add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.push_style(|s| s.add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.push_style(|s| s.add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                let l = self.theme.link;
                self.push_style(|s| s.patch(l));
                self.link = Some(dest_url.to_string());
            }
            Tag::Image { dest_url, .. } => {
                self.text("[image: ");
                self.text(&dest_url);
                self.text("]");
            }
            Tag::Table(aligns) => {
                self.flush();
                self.blank();
                self.table = Some(Table {
                    aligns,
                    rows: Vec::new(),
                    cell: Vec::new(),
                    row: Vec::new(),
                });
            }
            Tag::TableHead | Tag::TableRow => {}
            Tag::TableCell => {}
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                if self.lists.is_empty() {
                    self.out.push(Line::default());
                }
            }
            TagEnd::Heading(_) => {
                self.flush();
                self.pop_style();
                self.out.push(Line::default());
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
                self.pop_style();
                self.blank();
            }
            TagEnd::CodeBlock => {
                if let Some((lang, code)) = self.code.take() {
                    self.code_block(&lang, &code);
                }
                self.out.push(Line::default());
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.out.push(Line::default());
                }
            }
            TagEnd::Item => self.flush(),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => self.pop_style(),
            TagEnd::Link => {
                self.pop_style();
                if let Some(url) = self.link.take() {
                    let shown: String = self
                        .pieces
                        .iter()
                        .rev()
                        .take(1)
                        .map(|p| p.text.clone())
                        .collect();
                    if !url.is_empty() && shown != url && !url.starts_with('#') {
                        let dim = self.theme.base.dim;
                        if self.table.is_none() {
                            self.pieces.push(Piece::new(format!(" ({url})"), dim));
                        }
                    }
                }
            }
            TagEnd::TableCell => {
                if let Some(t) = &mut self.table {
                    let cell = std::mem::take(&mut t.cell);
                    t.row.push(cell);
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(t) = &mut self.table {
                    let row = std::mem::take(&mut t.row);
                    t.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.render_table(t);
                }
                self.out.push(Line::default());
            }
            _ => {}
        }
    }

    fn code_block(&mut self, lang: &str, code: &str) {
        let ind = self.indent();
        let inner = self.width.saturating_sub(ind + 2).max(4);
        let base = self.theme.code;
        let label = if lang.is_empty() {
            String::new()
        } else {
            format!(" {lang}")
        };
        if !label.is_empty() {
            self.out.push(Line::from(vec![
                Span::raw(" ".repeat(ind)),
                Span::styled(label, self.theme.base.dim),
            ]));
        }
        for pieces in highlight::lines(code.trim_end_matches('\n'), lang, self.theme, base) {
            let first = vec![Span::raw(" ".repeat(ind)), Span::styled("  ", base)];
            let rest = vec![Span::raw(" ".repeat(ind)), Span::styled("  ", base)];
            let mut lines = wrap(&pieces, inner + 2 + ind, &first, &rest);
            // Pad to the block width so the background reads as a block.
            for l in &mut lines {
                let w = l.width();
                let full = ind + inner + 2;
                if w < full {
                    l.spans.push(Span::styled(" ".repeat(full - w), base));
                }
            }
            self.out.extend(lines);
        }
    }

    fn render_table(&mut self, t: Table) {
        let cols = t.rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let cell_text = |c: &Vec<Piece>| c.iter().map(|p| p.text.as_str()).collect::<String>();
        let mut widths = vec![1usize; cols];
        for row in &t.rows {
            for (i, c) in row.iter().enumerate() {
                widths[i] = widths[i].max(width(&cell_text(c)));
            }
        }
        let ind = self.indent();
        let budget = self.width.saturating_sub(ind + 1 + 3 * cols).max(cols);
        // Shrink the widest columns until the table fits.
        while widths.iter().sum::<usize>() > budget {
            let Some((i, _)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
                break;
            };
            if widths[i] <= 3 {
                break;
            }
            widths[i] -= 1;
        }
        let border = self.theme.base.border;
        let rule = |l: &str, m: &str, r: &str| {
            let mut s = String::from(l);
            for (i, w) in widths.iter().enumerate() {
                s.push_str(&"─".repeat(w + 2));
                s.push_str(if i + 1 == widths.len() { r } else { m });
            }
            Line::from(vec![Span::raw(" ".repeat(ind)), Span::styled(s, border)])
        };
        self.out.push(rule("┌", "┬", "┐"));
        for (ri, row) in t.rows.iter().enumerate() {
            let mut spans = vec![Span::raw(" ".repeat(ind)), Span::styled("│", border)];
            for (i, w) in widths.iter().enumerate() {
                let text = row.get(i).map(cell_text).unwrap_or_default();
                let text = truncate(&text, *w);
                let pad = w.saturating_sub(width(&text));
                let (l, r) = match t.aligns.get(i) {
                    Some(Alignment::Right) => (pad, 0),
                    Some(Alignment::Center) => (pad / 2, pad - pad / 2),
                    _ => (0, pad),
                };
                let style = if ri == 0 {
                    self.theme.heading
                } else {
                    self.theme.base.text
                };
                spans.push(Span::raw(format!(" {}", " ".repeat(l))));
                spans.push(Span::styled(text, style));
                spans.push(Span::raw(format!("{} ", " ".repeat(r))));
                spans.push(Span::styled("│", border));
            }
            self.out.push(Line::from(spans));
            if ri == 0 && t.rows.len() > 1 {
                self.out.push(rule("├", "┼", "┤"));
            }
        }
        self.out.push(rule("└", "┴", "┘"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn paragraphs_lists_and_code() {
        let t = ChatTheme::plain();
        let md = "Hello **world**.\n\n- one\n- two\n  1. nested\n\n```rust\nfn x() {}\n```\n";
        let out = text(&render(md, 40, &t, &[], &[]));
        assert_eq!(out[0], "Hello world.");
        assert!(out.contains(&" • one".to_owned()), "{out:?}");
        assert!(out.iter().any(|l| l.contains("1. nested")), "{out:?}");
        assert!(out.iter().any(|l| l.contains("fn x() {}")), "{out:?}");
    }

    #[test]
    fn every_line_fits_the_width() {
        let t = ChatTheme::dark();
        let md = "# A heading that is long\n\nSome text with a [link](https://example.com/very/long/path) and `code` and more words to wrap.\n\n> quoted text that goes on and on\n\n| a | b |\n|---|--:|\n| long cell content | 2 |\n";
        for w in [20, 40, 80] {
            for l in render(md, w, &t, &[Span::raw("● ")], &[Span::raw("  ")]) {
                assert!(l.width() <= w, "width {w}: {l:?}");
            }
        }
    }
}
