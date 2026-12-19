# Remote and OpenAI-compatible backends: qe and DGX-class boxes

Date: 2026-12-19. Status: design for review. Target release: 0.5.0.

## Goal

Turbid must be able to use two kinds of backend it cannot use today:

1. **qe**, our own inference engine (`~/Projects/llm`, a hand-written PTX engine for Qwen3-8B).
   qe serves Ollama's `/api/chat`, `/api/generate`, `/api/ps`, `/api/show`, `/api/version` and
   OpenAI's `/v1/chat/completions` and `/v1/models` (`~/Projects/llm/src/server.c:1-10`). Every
   Turbid adapter sends inference as Anthropic `/v1/messages` (`crates/turbid-backends/src/compat.rs:1`),
   which qe does not serve. A `kind = "ollama"` backend pointed at qe passes the health check and
   then fails on the first request.
2. **A GPU box on another host**: a DGX Spark-class machine (GB10) or a datacenter or cloud GPU
   server (H100/B200-class) running vLLM, SGLang, Ollama, llama.cpp, or any OpenAI-compatible
   server (TensorRT-LLM, NIM), and later qe itself once it is ported (see *Follow-up spec*).

Remote URLs and `trusted_remote` already exist (`crates/turbid-core/src/config.rs:612-632`).
What is missing for remote boxes:

- auth for the `ollama` and `llama-cpp` kinds (only `vllm`, `sglang` and `lm-studio` send
  `api_key_env`);
- a way to reach a box without exposing its port;
- the GPU pause is global: the watcher reads the local `nvidia-smi` and makes every local target
  unavailable (`crates/turbid-daemon/src/lib.rs:253`, `crates/turbid-daemon/src/routing.rs:594`).
  A game on the desktop GPU therefore also stops work bound for the DGX.

Success means:

- a `kind = "qe"` backend answers `local_ask`, `local_summarize`, `local_explore` and
  `local_review`, passes the probes it is good enough for, and serves API-key-mode classes
  through the proxy, with the stream guard working on its tool calls;
- a `kind = "openai"` backend does the same for any `/v1/chat/completions` server;
- a backend with `ssh = "host"` is reached through a tunnel the daemon keeps up;
- with a game holding the desktop GPU, requests whose route lists a remote backend after a local
  one go to the remote backend instead of waiting;
- `turbid doctor` says what is wrong with a remote backend (unreachable, 401, tunnel down,
  local-only route to an untrusted host).

## Decisions

| Decision | Choice |
| --- | --- |
| How Turbid talks to qe | A generic OpenAI adapter in Turbid (`kind = "openai"`), plus `kind = "qe"` as the same adapter with qe defaults. qe is not changed |
| Remote targets | DGX Spark-class and datacenter/cloud boxes running existing servers. Porting qe to them is a separate spec |
| Order | This spec (Turbid) first; the qe port spec in `~/Projects/llm` after |
| Reaching a box | Direct URL with a bearer key, or an optional per-backend SSH tunnel |
| Tunnel mechanism | The system `ssh -N -L`, supervised by the daemon. No embedded SSH client |
| Failover | A paused or busy local target is skipped like an unhealthy one; the router tries the next local target in the route's order. No new config |
| TLS | `https://` with the OS trust store only. No custom CA, no mTLS |

## Items

### 1. The `openai` backend kind

New file `crates/turbid-backends/src/openai.rs`, a `Backend` implementation, and a new
`BackendKind::Openai` (`openai` in config).

**Request translation (Anthropic → OpenAI chat completions).**

- `system` (string or blocks) → a leading `{"role":"system"}` message.
- user/assistant text blocks → `content` strings (adjacent text blocks joined with `\n\n`).
- assistant `tool_use` blocks → `tool_calls[]` (`id`, `type: "function"`, `function.name`,
  `function.arguments` as the JSON-encoded `input`).
- user `tool_result` blocks → one `{"role":"tool","tool_call_id":…,"content":…}` message each,
  in order, before any text of the same user turn; `is_error: true` prefixes the content with
  `Error: `.
