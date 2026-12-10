//! Small shared value types.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Claude Code's `x-claude-code-request-class`, plus `Mcp` for calls that come through
/// Turbid's own MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestClass {
    Main,
    Subagent,
    Workflow,
    Compaction,
    Auxiliary,
    Mcp,
}

/// Scheduling priority on a local backend (ADR-018). Lower runs first.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    /// A local agent or MCP call a person is waiting on.
    Interactive = 0,
    /// Compaction: blocks the session, but not typed by a person.
    Compaction = 1,
    /// Titles, summaries and other background work.
    Background = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Local,
    Claude,
}

/// A route target written as `local:<backend>` or `claude:<alias>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, JsonSchema)]
#[schemars(with = "String")]
pub struct Target {
    pub kind: TargetKind,
    pub name: String,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid target `{0}`: expected `local:<backend>` or `claude:<alias>`")]
pub struct TargetParseError(pub String);

impl FromStr for Target {
    type Err = TargetParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (kind, name) = s
            .split_once(':')
            .ok_or_else(|| TargetParseError(s.to_owned()))?;
        let kind = match kind {
            "local" => TargetKind::Local,
            "claude" => TargetKind::Claude,
            _ => return Err(TargetParseError(s.to_owned())),
        };
        if name.is_empty() || name.contains(char::is_whitespace) {
            return Err(TargetParseError(s.to_owned()));
        }
        Ok(Target {
            kind,
            name: name.to_owned(),
        })
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            TargetKind::Local => "local",
            TargetKind::Claude => "claude",
        };
        write!(f, "{kind}:{}", self.name)
    }
}

impl Serialize for Target {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Target {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_round_trips() {
        let t: Target = "local:qwen8b".parse().unwrap();
        assert_eq!(t.kind, TargetKind::Local);
        assert_eq!(t.to_string(), "local:qwen8b");
        assert!("spark".parse::<Target>().is_err());
        assert!("gpu:x".parse::<Target>().is_err());
        assert!("local:".parse::<Target>().is_err());
    }
}
