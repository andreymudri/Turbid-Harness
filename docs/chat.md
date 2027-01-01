# Turbid's chat

`turbid run` opens Turbid's own chat: a full-screen terminal interface that drives Claude Code
headless (`claude -p` over stream-json). Claude Code still does the work, with your login
(subscription or API key), your plugins, skills, tools and settings; Turbid draws the
conversation, asks for permissions and moves the chat between Claude and your local models.

`turbid run --claude-ui` opens Claude Code's own interface instead, with the same arguments,
environment and settings. Use it if the chat misbehaves with a Claude Code version outside the
tested range (`turbid doctor` checks it: `>=2.1.346,<2.2`).

`turbid run --worktree [name]` works in a new git worktree, `.turbid/worktrees/<name>` on the
branch `turbid/<name>` (a random `wt-…` name when none is given), made from `HEAD`. The chat,
Claude Code, `/diff` and `/review` all run there; the folder has a `.gitignore`, so your
checkout stays clean. When the run ends, a worktree with no changes, no new files and no new
commits is removed with its branch; any other is kept, and Turbid prints its path, its branch and
how to remove it. Ignored files count as new, except what a build, a test run or an install makes
again, such as `target`, `node_modules` and `.venv`.

Those that are kept take disk space, often with a build each. `turbid worktrees` lists the ones of
this repository with their size and what you would lose. `turbid worktrees clean` asks, and then
deletes only those with nothing to lose: no uncommitted or ignored files of yours, every commit on a
remote, a tag or another branch, and no Turbid chat open in them. It cannot see other programs, so
close those first. Once deleted, the chats of that worktree can no longer be continued.

`turbid run --auto` works in such a worktree with nobody present ([auto-mode.md](auto-mode.md)).

## The screen

From the top: a header (project, branch, session, tokens, time, cost), the conversation, a
permission or plan panel when Claude Code asks, the input, and the status bar. The route is
coloured: teal for local, amber for Claude. With `NO_COLOR` set, no colour is used and
everything colour says is also said in text (bold, underline, `░`).

**The conversation is a timeline.** Each turn opens with a separator that says its number, the
route it ran on, how long it took and what it cost (`free` on a local route). A rail on the left
takes the colour of the route each turn ran on, so a switch is visible where it happened.
Answers are rendered markdown (headings, lists, tables, quotes, code blocks, inline code). A
`▌` cursor follows a streaming answer.

**Tool runs fold.** Tool calls show as one line from the start, with each tool's status (`▸ 3 tools ✓ Read config.rs …`);
an edit shows its diff when opened. Earlier sessions (for example the local turns left behind
by a switch to Claude) fold to one line each and are never sent. Alt+↑/↓ walk the folded
groups, Enter opens or closes the selected one, Esc stops selecting. A search hit inside a
fold opens it.

**Thinking stays out of the conversation.** While Claude thinks, its latest thoughts show live
in a *thinking* box in the right column; click it to read the whole block, click again to fold
it. Ctrl+O puts the thinking blocks back in the conversation.

**While Claude works**, a line above the input says what it is doing, for how long and how
many tokens it wrote (`✻ Running the tests… (7m 24s · ↓ 23.6k tokens · thinking)`). Claude's
task list lives in the right column's *plan* box. Without the column (under 120 columns, or
hidden with Alt+P) it goes under the working line instead: the last task done (struck
through), the one in progress, the next ones, and `… +N tasks (X open, Y done)` for the rest;
when neither has room, the status bar says `☐ N todos`. The list follows `TodoWrite` and the
task tools (`TaskCreate`, `TaskUpdate`, `TaskList`).

