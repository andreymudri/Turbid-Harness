# npm release and `turbid update` — implementation plan

Design: `docs/specs/2026-12-15-npm-release-design.md`.

## Statement

"vamos implementar um release via npm e um comando de update" — Turbid is released through npm
(a prebuilt Linux binary, published by CI when a version without a tag reaches `main`), and a
`turbid update` command updates an npm install to the latest version.

## Acceptance

- Merging a version without a pre-release suffix and without a `v<version>` tag to `main` builds a
  static linux-x64 binary, publishes `@andreymudri/turbid` to npm with provenance (trusted
  publishing, no token), then creates the tag and a GitHub Release with the binary attached.
- A `-dev` version or an already tagged version publishes nothing; a re-run after a partial
  release finishes it without publishing different bytes.
- `npm i -g @andreymudri/turbid` installs a `turbid` command that runs the native binary directly.
- `turbid update --check` reports current and latest versions; `turbid update` installs the latest
  with npm, confirms the binary changed, and stops the daemon only when it has no requests in
  flight (otherwise says how to restart it).
- On a binary not installed by npm, `turbid update` changes nothing, exits 1 and explains how to
  switch to npm or rebuild.
- README and usage docs (EN and pt-BR) explain installing with npm, `turbid update` and the
  one-time bootstrap.

## Destination

`@andreymudri/turbid` can be installed from npm on Linux x64 and kept current with `turbid update`.
Releases come from merges to `main`, with no human step after the one-time bootstrap.

## Out of Scope

- macOS and Windows builds — the user chose Linux first; they reopen when one is the next platform.
- `self_update = "notify"`/`"auto"` checks on `turbid run` — the user chose a manual `turbid update`.
- Sigstore-signed binaries, SBOM, AUR — npm provenance covers this channel; ADR-022 keeps them deferred.
- The bootstrap publish of the placeholder `0.0.0` and the `npm trust` registration — they need
  Andrey's passkey in a real terminal; the plan documents them, it cannot run them.
- Bumping the version to `0.1.0` — a separate PR after the bootstrap, so the publisher registration
  does not expire unused.

## Global Constraints

- Rust 2024, toolchain 1.97; no new crates; `unsafe_code = forbid`; clippy `unwrap_used = deny`
  outside tests.
- Every cargo command in CI uses `--locked`; jobs have `timeout-minutes`.
- Package name `@andreymudri/turbid`; target `x86_64-unknown-linux-musl`; binary `bin/turbid`.
- Docs in EN and pt-BR stay in sync.
- One commit per task, message ending with the Co-Authored-By trailer.
- Local runs: `nice -n 19`, `-j 4`; unix-socket tests run outside the sandbox.

### Task 1: daemon status reports requests in flight

**Files:**
- Modify: `crates/turbid-core/src/protocol.rs`
- Modify: `crates/turbid-daemon/src/state.rs`
- Modify: `crates/turbid-core/src/client.rs`
- Modify: `crates/turbid-tui/src/app.rs`
- Modify: `crates/turbid-tui/tests/snapshots.rs`
- Test: `crates/turbid-daemon/tests/daemon.rs`

- [ ] Add `#[serde(default)] pub inflight: u32` to `StatusReport` (doc: requests the daemon is
  serving now, proxied or shadow).
- [ ] Fill it in `Shared::status()` from `self.inflight`.
- [ ] Add `inflight: 0` to the struct literals in `client.rs` (test), `turbid-tui/src/app.rs` and
  `turbid-tui/tests/snapshots.rs`.
- [ ] Test: a fresh daemon reports `inflight == 0`.

### Task 2: `turbid update [--check]`

**Files:**
- Create: `crates/turbid-cli/src/update.rs`
- Modify: `crates/turbid-cli/src/main.rs`
- Test: `crates/turbid-cli/tests/cli.rs`

**Depends:** T1

- [ ] `update.rs`: `PACKAGE = "@andreymudri/turbid"`; `npm_owned(path) -> bool` (the canonical
  path contains `/node_modules/@andreymudri/turbid/`); `newer(latest, current) -> bool`
  (major.minor.patch numerically, a pre-release sorts below its release, unparsable → false);
  `latest()` runs `npm view <PACKAGE> version` with a 30 s limit and reports npm's stderr on failure.
- [ ] `run(check)`:
  - print `current -> latest`;
  - if the version is up to date, say so and exit 0; `--check` stops here;
  - if the binary is not npm-owned, refuse (exit 1) and name where the binary is, plus both
    ways out (npm install and removing the old binary from `PATH`, or rebuilding from source);
  - otherwise `npm install -g <PACKAGE>@<latest>` with inherited stdio, never sudo;
  - verify: `current_exe() --version` must print the new version;
  - daemon: not running → nothing; `inflight == 0` → shutdown and say so; else print
    `turbid daemon stop` advice.
- [ ] `TURBID_UPDATE_EXE` env var overrides `current_exe()` for the npm-owned check and the
  verify step (tests only, documented as such in a comment).
