# Plan: a baseline for the gates suite (Turbid 0.4.1)

Spec: `docs/specs/2026-12-16-gates-suite-baseline-design.md`.

## Statement

The gates eval pilot found that, in all 3 Opus gates runs, Turbid's Stop gate blocked 3 times on
a check that was already failing before the agent changed anything (pytest on astropy's code
stripped by FeatureBench, npm test with missing deps on sphinx, mypy config errors on mlflow),
then force-released, so the gates arm doesn't measure the gates as designed. The user chose:
"Pause after the q30 pilot. Make the Stop gate compare against a baseline: record which checks
already fail on the untouched tree and block only on new failures. TDD, local CI, PR, release
0.4.1, then rerun the gates pilot arms (~US$4) before the full run."

## Acceptance

- A1: A Stop whose check or test command fails only with failure lines it already printed on
  the untouched tree does not block, and the model gets one note per command per session.
- A2: A failure line that was not in the baseline blocks, and the block lists the new lines
  first.
- A3: An old error whose line number moved because of an edit does not block.
- A4: Without a suite baseline, a failing check or test command blocks as in 0.4.0.
- A5: 0.4.1 is released (GitHub release with its assets, npm `latest`) after local CI and a
  green PR.
- A6: The gates arms of the eval pilot are rerun with 0.4.1, and their Stop events show
  `old_failures` instead of forced releases caused by failures that were there before.

## Destination

`turbid run --gates` judges a session by what the session broke, so the gates eval measures the
gates and not the repo's state before the agent started.

## Out of Scope

- Re-running single failing tests — a per-runner feature; comparing failure lines already stops
  the false blocks, which is all the destination needs.
- A lazy baseline on a temporary copy of the base tree — editable installs can import the real
  tree, so the result could be wrong, and the eager baseline already covers the destination.
- Changing the findings ratchet — it already compares with a baseline, so it is not part of the
  false blocks this plan fixes.

## Global Constraints

