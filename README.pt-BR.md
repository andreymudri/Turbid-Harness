# Turbid Harness

> [Read in English](README.md)

O `turbid` conecta o Claude Code a LLMs locais, com uma interface de terminal no mesmo espírito
do próprio Claude Code.

O que ele faz hoje (marcos M1 a M3), começando pelo M1:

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

O que o M3 traz:

- **Stream guard e escalonamento**: no modo API key toda resposta local passa por um guard que
  segura cada chamada de ferramenta até o JSON dela fechar e confere contra o schema da
  ferramenta, transforma chamadas de ferramenta escritas como texto em chamadas de verdade e
  barra loops. Uma resposta ruim cai para o Claude antes do Claude Code ver; quando o conteúdo
  já saiu, o turno termina com um `overloaded_error` que o Claude Code tenta de novo, e os
  próximos turnos da sessão vão para o Claude.
- **Incidentes e auto-reparo**: toda falha deixa um incidente redigido (sem texto do prompt)
  (`turbid incidents`, e uma tela nova Incidents no painel). O `turbid improve` rascunha a
  correção de um deles como pull request draft com uma fixture de regressão, usando o Claude
  Code headless numa worktree separada; ele nunca faz merge.
- **Fixtures de conformidade** reenviadas pelo proxy na CI, e um teste do guard com modelo
  real.
- **Shadow replay**: com a captura ligada (desligada por padrão), reenvie requisições recentes
  do Claude para um modelo local e veja o quanto ele concorda (`turbid shadow`); o tuner quer
  um run desses antes de propor mandar uma classe para o modelo local.
- **Plugins**: programas seus podem reordenar ou vetar o roteamento, reescrever requisições
  locais, pedir escalonamento e receber todo trace, por JSON-RPC no stdio, falhando abertos.
- **Seus plugins do Claude Code em todo run**, inclusive local-only: o `turbid plugins` (e a
  tela Plugins) escolhe quais carregam para o Claude e quais para o modelo local, quais
  servidores MCP sobem no local, e mostra quanto cada um custa em contexto
  ([docs/claude-plugins.pt-BR.md](docs/claude-plugins.pt-BR.md)).
- **Slash commands `/turbid:*`** no Claude Code (`status`, `why`, `pin`, `auto`, `proposals`).
- **Aprendizados** registrados no seu vault depois de aprovações, primeiras probes e correções
  rascunhadas, só com `vault.learn` ligado e depois de uma prévia.
- **Exportação OpenTelemetry** dos traces como spans OTLP/HTTP, sem texto do prompt.
- Backends **vLLM, SGLang e LM Studio** (tipos `vllm`, `sglang` e `lm-studio`), encontrados pelo
  `turbid init` nas portas padrão.

- Backends **qe e compatíveis com a OpenAI** (tipos `qe` e `openai`): nosso próprio engine, o
  qe, e qualquer servidor com o `/v1/chat/completions` da OpenAI (TensorRT-LLM, NIM...),
  traduzidos de e para o Anthropic Messages para que o stream guard e a escalação valham.
