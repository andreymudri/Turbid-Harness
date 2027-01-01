//! Chats a crash interrupted, and what keeps them recoverable.
//!
//! While a chat runs, its row in the journal is open, its unsent text is saved there, and the
//! process holds a lock on a file named after it. Only the user quitting closes the row. The
//! system releases the lock however the process ends, so an open row with a free lock is a chat
//! that was interrupted, and one with a held lock is a chat in use.

use crate::sessions::{self, SessionInfo, SessionRoute};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use turbid_engine::{Journal, OpenChat};

const DAY: Duration = Duration::from_secs(24 * 3600);
/// Interrupted longer ago than this, a chat is no longer offered.
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// How long quitting waits for the last save.
const FINISH_WAIT: Duration = Duration::from_secs(1);

/// What the user wrote in interrupted chats and Claude Code never confirmed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unsent {
    /// The chats it was written in, oldest first.
    pub chats: Vec<String>,
    pub texts: Vec<String>,
    /// Images that were attached; they are not kept.
    pub images: usize,
}

/// A conversation a crash interrupted.
#[derive(Debug, Clone, PartialEq)]
pub struct Interrupted {
    /// `None`: it died before Claude Code gave it a session.
    pub session: Option<SessionInfo>,
    /// The route it last ran on; a local one when it ever was on one.
    pub route: String,
    pub at: SystemTime,
    pub unsent: Unsent,
}

impl Interrupted {
    pub fn title(&self) -> &str {
        match &self.session {
            Some(s) if !s.title.is_empty() => &s.title,
            Some(s) => &s.id,
            None => self.unsent.texts.first().map_or("", String::as_str),
        }
    }

    /// Where it may be reopened: a chat last seen on a local route stays local whatever its
    /// session file says.
    pub fn session_route(&self) -> SessionRoute {
        match &self.session {
            Some(s) if !crate::state::maybe_local(&self.route) => s.route.clone(),
            None if !crate::state::maybe_local(&self.route) => SessionRoute::Claude,
            _ => SessionRoute::Local(self.route.clone()),
        }
    }
}

/// Held for as long as a chat is in use.
#[derive(Debug)]
pub struct ChatLock {
    _file: File,
}

/// Where the locks are: beside the journal.
pub fn lock_dir(journal: &Path) -> PathBuf {
    journal.parent().unwrap_or(Path::new(".")).join("chats")
}

fn lock_file(dir: &Path, chat: &str) -> PathBuf {
    dir.join(format!("{chat}.lock"))
}

pub fn hold(dir: &Path, chat: &str) -> std::io::Result<ChatLock> {
    turbid_core::fsutil::create_private_dir(dir).map_err(std::io::Error::other)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_file(dir, chat))?;
    file.try_lock()?;
    Ok(ChatLock { _file: file })
}

