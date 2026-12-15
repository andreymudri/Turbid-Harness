# Analysis fixes (2026-12-15)

## Statement

"pode fazer tudo": apply every improvement from the 2026-12-15 analysis of the Turbid Harness:
privacy and security (MCP privacy guard, `local_ask` vault hits, per-launch settings files,
`command_risk` gaps, untrusted repos relaxing safety, raw error bodies in incidents, unbounded
reads in agent tools), reliability (streaming timeout, synchronous privacy scan, daemon client
timeouts, supervisor after relaunch, engine journal, incident races, body copies, bookkeeping
before the response ends, `--claude-ui` signals, process group, wide-char copy), CI (`--locked`,
concurrency, timeouts, shared checkout action, a local CI script), docs drift (`self_update`,
`self_repair = "scheduled"`, README milestones, architecture spec, stale validation notes) and
the two file splits (`proxy.rs`, chat `state.rs`).

## Acceptance

- An untrusted repo file cannot turn off privacy screening in the MCP server, drop the user's
  `privacy.local_only` labels, set `privacy.allow_summaries`, or weaken `command_risk`.
- `local_ask` is not grounded on a vault hit that is local-only (or whose check fails) unless
  summaries are allowed.
- Every launch writes its own settings/mcp files; concurrent launches cannot read each other's token.
- The listed `command_risk` bypasses are rated Destructive (or at least Caution where stated).
- Incidents never store a raw backend error body; concurrent records of one signature all count.
- Agent `read`/`grep` refuse non-regular files and never load more than a fixed cap.
- A streamed backend response is not cut at a total deadline; a stalled one fails after an idle timeout.
- The privacy check runs off the async workers and does one batched lookup, not one query per window.
- Every daemon client call has a timeout; the chat restores the terminal before teardown.
- The daemon stays supervised and the current token re-registered after `/clear` or a route switch.
- The engine journal waits on a busy database, logs failed acks, and prunes old rows.
- Selecting wide characters copies them without inserted spaces.
- CI uses `--locked`, cancels superseded PR runs and has timeouts on every job;
  `scripts/ci-local.sh` runs the always-on jobs locally.
- Docs no longer describe `self_update`/`scheduled` as working, README and spec match the code,
  EN and pt-BR stay in sync.
- `proxy.rs` and chat `state.rs` are split into modules with no behavior change.
- fmt, clippy `-D warnings` and the workspace tests pass.

## Destination

Every finding from the 2026-12-15 analysis is fixed or explicitly deferred with a reason, on
one branch, with tests for each behavior change.

## Out of Scope

- Writing post-M3 validation reports and ticking manual gates — they need real runs with a real
  Claude login in a real terminal by the user; they cannot be produced honestly here.
- Grapheme-cluster cursor movement in the chat input — needs `unicode-segmentation` as a new
  direct dependency, which breaks the "no new crates" rule without the user's decision.
- Implementing `self_update` and scheduled self-repair — releases are off by decision; the docs
  are corrected instead.
- A llama.cpp real-backend CI job and a `cargo llvm-cov` run — more paid CI minutes and a heavy
  instrumented build on a shared desktop; suggested to the user instead.
- `max_queue_wait`, served-context refresh dedup, the `spawn_task` abort-handle list and engine
  `pending` cleanup on interrupt — new knobs or minor leaks the analysis marked as not needed now.

## Global Constraints

- Rust 1.97, edition 2024; no new crates (workspace dependencies only).
- `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings` clean; no `unwrap()` outside tests.
- Every behavior change gets a test written first (TDD); refactors keep existing tests green.
- Docs change in both the English and the `.pt-BR.md` file.
- Heavy commands run with `nice -n 19` and `-j 4`; one build at a time.
- Commits: sentence-style subject like the existing history, body with bullets, English.

### Task 1: MCP privacy guard fails closed

**Files:**
- Modify: `crates/turbid-mcp/src/lib.rs`
- Modify: `crates/turbid-mcp/src/server.rs`

- [ ] Use `resolved.privacy_checked()` where the guard is created and in `privacy()`.
- [ ] `local_ask`: drop local-only grounding hits (a failed `note_privacy` counts as local) unless `allow_summaries`.
- [ ] `VaultSearch`: a failed check counts as local-only, as `vault_tool` does.
- [ ] Tests: repo layer `privacy_routing = false` over user `true` still screens; `local_ask` does not send a local-only hit to the model.

