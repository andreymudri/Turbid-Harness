# Turbid chat: implementation plan

Spec: `docs/specs/2026-12-12-turbid-chat-design.md` (approved by Andrey 2026-12-12, including the
route rule: Claude → local carries history, local → Claude never does).

## Global Constraints

- Rust 1.97, edition 2024, Linux only. Workspace lints apply (`unsafe_code = "forbid"`,
  `clippy::unwrap_used = "deny"`).
- New crates allowed, all MIT/Apache-compatible and checked by `cargo deny`: `pulldown-cmark`,
  `syntect` (no onig; `default-fancy`), `similar`, `nucleo-matcher`, `base64`; dev-only:
  `proptest`, `portable-pty`. Anything else needs a note in the phase report.
- No test touches the network or a real Claude login. The engine is tested against `fake-claude`;
  contract fixtures are JSONL recorded from claude 2.1.346 and committed under
  `crates/turbid-engine/tests/fixtures/`.
- Protocol types never reject unknown variants or fields (`#[serde(other)]`, `flatten` into a
  `serde_json::Value` where the payload is open).
- Colours only through `turbid_tui::theme`; the chat adds tokens there, never literals elsewhere.
- Local → Claude route switch never carries history (fresh session + banner). No option to
  override in v1.
- `turbid run --claude-ui` must behave byte-for-byte like today's `turbid run` (same args, env,
  settings file). Existing `turbid run` tests move to `--claude-ui` unchanged.
- Build in the sandbox with `CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0`; delete `target/`
  after each merge.
- Commits and PRs as `andreymudri`, conventional commits, no Claude trailers or "Generated with"
  text. Docs in EN and PT-BR. Each phase: tests + phase gate + `docs/validation/chat-cN.md`
  (EN + PT-BR) + squash merge.

## Statement

"não. eu quero uma interface nossa propria" — Turbid gets its own chat interface instead of opening
Claude Code's. Decided on cards: TUI of our own over headless Claude Code; Claude Code's TUI kept
behind a flag; near-full parity in v1 (streaming, tool approvals, diffs, slash commands and plugin
skills, sessions/resume, route switch, @ files, pasted images, plan mode, todos, visible
subagents, history search); "higher than AAA" = measured targets on speed, visual and robustness,
each tested in CI.

## Acceptance

- `turbid run` opens Turbid's chat; `turbid run --claude-ui` opens Claude Code as before.
- Subscription, API-key and local-only runs all work from the chat with the same env/plugin rules
  as `--claude-ui`.
- Every v1 feature in the spec's feature map works against `fake-claude` scenarios and has a test.
- Speed, visual and robustness targets from the spec run in CI and fail the build when missed.
- A local → Claude switch starts a fresh session; a test proves no prior message reaches the new
  child's stdin or `--resume`.
- Docs in EN and PT-BR describe the chat, keys and the fallback.

## Destination

Andrey uses `turbid run` every day without falling back to `--claude-ui`.

## Out of Scope

- Turbid's own agent loop — Andrey chose the headless Claude Code engine on 2026-12-12, because an own loop loses the subscription and the plugins.
- Mouse beyond scroll, tabs with several chats, web or desktop UI, voice — daily use of one chat in a terminal does not need them, and each is a separate surface to keep at the quality bar.
- Carrying local history to Claude — it would break the 2026-12-11 guarantee that nothing from a local session reaches Anthropic.

## Not Yet Specified

- Does Claude Code expand an `@path` mention inside a stream-json user message? Task 9 step 1 answers it before the mention code is written.

### Task 1: engine protocol types and fake-claude

**Files:**
- Create: `crates/turbid-engine/Cargo.toml`
- Create: `crates/turbid-engine/src/lib.rs`
- Create: `crates/turbid-engine/src/protocol.rs`
- Create: `crates/turbid-engine/src/bin/fake-claude.rs`
- Create: `crates/turbid-engine/tests/protocol.rs`
- Create: `crates/turbid-engine/tests/fixtures/init.jsonl`
- Create: `crates/turbid-engine/tests/fixtures/turn_tool.jsonl`
- Modify: `Cargo.toml`
- Modify: `Cargo.lock`

- [x] **Step 1:** `protocol.rs`: `Inbound` (lines from claude: `System{subtype,..}`, `Assistant`,
  `User`, `StreamEvent`, `Result`, `ControlRequest{request_id, request: ControlIn}`,
  `ControlResponse`, `Unknown(Value)`), `Outbound` (`User`, `ControlRequest{ControlOut}`,
  `ControlResponse`). `ControlIn::CanUseTool{tool_name,input,permission_suggestions,tool_use_id}`.
  `ControlOut::{Initialize, Interrupt, SetPermissionMode, SetModel, RewindFiles, GetContextUsage}`.
  `InitInfo{commands, agents, models, current_permission_mode, ..}`.
