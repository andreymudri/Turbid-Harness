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

Você precisa de Linux, um toolchain Rust, um servidor de modelos local (Ollama ou llama.cpp) com
um modelo baixado e o Claude Code logado com a sua assinatura.

```sh
cargo install --path crates/turbid-cli   # compila o binário `turbid`
turbid init                               # detecta o servidor e cria ~/.config/turbid/config.toml
turbid doctor                             # verifica backends, contexto, GPU, Claude Code e daemon
turbid run                                # abre o Claude Code já ligado às ferramentas do turbid
turbid                                    # abre o painel (TUI)
```

Use `turbid run` onde você digitaria `claude`; os argumentos depois de `--` vão para o `claude`
sem mudança, como em `turbid run -- --resume <id-da-sessão>`.

O guia completo, com as teclas da TUI, as ferramentas MCP, confiança, features, systemd e
resolução de problemas, está em [docs/usage.pt-BR.md](docs/usage.pt-BR.md). Todas as chaves de
configuração estão em [docs/configuration.pt-BR.md](docs/configuration.pt-BR.md); overrides por
repositório ficam em `.turbid.toml`.

## Licença

MIT, veja [LICENSE](LICENSE).
