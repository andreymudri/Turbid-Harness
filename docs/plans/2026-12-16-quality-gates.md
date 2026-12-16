# Quality gates — implementation plan

Spec: `docs/specs/2026-12-16-quality-gates-design.md` (spec A). Branch: `quality-gates`.

## Statement

"vamos adicionar mais algumas coisas para melhorar o desempenho e qualidade de código do turbid
harness" — following https://eldan.ai/writing/ai-native-sdlc: executable verification over
instructions; non-negotiable rules as hooks; a pre-write hook that blocks out-of-scope files and
unauthorized test edits; a post-write hook that runs formatter and lint on the file and returns the
error as the tool result; at the end of the task typecheck and affected tests; on the diff a size
budget, forbidden patterns, dead code and duplication; a clean-context simplification reviewer;
only then is the task done; the `<coding_rules>` base prompt for what cannot be a gate; gates per
language for Go, TS, Python and Rust. Then "also look into this https://exponentialengineering.dev/",
from which the user chose: a ratchet against the baseline, guards against loosening the rules,
suppressions that need a reason, and `turbid gates check`. The eval is spec B, planned separately.

## Acceptance

- A1: With gates on, an Edit or Write to a path outside the task's `files`, or to an existing test
  or rule config the task does not allow, is denied with a reason, and a new test file is allowed.
- A2: With gates on, a file written with a lint finding the baseline did not have gets the new
  findings back as the tool result; a pre-existing finding in that file does not.
- A3: With gates on, Stop is blocked while the diff adds a forbidden pattern (a test skip, a bare
  suppression, `as any`, a loosened check), exceeds `budget_factor × estimate_lines`, or fails the
  check or test command run by the harness after the last edit; the third block in a row releases
  with a warning and a `gate_forced_release` incident.
- A4: The simplification reviewer blocks Stop once per tree with its suggestions (local model when a
  backend is enabled, else a request for a Claude subagent) and the next Stop passes.
- A5: Rust, TypeScript, Python and Go are detected with default commands; a repo `.turbid.toml`
  overrides them only when trusted; a missing tool is skipped with one warning.
- A6: Gates are off unless `features.quality_gates` or `turbid run --gates`; when on, the coding
  rules are appended to the system prompt and the hooks reach Claude Code alongside the user's own.
- A7: `turbid gates check` gives the same verdict and messages as the Stop hook outside Claude Code.
- A8: In the chat, approving a plan to run on local with `Files:` / `Estimate:` writes
  `.turbid/task.toml`; neighbors are injected when a new file is written.
- A9: Every gate decision is a line in `<data_dir>/gates/events.jsonl`, summarized in `/stats`,
  the dashboard and `turbid gates report`.

## Destination

`turbid run --gates` in any Rust, TS, Python or Go repo makes Claude Code (or the local model behind
it) unable to finish a task with a red build, a skipped test, a loosened rule or a diff far over
its estimate, without the harness ever trapping a session on its own failures.

## Out of Scope

- The eval (spec B) — it lives in another repo (`harness-eval`) and needs these gates to exist
  first, so it gets its own plan once this lands; this plan only leaves it `events.jsonl` to read.
- Mutation testing — too slow for every Stop; the spec keeps it out of v1.
- Watch-mode or LSP daemons — a different delivery channel from hooks; the destination is reached
  without them.
- Gates in plain `claude` without Turbid — the destination is about `turbid run`; outside it,
  `turbid gates check` covers CI and pre-commit.
- Editing the user's own hooks — the gates add to them and must never change them.
- Turning gates on by default — that waits for the eval's numbers (spec B's rule).
- Turning incidents into rules via `turbid improve` — needs incidents from real use first.

## Global Constraints

- Rust 1.97, edition 2024; no new crates (`globset`, `regex`, `sha2`, `serde_json`, `toml` are
  already workspace dependencies).
