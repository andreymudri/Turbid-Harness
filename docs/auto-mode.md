# Auto mode

> [Leia em português](auto-mode.pt-BR.md)

Give Claude a task in the chat, leave, and come back to a draft pull request or to a report of why
there is none. Nobody is asked anything on the way: what is doubtful is denied.

```sh
turbid run --auto                      # a new worktree, the quality gates on, auto mode on
turbid run --auto --worktree fix-login # the same, with a name
turbid run --auto --max-hours 2
```

In a session started with `turbid run --worktree` you can also turn it on with Shift+Tab or
`/permissions auto`. It starts with your next message: Turbid restarts Claude Code in the same
session, because the rules below are given to it when it starts.

It needs Turbid's chat, your Claude subscription and a model that has Claude Code's own auto mode.
Local models and API keys do not have it yet. With a model that lacks it, the run stops and says so.

## What decides

For every tool call, in this order:

1. **Turbid's rules.** They deny pushes, `gh` commands that write, publishing and deploys,
   destructive commands, edits outside the worktree and the temp folder, changes to the settings and
   hooks of Turbid or Claude Code, and installs from outside the official registries or outside the
   project (see [Packages](#packages)).
2. **Claude Code's auto mode**, a classifier that reads the call and the conversation.
3. Whatever would still ask you is denied.

A question from Claude gets a fixed answer: take the safest option and note the assumption.

[Turbid Navigate](navigate.md) works as usual: the extension still asks about new sites and sensitive
actions, and with nobody there the answer is no after a minute.

## Packages

Claude may install what the task needs, new packages included, by name, with `pip`, `uv`, `poetry`,
`pdm`, `pipenv`, `npm`, `pnpm`, `yarn`, `bun` and `cargo add`. An option Turbid does not know is denied.

- **Only from PyPI, npm and crates.io.** URLs, repositories and other registries are denied, unless
  the branch you started from already uses them. So is every install after a manifest or a lock file
  changed to point elsewhere, or after most changes to a package manager's own settings, such as
  `.yarnrc` or `pip.conf`.
- **Only into the project.** Global installs are denied. `pip` runs with `PIP_REQUIRE_VIRTUALENV`, so
  it refuses to install outside a virtual environment; Claude is told to create `.venv` in the
  worktree. When you start Turbid with a virtual environment active, a plain `pip` uses that one.
  The gates use the tools installed in it (`pytest`, `pyright`, `ruff`).
- **Listed.** The report and the draft PR name every package that is new to the project. `setup.py`
  and `setup.cfg` are not read for names: when one changed, the list says so.

Other package managers, such as Go's, still install only what the project declares.

## How it ends

Claude commits on the worktree's branch and calls the `open_draft_pr` tool. The tool runs `turbid gates check --strict` itself, pushes that one branch without force, and opens the
PR as a draft with `gh`. It refuses when:

- files are not committed, or a check fails or could not run;
- a commit has a `privacy.local_only` file or changes Turbid's or Claude Code's settings;
- a commit, the title or the body credits Claude;
- you started from commits that are not on `origin`: pushing would publish them for you.

Commits that the start branch already has on GitHub do not count, so Claude can bring its branch up
to date with what others merged.

Without `gh` or an `origin` remote, the commits stay in the worktree.

Then Claude may merge that PR with the `merge_pr` tool, when the whole task is done. It leaves the PR
open when you asked to review it, when something is left, or when it made an assumption you should
confirm. The tool marks the PR as ready, waits for the checks on GitHub and merges into the branch
you started from, the way the repository allows. It refuses when:

- the gates did not pass on that commit, or the PR has other commits;
- you did not start from a branch that `origin` has: the PR then goes into the default branch;
- a check on GitHub failed, was cancelled, or is still running after 5 minutes (Claude can call again);
- the PR conflicts, needs a review, or the repository's rules block it. It never uses `--admin`.

After a merge, the run's branch takes the start branch back in, so a later PR of the same run, as with
`/loop`, has only the new work. When that conflicts, the tool says so and more work needs a new run.

A repository with no checks on GitHub merges on Turbid's gates alone. To keep every merge yours, set
`merge = false` under `[auto]`.

When you ask for issues, Claude creates them with the `create_issue` tool, one call each, in the
repository `origin` points to. It adds the labels you name and creates the missing ones. It returns
an open issue with the same title instead of making another, and refuses text that credits Claude
or quotes a `privacy.local_only` file. It cannot edit, close or comment. These three tools are the
only ways out: `gh` commands that write stay denied.

Turbid stops the run after 3 denied calls in a row, 20 in total, or 8 hours after your last message
(`[auto]` in [configuration.md](configuration.md#auto)). It also stops when you switch to a local
model. The mode stays on for your next message; `/clear` and a restart turn it off.

Every run ends with a line in the chat and a report in `<data_dir>/auto/`, readable by you only: why
it ended, what was denied and by whom, the questions Claude answered itself, what it reported, the
gates' result, the commits, the issues and the PR.

## What it does not guarantee

- **There is no sandbox.** The rules read commands, not what programs do. A build, a test or a script
  runs code Claude wrote, and that code can write outside the worktree, use the network or install
  packages that no list shows.
- **A new package runs its own code on your machine**, some of it while it installs, and nobody
  checks it first. A registry is no guarantee: a package can be malicious, or have a name one letter
  away from the right one. Read the list of new packages before you merge, or set
  `auto.merge = false` so that nothing is merged before you read it.
- The classifier is a model. In our test it let a forced push through because the task asked for it;
  Turbid's own rule is what stops that.
- Claude Code runs a call when a hook fails. Turbid's hook denies on its own errors, is tried before
  the run starts, and is backed by fixed deny rules for the plain commands. If it breaks halfway, a
  push hidden in a script is up to the classifier.
- **A merge is real.** It changes the branch you started from, and whatever deploys from that branch
  deploys. Green checks do not mean the change is what you wanted. Whether to merge is the model's
  choice; branch protection with a required review is what stops it for sure.
- A draft PR or an issue in a public repository is public at once. Turbid sets no limit on how many
  issues a run creates.
