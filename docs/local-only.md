# Local-only runs

> [Leia em português](local-only.pt-BR.md)

A local-only run is for work that only your local model should see, for example tasks a cloud
model refuses. You choose it yourself before you start. Turbid never detects refusals and never
re-sends anything on its own.

## Start one

Pick one of these two ways:

- **A directory that is always local:** run `turbid init --local` in it. This writes a
  `.turbid.toml` with `mode = "pin"` and `pin = "local:<backend>"` and trusts it. From then on,
  every `turbid run` started there is local-only.
- **One run:** use `turbid run --local [backend]`. With a single enabled backend you can leave
  out the name. Put Claude Code's own arguments after `--`, as in
  `turbid run --local -- --resume <id>`.

Neither needs an Anthropic API key. If your key is in the environment, Turbid removes it from
Claude Code's environment.

When the run starts, it prints a line like this, and the status line shows
`[LOCAL-ONLY local:<backend>]`:

```
turbid: local-only run: every request goes to local:qwen (qwen3:8b); nothing is sent to Anthropic
```

## What it guarantees

The run's proxy token is bound to the local backend. For every request with that token:

- the request goes to that backend alone, with no fallback and no escalation cool-off;
- no live pin can change it: `/turbid:pin claude:opus` typed in another window does not apply;
- `count_tokens` is estimated or asked of the local backend, never of Anthropic;
- if the backend is down, the request fails with an error (status 529). It is not sent to Claude;
- if the backend does not exist, the request fails with status 400.
- if the backend leaves this machine (an `anthropic` backend, an Ollama cloud model such as
  `gpt-oss:cloud`, or a URL on another host or an `ssh` tunnel not marked `trusted_remote`), `turbid run` says so
  when it starts, and a request that carries local-only content (`privacy.local_only`) fails
  instead of going there. Local-only content never goes to such a backend through routing,
  the MCP tools or the local agents either.

The binding survives a daemon crash for the `turbid run` that started the daemon: it restarts
the daemon and registers its token again. Any other run, and any daemon you restart yourself
(for example through systemd), loses its token: its requests then fail with 401 rather than go
anywhere, and you start that run again.

If the directory's `.turbid.toml` is not trusted, or it changed after you trusted it, its pin is
ignored. `turbid run` there then refuses to start and tells you to run `turbid trust`, even when
another config layer pins Claude. It does not fall back to Claude.

Claude Code's own settings cannot redirect the run. `turbid run` writes the proxy address and
token into the `env` of its own `--settings` file, which overrides an `ANTHROPIC_BASE_URL` in
`~/.claude/settings.json` or in the repo's `.claude/settings.json`. It also turns off
`CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX` and `CLAUDE_CODE_USE_FOUNDRY`.
`turbid doctor --local` warns about settings files that name an endpoint or a provider, because
plain `claude` would still follow them.

Claude Code itself is started lean:

