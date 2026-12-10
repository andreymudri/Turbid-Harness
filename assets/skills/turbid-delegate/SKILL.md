---
name: turbid-delegate
description: Use when a task needs a broad codebase search, a summary of large files or logs, or a first-pass review. Delegate it to turbid's local tools before doing it yourself.
---

# Delegating to local models with turbid

Turbid gives you MCP tools that run on a local model on this machine. The work happens outside
your context window and costs no Claude usage; only the answer comes back. Treat them as a
cheap, fast colleague doing a first pass, and check what they say before you rely on it.

## When to delegate

- `local_explore` (`question`): open-ended "where is X done" or "how does X work" questions that
  would take many searches across many files, such as "where is the retry policy configured",
  "how does a request flow from the router to the backend", or "which files touch the cache".
  A local agent searches the repo with read-only tools such as read, grep and glob, and
  answers with `path:line` citations.
- `local_review` (`diff` or `paths`, optional `checklist`): a first pass over a diff or a set of
  files before your own review. The local reviewer is asked for one finding per line as
  `severity path:line — issue — suggestion`, or `no findings`; it may not follow that exactly.
- `local_summarize` (`text` or `path`, optional `focus`): long logs, large files or long command
  output, when you only need the gist or one detail. Use `focus` to say which detail.
- `local_ask` (`prompt`): self-contained questions that need no repo access, such as an
  explanation, a regex or a small snippet. Put all the context the model needs in the prompt.

Each `local_explore` and `local_review` answer ends with a line like
`— local:<backend>, <n> steps, <ms> ms`, naming the backend that answered.

## When not to delegate

- Edits, and anything that writes files or runs commands. The local tools are read-only and
  cannot change the repo.
- Final decisions, security-sensitive judgements, and anything the user asked you to do
  yourself.
- Anything that needs tools beyond reading the repo: the web, the shell, other MCP servers.
- Small lookups that one `Grep` or `Read` answers faster than a round trip.

## Rules

- Verify every cited `path:line` before you rely on it. Read those lines yourself; local models
  can be wrong or cite the wrong line.
- If a tool answers that the local model is paused, that turbid is not running, or that a tool
  is off, do that step yourself. Do not retry.
- If `local_explore` and `local_review` are not in your tool list, local agents are turned off;
  `local_ask` and `local_summarize` still work.
- Do not paste secrets into local tools.
