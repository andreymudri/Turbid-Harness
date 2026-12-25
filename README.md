# Turbid Harness

> [Leia em português](README.pt-BR.md)

`turbid` connects Claude Code to local LLMs with a terminal UI in the same spirit as Claude Code
itself.

What it does today (milestones M1 to M3), starting with M1:

- **Subscription mode**: Claude Code keeps talking to Anthropic natively, on its own login.
  `turbid run` launches it with an MCP server whose tools (`local_ask`, `local_summarize`,
  `local_explore`, `local_review`, and your own tools) run on local models served by **Ollama** or
  **llama.cpp**.
- A daemon that queues work per backend, pauses local work while another program holds the GPU,
  and records traces and incidents; a dashboard (`turbid`), `init`, `doctor`, per-repo
  `.turbid.toml` with trust, and feature toggles.

What M2 adds:

- **API-key mode**: `turbid run --api-key` points Claude Code at a proxy in the daemon, which
  sends each request to a local model or to Claude (with your Anthropic API key) by request
  class: for example titles and compaction to the local model, the main conversation to
  Claude. Claude Code only gets a per-run token, never the key, and subscription tokens are
  never proxied. Anthropic does not support non-Claude models behind a gateway; see the policy
  notes in [docs/api-key-mode.md](docs/api-key-mode.md).
- **Probes**: a local model must pass a short admission suite for a class before it is routed
  that class (`turbid probe`, `turbid probes`).
- **Explainable routing**: every proxied request is traced with the rule and reason behind it
  (`turbid why`); live pins (`turbid route pin`), cache- and quota-aware ordering, and privacy
  routing that keeps local-only content off Anthropic.
- **The tuner**: turns recent traces into config proposals you review as diffs and approve or
  reject (`turbid proposals`), never applied live.
- Two new dashboard screens, Probes and Proposals.

What M3 adds:

- **Stream guard and escalation**: in API-key mode every local answer passes a guard that holds
  each tool call until its JSON is complete and checks it against the tool's schema, turns tool
  calls written as text into real ones, and stops loops. A bad answer falls back to Claude
  before Claude Code sees it; once content went out, the turn ends with an `overloaded_error`
  Claude Code retries, and the session's next turns go to Claude.
- **Incidents and self-repair**: every failure leaves a redacted incident (no prompt text)
  (`turbid incidents`, and a new Incidents screen in the dashboard). `turbid improve` drafts a
  fix for one as a draft pull request with a regression fixture, using headless Claude Code in
  a separate worktree; it never merges.
- **Conformance fixtures** replayed through the proxy in CI, and a real-model guard test.
- **Shadow replay**: with capture turned on (off by default), replay recent Claude requests
  against a local model and see how often it agrees (`turbid shadow`); the tuner wants such a
  run before it proposes sending a class local.
- **Plugins**: your own programs can reorder or veto routing, rewrite local requests, ask for
  escalation and receive every trace, over JSON-RPC on stdio, failing open.
- **Your Claude Code plugins in every run**, local-only included: `turbid plugins` (and the
  Plugins screen) chooses which load for Claude and which for the local model, which MCP
  servers start locally, and shows what each costs in context
  ([docs/claude-plugins.md](docs/claude-plugins.md)).
- **`/turbid:*` slash commands** in Claude Code (`status`, `why`, `pin`, `auto`, `proposals`).
- **Learnings** filed in your vault after approvals, first probes and drafted fixes, only with
  `vault.learn` on and after a preview.
- **OpenTelemetry export** of traces as OTLP/HTTP spans, without prompt text.
- **vLLM, SGLang and LM Studio** backends (kinds `vllm`, `sglang` and `lm-studio`), found by
  `turbid init` on their default ports.

- **qe and OpenAI-compatible backends** (kinds `qe` and `openai`): our own engine, qe, and any
  server with OpenAI's `/v1/chat/completions` (TensorRT-LLM, NIM...), translated to and from
  Anthropic Messages so the stream guard and escalation apply.
