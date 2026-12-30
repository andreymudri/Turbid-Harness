# Recovering a conversation after a crash

Spec: `docs/specs/2026-12-30-recover-conversations-design.md`.

## Statement

"We also need a way to pickup past conversations so work is not lost in case of crashes." Asked how,
the user chose: the next `turbid run` offers the interrupted conversation, and both the queued
messages and the half-typed prompt come back to the input for review.

## Acceptance

- After the chat is killed, the next `turbid run` in the folder offers that conversation, and Enter
  reopens it with its earlier messages.
- Queued and half-typed text is back in the input, and nothing is sent by itself.
- A chat still open, or one the user quit, is not offered.
- `turbid run -- --continue` and `-- --resume <id>` open the conversation with its messages.
- A session that is or may be local never opens on Claude, by any of these ways.

## Global Constraints

- No new dependency. `unsafe_code` forbidden; no `unwrap` or `expect` outside tests.
- Commit messages in English, `type(scope): summary`. No attribution to Claude in any commit or PR.
- Docs change in English and pt-BR together.
- No log or trace holds prompt text.
- Disk work stays off the event loop and after the first frame.
- Recovery never stops a chat from opening: its errors become a note or nothing.
- Every task ends with `cargo fmt --all`, clippy with `-D warnings`, and the tests it names passing.

## Destination

Killing the chat costs at most the last second of typing.

## Shared types

Defined once, in the task named, and used with these exact names afterwards.

```rust
// T1, turbid-engine/src/journal.rs
pub struct OpenChat {
    pub chat: String,
    pub claude_session: Option<String>,
    pub route: String,
    pub updated_ms: i64,
    pub draft: String,
}
// T2, turbid-chat/src/recover.rs
pub struct Unsent { pub chats: Vec<String>, pub texts: Vec<String>, pub images: usize }
pub struct Interrupted {
    pub session: Option<SessionInfo>, // None: it died before Claude Code gave it one
    pub route: String,                // the last route of the chat
    pub at: SystemTime,
    pub unsent: Unsent,
}
// T2, turbid-chat/src/sessions.rs: new field of SessionInfo
pub unsent: Option<Unsent>, // Some: interrupted, even with no texts
```

### Task 1: the journal knows which chats are open

**Files:**
- Modify: `crates/turbid-engine/src/journal.rs`

- [ ] **Step 1:** Write the failing tests in `mod tests`:

```rust
#[test]
fn an_old_journal_gains_the_new_columns_and_offers_none_of_its_chats() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("chat.db");
    Connection::open(&p).unwrap().execute_batch(
        "CREATE TABLE chats (chat TEXT PRIMARY KEY, claude_session TEXT,
             route TEXT NOT NULL, updated_ms INTEGER NOT NULL);
         INSERT INTO chats VALUES ('old', 's', 'claude', 9000000000000);",
    ).unwrap();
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
    j.append("old", "u1", &serde_json::json!({}), "queued").unwrap();
    j.open_chat("new", "/repo", "claude").unwrap();
    j.adopt(&["old".to_owned()], "new", Some("s1"), "queued").unwrap();
    let l = j.open_chats("/repo", 0).unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!((l[0].chat.as_str(), l[0].draft.as_str()), ("new", "queued"));
    assert_eq!(l[0].claude_session.as_deref(), Some("s1"));
    assert!(j.unacked("old").unwrap().is_empty());
}
```

- [ ] **Step 2:** `cargo test -p turbid-engine journal`: fails to compile, the methods are missing.
- [ ] **Step 3:** In `init`, after `execute_batch`, add the columns. Two chats may start at once, so
  a "duplicate column" error from the slower one is not a failure:

```rust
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
```

- [ ] **Step 4:** Add the methods (`set_chat` is unchanged: its upsert leaves the new columns alone):

