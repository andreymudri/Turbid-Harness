# Gates: a baseline for the suite (Turbid 0.4.1)

## Problem

The gates eval pilot (harness-eval, FeatureBench fast split, Opus 5.5) ran three tasks with
`turbid run --gates`. In all three the Stop gate blocked three times on a check that was red
before the agent changed anything, then released by force:

| Task | Command | Red before the session because |
|---|---|---|
| astropy | `pytest -q` | FeatureBench lv1 strips code from 11 files |
| sphinx | `npm test --silent` | `jasmine-browser-runner` is not installed and npm is unreachable |
| mlflow | `mypy .` | "Duplicate module named conftest" in the repo's mypy setup |

The model rightly refused to fix unrelated code. The gate never judged its work. Real repos have
red checks too. Lint, dead code and duplication already compare against a baseline taken at the
first edit (`take_baseline`, `crates/turbid-cli/src/gates.rs:807`). The check and test commands
in `suite()` (`gates.rs:1160`) do not: any non-zero exit blocks.

## Decisions

| # | Decision | Chosen |
|---|---|---|
| 1 | What counts as an old failure | The failure lines a command printed on the untouched tree, not the whole command |
| 2 | When the suite baseline runs | With the findings baseline, in PreTool before the session's first edit, cached per tree |
| 3 | No baseline (timed out, unreadable tree) | A failing command blocks, as in 0.4.0 |
| 4 | Line numbers that move | Normalized away before comparing; lines compared as a multiset |
| 5 | Output no tool pattern recognizes | Lines containing `error`, `Error`, `ERROR`, `FAIL` or `panicked` |
| 6 | What the model sees when only old failures remain | One note per command per session |
| 7 | A failing command with no failure lines at all | Old only if the baseline also failed with no failure lines |
| 8 | A command that times out at Stop | Blocks, as in 0.4.0 |
| 9 | `turbid gates check` outside a session | Uses a cached baseline of the base tree when one exists, like findings |

## Design

### Failure lines: `turbid-core::gates::failures`

A pure module:

- `lines(output: &str) -> Vec<String>`: the normalized failure lines of a command's output.
  Each extractor is tried in order. The first that matches anything wins:
  - pytest: lines starting `FAILED ` or `ERROR `.
  - mypy and pyright: `path:line[:col]: error: …` and `path:line:col - error: …`.
  - cargo: `test … ... FAILED`, `error[E…]: …` and `error: …`.
  - Generic: any line containing `error`, `Error`, `ERROR`, `FAIL` or `panicked`.
- `normalize(line)`: drops `:line[:col]` after a path, runs of digits, durations (`0.12s`,
  `3 ms`) and hex addresses (`0x7f…`), and collapses whitespace. `a.py:40: error: X` and
  `a.py:50: error: X` normalize to the same line.
- `new_lines(baseline: &[String], now: &[String]) -> Vec<String>`: the lines of `now` not
  covered by `baseline`, counted as a multiset. A second copy of an old error is new.

### The baseline

`take_baseline` also runs each detected language's check and test commands on the untouched
tree, after the findings commands and within the same deadline (`ctx.left`). It stores
`{command: {code, lines}}` next to the findings counts in the baseline file of that tree. The
file gets a version field, and an older file without the suite part is treated as having no
suite baseline. A command that times out, or cannot run (`missing()`), gets no entry.

### At Stop

`suite()` handles a command that exits non-zero like this:

- If the baseline has an entry for this exact command string with a non-zero code, and
  `new_lines(entry.lines, lines(output))` is empty, the command does not block. Decision 7
  applies: when `lines(output)` is empty, the command passes only if `entry.lines` is empty too.
  The first time per session for that command, the note reads: "turbid gates: `pytest -q` was
  already failing before this session (N failure lines); only new failures block".
- Otherwise it blocks. The message's `see` lists the new lines first, then the tail as today.
- If there is no entry (no baseline, a timeout, or a command added since), it blocks as today.

A timeout blocks as today. `last_green_tree` is set only when no command failed at all. A Stop
that passes on old failures does not count as green, so the next Stop on an unchanged tree runs
the suite again. This matches 0.4.0 for red repos.

### Events

A check that passes on old failures records `result: "pass"` with `old_failures: N`. So
`turbid gates report` and the eval can tell it apart from a green suite.

## Testing

- Unit tests in `failures`: each extractor on real output samples (pytest summary, mypy,
  pyright, cargo test and `cargo check`, npm `Cannot find module`), normalization with moved
  line numbers and durations, and the multiset in `new_lines`.
- Hook tests in `crates/turbid-cli/tests/gates_hook.rs`, with a configured fake test command:
  - a repo whose test command fails before the session: the Stop passes with the note;
  - the session adds a new failing line: the Stop blocks and names that line first;
  - an old error moved down by an edit: the Stop passes;
  - no suite baseline (the baseline run timed out): the Stop blocks.
- Then the eval: rerun the gates arms of the pilot with 0.4.1.

## Out of scope

- Re-running single failing tests: a per-runner feature, not needed to stop false blocks.
- Running the baseline lazily on a temporary copy of the base tree: editable installs can import
  the real tree, so the result could be wrong.
- Changing the findings ratchet: it already has a baseline.
