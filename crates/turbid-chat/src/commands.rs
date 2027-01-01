//! The `/` command menu and the pickers (model, permission mode, route, session, rewind).
//!
//! The menu lists Turbid's own commands first, then what Claude Code's `initialize` answer
//! reports (built-ins, user commands, plugin skills). A Turbid command wins over a Claude Code
//! command of the same name. Matching is fuzzy on the name and the aliases.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use turbid_engine::protocol::InitInfo;

/// Turbid's own commands: name, argument hint, description.
pub const NATIVE: &[(&str, &str, &str)] = &[
    ("model", "[model]", "Choose the model for this session"),
    (
        "permissions",
        "[mode]",
        "Choose the permission mode (also Shift+Tab)",
    ),
    ("resume", "", "Resume an earlier session in this folder"),
    (
        "route",
        "[claude | local[:backend]]",
        "Switch between Claude and a local model (also Ctrl+T)",
    ),
    ("clear", "", "Start a fresh session"),
    ("help", "", "Keys and commands"),
    ("exit", "", "Quit the chat (also Ctrl+D)"),
    ("quit", "", "Quit the chat"),
    (
        "memory",
        "[project | local | user]",
        "Edit a CLAUDE.md memory file in $EDITOR",
    ),
    (
        "add-dir",
        "<path>",
        "Let Claude Code work in another folder too (same session)",
    ),
    ("rename", "<name>", "Name this session (shown in /resume)"),
    (
        "review",
        "[ref]",
        "A local model reviews your uncommitted changes (or the diff against a ref)",
    ),
    ("diff", "", "Changed files against HEAD, with their diffs"),
    (
        "statusline",
        "",
        "What the status bar shows, and how to change it",
    ),
    (
        "stats",
        "",
        "Claude and local use over 14 days (Claude: this folder only)",
    ),
    (
        "btw",
        "<question>",
        "Ask a local model a side question; the answer stays out of the conversation",
    ),
    (
        "handoff",
        "",
        "Start a fresh session from a local model's handoff note",
    ),
    (
        "recap",
        "",
        "A local model sums up where this session stopped",
    ),
    (
        "fork",
        "",
        "Continue this conversation in a new session (the original stays in /resume)",
    ),
    (
        "copy",
        "[N]",
        "Copy the last answer (or the Nth latest) to the clipboard",
    ),
    (
        "loop",
        "[interval] <message> | clear",
        "Send a message again and again (every 10m) until /loop clear",
    ),
    (
        "export",
        "[file]",
        "Write the conversation to a Markdown file",
    ),
    ("status", "", "Version, route, model, session and context"),
    ("hooks", "", "List the hooks your Claude Code settings run"),
    (
        "rewind",
        "",
        "Rewind the files to before an earlier message (also Esc twice)",
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub hint: String,
    /// Where it comes from: `turbid`, `user`, a plugin name; empty for Claude Code built-ins.
    pub tag: String,
    pub native: bool,
}

/// Every command the menu offers.
pub fn entries(init: Option<&InitInfo>) -> Vec<Entry> {
    let mut out: Vec<Entry> = NATIVE
        .iter()
        .map(|(name, hint, desc)| Entry {
            name: (*name).to_owned(),
            aliases: Vec::new(),
            description: (*desc).to_owned(),
            hint: (*hint).to_owned(),
            tag: "turbid".to_owned(),
            native: true,
        })
        .collect();
    if let Some(init) = init {
        for c in &init.commands {
            if out.iter().any(|e| e.name == c.name) {
                continue;
            }
            let tag = c
                .description_ending
                .as_deref()
                .map(|e| {
                    e.trim()
                        .trim_start_matches('(')
                        .trim_end_matches(')')
                        .trim()
                })
                .unwrap_or_default()
                .to_owned();
            out.push(Entry {
                name: c.name.clone(),
                aliases: c.aliases.clone(),
                description: c.description.clone(),
                hint: c.argument_hint.clone(),
                tag,
                native: false,
            });
        }
    }
    out
}

/// Fuzzy score of `query` against `text`, or `None` when it does not match.
pub fn score(matcher: &mut Matcher, query: &str, text: &str) -> Option<u32> {
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    pattern.score(Utf32Str::new(text, &mut buf), matcher)
}

/// Indexes into `entries` that match `query` (the text after `/`), best first. An exact name
/// or alias comes first; an empty query keeps the order.
pub fn filter(entries: &[Entry], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..entries.len()).collect();
    }
    let mut m = Matcher::new(Config::DEFAULT);
    let mut scored: Vec<(u32, usize)> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let exact = e.name == query || e.aliases.iter().any(|a| a == query);
            let prefix = e.name.starts_with(query);
            let best = std::iter::once(&e.name)
                .chain(&e.aliases)
                .filter_map(|t| score(&mut m, query, t))
                .max()?;
            let bonus = if exact {
                1_000_000
            } else if prefix {
                100_000
            } else {
                0
            };
            Some((best + bonus, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, i)| i).collect()
}

