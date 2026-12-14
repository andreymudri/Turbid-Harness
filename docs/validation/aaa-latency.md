# Turbid chat: key latency on wide terminals, validation

Date: 2026-12-14. Branch `claude/project-thread-g71y72`. Closes the last open target of the AAA
re-audit ([aaa-fixes.md](aaa-fixes.md)): key to frame at 320x90 while Claude streams, where 2 of
10 trials went over 16 ms (17.5 and 18.4 ms).

## Cause

Every new text delta changed the streaming answer's version, and that threw away its cached
layout. So each frame parsed and wrapped the whole answer again, and the cost grew with the
answer. Before the fix, measured in process at 320x90, `Transcript::visible` cost 0.3 ms per
frame at 100,000 characters and 13 ms at 1,000,000. A key that arrived during such a frame
waited for it.

One correction to the earlier numbers: the Python probe used for the audit
(`/tmp/audit/probe/drive.py`) appended output to an immutable `bytes` object. That copying also
grew with the session, so the probe overstated the late-stream latency (138 ms p99). The Rust PTY
test below does not have this problem, and it showed the real cost: p99 35 ms deep into a long
answer.

## Fix

- `markdown::render_stream` lays out a growing text in pieces. It keeps the lines of top-level
  blocks that have closed, meaning the parser started another block after them on a complete
  line. Only the text after them is laid out again on each frame. A table or a line starting
  with `|` also waits for the line after it.
- Link reference definitions (`[1]: url`) in kept text are carried over, and they resolve the
  references after the cut. A definition that arrives later for a reference in a kept block
  restarts the layout, once. A cut waits until every definition is complete, and it has to come
  right after a blank line. A label defined on both sides of a cut, or references that could
  reach pulldown-cmark's expansion limit, switch that answer to the old full layout.
- `block_lines` reuses the rail-prefixed lines it kept from the previous frame.
  `Transcript::visible` copies only the lines in view.

Invariant: every frame is identical to laying out the same text from scratch. Width changes,
scrolling, selection and the end of the stream are included.

## Proof

| What | How |
|---|---|
| Same lines as a full layout, at every prefix | `markdown::tests::a_growing_text_lays_out_as_if_whole` (proptest; 600 cases in CI, 30,000 run 5 times here), plus `transcript::tests::a_streaming_answer_draws_as_if_drawn_once` (resizes and scrolls) |
| Edge cases found by the gate | `a_line_still_arriving_is_not_cut_off`, `a_table_waits_for_its_delimiter_row`, `a_late_reference_definition_reaches_kept_blocks`, `definitions_keep_the_cache_on`, `references_stop_where_the_whole_text_stops_them`, `a_text_that_changed_starts_over`, `the_cursor_does_not_stay_behind_on_a_kept_line`, `a_long_answer_alone_hides_its_top`, `a_selected_block_is_highlighted`, `a_finished_answer_lets_the_stream_copy_go` |
| Speed | New PTY target `typing_stays_fast_deep_into_a_long_answer_on_a_wide_terminal`: 320x90, about 160,000 characters in before the first of 200 samples. The answer has headings, lists, tables, code fences (one with a TypeScript index signature), a footnote and a key list. Run by `chat-gates`. |

Mutation proof: each guard was reverted, and its test went red. The PTY test goes red with the
fix reverted (p99 35, 48 and 54 ms in three runs) and with the old textual definition check
(32 ms).

## Phase gate

Four lenses ran in parallel: correctness, security/privacy, cross-platform/performance and test
quality. Then four independent refutation rounds checked the fixes. No high findings.

- Medium, fixed: a definition the textual check missed (in a list or quote, a label over two
  lines, after a lone CR) left kept links unresolved. A TypeScript index signature inside a code
  fence switched the cache off (p99 50 ms). A footnote or a key list near the top of an answer
  switched it off too (p99 30 to 46 ms). A selected block lost its highlight on the new short
  path.
- Low, fixed: a half-arrived `|-` row split the paragraph above it, and so did a `|` row ending
  in a backslash. With very long reference URLs, a reference could show as a link where the full
  layout leaves it as literal text. Untested branches got tests: the fingerprint, the char
  boundary and the stream copy.
- Security lens: nothing found. No cache is shared between blocks, sessions or routes, and the
  worst-case cost is no higher than before.

## Re-audit (10 trials a condition, worst trial decides)

Conditions: Xeon 2.30 GHz, 4 vCPU, 15.7 GB, kernel 6.18.44, rustc 1.97.1, release build. Quiet,
then with 2 of 4 vCPUs busy.

Commit 3153eb3. p99 key to frame in ms: median of the 10 trials, then the worst trial.

| Measure | Quiet | 2 of 4 vCPUs busy | Target |
|---|---|---|---|
| PTY test, about 160k characters into a long markdown answer | 3.9 / 4.8 | 4.7 / 6.7 | < 16 |
| Probe (fixed driver), 40 keys into one 600k-character paragraph | 7.0 / 8.0 | 6.9 / 14.7 | < 16 |
| Trials over target | 0 of 20 | 0 of 20 | 0 |

Before the fix, on the same PTY test: p99 35, 48 and 54 ms.

Result: target met. The score goes from 17/18 to 18/18.

## Limits

- An answer that is one huge open block gets no benefit: one paragraph, list, quote or code fence
  of more than about 150,000 characters. It costs what it cost before. On the fixed probe, a single
  paragraph stayed under 16 ms up to about 150,000 characters at 320x90.
- With link reference definitions present, an answer with very many `]` falls back to the full
  layout. The cutoff is when the count of `]` times the longest definition reaches 100,000: for a
  30-byte footnote, about 3,300 `]`.
- A resize lays out the answer again, which is no worse than before.
- Lone-CR line endings never cut, so they cost what they did before.
- Thinking text with Ctrl+O on, and a subagent's text inside a tool, still lay out all of their
  text when it changes. Both are unchanged.
- Measured on Linux only. CI runs `chat-gates` on ubuntu-latest.
