# Eval: do the quality gates help, per model?

Date: 2026-12-16. Status: design approved, for review (spec B of two; spec A is
`2026-12-16-quality-gates-design.md`, shipped in Turbid 0.4.0).

## Goal

Measure, per model, whether `turbid run --gates` makes Claude Code's work on real feature tasks
better or worse than the same run without gates, and decide from the numbers whether gates turn on
by default for that model.

The decision rule (from spec A): gates are recommended for a model when, against its no-gates arm
on the same tasks,

- the share of fail-to-pass (F2P) tests passed does not drop,
- regressions (pass-to-pass tests that now fail) do not rise,
- diff lines do not rise, and
- cost and wall time rise by at most 25%.

Turning gates on by default is a separate Turbid change, made after the report.

## What changed since spec A

Spec A recorded the eval as living in `~/Work/projetos/harness-eval`. That repo no longer exists:
it was lost with the disk on 2026-11-06 and had never been pushed (vault:
`02-wiki/claude-code/harness-eval-se-perdeu-com-o-disco-em-2026-11-06-e-nunca-foi-enviado.md`).
The runner is rebuilt from scratch. Spec A's deferred item (which larger coder model) is resolved
below: the NVIDIA driver answers, and the card is an RTX 2060 SUPER with 8 GB.

## Decisions

| Decision | Choice |
| --- | --- |
| Where | A new repo, `~/Projects/harness-eval` (Python 3.12, uv), with a private GitHub remote pushed the day it is created |
| Benchmark | FeatureBench (`featurebench` on PyPI, dataset v1.1), fast split (100 tasks, no GPU needed, so the GPU stays free for Ollama) |
| Tasks | 25 from the fast split, picked with a fixed seed and spread across repos; the first 3 are the pilot |
| How a run works | A FeatureBench agent, `turbid_claude_code`, modelled on FeatureBench's `claude_code` agent: Claude Code runs inside the task's container, started through `turbid run` |
| Arms | Opus 5.5, `richardyoung/qwen3-8b-abliterated:Q4_K_M` and `qwen3-coder:30b` (Qwen3-Coder-30B-A3B, Q4), each without and with `--gates`: 6 arms |
| Same image for both arms | Every arm installs Claude Code, the static `turbid` 0.4.0 binary, `ruff`, `vulture` and `jscpd`; only `--gates` (and the model) differs |
| Task file | None: the scope gate and the diff budget stay off; the patterns, tests, lint ratchet, rule-config guard and reviewer run. A task file from the gold patch would leak which files to touch |
| Reviewer | Each arm reviews with its own model: `gates.reviewer = "claude"` for Opus (its cost counts in the arm), `"local"` for the local models |
| Acceptance | Primary: the share of F2P tests passed (continuous, as the FeatureBench leaderboard ranks). The resolved count (all F2P tests pass) is reported beside it |
| Run cap | 60 minutes of wall time per run (one task, one arm). A run that hits it gets its patch so far scored and is marked `timed_out` |
| Order | One run at a time, under `nice -n 19` (the machine is a desktop). Local runs are grouped by model, so Ollama does not swap models between runs |
| Pilot | 3 tasks × 6 arms. From it, the projected cost of the full run; the full run goes ahead only if the projection fits US$100 |
| Local stop rule | A local model whose two arms both pass 0% of F2P tests on the pilot stops after the pilot (no signal to compare) |
| Full run | 25 tasks for every remaining arm |
| Repeats | Two more runs (each arm) for a task where a model's two arms disagree: a different resolved result, or F2P passed differing by 20 points or more |
| Budget | US$100 of real API spend, counted from Claude Code's `total_cost_usd` (subagents included); the runner refuses a run that would pass the cap at the arm's mean cost so far |
| Opus credentials | An Anthropic API key, real billing. It lives in one owner-only file outside every repo, `~/.config/harness-eval/anthropic.key`, and is passed only into the containers' environment, never into a repo, a log or a result; the file is deleted and the key revoked after the eval |

