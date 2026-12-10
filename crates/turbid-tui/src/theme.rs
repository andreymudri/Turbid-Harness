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
    fn targets_use_their_colour() {
        let t = Theme::dark();
        assert_eq!(t.target("local:qwen8b").fg, Some(TEAL));
        assert_eq!(t.target("claude:haiku").fg, Some(AMBER));
        assert_eq!(t.target("other").fg, Some(TEXT));
    }
}
