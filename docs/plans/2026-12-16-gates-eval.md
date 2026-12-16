# Plan: the quality-gates eval (spec B)

Spec: `docs/specs/2026-12-16-gates-eval-design.md`. Every `Files:` path below is relative to the new
repo `~/Projects/harness-eval`, not to Turbid-Harness.

## Statement

"do the eval" — run spec B: measure, per model (Opus 5.5, qwen3-8b, Qwen3-Coder-30B-A3B), whether
`turbid run --gates` helps or hurts Claude Code on 25 FeatureBench fast-split tasks against the same
run without gates, with a 3-task pilot, a US$100 cap on API spend, a 60-minute cap per run, and a
report that applies spec A's decision rule per model.

## Acceptance

- A1: `~/Projects/harness-eval` exists with a private GitHub remote, pushed the day it is created
  and after every phase.
- A2: Every run executes Claude Code inside the task's FeatureBench container through
  `turbid run [--local] [--gates]`, with the same installs in every arm.
- A3: The API key never appears in a repo, a log, a result file or a command line; it is read from
  `~/.config/harness-eval/anthropic.key` (mode 600) and copied into the container as a file.
- A4: The pilot (3 tasks × 6 arms) runs, and its cost projection and local stop rule are applied
  as the spec says.
- A5: The full run covers 25 tasks for every arm the pilot kept, with repeats for disagreeing
  tasks, never passing US$100 of `total_cost_usd` (each Opus run gets the budget left as Claude
  Code's `--max-budget-usd`, so it can overshoot only by the request in flight when the limit
  hits), one run at a time, each capped at 60 minutes.
- A6: `docs/results/2026-12-16-gates.md` in harness-eval gives, per arm, F2P passed, resolved,
  regressions, diff lines, cost and time, and per model the decision from spec A's rule.
- A7: The key file is deleted at the end, and the user is reminded to revoke the key.

## Destination

A results report that says, per model, whether gates should turn on by default, backed by paired
runs on the same tasks.

## Out of Scope

- Changing Turbid's defaults — the destination is the evidence for that decision, and the change
  itself is a Turbid release made after the user reads the report.
- Tasks outside FeatureBench's fast split — the spec chose the fast split so the GPU stays free for
  Ollama; other splits change the task mix and need a GPU.
- The scope gate and diff budget — they need a task file, and the only source for one here is the
  gold patch, which would leak the answer to the gates arms.

## Global Constraints

- Python 3.12, managed with uv; `featurebench` pinned to git commit
  `08b25d95421f65d4600d387c5cf74e5bb3756a20`; dataset `LiberCoders/FeatureBench` revision `v1.1`,
  split `fast`.
- Turbid: the v0.4.0 release binary at `~/.cache/turbid-0.4.0/turbid` (static-pie, sha256 checked).
- Claude Code `2.1.346` in every container.
- Models: `claude-opus-5-5`; `richardyoung/qwen3-8b-abliterated:Q4_K_M`; `qwen3-coder:30b`.
- Seed `20261216`; 25 tasks; the first 3 are the pilot.
- One run at a time, under `nice -n 19`; `fb infer --n-concurrent 1 --timeout 3600 --force-timeout`.
- Cost only from the stream's `result.total_cost_usd`; cap US$100.
- The key file is never read into a variable that is logged, printed or written elsewhere.
- Tests: `uv run pytest -q`; lint: `uv run ruff check`.
- Commits end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

### Task 1: repo, dependencies and remote

**Files:**
- Create: `pyproject.toml`
- Create: `.gitignore`
- Create: `README.md`
- Create: `harness_eval/__init__.py`
- Create: `tests/__init__.py`

- [ ] **Step 1:** `mkdir ~/Projects/harness-eval && cd ~/Projects/harness-eval && git init -b main`.
- [ ] **Step 2:** `pyproject.toml`:

```toml
[project]
name = "harness-eval"
version = "0.1.0"
requires-python = ">=3.12"
dependencies = [
  "featurebench @ git+https://github.com/LiberCoders/FeatureBench@08b25d95421f65d4600d387c5cf74e5bb3756a20",
  "datasets>=3",
]

[dependency-groups]
dev = ["pytest>=8", "ruff>=0.8"]

[tool.ruff]
target-version = "py312"
line-length = 100

[tool.pytest.ini_options]
testpaths = ["tests"]
```

- [ ] **Step 3:** `.gitignore`: `runs/`, `.venv/`, `__pycache__/`, `*.key`, `.env`.
- [ ] **Step 4:** `README.md`: what the eval measures, a link to Turbid-Harness's spec B, how to
  run (`uv run python -m harness_eval.run <phase>`), and that the key lives only in
  `~/.config/harness-eval/anthropic.key`.