```rust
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

/// Chat `new` takes over from `old`: its session and its unsent text, all or nothing.
pub fn adopt(
    &self, old: &[String], new: &str, session: Option<&str>, text: &str,
) -> anyhow::Result<()> {
    let tx = self.db.unchecked_transaction()?;
    tx.execute(
        "UPDATE chats SET draft = ?2, claude_session = COALESCE(claude_session, ?3),
             updated_ms = ?4 WHERE chat = ?1",
        params![new, text, session, now_ms()],
    )?;
    for o in old {
        tx.execute("UPDATE chats SET closed = 1, draft = '' WHERE chat = ?1", params![o])?;
        tx.execute(
            "UPDATE messages SET dropped = 1 WHERE chat = ?1 AND acked = 0",
            params![o],
        )?;
    }
    tx.commit()?;
    Ok(())
}
```

- [ ] **Step 5:** Add `unsent(&self, chat) -> anyhow::Result<Vec<(String, Value)>>`: `text, body` of
  the rows `unacked` selects, in `seq` order. The text is what the user typed, without the output
  of `!` commands; the body says how many images there were.
- [ ] **Step 6:** Tests pass. Commit `feat(engine): the journal records open chats and unsent text`.

### Task 2: finding an interrupted chat

**Files:**
- Create: `crates/turbid-chat/src/recover.rs`
- Modify: `crates/turbid-chat/src/lib.rs`
- Modify: `crates/turbid-chat/src/sessions.rs`
- Modify: `crates/turbid-chat/tests/sessions.rs`
- Modify: `crates/turbid-chat/tests/parity.rs`

**Depends:** T1

- [ ] **Step 1:** Write the failing tests, in `recover.rs`, over a temp folder with a journal and
  session files: a held lock hides the chat and dropping it shows the chat; a chat with neither
  a session file nor text is not returned; a chat 8 days old is not returned; two open chats of one
  session give one entry holding both chat ids and both texts, oldest first; an image in an
  unacked body counts in `images`; the text order is queued messages, then the draft.
- [ ] **Step 2:** The lock. `File::try_lock` is in std, and the system releases it when the process
  ends, however it ends:

```rust
pub struct ChatLock { _file: File }

pub fn lock_dir(journal: &Path) -> PathBuf {
    journal.parent().unwrap_or(Path::new(".")).join("chats")
}

fn lock_file(dir: &Path, chat: &str) -> PathBuf { dir.join(format!("{chat}.lock")) }

pub fn hold(dir: &Path, chat: &str) -> std::io::Result<ChatLock> {
    turbid_core::fsutil::create_private_dir(dir).map_err(std::io::Error::other)?;
    let file = OpenOptions::new().create(true).truncate(false).write(true)
        .open(lock_file(dir, chat))?;
    file.try_lock()?;
    Ok(ChatLock { _file: file })
}

/// Whether a running chat holds `chat`. When that cannot be told it counts as running: a chat in
/// use must never be taken over.
fn running(dir: &Path, chat: &str) -> bool {
    match OpenOptions::new().write(true).open(lock_file(dir, chat)) {
        Ok(f) => f.try_lock().is_err(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}
```

  Check that `create_private_dir` accepts a folder that exists; if not, test `exists` first, as
  `Journal::open` does. Add `sweep(dir)`: removes `*.lock` files older than a day that lock.
- [ ] **Step 3:** `interrupted(journal: &Path, sessions_dir: &Path, cwd: &str, now: SystemTime) ->
  Vec<Interrupted>`, newest first: `open_chats` of the last 7 days, without the running ones,
  grouped by `claude_session`; texts from `unsent` and `draft`; the session read with the new
  `sessions::one`. Any journal error gives an empty list.
- [ ] **Step 4:** In `sessions.rs`, split the body of `list_capped`'s `filter_map` into
  `fn info(path, modified, len, route_of, max_scan) -> Option<SessionInfo>`, and add:

```rust
/// The session `id` (or the one named so with `/rename`) of this folder.
pub fn one(dir: &Path, journal: &Path, id: &str) -> Option<SessionInfo>
```

  An id with a path separator or `..` is refused. Add the `unsent` field (`None` in `info`), and
  `mark(list: &mut [SessionInfo], found: &[Interrupted])`, which sets it by session id. Add
  `unsent: None` to the literal in `tests/parity.rs`.
- [ ] **Step 5:** The writer. SQLite can wait 5 s for another chat, so it has its own thread:

```rust
pub enum Keep {
    Open { chat: String, route: String },
    Draft { chat: String, text: String },
    Close { chat: String },
    Adopt { old: Vec<String>, new: String, session: Option<String>, text: String },
}
pub struct Keeper { tx: Option<Sender<Keep>>, done: Receiver<()> }
impl Keeper {
    pub fn start(journal: PathBuf, cwd: String) -> Self;
    pub fn send(&self, k: Keep);
    /// Waits for what was sent, one second at most.
    pub fn finish(self);
}
```

  The thread opens the journal, runs `sweep`, and handles the messages in order. `Open` takes the
  new lock before writing the row and then drops the lock of the chat before it. A failure is
  logged with `tracing::warn!` and without text.
- [ ] **Step 6:** Test that `Open`, `Draft`, then dropping the keeper without `Close` leaves a chat
  that `interrupted` returns, and that with `Close` and `finish` it does not.
- [ ] **Step 7:** Commit `feat(chat): find the chats a crash interrupted`.

### Task 3: the offer, and one way to reopen

