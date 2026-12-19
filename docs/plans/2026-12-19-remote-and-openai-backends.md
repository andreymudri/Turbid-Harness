# Remote and OpenAI-compatible backends (qe, DGX-class boxes) — implementation plan

Spec: `docs/specs/2026-12-19-remote-and-openai-backends-design.md`.

## Statement

"let's improve the harness now, allowing it to use our new llm engine built by us and also
allow to use an dgx or similar" — then, in the interview: talk to qe through a generic OpenAI
adapter in Turbid; targets are DGX Spark-class and datacenter/cloud boxes (porting qe to them
is a separate, later spec); reach a box by direct URL with a key or by an SSH tunnel through
the system `ssh`; when the desktop GPU is paused or qe is busy, move work to the next local
backend in route order; TLS with system roots only.

## Acceptance

- A `kind = "qe"` backend pointed at a running `qe --listen` answers `local_ask` and serves a
  proxied API-key-mode request, tool calls included, through the stream guard
- A `kind = "openai"` backend works against any `/v1/chat/completions` server (mocked in tests)
- `api_key_env` sends `Authorization: Bearer` for `ollama`, `llama-cpp`, `openai` and `qe`
- A backend with `ssh = "host"` is reached through a daemon-supervised `ssh -N -L` tunnel that
  restarts when it dies, and counts as another host for privacy unless `trusted_remote`
- With the GPU paused, remote and ssh backends stay available; a route listing a local then a
  remote backend sends work to the remote one
- A busy local backend is moved behind a free local backend in the candidate order
- `turbid doctor` reports unreachable remotes, 401s, a down tunnel, a qe configured as
  `ollama`, and local-only content that can never reach an untrusted remote
- `turbid init` writes `kind = "qe"` for a qe server it finds

## Destination

Turbid can send local work to our own engine, qe, and to a GPU box on another host, as easily
as to a local Ollama today.

## Out of Scope

- Porting qe to DGX GPUs — the user chose a separate spec for it after this one; once ported,
  qe plugs in through this plan's `qe` kind and remote support.
- Custom CA files and mTLS — the user chose system roots only; self-signed setups use the tunnel.
- An embedded SSH client — the user chose the system `ssh`.
- Starting or stopping the server on the remote box — the request is to *use* a box, not manage it.
- Images through the `openai`/`qe` kinds — qe does not accept them.

## Global Constraints

- Rust toolchain from `rust-toolchain.toml`; no new dependencies (no `libc`/`nix`: `unsafe_code = "forbid"`)
- `clippy::unwrap_used` is denied outside tests
- Docs change in English and pt-BR together (`docs/configuration.md` + `docs/configuration.pt-BR.md`, `README.md` + `README.pt-BR.md`)
- Heavy commands under `nice -n 19` with `CARGO_BUILD_JOBS=4`, one at a time; per-crate tests while iterating (`cargo test -p <crate>`), the workspace suite once before the final commit
- Commit messages: one English summary line, then the Co-Authored-By trailer
- Before the push, run CI's steps locally: `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked --workspace`, `cargo deny check`
- Version 0.5.0 in `Cargo.toml` and `npm/` package files at the end

### Task 1: config — `openai` and `qe` kinds, `ssh`, `on_this_machine`

**Files:**
- Modify: `crates/turbid-core/src/config.rs`
- Modify: `crates/turbid-core/src/schema_dialect.rs`
- Modify: `crates/turbid-backends/src/compat.rs`
- Modify: `crates/turbid-backends/src/backend.rs`
- Modify: `crates/turbid-cli/src/init.rs`
- Modify: `crates/turbid-tui/src/view.rs`
- Modify: `crates/turbid-daemon/src/state.rs`