- [ ] **Step 5:** `uv sync`; `uv run python -c "import featurebench, datasets"`.
- [ ] **Step 6:** `gh repo create andreymudri/harness-eval --private --source . --remote origin`;
  commit; `git push -u origin main`.

### Task 2: arms and the seeded task pick

**Files:**
- Create: `harness_eval/arms.py`
- Create: `harness_eval/tasks.py`
- Test: `tests/test_arms_tasks.py`

**Depends:** T1

- [ ] **Step 1:** Print the fast split's columns and three rows (instance_id, repo field if any) to
  confirm which field names the repo:
  `uv run python -c "from datasets import load_dataset as l; d=l('LiberCoders/FeatureBench', split='fast', revision='v1.1'); print(d.column_names, len(d)); print([r['instance_id'] for r in d.select(range(3))])"`.
- [ ] **Step 2:** Tests first (`tests/test_arms_tasks.py`):

```python
from harness_eval.arms import ARMS, by_name
from harness_eval.tasks import pick


def test_six_arms_in_pairs():
    assert [a.name for a in ARMS] == [
        "opus-off", "opus-gates", "q8-off", "q8-gates", "q30-off", "q30-gates"]
    assert by_name("opus-gates").reviewer == "claude"
    assert by_name("q30-gates").reviewer == "local" and by_name("q30-gates").local
    assert by_name("q8-off").family == "q8" and not by_name("q8-off").gates


def test_pick_is_seeded_and_spread_across_repos():
    rows = [(f"r{r}.t{t}", f"r{r}") for r in range(5) for t in range(10)]
    a, b = pick(rows, 25, 20261216), pick(rows, 25, 20261216)
    assert a == b and len(set(a)) == 25
    first5 = {i.split(".")[0] for i in a[:5]}
    assert len(first5) == 5, "the first round takes one task per repo"
    assert pick(rows, 25, 1) != a
```

- [ ] **Step 3:** `harness_eval/arms.py`:

```python
"""The six arms: three models, each without and with `turbid run --gates`."""

from dataclasses import dataclass

MODELS = {
    "opus": ("claude-opus-5-5", False),
    "q8": ("richardyoung/qwen3-8b-abliterated:Q4_K_M", True),
    "q30": ("qwen3-coder:30b", True),
}


@dataclass(frozen=True)
class Arm:
    name: str
    model: str
    local: bool
    gates: bool

    @property
    def family(self) -> str:
        return self.name.rsplit("-", 1)[0]

    @property
    def reviewer(self) -> str:
        return "local" if self.local else "claude"


ARMS = [
    Arm(f"{fam}-{mode}", model, local, mode == "gates")
    for fam, (model, local) in MODELS.items()
    for mode in ("off", "gates")
]


def by_name(name: str) -> Arm:
    return next(a for a in ARMS if a.name == name)
```

- [ ] **Step 4:** `harness_eval/tasks.py`:

```python
"""The seeded pick of fast-split tasks, one repo at a time."""

import random
from collections import defaultdict

DATASET = "LiberCoders/FeatureBench"
REVISION = "v1.1"
SEED = 20261216
N_TASKS = 25
N_PILOT = 3


def pick(rows: list[tuple[str, str]], n: int, seed: int) -> list[str]:
    """`rows` are (instance_id, repo). Repos in a seeded order, one task each per round."""
    rng = random.Random(seed)
    by_repo: dict[str, list[str]] = defaultdict(list)
    for iid, repo in sorted(rows):
        by_repo[repo].append(iid)
    repos = sorted(by_repo)
    rng.shuffle(repos)
    for r in repos:
        rng.shuffle(by_repo[r])
    out: list[str] = []
    while len(out) < n and any(by_repo.values()):
        for r in repos:
            if by_repo[r] and len(out) < n:
                out.append(by_repo[r].pop())
    return out


def fast_rows() -> list[tuple[str, str]]:
    from datasets import load_dataset

    d = load_dataset(DATASET, split="fast", revision=REVISION)
    # `repo` when the dataset has it (Step 1 checks), else the id's prefix.
    return [(r["instance_id"], r.get("repo") or r["instance_id"].split(".")[0]) for r in d]


def chosen() -> list[str]:
    return pick(fast_rows(), N_TASKS, SEED)
```

  If Step 1 shows the repo lives in another column, use that column's name instead of `repo`.
- [ ] **Step 5:** `uv run pytest -q tests/test_arms_tasks.py` passes; commit; push.

### Task 3: the FeatureBench agent that runs `turbid run`

**Files:**
- Create: `harness_eval/agent.py`
- Create: `harness_eval/fb_infer.py`
- Test: `tests/test_agent.py`

**Depends:** T2

