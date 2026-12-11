# Usando o turbid

> [Read in English](usage.md)

Este guia mostra como instalar o turbid, apontá-lo para um servidor de modelos local e usá-lo
com o Claude Code. Todas as chaves de configuração estão em
[configuration.pt-BR.md](configuration.pt-BR.md). Para rotear cada requisição do Claude Code
para um modelo local ou para o Claude com uma API key da Anthropic, veja
[api-key-mode.pt-BR.md](api-key-mode.pt-BR.md).

## O que você precisa

- Linux e um toolchain Rust (1.97 ou mais novo) para compilar o turbid.
- Um servidor de modelos local: [Ollama](https://ollama.com) em `http://127.0.0.1:11434` ou um
  servidor llama.cpp em `http://127.0.0.1:8080`, com pelo menos um modelo baixado.
- O [Claude Code](https://docs.anthropic.com/en/docs/claude-code), logado com a sua assinatura.
  O turbid abre o Claude Code para você e nunca mexe no login dele.

## Instalação

```sh
cargo install --path crates/turbid-cli
```

Isso compila o binário `turbid` em `~/.cargo/bin`.

## Configuração inicial: `turbid init`

```sh
turbid init
```

O `init` procura o Ollama em `127.0.0.1:11434` e o llama.cpp em `127.0.0.1:8080`, escolhe o
maior modelo que encontrar (um modelo já carregado tem preferência) e cria
`~/.config/turbid/config.toml` com um backend e os agentes `explore` e `review` ligados a ele.
Cada bloco do arquivo vem comentado.

| Flag | O que faz |
| --- | --- |
| `--yes`, `-y` | Aceita o servidor e o modelo detectados sem perguntar |
| `--detect-url <URL>` | Procura este servidor em vez dos dois endereços padrão |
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
  `OLLAMA_CONTEXT_LENGTH` ou o `context` do backend) e se `OLLAMA_NUM_PARALLEL` bate com `slots`;
- a GPU e qualquer outro processo que a esteja ocupando;
- o `claude` no `PATH` e a versão dele;
- um `ANTHROPIC_BASE_URL` em `~/.claude/settings.json`, que conflita com o modo assinatura;
- o vault-mcp, quando `features.vault` está ligado;
- o daemon, e se as units do systemd estão instaladas;
- no modo API key (`auth = "api-key"`): se a variável da API key está definida, se o proxy está
  escutando e se todo alvo local usado nas rotas tem um scorecard recente.

Ele sai com código 1 quando alguma linha é uma falha. Todo aviso ou falha que tem uma correção
segura mostra essa correção numa linha `fix:` logo abaixo. O `turbid doctor --fix` oferece as
correções uma a uma, com um prompt y/N, e o `turbid doctor --fix --yes` aplica todas. As
correções seguras são: criar uma config inicial, gravar o contexto servido na config do backend,
confiar num arquivo do repositório (depois de mostrar o conteúdo dele) e instalar as units do
systemd. O `doctor` nunca edita o `~/.claude/settings.json`; nesse conflito ele mostra a linha
exata que você deve remover.

## Abrindo o Claude Code com o turbid: `turbid run`

```sh
turbid run
turbid run -- --resume <id-da-sessão>   # tudo depois de `--` vai para o claude sem mudança
```

Use `turbid run` onde você digitaria `claude`. Ele:

1. conecta ao daemon do turbid, ou sobe um em segundo plano (o log dele vai para
   `~/.local/share/turbid/daemon.log`);
2. gera uma config MCP que registra o `turbid mcp` e um arquivo de settings que define a status
   line do turbid;
3. abre o `claude` com esses arquivos e com a skill de delegação anexada ao system prompt (isso
   é pulado quando `features.local_agents` está desligado);
4. reinicia o daemon se ele morrer enquanto o Claude Code está aberto, e registra um incidente
   quando isso acontece;
5. sai com o mesmo código de saída do Claude Code. O daemon continua rodando; o
   `turbid daemon stop` encerra ele.

O `claude` vem do `PATH`, ou de `TURBID_CLAUDE_BIN` quando essa variável está definida.
O `turbid run --dry-run` mostra a linha de comando exata do `claude` e os dois arquivos gerados,
sem iniciar nem gravar nada.

O `turbid run --api-key` (ou `auth = "api-key"` na config) abre o Claude Code no modo API key:
ele fala com o proxy do turbid, que manda cada requisição para um modelo local ou para o Claude
conforme as suas rotas. Veja [api-key-mode.pt-BR.md](api-key-mode.pt-BR.md).

A status line no rodapé do Claude Code mostra se o daemon do turbid responde, o backend local,
quantas chamadas locais rodaram hoje e quanto elas economizaram (estimativa). Quando nenhum
daemon responde, ela mostra `turbid: no daemon`.

## O painel: `turbid`

Rode `turbid` sem comando para abrir a TUI. Ela tem quatro telas: Overview (backends, o
endereço do proxy e os pins ativos), Traffic (requisições, com a regra e o motivo da
selecionada), Probes (aprovação ou falha de cada alvo local por classe, e a idade) e Proposals
(as propostas do tuner, com a justificativa, a evidência e o diff da selecionada).

| Tecla | Ação |
| --- | --- |
| `1` / `2` / `3` / `4` | Overview / Traffic / Probes / Proposals |
| `Tab` / `Shift-Tab` | Próxima tela / tela anterior |
| `↑` `↓` ou `j` `k` | Seleciona uma requisição (Traffic) |
| `PgUp` `PgDn`, `Home` `End` ou `g` `G` | Pula pela lista (Traffic) |
| `/` | Filtra requisições (Traffic); `Enter` mantém o filtro, `Esc` limpa |
| `↑` `↓` | Seleciona um alvo (Probes) ou uma proposta (Proposals) |
| `r` | Roda de novo as probes do alvo selecionado (Probes) |
| `a` / `x`, depois `y` | Aprova / rejeita a proposta aberta selecionada (Proposals); qualquer outra tecla cancela |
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
| Scorecards das probes, propostas do tuner, impressões digitais do conteúdo só-local | `scorecards.json`, `proposals/` e `fingerprints.db` em `~/.local/share/turbid/` |
| Socket de controle | `$XDG_RUNTIME_DIR/turbid/turbid.sock`, ou `~/.local/share/turbid/run/turbid.sock` quando `XDG_RUNTIME_DIR` não está definido |
| Arquivo de pid do daemon (`pid` no `turbid daemon status --json`) | `turbid.pid` ao lado do socket de controle |

Defina `TURBID_HOME` para colocar tudo isso dentro de uma pasta só.

## Resolvendo problemas

Comece pelo `turbid doctor`: ele cobre a maioria dos problemas e mostra a correção de cada um.

- **O `init` não acha servidor.** Suba o Ollama ou o llama.cpp, ou passe
  `--detect-url http://host:porta`.
- **Respostas cortadas ou o agente se perde.** O contexto servido é pequeno demais. O `doctor`
  avisa abaixo de 16384 tokens; aumente o `OLLAMA_CONTEXT_LENGTH` (Ollama) ou o contexto do
  servidor e depois ajuste o `context` do backend.
- **O Claude Code fala com o endpoint errado.** Tire o `ANTHROPIC_BASE_URL` do
  `~/.claude/settings.json`; o `doctor` mostra a linha exata.
- **`claude` não encontrado.** Instale o Claude Code ou aponte `TURBID_CLAUDE_BIN` para ele.
- **As ferramentas dizem que o daemon não está rodando.** Abra o Claude Code pelo `turbid run`,
  ou rode `turbid daemon` num terminal.
- **Você não usa vault.** `turbid feature vault off` cala o aviso do vault.
- **Problemas no modo API key.** Veja a lista de problemas em
  [api-key-mode.pt-BR.md](api-key-mode.pt-BR.md#resolvendo-problemas).
- **Mais detalhes.** Acrescente `--verbose` a qualquer comando para ver logs de debug no stderr.
