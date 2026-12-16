# Improvements round 2 (2026-12-16)

## Statement

"faz tudo": implement every improvement found in the 2026-12-15 search over the code that
landed after the first analysis (chat waves 1–3 and their surroundings), items 1–22 plus the
unconfirmed image-size item:

1. Ctrl+G ignores a failed write of the temp file and can wipe the draft.
2. `/diff` runs one `git show` per file.
3. `/diff` loads the whole HEAD version before checking its size.
4. `/diff` runs git without a timeout.
5. `local_summarize` with `path` only sees the first 400 lines / 64 KB.
6. The daemon `infer` path never checks the prompt against the backend's context and never
   detects truncation; chat `/review` cuts at a fixed 200 KB; MCP `text`/`diff` are unbounded.
7. `/diff` and `/review` miss untracked files.
8. `--worktree` from inside a Turbid worktree nests worktrees.
9. Local-only content may leave the machine: `:cloud` Ollama models, `anthropic`-kind backends
   and non-loopback backend URLs are treated as local.
10. Engine (and `turbid improve`) stream readers stop on invalid UTF-8 and leave the pipe
    undrained, which can block Claude Code.
11. `!command` buffers all output in memory before capping it.
12. `command_risk` rates unknown commands safe: docker/podman, kubectl/helm, terraform, gh,
    aws/gcloud, systemctl and database clients with DROP/TRUNCATE/FLUSHALL pass unrated.
13. The release workflow publishes without waiting for CI on main.
14. `/stats` undercounts Claude tokens: sessions over 32 MB, subagent transcripts, and sessions
    beyond the 50 newest are left out.
15. `/resume` shows an empty history for sessions over 32 MB.
16. The local agent loop has no context budget; an answer cut at `max_tokens` returns as Done.
17. `/rewind` reports success without reading Claude Code's reply.
18. No release profile (binary unstripped, 36.8 MB on npm); the bench measures a glibc build
    while users get the musl binary.
19. Release actions are pinned by mutable tags, including the job with `id-token: write`.
20. Ctrl+S overwrites an earlier stash; Ctrl+G applies edits after the editor exits non-zero.
21. The `@` file list never refreshes; `ctrl+m`/`ctrl+i`/`ctrl+[` key bindings are accepted
    but never fire; an agent pointing at a disabled backend passes `config check`.
22. `daemon.log` is never rotated; `DayTotals` holds the trace lock across up to 400 queries.
- To confirm: the clipboard image cap is 5 MB of raw bytes; if the API limit applies to the
  base64 size, images between 3.75 and 5 MB pass the chat and fail at the API.

## Acceptance

- Every item 1–22 is fixed with a test for each behavior change, or explicitly reported as not
  done with a reason.
- The image-size item is checked against the Claude API documentation and fixed if the limit is
  on the encoded size.
- Local-only content is never sent to an `anthropic`-kind backend, an Ollama cloud model, or a
  non-loopback backend not marked `trusted_remote = true` (router, MCP tools, agents).
- fmt, clippy `-D warnings` and the workspace tests pass; `scripts/ci-local.sh` is green before
  any push.
- User-facing docs change in EN and pt-BR together.

## Destination

All findings of the 2026-12-15 round-2 search are fixed on one branch, tested, with docs in sync,
ready for a PR.

## Out of Scope

- A faster allocator for the musl build (mimalloc/jemalloc) — it is a new crate, which the "no new
  crates" rule leaves to the user; the bench now measures musl so the cost is visible.
- The daemon's `tasks` abort-handle list — deferred on 2026-12-15 with a reason, not part of this
  round's findings.
- Bumping the version or publishing a release — not asked; the release gate change is tested by
  the next real release.

## Global Constraints

- Rust 1.97, edition 2024; no new crates (workspace dependencies only).
- No `unwrap()`/`expect()` outside tests.
- `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings` clean.
- Every behavior change gets a failing test first (TDD); refactors keep tests green.
- Builds and tests run with `nice -n 19` and `-j 4`, one heavy job at a time.
- Docs: EN and pt-BR change together.
- Commit messages: English, one summary line plus body; end with the Co-Authored-By line.

### Task 1: core — backends that leave the machine, privacy routing

**Files:**
- Modify: `crates/turbid-core/src/config.rs`
- Modify: `crates/turbid-core/src/router.rs`
- Modify: `crates/turbid-backends/src/ollama.rs`
- Modify: `docs/configuration.md`
- Modify: `docs/configuration.pt-BR.md`
- Modify: `docs/local-only.md`
- Modify: `docs/local-only.pt-BR.md`

