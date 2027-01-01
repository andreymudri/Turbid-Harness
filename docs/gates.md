# Quality gates

> [Leia em português](gates.pt-BR.md)

The quality gates hold the Claude Code that `turbid run` starts (or the local model behind it)
to the task. They check its writes, run your checks and tests before it may stop, and block
only what it made worse. They are Claude Code hooks that `turbid run` adds to the launch; your
own hooks keep running next to them.

## Turn them on

The gates are off by default. Use either of these:

- **For one run:** `turbid run --gates`.
- **Always:** `turbid feature quality_gates on`, or `features.quality_gates = true` in your
  config or in a repo's `.turbid.toml`.

With the gates on, Turbid also adds coding rules to Claude Code's system prompt (after its
delegation guidance). They cover what a hook cannot check: reuse before writing, no new
abstraction without two callers, no defensive checks the types rule out, and the smallest change
that passes. They also ask Claude to end a plan with a `Files:` list and an `Estimate:`.

## The task

A task tells the gates what the run may change. Without one, the scope check and the diff budget
are off and every other gate still runs.

Write one to `.turbid/task.toml`:

```toml
files = ["src/router/**", "tests/router.rs"]   # paths or globs the run may change
tests = ["tests/router.rs"]                    # existing tests it may change
estimate_lines = 120                           # the expected diff size
allow_test_edits = false                       # any existing test may change
allow_config_edits = false                     # lint, format and CI configs may change
```

