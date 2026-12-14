//! Claude Code features its headless mode refuses ("isn't available in this environment"),
//! done by Turbid itself: `/memory`, `/add-dir`, `/export`, `/status`, `/hooks`, `!` shell
//! commands, Ctrl+G and the end-of-turn notification. Pure helpers; `run.rs` does the I/O.

use crate::transcript::{Block, Kind, Transcript};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Which CLAUDE.md `/memory` opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Memory {
    /// `./CLAUDE.md`, shared with the team.
    Project,
    /// `./CLAUDE.local.md`, this machine only.
    Local,
    /// `~/.claude/CLAUDE.md`, every project.
    User,
}

impl Memory {
    pub fn parse(arg: &str) -> Option<Self> {
        match arg.trim() {
            "" | "project" => Some(Self::Project),
            "local" => Some(Self::Local),
            "user" => Some(Self::User),
            _ => None,
        }
    }

    /// The file, given the project folder and Claude Code's config folder.
    pub fn path(self, cwd: &Path, claude_dir: &Path) -> PathBuf {
        match self {
            Self::Project => cwd.join("CLAUDE.md"),
            Self::Local => cwd.join("CLAUDE.local.md"),
            Self::User => claude_dir.join("CLAUDE.md"),
        }
    }
}

/// Claude Code commands its headless mode refuses that Turbid does not do, and why.
pub const NOT_IN_TURBID: &[(&str, &str)] = &[
    (
        "vim",
        "Vim keys for the input are not in Turbid; the input has Emacs keys (Ctrl+A/E/U/W, Alt+B/F).",
    ),
    (
        "statusline",
        "Turbid draws its own status bar (route, model, mode, context); Claude Code's status line \
         command does not run in the chat.",
    ),
    (
        "terminal-setup",
        "Nothing to set up: Turbid reads Shift+Enter from terminals with the kitty keyboard \
         protocol, and Ctrl+J or a trailing \\ make a new line everywhere.",
    ),
    (
        "bashes",
        "Claude Code's headless mode does not report background shells; ask Claude about them, \
         or use `turbid run --claude-ui`.",
    ),
];

/// The editor to run: `$VISUAL`, then `$EDITOR`, then `vi`, split on whitespace like a shell
/// would for a plain command (`code --wait` works).
pub fn editor(visual: Option<&str>, editor: Option<&str>) -> Vec<String> {
    let pick = [visual, editor]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|v| !v.is_empty())
        .unwrap_or("vi");
    pick.split_whitespace().map(str::to_owned).collect()
}

/// What a `!` command adds to the next message, the way Claude Code records it.
pub fn shell_context(cmd: &str, output: &str, code: Option<i32>) -> String {
    let mut s = format!("<bash-input>{cmd}</bash-input>\n<bash-stdout>{output}</bash-stdout>");
    if let Some(c) = code.filter(|c| *c != 0) {
        s.push_str(&format!("\n<bash-exit-code>{c}</bash-exit-code>"));
    }
    s
}

/// The most of a `!` command's output kept (the rest is cut, and says so).
pub const SHELL_MAX: usize = 30_000;

/// Cut `out` to [`SHELL_MAX`] bytes on a character boundary.
pub fn cap(out: &str) -> String {
    if out.len() <= SHELL_MAX {
        return out.to_owned();
    }
    let mut end = SHELL_MAX;
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… ({} more bytes cut)", &out[..end], out.len() - end)
}

/// The conversation as Markdown, for `/export`: prompts, answers, tool calls with their
/// output, notices. Thinking is left out, as Claude Code's export does.
pub fn export(t: &Transcript) -> String {
    let mut out = String::from("# Turbid conversation\n");
    for b in &t.blocks {
        block(&mut out, b, 0);
    }
    out
}