- Workspace lints: no `unsafe`, no `unwrap()` outside tests; `cargo clippy --workspace
  --all-targets -- -D warnings` clean; `cargo fmt` clean.
- Builds and tests with `nice -n 19` and `-j 4`; daemon/socket tests unsandboxed.
- TDD: each task's tests are written first and seen failing for the right reason.
- English for code, docs and commits; docs get their `.pt-BR.md` twin.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Stage files by name; never the untracked sandbox placeholders at the repo root.
- One full `scripts/ci-local.sh` before the final commit; push only when it is green.

### Task 1: config, trust and the incident kind

**Files:**
- Modify: `crates/turbid-core/src/config.rs`
- Modify: `crates/turbid-core/src/incident.rs`
- Modify: `crates/turbid-tui/src/view.rs`

- [ ] **Step 1:** Tests first in `config.rs`: `[gates]` parses with its defaults (`max_blocks = 3`,
  `budget_factor = 2.0`, `stop_timeout_s = 600`, `post_timeout_s = 30`, `reviewer = "auto"`,
  `duplication = true`, empty per-language tables); `features.quality_gates` defaults to false;
  an untrusted repo file setting `gates.rust.test` loses it (listed in `untrusted_ignored` as
  `gates.rust`) while its `gates.max_blocks` and `features.quality_gates` stay; trusted keeps all.
- [ ] **Step 2:** Add `pub quality_gates: bool` to `Features` (default false) and
  `pub gates: GatesConfig` to `Config` with `#[serde(default)]`:
  `GatesConfig { max_blocks: u32, budget_factor: f64, stop_timeout_s: u64, post_timeout_s: u64,
  reviewer: ReviewerMode, duplication: bool, rust: LangCommands, ts: LangCommands,
  python: LangCommands, go: LangCommands }`, `ReviewerMode { Auto, Local, Claude, Off }`
  (snake_case), `LangCommands { fmt, lint, check, test, dead_code: Option<String> }`, plus
  `GatesConfig.duplication_command: Option<String>` (default `None`, meaning
  `npx --no-install jscpd --reporters console --min-lines 6 {files}` when `npx` is found).
- [ ] **Step 3:** In `restrain_repo`, `drop_key(repo, "gates", lang, ignored)` for
  `rust`, `ts`, `python`, `go`.
- [ ] **Step 4:** `IncidentKind::GateForcedRelease` (and its label where the TUI matches kinds).
- [ ] **Step 5:** `cargo test -p turbid-core config` and `-p turbid-tui`; commit.

### Task 2: tasks, scope, tests and rule configs

**Files:**
- Create: `crates/turbid-core/src/gates/mod.rs`
- Create: `crates/turbid-core/src/gates/task.rs`
- Create: `crates/turbid-core/src/gates/paths.rs`
- Modify: `crates/turbid-core/src/lib.rs`

**Depends:** T1

- [ ] **Step 1:** Tests first. `task::Task { files: Vec<String>, tests: Vec<String>,
  allow_test_edits: bool, allow_config_edits: bool, estimate_lines: Option<u32> }`:
  - `Task::parse_toml` round trip;
  - `Task::from_markdown`: `Files:` followed by `- path` lines (backticks stripped) up to a blank
    line or heading; `Estimate: 300 lines`; fleetmates lines `- Create: \`a\``, `- Modify: \`b\``,
    `- Test: \`c\`` (c also in `tests`); a plan with neither gives `Task::default()` and
    `has_scope() == false`.
  - `paths::is_test(path)`: `tests/**`, `**/*_test.go`, `**/test_*.py`, `**/*_test.py`,
    `**/*.test.{ts,tsx,js}`, `**/*.spec.{ts,tsx,js}`, `**/__tests__/**`; a Rust `src` file is not
    a test (in-file `mod tests` edits are allowed: they cannot be told apart from code).
  - `paths::is_rule_config(path)`: the list from the spec (`clippy.toml`, `.clippy.toml`,
    `rustfmt.toml`, `.rustfmt.toml`, `Cargo.toml` only when the edit touches `[lints]` /
    `[workspace.lints]`, `.eslintrc*`, `eslint.config.*`, `biome.json*`, `.prettierrc*`,
    `ruff.toml`, `.ruff.toml`, `pyproject.toml` only when the edit touches `[tool.ruff` /
    `[tool.mypy` / `[tool.pyright`, `mypy.ini`, `pyrightconfig.json`, `.golangci.*`,
    `tsconfig*.json`, `.github/workflows/**`, `.turbid.toml`).
  - `gates::pre_write(task, rel_path, exists, edit_text) -> Decision` where
    `Decision { Allow, Deny(Message) }` and `Message { what, instead, see }` renders as the
    three-line block of the spec. Order: scope (only when `has_scope()`), existing test, rule config.
