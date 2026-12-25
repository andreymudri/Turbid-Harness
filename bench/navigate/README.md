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

Tasks on local fixture pages and on public sites, in groups (`--tasks` takes tasks or groups), with the same model, prompt and system prompt, through
`claude -p`. A task counts as done when the fixture site saw the right action or the answer holds
the right value. The total adds uncached input, cache writes, cache reads and output over all
turns, tool schemas included.

The goal is at most 50% of Claude in Chrome's total in each group, with no fewer tasks done.

The `real` group uses Wikipedia, GitHub, Hacker News, MDN and three sites made for practice, without
a login. The dates, the release and the stories are asked of each site when a run is judged, so
those answers cannot come from the model's memory.

The Claude in Chrome side acts in the Chrome that has that extension, not in a throwaway one, and
opens tabs there. With more than one such browser connected it stops to ask which to use.

What it does not show: sites behind a login, approvals being waited for (the script answers them at
once), and other models: one is measured at a time.

## Results

### 0.8.0

2026-12-25, model alias `sonnet`, 5 runs per task and side, `results-2026-12-25.json` and
`results-2026-12-25-real.json`. The goal is met in every group.

| Group | Turbid, tokens (done) | Claude in Chrome, tokens (done) | Ratio |
| --- | --- | --- | --- |
| mouse | 137,463 (10/10) | 670,301 (9/10) | 20.5% |
| files | 110,333 (10/10) | 820,214 (10/10) | 13.5% |
| dev | 155,083 (15/15) | 911,055 (15/15) | 17.0% |
| record | 154,670 (5/5) | 881,915 (3/5) | 17.5% |
| frames | 105,033 (10/10) | 704,609 (10/10) | 14.9% |
| pages | 349,241 (30/30) | 2,137,041 (30/30) | 16.3% |
| real | 610,307 (45/45) | 2,508,872 (45/45) | 24.3% |

The three tasks that Claude in Chrome did not finish were one `board`, where the card did not move,
and two `record`, where the GIF was not attached. Its `attach` runs had the Read tool as well, since
without it the upload was refused; that adds its schema to those runs.

The `pages` tasks are those of 0.7.0. They cost Turbid 349,241 tokens now and 339,562 then,
+2.9%, because the tool's description grew by a line.

| Task | Turbid, median (range) | Claude in Chrome, median (range) | Ratio of medians |
| --- | --- | --- | --- |
| menu | 17,002 (13,670–17,026) | 60,158 (57,266–87,987) | 28% |
| board | 10,783 (10,764–12,507) | 66,600 (45,134–104,165) | 16% |
| attach | 10,702 (10,697–10,705) | 83,308 (83,093–83,637) | 13% |
| picture | 11,548 (11,032–11,597) | 78,117 (78,038–90,635) | 15% |
| error | 10,524 (7,527–10,618) | 65,980 (65,000–71,013) | 16% |
| request | 10,596 (10,583–10,875) | 64,880 (64,826–83,029) | 16% |
| script | 10,421 (10,418–10,426) | 49,105 (41,857–52,057) | 21% |
| record | 30,409 (30,317–32,606) | 149,902 (101,151–287,126) | 20% |
| carrier | 10,797 (7,617–11,179) | 57,678 (57,652–57,837) | 19% |
| deliver | 10,793 (10,762–10,868) | 76,745 (66,673–105,477) | 14% |
| article | 8,594 (8,593–8,700) | 64,494 (64,390–66,201) | 13% |
| shop | 18,520 (18,349–18,608) | 61,961 (60,620–64,242) | 30% |
| form | 10,679 (10,609–14,114) | 82,040 (64,537–84,738) | 13% |
| table | 9,248 (9,246–9,250) | 67,689 (67,498–67,767) | 14% |
| dialog | 10,528 (10,476–10,530) | 77,575 (77,270–80,804) | 14% |
| live | 10,394 (10,244–13,499) | 85,769 (59,813–85,948) | 12% |
| wikipedia | 9,549 (9,537–9,550) | 39,317 (38,540–41,545) | 24% |
| search | 9,443 (9,442–9,456) | 45,527 (43,202–64,970) | 21% |
| github | 16,392 (16,203–22,018) | 68,376 (54,180–68,479) | 24% |
| news | 20,737 (20,431–20,805) | 67,966 (46,325–88,958) | 31% |
| mdn | 9,392 (9,388–9,398) | 39,042 (30,822–51,362) | 24% |
| books | 18,522 (18,189–18,545) | 101,060 (60,798–112,651) | 18% |
| hovers | 15,175 (15,160–15,566) | 65,985 (41,742–78,497) | 23% |
| jserror | 10,361 (10,354–10,438) | 30,644 (30,630–50,484) | 34% |
| webform | 11,011 (11,010–11,035) | 46,669 (46,277–47,170) | 24% |

### 0.7.0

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
