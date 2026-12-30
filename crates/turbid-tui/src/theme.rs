//! Colours and text styles for the TUI.
//!
//! Teal means local, amber means Claude, dim grey is metadata and red is kept for failures.
//! [`Theme::plain`] carries no colour at all, for `NO_COLOR`; it marks emphasis and selection
//! with bold and reverse video only.

use ratatui::style::{Color, Modifier, Style};

/// Local models: `#5FD7C9`.
pub const TEAL: Color = Color::Rgb(0x5F, 0xD7, 0xC9);
/// Claude: `#E8A35B`.
pub const AMBER: Color = Color::Rgb(0xE8, 0xA3, 0x5B);
/// Metadata: `#7D8590`.
pub const GREY: Color = Color::Rgb(0x7D, 0x85, 0x90);
/// Body text: `#C9D1D9`.
pub const TEXT: Color = Color::Rgb(0xC9, 0xD1, 0xD9);
/// Headings and key names: `#E6EDF3`.
pub const BRIGHT: Color = Color::Rgb(0xE6, 0xED, 0xF3);
/// Healthy: `#3FB950`.
pub const GREEN: Color = Color::Rgb(0x3F, 0xB9, 0x50);
/// Failures only: `#F85149`.
pub const RED: Color = Color::Rgb(0xF8, 0x51, 0x49);
/// Panel borders: `#2A313B`.
pub const BORDER: Color = Color::Rgb(0x2A, 0x31, 0x3B);
/// Text drawn on a coloured badge: `#0D1117`.
pub const INK: Color = Color::Rgb(0x0D, 0x11, 0x17);
/// Selected row background: `#1A2230`.
pub const SELECTION: Color = Color::Rgb(0x1A, 0x22, 0x30);

/// Added lines in a diff: `#12261E`.
pub const DIFF_ADD_BG: Color = Color::Rgb(0x12, 0x26, 0x1E);
/// Removed lines in a diff: `#2D1517`.
pub const DIFF_DEL_BG: Color = Color::Rgb(0x2D, 0x15, 0x17);
/// The changed words inside an added line: `#1F4A33`.
pub const DIFF_ADD_WORD_BG: Color = Color::Rgb(0x1F, 0x4A, 0x33);
/// The changed words inside a removed line: `#5A1E22`.
pub const DIFF_DEL_WORD_BG: Color = Color::Rgb(0x5A, 0x1E, 0x22);
/// Code block background: `#161B22`.
pub const CODE_BG: Color = Color::Rgb(0x16, 0x1B, 0x22);

/// Inline code text: `#D2A8FF`.
pub const INLINE_CODE: Color = Color::Rgb(0xD2, 0xA8, 0xFF);
/// Inline code background: `#1C2230`.
pub const INLINE_CODE_BG: Color = Color::Rgb(0x1C, 0x22, 0x30);
/// Turn separators and empty meter cells: `#3A4555`.
pub const RULE: Color = Color::Rgb(0x3A, 0x45, 0x55);
/// Status bar segments, brightest to darkest: `#222A35`, `#1A212B`, `#141922`.
pub const SEG1: Color = Color::Rgb(0x22, 0x2A, 0x35);
pub const SEG2: Color = Color::Rgb(0x1A, 0x21, 0x2B);
pub const SEG3: Color = Color::Rgb(0x14, 0x19, 0x22);

/// A colour from a syntax highlighting theme. The only place a computed colour enters a view.
pub fn syntax_color(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

/// `f` of the way from `a` to `b`; `a` when either is not an RGB colour.
fn mix(a: Color, b: Color, f: f64) -> Color {
    let (Color::Rgb(r0, g0, b0), Color::Rgb(r1, g1, b1)) = (a, b) else {
        return a;
    };
    let f = f.clamp(0.0, 1.0);
    let at = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * f).round() as u8;
    Color::Rgb(at(r0, r1), at(g0, g1), at(b0, b1))
}