**The right column** (120 columns or more) shows only the boxes that have something to say:
*goal* (the `/goal` Claude Code is working towards, how many checks found it not met yet and
what the last one said; a click shows it whole), *thinking*, *plan* (the task list, while Claude works and after), *routes* (only once both
routes were used, by tokens), *pace* (tokens per second of recent local turns) and *context*.
With nothing to show, the column closes and the conversation takes the width. The context box
comes from Claude Code itself (the same `get_context_usage` request behind `/context`): the
window, what fills it by category, and the free space. Turbid never guesses the window from the
model name; until Claude Code answers, the status bar shows only the tokens in use (`ctx
84.9k`). It asks again after each turn, after a compaction and after every relaunch, with
the full count `/context` uses, and takes the window its rows add up to. The last answer is kept
in `context-usage.json` next to the journal (`~/.local/share/turbid/`, or `$TURBID_HOME/data`;
readable by you only), for when the meter and
`/context` disagree. Alt+, and Alt+. (or Alt+<
and Alt+>) narrow and widen it, Alt+P hides or shows it, and its left edge can be dragged with
the mouse. The width is kept between runs (`chat-layout.json` next to the journal).

**The input** sits in a box in the route's colour. While a prompt or question is open above it,
the box dims and says `answer above`.

**Questions.** When Claude asks with AskUserQuestion, the panel is a picker, not a permission:
one tab per question, ↑↓ to move, Enter or a click to pick (Space toggles in a multi-select
question), `Other` to type your own answer, ←→ between questions, and a last tab to review and
submit. Esc dismisses the question and Claude carries on. The answer goes back to Claude Code as
the tool's `answers`, and the conversation keeps a line with what you chose.

**Commands** take one line: a Bash call reads its description (or its first step and `+N
steps`); Ctrl+O shows the command split at `&&`, `||`, `;` and `|`, one `$` line per step, and
the permission panel always does. Answers wrap at about 110 columns however wide the terminal. The permission panel adds a risk badge
(safe, caution, destructive). Tools with no summary of their own (MCP tools, for example) show
as `server › tool` with their first fields, never as raw JSON.

**Clicks.** Most things on screen take a click: a folded tool run or session opens, a permission
choice or a question option is picked, a slash-menu row is chosen, the thinking box opens. In the
status bar the route opens the route picker, the model opens `/model`, the mode cycles (outside
`default`, which has no block: Shift+Tab), the goal opens the *goal* box, the context meter opens
`/context`. File paths and URLs in answers are underlined: a click opens a
URL in the browser and a file in `$VISUAL` or `$EDITOR` (at its line when the path says
`file.rs:42` and the editor takes `+N`). A click acts when the button comes up without moving.

**Copying code.** Each code block of an answer has a `copy` button at the right of its first row: a
click copies the code as it was written, without the indent, the line wrapping or the newline at
the end.

**Selecting text.** Drag over the conversation (or the right column) to select: the selection
shows reversed and is copied when the button comes up, through the terminal (OSC 52) and
`wl-copy` or `xclip` when present; the status bar says how much was copied. Ctrl+C right
after selecting copies again and interrupts nothing. Shift+drag still gives the terminal's own
selection in most terminals.

**The status bar** is a row of blocks: route, model (not on a local route, where Claude Code
still names a Claude model), the permission mode when it is not `default`, the goal while a
`/goal` is set (`◎ goal · 2 checks`, or `⏸ goal paused`; a click opens the *goal* box, or below
120 columns writes the goal into the conversation), a context meter (at 100 columns or more),
what Claude Code is doing (`waiting for you` while a prompt or question is open), then the
hints, dropped whole from the end when the row is short. When a key does something right
now (a permission prompt, quit armed, a selection, a running turn) its hint is never cut: the
other blocks give way first.

**The Claude usage limit** comes from Claude Code's `rate_limit_event`. Past a warning threshold
the bar shows `usage 85%`; at the limit it shows `limit · resets in 2h 5m`, and the chat says
once that Ctrl+T continues on a local model. Nothing switches by itself, and nothing switches
back when the limit resets. Only subscriptions get this event, and a subscription's
`total_cost_usd` is not a bill: from the first one on, no dollar amount shows in the header, the
turn separators or `/status`.

