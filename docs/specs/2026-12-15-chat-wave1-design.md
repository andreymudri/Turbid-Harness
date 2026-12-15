# Chat wave 1: copy, usage limit, local review and recap, fork, rename, input editing

Status: approved 2026-12-15. First of three waves taken from a survey of other coding harnesses
(Claude Code, Codex CLI, Gemini CLI, Aider, opencode, Crush, Cline, Goose, Amp).

## Statement

"Procure features do Claude Code e de outros harnesses que podemos aplicar aqui no Turbid" →
the survey listed 15 items, and the user said "todos". Wave 1 holds the small chat items.

## Decisions

| Decision | Choice |
|---|---|
| Split | Three waves by effort. Each wave gets its own spec, plan and PR |
| Wave 1 | `/copy`, usage limit, `/review`, `/fork`, input editing, `/rename`, `/recap` |
| Wave 2 | `/btw`, `/diff`, plan on Claude → run on local, `/stats`, handoff |
| Wave 3 | configurable status bar, remappable keys, `turbid run --worktree` |
| LSP diagnostics tool | Rejected: Claude Code already gets LSP through plugins; effort L for little gain |
| How the chat calls a local model | Through the daemon (`Method::Infer` on the control socket), never straight to a backend |
| Which model answers `/review` and `/recap` | Always local, even in a Claude session (free, and nothing leaves the machine) |
| Usage limit reached | Show it and offer Ctrl+T; never switch the route by itself |
| `/recap` trigger | `/recap`, plus automatically on focus regained after `chat.recap_after_min` (default 15, 0 = off) |
| `/review` default | `git diff HEAD`; `/review <ref>` diffs against a ref |
| `/review` output | A notice in the chat, plus the input pre-filled with the findings for Claude, to send or discard |

## Design

### Shared: a local answer through the daemon

- `ChatOptions` gains `local_backend: Option<String>` and `recap_after: Option<Duration>`.
  The CLI fills them:
  - the backend is `agents.review.backend` if set, else the first enabled backend (the same rule
    as `turbid-mcp`'s `backend_for`);
  - `recap_after` comes from the new `[chat] recap_after_min`.
- A new `Effect::AskLocal { purpose, system, prompt }`. `run.rs` executes it:
  - it opens a `ControlClient` on `ChatOptions.socket` and sends an `InferRequest` with
    `RequestClass::Auxiliary`, `Priority::Interactive` and `origin = "chat:<purpose>"`, so it
    shows in `turbid why`;
  - it answers with `Msg::LocalAnswer { purpose, result: Result<String, String> }`.
- With no daemon or no backend, the result is an `Err` and the chat shows a warning. It never
  falls back to Claude.

### 1. `/copy [N]` (done)

- Copies the Nth latest assistant answer (1 = last) as Markdown, through `Effect::Copy`.
- With no answers: "Nothing to copy yet". A bad N: "Usage: /copy [N], N from 1 to K".

### 2. Usage limit

- `rate_limit_event` leaves `QUIET_TYPES`. Claude Code documents its `rate_limit_info` fields:
  - `status` is `allowed`, `allowed_warning` or `rejected`;
  - `resetsAt` is in unix epoch seconds;
  - `utilization` is a fraction, 0 to 1.
- The chat keeps the latest value in `ChatState.usage`, and the status bar shows it:
  - `allowed_warning` shows `usage 85%`, styled as a warning;
  - `rejected` shows `limit · resets in 2h 5m`, styled as an error (time left, so no time
    zone is needed);
  - `allowed` shows nothing.
- On a change to `rejected` in a Claude route, one notice: "Claude usage limit reached; resets
  in 2h 5m · Ctrl+T continues on a local model". Nothing switches by itself.
- Unknown or missing fields are ignored.

### 3. `/review [ref]`

- Runs `git diff HEAD` (or `git diff <ref>`) in the project folder.
- An empty diff gives "Nothing to review".
- The diff is cut at 200 KB, with a note in the prompt.
- It sends `AskLocal` with the reviewer system prompt: one finding per line,
  `severity path:line — issue — suggestion`, or `no findings`.
- The answer is shown as a notice. When there are findings and the input is empty, the input is
  set to "Fix these review findings:\n<findings>", ready to send or clear.

### 4. `/fork`

- Needs a session id. Without one: "Nothing to fork yet".
- Relaunches on the current route with `RelaunchRequest { resume: Some(id), fork: true }`.
- `with_resume` appends `--fork-session` when asked. Claude Code then gives the fork a new
  session id, and the original stays in `/resume`.
- The transcript stays on screen, with a notice: "Forked; the original session is still in
  /resume".

### 5. Input editing

| Key | Action |
|---|---|
| Ctrl+K | cut from the cursor to the end of the line, into a kill buffer |
| Ctrl+Y | paste the kill buffer (Ctrl+U and Ctrl+W also fill it) |
| Ctrl+_ (also Ctrl+/ and Ctrl+7) | undo the last edit (up to 100 states) |
| Ctrl+S | stash the draft and clear the input; with an empty input, bring the stash back |

### 6. `/rename <name>`

- Stores the name in a new journal table, `session_names(claude_session PRIMARY KEY, name)`.
- `/resume` shows the name instead of the first prompt, and `/status` shows it.
- `/rename` with no name shows the usage. A new name replaces the old one.

### 7. `/recap`

- Sends `AskLocal` with the last 40 transcript blocks (user and assistant text only; tools
  appear by name) and asks for one line: what the session was doing and where it stopped.
- Shown as an info notice that starts with "Recap:".
- Automatic: on focus regained after `recap_after` away, when the session has at least one
  answer, no turn is running and a local backend is enabled. At most once per time away.

## Privacy

`/review` and `/recap` send project content to the local model only, which never leaves the
machine. No command here sends anything to Claude unless you press Enter on the pre-filled
review input.

## Testing

- `tests/parity.rs`: one state test per command, with the effects and notices.
- `rate_limit_event` fixtures for warning, rejected and allowed, checking the bar text and the
  single notice.
- `AskLocal` → `LocalAnswer`, with the answer handled in state for review (pre-fill) and recap
  (notice).
- Input-editing tests in `tests/input_features.rs`.
- The journal `session_names` round-trip.
- `with_resume` with fork in `turbid-engine`.

## Out of scope

Waves 2 and 3, and the LSP tool (rejected above). Switching back to Claude when the limit
resets is not done; the user does it with Ctrl+T.
