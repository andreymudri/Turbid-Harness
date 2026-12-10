//! SQLite trace store (ADR-009). Implemented by plan task T3.

use crate::protocol::TraceRecord;
use std::path::Path;

pub struct TraceStore {
    _conn: rusqlite::Connection,
}

impl TraceStore {
    /// Open or create the database and run migrations.
    pub fn open(_path: &Path) -> anyhow::Result<Self> {
        todo!("plan task T3")
    }
    pub fn insert(&self, _record: &TraceRecord) -> anyhow::Result<()> {
        todo!("plan task T3")
    }
    /// Newest first.
    pub fn recent(&self, _limit: u32) -> anyhow::Result<Vec<TraceRecord>> {
        todo!("plan task T3")
    }
    /// Delete rows older than `days`; returns how many were removed.
    pub fn prune(&self, _days: u32) -> anyhow::Result<usize> {
        todo!("plan task T3")
    }
    /// Totals since `since_ms`, for the TUI "Today" panel.
    pub fn totals(&self, _since_ms: i64) -> anyhow::Result<Totals> {
        todo!("plan task T3")
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub requests: u64,
    pub local_requests: u64,
    pub local_tokens: u64,
    pub cost_avoided_usd: f64,
    pub escalations: u64,
    pub repaired: u64,
}