## Measured on this machine (2026-12-16)

Ollama 0.40.19 on the RTX 2060 SUPER (8 GB), flash attention and a q4_0 KV cache, 40,960-token
context, a 1,169-token prompt and 300 generated tokens:

| Model | Load | Prompt | Generation |
| --- | --- | --- | --- |
| qwen3-8b-abliterated Q4_K_M | (already loaded) | 1,112 tok/s | 35.0 tok/s |
| qwen3-coder:30b (A3B, Q4) | 12.1 s | 147 tok/s | 24.5 tok/s |

Claude Code's system prompt alone is tens of thousands of tokens, so local runs are expected to
take 20 to 90 minutes each; the 60-minute cap will cut some 30B runs. Worst case for all local
arms, in series: about 4 days of machine time.

## Architecture (in `harness-eval`)

- `harness_eval/agent.py`: `TurbidClaudeCodeAgent`, a FeatureBench `BaseAgent`.
  - Install script: Claude Code at a pinned version through FeatureBench's npm path; the musl
    `turbid` binary copied to `/usr/local/bin`; `pip install ruff vulture`; `npm i -g jscpd`.
  - A Turbid config in the container (`TURBID_HOME=/turbid`): for local arms, one Ollama backend
    at the host gateway with the arm's model; `[gates] reviewer` per arm; everything else default.
  - Run: `turbid run [--local] [--gates] -- -p <task> --verbose --output-format stream-json`
    with FeatureBench's allowed tools, teed to `/agent-logs/`.
  - After the run: the stream, and `/turbid/data/gates/events.jsonl`, copied out.
- `harness_eval/arms.py`: the six arms (name, model, route, gates, reviewer).
- `harness_eval/tasks.py`: the seeded pick of 25 fast-split tasks, spread across repos.
- `harness_eval/ledger.py`: the cost ledger and the US$100 cap.
- `harness_eval/run.py`: the phases (smoke, pilot, projection, local stop rule, full, repeats),
  one run at a time, the 60-minute cap, resumable (a finished run is never redone).
- `harness_eval/score.py`: `fb eval` on the patches, then per run: F2P passed/total, resolved,
  regressions, diff lines (the patch, `.turbid/` excluded), wall time, cost, gate blocks and
  forced releases, how Claude Code ended.
- `harness_eval/report.py`: per-arm aggregates, the disagreement list, the decision per model,
  written to `docs/results/<date>-gates.md`.

## Failure handling

- An infrastructure error (an image or install that fails, Ollama unreachable, the API failing
  after Claude Code's own retries) gets one rerun; if it fails again, the task is left out for
  **both** arms of that model, so every comparison stays paired.
- An out-of-memory kill in the container counts as an infrastructure error only when Claude Code
  itself did not finish (`terminal_reason` other than `completed`): a test killed inside a run
  is the agent's problem, not the runner's.
- A run that hits the 60-minute cap is scored as it stands and marked `timed_out`; it is not an
  infrastructure error.
- Cost comes from `total_cost_usd`, never recomputed from `usage`, which leaves out subagents
  (vault: `02-wiki/claude-code/custo-do-claude-p-com-subagentes-vem-do-total-cost-usd-nao-do-usage.md`).

## Testing

- Unit tests: the seeded task pick, the ledger and cap, cost parsing from a recorded stream,
  diff-line counting, the disagreement check, the decision rule, and the local stop rule.
- A smoke run before the pilot: one task, the qwen3-8b arm without gates, end to end (install,
  run, copy-out, `fb eval`, one result row).
- A one-request check that the API key works, before the first Opus run.

## Out of scope

- Turning gates on by default (a Turbid change after the report).
- Tasks outside FeatureBench's fast split.
- The scope gate and diff budget (no task file; see Decisions).
- Comparing with the lost November numbers: different plans and versions, not comparable.

## Deferred

- None.