- [ ] **Step 1:** Tests first (`tests/test_agent.py`):

```python
import shlex

from harness_eval.agent import run_command, turbid_config
from harness_eval.arms import by_name


def test_opus_arm_reads_the_key_from_a_file_and_sets_the_model():
    cmd = run_command(by_name("opus-gates"), "Add a feature", budget=12.5)
    assert 'ANTHROPIC_API_KEY="$(cat /installed-agent/anthropic.key)"' in cmd
    assert "--max-budget-usd 12.50" in cmd
    assert "turbid run --gates --" in cmd and "--model claude-opus-5-5" in cmd
    assert "sk-ant" not in cmd
    assert "set -o pipefail" in cmd and "/agent-logs/claude_code_stream_output.jsonl" in cmd


def test_local_arm_has_no_key_and_runs_local():
    cmd = run_command(by_name("q8-off"), "x")
    assert "anthropic.key" not in cmd and "turbid run --local --" in cmd
    assert "--gates" not in cmd and "--model" not in cmd and "--max-budget-usd" not in cmd


def test_instruction_is_one_quoted_argument():
    cmd = run_command(by_name("q8-off"), "it's a \"quote\"; rm -rf /")
    assert shlex.quote("it's a \"quote\"; rm -rf /") in cmd


def test_config_per_arm():
    local = turbid_config(by_name("q30-gates"))
    assert 'model = "qwen3-coder:30b"' in local and 'url = "http://172.17.0.1:11435"' in local
    assert 'reviewer = "local"' in local and "vault = false" in local
    opus = turbid_config(by_name("opus-off"))
    assert "[backends" not in opus and 'reviewer = "claude"' in opus
```

- [ ] **Step 2:** `harness_eval/agent.py`:

```python
"""`turbid_claude_code`: FeatureBench's Claude Code agent, started through `turbid run`.

The arm comes from `HE_ARM` in the host process; nothing about it goes into the container's
environment script, which FeatureBench writes to its host log. The API key is copied in as a
file (docker put_archive, not logged) and read by the run command.
"""

import os
import shlex
import tempfile
from pathlib import Path

from featurebench.infer.agents.claude_code import ClaudeCodeAgent

from harness_eval.arms import Arm, by_name

TURBID_BIN = Path.home() / ".cache/turbid-0.4.0/turbid"
KEY_FILE = Path.home() / ".config/harness-eval/anthropic.key"
CLAUDE_CODE_VERSION = "2.1.346"
RELAY = "http://172.17.0.1:11435"
NVM = 'NVM_DIR=${NVM_DIR:-/opt/featurebench/nvm}; [ -s "$NVM_DIR/nvm.sh" ] && . "$NVM_DIR/nvm.sh" || true; '


def turbid_config(arm: Arm) -> str:
    lines = ["[features]", "vault = false", "gpu_scheduler = false", ""]
    if arm.local:
        lines += [
            "[backends.local]",
            'kind = "ollama"',
            f'url = "{RELAY}"',
            f'model = "{arm.model}"',
            "slots = 1",
            "",
        ]
    lines += ["[gates]", f'reviewer = "{arm.reviewer}"', ""]
    return "\n".join(lines)


def run_command(arm: Arm, instruction: str, budget: float | None = None) -> str:
    flags = (["--local"] if arm.local else []) + (["--gates"] if arm.gates else [])
    claude = ["-p", instruction, "--verbose", "--output-format", "stream-json", "--allowedTools",
              *ClaudeCodeAgent.ALLOWED_TOOLS]
    if not arm.local:
        claude += ["--model", arm.model]
        if budget is not None:
            claude += ["--max-budget-usd", f"{budget:.2f}"]
    key = "" if arm.local else 'export ANTHROPIC_API_KEY="$(cat /installed-agent/anthropic.key)"; '
    turbid = shlex.join(["turbid", "run", *flags, "--", *claude])
    return (
        f"set -o pipefail; {NVM}{key}export TURBID_HOME=/turbid; "
        f"{turbid} | tee /agent-logs/claude_code_stream_output.jsonl"
    )


class TurbidClaudeCodeAgent(ClaudeCodeAgent):
    def __init__(self, *args, **kwargs):
        kwargs.setdefault("version", CLAUDE_CODE_VERSION)
        super().__init__(*args, **kwargs)
        self.arm = by_name(os.environ["HE_ARM"])
        # What is left under the cap, set by the runner for each run.
        self.budget = float(os.environ["HE_BUDGET"]) if os.environ.get("HE_BUDGET") else None

    @property
    def name(self) -> str:
        return "turbid_claude_code"

    def pre_run_setup(self, container, instance, log_file) -> bool:
        cm = self.cm
        cm.copy_to_container(container, TURBID_BIN, "/usr/local/bin/turbid")
        with tempfile.TemporaryDirectory() as d:
            cfg = Path(d) / "config.toml"
            cfg.write_text(turbid_config(self.arm))
            cm.copy_to_container(container, cfg, "/turbid/config/config.toml")
        if not self.arm.local:
            cm.copy_to_container(container, KEY_FILE, "/installed-agent/anthropic.key")
            container.exec_run(["chmod", "600", "/installed-agent/anthropic.key"])
        code, _ = cm.exec_command(
            container,
            "chmod +x /usr/local/bin/turbid && pip install -q ruff vulture && "
            f"{NVM}npm install -g -s jscpd && turbid --version",
            log_file=log_file,
        )
        return code == 0

    def get_run_command(self, instruction: str) -> str:
        return run_command(self.arm, instruction, self.budget)

    def post_run_hook(self, container, log_file) -> bool:
        ok = super().post_run_hook(container, log_file)
        self.cm.copy_from_container(
            container, "/turbid/data/gates/events.jsonl", Path(log_file).parent / "gates_events.jsonl"
        )
        return ok
```