- assistant `thinking` blocks → dropped from the request (they are the model's own output).
- `image` and `document` blocks → the request fails with `BackendError` "this backend does not
  accept images", which the proxy treats like any local failure (escalation per M3).
- `tools[]` → `tools[]` of `{"type":"function","function":{name,description,parameters}}`,
  after the existing per-kind schema normalisation (`config.rs:530`).
- `tool_choice`: `auto` → `"auto"`, `any` → `"required"`, `{type:"tool",name}` →
  `{"type":"function","function":{"name":…}}`, `none` → `"none"`.
- `max_tokens`, `temperature`, `top_p`, `stop_sequences` → `max_tokens`, `temperature`,
  `top_p`, `stop`. `top_k` is sent as `top_k` (vLLM, SGLang and qe accept it; others ignore it).
- `thinking: {type:"enabled"}` → `"think": true` for `qe` only; ignored for `openai`.
- `stream: true` always, with `stream_options: {"include_usage": true}`.
- `model` → the backend's configured `model`, or the first id from `/v1/models` when unset.

**Response translation (OpenAI SSE → Anthropic SSE).** The adapter emits the Anthropic event
sequence the rest of Turbid already consumes, so the stream guard, escalation, traces and
conformance fixtures need no change:

- `message_start` on the first chunk (id `msg_` + the chunk id, the configured model name,
  usage zero).
- `delta.reasoning_content` (or `delta.reasoning`) → a `thinking` content block.
- `delta.content` → a `text` content block.
- `delta.tool_calls[i]` → one `tool_use` block per index: `content_block_start` when the index
  first appears (with `id` and `name`), `input_json_delta` for each `arguments` fragment.
  An id missing from the server becomes `toolu_` + a random suffix.
- A block is closed (`content_block_stop`) when the next block of a different kind or index
  starts, and all open blocks close at the end.
- `finish_reason`: `stop` → `end_turn` (or `stop_sequence` with the matched string when the
  request had `stop_sequences` and the text ends with one), `length` → `max_tokens`,
  `tool_calls` → `tool_use`, `content_filter` → `refusal`, anything else → `end_turn` and a
  `warn` log naming the value.
- Final `usage` chunk → `message_delta.usage` (`prompt_tokens` → `input_tokens`,
  `completion_tokens` → `output_tokens`). Without a usage chunk, output tokens are counted as
  the number of content chunks and the trace marks the count as estimated.
- `message_stop` at `[DONE]`.
- A non-2xx status, or an `error` object in the stream, becomes a `BackendError` carrying the
  status and the server's message.

**Non-streaming callers** (`Backend::messages`, `crates/turbid-backends/src/backend.rs:115`,
used by the MCP tools): the adapter collects the same translated stream into one Anthropic
message; there is no second code path. `messages_raw` (`backend.rs:126`, the proxy) returns the
translated SSE stream.

**Health and models.** Health is `GET /v1/models` (2xx = ok). The model list comes from the
same call. Served context: not available from the OpenAI API, so `context` from config is used;
when unset, the adapter reads vLLM's `max_model_len` from the `/v1/models` entry if present,
otherwise `None` (Turbid's existing default applies).

### 2. The `qe` backend kind

`BackendKind::Qe` (`qe` in config) builds the same adapter with qe's defaults:

- `slots` defaults to `1` (qe serves one request at a time); a larger configured value is
  clamped to 1 with a `warn` at load.
- Health is `GET /api/version`.
- Served context is read from `GET /api/ps`: `context_length` at the model entry's top level
  or, as qe writes it, under `details` (`~/Projects/llm/src/server.c:818-819`).
- `model` defaults to `qe`.
- `thinking` is forwarded as `"think": true` (item 1).

The Ollama adapter also learns to read `details.context_length` when the top-level field is
absent, so a qe instance configured as `kind = "ollama"` for its `/api/*` use still reports
its window. (It still cannot serve inference that way; `doctor` says so, item 6.)

### 3. Bearer auth for every local kind

`api_key_env` (`config.rs:608-611`) applies to `ollama`, `llama-cpp`, `openai` and `qe` too:
when it names a set, non-empty variable, every request to that backend, health checks
included, carries `Authorization: Bearer <value>`. The doc comment and
`docs/configuration.md` (+ `.pt-BR.md`) are updated. The key is never logged, traced or written
to an incident.

### 4. SSH tunnel per backend

New optional backend field `ssh = "<destination>"` (anything `ssh` accepts: `user@host`, a
`Host` alias from `~/.ssh/config`). With it, `url` is the server's address **as seen from the
remote host** (for example `http://127.0.0.1:8000`).

- **Supervisor.** New module `crates/turbid-daemon/src/tunnel.rs`. For each enabled backend
  with `ssh`, the daemon picks a free loopback port P and spawns
  `ssh -N -T -o BatchMode=yes -o ExitOnForwardFailure=yes -o ServerAliveInterval=15
  -o ServerAliveCountMax=3 -o StrictHostKeyChecking=accept-new -o ControlMaster=no
  -o ControlPath=none -L 127.0.0.1:P:<url host>:<url port> <destination>`,
  with stdin closed and stderr captured (last 4 KiB kept). The adapter is built with
  `url` rewritten to `http://127.0.0.1:P` + the URL's path. `https://` URLs with `ssh` are
  rejected at config load ("the tunnel carries plain HTTP; use http:// in url").
- **Restart.** When ssh exits, the backend is marked unhealthy with the captured stderr's last
  line as the detail, and ssh is restarted after 1 s, doubling to a 60 s cap, reset after 5
  minutes up. The port is fixed for the backend's life in the daemon (the adapter is not
  rebuilt); if it stays taken, ssh fails with `ExitOnForwardFailure` and the backend stays
  unhealthy with that detail until it frees up.
- **Stale tunnels.** The daemon writes its ssh children's pids to `tunnels.pid` in its data
  directory and, at start, kills any listed pid whose `/proc/<pid>/cmdline` starts with `ssh`
  and contains `-L 127.0.0.1:` (a daemon that crashed leaves no forward behind). Instances are
  keyed by `server_key`, which now includes `ssh`, so a tunnelled `http://127.0.0.1:8000` never
  shares an instance with a local one.
- **Health.** The existing 10 s health poller covers tunnelled backends through the forward;
  until the first health check succeeds the backend counts as not checked (healthy, per
  `routing.rs:604`), and a failure falls back as today.
- **Shutdown and reload.** The daemon kills its ssh children on exit (process group) and on a
  config reload that removes or changes a backend's `ssh` or `url`.
- **Privacy.** A backend with `ssh` is "a backend on another host" in `leaves_machine`
  (`config.rs:622`) even though its effective URL is loopback, unless `trusted_remote = true`.
- **Missing ssh.** No `ssh` binary on `PATH` → the backend is unhealthy with detail
  "ssh not found", and `doctor` reports it.

### 5. GPU pause scoped to this machine; busy failover

- **Pause scope.** `RouteView::available` (`routing.rs:588`) applies the GPU pause only to
  targets whose backend is *on this machine*: URL loopback or `unix:` and no `ssh`. A new
  `BackendConfig::on_this_machine()` holds that test (sharing `url_is_loopback`). The
  per-backend schedulers get the same scope: `set_gpu_pause` and `scheduler()`
  (`crates/turbid-daemon/src/state.rs:428-460`) pause only schedulers of on-machine backends,
  so MCP-tool work queued for a remote backend keeps running.
- **Busy.** A local target counts as busy when all its `slots` are taken and its queue has
  waiting work. A new `RouteView::busy` (default `false`) lets the router, after the
  availability step, move busy local targets behind the first local target that is not busy,
  keeping their order; with no free local target the order is unchanged and the request queues
  as today. Busy targets stay in the fallback list. This makes "qe on the desktop, then the
  DGX" spill over without starving a single-backend route.
- **Traces.** A skip records why (`paused`, `busy`, `unhealthy`) in the trace's routing
  reason, so `turbid why` explains a spill to the remote box.

### 6. `doctor` and `init`

`turbid doctor`, per enabled backend:

- not on this machine: report reachability and the health call's round-trip time;
- 401/403 from health: "the server wants a key: set `api_key_env`";
- `ssh` set: whether the tunnel is up, and the ssh stderr's last line when it is not;
- `privacy.local_only` non-empty and a backend that leaves the machine without
  `trusted_remote`: a note naming the backend (requests carrying local-only content never go
  there and fall to the next target, so set `trusted_remote` for a box you control);
- `kind = "ollama"` whose `/api/ps` lists a model named `qe`: "this looks like qe; use
  `kind = \"qe\"` (qe does not serve /v1/messages)".

`turbid init`: when an Ollama-port probe finds `/api/ps` listing `qe`, it writes
`kind = "qe"` instead of `ollama`. No new ports are scanned (qe has no default port).

### 7. Observability

- A local trace's routing reason names where the backend runs when it is not on this machine
  (`…on <host>` or `…via ssh <destination>`); no new trace column.
- The dashboard's backend list shows `via ssh <destination>` and the tunnel state
  (`up`, `restarting in Ns`, `ssh not found`).
- Translation problems (malformed tool-call JSON, unknown `finish_reason`) go through the
  existing guard and incident path; incidents stay redacted (no prompt text).

## Testing

- `openai.rs` unit tests with wiremock: request translation for text, system, tools,
  `tool_choice` variants, tool results (including errors and several in one turn), images
  rejected; response translation for text, thinking, one and parallel tool calls with split
  argument fragments, each `finish_reason`, usage present and absent, a mid-stream `error`
  object, a non-2xx status; the non-streaming collect path.
- `qe` kind: health via `/api/version`, `details.context_length`, slots clamp, `think`
  forwarded.
- Bearer header for `ollama`, `llama-cpp`, `openai`, `qe` with the variable set and unset.
- The conformance fixtures (M3) replayed through the proxy with an `openai` backend backed by
  a mock that answers in OpenAI SSE.
- Tunnel supervisor tests with a fake `ssh` script on `PATH` (records its argv, listens or
  exits on demand): argv shape, URL rewrite, restart with backoff, stderr detail, kill on
  reload and shutdown, `https` + `ssh` rejected, missing binary.
- Routing tests: pause applies to loopback targets only; ssh and remote targets stay available;
  busy spill to the next available target; a busy single target still queues; trace reasons.
- `leaves_machine` with `ssh` set, with and without `trusted_remote`.
- `doctor` output snapshots for the new checks.
- A real-qe test, ignored by default and run when `QE_URL` is set, like the existing
  real-model guard test (`crates/turbid-cli/tests/guard_e2e.rs`): one plain answer, one tool
  call through the guard.

## Out of scope

- Porting qe to DGX GPUs (sm_90/sm_121) or other models: the follow-up spec below.
- Custom CA files and client certificates (mTLS). Self-signed setups use the SSH tunnel or
  Tailscale.
- An embedded SSH client.
- A Turbid-managed remote server lifecycle (starting vLLM or qe on the box).
- Images and documents through the `openai` and `qe` kinds.
- New config for failover order: the route's existing target order is the order.

## Follow-up spec

`~/Projects/llm`: port qe to DGX-class GPUs. Reopens when this spec has shipped. Once qe runs
there, it plugs into Turbid with `kind = "qe"` plus a remote `url` or `ssh`, with no Turbid
change expected; any `slots > 1` support in a ported qe would reopen item 2's clamp.

## Amendments after the final review (2026-12-19)

These replace the text above where they disagree:

- **Thinking.** The adapter does not forward `thinking` for either flavor: qe rejects `think`
  on `/v1/chat/completions` (`~/Projects/llm/src/server.c:847`), and the OpenAI API has no
  common switch. Capabilities say `thinking: false`, so the request's `thinking` is stripped.
  Reasoning a server streams back (`reasoning_content`) still becomes a `thinking` block.
- **Parallel tool calls.** Tool calls are buffered per OpenAI index (id, name, arguments) and
  sent as whole `tool_use` blocks in index order when reasoning or text arrives, or at the
  end. Servers that interleave the argument fragments of parallel calls now translate
  correctly; blocks never overlap. Arguments for a call already sent are an error.
- **Stop sequences.** On `finish_reason: "stop"`, the matched sequence is the requested one
  the server names in the choice's `stop_reason` (vLLM), or else the requested one the text
  ends with. A match gives `stop_reason: "stop_sequence"` and `stop_sequence` set; otherwise
  `end_turn`.
- **qe slots.** The clamp to 1 happens in `config::load`, with the `warn`, rather than as a
  `check()` problem.
- **Busy targets.** Only the leading run of local candidates is reordered: busy locals move
  right behind the first free local in that run. A busy local never gives way to a Claude
  target.
- **Tunnels.** ssh also gets `-o ControlMaster=no -o ControlPath=none`, so a user's shared
  connection setting cannot hand the forward to a master that outlives the tunnel. A reload
  keeps the tunnels that a cached repo config still names.
