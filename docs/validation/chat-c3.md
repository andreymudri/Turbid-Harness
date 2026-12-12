# Turbid chat: C3 validation (input features and measured quality gates)

Date: 2026-12-12. Branch `claude/project-thread-faflvv`. Plan tasks 9–10 of
`docs/plans/2026-12-12-turbid-chat.md`. User guide: [docs/chat.md](../chat.md).

## What C3 adds

- **`@` files**: a fuzzy menu over the project's files (gitignore-aware, `.git` skipped, links
  to files listed, linked directories not walked, non-UTF-8 names skipped, 20,000 at most).
  Claude Code expands `@path` itself (fixture `mention.jsonl`), so the text goes as typed.
- **Images**: a pasted path (plain, quoted, `\ `-escaped, or a `file://` URL with percent
  encoding) to a png/jpg/gif/webp regular file of at most 5 MB, or Ctrl+V through `wl-paste` /
  `xclip` (2 s limit, read while it runs). An `[image N]` chip goes in the input.
- **Ctrl+R** searches earlier prompts from the journal; **Ctrl+F** searches the conversation
  (Enter older, Shift+Enter newer), showing the top of a hit taller than the screen.
- **Keys draw at once**; the stream still draws at most every 16 ms.
- **Suspend**: Ctrl+Z and an external SIGTSTP restore the terminal and stop with SIGSTOP when a
  shell can resume the job (process group not orphaned, checked through `/proc`, wrappers such
  as `sh -c` included); otherwise a notice and no stop.
- **Gates**: `turbid-chat-harness` (test-only binary over `fake-claude`), PTY tests, theme lint
  (`Color::` and `Stylize` only in `turbid-tui/src/theme.rs`), CI job `chat-gates`, and
  `turbid doctor` checking Claude Code against `>=2.1.346,<2.2`.

## Image privacy rules (new)

Images go only with the text and the route they were attached for:

- a new-chat relaunch (local → Claude, `/clear`, resume) drops attached images, with a notice;
- an empty input drops them; a prompt recalled with Up or Ctrl+R drops them;
- a clipboard read started before any relaunch is voided: its answer is not attached;
- a failed switch drops images attached for the route that failed.

## Measured (release, this sandbox, 4 cores)

| Target | Limit | Measured |
|---|---|---|
| First frame p95 of 20, route prep 2 s | < 50 ms | 7.9–9.5 ms (lens under 4 busy cores: 36.9 ms) |
| Key to frame p99 at 5,000 tok/s | < 16 ms | 2.96–4.09 ms |
| Scroll frame p99, 10,000 messages | < 16 ms | 0.81–3.17 ms |
| RSS with 10,000 messages | < 60 MB | 12.6–12.8 MB |
| Restore after SIGTERM, SIGHUP, panic (hook), Ctrl+Z under bash, refusal without job control | always | 5/5 tests, 11 consecutive clean runs |

Suite: 980 passed, 0 failed (`cargo test --workspace`); clippy `-D warnings` and fmt clean.

## Phase gate

Four lenses ran in parallel (correctness, security/privacy, cross-platform, test quality), each
in its own worktree. **First verdict: FAIL** (2 high).

| # | Lens | Sev | Finding | Fix and proof |
|---|---|---|---|---|
| F1 | security + correctness | high | An image attached on a local route, its chip cleared, rode along hidden and went to Claude with a recalled `[image 1]` prompt | Images dropped on new chat, empty input, Up/Ctrl+R recall. Tests `an_image_attached_on_a_local_route_never_reaches_claude`, `an_image_does_not_outlive_its_input`; each of the 4 rules reverted alone went red |
| F2 | correctness | high | `token_at_cursor` sliced inside U+00A0/U+3000: the chat panicked | Char-aware start. `multi_byte_spaces_do_not_crash_the_menus`; revert red |
| F3 | test quality | medium | Ctrl+Z PTY test flaky (prompt in the same read as "Stopped"), leaving a stopped harness | Wait on the whole buffer after "Stopped"; `Pty` drop kills processes in its directory. 11 clean runs |
| F4 | correctness | low | Search hit in a tall block stayed off screen | Scroll to the block's top. Test + revert red |
| F5 | correctness | low | `job_control` refused under wrappers in the same job | Orphaned-group scan of `/proc`. Unit test + revert red |
| F6 | cross-platform | low | `file://` URLs not percent-decoded, `localhost` host refused | Decoded. Unit test + revert red |
| F7 | cross-platform | low | Non-UTF-8 names offered mangled; symlinked files missing | Skipped / included. Unit test + revert red (both) |
| F8 | test quality | low | Panic test never exercised the hook | Harness panics on another thread and exits without unwinding the chat. Hook revert red |
| F9 | test quality | low | Scroll perf test passed with scrolling broken | Waits for message text in the frame. PgUp revert red |
| F10 | test quality | low | Lint missed `Stylize` colours | Flagged. Revert red |
| F11 | cross-platform | low (unreproduced) | Signal numbers were Linux-only | Per-OS constants; macOS not built or tested |

**Refutation round** (independent agent, both high fixes): F2 HOLDS (3,000-round fuzz of multi-byte
input and draws, no panic). F1 BROKEN by a new path: a Ctrl+V read in flight across a local →
Claude switch attached its answer on Claude (R1, medium); and images attached for a failed
Claude → local switch went to Claude (R2, low). Both fixed (`a_clipboard_read_started_before_a_switch_to_claude_is_dropped`,
`images_meant_for_a_failed_local_switch_do_not_go_to_claude`), both reverts red.

**Final verdict: PASS.** 0 high or medium open. 15 mutation proofs, all red.

## Not verified

- macOS: not built; signal constants come from the libc source; `stty -F` and `/proc` in tests
  are Linux-only. Docs claim Linux only.
- Real `wl-paste`/`xclip` against a live clipboard (no display here); only the pipe, deadline
  and signature logic is tested.
- GitHub runner timing: the perf targets were measured here, and under 4 busy cores still
  passed, but runner variance is unknown until CI history exists.
- How Claude Code parses `@"…"` when the path itself contains a double quote.
- An external `kill -TSTP` under a job-control shell: same code path as Ctrl+Z, not a separate test.
