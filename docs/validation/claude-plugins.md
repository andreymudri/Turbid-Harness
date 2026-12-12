# Validation: Claude Code plugins in Turbid runs

> [Leia em português](claude-plugins.pt-BR.md)

Date: 2026-12-12. Claude Code 2.1.346. Each check ran the real `claude` binary against a local
capture server standing in for the Anthropic API, and read the first request it sent.

## What Claude Code does on its own

| Check | Result |
| --- | --- |
| A `--plugin-dir` plugin's skill description, `SessionStart` hook output and MCP tool reach the request | All three |
| Same, with `--strict-mcp-config --mcp-config '{"mcpServers":{}}'` | Skill and hook yes, MCP tool no: strict mode drops plugin MCP servers |
| `--settings '{"enabledPlugins":{"<name>@inline":false}}'` | The plugin is gone: skill, hook and tool |
| `SLASH_COMMAND_TOOL_CHAR_BUDGET=1000` with eleven plugins | Skill names stay, descriptions go; the listing roughly halves |

Measured sizes, four characters a token: Claude Code alone ~13.2k tokens; with fleetmates
~15.3k; with the eleven plugins synced to the test account ~21.8k.

## What Turbid does

`turbid run --local qwen --dry-run` with a Claude Code home holding two synced plugins, one in
`claude_plugins.local_off` and one in `claude_plugins.local_mcp`; then `claude` started with
exactly the argv, `--settings` and `--mcp-config` it printed:

| Check | Result |
| --- | --- |
| The kept synced plugin's skill (passed by `--plugin-dir`) | In the request |
| Its `SessionStart` hook output | In the request |
| Its MCP tool, `mcp__plugin_<plugin>_<server>__<tool>` | In the request, under Claude Code's own name |
| The left-out plugin's skill | Absent |
| With `listing_chars = 10` | Skill name present, description absent |

The same behaviour is covered without a real `claude` by
`crates/turbid-cli/tests/cli.rs` (`run_loads_claude_plugins_per_route`,
`plugins_lists_and_sets_routes`) and the unit tests of
`crates/turbid-core/src/claude_plugins.rs`.

## Not verified

- OAuth reuse for a plugin's remote MCP server added through `--mcp-config`.
- A run against a real local model: this change only alters what Claude Code loads, not what
  the proxy sends to the backend.
