//! Syntax colours for code blocks and diffs (syntect, pure-Rust regex engine).
//!
//! The syntax and theme sets load on first use, not at start-up, so the first frame never
//! waits for them.

use crate::text::Piece;
use ratatui::style::{Modifier, Style};
use std::sync::OnceLock;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use turbid_tui::theme::{ChatTheme, syntax_color};

fn syntaxes() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme() -> &'static Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    THEME.get_or_init(|| {
        let mut set = ThemeSet::load_defaults();
        set.themes.remove("base16-ocean.dark").unwrap_or_default()
    })
}

/// The syntax for a fence language (`rust`, `py`) or a file name (`src/main.rs`).
fn find(hint: &str) -> Option<&'static SyntaxReference> {
    let set = syntaxes();
    let hint = hint.trim();
    if hint.is_empty() {
        return None;
    }
    // Names Claude writes on fences that the bundled syntaxes know by another name.
    let lower = hint.to_ascii_lowercase();
    let hint = match lower.as_str() {
        "csharp" | "c#" | "cs" => "cs",
        "typescript" | "ts" | "tsx" | "jsx" | "javascript" | "js" | "mjs" => "js",
        "shell" | "bash" | "zsh" | "sh" | "console" => "sh",
        "yml" | "yaml" => "yaml",
        "golang" | "go" => "go",
        "py" | "python" => "py",
        "rust" | "rs" => "rs",
        "c++" | "cpp" | "cc" | "hpp" => "cpp",
        "objc" | "objective-c" => "m",
        _ => hint,
    };
    set.find_syntax_by_token(hint)
        .or_else(|| {
            std::path::Path::new(hint)
                .extension()
                .and_then(|e| e.to_str())
                .and_then(|e| set.find_syntax_by_extension(e))
        })
        .or_else(|| set.find_syntax_by_extension(hint))
}

/// Highlights `code` line by line. Without a known syntax, or with syntax colours off, every
/// line is one piece in `base`. Each returned line has no trailing newline.
pub fn lines(code: &str, hint: &str, theme_: &ChatTheme, base: Style) -> Vec<Vec<Piece>> {
    let plain = || {
        code.lines()
            .map(|l| vec![Piece::new(l.to_owned(), base)])
            .collect()
    };
    if !theme_.syntax {
        return plain();
    }
    let Some(syntax) = find(hint) else {
        return plain();
    };
    let mut h = HighlightLines::new(syntax, theme());
    let mut out = Vec::new();
    for line in syntect::util::LinesWithEndings::from(code) {
        let Ok(ranges) = h.highlight_line(line, syntaxes()) else {
            return plain();
        };
        let pieces = ranges
            .into_iter()
            .map(|(st, text)| {
                let fg = st.foreground;
                let mut style = base.fg(syntax_color(fg.r, fg.g, fg.b));
                if st.font_style.contains(FontStyle::BOLD) {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if st.font_style.contains(FontStyle::ITALIC) {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                Piece::new(text.trim_end_matches(['\n', '\r']).to_owned(), style)
            })
            .filter(|p| !p.text.is_empty())
            .collect();
        out.push(pieces);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_language_gets_several_styles() {
        let t = ChatTheme::dark();
        let l = lines("fn main() { let x = 1; }", "rust", &t, t.code);
        assert_eq!(l.len(), 1);
        let styles: std::collections::HashSet<_> =
            l[0].iter().map(|p| format!("{:?}", p.style.fg)).collect();
        assert!(styles.len() > 1, "{l:?}");
    }

    #[test]
    fn no_color_and_unknown_language_stay_plain() {
        let t = ChatTheme::plain();
        let l = lines("fn main() {}\nx", "rust", &t, t.code);
        assert_eq!(
            l,
            vec![
                vec![Piece::new("fn main() {}", t.code)],
                vec![Piece::new("x", t.code)]
            ]
        );
        let d = ChatTheme::dark();
        assert_eq!(
            lines("a b", "no-such-lang", &d, d.code),
            vec![vec![Piece::new("a b", d.code)]]
        );
    }

    #[test]
    fn file_names_pick_the_syntax() {
        assert!(find("src/main.rs").is_some());
        assert!(find("py").is_some());
    }
}
