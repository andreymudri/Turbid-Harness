//! The write-ahead journal of user messages.
//!
//! Every message is written here before it goes to Claude Code and marked when Claude Code
//! echoes it back (`--replay-user-messages` keeps the host's `uuid`). After a crash the driver
//! re-sends, in order, what was never echoed. The journal also keeps every prompt for history
//! search and remembers which route each chat ran on.

use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::Value;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Journal {
    db: Connection,
}

/// A prompt from history: its text and when it was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub chat: String,
    pub text: String,
    pub sent_ms: i64,
}

/// A chat nobody closed: it still runs, or it was interrupted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenChat {
    pub chat: String,
    pub claude_session: Option<String>,
    pub route: String,
    pub updated_ms: i64,
    /// What the user had written and not sent.
    pub draft: String,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

impl Journal {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        use turbid_core::fsutil::{self, OpenOptionsExt as _, PRIVATE_FILE};
        // The journal holds prompts in plain text, local-only ones too: owner-only, like the
        // other private stores. SQLite creates -wal and -shm with the database file's mode.
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
            && !dir.exists()
        {
            fsutil::create_private_dir(dir)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(PRIVATE_FILE)
            .open(path)?;
        fsutil::set_mode(path, PRIVATE_FILE)?;
        for side in ["-wal", "-shm"] {
            let mut p = path.as_os_str().to_owned();
            p.push(side);
            if std::path::Path::new(&p).exists() {
                fsutil::set_mode(std::path::Path::new(&p), PRIVATE_FILE)?;
            }
        }
        Self::init(Connection::open(path)?)
    }

    pub fn in_memory() -> anyhow::Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(db: Connection) -> anyhow::Result<Self> {
        // Several chats share the file: wait for another writer instead of failing at once.
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS messages (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 uuid TEXT NOT NULL UNIQUE,
                 chat TEXT NOT NULL,
                 body TEXT NOT NULL,
                 text TEXT NOT NULL,
                 acked INTEGER NOT NULL DEFAULT 0,
                 dropped INTEGER NOT NULL DEFAULT 0,
                 sent_ms INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS messages_chat ON messages(chat, acked);
             CREATE TABLE IF NOT EXISTS session_routes (
                 claude_session TEXT NOT NULL,
                 route TEXT NOT NULL,
                 PRIMARY KEY (claude_session, route)
             );
             CREATE TABLE IF NOT EXISTS chats (
                 chat TEXT PRIMARY KEY,
                 claude_session TEXT,
                 route TEXT NOT NULL,
                 updated_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS session_names (
                 claude_session TEXT PRIMARY KEY,
                 name TEXT NOT NULL
             );",
        )?;
        // Columns that came later. Two chats may start at once: a column the other one just added
        // is not a failure.
        for (name, decl) in [
            ("cwd", "cwd TEXT"),
            ("draft", "draft TEXT NOT NULL DEFAULT ''"),
            ("closed", "closed INTEGER NOT NULL DEFAULT 0"),
        ] {
            let has = |db: &Connection| {
                db.prepare("SELECT 1 FROM pragma_table_info('chats') WHERE name = ?1")
                    .and_then(|mut st| st.exists(params![name]))
            };
            if !has(&db)?
                && let Err(e) = db.execute(&format!("ALTER TABLE chats ADD COLUMN {decl}"), [])
                && !has(&db)?
            {
                return Err(e.into());
            }
        }
        let this = Self { db };
        if let Err(e) = this.prune(now_ms()) {
            tracing::warn!(error = %e, "could not prune the chat journal");
        }
        Ok(this)
    }

    /// Keep the journal from growing without end: a message echoed or dropped more than a
    /// day ago no longer needs its body (only `text` serves history), and one older than 90
    /// days is forgotten. Messages still pending are kept whole.
    pub fn prune(&self, now_ms: i64) -> anyhow::Result<()> {
        const DAY_MS: i64 = 24 * 3600 * 1000;
        self.db.execute(
            "UPDATE messages SET body = '' WHERE (acked = 1 OR dropped = 1) AND body != '' AND sent_ms < ?1",
            params![now_ms - DAY_MS],
        )?;
        self.db.execute(
            "DELETE FROM messages WHERE (acked = 1 OR dropped = 1) AND sent_ms < ?1",
            params![now_ms - 90 * DAY_MS],
        )?;
        Ok(())
    }

    /// Record a message before it is sent. `text` is what history search shows.
    pub fn append(&self, chat: &str, uuid: &str, body: &Value, text: &str) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO messages (uuid, chat, body, text, sent_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![uuid, chat, body.to_string(), text, now_ms()],
        )?;
        Ok(())
    }

