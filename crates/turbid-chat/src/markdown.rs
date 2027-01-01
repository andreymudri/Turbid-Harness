//! Markdown to terminal lines: headings, emphasis, inline code, links, lists (nested,
//! ordered, task), block quotes, code fences with syntax colours, tables and rules.

use crate::highlight;
use crate::text::{Piece, truncate, width, wrap};
use pulldown_cmark::{
    Alignment, BrokenLink, CodeBlockKind, CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::cell::RefCell;
use std::collections::HashMap;
use turbid_tui::theme::ChatTheme;
use unicase::UniCase;

/// Render `md` to lines at most `width` columns wide. `first` prefixes the first line, `rest`
/// every other line (the transcript passes its gutter here).
pub fn render(
    md: &str,
    width: usize,
    theme: &ChatTheme,
    first: &[Span<'static>],
    rest: &[Span<'static>],
) -> Vec<Line<'static>> {
    lay_out(Renderer::new(theme, width), md, width, first, rest)
}

/// [`render`] without a gutter, each code block with its copy button (see [`has_copy`]).
pub fn render_answer(md: &str, width: usize, theme: &ChatTheme) -> Vec<Line<'static>> {
    lay_out(Renderer::answer(theme, width), md, width, &[], &[])
}

/// The button at the right end of a code block's first row. No other line ends in a span like
/// it: wrapped text loses its trailing spaces.
pub const COPY: &str = " copy ";

/// Whether `line` is the first row of a code block, with its copy button.
pub fn has_copy(line: &Line<'_>) -> bool {
    line.spans.last().is_some_and(|s| s.content == COPY)
}

/// The code of the `nth` code block of `md` (from 0, in the order drawn), as written and
/// without the newlines at its end, so pasting a command does not run it.
pub fn code_block(md: &str, nth: usize) -> Option<String> {
    let mut code = Parser::new_ext(md, OPTIONS)
        .skip_while({
            let mut seen = 0;
            move |ev| {
                if matches!(ev, Event::Start(Tag::CodeBlock(_))) {
                    seen += 1;
                }
                seen <= nth
            }
        })
        .skip(1)
        .take_while(|ev| !matches!(ev, Event::End(TagEnd::CodeBlock)))
        .peekable();
    code.peek()?;
    let code: String = code
        .filter_map(|ev| match ev {
            Event::Text(t) => Some(t.into_string()),
            _ => None,
        })
        .collect();
    Some(code.trim_end_matches(['\n', '\r']).to_owned())
}

fn lay_out(
    mut r: Renderer<'_>,
    md: &str,
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
) -> Vec<Line<'static>> {
    let gutter = first
        .iter()
        .map(|s| crate::text::width(&s.content))
        .sum::<usize>()
        .max(rest.iter().map(|s| crate::text::width(&s.content)).sum());
    r.width = width.saturating_sub(gutter).max(8);
    for ev in Parser::new_ext(md, OPTIONS) {
        r.event(ev);
    }
    r.flush();
    finish(r.out, first, rest)
}

const OPTIONS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS);

