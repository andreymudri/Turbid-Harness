# Usando o turbid

> [Read in English](usage.md)

Este guia mostra como instalar o turbid, apontá-lo para um servidor de modelos local e usá-lo
com o Claude Code. Todas as chaves de configuração estão em
[configuration.pt-BR.md](configuration.pt-BR.md). Para rotear cada requisição do Claude Code
para um modelo local ou para o Claude com uma API key da Anthropic, veja
[api-key-mode.pt-BR.md](api-key-mode.pt-BR.md). O stream guard, os incidentes, o
`turbid improve`, o shadow replay e a exportação OpenTelemetry estão em
[reliability.pt-BR.md](reliability.pt-BR.md); os plugins, em [plugins.pt-BR.md](plugins.pt-BR.md).

## O que você precisa

- Linux ou Windows (x64; veja [windows.pt-BR.md](windows.pt-BR.md)) com Node.js para instalar o turbid pelo npm, ou um toolchain Rust (1.97 ou mais novo)
  para compilar do código-fonte.
- Um servidor de modelos local: [Ollama](https://ollama.com) em `http://127.0.0.1:11434`, um
  servidor llama.cpp em `http://127.0.0.1:8080`, [vLLM](https://docs.vllm.ai) em `:8000`,
  [SGLang](https://docs.sglang.ai) em `:30000` ou [LM Studio](https://lmstudio.ai) em `:1234`,
  com pelo menos um modelo disponível.
- O [Claude Code](https://docs.anthropic.com/en/docs/claude-code), logado com a sua assinatura.
  O turbid abre o Claude Code para você e nunca mexe no login dele.

## Instalação

```sh
npm i -g @andreymudri/turbid
```

Isso instala um binário `turbid` já compilado e linkado estaticamente para Linux ou Windows x64; o
npm o põe no seu `PATH`. No Linux, nenhum Node roda quando você o usa. Para compilar do código-fonte:

```sh
cargo install --path crates/turbid-cli
```

Isso compila o binário `turbid` em `~/.cargo/bin`.

### Atualizar: `turbid update`

O `turbid update --check` mostra a sua versão e a mais recente no npm. O `turbid update` instala a
mais recente com `npm install -g @andreymudri/turbid@<versão>`, confere que o binário passou a
informá-la e então para o daemon se ele estiver ocioso, para que o próximo `turbid run` (ou o
socket do systemd) suba a versão nova. Um daemon ainda atendendo requisições continua rodando, com
um aviso para rodar `turbid daemon stop` quando elas terminarem.

Se você atualizar direto com `npm install -g`, o daemon antigo continua rodando. O `turbid run` e o
`turbid doctor` avisam até você pará-lo.

Ele só atualiza uma instalação do npm. Um binário compilado com `cargo install` não é tocado: o
comando diz onde ele está e como trocar para o npm ou recompilar. Ele nunca roda `sudo`; quando o
npm não consegue escrever na pasta global, ajuste o prefixo do npm.

## Configuração inicial: `turbid init`

```sh
turbid init
```

O `init` procura o Ollama em `127.0.0.1:11434`, o llama.cpp em `127.0.0.1:8080`, o vLLM em
`:8000`, o SGLang em `:30000` e o LM Studio em `:1234`, escolhe o maior modelo que encontrar (um modelo já carregado tem preferência) e cria
`~/.config/turbid/config.toml` com um backend e os agentes `explore` e `review` ligados a ele.
Cada bloco do arquivo vem comentado.

| Flag | O que faz |
| --- | --- |
| `--yes`, `-y` | Aceita o servidor e o modelo detectados sem perguntar |
| `--detect-url <URL>` | Procura este servidor em vez dos endereços padrão |
| `--force` | Substitui um `config.toml` existente (e o `.turbid.toml`, com `--repo`); sem ela o `init` se recusa a sobrescrever |
| `--repo` | Cria também um `.turbid.toml` inicial no diretório atual, com uma rota para tarefas de fundo |
| `--install-skill` | Copia também a skill de delegação para `~/.claude/skills/turbid-delegate/SKILL.md` |
| `--systemd` | Instala também `turbid.socket` e `turbid.service` em `~/.config/systemd/user/` (veja [systemd](#systemd)) |

Se nenhum servidor responder, o `init` para com um erro que lista os endereços testados; suba o
seu servidor ou use `--detect-url`.

## Verificando a instalação: `turbid doctor`

```sh
turbid doctor
```

O `doctor` mostra uma linha por verificação, marcada com `✓`, `!` ou `✗` (ou `ok`, `warn` e
`FAIL` quando `NO_COLOR` está definido ou a saída não é um terminal):

- se a config é lida e se o `turbid config check` não acha problemas;
- se existe um `.turbid.toml` no repositório e se ele precisa de `turbid trust`;
- cada backend ativo: se está saudável, se o modelo existe, se o contexto servido tem pelo menos
  16384 tokens (o Ollama serve 4k por padrão abaixo de 24 GiB de VRAM; ajuste
  `OLLAMA_CONTEXT_LENGTH` ou o `num_ctx` do Modelfile), de onde vem a janela do Ollama (o
  `num_ctx` do Modelfile, ou o `OLLAMA_CONTEXT_LENGTH` e o padrão do Ollama), um `context` acima
  do que o modelo foi treinado, e se `OLLAMA_NUM_PARALLEL` bate com `slots`;
- com `features.served_context` ligado, para cada backend Ollama e llama.cpp, o contexto que ele
  serve de verdade: o `doctor` manda uma requisição real de 1 token (que carrega o modelo se
  precisar, então pode levar até 60 s) e depois lê o contexto servido, porque um modelo
  carregado por uma requisição anterior pode servir menos do que a config diz. Abaixo do
  `context` do backend ele avisa, e a linha `fix:` logo abaixo é a mudança a fazer no servidor
  (veja o exemplo abaixo). Acima dele, avisa que o `context` limita o Turbid abaixo do servidor,
  e o `--fix` remove o `context` do seu arquivo de usuário para o Turbid acompanhar o servidor;
- a GPU e qualquer outro processo que a esteja ocupando;
- o `claude` no `PATH` e a versão dele;
- um `ANTHROPIC_BASE_URL` em `~/.claude/settings.json`, que conflita com o modo assinatura;
- o vault-mcp, quando `features.vault` está ligado, e se ele aceita um
  aprendizado quando `vault.learn` está ligado (pede só uma prévia, que não escreve nada);
- o `self_repair.repo`, quando definido: um checkout git do Turbid-Harness para o
  `turbid improve`;
- com `features.otel`, se um coletor responde em `otel.endpoint` (só um aviso);
- se todo executável em `[plugins]` existe e pode ser executado;
- o daemon, e se as units do systemd estão instaladas;
- no modo API key (`auth = "api-key"`): se a variável da API key está definida, se o proxy está
  escutando e se todo alvo local usado nas rotas tem um scorecard recente.

Para um backend Ollama configurado com `context = 16384` cujo servidor serve 4096 tokens, as
duas verificações de contexto mostram (aqui sem terminal):

```
warn backend qwen: served context: 4096 tokens, less than backends.qwen.context = 16384; longer prompts are cut
     fix: restart Ollama with `OLLAMA_CONTEXT_LENGTH=16384 ollama serve`, or put `PARAMETER num_ctx 16384` in the model's Modelfile and `ollama create` it (the Modelfile wins); a num_ctx sent only when the model is loaded does not survive requests through the Anthropic-compatible endpoint
warn backend qwen: serves 4096 tokens; Ollama defaults to 4k context below 24 GiB VRAM; set OLLAMA_CONTEXT_LENGTH or the Modelfile's num_ctx
     fix: restart Ollama with OLLAMA_CONTEXT_LENGTH=16384 or more (or set PARAMETER num_ctx in the Modelfile), and leave backends.qwen.context unset to follow it
```

E para um cujo servidor foi aumentado para 40960 tokens enquanto a config ainda diz 32768:

```
warn backend qwen: served context: 40960 tokens, but backends.qwen.context = 32768 caps Turbid at 32768
     fix: remove backends.qwen.context to follow what the server serves, or raise it to 40960
warn backend qwen: serves 40960 tokens (from the Modelfile's num_ctx) but backends.qwen.context says 32768
     fix: remove backends.qwen.context from ~/.config/turbid/config.toml, so Turbid follows the 40960 tokens the server serves (`turbid doctor --fix`)
```

O `--fix` nunca baixa o `context`: o Turbid já usa o menor entre ele e a janela servida. Ele
remove o `context` do seu arquivo de usuário quando o servidor serve mais (não quando quem define
é um arquivo do repositório). Para ter uma janela maior, faça a mudança no servidor, como diz a
primeira linha
`fix:` (no llama.cpp é `llama-server -c <context × slots>`), e rode o `doctor` de novo. Por que uma janela curta
atrapalha está em [reliability.pt-BR.md](reliability.pt-BR.md#contexto-servido-e-truncamento).

Ele sai com código 1 quando alguma linha é uma falha. Todo aviso ou falha que tem uma correção
segura mostra essa correção numa linha `fix:` logo abaixo. O `turbid doctor --fix` oferece as
correções uma a uma, com um prompt y/N, e o `turbid doctor --fix --yes` aplica todas. As
correções seguras são: criar uma config inicial, remover um `context` de backend que limita uma janela servida maior,
confiar num arquivo do repositório (depois de mostrar o conteúdo dele) e instalar as units do
systemd. O `doctor` nunca edita o `~/.claude/settings.json`; nesse conflito ele mostra a linha
exata que você deve remover.

## Abrindo o Claude Code com o turbid: `turbid run`

```sh
turbid run
turbid run -- --continue                # a sessão mais nova desta pasta
turbid run -- --resume <id-da-sessão>   # o resto depois de `--` vai para o claude sem mudança
```

Use `turbid run` onde você digitaria `claude`. Ele abre o chat próprio do Turbid, que controla o
Claude Code em modo headless; teclas, comandos, troca de rota e metas medidas estão em
[chat.pt-BR.md](chat.pt-BR.md). `turbid run --claude-ui` abre a interface do próprio Claude Code.
Nos dois casos ele:

1. conecta ao daemon do turbid, ou sobe um em segundo plano (o log dele vai para
   `~/.local/share/turbid/daemon.log`; passando de 10 MB, ele vira `daemon.log.1` quando o
   daemon sobe);
2. gera uma config MCP que registra o `turbid mcp` e um arquivo de settings que define a status
   line do turbid;
3. grava o plugin do turbid para o Claude Code (os slash commands `/turbid:*`, veja
   [Slash commands no Claude Code](#slash-commands-no-claude-code)) em
   `~/.local/share/turbid/claude-plugin/` e passa ele com `--plugin-dir`, a não ser que você
   use `--no-plugin`;
4. abre o `claude` com esses arquivos e com a skill de delegação anexada ao system prompt (isso
   é pulado quando `features.local_agents` está desligado);
5. reinicia o daemon se ele morrer enquanto o Claude Code está aberto, e registra um incidente
   quando isso acontece;
6. sai com o mesmo código de saída do Claude Code. O daemon continua rodando; o
   `turbid daemon stop` encerra ele.

O `claude` vem do `PATH`, ou de `TURBID_CLAUDE_BIN` quando essa variável está definida.
O `turbid run --dry-run` mostra a linha de comando exata do `claude` e os dois arquivos gerados,
sem iniciar nem gravar nada.

O `turbid run --api-key` (ou `auth = "api-key"` na config) abre o Claude Code no modo API key:
ele fala com o proxy do turbid, que manda cada requisição para um modelo local ou para o Claude
conforme as suas rotas. Veja [api-key-mode.pt-BR.md](api-key-mode.pt-BR.md).

A status line no rodapé do Claude Code mostra se o daemon do turbid responde, o backend local,
quantas chamadas locais rodaram hoje e quanto elas economizaram (estimativa) e, quando houver,
as sessões escaladas para o Claude e os incidentes abertos, por exemplo
`· 1 escalated to Claude (subagent 2 turns left) · 3 open incidents`. Quando nenhum daemon
responde, ela mostra `turbid: no daemon`.

## Slash commands no Claude Code

O `turbid run` carrega um pequeno plugin do Claude Code chamado `turbid`, com cinco slash
commands. Cada um roda um comando `turbid` e pede ao Claude para relatar o resultado; eles só
podem rodar o próprio `turbid`. O `turbid run` grava os comandos com o caminho absoluto do
turbid que o iniciou, então eles funcionam mesmo quando o turbid não está no `PATH` do Claude
Code.

| Comando | Roda |
| --- | --- |
| `/turbid:status` | `turbid statusline`: o backend local, as chamadas locais de hoje, as escalações e os incidentes abertos |
| `/turbid:why [id-do-trace]` | `turbid why`: para onde uma requisição foi e por quê (a mais recente, sem id) |
| `/turbid:pin <alvo>` | `turbid route pin <alvo>` (modo API key) |
| `/turbid:local [backend]` | `turbid route local [backend]` (um pin local ao vivo; `turbid run --local` é mais seguro, veja [local-only.pt-BR.md](local-only.pt-BR.md)) |
| `/turbid:auto` | `turbid route auto`: volta a rotear pelas regras (modo API key) |
| `/turbid:proposals` | `turbid proposals list`; aprovar ou rejeitar continua com você |

O `turbid run --no-plugin` abre o Claude Code sem eles.

## O painel: `turbid`

Rode `turbid` sem comando para abrir a TUI. Ela tem seis telas: Overview (backends, o
endereço do proxy, os pins ativos, as escalações com os turnos restantes e a contagem de
incidentes abertos), Traffic (requisições, com a regra, o motivo e o veredito do guard da
selecionada), Probes (aprovação ou falha de cada alvo local por classe, e a idade), Proposals
(as propostas do tuner, com a justificativa, a evidência e o diff da selecionada, e o shadow
run que uma proposta cita), Incidents (tipo, título, contagem, última vez visto e estado; as
versões, o id do trace e a fixture redigida do selecionado) e Plugins (seus plugins do Claude
Code, onde cada um carrega, os servidores MCP e o custo em contexto; veja
[claude-plugins.pt-BR.md](claude-plugins.pt-BR.md)).

| Tecla | Ação |
| --- | --- |
| `1` / `2` / `3` / `4` / `5` / `6` | Overview / Traffic / Probes / Proposals / Incidents / Plugins |
| `Tab` / `Shift-Tab` | Próxima tela / tela anterior |
| `↑` `↓` ou `j` `k` | Seleciona uma requisição (Traffic) |
| `PgUp` `PgDn`, `Home` `End` ou `g` `G` | Pula pela lista (Traffic) |
| `/` | Filtra requisições (Traffic); `Enter` mantém o filtro, `Esc` limpa |
| `↑` `↓` | Seleciona um alvo (Probes), uma proposta (Proposals) ou um incidente (Incidents) |
| `r` | Roda de novo as probes do alvo selecionado (Probes) |
| `a` / `x`, depois `y` | Aprova / rejeita a proposta aberta selecionada (Proposals); qualquer outra tecla cancela |
| `d`, depois `y` | Descarta o incidente aberto ou drafted selecionado (Incidents); qualquer outra tecla cancela |
| `i` | Mostra o comando `turbid improve <id>` do incidente selecionado (Incidents); a TUI nunca roda ele |
| `PgUp` `PgDn` | Rola o detalhe do incidente (Incidents) |
| `l` / `c` / `m` | Carrega o plugin selecionado nos runs local-only / nos runs com Claude, ou sobe os servidores MCP dele no local, ou desfaz (Plugins); grava no `config.toml` |
| `p` | Pausa os modelos locais (o Claude faz o trabalho) ou retoma |
| `r` | Atualiza agora (nas outras telas) |
| `Esc` | Fecha uma mensagem de erro |
| `?` | Ajuda; qualquer tecla fecha |
| `q` ou `Ctrl-C` | Sai |

## As ferramentas MCP

O `turbid run` registra o `turbid mcp` como servidor MCP no Claude Code. Ele oferece:

| Ferramenta | Argumentos | O que faz |
| --- | --- | --- |
| `local_ask` | `prompt`, `backend` opcional | Uma pergunta autocontida para o modelo local. Com o vault ligado, a resposta se apoia em notas do vault, citadas. |
| `local_summarize` | `text` ou `path`, `focus` opcional | Resume um texto ou um arquivo do repositório. |
| `local_explore` | `question` | Um agente local vasculha o repositório com ferramentas só de leitura e responde citando `path:line`. |
| `browse`, `local_browse` | `steps`; `task` | Usam o seu Chrome, só com `features.navigate` ligado: veja [navigate.pt-BR.md](navigate.pt-BR.md). |
| `local_review` | `diff` ou `paths`, `checklist` opcional | Um agente local faz uma primeira revisão, um apontamento por linha. |

O `local_explore` e o `local_review` terminam a resposta com uma linha como
`— local:qwen3-8b, 2 steps, 840 ms`. Eles só aparecem enquanto `features.local_agents` está
ligado. Com `features.vault` ligado, as ferramentas de leitura do vault também aparecem, com os
próprios nomes.

Modelos locais pequenos às vezes escrevem uma chamada de ferramenta como texto em vez de uma
chamada de verdade, por exemplo `<tools>{"name": "glob", "arguments": {...}}</tools>`,
`<tool_call>...</tool_call>` ou um bloco `json` cercado com `{"name": ..., "arguments": ...}`.
O agente conserta essas chamadas (só para as ferramentas que ofereceu), executa e segue; o
rodapé então fica `— local:qwen3-8b, 3 steps, 1 repaired, 1200 ms`, onde `1 repaired` é
quantas chamadas de ferramenta foram recuperadas do texto. Uma chamada embutida que não é JSON
válido conta como chamada de ferramenta ruim (`escalation.max_bad_tool_calls`). O conserto
acontece dentro do agente, então não muda os traces: cada chamada ao modelo mantém o próprio
trace e veredito.

A ferramenta `grep` dos agentes responde num formato estruturado que economiza o contexto do
modelo local: os resultados ficam agrupados sob um cabeçalho `caminho:`, e depois de um
resultado o agente vê a definição onde ele está (a linha de `fn`, `class`, `def`, `function`,
`func`, método ou tipo menos indentada mais próxima acima dele, em arquivos Rust, Python,
JavaScript/TypeScript, Go, Java, C# e C/C++), repetida só quando muda:

```
src/cache.rs:
  2:     entries: Vec<u32>,
    in pub struct Cache { (L1)
  11:         self.entries.clear();
    in pub fn evict(&mut self) { (L10)
  (1 more matches on lines already shown)
src/load.py:
  1: def load(entries):
  2:     return [e for e in entries]
    in def load(entries): (L1)
```

Dentro de uma mesma execução do agente, um resultado numa linha que um `read` ou `grep` anterior
já devolveu não é mostrado de novo, só contado: a linha 7 de `src/cache.rs` já tinha sido lida
antes dessa busca. No máximo 200 resultados são mostrados.

Quando o daemon não está rodando, toda ferramenta responde
``turbid daemon is not running; start it with `turbid run` ``. Quando o trabalho local está
pausado, a resposta pede para o Claude fazer aquela etapa ele mesmo.

### Suas próprias ferramentas

Um manifesto de ferramenta é um arquivo TOML que declara mais uma ferramenta MCP respondida pelo
modelo local. O turbid carrega todo `*.toml` em `~/.config/turbid/tools/` e os caminhos listados
na chave `tools` do nível de cima:

```toml
name = "commit_msg"
description = "Write a commit message for a diff."
system = "You write Conventional Commits."         # opcional
prompt = "Write a commit message for:\n{{diff}}"   # {{param}} vira o argumento
params = [{ name = "diff", description = "The diff", required = true }]
agent = false                                      # true roda o loop de agente com `tools`
tools = []                                         # read, grep, glob, list, vault_search
```

## Toda chamada local fica registrada

```sh
turbid traces                          # as 20 chamadas mais recentes
turbid traces --origin local_explore --since 1h
turbid traces --json --limit 100
```

Filtros: `--origin`, `--target` (como `local:qwen3-8b`), `--verdict` (`ok`, `repaired`,
`failed`, `escalated`, `paused`) e `--since` (`30m`, `1h`, `2d`, `1w` ou milissegundos Unix).
Os traces guardam só metadados (tempo, tokens, veredito), nunca o texto do prompt ou da
resposta. Eles precisam do daemon rodando. No modo API key toda requisição que passa pelo proxy
também gera trace, com origem `proxy`; o `turbid why [id-do-trace]` explica para onde uma foi e
por quê.

## Plugins do Claude Code

| Comando | O que faz |
| --- | --- |
| `turbid plugins [list\|show <nome>]` | Seus plugins do Claude Code, onde cada um carrega, os servidores MCP e o tamanho ([claude-plugins.pt-BR.md](claude-plugins.pt-BR.md)) |
| `turbid plugins local\|claude\|mcp <nome> on\|off` | Carrega um plugin nos runs local-only ou com Claude, ou sobe os servidores MCP dele nos runs local-only |

## Comandos de roteamento (modo API key)

| Comando | O que faz |
| --- | --- |
| `turbid route pin <alvo> [--session S]` | Manda toda requisição (ou as de uma sessão) para um alvo, até `route auto` ou um restart do daemon |
| `turbid route auto [--session S]` | Volta a rotear pelas regras |
| `turbid why [id-do-trace]` | Explica para onde uma requisição foi e por quê (a mais recente, sem id) |
| `turbid probe <local:backend>` | Roda as probes de admissão contra um alvo local e mostra cada caso |
| `turbid probes` | O último scorecard de cada alvo testado |
| `turbid tune` | Roda o tuner agora |
| `turbid proposals [list\|show <id>\|approve <id>\|reject <id>]` | Revisa as propostas de config do tuner |

Todos precisam do daemon rodando. Os detalhes estão em
[api-key-mode.pt-BR.md](api-key-mode.pt-BR.md).

## Incidentes, auto-reparo e shadow replay

| Comando | O que faz |
| --- | --- |
| `turbid incidents [list\|show <id>\|dismiss <id>]` | Lista os incidentes (coisas que o turbid não soube tratar), mostra um com a fixture redigida, ou descarta um. Funciona sem daemon |
| `turbid improve [ids…] [--all] [--dry-run] [--yes]` | Rascunha um pull request de correção para um incidente com o Claude Code headless numa worktree separada; nunca faz merge |
| `turbid shadow <local:backend> --class <classe> [-n N]` | Reenvia requisições capturadas do Claude de uma classe para um alvo local e mostra o quanto ele concordou (precisa de `capture.enabled`) |
| `turbid shadow runs` | Todos os shadow runs, do mais novo para o mais antigo |

O `shadow` precisa do daemon rodando. Como cada um funciona, e o que fica guardado em disco,
está em [reliability.pt-BR.md](reliability.pt-BR.md).

## Aprendizados

O turbid pode registrar o que aprende como notas no seu vault, pela ferramenta `vault_learn` do
vault-mcp. Isso vem **desligado**: nada é gravado no vault até você definir

```toml
[vault]
learn = true
learn_domain = "turbid"   # o padrão: o domínio onde as notas ficam
```

Com `vault.learn` ligado, o turbid registra um aprendizado:

| Depois de | Título | Corpo |
| --- | --- | --- |
| `turbid proposals approve <id>` | `Turbid: <título da proposta>` | A justificativa, a contagem de evidências e o diff |
| `turbid probe <alvo>` de um modelo sem scorecard anterior | `Turbid: probe of <modelo> on <alvo>` | Quantos casos passaram, as classes para as quais ele pode ser roteado e uma linha por caso |
| `turbid improve` quando o Claude sai com 0 e imprime a URL de um pull request | `Turbid self-repair: <id do incidente> (<tipo>)` | O id, o tipo e a contagem do incidente, o branch e a URL do pull request |

Toda vez, o turbid primeiro pede ao vault-mcp uma prévia e mostra ela, depois pergunta
`file this learning in the vault? [y/N]`. Só `y` (ou `yes`) registra; com `--yes` naquele
comando ele registra sem perguntar. Quando o vault-mcp não está disponível ou não oferece
`vault_learn`, o turbid mostra um aviso e não registra nada; o comando em si já fez o trabalho
dele. O fallback só-leitura que busca direto em `vault.path` nunca grava: aprendizados precisam
do vault-mcp. Com `vault.learn` ligado, o
`turbid doctor` pede uma prévia ao vault-mcp para ver se ele aceita aprendizados. Um
`learn_domain` que ainda não existe no vault é criado com a primeira nota.

## Config do repositório e confiança

Um repositório pode ter um `.turbid.toml` (procurado do diretório atual para cima). Rotas, modo
e features dele valem na hora. Chaves que executam código ou abrem conexões (`backends`,
`agents`, `tools`, `vault`, `plugins`) são ignoradas até você confiar no arquivo:

```sh
turbid trust      # confia no .turbid.toml encontrado daqui para cima
turbid untrust    # revoga a confiança
```

Os dois aceitam um caminho opcional para o arquivo ou o diretório dele. A confiança fica presa
ao conteúdo do arquivo: se ele mudar, confie de novo.

## Features

Cada recurso é um liga/desliga:

```sh
turbid feature                       # lista todas, o estado e a camada que definiu cada uma
turbid feature vault off             # grava no config.toml e aplica na hora se houver daemon
turbid feature local_agents off --session-only   # só no daemon em execução, até ele reiniciar
```

O `feature <nome> on|off` edita o `~/.config/turbid/config.toml` preservando os comentários e
as outras chaves. O `--session-only` precisa de um daemon rodando. A lista completa está em
[configuration.pt-BR.md](configuration.pt-BR.md).

## O daemon

| Comando | O que faz |
| --- | --- |
| `turbid daemon` | Roda o daemon em primeiro plano |
| `turbid daemon status` | Mostra se há um daemon rodando e os backends dele (`--json` para tudo) |
| `turbid daemon stop` | Pede para ele terminar o que está em andamento e sair |

### systemd

Sem systemd, o próprio `turbid run` sobe e supervisiona o daemon. Para o systemd subir o daemon
na primeira conexão (socket activation):

```sh
turbid init --systemd                       # ou `turbid doctor --fix`
systemctl --user enable --now turbid.socket
```

O turbid instala as units e mostra esse comando; ele nunca habilita, sobe nem para uma unit.
Com `features.socket_activation` ligada (o padrão), o `turbid run` pergunta ao
`systemctl --user is-active turbid.socket` se o socket está ativo antes de subir um daemon
próprio; com `turbid feature socket_activation off` ele nunca roda o `systemctl`. Com o socket
ativo, o `turbid daemon stop` derruba o daemon só até a próxima conexão; o
`systemctl --user stop turbid.socket` mantém ele parado.

## Arquivos

| O quê | Onde |
| --- | --- |
| Config do usuário | `~/.config/turbid/config.toml` |
| Manifestos de ferramentas | `~/.config/turbid/tools/` |
| Traces, confianças, incidentes, log do daemon | `~/.local/share/turbid/` |
| Incidentes | `incidents/` em `~/.local/share/turbid/`, um arquivo JSON cada |
| Capturas (só com `capture.enabled`), shadow runs | `captures/<classe>/` (arquivos 0600) e `shadow_runs.json` em `~/.local/share/turbid/` |
| O plugin do Claude Code que o `turbid run` carrega | `claude-plugin/` em `~/.local/share/turbid/` |
| Plugins | Onde o `[plugins]` apontar; `~/.config/turbid/plugins/` é um bom lugar |
| Scorecards das probes, propostas do tuner, impressões digitais do conteúdo só-local | `scorecards.json`, `proposals/` e `fingerprints.db` em `~/.local/share/turbid/` |
| Socket de controle | `$XDG_RUNTIME_DIR/turbid/turbid.sock`, ou `~/.local/share/turbid/run/turbid.sock` quando `XDG_RUNTIME_DIR` não está definido |
| Arquivo de pid do daemon (`pid` no `turbid daemon status --json`) | `turbid.pid` ao lado do socket de controle |

Defina `TURBID_HOME` para colocar tudo isso dentro de uma pasta só. No Windows, tudo fica em
`%APPDATA%\turbid\`: veja [windows.pt-BR.md](windows.pt-BR.md#onde-ficam-os-arquivos).

## Resolvendo problemas

Comece pelo `turbid doctor`: ele cobre a maioria dos problemas e mostra a correção de cada um.

- **O `init` não acha servidor.** Suba o Ollama ou o llama.cpp, ou passe
  `--detect-url http://host:porta`.
- **Respostas cortadas ou o agente se perde.** O contexto servido é pequeno demais. O `doctor`
  avisa abaixo de 16384 tokens; aumente o `OLLAMA_CONTEXT_LENGTH` ou o `num_ctx` do Modelfile
  (Ollama) ou o contexto do servidor, e deixe o `context` do backend sem valor para o Turbid
  acompanhar.
- **O Claude Code fala com o endpoint errado.** Tire o `ANTHROPIC_BASE_URL` do
  `~/.claude/settings.json`; o `doctor` mostra a linha exata.
- **`claude` não encontrado.** Instale o Claude Code ou aponte `TURBID_CLAUDE_BIN` para ele.
- **As ferramentas dizem que o daemon não está rodando.** Abra o Claude Code pelo `turbid run`,
  ou rode `turbid daemon` num terminal.
- **Você não usa vault.** `turbid feature vault off` cala o aviso do vault.
- **Problemas no modo API key.** Veja a lista de problemas em
  [api-key-mode.pt-BR.md](api-key-mode.pt-BR.md#resolvendo-problemas).
- **O Claude Code recebeu um `overloaded_error` e depois o Claude respondeu.** O stream guard
  barrou uma resposta local ruim e escalou; `turbid why` e `turbid incidents` mostram o que
  aconteceu. Veja [reliability.pt-BR.md](reliability.pt-BR.md#escalonamento-e-cool-off).
- **Um turno local está lento.** O `turbid why` mostra se o backend teve que processar o prompt
  inteiro de novo, e por quê (`prefix cache miss: system_changed, …`); veja
  [reliability.pt-BR.md](reliability.pt-BR.md#cache-de-prefixo).
- **Mais detalhes.** Acrescente `--verbose` a qualquer comando para ver logs de debug no stderr.

## Desempenho

O custo do próprio Turbid (a latência que o proxy acrescenta, o crescimento de memória ao longo
de um dia, o tempo de partida da CLI) é medido por um benchmark que o CI roda para barrar
regressões. Como rodar e como atualizar a referência está em
[bench/README.pt-BR.md](../bench/README.pt-BR.md).
