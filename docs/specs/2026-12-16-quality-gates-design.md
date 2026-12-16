# Quality gates for the code Claude Code writes under Turbid

Date: 2026-12-16. Status: design for review (spec A of two; spec B is the eval).

## Goal

When gates are on, `turbid run` and `turbid chat` give the Claude Code they launch executable
checks instead of instructions, following the AI-native SDLC notes
(<https://eldan.ai/writing/ai-native-sdlc>): rules that cannot be broken become hooks, and the
harness, not the model, decides when a task is done. From <https://exponentialengineering.dev/>
it also takes the quality ratchet, guards against loosening the rules, reasoned escape hatches,
error messages written as just-in-time instructions, and checks that live in the repo rather than
in one agent.

Success means, in a repo with gates on:

- an edit to a file outside the task's declared scope, or to an existing test the task did not
  authorize, is denied before it happens, with a reason the model sees;
- a file the model writes is formatted and linted right away, and a lint error goes back to the
  model as the tool result;
- the session cannot stop while the diff adds a forbidden pattern, exceeds its size budget, or
  fails typecheck or tests run by the harness after the last edit; after 3 blocks in a row it
  stops anyway, with a warning and an incident;
- a gate blocks only on problems the session added: findings that were in the repo before the
  session's first edit never block it (the ratchet);
- the same checks run outside Claude Code with `turbid gates check`, for CI, pre-commit and people;
- every gate decision is a trace event, so first-try pass rate, diff lines per task and block
  reasons are visible in `/stats`, the dashboard and to the eval (spec B).

## Decisions

| Decision | Choice |
| --- | --- |
| Where | A product feature: hooks injected into the Claude Code that `turbid run` and the chat launch; works in any repo |
| Mechanism | `turbid hook pre-tool \| post-tool \| stop`, short-lived, reading the hook JSON on stdin; passed with `--settings`, added to the user's hooks, never replacing them |
| Turning on | Opt-in: `features.quality_gates` (user or repo config) or `turbid run --gates` |
| Languages | Rust, TypeScript, Python and Go, detected from `Cargo.toml`, `package.json`, `pyproject.toml`/`setup.py`, `go.mod`; default commands from the table below, each overridable; a missing tool is skipped with a warning |
| Scope and estimate | A task file: `.turbid/task.toml`, or a plan passed with `turbid run --task plan.md`; without one, the scope gate and the diff budget are off and everything else runs |
| Existing tests | Editable only when listed in the task's `tests` or with `allow_test_edits = true`; new test files are always allowed |
| Proof at Stop | The harness runs typecheck and tests itself when the tree changed since the last green run, keyed by a tree hash |
| Loop limit | `max_blocks = 3` consecutive Stop blocks, then release with a warning and a `gate_forced_release` incident (escalation to Claude applies as for other incidents) |
| Extra diff checks | Dead code and complexity (the linters in the table) and duplication (jscpd, when `npx` exists), on touched files only |
| Simplification reviewer | `gates.reviewer = "auto" \| "local" \| "claude" \| "off"`; auto uses the local model when a backend is enabled, else asks Claude Code for a clean-context subagent; blocks once with its suggestions, the next Stop passes |
| Neighbor examples | On a Write that creates a file, 1 or 2 neighbors (same folder, same suffix) as `additionalContext` |
| Plan to task in chat | With gates on, the coding rules ask Claude to end a plan with `Files:` and `Estimate:`; approving "run it on local" writes `.turbid/task.toml` from them |
| Coding rules | The `<coding_rules>` block below, through the `--append-system-prompt` path `turbid run` already uses |
| Trust | `gates.*.<command>` keys from a repo file need `turbid trust` (added to `TRUST_GATED_KEYS`); `features.quality_gates` and the budget settings do not |
| Ratchet | Lint, dead code, complexity and duplication block only when a (rule, file) finding count rises above the baseline taken at the session's first edit; counts may only go down |
| Rule configs | Lint and CI configs are protected like existing tests (editable only when the task's `files` or `allow_config_edits = true` allows): `clippy.toml`, `.clippy.toml`, the `[lints]` / `[workspace.lints]` tables of `Cargo.toml`, `rustfmt.toml`, eslint / biome / prettier / ruff / mypy / pyright / golangci configs, `tsconfig*.json`, `.github/workflows/**`, `.turbid.toml` |
| Suppressions | A suppression with a stated reason passes; a bare one blocks; test skips block unless the task allows test edits |
| Block messages | Every reason has the same three parts: what is wrong, what to do instead, where to look (file:line, or the doc of the rule) |
| Outside Claude Code | `turbid gates check [--base <ref>] [--task <file>]` runs the Stop checks on the working tree against `<ref>` (default `HEAD`), prints the same messages and exits non-zero on a block |
| Failure policy | Open on infrastructure (Turbid cannot decide: the hook allows and warns), closed on quality (a check ran and failed: the hook blocks) |

## Architecture

- `turbid-core::gates` (new, pure, no process I/O): one function per gate.
  - `scope_check(task, path) -> Allow | Deny(reason)`
  - `test_edit_check(task, path, exists) -> Allow | Deny(reason)`
  - `forbidden_patterns(lang, added_lines) -> Vec<Finding>`
  - `diff_budget(task, numstat, factor) -> Allow | Deny(reason)`
  - `stop_decision(state, results, max_blocks) -> Block(reason) | Release | ForcedRelease(reason)`
  - `task::parse_toml` and `task::from_markdown` (the `Files:` / `Estimate:` blocks, and fleetmates'
    `- Create:` / `- Modify:` / `- Test:` lines)
  - `ratchet::compare(baseline, current) -> Vec<NewFinding>` over (tool, rule, file) counts, and
    the parsers that turn each lint tool's output into findings;
  - `suppressions` and `rule_configs`: what counts as a reasoned suppression and which paths are
    rule configs, per language;
  - `lang`: detection and the default command table.
- `turbid-cli`:
  - `turbid hook <event>` does the I/O: reads stdin, runs commands with a timeout under
    `nice -n 19` and a per-repo lock, keeps the session state, sends the trace event;
  - `turbid run --gates [--task <file>]` builds the `--settings` hooks and appends the coding rules;
  - `turbid gates check` runs the Stop checks without Claude Code, with the same functions;
  - `turbid doctor` lists, per detected language, which gate tools are installed.
- `turbid-chat`: injects the same hooks into the Claude Code it launches, and writes the task file
  when a plan with `Files:` / `Estimate:` is approved to run on local.
- `turbid-core::incident`: a new `GateForcedRelease` kind, written by the hook straight to the
  incident folder (`IncidentLog` already locks across processes).
- Gate events go to `<data_dir>/gates/events.jsonl`, appended by the hook under a lock; `/stats`,
  the dashboard, `turbid gates report` and the eval read that file.
- The daemon does not change, and never runs gate commands. The local reviewer goes through the
  existing `infer`; with the daemon down the reviewer is skipped and every other gate still decides.

## Formats

### Task file

```toml
files = ["crates/turbid-core/src/gates/**", "docs/gates.md"]   # globs; absent = no scope gate
tests = ["crates/turbid-core/tests/gates.rs"]                  # existing tests that may change
allow_test_edits = false
estimate_lines = 300                                           # absent = no diff budget
```

From markdown, `Files:` takes the following list of paths or globs and `Estimate: N lines` the
number; fleetmates plan lines (`- Create:`, `- Modify:`, `- Test:` with a backticked path) are read
as files, and `- Test:` paths also as `tests`.

### Config

```toml
[features]
quality_gates = false

[gates]
max_blocks = 3
budget_factor = 2.0
stop_timeout_s = 600        # the Stop hook's own timeout is set above this
post_timeout_s = 30
reviewer = "auto"           # auto | local | claude | off
duplication = true

[gates.rust]                # rust | ts | python | go; overrides one language's defaults
fmt = "rustfmt --edition 2024 {file}"
lint = "cargo clippy --message-format short -- -D warnings"
check = "cargo check --all-targets"
test = "cargo test"
```

Default commands (`{file}` is the touched file; dead-code and complexity rules run through the
lint command on touched files):

| | fmt | lint (incl. dead code, complexity) | check | test |
| --- | --- | --- | --- | --- |
| Rust | `rustfmt` | `cargo clippy -- -D warnings -W clippy::cognitive_complexity` (dead_code is a rustc warning) | `cargo check --all-targets` | `cargo test` |
| TS | `biome format --write`, else `prettier --write` | `biome lint`, else `eslint`; `knip` at Stop | `tsc --noEmit` | the `test` script of `package.json` |
| Python | `ruff format` | `ruff check --select E,F,C901`; `vulture` at Stop | `pyright`, else `mypy` | `pytest` |
| Go | `gofmt -w` (or `goimports`) | `golangci-lint run` (unused, gocognit), else `go vet` | `go build ./...` | `go test ./...` |

### Hook answers

| Hook | When | Answer |
| --- | --- | --- |
| PreToolUse (Edit, Write, MultiEdit, NotebookEdit) | path outside `files` | `permissionDecision: "deny"`, "outside the task's scope; report it instead of editing" |
| | existing test not in `tests` | `deny`, "existing test; stop and report if it looks wrong" |
| | rule config (see Decisions) not allowed by the task | `deny`, "this file sets the rules the gates check; loosening it needs the task's permission" |
| | the session's first edit | before allowing it, take the lint baseline (once per tree hash, cached) |
| | Write that creates a file | `additionalContext`: path and first ~60 lines of 1–2 neighbors |
| PostToolUse (same tools) | fmt failed, or lint reports a (rule, file) count above the baseline | `decision: "block"` with the new findings only (at most ~40 lines); fmt rewrites the file silently when it succeeds |
| Stop | in order, stopping at the first failure: forbidden patterns in added lines → budget (diff over `budget_factor × estimate_lines`, or a touched file outside scope) → check and tests (only when the tree changed since the last green run) → dead code, complexity, duplication on touched files, new findings only → reviewer (once per tree) | `decision: "block"` with the reason; on the `max_blocks`-th block in a row, release with a warning and record the incident |

Forbidden patterns count only on lines the diff adds, so what the repo already had never blocks:

- test skips, blocked unless the task allows test edits: `#[ignore]`, `.only(`, `.skip(`,
  `t.Skip(`, `pytest.mark.skip`, `@unittest.skip`;
- suppressions, blocked unless they carry a reason: `#[allow(...)]` / `#[expect(...)]` without
  `reason = "…"`, `# noqa` without a code and a reason (`# noqa: BLE001 retry loop logs it`),
  `//nolint` without a linter and `// reason`, `# type: ignore` without `[code]` and a reason,
  `@ts-ignore` / `@ts-expect-error` without a reason, `eslint-disable` without `-- reason`;
- `as any`, always;
- loosened checks, always: `|| true` and `continue-on-error: true` in CI files, `--exit-zero`.

Every block reason reads like this (the what, the instead, the where):

```text
gate: new clippy finding (cognitive_complexity) in src/router.rs:142 — `decide` is now too complex.
Instead: split the per-class branch into its own function, or add `#[expect(clippy::cognitive_complexity, reason = "…")]` with a real reason.
See: https://rust-lang.github.io/rust-clippy/master/#cognitive_complexity
```

### Session state

`<data_dir>/gates/<session_id>.json`:

```json
{"blocks": 1, "last_green_tree": "<hash>", "reviewed_tree": null, "first_try": true,
 "baseline": "<tree hash the baseline was taken on>"}
```

Baselines live in `<data_dir>/gates/baselines/<repo hash>/<tree hash>.json` as
`{"<tool>\t<rule>\t<file>": count}`, so a new session on the same tree reuses one.

The tree hash is `git write-tree` over a temporary index holding the working tree, so "changed
since the green run" does not depend on clocks.

### Coding rules

Appended to the system prompt when gates are on (only what cannot be a gate):

```md
<coding_rules>
Scope
- Change only what the task requires. If you notice an unrelated problem, report it instead of fixing it.
- Before writing new code, search the repo for an existing helper, type or pattern that does the job and reuse it. Match the style of neighboring files over your own preference.

Simplicity
- Write the smallest change that makes the acceptance tests pass.
- Add no new abstraction (interface, base class, generic, factory, config option) unless it has at least two real callers in this change.
- Add no defensive checks for states the types or callers already rule out. Validate only at system boundaries.
- Comments explain why, never what. No docstrings that restate the signature.
- Add no dependency without stating why the standard library or an existing dependency is not enough.

Correctness
- For a bugfix, first write a test that reproduces the bug and confirm it fails.
- Never edit, skip or weaken an existing test to make it pass. If a test looks wrong, stop and report it.

Plans
- End a plan with a `Files:` list of the paths it will touch and an `Estimate: N lines` of diff.

Before finishing
- Reread your diff and delete anything the task and the tests do not need.
</coding_rules>
```

## Errors and edge cases

- Infrastructure failures (corrupt state, no git, a repo with no commits) allow and warn; a Turbid
  bug never traps a session.
- A missing tool is skipped; the first Stop of the session lists what was skipped, once, without
  counting as a block.
- A Stop command over `stop_timeout_s` is a failure ("tests took longer than 600 s"). PostToolUse
  fmt and lint over `post_timeout_s` only warn.
- The Stop takes `<data_dir>/gates/<repo hash>.lock` before running the suite; a second session
  waits up to the timeout, then releases with a warning instead of blocking.
- A baseline that cannot be taken (a lint command fails to run, not just reports): lint findings
  warn instead of blocking for that session; the other gates are unchanged.
- No tests or no detected language: check and tests are skipped; forbidden patterns and the budget
  still apply. Outside a git repo, only PostToolUse runs.
- `stop_hook_active` is informational; the limit is Turbid's own `blocks` count. Claude Code's own
  cap (8 continuations) is above `max_blocks`.
- Reviewer: a local model that does not answer skips the review; the Claude path blocks once asking
  Claude Code for a clean-context subagent with the fixed question "what can be deleted without
  breaking a test or a requirement?", and the next Stop passes.

## Observability

- A `gate` event per decision in `<data_dir>/gates/events.jsonl`: time, session, repo, hook,
  gate, result, diff lines, first-try flag, skipped tools; no prompt or code text.
- A `gate_forced_release` incident with the last reason, in `turbid incidents`.
- `/stats` and the dashboard show first-try pass rate, mean diff lines per task and the commonest
  block reasons.

## Testing

- Unit tables in `turbid-core::gates`: scope globs, existing versus new tests, forbidden patterns
  only on added lines, the budget, the Stop decision with counting and forced release, task
  extraction from markdown including fleetmates plans.
- `turbid hook` against temporary repos: Claude Code-shaped stdin, outputs checked field by field,
  fake commands as `sh` scripts (no cargo or ruff needed), the lock under two concurrent calls, a
  timeout.
- Ratchet: a pre-existing finding in a touched file does not block; a second instance of the same
  rule in that file does; shifted lines do not create new findings; a lower count passes.
- Suppressions and rule configs: reasoned versus bare suppressions per language, `|| true` in a
  workflow, an edit to `clippy.toml` denied without the task's permission.
- `turbid gates check`: exit code and messages match the Stop hook's on the same repo.
- The `--settings` and argv of `turbid run --gates`, like the existing cli.rs argv tests.
- Chat: `Files:` / `Estimate:` extraction on plan approval, in a parity test.
- Real Claude Code in the chat-gates job: a blocked Stop shows up and a user hook still runs. This
  verifies that `--settings` hooks add to the user's; if they do not, the hooks go through a
  temporary settings file in the same shape instead.
- Trust: a repo `.turbid.toml` without trust that sets `gates.rust.test` is ignored with a warning.

## Not in scope

- Mutation testing.
- Watch-mode or LSP daemons (exponentialengineering.dev's overwatch idea).
- Turning each `gate_forced_release` incident into a new rule through `turbid improve` (a follow-up
  once incidents exist).
- Gates in plain `claude` without Turbid.
- Changing the user's own hooks.
- The eval (spec B, in `harness-eval`).
- Turning gates on by default: that waits for the eval.

## Spec B, recorded here for the plan's order

Superseded by `2026-12-16-gates-eval-design.md`: the harness-eval repo was lost, so the eval is
rebuilt in `~/Projects/harness-eval`, and the larger coder model is Qwen3-Coder-30B-A3B. Kept below
as recorded.

The eval lives in `~/Work/projetos/harness-eval` with FeatureBench tasks (20–30, F2P tests as
acceptance). Arms: qwen3-8b-abliterated Q4_K_M, a larger coder model, and Opus 5.5, each without and
with gates. A 3-task pilot over all arms measures cost per task; the full run goes ahead if its
projection fits US$ 100, and the runner stops at that cap. One run per task and arm, two more for
tasks whose arms disagree. Gates turn on by default for a model when, with gates, acceptance does
not drop, regressions do not rise, diff lines do not rise and cost or time rises by at most 25%.

Deferred: which larger coder model. Reopens when the NVIDIA driver answers and VRAM can be
measured; until then the pilot runs qwen3-8b and Opus only.