/// Every style the views use, so a view never names a colour itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// Body text.
    pub text: Style,
    /// Metadata, separators, inactive tabs.
    pub dim: Style,
    /// Headings, panel titles, values that matter.
    pub bright: Style,
    /// Anything that ran or will run on a local model.
    pub local: Style,
    /// Anything that went to Claude.
    pub claude: Style,
    /// Healthy, succeeded.
    pub ok: Style,
    /// Paused, repaired, escalated: attention but not failure.
    pub warn: Style,
    /// Failed. Nothing else is red.
    pub fail: Style,
    /// The `turbid` badge in the header.
    pub badge: Style,
    /// The active screen tab.
    pub tab_active: Style,
    /// Panel borders.
    pub border: Style,
    /// The selected row.
    pub selected: Style,
    /// A full-width notice such as "local paused".
    pub banner: Style,
    /// A key name in the footer or help.
    pub key: Style,
}

impl Theme {
    /// The dark palette from the approved design.
    pub fn dark() -> Self {
        let bold = Modifier::BOLD;
        Self {
            text: Style::new().fg(TEXT),
            dim: Style::new().fg(GREY),
            bright: Style::new().fg(BRIGHT).add_modifier(bold),
            local: Style::new().fg(TEAL),
            claude: Style::new().fg(AMBER),
            ok: Style::new().fg(GREEN),
            warn: Style::new().fg(AMBER),
            fail: Style::new().fg(RED),
            badge: Style::new().fg(INK).bg(TEAL).add_modifier(bold),
            tab_active: Style::new().fg(INK).bg(BRIGHT).add_modifier(bold),
            border: Style::new().fg(BORDER),
            selected: Style::new().bg(SELECTION).add_modifier(bold),
            banner: Style::new().fg(INK).bg(AMBER).add_modifier(bold),
            key: Style::new().fg(BRIGHT).add_modifier(bold),
        }
    }

    /// No colour anywhere (`NO_COLOR`): only bold and reverse video.
    pub fn plain() -> Self {
        let none = Style::new();
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let reversed = Style::new().add_modifier(Modifier::REVERSED);
        Self {
            text: none,
            dim: none,
            bright: bold,
            local: none,
            claude: none,
            ok: none,
            warn: bold,
            fail: bold,
            badge: reversed.add_modifier(Modifier::BOLD),
            tab_active: reversed,
            border: none,
            selected: reversed,
            banner: reversed,
            key: bold,
        }
    }

    /// [`Theme::plain`] when `no_color`, else [`Theme::dark`].
    pub fn pick(no_color: bool) -> Self {
        if no_color {
            Self::plain()
        } else {
            Self::dark()
        }
    }

    /// Style for a route target such as `local:qwen8b` or `claude:haiku`.
    pub fn target(&self, target: &str) -> Style {
        if target.starts_with("local:") {
            self.local
        } else if target.starts_with("claude:") {
            self.claude
        } else {
            self.text
        }
    }
}

/// The chat's styles on top of [`Theme`]: prose, code and diffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatTheme {
    pub base: Theme,
    /// The `>` before the user's own messages and the input prompt.
    pub user: Style,
    /// Thinking blocks.
    pub thinking: Style,
    /// Inline code and code blocks.
    pub code: Style,
    pub heading: Style,
    pub link: Style,
    pub quote: Style,
    pub diff_add: Style,
    pub diff_del: Style,
    pub diff_add_word: Style,
    pub diff_del_word: Style,
    /// Inline `code` inside prose.
    pub inline_code: Style,
    /// Turn separators.
    pub rule: Style,
    /// Status bar segments after the route badge: model, mode, context.
    pub seg_model: Style,
    pub seg_mode: Style,
    pub seg_ctx: Style,
    /// The empty part of a meter.
    pub meter_empty: Style,
    /// The input box in bash mode (the input starts with `!`).
    pub bash: Style,
    /// Whether code gets syntax colours (off for `NO_COLOR`).
    pub syntax: bool,
}

