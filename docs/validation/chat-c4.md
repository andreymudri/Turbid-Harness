# Turbid chat: C4 validation (visual redesign, direction C+ and panel P2)

Date: 2026-12-13. Branch `claude/project-thread-faflvv`, PR #19. Plan:
`docs/plans/2026-12-13-turbid-chat-c4-visual.md`. User guide: [docs/chat.md](../chat.md).

## What C4 adds

- Timeline: a separator per turn (number, route, duration, cost or `free`), a rail in the colour
  of the route each turn ran on, a streaming cursor, rendered markdown with highlighted inline code.
- Folding: finished tool runs and earlier sessions fold to one line; Alt+↑/↓, Enter, Esc; an edit
  shows its diff when opened; a search hit opens its fold.
- Header (project, branch, session, tokens, time, cost) and a status bar in blocks (route, model,
  mode, context meter, state, hints).
- Right column P2: boxes for plan, routes, pace and context; width adjustable with Alt+, / Alt+.,
  hidden with Alt+P, draggable with the mouse, kept in `chat-layout.json` (0600, written through a
  temporary file; a link or a file over 4 KiB is ignored).

## Acceptance

| Entry | Proved by |
|---|---|
| A1 separators | `visual.rs` separator tests, snapshots |
| A2 rail and earlier sessions | `the_rail_takes_the_colour_of_the_route_each_turn_ran_on`, `route.rs` fold tests |
| A3 markdown | `gate_inline_code_is_highlighted_or_bold_without_colour`, markdown tests |
| A4 tool folding | group tests, `gate_alt_up_and_down_walk_the_groups_and_a_fold_closes_again` |
| A5 cursor | `gate_the_cursor_takes_the_local_colour_too` |
| A6 status bar | status tests, `gate_narrow_status_keeps_the_hint_whatever_else_is_on_it` |
| A7 header and column | `the_right_column_shows_plan_routes_pace_and_context_in_boxes`, layout tests |
| A8 NO_COLOR and gates | `without_colour_every_distinction_still_reads`, theme lint, `chat-gates` |

## Phase gate

Four review lenses (correctness, security/privacy, cross-platform, test quality), then three
refutation rounds, each by an independent agent working from the code in its own worktree.

- **Lenses**: 19 findings, none high. All fixed with a test that failed first and a mutation proof
  (reverting the fix turns the test red): notices folded away, a failed switch hiding its error,
  reveal missing a group's first block, `.git/HEAD` read from a FIFO (hang), an old session's
  queued message marked sent, NO_COLOR meters, AltGr resizing the panel, and others.
- **Refutation 1**: confirmed 8 fixes, refuted 2 (narrow status hint still cut; an old Result
  landing on a queued turn), and found **1 high**: an echo from the local engine during a switch
  could bind its uuid to the message queued for Claude, so a rewind would send a local id to Claude.
- **Refutation 2**: proved with `fake-claude` that the old child's lines reach the chat *after*
  the new route attached (the engine drains them during the relaunch). The first fix only covered
  the window before. **High**: a permission request from the local child could be answered into
  the new Claude child with the local tool input. Fix: the engine now emits `Switched` once it
  has let go of the old child; until then the chat drops the old child's lines (only same-session
  echoes are kept) and no old question survives the attach.
- **Refutation 3**: two switches in a row, or a switch during a restart wait, still leaked or left
  the chat deaf. Fix: the chat counts relaunches (one entry per relaunch until its `Switched`),
  and every relaunch path in the engine emits `Switched`. A fourth refuter confirmed the count
  cannot get out of step and found one medium (a failed switch could stay "busy"), fixed.

Mutation proofs: 17 of 17 went red (5 more for the earlier lens fixes). Suite: 1,035 tests pass,
clippy `-D warnings` and fmt clean.

## Measured (release, this sandbox)

| Target | Limit | Measured |
|---|---|---|
| First frame p95 of 20 | < 50 ms | 13.0 ms |
| Key to frame p99 at 5,000 tok/s | < 16 ms | 4.3 ms |
| Scroll frame p99, 10,000 messages | < 16 ms | 2.2 ms |
| RSS with 10,000 messages | < 60 MB | CI (14.1 MB at 9f86b14) |

## Not verified

- macOS Option keys and terminals that send Alt as an ESC prefix (Alt+, Alt+. Alt+P Alt+↑/↓).
- Typing AltGr characters (pre-existing; the AltGr fix only stops them resizing the panel).
- Performance at very wide terminals (measured at the default test sizes).
- The local context window (Ollama does not report it; the box says so).
- If a switch fails, the old child's answer printed while the new route was being prepared is
  not shown (it was dropped as belonging to the conversation being left). Known, low.
- Superseded: `crates/turbid-chat/tests/real_launcher.rs` now drives the real `turbid run`
  launcher end to end (the `chat-gates` CI job). When this report was written no such test
  existed, and the fresh-start `Switched` was covered only by the PTY tests.
