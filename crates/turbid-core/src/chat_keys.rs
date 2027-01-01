//! The chat's status bar items and remappable keys (`[chat] status_items` and `[chat.keys]`):
//! what the config may name, the defaults, and the checks. The chat turns a [`Chord`] into its
//! terminal's key events; this module stays free of the terminal library.

use std::collections::BTreeMap;
use std::fmt;

/// Every status bar item, in the default order.
pub const STATUS_ITEMS: &[&str] = &[
    "route", "model", "mode", "goal", "loop", "context", "usage", "activity", "hints",
];

/// Every remappable chat action, with its default key and what it does.
pub const ACTIONS: &[(&str, &str, &str)] = &[
    ("route", "ctrl+t", "switch route"),
    ("history", "ctrl+r", "earlier prompts"),
    ("find", "ctrl+f", "find in the conversation"),
    ("details", "ctrl+o", "details"),
    ("panel", "alt+p", "show or hide the right column"),
    ("stash", "ctrl+s", "stash the draft"),
    ("undo", "ctrl+_", "undo"),
    ("cut_to_end", "ctrl+k", "cut to line end"),
    ("paste_cut", "ctrl+y", "paste what was cut"),
    ("editor", "ctrl+g", "edit the input in $EDITOR"),
    ("manage", "f2", "manage"),
    // Windows terminals keep Ctrl+V for pasting text; Claude Code uses Alt+V there too.
    (
        "image",
        if cfg!(windows) { "alt+v" } else { "ctrl+v" },
        "paste an image",
    ),
];

/// Ctrl and Alt keys the chat keeps for itself.
const FIXED: &[&str] = &[
    // Ctrl+M, Ctrl+I, Ctrl+[ and Ctrl+H arrive as Enter, Tab, Esc and Backspace.
    "ctrl+m", "ctrl+i", "ctrl+[", "ctrl+h", "ctrl+c", "ctrl+d", "ctrl+z", "ctrl+j", "ctrl+a",
    "ctrl+e", "ctrl+u", "ctrl+w", "alt+b", "alt+f", "alt+,", "alt+.", "alt+<", "alt+>",
];

/// A key that is not a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Named {
    F(u8),
    Tab,
    Space,
    Home,
    End,
    PageUp,
    PageDown,
}

/// The key a chord ends in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// A character, lowercase for letters.
    Char(char),
    Named(Named),
}

/// A key with its modifiers, such as `ctrl+t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: Key,
}

impl Chord {
    /// Parses `[ctrl+][alt+][shift+]<key>`, case-insensitive, where `<key>` is one character,
    /// `f1`–`f12`, `tab`, `space`, `home`, `end`, `pageup` or `pagedown`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let lower = text.trim().to_ascii_lowercase();
        let mut chord = Chord {
            ctrl: false,
            alt: false,
            shift: false,
            key: Key::Char(' '),
        };
        let mut rest = lower.as_str();
        loop {
            let (flag, tail) = if let Some(t) = rest.strip_prefix("ctrl+") {
                (&mut chord.ctrl, t)
            } else if let Some(t) = rest.strip_prefix("alt+") {
                (&mut chord.alt, t)
            } else if let Some(t) = rest.strip_prefix("shift+") {
                (&mut chord.shift, t)
            } else {
                break;
            };
            if *flag {
                return Err(format!("\"{text}\" names a modifier twice"));
            }
            *flag = true;
            rest = tail;
        }
        chord.key = match rest {
            "tab" => Key::Named(Named::Tab),
            "space" => Key::Named(Named::Space),
            "home" => Key::Named(Named::Home),
            "end" => Key::Named(Named::End),
            "pageup" => Key::Named(Named::PageUp),
            "pagedown" => Key::Named(Named::PageDown),
            f if f.len() > 1 && f.starts_with('f') => match f[1..].parse::<u8>() {
                Ok(n @ 1..=12) => Key::Named(Named::F(n)),
                _ => return Err(format!("\"{text}\" is not a key")),
            },
            c => {
                let mut chars = c.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) if !ch.is_whitespace() && !ch.is_control() => Key::Char(ch),
                    _ => return Err(format!("\"{text}\" is not a key")),
                }
            }
        };
        Ok(chord)
    }

    /// Whether the chat keeps this key for itself: Ctrl+C/D/Z/J/A/E/U/W, Alt+B/F/,/./</>,
    /// and every key without Ctrl or Alt but F1–F12 (characters, Tab, Home, PgUp…).
    pub fn is_fixed(&self) -> bool {
        if !self.ctrl && !self.alt {
            return !matches!(self.key, Key::Named(Named::F(_)));
        }
        FIXED
            .iter()
            .filter_map(|f| Chord::parse(f).ok())
            .any(|f| f == *self)
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            f.write_str("ctrl+")?;
        }
        if self.alt {
            f.write_str("alt+")?;
        }
        if self.shift {
            f.write_str("shift+")?;
        }
        match self.key {
            Key::Char(c) => write!(f, "{c}"),
            Key::Named(Named::F(n)) => write!(f, "f{n}"),
            Key::Named(Named::Tab) => f.write_str("tab"),
            Key::Named(Named::Space) => f.write_str("space"),
            Key::Named(Named::Home) => f.write_str("home"),
            Key::Named(Named::End) => f.write_str("end"),
            Key::Named(Named::PageUp) => f.write_str("pageup"),
            Key::Named(Named::PageDown) => f.write_str("pagedown"),
        }
    }
}