### Task 2: Untrusted repo cannot relax safety settings

**Files:**
- Modify: `crates/turbid-core/src/config.rs`

- [ ] In `load`, when the repo is untrusted and the gate is on, rewrite the repo table before merging: drop `features.command_risk = false`, keep the stricter of the repo and lower-layer `command_risk.action` (Off < Warn < Block), union `privacy.local_only` and `command_risk.extra_tools` with the lower layers, drop `privacy.allow_summaries = true`; list each in `untrusted_ignored`.
- [ ] Tests for each rule, and that a trusted repo can still set them.

### Task 3: command_risk bypasses

**Files:**
- Modify: `crates/turbid-core/src/command_risk.rs`

- [ ] `env -S`/`--split-string`: rate the string as a script.
- [ ] `find`: skip `-H -L -P -D <x> -O<n>` before roots, in `rate_find` and `fed_places`; unfiltered `-delete` is recursive.
- [ ] Unwrap `pkexec` (root), `setpriv`, `taskset`, `chrt`, `nsenter`, `firejail`, `bwrap`, `fakeroot`, `prlimit`.
- [ ] `source`/`.` with a process substitution or download: rate like a shell.
- [ ] A program word with brace expansion (`{`+`,`) is unresolved → Destructive.
- [ ] `git -c`/`--config-env` with code-running keys, `config` writing them, `--upload-pack`/`--receive-pack`/`-u`: Destructive.
- [ ] `mv` with a source outside the workspace: at least Caution.
- [ ] Table test with every example from the analysis.

### Task 4: Incidents: redaction and concurrent counts

**Files:**
- Modify: `crates/turbid-daemon/src/infer.rs`
- Modify: `crates/turbid-core/src/incident.rs`
- Modify: `crates/turbid-daemon/src/state.rs`
- Modify: `crates/turbid-daemon/src/proxy.rs`

- [ ] `infer.rs`: store the error body redacted the way the proxy does, never raw.
- [ ] `IncidentLog`: serialize `record_traced` with a mutex; take the fixture as a closure called only for a new incident; update callers.
- [ ] Tests: N concurrent records of one signature count N; an error body with prompt text is not stored verbatim.

**Depends:** T6

### Task 5: Agent tool read limits and secret names

**Files:**
- Modify: `crates/turbid-agents/src/tools.rs`

- [ ] `read`/`grep`: refuse non-regular files, read through `take(cap)`, set `max_filesize` in `walk()`.
- [ ] `is_secret`: add `id_ecdsa`, `id_dsa`, `.netrc`, `.npmrc`, `.pypirc`, `.pgpass`, `*.p12`, `*.pfx`, `*.kdbx`, `*.tfstate`, anything under `.ssh/`.
- [ ] Tests: FIFO refused without blocking, big file capped, new secret names hidden.

### Task 6: Privacy scan: coverage and cost

**Files:**
- Modify: `crates/turbid-daemon/src/proxy.rs`
- Modify: `crates/turbid-core/src/privacy.rs`

- [ ] `body_text`: include `tool_use.input` and `thinking`.
- [ ] `FingerprintStore::contains`: skip when the store is empty; batched `IN (...)` lookups in chunks.
- [ ] `is_private`: run in `spawn_blocking`.
- [ ] Tests: a fingerprinted secret in a `tool_use.input` is detected; contains() results unchanged on existing tests.

### Task 7: Backend streaming timeout and SSE parser

**Files:**
- Modify: `crates/turbid-backends/src/backend.rs`
- Modify: `crates/turbid-backends/src/sse.rs`

- [ ] Client: keep `connect_timeout`, replace total `.timeout` with `read_timeout(120 s)`.
- [ ] `SseParser::push`: read offset with one compaction per push; cap the buffered partial line.
- [ ] Tests: a slow stream longer than the idle timeout but with steady chunks completes (shortened timeouts via a test constructor); a stalled stream errors; many-line chunk parses; oversize line errors.

### Task 8: Proxy: end the response before bookkeeping, notice hang-ups, fewer copies