- [ ] **Step 1 (test first, config.rs tests):** add tests:
  `kind = "openai"` and `kind = "qe"` parse; `ssh = "dgx"` parses; `leaves_machine()` for
  `url = "http://127.0.0.1:8000", ssh = "dgx"` is `Some("a backend on another host")` and `None`
  with `trusted_remote = true`; `on_this_machine()` is true for loopback without ssh, false with
  ssh, false for `http://10.0.0.2:11434`; loading `kind = "qe", slots = 4` yields `slots == 1`;
  `url = "https://h:1", ssh = "dgx"` is a load error mentioning `use http:// in url`. Run
  `cargo test -p turbid-core config` and watch them fail to compile.
- [ ] **Step 2:** in `BackendKind` add, after `LmStudio`:
  ```rust
  /// Any server with OpenAI's `/v1/chat/completions` (TensorRT-LLM, NIM, vLLM's OpenAI API…).
  Openai,
  /// qe (`~/Projects/llm`): the OpenAI adapter with qe's defaults.
  Qe,
  ```
  In `BackendConfig` add after `trusted_remote`:
  ```rust
  /// Reach the server through `ssh -N -L` to this destination (`user@host` or a `Host`
  /// alias). `url` is then the server's address as seen from that host. Counts as another
  /// host for privacy unless `trusted_remote`.
  #[serde(default)]
  pub ssh: Option<String>,
  ```
  Update the `api_key_env` doc comment: "For every kind but `anthropic` …".
  Add:
  ```rust
  /// Whether requests to this backend stay on this machine's GPU: a loopback or `unix:` URL
  /// and no `ssh` tunnel. The GPU pause applies only to these.
  pub fn on_this_machine(&self) -> bool {
      self.kind != BackendKind::Anthropic && self.ssh.is_none() && url_is_loopback(&self.url)
  }
  ```
  In `leaves_machine`, change the host test to
  `if !self.trusted_remote && (self.ssh.is_some() || !url_is_loopback(&self.url))`.
- [ ] **Step 3:** in the config validation pass that already checks backends (search
  `fn validate` / where `deny_unknown_fields` errors are reworded in `config.rs`), reject
  `ssh` with an `https://` url: `"backend {name}: the ssh tunnel carries plain HTTP; use http:// in url"`;
  clamp `Qe` slots above 1 to 1 with `tracing::warn!(backend = name, "qe serves one request at a time; slots set to 1")`.
- [ ] **Step 4:** fix every exhaustive match the compiler names:
  `schema_dialect.rs` `Dialect::for_kind` → `Openai | Qe` map to the dialect used for vLLM
  (OpenAI JSON-schema subset); `compat.rs` `from_backend_kind` → `None` for both;
  `backend.rs` factory → temporarily `anyhow::bail!("kind not built yet")` (replaced in T3);
  `init.rs` kind labels → `"openai"`, `"qe"`; `turbid-tui/src/view.rs:2343` labels the same.
- [ ] **Step 5:** `state.rs` `server_key`: append `|ssh:{dest}` when `b.ssh` is set, and add a
  test that the same `url` with and without `ssh` gives different keys.
- [ ] **Step 6:** `cargo test -p turbid-core && cargo test -p turbid-daemon --lib state` green; commit
  "Config: openai and qe backend kinds, ssh field, on_this_machine".

### Task 2: bearer auth for Ollama and llama.cpp; qe's `details.context_length`

**Files:**
- Modify: `crates/turbid-backends/src/ollama.rs`
- Modify: `crates/turbid-backends/src/llamacpp.rs`
- Modify: `crates/turbid-backends/src/backend.rs`

**Depends:** T1

- [ ] **Step 1 (tests):** wiremock tests in each adapter, modelled on
  `compat.rs`'s `api_key_env_sends_a_bearer_only_when_the_variable_is_set`: with
  `api_key_env = Some("PATH")` every GET and POST carries `authorization: Bearer <PATH value>`
  (match with `header("authorization", …)`); with an unset variable no header. Ollama test:
  `/api/ps` answering `{"models":[{"name":"qe","model":"qe","details":{"context_length":40960}}]}`
  with model `qe` gives `served_context() == Some(40960)`.