- **Remote GPU boxes** (a DGX Spark, a datacenter server): `api_key_env` for every kind, an
  optional `ssh` tunnel the daemon keeps up, and a GPU pause that holds only backends on this
  machine, so work spills over to the remote box while a game holds your GPU
  ([docs/configuration.md](docs/configuration.md#remote-gpu-boxes-and-qe)).

- **Quality gates** (opt-in, `turbid run --gates`): hooks hold Claude Code (or the local model)
  to a task's files and estimate, refuse edits to existing tests and lint configs, block test
  skips and suppressions without a reason, run your checks and tests before it may stop, and
  block only lint findings it added; `turbid gates check` runs the same checks in CI
  ([docs/gates.md](docs/gates.md)).
- **Auto mode** (`turbid run --auto`): Claude works alone in a git worktree, what is doubtful is
  denied instead of asked, and the run ends in a draft pull request that passed the gates, or in
  a report ([docs/auto-mode.md](docs/auto-mode.md)).

- **Turbid Navigate** (opt-in): Claude or a local model uses your own Chrome through Turbid's
  extension, answering with short outlines and differences to save tokens, and asking before new
  sites and sensitive actions ([docs/navigate.md](docs/navigate.md)).

The guides are [docs/reliability.md](docs/reliability.md) and [docs/plugins.md](docs/plugins.md).

Status: pre-release, under active development. Nothing is published yet.

## Quick start

You need Linux or Windows (x64) with Node.js (for npm), a local model server (Ollama, llama.cpp, vLLM, SGLang
or LM Studio) with a model available, and Claude Code logged in with your subscription.

```sh
npm i -g @andreymudri/turbid              # installs the prebuilt `turbid` binary
turbid init                               # detects your server, writes ~/.config/turbid/config.toml
turbid doctor                             # checks backends, context, GPU, Claude Code, daemon
turbid run                                # opens Turbid's chat over Claude Code, tools wired in
turbid                                    # opens the dashboard (TUI)
```

To build from source instead, use `cargo install --path crates/turbid-cli` (Rust 1.97 or newer).
`turbid update` moves an npm install to the latest release. On Windows, a few keys and paths
differ: see [docs/windows.md](docs/windows.md).

Use `turbid run` wherever you would type `claude`. It opens Turbid's own chat, a terminal
interface that drives Claude Code headless with your login, plugins and tools, and switches the
conversation between Claude and your local models: see [docs/chat.md](docs/chat.md).
`turbid run --claude-ui` opens Claude Code's own interface instead. Arguments after `--` go to
`claude` unchanged, as in `turbid run -- --resume <session-id>`. With an Anthropic API key exported,
`turbid run --api-key` starts it in API-key mode; the guide is
[docs/api-key-mode.md](docs/api-key-mode.md). For work only your local model should see,
`turbid run --local` (or `turbid init --local` for a directory) sends every request to it and
nothing to Anthropic, with no API key: see [docs/local-only.md](docs/local-only.md).

The full guide, with the TUI keys, the MCP tools, trust, features, systemd and troubleshooting,
is in [docs/usage.md](docs/usage.md). Every config key is in
[docs/configuration.md](docs/configuration.md); repo-level overrides live in `.turbid.toml`.

## Development

`scripts/ci-local.sh` runs the always-on CI jobs (fmt, clippy, tests, the release chat gates,
the bench and `cargo deny`) on your machine at low priority, so a push only goes out green:
`scripts/ci-local.sh check` runs one job, and `CI_LOCAL_JOBS` sets cargo's `-j` (default 4).
The `deny` job needs `cargo-deny` installed.

Releases: a PR that sets a version without a suffix (`0.2.0`, not `0.2.0-dev`) in `Cargo.toml`
releases it when it merges and `ci` passes on that commit of main. `.github/workflows/release.yml` builds static binaries
for Linux and Windows (x64), publishes `@andreymudri/turbid` to npm through trusted publishing (with provenance, no token),
then tags `v<version>` and creates the GitHub Release. Before the first release, once:

1. from a real terminal (npm's passkey 2FA needs one), publish a placeholder `0.0.0`: a folder
   with a `package.json` naming `@andreymudri/turbid` at `0.0.0` and this README, then
   `npm publish --access public`;
2. `npm trust github @andreymudri/turbid --file release.yml --repo andreymudri/Turbid-Harness --allow-publish`;
3. within two days (an unused registration expires), merge the PR that bumps the version.

## License

MIT, see [LICENSE](LICENSE).
