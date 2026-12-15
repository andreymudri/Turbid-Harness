# Turbid chat: UX pass validation (2026-12-14)

Branch `claude/project-thread-2mqcv4`. Source: the chat UX audit of 2026-12-14 (14 items, all
taken). User guide: [docs/chat.md](../chat.md).

## What changed

- AskUserQuestion opens a picker (tabs, options with descriptions, `Other`, review tab) and
  answers through `updatedInput.answers`; before, a raw-JSON permission sent no answer back.
- The context meter comes only from Claude Code's `get_context_usage` (after each turn,
  compaction and relaunch, epoch-checked); no window guessed from the model name.
- Thinking moved to a live box in the right column; empty boxes hide; the column closes when
  nothing is left.
- While Claude works: a working line above the input (activity, time, output tokens) with the
  task list under it, fed by `TodoWrite`, `TaskCreate`, `TaskUpdate` and `TaskList`.
- Clicks: tool runs, permission choices, question options and tabs, slash menu rows, status bar
  blocks, thinking box, file paths and URLs (editor at the line, or the browser for http/https).
- Boxed input, welcome card, Bash as description plus steps with a risk badge, MCP tools as
  `server › tool` with fields, heading colours and code labels.

## Review

Three review lenses (correctness, security/privacy, tests) on the first commit, then one on the
fixes. The tests lens returned no findings (no spec file); the commit messages stand as the
acceptance criteria.

| Finding | Severity | Fix | Mutation proof |
|---|---|---|---|
| A queued permission was armed from its arrival, so the second click of a double click allowed it unseen | high | `pop_prompt` re-arms the next prompt; key and engine events refresh `now_ms` | `a_double_click_never_allows_the_next_queued_prompt` fails without it |
| Single-choice question could send a pick and typed text together | medium | typing `Other` clears the pick | `single_choice_never_sends_a_pick_and_own_text_together` |
| Task list carried into a fresh or resumed session | medium | cleared on Attached of a new session; pending task calls always | `a_fresh_session_starts_its_own_task_list` |
| Picker pushed input and status bar off a short terminal | low | panel capped to the rows left, scrolled around the cursor | `the_picker_leaves_the_input_and_status_bar_on_a_short_terminal` |
| Task list pushed the input off a 12-row terminal | low | capped to the rows left | `the_task_list_never_pushes_the_input_off_a_short_screen` |
| Ctrl+F found hidden thinking and jumped to nothing | low | search skips thinking unless details are on | `find_skips_thinking_that_is_not_in_the_conversation` |
| `path:line:col` link opened as missing | low | column dropped, line kept | `a_path_with_line_and_column_opens_at_the_line` |

Checked clean: links and files open without a shell, only http/https go to the opener, file
targets are absolute; ratatui drops control characters from model text; `get_context_usage` is
never sent on a local route and stale answers are dropped.

## Not verified

The container's Claude Code has no login, so the `answers` format and the `get_context_usage`
reply were built from the Agent SDK 0.3.347 types, not a live session. Captures:
`turbid/ux-fixes-2026-12-14/` in the project files.

Checks: `cargo fmt`, `cargo clippy --workspace --all-targets -D warnings`, `cargo test
--workspace` (1,106 passed, 0 failed).
