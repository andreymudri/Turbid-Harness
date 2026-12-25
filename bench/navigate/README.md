# Turbid Navigate: tests and token benchmark

All of these need Chrome (`CHROME_PATH` overrides where) and, except the first two, a build:
`cargo build -p turbid-cli`.

| Command | What it does |
| --- | --- |
| `node --test assets/navigate-extension/tests/*.test.mjs` | Snapshot and approval rules |
| `node bench/navigate/probe.mjs [url...]` | Outline size and self-made changes on public pages |
| `node bench/navigate/e2e.mjs` | Every rule through the whole chain, in a throwaway Chrome |
| `node bench/navigate/run.mjs` | Tokens against Claude in Chrome; spends real usage |
| `node bench/navigate/run.mjs --sides turbid,auto` | The same tasks with auto mode off and on; spends real usage |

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

2026-12-24, model alias `sonnet`, 5 runs per task and side, `results-2026-12-24.json`. Both sides did 30 of 30
tasks. Turbid used 339,562 tokens and Claude in Chrome 2,130,424: **15.9%**, so
the goal is met on these tasks.

| Task | Turbid, median (range) | Claude in Chrome, median (range) | Ratio of medians |
| --- | --- | --- | --- |
| article | 8,514 (8,514–8,514) | 64,939 (64,489–66,229) | 13% |
| shop | 18,393 (18,118–18,409) | 62,237 (62,108–74,137) | 30% |
| form | 10,603 (10,544–10,630) | 81,265 (51,328–84,685) | 13% |
| table | 9,165 (9,165–9,168) | 67,617 (67,470–69,201) | 14% |
| dialog | 10,417 (10,416–10,424) | 80,418 (77,553–80,568) | 13% |
| live | 10,272 (10,120–13,441) | 73,362 (73,135–82,116) | 14% |

Claude in Chrome often spent turns closing its tab, which Turbid does not do. Leaving out every
turn that loaded or called the closing tool, even when it did other work too, the ratio is
21.3%.

In that run 11 of the 30 Claude in Chrome sessions left their tab open. The script now asks each
session to close its tabs after the measured answer, outside the count.
