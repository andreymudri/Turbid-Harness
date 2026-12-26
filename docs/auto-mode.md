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
   hooks of Turbid or Claude Code, and installing a package the branch you started from does not
   declare.
2. **Claude Code's auto mode**, a classifier that reads the call and the conversation.
3. Whatever would still ask you is denied.

A question from Claude gets a fixed answer: take the safest option and note the assumption.

[Turbid Navigate](navigate.md) works as usual: the extension still asks about new sites and sensitive
actions, and with nobody there the answer is no after a minute.

## How it ends

Claude commits on the worktree's branch and calls the `open_draft_pr` tool. The tool runs `turbid gates check --strict` itself, pushes that one branch without force, and opens the
PR as a draft with `gh`. It refuses when:

- files are not committed, or a check fails or could not run;
- a commit has a `privacy.local_only` file or changes Turbid's or Claude Code's settings;
- a commit, the title or the body credits Claude;
- you started from commits that are not on `origin`: pushing would publish them for you.

It never merges. Without `gh` or an `origin` remote, the commits stay in the worktree.

When you ask for issues, Claude creates them with the `create_issue` tool, one call each, in the
repository `origin` points to. It adds the labels you name and creates the missing ones. It returns
an open issue with the same title instead of making another, and refuses text that credits Claude
or quotes a `privacy.local_only` file. It cannot edit, close or comment. These two tools are the
only ways out: `gh` commands that write stay denied.

Turbid stops the run after 3 denied calls in a row, 20 in total, or 8 hours after your last message
(`[auto]` in [configuration.md](configuration.md#auto)). It also stops when you switch to a local
model. The mode stays on for your next message; `/clear` and a restart turn it off.

Every run ends with a line in the chat and a report in `<data_dir>/auto/`, readable by you only: why
it ended, what was denied and by whom, the questions Claude answered itself, what it reported, the
gates' result, the commits, the issues and the PR.

## What it does not guarantee

- **There is no sandbox.** The rules read commands, not what programs do. A build or a test runs code
  Claude wrote, and that code can write outside the worktree or use the network.
- The classifier is a model. In our test it let a forced push through because the task asked for it;
  Turbid's own rule is what stops that.
- Claude Code runs a call when a hook fails. Turbid's hook denies on its own errors, is tried before
  the run starts, and is backed by fixed deny rules for the plain commands. If it breaks halfway, a
  push hidden in a script is up to the classifier.
- A draft PR or an issue in a public repository is public at once. Turbid sets no limit on how many
  issues a run creates.