- Rust edition and lints as in the workspace; no `unwrap`/`expect` outside tests.
- No new dependencies.
- The suite baseline file is a sibling of the findings baseline:
  `<data>/gates/baselines/<repo key>/<tree>.suite.json`. The findings file format is unchanged,
  so no version field is needed (this refines the spec's "version field").
- The baseline is keyed by the command template before `{file}`/`{files}` substitution.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Heavy commands run under `nice -n 19` with few jobs; one build at a time.
- One full local CI run (`scripts/ci-local.sh`) before the push; no `gate` command.

### Task 1: failure lines in turbid-core

**Files:**
- Create: `crates/turbid-core/src/gates/failures.rs`
- Modify: `crates/turbid-core/src/gates/mod.rs`

- [ ] **Step 1:** Write the tests first, in `failures.rs`'s `#[cfg(test)] mod tests`, and watch
  them fail to compile or fail:
  - `pytest_summary_lines`: `"... \nFAILED tests/t.py::test_a - assert 1 == 2\nERROR tests/u.py\n3 failed in 0.52s"`
    gives `["FAILED tests/t.py::test_a - assert # == #", "ERROR tests/u.py"]`.
  - `mypy_and_pyright`: `"a.py:40: error: Name \"x\" is not defined  [name-defined]\nFound 1 error in 1 file"`
    gives one line, `a.py:#: error: Name "x" is not defined [name-defined]`; a pyright line
    `"/r/a.py:40:5 - error: X"` gives `/r/a.py:#:# - error: X`.
  - `cargo_lines`: `"test tests::t1 ... FAILED\nerror[E0425]: cannot find value `x`"` gives both,
    normalized.
  - `generic_fallback`: npm's `"Error: Cannot find module 'jasmine-browser-runner'"` is kept
    and an unrelated `"> sphinx@1.0 test"` is not.
  - `digits_inside_names_stay`: `test_f2` and `[1-2]` are unchanged by `normalize`;
    `0x7ffd12`, `12.5s` and `line 40` lose their numbers.
  - `moved_line_is_the_same`: `normalize("a.py:40: error: X") == normalize("a.py:50: error: X")`.
  - `new_lines_is_a_multiset`: baseline `[a]`, now `[a, a, b]` gives `[a, b]`.
  - `old_only_when_covered`: `is_old(&Baseline{code:1, lines:vec![a]}, &[a])` is true;
    with `now = [a, b]` false; with `code: 0` false; `now` empty is old only when the baseline
    lines are empty too.
- [ ] **Step 2:** Implement:

```rust
//! The failure lines of a check or test command's output, normalized so that a failure that was
//! there before a session is recognized after the session's edits move it.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What one suite command did on the untouched tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub code: i32,
    pub lines: Vec<String>,
}

/// The normalized failure lines of `output`: the first tool pattern that matches anything, else
/// the generic error lines.
pub fn lines(output: &str) -> Vec<String> {
    let all: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tools: [fn(&str) -> bool; 3] = [pytest, typecheck, cargo];
    for matches in tools {
        let found: Vec<String> = all.iter().filter(|l| matches(l)).map(|l| normalize(l)).collect();
        if !found.is_empty() {
            return found;
        }
    }
    all.iter().filter(|l| generic(l)).map(|l| normalize(l)).collect()
}

fn pytest(l: &str) -> bool {
    l.starts_with("FAILED ") || l.starts_with("ERROR ")
}

fn typecheck(l: &str) -> bool {
    l.contains(": error: ") || l.contains(" - error: ")
}

fn cargo(l: &str) -> bool {
    (l.starts_with("test ") && l.ends_with("FAILED"))
        || l.starts_with("error[E")
        || l.starts_with("error: ")
}

fn generic(l: &str) -> bool {
    ["error", "Error", "ERROR", "FAIL", "panicked"].iter().any(|w| l.contains(w))
}

/// Drops what changes between runs of the same failure: hex addresses, and digit runs that start
/// a token (after `:`, `(`, whitespace or the line start), such as line and column numbers,
/// durations and counts. Digits inside names (`test_f2`, `[1-2]`) stay. Whitespace collapses.
pub fn normalize(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut prev: Option<char> = None;
    while let Some(c) = chars.next() {
        let starts_token = prev.is_none_or(|p| p == ':' || p == '(' || p.is_whitespace());
        if c.is_ascii_digit() && starts_token {
            if c == '0' && chars.peek() == Some(&'x') {
                chars.next();
                while chars.peek().is_some_and(char::is_ascii_hexdigit) {
                    chars.next();
                }
            } else {
                while chars.peek().is_some_and(|d| d.is_ascii_digit() || *d == '.') {
                    chars.next();
                }
            }
            out.push('#');
            prev = Some('#');
            continue;
        }
        if c.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
        prev = Some(c);
    }
    out.trim().to_string()
}

/// The lines of `now` that `baseline` does not cover, counted as a multiset.
pub fn new_lines(baseline: &[String], now: &[String]) -> Vec<String> {
    let mut left: BTreeMap<&str, usize> = BTreeMap::new();
    for l in baseline {
        *left.entry(l.as_str()).or_default() += 1;
    }
    now.iter()
        .filter(|l| match left.get_mut(l.as_str()) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .cloned()
        .collect()
}

/// Whether a failing run with failure lines `now` only repeats what `base` already failed with.
/// A failure with no recognizable lines is old only if the baseline had none either.
pub fn is_old(base: &Baseline, now: &[String]) -> bool {
    if base.code == 0 {
        return false;
    }
    if now.is_empty() {
        return base.lines.is_empty();
    }
    new_lines(&base.lines, now).is_empty()
}
```

  Add `pub mod failures;` to `crates/turbid-core/src/gates/mod.rs` (alphabetical, after `events`).
  Adjust the expected strings in Step 1's tests to what `normalize` defines (a digit run after
  `(`/`:`/space becomes `#`) and keep the assertions' intent.
- [ ] **Step 3:** `nice -n 19 cargo test -p turbid-core gates::failures -j 4` passes; clippy on
  the crate is clean.

### Task 2: the suite baseline in the hook and `turbid gates check`

**Files:**
- Modify: `crates/turbid-cli/src/gates.rs`
- Test: `crates/turbid-cli/tests/gates_hook.rs`

**Depends:** T1

- [ ] **Step 1:** Tests first in `gates_hook.rs`; watch them fail. Extend `Env::fake_tests` so
  that while the file `test_out` (in the temp dir) exists, `faketest` prints it and exits 1
  (before the existing `test_fail` check). New tests:
  - `a_suite_red_before_the_session_passes_with_a_note`: `fake_tests("")`; `test_out` =
    `"FAILED tests/test_a.py::test_old - assert 1\n"`; pre-tool Edit on `app/a.py` (takes the
    baseline); change `app/a.py`; `stop("s1")` does not block, its `systemMessage` contains
    "already failing before this session"; the stop event has `result == "release"` and
    `old_failures == 1`. A second Stop after another change does not repeat the note.
  - `a_new_failure_blocks_and_is_listed_first`: same baseline; then `test_out` also has
    `"FAILED tests/test_a.py::test_new - assert 2\n"`; the Stop blocks and in its reason
    `test_new` comes before `test_old`.
  - `an_old_error_that_moved_does_not_block`: `test_out` = `"app/a.py:4: error: Name x\n"` for
    the baseline, then `"app/a.py:14: error: Name x\n"`; the Stop does not block.
  - `no_suite_baseline_blocks_as_before`: no pre-tool (the session changed files through
    Bash); change `app/a.py`; `test_out` failing; the Stop blocks.
  - `stop_runs_the_tests_once_per_tree`: the baseline runs the test command once more, so its
    counts become 3 and 3 (was 2 and 2). Mark this in the commit message.
- [ ] **Step 2:** In `gates.rs`:
  - `SessionState`: add `pub old_noted: Vec<String>` (suite command templates already noted).
  - `fn suite_file(ctx: &Ctx, tree: &str) -> PathBuf`: `baseline_file`'s directory, file
    `{tree}.suite.json`.
  - `fn suite_templates(ctx: &Ctx) -> Vec<(lang::Lang, String)>`: each detected language's
    `check` then `test` command, unsubstituted, in `suite()`'s order (use the language type
    `lang::detect` returns).
  - `take_baseline`: keep the findings part as is, but do not `return` early when its file
    exists; then, when `suite_file(ctx, &tree)` does not exist, run each template with
    `substitute(&cmd, None, &[])` and `run_cmd(&ctx.repo, &cmd, ctx.left(timeout))`. Skip a
    command whose `code` is `None` or that is `missing()`; record the rest as
    `failures::Baseline { code, lines: failures::lines(&ran.output) }` in a
    `BTreeMap<String, Baseline>` keyed by template; write it with `write_atomic`. A write error
    adds the same kind of note as the findings part.
  - `fn suite_baseline(ctx: &Ctx, tree: &str) -> BTreeMap<String, failures::Baseline>`: read
    and parse the file; empty on any error.
  - `suite()` returns `anyhow::Result<SuiteRun>` with
    `struct SuiteRun { failed: Option<Message>, old: u32 }`, and takes a `baseline_tree:
    Option<&str>`. On `Some(code) if code != 0` (not missing): `now = failures::lines(&ran.output)`;
    if the template is in the baseline and `failures::is_old(entry, &now)`, add `now.len()` to
    `old` and, unless `ctx.state.old_noted` has the template, push the note "turbid gates:
    `<short cmd>` was already failing before this session (<n> failure lines); only new
    failures block" and record the template (outside a session `ctx.state` is fresh, so the
    note shows once per run); then continue. Otherwise block: `see` is the new lines (the
    `failures::new_lines` of the entry's lines, or all of `now` without an entry) joined by
    `\n`, a blank line, then `ran.tail(40)`.
    `suite` needs `&mut Ctx` for `old_noted`; adjust the call.
  - `stop_checks`: the baseline tree is `ctx.state.baseline` (non-empty) in a session, `base`
    outside one. `last_green_tree` is set only when `run.failed.is_none() && run.old == 0`.
    `Outcome` gets `pub old_failures: u32`.
  - `stop()`'s `extra` adds `"old_failures": outcome.old_failures`.
- [ ] **Step 3:** `nice -n 19 cargo test -p turbid-cli --test gates_hook -j 4` passes, and the
  existing gates tests still pass unchanged apart from `stop_runs_the_tests_once_per_tree`.

### Task 3: docs, version, release

**Files:**
- Modify: `docs/gates.md`
- Modify: `docs/gates.pt-BR.md`
- Modify: `Cargo.toml`
- Modify: `Cargo.lock`

**Depends:** T2

- [ ] **Step 1:** `docs/gates.md`, section "The ratchet" (and the same in `gates.pt-BR.md`): add
  a paragraph. "The check and test commands have a baseline too. Before the first edit, they
  run on the untouched tree and their failure lines are recorded (pytest `FAILED`/`ERROR`,
  `file:line: error`, cargo failures, otherwise lines with error or FAIL). Line numbers,
  durations and addresses are ignored. At the Stop, a command that fails only with lines it
  already had passes with a note. A new line blocks and is listed first. Without a baseline (it
  timed out, or the session edited only through Bash), a failure blocks as before." Also
  mention `old_failures` in the events section, if events are described there.
- [ ] **Step 2:** Bump the workspace version to `0.4.1` (`Cargo.toml`, then
  `cargo update -p turbid-cli --precise 0.4.1` style or a plain `cargo check` to refresh
  `Cargo.lock`).
- [ ] **Step 3:** Run `nice -n 19 scripts/ci-local.sh` once and read its result. Then commit,
  push the branch, open the PR, wait for `gh pr checks` to be green, squash-merge, and confirm
  the release workflow published GitHub release v0.4.1 and npm `latest` = 0.4.1.

### Task 4: rerun the gates pilot arms

**Depends:** T3

- [ ] **Step 1:** Download the v0.4.1 release binary to `~/.cache/turbid-0.4.1/turbid`, verify
  its sha256 and `--version`, and point harness-eval's `TURBID_BIN` at it (a harness-eval
  commit).
- [ ] **Step 2:** Archive the pilot's `opus-gates` and `q30-gates` attempt-1 rows (0.4.0) in
  `runs/pilot-gates-0.4.0.jsonl` and rerun them through `run_cell` (attempt 1, both families).
- [ ] **Step 3:** Check that the Stop events show `old_failures` where the repo was red before,
  and no forced release caused by old failures; show the user the new pilot table and the
  projection before the full run.