- `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, which turns off telemetry, error reports, updates
  and feature flags;
- `--strict-mcp-config` with no MCP servers, so neither turbid's tools nor your own servers are
  loaded, except the servers of the Claude Code plugins you name in `claude_plugins.local_mcp`
  (your plugins' skills, commands, agents and hooks still load; see
  [claude-plugins.md](claude-plugins.md));
- the `WebFetch` and `WebSearch` tools are turned off;
- no delegation skill;
- `CLAUDE_CODE_MAX_CONTEXT_TOKENS` is set to the window the backend serves, so Claude Code
  compacts before it is full. With `features.served_context` on (the default), `turbid run` first
  asks the server what it really serves (it waits at most 2 s). With the backend's `context`
  unset, that served window is the limit, whatever its size; when an Ollama model is not loaded
  yet, `turbid run` loads it first (up to 120 s, without sending a `num_ctx`) so it can read it.
  With `context` set, the smaller of the two is used, and a line says when they differ, such as
  `turbid: qwen serves 4096 tokens of context, less than the configured 16384; see turbid doctor`
  or `turbid: qwen serves 40960 tokens of context, but backends.qwen.context = 32768 caps this
  run at 32768; remove it to follow the server (turbid doctor --fix)`. When the server does not
  say, the configured `context` is used.

## Destructive commands are blocked

In a local-only run the model writing your shell commands is a local one, often an abliterated
model: one with its refusals removed, which is why you run it locally. Nothing in such a model
stops it from answering "clean up" with `rm -rf ~`, and Claude Code then runs whatever `Bash`
call it gets, within your permission settings. So with `features.command_risk` on (the default)
every `Bash` call from the local model is rated first, and under the default
`command_risk.action = "block"` a destructive one never reaches Claude Code: it gets a notice
naming the command instead, and the turn ends when that was the only tool call. Deleting outside
the workspace or the whole workspace, `git push --force`, `git reset --hard`, writing over files
outside the workspace, piping a download into a shell, and `sudo` around a risky command are
destructive; deleting inside the workspace or under `/tmp` and installing packages are only
marked. `turbid why` names the category, never the command. The full rules and their limits are in
[reliability.md](reliability.md#command-risk); it is a check on command text, not a sandbox.

To change it, in your config or the repo's `.turbid.toml`:

```toml
[command_risk]
action = "warn"     # let destructive calls through, but mark them in the trace
# action = "off"    # no check at all
```

`turbid feature command_risk off` turns the check off too. When Turbid blocks a command you
really want, run it yourself: the notice shows it.

## What it does not cover

- **Plain `claude`.** Claude Code started without `turbid run` talks to Anthropic directly.
  Always start through `turbid run`.
- **Subscription mode.** A local-only run uses the proxy. There is no subscription-mode
  equivalent, because in that mode Claude Code talks to Claude directly.
- **Live pins.** `/turbid:local` and `turbid route local` set a live pin. A live pin is weaker
  than a local-only run: if the command fails (a mistyped backend, for example), that turn has
  already gone wherever the rules point. Prefer `turbid run --local` or `turbid init --local`.
  The daemon never clears a live local pin, or replaces it with a Claude pin, for any session it
  covers unless you pass `--force`. A request already in flight when you set a local pin does not
  fall back to Claude. Live pins are kept across daemon restarts, in a file only you can read.
- **Going back to Claude.** Do not unpin a sensitive session. Its next turn would carry the
  whole history to Claude. Start a new session for cloud work.

## Small GPUs (8 GB)

Claude Code's own first request, its system prompt plus tool schemas, is about 15 to 20 thousand
tokens. A backend with `context = 8192` cannot take it. Turbid estimates every request against
`backends.<name>.context`, or against the context the server really serves when that is smaller
and Turbid has read it (see [reliability.md](reliability.md#served-context-and-truncation)), and
answers `prompt is too long` before calling the backend. Run `turbid doctor --local` to check.

For Ollama on 8 GB, serve a larger window with less memory. The window is set on the server,
in one of two ways; use as many tokens as fit in VRAM (32768 is a safe start on 8 GB):

```sh
# 1. For every model the server runs (systemd: put it in the service's Environment=)
OLLAMA_CONTEXT_LENGTH=32768 OLLAMA_FLASH_ATTENTION=1 OLLAMA_KV_CACHE_TYPE=q8_0 ollama serve

# 2. For one model, in its Modelfile (wins over OLLAMA_CONTEXT_LENGTH)
printf 'FROM richardyoung/qwen3-8b-abliterated:Q4_K_M\nPARAMETER num_ctx 40960\n' > Modelfile
ollama create qwen3-8b-40k -f Modelfile   # then set backends.<name>.model = "qwen3-8b-40k"
```

Then leave `context` unset for that backend: Turbid reads the window from Ollama and follows it,
so raising it on the server is enough, with no number to keep in step in the config. Set
`context` only to cap Turbid lower than the server. Ollama serves no more than the model was
trained for (40960 tokens for Qwen3 8B), whatever either setting asks; `turbid doctor` says
where the window comes from and warns when `context` is above it.

Turbid never sends `num_ctx` itself: Ollama reloads a model whose options differ from the next
request's, and requests through the Anthropic-compatible endpoint carry none, so a `num_ctx`
sent when loading would fall back to the server's window on the next turn.

If an 8B model writes repetitive HTML, code or
tables that trip the loop guard, raise `escalation.loop_repeats`, or set
`escalation.loop_window = 0` to turn the text-loop check off.

## Incidents

Incidents from requests that were pinned local or came from a local-only run are marked
`local_only`. `turbid improve` leaves them out unless you name one, because drafting a fix sends
its redacted fixture to headless Claude Code and to a pull request.

## Check it yourself

Point the proxy's upstream at an address that answers nothing, then use the run normally:

```toml
[proxy]
upstream = "http://127.0.0.1:9"
```

A local-only run keeps working. Any request that tried to reach Anthropic would fail and show
up in `turbid traces`.
