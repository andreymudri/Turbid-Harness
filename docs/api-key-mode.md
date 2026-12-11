# API-key mode

> [Leia em português](api-key-mode.pt-BR.md)

In API-key mode Claude Code talks to a small Anthropic-compatible proxy inside the turbid daemon
instead of to Anthropic. For every request the proxy decides where it goes: to a local model
(Ollama or llama.cpp) or to Claude, which the proxy reaches with your Anthropic API key. Each
decision is traced and can be explained with `turbid why`, and the tuner turns what it sees
into config changes you review before they apply.

Subscription mode (the default, see [usage.md](usage.md)) is unchanged: there Claude Code keeps
its own login and only the MCP tools run locally.

## Policy notes

- **Anthropic does not support running Claude Code against non-Claude models behind a
  gateway.** API-key mode does exactly that for the request classes you route to a local model.
  It is your choice and your risk; when a local answer is not good enough, route that class back
  to Claude.
- **Subscription credentials are never proxied.** The proxy accepts only the per-run token that
  `turbid run` gives Claude Code, and talks to Anthropic only with the API key from your
  environment. A claude.ai login or OAuth token is not accepted, and the token Claude Code sends
  is never forwarded upstream.

## Setup

1. Configure a local backend (`turbid init`), as in subscription mode.
2. Export your Anthropic API key. The variable is `ANTHROPIC_API_KEY` unless you name another in
   `proxy.api_key_env`; the key is read from the environment only, never from a config file.
