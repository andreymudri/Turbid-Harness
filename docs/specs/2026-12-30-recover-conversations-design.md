# Recovering a conversation after a crash

Date: 2026-12-30. Status: approved by the user. Details corrected
while planning are marked (plan).

## Goal

When the chat, the terminal or the machine dies, the next `turbid run` in that folder offers the
interrupted conversation, and reopening it loses nothing the user had written.

It is done when killing the chat (`kill -9` on Linux, ending the process on Windows) in the middle
of a turn, with one message queued and another half-typed, and then running `turbid run` and
pressing Enter brings back the conversation, its earlier messages and both texts.

## What exists today

- Claude Code saves each session as it goes. `/resume` lists the 50 newest for the folder.
- When only Claude Code dies, the engine restarts it with `--resume` and sends again what was
  never echoed.
- `turbid run -- --continue` is dropped: the engine removes the flag and has no session to put in
  its place.
- `turbid run -- --resume <id>` reopens the session without showing its earlier messages, and
  without the route check of `/resume`: a local session can be reopened on Claude.
- Messages never echoed stay in the journal under a chat id that nothing reads again.
- A half-typed prompt and the Ctrl+S stash exist only in memory.

## Decisions

| Decision | Choice |
| --- | --- |
| After a crash | Offer the conversation on the welcome card; never reopen it unasked (user) |
| Unsent text | Queued messages and the half-typed prompt both come back to the input (user) |
| Sending | Nothing recovered is sent by itself |
| Key | Enter on an empty input while the offer shows |
| What counts as interrupted | Any end other than one the user asked for in the chat |
| Scope of the offer | Same folder, newest first, at most 7 days old |
| Route | The rules of `/resume`, for every way of reopening |

## Knowing that a chat was interrupted

The `chats` table gains `cwd`, `draft` and `closed` (0 or 1), added with `ALTER TABLE` when
missing. Rows from before the change have no `cwd` and are never offered.

- **Closed** is set to 1 when the user quits (`/exit`, `/quit`, Ctrl+D, Ctrl+C twice), and for the
  old chat when `/clear`, `/resume` or a switch to a new chat leaves it. A hangup, a terminate
  signal or a closed input does not set it: a terminal that crashes on Linux sends exactly a
  hangup, and that is a case to recover. The cost is that closing the window on purpose is
  offered too.
- **Still running** is told by an OS file lock, held for the life of the process on
  `<data>/chats/<chat id>.lock`. The system releases it however the process ends, so a second
  chat open in the same folder is never offered, and no process id is compared. If the lock cannot
  be created, the chat works as before. Free lock files older than a day are removed at the next
  start: a younger one may belong to a chat that is just opening (plan).

A chat is offered when it has the same `cwd`, `closed = 0`, a free lock, and either a session file
or unsent text.

## The offer

One line above the welcome card, on the row that is blank otherwise, so neither the card nor the
logo moves (plan). It shows when the lookup finishes, after the first frame:

    Interrupted 5 min ago: "fix the flaky gate test" · Enter reopens it · /resume lists all

- Typing or sending anything starts a new chat as usual, and the line goes away with the card. The
  conversation stays available: it is offered again next time, and is in `/resume`.
- The old chat is closed, and its texts put in the input, only when the new launch attaches. If
  the launch fails or a switch replaces it, the old chat is still interrupted and no local text
  is left in the input of a Claude chat (plan).
- A chat that died before it had a session is offered by its first unsent text, and reopens as a
  new session on the same route (plan).
- With several interrupted chats, the newest is offered. The others stay in `/resume`, marked
  `interrupted`.
- A chat whose route cannot be used now (local backend off, or a Claude session in a local-only
  run) shows the reason in place of the key.
- With `--auto`, or when a session was given on the command line, there is no offer.

## Unsent text

- **Queued:** messages with `acked = 0 AND dropped = 0` for that chat, oldest first.
- **Half-typed:** saved to `chats.draft` at most one second after it changes, so steady typing
  is saved too, and cleared on send. Messages waiting for Claude Code to start are saved with it,
  because the journal does not have them yet (plan). It
  goes in the journal, which already holds prompts in plain text and is readable by its owner
  only. `!command` lines and answers to questions are not saved.
- On reopening, the texts go to the input joined by a blank line, with the note "2 unsent messages
  are back in the input". The old rows are then marked dropped.
- Claude Code may have received a message just before the crash without echoing it. That is why
  the text comes back for review and is not sent.
- Images pasted into a queued message are not restored; the note says so.

## Opening from the command line

- `--continue` and `-c` pick the newest session of the folder, by the order `/resume` uses. With
  none, a new chat opens with a note.
- `--resume <id>` and `--continue` go through the same function as `/resume`: route check, earlier
  messages shown, unsent text restored.
- A local session, or one that may be local, opens on its local route or not at all. An id with no
  file in this folder has no known route: the chat says so and starts new.
- In a local-only run, any session of the folder opens on the run's local route, Claude's too, as
  `docs/local-only.md` already documents for `--resume`. Nothing leaves the machine (plan).
- In API-key mode every session goes through the proxy, so it counts as maybe local, as it does in
  `/resume` today.
- `--resume` without an id opens the `/resume` list.
- `--claude-ui` is unchanged: the flags go to Claude Code as they are.

## Failure

Recovery never stops a chat from opening. A journal that cannot be read, a missing session file or
a failed lock leads to a normal new chat, with a note when something was expected.

## Tests

- Journal: old databases gain the columns; draft, closed and interrupted queries.
- Lock: a chat running in another process is not offered; a killed one is.
- State: Enter takes the offer, typing does not; each quit path sets `closed` or leaves it.
- Privacy: `--resume` and `--continue` on a local session never launch the Claude route.
- End to end with `fake-claude`, on Linux and Windows: the scenario under Goal.
- The first-frame limit in the benchmark still holds.

## Left out

| Item | Why | Reopen when |
| --- | --- | --- |
| Restoring pasted images | Needs image files kept on disk | Someone loses one in a crash |
| Interrupted chats of other folders | `/resume` is per folder too | `/resume` covers all folders |
| Keeping the Ctrl+S stash | Set aside on purpose, and rarely long | A stash is lost in a crash |