- [x] **Step 2:** `fake-claude`: reads a scenario path from `FAKE_CLAUDE_SCENARIO`; scenario is
  JSONL of `{"expect": ..}` / `{"emit": ..}` / `{"sleep_ms": n}` / `{"die": code}` /
  `{"garbage": "text"}` steps; records every stdin line and its argv to `FAKE_CLAUDE_LOG`.
- [x] **Step 3:** Fixtures from the real binary; tests parse every line; proptest that arbitrary
  and truncated lines never panic.
- [x] **Step 4:** Contract test: test-only mirror structs with `#[serde(deny_unknown_fields)]`
  for the fields Turbid relies on (init commands/models/mode, can_use_tool, stream deltas, result
  usage) parse every fixture line of those kinds, so a renamed or moved field fails CI.

### Task 2: engine driver, journal and supervisor

**Files:**
- Create: `crates/turbid-engine/src/driver.rs`
- Create: `crates/turbid-engine/src/journal.rs`
- Create: `crates/turbid-engine/src/supervisor.rs`
- Modify: `crates/turbid-engine/src/lib.rs`
- Modify: `crates/turbid-engine/Cargo.toml`
- Create: `crates/turbid-engine/tests/driver.rs`
- Create: `crates/turbid-engine/tests/scenarios/basic.jsonl`
- Create: `crates/turbid-engine/tests/scenarios/crash_mid_stream.jsonl`
- Create: `crates/turbid-engine/tests/scenarios/permission.jsonl`
- Modify: `Cargo.lock`

**Depends:** T1

- [x] **Step 1:** `Driver::spawn(LaunchSpec)` (program, args, env, cwd) adds
  `-p --input-format stream-json --output-format stream-json --verbose --include-partial-messages
  --replay-user-messages --permission-prompts host`; sends `initialize`; returns
  `(EngineHandle, mpsc::Receiver<EngineEvent>)`. Stderr kept in a ring buffer for error banners.
- [x] **Step 2:** `Journal` (SQLite in the state dir): `append(session, uuid, message)`,
  `ack(uuid)`, `unacked(session)`.
- [x] **Step 3:** `Supervisor`: on child exit not requested by the user, restart with
  `--resume <session_id>` and re-send unacked messages; backoff 0.2/1/5 s, give up after 3 and emit
  `EngineEvent::Dead{stderr_tail}`.
- [x] **Step 4:** Test: kill at 20 random points of a long scenario, assert zero lost or
  duplicated user messages in `FAKE_CLAUDE_LOG`.

### Task 3: LaunchPlan extracted from run.rs, --claude-ui

**Files:**
- Modify: `crates/turbid-cli/src/run.rs`
- Modify: `crates/turbid-cli/src/main.rs`
- Modify: `crates/turbid-cli/tests/cli.rs`

- [x] **Step 1:** Move env/args/settings/plugin-dir/proxy-token computation into
  `pub struct LaunchPlan { program, args, env, settings_path, run_guard }` built by
  `async LaunchPlan::build(&RunArgs, &Resolved, Route)`. It takes the whole `Resolved` so
  `run_local_target`'s refusal of an ignored untrusted pin still applies. `RunGuard` owns the
  lifecycle that sits in `run()` today: `ensure_daemon` before, the daemon `supervise` task during,
  `forget_token` and settings cleanup on drop. Both `--claude-ui` and the chat use it.
- [x] **Step 2:** `--claude-ui` flag; with it, behaviour is today's interactive exec of the plan.
  Existing run tests pass with `--claude-ui` added and an equality test on the dry-run output.

### Task 4: chat state, transcript and core views

**Files:**
- Create: `crates/turbid-chat/Cargo.toml`
- Create: `crates/turbid-chat/src/lib.rs`
- Create: `crates/turbid-chat/src/state.rs`
- Create: `crates/turbid-chat/src/transcript.rs`
- Create: `crates/turbid-chat/src/input.rs`
- Create: `crates/turbid-chat/src/markdown.rs`
- Create: `crates/turbid-chat/src/highlight.rs`
- Create: `crates/turbid-chat/src/diff.rs`
- Create: `crates/turbid-chat/src/view.rs`
- Create: `crates/turbid-chat/src/run.rs`
- Create: `crates/turbid-chat/tests/snapshots.rs`
- Create: `crates/turbid-chat/tests/state.rs`
- Modify: `crates/turbid-tui/src/theme.rs`
- Modify: `Cargo.toml`
- Modify: `Cargo.lock`

**Depends:** T2

