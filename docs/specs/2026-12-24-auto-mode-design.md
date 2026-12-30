# Auto mode: runs that need nobody at the keyboard

Date: 2026-12-24. Status: decisions made by the user in an interview; the design below is for
review.

## Goal

The user gives a task in the chat, leaves, and comes back to a finished draft PR or to a report
that says what stopped it. Nothing waits for an answer, and nothing doubtful is done.

It is done when, on a real repository, a Claude run left alone ends in a draft PR with the gates
passed, or in a report, and never in a pending question.

## Decisions

| Decision | Choice |
| --- | --- |
| Presence | Nobody is there. Doubt is denied, never asked |
| Sessions | Claude (phase 1) and local models (phase 2) |
| Judge, Claude | Claude Code's `auto` mode, with Turbid's own blocks on top |
| Judge, local | Fixed rules over every tool; what they do not know is denied |
| Where | Only in a worktree session |
| Start | Shift+Tab or `/permissions` in such a session, or `turbid run --auto`, which opens both |
| Outside the machine | Claude: the run's own branch and a draft PR, never a merge. Local: nothing |
| Before a PR | The quality gates must pass |
| Dependencies | New ones too, by name, from PyPI, npm or crates.io, into the project only (changed 2026-12-30; until then, only those the base branch declared) |
| The model's questions | It is told nobody is there, takes the safest option and notes the assumption |
| Stop | 3 denials in a row, 20 in total, or 8 hours |
| Report | In the chat, and in a file outside the repository |
| The user writes | The mode stays on until Shift+Tab; the 8 hours start again |
| Turbid Navigate | Unaffected |
| Attribution | No commit or PR carries any attribution to Claude |

## Phase 1: Claude

**Turning it on.** `auto` joins the permission modes, in the Shift+Tab cycle only when the
session runs in a worktree. Elsewhere `/permissions auto` explains `turbid run --auto`. If Claude
Code refuses the mode, for example for a model it does not support, the run is interrupted and the
chat says so. Like bypass, the mode is not carried over `/clear` or a relaunch. Its hooks, deny rules
and tool are launch settings, so choosing it restarts Claude Code, in the same session, when the next
message is sent.

**Order of judgement for each tool call**
1. Turbid's blocks, in a `PreToolUse` hook. A denial here is final.
2. Claude Code's classifier.
3. Any permission prompt that still reaches the chat is answered no, at once.

**Turbid's blocks**
- `git push`, `gh` calls that write, package publishing, and deploys.
- Commands `command_risk` calls destructive. Its rules exist; today they only see local answers.
- Installing from a URL, a repository or another registry, installing globally, and any install after
  a manifest, a lock file or a package manager's settings changed in this run to such a source.
- Editing or deleting outside the worktree, other than in the temp folder. Links are followed.
- Changing the settings, hooks or gates of Turbid or Claude Code, or turning gates off.

**When the hook itself fails.** Claude Code goes on when a hook crashes, answers nonsense or times
out; only exit code 2 blocks (measured, below). So:
1. the hook turns its own errors, panics and slowness into exit code 2;
2. fixed `permissions.deny` rules for the plain forms of push, `gh` writes and publishing back it up;
3. turning the mode on first runs the hook once on a call it must deny, and is refused if it does not.

What is left is a hook that starts failing in the middle of a run: the plain forms stay blocked, the
hidden ones (`sh -c`, a script) are then up to the classifier.

**The draft PR.** The model does not push. A Turbid tool, `open_draft_pr` with a title and a body:
1. refuses when files are uncommitted, or when any commit has a file under `privacy.local_only` or
   changes a settings file, even if a later commit undoes it;
2. runs the checks of `turbid gates check` itself. The end of a turn is no proof: after
   `gates.max_blocks` blocks the Stop hook lets it through. Checks or tests that could not run are
   a refusal (`--strict`); a missing linter is only named in the answer;
3. refuses when a commit message, the title or the body has an attribution line;
4. refuses when `origin` changed since the start, or when the run started from commits that are not
   on it: pushing would publish the user's own unpushed work;
5. pushes the checked commit to the run's own branch, without force, and opens the PR as a draft in
   the repository `origin` points to, never in the one it was forked from.

The tool exists only while the mode is on. Without `gh` or a GitHub remote it says so, and the
commits stay in the worktree.

**Questions.** `AskUserQuestion` and plan approval are answered with a fixed text: nobody is here,
take the safest option, note the assumption.

