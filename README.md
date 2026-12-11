# Turbid Harness

> [Leia em português](README.pt-BR.md)

`turbid` connects Claude Code to local LLMs with a terminal UI in the same spirit as Claude Code
itself.

What it does today (milestones M1 and M2):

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

Planned, not available yet:

- **Stream guard and escalation** (M3).
- **vLLM, SGLang and LM Studio** backends (M3). A backend of one of these kinds is not started
  for now; `turbid daemon status` shows it as unhealthy, "arrives in a later milestone".

Status: pre-release, under active development. Nothing is published yet.

## Quick start

You need Linux, a Rust toolchain, a local model server (Ollama or llama.cpp) with a model pulled,
and Claude Code logged in with your subscription.

```sh
cargo install --path crates/turbid-cli   # builds the `turbid` binary
turbid init                               # detects your server, writes ~/.config/turbid/config.toml
turbid doctor                             # checks backends, context, GPU, Claude Code, daemon
turbid run                                # starts Claude Code with turbid's tools wired in
turbid                                    # opens the dashboard (TUI)
```

Use `turbid run` wherever you would type `claude`; arguments after `--` go to `claude`
unchanged, as in `turbid run -- --resume <session-id>`. With an Anthropic API key exported,
`turbid run --api-key` starts it in API-key mode; the guide is
[docs/api-key-mode.md](docs/api-key-mode.md).

The full guide, with the TUI keys, the MCP tools, trust, features, systemd and troubleshooting,
is in [docs/usage.md](docs/usage.md). Every config key is in
[docs/configuration.md](docs/configuration.md); repo-level overrides live in `.turbid.toml`.

## License

MIT, see [LICENSE](LICENSE).