**Files:**
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-chat/src/state/route.rs`
- Modify: `crates/turbid-chat/src/view.rs`
- Modify: `crates/turbid-chat/src/run.rs`
- Create: `crates/turbid-chat/tests/recover.rs`

**Depends:** T2

- [ ] **Step 1:** Write the failing tests in `tests/recover.rs`:
  - Enter on an empty input relaunches with `resume` set to the session and loads its history.
  - Typing `a` and Enter sends `a`, starts nothing else and removes the offer.
  - The texts reach the input only at `Attached`, joined by a blank line and before anything typed
    meanwhile, with an `Effect::Adopt`, and no `Effect::Send` is ever returned.
  - `AttachFailed` leaves the input alone and gives no `Adopt`; the offer is back.
  - `/route claude` while a local recovery is launching: its `Attached` puts nothing in the input.
  - A `Local`, `Proxied` or session-less local chat never relaunches with `RouteChoice::Claude`;
    with no local route the offer shows the reason and Enter does nothing.
  - `/resume` on a marked session restores its texts too, and its row says `interrupted`.
  - The offer is drawn at 80x24 and 60x12, and the card's rows are the same with and without it.
- [ ] **Step 2:** State: `offer: Option<Interrupted>`, `recovering: Option<Interrupted>`,
  `default_route: String`. `Msg::Offer(Interrupted)`, `Msg::OpenAtStart(Box<SessionInfo>)`,
  `Effect::Adopt { old: Vec<String>, session: Option<String>, text: String }`,
  `Effect::StartFresh`. `Msg::Offer` is ignored unless `transcript.only_notices()`.
- [ ] **Step 3:** Take the route rules out of `resume_session`, unchanged, into:

```rust
/// Where a session may be reopened, or why it may not.
fn route_for(s: &ChatState, r: &SessionRoute) -> Result<String, String>
```

  An `Interrupted` first turns into a `SessionRoute`: its session's, except that a chat whose last
  route is not `claude` gives `Local(route)`. With no session: `Claude` for `claude`, else
  `Local(route)`.
- [ ] **Step 4:** `recover(s, it, fx)`: `route_for`, clear the transcript, `relaunch(.., true, ..)`,
  `LoadHistory` when there is a session, then `s.recovering = Some(it)`. `relaunch_as` starts with
  `s.offer = None; s.recovering = None;`, so any other switch cancels it. `resume_session` calls
  `recover` when the session has `unsent`.
- [ ] **Step 5:** On `Attached`, take `recovering`:

```rust
if let Some(it) = s.recovering.take() {
    let text = it.unsent.texts.join("\n\n");
    if !text.is_empty() {
        let typed = s.input.text().to_owned();
        s.input.set(&if typed.is_empty() { text.clone() } else { format!("{text}\n\n{typed}") });
        s.transcript.notice(unsent_note(&it.unsent), Level::Info);
    }
    fx.push(Effect::Adopt {
        old: it.unsent.chats,
        session: it.session.map(|x| x.id),
        text,
    });
}
```

  `unsent_note`: "1 unsent message is back in the input", "2 unsent messages are back in the
  input", plus "; 1 image was not kept" when there were images. On `AttachFailed`, put
  `recovering` back in `offer`.
- [ ] **Step 6:** Enter on an empty input: after the `transcript.selected` check, when `offer` is
  set, `route_for` allows it and `transcript.only_notices()`, call `recover`. `send` clears `offer`.
- [ ] **Step 7:** `unsent_text(&self) -> Option<String>`: `None` while `recovering` is set (the old
  chat still holds the text); else the texts of `queue`, then the input unless it starts with `!`,
  joined by a blank line.
- [ ] **Step 8:** `Msg::OpenAtStart(si)`: in a local-only run the route is `default_route`; else
  `route_for`. On `Ok`, `relaunch` with `new_chat = false`, so what was typed during the lookup
  stays queued, then `LoadHistory`, and `recovering` when it has `unsent`. On `Err`, the reason as
  an error notice and `Effect::StartFresh`.
- [ ] **Step 9:** `view.rs`: after the transcript is drawn, when `offer` is set and
  `only_notices()`, draw one line at `area.y`, cut to the width:
  `Interrupted {age} ago: "{title}" · Enter reopens it · /resume lists all`. When `route_for`
  refuses, its reason takes the place of `Enter reopens it`.
- [ ] **Step 10:** `run.rs`, to keep the match complete: `Effect::Adopt` and `Effect::StartFresh`
  arms with the behaviour of Task 4.
- [ ] **Step 11:** `cargo test -p turbid-chat`: all pass, with no snapshot changed. Commit
  `feat(chat): offer the interrupted conversation and reopen it with its unsent text`.

### Task 4: saving while the chat runs, and opening from the command line

**Files:**
- Modify: `crates/turbid-chat/src/run.rs`
- Modify: `crates/turbid-chat/src/lib.rs`
- Modify: `crates/turbid-chat/src/bin/turbid-chat-harness.rs`
- Modify: `crates/turbid-chat/tests/common/mod.rs`
- Modify: `crates/turbid-cli/src/chat.rs`
- Modify: `crates/turbid-engine/src/supervisor.rs`
- Modify: `crates/turbid-chat/src/sessions.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-chat/tests/sessions.rs`
- Test: `crates/turbid-chat/tests/recover_pty.rs`

**Depends:** T3

- [ ] **Step 1:** Write the failing tests for the arguments, in `turbid-cli/src/chat.rs`:
  `--continue` and `-c` give `Newest`; `--resume x`, `-r x` and `--resume=x` give `Session("x")`;
  `--resume` last, or before another flag, gives `Pick`; none gives `Fresh`.
- [ ] **Step 2:** `pub enum Start { Fresh, Newest, Session(String), Pick }` in `run.rs`, exported.
  `ChatOptions` gains `start: Start` and `default_route: String` (`local:<name>` of the local-only
  target, else `claude`). `initial.resume` is always `None`. `start_arg(&[String]) -> Start`
  replaces `resume_arg`. The harness reads `HARNESS_START` (`continue` or an id),
  `HARNESS_SESSIONS_DIR`, and passes `req.resume` through as today.
- [ ] **Step 3:** Start: `Fresh` and `Pick` launch at once, and `Pick` also runs
  `Effect::LoadSessions`. `Newest` and `Session` look up on `spawn_blocking`, `mark` the
  session with what `interrupted` finds, so its unsent text comes back and its old chat is
  adopted, and answer `Msg::OpenAtStart`; when nothing is found, a notice ("No earlier session in this folder", or
  "Session <id> is not in this folder, so where it ran is not known") and a fresh launch.
- [ ] **Step 4:** The keeper starts after the first frame. `kept` is the chat id it saves for. The
  first launch sends `Open` at once, so text typed while loading is kept. A `new_chat` relaunch
  changes nothing until its launch is `Ok`: then `Open` for the new chat, `Close` for the old one,
  and `kept` moves on. A launch that fails leaves the old conversation running and still kept.
  `Adopt` and `Draft` use `kept`. `Fresh` without `--auto` looks up `interrupted` and
  sends `Msg::Offer` for the first; `LoadSessions` marks its list with the same lookup.
- [ ] **Step 5:** Drafts: after the effects of each round, compare `state.unsent_text()` with the last
  text sent. When it differs and no save is due, one is due in a second; the loop's `wait` is
  shortened to that. When due, send `Keep::Draft`.
- [ ] **Step 6:** Only `Effect::Quit` sets `asked = true`. After the terminal is restored, `Close` is
  sent when `asked`, and otherwise the last draft; then `keeper.finish()`. A signal, a closed input
  and an error leave the chat open.
- [ ] **Step 7:** Tests over the harness, on both systems: a `/clear` whose launch fails, then a kill,
  still offers the first conversation (`HARNESS_FAIL_LAUNCH=2` fails the second launch); and
  `HARNESS_START=continue` after a kill brings back the unsent text, and is not offered again after
  `/exit`.
- [ ] **Step 8:** `cargo test -p turbid-chat -p turbid-cli`. Commit
  `feat(chat): save unsent text and open sessions from the command line`.

### Task 5: end to end, privacy model and docs

**Files:**
- Modify: `crates/turbid-chat/tests/pty.rs`
- Modify: `crates/turbid-chat/tests/pty_windows.rs`
- Modify: `crates/turbid-chat/tests/real_launcher.rs`
- Modify: `crates/turbid-chat/tests/privacy_model.rs`
- Modify: `crates/turbid-chat/tests/common/mod.rs`
- Modify: `docs/chat.md`
- Modify: `docs/chat.pt-BR.md`
- Modify: `docs/usage.md`
- Modify: `docs/usage.pt-BR.md`

**Depends:** T4

- [ ] **Step 1:** `common`: `Opts.dir: Option<PathBuf>`, so that a second chat runs over the folder of
  the first; `Pty::kill` kills the process without a signal it can handle.
- [ ] **Step 2:** The scenario of the spec's Goal, on Linux and Windows: a turn in progress, one message
  queued, one half-typed, wait 1.5 s, kill, start again, see `Interrupted`, press Enter, see the
  earlier messages and both texts. `fake-claude`'s log shows `--resume` and neither text sent.
- [ ] **Step 3:** On Linux: SIGHUP leaves an offer; `/exit` does not; a second chat opened while the
  first runs shows no offer.
- [ ] **Step 4:** `privacy_model.rs`: `Op::Offer(route)` and `Op::TakeOffer`, with a tainted text when
  the route is local. The existing checks must hold, and a tainted text in the input of a chat on
  Claude is a failure when no `/route` came after it.
- [ ] **Step 5:** `real_launcher.rs`: after the local conversation, `turbid run -- --resume <id>` and
  `turbid run -- --continue` start no Claude child with that session.
- [ ] **Step 6:** Docs in both languages. `chat.md`: a section "After a crash" (what is offered, what
  comes back, what is saved and where, closing the window counts as interrupted, 7 days).
  `usage.md`: `--continue`, `--resume <id>` and `--resume` in the chat.
- [ ] **Step 7:** Everything once: `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, the ignored
  `pty` tests as `chat-gates` runs them, and the first-frame benchmark against its 74 ms limit.
  Commit `test(chat): recovery end to end, and its docs`.