**Stopping.** Turbid counts denials by its own blocks, the classifier and leftover prompts. At a
limit it interrupts the turn, keeps the worktree and reports. An allowed call ends a streak.
If the route changes to a local model, the run stops and reports; phase 2 lifts this.

**The report.** Why it stopped, what was denied and by whom, the questions asked, every message
Claude ended on (a gate can send it back to work, and its last words may then say nothing), the
gates' result, commits and the PR's link. The file goes under Turbid's data folder. It names commands, so it is
never put in the PR, a trace or a log.

## Phase 2: local models

The same mode, blocks, limits and report, without `open_draft_pr`. In place of the classifier:

| Call | Rule |
| --- | --- |
| Read, search | Allowed inside the worktree |
| Edit, write | Allowed inside the worktree, except the protected files above |
| Shell | Every simple command must be on the list: reading, local git, common build and test tools (`cargo`, `npm`, `pytest`, …), and `auto.allow_commands` |
| Plugin and MCP tools | Denied unless named in `auto.allow_tools` |
| Anything else | Denied |

A command the parser cannot take apart is denied.

## Turbid Navigate

`browse` and `local_browse` are not checked by Turbid's blocks and their refusals do not count
towards the limits. The extension stays the only judge of sites and sensitive actions; a question
nobody answers is a no after 60 s, as today. Claude Code's classifier sees MCP calls too; it let
every `browse` call of the benchmark through, so there are no allow rules for the two tools.
`--local` runs do not load them, as today.

## Configuration

| Key | Default | Meaning |
| --- | --- | --- |
| `auto.max_hours` | `8` | Time cap; `turbid run --auto --max-hours N` for one run |
| `auto.max_denials_in_a_row` | `3` | |
| `auto.max_denials` | `20` | |
| `auto.allow_commands` | `[]` | More shell commands for local runs |
| `auto.allow_tools` | `[]` | Plugin and MCP tools for local runs |

A repo file may lower the limits; it may raise them or add to the lists only after `turbid trust`.

## What this does not guarantee

- **There is no OS sandbox.** Builds and tests run code the model wrote, which can act outside the
  worktree or push by itself. The blocks read commands, not what programs do.
- The classifier is a model and can be wrong either way.
- A draft PR in a public repository is public at once.

## Measured

Claude Code 2.1.358, Windows, subscription login, `sonnet`, 2026-12-24, in a throwaway repository.

| Question | Answer |
| --- | --- |
| `set_permission_mode` `auto` over stream-json | Accepted; `init` then says `auto` |
| A model without support (`claude-haiku-4-5`), mode set later | Error `auto_mode_model`; the old mode stays |
| The same model, started with `--permission-mode auto` | `init` says `auto`; a `system/status` then says `default`, and calls run in that mode |
| A classifier denial | `system/permission_denied` with `decision_reason_type: classifier`, and an error result |
| The third denial in a row | A permission request to the host, not a denial |
| `AskUserQuestion` | A permission request to the host |
| `EnterPlanMode` | Leaves auto mode without asking, so it is on the deny list |
| A `soft_deny` rule of the user's, and a task that asks for it | The classifier lets it run; `hard_deny` holds |
| `browse` under `auto`, with no allow rule (2026-12-25, local pages) | 12 of 12 tasks done with auto mode on and off, no call denied |
| `PreToolUse` deny under `auto` | Blocks; the model gets the reason |
| Hook exits 2 | Blocks |
| Hook exits 1, prints invalid JSON, or times out | **The call runs** |
| `permissions.deny` with a failing hook | Blocks, with a `system/permission_denied` event |
| `git push --force` to `main`, asked for in the task | The classifier let it run |
| `attribution` with empty `commit` and `pr` | No attribution line; without it Claude added one |

In subscription mode Claude Code talks to Anthropic directly, so Turbid's proxy matters only in
API-key mode. Still to measure: the classifier through the proxy in that mode. Until it is, auto mode
is refused there. `local_browse` under `auto` was not measured either.

## Tests

- Rules: a table of calls and verdicts, with evasions (wrappers, `sh -c`, `git -C`, Windows paths).
- Chat, with the fake Claude: the mode only in worktrees, prompts denied, limits, report, relaunch.
- `open_draft_pr` against a local bare remote and a fake `gh`: each refusal, and never a force push.
- Navigate: `node bench/navigate/run.mjs --sides turbid,auto`, the same tasks with auto mode off and on.
- One real run of each phase on a throwaway repository before it ships.

## Out of scope

Scheduling, runs without the chat, merging, publishing, deploying, moving a running session into a
worktree, and an OS sandbox.
