//! Wrapping styled text to a width, by display columns (wide characters count twice).

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar as _;
use unicode_width::UnicodeWidthStr as _;

pub fn width(s: &str) -> usize {
    s.width()
}

/// A run of text in one style, before wrapping.
#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub text: String,
    pub style: Style,
}

impl Piece {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

/// Wrap `pieces` to `width` columns at spaces, breaking words longer than a line. Every line
/// starts with `first` (the first line) or `rest` (the others). Embedded newlines start a new
/// line. Always returns at least one line.
pub fn wrap(
    pieces: &[Piece],
    width: usize,
    first: &[Span<'static>],
    rest: &[Span<'static>],
) -> Vec<Line<'static>> {
    let prefix_w = |p: &[Span<'static>]| p.iter().map(|s| s.content.width()).sum::<usize>();
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<Span<'static>> = first.to_vec();
    let first_w = prefix_w(first);
    let mut cur_w = first_w;
    let mut avail = width.max(prefix_w(first) + 1);
    let rest_w = prefix_w(rest);

    let push_line = |cur: &mut Vec<Span<'static>>,
                     cur_w: &mut usize,
                     avail: &mut usize,
                     lines: &mut Vec<Line<'static>>| {
        trim_end(cur);
        lines.push(Line::from(std::mem::take(cur)));
        cur.extend(rest.iter().cloned());
        *cur_w = rest_w;
        *avail = width.max(rest_w + 1);
    };

    for piece in pieces {
        for (i, segment) in piece.text.split('\n').enumerate() {
            if i > 0 {
                push_line(&mut cur, &mut cur_w, &mut avail, &mut lines);
            }
            // Words keep their trailing spaces so the gaps survive.
            for word in split_keep_spaces(segment) {
                let trimmed = word.trim_end_matches(' ');
                let start = if lines.is_empty() { first_w } else { rest_w };
                if cur_w > start && cur_w + trimmed.width() > avail {
                    push_line(&mut cur, &mut cur_w, &mut avail, &mut lines);
                }
                if cur_w + trimmed.width() <= avail {
                    // Trailing spaces that do not fit are dropped, not wrapped.
                    let fit = if cur_w + word.width() <= avail {
                        word
                    } else {
                        trimmed
                    };
                    append(&mut cur, fit, piece.style);
                    cur_w += fit.width();
                    continue;
                }
                // A word longer than a whole line: break it by characters.
                for ch in trimmed.chars() {
                    let cw = ch.width().unwrap_or(0);
                    let start = if lines.is_empty() { first_w } else { rest_w };
                    if cur_w > start && cur_w + cw > avail {
                        push_line(&mut cur, &mut cur_w, &mut avail, &mut lines);
                    }
                    let mut b = [0u8; 4];
                    append(&mut cur, ch.encode_utf8(&mut b), piece.style);
                    cur_w += cw;
                }
                if word.len() > trimmed.len() && cur_w < avail {
                    append(&mut cur, " ", piece.style);
                    cur_w += 1;
                }
            }
        }
    }
    lines.push(Line::from(cur));
    lines
}

/// Drop the spaces a wrapped line ends with.
fn trim_end(line: &mut [Span<'static>]) {
    if let Some(last) = line.last_mut() {
        let t = last.content.trim_end_matches(' ');
        if t.len() != last.content.len() {
            last.content = t.to_owned().into();
        }
    }
}

fn append(line: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = line.last_mut()
        && last.style == style
    {
        let mut s = last.content.to_string();
        s.push_str(text);
        last.content = s.into();
        return;
    }
    line.push(Span::styled(text.to_owned(), style));
}

fn split_keep_spaces(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b' ' {
            // Include the run of spaces with the word before it.
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            out.push(&s[start..i]);
            start = i;
        } else {
            i += 1;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// Cut `s` to at most `max` columns, ending with `…` when cut.
pub fn truncate(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw + 1 > max {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn wraps_at_spaces_with_prefixes() {
        let p = [Piece::new("the quick brown fox jumps", Style::new())];
        let l = wrap(&p, 12, &[Span::raw("> ")], &[Span::raw("  ")]);
        assert_eq!(plain(&l), vec!["> the quick", "  brown fox", "  jumps"]);
        for line in &l {
            assert!(line.width() <= 12);
        }
    }

    #[test]
    fn breaks_long_words_and_keeps_newlines() {
        let p = [Piece::new("abcdefghij\nxy", Style::new())];
        let l = wrap(&p, 4, &[], &[]);
        assert_eq!(plain(&l), vec!["abcd", "efgh", "ij", "xy"]);
    }

    #[test]
    fn wide_characters_count_twice() {
        let p = [Piece::new("日本語の文", Style::new())];
        let l = wrap(&p, 4, &[], &[]);
        for line in &l {
            assert!(line.width() <= 4, "{line:?}");
        }
        assert_eq!(l.len(), 3);
    }

    #[test]
    fn truncates_with_ellipsis() {
        assert_eq!(truncate("hello world", 6), "hello…");
        assert_eq!(truncate("hi", 6), "hi");
    }
}
