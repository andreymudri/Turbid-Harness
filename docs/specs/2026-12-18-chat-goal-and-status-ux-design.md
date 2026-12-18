# The chat shows an active goal; status bar clean-ups

Date: 2026-12-18. Status: design for review.

## Goal

When a `/goal` is set, the chat must show that a goal is active, all the time, and what it is.
Today it shows nothing: Claude Code's `active_goal` event is in `QUIET_TYPES`
(`crates/turbid-chat/src/state.rs:30`) and dropped. A UI/UX audit of the chat's rendered
snapshots found seven more items in the status bar, header and timeline; all were chosen to go in
the same change.

Success means:

- after `/goal <condition>`, the status bar shows `◎ goal · N checks` until the goal is met or
  cleared, `⏸ goal paused` in the warn colour while it is paused, and nothing once it ends;
- the right column has a *goal* box with the condition, the check count and the last check's
  reason; a click on the status segment opens or focuses it;
- the status bar never says `thinking…` while a prompt waits for the user, never cuts a hint in
  the middle, never shows a Claude model name on a local route, and says "esc to interrupt" once;
- a running turn's separator shows its elapsed time;
- on a subscription, no dollar amount shows once the chat knows it is a subscription.

## Decisions

| Decision | Choice |
| --- | --- |
| Goal placement | Status bar segment + a *goal* box in the right column; the segment's click opens the box (shows the column if hidden) |
| Goal config | New `goal` entry in `STATUS_ITEMS` (`crates/turbid-core/src/chat_keys.rs:9`), in the default list after `mode`. A user with a custom `status_items` must add it; documented in `docs/configuration.md` and `.pt-BR.md` |
| Paused | Distinct: `⏸ goal paused`, warn colour |
| Audit scope | All eight items below are built |
| Cost on a subscription | Show `$x.xx` until a `rate_limit_event` arrives (only subscriptions send it); from then on hide the cost in the header, the turn separators and `/status` for the rest of the run |

## Items

### 1. Goal indicator

- **Input.** Claude Code's `active_goal` line: `{"type":"active_goal","value":…}`. Per the schema
  text in Claude Code 2.1.346 it is emitted when the goal is set and after every check of the
  `/goal` Stop hook ("met (clears) or not-yet-met (bumps iterations + last_reason)"); `value` is
  `null` when the goal is cleared. No real non-null sample could be captured (the headless probe
  needs a login the sandbox hides), so parsing is defensive:
  - condition: the first string among `condition`, `goal`, `text`;
  - checks: `iterations` as a number, else 0;
  - last reason: `last_reason` as a string, else none;
  - paused: `paused == true`, or `status`/`state` equal to `"paused"`;
  - a non-null `value` with none of these is still an active goal (`◎ goal`, box says the
    condition is unknown).
- **State.** `Status.goal: Option<Goal { condition: Option<String>, checks: u64, last_reason:
  Option<String>, paused: bool }>`. `active_goal` leaves `QUIET_TYPES` and is handled next to
  `rate_limit_event` in `state/engine.rs`. A relaunch (route switch, `/clear`, `/resume`) clears
  it; Claude Code sends the current value again if the session still has one.
- **Status segment.** `◎ goal` plus ` · N checks` when N > 0; paused: `⏸ goal paused`. Accent
  style from the theme (no new colour literals; `theme_lint` enforces it). Gives way before the
  hints that matter now, like the other blocks. Click: `Click::Goal`.
- **Side box.** Title `goal`, right label `N checks` or `paused`. Body: the condition wrapped to
  at most 4 lines (cut with `…`), then `last check: <reason>` dimmed, up to 2 lines. Counts in
  `side_has_content`. It sits first in the column, above *thinking*.
- **Click.** Opens the right column if hidden and expands the box to the whole condition; a
  second click folds it back (same pattern as the thinking box).
- **Narrow terminals** (< 120 columns, no right column): only the status segment; its click
  writes the condition and last reason as an info notice in the conversation.

### 2. "waiting for you" while a prompt is open

While a permission prompt or a question picker is open, the activity block shows
`waiting for you` in the warn style instead of `<spinner> thinking… Ns`, and no spinner.

### 3. Whole hints only

The hints are dropped one whole hint at a time from the right until the row fits; no hint ends
in `…`. A hint that matters now (prompt, quit armed, selection, running turn) is still never cut.

### 4. No `default` mode segment

The mode segment shows only when the mode is not `default`, at any width.

### 5. "esc to interrupt" once

While a turn runs, the status hint keeps `esc to interrupt`; the input placeholder becomes
`Type the next message` (no claim about when it is delivered: that is Claude Code's call
mid-turn); the working line has no esc mention today and keeps none.

### 6. Live turn time

A running turn's separator shows its elapsed time (`── 1 · claude · 12s ──`) instead of `…`,
with the same formatting as a finished turn's duration.

### 7. Model name on a local route

The `timeline_and_panel` snapshot shows ` LOCAL QWEN  claude-sonnet-5-5`. Checked: it is real.
Claude Code's `system/init` names its own model, and the proxy puts the requested model name
back into `message_start` (`crates/turbid-daemon/src/proxy.rs:9`), so on a local route every
source says `claude-…`. Fix: on a local route the model segment is hidden when the model name
starts with `claude`; the route badge (` LOCAL QWEN `) already names the backend.

### 8. Cost on a subscription

`Status.subscription: bool`, set on the first `rate_limit_event`. When true, the header drops
`$x.xx`, turn separators drop the cost (local turns keep `free`), and `/status` says
`cost: included in subscription`.

## Testing

- State tests (`tests/state.rs`): `active_goal` with a value sets `status.goal` with the fields
  read; `null` clears it; the paused variants; an unknown shape still counts as active; the line
  no longer produces an "unsupported" notice; a relaunch clears it; `rate_limit_event` sets
  `subscription`.
- Snapshot tests: new `goal_active_120x40`, `goal_paused_80x24` (styled and `no_color`);
  existing snapshots updated for items 2–6 and 8; each change reviewed in the snapshot diff.
- `ux.rs`: clicking the goal segment opens the box; at 80 columns it writes the notice.
- `chat_keys` tests: `goal` is a valid status item and in the default list.
- Item 7: a test that a local route never shows a `claude-*` model name, if the fix is in code.

## Out of scope

- Setting, pausing or clearing a goal from Turbid's UI (`/goal` keeps going to Claude Code as
  typed).
- Any change to the thinking, plan, routes, pace or context boxes beyond the goal box going first.
- Guessing subscription vs API key before the first `rate_limit_event`.
