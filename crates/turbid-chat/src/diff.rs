//! Diffs of the file edits Claude proposes (`Edit`, `MultiEdit`, `Write`), unified below
//! [`SIDE_BY_SIDE_FROM`] columns and side by side from there, with the changed words of a
//! changed line highlighted and code coloured by the file's syntax.

use crate::highlight;
use crate::text::{Piece, truncate, width};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;
use similar::{ChangeTag, DiffOp, TextDiff};
use turbid_tui::theme::ChatTheme;

/// From this width diffs are drawn side by side.
pub const SIDE_BY_SIDE_FROM: usize = 120;
const CONTEXT: usize = 3;

/// A proposed change to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    /// Each hunk as (old text, new text). A `Write` is one hunk from the file as it is (or
    /// nothing) to the new content.
    pub hunks: Vec<(String, String)>,
    /// The line in the file where the first hunk starts, when it could be found.
    pub first_line: Option<usize>,
}

/// The largest file read to show what an edit replaces.
pub const MAX_READ: u64 = 1024 * 1024;

/// The file an edit targets, as it is now: `Ok(None)` when it does not exist. The path comes
/// from the model, so only a regular file up to [`MAX_READ`] bytes is read: a FIFO would block
/// the UI forever and `/dev/zero` would never end. `stat` does not open the file, so checking
/// first never blocks.
pub fn read_current(path: &str) -> Result<Option<String>, String> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read the current file: {e}")),
    };
    if !meta.is_file() {
        return Err("not a regular file; its current content is not shown".to_owned());
    }
    if meta.len() > MAX_READ {
        return Err(format!(
            "current file is {} bytes; too large to show",
            meta.len()
        ));
    }
    let mut buf = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(
            std::fs::File::open(path).map_err(|e| format!("cannot read the current file: {e}"))?,
            MAX_READ,
        ),
        &mut buf,
    )
    .map_err(|e| format!("cannot read the current file: {e}"))?;
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

impl Change {
    /// The change a tool call proposes, if it is a file edit.
    pub fn from_tool(name: &str, input: &Value) -> Option<Self> {
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let path = s(input, "file_path").or_else(|| s(input, "path"))?;
        let current = || read_current(&path).ok().flatten();
        let (hunks, first_line) = match name {
            "Edit" => {
                let old = s(input, "old_string")?;
                let new = s(input, "new_string")?;
                let line = current().and_then(|f| line_of(&f, &old));
                (vec![(old, new)], line)
            }
            "MultiEdit" => {
                let edits = input.get("edits")?.as_array()?;
                let hunks: Vec<_> = edits
                    .iter()
                    .filter_map(|e| Some((s(e, "old_string")?, s(e, "new_string")?)))
                    .collect();
                let line = hunks
                    .first()
                    .and_then(|(o, _)| current().and_then(|f| line_of(&f, o)));
                (hunks, line)
            }
            "Write" => {
                let new = s(input, "content")?;
                let old = match read_current(&path) {
                    Ok(f) => f.unwrap_or_default(),
                    Err(why) => format!("({why})\n"),
                };
                (vec![(old, new)], Some(1))
            }
            _ => return None,
        };
        Some(Self {
            path,
            hunks,
            first_line,
        })
    }

    /// Lines added and removed.
    pub fn stats(&self) -> (usize, usize) {
        let mut add = 0;
        let mut del = 0;
        for (old, new) in &self.hunks {
            for c in TextDiff::from_lines(old, new).iter_all_changes() {
                match c.tag() {
                    ChangeTag::Insert => add += 1,
                    ChangeTag::Delete => del += 1,
                    ChangeTag::Equal => {}
                }
            }
        }
        (add, del)
    }

    /// `+3 -1 src/main.rs`
    pub fn summary(&self) -> String {
        let (a, d) = self.stats();
        format!("+{a} -{d} {}", self.path)
    }
}

fn line_of(file: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    let at = file.find(needle)?;
    Some(file[..at].matches('\n').count() + 1)
}

/// One side of a row: line number, tag and the pieces of the line.
struct Cell {
    no: Option<usize>,
    tag: ChangeTag,
    pieces: Vec<Piece>,
}

