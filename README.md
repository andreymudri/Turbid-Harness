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

```sh
cargo install --path crates/turbid-cli   # builds the `turbid` binary
turbid init                               # writes ~/.config/turbid/config.toml
turbid doctor                             # checks backends, GPU, Claude Code
turbid run -- claude                      # launches Claude Code with Turbid wired in
turbid                                    # opens the TUI
```

Repo-level overrides live in `.turbid.toml`; see [docs/configuration.md](docs/configuration.md).

## License

MIT, see [LICENSE](LICENSE).