- [ ] **Step 2:** Implement with `globset`; `mod gates` exported from `lib.rs`.
- [ ] **Step 3:** `cargo test -p turbid-core gates`; commit.

### Task 3: forbidden patterns and the diff budget

**Files:**
- Create: `crates/turbid-core/src/gates/diff.rs`
- Create: `crates/turbid-core/src/gates/patterns.rs`
- Modify: `crates/turbid-core/src/gates/mod.rs`

**Depends:** T2

- [ ] **Step 1:** Tests first.
  - `diff::added_lines(unified) -> Vec<(path, line_no, text)>` from `git diff -U0` output,
    including new files and paths with spaces; `diff::changed_lines(numstat) -> u32`
    (added + removed, binary counted as 0).
  - `patterns::scan(path, text, task) -> Option<Finding>` per added line, a table per kind:
    test skips (`#[ignore]`, `.only(`, `.skip(`, `t.Skip(`, `pytest.mark.skip`,
    `@unittest.skip`) blocked unless `allow_test_edits` or the path is in `tests`;
    suppressions blocked without a reason — passing: `#[allow(dead_code, reason = "x")]`,
    `#[expect(clippy::too_many_lines, reason = "x")]`, `# noqa: BLE001 retry logs it`,
    `//nolint:errcheck // closing a read-only file`, `# type: ignore[attr-defined]  # stub gap`,
    `// @ts-expect-error -- upstream type is wrong`, `// eslint-disable-next-line no-console --
    CLI output`; failing: the same without the reason part, and bare `# noqa`, `//nolint`;
    `as any` always; loosened checks always: `|| true` and `continue-on-error: true` in
    `.github/workflows/**`, `--exit-zero` anywhere.
  - `gates::budget(task, changed, factor, touched) -> Decision`: over `factor × estimate` denies
    with the numbers; a touched path outside `files` denies; no estimate and no scope allows.
- [ ] **Step 2:** Implement; messages in the what / instead / see shape.
- [ ] **Step 3:** `cargo test -p turbid-core gates`; commit.

### Task 4: languages, findings, ratchet and the Stop decision

**Files:**
- Create: `crates/turbid-core/src/gates/lang.rs`
- Create: `crates/turbid-core/src/gates/ratchet.rs`
- Create: `crates/turbid-core/src/gates/stop.rs`
- Modify: `crates/turbid-core/src/gates/mod.rs`

**Depends:** T3

