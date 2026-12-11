//! Command risk (stub, filled by a later task): will hold a deterministic classifier that
//! rates a `Bash` tool call from a local model as `safe`, `caution` or `destructive` by blast
//! radius rather than by command name, so the proxy can block or flag it per
//! `command_risk.action`; traces are to carry only the category, level and a hash label,
//! never the command (ADR-009).
//! Design adapted from jcode's `crates/jcode-command-risk` (MIT, (c) 2025 Jeremy Huang).
