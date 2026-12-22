# Plugins

> [Leia em português](plugins.pt-BR.md)

A plugin is a program you write, in any language, that the daemon runs next to itself and asks
at fixed points of a request: which target to try first, whether to rewrite a body before a
local model sees it, whether to escalate after a local answer, and, for every trace, what
happened (ADR-007). Plugins can change routing, never break it: a plugin that is slow, crashed
or wrong is ignored.

The `route`, `request` and `stream_end` hooks act on the API-key proxy (see
[api-key-mode.md](api-key-mode.md)); the `event` hook gets every trace.

## Set up

List the executable under each hook it handles, in `~/.config/turbid/config.toml`:

```toml
[plugins]
route = ["~/.config/turbid/plugins/office-hours.py"]
event = ["~/.config/turbid/plugins/office-hours.py"]
# request = []
# stream_end = []
budget_ms = 20
```

A leading `~` is your home directory. The daemon starts each distinct executable once, so a
file listed under two hooks runs as one process. The file must exist and be executable;
`turbid doctor` checks both.

## Protocol

The daemon talks to the plugin over its stdin and stdout with JSON-RPC 2.0, one JSON object
per line. A call has an `id` and wants exactly one reply line with the same `id`, holding a
`result` or an `error`. The `event` hook is a notification: no `id`, no reply.

```text
→ {"jsonrpc": "2.0", "id": 7, "method": "route", "params": {"class": "compaction", "agent_type": null, "session": "s1", "candidates": ["claude:sonnet", "local:qwen"], "rule": "routes[0]"}}
← {"jsonrpc": "2.0", "id": 7, "result": {"candidates": ["local:qwen", "claude:sonnet"]}}
```

Write nothing but replies to stdout. Logging goes to stderr: the daemon copies each stderr line
into its own log, tagged with the plugin's name. Lines longer than 1 MiB are skipped. An empty
result, `{}`, always means "leave it as it is".

## Hooks

| Hook | When | Params | Result |
| --- | --- | --- | --- |
| `route` | After the router picked its candidate targets, before the first is tried | `class`, `agent_type`, `session`, `candidates`, `rule` | `candidates`: the same targets reordered or fewer of them; or `veto`: a reason |
| `request` | Before a body is sent to a local target | `class`, `body` | `body`: the rewritten body, a JSON object |
| `stream_end` | After each answer from a local target | `trace_id`, `class`, `target`, `verdict`, `guard` | `escalate`: `true` to start a cool-off |
| `event` | For every trace (notification) | `trace`: the trace record | none |

Details:

- **`route`**: plugins run in config order, each seeing the list the previous one left. A
  result may only name targets that were candidates, each once. A result naming another target,
  naming one twice, or giving an empty list without `veto` is ignored. A `veto` stops at once:
  no target is tried, and Claude Code gets a 529 `overloaded_error`; the trace says a route
  plugin vetoed every candidate.
- **`request`**: runs only for local targets, in config order, each seeing the body the previous
  one left. The body already names the local model. A result that is not a JSON object is
  ignored.
- **`stream_end`**: `verdict` is `ok`, `repaired`, `failed` or `gone` (Claude Code hung up), and
  `guard` is the [stream guard's](reliability.md#the-stream-guard) detail, when there is one.
  `{"escalate": true}` from any plugin starts a
  [cool-off](reliability.md#escalation-and-cool-off) to Claude for this session and request
  class, unless this request already started one.
- **`event`**: the same trace record `turbid traces --json` shows: metadata only, never prompt
  text. The daemon does not wait for the plugin; a plugin that is down, or 256 lines behind,
  misses events.

## Budgets and failing open

Every hook call waits at most `plugins.budget_ms` milliseconds (20 by default). Answer fast:
keep state in memory and do slow work outside the call.

Plugins fail open. A call that times out, a plugin that crashed or is missing, a reply that is
not JSON-RPC, an `error` reply, or a result that does not fit the hook is ignored: the request
goes on as if that plugin were not there, and the daemon logs a warning. A plugin process that
exits is started again after 1 s, then 2 s, 4 s and so on up to 60 s; the wait goes back to
1 s once a process has run for 60 s.

## Trust

A plugin is a program that runs as you, and the `request` hook sees whole request bodies,
prompt text included. So:

- Plugins in your user config (`~/.config/turbid/config.toml`) run.
- Plugins in a repo's `.turbid.toml` are ignored until you run `turbid trust` for that file
  (see [usage.md](usage.md#repo-config-and-trust)), and again after it changes.
- Turbid itself never logs the bodies and prompts it sends to plugins; what a plugin does with
  them is up to the plugin.

## The example plugin

[`assets/plugins/example-route-plugin.py`](../assets/plugins/example-route-plugin.py) is a
complete plugin in Python 3 for the `route` and `event` hooks:

- `route`: during office hours, a `compaction` request goes to the first local candidate
  first; the other candidates keep their order behind it. Other classes, and every class
  outside office hours, are left alone. Office hours come from `TURBID_OFFICE_HOURS` as
  `START-END` in whole local hours (default `09-18`, 09:00 to 17:59).
- `event`: writes one line per trace to stderr, which ends up in the daemon log.
- Any other call gets a JSON-RPC `-32601` error, which the daemon ignores.

To use it (on Windows, through a `.cmd` file: see [windows.md](windows.md#not-on-windows)):

```sh
mkdir -p ~/.config/turbid/plugins
cp assets/plugins/example-route-plugin.py ~/.config/turbid/plugins/office-hours.py
chmod +x ~/.config/turbid/plugins/office-hours.py
```

Then add the `[plugins]` section from [Set up](#set-up). You can try it by hand, without the
daemon:

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"route","params":{"class":"compaction","candidates":["claude:sonnet","local:qwen"]}}' \
  | TURBID_OFFICE_HOURS=00-24 ~/.config/turbid/plugins/office-hours.py
# {"jsonrpc": "2.0", "id": 1, "result": {"candidates": ["local:qwen", "claude:sonnet"]}}
```