- [x] **Step 1:** `ChatState` + `update(&mut ChatState, Msg) -> Vec<Effect>`; `Msg` from keys,
  paste, resize, `EngineEvent`, tick; `Effect` = engine calls, quit, open picker.
- [x] **Step 2:** Transcript blocks (user, assistant text, thinking, tool card, tool result,
  system banner) with cached wrapped lines per width; streaming appends only to the tail block.
- [x] **Step 3:** Input editor: multi-line (Shift+Enter / Alt+Enter), cursor movement by word,
  bracketed paste, history up/down; queues while the route is prepared and the engine boots.
- [x] **Step 3b:** Unknown inbound events become a dim "unsupported event: <type>" line; test
  feeds `Inbound::Unknown` and asserts the line and no panic.
- [x] **Step 4:** Markdown (pulldown-cmark) to ratatui lines; code fences through syntect;
  diffs through `similar` with word highlights, unified below 120 columns, side-by-side above.
  After the tool result arrives, the diff collapses in the transcript to a one-line summary
  (`+N -M path`), expandable with Enter.
- [x] **Step 5:** Approval modal for `CanUseTool` (allow once / allow and remember / deny with
  reason), Edit/Write/MultiEdit show the diff; Esc interrupts; status bar (route colour, model,
  permission mode, context %, boot state).
- [x] **Step 6:** `run.rs`: terminal session with panic hook; SIGTERM/SIGHUP restore and exit;
  SIGTSTP restores the terminal and stops, SIGCONT re-enters raw mode and redraws. Event loop that
  draws only on change, 60 fps cap. `run` takes a `Future<Output = Result<LaunchSpec>>` and draws
  the first frame before awaiting it, so route preparation (daemon start, warm-up, model list) is
  off the first-frame path; the status bar shows "preparing route".
- [x] **Step 7:** Snapshots at 80×24, 120×40, 200×60, `NO_COLOR`; state tests per Msg; markdown
  parity snapshots for headings, ordered and nested lists, tables, code fences, links and quotes.

### Task 5: turbid run opens the chat

**Files:**
- Modify: `crates/turbid-cli/Cargo.toml`
- Modify: `crates/turbid-cli/src/run.rs`
- Modify: `crates/turbid-cli/tests/cli.rs`
- Create: `docs/validation/chat-c1.md`
- Create: `docs/validation/chat-c1.pt-BR.md`

**Depends:** T3, T4

- [x] **Step 1:** Without `--claude-ui`, `turbid run` starts `turbid_chat::run` at once and hands
  it the future that builds the `LaunchPlan` and turns it into a `LaunchSpec`; the `RunGuard`
  lives as long as the chat. `TURBID_CLAUDE_BIN` still picks the binary, so CLI tests use
  `fake-claude`. Tests: subscription, `--api-key` (proxy env present, mocked daemon) and `--local`
  (local-only env, no Anthropic key) chat runs give `fake-claude` the same argv/env as the
  `--claude-ui` dry run, plus the headless flags; an ignored untrusted local pin still refuses.
- [x] **Step 2:** Validation report C0+C1.

### Task 6: slash commands and native commands

**Files:**
- Create: `crates/turbid-chat/src/commands.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-chat/src/view.rs`
- Create: `crates/turbid-chat/tests/commands.rs`

**Depends:** T5

- [x] **Step 1:** Menu on `/` fed by `InitInfo.commands`, fuzzy (nucleo) on name and aliases,
  argument hint inline, plugin tag from `descriptionEnding`.
- [x] **Step 2:** Native: `/model` (picker from `InitInfo.models`, `set_model`), `/permissions`
  and Shift+Tab (`set_permission_mode`), `/resume`, `/route claude|local[:backend]` (also
  Ctrl+T, which cycles Claude and the enabled local backends), `/clear` (fresh session), `/help`.

### Task 7: sessions, resume and route switch

**Files:**
- Create: `crates/turbid-chat/src/sessions.rs`
- Create: `crates/turbid-chat/src/route.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-chat/src/run.rs`
- Modify: `crates/turbid-cli/src/run.rs`
- Create: `crates/turbid-chat/tests/route.rs`
- Create: `crates/turbid-chat/tests/sessions.rs`

**Depends:** T6

- [x] **Step 1:** Session list from `~/.claude/projects/<slug>/*.jsonl` (slug = cwd with `/` and
  `.` → `-`), first user line as title, last user or assistant text as last message, mtime as age;
  Turbid's route per session in the journal. Picker opened by `/resume`; Enter relaunches with
  `RelaunchRequest{route: the session's route, resume: Some(id)}` and reloads the transcript from
  the session file. A local session can only be resumed on a local route. Tests in
  `tests/sessions.rs` with a fake `~/.claude/projects` tree.