- [ ] **Step 1:** Tests first.
  - `lang::detect(repo) -> Vec<Lang>` from `Cargo.toml`, `package.json`, `pyproject.toml` /
    `setup.py` / `requirements.txt`, `go.mod`; `lang::for_path(path)`.
  - `lang::commands(lang, cfg, has_tool) -> LangCommands` (defaults from the spec's table, each
    overridden by a configured one; a default whose program `has_tool` says is missing becomes
    `None` and is reported as skipped; TS picks biome when `biome.json*` exists else prettier and
    eslint; TS `test` is `npm test --silent` only when `package.json` has a `test` script;
    `dead_code` defaults: TS `npx --no-install knip --reporter compact`, Python `vulture {files}`,
    Rust and Go `None` because their lint already reports dead code).
  - `lang::duplication(cfg, has_tool) -> Option<String>`: the configured command, else jscpd via
    `npx` when `has_tool("npx")` and `cfg.duplication`, else `None` (skipped).
  - `ratchet::parse(tool, output) -> Vec<Finding { tool, rule, file }>` for clippy
    `--message-format short` (`path:line:col: warning: msg` plus the `#[warn(clippy::x)]` /
    `= note:` rule line; rustc lints like `dead_code` included), `ruff check --output-format
    concise`, `eslint -f unix`, `biome lint --reporter=github`, `golangci-lint run
    --out-format line-number`, `go vet`, `tsc --noEmit --pretty false`, `pyright` / `mypy`
    one-line output, `vulture`, `knip --reporter compact`, `jscpd --reporters console`
    (as rule `duplication`). Fixtures are recorded real outputs, kept as string constants.
  - `ratchet::counts(findings) -> BTreeMap<String, u32>` keyed `tool\trule\tfile`;
    `ratchet::new_findings(baseline, current_findings) -> Vec<Finding>` returns, per key whose
    count rose, the findings of that key (a lower or equal count gives nothing).
  - `stop::decide(state, step: StopStep, max_blocks) -> StopVerdict { Block(Message), Release,
    ForcedRelease(Message) }` where `StopStep` is the first failing check or `AllGreen`; blocks
    count up, a green step resets `blocks` to 0, the `max_blocks`-th consecutive block is a
    forced release.
- [ ] **Step 2:** Implement.
- [ ] **Step 3:** `cargo test -p turbid-core gates`; commit.

### Task 5: `turbid hook` — pre-tool and post-tool

**Files:**
- Create: `crates/turbid-cli/src/gates.rs`
- Modify: `crates/turbid-cli/src/main.rs`
- Test: `crates/turbid-cli/tests/gates_hook.rs`

**Depends:** T4

- [ ] **Step 1:** Tests first, running the built binary with Claude Code-shaped stdin in a temp
  git repo (`git -c commit.gpgsign=false`), `TURBID_HOME` in a temp dir, and fake tools as `sh`
  scripts on a `PATH` that the test controls:
  - `turbid hook pre-tool`: Write to `src/x.rs` with a task scoping `docs/**` → stdout JSON
    `hookSpecificOutput.permissionDecision == "deny"` and the reason mentions the task file;
    Edit of an existing `tests/a.rs` → deny; Write of a new `tests/b.rs` → allow (no output or
    `allow`); edit of `clippy.toml` → deny; Write creating `src/new.rs` beside `src/a.rs` →
    `hookSpecificOutput.additionalContext` contains `src/a.rs` and its first lines; gates off
    (no `features.quality_gates`, no `TURBID_GATES=1`) → no output, exit 0.
  - the first pre-tool call of a session writes the baseline file under
    `gates/baselines/<repo>/<tree>.json` from the fake lint's output.
  - `turbid hook post-tool`: the fake lint prints one pre-existing and one new finding →
    `decision == "block"` with only the new one; the fake fmt failing → block with its stderr;
    fake lint over `post_timeout_s` → no block, a warning in `additionalContext`;
    with no lint tool on `PATH` → no block, and `additionalContext` names the missing tool once:
    a second post-tool call in the same session does not repeat it (`skipped_warned`).
  - every decision appends one JSON line to `gates/events.jsonl`.
