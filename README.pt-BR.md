# Turbid Harness

> [Read in English](README.md)

O `turbid` conecta o Claude Code a LLMs locais (Ollama, llama.cpp, vLLM, SGLang, LM Studio), com
uma interface de terminal no mesmo espírito do próprio Claude Code.

Ele funciona em dois modos:

- **Modo assinatura** (padrão): o Claude Code continua falando com a Anthropic nativamente. O
  Turbid adiciona um servidor MCP cujas ferramentas (`local_ask`, `local_summarize`,
  `local_explore`, `local_review` e as suas próprias) rodam em modelos locais.
- **Modo API key**: o Turbid vira um gateway fino em `ANTHROPIC_BASE_URL` e roteia cada requisição
  para um backend local ou para o Claude, por classe de requisição, com probes, stream guard e
  escalonamento.

Status: pré-lançamento, em desenvolvimento ativo. Nada foi publicado ainda.

## Início rápido

```sh
cargo install --path crates/turbid-cli   # compila o binário `turbid`
turbid init                               # cria ~/.config/turbid/config.toml
turbid doctor                             # verifica backends, GPU e Claude Code
turbid run -- claude                      # abre o Claude Code já ligado ao Turbid
turbid                                    # abre a TUI
```

Overrides por repositório ficam em `.turbid.toml`; veja [docs/configuration.pt-BR.md](docs/configuration.pt-BR.md).

## Licença

MIT, veja [LICENSE](LICENSE).
