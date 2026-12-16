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
    /// Earlier states for undo (Ctrl+_), oldest first, at most [`UNDO_DEPTH`].
    undo: Vec<(String, usize)>,
    /// The last edit typed a word: the next character joins the same undo step.
    typing: bool,
    /// What Ctrl+K, Ctrl+U and Ctrl+W cut, for Ctrl+Y.
    kill: String,
    /// A draft set aside with Ctrl+S.
    /// Drafts set aside with Ctrl+S, the latest last.
    stashed: Vec<String>,
}

/// How many edits Ctrl+_ can undo.
const UNDO_DEPTH: usize = 100;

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

    /// Remember the state before an edit; typing a word is one step.
    fn save(&mut self, typing: bool) {
        if !(typing && self.typing) {
            if self.undo.len() == UNDO_DEPTH {
                self.undo.remove(0);
            }
            self.undo.push((self.text.clone(), self.cursor));
        }
        self.typing = typing;
    }

    /// Ctrl+_: back to the state before the last edit.
    pub fn undo(&mut self) {
        if let Some((text, cursor)) = self.undo.pop() {
            self.text = text;
            self.cursor = cursor;
        }
        self.typing = false;
    }

    /// Ctrl+Y: insert what was last cut.
    pub fn yank(&mut self) {
        if !self.kill.is_empty() {
            let k = self.kill.clone();
            self.save(false);
            self.text.insert_str(self.cursor, &k);
            self.cursor += k.len();
        }
    }

    /// Ctrl+K: cut from the cursor to the end of the line (the line break, at its end).
    pub fn kill_to_end(&mut self) {
        let mut end = self.line_end();
        if end == self.cursor && end < self.text.len() {
            end += 1;
        }
        if end > self.cursor {
            self.save(false);
            self.kill = self.text[self.cursor..end].to_owned();
            self.text.replace_range(self.cursor..end, "");
        }
    }

    /// Ctrl+S with text: set the draft aside and clear the input. False when empty.
    pub fn stash(&mut self) -> bool {
        if self.text.trim().is_empty() {
            return false;
        }
        self.save(false);
        self.stashed.push(std::mem::take(&mut self.text));
        self.cursor = 0;
        true
    }

    /// Ctrl+S on an empty input: bring the latest stashed draft back. False when there is
    /// none, or when something is typed (it would be lost).
    pub fn unstash(&mut self) -> bool {
        if !self.text.is_empty() {
            return false;
        }
        match self.stashed.pop() {
            Some(d) => {
                self.set(&d);
                true
            }
            None => false,
        }
    }

    pub fn set(&mut self, text: &str) {
        self.save(false);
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
        self.undo.clear();
        self.typing = false;
        if !t.trim().is_empty() && self.history.last() != Some(&t) {
            self.history.push(t.clone());
        }
        t
    }

    pub fn clear(&mut self) {
        if !self.text.is_empty() {
            self.save(false);
        }
        self.text.clear();
        self.cursor = 0;
        self.walk = None;
    }

    pub fn insert(&mut self, s: &str) {
        // Pasted text may carry CR line ends.
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        self.save(!s.is_empty() && !s.contains(char::is_whitespace));
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    pub fn backspace(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.save(false);
            self.cursor -= c.len_utf8();
            self.text.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.save(false);
            self.text.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        // A move ends the word being typed: the next edit is its own undo step.
        self.typing = false;
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    pub fn right(&mut self) {
        self.typing = false;
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    pub fn word_left(&mut self) {
        self.typing = false;
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end();
        let start = trimmed.rfind(|c: char| c.is_whitespace()).map_or(0, |i| {
            i + trimmed[i..].chars().next().map_or(1, char::len_utf8)
        });
        self.cursor = start;
    }

    pub fn word_right(&mut self) {
        self.typing = false;
        let after = &self.text[self.cursor..];
        let skip_ws = after.len() - after.trim_start().len();
        let rest = &after[skip_ws..];
        let word = rest.find(char::is_whitespace).unwrap_or(rest.len());
        self.cursor += skip_ws + word;
    }

    pub fn delete_word(&mut self) {
        let end = self.cursor;
        self.word_left();
        if self.cursor < end {
            let start = self.cursor;
            self.cursor = end;
            self.save(false);
            self.cursor = start;
            self.kill = self.text[start..end].to_owned();
            self.text.replace_range(start..end, "");
        }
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
        self.typing = false;
        self.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.typing = false;
        self.cursor = self.line_end();
    }

    /// Delete from the start of the line to the cursor.
    pub fn kill_line(&mut self) {
        let start = self.line_start();
        if start < self.cursor {
            self.save(false);
            self.kill = self.text[start..self.cursor].to_owned();
            self.text.replace_range(start..self.cursor, "");
            self.cursor = start;
        }
    }

    fn on_first_line(&self) -> bool {
        !self.text[..self.cursor].contains('\n')
    }

    fn on_last_line(&self) -> bool {
        !self.text[self.cursor..].contains('\n')
    }

    /// Up: previous line, or the previous prompt from history on the first line.
    pub fn up(&mut self) {
        self.typing = false;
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
        self.typing = false;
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
    fn cut_text_can_be_pasted_back() {
        let mut i = Input::default();
        i.insert("keep this\ncut me");
        i.home();
        i.word_right();
        i.kill_to_end();
        assert_eq!(i.text(), "keep this\ncut");
        i.home();
        i.yank();
        assert_eq!(i.text(), "keep this\n mecut");
        // Ctrl+U and Ctrl+W fill the same buffer.
        i.clear();
        i.insert("one two");
        i.delete_word();
        assert_eq!(i.text(), "one ");
        i.yank();
        i.yank();
        assert_eq!(i.text(), "one twotwo");
        // Ctrl+K at the end of a line takes the line break.
        i.set("a\nb");
        i.home();
        i.up();
        i.end();
        assert_eq!(i.cursor(), 1);
        i.kill_to_end();
        assert_eq!(i.text(), "ab");
    }

    #[test]
    fn undo_steps_back_through_edits() {
        let mut i = Input::default();
        i.insert("hello");
        i.insert(" ");
        i.insert("w");
        i.insert("o");
        i.insert("r");
        i.insert("ld");
        i.backspace();
        assert_eq!(i.text(), "hello worl");
        i.undo();
        assert_eq!(i.text(), "hello world");
        // Typing a word is one step.
        i.undo();
        assert_eq!(i.text(), "hello ");
        i.undo();
        i.undo();
        assert_eq!(i.text(), "");
        i.undo();
        assert_eq!(i.text(), "");
        // Bounded.
        for n in 0..300 {
            i.set(&n.to_string());
        }
        for _ in 0..300 {
            i.undo();
        }
        assert_eq!(i.text(), "199");
    }

    #[test]
    fn stash_sets_a_draft_aside_and_brings_it_back() {
        let mut i = Input::default();
        i.insert("a long draft");
        assert!(i.stash());
        assert_eq!(i.text(), "");
        i.insert("quick question");
        // Not empty: the stash waits.
        assert!(!i.unstash());
        i.take();
        assert!(i.unstash());
        assert_eq!(i.text(), "a long draft");
        assert!(!i.unstash());
        // Nothing to stash.
        i.clear();
        assert!(!i.stash());
    }

    #[test]
    fn stashes_stack_and_come_back_newest_first() {
        let mut i = Input::default();
        i.insert("first draft");
        assert!(i.stash());
        i.insert("second draft");
        assert!(i.stash());
        assert!(i.unstash());
        assert_eq!(i.take(), "second draft");
        assert!(i.unstash());
        assert_eq!(i.take(), "first draft");
        assert!(!i.unstash());
    }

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