- [ ] **Step 2:** `Hook { #[command(subcommand)] event: HookEvent { PreTool, PostTool, Stop } }`
  in `main.rs`; `gates.rs` holds: stdin parsing (`session_id`, `cwd`, `tool_name`,
  `tool_input.file_path` / `notebook_path`, `tool_input.content` / `new_string`); gates on when
  `features.quality_gates` or env `TURBID_GATES=1` (set by `turbid run --gates`); the task from
  env `TURBID_TASK` (a `.toml` or `.md` path) else `<repo>/.turbid/task.toml`; the session state
  file `<data_dir>/gates/<session_id>.json` (with `skipped_warned: Vec<String>`, the tools
  already reported missing); `tree_hash(repo)` (`GIT_INDEX_FILE` pointing at a
  temp copy of the index, `git add -A`, `git write-tree`); a command runner (`sh -c` under
  `nice -n 19`, timeout, output capped at 64 KB, `{file}` substituted shell-quoted); the events
  writer (one `serde_json` line, `O_APPEND`). Infrastructure errors print a warning to stderr and
  exit 0.
- [ ] **Step 3:** `cargo test -p turbid-cli --test gates_hook`; commit.

### Task 6: `turbid hook stop`, the reviewer and `turbid gates check`

**Files:**
- Modify: `crates/turbid-cli/src/gates.rs`
- Modify: `crates/turbid-cli/src/main.rs`
- Test: `crates/turbid-cli/tests/gates_hook.rs`

**Depends:** T5

- [ ] **Step 1:** Tests first:
  - Stop on a diff adding `#[ignore]` → `decision: "block"`, reason with what / instead / see;
    the second and third consecutive blocks count, the third releases with a warning and an
    incident file of kind `gate_forced_release` in `<data_dir>/incidents`;
  - over budget → block; within budget and green → release;
  - the fake test command fails → block with its tail; after a green run, a Stop with the same
    tree does not run the tests again (the fake counts its calls);
  - a touched file whose fake dead-code command and fake duplication command each report one new
    finding (and one pre-existing) → block naming only the new ones; with `npx` missing and no
    configured duplication command, duplication is skipped and listed once among the skipped
    tools of the Stop's message;
  - a second Stop while another holds `gates/<repo>.lock` waits up to the timeout and then
    releases with a warning;
  - reviewer `claude` → one block whose reason asks for a clean-context subagent with the fixed
    question, then release on the same tree; reviewer `local` with a fake daemon socket absent →
    skipped; reviewer `off` → nothing;
  - `turbid gates check` in the same repo: exit 1 and the same message as the Stop block; exit 0
    when green; `--base <ref>` diffs against that ref.
