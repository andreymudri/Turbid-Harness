# Chat wave 2: /btw, /diff, plan on Claude → run on local, /stats, /handoff

Status: approved 2026-12-15. Second of three waves (wave 1:
`docs/specs/2026-12-15-chat-wave1-design.md`).

## Decisions

| Decision | Choice |
|---|---|
| `/btw` answer | a box over the conversation, closed with Esc; works while Claude is working; never in the history and never sent to Claude |
| `/diff` | full-screen panel: changed files with +/− on the left, the selected file's diff on the right, against `HEAD` |
| Plan → local | an extra choice in the plan approval, "Yes, and run it on local:<backend>"; the normal approval stays the default |
| `/stats` | full-screen panel, 14 days. Claude from Claude Code's session files of this folder; local from the daemon's traces |
| `/handoff` | a local model sums the session up; a new session on the same route starts with the summary in the input. Never from a local route to Claude |

## Design

### `/btw <question>`

- Sends `AskLocal { purpose: Btw }`: the recap prompt (the last 40 blocks) plus "Question: …",
  with a system prompt that asks for a short, direct answer.
- `ChatState.btw: Option<Btw { question, answer: Option<Result<String, String>> }>`.
- Drawn as a box over the lower half of the conversation: "thinking…" until the answer comes,
  then the answer as Markdown.
- Esc closes it; other keys go to the input as usual. A new `/btw` replaces it.
- With no question: "Usage: /btw <question>".

### `/diff`

- `Effect::LoadDiff`. `run.rs` runs `git diff HEAD --numstat` in the project folder. For each
  file it reads the old text (`git show HEAD:<path>`, empty if new) and the current text
  (empty if deleted).
- It answers `Msg::Diff(Result<Vec<FileDiff>, String>)`, where
  `FileDiff { path, added, removed, change: diff::Change }`. Binary files are listed with
  "binary" and no diff.
- At most 200 files; files over `diff::MAX_READ` show "too large".
- `ChatState.diff_view: Option<DiffView { files, sel, scroll }>` replaces the conversation
  area:
  - on the left, a list `path +a −r`;
  - on the right, `diff::render` of the selected file.
- Keys: ↑/↓ choose, PgUp/PgDn scroll the diff, Esc closes.
- No changes: the notice "No changes against HEAD"; a git failure is a warning notice.

### Plan on Claude → run on local

- On a Claude route, when at least one local route exists, the plan prompt offers a fourth
  choice before "No": "Yes, and run it on local:<first local backend>".
- Choosing it:
  1. allows the plan;
  2. sets the permission mode to accept edits (kept across the relaunch);
  3. switches the route with `switch_route`. Claude → local keeps the session;
  4. queues "Go ahead with the plan." for the local child. The relaunch cuts the answer still
     running on Claude, so the queued message is what carries the work on.
- The notice says what happened.

### `/stats`

- `Effect::LoadStats`. `run.rs` gathers 14 local days, using the day boundaries from
  `turbid_tui::day_start_ms` and the UTC offset from `turbid_tui::local_utc_offset`.
  - **Claude**: Claude Code's session files for this folder (`sessions_dir`), only sessions the
    journal does not mark local or proxied. Each `assistant` line's `message.usage`
    (`input_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens`,
    `output_tokens`) is counted on the day of its `timestamp`.
  - **Local**: a new daemon method, `Method::DayTotals { starts_ms: Vec<i64>, end_ms: i64 }`,
    answers one `Totals` per interval from the trace store (`TraceStore::totals_between`).
    The client sends the day boundaries, so the daemon needs no time zone.
- It answers `Msg::Stats(Stats { days: Vec<DayRow>, note })`. Each `DayRow` has the date,
  Claude input/output tokens, local requests and tokens, cost avoided, and escalations.
- A full-screen panel shows one row per day (newest first), with a bar for Claude against
  local output tokens, and totals at the bottom. Esc closes it.
- The note says that Claude counts only this folder's sessions. With no daemon, the local
  columns show "—" and the note says the daemon is not reachable.

### `/handoff`

- On a local route whose session ran only locally, or on Claude, it sends
  `AskLocal { purpose: Handoff }`. The system prompt asks for a handoff note: the goal, what
  is done, what is left, and the files involved.
- On the answer, it starts a new chat on the same route (as `/clear` does) and sets the input
  to "Continuing from an earlier session:\n<summary>", to be sent or edited.
- It never relaunches from a local route to Claude: the route stays as it is.

## Privacy

- `/btw`, `/handoff` and `/recap` send the transcript to the local model only.
- `/handoff` keeps the route, so a local session's summary never reaches Claude unless you
  switch routes yourself (and Ctrl+T from local to Claude starts fresh, as before).
- `/stats` reads only token counts.

## Testing

- State tests for `/btw` (box, Esc, answer), `/diff` (list, keys, empty, error), the plan
  choice (allow, mode, route switch, queued message; absent on local or without local
  routes), `/stats` (panel and Esc) and `/handoff` (new chat, input, same route).
- A unit test for the Claude usage parse from a session file, with days.
- A daemon test for `DayTotals`, and a `TraceStore::totals_between` unit test.
- Render tests for the `/btw` box and the diff and stats panels.

## Out of scope

Wave 3. Untracked files in `/diff` (git diff HEAD does not list them). Claude usage of other
folders.
