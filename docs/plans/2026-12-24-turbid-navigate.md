# Turbid Navigate — implementation plan

Spec: `docs/specs/2026-12-24-turbid-navigate-design.md`. Executed inline, in order.

## Statement

"vamos criar o turbid navigate, uma forma de navegar como o claude in chrome. é obrigatorio ser
mais token efficient." Then, in the interview: our own extension in the user's Chrome; Claude and
a local model can both drive; 50% fewer tokens with the same success; general browsing first;
Turbid's tab group plus tabs handed over; approval per new site and per sensitive action; manual
install through turbid; Claude first, local model second.

## Acceptance

- Claude can open, read, search, click and fill forms in the user's Chrome through `browse`
- On the benchmark, `browse` uses at most 50% of Claude in Chrome's tokens and completes no fewer tasks
- Tabs outside the Turbid group that were not handed over can be neither read nor changed
- A new site and a sensitive action each wait for an approval given in the extension
- Password and card fields are neither read nor filled
- With `features.navigate` off, no browser tool is offered
- `local_browse` returns only an answer, and refuses a backend off this machine unless allowed

## Destination

Claude and local models can use the user's browser for far fewer tokens than Claude in Chrome.

## Out of Scope

- Console, network, GIF and upload — the user chose general browsing for the first version.
- Chrome Web Store — the user chose a manual install.
- Firefox — the user asked for Chrome.

## Global Constraints

- Rust toolchain from `rust-toolchain.toml`; `unsafe_code = "forbid"`; no `unwrap` outside tests
- No new Rust or npm dependency; the extension has no build step
- Docs change in English and pt-BR together
- Traces and logs never hold page text, typed text or full URLs
- Commit messages: one English summary line; local commits only, no push

### Task 1: snapshot prototype, measured on real pages

**Files:**
- Create: `assets/navigate-extension/snapshot.js`
- Create: `bench/navigate/cdp.mjs`
- Create: `bench/navigate/probe.mjs`
- Test: `assets/navigate-extension/tests/snapshot.test.mjs`

- [ ] **Step 1:** Write the collector: stable refs, visible names, zones, blocked fields.
- [ ] **Step 2:** Test it in headless Chrome with a temporary profile against inline pages.
- [ ] **Step 3:** Measure outline size and the lines that change by themselves on public pages.
  Go on only when idle changes fit the difference budget; otherwise revise the spec first.

### Task 2: steps, rendering and differences

**Files:**
- Create: `crates/turbid-core/src/navigate.rs`
- Modify: `crates/turbid-core/src/lib.rs`

**Depends:** T1

- [ ] **Step 1:** Test then write the step parser, with errors that name the step.
- [ ] **Step 2:** Test then write the outline, the difference and their budgets; a cut says how much is left.

### Task 3: extension actions, scope and approval

**Files:**
- Create: `assets/navigate-extension/manifest.json`
- Create: `assets/navigate-extension/background.js`
- Create: `assets/navigate-extension/policy.js`
- Create: `assets/navigate-extension/popup.html`
- Create: `assets/navigate-extension/popup.js`
- Create: `assets/navigate-extension/approve.html`
- Create: `assets/navigate-extension/approve.js`
- Test: `assets/navigate-extension/tests/policy.test.mjs`

**Depends:** T1

- [ ] **Step 1:** Test then write the policy: origins, sensitive actions in English and Portuguese, blocked fields.
- [ ] **Step 2:** Write tab scope, approvals that time out as refusals, and debugger input with a hit test.

### Task 4: bridge and daemon

**Files:**
- Create: `crates/turbid-daemon/src/navigate.rs`
- Create: `crates/turbid-cli/src/navigate.rs`
- Modify: `crates/turbid-core/src/protocol.rs`
- Modify: `crates/turbid-core/src/client.rs`
- Modify: `crates/turbid-core/src/config.rs`
- Modify: `crates/turbid-daemon/src/lib.rs`
- Modify: `crates/turbid-daemon/src/server.rs`
- Modify: `crates/turbid-daemon/src/state.rs`
- Modify: `crates/turbid-cli/src/main.rs`
- Test: `crates/turbid-daemon/tests/navigate.rs`

**Depends:** T2, T3

- [ ] **Step 1:** Add `features.navigate` (off), `BrowserAttach` and `Browse`.
- [ ] **Step 2:** Test then write the hub against a fake extension: order, stop at first failure, lost connection reported as "may have run".
- [ ] **Step 3:** Write the native host (first argument `chrome-extension://…`) and `turbid navigate install|uninstall|status`.

### Task 5: the `browse` tool

**Files:**
- Create: `crates/turbid-mcp/src/browse.rs`
- Modify: `crates/turbid-mcp/src/lib.rs`
- Modify: `crates/turbid-mcp/src/server.rs`
- Test: `crates/turbid-mcp/tests/server.rs`

**Depends:** T4

- [ ] **Step 1:** Test then offer `browse` only with the feature on, with images for `shot`, untrusted-content marking and the privacy screen both ways.

### Task 6: end to end and benchmark

**Files:**
- Create: `bench/navigate/fixtures/index.html`
- Create: `bench/navigate/e2e.mjs`
- Create: `bench/navigate/run.mjs`
- Create: `bench/navigate/README.md`

**Depends:** T5

- [ ] **Step 1:** Drive a real Chrome through the whole chain.
- [ ] **Step 2:** Run both sides, publish medians, ranges and failures. The 50% decides whether phase 1 ships.

### Task 7: `local_browse`, packaging and docs

**Files:**
- Modify: `crates/turbid-mcp/src/browse.rs`
- Modify: `crates/turbid-mcp/src/server.rs`
- Modify: `crates/turbid-core/src/config.rs`
- Modify: `npm/package.json`
- Modify: `scripts/npm-pack.sh`
- Create: `docs/navigate.md`
- Create: `docs/navigate.pt-BR.md`
- Modify: `README.md`
- Modify: `README.pt-BR.md`

**Depends:** T6

- [ ] **Step 1:** Test then write `local_browse` over the existing agent loop, refusing remote backends by default.
- [ ] **Step 2:** Ship the extension in the npm package and write both guides, saying what the heuristics can miss.
