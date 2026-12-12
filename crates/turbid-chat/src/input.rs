//! The prompt editor: multi-line text with a cursor, word motions, paste, and prompt history.

use crate::text::width;
use unicode_width::UnicodeWidthChar as _;

#[derive(Debug, Default, Clone)]
pub struct Input {
    text: String,
    /// Byte offset, always on a char boundary.
    cursor: usize,
    history: Vec<String>,
    /// Position while walking history with Up/Down; `None` when editing a fresh prompt.
    walk: Option<usize>,
    draft: String,
}

impl Input {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set(&mut self, text: &str) {
        self.text = text.to_owned();
        self.cursor = self.text.len();
    }

    pub fn set_history(&mut self, history: Vec<String>) {
        self.history = history;
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Take the text as a submitted prompt and remember it.
    pub fn take(&mut self) -> String {
        let t = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.walk = None;
        if !t.trim().is_empty() && self.history.last() != Some(&t) {
            self.history.push(t.clone());
        }
        t
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.walk = None;
    }

    pub fn insert(&mut self, s: &str) {
        // Pasted text may carry CR line ends.
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    pub fn backspace(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
            self.text.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    pub fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    pub fn word_left(&mut self) {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end();
        let start = trimmed.rfind(|c: char| c.is_whitespace()).map_or(0, |i| {
            i + trimmed[i..].chars().next().map_or(1, char::len_utf8)
        });
        self.cursor = start;
    }

    pub fn word_right(&mut self) {
        let after = &self.text[self.cursor..];
        let skip_ws = after.len() - after.trim_start().len();
        let rest = &after[skip_ws..];
        let word = rest.find(char::is_whitespace).unwrap_or(rest.len());
        self.cursor += skip_ws + word;
    }

    pub fn delete_word(&mut self) {
        let end = self.cursor;
        self.word_left();
        self.text.replace_range(self.cursor..end, "");
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }

    /// Delete from the start of the line to the cursor.
    pub fn kill_line(&mut self) {
        let start = self.line_start();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    fn on_first_line(&self) -> bool {
        !self.text[..self.cursor].contains('\n')
    }

    fn on_last_line(&self) -> bool {
        !self.text[self.cursor..].contains('\n')
    }

    /// Up: previous line, or the previous prompt from history on the first line.
    pub fn up(&mut self) {
        if !self.on_first_line() {
            let col = self.cursor - self.line_start();
            let prev_end = self.line_start() - 1;
            let prev_start = self.text[..prev_end].rfind('\n').map_or(0, |i| i + 1);
            self.cursor = clamp_boundary(&self.text, prev_start + col.min(prev_end - prev_start));
            return;
        }
        if self.history.is_empty() {
            return;
        }
        let next = match self.walk {
            None => {
                self.draft = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.walk = Some(next);
        self.set(&self.history[next].clone());
    }

    /// Down: next line, or the next prompt from history (back to the draft at the end).
    pub fn down(&mut self) {
        if !self.on_last_line() {
            let col = self.cursor - self.line_start();
            let next_start = self.line_end() + 1;
            let next_end = self.text[next_start..]
                .find('\n')
                .map_or(self.text.len(), |i| next_start + i);
            self.cursor = clamp_boundary(&self.text, next_start + col.min(next_end - next_start));
            return;
        }
        match self.walk {
            None => {}
            Some(i) if i + 1 < self.history.len() => {
                self.walk = Some(i + 1);
                self.set(&self.history[i + 1].clone());
            }
            Some(_) => {
                self.walk = None;
                let d = std::mem::take(&mut self.draft);
                self.set(&d);
            }
        }
    }

    /// The text wrapped to `width` columns (after a 2-column prompt), and the cursor's row and
    /// column in that layout.
    pub fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let w = width.max(4);
        let mut rows = vec![String::new()];
        let mut col = 0;
        let mut cur = (0, 0);
        for (i, ch) in self.text.char_indices() {
            if i == self.cursor {
                cur = (rows.len() - 1, col);
            }
            if ch == '\n' {
                rows.push(String::new());
                col = 0;
                continue;
            }
            let cw = ch.width().unwrap_or(0);
            if col + cw > w {
                rows.push(String::new());
                col = 0;
            }
            if let Some(r) = rows.last_mut() {
                r.push(ch);
            }
            col += cw;
        }
        if self.cursor >= self.text.len() {
            if col >= w {
                rows.push(String::new());
                col = 0;
            }
            cur = (rows.len() - 1, col);
        }
        let _ = width;
        (rows, cur)
    }

    /// The word being typed at the cursor, if it starts with `prefix` (for `/` and `@`).
    pub fn token_at_cursor(&self, prefix: char) -> Option<(usize, &str)> {
        let before = &self.text[..self.cursor];
        // After the last whitespace character, which may be wider than a byte (U+00A0, U+3000).
        let start = before
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        let tok = &before[start..];
        tok.starts_with(prefix).then_some((start, tok))
    }

    /// Replace the token starting at byte `start` up to the cursor with `with`.
    pub fn replace_token(&mut self, start: usize, with: &str) {
        self.text.replace_range(start..self.cursor, with);
        self.cursor = start + with.len();
    }

    pub fn display_width(&self) -> usize {
        width(&self.text)
    }
}

fn clamp_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_and_word_motions() {
        let mut i = Input::default();
        i.insert("hello brave world");
        i.word_left();
        assert_eq!(&i.text()[i.cursor()..], "world");
        i.delete_word();
        assert_eq!(i.text(), "hello world");
        i.home();
        i.word_right();
        assert_eq!(&i.text()[..i.cursor()], "hello");
        i.end();
        i.backspace();
        assert_eq!(i.text(), "hello worl");
    }

    #[test]
    fn history_walks_and_returns_to_the_draft() {
        let mut i = Input::default();
        i.insert("one");
        i.take();
        i.insert("two");
        i.take();
        i.insert("draft");
        i.up();
        assert_eq!(i.text(), "two");
        i.up();
        assert_eq!(i.text(), "one");
        i.down();
        i.down();
        assert_eq!(i.text(), "draft");
    }

    #[test]
    fn multiline_moves_between_lines_before_history() {
        let mut i = Input::default();
        i.insert("ab\ncd");
        i.up();
        assert_eq!(i.cursor(), 2);
        i.down();
        assert_eq!(i.cursor(), 5);
    }

    #[test]
    fn layout_wraps_and_places_the_cursor() {
        let mut i = Input::default();
        i.insert("abcdef");
        let (rows, cur) = i.layout(4);
        assert_eq!(rows, vec!["abcd", "ef"]);
        assert_eq!(cur, (1, 2));
        i.insert("\r\nx");
        assert_eq!(i.layout(10).0, vec!["abcdef", "x"]);
    }

    #[test]
    fn tokens_at_the_cursor() {
        let mut i = Input::default();
        i.insert("look at @src/ma");
        assert_eq!(i.token_at_cursor('@'), Some((8, "@src/ma")));
        i.replace_token(8, "@src/main.rs ");
        assert_eq!(i.text(), "look at @src/main.rs ");
    }
}