- **Máquinas de GPU remotas** (uma DGX Spark, um servidor de datacenter): `api_key_env` em todo
  kind, um túnel `ssh` opcional que o daemon mantém de pé, e uma pausa de GPU que segura só os
  backends desta máquina, então o trabalho passa para a máquina remota enquanto um jogo usa a
  sua GPU ([docs/configuration.pt-BR.md](docs/configuration.pt-BR.md#máquinas-de-gpu-remotas-e-o-qe)).

- **Gates de qualidade** (opcionais, `turbid run --gates`): hooks prendem o Claude Code (ou o
  modelo local) aos arquivos e à estimativa da tarefa, recusam edições em testes existentes e
  configs de lint, bloqueiam testes pulados e supressões sem motivo, rodam seus checks e testes
  antes de deixar a sessão parar e só bloqueiam achados de lint que ela acrescentou; o
  `turbid gates check` roda os mesmos checks na CI ([docs/gates.pt-BR.md](docs/gates.pt-BR.md)).
- **Modo automático** (`turbid run --auto`): o Claude trabalha sozinho numa worktree git, o que é
  duvidoso é negado em vez de perguntado, e o run termina num pull request em rascunho que passou
  nos gates, ou num relatório ([docs/auto-mode.pt-BR.md](docs/auto-mode.pt-BR.md)).

- **Turbid Navigate** (opcional): o Claude ou um modelo local usa o seu próprio Chrome pela
  extensão do Turbid, respondendo com resumos curtos e diferenças para poupar tokens, e
  perguntando antes de sites novos e ações sensíveis
  ([docs/navigate.pt-BR.md](docs/navigate.pt-BR.md)).

Os guias são [docs/reliability.pt-BR.md](docs/reliability.pt-BR.md) e
[docs/plugins.pt-BR.md](docs/plugins.pt-BR.md).

Status: pré-lançamento, em desenvolvimento ativo. Nada foi publicado ainda.

## Início rápido

Você precisa de Linux ou Windows (x64) com Node.js (para o npm), um servidor de modelos local (Ollama,
llama.cpp, vLLM, SGLang ou LM Studio) com um modelo disponível e o Claude Code logado com a sua
assinatura.

```sh
npm i -g @andreymudri/turbid              # instala o binário `turbid` já compilado
turbid init                               # detecta o servidor e cria ~/.config/turbid/config.toml
turbid doctor                             # verifica backends, contexto, GPU, Claude Code e daemon
turbid run                                # abre o chat do Turbid sobre o Claude Code, com as ferramentas
turbid                                    # abre o painel (TUI)
```

Para compilar do código-fonte, use `cargo install --path crates/turbid-cli` (Rust 1.97 ou mais
novo). O `turbid update` leva uma instalação do npm para a versão mais recente. No Windows, algumas
teclas e caminhos mudam: veja [docs/windows.pt-BR.md](docs/windows.pt-BR.md).

Use `turbid run` onde você digitaria `claude`. Ele abre o chat próprio do Turbid, uma interface
de terminal que controla o Claude Code em modo headless com o seu login, plugins e ferramentas, e
leva a conversa entre o Claude e os seus modelos locais: veja [docs/chat.pt-BR.md](docs/chat.pt-BR.md).
`turbid run --claude-ui` abre a interface do próprio Claude Code. Os argumentos depois de `--` vão
para o `claude` sem mudança, como em `turbid run -- --resume <id-da-sessão>`. Com uma API key da Anthropic
exportada, o `turbid run --api-key` abre o Claude Code no modo API key; o guia está em
[docs/api-key-mode.pt-BR.md](docs/api-key-mode.pt-BR.md). Para trabalho que só o seu modelo
local deve ver, o `turbid run --local` (ou `turbid init --local` para uma pasta) manda toda
requisição para ele e nada para a Anthropic, sem chave de API: veja
[docs/local-only.pt-BR.md](docs/local-only.pt-BR.md).

O guia completo, com as teclas da TUI, as ferramentas MCP, confiança, features, systemd e
resolução de problemas, está em [docs/usage.pt-BR.md](docs/usage.pt-BR.md). Todas as chaves de
configuração estão em [docs/configuration.pt-BR.md](docs/configuration.pt-BR.md); overrides por
repositório ficam em `.turbid.toml`.

## Desenvolvimento

O `scripts/ci-local.sh` roda na sua máquina, em prioridade baixa, os jobs do CI que sempre rodam
(fmt, clippy, testes, os gates de release do chat, o bench e o `cargo deny`), para que um push só
saia verde: `scripts/ci-local.sh check` roda um job só, e o `CI_LOCAL_JOBS` define o `-j` do cargo
(padrão 4). O job `deny` precisa do `cargo-deny` instalado.

Releases: um PR que põe no `Cargo.toml` uma versão sem sufixo (`0.2.0`, não `0.2.0-dev`) lança
essa versão quando entra na main e o `ci` passa nesse commit. O `.github/workflows/release.yml` compila binários estáticos
para Linux e Windows (x64), publica o `@andreymudri/turbid` no npm por trusted publishing (com proveniência, sem
token), e depois cria a tag `v<versão>` e o GitHub Release. Antes do primeiro release, uma vez só:

1. num terminal de verdade (o 2FA por passkey do npm exige um), publique um placeholder `0.0.0`:
   uma pasta com um `package.json` que nomeia `@andreymudri/turbid` na `0.0.0` e este README, e
   então `npm publish --access public`;
2. `npm trust github @andreymudri/turbid --file release.yml --repo andreymudri/Turbid-Harness --allow-publish`;
3. em até dois dias (um cadastro sem uso expira), faça o merge do PR que sobe a versão.

## Licença

MIT, veja [LICENSE](LICENSE).