    /// Claude Code echoed this message: it will never be re-sent.
    pub fn ack(&self, uuid: &str) -> anyhow::Result<bool> {
        Ok(self.db.execute(
            "UPDATE messages SET acked = 1 WHERE uuid = ?1",
            params![uuid],
        )? > 0)
    }

    /// Messages of `chat` sent but never echoed, oldest first.
    pub fn unacked(&self, chat: &str) -> anyhow::Result<Vec<(String, Value)>> {
        let mut st = self.db.prepare(
            "SELECT uuid, body FROM messages WHERE chat = ?1 AND acked = 0 AND dropped = 0 ORDER BY seq",
        )?;
        let rows = st.query_map(params![chat], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (uuid, body) = row?;
            out.push((uuid, serde_json::from_str(&body)?));
        }
        Ok(out)
    }

    /// The user took this message back: it will never be re-sent. False when Claude Code has it
    /// already (or it is not known).
    pub fn withdraw(&self, uuid: &str) -> anyhow::Result<bool> {
        Ok(self.db.execute(
            "UPDATE messages SET dropped = 1 WHERE uuid = ?1 AND acked = 0 AND dropped = 0",
            params![uuid],
        )? > 0)
    }

    /// Never re-send anything still pending in `chat` (a route switch that must not carry it).
    pub fn drop_pending(&self, chat: &str) -> anyhow::Result<usize> {
        Ok(self.db.execute(
            "UPDATE messages SET dropped = 1 WHERE chat = ?1 AND acked = 0",
            params![chat],
        )?)
    }

    /// Prompts across all chats, newest first.
    pub fn prompts(&self, limit: usize) -> anyhow::Result<Vec<Prompt>> {
        let mut st = self.db.prepare(
            "SELECT chat, text, sent_ms FROM messages WHERE text != '' ORDER BY seq DESC LIMIT ?1",
        )?;
        let rows = st.query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], |r| {
            Ok(Prompt {
                chat: r.get(0)?,
                text: r.get(1)?,
                sent_ms: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Remember the Claude Code session and route of a chat.
    pub fn set_chat(
        &self,
        chat: &str,
        claude_session: Option<&str>,
        route: &str,
    ) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO chats (chat, claude_session, route, updated_ms) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat) DO UPDATE SET
                 claude_session = COALESCE(excluded.claude_session, chats.claude_session),
                 route = excluded.route, updated_ms = excluded.updated_ms",
            params![chat, claude_session, route, now_ms()],
        )?;
        if let Some(session) = claude_session {
            self.db.execute(
                "INSERT OR IGNORE INTO session_routes (claude_session, route) VALUES (?1, ?2)",
                params![session, route],
            )?;
        }
        Ok(())
    }

