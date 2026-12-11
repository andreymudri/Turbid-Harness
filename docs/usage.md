# Using turbid

> [Leia em português](usage.pt-BR.md)

This guide walks through installing turbid, pointing it at a local model server, and using it
with Claude Code. For every config key, see [configuration.md](configuration.md). To route each
of Claude Code's requests to a local model or to Claude with an Anthropic API key, see
[api-key-mode.md](api-key-mode.md).

## What you need

- Linux and a Rust toolchain (1.97 or newer) to build turbid.
- A local model server: [Ollama](https://ollama.com) on `http://127.0.0.1:11434` or a
  llama.cpp server on `http://127.0.0.1:8080`, with at least one model pulled.
- [Claude Code](https://docs.anthropic.com/en/docs/claude-code), logged in with your
  subscription. Turbid starts it for you and never changes its login.

## Install

```sh
cargo install --path crates/turbid-cli
```

This builds the `turbid` binary into `~/.cargo/bin`.

## Set up: `turbid init`

```sh
turbid init
```

`init` probes Ollama on `127.0.0.1:11434` and llama.cpp on `127.0.0.1:8080`, picks the largest
model it finds (a loaded model wins), and writes `~/.config/turbid/config.toml` with one backend
and the `explore` and `review` agents bound to it. The file is commented block by block.

| Flag | What it does |
| --- | --- |
| `--yes`, `-y` | Accept the detected server and model without asking |
| `--detect-url <URL>` | Probe this server instead of the two default addresses |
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
  serves 4k by default below 24 GiB of VRAM; set `OLLAMA_CONTEXT_LENGTH` or the backend's
  `context`), and `OLLAMA_NUM_PARALLEL` against `slots`;
- the GPU, and any other process holding it;
- `claude` on `PATH` and its version;
- an `ANTHROPIC_BASE_URL` in `~/.claude/settings.json`, which conflicts with subscription mode;
- vault-mcp, when `features.vault` is on;
- the daemon, and whether the systemd units are installed;
- in API-key mode (`auth = "api-key"`): the API key's variable is set, the proxy listens, and
  every local target the routes use has a fresh scorecard.

It exits with code 1 when any line is a failure. Every warning or failure with a safe fix prints
it on a `fix:` line under it. `turbid doctor --fix` offers those fixes one by one with a y/N
prompt, and `turbid doctor --fix --yes` applies them all. The safe fixes are: writing a starter
config, recording the served context in the backend's config, trusting a repo file (after
showing its content), and installing the systemd units. `doctor` never edits
`~/.claude/settings.json`; for that conflict it prints the exact line to remove.

## Run Claude Code with turbid: `turbid run`

```sh
turbid run
turbid run -- --resume <session-id>   # anything after `--` goes to claude unchanged
```

Use `turbid run` where you would type `claude`. It:

1. connects to the turbid daemon, or starts one in the background (its log goes to
   `~/.local/share/turbid/daemon.log`);
2. writes an MCP config that registers `turbid mcp` and a settings file that sets turbid's
   status line;
3. starts `claude` with those files and with the delegation skill appended to the system
   prompt (skipped when `features.local_agents` is off);
4. restarts the daemon if it dies while Claude Code runs, and records an incident when that
   happens;
5. exits with Claude Code's exit code. The daemon keeps running; `turbid daemon stop` stops it.

`claude` is taken from `PATH`, or from `TURBID_CLAUDE_BIN` when that is set.
`turbid run --dry-run` prints the exact `claude` command line and the two generated files,
without starting or writing anything.

`turbid run --api-key` (or `auth = "api-key"` in the config) starts Claude Code in API-key
mode instead: it talks to turbid's proxy, which sends each request to a local model or to
Claude by your routes. See [api-key-mode.md](api-key-mode.md).

The status line at the bottom of Claude Code shows whether turbid's daemon answers, the local
backend, how many local calls ran today and the estimated cost they saved. It shows
`turbid: no daemon` when no daemon answers.

## The dashboard: `turbid`

Run `turbid` with no command to open the TUI. It has four screens: Overview (backends, the
proxy address and active pins), Traffic (requests, with the rule and reason of the selected
one), Probes (each local target's pass or fail per class, and its age) and Proposals (the
tuner's proposals, with the selected one's rationale, evidence and diff).

| Key | Action |
| --- | --- |
| `1` / `2` / `3` / `4` | Overview / Traffic / Probes / Proposals |
| `Tab` / `Shift-Tab` | Next / previous screen |
| `↑` `↓` or `j` `k` | Select a request (Traffic) |
| `PgUp` `PgDn`, `Home` `End` or `g` `G` | Jump through the list (Traffic) |
| `/` | Filter requests (Traffic); `Enter` keeps the filter, `Esc` clears it |
| `↑` `↓` | Select a target (Probes) or a proposal (Proposals) |
| `r` | Re-probe the selected target (Probes) |
| `a` / `x`, then `y` | Approve / reject the selected open proposal (Proposals); any other key cancels |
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
| Probe scorecards, tuner proposals, fingerprints of local-only content | `scorecards.json`, `proposals/` and `fingerprints.db` in `~/.local/share/turbid/` |
| Control socket | `$XDG_RUNTIME_DIR/turbid/turbid.sock`, or `~/.local/share/turbid/run/turbid.sock` when `XDG_RUNTIME_DIR` is unset |
| Daemon pid file (`pid` in `turbid daemon status --json`) | `turbid.pid` next to the control socket |

Set `TURBID_HOME` to put all of them under one folder instead.

## Troubleshooting

Start with `turbid doctor`: it covers most problems and prints the fix for each one.

- **`init` finds no server.** Start Ollama or llama.cpp, or pass `--detect-url http://host:port`.
- **Answers are cut short or the agent loses track.** The served context is too small. `doctor`
  warns below 16384 tokens; raise `OLLAMA_CONTEXT_LENGTH` (Ollama) or the server's context, then
  set the backend's `context`.
- **Claude Code talks to the wrong endpoint.** Remove `ANTHROPIC_BASE_URL` from
  `~/.claude/settings.json`; `doctor` prints the exact line.
- **`claude` not found.** Install Claude Code or set `TURBID_CLAUDE_BIN` to its path.
- **Tools say the daemon is not running.** Start Claude Code through `turbid run`, or run
  `turbid daemon` in a terminal.
- **You do not use a vault.** `turbid feature vault off` silences the vault warning.
- **API-key mode problems.** See the troubleshooting list in
  [api-key-mode.md](api-key-mode.md#troubleshooting).
- **More detail.** Add `--verbose` to any command for debug logs on stderr.