- [ ] Wire `Command::Update { #[arg(long)] check: bool }` into `main.rs`, with a clap parse test.
- [ ] Unit tests in `update.rs`: `newer` cases (`0.1.1>0.1.0`, `1.0.0>0.9.9`, `0.1.0>0.1.0-dev`,
  equal false, garbage false), and `npm_owned` both ways.
- [ ] CLI tests with a fake `npm` script first on `PATH`:
  - up to date (exit 0);
  - `--check` with a newer version (exit 0, prints both versions, does not install);
  - not npm-owned (exit 1, the message names `npm i -g @andreymudri/turbid`);
  - npm missing (exit 1);
  - npm-owned with a failing install (exit 1);
  - npm-owned with a working install: the fake npm logs its args and replaces the fake exe;
    expect exit 0 and the log to show `install -g @andreymudri/turbid@<v>`.

### Task 3: npm package template and pack script

**Files:**
- Create: `npm/package.json`
- Create: `scripts/npm-pack.sh`

- [ ] `npm/package.json`:
  - name, version `0.0.0` (replaced at pack time), description;
  - `bin: {"turbid": "bin/turbid"}`, `os: ["linux"]`, `cpu: ["x64"]`;
  - `files: ["bin/turbid", "README.md", "LICENSE"]`;
  - `repository: {type: git, url: "git+https://github.com/andreymudri/Turbid-Harness.git"}`;
  - `license: MIT`, `publishConfig: {access: public, provenance: true}`, `engines: {node: ">=18"}`.
- [ ] `scripts/npm-pack.sh <binary> <out-dir>`:
  - read the workspace version from `Cargo.toml`;
  - stage `npm/package.json` (version set with `node -e`), the binary as `bin/turbid`
    (mode 755), `README.md` and `LICENSE` in a temp dir;
  - run `npm pack --pack-destination <out-dir>` and print the tarball path.
- [ ] Verify locally: pack a debug build, and `tar -tvf` shows `package/bin/turbid` as
  executable with the right version in `package/package.json`.

### Task 4: release workflow

**Files:**
- Create: `.github/workflows/release.yml`

**Depends:** T3

- [ ] Triggers: `push` to `main`, and `workflow_dispatch`. `concurrency: {group: release,
  cancel-in-progress: false}`. Top-level `permissions: {contents: read}`.
- [ ] `plan`: read the version, then set `release=false` if it contains `-` or
  `git ls-remote --tags origin v<version>` finds it. Outputs: `version`, `release`.
- [ ] `build` (if release; `contents: read`, timeout 40):
  - checkout, toolchain 1.97 with the musl target, `apt-get install musl-tools`;
  - `cargo build --locked --release --target x86_64-unknown-linux-musl -p turbid-cli`;
  - check that `--version` equals `turbid <version>` and that `file` says statically linked;
  - `scripts/npm-pack.sh`, then `tar czf turbid-<v>-linux-x64.tar.gz` and `sha256sum`;
  - `upload-artifact`.
- [ ] `publish` (needs build; `permissions: {id-token: write}` only; timeout 15; no checkout):
  - `setup-node` 22, `npm install -g npm@^11.5.1`, `download-artifact`;
  - compute the tarball's sha512 integrity;
  - if `npm view @andreymudri/turbid@<v> dist.integrity` exists, skip when it is equal and
    fail when it differs; otherwise `npm publish <tgz> --access public`.
- [ ] `release` (needs publish; `contents: write`; timeout 10):
  - `download-artifact`;
  - if `gh release view v<v>` exists, upload any missing assets with `--clobber`;
  - otherwise `gh release create v<v> --target "$GITHUB_SHA" --title v<v> --notes ...` with the
    tarball and checksum.
- [ ] Verify locally: the YAML parses (`python3 -c 'import yaml…'` or `node`), and every job has
  `timeout-minutes`.

### Task 5: docs

**Files:**
- Modify: `README.md`
- Modify: `README.pt-BR.md`
- Modify: `docs/usage.md`
- Modify: `docs/usage.pt-BR.md`
- Modify: `docs/configuration.md`
- Modify: `docs/configuration.pt-BR.md`
- Modify: `docs/specs/2026-12-10-turbid-architecture.md`

**Depends:** T2, T4

- [ ] READMEs:
  - Quick start installs with `npm i -g @andreymudri/turbid` (Linux x64), from source as the
    alternative;
  - Development section: how releases work (bump the version in a PR) and the one-time
    bootstrap (placeholder `0.0.0` from a real terminal, `npm trust github …`, then the bump
    within two days).
- [ ] usage docs: a `turbid update` section (`--check`, npm installs only, daemon behaviour, no sudo).
- [ ] configuration docs: the `self_update` row stays reserved and points at `turbid update`.
- [ ] Architecture spec: add `turbid update` to the CLI table. ADR-022 status becomes "partly
  accepted: npm releases with provenance and `turbid update`; signing, SBOM and AUR deferred".
  The deferred row is updated to match.
