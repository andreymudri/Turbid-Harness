//! Incidents: things Turbid failed to handle (ADR-013). Implemented by plan task T3.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Incident {
    /// Stable id derived from `kind` + `signature`, e.g. `i-3f2a9c1e`.
    pub id: String,
    pub kind: IncidentKind,
    /// What identifies "the same problem", e.g. the unknown field name.
    pub signature: String,
    pub title: String,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    pub count: u32,
    pub versions: Versions,
    /// Redacted fixture (no prompt text), JSON.
    pub fixture: Option<serde_json::Value>,
    pub state: IncidentState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentKind {
    UnknownField,
    UnparsedEvent,
    BackendError,
    Panic,
    VaultError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentState {
    Open,
    Drafted,
    Fixed,
    Dismissed,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Versions {
    pub turbid: String,
    pub claude_code: Option<String>,
    pub backend: Option<String>,
}

/// One JSON file per incident in `dir`; recording the same signature again bumps `count`.
pub struct IncidentLog {
    pub dir: PathBuf,
}

impl IncidentLog {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }
    pub fn record(
        &self,
        _kind: IncidentKind,
        _signature: &str,
        _title: &str,
        _versions: Versions,
        _fixture: Option<serde_json::Value>,
    ) -> anyhow::Result<Incident> {
        todo!("plan task T3")
    }
    pub fn list(&self) -> anyhow::Result<Vec<Incident>> {
        todo!("plan task T3")
    }
    pub fn set_state(&self, _id: &str, _state: IncidentState) -> anyhow::Result<()> {
        todo!("plan task T3")
    }
}
