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
pub use journal::Journal;
