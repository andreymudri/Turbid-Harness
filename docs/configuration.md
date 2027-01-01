# Configuration

> [Leia em português](configuration.pt-BR.md)

Turbid reads its policy from four layers. Each one can be partial: it only needs the keys it
changes.

## The four layers

Later layers win:

| # | Layer | Where | Typical content |
| --- | --- | --- | --- |
| 1 | Default | built into the binary | every key below, with the default shown |
| 2 | User | `~/.config/turbid/config.toml` (or `$TURBID_HOME/config/config.toml`) | backends, agents, tools, pricing |
| 3 | Repo | `.turbid.toml`, found from the current directory upwards | routes, mode, features |
| 4 | Live | set while running, from the TUI or `turbid feature ... --session-only` | a temporary toggle |

How layers combine:

- **Tables merge key by key.** A repo file that sets `[backends.qwen8b] url = "..."` changes only
  that URL; the model and context from your user file stay.
- **Arrays replace the whole array.** `routes`, `tools`, `match.class`, `privacy.local_only` and
  every other list are taken whole from the last layer that sets them; they are never appended.
- **Unknown keys are errors.** A typo such as `vualt = true` stops loading with a message naming
  the key and the file, rather than being ignored.
- **Syntax errors name the file and line.**

`turbid config explain` prints the effective value of every key and the layer it came from.

## Trust-gated keys

A repo file may always set `mode`, `auth`, `features`, `routes`, `privacy`, `escalation`,
`pricing`, `quota`, `probes`, `shadow`, `command_risk`, `prefix_cache` and `schema_dialects`. The keys below can run code or open connections, so in a repo file they are ignored
until you run `turbid trust` in that repo (ADR-017):

- `backends`
- `agents`
- `tools`
- `vault`
- `plugins`
- `proxy`
- `pin`
- `capture`
- `otel`
- `self_repair`
- `claude_plugins`
- the commands under `gates.rust`, `gates.ts`, `gates.python` and `gates.go`, and
  `gates.duplication_command`

Until it is trusted, a repo file also cannot relax safety settings below what your user config
and live settings give: it cannot turn `features.command_risk` off, lower `command_risk.action`
(`off` < `warn` < `block`) or turn `privacy.allow_summaries` on (those keys are ignored and
listed like the ones above), and its `privacy.local_only` and `command_risk.extra_tools` lists
add to yours instead of replacing them. Turning `features.privacy_routing` off in a repo file
leaves local-only content screened whenever another layer turned it on.

Trust is recorded against the file's content plus every tool manifest its `tools` entries pull
in from the repo (a listed file, or the `*.toml` files of a listed folder): when the file or one
of those manifests changes, or a manifest is added, it needs trusting again. The daemon checks
this each time it loads a repo's config, so an edit made while it runs is caught too. If you set
`features.repo_trust = false` in your user config (or live), repo files are trusted without that
step; a repo file cannot switch this off for itself.

## Every key

### Top level

| Key | Default | Meaning |
| --- | --- | --- |
| `mode` | `"auto"` | `auto` (route rules), `pin` (one target for the session) or `prefer-local` |
| `auth` | `"subscription"` | `subscription` (Claude Code logs in itself) or `api-key` (M2 proxy) |
| `tools` | `[]` | Paths to tool manifests: a `.toml` file or a directory of them |
| `pin` | none | The target every request goes to when `mode = "pin"`, such as `"claude:sonnet"` or `"local:qwen8b"`. A live pin (`turbid route pin`) overrides it |

### `[features]`

Every capability is a toggle (ADR-015). A feature that is off costs nothing at runtime.

