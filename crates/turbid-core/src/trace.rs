//! SQLite trace store (ADR-009). Implemented by plan task T3.
//!
//! Metadata only: one row per [`TraceRecord`], never prompt or response text. The store is
//! `Send` but not `Sync`; callers share it behind a `Mutex`.

use crate::protocol::{Signals, TraceRecord, Verdict};
use crate::types::RequestClass;
use anyhow::Context as _;
use rusqlite::{OptionalExtension as _, Row, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::Path;

const COLUMNS: &str = "id, ts_ms, session, class, agent_type, origin, target, rule, reason, \
    tokens_in, tokens_out, ttft_ms, duration_ms, verdict, detail, escalated_to, cost_avoided_usd, \
    guard, signals";

pub struct TraceStore {
    conn: rusqlite::Connection,
}

impl TraceStore {
    /// Open or create the database and run migrations.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            crate::fsutil::create_private_dir(parent)?;
        }
        // Create the file 0600 before SQLite opens it; its -wal and -shm files copy that mode.
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(crate::fsutil::PRIVATE_FILE)
                .open(path)
                .with_context(|| {
                    format!(
                        "could not create the trace database {}; check that the directory is writable",
                        path.display()
                    )
                })?;
            crate::fsutil::set_mode(path, crate::fsutil::PRIVATE_FILE)?;
        }
        let conn = rusqlite::Connection::open(path).with_context(|| {
            format!(
                "could not open the trace database {}; check its permissions or move it aside",
                path.display()
            )
        })?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        let store = Self { conn };
        store.migrate().with_context(|| {
            format!(
                "could not prepare the trace database {}; move it aside and restart",
                path.display()
            )
        })?;
        Ok(store)
    }

    fn migrate(&self) -> anyhow::Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            self.conn.execute_batch(
                "BEGIN;
                CREATE TABLE IF NOT EXISTS traces (
                    id TEXT PRIMARY KEY NOT NULL,
                    ts_ms INTEGER NOT NULL,
                    session TEXT,
                    class TEXT NOT NULL,
                    agent_type TEXT,
                    origin TEXT,
                    target TEXT NOT NULL,
                    rule TEXT,
                    reason TEXT NOT NULL,
                    tokens_in INTEGER NOT NULL,
                    tokens_out INTEGER NOT NULL,
                    ttft_ms INTEGER,
                    duration_ms INTEGER NOT NULL,
                    verdict TEXT NOT NULL,
                    detail TEXT,
                    escalated_to TEXT,
                    cost_avoided_usd REAL NOT NULL
                );
                CREATE INDEX IF NOT EXISTS traces_ts_ms ON traces (ts_ms);
                PRAGMA user_version = 1;
                COMMIT;",
            )?;
        }
        if version < 2 {
            self.conn.execute_batch(
                "BEGIN;
                ALTER TABLE traces ADD COLUMN guard TEXT;
                PRAGMA user_version = 2;
                COMMIT;",
            )?;
        }
        if version < 3 {
            self.conn.execute_batch(
                "BEGIN;
                ALTER TABLE traces ADD COLUMN signals TEXT;
                PRAGMA user_version = 3;
                COMMIT;",
            )?;
        }
        Ok(())
    }

    pub fn insert(&self, r: &TraceRecord) -> anyhow::Result<()> {
        self.conn.execute(
            &format!(
                "INSERT OR REPLACE INTO traces ({COLUMNS}) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)"
            ),
            params![
                r.id,
                r.ts_ms,
                r.session,
                enum_str(&r.class)?,
                r.agent_type,
                r.origin,
                r.target,
                r.rule,
                r.reason,
                r.tokens_in,
                r.tokens_out,
                r.ttft_ms,
                r.duration_ms,
                enum_str(&r.verdict)?,
                r.detail,
                r.escalated_to,
                r.cost_avoided_usd,
                r.guard,
                signals_json(&r.signals)?,
            ],
        )?;
        Ok(())
    }
    /// Newest first.
    pub fn recent(&self, limit: u32) -> anyhow::Result<Vec<TraceRecord>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM traces ORDER BY ts_ms DESC, rowid DESC LIMIT ?1"
        ))?;
        let rows = stmt.query_map([limit], from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
    /// Delete rows older than `days`; returns how many were removed.
    pub fn prune(&self, days: u32) -> anyhow::Result<usize> {
        let cutoff = now_ms() - i64::from(days) * 86_400_000;
        Ok(self
            .conn
            .execute("DELETE FROM traces WHERE ts_ms < ?1", [cutoff])?)
    }
    /// Totals since `since_ms`, for the TUI "Today" panel.
    pub fn totals(&self, since_ms: i64) -> anyhow::Result<Totals> {
        self.totals_between(since_ms, i64::MAX)
    }

    /// Totals of the traces at or after `from_ms` and before `to_ms` (one day of `/stats`).
    pub fn totals_between(&self, from_ms: i64, to_ms: i64) -> anyhow::Result<Totals> {
        let t = self.conn.query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(target LIKE 'local:%'), 0),
                COALESCE(SUM(CASE WHEN target LIKE 'local:%' THEN tokens_in + tokens_out ELSE 0 END), 0),
                COALESCE(SUM(cost_avoided_usd), 0.0),
                COALESCE(SUM(verdict = 'escalated'), 0),
                COALESCE(SUM(verdict = 'repaired'), 0)
             FROM traces WHERE ts_ms >= ?1 AND ts_ms < ?2",
            [from_ms, to_ms],
            |r| {
                Ok(Totals {
                    requests: r.get::<_, i64>(0)? as u64,
                    local_requests: r.get::<_, i64>(1)? as u64,
                    local_tokens: r.get::<_, i64>(2)? as u64,
                    cost_avoided_usd: r.get(3)?,
                    escalations: r.get::<_, i64>(4)? as u64,
                    repaired: r.get::<_, i64>(5)? as u64,
                })
            },
        )?;
        Ok(t)
    }
    /// [`Self::totals_between`] for each interval `starts[i]..starts[i + 1]` (the last ends
    /// at `end`), in one query. `starts` must be increasing.
    pub fn totals_for(&self, starts: &[i64], end: i64) -> anyhow::Result<Vec<Totals>> {
        let mut out = vec![Totals::default(); starts.len()];
        let Some(&first) = starts.first() else {
            return Ok(out);
        };
        // The interval index: the number of later starts at or before ts_ms.
        let mut bucket = String::from("0");
        for k in 1..starts.len() {
            bucket.push_str(&format!(" + (ts_ms >= ?{})", k + 2));
        }
        let sql = format!(
            "SELECT
                {bucket} AS b,
                COUNT(*),
                COALESCE(SUM(target LIKE 'local:%'), 0),
                COALESCE(SUM(CASE WHEN target LIKE 'local:%' THEN tokens_in + tokens_out ELSE 0 END), 0),
                COALESCE(SUM(cost_avoided_usd), 0.0),
                COALESCE(SUM(verdict = 'escalated'), 0),
                COALESCE(SUM(verdict = 'repaired'), 0)
             FROM traces WHERE ts_ms >= ?1 AND ts_ms < ?2 GROUP BY b"
        );
        let mut params = vec![first, end];
        params.extend_from_slice(&starts[1..]);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                Totals {
                    requests: r.get::<_, i64>(1)? as u64,
                    local_requests: r.get::<_, i64>(2)? as u64,
                    local_tokens: r.get::<_, i64>(3)? as u64,
                    cost_avoided_usd: r.get(4)?,
                    escalations: r.get::<_, i64>(5)? as u64,
                    repaired: r.get::<_, i64>(6)? as u64,
                },
            ))
        })?;
        for row in rows {
            let (b, t) = row?;
            if let Some(slot) = usize::try_from(b).ok().and_then(|b| out.get_mut(b)) {
                *slot = t;
            }
        }
        Ok(out)
    }

    pub fn by_id(&self, id: &str) -> anyhow::Result<Option<TraceRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM traces WHERE id = ?1"),
                [id],
                from_row,
            )
            .optional()?)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The serde (snake_case) name of a unit enum variant.
