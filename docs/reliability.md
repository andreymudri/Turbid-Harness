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
- the [vLLM, SGLang and LM Studio backends](#new-backends);
- four checks on local answers: [served context and truncation](#served-context-and-truncation),
  [command risk](#command-risk), [schema dialects](#schema-dialects) and the
  [prefix cache](#prefix-cache).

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
| `context_truncated` | A local answer's input tokens suggest the server cut the prompt (see [served context](#served-context-and-truncation)). The incident holds numbers only: the estimate, the input tokens, the served and the configured context |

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

Every backend, Anthropic included, gets 2 s to accept a connection and up to 10 minutes to
start answering (a large prompt can take that long to process locally). There is no limit on
how long a whole answer takes: a stream that keeps arriving is never cut off, and one that goes
silent for 2 minutes after it started fails as a broken stream.

## Served context and truncation

A backend's `context` in the config is optional. Unset, Turbid follows the window the server
serves, whatever its size. Set, it is a cap: Turbid uses the smaller of it and the served window,
so a `context` left at an old value keeps Turbid below a window the server has since grown
(`turbid run` and `turbid doctor` say so, and `turbid doctor --fix` removes it). The server
may also serve less than `context`, and Ollama does not refuse a prompt that is too long: it cuts it and answers
anyway, so the model works from a prompt missing its start without anyone noticing. Its
Anthropic-compatible endpoint also offers no way to set `num_ctx` per request. With
`features.served_context` on (the default), Turbid asks the server what it really serves:

| Kind | Where the served context comes from |
| --- | --- |
| `ollama` | `context_length` of the configured model in `GET /api/ps`. Ollama lists only loaded models there, so the value is unknown while the model is not loaded. `:cloud` models are not asked |
| `llama-cpp` | `n_ctx` in `GET /props`, divided by `total_slots`: each slot gets its share |
| others | Not asked; the configured `context` applies alone |

What it does with it, in API-key mode and in [local-only runs](local-only.md):

- **The up-front limit.** Every request to a local model is estimated (about four characters per
  token, tool schemas included) and compared with the smaller of `context` and the served
  context. Over it, the backend is not called and the local attempt fails with a 400
  `invalid_request_error`, for example `prompt is too long: about 5000 tokens > 4096 maximum for
  local model qwen; the server serves only 4096 tokens of context; run /compact or see turbid
  doctor`. In a local-only run that is the error Claude Code gets.
- **When it is learned.** The proxy never waits for the server before a request. After each
  local answer it reads the served context in the background and keeps it for 60 s. So the
  first request after the daemon starts, and a request more than 60 s after the value was
  read, are checked against `context` alone (with `context` unset, against no limit until the
  value is read; `turbid run --local` reads it before starting).
- **Truncation.** After an answer, Turbid compares the input tokens the server reports with the
  served context and with the estimate. When they come within 32 tokens of the served context,
  or are less than half the estimate (for estimates of 1024 tokens or more), the trace is marked
  `truncation suspected`, a `context_truncated` [incident](#incidents) is recorded with numbers
  only, and the served context is read again after that request.
- **`turbid run --local`** sets `CLAUDE_CODE_MAX_CONTEXT_TOKENS` from the served context: all of
  it with `context` unset, or when it is smaller than `context` (see
  [local-only.md](local-only.md#what-it-guarantees)).

What you see: `turbid why` prints `served context: 4096 (config says 16384) — see turbid
doctor` when the server serves less than configured, and `truncation suspected`; the TUI's trace
detail has `served` and `truncated` rows, and the compact trace line ends with `trunc?`.
`turbid doctor` measures the served context after a real request and prints the server-side fix
(see [usage.md](usage.md#check-the-setup-turbid-doctor)).

Limits: for Ollama the served context is set on the server, by `PARAMETER num_ctx` in the
model's Modelfile or, without one, by `OLLAMA_CONTEXT_LENGTH`, and never above the context the
model was trained for. Turbid only reads it and cannot raise it per request. It never sends a
`num_ctx` of its own, even when it loads a model: Ollama reloads a model whose options differ
from the next request's, and requests through the Anthropic-compatible endpoint carry none, so
the window would fall back on the next turn. The fix is to raise the window on the server (see
[local-only.md](local-only.md#small-gpus-8-gb)). The token estimate is rough, so a request
close to the limit can pass and still be cut.

## Command risk

A `Bash` call from a local model runs on your machine with your permissions. In a
[local-only run](local-only.md) that model is often an abliterated one, with its refusals
removed, so nothing in the model stops it from writing `rm -rf ~`. With `features.command_risk`
on (the default), every `Bash` call in a local answer, and every call to a tool listed in
`command_risk.extra_tools`, is rated before Claude Code gets it. Answers from Claude are not
checked.

The check reads only the command text: it splits it into simple commands (`;`, `&&`, `||`,
`|`), looks through `sudo`, `pkexec`, `env` (also `env -S`), `xargs`, `nsenter`, `taskset`,
`firejail`, `bwrap`, `coproc` and similar wrappers, and checks the inner text of
`sh -c`, `bash -c`, `eval`, `$(…)`, backticks and `<(…)` too, up to four levels deep (deeper
counts as destructive). Paths are resolved, without touching the disk, against the working
directory Claude Code names in its system prompt; `~` and `$HOME` are taken from that path when
it is under `/home/<user>`, `/Users/<user>` or `/root`. A target it cannot resolve, such as
`"$BUILD"`, counts as the worse case. Each call gets one of three levels:

| Level | Examples |
| --- | --- |
| Destructive | `rm -rf ~`, `rm -rf /`, deleting outside the workspace (`rm -rf ../other`, `rm /etc/hosts`, `rm -rf /tmp` itself or `rm -rf /tmp/*`), `rm -rf .` (the whole workspace), `find / -delete`, `dd` onto a disk, `mkfs`, `echo hi > /etc/hosts`, `git reset --hard`, `git clean -fdx`, `git push --force`, `git branch -D`, `chmod -R 777 /`, `curl … \| sh` or `source <(curl …)`, a command word built by brace expansion (`{rm,-rf,~}`), git running a program from its arguments or config (`git -c core.sshCommand='rm -rf ~' fetch`, `git fetch --upload-pack=…`, `git clone -u …`, `git config core.hooksPath …`), a fork bomb, and `sudo` around any command that would otherwise be caution, such as `sudo apt install jq` or `sudo rm /tmp/x` |
| Caution | Deleting inside the workspace (`rm -rf target`), deleting a named path under `/tmp` or `/var/tmp` (`rm -rf /tmp/build`), installing packages (`pip install`, `apt-get install`), `kill -9` and `pkill`, `git checkout -- .`, `git stash drop`, moving files in from outside the workspace (`mv ../other-project/src ./vendored`), a command that does not parse |
| Safe | Everything else, including look-alikes such as `echo rm -rf /`, `grep -r "rm -rf" .`, `ls > /tmp/listing.txt` and `sudo ls` |

What happens depends on `command_risk.action`:

- **`block`** (the default): a destructive call never reaches Claude Code. In its place Claude
  Code gets a text block, `[turbid] Blocked a destructive shell command from the local model
  (deletes the root or home directory). Command: rm -rf ~. Run it yourself if you really want
  it.`, and when it was the answer's only tool call, the turn ends (`stop_reason: end_turn`).
  The stream guard already holds every `tool_use` block until its JSON closes, so a streamed
  call is blocked before anything of it goes out. Caution calls go through and are only marked.
- **`warn`**: every call goes through; the trace is marked.
- **`off`**, or `features.command_risk = false`: no check.

What you see: `turbid why` prints a line such as `command risk: blocked destructive: deletes
outside the workspace (h:1a2b3c4d)` or `command risk: warned caution: installs packages
(h:…)`, for the worst call of the answer; the TUI's trace detail has a `risk` row and the
compact line ends with `risk`. The trace holds the level, the category and the first 8 hex
digits of the command's SHA-256, never the command (ADR-009). The `h:xxxxxxxx` label is a short, unsalted SHA-256 prefix, so
someone who has the trace database can recognise a common command by hashing it (the database
is mode 0600). The command appears only in the
notice Claude Code gets.

Limits: **this is not a sandbox.** It rates command text with fixed rules. It does not look
inside a script the model wrote earlier and then runs (`bash cleanup.sh` is safe to it), nor
into code run by an interpreter beyond a few simple patterns (`python3 -c "import shutil;
shutil.rmtree(…)"` is safe to it), nor at `make` targets. It cannot see two-step attacks, where
one call writes a script and a later call runs it, or commands run on another machine
(`ssh host 'rm -rf …'`). It only knows file damage: `docker system prune` or `kubectl delete`
are safe to it. It does not check Claude Code's `Write` and `Edit` tools. Claude Code's
own permission prompts still apply on top of it; keep them on for a local model.

## Schema dialects

Local servers accept different subsets of JSON Schema in a tool's `input_schema`, and some
reject a request whose schemas use a keyword they do not know. Claude Code's tools, and MCP
tools even more, use keywords such as `patternProperties`, `not` or `$ref`. With
`features.schema_dialects` on (the default), the copy of the tools sent to a local backend is
rewritten to the keywords that backend kind accepts. The stream guard still checks the model's
calls against the original schemas, and backends of kind `anthropic` get them untouched.

| Kind | Kept |
| --- | --- |
| `llama-cpp`, `vllm`, `sglang`, `lm-studio` | `type`, `properties`, `required`, `items`, `enum`, `const`, `description`, `title`, `default`, `additionalProperties`, `anyOf`, `oneOf`, `allOf`, `$ref`, `$defs`, `definitions`, `nullable`, `format`, `minimum`, `maximum`, `minItems`, `maxItems`, `minLength`, `maxLength`, `pattern`, `examples`, plus `prefixItems`, `exclusiveMinimum`, `exclusiveMaximum` and `multipleOf` |
| `ollama` | The same first list without `$ref`, `$defs`, `definitions`, `pattern` and `format`. A `$ref` to `#/$defs/…` or `#/definitions/…` is first replaced by the definition it points to (up to 8 levels; a recursive one becomes `{"type": "object"}`), then the definitions are removed |

Every other keyword is removed, wherever it appears in the schema. With
`schema_dialects.describe_dropped` on (the default), a removed constraint that can be said in
words is appended to the property's `description`, so the model still sees it. For Ollama,
`pattern` and `format` survive only that way: `{"description": "Path", "pattern": "^a",
"format": "uri"}` becomes `{"description": "Path (format uri), (must match pattern ^a)"}`.

Turbid also learns. When a local backend answers 400 and its error names a schema keyword (such
as `Unsupported JSON schema keyword: 'maxLength'`), Turbid records the keyword for that backend
in `~/.local/share/turbid/schema-quirks.json` (0600) and sends the same request to the same
backend once more without it. Later requests leave it out up front. A keyword already learned
is not retried. To forget what was learned, delete that file.

What you see: `turbid why` prints `schema: dropped patternProperties, not`, and the TUI's trace
detail has a `schema` row.

Limits: a removed keyword no longer constrains what the model writes, so a call can still break
the original schema; the guard then fails it as usual. Only a 400 whose text names a keyword is
learned from.

## Prefix cache

Local servers keep the start of the last prompt in a cache and only process what comes after
it. When the start changes, the whole prompt is processed again, and a long Claude Code prompt
can take many seconds on a local GPU. With `features.prefix_monitor` on (the default), Turbid
compares each request to a local backend with the previous request of the same session on the
same backend, segment by segment (model, system prompt, tools, then each message), and estimates
how many tokens the server could reuse. When at least `prefix_cache.min_missed_tokens` (1024)
would have to be processed again, it names the cause:

| Cause | Meaning |
| --- | --- |
| `first_request` | The session's first request to this backend |
| `system_changed` | The system prompt changed |
| `tools_changed` | The tool list or a tool's schema changed |
| `history_rewritten` | An earlier message changed, for example after compaction |
| `model_changed` | The model changed: nothing is reused |
| `evicted_by_other_session` | Another session used this backend in between, so the cache likely holds its prompt |

Appending a few messages, the normal course of a conversation, is not a miss. When the new
messages alone hold `min_missed_tokens` or more (a large tool result, say), the monitor still
reports a miss, and names it `history_rewritten` although nothing earlier changed. Requests
without a session id are not compared: they show 0 tokens reused and no cause.

What you see: `turbid why` prints `prefix cache: reused 18200 of 21000 tokens` or `prefix cache
miss: system_changed, 21000 tokens reprocessed`, followed by `(server reported 18000 cached)`
when the backend reports `cache_read_input_tokens`; the TUI's trace detail has a `prefix` row and
the compact line ends with `miss` on a miss.

Limits: these are estimates. Turbid keeps only a hash and a token estimate of each segment
(never prompt text, and at most 256 session and backend pairs) and does not read the server's
cache: a server can have dropped its cache for reasons Turbid cannot see, or reuse more than
estimated. When the server reports `cache_read_input_tokens`, that number is the real one.

The ideas behind these four checks, and the grouped `grep` of the local agents, come from
[jcode](https://github.com/1jehuang/jcode) (MIT, © 2025 Jeremy Huang).
