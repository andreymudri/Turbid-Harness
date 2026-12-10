# Turbid Harness

> [Read in English](README.md)

O `turbid` conecta o Claude Code a LLMs locais, com uma interface de terminal no mesmo espírito
do próprio Claude Code.

O que ele faz hoje (marco M1):

- **Modo assinatura**: o Claude Code continua falando com a Anthropic nativamente, com o próprio
  login. O `turbid run` abre o Claude Code com um servidor MCP cujas ferramentas (`local_ask`,
  `local_summarize`, `local_explore`, `local_review` e as suas próprias) rodam em modelos locais
  servidos pelo **Ollama** ou pelo **llama.cpp**.
- Um daemon que enfileira o trabalho por backend, pausa o trabalho local enquanto outro programa
  ocupa a GPU e grava traces e incidentes; um painel (`turbid`), `init`, `doctor`, `.turbid.toml`
  por repositório com confiança, e features liga/desliga.

Planejado, ainda não disponível:

- **Modo API key** (M2): o Turbid como gateway fino em `ANTHROPIC_BASE_URL`, roteando cada
  requisição para um backend local ou para o Claude por classe de requisição, com probes.
- **Stream guard e escalonamento** (M3).
- Backends **vLLM, SGLang e LM Studio** (M3). Por enquanto um backend desses tipos não é
  iniciado; o `turbid daemon status` mostra ele como unhealthy, "arrives in a later milestone".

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
