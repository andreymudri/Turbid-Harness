# Turbid chat: C2 validation (commands, sessions, route switch, panels)

Date: 2026-12-12. Branch `claude/project-thread-faflvv`. Plan tasks 6–8 of
`docs/plans/2026-12-12-turbid-chat.md`.

## What C2 adds

- **`/` menu.** Turbid's commands (`/model`, `/permissions`, `/resume`, `/route`, `/clear`,
  `/help`) first, then every command Claude Code's `initialize` reports (built-ins, user
  commands, plugin skills with their plugin as a tag). Fuzzy on names and aliases (nucleo), exact
  and prefix matches first. Up/Down move, Tab completes, Enter runs (or completes when the
  command takes arguments), Esc closes. Any other `/command` goes to Claude Code as typed.
- **Pickers** for model (`set_model`), permission mode (`set_permission_mode`), route and
  session, with type-to-filter.
- **Sessions and `/resume`.** Lists `~/.claude/projects/<slug>/*.jsonl` (or under
  `$CLAUDE_CONFIG_DIR`), newest 50: title, last message, age, route. Links are not followed; files
  over 32 MiB are not read. The chosen session's text is shown again.
- **Route switch** (`/route`, Ctrl+T) with the approved privacy rule:
  - local → Claude: fresh chat and session, no `--resume`, the old chat's unsent messages are
    dropped, the local transcript is put away behind a one-line note, and a banner says nothing
    was sent.
  - Claude → local and local → local: the same session continues (`--resume`).
  - A local-only run (`turbid run --local`) never offers Claude, and the CLI refuses to prepare
    Claude for it even if asked.
  - Messages typed while the new route starts are queued for it, never sent to the old child.
- **Which sessions may go to Claude.** The journal now records every route a session ran on
  (`session_routes`). A session that ran on a local route once resumes only on a local route. A
  session Turbid's chat did not start but whose file shows `provider: customEndpoint` (any
  proxied run, local or not) is treated as possibly local: it resumes only on a local route, and
  cannot be chosen when none is enabled.
- **Plan mode.** `ExitPlanMode` shows the plan as markdown under "Ready to code?" with: auto-accept
  edits (allow + `acceptEdits`), manually approve edits (allow + `default`), keep planning (deny,
  stay in plan mode; also Esc).
- **Todos.** The last top-level `TodoWrite` is shown beside the transcript at 120 columns or more,
  and as "☐ N todos" in the status bar below that. A subagent's todos do not replace the main list.
- **F2** opens Turbid's management screens (the same ones as `turbid tui`) inside the chat; q, F2
  or Ctrl+C return to the chat.
- **Rewind.** Esc twice on an empty, idle input lists earlier messages (newest first); choosing one
  sends `rewind_files` for it.

## Checks

| Check | Result |
|---|---|
| `cargo test --workspace` | 944 passed, 0 failed |
| `cargo clippy --workspace --all-targets -D warnings`, `cargo fmt --check` | clean |
| New tests | `tests/commands.rs` (8), `tests/route.rs` (7), `tests/sessions.rs` (6), `tests/panels.rs` (6), `commands` unit tests (4), CLI `a_local_only_run_never_prepares_claude_and_lists_no_claude_route`, engine `a_fresh_relaunch_drops_any_resume_from_the_command_line`, journal `a_session_remembers_every_route_it_ran_on` |
| PTY run, real claude 2.1.346 against a mock API (100×30) | `/` menu listed Claude Code's commands; `/comp` filtered to `/compact` and `/autocompact`; `/model` opened the picker with the 5 models from `initialize`; `/route local` with no backend was refused with a message; F2 showed the management screens and q returned; Ctrl+C twice exited with status 0 |

## Found and fixed while validating

- `ratatui::Terminal::clear` asks the terminal for the cursor position. The chat's key reader
  thread swallowed the answer, so the query timed out and the chat **exited with an error**. This
  hit F2 and, since C1, the return from Ctrl+Z. The chat now clears the screen with a plain escape
  and starts a fresh terminal buffer instead. Seen in the PTY run, fixed, PTY run green.

## Deviations from the plan

- **Rewind keeps the transcript.** `rewind_files` restores files only; Claude Code still has the
  later conversation. Cutting the transcript would show a conversation Claude does not have, so the
  chat keeps it and says so (`/clear` for a fresh start).
- **The local transcript is put away, not kept expandable.** A one-line note replaces it.
- **F2 runs the management screens' own loop** on the chat's terminal and keys, instead of a
  drawing function called from the chat loop. Same screens, no second copy of their logic. Engine
  events wait while they are open.
- **The rewind scenario test is at the state level** (the effect sent), not against `fake-claude`:
  that binary belongs to the engine crate. The engine already tests that control requests reach
  Claude Code and answers come back.
- **Subagent tree** was already in C1 (children nested under their Task card, collapsed, Ctrl+O to
  expand); C2 adds no new code for it.

## Not verified

- A real model turn (no Claude login in the sandbox).
- `/resume` against real session files written by a logged-in Claude Code; the format is the one
  recorded from claude 2.1.346 against the mock.
- The `provider` value Claude Code writes for a direct subscription run (assumed not
  `customEndpoint`; only `customEndpoint` was seen).

## Phase gate (C2)

The first gate run **failed**: two lenses independently found that a message queued for a local
route could reach Claude. Fixed, each with a test that fails when the fix is reverted (12
mutations, all red):

- **High.** Messages typed while a route was starting stayed queued across a switch to Claude
  and were sent to Claude when it attached. Now any relaunch into a new conversation drops the
  queue (with a note).
- **High.** Before the first route attached (or after it failed), the route was a placeholder that
  `/clear` mapped to Claude and Ctrl+T treated as not local. A placeholder now maps to the default
  route, and any route not known to be Claude counts as local for the privacy rule.
- A switch still starting could not be taken back ("Already on …"); switches now compare against
  the route being started.
- A failed switch left the chat queuing forever; it now stays on the old route, says so, and drops
  what was typed for the new one.
- A session the chat saw only on Claude but whose file names a custom endpoint (continued locally
  outside the chat) was resumable on Claude; it now counts as maybe local.
- After `/resume`, an echo id could land on a history message, so rewind used the wrong point.
- Claude Code's folder name replaces every non-alphanumeric character (per UTF-16 unit) and cuts
  long paths with a hash; `/resume` used a narrower rule and missed such folders.
- Disabled picker rows are marked "(unavailable)" so they show without colour, and choosing one
  says why. With neither `HOME` nor `CLAUDE_CONFIG_DIR`, no sessions are listed.
- New tests also cover the launch-generation and chat-id helpers, the journal lookup when listing
  sessions, the size cap, plan "keep planning" by choice, single Esc, and the drawn menu/picker.

Refuted: dropping the old child's prompts on relaunch is not reachable by keys (a prompt takes all
keys), so it stays as a defence without a dedicated test. Still unverified: F2 and Ctrl+Z inside
tmux and on a Linux console; the order of `ExitPlanMode` approval vs Claude Code's own mode change
against a real model.
