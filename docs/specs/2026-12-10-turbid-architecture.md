# Turbid architecture

Dec 10, 2026 · @Andrey M.

Turbid is one Rust binary that sits between Claude Code and its models. It runs a local daemon that routes each Claude Code request to either a local model or Claude, picked by request class and overridable per repo. It ships a full-screen TUI plus a status line and slash commands inside Claude Code. The design bets on reliability rather than breadth: local models must pass probes before they get traffic, and a stalled local turn is handed to Claude.

## At a glance

&#91;embedded content: turbid components · API-key mode\]

Claude Code's requests enter the daemon's hot path, and the router sends each one to exactly one backend. The TUI and status line read and steer the same daemon through its control socket, and your tools plug in through the extension host.

## Settled decisions

These were decided by Andrey on 10 December 2026. Everything else in this doc is a proposal for review.

| Topic | Decision |
| --- | --- |
| Purpose of v1 | Hybrid router: each request goes wholly to a local model or to Claude. Local-ready, but local is not the priority until new hardware arrives |
| Target hardware | Today an RTX 2060 Super (8 GB) running Qwen3 8B on Ollama, treated as degraded mode. Designed for a bigger GPU or a DGX Spark (128 GB) |
| OS | Linux first |
| Routing granularity | Automatic per request, overridable by a toggle and a config file in the repo, flexible enough to pin a session or run several local agents at once |
| UI | A standalone full-screen TUI plus a status line and slash commands inside Claude Code. No desktop or web app |
| Claude auth | Both modes: API key with full routing, or the subscription login left on Claude Code's native path with local models reached through MCP |
| Extensibility | Both: a built-in MCP server for tools Andrey writes, and plugin hooks into the proxy |
| Language | Rust, with ratatui for the TUI |

Decided later the same day: subscription mode ships first; auto-improvement covers routing proposals Andrey approves (ADR-012) and Turbid repairing its own code through PRs (ADR-013); the Obsidian knowledge base is integrated through vault-mcp (ADR-014); and all ten improvements from the architecture review were accepted, each behind a feature toggle (ADR-015 to ADR-024).