| Key | Default | Meaning |
| --- | --- | --- |
| `local_agents` | `true` | `local_explore` / `local_review` and the delegation guidance |
| `repo_trust` | `true` | Gate repo-file keys behind `turbid trust` |
| `gpu_scheduler` | `true` | Priority queue per backend; pause backends on this machine while another process holds the GPU |
| `privacy_routing` | `false` | Keep `privacy.local_only` content local (M2) |
| `cache_sticky` | `true` | Prefer the backend that already holds the prompt cache |
| `quota_routing` | `true` | Take subscription quota into account (M2) |
| `tuner` | `true` | Propose routing changes as diffs, never apply them live |
| `self_repair` | `"manual"` | `off` or `manual`; `scheduled` is reserved and for now behaves like `manual` |
| `vault` | `true` | Re-expose vault-mcp read-only and ground `local_ask` in it |
| `socket_activation` | `true` | Allow systemd socket activation of the daemon |
| `self_update` | `"notify"` | Reserved: accepted but has no effect yet; update with `turbid update` |
| `otel` | `false` | OpenTelemetry export (M3) |
| `served_context` | `true` | Learn the context a local server really serves, cap the prompt limit to it (local tools and the chat size their prompts to it too), and flag answers that look truncated |
| `command_risk` | `true` | Rate every `Bash` tool call from a local model by what it could destroy, and act on `command_risk.action` |
| `schema_dialects` | `true` | Rewrite tool schemas to the JSON Schema keywords each local backend kind accepts, and learn the ones a backend rejects |
| `prefix_monitor` | `true` | Estimate how much of each local prompt the server's prefix cache could reuse, and name the cause of a miss |
| `quality_gates` | `false` | Give every `turbid run` the quality-gate hooks and coding rules ([gates.md](gates.md)); `turbid run --gates` does it for one run |
| `navigate` | `false` | Offer `browse` and `local_browse`, which use your Chrome through Turbid's extension ([navigate.md](navigate.md)). A repo file can turn it on only once trusted |