    /// `/rename`: name a Claude Code session (a new name replaces the old one).
    pub fn set_name(&self, claude_session: &str, name: &str) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO session_names (claude_session, name) VALUES (?1, ?2)
             ON CONFLICT(claude_session) DO UPDATE SET name = excluded.name",
            params![claude_session, name],
        )?;
        Ok(())
    }

    /// The name given to a Claude Code session with `/rename`.
    pub fn name_of(&self, claude_session: &str) -> anyhow::Result<Option<String>> {
        let mut st = self
            .db
            .prepare("SELECT name FROM session_names WHERE claude_session = ?1")?;
        let mut rows = st.query_map(params![claude_session], |r| r.get::<_, String>(0))?;
        Ok(rows.next().transpose()?)
    }

    /// Every route a Claude Code session has run on. A session that ran on a local route even
    /// once may hold prompts that must stay local.
    pub fn routes_of_session(&self, claude_session: &str) -> anyhow::Result<Vec<String>> {
        let mut st = self
            .db
            .prepare("SELECT route FROM session_routes WHERE claude_session = ?1 ORDER BY route")?;
        let rows = st.query_map(params![claude_session], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The route Turbid last used for a Claude Code session.
    pub fn route_of_session(&self, claude_session: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT route FROM chats WHERE claude_session = ?1 ORDER BY updated_ms DESC LIMIT 1",
                params![claude_session],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Chat `chat` runs in `cwd` from now on, until [`Self::close_chat`].
    pub fn open_chat(&self, chat: &str, cwd: &str, route: &str) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT INTO chats (chat, route, updated_ms, cwd) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(chat) DO UPDATE SET cwd = excluded.cwd, closed = 0,
                 updated_ms = excluded.updated_ms",
            params![chat, route, now_ms(), cwd],
        )?;
        Ok(())
    }

    /// What the user wrote and has not sent in `chat`.
    pub fn save_draft(&self, chat: &str, text: &str) -> anyhow::Result<()> {
        self.db.execute(
            "UPDATE chats SET draft = ?2, updated_ms = ?3 WHERE chat = ?1",
            params![chat, text, now_ms()],
        )?;
        Ok(())
    }

    /// The user ended `chat`: it is not offered again.
    pub fn close_chat(&self, chat: &str) -> anyhow::Result<()> {
        self.db.execute(
            "UPDATE chats SET closed = 1, draft = '' WHERE chat = ?1",
            params![chat],
        )?;
        Ok(())
    }

    /// The chats of `cwd` nobody closed, used since `since_ms`, newest first.
    pub fn open_chats(&self, cwd: &str, since_ms: i64) -> anyhow::Result<Vec<OpenChat>> {
        let mut st = self.db.prepare(
            "SELECT chat, claude_session, route, updated_ms, draft FROM chats
             WHERE cwd = ?1 AND closed = 0 AND updated_ms >= ?2 ORDER BY updated_ms DESC",
        )?;
        let rows = st.query_map(params![cwd, since_ms], |r| {
            Ok(OpenChat {
                chat: r.get(0)?,
                claude_session: r.get(1)?,
                route: r.get(2)?,
                updated_ms: r.get(3)?,
                draft: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Every chat nobody closed, with its folder.
    pub fn open_folders(&self) -> anyhow::Result<Vec<(String, String)>> {
        let mut st = self
            .db
            .prepare("SELECT chat, cwd FROM chats WHERE closed = 0")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Chat `new` takes over from `old`: its session and its unsent text, all or nothing.
    pub fn adopt(
        &self,
        old: &[String],
        new: &str,
        session: Option<&str>,
        text: &str,
    ) -> anyhow::Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "UPDATE chats SET draft = ?2, claude_session = COALESCE(claude_session, ?3),
                 updated_ms = ?4 WHERE chat = ?1",
            params![new, text, session, now_ms()],
        )?;
        for o in old {
            tx.execute(
                "UPDATE chats SET closed = 1, draft = '' WHERE chat = ?1",
                params![o],
            )?;
            tx.execute(
                "UPDATE messages SET dropped = 1 WHERE chat = ?1 AND acked = 0",
                params![o],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// What Claude Code never echoed of `chat`: the text the user typed and the message, oldest
    /// first.
    pub fn unsent(&self, chat: &str) -> anyhow::Result<Vec<(String, Value)>> {
        let mut st = self.db.prepare(
            "SELECT text, body FROM messages WHERE chat = ?1 AND acked = 0 AND dropped = 0 ORDER BY seq",
        )?;
        let rows = st.query_map(params![chat], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (text, body) = row?;
            out.push((text, serde_json::from_str(&body).unwrap_or(Value::Null)));
        }
        Ok(out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn an_old_journal_gains_the_new_columns_and_offers_none_of_its_chats() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("chat.db");
        Connection::open(&p)
            .unwrap()
            .execute_batch(
                "CREATE TABLE chats (chat TEXT PRIMARY KEY, claude_session TEXT,
                 route TEXT NOT NULL, updated_ms INTEGER NOT NULL);
             INSERT INTO chats VALUES ('old', 's', 'claude', 9000000000000);",
            )
            .unwrap();
        drop(Journal::open(&p).unwrap());
        let j = Journal::open(&p).unwrap(); // a second open does not add them again
        assert!(j.open_chats("/repo", 0).unwrap().is_empty());
    }

    #[test]
    fn an_open_chat_is_listed_until_closed_and_only_in_its_folder() {
        let j = Journal::in_memory().unwrap();
        j.open_chat("c1", "/repo", "local:q").unwrap();
        j.save_draft("c1", "half").unwrap();
        j.set_chat("c1", Some("s1"), "local:q").unwrap(); // keeps cwd and draft
        let l = j.open_chats("/repo", 0).unwrap();
        assert_eq!((l.len(), l[0].draft.as_str()), (1, "half"));
        assert_eq!(l[0].claude_session.as_deref(), Some("s1"));
        assert!(j.open_chats("/other", 0).unwrap().is_empty());
        assert!(j.open_chats("/repo", i64::MAX).unwrap().is_empty());
        j.close_chat("c1").unwrap();
        assert!(j.open_chats("/repo", 0).unwrap().is_empty());
    }

    #[test]
    fn adopting_moves_everything_at_once() {
        let j = Journal::in_memory().unwrap();
        j.open_chat("old", "/repo", "claude").unwrap();
        j.append("old", "u1", &serde_json::json!({}), "queued")
            .unwrap();
        j.open_chat("new", "/repo", "claude").unwrap();
        j.adopt(&["old".to_owned()], "new", Some("s1"), "queued")
            .unwrap();
        let l = j.open_chats("/repo", 0).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!((l[0].chat.as_str(), l[0].draft.as_str()), ("new", "queued"));
        assert_eq!(l[0].claude_session.as_deref(), Some("s1"));
        assert!(j.unacked("old").unwrap().is_empty());
    }

    fn mode(p: &Path) -> Option<u32> {
        turbid_core::fsutil::mode_of(&std::fs::metadata(p).unwrap())
    }

    #[test]
    fn a_session_name_is_kept_and_replaced() {
        let j = Journal::in_memory().unwrap();
        assert_eq!(j.name_of("s1").unwrap(), None);
        j.set_name("s1", "auth refactor").unwrap();
        j.set_name("s1", "auth refactor, part 2").unwrap();
        assert_eq!(
            j.name_of("s1").unwrap().as_deref(),
            Some("auth refactor, part 2")
        );
        assert_eq!(j.name_of("s2").unwrap(), None);
    }

    #[test]
    fn prune_empties_old_bodies_and_forgets_old_settled_messages() {
        let j = Journal::in_memory().unwrap();
        let body = serde_json::json!({"image": "x".repeat(1000)});
        for id in ["old-acked", "old-pending", "day-acked", "new-acked"] {
            j.append("c", id, &body, id).unwrap();
        }
        for id in ["old-acked", "day-acked", "new-acked"] {
            j.ack(id).unwrap();
        }
        let now = now_ms();
        let day = 24 * 3600 * 1000;
        let age = |id: &str, ms: i64| {
            j.db.execute(
                "UPDATE messages SET sent_ms = ?1 WHERE uuid = ?2",
                params![now - ms, id],
            )
            .unwrap();
        };
        age("old-acked", 100 * day);
        age("old-pending", 100 * day);
        age("day-acked", 2 * day);
        j.prune(now).unwrap();
        let rows: Vec<(String, i64)> = {
            let mut st =
                j.db.prepare("SELECT uuid, length(body) FROM messages ORDER BY seq")
                    .unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        // Pending messages are kept whole however old; settled ones lose their body after a
        // day and are forgotten after 90.
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0].0, "old-pending");
        assert!(rows[0].1 > 1000);
        assert_eq!(rows[1], ("day-acked".to_owned(), 0));
        assert_eq!(rows[2].0, "new-acked");
        assert!(rows[2].1 > 1000);
        // History still has the text.
        let texts: Vec<String> = j.prompts(10).unwrap().into_iter().map(|p| p.text).collect();
        assert!(texts.contains(&"day-acked".to_owned()));
    }

    #[test]
    fn two_writers_on_one_journal_both_succeed() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("chat.db");
        Journal::open(&db).unwrap();
        let writers: Vec<_> = (0..2)
            .map(|w| {
                let db = db.clone();
                std::thread::spawn(move || {
                    let j = Journal::open(&db).unwrap();
                    for i in 0..200 {
                        let id = format!("{w}-{i}");
                        j.append("c", &id, &serde_json::json!({}), &id).unwrap();
                        j.ack(&id).unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let j = Journal::open(&db).unwrap();
        assert_eq!(j.prompts(1000).unwrap().len(), 400);
    }

    #[test]
    fn the_journal_is_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("share").join("turbid");
        let db = dir.join("chat.db");
        let j = Journal::open(&db).unwrap();
        j.append("c", "u1", &serde_json::json!({}), "private prompt")
            .unwrap();
        assert!(mode(&dir).is_none_or(|m| m == 0o700));
        for p in ["chat.db", "chat.db-wal", "chat.db-shm"] {
            let p = dir.join(p);
            assert!(p.exists(), "{}", p.display());
            assert!(mode(&p).is_none_or(|m| m == 0o600), "{}", p.display());
        }
        drop(j);
        // An existing world-readable journal is tightened on open.
        turbid_core::fsutil::set_mode(&db, 0o644).unwrap();
        let _j = Journal::open(&db).unwrap();
        assert!(mode(&db).is_none_or(|m| m == 0o600));
    }

    #[test]
    fn a_session_remembers_every_route_it_ran_on() {
        let j = Journal::in_memory().unwrap();
        j.set_chat("c1", Some("s1"), "claude").unwrap();
        j.set_chat("c1", Some("s1"), "local:qwen").unwrap();
        j.set_chat("c1", Some("s1"), "claude").unwrap();
        assert_eq!(
            j.routes_of_session("s1").unwrap(),
            vec!["claude".to_owned(), "local:qwen".to_owned()]
        );
        assert!(j.routes_of_session("nope").unwrap().is_empty());
    }
}
