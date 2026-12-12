# Chat do Turbid: validação C2 (comandos, sessões, troca de rota, painéis)

Data: 2026-12-12. Branch `claude/project-thread-faflvv`. Tasks 6–8 de
`docs/plans/2026-12-12-turbid-chat.md`.

## O que o C2 traz

- **Menu `/`.** Os comandos do Turbid (`/model`, `/permissions`, `/resume`, `/route`, `/clear`,
  `/help`) primeiro, depois todo comando que o `initialize` do Claude Code informa (built-ins,
  comandos do usuário, skills de plugins com o plugin como tag). Busca fuzzy em nomes e aliases
  (nucleo), com match exato e prefixo primeiro. Setas movem, Tab completa, Enter executa (ou
  completa quando o comando pede argumentos), Esc fecha. Qualquer outro `/comando` vai para o
  Claude Code como digitado.
- **Seletores** de modelo (`set_model`), modo de permissão (`set_permission_mode`), rota e sessão,
  com filtro ao digitar.
- **Sessões e `/resume`.** Lista `~/.claude/projects/<slug>/*.jsonl` (ou em
  `$CLAUDE_CONFIG_DIR`), as 50 mais recentes: título, última mensagem, idade, rota. Links não são
  seguidos; arquivos acima de 32 MiB não são lidos. O texto da sessão escolhida volta para a tela.
- **Troca de rota** (`/route`, Ctrl+T) com a regra de privacidade aprovada:
  - local → Claude: chat e sessão novos, sem `--resume`, as mensagens não enviadas do chat antigo
    são descartadas, o transcript local é guardado atrás de uma nota de uma linha, e um aviso diz
    que nada foi enviado.
  - Claude → local e local → local: a mesma sessão continua (`--resume`).
  - Uma execução só-local (`turbid run --local`) nunca oferece o Claude, e o CLI se recusa a
    preparar o Claude para ela mesmo se pedido.
  - Mensagens digitadas enquanto a nova rota sobe ficam na fila dela, nunca vão para o processo
    antigo.
- **Quais sessões podem ir para o Claude.** O journal agora registra toda rota em que uma sessão
  rodou (`session_routes`). Sessão que rodou numa rota local uma vez só é retomada numa rota local.
  Sessão que o chat do Turbid não iniciou mas cujo arquivo mostra `provider: customEndpoint`
  (qualquer execução via proxy, local ou não) é tratada como possivelmente local: só é retomada
  numa rota local, e não pode ser escolhida quando não há nenhuma habilitada.
- **Plan mode.** `ExitPlanMode` mostra o plano em markdown sob "Ready to code?" com: aceitar edições
  automaticamente (allow + `acceptEdits`), aprovar edições manualmente (allow + `default`),
  continuar planejando (deny, fica em plan mode; também Esc).
- **Todos.** O último `TodoWrite` de nível superior aparece ao lado do transcript com 120 colunas
  ou mais, e como "☐ N todos" na barra de status abaixo disso. Os todos de um subagente não
  substituem a lista principal.
- **F2** abre as telas de gestão do Turbid (as mesmas do `turbid tui`) dentro do chat; q, F2 ou
  Ctrl+C voltam para o chat.
- **Rewind.** Esc duas vezes com o input vazio e ocioso lista as mensagens anteriores (mais recente
  primeiro); escolher uma envia `rewind_files` para ela.

## Checagens

| Checagem | Resultado |
|---|---|
| `cargo test --workspace` | 944 passaram, 0 falharam |
| `cargo clippy --workspace --all-targets -D warnings`, `cargo fmt --check` | limpos |
| Testes novos | `tests/commands.rs` (8), `tests/route.rs` (7), `tests/sessions.rs` (6), `tests/panels.rs` (6), testes unitários de `commands` (4), CLI `a_local_only_run_never_prepares_claude_and_lists_no_claude_route`, engine `a_fresh_relaunch_drops_any_resume_from_the_command_line`, journal `a_session_remembers_every_route_it_ran_on` |
| Execução em PTY, claude 2.1.346 real contra uma API mock (100×30) | o menu `/` listou os comandos do Claude Code; `/comp` filtrou para `/compact` e `/autocompact`; `/model` abriu o seletor com os 5 modelos do `initialize`; `/route local` sem backend foi recusado com mensagem; F2 mostrou as telas de gestão e q voltou; Ctrl+C duas vezes saiu com status 0 |