`served_context`, `command_risk`, `schema_dialects` and `prefix_monitor` are described in [reliability.md](reliability.md#served-context-and-truncation).

### `[backends.<name>]`

No backends by default; `turbid init` writes one for the server it finds.

| Key | Default | Meaning |
| --- | --- | --- |
| `kind` | required | `ollama`, `llama-cpp`, `vllm`, `sglang`, `lm-studio` (`lmstudio` is accepted too), `openai` (any server with OpenAI's `/v1/chat/completions`), `qe` (our own engine) or `anthropic` |
| `url` | required | `http://` or `https://` base URL of the server |
| `model` | none | Model name the server should use |
| `context` | none | Context window in tokens. Unset, Turbid follows what the server serves (Ollama `/api/ps`, llama.cpp `/props`); set, it caps Turbid at the smaller of it and the served window. See [reliability.md](reliability.md#served-context-and-truncation) |
| `slots` | `1` | How many requests it runs at once (at least 1; `qe` serves one at a time, so 1) |
| `enabled` | `true` | Set `false` to keep a backend declared but unused |
| `api_key_env` | none | Every kind but `anthropic`: environment variable whose value is sent as `Authorization: Bearer <key>` on every request, health checks included (nothing when unset or empty) |
| `trusted_remote` | `false` | A backend on another host that you control. Local-only content never goes to a backend that leaves this machine: an `anthropic` backend, an Ollama cloud model (`:cloud`, `-cloud`), or a URL that is not `localhost`, a loopback address or `unix:`. A backend with `ssh` counts as another host too. Set it to `true` to let local-only content go to such a host anyway; it does not apply to cloud models |
| `ssh` | none | Reach the server through an SSH tunnel: `user@host` or a `Host` alias from `~/.ssh/config`. The daemon runs `ssh -N -L` (no password prompts: use a key or an agent) and restarts it when it drops; `url` is then the server's `http://` address as seen from that host. See [Remote GPU boxes and qe](#remote-gpu-boxes-and-qe) |

#### Remote GPU boxes and qe

`qe` and `openai` backends speak OpenAI's chat completions: Turbid translates each request
and the streamed answer to and from Anthropic Messages, so the stream guard, escalation and
traces work as with any other backend. Images are not accepted, and thinking is not
requested. With no `model`, an `openai` backend uses the first model `/v1/models` lists; a
`qe` backend uses `qe`.

A backend is *on this machine* when its URL is `localhost`, a loopback address or `unix:`
and it has no `ssh`. Only those are held while another program uses the GPU
(`features.gpu_scheduler`): a DGX or any other box keeps serving while you game. When the
first local target of a route is paused or busy (all slots taken, work waiting), the router
moves on to the next local target in the route, and `turbid why` names where it went
(`using local:dgx (via ssh dgx)`).

```toml
# qe on this machine
[backends.qe]
kind = "qe"
url = "http://127.0.0.1:11500"

# vLLM on a DGX Spark, reached through ssh; the port stays closed on the network
[backends.dgx]
kind = "vllm"
url = "http://127.0.0.1:8000"     # as seen from the DGX
ssh = "dgx"                        # a Host in ~/.ssh/config
model = "Qwen/Qwen3-32B"
slots = 8
trusted_remote = true              # your box: local-only content may go there

# a datacenter server with an OpenAI-compatible API and a key
[backends.h100]
kind = "openai"
url = "https://gpu.example.com"
api_key_env = "H100_API_KEY"
slots = 16

[[routes]]
match.class = ["auxiliary", "compaction"]
to = ["local:qe", "local:dgx", "claude:haiku"]
```

`turbid doctor` checks each one: remote backends with their round-trip time, a 401 or 403
asking for `api_key_env`, and tunnelled backends through the running daemon (start it first).

### `[[routes]]`

No routes by default. The first matching route wins.

| Key | Default | Meaning |
| --- | --- | --- |
| `match.class` | `[]` | One class or a list: `main`, `subagent`, `workflow`, `compaction`, `auxiliary`, `mcp` |
| `match.agent_type` | none | Claude Code subagent type, such as `Explore` |
| `to` | required | Ordered targets: `local:<backend>` or `claude:<alias>`; must not be empty |

### `[agents.<name>]`

Local agents exposed over MCP (ADR-016), such as `explore` and `review`.

| Key | Default | Meaning |
| --- | --- | --- |
| `backend` | required | Name of a key of `backends` |
| `tools` | `["read", "grep", "glob"]` | Subset of `read`, `grep`, `glob`, `list`, `vault_search` |
| `max_steps` | `12` | Step budget, 1 to 64 |

### `[privacy]`

| Key | Default | Meaning |
| --- | --- | --- |
| `local_only` | `[]` | Globs, `vault:<glob>` or `tag:<name>` that must stay local (ADR-019) |
| `allow_summaries` | `false` | Let `local_summarize`, and local agent runs that read local-only content, return their answer to Claude, and let `local_ask` ground its answer in local-only vault notes (answers quoting fingerprinted content are still withheld) |

A path glob matches repo-relative paths (`secrets/**`); a glob without `/`, such as `*.pem`,
also matches that file name in any folder. `vault:<glob>` matches vault note paths and
`tag:<name>` matches notes with that tag, with or without `#`, in any case.

### `[proxy]`

The local Anthropic-compatible proxy Claude Code talks to in API-key mode (`auth = "api-key"`).

| Key | Default | Meaning |
| --- | --- | --- |
| `listen` | `"127.0.0.1:4791"` | Loopback `host:port` the proxy listens on (`127.0.0.1`, `[::1]` or `localhost`) |
| `upstream` | `"https://api.anthropic.com"` | Anthropic API base URL for `claude:` targets |
| `api_key_env` | `"ANTHROPIC_API_KEY"` | Environment variable that holds the Anthropic API key |
| `models.haiku` | none | Model id for Haiku: what Claude Code's Haiku alias is set to, and what the proxy sends to Anthropic when a `claude:haiku` target serves a request for another family |
| `models.sonnet` | none | Model id the proxy sends to Anthropic for a `claude:sonnet` target serving another family |
| `models.opus` | none | Model id the proxy sends to Anthropic for a `claude:opus` target serving another family |
| `haiku_model` | none | Older name of `models.haiku`, still read when `models.haiku` is not set |

A family without a model set gets the newest model of that family in Anthropic's
`GET /v1/models` list (which lists newest first; the daemon keeps it for an hour), and when the
list cannot be read, `claude-haiku-4-5`, `claude-sonnet-4-5` or `claude-opus-4-5`.
`turbid config check` reports an empty model id or one with spaces, and a `haiku_model` that
differs from `models.haiku`. The whole `[proxy]` table, `models` included, is ignored in an
untrusted repo file.

### `[quota]`

Quota-aware routing (ADR-020), active while `features.quota_routing` is on. Once the used
share of Anthropic's rate-limit window reaches `threshold`, requests of the listed classes try
their local targets before their Claude targets.

| Key | Default | Meaning |
| --- | --- | --- |
| `threshold` | `0.8` | Share of the window, from `0.0` to `1.0` |
| `classes` | `["auxiliary", "compaction", "subagent"]` | Request classes that move local first |

### `[probes]`

Admission probes: a short suite of requests per class (`auxiliary`, `compaction`,
`subagent`) that a local target must pass before it is routed that class.

| Key | Default | Meaning |
| --- | --- | --- |
| `required` | `true` | Skip a local target for a class until it has a passing scorecard for it. A pinned target is not held to its probes |
| `max_age_days` | `14` | A scorecard older than this counts as missing (at least 1) |

### `[escalation]`

| Key | Default | Meaning |
| --- | --- | --- |
| `max_bad_tool_calls` | `2` | Bad tool calls a local agent may make before it stops |
| `cooloff_turns` | `3` | Turns before a target that escalated is tried again (M3) |
| `max_repeats` | `3` | The same tool call this many times in a row is a loop; `0` turns the check off |
| `loop_window` | `200` | Characters of recent answer text searched for a repeated passage; `0` turns the text-loop check off |
| `loop_repeats` | `3` | Repeats of one 40-character passage within `loop_window` that make a loop (at least 2) |

### `[plugins]`

Hook commands (M3). The four hook lists default to `[]`.

| Key | Default | Meaning |
| --- | --- | --- |
| `route`, `request`, `stream_end`, `event` | `[]` | Plugin executables for each hook |
| `budget_ms` | `20` | Milliseconds any hook call (`route`, `request`, `stream_end`) may take before its answer is ignored (at least 1); `event` notifications are not waited for |

### `[claude_plugins]`

Which Claude Code plugins load in each kind of run; see [claude-plugins.md](claude-plugins.md).
Names can be a plugin's name, its marketplace entry name or its id (`name@origin`).

| Key | Default | Meaning |
| --- | --- | --- |
| `claude_off` | `[]` | Plugins left out of runs that talk to Claude |
| `local_off` | `[]` | Plugins left out of local-only runs |
| `local_mcp` | `[]` | Plugins whose MCP servers start in local-only runs |
| `skill_listing` | `"auto"` | `auto` caps the skill listing of a local-only run at `listing_share` of the window when the plugins' listing would not fit in it; `full` never caps it |
| `listing_share` | `5` | Percent of the local window the listing may take with `auto` (1 to 100) |
| `listing_chars` | unset | A fixed cap in characters for local-only runs, over `skill_listing` |

### `[vault]`

| Key | Default | Meaning |
| --- | --- | --- |
| `command` | `["npx", "-y", "@andreymudri/vault-mcp"]` | Starts vault-mcp over stdio |
| `path` | none | Vault folder, for the read-only fallback search |
| `learn_domain` | `"turbid"` | Domain used for vault notes about Turbid |
| `learn` | `false` | File learnings with `vault_learn` under `learn_domain` (M3). Off: nothing is written to the vault |

### `[capture]`

The capture store shadow replay reads from (M3). Off by default; when on, request bodies and
Claude's answers are kept on disk in files only you can read (0600).

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | Keep Claude-served request bodies and answers per class |
| `max_per_class` | `200` | Newest captures kept per request class (at least 1) |

### `[shadow]`

When a shadow replay counts as evidence for routing a class to a local target (M3). The tuner
never proposes sending a class to a local target first without a passing run, whatever
`probes.required` says.

| Key | Default | Meaning |
| --- | --- | --- |
| `min_agreement` | `0.9` | Share of replayed requests the local answer must agree on, from `0.0` to `1.0` |
| `min_samples` | `20` | Fewest replayed requests a run needs to count (at least 1) |

### `[otel]`

OpenTelemetry export, used when `features.otel` is on (M3, ADR-023).

| Key | Default | Meaning |
| --- | --- | --- |
| `endpoint` | `"http://127.0.0.1:4318/v1/traces"` | OTLP/HTTP traces endpoint, `http://` or `https://` |
| `headers_env` | none | Name of an environment variable holding extra request headers as `key=value,key2=value2` |
| `service_name` | `"turbid"` | The `service.name` resource attribute |

### `[gates]`

The quality gates, used when `features.quality_gates` is on or with `turbid run --gates`. See
[gates.md](gates.md).

| Key | Default | Meaning |
| --- | --- | --- |
| `max_blocks` | `3` | Consecutive Stop blocks after which the Stop goes through with a `gate_forced_release` incident |
| `budget_factor` | `2.0` | A diff over this many times the task's `estimate_lines` blocks the Stop |
| `stop_timeout_s` | `600` | How long the Stop's check, test and review steps may run together (the findings baseline too) |
| `post_timeout_s` | `30` | How long the formatter and the linter after a write may each run; over it they only warn |
| `reviewer` | `"auto"` | Who answers the simplification review: `auto`, `local`, `claude` or `off` |
| `duplication` | `true` | Look for duplicated code at Stop |
| `duplication_command` | none | A duplication command (`{files}`) instead of jscpd through `npx`; needs `turbid trust` in a repo file |
| `rust`, `ts`, `python`, `go` | detected | Tables of `fmt`, `lint`, `check`, `test` and `dead_code` commands (`{file}`, `{files}`), each replacing the detected default; need `turbid trust` in a repo file |

### `[auto]`

When Turbid stops an auto mode run. See [auto-mode.md](auto-mode.md). A repo file may lower these
limits; raising them needs `turbid trust`.

| Key | Default | Meaning |
| --- | --- | --- |
| `max_hours` | `8` | Hours after your last message; `turbid run --auto --max-hours N` sets it for one run |
| `max_denials_in_a_row` | `3` | Denied calls with no allowed one in between |
| `max_denials` | `20` | Denied calls in the whole run |
| `merge` | `true` | Claude may merge the run's own PR once the gates and the checks on GitHub pass. A repo file may turn it off; turning it back on needs `turbid trust` |

### `[self_repair]`

How `turbid improve` drafts a fix (M3, ADR-013).

| Key | Default | Meaning |
| --- | --- | --- |
| `repo` | none | A git checkout of Turbid-Harness the fix branches are made in |
| `claude` | `["claude"]` | The `claude` command, program first, run headless with `-p` |
| `max_turns` | `40` | `--max-turns` for the headless session (at least 1) |
| `base` | `"main"` | Branch the fix branch starts from |

### `[command_risk]`

The risk check on shell commands a local model writes, used when `features.command_risk` is
on. See [reliability.md](reliability.md#command-risk).

| Key | Default | Meaning |
| --- | --- | --- |
| `action` | `"block"` | `block` replaces a destructive call with a notice to Claude Code; `warn` lets it through and marks the trace; `off` skips the check. A `caution` call is only marked, under `block` too |
| `extra_tools` | `[]` | More tool names to check like Claude Code's `Bash`; their input must carry the command in a `command` string |

### `[prefix_cache]`

The prefix-cache miss monitor, used when `features.prefix_monitor` is on. See
[reliability.md](reliability.md#prefix-cache).

| Key | Default | Meaning |
| --- | --- | --- |
| `min_missed_tokens` | `1024` | A request must have at least this many estimated tokens to reprocess before a miss is reported with a cause |

### `[schema_dialects]`

Tool-schema rewriting per backend kind, used when `features.schema_dialects` is on. See
[reliability.md](reliability.md#schema-dialects).

| Key | Default | Meaning |
| --- | --- | --- |
| `describe_dropped` | `true` | When a constraint such as `pattern`, `format` or `minItems` is dropped, append it as a hint to the property's `description`, for example `(must match pattern ^a)` |

### `[chat]`

The chat of `turbid run`.

| Key | Default | Meaning |
| --- | --- | --- |
| `recap_after_min` | `15` | Minutes away from the terminal after which, on return, a local model sums up where the session stopped (`/recap`). `0` turns it off |
| `status_items` | `["route", "model", "mode", "goal", "loop", "context", "usage", "activity", "hints"]` | Which status bar items show, in this order. A list set before `goal` or `loop` existed must add it to show the active `/goal` or `/loop`. Leaving out `hints` hides the key hints; a hint about what a key does right now (a permission prompt, quitting) still shows. An unknown or repeated item is an error |

`[chat.keys]` moves chat actions to other keys. Each key is `[ctrl+][alt+][shift+]<key>`, where
`<key>` is one character, `f1`–`f12`, `tab`, `space`, `home`, `end`, `pageup` or `pagedown`:

```toml
[chat.keys]
route = "f5"
stash = "alt+s"
```

| Action | Default | Action | Default |
| --- | --- | --- | --- |
| `route` | `ctrl+t` | `stash` | `ctrl+s` |
| `history` | `ctrl+r` | `undo` | `ctrl+_` |
| `find` | `ctrl+f` | `cut_to_end` | `ctrl+k` |
| `details` | `ctrl+o` | `paste_cut` | `ctrl+y` |
| `panel` | `alt+p` | `editor` | `ctrl+g` |
| `manage` | `f2` | `image` | `ctrl+v` (`alt+v` on Windows) |

An unknown action, a key that does not parse, two actions on one key, or one of the chat's
fixed keys is an error: Ctrl+C/D/Z/J/A/E/U/W, Ctrl+M/I/[/H (terminals send them as Enter,
Tab, Esc and Backspace), Alt+B/F/,/./</>, and any key without Ctrl or Alt
except F1–F12. `turbid config check` reports these; the chat starts with the defaults and a
warning.

### `[pricing]`

What a local call would have cost on a Sonnet-class Claude model, used for the "cost avoided"
figures. Adjust it to the model you compare against.

| Key | Default | Meaning |
| --- | --- | --- |
| `reference_input_per_mtok` | `3.0` | USD per million input tokens |
| `reference_output_per_mtok` | `15.0` | USD per million output tokens |

## Checks

Beyond the schema, a loaded config is checked for:

- route targets that are empty, or that name a `local:<backend>` not in `backends`;
- agents whose `backend` is not in `backends`;
- `slots` of 0;
- backend URLs that are not `http://` or `https://`, an `https://` URL with `ssh` (the tunnel
  carries plain HTTP), an `ssh` that is empty or starts with `-`, and a `qe` backend with
  `slots` above 1;
- `max_steps` outside 1 to 64;
- agent tools outside `read`, `grep`, `glob`, `list`, `vault_search`;
- a `pin` that names a `local:<backend>` not in `backends`;
- a `proxy.listen` that is not a loopback `host:port`;
- a `proxy.upstream` that is not `http://` or `https://`, or an empty `proxy.api_key_env`;
- a `quota.threshold` outside `0.0` to `1.0`;
- a `probes.max_age_days` of 0;
- a `capture.max_per_class` of 0;
- a `shadow.min_agreement` outside `0.0` to `1.0`, or a `shadow.min_samples` of 0;
- an `otel.endpoint` that is not `http://` or `https://`, or an empty `otel.headers_env` or
  `otel.service_name`;
- a `self_repair.claude` with no program, a `self_repair.max_turns` of 0, or a
  `self_repair.base` that is empty or contains spaces;
- a `plugins.budget_ms` of 0.

Each problem is reported on its own line, for example
`routes[1].to[0]: unknown backend "spark2"`.

## Example

This repo file sends background work to an 8B model today and is ready for a second local
backend later. Its `backends`, `agents` and `plugins` take effect only after `turbid trust`.

```toml
mode = "auto"                 # auto | pin | prefer-local

[features]                    # ADR-015: every capability can be toggled
local_agents = true
repo_trust = true
gpu_scheduler = true
privacy_routing = true
cache_sticky = true
quota_routing = true
tuner = true                  # proposals only, never live changes
self_repair = "manual"        # off | manual | scheduled
vault = true
otel = false
served_context = true
command_risk = true
schema_dialects = true
prefix_monitor = true

[backends.qwen8b]
kind = "ollama"
url = "http://127.0.0.1:11434"
model = "richardyoung/qwen3-8b-abliterated:Q4_K_M"
# no `context`: follow the window Ollama serves (Modelfile num_ctx or OLLAMA_CONTEXT_LENGTH)
slots = 1

[backends.spark]              # future DGX Spark, disabled until it exists
kind = "vllm"
url = "http://spark.lan:8000"
model = "qwen3.6-27b"
slots = 4
enabled = false

[[routes]]
match = { class = ["auxiliary", "compaction"] }
to = ["local:qwen8b", "claude:haiku"]

[[routes]]
match = { class = "subagent", agent_type = "Explore" }
to = ["local:spark", "claude:sonnet"]

[[routes]]
match = { class = "main" }
to = ["claude:opus"]

[agents.explore]              # ADR-016, a local agent exposed over MCP
backend = "qwen8b"
tools = ["read", "grep", "glob", "vault_search"]
max_steps = 12

[privacy]                     # ADR-019
local_only = ["secrets/**", "vault:01-raw/**", "tag:private"]

[escalation]
max_bad_tool_calls = 2
cooloff_turns = 3

[command_risk]                # a destructive Bash call from a local model is blocked
action = "block"              # block | warn | off
extra_tools = ["shell"]       # an MCP tool that also runs a `command`

[prefix_cache]
min_missed_tokens = 2048      # report only misses that cost 2048 tokens or more

[schema_dialects]
describe_dropped = true       # keep a dropped constraint as a hint in the description

[plugins]                     # ignored until `turbid trust` (ADR-017)
route = ["~/.config/turbid/plugins/office-hours"]
```

### `[navigate]`

Ignored in a repo file until `turbid trust`.

| Key | Default | Meaning |
| --- | --- | --- |
| `allow_remote_backend` | `false` | Let `local_browse` run on a backend off this machine, which sends it the text of the pages it visits |

## Commands

| Command | What it does |
| --- | --- |
| `turbid config check` | Loads every layer and prints each problem; exits 1 when there is one |
| `turbid config explain` | Prints the effective value of each key and the layer it came from |
| `turbid config schema` | Prints the JSON Schema, for editor completion (for example with taplo) |
| `turbid gates check [--base <ref>] [--task <file>] [--strict]` | Runs the quality gates' Stop checks on the working tree; exits 1 on a block |
| `turbid navigate install\|uninstall\|status` | Sets up, removes or checks the browser extension |
| `turbid gates report [--days N]` | Sums up what the quality gates did |

To get completion in `.turbid.toml`, save the schema and point taplo at it:

```sh
turbid config schema > ~/.config/turbid/schema.json
```
