# Navigate parity: plan

Spec: [2026-12-25-navigate-parity-design.md](../specs/2026-12-25-navigate-parity-design.md).
One branch, `feat/navigate-full`, one owner, in order.

## Global Constraints

- No new runtime dependencies; `unsafe_code = forbid`; no `unwrap` outside tests
- Docs change in English and pt-BR together
- Commits and PRs carry no credit to an AI
- Traces and logs never hold page text, typed text, scripts, paths or full URLs
- The extension alone decides approvals; the daemon and the model cannot widen them
- Every step that acts keeps the `may have run` rule

## Destination

A task that Claude in Chrome's tools can do can be done with `browse`, for at most half the tokens.

### Task 1: feasibility

**Files:**
- Create: `bench/navigate/feasible.mjs`

- [x] **Step 1:** ask Chrome for each thing the design needs and record the answers in the spec.

### Task 2: grammar and help

**Files:**
- Modify: `crates/turbid-core/src/navigate.rs`
- Modify: `crates/turbid-daemon/src/navigate.rs`
- Modify: `crates/turbid-daemon/tests/navigate.rs`
- Modify: `crates/turbid-mcp/src/browse.rs`

**Depends:** T1

- [x] **Step 1:** parse every new step and the point target, with an error that names the topic to ask `help` for.
- [x] **Step 2:** `help <topic>` answers without a browser.
- [x] **Step 3:** one more line in the tool's description, and its size in a test.
- [x] **Step 4:** `find` falls back to the controls that share most words.

### Task 3: mouse, page, tabs and window

**Files:**
- Modify: `assets/navigate-extension/background.js`
- Modify: `assets/navigate-extension/page.js`
- Modify: `assets/navigate-extension/policy.js`
- Modify: `assets/navigate-extension/tests/policy.test.mjs`
- Modify: `bench/navigate/e2e.mjs`
- Create: `bench/navigate/fixtures/mouse.html`

**Depends:** T2

- [x] **Step 1:** hover, the other clicks, modifiers and drag, all through `click`'s checks.
- [x] **Step 2:** points in the pixels of the last shot, and regions.
- [x] **Step 3:** type, repeated keys, sideways scrolling, scroll to, forward, timed waits.
- [x] **Step 4:** close, window size.

### Task 4: several browsers

**Files:**
- Modify: `crates/turbid-daemon/src/navigate.rs`
- Modify: `crates/turbid-daemon/src/server.rs`
- Modify: `crates/turbid-daemon/tests/navigate.rs`
- Modify: `assets/navigate-extension/popup.html`
- Modify: `assets/navigate-extension/popup.js`

**Depends:** T3

- [x] **Step 1:** more than one attached, each with a name the user sets in the popup.
- [x] **Step 2:** `browsers` and `use`, kept per client; none chosen among several is an error that lists them.

### Task 5: files

**Files:**
- Create: `crates/turbid-mcp/src/browse_files.rs`
- Modify: `crates/turbid-mcp/src/browse.rs`
- Modify: `crates/turbid-mcp/src/server.rs`
- Modify: `crates/turbid-daemon/src/navigate.rs`
- Modify: `assets/navigate-extension/background.js`
- Modify: `assets/navigate-extension/manifest.json`
- Modify: `bench/navigate/e2e.mjs`

**Depends:** T4

- [x] **Step 1:** path checks in turbid-mcp, failing tests first.
- [x] **Step 2:** upload, drop and upload of the last shot, each asked.
- [x] **Step 3:** save shot, pdf and download, in pieces, into the files folder.

### Task 6: development

**Files:**
- Create: `assets/navigate-extension/devtools.js`
- Create: `assets/navigate-extension/tests/devtools.test.mjs`
- Modify: `assets/navigate-extension/background.js`
- Modify: `assets/navigate-extension/approve.js`
- Modify: `crates/turbid-cli/src/navigate.rs`
- Modify: `bench/navigate/e2e.mjs`

**Depends:** T5

- [x] **Step 1:** record console and network, redacted, with filters and limits.
- [x] **Step 2:** developer access, `js` and `response`.

### Task 7: recording

**Files:**
- Create: `assets/navigate-extension/gif.js`
- Create: `assets/navigate-extension/tests/gif.test.mjs`
- Modify: `assets/navigate-extension/background.js`
- Modify: `crates/turbid-cli/src/navigate.rs`

**Depends:** T6

- [ ] **Step 1:** a GIF encoder checked against a decoder in its test.
- [ ] **Step 2:** record start, stop and save, with the clicks marked and secrets masked.

### Task 8: frames of other sites and phone

**Files:**
- Modify: `assets/navigate-extension/background.js`
- Modify: `assets/navigate-extension/snapshot.js`
- Modify: `assets/navigate-extension/page.js`
- Modify: `assets/navigate-extension/tests/snapshot.test.mjs`
- Modify: `bench/navigate/e2e.mjs`

**Depends:** T7

- [ ] **Step 1:** one outline from all approved frames; refs remember their frame.
- [ ] **Step 2:** phone size, touch and user agent, and back.

### Task 9: benchmark, docs and version

**Files:**
- Modify: `bench/navigate/run.mjs`
- Modify: `bench/navigate/README.md`
- Modify: `docs/navigate.md`
- Modify: `docs/navigate.pt-BR.md`
- Modify: `Cargo.toml`

**Depends:** T8

- [ ] **Step 1:** two tasks per new group, 5 runs per side, and the first six against 0.7.0.
- [ ] **Step 2:** the guides, with what stays unprotected under developer access.
- [ ] **Step 3:** 0.8.0, only when both token goals are met.