- [ ] **Step 2:** add `api_key_env: Option<String>` to `OllamaBackend::new` and
  `LlamaCppBackend::new`; move `CompatBackend::auth` to `backend.rs` as
  ```rust
  /// `req` with `Authorization: Bearer <key>` when `api_key_env` names a set, non-empty variable.
  pub(crate) fn bearer(req: reqwest::RequestBuilder, api_key_env: Option<&str>) -> reqwest::RequestBuilder {
      match api_key_env.and_then(|v| std::env::var(v).ok()).filter(|k| !k.is_empty()) {
          Some(k) => req.bearer_auth(k),
          None => req,
      }
  }
  ```
  and call it from all three adapters on every request builder (GET helpers and POSTs).
  Pass `cfg.api_key_env.clone()` in the factory.
- [ ] **Step 3:** in `OllamaBackend::served_context`, read
  `m.get("context_length").or_else(|| m.pointer("/details/context_length"))`.
- [ ] **Step 4:** `cargo test -p turbid-backends` green; commit "Backends: api_key_env for every local kind; qe's context_length".

### Task 3: the OpenAI adapter (`openai` and `qe` kinds)

**Files:**
- Create: `crates/turbid-backends/src/openai.rs`
- Modify: `crates/turbid-backends/src/lib.rs`
- Modify: `crates/turbid-backends/src/backend.rs`

**Depends:** T1, T2

- [ ] **Step 1 (tests first, in `openai.rs`):** pure-function tests for
  `to_openai(body: &Value, flavor: Flavor, model: &str) -> Result<Value, BackendError>`:
  system string and blocks → leading system message; text blocks joined with `\n\n`;
  assistant `tool_use` → `tool_calls` with `arguments` = `input.to_string()`; user
  `tool_result` (string and block content, `is_error`) → `role: tool` messages before the
  turn's text, error content prefixed `Error: `; `thinking` blocks dropped; `image` → `Err`
  with "this backend does not accept images"; tools → `{"type":"function","function":{…}}`;
  each `tool_choice` mapping; `stop_sequences` → `stop`; `thinking.enabled` → `"think": true`
  for `Flavor::Qe` only; always `"stream": true` and `stream_options.include_usage`.
  Then tests for `Translator` (OpenAI SSE → Anthropic SSE), feeding `data:` lines:
  plain text; `reasoning_content` then `content` (thinking block index 0, text index 1);
  one tool call split over three `arguments` fragments; two parallel tool calls (indexes 0
  and 1); a missing tool-call id gets `toolu_…`; each `finish_reason` → `stop_reason`
  (`stop`→`end_turn`, `stop` with a matched stop string → `stop_sequence` + `stop_sequence`,
  `length`→`max_tokens`, `tool_calls`→`tool_use`, `content_filter`→`refusal`, other→`end_turn`);
  usage chunk → `message_delta.usage`; no usage → `output_tokens` = content chunk count;
  an `{"error":…}` chunk → `Err(BackendError::Status)`. Assert by parsing the emitted frames
  with `crate::sse` parser and comparing event types and JSON.