- [ ] **Step 1:** Move `is_cloud(model)` from `turbid-backends/src/ollama.rs` to `turbid-core::config` (keep `turbid_backends::ollama::is_cloud` as a `pub use` so callers keep compiling).
- [ ] **Step 2:** Add `trusted_remote: bool` (`#[serde(default)]`, doc: "a backend on another host you control; local-only content may go to it") to `BackendConfig`, and `impl BackendConfig { pub fn leaves_machine(&self) -> Option<&'static str> }`: `Some("an Anthropic upstream")` for `kind = anthropic`; `Some("an Ollama cloud model")` for `kind = ollama` with `is_cloud(model)`; `Some("a backend on another host")` when the URL host is not loopback (`localhost`, `127.0.0.0/8`, `::1`, or a `unix:` URL) and `trusted_remote` is false; else `None`. Tests for each case, including `http://[::1]:1`, `http://localhost:1`, `http://192.168.0.5:11434` with and without `trusted_remote`.
- [ ] **Step 3:** Router step 7: when the request is private, also drop `Local` targets whose backend `leaves_machine()` is `Some` (skipped note `"{t} skipped: {reason}; local-only content stays on this machine"`). Test: private request with an `:cloud` target only → `PrivacyBlocked`; with a cloud and a loopback target → loopback kept.
- [ ] **Step 4:** Docs: `trusted_remote` row in the backends table; local-only page says which backends never receive local-only content.

### Task 2: privacy for remote backends in MCP tools, agents, run --local and doctor

**Files:**
- Modify: `crates/turbid-mcp/src/server.rs`
- Modify: `crates/turbid-agents/src/tools.rs`
- Modify: `crates/turbid-agents/src/lib.rs`
- Modify: `crates/turbid-cli/src/run.rs`
- Modify: `crates/turbid-cli/src/doctor.rs`
- Modify: `crates/turbid-daemon/src/routing.rs`

**Depends:** T1