- [ ] **Step 2:** Implement Stop in the spec's order: forbidden patterns → budget → check and
  tests (skipped when `state.last_green_tree == tree`) → dead code, complexity, duplication on
  touched files through the ratchet → reviewer (once per tree; `auto` uses the local backend
  chosen like `chat::chat_backend` through `ControlClient::infer` with the diff cut to
  `budget_chars` and the question "What can be deleted from this diff without breaking a test or
  a requirement? List each with file:line, or say nothing.", an empty answer passes). The lock
  is a file created with `create_new`, removed on exit, stale after `stop_timeout_s`.
  `turbid gates check [--base <ref>] [--task <file>]` runs the same function with no session
  state (no reviewer, no block counting) and prints the message.
- [ ] **Step 3:** `cargo test -p turbid-cli --test gates_hook`; commit.

### Task 7: wiring into `turbid run` and the chat

**Files:**
- Modify: `crates/turbid-cli/src/run.rs`
- Modify: `crates/turbid-cli/src/chat.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-chat/src/run.rs`
- Create: `assets/coding-rules.md`
- Test: `crates/turbid-cli/tests/cli.rs`
- Test: `crates/turbid-chat/tests/parity.rs`

**Depends:** T6

- [ ] **Step 1:** Tests first:
  - `turbid run --gates --dry-run` prints a settings file whose `hooks` has `PreToolUse` and
    `PostToolUse` with matcher `Edit|Write|MultiEdit|NotebookEdit` and a `Stop` hook, each
    `{"type": "command", "command": "<exe> hook <event>", "timeout": ...}` (Stop's timeout =
    `stop_timeout_s + 60`), env `TURBID_GATES=1`, and `--append-system-prompt` with the coding
    rules — also in a `--local` run; without `--gates` and with the feature off, none of them;
    `--task plan.md` sets `TURBID_TASK` to its absolute path.
  - parity: approving a plan whose text ends with `Files:` / `Estimate:` to run on local with
    gates on emits `Effect::WriteTask` with the task TOML; without the block, or with gates off,
    no effect.
- [ ] **Step 2:** `RunArgs` gains `--gates` and `--task <file>`; `Launch` adds the hooks to its
  `settings` JSON and the env through the settings `env` map; the coding rules come from
  `assets/coding-rules.md` (the spec's block, `include_str!`), appended after the delegation skill
  when both apply. The chat's `ChatOptions` gets `gates: bool`; `plan_on_local` reads the plan
  text from the pending `ExitPlanMode` request and, with gates on and a task found, emits
  `Effect::WriteTask(toml)`; `run.rs` writes it to `<cwd>/.turbid/task.toml`.
- [ ] **Step 3:** `cargo test -p turbid-cli --test cli` and `-p turbid-chat --test parity`;
  commit.

### Task 8: reports, `/stats`, dashboard and doctor

**Files:**
- Create: `crates/turbid-core/src/gates/events.rs`
- Modify: `crates/turbid-core/src/gates/mod.rs`
- Modify: `crates/turbid-cli/src/gates.rs`
- Modify: `crates/turbid-cli/src/main.rs`
- Modify: `crates/turbid-cli/src/doctor.rs`
- Modify: `crates/turbid-chat/src/run.rs`
- Modify: `crates/turbid-chat/src/panels.rs`
- Modify: `crates/turbid-tui/src/app.rs`
- Modify: `crates/turbid-tui/src/view.rs`

**Depends:** T7

- [ ] **Step 1:** Tests first: `events::summary(lines, since_ms) -> GateSummary { tasks,
  first_try, mean_diff_lines, forced, top_reasons: Vec<(String, u32)> }` (a task is a session
  that reached a Stop release; first try = released with no block); `turbid gates report`
  prints it; the `/stats` panel shows a gates line when the file has events and none otherwise;
  the Overview screen shows the same line (snapshot); `doctor` lists for each detected language
  which gate tools are found or missing.
- [ ] **Step 2:** Implement.
- [ ] **Step 3:** `cargo test -p turbid-core gates`, `-p turbid-cli`, `-p turbid-chat`,
  `-p turbid-tui`; commit.

### Task 9: verification with the real Claude Code, and docs

**Files:**
- Create: `docs/gates.md`
- Create: `docs/gates.pt-BR.md`
- Modify: `docs/configuration.md`
- Modify: `docs/configuration.pt-BR.md`
- Modify: `README.md`
- Modify: `README.pt-BR.md`

**Depends:** T8

- [ ] **Step 1:** With the real `claude` (2.1.346) in a temp repo that has a project
  `.claude/settings.json` Stop hook writing a marker, run the built `turbid run --gates -- -p
  "Create notes.txt with one line"` against a task that scopes `docs/**`: confirm the Write is
  denied, both Stop hooks ran (markers), and `events.jsonl` has the decisions. If the project hook
  did not run, switch the hooks from `--settings` to the documented fallback before going on.
- [ ] **Step 2:** `docs/gates.md` (and pt-BR): turning on, the task file, what each hook does,
  the ratchet, suppressions with reasons, `turbid gates check` in CI, the report; config table
  rows for `features.quality_gates` and `[gates]`; one README line in "What M3 adds" style.
- [ ] **Step 3:** One full `scripts/ci-local.sh`; then the final review (two `tm-reviewer`s,
  correctness and tests); fix highs; commit.