**The welcome card** opens a fresh chat: the logo, where the chat runs and the first keys. While
the chat loads, drops ripple through the logo; when Claude Code is ready, one last ring crosses it
and it rests (about 2.6 seconds, and nothing waits for it). Below 80x24 a title line takes the
logo's place. Startup notes show under the card when both fit, and the first message replaces it.

The first frame is drawn before the route is ready. Type at once: what you send is queued and
goes out when Claude Code is ready.

**Editing a queued message.** A message sent while Claude works shows `(queued)` until Claude
starts on it. ↑ on an empty input takes the latest queued one back, with its images and the
output of `!` commands: edit it and press Enter to send it again, or Ctrl+C to drop it. If Claude
already has it, the status bar says so and nothing changes.

## Keys

| Key | What it does |
|---|---|
| Enter | send |
| Shift+Enter, Ctrl+J, `\` at the end | new line |
| Esc | interrupt Claude; twice on an empty, idle input: rewind files to an earlier message |
| Ctrl+C | clear the input, then interrupt, then twice to quit |
| Ctrl+D | quit (on an empty input) |
| Ctrl+O | show or hide tool details |
| Alt+↑ / Alt+↓ | select the previous / next folded tool run or earlier session |
| Enter (empty input, something selected) | open or close it |
| Alt+, / Alt+. | narrow / widen the right column |
| Alt+P | hide or show the right column |
| Shift+Tab | next permission mode (`auto` only in a worktree session: [auto-mode.md](auto-mode.md)) |
| ↑ (empty input) | edit the latest queued message; with none queued, the previous prompt |
| Ctrl+T | next route (Claude, each local backend) |
| PgUp / PgDn, mouse wheel | scroll |
| Ctrl+R | search earlier prompts (all sessions) and put one back in the input |
| Ctrl+F | find text in the conversation: Enter older, Shift+Enter newer, Esc close |
| Ctrl+V | paste an image from the clipboard (needs `wl-paste` or `xclip`; Alt+V on Windows) |
| `@` | attach a file: a fuzzy list of the project's files (ignores what git ignores) |
| `/` | commands: Turbid's, then Claude Code's (built-ins, yours, plugin skills) |
| F2 | Turbid's management screens; q, F2 or Ctrl+C come back |
| Ctrl+Z | suspend; `fg` resumes (undo on Windows) |
| Ctrl+G | edit the input in `$VISUAL` or `$EDITOR` (else `vi`, or Notepad on Windows), run through `sh` like git does; Ctrl+C there is the editor's, Ctrl+Z stops the editor and the chat together |
| Ctrl+K / Ctrl+Y | cut from the cursor to the end of the line / paste what was cut (Ctrl+U and Ctrl+W cut too) |
| Ctrl+_ (or Ctrl+/) | undo the last edit of the input |
| Ctrl+S | set the draft aside and clear the input; Ctrl+S on an empty input brings back the latest (several drafts stack) |
| `!command` | run it in the project folder, without the terminal (a password prompt fails instead of reading your keys); stopped with everything it started after 120 s; its output goes with your next message. While the input starts with `!`, the box turns purple and reads `bash mode`; delete the `!` to leave it |

Ctrl+T, Ctrl+R, Ctrl+F, Ctrl+O, Alt+P, Ctrl+S, Ctrl+_, Ctrl+K, Ctrl+Y, Ctrl+G, F2 and Ctrl+V
can be moved to other keys in `[chat.keys]` (see [configuration.md](configuration.md#chat));
`/help` lists the keys in use. Enter, Esc, Ctrl+C, Ctrl+D, Ctrl+Z, the arrows, the input's
Emacs keys and the permission panel stay as they are, and so do Ctrl+M, Ctrl+I, Ctrl+[ and
Ctrl+H, which terminals send as Enter, Tab, Esc and Backspace.

Permission prompts take y (allow), n or Esc (deny), the number of a listed choice, or the
arrows and Enter. A prompt that just
appeared ignores keys for 400 ms, so a key meant for the input never allows a tool.

A plan Claude proposes on the Claude route, with a local backend enabled, can also be approved
with "Yes, and run it on local:<backend>": the plan is allowed with edits accepted, the route
switches to the local model in the same session, and "Go ahead with the plan." is queued for
it. Whatever Claude was still writing is cut by the switch.

## Files and images

- **`@path`**: Claude Code reads the file itself. Paths with spaces are quoted for you.
- **Images**: paste the path of a png, jpg, gif or webp file (terminals paste dropped files this
  way), or press Ctrl+V with an image on the clipboard. An `[image N]` chip appears in the
  input; delete the chip to drop the image. Images over 5 MB once base64-encoded (about 3.75 MB on disk) are refused.

## Commands

Turbid's own: `/model`, `/permissions`, `/resume`, `/route claude|local[:backend]`, `/clear`,
`/help`, `/exit` and `/quit`. `/clear`, `/resume` and a route switch keep the model picked with
`/model` and the permission mode (bypassing permissions excepted), as Claude Code's `/clear`
does. Any other `/command` goes to Claude Code as typed.

Claude Code's headless mode refuses some of its own commands ("isn't available in this
environment"), so Turbid does them itself:

| Command | What it does |
|---|---|
| `/memory [project\|local\|user]` | opens `./CLAUDE.md`, `./CLAUDE.local.md` or `~/.claude/CLAUDE.md` in your editor; Claude Code reads it at its next start (`/clear` or a route switch) |
| `/add-dir <path>` | restarts Claude Code on the same route and session with `--add-dir <path>`; later launches keep it, except that a folder added on a local route is never passed to Claude; a folder that is gone is skipped with a note |
| `/rewind` | the rewind list, as Esc twice: files back to before an earlier message |
| `/review [ref]` | a local model reviews `git diff HEAD` (or the diff against a ref) through the daemon; the findings appear in the chat and, when the input is empty, fill it as "Fix these review findings: …" to send or clear. A diff larger than the local model's context takes (from `backends.<name>.context`, else 200 KB) is cut and the answer says so; untracked files are reviewed too. Nothing goes to Claude until you press Enter |
| `/recap` | a local model sums up where the session stopped, in one line. It also comes by itself when you come back to the terminal after `chat.recap_after_min` minutes away (15 by default; 0 turns it off) |
| `/btw <question>` | a local model answers a side question from the recent conversation, in a box Esc closes; it works while Claude is working, and nothing goes into the conversation or to Claude |
| `/handoff` | a local model writes a handoff note (goal, done, left, files); a fresh session starts on the same route with the note in the input, to send or edit. It never moves a local session to Claude |
| `/diff` | a full-screen panel of the files changed against `HEAD` (`+added −removed`) and the selected file's diff: ↑↓ file, PgUp/PgDn scroll, Esc or q close. Untracked files (not ignored) are listed as new files |
| `/stats` | a full-screen panel of the last 14 days: Claude tokens read and written (this folder's sessions that ran only on Claude, from Claude Code's own files) and local requests, tokens and cost avoided (from the daemon), with totals |
| `/fork` | continues the conversation in a new session on the same route (`--fork-session`); the original stays in `/resume` |
| `/rename <name>` | names the session; `/resume` and `/status` show the name |
| `/loop [interval] <message>` | sends the message now and again after every interval (`5m`, `2h`, `1d`; `10m` when left out, at least `1m`), counted from the end of the last round. Only `/loop clear` ends it: Esc stops the round, not the loop, and it goes on after `/clear`, `/resume` and a route switch. `/loop` alone says what runs, and the status bar shows `↻ loop 5m`. A loop started on a local route waits while the chat is on Claude. It lives in the open chat: closing Turbid ends it. Every round uses your Claude quota like any message, and in auto mode each round is a run of its own, with its own limits. It replaces Claude Code's `/loop` |
| `/copy [N]` | copies the last answer (or the Nth latest) to the clipboard as Markdown, through the terminal (OSC 52, works over ssh) and `wl-copy` or `xclip` when present |
| `/export [file]` | writes the conversation as Markdown (default `turbid-export-<time>.md` in the project folder; `~/` works); the file is readable by you only and an existing file is never replaced |
| `/status` | Claude Code's version, route, model, mode, session, context and added folders |
| `/hooks` | lists the hooks in your user, project and local settings (read-only) |

`/statusline` shows which items the status bar has and how to change them (`[chat]
status_items`). `/vim`, `/terminal-setup` and `/bashes` answer with why Turbid does not have them.

When a turn ends, or Claude asks for a permission, while the terminal does not have focus, Turbid
rings the bell and sends one desktop notification (OSC 777 on foot and rxvt, OSC 9 elsewhere;
terminals ignore what they do not know). A terminal that does not report focus gets it only for turns longer than 30 s.

Privacy: `!` output run for a local conversation never goes to Claude: it is dropped when you
switch from local to Claude, and when a switch fails. Folders added with `/add-dir` on a local route
are not passed to a Claude launch either (switch, `/clear` or `/resume`).

## Routes and privacy

- Switching from a **local route to Claude** starts a fresh session: nothing from the local
  conversation is sent, messages still queued are dropped, and a banner says so.
- Switching from **Claude to local** (or local to local) continues the same session.
- While a switch is under way, whatever the Claude Code being left still prints (its answer,
  echoes, results, permission requests, session id) is dropped once the new route attached, and
  a question it asked is never answered into the new one. A message dropped this way is shown
  `(not sent)`.
- `turbid run --local` never offers Claude.
- A session that ever ran on a local route, or that Turbid cannot prove ran only on Claude,
  resumes only on a local route.

## After a crash

If the chat, the terminal or the machine dies, the next `turbid run` in the same folder offers the
conversation above the welcome card. Enter on the empty input reopens it; typing starts a new chat.

- **What comes back:** the conversation, with its earlier messages, and in the input the messages
  Claude Code had not confirmed and the text you were typing. Nothing is sent by itself: a message
  may have arrived just before the crash, so read it first. Images are not kept.
- **What is offered:** a chat you did not end with `/exit`, `/quit`, Ctrl+D or Ctrl+C twice, for
  seven days. Closing the window counts as interrupted. A chat still open is never offered.
- **The others:** `/resume` lists every session of the folder and marks the interrupted ones.
- **Routes:** a conversation that ran on a local model reopens only on a local route.
- **What is saved:** the unsent text, a second after it changes, in `chat.db` in Turbid's data
  folder. It already holds your prompts, and only your user can read it. `!` commands are not saved.

A run with `--worktree` belongs to its worktree: run `turbid run` in that folder to get the offer.
`turbid run --auto` makes no offer.

From the command line, `turbid run -- --continue` opens the newest session of the folder,
`turbid run -- --resume <id>` that one, by id or `/rename` name, and `turbid run -- --resume` the
list. The rule about local conversations holds here too. In API-key mode every session went through
the proxy, so it counts as maybe local.

## Suspending

Not on Windows, where Ctrl+Z undoes the last edit of the input ([windows.md](windows.md)).

Ctrl+Z (or `kill -TSTP`) gives the terminal back and stops the chat; `fg` brings it back. When
the terminal has no job control, such as `tmux new 'turbid run'`, nothing could resume a
stopped chat, so it does not stop and says why.

## Measured targets

Checked on every push by the `chat-gates` CI job, in a real pseudo-terminal on a release build
(`crates/turbid-chat/tests/perf.rs` and `pty.rs`):

| Target | Limit |
|---|---|
| First frame (p95 of 20 launches, route preparation slowed to 2 s) | < 50 ms |
| Key to frame while Claude streams 5,000 tokens/s (p99) | < 16 ms (< 32 ms through a Windows pseudoconsole, which adds up to 16 ms) |
| Scroll frame over 10,000 messages (p99) | < 16 ms |
| Resident memory holding 10,000 messages | < 60 MB |
| Terminal restored after SIGTERM, SIGHUP, a panic and Ctrl+Z | always |

Colours come only from the theme (`crates/turbid-tui/src/theme.rs`); a test fails on any other
colour literal.
