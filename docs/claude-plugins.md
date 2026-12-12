# Claude Code plugins

> [Leia em português](claude-plugins.pt-BR.md)

Your Claude Code plugins (skills, slash commands, agents, hooks and MCP servers, such as
fleetmates) keep working under `turbid run`, including in a local-only run. Turbid never
changes a plugin. It decides, per route, which plugins Claude Code loads, which of their MCP
servers start when the model is local, and how much of a small local window the skill listing
may take.

Not to be confused with [Turbid's own plugins](plugins.md), the programs that hook into
routing.

## What happens in each kind of run

| Run | Skills, commands, agents, hooks | Plugin MCP servers | Synced plugins |
| --- | --- | --- | --- |
| Subscription (`turbid run`) | Claude Code loads them itself | Load as usual | Load as usual |
| API-key routing (`turbid run --api-key`) | Claude Code loads them itself | Load as usual | Passed by Turbid with `--plugin-dir` |
| Local-only (`turbid run --local`) | Claude Code loads them itself | Off, unless you name the plugin in `local_mcp` | Passed by Turbid with `--plugin-dir` |

Why the last two columns:

- **Synced plugins** are the ones you turn on for your claude.ai account; Claude Code loads them
  as `<name>@synced`. Claude Code does not load them in a session whose `ANTHROPIC_BASE_URL`
  points away from Anthropic, or with `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` set, and every
  proxied run does both. So Turbid passes each enabled synced plugin with `--plugin-dir`, and
  Claude Code loads it from the copy already on disk. Nothing is downloaded.
- **MCP servers** are off in a local-only run because the run starts Claude Code with
  `--strict-mcp-config`, which also drops plugin servers. A server can reach the network, so
  you choose them one plugin at a time. Turbid then adds that plugin's servers to the run's
  `--mcp-config`, with `${CLAUDE_PLUGIN_ROOT}`, `${CLAUDE_PLUGIN_DATA}` and
  `${CLAUDE_PROJECT_DIR}` filled in, under the name Claude Code itself gives them
  (`plugin_<plugin>_<server>`). Their tools keep the names the plugin's skills refer to.

Plugins that Claude Code's own settings turn off (`enabledPlugins`, `/plugin`) stay off in
every run. A list in `[claude_plugins]` can only leave out more.

## Choose what loads

```sh
turbid plugins                    # every plugin, where it loads, its MCP servers, its size
turbid plugins show fleetmates    # its skills, commands, agents, hooks and MCP servers
turbid plugins local legal off    # leave it out of local-only runs
turbid plugins claude seo off     # leave it out of runs that talk to Claude
turbid plugins mcp fleetmates on  # start its MCP servers in local-only runs
```

Each command writes your user config. The same toggles are on screen **6 Plugins** of the
dashboard (`turbid`): `l` local, `c` Claude, `m` local MCP, for the selected plugin. Changes
apply from the next `turbid run`.

```toml
[claude_plugins]
local_off = ["legal", "searchfit-seo"]  # left out of local-only runs
claude_off = []                         # left out of runs that talk to Claude
local_mcp = ["fleetmates"]              # MCP servers that start in local-only runs
skill_listing = "auto"                  # or "full"
listing_share = 5                       # percent of the local window, with "auto"
# listing_chars = 6000                  # a fixed cap instead
```

A name can be the plugin's name, its marketplace entry name or its full id
(`fleetmates@synced`). In a repo's `.turbid.toml` the table needs `turbid trust`, because
`local_mcp` starts programs.

When two plugins answer to the same name (the same plugin from two marketplaces, say), the
`turbid plugins` toggles save the full id instead, and a bare shared name in `local_mcp`
starts neither plugin's servers. The toggles write your user config; when a trusted
`.turbid.toml` sets the same list, it wins, and the toggle says so and exits with 1.

A synced plugin you turned off in your own Claude Code settings stays off in Turbid even if
a project's `.claude/settings*.json` turns it on: Turbid loads synced plugins itself with
`--plugin-dir`, past that switch. Turbid only reads plugin files that are regular files
inside the plugin directory, symlinks included.

## The context cost

Claude Code puts one line per skill, command and agent (`- plugin:name: description`) in every
request, before any work. A frontier model does not notice; an 8B model with a 40k window does.
With eleven plugins on, that listing alone was about 7k tokens, on top of the ~13k Claude Code
itself takes. `turbid plugins` shows the estimate per plugin (four characters a token), and
`turbid doctor` warns when the plugins take 15% or more of a local backend's configured
window.

Three ways to shrink it:

1. **Leave out what you do not use locally**: `turbid plugins local <name> off`. This is the
   only one that also removes the plugin's hooks.
2. **The listing cap** (`skill_listing = "auto"`, the default): in a local-only run, when the
   plugins' listing would take more than `listing_share` percent of the window, Turbid sets
   Claude Code's `SLASH_COMMAND_TOOL_CHAR_BUDGET` to that share (40960 tokens × 4 × 5% = 8192
   characters). Skills past the cap are listed by name only, without the description that
   tells the model when to use them. That is the tradeoff: smaller, but the model picks skills
   less well. Skills are still loaded only when used, as always.
3. **A fixed cap**: `listing_chars`, or `skill_listing = "full"` for none.

Hooks are the part Turbid cannot measure ahead: a `SessionStart` hook such as fleetmates' can
add text of any size when it runs. The start line names the plugins with such hooks.

## What the start line says

In a local-only run, `turbid run` says what loads before Claude Code starts:

```
turbid: plugins: fleetmates, productivity (~1046 tokens of 40960 of skill listing); left out by claude_plugins.local_off: legal
turbid: MCP servers of productivity stay off in a local-only run; `turbid plugins mcp <name> on` starts them
turbid: hooks of fleetmates add text to the context; its size is only known when they run
```

When `local_mcp` names a plugin with remote (`http`, `sse`) servers, a line lists their hosts:
what the local model sends them leaves your machine. That is your choice to make per plugin;
nothing of it goes to Anthropic.

## Limits

- **Servers that need plugin settings** (`${user_config.KEY}`, filled from what Claude Code
  stores, sensitive values in its credential store) never start in a local-only run. `turbid
  plugins show` and `turbid doctor` name them.
- **MCP bundles** (`.mcpb`, `.dxt`) are not read by Turbid; they still load in runs that are not
  local-only.
- **Remote servers with OAuth**: whether Claude Code reuses the sign-in it saved for the plugin's
  server when the same server comes from `--mcp-config` is not verified. If it asks again, sign
  in once from that run.
- **Subagents** a plugin's skills start (fleetmates' teammates, for example) run on the same
  local model in a local-only run.
- Turbid reads the plugin layout Claude Code documents (`installed_plugins.json`, the
  `synced/` folder, `enabledPlugins` in user, project and local settings). A plugin Claude
  Code loads from somewhere else, such as `--plugin-dir` you pass yourself, is not listed but
  still loads.