- [ ] **Step 2:** implement in `openai.rs`:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum Flavor { Openai, Qe }

  pub struct OpenAiBackend {
      pub name: String,
      pub flavor: Flavor,
      pub url: String,
      pub model: Option<String>,
      pub context: Option<u32>,
      pub slots: u32,
      pub api_key_env: Option<String>,
      pub http: reqwest::Client,
  }

  /// Turns OpenAI chat-completion chunks into Anthropic SSE frames.
  pub(crate) struct Translator {
      model: String,
      stop_sequences: Vec<String>,
      started: bool,
      open: Option<Open>,            // the block being written: Thinking | Text | Tool(openai index)
      next_index: u32,               // next Anthropic content-block index
      tools: BTreeMap<u32, u32>,     // openai tool index -> anthropic block index
      text_tail: String,             // last 64 chars of text, to match stop sequences
      chunks: u32,
      usage: Option<(u32, u32)>,
      finish: Option<String>,
  }
  impl Translator {
      pub(crate) fn new(model: String, stop_sequences: Vec<String>) -> Self;
      /// Frames for one parsed chunk JSON.
      pub(crate) fn chunk(&mut self, v: &Value) -> Result<Vec<Bytes>, BackendError>;
      /// Closing frames at `[DONE]` or end of stream.
      pub(crate) fn finish(&mut self) -> Vec<Bytes>;
  }
  ```
  Frames are built as `format!("event: {ty}\ndata: {json}\n\n")`. Block switching closes the
  open block with `content_block_stop` before `content_block_start`. A tool index seen again
  after another block opened appends to its block anyway (emit `input_json_delta` with that
  block's index). Unknown `finish_reason` logs `tracing::warn!(finish_reason, "unknown finish_reason; ending the turn")`.
- [ ] **Step 3:** `Backend for OpenAiBackend`:
  `capabilities` → `count_tokens: false, tool_choice: true, cache_control: false,
  thinking: flavor == Qe, max_context: context, slots`.
  `health` → `Qe`: `GET /api/version` (version from `version`), `Openai`: `GET /v1/models`;
  non-200 → `ok: false` with `"{path} returned {status}"`; 401/403 detail
  `"{path} returned {status}: the server wants a key; set api_key_env"`.
  `list_models` → `GET /v1/models` `data[].id`.
  `served_context` → `Qe`: `/api/ps` first entry's `context_length` or
  `details.context_length`; `Openai`: `/v1/models` entry matching the model, `max_model_len`.
  `messages_raw` → body via `prepare_raw` (model default: configured, else `"qe"` for Qe, else
  first `/v1/models` id cached in a `tokio::sync::OnceCell<String>`), `to_openai`, POST
  `/v1/chat/completions` with `bearer`; non-2xx → `classify_error`; 2xx → a `ByteStream` that
  splits the body into SSE lines (reuse `crate::sse` line parser), feeds `Translator`, and on
  `data: [DONE]` emits `finish()`. When the caller asked `stream: false`, collect the frames and
  return `RawResponse::json` of the rebuilt message.
  `messages` → `messages_raw` with `stream: true`, then rebuild one Anthropic message from the
  frames (write `fn message_from_frames(frames: &[Bytes]) -> Result<Value, BackendError>`,
  tested with the Step 1 fixtures). `load`/`unload` → `Ok(())`.
- [ ] **Step 4:** factory in `backend.rs`: `Openai` and `Qe` build `OpenAiBackend` with
  `Flavor::Openai`/`Flavor::Qe`; `Qe` with `model` unset uses `Some("qe")`. `lib.rs`: `pub mod openai;`.
  Update the module docs at the top of `backend.rs`.
- [ ] **Step 5:** wiremock tests on the whole adapter: a streamed text answer through
  `messages_raw` (assert Anthropic event sequence), a tool-call answer through `messages`,
  a 401 health, a 400 context overflow becoming `ContextExceeded`, Qe health via `/api/version`.
- [ ] **Step 6:** `cargo test -p turbid-backends` green; commit "Backends: OpenAI chat-completions adapter, openai and qe kinds".

### Task 4: GPU pause scoped to this machine; busy targets move back

**Files:**
- Modify: `crates/turbid-core/src/router.rs`
- Modify: `crates/turbid-daemon/src/routing.rs`
- Modify: `crates/turbid-daemon/src/state.rs`
- Modify: `crates/turbid-daemon/src/infer.rs`

**Depends:** T1

- [ ] **Step 1 (tests):** `router.rs` tests with the existing fake view (line ~329) extended by
  a `busy: HashSet<Target>`: candidates `[local:a, local:b]`, `a` busy → decision target `b`,
  fallbacks `[a]`, note `local:a moved back: busy`; both busy → order unchanged; `a` busy and
  `b` unavailable → `a`. `routing.rs` tests: with `gpu_paused` set, a loopback backend is
  unavailable and `url = "http://10.0.0.2:8000"` and an ssh backend stay available.
  `state.rs` test: `set_gpu_pause(Some(..))` pauses a scheduler made with `on_machine = true`
  and not one made with `false`; a scheduler created while paused with `false` is not paused.
- [ ] **Step 2:** `RouteView` gains
  ```rust
  /// All slots taken and work queued (local targets); a busy target goes behind a free one.
  fn busy(&self, t: &Target) -> bool { let _ = t; false }
  ```
  In `decide`, after step (6), when `!pinned`:
  ```rust
  if candidates.iter().any(|t| t.kind == TargetKind::Local && !view.busy(t)) {
      let (busy, rest): (Vec<_>, Vec<_>) = candidates.drain(..)
          .partition(|t| t.kind == TargetKind::Local && view.busy(t));
      // keep relative order: free targets, then busy ones
      for t in &busy { notes.push(format!("{t} moved back: busy")); }
      candidates = rest; candidates.extend(busy);
  }
  ```
  (Only reorder when the first candidate is a busy local, so a Claude-first route is unchanged:
  guard with `candidates.first().is_some_and(|t| t.kind == TargetKind::Local && view.busy(t))`.)
- [ ] **Step 3:** `routing.rs` `View::available`: apply `gpu_paused` only when
  `cfg.backends.get(&t.name).is_none_or(|b| b.on_this_machine())`. `View::busy`: look up the
  scheduler by `server_key(self.shared.injected, &t.name, self.cfg.backends.get(&t.name))` in
  `shared.schedulers` without creating it; busy = `s.busy() >= slots && s.queued() > 0`.
  When a local decision's target backend is not on this machine, append to the trace reason
  `" (on <host>)"` or `" (via ssh <dest>)"` — add `fn location_note(b: &BackendConfig) -> Option<String>`
  in `routing.rs` and call it where the decision's reason is written into the trace.
- [ ] **Step 4:** `state.rs`: `scheduler(&self, key, slots, on_machine: bool)`; keep
  `remote_keys: Mutex<HashSet<String>>` in `Shared`; `set_gpu_pause` and the paused-at-creation
  branch skip keys in it. Update both callers (`routing.rs:448`, `infer.rs:157`) to pass
  `bcfg.is_none_or(|b| b.on_this_machine())`.
- [ ] **Step 5:** `cargo test -p turbid-core router && cargo test -p turbid-daemon --lib` green;
  commit "Routing: GPU pause only for on-machine backends; busy targets move back".

### Task 5: SSH tunnel supervisor

**Files:**
- Create: `crates/turbid-daemon/src/tunnel.rs`
- Modify: `crates/turbid-daemon/src/lib.rs`
- Modify: `crates/turbid-daemon/src/state.rs`
- Test: `crates/turbid-daemon/tests/tunnel.rs`

**Depends:** T1, T4

- [ ] **Step 1 (tests):** `tests/tunnel.rs` with a fake `ssh` script written to a temp dir
  (`#!/bin/sh`; appends `"$@"` to `$FAKE_SSH_LOG`; behaviour from `$FAKE_SSH_MODE`: `exit` →
  prints `ssh: connect to host dgx port 22: Connection refused` to stderr and exits 255;
  `stay` → `exec sleep 600`). Tests use `Tunnel::start_with(binary, …)`:
  argv contains `-N -T -o BatchMode=yes -o ExitOnForwardFailure=yes -o ServerAliveInterval=15
  -o ServerAliveCountMax=3 -o StrictHostKeyChecking=accept-new -o ControlMaster=no
  -o ControlPath=none -L 127.0.0.1:<P>:127.0.0.1:8000 dgx`;
  `local_url()` is `http://127.0.0.1:<P>`; in `exit` mode `state()` becomes
  `Down { detail: "ssh: connect to host dgx port 22: Connection refused", retry_in }` and the
  log shows a second start after ~1 s (use `tokio::time::pause` + `advance`); backoff doubles
  to 60 s; dropping the `Tunnel` kills the child (pid gone from `/proc`); a missing binary
  gives `Down { detail: "ssh not found" }`; `kill_stale(pidfile)` kills a listed `sleep`
  started with an argv beginning `ssh`-named symlink and ignores a pid whose cmdline does not
  match.