- [ ] **Step 1:** `Sandbox::with_remote_backend(reason: Option<String>)`: when set, `read` and `grep` refuse local-only paths with `"{path} is local-only and the model runs on {reason}; it is not read"` (grep skips such files and says how many). Tests.
- [ ] **Step 2:** MCP: agents get the sandbox built with the backend's `leaves_machine()`; `local_summarize`/`local_ask` with local-only sources and a backend that leaves the machine return `withheld(...)` even when `allow_summaries` is on. Tests with a config whose backend is `:cloud`.
- [ ] **Step 3:** `turbid run --local <backend>`: print one line `turbid: <backend> runs on <reason>; what you send leaves this machine` when `leaves_machine()` is `Some`. Test.
- [ ] **Step 4:** `doctor`: a warning per enabled backend that leaves the machine. Test.
- [ ] **Step 5:** A local-only run (`routing.rs` `decide` with `local_only`) whose backend leaves the machine returns `RouteError::PrivacyBlocked` for a private request (other requests still go there: the user chose that backend). Test.
- [ ] **Step 6:** MCP `VaultSearch` (local agents' `vault_search`): when the agent's backend leaves the machine, hits on local-only notes are dropped from the output and counted in a note `({n} local-only notes left out: the model runs on {reason})`. Test.

### Task 3: daemon infer — context check and truncation flag

**Files:**
- Modify: `crates/turbid-core/src/protocol.rs`
- Modify: `crates/turbid-daemon/src/infer.rs`
- Modify: `crates/turbid-daemon/src/proxy/parse.rs`

- [ ] **Step 1:** `InferResponse` gains `#[serde(default)] pub truncated: bool` (doc: the backend likely cut the prompt to its served context).
- [ ] **Step 2:** In `infer`, before scheduling: `est = estimate_tokens(&req.body)` (make it `pub(crate)`); `limit = effective_limit(configured, served.last_known)` with `features.served_context`; when `est > limit`, return `BadRequest` "prompt is about {est} tokens, more than the {limit}-token context of {name}; send less". Test with an injected backend and `context = 1000`.
- [ ] **Step 3:** After an `Ok` answer with `prompt_tokens > 0` and `truncation_suspected(...)`: set `truncated = true`, invalidate the served cache, record the `context_truncated` incident (reuse the proxy's numbers-only fixture shape). Test with a fake backend that reports `input_tokens` far below the estimate.

### Task 4: callers fit their input to the context; summarize reads the whole file

**Files:**
- Modify: `crates/turbid-chat/src/local.rs`
- Modify: `crates/turbid-chat/src/run.rs`
- Modify: `crates/turbid-cli/src/chat.rs`
- Modify: `crates/turbid-mcp/src/server.rs`
- Modify: `crates/turbid-agents/src/tools.rs`
- Modify: `crates/turbid-core/src/client.rs`
- Modify: `docs/chat.md`
- Modify: `docs/chat.pt-BR.md`

**Depends:** T2, T3

- [ ] **Step 1:** `turbid_chat::local::budget_chars(context: Option<u32>) -> usize`: `None` → 200 KB; `Some(c)` → `(c - 3072).max(1024) * 4 * 9 / 10`. `review_prompt`, `recap`/`btw`/`handoff` context use it (recap drops oldest blocks until it fits). Chat options gain `local_context` from `backends.<chat_backend>.context`. Docs: the `/review` size note says it follows the local model's context. Tests.
- [ ] **Step 2:** `ask` appends `"\n\n(The local model's context may have cut this prompt; the answer may miss part of it.)"` when `resp.truncated`. Test.
- [ ] **Step 3:** `Sandbox::read_whole(path, max_bytes)`: same root/regular-file/privacy checks as `read`, returns the file when ≤ `max_bytes`, else the first third and the last two thirds of the budget joined by `[… {n} bytes omitted …]`. `local_summarize` with `path` uses it with `budget_chars(context of the summarize backend)`; `text` and `local_review`'s `diff` are cut the same way with a note. Tests: a 2,000-line file whose last line is summarized input; a file bigger than the budget keeps its tail.
- [ ] **Step 4:** MCP `complete` and agent answers add the same truncation note when `truncated` is set.

### Task 5: agent loop context budget and cut answers

**Files:**
- Modify: `crates/turbid-agents/src/lib.rs`
- Modify: `crates/turbid-mcp/src/server.rs`

**Depends:** T4

- [ ] **Step 1:** `AgentSpec` gains `context: Option<u32>` (MCP fills it from the backend config). Before each step, when `chars(messages)/4` exceeds 75% of `context - MAX_TOKENS`, replace the content of the oldest `tool_result` blocks (never the task message, never the latest results) with `"[elided to fit the context: {n} bytes; call the tool again if you need it]"` until it fits. Test with a fake inference that records the request sizes.
- [ ] **Step 2:** A final answer with `stop_reason = "max_tokens"` and non-empty text gets `"\n\n[answer cut: the model hit its token limit]"`. Test.

### Task 6: stream readers survive invalid UTF-8

**Files:**
- Modify: `crates/turbid-engine/src/driver.rs`
- Modify: `crates/turbid-cli/src/improve.rs`

- [ ] **Step 1:** A helper `async fn next_line_lossy(r: &mut (impl AsyncBufRead + Unpin), buf: &mut Vec<u8>) -> Option<String>` using `read_until(b'\n')`, trimming `\r\n`, `String::from_utf8_lossy`; `None` only at EOF or an I/O error. Use it for the engine's stdout and stderr readers and `improve.rs`'s stdout reader. Test: a reader with `b"ok\n\xff\xfe bad\nafter\n"` yields three lines, the middle one with replacement characters.

### Task 7: bounded `!command` output

**Files:**
- Modify: `crates/turbid-chat/src/run.rs`
- Modify: `crates/turbid-chat/src/parity.rs`

- [ ] **Step 1:** `run_shell` reads stdout and stderr concurrently into buffers capped at `SHELL_MAX` each, draining (and discarding) the rest so the command is never blocked or killed for its output size; a cut buffer ends with `\n… output cut at 30 KB`. Test: `yes | head -c 50000000` finishes, returns ≤ 2 × `SHELL_MAX` + note bytes.

### Task 8: /diff and /review — untracked files, batched git, size check, timeout

**Files:**
- Modify: `crates/turbid-chat/src/panels.rs`
- Modify: `crates/turbid-chat/src/local.rs`
- Modify: `docs/chat.md`
- Modify: `docs/chat.pt-BR.md`

**Depends:** T4

- [ ] **Step 1:** `fn git_run(cwd, args, stdin: Option<&[u8]>, timeout: Duration) -> Result<Output, String>`: spawn, feed stdin from a thread, read stdout/stderr in threads, poll `try_wait` every 10 ms, kill at the deadline with `"git {args} took longer than {n} s"`. Timeout 10 s. `git_run` wraps a generic `run_with_timeout(cmd, …)`; test that one with `sh -c 'sleep 5'` and a 200 ms timeout.
- [ ] **Step 2:** `load_diff`: old contents via one `git cat-file --batch-check` (sizes) and one `git cat-file --batch` (only objects ≤ `MAX_READ`); larger ones get the `too large to show` note without being read. Test: a 3 MB committed file changed → note, and the process count is not per file (assert through behavior: 50 changed files load).
- [ ] **Step 3:** Untracked files (`git ls-files --others --exclude-standard -z`) appear in `/diff` as added files (old empty), within `MAX_FILES`. `git_diff` for `/review` appends a `--no-index /dev/null <file>` diff per untracked file (exit code 1 is success there), up to the prompt budget. Docs: drop "Untracked files are not listed". Tests.

### Task 9: worktree from inside a worktree

**Files:**
- Modify: `crates/turbid-cli/src/worktree.rs`

- [ ] **Step 1:** `plan` takes the main checkout's top: `git rev-parse --path-format=absolute --git-common-dir`; when its file name is `.git`, use its parent, else fall back to `--show-toplevel`. Test: create a worktree, call `plan` from inside it → path under the main repo's `.turbid/worktrees`.

### Task 10: Ctrl+G safety

**Files:**
- Modify: `crates/turbid-chat/src/run.rs`

- [ ] **Step 1:** The input file goes in `$XDG_RUNTIME_DIR` when set and a directory, else `temp_dir()`. A failed write removes the file and shows `Ctrl+G: could not write the draft ({e}); the input is unchanged` without opening the editor. An editor that exits non-zero leaves the input unchanged with `Ctrl+G: the editor exited with an error; the input is unchanged`. Extract the decision into a pure `fn edited_input(write: io::Result<()>, editor: Result<bool,String>, read: io::Result<String>) -> Msg` and test all branches.

### Task 11: stash stack, @ refresh, key aliases, agent backend check

**Files:**
- Modify: `crates/turbid-chat/src/input.rs`
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-core/src/chat_keys.rs`
- Modify: `crates/turbid-core/src/config.rs`
- Modify: `docs/configuration.md`
- Modify: `docs/configuration.pt-BR.md`
- Modify: `docs/chat.md`
- Modify: `docs/chat.pt-BR.md`

**Depends:** T1

- [ ] **Step 1:** `stashed: Vec<String>`: `stash` pushes, `unstash` pops the latest. Test: two stashes come back in reverse order.
- [ ] **Step 2:** `s.files` is reset to `None` when a turn ends, so the next `@` reloads the list. Test.
- [ ] **Step 3:** `ctrl+m`, `ctrl+i`, `ctrl+[` and `ctrl+h` are fixed keys (they arrive as Enter, Tab, Esc and Backspace); docs list them. Test.
- [ ] **Step 4:** `config check`: `agents.<name>.backend` naming a disabled backend is a problem (`"agents.{name}.backend: backend \"{b}\" is disabled"`). Test.

### Task 12: /rewind reads the reply

**Files:**
- Modify: `crates/turbid-chat/src/state.rs`
- Modify: `crates/turbid-chat/src/run.rs`

- [ ] **Step 1:** New `Effect::Rewind { user_message_id }` handled by sending the control request and awaiting its reply off the loop, then `Msg::Rewound(Result<(), String>)`; the notice "Files rewound…" is shown only on `Ok`, an error shows `Rewind failed: {e}`. Tests in state for both messages and that the old optimistic notice is gone.

### Task 13: /stats and /resume on big sessions and subagents

**Files:**
- Modify: `crates/turbid-chat/src/panels.rs`
- Modify: `crates/turbid-chat/src/sessions.rs`

- [ ] **Step 1:** `claude_usage` enumerates every `*.jsonl` in the folder modified since the first day (no 50 cap, no size cap), plus `<id>/subagents/*.jsonl` attributed to `<id>`, reading line by line (`BufReader::read_until`). A session counts only when the journal never saw it local and no line carries `"provider":"customEndpoint"` (sums are kept per file and dropped when that line appears). Tests: subagent tokens counted; a 33 MB session counted; a customEndpoint session not counted.
- [ ] **Step 2:** `history` on a file over `MAX_SCAN` reads its last `MAX_SCAN` bytes (seek, skip the first partial line). Test with a small `max_scan` parameter (`history_capped`).

### Task 14: command_risk for infrastructure CLIs

**Files:**
- Modify: `crates/turbid-core/src/command_risk.rs`

- [ ] **Step 1:** Ratings, each with a table-driven test row (and a safe look-alike):
  - `docker`/`podman`: `rm`, `rmi`, `system prune`, `volume rm|prune`, `container prune`, `image prune`, `network rm|prune`, `compose down -v` → Destructive; `run`, `stop`, `kill`, `compose down` → Caution.
  - `kubectl`: `delete` → Destructive; `apply`, `replace`, `patch`, `scale`, `drain`, `rollout restart` → Caution. `helm`: `uninstall`, `delete` → Destructive; `install`, `upgrade`, `rollback` → Caution.
  - `terraform`/`tofu`: `destroy`, `apply -destroy` → Destructive; `apply`, `import`, `state rm|mv` → Caution.
  - `gh`: `repo delete`, `release delete`, `api` with `-X DELETE`/`--method DELETE` → Destructive; `pr merge`, `release create`, `repo edit` → Caution.
  - `aws`: `s3 rm|rb`, any subcommand starting `delete-`/`terminate-` → Destructive. `gcloud`: any `delete` word → Destructive.
  - `systemctl`: `poweroff`, `reboot`, `halt` → Destructive; `stop`, `disable`, `mask`, `kill`, `restart` → Caution. `reboot`/`shutdown`/`poweroff` alone → Destructive.
  - `psql`, `mysql`, `mariadb`, `sqlite3`, `mongosh`, `redis-cli`: an argument containing (case-insensitive) `drop `, `truncate `, `delete from`, `flushall`, `flushdb`, `dropDatabase` → Destructive.

### Task 15: daemon log rotation and DayTotals in one query

**Files:**
- Modify: `crates/turbid-cli/src/run.rs`
- Modify: `crates/turbid-core/src/trace.rs`
- Modify: `crates/turbid-daemon/src/server.rs`
- Modify: `docs/usage.md`
- Modify: `docs/usage.pt-BR.md`

- [ ] **Step 1:** `spawn_daemon`: when `daemon.log` is over 10 MB, rename it to `daemon.log.1` (replacing an older one) before opening. Test via an extracted `rotate_log(path, max)`.
- [ ] **Step 2:** `TraceStore::totals_for(starts, end) -> Vec<Totals>`: one query over `ts_ms >= starts[0] AND ts_ms < end` grouped by the interval index (a `CASE` built from the bounds), zero-filled. `DayTotals` uses it under one lock acquisition. Test equal to per-interval `totals_between`.

### Task 16: release profile and a bench on the shipped build

**Files:**
- Modify: `Cargo.toml`
- Modify: `.github/workflows/ci.yml`
- Modify: `scripts/ci-local.sh`
- Modify: `bench/README.md`
- Modify: `bench/README.pt-BR.md`

- [ ] **Step 1:** `[profile.release] strip = true`. Measure the size before/after.
- [ ] **Step 2:** The `bench` job (CI and `ci-local.sh`) builds `--target x86_64-unknown-linux-musl` (installing `musl-tools`) and points the startup metric at that binary; run it locally and report the numbers against the baseline.

### Task 17: release waits for CI; actions pinned

**Files:**
- Modify: `.github/workflows/release.yml`
- Modify: `.github/workflows/ci.yml`

- [ ] **Step 1:** `release.yml` triggers on `workflow_run` of `ci` (types `completed`, branch `main`) plus `workflow_dispatch`; `plan` runs only when `github.event.workflow_run.conclusion == 'success'` (or dispatch) and checks out `github.event.workflow_run.head_sha || github.sha`.
- [ ] **Step 2:** Every `uses:` pinned to a full commit SHA with the tag in a trailing comment, resolved with `gh api`.

### Task 18: clipboard image size

**Files:**
- Modify: `crates/turbid-chat/src/images.rs`

- [ ] **Step 1:** Check the Claude API image limit in its documentation (claude-api skill). If the 5 MB limit is on the base64 data, cap raw bytes at `5 MB * 3 / 4` and say so in the error; test the boundary. If it is on raw bytes, change nothing and report.
