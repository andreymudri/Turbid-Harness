# Turbid Harness

> [Leia em português](README.pt-BR.md)

`turbid` connects Claude Code to local LLMs (Ollama, llama.cpp, vLLM, SGLang, LM Studio) with a
terminal UI in the same spirit as Claude Code itself.

It runs in two modes:

- **Subscription mode** (default): Claude Code keeps talking to Anthropic natively. Turbid adds an
  MCP server whose tools (`local_ask`, `local_summarize`, `local_explore`, `local_review`, and your
  own tools) run on local models.
- **API-key mode**: Turbid is a thin gateway on `ANTHROPIC_BASE_URL` and routes each request to a
  local backend or to Claude, by request class, with probes, a stream guard and escalation.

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
