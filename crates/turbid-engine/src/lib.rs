//! Turbid's engine: Claude Code run headless over stream-json (spec:
//! `docs/specs/2026-12-12-turbid-chat-design.md`).
//!
//! [`protocol`] parses and builds the JSON lines, [`driver`] owns the child process,
//! [`journal`] keeps user messages until Claude Code has them, and [`supervisor`] decides when
//! and how a crashed child comes back. Nothing here touches the terminal.

pub mod driver;
pub mod journal;
pub mod protocol;
pub mod supervisor;

pub use driver::{EngineConfig, EngineEvent, EngineHandle, HEADLESS_ARGS, LaunchSpec, start};
pub use journal::{Journal, OpenChat};

/// The Claude Code versions Turbid's chat was tested against: `>=2.1.346,<2.2`.
pub const CLAUDE_TESTED: ((u64, u64, u64), (u64, u64)) = ((2, 1, 346), (2, 2));

/// `major.minor.patch` at the start of `claude --version` output (`2.1.346 (Claude Code)`).
pub fn parse_claude_version(out: &str) -> Option<(u64, u64, u64)> {
    let word = out.split_whitespace().next()?;
    let mut parts = word.split('.').map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u64>()
            .ok()
    });
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// [`CLAUDE_TESTED`] as text: `>=2.1.346,<2.2`.
pub fn claude_tested_range() -> String {
    let ((lmaj, lmin, lpat), (umaj, umin)) = CLAUDE_TESTED;
    format!(">={lmaj}.{lmin}.{lpat},<{umaj}.{umin}")
}

/// A warning when `version` is outside [`CLAUDE_TESTED`] (or unreadable); `None` inside it.
pub fn untested_claude_note(version: &str) -> Option<String> {
    let ((lmaj, lmin, lpat), (umaj, umin)) = CLAUDE_TESTED;
    let range = claude_tested_range();
    match parse_claude_version(version) {
        Some(v) if v >= (lmaj, lmin, lpat) && (v.0, v.1) < (umaj, umin) => None,
        Some(v) if v < (lmaj, lmin, lpat) => Some(format!(
            "Claude Code {version} is older than the chat needs ({range}); update it with `claude update`"
        )),
        Some(_) => Some(format!(
            "Claude Code {version} is newer than the chat was tested with ({range}); if it misbehaves, `turbid run --claude-ui` opens Claude Code's own interface"
        )),
        None => Some(format!(
            "could not read a version from Claude Code ({version}); the chat is tested with {range}"
        )),
    }
}
