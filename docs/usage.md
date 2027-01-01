# Using turbid

> [Leia em português](usage.pt-BR.md)

This guide walks through installing turbid, pointing it at a local model server, and using it
with Claude Code. For every config key, see [configuration.md](configuration.md). To route each
of Claude Code's requests to a local model or to Claude with an Anthropic API key, see
[api-key-mode.md](api-key-mode.md). The stream guard, incidents, `turbid improve`, shadow replay
and OpenTelemetry export are in [reliability.md](reliability.md); plugins are in
[plugins.md](plugins.md).

## What you need

- Linux or Windows (x64; see [windows.md](windows.md)) with Node.js to install turbid from npm, or a Rust toolchain (1.97 or newer) to build
  it from source.
- A local model server: [Ollama](https://ollama.com) on `http://127.0.0.1:11434`, a
  llama.cpp server on `http://127.0.0.1:8080`, [vLLM](https://docs.vllm.ai) on `:8000`,
  [SGLang](https://docs.sglang.ai) on `:30000` or [LM Studio](https://lmstudio.ai) on `:1234`,
  with at least one model available.
- [Claude Code](https://docs.anthropic.com/en/docs/claude-code), logged in with your
  subscription. Turbid starts it for you and never changes its login.

## Install

```sh
npm i -g @andreymudri/turbid
```

This installs a prebuilt, statically linked `turbid` binary for Linux or Windows x64; npm links it on
your `PATH`. On Linux no Node runs when you use it. To build from source instead:

```sh
cargo install --path crates/turbid-cli
```

This builds the `turbid` binary into `~/.cargo/bin`.

### Update: `turbid update`

`turbid update --check` prints your version and the latest one on npm. `turbid update` installs
the latest with `npm install -g @andreymudri/turbid@<version>`, checks that the binary now
reports it, and then stops the daemon if it is idle, so the next `turbid run` (or the systemd
socket) starts the new version. A daemon still serving requests is left running, with a note to
run `turbid daemon stop` once they finish.

If you update with `npm install -g` yourself, the old daemon goes on running. `turbid run` and
`turbid doctor` say so until you stop it.

It only updates an npm install. A binary built with `cargo install` is left alone: the command
says where it is and how to switch to npm or rebuild. It never runs `sudo`; when npm cannot
write its global folder, fix npm's prefix instead.

## Set up: `turbid init`

```sh
turbid init
```

`init` probes Ollama on `127.0.0.1:11434`, llama.cpp on `127.0.0.1:8080`, vLLM on `:8000`,
SGLang on `:30000` and LM Studio on `:1234`, picks the largest
model it finds (a loaded model wins), and writes `~/.config/turbid/config.toml` with one backend
and the `explore` and `review` agents bound to it. The file is commented block by block.

| Flag | What it does |
| --- | --- |
| `--yes`, `-y` | Accept the detected server and model without asking |
| `--detect-url <URL>` | Probe this server instead of the default addresses |
| `--force` | Replace an existing `config.toml` (and `.turbid.toml` with `--repo`); without it `init` refuses to overwrite |
| `--repo` | Also write a starter `.turbid.toml` in the current directory, with a route for background work |
| `--install-skill` | Also copy the delegation skill to `~/.claude/skills/turbid-delegate/SKILL.md` |
| `--systemd` | Also install `turbid.socket` and `turbid.service` to `~/.config/systemd/user/` (see [systemd](#systemd)) |

If no server answers, `init` stops with an error that names the addresses it tried; start your
server or pass `--detect-url`.

## Check the setup: `turbid doctor`

```sh
turbid doctor
```

`doctor` prints one line per check, marked `✓`, `!` or `✗` (or `ok`, `warn` and `FAIL` when
`NO_COLOR` is set or the output is not a terminal):

- the config parses and `turbid config check` finds no problems;
- whether a repo `.turbid.toml` applies, and whether it needs `turbid trust`;
- each enabled backend: healthy, model present, served context of at least 16384 tokens (Ollama
  serves 4k by default below 24 GiB of VRAM; set `OLLAMA_CONTEXT_LENGTH` or the Modelfile's
  `num_ctx`), where an Ollama window comes from (the Modelfile's `num_ctx`, or
  `OLLAMA_CONTEXT_LENGTH` and Ollama's default), a `context` above what the model was trained
  for, and `OLLAMA_NUM_PARALLEL` against `slots`;
- with `features.served_context` on, for each Ollama and llama.cpp backend, the context it
  really serves: `doctor` sends it a real 1-token request (which loads the model if needed, so
  it can take up to 60 s), then reads the served context, because a model loaded by an earlier
  request can serve less than the config says. Below the backend's `context` it warns, and the
  `fix:` line under the warning is the change to make on the server (see the example below).
  Above it, it warns that `context` caps Turbid lower than the server, and `--fix` removes
  `context` from your user file so Turbid follows the server;
- the GPU, and any other process holding it;
- `claude` on `PATH` and its version;
- an `ANTHROPIC_BASE_URL` in `~/.claude/settings.json`, which conflicts with subscription mode;
- vault-mcp, when `features.vault` is on, and that it takes a learning when `vault.learn` is on
  (it asks for a preview, which writes nothing);
- `self_repair.repo`, when it is set: a git checkout of Turbid-Harness for `turbid improve`;
- with `features.otel`, whether a collector answers at `otel.endpoint` (a warning only);
- every executable in `[plugins]` exists and may be run;
- the daemon, and whether the systemd units are installed;
- in API-key mode (`auth = "api-key"`): the API key's variable is set, the proxy listens, and
  every local target the routes use has a fresh scorecard.

For an Ollama backend configured with `context = 16384` whose server serves 4096 tokens, the
two context checks print (here without a terminal):

```
warn backend qwen: served context: 4096 tokens, less than backends.qwen.context = 16384; longer prompts are cut
     fix: restart Ollama with `OLLAMA_CONTEXT_LENGTH=16384 ollama serve`, or put `PARAMETER num_ctx 16384` in the model's Modelfile and `ollama create` it (the Modelfile wins); a num_ctx sent only when the model is loaded does not survive requests through the Anthropic-compatible endpoint
warn backend qwen: serves 4096 tokens; Ollama defaults to 4k context below 24 GiB VRAM; set OLLAMA_CONTEXT_LENGTH or the Modelfile's num_ctx
     fix: restart Ollama with OLLAMA_CONTEXT_LENGTH=16384 or more (or set PARAMETER num_ctx in the Modelfile), and leave backends.qwen.context unset to follow it
```

And for one whose server was raised to 40960 tokens while the config still says 32768:

```
warn backend qwen: served context: 40960 tokens, but backends.qwen.context = 32768 caps Turbid at 32768
     fix: remove backends.qwen.context to follow what the server serves, or raise it to 40960
warn backend qwen: serves 40960 tokens (from the Modelfile's num_ctx) but backends.qwen.context says 32768
     fix: remove backends.qwen.context from ~/.config/turbid/config.toml, so Turbid follows the 40960 tokens the server serves (`turbid doctor --fix`)
```

`--fix` never lowers `context`: Turbid already uses the smaller of it and the served window. It
removes `context` from your user file when the server serves more (not when a repo file sets
it). To get a larger window, make the change on the server, as the first `fix:` line says (for
llama.cpp it is `llama-server -c <context × slots>`), then run `doctor` again. Why a short window matters is in
[reliability.md](reliability.md#served-context-and-truncation).

It exits with code 1 when any line is a failure. Every warning or failure with a safe fix prints
it on a `fix:` line under it. `turbid doctor --fix` offers those fixes one by one with a y/N
prompt, and `turbid doctor --fix --yes` applies them all. The safe fixes are: writing a starter
config, removing a backend `context` that caps a larger served window, trusting a repo file (after
showing its content), and installing the systemd units. `doctor` never edits
`~/.claude/settings.json`; for that conflict it prints the exact line to remove.

## Run Claude Code with turbid: `turbid run`

```sh
turbid run
turbid run -- --continue              # the newest session of this folder
turbid run -- --resume <session-id>   # anything else after `--` goes to claude unchanged
```

Use `turbid run` where you would type `claude`. It opens Turbid's own chat, which drives
Claude Code headless; the keys, commands, route switching and measured targets are in
[chat.md](chat.md). `turbid run --claude-ui` opens Claude Code's own interface instead. Either
way it:

1. connects to the turbid daemon, or starts one in the background (its log goes to
   `~/.local/share/turbid/daemon.log`; past 10 MB it moves to `daemon.log.1` when the daemon
   starts);
2. writes an MCP config that registers `turbid mcp` and a settings file that sets turbid's
   status line;
3. writes turbid's Claude Code plugin (the `/turbid:*` slash commands, see
   [Slash commands](#slash-commands-in-claude-code)) to `~/.local/share/turbid/claude-plugin/`
   and passes it with `--plugin-dir`, unless you pass `--no-plugin`;
4. starts `claude` with those files and with the delegation skill appended to the system
   prompt (skipped when `features.local_agents` is off);
5. restarts the daemon if it dies while Claude Code runs, and records an incident when that
   happens;
6. exits with Claude Code's exit code. The daemon keeps running; `turbid daemon stop` stops it.

`claude` is taken from `PATH`, or from `TURBID_CLAUDE_BIN` when that is set.
`turbid run --dry-run` prints the exact `claude` command line and the two generated files,
without starting or writing anything.

`turbid run --api-key` (or `auth = "api-key"` in the config) starts Claude Code in API-key
mode instead: it talks to turbid's proxy, which sends each request to a local model or to
Claude by your routes. See [api-key-mode.md](api-key-mode.md).

The status line at the bottom of Claude Code shows whether turbid's daemon answers, the local
backend, how many local calls ran today and the estimated cost they saved, then, when there
are any, the sessions escalated to Claude and the open incidents, for example
`· 1 escalated to Claude (subagent 2 turns left) · 3 open incidents`. It shows
`turbid: no daemon` when no daemon answers.

## Slash commands in Claude Code

`turbid run` loads a small Claude Code plugin named `turbid` with five slash commands. Each one
runs a `turbid` command and has Claude report the result; they may only run `turbid` itself.
`turbid run` writes them with the absolute path of the turbid it was started from, so they work
even when turbid is not on Claude Code's `PATH`.

| Command | Runs |
| --- | --- |
| `/turbid:status` | `turbid statusline`: the local backend, local calls today, escalations and open incidents |
| `/turbid:why [trace-id]` | `turbid why`: where a request went and why (the latest without an id) |
| `/turbid:pin <target>` | `turbid route pin <target>` (API-key mode) |
| `/turbid:local [backend]` | `turbid route local [backend]` (a live local pin; `turbid run --local` is safer, see [local-only.md](local-only.md)) |
| `/turbid:auto` | `turbid route auto`: back to routing by the rules (API-key mode) |
| `/turbid:proposals` | `turbid proposals list`; approving or rejecting stays with you |

`turbid run --no-plugin` starts Claude Code without them.

## The dashboard: `turbid`

Run `turbid` with no command to open the TUI. It has six screens: Overview (backends, the
proxy address, active pins, escalations with their turns left, and the open-incident count),
Traffic (requests, with the rule, reason and guard verdict of the selected one), Probes (each
local target's pass or fail per class, and its age), Proposals (the tuner's proposals, with the
selected one's rationale, evidence and diff, and the shadow run a proposal cites), Incidents
(kind, title, count, last seen and state; the selected one's versions, trace id and redacted
fixture) and Plugins (your Claude Code plugins, where each loads, its MCP servers and its
context cost; see [claude-plugins.md](claude-plugins.md)).

| Key | Action |
| --- | --- |
| `1` / `2` / `3` / `4` / `5` / `6` | Overview / Traffic / Probes / Proposals / Incidents / Plugins |
| `Tab` / `Shift-Tab` | Next / previous screen |
| `↑` `↓` or `j` `k` | Select a request (Traffic) |
| `PgUp` `PgDn`, `Home` `End` or `g` `G` | Jump through the list (Traffic) |
| `/` | Filter requests (Traffic); `Enter` keeps the filter, `Esc` clears it |
| `↑` `↓` | Select a target (Probes), a proposal (Proposals) or an incident (Incidents) |
| `r` | Re-probe the selected target (Probes) |
| `a` / `x`, then `y` | Approve / reject the selected open proposal (Proposals); any other key cancels |
| `d`, then `y` | Dismiss the selected open or drafted incident (Incidents); any other key cancels |
| `i` | Show the `turbid improve <id>` command for the selected incident (Incidents); the TUI never runs it |
| `PgUp` `PgDn` | Scroll the incident detail (Incidents) |
| `l` / `c` / `m` | Load the selected plugin in local-only runs / in Claude runs, or start its MCP servers locally, or undo it (Plugins); saved to `config.toml` |
| `p` | Pause local models (Claude does the work), or resume them |
| `r` | Refresh now (other screens) |
| `Esc` | Dismiss an error |
| `?` | Help; any key closes it |
| `q` or `Ctrl-C` | Quit |

## The MCP tools

`turbid run` registers `turbid mcp` as an MCP server in Claude Code. It offers:

| Tool | Arguments | What it does |
| --- | --- | --- |
| `local_ask` | `prompt`, optional `backend` | One self-contained question to the local model. With the vault on, the answer is grounded in cited vault notes. |
| `local_summarize` | `text` or `path`, optional `focus` | Summarizes a text or a repo file. |
| `local_explore` | `question` | A local agent searches the repo with read-only tools and answers with `path:line` citations. |
| `browse`, `local_browse` | `steps`; `task` | Use your Chrome, only with `features.navigate` on: see [navigate.md](navigate.md). |
| `local_review` | `diff` or `paths`, optional `checklist` | A local agent does a first-pass review, one finding per line. |

`local_explore` and `local_review` end their answer with a line such as
`— local:qwen3-8b, 2 steps, 840 ms`. They are offered only while `features.local_agents` is on.
With `features.vault` on, the vault's read-only tools are offered too, under their own names.

Small local models sometimes write a tool call as text instead of a real tool call, for example
`<tools>{"name": "glob", "arguments": {...}}</tools>`, `<tool_call>...</tool_call>` or a fenced
`json` block holding `{"name": ..., "arguments": ...}`. The agent repairs such calls (only for
the tools it offered), runs them and carries on; the footer then reads
`— local:qwen3-8b, 3 steps, 1 repaired, 1200 ms`, where `1 repaired` is how many tool calls
were recovered from text. An embedded call that is not valid JSON counts as a bad tool call
(`escalation.max_bad_tool_calls`). Repairs happen inside the agent, so they do not change the
traces: each model call keeps its own trace and verdict.

The agents' `grep` tool answers in a structured form that saves the local model's context:
matches are grouped under a `path:` header, and after a match the agent sees the definition it
sits in (the nearest less-indented `fn`, `class`, `def`, `function`, `func`, method or type
line above it, for Rust, Python, JavaScript/TypeScript, Go, Java, C# and C/C++ files), printed
again only when it changes:

```
src/cache.rs:
  2:     entries: Vec<u32>,
    in pub struct Cache { (L1)
  11:         self.entries.clear();
    in pub fn evict(&mut self) { (L10)
  (1 more matches on lines already shown)
src/load.py:
  1: def load(entries):
  2:     return [e for e in entries]
    in def load(entries): (L1)
```

Within one agent run, a match on a line an earlier `read` or `grep` already returned is not
printed again but counted: line 7 of `src/cache.rs` had been read before this search. At most
200 matches are printed.

When the daemon is not running, every tool answers
``turbid daemon is not running; start it with `turbid run` ``. When local work is paused, the
answer tells Claude to do that step itself.

### Your own tools

A tool manifest is a TOML file that declares one more MCP tool answered by the local model.
Turbid loads every `*.toml` in `~/.config/turbid/tools/` and the paths listed in the top-level
`tools` key:

```toml
name = "commit_msg"
description = "Write a commit message for a diff."
system = "You write Conventional Commits."         # optional
prompt = "Write a commit message for:\n{{diff}}"   # {{param}} is replaced by the argument
params = [{ name = "diff", description = "The diff", required = true }]
agent = false                                      # true runs the agent loop with `tools`
tools = []                                         # read, grep, glob, list, vault_search
```

## Every local call is traced

```sh
turbid traces                          # the 20 latest calls
turbid traces --origin local_explore --since 1h
turbid traces --json --limit 100
```

Filters: `--origin`, `--target` (such as `local:qwen3-8b`), `--verdict` (`ok`, `repaired`,
`failed`, `escalated`, `paused`) and `--since` (`30m`, `1h`, `2d`, `1w` or Unix milliseconds).
Traces hold metadata only (timing, tokens, verdict), never prompt or response text. They need a
running daemon. In API-key mode every request through the proxy is traced too, with origin
`proxy`; `turbid why [trace-id]` explains where one went and why.

## Claude Code plugins

| Command | What it does |
| --- | --- |
| `turbid plugins [list\|show <name>]` | Your Claude Code plugins, where each loads, their MCP servers and size ([claude-plugins.md](claude-plugins.md)) |
| `turbid plugins local\|claude\|mcp <name> on\|off` | Load a plugin in local-only or Claude runs, or start its MCP servers in local-only runs |

## Routing commands (API-key mode)

| Command | What it does |
| --- | --- |
| `turbid route pin <target> [--session S]` | Send every request (or one session's) to a target, until `route auto` or a daemon restart |
| `turbid route auto [--session S]` | Go back to routing by the rules |
| `turbid why [trace-id]` | Explain where a request went and why (the latest without an id) |
| `turbid probe <local:backend>` | Run the admission probes against a local target and print each case |
| `turbid probes` | The latest scorecard of every probed target |
| `turbid tune` | Run the tuner now |
| `turbid proposals [list\|show <id>\|approve <id>\|reject <id>]` | Review the tuner's config proposals |

All of them need a running daemon. The details are in [api-key-mode.md](api-key-mode.md).

## Incidents, self-repair and shadow replay

| Command | What it does |
| --- | --- |
| `turbid incidents [list\|show <id>\|dismiss <id>]` | List incidents (things turbid failed to handle), show one with its redacted fixture, or dismiss one. Works without a daemon |
| `turbid improve [ids…] [--all] [--dry-run] [--yes]` | Draft a fix pull request for an incident with headless Claude Code in a separate worktree; never merges |
| `turbid shadow <local:backend> --class <class> [-n N]` | Replay captured Claude requests of a class against a local target and print how often it agreed (needs `capture.enabled`) |
| `turbid shadow runs` | Every shadow run, newest first |

`shadow` needs a running daemon. How each one works, and what it keeps on disk, is in
[reliability.md](reliability.md).

## Learnings

Turbid can file what it learns as notes in your vault, through vault-mcp's `vault_learn`
tool. This is **off by default**: nothing is written to the vault until you set

```toml
[vault]
learn = true
learn_domain = "turbid"   # the default: the domain the notes are filed under
```

With `vault.learn` on, turbid files a learning:

| After | Title | Body |
| --- | --- | --- |
| `turbid proposals approve <id>` | `Turbid: <proposal title>` | The rationale, the evidence count and the diff |
| `turbid probe <target>` of a model with no earlier scorecard | `Turbid: probe of <model> on <target>` | How many cases passed, the classes it is routable for, and one line per case |
| `turbid improve` when Claude exits 0 and prints a pull request URL | `Turbid self-repair: <incident id> (<kind>)` | The incident id, kind and count, the branch and the pull request URL |

Each time, turbid first asks vault-mcp for a preview and prints it, then asks
`file this learning in the vault? [y/N]`. Only `y` (or `yes`) files it; with `--yes` on that command it is
filed without asking. When vault-mcp is not available or does not offer `vault_learn`, turbid
prints a warning and files nothing; the command itself has already done its work. The
read-only fallback that searches `vault.path` directly never writes: learnings need vault-mcp.
With `vault.learn` on, `turbid doctor` asks vault-mcp for a preview to see whether it takes
learnings. A `learn_domain` the vault does not have yet is created with its first note.

## Repo config and trust

A repo can carry a `.turbid.toml` (found from the current directory upwards). Routes, mode and
features in it apply right away. Keys that run code or open connections (`backends`, `agents`,
`tools`, `vault`, `plugins`) are ignored until you trust the file:

```sh
turbid trust      # trust the .turbid.toml found from here upwards
turbid untrust    # revoke it
```

Both take an optional path to the file or its directory. Trust is tied to the file's content:
after it changes, trust it again.

## Features

Every capability is a toggle:

```sh
turbid feature                       # list every feature, its state and the layer that set it
turbid feature vault off             # save it in config.toml, and apply it live if a daemon runs
turbid feature local_agents off --session-only   # only in the running daemon, until it restarts
```

`feature <name> on|off` edits `~/.config/turbid/config.toml` and keeps its comments and other
keys. `--session-only` needs a running daemon. The full list is in
[configuration.md](configuration.md#features).

## The daemon

| Command | What it does |
| --- | --- |
| `turbid daemon` | Run the daemon in the foreground |
| `turbid daemon status` | Whether a daemon runs, and its backends (`--json` for everything) |
| `turbid daemon stop` | Ask it to finish in-flight work and exit |

### systemd

Without systemd, `turbid run` starts and supervises the daemon itself. To have systemd start it
on the first connection instead (socket activation):

```sh
turbid init --systemd                       # or `turbid doctor --fix`
systemctl --user enable --now turbid.socket
```

Turbid installs the units and prints that command; it never enables, starts or stops a unit.
While `features.socket_activation` is on (the default), `turbid run` asks
`systemctl --user is-active turbid.socket` whether the socket is active before it starts a daemon
of its own; with `turbid feature socket_activation off` it never runs `systemctl` at all. Once the
socket is active, `turbid daemon stop` stops the daemon until the next connection;
`systemctl --user stop turbid.socket` keeps it down.

## Files

| What | Where |
| --- | --- |
| User config | `~/.config/turbid/config.toml` |
| Tool manifests | `~/.config/turbid/tools/` |
| Traces, trust store, incidents, daemon log | `~/.local/share/turbid/` |
| Incidents | `incidents/` in `~/.local/share/turbid/`, one JSON file each |
| Captures (only with `capture.enabled`), shadow runs | `captures/<class>/` (0600 files) and `shadow_runs.json` in `~/.local/share/turbid/` |
| The Claude Code plugin `turbid run` loads | `claude-plugin/` in `~/.local/share/turbid/` |
| Plugins | Wherever `[plugins]` points; `~/.config/turbid/plugins/` is a good place |
| Probe scorecards, tuner proposals, fingerprints of local-only content | `scorecards.json`, `proposals/` and `fingerprints.db` in `~/.local/share/turbid/` |
| Control socket | `$XDG_RUNTIME_DIR/turbid/turbid.sock`, or `~/.local/share/turbid/run/turbid.sock` when `XDG_RUNTIME_DIR` is unset |
| Daemon pid file (`pid` in `turbid daemon status --json`) | `turbid.pid` next to the control socket |

Set `TURBID_HOME` to put all of them under one folder instead. On Windows they are under
`%APPDATA%\turbid\`: see [windows.md](windows.md#where-files-are).

## Troubleshooting

Start with `turbid doctor`: it covers most problems and prints the fix for each one.

- **`init` finds no server.** Start Ollama or llama.cpp, or pass `--detect-url http://host:port`.
- **Answers are cut short or the agent loses track.** The served context is too small. `doctor`
  warns below 16384 tokens; raise `OLLAMA_CONTEXT_LENGTH` or the Modelfile's `num_ctx` (Ollama)
  or the server's context, and leave the backend's `context` unset so Turbid follows it.
- **Claude Code talks to the wrong endpoint.** Remove `ANTHROPIC_BASE_URL` from
  `~/.claude/settings.json`; `doctor` prints the exact line.
- **`claude` not found.** Install Claude Code or set `TURBID_CLAUDE_BIN` to its path.
- **Tools say the daemon is not running.** Start Claude Code through `turbid run`, or run
  `turbid daemon` in a terminal.
- **You do not use a vault.** `turbid feature vault off` silences the vault warning.
- **API-key mode problems.** See the troubleshooting list in
  [api-key-mode.md](api-key-mode.md#troubleshooting).
- **Claude Code got an `overloaded_error` and then Claude answered.** The stream guard stopped a
  bad local answer and escalated; `turbid why` and `turbid incidents` show what happened.
  See [reliability.md](reliability.md#escalation-and-cool-off).
- **A local turn is slow.** `turbid why` shows whether the backend had to process the whole
  prompt again, and why (`prefix cache miss: system_changed, …`); see
  [reliability.md](reliability.md#prefix-cache).
- **More detail.** Add `--verbose` to any command for debug logs on stderr.

## Performance

Turbid's own cost (the latency the proxy adds, memory growth over a long day, CLI startup) is
measured by a benchmark that CI runs as a regression gate. How to run it and refresh its
baseline is in [bench/README.md](../bench/README.md).
