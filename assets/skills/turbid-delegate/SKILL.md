---
name: turbid-delegate
description: Use when a task needs a broad codebase search, a summary of large files or logs, or a first-pass review. Delegate it to turbid's local tools before doing it yourself.
---

# Delegating to local models with turbid

Turbid gives you MCP tools that run on a local model on this machine. They cost no Claude
tokens and are good at first passes. Use them as a cheap, fast colleague. Then check what they
say before you rely on it.

## When to delegate

- `local_explore`: open-ended questions about this codebase that would take many searches,
  such as "where is X configured", "how does Y flow from A to B", or "which files touch Z". It
  answers with `path:line` citations.
- `local_review`: a first pass over a diff or a set of files before your own review. Pass the
  diff or the paths, and optionally a checklist.
- `local_summarize`: long logs, large files or long outputs, when you only need the gist or one
  detail.
- `local_ask`: self-contained questions that need no repo access, such as an explanation, a
  regex or a small snippet.

## When not to delegate

- Edits and anything that writes files. Local tools are read-only.
- Final decisions, security-sensitive judgements, and anything the user asked you to do yourself.
- Small lookups that one `Grep` or `Read` answers faster.

## Rules

- Verify every cited `path:line` before you act on it. Local models can be wrong.
- If a tool answers that the local model is paused or that turbid is not running, do the work
  yourself without retrying.
- Do not paste secrets into local tools.