fn block(out: &mut String, b: &Block, depth: usize) {
    let quote = "> ".repeat(depth);
    let push = |out: &mut String, text: &str| {
        for l in text.lines() {
            out.push_str(&quote);
            out.push_str(l);
            out.push('\n');
        }
    };
    match &b.kind {
        Kind::Turn(info) => {
            out.push_str(&format!("\n---\n\n## Turn {} · {}\n\n", info.n, info.label));
        }
        Kind::User { text, dropped, .. } => {
            out.push_str(&format!(
                "\n{quote}**You{}:**\n\n",
                if *dropped { " (not sent)" } else { "" }
            ));
            push(out, text);
        }
        Kind::Assistant { text, .. } => {
            out.push_str(&format!("\n{quote}**Claude:**\n\n"));
            push(out, text);
        }
        Kind::Tool(tool) => {
            let input = match &tool.input {
                Value::Null => String::new(),
                v => serde_json::to_string(v).unwrap_or_default(),
            };
            out.push_str(&format!("\n{quote}**Tool `{}`** `{input}`\n", tool.name));
            if let Some((text, error)) = &tool.output {
                out.push_str(&format!(
                    "\n{quote}```{}\n",
                    if *error { "text error" } else { "text" }
                ));
                push(out, text);
                out.push_str(&format!("{quote}```\n"));
            }
            for c in &tool.children {
                block(out, c, depth + 1);
            }
        }
        Kind::Notice { text, .. } => {
            out.push('\n');
            push(out, &format!("_{}_", text.replace('\n', " ")));
        }
        Kind::Thinking { .. } | Kind::Unsupported { .. } => {}
    }
}

/// `/hooks`: each settings file's hooks, one line per event, matcher and command.
pub fn hooks(files: &[(String, Option<Value>)]) -> String {
    let mut lines = Vec::new();
    for (label, v) in files {
        let Some(hooks) = v
            .as_ref()
            .and_then(|v| v.get("hooks"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        for (event, groups) in hooks {
            for g in groups.as_array().into_iter().flatten() {
                let matcher = g.get("matcher").and_then(Value::as_str).unwrap_or("*");
                let matcher = if matcher.is_empty() { "*" } else { matcher };
                for h in g
                    .get("hooks")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let what = h
                        .get("command")
                        .and_then(Value::as_str)
                        .or_else(|| h.get("prompt").and_then(Value::as_str))
                        .unwrap_or("?");
                    lines.push(format!("{event} [{matcher}] {what}  ({label})"));
                }
            }
        }
    }
    if lines.is_empty() {
        "No hooks in your Claude Code settings (user, project and local). Plugins may add their \
         own; Claude Code runs them as usual."
            .to_owned()
    } else {
        format!(
            "Hooks Claude Code runs in this project (read-only; edit the settings files to \
             change them):\n{}",
            lines.join("\n")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_editor_follows_visual_then_editor_then_vi() {
        assert_eq!(
            editor(Some("code --wait"), Some("nano")),
            ["code", "--wait"]
        );
        assert_eq!(editor(Some("  "), Some("nano")), ["nano"]);
        assert_eq!(editor(None, None), ["vi"]);
    }

    #[test]
    fn memory_files() {
        let (cwd, home) = (Path::new("/p"), Path::new("/h/.claude"));
        assert_eq!(
            Memory::parse("").unwrap().path(cwd, home),
            Path::new("/p/CLAUDE.md")
        );
        assert_eq!(
            Memory::parse("local").unwrap().path(cwd, home),
            Path::new("/p/CLAUDE.local.md")
        );
        assert_eq!(
            Memory::parse("user").unwrap().path(cwd, home),
            Path::new("/h/.claude/CLAUDE.md")
        );
        assert!(Memory::parse("team").is_none());
    }

    #[test]
    fn shell_context_and_cap() {
        assert_eq!(
            shell_context("ls", "a\n", Some(0)),
            "<bash-input>ls</bash-input>\n<bash-stdout>a\n</bash-stdout>"
        );
        assert!(
            shell_context("false", "", Some(1)).ends_with("<bash-exit-code>1</bash-exit-code>")
        );
        let long = "é".repeat(SHELL_MAX);
        let c = cap(&long);
        assert!(c.len() < long.len() && c.contains("more bytes cut"));
        assert_eq!(cap("short"), "short");
    }

    #[test]
    fn hooks_are_listed_per_event_and_file() {
        let user = json!({"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard.sh"}]}],
                                    "Stop": [{"hooks": [{"type": "command", "command": "notify"}]}]}});
        let text = hooks(&[("user".into(), Some(user)), ("project".into(), None)]);
        assert!(
            text.contains("PreToolUse [Bash] guard.sh  (user)"),
            "{text}"
        );
        assert!(text.contains("Stop [*] notify  (user)"), "{text}");
        assert!(hooks(&[]).starts_with("No hooks"));
    }
}