- [ ] **Step 2:** implement `tunnel.rs`:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub enum TunnelState { Starting, Up, Down { detail: String, retry_in: Duration }, }

  pub struct Tunnel { local_port: u16, path: String, state: Arc<Mutex<TunnelState>>, task: tokio::task::AbortHandle, pid: Arc<AtomicU32> }

  impl Tunnel {
      /// Picks a free loopback port and starts supervising `ssh` for `dest`, forwarding to
      /// `url`'s host and port (default 80).
      pub fn start(dest: &str, url: &str, pidfile: PathBuf) -> anyhow::Result<Self>;
      pub(crate) fn start_with(binary: PathBuf, dest: &str, url: &str, pidfile: PathBuf) -> anyhow::Result<Self>;
      /// `http://127.0.0.1:<port>` + `url`'s path.
      pub fn local_url(&self) -> String;
      pub fn state(&self) -> TunnelState;
  }
  impl Drop for Tunnel { fn drop(&mut self) { self.task.abort(); } }
  /// Kills pids listed in `pidfile` whose /proc cmdline starts with ssh and holds `-L 127.0.0.1:`.
  pub fn kill_stale(pidfile: &Path);
  ```
  Free port: bind `TcpListener` on `127.0.0.1:0`, read the port, drop it. The loop:
  `tokio::process::Command::new(binary).args(..).stdin(Stdio::null()).stdout(Stdio::null())
  .stderr(Stdio::piped()).kill_on_drop(true).spawn()`; on spawn `NotFound` → `Down("ssh not found")`
  and retry with backoff; record the pid (rewrite the pidfile with all live tunnel pids — keep a
  process-wide `Mutex<BTreeSet<u32>>`); `Up` once a TCP connect to the local port succeeds
  (poll every 200 ms for up to 10 s), keep the last 4 KiB of stderr; on exit → `Down` with the
  last non-empty stderr line (or `"ssh exited with <status>"`), sleep the backoff (1 s, ×2,
  cap 60 s; reset to 1 s when it had been up ≥ 5 min).
- [ ] **Step 3:** `state.rs`: `tunnels: Mutex<BTreeMap<String, Arc<Tunnel>>>` in `Shared`
  keyed by `server_key`. In `instance()`, when `cfg.ssh` is set: get or start the tunnel
  (`paths.data_dir().join("tunnels.pid")` — use the existing paths helper for the data dir),
  then build the adapter from a clone of `cfg` with `url = tunnel.local_url()`.
  `install_backends` drops tunnels (and their pooled instances) whose key is no longer in the
  config. `pub fn tunnel_states(&self) -> BTreeMap<String, TunnelState>` keyed by backend name
  for doctor/dashboard; expose it in the daemon status protocol next to backend health (add an
  optional `tunnel: Option<String>` text field to the backend status entry in
  `turbid-core/src/protocol.rs` — `"up"`, `"starting"`, `"restarting in 4s: <detail>"`).
- [ ] **Step 4:** `lib.rs`: call `tunnel::kill_stale(..)` at daemon start before backends are
  installed; `pub mod tunnel;`. The health poller marks a tunnelled backend whose tunnel is
  `Down` as `ok: false` with the tunnel detail instead of the connection-refused text.
- [ ] **Step 5:** `cargo test -p turbid-daemon` green; commit "Daemon: ssh tunnels for remote backends".

### Task 6: doctor and init

**Files:**
- Modify: `crates/turbid-cli/src/doctor.rs`
- Modify: `crates/turbid-cli/src/init.rs`
- Modify: `crates/turbid-core/src/protocol.rs`

**Depends:** T3, T5

- [ ] **Step 1 (tests):** doctor unit tests (wiremock, following existing doctor tests):
  remote backend healthy → line with `remote` and the round-trip in ms; health 401 →
  `set api_key_env`; `kind = "ollama"` whose `/api/ps` lists `qe` → `use kind = "qe"`;
  `privacy.local_only` non-empty + remote backend without `trusted_remote` → the note naming
  the backend; ssh backend whose daemon status reports `tunnel: "restarting in 4s: …"` →
  that text. init test: the Ollama-port probe finding `/api/ps` with model `qe` writes
  `kind = "qe"`, `model = "qe"`.
  Also: `kind = "openai"` and `kind = "qe"` backends get the full check (labels `OpenAI-compatible`
  and `qe`), never "doctor has no check for this kind yet"; an ssh backend's health, timing and
  401 come from the daemon's status entry for it, never from a direct call to `cfg.url`.
- [ ] **Step 2:** in `check_backend` (`doctor.rs:330-346`) add explicit arms
  `BackendKind::Openai => "OpenAI-compatible"` and `BackendKind::Qe => "qe"` before the
  `kind =>` catch-all. For a backend with `ssh` set, skip `from_config`/the direct health call
  (its `url` is the address *on the remote host*): report from the daemon's status entry
  (health ok/detail, tunnel state) when the daemon runs, else
  `"backend {name}: reached via ssh {dest}; start the daemon (turbid) to check it through the tunnel"`
  as a warning. Implement the rest of spec item 6. Time the direct health call with `Instant`.
- [ ] **Step 3:** `init.rs`: when probing the Ollama default port, GET `/api/ps`; if any
  model `name == "qe"`, emit a `qe` backend instead of `ollama`.
- [ ] **Step 4:** `cargo test -p turbid-cli` green; commit "Doctor and init: remote backends, tunnels, qe".

### Task 7: dashboard, conformance replay, real-qe test, docs, release

**Files:**
- Modify: `crates/turbid-tui/src/view.rs`
- Modify: `crates/turbid-daemon/tests/conformance.rs`
- Create: `crates/turbid-backends/tests/qe_real.rs`
- Modify: `docs/configuration.md`
- Modify: `docs/configuration.pt-BR.md`
- Modify: `README.md`
- Modify: `README.pt-BR.md`
- Modify: `Cargo.toml`
- Modify: `Cargo.lock`

**Depends:** T3, T4, T5, T6

- [ ] **Step 1:** dashboard backend list: after the health cell, `via ssh <dest> · <tunnel>`
  for tunnelled backends (theme colours only: ok colour for `up`, warn for the rest);
  update the affected insta snapshots after reviewing them.
- [ ] **Step 2:** `conformance.rs`: run the existing fixture set a second time with the
  backend replaced by an `openai`-kind backend on a wiremock server that answers each fixture's
  expected content as OpenAI SSE chunks (write `fn to_openai_sse(anthropic_frames) -> String`
  in the test). Same assertions as the Anthropic run.
- [ ] **Step 3:** `tests/qe_real.rs`, `#[ignore]`, skipped unless `QE_URL` is set: one plain
  answer via `messages`, one forced tool call (`tool_choice: {type: tool}`) whose `input`
  parses as the tool's schema.
- [ ] **Step 4:** docs (EN + pt-BR): the `openai` and `qe` kinds, `api_key_env` for every
  kind, `ssh` with an example (DGX Spark running vLLM), `trusted_remote` with ssh, the GPU
  pause scope, busy spill-over with a route example `targets = ["local:qe", "local:dgx"]`.
  README feature lists: one bullet each for qe/OpenAI backends and remote boxes.
- [ ] **Step 5:** version 0.5.0 (`Cargo.toml` workspace version, npm package versions the
  release script reads — check `scripts/` for the bump helper used in 0.4.4), `cargo update -w`.
- [ ] **Step 6:** the full CI-equivalent run once (Global Constraints), then commit
  "Remote and OpenAI-compatible backends; release 0.5.0".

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