/// `/name args` split into name and trimmed args; `None` unless `text` starts with `/` and a
/// name follows.
pub fn parse(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim_start().strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some((name, rest[end..].trim()))
}

/// What a picker chooses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickKind {
    Model,
    Permission,
    Route,
    Session,
    Rewind,
    History,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickItem {
    pub label: String,
    pub detail: String,
    pub value: String,
    /// Shown but cannot be chosen; `detail` says why.
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picker {
    pub kind: PickKind,
    pub title: String,
    pub items: Vec<PickItem>,
    pub query: String,
    /// Index into `visible()`.
    pub selected: usize,
}

impl Picker {
    pub fn new(kind: PickKind, title: &str, items: Vec<PickItem>) -> Self {
        Self {
            kind,
            title: title.to_owned(),
            items,
            query: String::new(),
            selected: 0,
        }
    }

    /// Indexes of the items matching the typed query, best first.
    pub fn visible(&self) -> Vec<usize> {
        if self.query.is_empty() {
            return (0..self.items.len()).collect();
        }
        let mut m = Matcher::new(Config::DEFAULT);
        let mut scored: Vec<(u32, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, it)| {
                let text = format!("{} {}", it.label, it.detail);
                score(&mut m, &self.query, &text).map(|s| (s, i))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, i)| i).collect()
    }

    pub fn current(&self) -> Option<&PickItem> {
        self.visible()
            .get(self.selected)
            .and_then(|&i| self.items.get(i))
    }

    pub fn up(&mut self) {
        let n = self.visible().len();
        if n > 0 {
            self.selected = (self.selected + n - 1) % n;
        }
    }

    pub fn down(&mut self) {
        let n = self.visible().len();
        if n > 0 {
            self.selected = (self.selected + 1) % n;
        }
    }

    pub fn type_char(&mut self, c: char) {
        self.query.push(c);
        self.selected = 0;
    }

    pub fn backspace(&mut self) {
        self.query.pop();
        self.selected = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbid_engine::protocol::CommandInfo;

    fn init() -> InitInfo {
        InitInfo {
            commands: vec![
                CommandInfo {
                    name: "compact".into(),
                    description: "Compact the conversation".into(),
                    builtin: true,
                    ..CommandInfo::default()
                },
                CommandInfo {
                    name: "model".into(),
                    description: "Claude Code's own".into(),
                    ..CommandInfo::default()
                },
                CommandInfo {
                    name: "phase-gate".into(),
                    description: "Run the gate".into(),
                    aliases: vec!["gate".into()],
                    description_ending: Some(" (fleetmates)".into()),
                    argument_hint: "<target>".into(),
                    ..CommandInfo::default()
                },
            ],
            ..InitInfo::default()
        }
    }

    #[test]
    fn turbid_commands_win_and_plugins_are_tagged() {
        let e = entries(Some(&init()));
        let model: Vec<_> = e.iter().filter(|x| x.name == "model").collect();
        assert_eq!(model.len(), 1);
        assert!(model[0].native);
        let gate = e.iter().find(|x| x.name == "phase-gate").unwrap();
        assert_eq!(gate.tag, "fleetmates");
        assert_eq!(gate.hint, "<target>");
    }

    #[test]
    fn fuzzy_on_names_and_aliases_exact_first() {
        let e = entries(Some(&init()));
        let names =
            |q: &str| -> Vec<String> { filter(&e, q).iter().map(|&i| e[i].name.clone()).collect() };
        assert_eq!(names("gate")[0], "phase-gate");
        assert_eq!(names("cmp")[0], "compact");
        assert_eq!(names("re")[0], "resume");
        assert!(names("zzzz").is_empty());
        assert_eq!(filter(&e, "").len(), e.len());
    }

    #[test]
    fn parse_splits_name_and_args() {
        assert_eq!(parse("/route local:qwen "), Some(("route", "local:qwen")));
        assert_eq!(parse("/help"), Some(("help", "")));
        assert_eq!(parse("/usr/bin/ls is a path"), None);
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("/"), None);
    }

    #[test]
    fn picker_filters_and_wraps() {
        let mut p = Picker::new(
            PickKind::Model,
            "Model",
            ["opus", "sonnet", "haiku"]
                .iter()
                .map(|s| PickItem {
                    label: (*s).into(),
                    detail: String::new(),
                    value: (*s).into(),
                    disabled: false,
                })
                .collect(),
        );
        p.up();
        assert_eq!(p.current().unwrap().value, "haiku");
        p.type_char('s');
        p.type_char('o');
        assert_eq!(p.current().unwrap().value, "sonnet");
    }
}