- [x] **Step 2:** Route switch: the CLI hands the chat a `Relauncher` closure,
  `Fn(RelaunchRequest{route, resume: Option<String>}) -> Future<Result<LaunchSpec>>`, that builds
  a new `LaunchPlan` (and `RunGuard`). Claude → local: restart with `--resume`. Local → Claude: restart with
  no `--resume`, clear the visible transcript into a collapsed "local session (not sent)" block
  and show the banner. Test asserts the new child's argv has no `--resume` and stdin carries no
  earlier message.

### Task 8: plan mode, todos, subagents, management overlay

**Files:**
- Create: `crates/turbid-chat/src/panels.rs`
- Modify: `crates/turbid-chat/src/transcript.rs`
- Modify: `crates/turbid-chat/src/view.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-tui/src/lib.rs`
- Create: `crates/turbid-chat/tests/panels.rs`
- Create: `docs/validation/chat-c2.md`
- Create: `docs/validation/chat-c2.pt-BR.md`

**Depends:** T7

- [x] **Step 1:** `ExitPlanMode` approval renders the plan markdown with approve / keep planning.
- [x] **Step 2:** `TodoWrite` inputs → todo panel (right side ≥ 120 cols, else status bar count).
- [x] **Step 3:** Messages with `parent_tool_use_id` nest under their `Task`/`Agent` card as a
  collapsible tree with running/done state.
- [x] **Step 4:** F2 overlay: expose `turbid_tui::overlay(frame, area, &mut App)` and drive it
  from the chat loop with its own daemon connection.
- [x] **Step 5:** Rewind: a second Esc on an empty input while idle opens a list of earlier user
  messages; choosing one sends `rewind_files` for that message id and truncates the transcript.
  Test against a `fake-claude` scenario that expects the control request.
- [x] **Step 6:** Validation report C2.

### Task 9: @ mentions, images, history search

**Files:**
- Create: `crates/turbid-chat/src/mentions.rs`
- Create: `crates/turbid-chat/src/images.rs`
- Create: `crates/turbid-chat/src/search.rs`
- Modify: `crates/turbid-chat/src/input.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-chat/src/view.rs`
- Create: `crates/turbid-chat/tests/input_features.rs`

**Depends:** T8

- [x] **Step 1:** Check `@path` expansion with the real binary (record a fixture). If expanded,
  send as text; else attach a `<file path=..>` text block (cap 256 KB, refuse binaries).
- [x] **Step 2:** `@` picker over `ignore::WalkBuilder` + nucleo.
- [x] **Step 3:** Images: pasted text that is an existing png/jpg/gif/webp path, or Ctrl+V reads
  `wl-paste --type image/png` / `xclip -selection clipboard -t image/png -o`; base64 `image`
  block; `[image 1]` chip in the input.
- [x] **Step 4:** Ctrl+R prompt-history search (journal, all sessions); `/` search in transcript
  mode with n/N.
  _Done as: Claude Code expands `@path` itself (fixture `mention.jsonl`), so mentions go as
  text. Transcript search is Ctrl+F (Enter older, Shift+Enter newer), since `/` opens the
  command menu._

### Task 10: quality gates in CI, docs

**Files:**
- Create: `crates/turbid-chat/tests/perf.rs`
- Create: `crates/turbid-chat/tests/pty.rs`
- Create: `crates/turbid-chat/tests/theme_lint.rs`
- Modify: `.github/workflows/ci.yml`
- Modify: `crates/turbid-cli/src/doctor.rs`
- Create: `docs/chat.md`
- Create: `docs/chat.pt-BR.md`
- Modify: `docs/usage.md`
- Modify: `docs/usage.pt-BR.md`
- Modify: `README.md`
- Modify: `README.pt-BR.md`
- Create: `docs/validation/chat-c3.md`
- Create: `docs/validation/chat-c3.pt-BR.md`

**Depends:** T9

- [ ] **Step 1:** PTY tests (portable-pty, release build): first frame < 50 ms p95 of 20; key →
  frame < 16 ms p99 under a 5,000 tok/s scenario; 10,000-message scroll frame < 16 ms; RSS
  < 60 MB. Terminal restored after SIGTERM, SIGHUP and a forced panic; after SIGTSTP the
  terminal is cooked, and after SIGCONT the chat redraws. The first-frame test uses a route whose
  preparation is slowed to 2 s, proving it is off the first-frame path.
- [ ] **Step 2:** Theme lint: no `Color::` literal outside `turbid-tui/src/theme.rs`.
- [ ] **Step 3:** CI job `chat-gates` (release) runs them; doctor checks `claude --version`
  against the tested range `>=2.1.346,<2.2`.
- [ ] **Step 4:** Docs EN + PT-BR, validation report C3.
