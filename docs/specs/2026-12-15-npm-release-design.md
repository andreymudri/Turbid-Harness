# npm release and `turbid update`

Date: 2026-12-15. Status: approved design.

## Goal

Install Turbid with `npm i -g @andreymudri/turbid` and update it with `turbid update`, without
building from source. A merge to `main` whose version has no tag yet publishes that version.

Success means:

- a version bump PR merged to `main` ends with the version on npm (with provenance), a `v<version>`
  tag and a GitHub Release, and no human step;
- `turbid update` on an npm install moves it to the latest version, and the next `turbid run` uses
  the new binary;
- on a binary that did not come from npm, `turbid update` changes nothing and says why.

## Decisions

| Decision | Choice |
| --- | --- |
| Platforms | linux-x64 only for now; macOS and Windows later |
| Package | `@andreymudri/turbid`, one package holding the binary; `bin` points at the native binary, no Node at run time |
| Linking | Static, `x86_64-unknown-linux-musl` |
| Trigger | Push to `main` (and `workflow_dispatch`) when the `Cargo.toml` version has no `v<version>` tag |
| Versions | A version with a pre-release suffix (`0.1.0-dev`) never publishes |
| Publishing | npm trusted publishing (OIDC), provenance, no token |
| `turbid update` | Checks npm, installs the latest with `npm install -g`, then stops the daemon only when it is idle |
| Not from npm | `turbid update` refuses and explains; it never touches a binary npm does not own |
| No sudo | A permission error from npm is shown as is |

## Package

`npm/package.json` is a template; `scripts/npm-pack.sh <binary> <out-dir>` fills in the version
from the workspace `Cargo.toml`, copies the binary to `bin/turbid`, `README.md` and `LICENSE`, and
runs `npm pack`. The manifest:

- `name: @andreymudri/turbid`, `bin: { "turbid": "bin/turbid" }` (no `./`, which npm rewrites);
- `os: ["linux"]`, `cpu: ["x64"]`, so npm refuses other platforms with a clear message;
- `files: ["bin/turbid", "README.md", "LICENSE"]`;
- `repository.url: git+https://github.com/andreymudri/Turbid-Harness.git`, which must match the
  workflow's repository for trusted publishing;
- `publishConfig: { access: public, provenance: true }`.

When macOS and Windows arrive, this package becomes a wrapper with per-platform packages under
the same name; users keep `npm i -g @andreymudri/turbid`.

## Release workflow

`.github/workflows/release.yml`, one workflow so no tag has to trigger another (a tag created with
`GITHUB_TOKEN` does not). Jobs:

1. **plan** (`contents: read`): reads the version from `Cargo.toml`; outputs `release=false` when
   it has a `-` suffix or when the tag `v<version>` already exists on the remote.
2. **build** (`contents: read`, no `id-token`): installs `musl-tools` and the musl target, builds
   `cargo build --locked --release --target x86_64-unknown-linux-musl -p turbid-cli`, checks
   `turbid --version` prints `turbid <version>`, runs `scripts/npm-pack.sh`, writes
   `turbid-<version>-linux-x64.tar.gz` with its `.sha256`, and uploads all of it as an artifact.
3. **publish** (`id-token: write` only, no checkout, no dependency install): Node >= 22.14 with
   npm >= 11.5.1; downloads the artifact. When npm already has the version, it continues only if
   npm's `dist.integrity` equals the tarball's sha512 (a re-run after a partial release), and
   otherwise fails. Else `npm publish <tarball>`.
4. **release** (`contents: write`): after publish, creates tag `v<version>` and the GitHub Release
   on the full `$GITHUB_SHA` with the binary tarball and checksum attached. Each step checks
   whether it was already done, so "Re-run failed jobs" finishes a stopped release.

Jobs have `timeout-minutes`, and `concurrency: release` with `cancel-in-progress: false`.

## `turbid update [--check]`

1. Current version: `CARGO_PKG_VERSION`.
2. Install source: the canonical `current_exe()` path contains
   `/node_modules/@andreymudri/turbid/`. Otherwise the binary is not npm's. Then `--check` still
   reports the latest version, and a plain `update` refuses (exit 1). It names where the binary
   is and prints both ways out: `npm i -g @andreymudri/turbid` (and remove the old binary from
   `PATH`), or rebuild from source.
3. Latest version: `npm view @andreymudri/turbid version`, with a 30 s limit. Missing `npm`, a
   network error or a non-zero exit is reported with npm's stderr (exit 1).
4. Compare with a small semver comparison (major.minor.patch, then a pre-release sorts lower);
   no new crate. Equal or older: "already up to date" (exit 0).
5. `--check` stops here and prints `current -> latest`.
6. Install: `npm install -g @andreymudri/turbid@<latest>` with inherited stdio. On failure, exit 1
   with npm's message; never `sudo`.
7. Verify: run the same `current_exe()` path with `--version`. It must print the new version,
   or the command says the install did not replace this binary.
8. Daemon: ask its status. If it is not running, nothing to do. With `inflight == 0`, stop it
   (the next `turbid run`, or the systemd socket, starts the new binary). Otherwise leave it running
   and say to run `turbid daemon stop` once the running requests end.

The daemon's status response gains `inflight` (requests in progress).

## Bootstrap (manual, once)

Trusted publishing needs the package to exist, and a publisher registration expires after two
days without a publish. So:

1. The release workflow merges while the version is still `0.1.0-dev`, so it publishes nothing.
2. Andrey publishes a placeholder `0.0.0`, a README-only package with no `bin`, from a real
   terminal (passkey 2FA needs a TTY).
3. `npm trust github @andreymudri/turbid --file release.yml --repo andreymudri/Turbid-Harness --allow-publish`.
4. Within two days, a PR bumps the version to `0.1.0`; its merge publishes it.

## Docs

- README (EN and pt-BR): install with npm first, then from source; `turbid update`.
- `docs/usage.md` (EN and pt-BR): the `update` command.
- `docs/configuration.md`: `self_update` stays reserved, pointing at `turbid update`.
- Architecture spec, ADR-022: partly accepted. npm releases with provenance and `turbid update`
  are in; Sigstore signing of the binary, SBOM and AUR stay deferred.

## Testing

- Unit: version comparison; npm-install detection from a path; the update decision with a fake
  `npm` on `PATH` (up to date, newer, not npm, npm missing, install failing); daemon `inflight` in
  status.
- `scripts/npm-pack.sh` run locally on a debug build: the tarball lists `bin/turbid` as executable,
  and the version is right.
- The workflow YAML is parsed locally. Its first real run is the `0.1.0` release.

## Out of scope

- macOS and Windows builds: they reopen when one of them is the next platform.
- `self_update = "notify"` or `"auto"` (checking on `turbid run`): reopens when manual updates
  prove too easy to forget.
- Sigstore-signed binaries, SBOM, AUR: they reopen when a second distribution channel is wanted.
- A self-replacing binary without npm: it reopens when installs without Node matter.
