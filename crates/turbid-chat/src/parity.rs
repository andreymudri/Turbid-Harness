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

/// The editor to run: `$VISUAL`, then `$EDITOR`, then `vi`, through `sh` as git does, so the
/// variable's own quoting and arguments work (`code --wait`, a path with spaces in quotes). The
/// file goes last, as `$1`. On Windows the default is Notepad, `sh` is Git Bash, and a variable
/// that is just the path of a program is run as it is.
pub fn editor(visual: Option<&str>, editor: Option<&str>) -> Vec<String> {
    let pick = [visual, editor]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|v| !v.is_empty());
    let sh = match (pick, turbid_core::platform::shell()) {
        (None, _) if cfg!(windows) => return vec!["notepad.exe".to_owned()],
        (Some(p), _) if cfg!(windows) && Path::new(p).is_file() => return vec![p.to_owned()],
        (_, turbid_core::platform::Shell::Posix(sh)) => sh.display().to_string(),
        (p, turbid_core::platform::Shell::Cmd) => {
            return p
                .unwrap_or("notepad.exe")
                .split_whitespace()
                .map(str::to_owned)
                .collect();
        }
    };
    vec![
        sh,
        "-c".to_owned(),
        format!("{} \"$1\"", pick.unwrap_or("vi")),
        "sh".to_owned(),
    ]
}

/// A path the user typed: `~` and `~/…` from the home folder, anything else from `cwd`
/// (absolute paths stay as they are).
pub fn resolve_path(cwd: &Path, home: Option<&Path>, typed: &str) -> PathBuf {
    match (typed, home) {
        ("~", Some(h)) => h.to_path_buf(),
        (t, Some(h)) if t.starts_with("~/") || (cfg!(windows) && t.starts_with("~\\")) => {
            h.join(&t[2..])
        }
        (t, _) => cwd.join(t),
    }
}

/// Write a new file only this user can read (0600). An existing file or link there is left
/// alone (`AlreadyExists`): a transcript can hold secrets, and must not replace anything.
pub fn write_new_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use turbid_core::fsutil::OpenOptionsExt as _;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)
}

/// The bytes that notify through the terminal: the bell, and one desktop notification, OSC 777
/// for the terminals that know only that one (foot, rxvt), else OSC 9; terminals that know both
/// would show two. Control characters are taken out of `text`.
pub fn notification(text: &str, term: &str) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control()).take(120).collect();
    if term.starts_with("foot") || term.contains("rxvt") {
        format!("\x07\x1b]777;notify;Turbid;{clean}\x07")
    } else {
        format!("\x07\x1b]9;Turbid: {clean}\x07")
    }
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
        Kind::Thinking { .. } | Kind::Unsupported { .. } | Kind::TakenBack => {}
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

    #[cfg(windows)]
    #[test]
    fn the_editor_on_windows() {
        assert_eq!(editor(None, Some(" ")), ["notepad.exe"]);
        // The path of a program, with its spaces and backslashes, is not for the shell.
        let exe = std::env::current_exe().unwrap().display().to_string();
        assert_eq!(editor(Some(&exe), None), [exe]);
        assert_eq!(
            editor(Some("code --wait"), None)[1..3],
            ["-c", "code --wait \"$1\""]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_editor_follows_visual_then_editor_then_vi() {
        assert_eq!(
            editor(Some("code --wait"), Some("nano")),
            ["sh", "-c", "code --wait \"$1\"", "sh"]
        );
        assert_eq!(editor(Some("  "), Some("nano"))[2], "nano \"$1\"");
        assert_eq!(editor(None, None)[2], "vi \"$1\"");
    }

    #[test]
    fn a_quoted_editor_path_with_spaces_runs() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("my editor");
        std::fs::write(&bin, "#!/bin/sh\necho \"$1\" > \"$2\"\n").unwrap();
        std::process::Command::new("chmod")
            .arg("+x")
            .arg(&bin)
            .status()
            .unwrap();
        let file = dir.path().join("f.md");
        let ed = format!("'{}' 'two words'", turbid_core::platform::slashed(&bin));
        let argv = editor(Some(&ed), None);
        let ok = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .arg(&file)
            .status()
            .unwrap();
        assert!(ok.success());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two words\n");
    }

    #[test]
    fn typed_paths() {
        let (cwd, home) = (Path::new("/p"), Some(Path::new("/h")));
        assert_eq!(resolve_path(cwd, home, "~/n.md"), Path::new("/h/n.md"));
        assert_eq!(resolve_path(cwd, home, "~"), Path::new("/h"));
        assert_eq!(resolve_path(cwd, home, "n.md"), Path::new("/p/n.md"));
        assert_eq!(resolve_path(cwd, home, "/abs"), Path::new("/abs"));
        assert_eq!(resolve_path(cwd, None, "~/n"), Path::new("/p/~/n"));
    }

    #[cfg(unix)]
    #[test]
    fn an_export_is_private_and_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("e.md");
        write_new_private(&p, b"secret").unwrap();
        let mode = turbid_core::fsutil::mode_of(&std::fs::metadata(&p).unwrap());
        assert!(mode.is_none_or(|m| m == 0o600));
        let err = write_new_private(&p, b"again").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        // A link planted where the export goes: its target is not written.
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let link = dir.path().join("link.md");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(write_new_private(&link, b"x").is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[test]
    fn one_notification_per_event() {
        let n = notification("done\x1b]0;x\x07", "xterm-256color");
        assert_eq!(n, "\x07\x1b]9;Turbid: done]0;x\x07");
        assert!(notification("done", "foot").contains("]777;notify;Turbid;done"));
        assert!(!notification("done", "foot").contains("]9;"));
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
