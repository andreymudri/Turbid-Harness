# Turbid: six ideas borrowed from jcode

Spec: `docs/specs/2026-12-10-turbid-architecture.md`. Builds on M3 (on `main`).
Source of the ideas: jcode (github.com/1jehuang/jcode, MIT, (c) 2025 Jeremy Huang), evaluated
2026-12-11. Ideas are re-implemented for Turbid; no jcode file is copied verbatim. Where a task
ports a design or a list of patterns from a jcode file, its module doc says so in one line
("Design adapted from jcode's `<path>` (MIT, (c) 2025 Jeremy Huang).").

## Global Constraints

- Rust 1.97, edition 2024, Linux only.
- No new crates. A task may add a dependency line to a crate's `Cargo.toml` only when that crate is already in `[workspace.dependencies]` of the root `Cargo.toml`, and only for a crate its task declares; `Cargo.lock` may change only as a result.
- Keep existing `pub` items working; additions are fine. Control-protocol and trace changes stay wire compatible (`#[serde(default)]` on every new field).
- Adding an enum variant or struct field in core means fixing every exhaustive match and struct literal in the workspace in the same task (the task's file list includes those files); `cargo build --workspace --all-targets` must pass at the end of every task.
- `#![forbid(unsafe_code)]` workspace-wide; no `unwrap()` outside tests; no `std::env::set_var` (it is unsafe in edition 2024).
- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` must pass at the end of every task.
- Tests use mocks only (wiremock, fakes, temp dirs). No test may need network, a GPU, a model server, an Anthropic key or a real `claude`; those tests are `#[ignore]` with a reason.
- Never write prompt or response text to traces, incidents, logs or OTLP spans (ADR-009). A shell command a model wrote counts as response text: traces and incidents carry only its risk category and a hash label, never the command.
- Never forward a claude.ai subscription/OAuth token anywhere (ADR-006).
- Errors returned to Claude Code keep Anthropic's error JSON shape and wording (ADR-002).
- Streams flow event by event; the guard holds back only a `tool_use` block until its JSON closes (ADR-005).
- A local-only run (docs/local-only.md) never sends anything to Anthropic: no feature here may add a fallback, escalation or count_tokens call to Claude for a local-only request.
- Commit messages: Conventional Commits, one subject line under 72 chars, English, with NO trailers: never `Co-Authored-By: Claude`, `Claude-Session` or any Claude/Anthropic attribution (the repo hooks reject them; never `--no-verify`).
- Git author and committer: `andreymudri <8507450+andreymudri@users.noreply.github.com>`; never commit as Claude. Don't change git config.
- Docs a user reads exist in English and PT-BR (`*.md` and `*.pt-BR.md`).

## Statement

Andrey asked (PT-BR): "da uma olhada no jcode, é um harness novo que promete ser 245x mais rapido
que o claude code, quero ver o que podemos usar dele no nosso". After the evaluation he chose to
adopt all six proposed ideas: (1) a per-request context guard for Ollama, because Ollama truncates
silently and its compatible endpoints cannot set `num_ctx` per request; (2) a command-risk check
on `Bash` tool calls from local models, which in local-only runs are driven by an abliterated
model; (3) tool-schema normalization per backend dialect, learning from rejections; (4) an
agentgrep-style structural grep for the local agents; (5) benchmarks as a regression gate;
(6) a prefix-cache miss monitor for local backends.

## Acceptance

- Served context: for Ollama (`/api/ps` `context_length` of the loaded model) and llama.cpp (`/props` `n_ctx`, or `default_generation_settings.n_ctx`), the daemon learns the context the server really serves and uses `min(backends.<name>.context, served)` as the up-front "prompt is too long" limit; when served is smaller than configured, the trace says so.
- Truncation: a local answer whose reported `usage.input_tokens` is within 32 tokens of the served context, or below half of Turbid's own estimate of the prompt when that estimate is at least 1024 tokens (smaller prompts make the char/4 estimate too noisy), is marked `truncation_suspected` on its trace and records an incident of kind `context_truncated` (numbers only, no text).
- `turbid doctor` measures the served context after a real 1-token `/v1/messages` request, not only after `load`, and when it is below `backends.<name>.context` prints the fix (`OLLAMA_CONTEXT_LENGTH=<n> ollama serve`, or `-c <n>` for llama-server).
- `turbid run --local` sets `CLAUDE_CODE_MAX_CONTEXT_TOKENS` to `min(context, served)` when the served context is known.
- An `#[ignore]` real-Ollama test shows whether a `num_ctx` passed at `load` survives a following `/v1/messages` request, and CI's `e2e-ollama` job runs it and prints the answer.
- Command risk: every `Bash` tool call from a local model is classified (`safe`, `caution`, `destructive`) by blast radius, not by command name (covers `rm -r`, `find -delete`, `shred`, `truncate`, `dd of=`, `mkfs`, `> file` outside the workspace, `git reset --hard`, `git clean -f`, `git push --force`, `chmod -R`/`chown -R` on `/` or `~`, `curl|sh`, fork bombs, and parsing ambiguity escalates). With `command_risk.action = "block"` (default) a `destructive` call is replaced, before Claude Code sees it, by a text block saying Turbid blocked it and why, and the turn ends; `"warn"` forwards it and marks the trace; `"off"` skips the check. The trace carries the category and level, never the command. Works on streamed and non-streamed answers.
- Schema dialects: before a request goes to a local backend, each tool's `input_schema` is normalized to the keywords that backend kind accepts; a dropped constraint is kept as a short hint in the property's `description`; a 400 from a backend that names a schema keyword is parsed, the request is retried once without it, and the keyword is remembered per backend in a state file (0600) so later requests drop it up front. The guard still validates against the original schema. The trace lists dropped keywords.
- Structural grep: the local agents' `grep` groups matches by file and names the enclosing definition (function, method, class, struct, impl, trait, enum, interface, module) of each match for Rust, Python, JS/TS, Go, Java, C/C++ and C#; within one agent run, a match on a line `read` or `grep` already returned is collapsed into a count instead of repeated.
- Benchmarks: an `#[ignore]` bench test measures proxy overhead (p50/p95, non-streamed and streamed, against a mock backend), the daemon's RSS after 500 requests, and CLI startup (`turbid --version`); results are compared with `bench/baseline.json` and fail when a metric is worse than `baseline * tolerance`; CI runs it in a `bench` job.
- Prefix cache monitor: for each (session, local backend), the daemon compares a request's prompt segments (system, tools, each message) with the previous request's, estimates the tokens the server can reuse, and when more than `prefix_cache.min_missed_tokens` must be reprocessed names the cause (`system_changed`, `tools_changed`, `history_rewritten`, `model_changed`, `evicted_by_other_session`) on the trace; uses `usage.cache_read_input_tokens` when the backend reports it.
- Every new behaviour has a `[features]` toggle (`served_context`, `command_risk`, `schema_dialects`, `prefix_monitor`), on by default; the signals show in `turbid why` and the TUI trace detail.
- Docs (EN + PT-BR) cover all six, including what the benchmark numbers mean and that jcode's "245x" measured time to first frame.

## Destination

Local models on small and large GPUs fail loudly instead of silently: Turbid knows the context the
server really serves and stops truncated prompts, never lets a local model run a destructive shell
command unseen, adapts tool schemas to each backend, saves context in local agents, shows why a
local turn was slow (prefix cache), and catches its own performance regressions in CI.

## Out of Scope

- jcode's swarm, self-dev hot reload, and Claude OAuth inside a third-party harness — Andrey was told these are not recommended, and the card he answered listed only ideas 1-6.
- A tree-sitter parser for structural grep — it would be a new crate; definition lines are found with per-language regexes.
- A sandbox for shell commands — the risk check is defense in depth on top of Claude Code's own permission prompts, as in jcode.
- Changing Ollama's or llama.cpp's own configuration — Turbid reports the served context and prints the fix; it does not restart servers.
- Running the gate on Andrey's GPU — the validation report is written after the run, per the autonomous-build rules.

### Task 1: core contracts — features, config tables, trace signals, module stubs

**Files:**
- Modify: `crates/turbid-core/src/config.rs`
- Modify: `crates/turbid-core/src/protocol.rs`
- Modify: `crates/turbid-core/src/incident.rs`
- Modify: `crates/turbid-core/src/lib.rs`
- Create: `crates/turbid-core/src/command_risk.rs`
- Create: `crates/turbid-core/src/schema_dialect.rs`
- Modify: `crates/turbid-daemon/src/lib.rs`
- Create: `crates/turbid-daemon/src/served_ctx.rs`
- Create: `crates/turbid-daemon/src/prefix_cache.rs`
- Modify: `crates/turbid-core/src/trace.rs`
- Modify: `crates/turbid-core/src/plugin.rs`
- Modify: `crates/turbid-core/src/otlp.rs`
- Modify: `crates/turbid-core/src/client.rs`
- Modify: `crates/turbid-core/src/tuner.rs`
- Modify: `crates/turbid-daemon/src/otel.rs`
- Modify: `crates/turbid-daemon/src/infer.rs`
- Modify: `crates/turbid-daemon/src/proxy.rs`
- Modify: `crates/turbid-tui/src/app.rs`
- Modify: `crates/turbid-cli/tests/cli.rs`
- Modify: `crates/turbid-daemon/tests/plugins.rs`
- Modify: `crates/turbid-daemon/tests/shadow.rs`
- Modify: `crates/turbid-daemon/tests/proxy.rs`
- Modify: `crates/turbid-tui/tests/snapshots.rs`

- [ ] **Step 1:** In `config.rs`, add to `Features` four `bool`s, each `true` in `Default`: `served_context`, `command_risk`, `schema_dialects`, `prefix_monitor` (doc comment per field naming the behaviour). Fix any `Features { .. }` literal in the workspace.
- [ ] **Step 2:** In `config.rs`, add three tables to `Config`, each `#[serde(default)]`, with `deny_unknown_fields` and `JsonSchema` like the others:

```rust
/// What happens to a `Bash` tool call from a local model that the risk check rates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommandRiskAction { #[default] Block, Warn, Off }

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CommandRiskConfig {
    /// `block` replaces a destructive call with a notice; `warn` forwards it and marks the
    /// trace; `off` skips the check.
    pub action: CommandRiskAction,
    /// Extra tool names treated like Claude Code's `Bash` (input field `command`).
    pub extra_tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PrefixCacheConfig {
    /// Estimated tokens to reprocess below which a miss is not reported.
    pub min_missed_tokens: u32, // default 1024
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SchemaDialectConfig {
    /// Keep a dropped constraint as a hint in the property's description.
    pub describe_dropped: bool, // default true
}
```

  Fields on `Config`: `command_risk: CommandRiskConfig`, `prefix_cache: PrefixCacheConfig`, `schema_dialects: SchemaDialectConfig`. Make them merge across config layers the way `escalation` does (look at how `Resolved`/layer merging handles `escalation` and copy it). If a committed schema snapshot or `turbid config schema` test exists, update it.
- [ ] **Step 3:** In `protocol.rs`, add and export:

```rust
/// Signals about one request from the jcode-derived checks. Never prompt or answer text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Signals {
    /// Context the local server really serves, when known.
    pub served_context: Option<u32>,
    /// The configured `context` was larger than `served_context`.
    pub served_below_config: bool,
    /// The answer's input tokens suggest the server cut the prompt.
    pub truncation_suspected: bool,
    /// Command-risk result, e.g. `blocked destructive: deletes outside the workspace (h:1a2b3c4d)`.
    pub command_risk: Option<String>,
    /// Schema keywords dropped for the backend, e.g. `["patternProperties", "not"]`.
    pub schema_dropped: Vec<String>,
    pub prefix: Option<PrefixReuse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefixReuse {
    /// Estimated prompt tokens the server could reuse from its cache.
    pub reused_tokens: u32,
    /// Estimated prompt tokens of the whole request.
    pub total_tokens: u32,
    /// Set when the miss is at least `prefix_cache.min_missed_tokens`.
    pub cause: Option<PrefixMissCause>,
    /// `usage.cache_read_input_tokens` when the backend reported it.
    pub reported_cache_read: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefixMissCause { FirstRequest, SystemChanged, ToolsChanged, HistoryRewritten, ModelChanged, EvictedByOtherSession }
```

  Add `#[serde(default)] pub signals: Signals` to `TraceRecord`, and `signals: Signals::default()` (or `Default::default()`) to every `TraceRecord { .. }` literal in the files listed above (31 literals at plan time; `grep -rn "TraceRecord {" crates` finds them).
- [ ] **Step 4:** In `incident.rs`, add `IncidentKind::ContextTruncated` (snake_case `context_truncated`) and fix every exhaustive match on `IncidentKind` in the listed files (title/label text: "a local server cut a prompt to its served context").
- [ ] **Step 5:** Create the four module stubs with only a module doc comment (one paragraph saying what the module will hold, plus the jcode attribution line from the plan header) and register them: `pub mod command_risk;` and `pub mod schema_dialect;` in `crates/turbid-core/src/lib.rs`; `pub mod served_ctx;` and `pub mod prefix_cache;` in `crates/turbid-daemon/src/lib.rs`. Add `#![allow(dead_code)]` nowhere: empty modules need none.
- [ ] **Step 6:** Tests: a config round-trip test that the four features default to `true`, the three tables parse from TOML with their defaults, and an unknown key in each table is rejected; a serde test that a `TraceRecord` JSON without `signals` deserializes with `Signals::default()`.

### Task 2: served context, truncation detection, doctor and local runs

**Files:**
- Modify: `crates/turbid-backends/src/backend.rs`
- Modify: `crates/turbid-backends/src/ollama.rs`
- Modify: `crates/turbid-backends/src/llamacpp.rs`
- Modify: `crates/turbid-daemon/src/served_ctx.rs`
- Modify: `crates/turbid-cli/src/doctor.rs`
- Modify: `crates/turbid-cli/src/run.rs`
- Create: `crates/turbid-backends/tests/ollama_served_context.rs`

**Depends:** T1

- [ ] **Step 1:** In `backend.rs`, add to the `Backend` trait a defaulted method `async fn served_context(&self) -> Result<Option<u32>, BackendError> { Ok(None) }` with a doc comment: the context the server serves right now, which can be smaller than the configured one (Ollama silently truncates to it).
- [ ] **Step 2:** `OllamaBackend::served_context`: `GET /api/ps`, find the entry whose `name` or `model` equals the configured model (also match with an implied `:latest` tag), return its `context_length` as `u32`; `Ok(None)` when the model is not loaded or the field is absent. Model names ending in `:cloud` return `Ok(None)` (served by Ollama's cloud, not the local runner). Wiremock tests: loaded with 4096, not loaded, `:latest` match, `:cloud`.
- [ ] **Step 3:** `LlamaCppBackend::served_context`: `GET /props`, read `n_ctx` at the top level or under `default_generation_settings`; divide by the configured `slots` when the server reports `total_slots` > 1 (each slot gets `n_ctx / total_slots`). Wiremock tests for both shapes and the slot division.
- [ ] **Step 4:** In `crates/turbid-daemon/src/served_ctx.rs`, implement:

```rust
/// Served-context cache, per backend name. Refreshed at most every `TTL` and after a
/// request that suggested truncation.
pub struct ServedContext { /* Mutex<HashMap<String, (Option<u32>, Instant)>> */ }
pub const TTL: std::time::Duration = std::time::Duration::from_secs(60);
impl ServedContext {
    pub fn new() -> Self;
    /// Cached value, without I/O; `None` when unknown or stale.
    pub fn get(&self, backend: &str) -> Option<u32>;
    pub fn set(&self, backend: &str, served: Option<u32>);
    /// Mark stale so the next `refresh` asks the server.
    pub fn invalidate(&self, backend: &str);
    /// Ask the backend when stale (5 s timeout, errors logged and treated as unknown).
    pub async fn refresh(&self, backend: &str, b: &dyn turbid_backends::backend::Backend) -> Option<u32>;
}
/// `min(configured, served)`, either side optional.
pub fn effective_limit(configured: Option<u32>, served: Option<u32>) -> Option<u32>;
/// Whether an answer looks truncated: `input_tokens + 32 >= served`, or
/// `input_tokens * 2 < estimate` (only when `estimate >= 1024`).
pub fn truncation_suspected(input_tokens: u32, served: Option<u32>, estimate: u64) -> bool;
```

  Unit tests for `effective_limit`, `truncation_suspected` edges, TTL expiry (inject the clock through a `now` parameter on an inner fn), and `refresh` against a fake backend.
- [ ] **Step 5:** `doctor.rs`: for each enabled Ollama or llama.cpp backend, after the existing checks send a 1-token `messages` request (`max_tokens: 1`, one user message `"ok"`), then call `served_context`. Report `served context: <n>` and, when `n < backends.<name>.context`, a warning with the fix: Ollama `OLLAMA_CONTEXT_LENGTH=<context> ollama serve` (and that `num_ctx` set at load does not survive requests through the compatible endpoint); llama.cpp `llama-server -c <context * slots>`. Skip the probe when `features.served_context` is false. Tests with wiremock following the file's existing doctor test pattern.
- [ ] **Step 6:** `run.rs`: where a local-only run sets `CLAUDE_CODE_MAX_CONTEXT_TOKENS` from the backend's `context`, use `effective_limit(context, served)` with `served` from `served_context()` (2 s timeout, fall back to `context` on error), and print one line when served is smaller: `turbid: <backend> serves <served> tokens of context, less than the configured <context>; see turbid doctor`. Test with wiremock.
- [ ] **Step 7:** `crates/turbid-backends/tests/ollama_served_context.rs`: one `#[ignore = "needs a real Ollama; run in CI e2e-ollama"]` test reading `TURBID_E2E_OLLAMA_URL` (default `http://127.0.0.1:11434`) and `TURBID_E2E_MODEL` (default `qwen3:0.6b`): `load` with `context = 8192`, read `served_context` (A), send one `/v1/messages` request with `max_tokens: 1`, read `served_context` again (B), and `println!("num_ctx at load: {A:?}; after /v1/messages: {B:?}")`. It asserts only that both calls succeed: its job is to print the answer.

### Task 3: command-risk check on local Bash calls

**Files:**
- Modify: `crates/turbid-core/src/command_risk.rs`
- Modify: `crates/turbid-core/src/guard.rs`

**Depends:** T1

- [ ] **Step 1:** In `command_risk.rs`, implement a deterministic, no-I/O classifier (design adapted from jcode's `crates/jcode-command-risk`, MIT):

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskLevel { Safe, Caution, Destructive }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment { pub level: RiskLevel, /// short fixed phrase, never command text
    pub category: &'static str }
/// `workspace`: the session's working directory when known.
pub fn assess(command: &str, workspace: Option<&std::path::Path>) -> Assessment;
/// The working directory Claude Code states in its system prompt (`Working directory: <path>`
/// or `Primary working directory: <path>`), if any.
pub fn workspace_from_system(system: &serde_json::Value) -> Option<std::path::PathBuf>;
```

  A small shell tokenizer splits on `;`, `&&`, `||`, `|`, newlines and `&`, honours single/double quotes and backslash escapes, and expands `sh -c '…'`/`bash -c "…"` and `$(…)`/backticks by assessing their inner text recursively (depth limit 4; deeper is `Destructive` "too deeply nested to check"). Unbalanced quotes are `Caution` "could not parse". Classify by blast radius: `Destructive` for deleting or overwriting paths outside the workspace or with no workspace known for an absolute/`~` path (`rm -r`/`-rf`, `rm` of `/`, `~`, `*` at root, `find … -delete`/`-exec rm`, `shred`, `truncate`, `dd of=`, `mkfs*`, `wipefs`, `> path`/`>| path` redirection to an existing-looking path outside the workspace, `mv` of `/` or `~`), `git reset --hard`, `git clean -f*`, `git push --force`/`-f`/`--force-with-lease` to any remote, `git branch -D`, `chmod -R`/`chown -R` on `/`, `~` or absolute paths outside the workspace, `curl … | sh`/`wget … | bash` (any download piped into a shell), fork bombs (`:(){ :|:& };:` shape), `sudo` anything that would be Caution or worse; `Caution` for `rm` of files inside the workspace, `git checkout -- .`, `git stash drop`, package installs (`npm i -g`, `pip install`, `cargo install`, `apt`), `kill -9`/`pkill`; everything else `Safe`. Paths: resolve `~`, `$HOME`, `..` lexically against the workspace; glob characters in a delete target outside the workspace are `Destructive`.
- [ ] **Step 2:** Table-driven tests: at least 40 commands across the three levels, including quoting tricks (`rm -rf "$HOME"`, `bash -c 'rm -rf ~'`, `echo $(rm -rf /)`, `find / -name x -delete`), safe look-alikes (`echo rm -rf /`, `grep -r "rm -rf" .`, `git reset --soft HEAD~1`, `rm target/debug/x` inside workspace → Caution not Destructive), and `workspace_from_system` on string and block-array `system` shapes.
- [ ] **Step 3:** In `guard.rs`, add to `Guard` an optional policy:

```rust
#[derive(Debug, Clone)]
pub struct RiskPolicy { pub action: crate::config::CommandRiskAction, pub tools: Vec<String>, pub workspace: Option<std::path::PathBuf> }
impl Guard { pub fn with_command_risk(mut self, policy: RiskPolicy) -> Self; /// last assessment summary for the trace
    pub fn command_risk(&self) -> Option<String>; }
pub fn screen_message(message: &mut serde_json::Value, policy: &RiskPolicy) -> Option<String>;
```

  `tools` defaults (in the proxy, later) to `["Bash"]` plus `extra_tools`. When a held `tool_use` block for one of those tools closes and validates, assess `input.command`. `Off`: skip. `Warn`: emit as usual, remember `"warned <level>: <category> (h:<8 hex of sha256 of command>)"`. `Block` and `Destructive`: emit instead a text block at the same index (`content_block_start` with `{"type":"text","text":""}`, one `text_delta`, `content_block_stop`) whose text is `"[turbid] Blocked a destructive shell command from the local model (<category>). Command: <command>. Run it yourself if you really want it."` and remember `"blocked destructive: <category> (h:…)"`; if no other `tool_use` block was emitted, rewrite the final `message_delta` `stop_reason` to `end_turn` (mind the existing leaked-call repair that sets `tool_use`). `Caution` with `Block` behaves like `Warn`. The command text goes only to the client stream, never to `command_risk()`, the verdict or failures. `screen_message` does the same for a non-streamed message's `content` array. The verdict stays `Ok` or `Repaired`; it is not a failure (no escalation).
- [ ] **Step 4:** Guard tests: streamed destructive call blocked with `end_turn`; same with `Warn` forwarded and summary set; safe call untouched; a blocked call next to a second, safe tool call keeps `stop_reason: tool_use`; non-streamed `screen_message`; summary never contains the command (assert on a command with a unique marker string).

### Task 4: tool-schema dialects per backend

**Files:**
- Modify: `crates/turbid-core/src/schema_dialect.rs`

**Depends:** T1

- [ ] **Step 1:** Implement (design adapted from jcode's `crates/jcode-schema-dialect`, MIT):

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect { Passthrough, Ollama, LlamaCpp, Vllm, Sglang, LmStudio }
impl Dialect { pub fn for_kind(kind: &crate::config::BackendKind) -> Self; /* Anthropic -> Passthrough */
    /// Keywords this dialect accepts in a JSON Schema (allowlist).
    pub fn accepts(self, keyword: &str, learned: &[String]) -> bool; }
/// Normalize every tool's `input_schema` in `tools` in place; returns the sorted, deduped
/// keywords dropped. With `describe`, a dropped constraint becomes a hint appended to the
/// nearest `description` ("(must match pattern ^a), (at least 3 items)").
pub fn normalize(tools: &mut [serde_json::Value], dialect: Dialect, learned: &[String], describe: bool) -> Vec<String>;
/// The schema keyword a backend's 400 error text blames, if any.
pub fn rejected_keyword(error_text: &str) -> Option<String>;
/// Learned rejections, per backend name, in a JSON file (0600, written atomically via fsutil).
pub struct QuirkStore { /* path */ }
impl QuirkStore { pub fn open(path: std::path::PathBuf) -> Self; pub fn learned(&self, backend: &str) -> Vec<String>; pub fn learn(&self, backend: &str, keyword: &str) -> anyhow::Result<()>; }
```

  Allowlists: common to all non-passthrough dialects: `type`, `properties`, `required`, `items`, `enum`, `const`, `description`, `title`, `default`, `additionalProperties`, `anyOf`, `oneOf`, `allOf`, `$ref`, `$defs`, `definitions`, `nullable`, `format`, `minimum`, `maximum`, `minItems`, `maxItems`, `minLength`, `maxLength`, `pattern`, `examples`. Ollama: the common set minus `$ref`, `$defs`, `definitions` (resolve local `#/$defs/...` and `#/definitions/...` refs inline first, depth 8, cycles become `{"type":"object"}`) and minus `pattern`/`format` (kept as description hints). llama.cpp, vLLM, SGLang, LM Studio: the common set plus `prefixItems`, `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`. Drop everything else (`not`, `if`/`then`/`else`, `patternProperties`, `dependentRequired`, `dependentSchemas`, `unevaluatedProperties`, `contains`, `uniqueItems`, `$schema`, `$id`, `$comment`, …). Keys inside `properties`, `$defs` and `definitions` maps are property names, not keywords: never drop them. `learned` keywords are removed in every dialect. Never mutate when `Passthrough`.
- [ ] **Step 2:** `rejected_keyword`: recognise at least these shapes, with tests: `Unsupported JSON schema keyword: 'patternProperties'`, `invalid tool schema: unknown keyword "not"`, `json_schema_to_grammar: Unrecognized schema: {"not": ...}` (returns `not`), `Unsupported schema feature: uniqueItems`. Return only keywords made of ASCII letters, `$` and `_`, at most 40 chars.
- [ ] **Step 3:** Tests: each dialect on a schema using every listed keyword at nested depth; property named `pattern` survives; `$ref` inlining with a cycle; describe hints; learned keyword removal; QuirkStore round trip, file mode 0600, a corrupt file read as empty.

### Task 5: structural grep for local agents

**Files:**
- Modify: `crates/turbid-agents/src/tools.rs`
- Modify: `crates/turbid-cli/tests/e2e.rs`

**Depends:** T1

- [ ] **Step 1:** Change `grep` output to group by file: a `path:` header line, then `  <line>: <text>` lines; after each match whose enclosing definition is known and differs from the previous match's, add `    in <definition line, trimmed, clipped to 120 chars> (L<n>)`. Find the enclosing definition by scanning upward from the match (at most 400 lines) for the nearest line matching the file's language pattern, chosen by extension: Rust `^\s*(pub(\(.*?\))?\s+)?(async\s+)?(unsafe\s+)?(fn|struct|enum|trait|impl|mod)\b`; Python `^\s*(async\s+)?(def|class)\s`; JS/TS `^\s*(export\s+)?(default\s+)?(async\s+)?(function|class|interface|type|enum)\b` or `^\s*(export\s+)?(const|let)\s+\w+\s*=\s*(async\s*)?(\(|function)`; Go `^func\b|^type\s+\w+\s+(struct|interface)`; Java/C#/C/C++ `^\s*((public|private|protected|static|internal|virtual|override|final|abstract)\s+)*[\w<>\[\],\s\*&:]+\s+\w+\s*\([^;]*$` and `^\s*(class|struct|interface|enum|namespace)\s+\w+`. A definition more indented than the match (not containing it) is skipped. Unknown extensions get no `in` lines.
- [ ] **Step 2:** Adaptive trimming: the sandbox records, per instance and its clones (the same `Arc<Mutex<…>>` pattern `local_only_read` uses), the (path, line) pairs that `read` and `grep` returned. A grep match on an already-returned line is not printed again; each file with such matches ends with `  (<k> more matches on lines already shown)`. The `GREP_MAX_MATCHES` cap counts printed matches only. Update the tool description to say so in one sentence.
- [ ] **Step 3:** Tests: Rust and Python files with nested definitions (`in fn` names the innermost containing one), grouping by file, the already-shown collapse after a `read` of the same lines, the cap, and existing grep tests updated to the new format.

### Task 6: benchmarks as a regression gate

**Files:**
- Create: `crates/turbid-daemon/tests/bench.rs`
- Create: `bench/baseline.json`
- Create: `bench/README.md`
- Create: `bench/README.pt-BR.md`
- Modify: `.github/workflows/ci.yml`

**Depends:** T2

- [ ] **Step 1:** `crates/turbid-daemon/tests/bench.rs`, every test `#[ignore = "benchmark; run with --release -- --ignored"]`, reusing the proxy test setup pattern of `crates/turbid-daemon/tests/proxy.rs` (copy the minimal helpers; do not modify that file): (a) proxy overhead: 300 non-streamed and 300 streamed (20-event SSE) requests routed to a wiremock local backend that answers immediately, measure wall time per request through the proxy minus a direct request to the mock, report p50 and p95 in microseconds; (b) daemon RSS: read `VmRSS` from `/proc/self/status` before and after 500 requests (the daemon runs in-process), report the growth in KB; (c) CLI startup: run the built `turbid` binary (`env!("CARGO_BIN_EXE_turbid")` is not available across crates, so locate `target/<profile>/turbid` from `CARGO_TARGET_DIR` or the manifest dir and skip with a printed reason when absent) with `--version` 20 times, report the median in ms. Write all metrics to `target/bench-result.json` and print them.
- [ ] **Step 2:** Compare with `bench/baseline.json` (`{"tolerance": 2.0, "metrics": {"proxy_overhead_p50_us": …, "proxy_overhead_p95_us": …, "stream_overhead_p50_us": …, "stream_overhead_p95_us": …, "rss_growth_kb_500": …, "cli_startup_ms": …}}`); fail listing every metric above `baseline * tolerance`. When the env var `TURBID_BENCH_WRITE_BASELINE=1` is set, write the measured values as the new baseline instead. Seed the committed baseline by running it locally in release mode.
- [ ] **Step 3:** `bench/README.md` and `bench/README.pt-BR.md`: what each metric measures, how to run (`cargo build --release -p turbid-cli && cargo test --release -p turbid-daemon --test bench -- --ignored --nocapture`), how to refresh the baseline, and a paragraph on why these and not "time to first frame": jcode's "245x faster than Claude Code" is TUI time to first frame (14 ms vs 3437 ms, its own measurement); for a proxy, the cost a user feels is added latency per request and memory over a long day.
- [ ] **Step 4:** `ci.yml`: add a `bench` job (same checkout steps as `check`) running the build and bench commands above; and in the `e2e-ollama` job, after the model is pulled, a step `cargo test -p turbid-backends --test ollama_served_context -- --ignored --nocapture` with `TURBID_E2E_MODEL` set to the job's model.

### Task 7: prefix-cache monitor for local backends

**Files:**
- Modify: `crates/turbid-daemon/src/prefix_cache.rs`

**Depends:** T1

- [ ] **Step 1:** Implement (design adapted from jcode's `crates/jcode-base/src/kv_cache_monitor.rs`, MIT):

```rust
use turbid_core::protocol::{PrefixReuse, PrefixMissCause};
/// Per (session, backend) prompt shapes and, per backend, the session it served last.
pub struct PrefixMonitor { /* Mutex<…>, bounded to 256 sessions, LRU */ }
impl PrefixMonitor {
    pub fn new() -> Self;
    /// Record `body` about to go to `backend` for `session` and estimate reuse against the
    /// previous request of that session on that backend. `min_missed` is
    /// `prefix_cache.min_missed_tokens`.
    pub fn observe(&self, session: Option<&str>, backend: &str, body: &serde_json::Value, min_missed: u32) -> PrefixReuse;
    /// Attach `usage.cache_read_input_tokens` from the answer when present.
    pub fn reported(reuse: &mut PrefixReuse, usage: &serde_json::Value);
}
```

  Segments, in order: `model`, `system`, `tools`, then each message; each segment is a SHA-256 of its canonical JSON plus a token estimate of `ceil(chars/4)` (the proxy's estimate rule). Reused tokens = sum of the estimates of the leading segments equal to the previous request's, except that a changed `model` reuses nothing. Cause when `total - reused >= min_missed`: no previous → `FirstRequest`; the backend's last served session differs from this session → `EvictedByOtherSession` (checked first); first differing segment `model` → `ModelChanged`, `system` → `SystemChanged`, `tools` → `ToolsChanged`, a message → `HistoryRewritten` (a pure append of messages is not a miss). No session → no state kept, cause `None`. Store hashes and estimates only, never text.
- [ ] **Step 2:** Tests: append-only conversation reuses all previous segments; edited system prompt; tool list change; history edit in the middle; another session in between → evicted; model switch; below threshold → cause `None`; LRU bound; `reported` reads `cache_read_input_tokens`.

### Task 8: wire it all into the proxy, `turbid why` and the TUI

**Files:**
- Modify: `crates/turbid-daemon/src/proxy.rs`
- Modify: `crates/turbid-daemon/src/state.rs`
- Modify: `crates/turbid-cli/src/commands.rs`
- Modify: `crates/turbid-tui/src/view.rs`
- Test: `crates/turbid-daemon/tests/jcode_ideas.rs`

**Depends:** T2, T3, T4, T5, T7

- [ ] **Step 1:** `state.rs`: hold a `ServedContext`, a `PrefixMonitor` and a `QuirkStore` (file `schema-quirks.json` in the daemon's state dir from `turbid_core::paths`) in the shared state.
- [ ] **Step 2:** `proxy.rs`, local attempt path (`async fn local`), each behind its feature flag: (1) use `effective_limit(backends.<name>.context, served.get(name))` for the up-front "prompt is too long" check, and set `signals.served_context`/`served_below_config`; after the answer, refresh served context in the background (do not delay the response) and, when `truncation_suspected(usage.input_tokens, served, estimate)`, set the signal, invalidate the cache and record a `ContextTruncated` incident with only numbers (estimate, input tokens, served, configured); (2) build the guard with `with_command_risk` (tools `["Bash"]` + `command_risk.extra_tools`, workspace from `workspace_from_system`) and call `screen_message` on non-streamed answers; copy `command_risk()` into `signals.command_risk`; (3) normalize the local body's `tools` copy with the backend's dialect, `learned` from the quirk store and `schema_dialects.describe_dropped`, keeping the guard on the original tools; on a 400 whose text yields `rejected_keyword`, learn it and retry the same backend once with it dropped (no retry for a keyword already learned); set `signals.schema_dropped`; (4) call `PrefixMonitor::observe` before sending and `reported` after, set `signals.prefix`. Write `signals` into the request's `TraceRecord`. Nothing here may add a Claude fallback to a local-only request.
- [ ] **Step 3:** `commands.rs` `why`: print the non-empty signals, one line each, e.g. `served context: 4096 (config says 16384) — see turbid doctor`, `truncation suspected`, `command risk: blocked destructive: deletes outside the workspace`, `schema: dropped patternProperties, not`, `prefix cache: reused 18200 of 21000 tokens` or `prefix cache miss: system_changed, 21000 tokens reprocessed`.
- [ ] **Step 4:** `view.rs`: in the trace detail (next to the existing `guard` row) add rows for the same non-empty signals; in the compact trace line, a short marker (`trunc?`, `risk`, `miss`) when set. Update the TUI snapshot tests only if the existing ones change, using the existing `insta` flow.
- [ ] **Step 5:** `crates/turbid-daemon/tests/jcode_ideas.rs`, following `tests/proxy.rs` setup: an Ollama-shaped wiremock with `/api/ps` reporting 4096 while config says 16384 → a 20 000-char prompt gets "prompt is too long" up front and the trace shows `served_below_config`; an answer with `input_tokens` 4090 → `truncation_suspected` and a `context_truncated` incident without prompt text; a streamed `Bash` `rm -rf ~` from the mock → client receives the blocked notice and `end_turn`, trace has the category but not the command; a local-only run with a destructive call never contacts the Anthropic mock; a 400 naming `patternProperties` → one retry without it, then the next request drops it up front; two requests from one session with a changed system prompt → `system_changed`; each feature flag off → no signal and old behaviour.

### Task 9: docs in English and Portuguese

**Files:**
- Modify: `docs/configuration.md`
- Modify: `docs/configuration.pt-BR.md`
- Modify: `docs/reliability.md`
- Modify: `docs/reliability.pt-BR.md`
- Modify: `docs/local-only.md`
- Modify: `docs/local-only.pt-BR.md`
- Modify: `docs/usage.md`
- Modify: `docs/usage.pt-BR.md`

**Depends:** T8

- [ ] **Step 1:** `configuration(.pt-BR).md`: the four feature flags and the `[command_risk]`, `[prefix_cache]`, `[schema_dialects]` tables with defaults and an example.
- [ ] **Step 2:** `reliability(.pt-BR).md`: sections "Served context and truncation", "Command risk", "Schema dialects", "Prefix cache", each saying what it does, what the user sees (`turbid why`, TUI) and its limits (risk check is not a sandbox; Ollama's served context comes from `OLLAMA_CONTEXT_LENGTH`; the prefix monitor estimates, it does not read the server's cache), with one line crediting jcode (MIT) for the ideas.
- [ ] **Step 3:** `local-only(.pt-BR).md`: that `CLAUDE_CODE_MAX_CONTEXT_TOKENS` uses the served context when it is smaller, and that destructive `Bash` calls from the local model are blocked by default, why that matters with an abliterated model, and how to change it.
- [ ] **Step 4:** `usage(.pt-BR).md`: `turbid doctor`'s new served-context check and fix, the structural grep output of local agents, and a pointer to `bench/README.md`.

### Task 10: persist trace signals

**Files:**
- Modify: `crates/turbid-core/src/trace.rs`

**Depends:** T8

- [ ] **Step 1:** `TraceStore` keeps `TraceRecord.signals`: add a `signals TEXT` column holding its JSON (NULL or absent reads as `Signals::default()`), with a migration for existing databases that follows how the store already adds columns (or `ALTER TABLE … ADD COLUMN` guarded by a `PRAGMA table_info` check if it has no pattern). Write it on insert and read it back wherever rows are built, so `turbid why` and the TUI history show the signals of past traces. Signals hold no prompt text (see Global Constraints), so storing them is allowed.
- [ ] **Step 2:** Tests: a record with every signal set round-trips through the store; a database created without the column (simulate the old schema) opens, migrates, and reads old rows with default signals.
