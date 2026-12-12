# Validação: plugins do Claude Code nos runs do Turbid

> [Read in English](claude-plugins.md)

Data: 2026-12-12. Claude Code 2.1.346. Cada verificação rodou o binário real do `claude` contra
um servidor local de captura no lugar da API da Anthropic, e leu a primeira requisição enviada.

## O que o Claude Code faz sozinho

| Verificação | Resultado |
| --- | --- |
| A descrição da skill, a saída do hook `SessionStart` e a ferramenta MCP de um plugin via `--plugin-dir` chegam na requisição | As três |
| O mesmo, com `--strict-mcp-config --mcp-config '{"mcpServers":{}}'` | Skill e hook sim, ferramenta MCP não: o modo strict derruba os servidores MCP de plugins |
| `--settings '{"enabledPlugins":{"<nome>@inline":false}}'` | O plugin some: skill, hook e ferramenta |
| `SLASH_COMMAND_TOOL_CHAR_BUDGET=1000` com onze plugins | Os nomes das skills ficam, as descrições saem; a lista cai mais ou menos pela metade |

Tamanhos medidos, quatro caracteres por token: só o Claude Code ~13,2k tokens; com o fleetmates
~15,3k; com os onze plugins sincronizados na conta de teste ~21,8k.

## O que o Turbid faz

`turbid run --local qwen --dry-run` com uma home do Claude Code com dois plugins
sincronizados, um em `claude_plugins.local_off` e outro em `claude_plugins.local_mcp`; depois o
`claude` aberto exatamente com o argv, o `--settings` e o `--mcp-config` impressos:

| Verificação | Resultado |
| --- | --- |
| A skill do plugin sincronizado mantido (passado por `--plugin-dir`) | Na requisição |
| A saída do hook `SessionStart` dele | Na requisição |
| A ferramenta MCP dele, `mcp__plugin_<plugin>_<servidor>__<ferramenta>` | Na requisição, com o nome que o próprio Claude Code dá |
| A skill do plugin deixado de fora | Ausente |
| Com `listing_chars = 10` | Nome da skill presente, descrição ausente |

O mesmo comportamento é coberto sem um `claude` real por `crates/turbid-cli/tests/cli.rs`
(`run_loads_claude_plugins_per_route`, `plugins_lists_and_sets_routes`) e pelos testes de
unidade de `crates/turbid-core/src/claude_plugins.rs`.

## Não verificado

- Reaproveitamento do OAuth de um servidor MCP remoto de plugin adicionado pelo `--mcp-config`.
- Um run contra um modelo local real: esta mudança só altera o que o Claude Code carrega, não o
  que o proxy manda para o backend.
