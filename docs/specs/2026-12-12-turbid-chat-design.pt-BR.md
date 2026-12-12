# Turbid chat: a interface de conversa própria do Turbid

12 dez 2026 · Andrey M. · Status: rascunho para revisão

`turbid run` abre o chat em tela cheia do próprio Turbid, desenhado em ratatui. O trabalho de
agente continua com o Claude Code: o Turbid o dirige em modo headless via stream-json, então login
de assinatura, plugins, skills, servidores MCP e tools nativas continuam funcionando. A TUI do
próprio Claude Code fica disponível em `turbid run --claude-ui`.

Isto substitui a decisão de UI de 2026-12-10 ("o chat é o próprio Claude Code, mais hooks do
Turbid e uma TUI de gestão separada"). A TUI de gestão (`turbid tui`) continua e passa a ser
acessível de dentro do chat.

## Decisões fechadas (Andrey, 2026-12-12)

| Tema | Decisão |
| --- | --- |
| Motor | A TUI do Turbid é um frontend sobre `claude -p --input-format stream-json --output-format stream-json`. Sem loop de agente próprio |
| Alternativa | `turbid run` abre o chat do Turbid; `turbid run --claude-ui` abre a TUI do Claude Code como o `turbid run` faz hoje |
| Escopo da v1 | Paridade quase total: streaming, aprovação de tools, diffs, slash commands e skills de plugins, sessões e resume, troca de rota Claude/local dentro do chat, menções `@` a arquivos, imagens coladas, modo plan, lista de todos, subagents visíveis, busca no histórico |
| Barra de qualidade | "Acima de AAA" = metas medidas em três eixos (velocidade, visual, robustez), cada uma garantida por um teste no CI |

## O que foi verificado (claude 2.1.346, no sandbox, 2026-12-12)

- [Certain] `-p --input-format stream-json --output-format stream-json --verbose` aceita mensagens
  de usuário no stdin e emite `system/init`, `system/status`, `assistant`, `result` e eventos de
  hook como linhas JSON. `--include-partial-messages` acrescenta linhas `stream_event` por token.
- [Certain] O protocolo de controle existe. Um `initialize` responde com 125 slash commands (42
  marcados `builtin`, o resto skills e comandos de plugin, cada um com nome, descrição, dica de
  argumento e aliases), a lista de agents, a lista de modelos com níveis de effort, o modo de
  permissão atual, output styles e uma lista de capacidades.
- [Certain] `--permission-prompts host` faz o Claude Code mandar cada pedido de permissão ao host
  como um control request `can_use_tool`. O binário também trata `interrupt`,
  `set_permission_mode`, `set_model`, `get_context_usage`, `rewind_files` e `mcp_status`.
- [Certain] Comandos só interativos como `/login`, `/resume`, `/permissions` e `/agents` não estão
  na lista headless. O Turbid precisa ter versões próprias dos que a v1 usa.
- [Guessing] Se uma menção `@caminho` dentro de uma mensagem stream-json é expandida pelo Claude
  Code. A tarefa C3.1 confere isso primeiro; se não for, o Turbid lê o arquivo e anexa ele mesmo.
- Não dá para verificar aqui: um turno real de modelo (o sandbox não tem login do Claude). Os testes
  de contrato usam transcrições gravadas do binário real; um job de CI as reproduz contra o
  `claude` real quando há chave.

## Arquitetura

```
 terminal ── turbid-chat (estado + views) ── turbid-engine (driver) ── claude -p (stream-json)
                    │                              │                        │
                    └── turbid-tui (tema, gestão)  └── journal (SQLite)     └── ANTHROPIC_BASE_URL
                                                                                → daemon turbid (api-key
                                                                                  ou local-only)
```

Três camadas, cada uma testável sozinha:

1. **`turbid-engine`** (crate nova, sem código de terminal). Inicia e supervisiona o processo
   `claude`, escreve linhas JSON no stdin, lê e interpreta o stdout, casa control requests e
   respostas por `request_id` e expõe um fluxo tipado `EngineEvent` e um `EngineHandle` com
   `send_user`, `interrupt`, `answer_permission`, `set_mode`, `set_model`, `restart_with`. Os tipos
   do protocolo têm fallback `#[serde(other)]`, então evento ou campo desconhecido nunca quebra o
   parse.
2. **`turbid-chat`** (crate nova). A máquina de estados do chat (modelo da transcrição, editor de
   entrada, modais, painéis) e suas views ratatui: markdown, syntax highlight, diffs, cards de
   tool, árvore de subagents, painel de todos, pickers. `update(estado, msg) -> efeitos` puro,
   então cada comportamento é teste unitário e cada view é snapshot `insta`.
3. **`turbid-cli`**. `turbid run` monta um `LaunchPlan` (env, args, dirs de plugin, arquivo de
   settings e token do proxy que o `run.rs` já calcula) e entrega ao chat ou ao lançamento
   interativo atual (`--claude-ui`). Extrair o `LaunchPlan` é o único refactor de código existente;
   os dois caminhos o compartilham, então as regras de rota e de vazamento ficam idênticas.

`fake-claude`, um binário de teste em `turbid-engine`, reproduz cenários JSONL roteirizados
(incluindo control requests, crashes, streams lentos e linhas malformadas). Todo teste e benchmark
roda contra ele; nenhum precisa de rede nem de login.

## Mapa de recursos

| Recurso | Como funciona |
| --- | --- |
| Streaming | Deltas de `stream_event` entram no bloco vivo; o texto é refeito de forma incremental e só o bloco final é redesenhado |
| Aprovação de tools | `can_use_tool` abre um modal: permitir uma vez, permitir e lembrar (devolve as `permission_suggestions` do próprio CLI como `updatedPermissions`), negar com motivo opcional. Edit/Write/MultiEdit mostram o diff no modal |
| Diffs | Unificado ou lado a lado (conforme a largura), destaque por palavra, cores de sintaxe; recolhido na transcrição depois de aprovado |
| Slash commands | Menu preenchido pelo `initialize`; busca fuzzy por nome e alias; skills e comandos de plugin aparecem com a tag do plugin. Enviados como texto. Os só-interativos são nativos: `/model` (`set_model`), `/permissions` e modo plan (`set_permission_mode`), `/resume` (picker abaixo), `/route` |
| Sessões e resume | Picker sobre os arquivos de sessão do próprio Claude Code para este diretório (`~/.claude/projects/<slug>/*.jsonl`): título, última mensagem, idade, rota. Abrir um relança com `--resume <id>` |
| Troca de rota | `/route claude` ou `/route local[:backend]`, também Ctrl+T. Trocar relança o processo com o novo `LaunchPlan`, ver a regra abaixo |
| Menções `@` | Picker de arquivos (respeita gitignore, fuzzy). Insere `@caminho`; cai para bloco de arquivo anexado se a C3.1 mostrar que não há expansão |
| Imagens coladas | Paste de um caminho de imagem ou imagem da área de transferência (Wayland e X11), enviada como bloco `image`. Miniatura simbólica na entrada |
| Modo plan | Shift+Tab alterna os modos de permissão como no Claude Code. A aprovação do `ExitPlanMode` mostra o plano em markdown com aprovar ou continuar planejando |
| Lista de todos | Entradas da tool `TodoWrite` alimentam um painel lateral (recolhível, vai para a barra de status em telas estreitas) |
| Subagents | Mensagens com `parent_tool_use_id` ficam aninhadas no card da `Task`, em árvore recolhível com status ao vivo |
| Busca no histórico | Ctrl+R na entrada busca prompts anteriores (todas as sessões); `/` no modo transcrição busca na conversa |
| Interromper | Esc manda `interrupt`; um segundo Esc com a entrada vazia oferece rewind (`rewind_files`) |
| Gestão | F2 abre as views da TUI de gestão (rotas, tráfego, probes, incidentes) como sobreposição |

### Troca de rota e privacidade (a regra a conferir)

O endpoint do processo é fixo no lançamento, então trocar de rota o reinicia com `--resume` sob o
outro `LaunchPlan`. Isso mandaria a conversa inteira para a nova rota. A regra:

- **Claude → local** leva o histórico (ele só sai menos da máquina).
- **Local → Claude nunca leva o histórico.** Começa uma sessão Claude nova e mostra um aviso
  dizendo isso. Mantém a garantia de 2026-12-11 de que nada de uma sessão local fixada chega à
  Anthropic. Não há opção "levar mesmo assim" na v1.

## Metas de qualidade (cada uma é um teste no CI)

**Velocidade** (medida com `fake-claude` num pseudo-terminal, no runner do CI, p95 de 20 execuções)

| Meta | Limite |
| --- | --- |
| Primeiro frame depois de `turbid run` | abaixo de 50 ms. A entrada já funciona; mensagens digitadas ficam na fila até o processo estar pronto |
| Tecla até frame com 5.000 tokens/s chegando | abaixo de 16 ms p99 |
| Tempo de frame rolando uma transcrição de 10.000 mensagens | abaixo de 16 ms (só as linhas visíveis são diagramadas) |
| Memória residente do `turbid` com essa transcrição | abaixo de 60 MB |

**Visual**

- Snapshot de cada widget em 80×24, 120×40 e 200×60, mais `NO_COLOR`.
- Cores só via tokens do tema (teal local, âmbar Claude, do canvas de design); um teste falha se
  houver cor literal fora de `theme.rs`.
- Checklist de paridade de markdown (títulos, listas, tabelas, blocos de código, links, citações)
  em snapshots.

**Robustez**

- Journal: toda mensagem do usuário é gravada no SQLite antes de ser enviada e marcada quando o
  Claude Code a ecoa (`--replay-user-messages`). Se o processo morrer, o supervisor o reinicia com
  `--resume` e reenvia o que não foi ecoado. Teste: matar o `fake-claude` no meio do stream em 20
  pontos aleatórios; zero mensagens perdidas ou duplicadas.
- Terminal sempre restaurado: panic hook, SIGTERM, SIGHUP, Ctrl+Z/fg. Testado num PTY.
- Fuzzing do parser (proptest com linhas aleatórias e truncadas); evento desconhecido vira uma linha
  apagada "evento não suportado", nunca um crash.
- Testes de contrato: transcrições gravadas do claude 2.1.346 precisam ser lidas sem campo
  desconhecido nos tipos de que o Turbid depende. `turbid doctor` avisa quando o `claude` instalado
  está fora da faixa de versões testada.

## Fases

Cada fase termina com testes, phase gate, relatório de validação em `docs/validation/` (EN +
PT-BR) e squash merge, como em M1–M3.

- **C0 Motor.** `turbid-engine`: tipos do protocolo, driver, correlação de controle, journal,
  supervisor, `fake-claude`, testes de contrato. `LaunchPlan` extraído do `run.rs`.
- **C1 Chat básico.** `turbid-chat` com streaming, markdown e highlight, editor de entrada,
  interrupção, modal de aprovação, diffs, barra de status. `turbid run` passa a abrir o chat;
  entra o `--claude-ui`.
- **C2 Recursos de agente.** Menu de slash commands e comandos nativos, picker de sessões e resume,
  troca de rota com a regra de privacidade, modo plan, painel de todos, árvore de subagents,
  sobreposição de gestão no F2.
- **C3 Entrada e gates.** Menções `@`, imagens coladas, busca no histórico, depois os gates de
  velocidade, visual e robustez ligados no CI, docs (EN + PT-BR), relatório de validação.

## Fora da v1

Mouse além de rolagem, vários chats em abas, UI web ou desktop, loop de agente próprio do Turbid,
voz, e levar histórico local para o Claude.

## Riscos

- [Likely] O protocolo stream-json muda entre versões do Claude Code. Mitigação: tipos tolerantes,
  testes de contrato com transcrições gravadas, checagem de versão no doctor, `--claude-ui` como
  saída.
- [Likely] O Claude Code leva segundos para iniciar (carrega plugins e servidores MCP). A meta de
  50 ms é para o primeiro frame do Turbid, não para o Claude Code ficar pronto; a barra de status
  mostra o estado de boot do processo.
- [Guessing] Imagem da área de transferência no Wayland precisa do `wl-paste`; sem ele só caminhos
  de imagem funcionam.
