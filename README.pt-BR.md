# Turbid Harness

> [Read in English](README.md)

O `turbid` conecta o Claude Code a LLMs locais, com uma interface de terminal no mesmo espírito
do próprio Claude Code.

O que ele faz hoje (marcos M1 e M2):

- **Modo assinatura**: o Claude Code continua falando com a Anthropic nativamente, com o próprio
  login. O `turbid run` abre o Claude Code com um servidor MCP cujas ferramentas (`local_ask`,
  `local_summarize`, `local_explore`, `local_review` e as suas próprias) rodam em modelos locais
  servidos pelo **Ollama** ou pelo **llama.cpp**.
- Um daemon que enfileira o trabalho por backend, pausa o trabalho local enquanto outro programa
  ocupa a GPU e grava traces e incidentes; um painel (`turbid`), `init`, `doctor`, `.turbid.toml`
  por repositório com confiança, e features liga/desliga.

O que o M2 acrescenta:

- **Modo API key**: o `turbid run --api-key` aponta o Claude Code para um proxy no daemon, que
  manda cada requisição para um modelo local ou para o Claude (com a sua API key da Anthropic)
  conforme a classe da requisição: por exemplo títulos e compaction para o modelo local, a
  conversa principal para o Claude. O Claude Code recebe só um token por execução, nunca a
  chave, e tokens de assinatura nunca passam pelo proxy. A Anthropic não dá suporte a modelos
  que não são Claude atrás de um gateway; veja os avisos de política em
  [docs/api-key-mode.pt-BR.md](docs/api-key-mode.pt-BR.md).
- **Probes**: um modelo local precisa passar numa pequena bateria de admissão de uma classe antes
  de receber essa classe (`turbid probe`, `turbid probes`).
- **Roteamento explicável**: cada requisição que passa pelo proxy gera um trace com a regra e o
  motivo da decisão (`turbid why`); pins ao vivo (`turbid route pin`), ordem que leva em conta o
  cache e a cota, e roteamento de privacidade que mantém conteúdo só-local longe da Anthropic.
- **O tuner**: transforma os traces recentes em propostas de config que você revisa como diffs e
  aprova ou rejeita (`turbid proposals`), nunca aplicadas ao vivo.
- Duas telas novas no painel, Probes e Proposals.

Planejado, ainda não disponível:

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
sem mudança, como em `turbid run -- --resume <id-da-sessão>`. Com uma API key da Anthropic
exportada, o `turbid run --api-key` abre o Claude Code no modo API key; o guia está em
[docs/api-key-mode.pt-BR.md](docs/api-key-mode.pt-BR.md).

O guia completo, com as teclas da TUI, as ferramentas MCP, confiança, features, systemd e
resolução de problemas, está em [docs/usage.pt-BR.md](docs/usage.pt-BR.md). Todas as chaves de
configuração estão em [docs/configuration.pt-BR.md](docs/configuration.pt-BR.md); overrides por
repositório ficam em `.turbid.toml`.

## Licença

MIT, veja [LICENSE](LICENSE).