/// Draw `change` in `width` columns, at most `max_rows` rows of diff (a note says how many
/// more there are).
pub fn render(
    change: &Change,
    width: usize,
    theme: &ChatTheme,
    max_rows: usize,
) -> Vec<Line<'static>> {
    let mut rows: Vec<(Option<Cell>, Option<Cell>)> = Vec::new();
    let mut line_base = change.first_line.unwrap_or(1);
    for (hi, (old, new)) in change.hunks.iter().enumerate() {
        if hi > 0 {
            rows.push((None, None));
        }
        rows.extend(hunk_rows(old, new, &change.path, line_base, theme));
        line_base += new.matches('\n').count() + 1;
    }
    let numbers = change.first_line.is_some();
    // A new file has nothing on the left: side by side only pays when lines are removed.
    let side = width >= SIDE_BY_SIDE_FROM && change.stats().1 > 0;
    let mut out = Vec::new();
    let hidden = rows.len().saturating_sub(max_rows);
    for (l, r) in rows.into_iter().take(max_rows) {
        if l.is_none() && r.is_none() {
            out.push(Line::from(Span::styled("  ⋯", theme.base.dim)));
            continue;
        }
        if side {
            let half = (width.saturating_sub(1)) / 2;
            let mut spans = cell_spans(l.as_ref(), half, numbers, theme);
            spans.push(Span::styled("│", theme.base.border));
            spans.extend(cell_spans(
                r.as_ref(),
                width.saturating_sub(half + 1),
                numbers,
                theme,
            ));
            out.push(Line::from(spans));
        } else {
            // Unified: a changed pair becomes the removed line then the added line.
            match (l, r) {
                (Some(a), Some(b)) if a.tag == ChangeTag::Equal => {
                    out.push(Line::from(cell_spans(Some(&b), width, numbers, theme)));
                    let _ = a;
                }
                (a, b) => {
                    for c in [a, b].into_iter().flatten() {
                        out.push(Line::from(cell_spans(Some(&c), width, numbers, theme)));
                    }
                }
            }
        }
    }
    if hidden > 0 {
        out.push(Line::from(Span::styled(
            format!("  … {hidden} more lines"),
            theme.base.dim,
        )));
    }
    out
}

fn cell_spans(
    cell: Option<&Cell>,
    w: usize,
    numbers: bool,
    theme: &ChatTheme,
) -> Vec<Span<'static>> {
    let Some(cell) = cell else {
        return vec![Span::raw(" ".repeat(w))];
    };
    let (mark, bg) = match cell.tag {
        ChangeTag::Insert => ("+", theme.diff_add),
        ChangeTag::Delete => ("-", theme.diff_del),
        ChangeTag::Equal => (" ", Style::new()),
    };
    let gutter = if numbers {
        match cell.no {
            Some(n) => format!("{n:>5} {mark} "),
            None => format!("{:>5} {mark} ", ""),
        }
    } else {
        format!("{mark} ")
    };
    let mut spans = vec![Span::styled(gutter.clone(), theme.base.dim.patch(bg))];
    let mut used = width(&gutter);
    let room = w.saturating_sub(used);
    let full: String = cell.pieces.iter().map(|p| p.text.as_str()).collect();
    if width(&full) > room {
        let t = truncate(&full, room);
        used += width(&t);
        spans.push(Span::styled(t, theme.base.text.patch(bg)));
    } else {
        for p in &cell.pieces {
            used += width(&p.text);
            spans.push(Span::styled(
                p.text.clone(),
                p.style.patch(bg_only(bg, p.style)),
            ));
        }
    }
    if used < w && cell.tag != ChangeTag::Equal {
        spans.push(Span::styled(" ".repeat(w - used), bg));
    } else if used < w {
        spans.push(Span::raw(" ".repeat(w - used)));
    }
    spans
}

/// Keep a word highlight's own background; otherwise use the line's.
fn bg_only(line: Style, piece: Style) -> Style {
    if piece.bg.is_some() {
        Style::new()
    } else {
        Style {
            bg: line.bg,
            ..Style::new()
        }
    }
}

fn hunk_rows(
    old: &str,
    new: &str,
    path: &str,
    first_line: usize,
    theme: &ChatTheme,
) -> Vec<(Option<Cell>, Option<Cell>)> {
    let diff = TextDiff::from_lines(old, new);
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let hl = |line: &str| -> Vec<Piece> {
        highlight::lines(line, path, theme, theme.base.text)
            .into_iter()
            .next()
            .unwrap_or_default()
    };
    let mut rows = Vec::new();
    for (gi, group) in diff.grouped_ops(CONTEXT).iter().enumerate() {
        if gi > 0 {
            rows.push((None, None));
        }
        for op in group {
            match *op {
                DiffOp::Equal {
                    old_index,
                    new_index,
                    len,
                } => {
                    for k in 0..len {
                        let text = new_lines.get(new_index + k).copied().unwrap_or_default();
                        rows.push((
                            Some(Cell {
                                no: Some(first_line + old_index + k),
                                tag: ChangeTag::Equal,
                                pieces: hl(text),
                            }),
                            Some(Cell {
                                no: Some(first_line + new_index + k),
                                tag: ChangeTag::Equal,
                                pieces: hl(text),
                            }),
                        ));
                    }
                }
                DiffOp::Delete {
                    old_index, old_len, ..
                } => {
                    for k in 0..old_len {
                        let text = old_lines.get(old_index + k).copied().unwrap_or_default();
                        rows.push((
                            Some(Cell {
                                no: Some(first_line + old_index + k),
                                tag: ChangeTag::Delete,
                                pieces: hl(text),
                            }),
                            None,
                        ));
                    }
                }
                DiffOp::Insert {
                    new_index, new_len, ..
                } => {
                    for k in 0..new_len {
                        let text = new_lines.get(new_index + k).copied().unwrap_or_default();
                        rows.push((
                            None,
                            Some(Cell {
                                no: Some(first_line + new_index + k),
                                tag: ChangeTag::Insert,
                                pieces: hl(text),
                            }),
                        ));
                    }
                }
                DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    for k in 0..old_len.max(new_len) {
                        let o = (k < old_len)
                            .then(|| old_lines.get(old_index + k).copied().unwrap_or_default());
                        let n = (k < new_len)
                            .then(|| new_lines.get(new_index + k).copied().unwrap_or_default());
                        let (op, np) = match (o, n) {
                            (Some(o), Some(n)) => {
                                let (a, b) = word_pieces(o, n, theme);
                                (Some(a), Some(b))
                            }
                            (o, n) => (o.map(hl), n.map(hl)),
                        };
                        rows.push((
                            op.map(|p| Cell {
                                no: Some(first_line + old_index + k),
                                tag: ChangeTag::Delete,
                                pieces: p,
                            }),
                            np.map(|p| Cell {
                                no: Some(first_line + new_index + k),
                                tag: ChangeTag::Insert,
                                pieces: p,
                            }),
                        ));
                    }
                }
            }
        }
    }
    rows
}