/// The keys of every action: the defaults with `overrides` on top, in [`ACTIONS`] order.
/// Errors list every problem: an unknown action, a key that does not parse, a fixed key, or
/// one key on two actions.
pub fn keymap(
    overrides: &BTreeMap<String, String>,
) -> Result<Vec<(&'static str, Chord)>, Vec<String>> {
    let mut problems = Vec::new();
    for action in overrides.keys() {
        if !ACTIONS.iter().any(|(a, _, _)| a == action) {
            problems.push(format!(
                "chat.keys.{action}: unknown action (actions: {})",
                ACTIONS
                    .iter()
                    .map(|(a, _, _)| *a)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    let mut map = Vec::new();
    for (action, default, _) in ACTIONS {
        let text = overrides.get(*action).map_or(*default, String::as_str);
        match Chord::parse(text) {
            Ok(c) if c.is_fixed() => problems.push(format!(
                "chat.keys.{action}: \"{text}\" is one of the chat's fixed keys"
            )),
            Ok(c) => {
                if let Some((other, _)) = map.iter().find(|(_, k)| *k == c) {
                    problems.push(format!(
                        "chat.keys.{action}: \"{c}\" is already the key of {other}"
                    ));
                }
                map.push((*action, c));
            }
            Err(e) => problems.push(format!("chat.keys.{action}: {e}")),
        }
    }
    if problems.is_empty() {
        Ok(map)
    } else {
        Err(problems)
    }
}

/// Problems with `status_items`: an unknown or repeated item.
pub fn check_status_items(items: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if !STATUS_ITEMS.contains(&item.as_str()) {
            problems.push(format!(
                "chat.status_items: unknown item \"{item}\" (items: {})",
                STATUS_ITEMS.join(", ")
            ));
        } else if items[..i].contains(item) {
            problems.push(format!("chat.status_items: \"{item}\" is listed twice"));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(a, k)| ((*a).to_owned(), (*k).to_owned()))
            .collect()
    }

    #[test]
    fn parses_and_prints_chords() {
        for text in [
            "ctrl+t",
            "alt+p",
            "f2",
            "ctrl+alt+x",
            "ctrl+shift+pageup",
            "ctrl+_",
        ] {
            let c = Chord::parse(text).expect(text);
            assert_eq!(c.to_string(), text);
        }
        assert_eq!(
            Chord::parse("Ctrl+T").ok(),
            Chord::parse("ctrl+t").ok(),
            "case-insensitive"
        );
        for bad in [
            "",
            "ctrl+",
            "ctrl+ctrl+t",
            "ctrl+xy",
            "f13",
            "f0",
            "super+t",
        ] {
            assert!(Chord::parse(bad).is_err(), "{bad} should not parse");
        }
    }

    #[test]
    fn fixed_keys() {
        for k in [
            "ctrl+c",
            "ctrl+d",
            "ctrl+j",
            "ctrl+m",
            "ctrl+i",
            "ctrl+[",
            "ctrl+h",
            "alt+b",
            "x",
            "tab",
            "pageup",
            "shift+tab",
        ] {
            assert!(
                Chord::parse(k).map(|c| c.is_fixed()).unwrap_or(false),
                "{k}"
            );
        }
        for k in ["ctrl+t", "f5", "alt+x", "ctrl+pageup"] {
            assert!(
                !Chord::parse(k).map(|c| c.is_fixed()).unwrap_or(true),
                "{k}"
            );
        }
    }

    #[test]
    fn defaults_are_valid() {
        let m = keymap(&BTreeMap::new()).expect("defaults");
        assert_eq!(m.len(), ACTIONS.len());
        assert!(
            check_status_items(
                &STATUS_ITEMS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect::<Vec<_>>()
            )
            .is_empty()
        );
    }

    #[test]
    fn goal_is_a_default_status_item() {
        assert!(STATUS_ITEMS.contains(&"goal"));
        assert!(check_status_items(&["goal".into()]).is_empty());
    }

    #[test]
    fn overrides_apply() {
        let m = keymap(&map(&[("route", "f5")])).expect("valid");
        assert_eq!(m[0], ("route", Chord::parse("f5").expect("f5")));
    }

    #[test]
    fn reports_each_problem() {
        let e = keymap(&map(&[("nope", "f5")])).expect_err("unknown");
        assert!(e[0].contains("chat.keys.nope: unknown action"), "{e:?}");
        let e = keymap(&map(&[("route", "ctrl+")])).expect_err("parse");
        assert!(e[0].contains("chat.keys.route"), "{e:?}");
        let e = keymap(&map(&[("route", "ctrl+c")])).expect_err("fixed");
        assert!(e[0].contains("fixed"), "{e:?}");
        let e = keymap(&map(&[("route", "ctrl+r")])).expect_err("conflict");
        assert!(e[0].contains("already the key of route"), "{e:?}");
        let e = check_status_items(&["route".into(), "nope".into(), "route".into()]);
        assert_eq!(e.len(), 2, "{e:?}");
    }
}
