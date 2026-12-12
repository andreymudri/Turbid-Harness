# Recorded fixtures

Lines recorded on 2026-12-12 from the real `claude` 2.1.346 binary, run headless with
`HEADLESS_ARGS` against a local mock of the Messages API (no Anthropic account involved).
Each line is `{"dir": "in" | "out", "line": <json>}`: `in` is what the host wrote on Claude
Code's stdin, `out` what Claude Code wrote on stdout. The command and agent lists of the
`initialize` answers are trimmed to a few entries.

| File | What it covers |
| --- | --- |
| `init.jsonl` | `initialize` request and answer, `system/init` |
| `turn_tool.jsonl` | a turn with streaming text, a `Write` tool use, the `can_use_tool` request, the host's allow, the tool result and the closing text |
| `control.jsonl` | `set_permission_mode`, `set_model` (an error against the mock), `get_context_usage`, an image block and `interrupt` |
| `mention.jsonl` | a prompt with `@hello.txt`: Claude Code expands it itself (it adds a Read of the file to the request) |