/// A changed line pair with the differing words marked.
fn word_pieces(old: &str, new: &str, theme: &ChatTheme) -> (Vec<Piece>, Vec<Piece>) {
    let diff = TextDiff::from_words(old, new);
    let mut a = Vec::new();
    let mut b = Vec::new();
    let text = theme.base.text;
    for c in diff.iter_all_changes() {
        let v = c.value().to_owned();
        match c.tag() {
            ChangeTag::Equal => {
                a.push(Piece::new(v.clone(), text));
                b.push(Piece::new(v, text));
            }
            ChangeTag::Delete => a.push(Piece::new(v, theme.diff_del_word)),
            ChangeTag::Insert => b.push(Piece::new(v, theme.diff_add_word)),
        }
    }
    (a, b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn only_small_regular_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let path = fifo.to_string_lossy().into_owned();
        // On a thread: if it opened the FIFO it would block forever.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(Change::from_tool(
                "Write",
                &json!({"file_path": path, "content": "x"}),
            ));
        });
        let c = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a FIFO blocked the read")
            .unwrap();
        assert!(c.hunks[0].0.contains("not a regular file"), "{:?}", c.hunks);
        let dev =
            Change::from_tool("Write", &json!({"file_path": "/dev/zero", "content": "x"})).unwrap();
        assert!(dev.hunks[0].0.contains("not a regular file"));
        let big = dir.path().join("big");
        std::fs::write(&big, vec![b'a'; usize::try_from(MAX_READ).unwrap() + 1]).unwrap();
        let c = Change::from_tool(
            "Write",
            &json!({"file_path": big.to_string_lossy(), "content": "x"}),
        )
        .unwrap();
        assert!(
            c.hunks[0].0.contains("too large"),
            "{:?}",
            &c.hunks[0].0[..40.min(c.hunks[0].0.len())]
        );
        assert_eq!(read_current("/nonexistent/turbid-test/x"), Ok(None));
    }

    fn plain(lines: &[Line<'_>]) -> Vec<String> {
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
    fn edit_shows_removed_then_added() {
        let c = Change::from_tool("Edit", &json!({"file_path": "/nonexistent/a.txt", "old_string": "one\ntwo\n", "new_string": "one\n2\n"})).expect("edit");
        assert_eq!(c.stats(), (1, 1));
        assert_eq!(c.summary(), "+1 -1 /nonexistent/a.txt");
        let out = plain(&render(&c, 60, &ChatTheme::plain(), 50));
        assert_eq!(out, vec!["  one", "- two", "+ 2"]);
        for l in render(&c, 60, &ChatTheme::dark(), 50) {
            assert!(l.width() <= 60);
        }
    }

    #[test]
    fn side_by_side_from_120_columns() {
        let c = Change::from_tool(
            "Edit",
            &json!({"file_path": "/nonexistent/new.rs", "old_string": "fn a() {}\n", "new_string": "fn b() {}\n"}),
        )
        .expect("edit");
        let wide = render(&c, 130, &ChatTheme::dark(), 50);
        assert!(wide.iter().all(|l| l.width() == 130), "{wide:?}");
        assert!(plain(&wide)[0].contains('│'));
        let narrow = render(&c, 80, &ChatTheme::dark(), 50);
        assert!(!plain(&narrow)[0].contains('│'));
        let new_file = Change::from_tool(
            "Write",
            &json!({"file_path": "/nonexistent/new.rs", "content": "x\n"}),
        )
        .expect("write");
        assert!(
            !plain(&render(&new_file, 130, &ChatTheme::dark(), 50))[0].contains('│'),
            "a new file stays unified"
        );
    }

    #[test]
    fn long_diffs_are_cut_with_a_count() {
        let content: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let c = Change::from_tool(
            "Write",
            &json!({"file_path": "/nonexistent/x", "content": content}),
        )
        .expect("write");
        let out = plain(&render(&c, 80, &ChatTheme::plain(), 10));
        assert_eq!(out.len(), 11);
        assert!(out[10].contains("90 more lines"), "{out:?}");
    }

    #[test]
    fn other_tools_are_not_changes() {
        assert!(Change::from_tool("Bash", &json!({"command": "ls"})).is_none());
    }
}