Or pass a plan with `turbid run --gates --task plan.md`. Turbid reads its `Files:` list
(a fleetmates plan's `Create:`, `Modify:` and `Test:` lines too) and its `Estimate: ~N lines`.

In the chat, when you approve a plan with "run it on local", a plan that ends with `Files:` and
`Estimate:` writes `.turbid/task.toml` before the local model starts.

## What each hook does

**Before a write** (Edit, Write, MultiEdit, NotebookEdit), the write is refused when:

- the path is outside the task's `files`;
- the file is an existing test the task does not name (new test files are always fine);
- the file sets the rules the gates check: `clippy.toml`, the `[lints]` of `Cargo.toml`,
  `rustfmt.toml`, eslint, biome, prettier, ruff, mypy, pyright and golangci configs,
  `tsconfig*.json`, `.github/workflows/**` and `.turbid.toml`. A task may allow one by naming it
  exactly in `files`, or all of them with `allow_config_edits`. In `Cargo.toml` and
  `pyproject.toml` only the lint tables count: the hook works out the file after the edit and
  compares those tables, so a dependency bump passes and an edit inside `[lints]` is refused
  even when its new text does not name the table.

Paths are judged after `.` and `..` are worked out, so `src/../Cargo.toml` is `Cargo.toml`.

A Write that creates a file also gets one or two of its neighbors (same folder, same suffix) as
context, so the new file follows their style. The session's first write takes the findings
baseline (see [The ratchet](#the-ratchet)).

**After a write**, the gates run the language's formatter and linter on the file. A formatter
that fails (usually a syntax error) blocks with its output. A lint finding blocks only when its
count is above the baseline.

**At Stop**, these run in order, stopping at the first failure:

1. Forbidden patterns, counted only on the lines the diff adds:
   - test skips: `#[ignore]`, `.only(`, `.skip(`, `t.Skip(`, `pytest.mark.skip`,
     `@unittest.skip` (allowed when the task allows test edits);
   - bare suppressions (see [Suppressions](#suppressions));
   - `as any` in TypeScript;
   - loosened checks: `|| true` and `continue-on-error: true` in CI files, and `--exit-zero`.
2. The budget: a changed file outside the task's scope, or a diff over
   `gates.budget_factor × estimate_lines`.
3. The check and test commands, run by Turbid itself. They run only when the session changed
   something and the working tree changed since the last green run, so a turn that only answers
   a question does not run them.
4. Lint, dead code and duplication on the touched files, new findings only.
5. The simplification review, once per task (until a Stop goes through).

Each block reads the same way: what is wrong, what to do instead, and where to look.

```text
gate: `# noqa` without a reason
Instead: fix what the rule reports; if the rule is wrong here, keep the suppression and add the reason (`reason = "…"`, `# noqa: CODE why`, `//nolint:x // why`, `-- why`)
See: app/a.py:1
```

After `gates.max_blocks` blocks in a row (3 by default), the Stop goes through anyway with a
warning and a `gate_forced_release` incident (`turbid incidents`), so a gate can never trap a
session. Until a file changes, the next Stops are not checked again and say so.

The Stop diffs against the working tree as it was when the session started. Files that were
already there, tracked or not, are not counted as the session's changes.

## Languages

Rust, TypeScript, Python and Go are detected from `Cargo.toml`, `package.json`,
`pyproject.toml` / `setup.py` / `requirements.txt` and `go.mod` at the repo root.

| | fmt | lint | check | test | dead code |
| --- | --- | --- | --- | --- | --- |
| Rust | `rustfmt --edition <the crate's>` | `cargo clippy --all-targets -- -W clippy::cognitive_complexity` | `cargo check --all-targets` | `cargo test` | in the lint |
| TS | `biome format`, else `prettier` | `biome lint`, else `eslint` | `tsc --noEmit` | `npm test` when `package.json` has a test script | `knip` |
| Python | `ruff format` | `ruff check --select E,F,C901` | `pyright`, else `mypy` | `pytest` | `vulture --min-confidence 80` |
| Go | `gofmt -w` | `golangci-lint run` (unused, gocognit), else `go vet` | `go build ./...` | `go test ./...` | in the lint |

Duplication uses jscpd through `npx` when both are installed.

vulture runs at 80% confidence: unused imports and unreachable code count, while unused names
(often public API) do not. An unused function parameter, which vulture reports as an unused
variable at 100%, does not count either: it is part of a signature.

A default whose tool is missing is skipped, and the session is told once. `turbid doctor` lists
the missing tools of each detected language. Set your own commands per language, with `{file}`
for the file just written and `{files}` for the touched files:

```toml
[gates.python]
lint = "uv run ruff check --output-format concise {file}"
test = "uv run pytest -q"
```

In a repo's `.turbid.toml`, `[gates.<language>]` commands and `gates.duplication_command` run
only after `turbid trust`, like other keys that run code.

## The ratchet

Lint, dead-code and duplication findings are counted per tool, rule and file. The baseline is
taken on the working tree before the session's first edit or Bash call, and cached per tree, so a new session
on the same tree reuses it. A finding blocks only when its count rises above the baseline, so
a repo with old warnings can use the gates without fixing them first. Counts may only go down.
Dead-code tools judge the whole program (a name is unused only if no file uses it), so they run
over all the repo's files of the language at the Stop too, as for the baseline; only the touched
files' findings count.

If a baseline command cannot run (a missing program, or longer than `gates.stop_timeout_s`),
findings only warn for that session.

The check and test commands have a baseline too. Before the first edit or Bash call they run on
the untouched tree, and their failure lines are recorded: pytest's `FAILED` and `ERROR` lines,
`file:line: error` from mypy and pyright, cargo's failed tests and errors (with the file the
error points at), and otherwise any line with `error`, `FAIL` or `panicked`. Colour codes are
stripped first. A pytest failure is its test id: a test that failed before and fails with another
message is still old. Line numbers, durations and addresses are ignored, so an old
error that an edit moved is still old. At the Stop, a command that fails only with lines it
already had passes, with a note saying so once per session. A line that was not there blocks,
and the block lists the new lines first. A command with no baseline (its run took longer than
`gates.stop_timeout_s`, or could not start) blocks on any failure, as before; the next session
on the same tree runs it again for the baseline. When several first calls arrive at once (Claude
Code runs a turn's read-only Bash calls in parallel), one takes the baseline and the others wait
for it.

When the disk or the memory runs out, or the compiler or linker crashes, and no test failed, the
block says so instead of asking for a fix, and it blocks only once: the next Stop goes through with "not checked". `gates check --strict`
still fails, and such a run is never used as a baseline.

When pytest stopped at collection on the untouched tree (collection errors, and no test passed or
failed), the baseline cannot say which tests failed before. A failed test at the Stop then does
not block: every Stop that sees it names it in a note, for the model to check. A new collection
error still blocks.

## Suppressions

A suppression passes when it says why, and blocks when it does not:

| Language | Passes | Blocks |
| --- | --- | --- |
| Rust | `#[expect(clippy::x, reason = "…")]` | `#[allow(clippy::x)]` |
| Python | `# noqa: BLE001 retry loop logs it`, `# type: ignore[attr-defined] stub is wrong` | `# noqa`, `# type: ignore` |
| Go | `//nolint:errcheck // close error is logged` | `//nolint` |
| TS | `// @ts-expect-error the lib's types lag`, `// eslint-disable-next-line no-console -- CLI output` | `// @ts-ignore`, `// eslint-disable-next-line` |

## The simplification review

At Stop, once per task, a reviewer gets the diff and one question: what can be deleted
without breaking a test or a requirement? Set who answers with `gates.reviewer`:

- `auto` (default): the local model when a backend is enabled, else Claude;
- `local`: the local model through the daemon; skipped when the daemon or the model cannot answer;
- `claude`: the Stop asks Claude Code to run a subagent with a clean context on `git diff`;
- `off`.

A local review counts as a finding only when it names a `file:line`; an answer that names none
passes, whatever its words.

A review that finds something blocks once with its suggestions. The next Stop passes, even after
the edits the review asked for; after a Stop goes through, the review runs again once the files
change.

## Outside Claude Code

`turbid gates check` runs the Stop's checks on the working tree, prints the same message and
exits 1 on a block. Use it in CI or a pre-push hook:

```sh
turbid gates check                  # against HEAD
turbid gates check --base origin/main --task .turbid/task.toml
turbid gates check --strict         # also fail when the checks could not run
```

`--strict` fails when a check or test command is not installed, when a language the diff touches
has neither, or when another gates run held the lock. Missing linters are only listed.

It has no session: no review and no block counting. Findings are compared only when a cached
baseline of the base tree exists, for example from a session that started on it; without one they
are not compared, and nothing says so.

`--merge-base` diffs against the commit where your branch left `--base`, so what others added to it
since is not taken for yours. `--diff-only` reads the diff and runs nothing: the forbidden patterns,
and the files and budget of the task. It took 0.6 s on this repo. With `--strict` it fails on an
empty diff, which proves nothing.

### In a fleetmates phase gate

The phase gate runs your check and test commands already, in a worktree where the work is
committed. Add what it does not have, the checks on the diff, to the `checks` of
`fleetmates.gate.json`:

```json
{ "name": "turbid-gates", "kind": "command",
  "run": "turbid gates check --diff-only --strict --merge-base --base main" }
```

## What the gates did

Every decision is one line in `<data_dir>/gates/events.jsonl` (time, session, repo, hook, gate,
result, diff size, skipped tools, and `old_failures`: failure lines the suite printed that were
there before the session; no prompt or code).

- `turbid gates report [--days N]` sums it up: finished tasks, the share that passed on the first
  try, the mean diff size, forced releases and the commonest blocks.
- The chat's `/stats` and the dashboard's Today panel show the same summary.

## Settings

| Key | Default | Meaning |
| --- | --- | --- |
| `features.quality_gates` | `false` | Turn the gates on for every `turbid run` |
| `gates.max_blocks` | `3` | Consecutive Stop blocks after which the Stop goes through with an incident |
| `gates.budget_factor` | `2.0` | A diff over this many times `estimate_lines` blocks |
| `gates.stop_timeout_s` | `600` | How long the Stop's checks, tests and review may run together (the baseline too); the hook's own timeout is this plus 60 s |
| `gates.post_timeout_s` | `30` | How long the formatter and the linter after a write may each run; over it they only warn |
| `gates.reviewer` | `"auto"` | `auto`, `local`, `claude` or `off` |
| `gates.duplication` | `true` | Look for duplicated code at Stop |
| `gates.duplication_command` | none | Your own duplication command (`{files}`) instead of jscpd |
| `gates.<language>.fmt` / `lint` / `check` / `test` / `dead_code` | detected | Commands for `rust`, `ts`, `python` and `go` |
