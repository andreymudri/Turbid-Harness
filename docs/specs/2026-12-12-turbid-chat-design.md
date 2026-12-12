# Turbid chat: Turbid's own conversation interface

Dec 12, 2026 · Andrey M. · Status: draft for review

`turbid run` opens Turbid's own full-screen chat, drawn in ratatui. Claude Code still does the
agent work: Turbid drives it headless over stream-json, so the subscription login, plugins, skills,
MCP servers and built-in tools keep working. Claude Code's own TUI stays available behind
`turbid run --claude-ui`.

This replaces the 2026-12-10 UI decision ("the chat is Claude Code itself, plus Turbid hooks and a
separate management TUI"). The management TUI (`turbid tui`) stays and becomes reachable from the
chat.

## Settled decisions (Andrey, 2026-12-12)

| Topic | Decision |
| --- | --- |
| Engine | Turbid's TUI is a frontend over `claude -p --input-format stream-json --output-format stream-json`. No agent loop of Turbid's own |
| Fallback | `turbid run` opens the Turbid chat; `turbid run --claude-ui` opens Claude Code's TUI the way `turbid run` does today |
| v1 scope | Near-full parity: streaming, tool approvals, diffs, slash commands and plugin skills, sessions and resume, Claude/local route switch inside the chat, `@` file mentions, pasted images, plan mode, todo list, visible subagents, history search |
| Quality bar | "Higher than AAA" means measured targets on three axes (speed, visual, robustness), each enforced by a CI test |

## What was verified (claude 2.1.346, in the sandbox, 2026-12-12)

- [Certain] `-p --input-format stream-json --output-format stream-json --verbose` accepts user
  messages on stdin and emits `system/init`, `system/status`, `assistant`, `result` and hook events
  as JSON lines. `--include-partial-messages` adds token-level `stream_event` lines.
- [Certain] The control protocol is present. An `initialize` control request answers with 125
  slash commands (42 marked `builtin`, the rest skills and plugin commands, each with name,
  description, argument hint and aliases), the agent list, the model list with effort levels, the
  current permission mode, output styles and a capability list.
- [Certain] `--permission-prompts host` makes Claude Code send each permission prompt to the host
  as a `can_use_tool` control request. The binary also handles `interrupt`, `set_permission_mode`,
  `set_model`, `get_context_usage`, `rewind_files` and `mcp_status`.
- [Certain] Interactive-only commands such as `/login`, `/resume`, `/permissions` and `/agents` are
  not in the headless command list. Turbid has to provide its own versions of the ones v1 needs.
- [Guessing] Whether an `@path` mention inside a stream-json user message is expanded by Claude
  Code. Task C3.1 checks it first; if not, Turbid reads the file and attaches it itself.
- Not verifiable here: a real model turn (the sandbox has no Claude login). The contract tests use
  transcripts recorded from the real binary; one CI job replays them against the real `claude` when
  a key is present.

## Architecture

```
 terminal ── turbid-chat (state + views) ── turbid-engine (driver) ── claude -p (stream-json)
                    │                              │                        │
                    └── turbid-tui (theme, mgmt)   └── journal (SQLite)     └── ANTHROPIC_BASE_URL
                                                                                → turbid daemon (api-key
                                                                                  or local-only runs)
```

Three layers, each testable alone:

1. **`turbid-engine`** (new crate, no terminal code). Spawns and supervises the `claude` child,
   writes JSON lines to its stdin, reads and parses its stdout, correlates control requests and
   responses by `request_id`, and exposes a typed `EngineEvent` stream and an `EngineHandle` with
   `send_user`, `interrupt`, `answer_permission`, `set_mode`, `set_model`, `restart_with`. Protocol
   types use `#[serde(other)]` fallbacks so an unknown event type or field never fails a parse.
2. **`turbid-chat`** (new crate). The chat state machine (transcript model, input editor, modals,
   panels) and its ratatui views: markdown, syntax highlighting, diffs, tool cards, subagent tree,
   todo panel, pickers. Pure `update(state, msg) -> effects` so every behaviour is a unit test, and
   every view is an `insta` snapshot.
3. **`turbid-cli`**. `turbid run` builds a `LaunchPlan` (the env, args, plugin dirs, settings file
   and proxy token that `run.rs` already computes), then hands it either to the chat or to the
   existing interactive launch (`--claude-ui`). Extracting `LaunchPlan` is the only refactor of
   existing code; both paths share it so routing and leak rules stay identical.

`fake-claude`, a test binary in `turbid-engine`, replays scripted JSONL scenarios (including
control requests, crashes, slow streams and malformed lines). Every test and benchmark runs against
it; none needs a network or a login.

## Feature map

| Feature | How it works |
| --- | --- |
| Streaming | `stream_event` deltas append to the live block; text is re-flowed incrementally, only the tail block is re-rendered |
| Tool approvals | `can_use_tool` opens a modal: allow once, allow and remember (sends the CLI's own `permission_suggestions` back as `updatedPermissions`), deny with an optional reason. Edit/Write/MultiEdit show the diff in the modal |
| Diffs | Unified or side-by-side (auto by width), word-level highlights, syntax colours; collapsed in the transcript after approval |
| Slash commands | Menu filled from `initialize`; fuzzy match on name and aliases; skills and plugin commands appear with their plugin tag. Sent as user text. Interactive-only ones are native: `/model` (`set_model`), `/permissions` and plan mode (`set_permission_mode`), `/resume` (picker below), `/route` |
| Sessions and resume | Picker over Claude Code's own session files for this directory (`~/.claude/projects/<slug>/*.jsonl`): title, last message, age, route. Opening one relaunches with `--resume <id>` |
| Route switch | `/route claude` or `/route local[:backend]`, also Ctrl+T. Switching relaunches the child with the new `LaunchPlan`, see the rule below |
| `@` mentions | File picker (gitignore-aware, fuzzy). Inserts `@path`; falls back to an attached file block if C3.1 shows no expansion |
| Pasted images | Bracketed paste of an image path, or clipboard image (Wayland and X11), sent as an `image` content block. Thumbnail placeholder in the input |
| Plan mode | Shift+Tab cycles permission modes like Claude Code. `ExitPlanMode` approval renders the plan as markdown with approve or keep planning |
| Todo list | `TodoWrite` tool inputs drive a side panel (collapsible, shown in the status bar when narrow) |
| Subagents | Messages with a `parent_tool_use_id` nest under their `Task` card as a collapsible tree with live status |
| History search | Ctrl+R in the input searches prompt history (all sessions); `/` in transcript mode searches the conversation |
| Interrupt | Esc sends `interrupt`; a second Esc on an empty input offers rewind (`rewind_files`) |
| Management | F2 opens the existing management TUI views (routes, traffic, probes, incidents) as an overlay |

### Route switch and privacy (the rule to check)

The child's endpoint is fixed at launch, so a route switch restarts it with `--resume` under the
other `LaunchPlan`. That would send the whole conversation to the new route. The rule:

- **Claude → local** carries the history (it only leaves the machine less).
- **Local → Claude never carries the history.** It starts a fresh Claude session and shows a
  banner saying so. This keeps the 2026-12-11 guarantee that nothing from a pinned local session
  reaches Anthropic. There is no "carry anyway" switch in v1.

## Quality targets (each one is a CI test)

**Speed** (measured with `fake-claude` in a pseudo-terminal, on the CI runner, p95 of 20 runs)

| Target | Budget |
| --- | --- |
| First frame after `turbid run` | under 50 ms. The input is usable at once; typed messages queue until the child is ready |
| Keystroke to frame while 5,000 tokens/s stream in | under 16 ms p99 |
| Frame time scrolling a 10,000-message transcript | under 16 ms (only visible rows are laid out) |
| Resident memory of `turbid` with that transcript | under 60 MB |

**Visual**

- Snapshot tests for every widget at 80×24, 120×40 and 200×60, plus `NO_COLOR`.
- Colours only through theme tokens (teal local, amber Claude, from the design canvas); a lint test
  fails on raw colour literals outside `theme.rs`.
- Markdown parity checklist (headings, lists, tables, code fences, links, quotes) as snapshots.

**Robustness**

- Journal: every outgoing user message is written to SQLite before it is sent and marked when
  Claude Code echoes it (`--replay-user-messages`). If the child dies, the supervisor restarts it
  with `--resume` and re-sends what was never echoed. Test: kill `fake-claude` mid-stream at 20
  random points; zero lost or duplicated messages.
- Terminal always restored: panic hook, SIGTERM, SIGHUP, Ctrl+Z/fg. Test in a PTY.
- Parser fuzzing (proptest on random and truncated lines); unknown events render as a dim
  "unsupported event" line, never a crash.
- Contract tests: transcripts recorded from claude 2.1.346 must parse with no unknown fields in
  the types Turbid relies on. `turbid doctor` warns when the installed `claude` is outside the
  tested version range.

## Phases

Each phase ends with tests, the phase gate, a validation report in `docs/validation/` (EN + PT-BR)
and a squash merge, as in M1–M3.

- **C0 Engine.** `turbid-engine`: protocol types, driver, control correlation, journal,
  supervisor, `fake-claude`, contract tests. `LaunchPlan` extracted from `run.rs`.
- **C1 Core chat.** `turbid-chat` with streaming, markdown and highlighting, input editor,
  interrupt, approval modal, diffs, status bar. `turbid run` switches to the chat; `--claude-ui`
  added.
- **C2 Agent features.** Slash command menu and native commands, sessions picker and resume,
  route switch with the privacy rule, plan mode, todo panel, subagent tree, F2 management overlay.
- **C3 Input and gates.** `@` mentions, pasted images, history search, then the speed, visual and
  robustness gates turned on in CI, docs (EN + PT-BR), validation report.

## Out of scope for v1

Mouse support beyond scroll, multiple chats in tabs, a web or desktop UI, Turbid's own agent loop,
voice, and carrying local history to Claude.

## Risks

- [Likely] The stream-json protocol changes between Claude Code releases. Mitigation: forgiving
  types, contract tests on recorded transcripts, doctor version check, `--claude-ui` as the escape.
- [Likely] Claude Code startup takes seconds (it loads plugins and MCP servers). The 50 ms target
  is for Turbid's first frame, not for Claude Code being ready; the status bar shows the child's
  boot state.
- [Guessing] Clipboard images on Wayland need `wl-paste`; without it only image paths work.