**Files:**
- Modify: `crates/turbid-daemon/src/proxy.rs`

- [ ] Close the sink right after the last frame, then run plugins, capture, trace.
- [ ] Non-streaming: watch the client and drop the job when it hangs up.
- [ ] Parse only `message_start`, `message_delta`, `error` SSE events unless capture is on.
- [ ] Avoid body clones that nothing mutates.
- [ ] Existing proxy tests stay green; a test that the response ends before a slow `stream_end` plugin returns.

**Depends:** T4, T6

### Task 9: Daemon client timeouts and chat teardown

**Files:**
- Modify: `crates/turbid-core/src/client.rs`
- Modify: `crates/turbid-tui/src/lib.rs`
- Modify: `crates/turbid-chat/src/run.rs`

- [ ] Timeout on every `call`, and on the TUI's own `rpc()`; a clear error naming the socket.
- [ ] Chat: run the loop in an inner function; restore the terminal first, then shut the engine and finish guards on every exit, errors included.
- [ ] Test: a socket that accepts but never answers makes `status()` fail within the timeout.

### Task 10: Per-launch settings, supervision across relaunches, --claude-ui signals

**Files:**
- Modify: `crates/turbid-cli/src/run.rs`

- [ ] Settings and mcp files named per launch, removed in `RunGuard::finish`.
- [ ] One supervisor per run/chat session, fed the current token on each relaunch.
- [ ] `--claude-ui`: on SIGHUP/SIGTERM forward to claude, wait, then `finish`.
- [ ] Tests: two prepares write different files holding their own tokens; finish removes them.

**Depends:** T9

### Task 11: Engine journal and process group

**Files:**
- Modify: `crates/turbid-engine/src/journal.rs`
- Modify: `crates/turbid-engine/src/driver.rs`

- [ ] `busy_timeout(5 s)`; prune acked/dropped rows older than 14 days on open.
- [ ] Log failed acks; spawn claude with `process_group(0)`.
- [ ] Tests: prune keeps fresh and unacked rows; two connections writing concurrently both succeed.

### Task 12: Chat: wide-char copy, help text, claude version notice

**Files:**
- Modify: `crates/turbid-chat/src/view.rs`
- Modify: `crates/turbid-chat/src/state.rs`

- [ ] Capture skips the hidden cells after a wide glyph.
- [ ] HELP lists `/exit` and `/quit`.
- [ ] A notice on attach when the claude version is outside the tested range.
- [ ] Tests for each.

**Depends:** T9

### Task 13: CI hardening and local CI script

**Files:**
- Modify: `.github/workflows/ci.yml`
- Create: `scripts/ci-local.sh`

- [ ] `--locked`; `concurrency` with cancel-in-progress for PRs; `timeout-minutes` on every job.
- [ ] The shared checkout stays copied per job: a local composite action cannot run before the
  checkout it would perform, and YAML anchors cannot be validated locally.
- [ ] `scripts/ci-local.sh`: check, bench, chat-gates, deny in sequence under `nice -n 19` with a job limit.

### Task 14: Docs drift

**Files:**
- Modify: `README.md`
- Modify: `README.pt-BR.md`
- Modify: `docs/configuration.md`
- Modify: `docs/configuration.pt-BR.md`
- Modify: `docs/specs/2026-12-10-turbid-architecture.md`
- Modify: `docs/validation/chat-c4.md`
- Modify: `docs/validation/chat-c4.pt-BR.md`

- [ ] `self_update` and `self_repair = "scheduled"` marked reserved/no effect; ADR-022 deferred.
- [ ] README milestones and feature list; spec crate/command/tool names; chat-c4 superseded note.
- [ ] Document the new untrusted-repo rules (T2) and `scripts/ci-local.sh`.

**Depends:** T2, T13

### Task 15: Split proxy.rs and chat state.rs

**Files:**
- Modify: `crates/turbid-daemon/src/proxy.rs`
- Modify: `crates/turbid-chat/src/state.rs`

- [ ] Move `proxy.rs` into `proxy/` modules (parse, local, claude, usage, assemble, trace); chat `state.rs` route and engine parts into submodules. No behavior change.

**Depends:** T4, T6, T8, T12