The research behind these choices is in [Claude Code local LLM harness research](https://claude.ai/artifact/Uupk2cF1ojKjiSa76mcLA5).

## Life of one request

In API-key mode, every Claude Code request passes through the daemon in eight steps:

1. `turbid run` has launched the unmodified `claude` binary with `ANTHROPIC_BASE_URL=http://127.0.0.1:<port>`, a per-launch token, mapped aliases and `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1`.
2. **Ingress** accepts `POST /v1/messages` (and `count_tokens`), checks the token, and reads the request class (`main`, `subagent`, `compaction`, `auxiliary`), the agent type and the session id from the hint headers.
3. **Router** resolves the effective policy (built-in defaults, user config, repo `.turbid.toml`, live toggle) and evaluates the route rules for this class, producing an ordered candidate list such as `[local:qwen3-8b, claude:haiku]`.
4. **Admission** drops candidates that are unhealthy, have no free slot, lack a passing probe for this class, or have a served context smaller than the request. Plugin `route` hooks can reorder or veto.
5. **Backend adapter** forwards the body unchanged except for fields the backend is known to reject (`tool_choice` and `cache_control` on Ollama), and queues per backend slot.
6. **Stream guard** relays SSE event by event, injects `ping` during long prefill, validates each `tool_use` block against the tool schema in the request, and watches for loops or leaked tool calls.
7. On a guard failure before any byte reached Claude Code, the request is retried on the next candidate. After bytes have flowed, the guard ends the stream cleanly and marks the session so the next turn of that class **escalates to Claude**. Errors are reworded into Anthropic's own shapes so Claude Code's compaction and retry logic still fires.
8. **Trace** writes one record per request (class, route, reason, backend, tokens, latency, guard verdict, escalation, estimated cost and cost saved) to SQLite and broadcasts it to the TUI and status line.

In subscription mode, steps 2 to 7 never see Claude traffic: Claude Code talks to Anthropic directly, and local models are reachable only as tools on the turbid MCP server.

## ADR-001: One Rust binary with a background daemon

**Status:** proposed.

**Context.** The proxy runs beside a local model on a 32 GB machine, so idle memory and added latency matter. The TUI, the status line and the slash commands all need the same live state.

**Decision.** Ship a single static binary `turbid` built on tokio, hyper/axum, clap and ratatui. `turbid daemon` hosts the proxy, router, trace store and MCP server; every other command is a thin client. The daemon starts on demand from `turbid run` and exposes a control API on a Unix socket at `$XDG_RUNTIME_DIR/turbid.sock` (JSON-RPC plus an event stream). Targets: under 30 MB resident when idle, under 2 ms p99 added latency.

**Consequences.** One install step and one source of truth. Rust slows TUI iteration, which the visual design work offsets by fixing the layouts first.

**Alternatives rejected.** Go with Bubble Tea (faster to build, chosen against by Andrey). TypeScript with Ink (needs a runtime and more memory beside the model).

## ADR-002: Thin Anthropic pass-through, no format translation

**Status:** proposed.

**Context.** Ollama, llama.cpp, vLLM, LM Studio and SGLang all serve Anthropic `/v1/messages` natively. LiteLLM's translation path has open Claude Code bugs, weighs \~200 MB and had a compromised release in March 2026.

**Decision.** Backends implement a `Backend` trait with capability flags (`count_tokens`, `tool_choice`, `cache_control`, `thinking`, `parallel_slots`, `max_context`). The adapter forwards bodies unchanged apart from stripping fields the backend lacks, serves `count_tokens` locally with a tokenizer when the backend has none, and never rewraps an Anthropic error. v1 adapters: Anthropic, Ollama, llama.cpp. vLLM, SGLang and LM Studio follow.

**Consequences.** Little code on the hot path and Claude Code's self-healing stays intact. OpenAI-only providers are out of scope; if ever needed, they go behind an optional external gateway rather than into the core.

**Alternatives rejected.** Embedding LiteLLM, Bifrost or Portkey (translation bugs, weight, dropped fields).

## ADR-003: Route per request by class, with layered config

**Status:** proposed, granularity decided by Andrey.

**Context.** Claude Code labels each request with a class and agent type when hint headers are on. Andrey wants automatic routing that a repo file or a toggle can override, including pinning and several local agents at once.

**Decision.** A route rule matches on class, agent type, estimated tokens and tools present, and yields an ordered target list. Policy is resolved per request from four layers, later wins: built-in defaults, `~/.config/turbid/config.toml`, the repo's `.turbid.toml`, and the live toggle set from the TUI or a slash command. Modes are `auto` (rules), `pin` (one target for the session) and `prefer-local` (local first wherever a probe passes). Several local backends can be active at once, each with its own slot queue, so `Explore` subagents can go to one model while compaction goes to another.

**Consequences.** Routing is predictable and explainable: every trace record names the rule that matched. Difficulty-based routing is not attempted, because the class header is a reliable signal and a difficulty guess is not.

**Alternatives rejected.** Per-session switching only (no background offload). Classifier-based routing (unreliable, adds latency).

## ADR-004: Admission probes gate every local route

**Status:** proposed.

**Context.** Most local tool-call failures come from template, parser and context misconfiguration, and silent truncation looks exactly like a weak model. No public data measures tool-call failure rates inside Claude Code.

**Decision.** `turbid probe <target>` runs a fixed suite against a backend and model: served context (fill to the claimed window and check recall), tool-call validity against Claude Code's real tool schemas captured from traffic, a multi-turn edit task, a summary task, and latency to first token at 8k and 32k. It writes a scorecard per request class. A rule can only send a class to a target whose latest scorecard passes that class's threshold. Probes rerun when the model file, quantization or server flags change. `turbid doctor` also fixes the known traps: Ollama's 4k context default, KV-cache quantization, parallel slots, and missing vLLM parser flags.

**Consequences.** On the 8 GB card, Qwen3 8B will likely pass `auxiliary` and `compaction` and fail `subagent`. That is the intended outcome, not a bug. The scorecards become the dataset no competitor has.

## ADR-005: Stream guard and escalation to Claude

**Status:** proposed.

**Context.** Local models loop, leak tool calls into text and stop early. Claude Code only self-heals when errors keep Anthropic's wording.

**Decision.** The guard sits on every local stream:

- injects `ping` every 10 s while waiting for the first token
- buffers each `tool_use` block until its JSON closes, then validates it against the request's tool schema
- detects repeated identical tool calls and text loops
- recovers tool calls leaked as text when the pattern is unambiguous
- rewrites context-overflow errors into Anthropic's "prompt is too long" form

A failure before the first byte retries the next candidate silently. A failure mid-stream closes the turn cleanly, and the session's next turn of that class goes to Claude for a configurable cool-off (default 3 turns). Escalation is visible in the trace and the status line, never silent.

**Consequences.** Mid-stream failures still cost one turn, because bytes already sent cannot be retracted. Buffering per tool block adds latency only to tool calls, not to text.

## ADR-006: Two Claude auth modes

**Status:** decided by Andrey.

**Context.** Anthropic does not support routing Claude Code to non-Claude models through a gateway, and its terms forbid third parties from intermediating subscription credentials.

**Decision.** **API-key mode:** the daemon holds an Anthropic API key (from the system keyring or an env var, never the config file) and forwards Claude-bound requests with it; Claude Code gets only a per-launch local token. **Subscription mode:** `turbid run` leaves `ANTHROPIC_BASE_URL` unset so Claude Code uses its own login, and registers the turbid MCP server so Claude can delegate to local models through tools such as `local_ask` and `local_summarize`. The proxy refuses to forward a claude.ai OAuth token in either mode.

**Consequences.** Full per-request routing requires API billing. Subscription users still get local models, the TUI, probes and traces, but routing is Claude's choice of tool rather than the proxy's.

## ADR-007: Extensibility through MCP and plugin hooks

**Status:** shape decided by Andrey, mechanism proposed.

**Context.** Andrey wants to build his own tools that the application calls, and to change routing logic without forking.

**Decision.** Two surfaces, both language-agnostic:

- **MCP server.** `turbid mcp` (stdio, registered with Claude Code by `turbid run`) exposes built-in tools (`local_ask`, `local_summarize`, `local_explore`, `local_review`, and the read-only `vault_*` tools when the vault is on) plus every tool declared in `~/.config/turbid/tools/` or the repo's `.turbid/tools/`. A tool is a manifest (name, JSON schema, command or HTTP endpoint, optional `model = "local:..."`) so a tool can itself run on a local model.
- **Plugin hooks.** A plugin is an executable speaking JSON-RPC over stdio, started once by the daemon. Hooks: `route` (see request metadata and candidates, return a reordered list or a veto), `request` (rewrite the body), `stream_end` (see the guard verdict, request escalation), and `event` (read-only trace feed). Hot-path hooks have a 20 ms budget and fail open.

**Consequences.** Any language works and a crashing plugin cannot take down the daemon. Per-call IPC costs \~0.1 ms, which is acceptable at request granularity but rules out per-token hooks.

**Alternatives deferred.** WASM plugins (sandboxed, faster), reopened if a plugin needs per-chunk access or untrusted plugins appear.

## ADR-008: Standalone TUI plus in-session surfaces

**Status:** decided by Andrey.

**Context.** Claude Code owns its terminal, so a dashboard cannot share its screen, yet routing must stay visible during a session.

**Decision.** `turbid` with no arguments opens the full-screen TUI: Overview (mode, active routes, backends, live traffic and savings), Traffic (every request with the rule and reason that routed it), Backends and Probes (health, slots, scorecards, `doctor` fixes), and Config (effective layered policy, with the layer each value came from). Inside Claude Code, `turbid run` installs a status line (`turbid statusline`: mode, last route, escalations, tokens kept local) and a small Claude Code plugin with `/turbid:status`, `/turbid:why`, `/turbid:pin <target>` and `/turbid:auto`. All of them read and write the daemon over the control socket.

**Consequences.** Two UI surfaces to keep consistent; one control API keeps them from drifting.

## ADR-009: Trace store in SQLite, metadata only by default

**Status:** proposed.

**Decision.** One row per request in `~/.local/share/turbid/traces.db` with class, agent type, rule, reason, target, tokens in and out, time to first token, duration, guard verdict, escalation and estimated cost against Claude pricing. Retention defaults to 30 days. Prompt and response bodies are never stored unless `capture.enabled` is on, which saves Claude-served requests and answers for shadow replay (`turbid shadow`).

**Consequences.** Savings and failure rates per model and class are queryable from day one without storing code.

## ADR-010: Launch the unmodified claude binary

**Status:** proposed.

**Decision.** `turbid run [-- <claude args>]` starts the daemon if needed, sets environment variables on the child process only, and execs `claude`. It never patches the binary and never edits `~/.claude/settings.json`. Because a settings-file `env` block overrides shell variables, `turbid doctor` flags any `ANTHROPIC_BASE_URL` or model alias already set there.

**Consequences.** Plain `claude` keeps working untouched, and the setup respects Anthropic's unmodified-binary requirement.

## ADR-011: Conformance suite from recorded traffic

**Status:** proposed.

**Decision.** Every Claude Code release adds body fields, so CI replays captured fixtures through the proxy against mock backends: parallel tool rounds, thinking then text then tool\_use streams, aborted streams, mid-conversation system messages, ping keepalives, context-overflow errors and `count_tokens` fallbacks. A nightly job runs a real `claude -p` session against a real Ollama model. Unit tests cover the SSE parser and the rule engine with property tests.

**Consequences.** A Claude Code release that breaks the proxy is caught before Andrey hits it.

## ADR-012: Routing that learns, proposed as diffs

**Status:** decided by Andrey (auto-improvement option A), mechanism proposed.

**Context.** Every request leaves a trace with its route, guard verdict and escalation. Those traces show which rules work on this machine, which no static config can know. A router that changes itself silently would be hard to trust or debug.

**Decision.** A **Tuner** inside the daemon reads traces, escalations and probe scorecards on demand (`turbid tune`) and once a day. It produces **proposals**, each a `.turbid.toml` diff with its evidence, for example:

- "Raise compaction's local limit from 32k to 40k: 0 failures in 212 compactions between 32k and 40k since doctor raised the context."
- "Stop sending auxiliary to qwen8b for titles over 6k tokens: 4 of 9 escalated."
- "Promote subagent·Explore to local:spark: probe 0.91, and shadow replay matched Claude on 47 of 50 captured requests."

Proposals appear on a sixth TUI screen, **Proposals**, and with `/turbid:proposals` inside Claude Code. Approving writes the diff to the repo file, where git tracks it; rejecting records the reason so the same proposal is not raised again without new evidence. Promotions to local need a **shadow replay**: captured requests (API-key mode, capture on) are replayed against the local model in the background and compared with what Claude answered. Nothing changes routing without approval.

**Consequences.** Routing improves from Andrey's own data and every change is explainable and reversible with git. Learning is slower than a live bandit, which is accepted for trust.

**Alternatives rejected.** Applying changes live (option B, a bad lesson silently degrades sessions). Fine-tuning local models (option C) is deferred: escalated turns are kept as Claude-vs-local pairs when capture is on, so the data exists when Spark-class hardware arrives.

## ADR-013: Turbid improves its own code through PRs

**Status:** decided by Andrey (auto-improvement option D), mechanism proposed.

**Context.** Each Claude Code release adds fields and behaviours, and local servers change too. Breakages show up first in Andrey's traces, not in CI.

**Decision.** When the guard, the conformance suite or the daemon hits something it does not handle (an unknown body field, an unparsed SSE event, a panic, a backend error with no rewording rule), Turbid writes an **incident**: a redacted minimal fixture, the trace, versions of Claude Code, backend and Turbid, and the failing assertion. `turbid improve` turns open incidents into tickets in the Turbid-Harness repo and starts a headless Claude Code agent (`claude -p`, or a fleetmates run for several incidents) in a worktree. The agent must first add the fixture as a failing conformance test, then fix it, then open a draft PR that links the incident. Nothing merges without Andrey, and incidents never include prompt text unless capture was on.

**Consequences.** Turbid gets a repair loop that is grounded in real failures and always leaves a regression test behind. It needs GitHub access and spends Claude tokens per incident, so it runs on demand or on a schedule Andrey sets, never on every failure.

## ADR-014: Knowledge base integration through vault-mcp

**Status:** decided by Andrey (integration wanted), mechanism proposed.

**Context.** Andrey keeps an Obsidian knowledge base ([knowledgebase-obsidian](https://github.com/andreymudri/knowledgebase-obsidian)) served by his own [vault-mcp](https://github.com/andreymudri/vault-mcp), which offers BM25 search with `path:line` citations (`vault_search`), note reads, and `vault_learn`, which files a learning into the right note, updates the domain map and daily note, and commits once. vault-mcp already guards links, map entries and git history on every write.

**Decision.** Turbid treats vault-mcp as the **only writer** to the vault and talks to it as an MCP client from the extension host. It does not reimplement search or writes. Five uses:

1. **Grounded local calls.** `local_ask` and other local tools run `vault_search` first and pass the cited snippets to the local model. Small models gain the most from retrieved context.
2. **One MCP entry for Claude Code.** `turbid run` registers turbid's MCP server, which re-exposes the vault tools next to its own, so Claude Code and local models see the same tools and one config.
3. **Learnings land in the vault.** Approved Tuner proposals, merged self-repair PRs and probe verdicts for new models are recorded with `vault_learn` under a `turbid` domain, with `preview` first so the diff appears in the TUI.
4. **Rules can cite notes.** A route or proposal can link a note, so the reason behind a routing choice lives with Andrey's other decisions.
5. **Direct read fallback.** If vault-mcp is not running, Turbid can read the vault folder directly for search, read-only. It never writes directly, so vault-mcp's link and commit guarantees always hold.

**Consequences.** The knowledge base becomes Turbid's long-term memory with no second index to maintain. vault-mcp becomes a runtime dependency for writes, which `turbid doctor` checks (`vault_status`).

## ADR-015: Every capability is a feature toggle

**Status:** decided by Andrey.

**Decision.** Each capability below, and the Tuner, self-repair and vault integration, sits behind a key in `[features]`, resolved through the same four config layers as routes. The TUI Config screen and `turbid feature <name> on|off` flip them live; `turbid config explain` shows which layer set each one. Defaults are listed per ADR. A toggle that is off costs nothing at runtime: its task is never spawned.

## ADR-016: Local agents in subscription mode

**Status:** accepted from the 10 December review. Toggle `local_agents`, default on.

**Context.** In subscription mode Claude only uses a local model when it chooses to call an MCP tool, and a bare `local_ask` gives it little reason to.

**Decision.** Turbid runs **local agents**: a small agent loop inside the daemon with read-only tools (`read`, `grep`, `glob`, `vault_search`) and a step budget, exposed as MCP tools such as `local_explore` (answer a question about the codebase with `path:line` citations) and `local_review` (review a diff against a checklist). `turbid run` installs a Claude Code skill that tells Claude when delegating is cheaper, for example broad searches and first-pass reviews. Several local agents can run at once, each bound to a backend from config, so this is also how multiple local agents work in subscription mode.

**Consequences.** M1 gains real offload without touching the login. Local agents never write files, so a weak model can waste time but not damage the repo.

## ADR-017: Trust before a repo config can run code

**Status:** accepted. Toggle `repo_trust`, default on and not recommended off.

**Decision.** A repo's `.turbid.toml` may always set routes, modes and features. Anything that runs code or opens connections (plugins, tool manifests, new backends, hooks) is ignored until `turbid trust` records the file's hash, as direnv does. A changed file needs trusting again, and the TUI shows the diff.

## ADR-018: GPU scheduler and model lifecycle

**Status:** accepted. Toggle `gpu_scheduler`, default on.

**Decision.** Each local backend gets a scheduler: priority queues (interactive local agents first, then compaction, then auxiliary), per-session fairness, and a VRAM check through NVML before loading a model. It loads and unloads models (Ollama `keep_alive`, llama.cpp router mode) and pauses local routing when another process holds the GPU, for example a game, falling back to Claude until it is free.

## ADR-019: Privacy routing

**Status:** accepted. Toggle `privacy_routing`, default off until labels are configured.

**Decision.** Paths, globs, vault folders or tags can be labelled `local-only`. A local agent or MCP call that touches a labelled source returns its result to Claude only as a summary the user allowed, or not at all, per label. In API-key mode, a request whose body contains content from a labelled source is never routed to Claude; if no local backend can take it, it fails with a clear error instead of leaking. Matching uses content fingerprints recorded when Turbid's own tools read the files.

**Consequences.** A real reason to run local beyond cost. Fingerprinting cannot see content Claude read on its own with its built-in tools, which the docs state plainly.

## ADR-020: Cache- and quota-aware routing

**Status:** accepted. Toggles `cache_sticky` (default on) and `quota_routing` (default on in API-key mode).

**Decision.** A session keeps its backend for a class while switching would discard a warm prompt cache, unless a rule or escalation overrides it, and the TUI warns before a manual pin breaks a cache. In API-key mode the router reads Anthropic's rate-limit headers and, past a set fraction of the window, sends eligible classes to local first. The trace's cost estimate counts cache reads.

## ADR-021: A daemon that survives its own crash

**Status:** accepted. Toggle `socket_activation`, default on with systemd.

**Decision.** On Linux the proxy port and control socket are owned by systemd user units with socket activation, so connections queue while the daemon restarts. The daemon keeps no request state that a restart can lose beyond in-flight streams. Without systemd, `turbid run` supervises the daemon itself. A crash writes an incident (ADR-013).

## ADR-022: Signed releases and self-update

**Status:** partly accepted (2026-12-15, `docs/specs/2026-12-15-npm-release-design.md`). Releases publish `@andreymudri/turbid` to npm from CI with provenance (trusted publishing), and `turbid update` installs the latest one. Sigstore-signed binaries, the SBOM, the AUR and the `self_update` notify/auto modes stay deferred.

**Decision.** Releases are built with cargo-dist, signed with Sigstore, ship an SBOM, and publish through GitHub Releases, an install script and the AUR. `turbid update` verifies the signature before replacing the binary. Dependencies are pinned and audited with `cargo deny` in CI.

## ADR-023: OpenTelemetry export

**Status:** accepted. Toggle `otel`, default off.

**Decision.** Traces are also exported over OTLP using the OpenTelemetry GenAI semantic conventions, so Grafana, Jaeger or Langfuse can show them. SQLite stays the source of truth for the TUI and the Tuner.

## ADR-024: Config schema and checks

**Status:** accepted. Always on.

**Decision.** The config is defined once in Rust and published as JSON Schema, which gives editor completion in `.turbid.toml` through taplo. `turbid config check` validates all layers, names unknown keys, and refuses to start with an invalid config rather than guess.

## Repo config file

A `.turbid.toml` at the repo root overrides the user config for sessions started in that repo. Backends are usually declared once in `~/.config/turbid/config.toml`; the repo file mostly holds routes. This example sends background work to the 8B model today and is ready for a second local agent after the upgrade:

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

[backends.qwen8b]
kind = "ollama"
url = "http://127.0.0.1:11434"
model = "richardyoung/qwen3-8b-abliterated:Q4_K_M"
context = 32768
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

[plugins]                     # ignored until `turbid trust` (ADR-017)
route = ["~/.config/turbid/plugins/office-hours"]
```

The first matching route wins. A target only receives a class once its probe scorecard passes; otherwise the router moves to the next entry. `turbid config explain` prints the effective policy and the layer each value came from.

## CLI surface

| Command | What it does |
| --- | --- |
| `turbid` | Open the full-screen TUI |
| `turbid run [-- args]` | Start the daemon if needed and launch `claude` routed through it |
| `turbid init` | Detect local servers and models, write a starter config, offer a repo `.turbid.toml` |
| `turbid doctor` | Check server settings, context, slots and Claude Code settings conflicts, and offer fixes |
| `turbid probe <target>` | Run the admission suite and save a scorecard per request class |
| `turbid route pin <target>` / `auto` | Change the live mode for the current session |
| `turbid why [request-id]` | Explain which rule routed a request and why |
| `turbid traces` | Query the trace store (filters, JSON output) |
| `turbid config explain` | Print the effective layered policy |
| `turbid mcp` | Run the MCP server on stdio (registered by `turbid run`) |
| `turbid statusline` | Print the Claude Code status line |
| `turbid update [--check]` | Update an npm install to the latest release |
| `turbid daemon` | Run the daemon in the foreground, for systemd user units |
| `turbid daemon stop` / `status` | Stop the daemon, or show whether it runs |
| `turbid plugins` | Choose which Claude Code plugins load in Claude and local-only runs |
| `turbid trust` / `untrust` | Let a repo's `.turbid.toml` set gated keys, or revoke that |
| `turbid shadow` | Replay captured Claude requests (`capture.enabled`) against a local target |

Auto-improvement adds `turbid tune` (produce routing proposals now), `turbid proposals` (list, approve or reject), `turbid incidents` (list what Turbid failed to handle) and `turbid improve` (turn incidents into fix PRs).

## MVP scope and milestones

Andrey uses both a subscription and an API key and wants subscription mode first. So the MVP proves local delegation on today's hardware with Claude Code still on its own login: Claude calls local models through turbid's MCP tools, and the per-request proxy follows in M2.

1. **M0, skeleton.** Cargo workspace (`turbid-core` for config, rules and traces; `turbid-proxy`, built as `turbid-daemon`; `turbid-mcp`; `turbid-agents`; `turbid-tui`; `turbid` CLI), the config schema and `turbid config check` (ADR-024), the feature-toggle layer (ADR-015), CI with `cargo deny`, and the conformance harness.
2. **M1, MVP in subscription mode (v0.1).** Daemon with the Ollama and llama.cpp adapters and the GPU scheduler (ADR-018). MCP server with `local_ask`, `local_summarize`, local agents `local_explore` and `local_review` plus the delegation skill (ADR-016), user tool manifests behind `turbid trust` (ADR-017), and vault-mcp re-exposed with vault-grounded local calls. `turbid run` with socket activation or self-supervision (ADR-021). Trace store and incidents. `init` and `doctor`. TUI onboarding, Overview and Traffic screens. **Gate:** a full working day of Andrey's subscription use where Claude delegates exploration to a local agent with no broken sessions.
3. **M2, API-key routing (v0.2).** The per-request proxy: Anthropic adapter, class routing, `auto` and `pin`, pings, error rewording and the `count_tokens` fallback, cache- and quota-aware routing (ADR-020), privacy routing (ADR-019), probes and scorecards, the Tuner with the Proposals screen, and signed releases with self-update (ADR-022). **Gate:** `auxiliary` and `compaction` on Qwen3 8B for a day with no broken sessions, and one approved proposal.
4. **M3, reliability and self-repair (v0.3).** Stream guard, escalation, shadow replay, `turbid improve` with the Incidents screen, plugin hooks, `/turbid:*` slash commands, learnings filed to the vault, OpenTelemetry export (ADR-023), vLLM, SGLang and LM Studio adapters. **Gate:** one incident turned into a merged fix PR with its regression test, and a Spark-class backend (or a rented GPU) passing the `subagent` probe.

Deferred, each with what reopens it:

| Item | Why deferred | Reopens when |
| --- | --- | --- |
| WASM plugins | Subprocess hooks are enough at request granularity | A plugin needs per-chunk access, or untrusted plugins appear |
| OpenAI-only providers | Every local server in scope speaks Anthropic | Andrey wants a remote model with no Anthropic endpoint |
| macOS and Windows | Andrey uses Linux | He or another user runs another OS |
| Hardware-fit advisor | Little value before an upgrade decision | Andrey shops for a GPU or Spark |
| Shared team configs | Single user | A second person uses Turbid |
| Signed binaries, SBOM and AUR (ADR-022) | npm provenance covers the one channel; `self_update` is accepted but does nothing | A second distribution channel is wanted |

**Trade-off accepted:** in subscription mode Claude decides when to call a local tool, so the MVP cannot offload Claude Code's own background traffic. That offload arrives with API-key routing in M2.