/// Whether a running chat holds `chat`. When that cannot be told it counts as running: a chat
/// in use must never be taken over.
fn running(dir: &Path, chat: &str) -> bool {
    match OpenOptions::new().write(true).open(lock_file(dir, chat)) {
        Ok(f) => f.try_lock().is_err(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Whether a running chat works in `dir` or below it.
pub fn in_use(journal: &Path, dir: &Path) -> anyhow::Result<bool> {
    if !journal.exists() {
        return Ok(false);
    }
    let real = |p: &Path| turbid_core::fsutil::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let (dir, locks) = (real(dir), lock_dir(journal));
    Ok(Journal::open(journal)?
        .open_folders()?
        .iter()
        .any(|(chat, cwd)| real(Path::new(cwd)).starts_with(&dir) && running(&locks, chat)))
}

/// Remove the locks of chats that ended. One younger than a day stays: its chat may have made
/// the file and not locked it yet.
fn sweep(dir: &Path, now: SystemTime) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for path in rd.filter_map(Result::ok).map(|e| e.path()) {
        let old = std::fs::symlink_metadata(&path).is_ok_and(|m| {
            m.is_file()
                && m.modified()
                    .ok()
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age > DAY)
        });
        if old
            && path.extension().is_some_and(|x| x == "lock")
            && let Ok(f) = OpenOptions::new().write(true).open(&path)
            && f.try_lock().is_ok()
        {
            drop(f);
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn images_in(body: &Value) -> usize {
    body.pointer("/message/content")
        .and_then(Value::as_array)
        .map_or(0, |c| {
            c.iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                .count()
        })
}

/// The interrupted conversations of `cwd`, newest first. Nothing when the journal cannot be
/// read: a chat opens all the same.
pub fn interrupted(
    journal: &Path,
    sessions_dir: &Path,
    cwd: &str,
    now: SystemTime,
) -> Vec<Interrupted> {
    let since = now
        .checked_sub(MAX_AGE)
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let Ok(j) = Journal::open(journal) else {
        return Vec::new();
    };
    let locks = lock_dir(journal);
    // One entry per session: it may have been interrupted more than once.
    let mut groups: Vec<Vec<OpenChat>> = Vec::new();
    for c in j.open_chats(cwd, since).unwrap_or_default() {
        if running(&locks, &c.chat) {
            continue;
        }
        let same = groups
            .iter_mut()
            .find(|g| c.claude_session.is_some() && g[0].claude_session == c.claude_session);
        match same {
            Some(g) => g.push(c),
            None => groups.push(vec![c]),
        }
    }
    groups
        .into_iter()
        .filter_map(|g| {
            let newest = g.first()?;
            let session = newest
                .claude_session
                .as_deref()
                .and_then(|id| sessions::one(sessions_dir, journal, id));
            let route = g
                .iter()
                .map(|c| &c.route)
                .find(|r| crate::state::maybe_local(r))
                .unwrap_or(&newest.route)
                .clone();
            let at =
                UNIX_EPOCH + Duration::from_millis(u64::try_from(newest.updated_ms).unwrap_or(0));
            let mut unsent = Unsent::default();
            for c in g.iter().rev() {
                for (text, body) in j.unsent(&c.chat).unwrap_or_default() {
                    unsent.images += images_in(&body);
                    unsent.texts.push(text);
                }
                unsent.texts.push(c.draft.clone());
                unsent.chats.push(c.chat.clone());
            }
            unsent.texts.retain(|t| !t.trim().is_empty());
            (session.is_some() || !unsent.texts.is_empty()).then_some(Interrupted {
                session,
                route,
                at,
                unsent,
            })
        })
        .collect()
}

/// Mark the sessions of `list` that were interrupted, with what was not sent in them.
pub fn mark(list: &mut [SessionInfo], found: &[Interrupted]) {
    for si in list {
        if let Some(it) = found
            .iter()
            .find(|it| it.session.as_ref().is_some_and(|s| s.id == si.id))
        {
            si.unsent = Some(it.unsent.clone());
            // The journal's last word on the route counts too.
            si.route = it.session_route();
        }
    }
}

/// What the running chat tells its [`Keeper`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keep {
    /// The chat to keep from now on; the lock of the one before is let go.
    Open {
        chat: String,
        route: String,
    },
    Draft {
        chat: String,
        text: String,
    },
    /// The user ended the chat.
    Close {
        chat: String,
    },
    /// `new` took over from the interrupted chats `old`.
    Adopt {
        old: Vec<String>,
        new: String,
        session: Option<String>,
        text: String,
    },
}

/// Writes what makes the running chat recoverable, on its own thread: the database can keep a
/// writer waiting for seconds.
pub struct Keeper {
    tx: Sender<Keep>,
    done: Receiver<()>,
}

impl Keeper {
    pub fn start(journal: PathBuf, cwd: String) -> Self {
        let (tx, rx) = channel();
        let (done_tx, done) = channel();
        std::thread::spawn(move || {
            keep(&journal, &cwd, &rx);
            let _ = done_tx.send(());
        });
        Self { tx, done }
    }

    pub fn send(&self, k: Keep) {
        let _ = self.tx.send(k);
    }

    /// Waits for what was sent to be written, one second at most.
    pub fn finish(self) {
        drop(self.tx);
        let _ = self.done.recv_timeout(FINISH_WAIT);
    }
}

fn keep(journal: &Path, cwd: &str, rx: &Receiver<Keep>) {
    let locks = lock_dir(journal);
    let j = match Journal::open(journal) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!(error = %e, "this chat cannot be recovered after a crash");
            return;
        }
    };
    let mut held: Option<ChatLock> = None;
    // Without its lock a chat would look interrupted while it runs: it is not recorded.
    let mut kept = String::new();
    while let Ok(k) = rx.recv() {
        let r = match k {
            Keep::Open { chat, route } => match hold(&locks, &chat) {
                Ok(l) => {
                    let r = j.open_chat(&chat, cwd, &route);
                    held = Some(l);
                    kept = chat;
                    sweep(&locks, SystemTime::now());
                    r
                }
                Err(e) => {
                    held = None;
                    kept.clear();
                    Err(e.into())
                }
            },
            Keep::Draft { chat, text } if chat == kept => j.save_draft(&chat, &text),
            Keep::Draft { .. } => Ok(()),
            Keep::Close { chat } => j.close_chat(&chat),
            // Not kept itself, the new chat cannot take over: the old ones stay on offer.
            Keep::Adopt {
                old,
                new,
                session,
                text,
            } if new == kept => j.adopt(&old, &new, session.as_deref(), &text),
            Keep::Adopt { .. } => Ok(()),
        };
        if let Err(e) = r {
            tracing::warn!(error = %e, "could not save the chat for recovery");
        }
    }
    drop(held);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Place {
        tmp: tempfile::TempDir,
        db: PathBuf,
    }

    impl Place {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let db = tmp.path().join("chat.db");
            Self { tmp, db }
        }
        fn journal(&self) -> Journal {
            Journal::open(&self.db).unwrap()
        }
        fn session(&self, id: &str) {
            let l = json!({"type": "user", "message": {"role": "user", "content": "the title"}});
            std::fs::write(
                self.tmp.path().join(format!("{id}.jsonl")),
                format!("{l}\n"),
            )
            .unwrap();
        }
        fn found(&self) -> Vec<Interrupted> {
            self.found_at(SystemTime::now())
        }
        fn found_at(&self, now: SystemTime) -> Vec<Interrupted> {
            interrupted(&self.db, self.tmp.path(), "/repo", now)
        }
    }

    #[test]
    fn a_running_chat_is_not_interrupted_and_a_dead_one_is() {
        let p = Place::new();
        p.session("s1");
        let j = p.journal();
        j.open_chat("c1", "/repo", "claude").unwrap();
        j.set_chat("c1", Some("s1"), "claude").unwrap();
        let lock = hold(&lock_dir(&p.db), "c1").unwrap();
        assert!(p.found().is_empty());
        drop(lock);
        let f = p.found();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].title(), "the title");
        assert_eq!(f[0].session_route(), SessionRoute::Claude);
    }

    #[test]
    fn an_empty_or_old_chat_is_not_offered() {
        let p = Place::new();
        let j = p.journal();
        j.open_chat("empty", "/repo", "claude").unwrap();
        assert!(p.found().is_empty());
        j.save_draft("empty", "now it has text").unwrap();
        assert_eq!(p.found().len(), 1);
        assert_eq!(p.found()[0].title(), "now it has text");
        assert!(p.found_at(SystemTime::now() + 8 * DAY).is_empty());
    }

    #[test]
    fn two_crashes_of_one_session_are_one_offer_with_all_the_text() {
        let p = Place::new();
        p.session("s1");
        let j = p.journal();
        for (chat, route) in [("c1", "local:q"), ("c2", "claude")] {
            j.open_chat(chat, "/repo", route).unwrap();
            j.set_chat(chat, Some("s1"), route).unwrap();
            let body = json!({"message": {"content": [{"type": "text"}, {"type": "image"}]}});
            j.append(chat, &format!("u-{chat}"), &body, &format!("queued {chat}"))
                .unwrap();
            j.save_draft(chat, &format!("draft {chat}")).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        let f = p.found();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].unsent.chats, ["c1", "c2"]);
        assert_eq!(
            f[0].unsent.texts,
            ["queued c1", "draft c1", "queued c2", "draft c2"]
        );
        assert_eq!(f[0].unsent.images, 2);
        // It was local once: it stays local.
        assert_eq!(f[0].session_route(), SessionRoute::Local("local:q".into()));
    }

    #[test]
    fn a_chat_is_kept_until_the_user_closes_it() {
        let p = Place::new();
        let start = || {
            let k = Keeper::start(p.db.clone(), "/repo".into());
            k.send(Keep::Open {
                chat: "c1".into(),
                route: "claude".into(),
            });
            k.send(Keep::Draft {
                chat: "c1".into(),
                text: "half".into(),
            });
            k
        };
        start().finish();
        assert_eq!(p.found()[0].unsent.texts, ["half"]);
        let k = start();
        k.send(Keep::Close { chat: "c1".into() });
        k.finish();
        assert!(p.found().is_empty());
    }

    #[test]
    fn the_sweep_takes_only_old_free_locks() {
        let p = Place::new();
        let dir = lock_dir(&p.db);
        drop(hold(&dir, "ended").unwrap());
        let _held = hold(&dir, "running").unwrap();
        sweep(&dir, SystemTime::now());
        assert!(lock_file(&dir, "ended").exists(), "younger than a day");
        sweep(&dir, SystemTime::now() + 2 * DAY);
        assert!(!lock_file(&dir, "ended").exists());
        assert!(lock_file(&dir, "running").exists());
    }
}