## Encontrado e corrigido na validação

- `ratatui::Terminal::clear` pergunta ao terminal a posição do cursor. A thread que lê as teclas do
  chat engolia a resposta, a consulta estourava o tempo e o chat **saía com erro**. Isso afetava o
  F2 e, desde o C1, a volta do Ctrl+Z. Agora o chat limpa a tela com um escape simples e começa um
  buffer novo. Visto na execução em PTY, corrigido, PTY verde.

## Desvios do plano

- **O rewind mantém o transcript.** `rewind_files` restaura só os arquivos; o Claude Code ainda tem
  a conversa posterior. Cortar o transcript mostraria uma conversa que o Claude não tem, então o
  chat mantém e avisa (`/clear` para começar do zero).
- **O transcript local é guardado, não fica expansível.** Uma nota de uma linha o substitui.
- **O F2 roda o próprio loop das telas de gestão** no terminal e nas teclas do chat, em vez de uma
  função de desenho chamada pelo loop do chat. Mesmas telas, sem uma segunda cópia da lógica. Os
  eventos do motor esperam enquanto elas estão abertas.
- **O teste de rewind é no nível do estado** (o efeito enviado), não contra o `fake-claude`: esse
  binário pertence ao crate do motor. O motor já testa que control requests chegam ao Claude Code e
  as respostas voltam.
- **A árvore de subagentes** já existia no C1 (filhos aninhados no card do Task, recolhidos,
  Ctrl+O expande); o C2 não traz código novo para ela.

## Não verificado

- Um turno com modelo real (sem login do Claude no sandbox).
- `/resume` contra arquivos de sessão reais escritos por um Claude Code logado; o formato é o
  gravado do claude 2.1.346 contra o mock.
- O valor de `provider` que o Claude Code grava numa execução direta por assinatura (assumido
  diferente de `customEndpoint`; só `customEndpoint` foi visto).

## Phase gate (C2)

A primeira rodada do gate **falhou**: dois revisores acharam, de forma independente, que uma
mensagem na fila de uma rota local podia chegar ao Claude. Corrigido, cada item com um teste que
falha quando o fix é revertido (12 mutações, todas vermelhas):

- **Grave.** Mensagens digitadas enquanto uma rota subia ficavam na fila durante a troca para o
  Claude e eram enviadas a ele quando conectava. Agora todo relançamento para uma conversa nova
  descarta a fila (com aviso).
- **Grave.** Antes da primeira rota conectar (ou depois de falhar), a rota era um marcador que o
  `/clear` mapeava para o Claude e o Ctrl+T tratava como não local. Agora o marcador vira a rota
  padrão, e toda rota que não se sabe ser o Claude conta como local para a regra de privacidade.
- Uma troca ainda subindo não podia ser desfeita ("Already on …"); agora a comparação é com a
  rota que está subindo.
- Uma troca que falhava deixava o chat enfileirando para sempre; agora ele fica na rota antiga,
  avisa e descarta o que foi digitado para a nova.
- Uma sessão que o chat só viu no Claude mas cujo arquivo cita um endpoint customizado
  (continuada localmente fora do chat) podia ser retomada no Claude; agora conta como talvez local.
- Depois do `/resume`, o id de um eco podia cair numa mensagem do histórico e o rewind usava o
  ponto errado.
- O nome de pasta do Claude Code troca todo caractere não alfanumérico (por unidade UTF-16) e
  corta caminhos longos com um hash; o `/resume` usava uma regra mais estreita e não achava essas
  pastas.
- Itens desabilitados nos seletores aparecem com "(unavailable)", visíveis sem cor, e escolher um
  explica o motivo. Sem `HOME` nem `CLAUDE_CONFIG_DIR`, nenhuma sessão é listada.
- Testes novos também cobrem os helpers de geração e id do chat, a consulta ao journal ao listar
  sessões, o limite de tamanho, "continuar planejando" pela escolha, Esc simples e o desenho do
  menu e dos seletores.

Refutado: descartar os prompts do processo antigo ao relançar não é alcançável por teclas (um
prompt captura todas), então fica como defesa sem teste próprio. Ainda não verificado: F2 e
Ctrl+Z dentro do tmux e no console do Linux; a ordem entre aprovar o `ExitPlanMode` e a troca de
modo do próprio Claude Code com um modelo real.
