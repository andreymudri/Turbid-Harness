# Turbid: Claude Code plugins per route

Thread request (Andrey, 2026-12-12): "quero poder usar meus plugins do claude na nossa harness".
He chose both paths: local-only runs first, then managing plugins in the TUI.

## Global Constraints

- Rust 1.97, edition 2024, Linux only. No new crates; `toml` is added to `turbid-tui` from
  `[workspace.dependencies]`.
- Tests use mocks only: fake Claude Code homes in temp dirs; no real `claude` in tests.
- Never change a plugin or Claude Code's own settings files; only the run's own `--settings`
  and `--mcp-config`.
- A local-only run starts no plugin MCP server unless the user named the plugin in
  `claude_plugins.local_mcp`; `[claude_plugins]` is trust-gated in repo files.
- Commits as `andreymudri`, no Claude trailers. Docs in EN and PT-BR.

## Statement

Plugins (skills, commands, agents, hooks, MCP servers) must keep working under `turbid run`,
including local-only runs, with a per-route choice of what loads and a visible context cost.

## Acceptance

- `turbid run` passes enabled claude.ai-synced plugins with `--plugin-dir` in proxied runs.
- `claude_plugins.claude_off` / `local_off` leave plugins out via `enabledPlugins` in `--settings`.
- `claude_plugins.local_mcp` adds that plugin's MCP servers (expanded, named
  `plugin_<plugin>_<server>`) to a local-only run's `--mcp-config`.
- Local-only runs cap the skill listing (`SLASH_COMMAND_TOOL_CHAR_BUDGET`) at a share of the
  window when it would not fit, unless `skill_listing = "full"`.
- `turbid plugins` lists, shows and toggles; `turbid doctor` warns at 15% of a window; TUI
  screen 6 Plugins toggles with `l`, `c`, `m`.

## Destination

Andrey's plugins work in every run, and he decides per route what a small local model pays for.

## Out of Scope

- MCP bundles (`.mcpb`, `.dxt`) in local-only runs — Claude Code extracts them itself; they still load in other runs.
- Servers needing `${user_config.*}` in local-only runs — only Claude Code can read those values, sensitive ones from its credential store.

### Task 1: Claude Code plugins per route

**Files:**
- Create: `crates/turbid-core/src/claude_plugins.rs`
- Modify: `crates/turbid-core/src/config.rs`
- Modify: `crates/turbid-core/src/lib.rs`
- Create: `crates/turbid-cli/src/plugins.rs`
- Modify: `crates/turbid-cli/src/main.rs`
- Modify: `crates/turbid-cli/src/run.rs`
- Modify: `crates/turbid-cli/src/doctor.rs`
- Modify: `crates/turbid-cli/src/commands.rs`
- Modify: `crates/turbid-cli/tests/cli.rs`
- Modify: `crates/turbid-tui/Cargo.toml`
- Modify: `crates/turbid-tui/src/app.rs`
- Modify: `crates/turbid-tui/src/lib.rs`
- Modify: `crates/turbid-tui/src/view.rs`
- Modify: `crates/turbid-tui/tests/snapshots.rs`
- Modify: `Cargo.lock`
- Create: `docs/claude-plugins.md`
- Create: `docs/claude-plugins.pt-BR.md`
- Create: `docs/validation/claude-plugins.md`
- Create: `docs/validation/claude-plugins.pt-BR.md`
- Create: `docs/plans/2026-12-12-claude-plugins.md`
- Modify: `docs/configuration.md`
- Modify: `docs/configuration.pt-BR.md`
- Modify: `docs/local-only.md`
- Modify: `docs/local-only.pt-BR.md`
- Modify: `docs/usage.md`
- Modify: `docs/usage.pt-BR.md`
- Modify: `README.md`
- Modify: `README.pt-BR.md`

- [x] **Step 1:** Inventory installed and synced plugins with their components and cost.
- [x] **Step 2:** Plan and apply per run kind in `turbid run`; `[claude_plugins]` config.
- [x] **Step 3:** `turbid plugins`, the doctor check, the TUI screen, docs and tests.
