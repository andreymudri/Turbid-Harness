# Conformance fixtures

`crates/turbid-daemon/tests/conformance.rs` replays every `*.json` file in this directory
through the real API-key proxy (a daemon on a temporary `TURBID_HOME`), with wiremock playing
the local backend (Ollama) and Anthropic, and checks the `expect` block. One test,
`every_fixture_replays_through_the_proxy`, loops over the files and lists every failing file
by name with the reason. Run it with:

```sh
cargo test -p turbid-daemon --test conformance
```

## Format

```json
{
  "name": "parallel-tools",
  "request": {
    "path": "/v1/messages",
    "headers": {"anthropic-version": "2023-06-01", "x-claude-code-request-class": "subagent"},
    "body": {"model": "claude-sonnet-4-5", "max_tokens": 256, "stream": true, "messages": []}
  },
  "backend": {
    "kind": "local",
    "status": 200,
    "sse": [["message_start", {"type": "message_start", "message": {}}], ["message_stop", {"type": "message_stop"}]],
    "delay_ms": 0
  },
  "expect": {
    "status": 200,
    "events": ["message_start", "message_stop"],
    "verdict": "ok",
    "target": "local:qwen",
    "incident_kind": "guard_failure",
    "error_type": "overloaded_error",
    "json_keys": ["input_tokens"],
    "backend_requests": 1,
    "forwarded": true
  }
}
```

`request`
- `path`: optional, `/v1/messages` by default; `/v1/messages/count_tokens` for token counts.
- `headers`: sent as given. The test adds the proxy's bearer token. The
  `x-claude-code-request-class` header (default `main`) picks the class the route matches.
- `body`: the request body, sent as JSON.

`backend`
- `kind`: `local` or `claude`.
  - `local`: the answer comes from the local Ollama backend `qwen` (model `qwen3:8b`), and the
    route is `to = ["local:qwen", "claude:sonnet"]`, so a local failure falls back to a Claude
    mock that answers the text "from claude".
  - `claude`: the route is `to = ["claude:sonnet"]` and the answer comes from the Anthropic
    mock.
- `status`: the HTTP status of the answer, 200 by default.
- `sse`: `[event, data]` pairs, sent as an `text/event-stream` body. A JSON `data` is
  serialised; a string `data` goes out verbatim, so a fixture can send malformed data.
- `json`: a JSON body instead of `sse`.
- `delay_ms`: optional delay before the mock answers.

`expect`: `status` is required, plus at least one of `events`, `error_type` or `json_keys`.
- `status`: the HTTP status Claude Code sees.
- `events`: every SSE event name Claude Code sees, in order.
- `error_type`: the `error.type` of the final SSE `error` event, or of a JSON error body.
- `verdict`: the newest trace's verdict: `ok`, `repaired`, `failed`, `escalated` or `paused`.
  Leave it out when no trace is written (`count_tokens` requests write none).
- `target`: the newest trace's target, for example `local:qwen` or `claude:sonnet`.
- `incident_kind`: an incident of this kind exists afterwards (`guard_failure`,
  `unparsed_event`, `backend_error`, ...).
- `json_keys`: keys the JSON answer has.
- `backend_requests`: how many requests the `backend.kind` mock got on `request.path`.
- `forwarded`: when `true`, the `messages` and `tools` the backend got equal the request's.
  `system` is not compared: the local backend drops `cache_control` from system blocks.

Other top-level keys (`name`, and the incident metadata below) are ignored by the test.

## Fixtures

| File | What it covers |
|---|---|
| `parallel-tools.json` | An earlier round of two parallel tool calls and their results, then a local answer with text and two tool calls; passes through unchanged. |
| `thinking-text-tool.json` | A thinking block, then text, then a tool call, from a local model; passes through unchanged. |
| `aborted-stream.json` | The local stream ends after some text without `message_stop`; Claude Code gets an `overloaded_error` event and the trace is `failed`. |
| `system-mid-conversation.json` | `<system-reminder>` text inside user turns, after a tool result; the messages reach the backend unchanged. |
| `ping-keepalive.json` | `ping` events before and between content are passed on in order. |
| `context-overflow.json` | The local backend answers a llama.cpp context-size 400; the request falls back to Claude and the trace is `escalated`. |
| `count-tokens-fallback.json` | Anthropic's `count_tokens` answers 529; the proxy answers with its own estimate. |

## Incident fixtures

`turbid improve` writes `incident-<id>.json` here. It starts with the incident's metadata and
its redacted fixture (no prompt text), but no `request`, `backend` or `expect`; the test fails
on such a file, naming it, until it is completed into the format above. The fixture must fail
for the incident's reason before the fix, and pass after it.
