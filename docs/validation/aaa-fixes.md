# Turbid chat: AAA audit fixes, validation

Date: 2026-12-14. Branch `claude/project-thread-g71y72`. Starts from the AAA audit of `main`
82c3b79 (18 targets, 12 passed, 6 failed). User guide: [docs/chat.md](../chat.md).

## What was fixed

| Audit failure | Fix | Proved by |
|---|---|---|
| No property test over route switches; real launcher 32% covered | `tests/privacy_model.rs`: a model of `run.rs` and the engine driven by random user and world events, checking after every step that nothing local reaches a Claude child (messages, journal resends, permission answers, rewind ids, resumed sessions, `!` output, `/add-dir` folders). `tests/real_launcher.rs`: local -> Claude end to end through the real `turbid run`. | 3,000 sequences per run, 200,000 in CI; recorded failures replay deterministically |
| Context meter fixed at 200k | The window comes from the result's `modelUsage.<model>.contextWindow`; reset on a new model or route | `the_context_meter_follows_the_window_claude_code_reports`, `the_reported_context_window_follows_the_model` |
| No synchronized output | Every frame is a DEC 2026 synchronized update | `pty.rs every_frame_is_a_synchronized_update` |
| Message "(queued)" forever without Claude Code | Shown as not sent, with what to do; `!` output kept for the next try | `when_the_first_launch_fails_nothing_stays_queued_forever`, `bang_output_is_kept_when_the_message_is_not_sent` |
| Parity: 11 commands refused in headless mode | Turbid does `/memory`, `/add-dir`, `/export`, `/status`, `/hooks`, `!command`, Ctrl+G and turn-end notifications itself; `/vim`, `/statusline`, `/terminal-setup`, `/bashes` explain why not | `tests/parity.rs`, `pty.rs` editor tests |
| Snapshots of 2 screens only | 7 C4 scenes x 80x24, 120x40, 200x60 and NO_COLOR, with colours and modifiers | `tests/styled_snapshots.rs` (28 snapshots) |

Two leaks found by the model while building it, both fixed: an old child's echo counted for a new
Claude conversation after two quick switches (rewind could name a local message id), and `!`
output survived a failed switch.

## Phase gate

Four lenses (correctness, security/privacy, cross-platform, test quality) in parallel, each in its
own worktree, then independent refuters for every high finding and for the fixes.

High (all confirmed by a refuter, all fixed with a test that fails without the fix):

1. A folder added with `/add-dir` on a local route was passed to the fresh Claude launch after a
   switch, `/clear` or `/resume` (its path and read access). Now held back from any launch not
   known to be local, and given back if that launch fails.
2. A `!` command shared the chat's controlling terminal: a password prompt split the user's keys
   with the chat, and a fragment was sent to the model. Now run in its own session (`setsid`), the
   whole group killed at the 120 s timeout.
3. The privacy model's recorded seeds had gone stale when new operations were added, so reverting
   the first leak fix stayed green at the default case count. Shrunk sequences now replay as a
   deterministic test.

Medium, fixed: a missing `/add-dir` folder broke every later launch (now skipped with a note);
`/export` wrote 0644, followed links and overwrote (now a new 0600 file only); Ctrl+Z inside the
editor hung the session and Ctrl+C killed the chat (both now behave like git's editor);
the CLI side of `/add-dir` had no test.

Low, fixed: stale turn timer could notify after a 2 s turn; editor values with quotes; `~` in
`/export`; two desktop notifications on terminals that know both OSC 9 and 777; untested guard,
dedupe, context window matching and thinking left out of exports.

Mutation proof: each fix was reverted and its test went red. The test-quality lens ran 31
mutations; the 9 that survived are now covered.

Result: 1,062 workspace tests pass (19 ignored PTY/E2E, run by `chat-gates`); release
`chat-gates` steps pass; privacy model at 200,000 sequences passes in 72 s; clippy clean.

## Not verified

- macOS: there is no `setsid` binary, so a `!` command runs in its own process group instead; it
  can still open `/dev/tty`, where a read stops it until the timeout instead of taking keys.
- A `!` command that deliberately reads `/proc/$PPID/fd/0` or the terminal device, or puts itself
  in a new session, is not contained: it is the user's own command, as in Claude Code.
- Real terminals' choice between OSC 9 and OSC 777 (Ghostty, WezTerm, iTerm2).
- Real Claude Code with `--add-dir` (fake-claude only).