impl ChatTheme {
    pub fn dark() -> Self {
        let bold = Modifier::BOLD;
        Self {
            base: Theme::dark(),
            user: Style::new().fg(BRIGHT).add_modifier(bold),
            thinking: Style::new().fg(GREY).add_modifier(Modifier::ITALIC),
            code: Style::new().fg(TEXT).bg(CODE_BG),
            heading: Style::new().fg(BRIGHT).add_modifier(bold),
            link: Style::new().fg(TEAL).add_modifier(Modifier::UNDERLINED),
            quote: Style::new().fg(GREY),
            diff_add: Style::new().fg(TEXT).bg(DIFF_ADD_BG),
            diff_del: Style::new().fg(TEXT).bg(DIFF_DEL_BG),
            diff_add_word: Style::new().fg(BRIGHT).bg(DIFF_ADD_WORD_BG),
            diff_del_word: Style::new().fg(BRIGHT).bg(DIFF_DEL_WORD_BG),
            inline_code: Style::new().fg(INLINE_CODE).bg(INLINE_CODE_BG),
            rule: Style::new().fg(RULE),
            seg_model: Style::new().fg(TEXT).bg(SEG1),
            seg_mode: Style::new().fg(GREY).bg(SEG2),
            seg_ctx: Style::new().fg(GREY).bg(SEG3),
            meter_empty: Style::new().fg(RULE).bg(SEG3),
            bash: Style::new().fg(INLINE_CODE),
            syntax: true,
        }
    }

    /// No colour: emphasis by bold, italic, underline and reverse video only.
    pub fn plain() -> Self {
        let none = Style::new();
        Self {
            base: Theme::plain(),
            user: none.add_modifier(Modifier::BOLD),
            thinking: none.add_modifier(Modifier::ITALIC),
            code: none,
            heading: none.add_modifier(Modifier::BOLD),
            link: none.add_modifier(Modifier::UNDERLINED),
            quote: none,
            diff_add: none,
            diff_del: none,
            diff_add_word: none.add_modifier(Modifier::REVERSED),
            diff_del_word: none.add_modifier(Modifier::REVERSED),
            inline_code: none.add_modifier(Modifier::BOLD),
            rule: none,
            seg_model: none,
            seg_mode: none,
            seg_ctx: none,
            meter_empty: none,
            bash: none.add_modifier(Modifier::BOLD),
            syntax: false,
        }
    }

    pub fn pick(no_color: bool) -> Self {
        if no_color {
            Self::plain()
        } else {
            Self::dark()
        }
    }

    /// The rail and accents of a turn that ran locally (`true`) or on Claude.
    pub fn side(&self, local: bool) -> Style {
        if local {
            self.base.local
        } else {
            self.base.claude
        }
    }

    /// The welcome logo in the route's colour, `tone` bright: 0 sinks into the background, 1 is
    /// the colour itself, above it a highlight. Without colour, only the brightest is bold.
    pub fn logo(&self, local: bool, tone: f64) -> Style {
        // In steps, so a frame changes only the cells whose brightness really moved.
        let tone = (tone.clamp(0.0, 1.6) * 16.0).round() / 16.0;
        let style = if !self.syntax {
            Style::new()
        } else {
            let accent = if local { TEAL } else { AMBER };
            Style::new().fg(if tone <= 1.0 {
                mix(INK, accent, 0.12 + 0.88 * tone)
            } else {
                mix(accent, Color::Rgb(0xFF, 0xFF, 0xFF), (tone - 1.0) * 1.3)
            })
        };
        if tone >= 0.9 {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        }
    }

    /// The route badge: dark ink on the route colour, or reverse video without colour.
    pub fn side_badge(&self, local: bool) -> Style {
        if !self.syntax {
            return self.base.badge;
        }
        Style::new()
            .fg(INK)
            .bg(if local { TEAL } else { AMBER })
            .add_modifier(Modifier::BOLD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_has_no_colour() {
        let t = Theme::plain();
        for s in [
            t.text,
            t.dim,
            t.bright,
            t.local,
            t.claude,
            t.ok,
            t.warn,
            t.fail,
            t.badge,
            t.tab_active,
            t.border,
            t.selected,
            t.banner,
            t.key,
        ] {
            assert_eq!(s.fg, None);
            assert_eq!(s.bg, None);
        }
    }

    #[test]
    fn the_logo_is_the_routes_colour_at_rest() {
        let t = ChatTheme::dark();
        assert_eq!(t.logo(true, 1.0).fg, Some(TEAL));
        assert_eq!(t.logo(false, 1.0).fg, Some(AMBER));
        assert_eq!(ChatTheme::plain().logo(true, 0.5), Style::new());
    }

    #[test]
    fn targets_use_their_colour() {
        let t = Theme::dark();
        assert_eq!(t.target("local:qwen8b").fg, Some(TEAL));
        assert_eq!(t.target("claude:haiku").fg, Some(AMBER));
        assert_eq!(t.target("other").fg, Some(TEXT));
    }
}