3. Add routes for the classes you want to run locally (see [Routing](#routing)). Without any
   route every request goes to Claude.
4. Probe the local model so its routes may use it: `turbid probe local:<backend>`.
5. Start Claude Code with `turbid run --api-key`, or set `auth = "api-key"` in the config and
   use plain `turbid run`.

```toml
# ~/.config/turbid/config.toml
auth = "api-key"

[proxy]
listen = "127.0.0.1:4791"      # the default

[[routes]]
match.class = ["auxiliary", "compaction"]
to = ["local:qwen8b", "claude:haiku"]

[[routes]]
match.class = "subagent"
match.agent_type = "Explore"
to = ["local:qwen8b", "claude:sonnet"]
```

`turbid run --api-key`:

1. stops with an error when the key's variable is unset or empty;
2. makes sure a daemon answers and that its proxy listens on `proxy.listen` (it turns API-key
   mode on in a running daemon when needed);
3. registers a fresh random token (32 bytes, as 64 hex digits) with the daemon, together with
   the directory it was started in;
4. launches `claude` with `ANTHROPIC_BASE_URL=http://<proxy address>`,
   `ANTHROPIC_AUTH_TOKEN=<token>`, `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1` and
   `ANTHROPIC_DEFAULT_HAIKU_MODEL` (`proxy.models.haiku`, else the newest Haiku in Anthropic's
   model list, else `claude-haiku-4-5`), and with
   `ANTHROPIC_API_KEY` and the key's variable removed, so Claude Code never sees the key;
5. registers the MCP tools as in subscription mode;
6. withdraws the token when `claude` exits.

The proxy routes each token's requests by the config of the directory `turbid run` started in,
not the daemon's own: the user file, that repo's `.turbid.toml` (its trust-gated keys only when
it is trusted) and the live overrides. That repo's `routes`, `mode`, `pin` and privacy settings
apply even when the daemon was started somewhere else.

`turbid run --api-key --dry-run` prints that environment (with a placeholder token) and the
`claude` command line without starting anything.

Tokens live in the daemon's memory only. When the daemon restarts, it has forgotten them; a
daemon that `turbid run` started and supervises gets its proxy reopened and the token registered
again after a restart. Keep `proxy.listen` on a fixed port: with port `0` the proxy gets a new
port on every start, and a Claude Code session that is already running keeps calling the old
one.

The daemon reads the API key from its own environment. A daemon started by `turbid run` inherits
it; a daemon started some other way (systemd, another terminal) needs the variable too, or every
Claude target counts as unavailable.

## What the proxy serves

The proxy listens on loopback only (`127.0.0.1`, `::1` or `localhost`) and serves two endpoints:

| Endpoint | What it does |
| --- | --- |
| `POST /v1/messages` | Routes the request and answers it, streaming or not |
| `POST /v1/messages/count_tokens` | Counts tokens (see [count_tokens](#count_tokens)) |

Anything else gets a 404 `not_found_error`, and a request without a registered token gets a 401
`authentication_error`. Every error keeps Anthropic's shape,
`{"type":"error","error":{"type":...,"message":...}}`, so Claude Code's own retry and recovery
logic keeps working.

Thinking on Ollama: Claude models think only when a request asks for it, but Qwen3 and other
thinking models on Ollama think by default. A request that carries no `thinking` field is sent to
Ollama with `"thinking": {"type": "disabled"}` (Ollama uses the model's lowest level when it
cannot turn thinking off). Without this, short requests such as session titles spend their whole
`max_tokens` thinking and come back empty. Requests that ask for thinking keep it.

## Routing

The proxy reads the request class from the `x-claude-code-request-class` header that Claude Code
sends when `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1` is set (`turbid run` sets it): `main`,
`subagent`, `workflow`, `compaction`, `auxiliary` or `mcp`. A request without it counts as
`main`. The subagent type comes from `x-claude-code-agent-type`, and the session from
`x-claude-code-session-id`, else from the body's `metadata.user_id`.

A decision is made in this order:

1. **Pin.** A live pin for the session, else the global live pin, else `pin` when
   `mode = "pin"`. A pinned target is used alone (rule `pin`).
2. **Rules.** The first `[[routes]]` entry whose `match.class` holds the class, and whose
   `match.agent_type`, when set, equals the subagent type (case-insensitively). Its `to` list
   is the ordered candidate list (rule `routes[<index>]`). When no route matches, the request
   goes to `claude:<alias of the requested model>` (rule `default`).
3. **Cache stickiness** (`features.cache_sticky`). The target this session used for this class
   in the last 5 minutes moves first while it is available, so Anthropic's prompt cache stays
   warm (rule `sticky`). A pinned request leaves no stickiness behind, and setting or clearing
   a pin forgets the session's sticky targets (every session's for the global pin), so
   `turbid route auto` really returns to the rules.
4. **Quota** (`features.quota_routing`). Once the used share of Anthropic's rate-limit window
   reaches `quota.threshold` (default 0.8) and the class is in `quota.classes` (default
   `auxiliary`, `compaction`, `subagent`), local candidates move first (rule `quota`). The share
   comes from the `anthropic-ratelimit-*-limit` and `-remaining` headers of Anthropic's latest
   answer; the most used limit counts.
5. **Prefer local** (`mode = "prefer-local"`). Local candidates move first (rule
   `prefer-local`).
6. **Availability and probes.** Unavailable candidates are dropped: a local backend that is
   disabled, unhealthy, or paused because another program holds the GPU (or with
   `features.local_agents` off), and every Claude target while no API key is set. With
   `probes.required` (the default) a local candidate is also dropped when it has no fresh,
   passing scorecard for the class; a pinned target is not held to its probes.
7. **Privacy** (`features.privacy_routing`). A request that carries local-only content loses its
   Claude candidates (rule `privacy`); see [Privacy](#privacy).
8. The first candidate left serves the request; the rest are its fallbacks. When none is left,
   Claude Code gets a 529 `overloaded_error` naming why each candidate was skipped.

### Local targets

For a local target the request body's `model` becomes the backend's `model`, and the answer's
`model` is put back to the one Claude Code asked for. The request waits for a slot in the
backend's queue: compaction ahead of auxiliary work. Streams flow event by event, never
buffered, and while the local model sends nothing (or the request waits for a slot) the proxy
sends an `event: ping` every 5 seconds.

Local errors are reworded the way Anthropic would put them: a context overflow becomes a 400
`invalid_request_error` with the token counts (`prompt is too long: N tokens > M maximum`, read
from the server's wording whichever order it gives them in; when the server gives no count,
N is one over the limit), another 4xx becomes a 400
`invalid_request_error`, and anything else a 529 `overloaded_error`.

### Claude targets

For a `claude:` target the request goes to `proxy.upstream` with the API key in `x-api-key` and
Anthropic's answer passes through unchanged. When the target's alias (`haiku`, `sonnet`,
`opus`) differs from the requested model's, the model becomes `proxy.models.<alias>` when set
(`proxy.haiku_model` also counts for Haiku), else the newest model of that family in
Anthropic's `GET /v1/models` list (kept for an hour), else `claude-haiku-4-5`,
`claude-sonnet-4-5` or `claude-opus-4-5`; another target name is sent as written.

### Fallback

When a target fails before any content reached Claude Code, the next candidate takes the request
transparently; an Anthropic 429 or 5xx also falls back while another candidate is left. The
trace then has the verdict `escalated`, names the first target, and records the one that
served it. Once content was sent, a failure ends the stream with an Anthropic `error` event,
since bytes already sent cannot be taken back.

A 200 stream from Anthropic whose first event (pings aside) is an `error` also falls back while
another candidate is left; the proxy holds the stream until that first event. With no candidate
left it passes through as it came. Every `error` event that reaches Claude Code gives the trace
the verdict `failed`.

### count_tokens

`POST /v1/messages/count_tokens` is routed like a message. It asks the chosen local backend when
that backend can count tokens, else Anthropic (with a key, only when the request holds no
local-only content, and never when the request is routed to a local target), else answers an
estimate of one token per four characters of text.

## Pins

```sh
turbid route pin local:qwen8b                 # every session, until `route auto` or a restart
turbid route pin claude:opus --session <id>   # one Claude Code session only
turbid route auto                             # back to the rules for every session
turbid route auto --session <id>
```

Pins are live: they are kept in the running daemon and are gone when it restarts. A local pin
must name a configured backend. For a pin that lasts, set `mode = "pin"` and `pin = "<target>"`
in the config; a live pin overrides it. `turbid why` and the TUI Traffic screen show a
request's session.

### Keeping a task off Claude

For work you want only the local model to see (for example, tasks a cloud model refuses), pick
the local model yourself before you start. Turbid never detects refusals and never re-sends
anything on its own.

- **Lasting (recommended):** a folder for that work with a `.turbid.toml` holding
  `mode = "pin"` and `pin = "local:<backend>"`, trusted with `turbid trust` (the `pin` key needs
  trust). Every request of every session started there goes local, from the first one, and it
  survives a daemon restart. If the pin is missing (say, the file is not trusted), `mode = "pin"`
  answers an error instead of routing by the rules.
- **Live:** `/turbid:local <backend>` (or `turbid route pin local:<backend>`) before your first
  prompt. A live pin is gone when the daemon restarts, and requests then route by the rules.

A pinned request has no fallback, never starts an escalation cool-off, and its `count_tokens` is
estimated rather than sent to Anthropic. After `/turbid:auto`, the next turn of that same session
sends its whole history to wherever the rules point, Claude included: start a new session
instead. Subscription mode cannot do this, because there Claude Code talks to Claude directly.

## Probes

A probe is a short admission suite run against a local target: `echo` and `title`
(auxiliary), `summary` and `long_context` (compaction), `tool_call` and `json_args`
(subagent). A target passes a class when every case of that class passes; the scorecard
(target, model, time, results and passing classes) is kept in `scorecards.json`.

```sh
turbid probe local:qwen8b   # run the suite now and print each case
turbid probes               # the latest scorecard of every probed target
```

While `probes.required` is on, a local target is routed a class only when its scorecard for that
class passed and is younger than `probes.max_age_days` (default 14). Classes outside the suite
(`main`, `workflow`, `mcp`) never pass, so with probes required only a pin sends them to a local
model. The daemon re-probes, at background priority, every routed local target whose scorecard
is missing or stale: a minute after it starts, then every 10 minutes, while `probes.required` is
on. On the TUI Probes screen (`3`), `r` re-probes the selected target.

## Privacy

With `features.privacy_routing` on and `privacy.local_only` labels set (path globs,
`vault:<glob>` or `tag:<name>`), turbid fingerprints the local-only content its own tools read:
files read or grepped by the local agents and `local_summarize`, and vault notes read through
turbid. A path label is matched against the file's canonical path inside the repo, so
`src/../secrets/db.md`, an absolute path or a symlink to the file counts as `secrets/db.md`.
The store, `fingerprints.db`, holds the source's name and hashes, never the text:

- one hash per 12-word window of the text (lowercased, whitespace collapsed);
- one hash per line of at least 8 characters (trimmed, whitespace collapsed, lowercased);
- one hash per whitespace-separated token of at least 12 characters that holds a digit or a
  symbol, such as `DB_PASSWORD=hunter2-prod-Xk29`.

The proxy checks every request against the store when any config layer of that request (the
user file, the repo file or a live override) sets `features.privacy_routing = true`, even when
a later layer turns it off again: privacy fails closed. A request carries fingerprinted content
when it shares at least three 12-word windows with a source, holds one of its lines as a line
of its own, or holds one of its tokens. Such a request may only go to a local target; when no
local target can take it, Claude Code gets a 400 `invalid_request_error` and nothing is sent to
Anthropic.

The MCP tools hold such content back from Claude as well. An answer from a local agent run
that read a local-only file (or got a local-only vault note among its search hits) is withheld
whether or not it quotes the content, unless `privacy.allow_summaries` is on; with it on, only
answers that carry fingerprinted content are withheld.

Detection has limits:

- Only content that turbid's tools have read is fingerprinted. A file Claude Code reads with
  its own tools, which turbid never saw, is not recognised.
- A fragment shorter than three windows (about 14 consecutive words) is recognised only through
  a whole line or a distinctive token. A short secret made only of letters, or under 12
  characters, inside a longer line is not recognised; nor is content that was reworded,
  translated, re-encoded or split across lines differently.
- Short lines are fingerprinted too, so a common line of a local-only file (a heading, a
  closing tag) also keeps a request that holds it on the machine.

## Traces and `turbid why`

Every proxied message gets a trace with origin `proxy`: class, subagent type, session, target,
rule, reason, tokens, time to first token, duration and verdict. Traces hold metadata only,
never prompt or answer text.

```sh
turbid traces --origin proxy
turbid why                 # the latest request
turbid why <trace-id>      # one request
```

`turbid why` prints the trace and explains the decision one sentence per line, for example
`routes[0] matched class auxiliary`, `local:qwen8b skipped: never probed for auxiliary` or
`fell back to claude:haiku`. The TUI Traffic screen shows the same rule and reason for the
selected request, and the Overview shows the proxy address and the active pins.

## The tuner and proposals

While `features.tuner` is on, the daemon runs the tuner every 6 hours; `turbid tune` runs it
now. It reads the last 7 days of traces and the scorecards and, with at least 20 traces of
evidence, may propose:

- routing a class that went to Claude to a local target first, when that target has a fresh,
  passing scorecard for the class, fails under 2% of its other requests, and has a recent
  passing shadow replay of the class (see [reliability.md](reliability.md));
- removing a local target from a class's route when it failed or escalated at least 10% of that
  class;
- turning a pin that every request of a class used into a rule.

A proposal is a diff of the file that holds the routes (the repo `.turbid.toml` when the routes
come from it, else `config.toml`), with a rationale and the trace ids behind it. It starts from
the routes in that file as it is on disk (the loaded ones only when the file has none), so routes
you added by hand are kept, and it rewrites only the `[[routes]]` entries: comments, layout and
every other key stay as they are. Nothing changes until you approve it:

```sh
turbid proposals                 # list
turbid proposals show <id>       # rationale, evidence and diff
turbid proposals approve <id>    # write the file and reload the config
turbid proposals reject <id>
```

The TUI Proposals screen (`4`) shows the same, with `a` to approve and `x` to reject, each
confirmed with `y`. A proposal whose file changed after it was made becomes `stale` and can no
longer be approved; run `turbid tune` again. A repo file is edited only while it is trusted, and
a change that does not load is rolled back. Proposals are kept in `proposals/` in the data
directory.

## `turbid doctor` in API-key mode

With `auth = "api-key"`, `doctor` also checks that the key's variable is set (it never prints the
value), that the daemon's proxy listens, and that every local target the routes use has a fresh
scorecard.

## Files

| What | Where |
| --- | --- |
| Scorecards | `~/.local/share/turbid/scorecards.json` |
| Proposals | `~/.local/share/turbid/proposals/` |
| Fingerprints of local-only content | `~/.local/share/turbid/fingerprints.db` |

With `TURBID_HOME` set they live under that folder instead, like the other data files.

## Troubleshooting

- **`API-key mode needs your Anthropic API key in $ANTHROPIC_API_KEY`.** Export the key, or
  name the variable you use in `proxy.api_key_env`.
- **Every request fails with a 529 `overloaded_error` naming `claude:...`.** The daemon has no
  API key in its environment. Stop it (`turbid daemon stop`) and start Claude Code again with
  `turbid run --api-key` from a shell where the key is exported.
- **A route never uses the local model.** Run `turbid why`: `never probed for <class>` or
  `probe not passed for <class>` means the target needs a passing probe (`turbid probe
  local:<backend>`); `unavailable` means the backend is down, disabled or paused.
- **`could not listen on 127.0.0.1:4791`.** Another program uses the port; change
  `proxy.listen`.
- **Claude Code gets 401 `authentication_error`.** Its token is not registered: the daemon
  restarted, or Claude Code was not started by `turbid run`. Start it again with `turbid run
  --api-key`.
- **A request with local-only content is refused.** No local target could take it; enable a
  local backend for that class, or remove the label from `privacy.local_only`.
