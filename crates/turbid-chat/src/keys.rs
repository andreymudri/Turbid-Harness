//! The chat's remappable keys (`[chat.keys]`): which action a key event triggers, and how a
//! key is written in the hints and `/help`.

use std::collections::BTreeMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use turbid_core::chat_keys::{self, Chord, Key, Named};

/// An action's key, after the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys {
    map: Vec<(&'static str, Chord)>,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            map: chat_keys::keymap(&BTreeMap::new()).unwrap_or_default(),
        }
    }
}

impl Keys {
    /// The defaults with `overrides` on top. On a problem, the defaults and the problems.
    pub fn from_config(overrides: &BTreeMap<String, String>) -> (Self, Vec<String>) {
        match chat_keys::keymap(overrides) {
            Ok(map) => (Self { map }, Vec::new()),
            Err(problems) => (Self::default(), problems),
        }
    }

    /// The action `k` triggers, if any.
    pub fn action(&self, k: &KeyEvent) -> Option<&'static str> {
        let ev = chord_of(k)?;
        self.map.iter().find(|(_, c)| *c == ev).map(|(a, _)| *a)
    }

    /// The key of `action`, as config writes it (`ctrl+t`).
    pub fn key(&self, action: &str) -> String {
        self.map
            .iter()
            .find(|(a, _)| *a == action)
            .map(|(_, c)| c.to_string())
            .unwrap_or_default()
    }

    /// The key of `action`, short for the status bar (`^T`, `alt+p`, `F2`).
    pub fn short(&self, action: &str) -> String {
        let Some((_, c)) = self.map.iter().find(|(a, _)| *a == action) else {
            return String::new();
        };
        match (c.ctrl, c.alt, c.shift, c.key) {
            (true, false, false, Key::Char(ch)) => format!("^{}", ch.to_ascii_uppercase()),
            (false, false, false, Key::Named(Named::F(n))) => format!("F{n}"),
            _ => c.to_string(),
        }
    }

    /// Every action with its key and what it does, for `/help`.
    pub fn listing(&self) -> String {
        chat_keys::ACTIONS
            .iter()
            .map(|(a, _, what)| format!("{} {what}", self.key(a)))
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// The chord a key event is, in the form config writes. Terminals send Ctrl+/ and Ctrl+7 as
/// Ctrl+_, so all three are Ctrl+_.
fn chord_of(k: &KeyEvent) -> Option<Chord> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let mut shift = k.modifiers.contains(KeyModifiers::SHIFT);
    let key = match k.code {
        KeyCode::Char(' ') => Key::Named(Named::Space),
        KeyCode::Char('/' | '7') if ctrl => Key::Char('_'),
        KeyCode::Char(c) => {
            if c.is_uppercase() {
                shift = true;
            }
            Key::Char(c.to_lowercase().next().unwrap_or(c))
        }
        KeyCode::F(n) => Key::Named(Named::F(n)),
        KeyCode::Tab => Key::Named(Named::Tab),
        KeyCode::Home => Key::Named(Named::Home),
        KeyCode::End => Key::Named(Named::End),
        KeyCode::PageUp => Key::Named(Named::PageUp),
        KeyCode::PageDown => Key::Named(Named::PageDown),
        _ => return None,
    };
    // A shifted punctuation key (`_`, `<`) arrives with Shift on some terminals; the
    // character already says it.
    if matches!(key, Key::Char(c) if !c.is_alphabetic()) {
        shift = false;
    }
    Some(Chord {
        ctrl,
        alt,
        shift,
        key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    #[test]
    fn defaults_and_overrides() {
        let k = Keys::default();
        assert_eq!(
            k.action(&ev(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            Some("route")
        );
        assert_eq!(
            k.action(&ev(KeyCode::Char('7'), KeyModifiers::CONTROL)),
            Some("undo")
        );
        assert_eq!(
            k.action(&ev(
                KeyCode::Char('_'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )),
            Some("undo")
        );
        assert_eq!(
            k.action(&ev(KeyCode::F(2), KeyModifiers::NONE)),
            Some("manage")
        );
        assert_eq!(k.action(&ev(KeyCode::Char('t'), KeyModifiers::NONE)), None);
        assert_eq!(k.short("route"), "^T");
        assert_eq!(k.short("manage"), "F2");
        assert_eq!(k.short("panel"), "alt+p");

        let over = BTreeMap::from([("route".to_owned(), "f5".to_owned())]);
        let (k, problems) = Keys::from_config(&over);
        assert!(problems.is_empty());
        assert_eq!(
            k.action(&ev(KeyCode::F(5), KeyModifiers::NONE)),
            Some("route")
        );
        assert_eq!(
            k.action(&ev(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            None
        );

        let bad = BTreeMap::from([("route".to_owned(), "ctrl+c".to_owned())]);
        let (k, problems) = Keys::from_config(&bad);
        assert_eq!(problems.len(), 1);
        assert_eq!(k, Keys::default());
    }
}
