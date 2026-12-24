# Turbid Navigate: tests and token benchmark

All of these need Chrome (`CHROME_PATH` overrides where) and, except the first two, a build:
`cargo build -p turbid-cli`.

| Command | What it does |
| --- | --- |
| `node --test assets/navigate-extension/tests/*.test.mjs` | Snapshot and approval rules |
| `node bench/navigate/probe.mjs [url...]` | Outline size and self-made changes on public pages |
| `node bench/navigate/e2e.mjs` | Every rule through the whole chain, in a throwaway Chrome |
| `node bench/navigate/run.mjs` | Tokens against Claude in Chrome; spends real usage |

## The benchmark

The same six tasks on local fixture pages, with the same model, prompt and system prompt, through
`claude -p`. A task counts as done when the fixture site saw the right action or the answer holds
the right value. The total adds uncached input, cache writes, cache reads and output over all
turns, tool schemas included.

The goal is at most 50% of Claude in Chrome's total, with no fewer tasks done.

The Claude in Chrome side acts in the Chrome that has that extension, not in a throwaway one, and
opens tabs there. With more than one such browser connected it stops to ask which to use.

What it does not show: fixture pages are smaller and simpler than most sites, approvals are
answered at once by the script, and one model is measured at a time.

## Results

None yet: the Claude in Chrome side has not been run. Until it has, the goal is not shown to be
met.
