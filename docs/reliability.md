# Reliability: the stream guard, incidents and self-repair

> [Leia em português](reliability.pt-BR.md)

Local models fail in ways Claude does not: a tool call with broken JSON, a call to a tool the
request never offered, the same text over and over. Milestone M3 makes those failures safe for
Claude Code and turns each one into something you can fix. This guide covers:

- [the stream guard](#the-stream-guard) and [escalation](#escalation-and-cool-off), in API-key
  mode;
- [incidents](#incidents) and the [`turbid improve`](#turbid-improve) flow;
- the [conformance fixtures](#conformance-fixtures) that keep fixes fixed;
- [shadow replay](#shadow-replay-and-capture) and what capture keeps on disk;
- [OpenTelemetry export](#opentelemetry-export);
- the [vLLM, SGLang and LM Studio backends](#new-backends).

Every config key named here is described in [configuration.md](configuration.md).

## The stream guard

In API-key mode (see [api-key-mode.md](api-key-mode.md)) every answer from a local model passes
through the guard before Claude Code sees it (ADR-005). Answers from Claude are not guarded.

The guard works event by event, so streaming stays streaming:

- Text and thinking deltas go out as they arrive.
- A `tool_use` block is held until its `content_block_stop`. Then its input JSON is parsed and
  checked against the `input_schema` of that tool in the request, and the whole block goes out
  at once, or not at all.
- A text block that starts like a tool call written as text (`<tool`, `{` or a ```` ``` ````
  fence) is held until it is clear what it is. It is released as soon as it cannot be a single
  call any more: the fence's language is not `json` (or empty), text follows the closed fence,
  JSON object or `</tool_call>`, or the block grows past 4 KB. When it is exactly one call to a tool the
  request offers, for example `<tool_call>{"name": "read", "arguments": {...}}</tool_call>`,
  Claude Code gets it as a real `tool_use` block. The trace's verdict is then `repaired`.
- `message_start` and `ping` frames wait until the first content event, so a failure before
  any content can still fall back to the next target without Claude Code noticing. While
  Claude Code gets nothing for 5 s (a silent backend or a held block), the proxy sends it a
  `ping` so the connection stays alive.

The guard fails an answer when:

| Failure | What happened |
| --- | --- |
| Malformed tool input | The input of a tool call is not valid JSON |
| Schema violation | The input does not match the tool's `input_schema` (for example a missing required key) |
| Unknown tool | A call to a tool the request does not offer |
| Repeated tool call | The same tool with the same input three times in a row, counting the calls at the end of the earlier turns (any different call in between starts the count again), or three times within one answer. An edit/test cycle or re-reading a file after an edit is not a repeat |
| Text loop | The same 40-character passage three times within the last 200 characters of text. Passages with fewer than 8 different non-space characters (`====` banners, `----` rules, deep indentation) do not count |
| Empty answer | The answer ended with no content block at all |

The stream guard fails on the first bad tool call; `escalation.max_bad_tool_calls` applies to
the local agents behind `local_explore` and `local_review`, not to the guard.

Guard failures, and the details in traces and incidents, name tools and schema keys, never
prompt or answer text. A tool name is shown only when the request declares that tool and the
name is at most 64 characters of `A-Z a-z 0-9 _ . : -`; any other name (one the model made up,
say) appears as a label with its length and a short hash, such as
`<undeclared tool, 42 chars, h:1a2b3c4d>`. Event and field names a backend invents are
labelled the same way in incidents.

## Escalation and cool-off

What happens after a guard failure depends on whether Claude Code already got content:

- **Before any content.** Nothing has reached Claude Code yet, so the proxy tries the next
  target of the route, usually Claude. Claude Code sees one normal answer. The trace's verdict
  is `escalated`, with `escalated_to` naming the target that answered.
- **After content went out.** The stream cannot be taken back. The proxy ends it with an
  `overloaded_error` event, which Claude Code retries, and starts a **cool-off**: the next
  `escalation.cooloff_turns` requests (3 by default) of the same session and request class go
  to Claude. The error message says so, for example "local model qwen produced an invalid tool
  call; Turbid will use Claude for the next 3 turns". After the cool-off, the class goes back to
  the local model.

A cool-off needs a session id (Claude Code sends one), and is never started for requests whose
content must stay local (`privacy.local_only`). `cooloff_turns = 0` turns cool-offs off.
A [`stream_end` plugin](plugins.md) can ask for a cool-off too.

Live cool-offs show up in the Claude Code status line (`1 escalated to Claude (subagent 2 turns
left)`), on the dashboard's Overview screen under Escalations, and in
`turbid daemon status --json`. Requests a cool-off sends to Claude are traced with the rule
`escalation`; `turbid why` explains them.

## Incidents

An incident is something Turbid failed to handle (ADR-013). The daemon records one when:

| Kind | When |
| --- | --- |
| `guard_failure` | The guard rejected a local answer |
| `unknown_field` | A request body has a field Turbid does not know (a new Claude Code release, usually); the request is still served |
| `unparsed_event` | A local backend sent an SSE event Turbid does not know; the stream goes on |
| `backend_error` | A local backend failed in a way Turbid has no rewording for (not a context overflow, not an unreachable server) |
| `panic` | A proxy request handler or another daemon task panicked. A handler's panic is one incident naming the request's trace; Claude Code gets an `api_error` and the daemon keeps serving. Panics outside the daemon's tasks are not recorded |
| `vault_error` | A vault call failed |

The same problem recorded again does not make a new incident: each incident has a stable id
(such as `i-3f2a9c1e`) made from its kind and signature, and counts how often it was seen, with
the first and last time. It also keeps the Turbid, Claude Code and backend versions, the trace
of the request that first hit it, and a redacted fixture: the request or event with every
`text`, `content`, `input`, `system` and `thinking` string, and every other string longer than
32 characters, replaced by `<redacted N chars>`. Incidents never hold prompt text.

Incidents live in `~/.local/share/turbid/incidents/`, one JSON file each (folder 0700, files
0600). To look at them:

```sh
turbid incidents                 # list, most recently seen first
turbid incidents show i-3f2a9c1e # versions, trace id and the redacted fixture
turbid incidents dismiss i-3f2a9c1e
```

`incidents` works without a daemon: it reads the folder directly. The dashboard's Incidents
screen (`5`) shows the same list, with the detail of the selected one; `d` then `y` dismisses
it, `i` shows the `turbid improve` command for it. An incident is `open`, `drafted` (a fix was
drafted), `fixed` or `dismissed`.

## `turbid improve`

`turbid improve` drafts a fix for an incident as a pull request, with headless Claude Code
doing the work in a separate git worktree. It never merges anything.

Set it up once, in `~/.config/turbid/config.toml`:

```toml
[self_repair]
repo = "~/src/Turbid-Harness"   # your clone of Turbid-Harness
# claude = ["claude"]           # the command it runs, program first
# max_turns = 40
# base = "main"                 # the branch fixes start from
```

Then:

```sh
turbid improve --dry-run           # show what it would do for the most recent open incident
turbid improve                     # draft a fix for the most recent open incident
turbid improve i-3f2a9c1e          # for this incident
turbid improve --all               # for every open incident, one after the other
```

For each incident it:

1. refuses when `features.self_repair = "off"`, when `self_repair.repo` is unset, or when that
   folder is not a git checkout of Turbid-Harness (it must have `crates/turbid-daemon`);
2. runs `git -C <repo> worktree add -b improve/<id> <data_dir>/improve/improve-<id>-<random> <base>`.
   `<data_dir>/improve` is made private to you (0700; a symlink there is refused), the random
   suffix makes the path unpredictable, and a path that already exists is refused;
3. writes the incident as `crates/turbid-daemon/tests/fixtures/conformance/incident-<id>.json`
   in the worktree: its metadata and its redacted fixture;
4. runs `claude -p <prompt> --max-turns <max_turns> --permission-mode acceptEdits` in the
   worktree. The prompt names the incident only by its id and kind (the title and signature
   may hold names a model made up, so Claude reads them from the fixture file, as data). It
   tells Claude to read the repo's rules, complete the fixture into the
   [conformance format](#conformance-fixtures) and watch it fail, fix the cause, run the tests,
   fmt and clippy, commit with the repo's git identity and no AI attribution trailers, push the
   branch and open a **draft** pull request linking the incident, and never merge, never push to
   the base branch and never mark the pull request ready;
5. prints Claude's output, and the pull request URL when one was printed. When Claude exits 0
   and printed a pull request URL, the incident becomes `drafted`. Otherwise it stays `open`,
   `improve` warns naming the worktree, files no learning and exits non-zero.

The worktree stays in place for you to review either way. `--dry-run` prints the worktree,
branch, fixture path and the exact `git` and `claude` commands without creating or running
anything. Without ids, `improve` takes the most recent open incident and says how many more
are open; `--all` takes them all. Incidents that are not `open` are skipped unless you name
them.

Safety:

- Nothing is merged and nothing is pushed to the base branch by Turbid; the pull request is a
  draft for a person to review.
- The fixture carries only the redacted incident, never prompt text.
- Claude runs with `acceptEdits` inside the worktree, not your working copy.
- `turbid doctor` checks `self_repair.repo` when it is set.

## Conformance fixtures

`crates/turbid-daemon/tests/conformance.rs` replays every `*.json` in
`crates/turbid-daemon/tests/fixtures/conformance/` through the real proxy against mock backends
and checks the result (ADR-011). The fixtures cover shapes Claude Code and local servers
produce: parallel tool rounds, thinking then text then a tool call, an aborted stream,
`<system-reminder>` text mid-conversation, ping keepalives, a context overflow and the
`count_tokens` fallback. The format is in that folder's
[README](../crates/turbid-daemon/tests/fixtures/conformance/README.md).

`turbid improve` adds `incident-<id>.json` files to the same folder. Such a file fails the test,
naming itself, until it is completed with `request`, `backend` and `expect`; after the fix it
passes and stays as the incident's regression test.

```sh
cargo test -p turbid-daemon --test conformance
```

## Shadow replay and capture

Shadow replay checks, before you route a class to a local model, how often the local answer
would have agreed with Claude's on your own recent requests (ADR-012).

It reads from the capture store, which is **off by default**. With it on, every request Claude
answers with a 2xx through the proxy is saved together with Claude's answer, per request
class, under `~/.local/share/turbid/captures/<class>/` (folders 0700, files 0600, only you can
read them). Only the newest `capture.max_per_class` (200) per class are kept. These files hold
full prompt text: the capture store is the only place Turbid keeps request bodies. Turn it on
only if that is fine for you:

```toml
[capture]
enabled = true
```

Then replay a class against a local target:

```sh
turbid shadow local:qwen8b --class auxiliary        # the newest shadow.min_samples captures
turbid shadow local:qwen8b --class auxiliary -n 50
turbid shadow runs                                  # every run, newest first
```

A run sends each captured request, non-streaming and with the target's model, to the local
target only (never to Anthropic), at background priority through the backend's queue; a
request whose turn comes while local work is paused is skipped. Each local answer is guarded
and compared with Claude's: when Claude called tools, the local answer must call the same
tools in the same order with valid inputs; otherwise it must have text, not be cut off, and
share enough words with Claude's answer. A request the local backend fails is a disagreement
whose reason names only the kind of failure, such as `backend returned 400`, never the error
body (which may quote the prompt). `turbid shadow` prints the agreement table; the run is
kept in `~/.local/share/turbid/shadow_runs.json`.

The tuner uses runs as evidence: it proposes sending a class to a local target first only
after a run for that target and class (whatever `probes.required` says), newer than 7 days,
with at least `shadow.min_samples` (20) samples and an agreement of at least `shadow.min_agreement`
(0.9). The proposal cites it, for example "shadow replay matched Claude on 19 of 20 captured
requests".

## OpenTelemetry export

With `features.otel` on, the daemon exports every trace as an OTLP/HTTP span with a JSON body
(ADR-023):

```toml
[features]
otel = true

[otel]
endpoint = "http://127.0.0.1:4318/v1/traces"   # the default
service_name = "turbid"
# headers_env = "TURBID_OTEL_HEADERS"          # a variable holding "key=value,key2=value2"
```

Each span is named `chat <target name>` and carries the GenAI attributes
`gen_ai.operation.name`, `gen_ai.system` (the backend kind such as `ollama` or `vllm`, or
`anthropic` for Claude), `gen_ai.request.model`, `gen_ai.usage.input_tokens` and
`gen_ai.usage.output_tokens`, plus `turbid.class`, `turbid.target`, `turbid.rule`,
`turbid.verdict`, `turbid.escalated_to` and `turbid.origin`. Only those keys: spans never carry
prompt or answer text (ADR-009). Spans are sent in batches of up to 64, at most 2 s after the
first is queued; a failed batch is retried once and then dropped, and the queue holds 1024
traces. Turbid keeps working when the collector is down; `turbid doctor` warns when it is not
reachable.

To look at the spans with Jaeger:

```sh
docker run --rm -p 16686:16686 -p 4318:4318 jaegertracing/all-in-one:latest
turbid feature otel on
```

Open `http://localhost:16686` and pick the `turbid` service.

With Grafana, the `grafana/otel-lgtm` image bundles an OTLP collector, Tempo and Grafana:

```sh
docker run --rm -p 3000:3000 -p 4318:4318 grafana/otel-lgtm
```

Open `http://localhost:3000` (user and password `admin`), then Explore, Tempo, and search for
the `turbid` service.

## New backends

M3 adds three server kinds that speak Anthropic's `/v1/messages` themselves, like Ollama:

| Kind | Server | Default address | Health check |
| --- | --- | --- | --- |
| `vllm` | [vLLM](https://docs.vllm.ai) | `http://127.0.0.1:8000` | `GET /health` |
| `sglang` | [SGLang](https://docs.sglang.ai) | `http://127.0.0.1:30000` | `GET /health` |
| `lm-studio` (or `lmstudio`) | [LM Studio](https://lmstudio.ai) | `http://127.0.0.1:1234` | `GET /v1/models` |

```toml
[backends.big]
kind = "vllm"
url = "http://127.0.0.1:8000"
model = "Qwen/Qwen3-32B"
context = 32768
slots = 4
```

`turbid init` also looks for these servers on their default ports, and `turbid doctor` checks
them like any other backend. Turbid lists their models from `GET /v1/models` and does not load
or unload models on them. Token counts use the server's `/v1/messages/count_tokens` when it
serves one. `tool_choice` is passed on to vLLM and SGLang; LM Studio does not get it.
For a server that needs an API key, set `api_key_env` on the backend to the name of an
environment variable holding it; Turbid then sends `Authorization: Bearer <key>` (nothing when
the variable is unset or empty).