fn enum_str<T: Serialize>(v: &T) -> anyhow::Result<String> {
    match serde_json::to_value(v)? {
        serde_json::Value::String(s) => Ok(s),
        other => anyhow::bail!("expected a string enum, got {other}"),
    }
}

fn enum_from<T: DeserializeOwned>(row: &Row<'_>, idx: usize) -> rusqlite::Result<T> {
    let s: String = row.get(idx)?;
    serde_json::from_value(serde_json::Value::String(s)).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))
    })
}

/// `None` for default signals, so rows without any signal keep a NULL column.
fn signals_json(s: &Signals) -> anyhow::Result<Option<String>> {
    if *s == Signals::default() {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string(s)?))
}

fn signals_from(row: &Row<'_>, idx: usize) -> rusqlite::Result<Signals> {
    let raw: Option<String> = row.get(idx)?;
    match raw {
        None => Ok(Signals::default()),
        Some(text) => serde_json::from_str(&text).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))
        }),
    }
}

fn from_row(row: &Row<'_>) -> rusqlite::Result<TraceRecord> {
    Ok(TraceRecord {
        id: row.get(0)?,
        ts_ms: row.get(1)?,
        session: row.get(2)?,
        class: enum_from::<RequestClass>(row, 3)?,
        agent_type: row.get(4)?,
        origin: row.get(5)?,
        target: row.get(6)?,
        rule: row.get(7)?,
        reason: row.get(8)?,
        tokens_in: row.get(9)?,
        tokens_out: row.get(10)?,
        ttft_ms: row.get(11)?,
        duration_ms: row.get(12)?,
        verdict: enum_from::<Verdict>(row, 13)?,
        detail: row.get(14)?,
        escalated_to: row.get(15)?,
        cost_avoided_usd: row.get(16)?,
        guard: row.get(17)?,
        signals: signals_from(row, 18)?,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct Totals {
    pub requests: u64,
    pub local_requests: u64,
    pub local_tokens: u64,
    pub cost_avoided_usd: f64,
    pub escalations: u64,
    pub repaired: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Verdict;
    use crate::types::RequestClass;

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    fn rec(id: &str, ts_ms: i64, target: &str, verdict: Verdict) -> TraceRecord {
        TraceRecord {
            id: id.into(),
            ts_ms,
            session: Some("s1".into()),
            class: RequestClass::Subagent,
            agent_type: Some("Explore".into()),
            origin: None,
            target: target.into(),
            rule: Some("routes[0]".into()),
            reason: "matched".into(),
            tokens_in: 100,
            tokens_out: 20,
            ttft_ms: Some(30),
            duration_ms: 400,
            verdict,
            detail: None,
            escalated_to: None,
            cost_avoided_usd: 0.5,
            guard: None,
            signals: Default::default(),
        }
    }

    fn assert_send<T: Send>() {}

    #[test]
    fn store_is_send() {
        assert_send::<TraceStore>();
    }

    #[test]
    fn database_and_new_data_dir_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let path = data.join("traces.db");
        let store = TraceStore::open(&path).unwrap();
        assert_eq!(mode(&data), 0o700);
        assert_eq!(mode(&path), 0o600);
        drop(store);
        // An existing database is tightened on open.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        TraceStore::open(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn open_creates_parent_dirs_and_sets_wal_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/traces.db");
        let store = TraceStore::open(&path).unwrap();
        assert!(path.exists());
        let mode: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let v: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 3);
        drop(store);
        // Reopening an existing database is fine.
        TraceStore::open(&path).unwrap();
    }

    #[test]
    fn insert_round_trips_every_field_and_enums_as_snake_case() {
        let dir = tempfile::tempdir().unwrap();
        let store = TraceStore::open(&dir.path().join("t.db")).unwrap();
        let mut r = rec("a", 10, "local:qwen8b", Verdict::Escalated);
        r.detail = Some("context exceeded".into());
        r.escalated_to = Some("claude:sonnet".into());
        r.origin = Some("local_explore".into());
        r.guard = Some("schema_violation: read misses path".into());
        store.insert(&r).unwrap();
        assert_eq!(store.by_id("a").unwrap(), Some(r));
        assert_eq!(store.by_id("missing").unwrap(), None);
        let (class, verdict): (String, String) = store
            .conn
            .query_row(
                "SELECT class, verdict FROM traces WHERE id='a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (class.as_str(), verdict.as_str()),
            ("subagent", "escalated")
        );
    }

    #[test]
    fn a_version_1_database_gains_the_guard_column_and_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        {
            // The M2 schema, as `migrate` wrote it at user_version 1.
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE traces (
                    id TEXT PRIMARY KEY NOT NULL, ts_ms INTEGER NOT NULL, session TEXT,
                    class TEXT NOT NULL, agent_type TEXT, origin TEXT, target TEXT NOT NULL,
                    rule TEXT, reason TEXT NOT NULL, tokens_in INTEGER NOT NULL,
                    tokens_out INTEGER NOT NULL, ttft_ms INTEGER, duration_ms INTEGER NOT NULL,
                    verdict TEXT NOT NULL, detail TEXT, escalated_to TEXT,
                    cost_avoided_usd REAL NOT NULL
                );
                INSERT INTO traces VALUES ('old', 1, NULL, 'auxiliary', NULL, NULL, 'local:x',
                    NULL, 'r', 1, 2, NULL, 3, 'ok', NULL, NULL, 0.0);
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        let store = TraceStore::open(&path).unwrap();
        let old = store.by_id("old").unwrap().unwrap();
        assert_eq!(old.guard, None);
        assert_eq!(old.tokens_out, 2);
        let mut r = rec("new", 5, "local:x", Verdict::Failed);
        r.guard = Some("text_loop".into());
        store.insert(&r).unwrap();
        assert_eq!(store.by_id("new").unwrap(), Some(r));
        drop(store);
        // Opening again does not migrate twice.
        TraceStore::open(&path).unwrap();
    }

    #[test]
    fn signals_round_trip_with_every_field_set() {
        use crate::protocol::{PrefixMissCause, PrefixReuse, Signals};
        let dir = tempfile::tempdir().unwrap();
        let store = TraceStore::open(&dir.path().join("t.db")).unwrap();
        let mut r = rec("sig", 10, "local:x", Verdict::Ok);
        r.signals = Signals {
            served_context: Some(4096),
            served_below_config: true,
            truncation_suspected: true,
            command_risk: Some(
                "blocked destructive: deletes outside the workspace (h:1a2b3c4d)".into(),
            ),
            schema_dropped: vec!["patternProperties".into(), "not".into()],
            prefix: Some(PrefixReuse {
                reused_tokens: 10,
                total_tokens: 900,
                cause: Some(PrefixMissCause::ToolsChanged),
                reported_cache_read: Some(8),
            }),
        };
        store.insert(&r).unwrap();
        assert_eq!(store.by_id("sig").unwrap(), Some(r.clone()));
        assert_eq!(store.recent(1).unwrap(), vec![r]);
    }

    #[test]
    fn a_version_2_database_gains_the_signals_column_and_reads_default_signals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE traces (
                    id TEXT PRIMARY KEY NOT NULL, ts_ms INTEGER NOT NULL, session TEXT,
                    class TEXT NOT NULL, agent_type TEXT, origin TEXT, target TEXT NOT NULL,
                    rule TEXT, reason TEXT NOT NULL, tokens_in INTEGER NOT NULL,
                    tokens_out INTEGER NOT NULL, ttft_ms INTEGER, duration_ms INTEGER NOT NULL,
                    verdict TEXT NOT NULL, detail TEXT, escalated_to TEXT,
                    cost_avoided_usd REAL NOT NULL, guard TEXT
                );
                INSERT INTO traces VALUES ('old', 1, NULL, 'auxiliary', NULL, NULL, 'local:x',
                    NULL, 'r', 1, 2, NULL, 3, 'ok', NULL, NULL, 0.0, NULL);
                PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        let store = TraceStore::open(&path).unwrap();
        let old = store.by_id("old").unwrap().unwrap();
        assert_eq!(old.signals, Default::default());
        let mut r = rec("new", 5, "local:x", Verdict::Ok);
        r.signals.truncation_suspected = true;
        store.insert(&r).unwrap();
        assert_eq!(store.by_id("new").unwrap(), Some(r));
        drop(store);
        TraceStore::open(&path).unwrap();
    }

    #[test]
    fn default_signals_read_back_as_default_even_when_stored_null() {
        let dir = tempfile::tempdir().unwrap();
        let store = TraceStore::open(&dir.path().join("t.db")).unwrap();
        store.insert(&rec("a", 1, "local:x", Verdict::Ok)).unwrap();
        store
            .conn
            .execute("UPDATE traces SET signals = NULL WHERE id='a'", [])
            .unwrap();
        assert_eq!(
            store.by_id("a").unwrap().unwrap().signals,
            Default::default()
        );
    }

    #[test]
    fn recent_is_newest_first_and_limited() {
        let dir = tempfile::tempdir().unwrap();
        let store = TraceStore::open(&dir.path().join("t.db")).unwrap();
        for (i, ts) in [5, 30, 10].iter().enumerate() {
            store
                .insert(&rec(&format!("r{i}"), *ts, "local:x", Verdict::Ok))
                .unwrap();
        }
        let ids: Vec<String> = store.recent(2).unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, vec!["r1", "r2"]);
    }

    #[test]
    fn prune_removes_rows_older_than_days() {
        let dir = tempfile::tempdir().unwrap();
        let store = TraceStore::open(&dir.path().join("t.db")).unwrap();
        let day = 86_400_000;
        store
            .insert(&rec("old", now_ms() - 10 * day, "local:x", Verdict::Ok))
            .unwrap();
        store
            .insert(&rec("new", now_ms() - day, "local:x", Verdict::Ok))
            .unwrap();
        assert_eq!(store.prune(7).unwrap(), 1);
        assert!(store.by_id("old").unwrap().is_none());
        assert!(store.by_id("new").unwrap().is_some());
    }

    #[test]
    fn totals_counts_since() {
        let dir = tempfile::tempdir().unwrap();
        let store = TraceStore::open(&dir.path().join("t.db")).unwrap();
        store
            .insert(&rec("before", 50, "local:x", Verdict::Ok))
            .unwrap();
        store
            .insert(&rec("a", 100, "local:x", Verdict::Ok))
            .unwrap();
        store
            .insert(&rec("b", 110, "local:y", Verdict::Repaired))
            .unwrap();
        store
            .insert(&rec("c", 120, "claude:sonnet", Verdict::Escalated))
            .unwrap();
        let t = store.totals(100).unwrap();
        assert_eq!(
            t,
            Totals {
                requests: 3,
                local_requests: 2,
                local_tokens: 240,
                cost_avoided_usd: 1.5,
                escalations: 1,
                repaired: 1,
            }
        );
        assert_eq!(store.totals(1000).unwrap(), Totals::default());
    }

    #[test]
    fn totals_between_counts_one_interval() {
        let dir = tempfile::tempdir().unwrap();
        let store = TraceStore::open(&dir.path().join("t.db")).unwrap();
        for (id, ts) in [("a", 100), ("b", 199), ("c", 200), ("d", 250)] {
            store.insert(&rec(id, ts, "local:x", Verdict::Ok)).unwrap();
        }
        assert_eq!(store.totals_between(100, 200).unwrap().requests, 2);
        assert_eq!(store.totals_between(200, 300).unwrap().requests, 2);
        assert_eq!(store.totals_between(300, 400).unwrap(), Totals::default());
    }

    #[test]
    fn totals_for_matches_one_query_per_interval() {
        let dir = tempfile::tempdir().unwrap();
        let store = TraceStore::open(&dir.path().join("t.db")).unwrap();
        for (id, ts, target, v) in [
            ("a", 50, "local:x", Verdict::Ok),
            ("b", 100, "local:x", Verdict::Repaired),
            ("c", 199, "claude:opus", Verdict::Escalated),
            ("d", 200, "local:x", Verdict::Ok),
            ("e", 399, "local:x", Verdict::Ok),
            ("f", 400, "local:x", Verdict::Ok),
        ] {
            store.insert(&rec(id, ts, target, v)).unwrap();
        }
        let starts = [100, 200, 300];
        let got = store.totals_for(&starts, 400).unwrap();
        let want: Vec<Totals> = [(100, 200), (200, 300), (300, 400)]
            .iter()
            .map(|(a, b)| store.totals_between(*a, *b).unwrap())
            .collect();
        assert_eq!(got, want);
        assert_eq!(got[0].requests, 2);
        assert_eq!(got[2].requests, 1);
        assert!(store.totals_for(&[], 400).unwrap().is_empty());
    }
}