/// Trim the blank lines at the end and put the gutter in front of every line.
fn finish(
    mut out: Vec<Line<'static>>,
    first: &[Span<'static>],
    rest: &[Span<'static>],
) -> Vec<Line<'static>> {
    while out.last().is_some_and(|l: &Line<'_>| l.width() == 0) {
        out.pop();
    }
    if out.is_empty() {
        out.push(Line::default());
    }
    if first.is_empty() && rest.is_empty() {
        return out;
    }
    out.into_iter()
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

/// The laid-out part of a text that is still arriving: the blocks before `done` never change
/// again, so a frame lays out only the text after it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stream {
    width: usize,
    /// Bytes of the text whose blocks are in `lines`.
    done: usize,
    /// The last bytes before `done`, to notice a text that changed instead of growing.
    tail: String,
    /// The lines of `text[..done]`, blank lines at the end kept.
    lines: Vec<Line<'static>>,
    /// Link reference definitions in `text[..done]`, by label as the parser compares them:
    /// the text after `done` is parsed without them, so its references are resolved here.
    defs: HashMap<UniCase<String>, (String, String)>,
    /// References in `text[..done]` no definition matched: a definition arriving later for
    /// one of them changes a kept block, so the cache starts over.
    unmatched: Vec<String>,
    /// `]` in `text[..done]` and the longest definition (URL and title) kept: together they
    /// bound how much the references can expand (see `EXPANSION`).
    brackets: usize,
    longest: usize,
    /// A label was defined twice across `done` (the first wins in the whole text but the
    /// second would in the rest), or references may expand past `EXPANSION`: every frame lays
    /// out the whole text.
    whole: bool,
}

/// pulldown-cmark stops resolving references once they have expanded to more than
/// `max(text length, 100,000)` bytes in one parse. Parsing the rest alone starts that count
/// again, so the cache is only used while no parse can get there: every reference ends in a
/// `]`, and each expands at most to the longest definition.
const EXPANSION: usize = 100_000;

/// One frame of a streaming text: the first `kept` lines of the cache, then `tail`.
#[derive(Debug, Clone, PartialEq)]
pub struct Streamed {
    pub kept: usize,
    pub tail: Vec<Line<'static>>,
    /// The cache started over (new width, or a text that did not just grow).
    pub reset: bool,
}

impl Stream {
    /// The lines kept from earlier frames, in order: they never change until a reset.
    pub fn lines(&self) -> &[Line<'static>] {
        &self.lines
    }
}

/// What `render_answer(md, width, theme)` returns, for a text that only ever grows between
/// calls: top-level blocks that are closed (the parser started another one on a complete line
/// after them) are laid out once and kept in `cache`, so a frame costs the open block, not the
/// whole text. Link reference definitions kept so far resolve the references after them; one
/// arriving for a reference in a kept block lays the text out again once.
pub fn render_stream(cache: &mut Stream, md: &str, width: usize, theme: &ChatTheme) -> Streamed {
    let width = width.max(8);
    let grew = cache.width == width
        && md.len() >= cache.done
        && md.is_char_boundary(cache.done)
        && md[..cache.done].ends_with(cache.tail.as_str());
    if !grew {
        *cache = Stream {
            width,
            ..Stream::default()
        };
    }
    let mut reset = !grew;
    if !cache.whole {
        let rest = &md[cache.done..];
        let defined = Parser::new_ext(rest, OPTIONS);
        let defined = defined.reference_definitions();
        if cache
            .unmatched
            .iter()
            .any(|label| defined.get(label).is_some())
        {
            // A kept block refers to what this defines: lay it all out again.
            reset = true;
            *cache = Stream {
                width,
                ..Stream::default()
            };
        } else if defined
            .iter()
            .any(|(label, _)| cache.defs.contains_key(&UniCase::new(label.to_owned())))
        {
            cache.whole = true;
        }
    }
    if cache.whole {
        return Streamed {
            kept: 0,
            tail: render_answer(md, width, theme),
            reset,
        };
    }
    let rest = &md[cache.done..];
    let unmatched: RefCell<Vec<(usize, String)>> = RefCell::new(Vec::new());
    let defs = &cache.defs;
    let resolve = |link: BrokenLink<'_>| -> Option<(CowStr<'_>, CowStr<'_>)> {
        let label = link.reference.to_string();
        match defs.get(&UniCase::new(label.clone())) {
            Some((dest, title)) => Some((dest.clone().into(), title.clone().into())),
            None => {
                unmatched.borrow_mut().push((link.span.start, label));
                None
            }
        }
    };
    let parser = Parser::new_with_broken_link_callback(rest, OPTIONS, Some(resolve));
    let found: Vec<(usize, String, String, String)> = parser
        .reference_definitions()
        .iter()
        .map(|(label, d)| {
            let title = d.title.as_ref().map(|t| t.to_string()).unwrap_or_default();
            (d.span.end, label.to_owned(), d.dest.to_string(), title)
        })
        .collect();
    let longest = found
        .iter()
        .map(|(_, _, dest, title)| dest.len() + title.len())
        .fold(cache.longest, usize::max);
    let brackets = rest.bytes().filter(|&b| b == b']').count();
    if longest > 0 && (cache.brackets + brackets).saturating_mul(longest) >= EXPANSION {
        cache.whole = true;
        return Streamed {
            kept: 0,
            tail: render_answer(md, width, theme),
            reset,
        };
    }
    // A definition after a cut could still change the blocks kept before it (its URL may
    // still be arriving): cut only after every one. And with definitions about (a label
    // defined twice shows once in the parser's map), cut only after a blank line: the lines
    // right after a definition still read as part of its paragraph.
    let defs_end = found.iter().map(|(end, ..)| *end).max().unwrap_or(0);
    // Every top-level block ends in a blank line, so what comes next starts as a text does.
    let mut r = Renderer::answer(theme, width);
    let mut depth = 0usize;
    let mut cut: Option<(usize, usize)> = None;
    for (ev, range) in parser.into_offset_iter() {
        if depth == 0
            && let Event::Start(tag) = &ev
            && r.neutral()
            && let Some(at) = block_line(
                rest,
                range.start,
                matches!(tag, Tag::Table(_)) || rest[range.start..].starts_with('|'),
            )
            && (found.is_empty() || at >= defs_end && blank_line_before(rest, at))
        {
            cut = Some((at, r.out.len()));
        }
        match ev {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        r.event(ev);
    }
    r.flush();
    let mut tail = r.out;
    if let Some((at, n)) = cut {
        for (_, label, dest, title) in found {
            cache.defs.insert(UniCase::new(label), (dest, title));
        }
        cache.longest = longest;
        cache.brackets += rest[..at].bytes().filter(|&b| b == b']').count();
        cache.unmatched.extend(
            unmatched
                .into_inner()
                .into_iter()
                .filter(|(start, _)| *start < at)
                .map(|(_, label)| label),
        );
        cache.lines.extend(tail.drain(..n));
        cache.done += at;
        let from = md[..cache.done]
            .char_indices()
            .rev()
            .nth(31)
            .map_or(0, |(i, _)| i);
        cache.tail = md[from..cache.done].to_owned();
    }
    // The blank lines at the end go, as in `finish`.
    while tail.last().is_some_and(|l| l.width() == 0) {
        tail.pop();
    }
    let mut kept = cache.lines.len();
    if tail.is_empty() {
        while kept > 0 && cache.lines[kept - 1].width() == 0 {
            kept -= 1;
        }
        if kept == 0 {
            tail.push(Line::default());
        }
    }
    Streamed { kept, tail, reset }
}

/// Whether the line before the one starting at byte `at` is blank.
fn blank_line_before(md: &str, at: usize) -> bool {
    md[..at.saturating_sub(1)]
        .rsplit('\n')
        .next()
        .is_some_and(|l| l.trim_matches([' ', '\t', '\r']).is_empty())
}

/// Where a top-level block starting at byte `start` can be cut from what is before it: the
/// start of its line, when only spaces come before it on that line and the line is complete
/// (a line still arriving can turn into another block: `2` into `2. item` of a list above). A
/// table, or any line starting with `|`, also waits for the next line (`|-` may still turn out
/// not to be a delimiter row, and then those lines were the end of the paragraph above).
fn block_line(md: &str, start: usize, table: bool) -> Option<usize> {
    let line = md[..start].rfind('\n')? + 1;
    let indent_only = md[line..start].bytes().all(|b| b == b' ' || b == b'\t');
    let lines_needed = if table { 2 } else { 1 };
    let complete = md[start..].matches('\n').nth(lines_needed - 1).is_some();
    (indent_only && complete).then_some(line)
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
    /// Code blocks get a copy button.
    copy: bool,
}

impl<'t> Renderer<'t> {
    fn new(theme: &'t ChatTheme, width: usize) -> Self {
        Self {
            theme,
            width,
            out: Vec::new(),
            pieces: Vec::new(),
            styles: vec![theme.base.text],
            lists: Vec::new(),
            quote: 0,
            item_marker: None,
            code: None,
            table: None,
            link: None,
            copy: false,
        }
    }

    fn answer(theme: &'t ChatTheme, width: usize) -> Self {
        Self {
            copy: true,
            ..Self::new(theme, width)
        }
    }

    /// Nothing is open or pending: what comes next lays out as if it started a text.
    fn neutral(&self) -> bool {
        self.pieces.is_empty()
            && self.styles.len() == 1
            && self.lists.is_empty()
            && self.quote == 0
            && self.item_marker.is_none()
            && self.code.is_none()
            && self.table.is_none()
            && self.link.is_none()
    }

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
                // H1 and H2 in the accent colour (H1 underlined too), so they stand apart from
                // bold text; deeper levels bold.
                let accent = h.patch(self.theme.base.claude).add_modifier(Modifier::BOLD);
                let h = match level {
                    HeadingLevel::H1 => accent.add_modifier(Modifier::UNDERLINED),
                    HeadingLevel::H2 => accent,
                    _ => h,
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
        if self.copy || !label.is_empty() {
            // The language on the block's own first row, so it reads as part of the block.
            let button = if self.copy { COPY } else { "" };
            let room = inner + 2 - width(button);
            let label = if self.copy {
                truncate(&label, room)
            } else {
                label
            };
            let pad = room.saturating_sub(width(&label));
            let mut row = vec![
                Span::raw(" ".repeat(ind)),
                Span::styled(label, base.patch(self.theme.base.dim)),
                Span::styled(" ".repeat(pad), base),
            ];
            if self.copy {
                row.push(Span::styled(button, base.patch(self.theme.base.key)));
            }
            self.out.push(Line::from(row));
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

    fn plain(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(|l| format!("{l:?}")).collect()
    }

    const PIECES: &[&str] = &[
        "",
        "",
        "",
        "some words here",
        "more *open emphasis",
        "closing* it **bold**",
        "`code` and [link](https://x.y)",
        "- item",
        "  - nested item",
        "* star item",
        "+ plus item",
        "1. one",
        "2. two",
        "2) two",
        "- [ ] task",
        "```",
        "```rust",
        "~~~",
        "````",
        "    indented code",
        "\tindented by tab",
        "> quoted",
        ">",
        "# heading",
        "### deeper",
        "===",
        "---",
        "***",
        "| a | b |",
        "|---|--:|",
        "<div>",
        "</div>",
        "<!-- comment",
        "-->",
        "<pre>",
        "</pre>",
        "  ",
        "   three spaces",
        "[ref]: https://example.com",
        "> [ref]: https://example.com",
        "- [ref]: https://example.com",
        "   [ref]: https://example.com",
        "[ref",
        "label]: https://example.com",
        "see [ref] here",
        "see [ref label] here",
        "see [REF] and [ref  label] and [1]",
        "[1]: https://one.example \"title\"",
        "[1]: https://other.example",
        "- [enter]: submit the form",
        "  [key: string]: number;",
        "|-",
        "|-x",
        "é wide 中文 text",
    ];

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(600))]
        /// Laying out a growing text piece by piece gives the same lines as laying it out
        /// whole, at every step.
        #[test]
        fn a_growing_text_lays_out_as_if_whole(
            picks in proptest::collection::vec(0..PIECES.len(), 1..40),
            cuts in proptest::collection::vec(1usize..40, 1..60),
            width in proptest::sample::select(vec![8usize, 20, 41, 80]),
        ) {
            let theme = ChatTheme::dark();
            let md: String = picks.iter().map(|&i| PIECES[i]).collect::<Vec<_>>().join("\n");
            let mut cache = Stream::default();
            let mut at = 0;
            let mut steps = cuts.into_iter().cycle();
            loop {
                at = (at + steps.next().unwrap_or(1)).min(md.len());
                while !md.is_char_boundary(at) {
                    at += 1;
                }
                let part = &md[..at];
                let f = render_stream(&mut cache, part, width, &theme);
                let mut got = cache.lines()[..f.kept].to_vec();
                got.extend(f.tail);
                let want = render_answer(part, width, &theme);
                proptest::prop_assert_eq!(plain(&got), plain(&want), "text {:?}", part);
                if at == md.len() {
                    break;
                }
            }
        }
    }

    /// A line still arriving is not cut off: `2` alone reads as a paragraph, `2. two` as the
    /// list above it going on.
    #[test]
    fn a_line_still_arriving_is_not_cut_off() {
        let t = ChatTheme::plain();
        let mut cache = Stream::default();
        for md in ["1. one\n\n2", "1. one\n\n2. two\n"] {
            let f = render_stream(&mut cache, md, 40, &t);
            let mut got = cache.lines()[..f.kept].to_vec();
            got.extend(f.tail);
            assert_eq!(text(&got), text(&render_answer(md, 40, &t)), "{md:?}");
        }
    }

    fn frames(md: &[&str], width: usize) {
        let t = ChatTheme::dark();
        let mut cache = Stream::default();
        for part in md {
            let f = render_stream(&mut cache, part, width, &t);
            let mut got = cache.lines()[..f.kept].to_vec();
            got.extend(f.tail);
            assert_eq!(
                plain(&got),
                plain(&render_answer(part, width, &t)),
                "{part:?}"
            );
        }
    }

    /// Definitions the parser takes, wherever they sit, change blocks kept earlier.
    #[test]
    fn a_late_reference_definition_reaches_kept_blocks() {
        let head = "see [ref] here\n\nnext\n\n";
        for def in [
            "> [ref]: https://x.y\n",
            "- [ref]: https://x.y\n",
            "   [ref]: https://x.y\n",
            "[ref\n]: https://x.y\n",
        ] {
            frames(&[head, &format!("{head}{def}")], 40);
        }
        frames(&["\r[x]: /u\na", "\r[x]: /u\na[x]: /u\na"], 8);
        // The URL of a definition after a cut is still arriving.
        let md = "see [ref] here\n>\n[ref]: https://example.com\n";
        let steps: Vec<&str> = (1..=md.len()).map(|i| &md[..i]).collect();
        frames(&steps, 8);
        // A definition whose URL is still arriving is not cut off from what refers to it.
        let md = "see [ref] here\n\n>\n\n[ref]: https://example.com\n\nend\n";
        let steps: Vec<&str> = (1..=md.len()).map(|i| &md[..i]).collect();
        frames(&steps, 8);
        // A label defined twice: the parser's map shows the first only, and the lines after
        // the second still belong to its paragraph.
        let md = "> [ref]: https://x.y\n\nsee [ref]\n\n   [ref]: https://x.y\n2. two\n    more";
        let steps: Vec<&str> = (1..=md.len()).map(|i| &md[..i]).collect();
        frames(&steps, 8);
        // The lines right after a definition still belong to its paragraph.
        let md = "[ref\nlabel]: https://example.com\n    indented code\ns";
        let steps: Vec<&str> = (1..=md.len()).map(|i| &md[..i]).collect();
        frames(&steps, 40);
    }

    /// A code block that looks like a definition (a TypeScript index signature) does not turn
    /// the cache off.
    #[test]
    fn code_that_looks_like_a_definition_keeps_the_cache() {
        let t = ChatTheme::plain();
        let mut cache = Stream::default();
        let md = "```ts\ninterface M {\n  [key: string]: number;\n}\n```\n\nafter\n\nmore\n";
        render_stream(&mut cache, md, 40, &t);
        assert!(!cache.whole && cache.done > 0, "{cache:?}");
    }

    /// Footnote-style definitions ("[1]: url") keep the cache on: the references after them
    /// are resolved from the kept definitions, and a definition still arriving holds the cut.
    #[test]
    fn definitions_keep_the_cache_on() {
        let t = ChatTheme::plain();
        let md = "see [1] here\n\n>\n\n[1]: https://example.com\n\n- [enter]: submit\n\nand [1] again\n\nend\n";
        let mut cache = Stream::default();
        for i in 1..=md.len() {
            let f = render_stream(&mut cache, &md[..i], 8, &t);
            let mut got = cache.lines()[..f.kept].to_vec();
            got.extend(f.tail);
            assert_eq!(
                plain(&got),
                plain(&render_answer(&md[..i], 8, &t)),
                "{:?}",
                &md[..i]
            );
        }
        assert!(
            !cache.whole && cache.done == md.rfind("end").unwrap_or(0),
            "{cache:?}"
        );
    }

    /// References stop resolving past pulldown-cmark's expansion limit in the whole text: the
    /// rest parsed alone must not resolve them either.
    #[test]
    fn references_stop_where_the_whole_text_stops_them() {
        // 1,000 bytes a reference: the 100th uses up the limit, long after the definition and
        // the first references were kept.
        let mut md = format!("[a]: /{}\n\n", "u".repeat(1_000));
        let mut steps = vec![md.clone()];
        for _ in 0..120 {
            md.push_str("![x][a]\n\n");
            steps.push(md.clone());
        }
        md.push_str("end\n");
        steps.push(md);
        let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
        frames(&steps, 80);
    }

    /// A row that may still become a table's delimiter does not cut the paragraph above it.
    #[test]
    fn a_table_waits_for_its_delimiter_row() {
        frames(&["Intro\n| col |\n|-", "Intro\n| col |\n|-x\n"], 40);
        frames(&["=\n|a\n-|", "=\n|a\n-|a"], 8);
        // A row ending in a backslash starts a paragraph, not a table, yet still waits.
        frames(&["para\n|x\\\n|-", "para\n|x\\\n|-x\n"], 40);
    }

    /// A text that changed instead of growing starts over (the app only ever appends, but the
    /// function says so).
    #[test]
    fn a_text_that_changed_starts_over() {
        frames(&["aaaa\n\nbbbb\n\ncc", "zzzz\n\nyyyy\n\ncc dd"], 40);
        frames(&["aaaa\n\nbbbb\n\ncc", "a\u{e9}x6\n\nx\n\ny"], 40);
        // The old cut (byte 6) falls inside a character of the new text.
        frames(&["aaaa\n\nbbbb\n\ncc", "aaaa中x\n\ny\n\nz"], 40);
    }

    #[test]
    fn blocks_that_closed_are_kept() {
        let t = ChatTheme::plain();
        let mut cache = Stream::default();
        let md = "first paragraph\n\n# heading\n\nsecond one\n\nthird";
        render_stream(&mut cache, md, 40, &t);
        // "third" may still grow into another kind of block: it is not kept yet.
        assert_eq!(cache.done, md.rfind("second").unwrap_or(0), "{cache:?}");
    }
}
