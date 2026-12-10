# Turbid Harness

> [Leia em português](README.pt-BR.md)

`turbid` connects Claude Code to local LLMs with a terminal UI in the same spirit as Claude Code
itself.

What it does today (milestone M1):

- **Subscription mode**: Claude Code keeps talking to Anthropic natively, on its own login.
  `turbid run` launches it with an MCP server whose tools (`local_ask`, `local_summarize`,
  `local_explore`, `local_review`, and your own tools) run on local models served by **Ollama** or
  **llama.cpp**.
- A daemon that queues work per backend, pauses local work while another program holds the GPU,
  and records traces and incidents; a dashboard (`turbid`), `init`, `doctor`, per-repo
  `.turbid.toml` with trust, and feature toggles.

Planned, not available yet:

- **API-key mode** (M2): Turbid as a thin gateway on `ANTHROPIC_BASE_URL`, routing each request
  to a local backend or to Claude by request class, with probes.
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
unchanged, as in `turbid run -- --resume <session-id>`.

The full guide, with the TUI keys, the MCP tools, trust, features, systemd and troubleshooting,
is in [docs/usage.md](docs/usage.md). Every config key is in
[docs/configuration.md](docs/configuration.md); repo-level overrides live in `.turbid.toml`.

## License

MIT, see [LICENSE](LICENSE).