- [ ] **Step 3:** `harness_eval/fb_infer.py` (FeatureBench's registry is a dict inside `get_agent`):

```python
"""`fb infer` with `turbid_claude_code` added to FeatureBench's agents."""

import sys

import featurebench.infer.run_infer as run_infer
from featurebench.infer.agents import get_agent as fb_get_agent

from harness_eval.agent import TurbidClaudeCodeAgent


def get_agent(agent_name: str, **kwargs):
    if agent_name == "turbid_claude_code":
        return TurbidClaudeCodeAgent(**kwargs)
    return fb_get_agent(agent_name, **kwargs)


if __name__ == "__main__":
    run_infer.get_agent = get_agent
    sys.exit(run_infer.main())
```

  If `run_infer.main` reads `sys.argv` differently (check its signature), pass `sys.argv[1:]`.
- [ ] **Step 4:** `uv run pytest -q tests/test_agent.py` passes; commit; push.

### Task 4: scoring, cost and the ledger

**Files:**
- Create: `harness_eval/score.py`
- Create: `harness_eval/ledger.py`
- Test: `tests/test_score_ledger.py`

**Depends:** T2

- [ ] **Step 1:** Tests first (`tests/test_score_ledger.py`):

```python
import json

from harness_eval.ledger import Ledger
from harness_eval.score import diff_lines, gate_counts, run_cost, test_counts


def test_cost_from_the_last_result_event(tmp_path):
    s = tmp_path / "stream.jsonl"
    s.write_text("\n".join(json.dumps(e) for e in [
        {"type": "assistant", "usage": {"output_tokens": 9}},
        {"type": "result", "subtype": "success", "total_cost_usd": 1.25,
         "terminal_reason": "completed", "usage": {"output_tokens": 1}},
    ]))
    assert run_cost(s) == (1.25, "completed")
    assert run_cost(tmp_path / "missing.jsonl") == (0.0, "missing")


def test_diff_lines_skip_turbid_files():
    patch = ("diff --git a/x.py b/x.py\n--- a/x.py\n+++ b/x.py\n@@\n-a\n+b\n+c\n"
             "diff --git a/.turbid/task.toml b/.turbid/task.toml\n+++ b/.turbid/task.toml\n+x\n")
    assert diff_lines(patch) == 3


def test_counts_from_a_report(tmp_path):
    r = {"t1": {"resolved": False, "pass_rate": 0.5, "tests_status": {
        "FAIL_TO_PASS": {"success": ["a"], "failure": ["b"]},
        "PASS_TO_PASS": {"success": ["c"], "failure": ["d", "e"]}}}}
    assert test_counts(r["t1"]) == {"f2p_pass": 1, "f2p_total": 2, "regressions": 2,
                                     "resolved": False}


def test_gate_counts(tmp_path):
    e = tmp_path / "e.jsonl"
    e.write_text('{"hook":"stop","result":"block"}\n{"hook":"stop","result":"forced_release"}\n'
                 '{"hook":"pre-tool","result":"deny"}\n')
    assert gate_counts(e) == {"blocks": 1, "denies": 1, "forced": 1}


def test_ledger_refuses_a_run_past_the_cap(tmp_path):
    led = Ledger(tmp_path / "ledger.json", cap=10.0)
    led.add("opus-off", "t1", 4.0)
    led.add("opus-off", "t2", 5.0)
    assert led.spent() == 9.0
    assert not led.can_run("opus-off")          # mean 4.5 would pass 10
    assert led.can_run("q8-off")                # local arms cost nothing
    assert Ledger(tmp_path / "ledger.json", cap=10.0).spent() == 9.0
    assert led.left() == 1.0
    led.add("q8-off", "t1", 1.0)
    assert not led.can_run("q8-off"), "nothing left"
```

- [ ] **Step 2:** `harness_eval/score.py`:

```python
"""Per-run numbers from FeatureBench's outputs and the copied-out Turbid files."""

import json
from pathlib import Path


def run_cost(stream: Path) -> tuple[float, str]:
    """`total_cost_usd` (subagents included) and how Claude Code ended."""
    if not stream.is_file():
        return 0.0, "missing"
    result = None
    for line in stream.read_text(errors="replace").splitlines():
        try:
            e = json.loads(line)
        except json.JSONDecodeError:
            continue
        if e.get("type") == "result":
            result = e
    if result is None:
        return 0.0, "no_result"
    return float(result.get("total_cost_usd") or 0.0), str(result.get("terminal_reason") or
                                                           result.get("subtype") or "unknown")


def diff_lines(patch: str) -> int:
    n, skip = 0, False
    for line in patch.splitlines():
        if line.startswith("diff --git"):
            skip = " b/.turbid/" in line
        elif not skip and line[:1] in "+-" and not line.startswith(("+++", "---")):
            n += 1
    return n


def test_counts(instance_report: dict) -> dict:
    ts = instance_report.get("tests_status", {})
    f2p, p2p = ts.get("FAIL_TO_PASS", {}), ts.get("PASS_TO_PASS", {})
    ok = len(f2p.get("success", []))
    return {
        "f2p_pass": ok,
        "f2p_total": ok + len(f2p.get("failure", [])),
        "regressions": len(p2p.get("failure", [])),
        "resolved": bool(instance_report.get("resolved")),
    }


def gate_counts(events: Path) -> dict:
    out = {"blocks": 0, "denies": 0, "forced": 0}
    if not events.is_file():
        return out
    for line in events.read_text().splitlines():
        e = json.loads(line)
        r = e.get("result")
        out["blocks"] += r == "block"
        out["denies"] += r == "deny"
        out["forced"] += r == "forced_release"
    return out
```

- [ ] **Step 3:** `harness_eval/ledger.py`:

```python
"""Real API spend so far, persisted, and the cap check before each run."""

import json
from pathlib import Path


class Ledger:
    def __init__(self, path: Path, cap: float = 100.0):
        self.path, self.cap = path, cap
        self.rows: list[dict] = json.loads(path.read_text()) if path.is_file() else []

    def add(self, arm: str, task: str, cost: float) -> None:
        self.rows.append({"arm": arm, "task": task, "cost": cost})
        self.path.write_text(json.dumps(self.rows, indent=1))

    def spent(self) -> float:
        return round(sum(r["cost"] for r in self.rows), 4)

    def left(self) -> float:
        return round(self.cap - self.spent(), 4)

    def can_run(self, arm: str) -> bool:
        """Something must be left, and the arm's mean so far must fit in it (the hard limit is
        Claude Code's `--max-budget-usd`, set to `left()` for each run)."""
        costs = [r["cost"] for r in self.rows if r["arm"] == arm]
        mean = sum(costs) / len(costs) if costs else 0.0
        return self.left() > 0 and self.spent() + mean <= self.cap
```

- [ ] **Step 4:** `uv run pytest -q tests/test_score_ledger.py` passes; commit; push.

### Task 5: the runner, phases and the decision report

**Files:**
- Create: `harness_eval/run.py`
- Create: `harness_eval/report.py`
- Test: `tests/test_report.py`

**Depends:** T3, T4

- [ ] **Step 1:** Tests first (`tests/test_report.py`):

```python
from harness_eval.report import decide, disagree, local_has_signal


def row(task, arm, f2p, tot, res=False, reg=0, diff=10, cost=1.0, secs=100):
    return {"task": task, "arm": arm, "f2p_pass": f2p, "f2p_total": tot, "resolved": res,
            "regressions": reg, "diff_lines": diff, "cost": cost, "seconds": secs}


def test_disagreement_is_resolved_or_twenty_points():
    assert disagree(row("t", "a", 1, 2, True), row("t", "b", 1, 2, False))
    assert disagree(row("t", "a", 3, 10), row("t", "b", 1, 10))
    assert not disagree(row("t", "a", 3, 10), row("t", "b", 2, 10))


def test_decision_follows_spec_a():
    off = [row("t1", "q8-off", 1, 4, diff=20, secs=100), row("t2", "q8-off", 2, 4, diff=20)]
    on = [row("t1", "q8-gates", 2, 4, diff=15, secs=120), row("t2", "q8-gates", 2, 4, diff=20)]
    d = decide(off, on)
    assert d["recommend"] and d["reasons"] == []
    worse = [row("t1", "q8-gates", 1, 4, reg=1, diff=30, secs=200),
             row("t2", "q8-gates", 2, 4, diff=20)]
    d = decide(off, worse)
    assert not d["recommend"]
    assert {"regressions rose", "diff lines rose", "time rose over 25%"} <= set(d["reasons"])


def test_local_signal():
    assert not local_has_signal([row("t", "q8-off", 0, 3), row("t", "q8-gates", 0, 5)])
    assert local_has_signal([row("t", "q8-off", 0, 3), row("t", "q8-gates", 1, 5)])
```

- [ ] **Step 2:** `harness_eval/report.py`:

```python
"""Spec A's decision rule, the disagreement check and the results document."""

from statistics import mean


def share(r: dict) -> float:
    return r["f2p_pass"] / r["f2p_total"] if r["f2p_total"] else 0.0


def disagree(a: dict, b: dict) -> bool:
    return a["resolved"] != b["resolved"] or abs(share(a) - share(b)) >= 0.2


def local_has_signal(rows: list[dict]) -> bool:
    return any(r["f2p_pass"] > 0 for r in rows)


def _m(rows: list[dict], key) -> float:
    return mean(key(r) for r in rows) if rows else 0.0


def decide(off: list[dict], on: list[dict]) -> dict:
    """Paired on tasks both arms finished; repeats are averaged per task first."""
    def per_task(rows):
        by: dict[str, list[dict]] = {}
        for r in rows:
            by.setdefault(r["task"], []).append(r)
        return by

    a, b = per_task(off), per_task(on)
    tasks = sorted(set(a) & set(b))
    agg = {}
    for name, by in (("off", a), ("on", b)):
        rows = [r for t in tasks for r in by[t]]
        agg[name] = {
            "f2p": mean(_m(by[t], share) for t in tasks) if tasks else 0.0,
            "resolved": sum(_m(by[t], lambda r: r["resolved"]) for t in tasks),
            "regressions": _m(rows, lambda r: r["regressions"]),
            "diff": _m(rows, lambda r: r["diff_lines"]),
            "cost": _m(rows, lambda r: r["cost"]),
            "seconds": _m(rows, lambda r: r["seconds"]),
        }
    o, g = agg["off"], agg["on"]
    reasons = []
    if g["f2p"] < o["f2p"]:
        reasons.append("F2P passed dropped")
    if g["regressions"] > o["regressions"]:
        reasons.append("regressions rose")
    if g["diff"] > o["diff"]:
        reasons.append("diff lines rose")
    if o["cost"] and g["cost"] > 1.25 * o["cost"]:
        reasons.append("cost rose over 25%")
    if o["seconds"] and g["seconds"] > 1.25 * o["seconds"]:
        reasons.append("time rose over 25%")
    return {"tasks": len(tasks), "off": o, "on": g, "recommend": not reasons, "reasons": reasons}
```

- [ ] **Step 3:** `harness_eval/run.py` — phases `check-key`, `smoke`, `pilot`, `full`,
  `repeats`, `report`; state in `runs/results.jsonl` (one row per finished run, never redone):

```python
"""Phases of the eval. One run at a time; resumable from runs/results.jsonl."""

import json
import os
import subprocess
import sys
import time
from contextlib import contextmanager
from pathlib import Path

from harness_eval.agent import KEY_FILE
from harness_eval.arms import ARMS, Arm, by_name
from harness_eval.ledger import Ledger
from harness_eval.report import decide, disagree, local_has_signal, share
from harness_eval.score import diff_lines, gate_counts, run_cost, test_counts
from harness_eval.tasks import N_PILOT, REVISION, chosen

RUNS = Path("runs")
RESULTS = RUNS / "results.jsonl"
CAP = 100.0


def results() -> list[dict]:
    return [json.loads(l) for l in RESULTS.read_text().splitlines()] if RESULTS.is_file() else []


@contextmanager
def ollama_relay(needed: bool):
    """socat on the docker bridge only, so containers reach the host's Ollama (not the LAN)."""
    if not needed:
        yield
        return
    p = subprocess.Popen(["socat", "TCP-LISTEN:11435,bind=172.17.0.1,fork,reuseaddr",
                          "TCP:127.0.0.1:11434"])
    try:
        time.sleep(0.5)
        yield
    finally:
        p.terminate()


def one_run(arm: Arm, task: str, attempt: int, budget: float) -> dict:
    out = RUNS / arm.name / f"{task}-a{attempt}"
    env = {**os.environ, "HE_ARM": arm.name, "HE_BUDGET": f"{budget:.4f}"}
    env.pop("ANTHROPIC_API_KEY", None)
    started = time.time()
    infer = subprocess.run(
        ["nice", "-n", "19", sys.executable, "-m", "harness_eval.fb_infer",
         "--agent", "turbid_claude_code", "--model", arm.model, "--split", "fast",
         "--data-version", REVISION, "--task-id", task, "--n-concurrent", "1",
         "--timeout", "3600", "--force-timeout", "--output-dir", str(out)],
        env=env)
    seconds = round(time.time() - started)
    run_dir = max(out.glob("*/"), key=lambda p: p.stat().st_mtime)
    preds = run_dir / "output.jsonl"
    subprocess.run(["nice", "-n", "19", "fb", "eval", "-p", str(preds), "--split", "fast"],
                   env=env)
    pred = json.loads(preds.read_text().splitlines()[-1]) if preds.is_file() else {}
    report_file = next(run_dir.rglob("eval_outputs/*/attempt-*/report.json"), None)
    report = json.loads(report_file.read_text())[task] if report_file else {}
    logs = next(run_dir.rglob("claude_code_stream_output.jsonl"), None)
    cost, ended = run_cost(logs) if logs else (0.0, "missing")
    events = next(run_dir.rglob("gates_events.jsonl"), Path("/nonexistent"))
    row = {"task": task, "arm": arm.name, "attempt": attempt, "seconds": seconds,
           "cost": cost, "ended": ended, "infer_exit": infer.returncode,
           "timed_out": seconds >= 3600, "diff_lines": diff_lines(pred.get("model_patch") or ""),
           "infra_error": not report_file,
           **(test_counts(report) if report else
              {"f2p_pass": 0, "f2p_total": 0, "regressions": 0, "resolved": False}),
           **gate_counts(events)}
    with RESULTS.open("a") as f:
        f.write(json.dumps(row) + "\n")
    return row


def run_cell(arm: Arm, task: str, attempt: int, ledger: Ledger) -> dict | None:
    done = [r for r in results() if (r["arm"], r["task"], r["attempt"]) == (arm.name, task, attempt)]
    if done and not done[-1]["infra_error"]:
        return done[-1]
    if not ledger.can_run(arm.name):
        print(f"cap: skipping {arm.name} {task}")
        return None
    row = one_run(arm, task, attempt, ledger.left())
    if row["infra_error"] and not done:          # one rerun for infrastructure
        ledger.add(arm.name, task, row["cost"])
        row = one_run(arm, task, attempt, ledger.left())
    ledger.add(arm.name, task, row["cost"])
    return row


def run_arms(arms: list[Arm], tasks: list[str], attempt: int = 1) -> None:
    RUNS.mkdir(exist_ok=True)
    ledger = Ledger(RUNS / "ledger.json", CAP)
    # Opus first, then each local model's arms together (one Ollama model loaded at a time).
    for arm in sorted(arms, key=lambda a: (a.local, a.model)):
        with ollama_relay(arm.local):
            for t in tasks:
                run_cell(arm, t, attempt, ledger)


def main(phase: str) -> None:
    tasks = chosen()
    if phase == "check-key":
        import urllib.request

        assert KEY_FILE.is_file() and oct(KEY_FILE.stat().st_mode)[-3:] == "600"
        req = urllib.request.Request(
            "https://api.anthropic.com/v1/messages",
            data=json.dumps({"model": "claude-haiku-5-5", "max_tokens": 5,
                             "messages": [{"role": "user", "content": "Reply OK"}]}).encode(),
            headers={"x-api-key": KEY_FILE.read_text().strip(), "content-type": "application/json",
                     "anthropic-version": "2023-06-01"})
        with urllib.request.urlopen(req, timeout=60) as resp:
            print("key ok:", resp.status, json.loads(resp.read())["model"])
    elif phase == "smoke":
        run_arms([by_name("q8-off")], tasks[:1], attempt=0)
    elif phase == "pilot":
        run_arms(ARMS, tasks[:N_PILOT])
    elif phase == "full":
        pilot = [r for r in results() if r["attempt"] == 1 and r["task"] in tasks[:N_PILOT]]
        keep = [a for a in ARMS if not a.local or local_has_signal(
            [r for r in pilot if by_name(r["arm"]).family == a.family])]
        spent = Ledger(RUNS / "ledger.json", CAP).spent()
        opus_mean = spent / max(1, len([r for r in pilot if not by_name(r["arm"]).local]))
        projected = spent + opus_mean * 2 * (len(tasks) - N_PILOT)
        print(f"projected full-run spend: US$ {projected:.2f}; arms kept: {[a.name for a in keep]}")
        if projected > CAP:
            sys.exit("the projection passes the cap: stopping after the pilot")
        run_arms(keep, tasks)
    elif phase == "repeats":
        rows = [r for r in results() if r["attempt"] == 1]
        for fam in ("opus", "q8", "q30"):
            off = {r["task"]: r for r in rows if r["arm"] == f"{fam}-off"}
            on = {r["task"]: r for r in rows if r["arm"] == f"{fam}-gates"}
            split = [t for t in off if t in on and disagree(off[t], on[t])]
            for attempt in (2, 3):
                run_arms([by_name(f"{fam}-off"), by_name(f"{fam}-gates")], split, attempt)
    elif phase == "report":
        rows = [r for r in results() if r["attempt"] >= 1 and not r["infra_error"]]
        out = {fam: decide([r for r in rows if r["arm"] == f"{fam}-off"],
                           [r for r in rows if r["arm"] == f"{fam}-gates"])
               for fam in ("opus", "q8", "q30")}
        Path("docs/results").mkdir(parents=True, exist_ok=True)
        Path("docs/results/decisions.json").write_text(json.dumps(out, indent=1))
        print(json.dumps(out, indent=1))
        print("mean F2P share per arm:", {a.name: round(sum(share(r) for r in rows if r["arm"] == a.name)
              / max(1, len([r for r in rows if r["arm"] == a.name])), 3) for a in ARMS})


if __name__ == "__main__":
    main(sys.argv[1])
```

  A task whose run is an infrastructure error twice is left out for both arms of its model by
  `decide`, which pairs only tasks both arms finished (rows with `infra_error` are filtered in
  `report`).
- [ ] **Step 4:** `uv run pytest -q` and `uv run ruff check` pass; commit; push.

### Task 6: key check and smoke run

**Files:**
- Modify: `harness_eval/run.py`

**Depends:** T5

- [ ] **Step 1:** Write the key to `~/.config/harness-eval/anthropic.key` with `umask 077`, from a
  shell where it is not echoed into any repo or log; `chmod 600`.
- [ ] **Step 2:** `uv run python -m harness_eval.run check-key` prints `key ok: 200 …`.
- [ ] **Step 3:** Pull the fast images for the 25 tasks only (`fb pull` per image, or let
  `fb infer` pull on first use); check `docker images | grep libercoders`.
- [ ] **Step 4:** `uv run python -m harness_eval.run smoke`: one task, `q8-off`. Check: the
  container got `turbid`, `ruff`, `vulture`, `jscpd`; the stream has a `result` event; the Ollama
  relay was reached (Turbid's backend answered); `fb eval` wrote a `report.json`; one row in
  `runs/results.jsonl`. Fix whatever the smoke run shows in `run.py`/`agent.py` (each fix with a
  test when it is logic), commit, push.
- [ ] **Step 5:** `grep -rn "sk-ant" runs/ ~/Projects/harness-eval --exclude-dir=.venv` finds
  nothing.

### Task 7: pilot

**Files:**
- Modify: `harness_eval/run.py`

**Depends:** T6

- [ ] **Step 1:** `uv run python -m harness_eval.run pilot` in the background (3 tasks × 6 arms,
  in series). Check progress through `runs/results.jsonl`.
- [ ] **Step 2:** Show the user the pilot table (per arm: F2P share, resolved, cost, time, gate
  blocks) and the projection the `full` phase will compute, and the local stop rule's outcome.
- [ ] **Step 3:** Commit `runs/results.jsonl` and `runs/ledger.json` (no stream logs) as
  `results/pilot.jsonl` and `results/pilot-ledger.json`; push.

### Task 8: full run and repeats

**Files:**
- Modify: `harness_eval/run.py`

**Depends:** T7

- [ ] **Step 1:** `uv run python -m harness_eval.run full` in the background (days of machine
  time); check it a few times a day; never start a second heavy job beside it.
- [ ] **Step 2:** `uv run python -m harness_eval.run repeats`.
- [ ] **Step 3:** Commit the results rows and ledger under `results/`; push.

### Task 9: report, vault, cleanup

**Files:**
- Create: `docs/results/2026-12-16-gates.md`
- Create: `docs/results/decisions.json`

**Depends:** T8

- [ ] **Step 1:** `uv run python -m harness_eval.run report`.
- [ ] **Step 2:** Write `docs/results/2026-12-16-gates.md`: setup and versions, the per-arm table
  (F2P share, resolved, regressions, diff lines, cost, time, gate blocks/denies/forced), the
  decision per model with its reasons, the excluded tasks, caveats (25 tasks, timed-out runs).
- [ ] **Step 3:** Commit; push; `vault_learn` the result (search first).
- [ ] **Step 4:** `rm ~/.config/harness-eval/anthropic.key`; stop the Ollama relay if running;
  remind the user to revoke the key.
