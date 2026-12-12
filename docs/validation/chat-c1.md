# Validation: Turbid chat, phases C0 and C1

> [Leia em português](chat-c1.pt-BR.md)

Date: 2026-12-12. Claude Code 2.1.346. Spec: `docs/specs/2026-12-12-turbid-chat-design.md`.
Plan: `docs/plans/2026-12-12-turbid-chat.md` (tasks 1 to 5).

## What was checked against the real `claude`

Each check ran the real binary headless, pointed at a local mock of the Messages API (no
Anthropic account), and its lines are committed as fixtures in
`crates/turbid-engine/tests/fixtures/`.

| Check | Result |
| --- | --- |
| `initialize` answers with commands, models, agents, permission mode | Yes: 125 commands (42 built in), models with effort levels |
| A tool that needs permission reaches the host as `can_use_tool` | Only with `--permission-prompt-tool stdio`. With `--permission-prompts host` alone the tool is denied and no request comes. The engine passes `stdio` |
| The host's `uuid` on a user message comes back on the replay | Yes, so the journal can acknowledge it |
| `set_permission_mode`, `get_context_usage`, `interrupt` answered by `request_id` | Yes; `set_model` answers an error against the mock (it validates the model) |
| `@hello.txt` in a stream-json prompt | Claude Code expands it itself (it adds a Read of the file). This answers the plan's open question: Task 9 sends mentions as text |
| Session files for resume | `~/.claude/projects/<cwd with / as ->/<session>.jsonl`, one JSON object per line |

End to end in a pseudo-terminal (100×30, Python `pty` + `pyte`): `turbid run` with the real
`claude` and the mock API. The first frame showed the prompt and "starting Claude Code" before
Claude Code answered; the prompt "Create hello.txt with hi" streamed the reply, the permission
panel showed the Write diff, `1` allowed it, the file was written, the closing text rendered as
markdown, and two Ctrl+C quit with exit status 0 and the alternate screen left.

That run found two problems, both fixed: a top-level `command_lifecycle` line showed as an
unsupported event three times (now known noise, and any unknown type shows once), and the
model was blank until the first turn (now the `default` model from `initialize`).

## Tests

| Area | Where | What it proves |
| --- | --- | --- |
| Contract | `turbid-engine/tests/protocol.rs` | Every recorded line parses; each kind the chat relies on keeps its fields (a renamed field fails); arbitrary and truncated lines never panic (proptest) |
| Engine | `turbid-engine/tests/driver.rs` | Headless flags; `initialize`; a permission round trip; unknown control requests answered with an error; 20 kill points (before and after the echo) with no lost and no duplicated message; giving up after three restarts; a relaunch into a new chat sends nothing from the old one |
| Launch | `turbid-cli/src/run.rs` (`chat_launch_tests`) | For subscription, API-key and local-only runs the chat starts `claude` with exactly the argv and environment `--claude-ui` would; `/route claude` overrides a local pin; an ignored untrusted pin still refuses |
| Chat | `turbid-chat/tests/state.rs` | The recorded turn builds the transcript and the permission prompt; allow, remember, deny; Esc interrupts; Ctrl+C clears then quits; Shift+Tab cycles modes; queued messages; subagent nesting; restarts and death |
| Screens | `turbid-chat/tests/snapshots.rs` | Permission panel and finished turn at 80×24, 120×40 and 200×60; markdown parity (headings, lists, tasks, quote, code, table, rule); streaming; teal/amber badge; no colour at all under `NO_COLOR` |

## Deviations from the plan

- Contract test: instead of mirror structs with `deny_unknown_fields` (which would fail on every
  field Turbid does not read), each kind of line must carry the JSON paths the chat relies on.
- Diff expansion: Ctrl+O shows every tool's full output and diff (Claude Code's own key), rather
  than Enter on one block.
- Deny: "No" denies and stops the turn, and the next prompt says what to do instead, as in Claude
  Code; there is no separate reason field.
- New dependency `unicode-width` (already in the tree through ratatui) for column widths.
- `turbid run` also steps aside for Claude Code when not on a terminal or with `-p`, so scripts
  and the existing CLI tests keep working without `--claude-ui`.

## Not verified

- A real model turn on Anthropic (the sandbox has no login) and on a local backend; the mock API
  stands in for both.
- Clipboard images and Ctrl+Z are later phases (C3).

## Phase gate (C0+C1)

Four review lenses (correctness, security and privacy, cross-platform, test quality) read the
diff. No high findings. Fixed, each with a test that fails when the fix is reverted:

- A relaunch into the same chat could send an already-echoed message twice.
- Shutdown waited out the restart backoff (up to 5 s).
- A message sent while Claude Code was dead left the chat "busy", so Ctrl+C could not quit.
- A permission prompt from a crashed child kept taking keys after the restart.
- A keystroke meant for the input ("y", a digit, Enter) could allow a tool that appeared between
  two keystrokes: allow keys now wait 400 ms after a prompt appears; deny keys work at once.
- Showing an edit read the target file with no checks: a FIFO froze the UI, `/dev/zero` grew
  memory. Only regular files up to 1 MiB are read now.
- The chat journal (prompts in plain text, local-only ones too) was world-readable: now 0600 in
  a 0700 directory, like the other private stores.
- Ctrl+Z without job control (`tmux new 'turbid run'`) froze the chat: the wait for SIGCONT is
  bounded.
- Missing tests: route mapping of a chat launch, `--claude-ui` dry-run equality, backoff values
  and reset, leaving the dead state, AttachFailed, paste, quit window, NO_COLOR parsing.

Deferred: external SIGTSTP handler and the Ctrl+Z PTY test (Task 10), grapheme-cluster cursor
movement for emoji sequences (C3), an automated teardown test.
