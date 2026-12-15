# Chat do Turbid: validação C4 (redesenho visual, direção C+ e painel P2)

Data: 2026-12-13. Branch `claude/project-thread-faflvv`, PR #19. Plano:
`docs/plans/2026-12-13-turbid-chat-c4-visual.md`. Guia: [docs/chat.pt-BR.md](../chat.pt-BR.md).

## O que o C4 traz

- Linha do tempo: um separador por turno (número, rota, duração, custo ou `free`), um trilho na
  cor da rota de cada turno, cursor durante o streaming, markdown renderizado com código em linha
  destacado.
- Dobras: ferramentas terminadas e sessões anteriores viram uma linha; Alt+↑/↓, Enter, Esc; uma
  edição mostra o diff quando aberta; um resultado de busca abre a dobra.
- Cabeçalho (projeto, branch, sessão, tokens, tempo, custo) e barra de status em blocos (rota,
  modelo, modo, medidor de contexto, estado, dicas).
- Coluna da direita P2: caixas de plano, rotas, ritmo e contexto; largura ajustável com Alt+, /
  Alt+., escondida com Alt+P, arrastável com o mouse, salva em `chat-layout.json` (0600, escrito
  via arquivo temporário; link ou arquivo acima de 4 KiB é ignorado).

## Aceite

| Item | Provado por |
|---|---|
| A1 separadores | testes de separador em `visual.rs`, snapshots |
| A2 trilho e sessões anteriores | `the_rail_takes_the_colour_of_the_route_each_turn_ran_on`, testes de dobra em `route.rs` |
| A3 markdown | `gate_inline_code_is_highlighted_or_bold_without_colour`, testes de markdown |
| A4 dobra de ferramentas | testes de grupo, `gate_alt_up_and_down_walk_the_groups_and_a_fold_closes_again` |
| A5 cursor | `gate_the_cursor_takes_the_local_colour_too` |
| A6 barra de status | testes de status, `gate_narrow_status_keeps_the_hint_whatever_else_is_on_it` |
| A7 cabeçalho e coluna | `the_right_column_shows_plan_routes_pace_and_context_in_boxes`, testes de layout |
| A8 NO_COLOR e metas | `without_colour_every_distinction_still_reads`, theme lint, `chat-gates` |

## Phase gate

Quatro lentes (corretude, segurança/privacidade, multiplataforma, qualidade dos testes) e três
rodadas de refutação, cada uma por um agente independente, a partir do código, no seu próprio
worktree.

- **Lentes**: 19 achados, nenhum high. Todos corrigidos com um teste que falhou antes e prova de
  mutação (reverter a correção deixa o teste vermelho).
- **Refutação 1**: confirmou 8 correções, refutou 2 (dica cortada em 80 colunas; Result antigo
  caindo no turno enfileirado) e achou **1 high**: o eco do motor local durante uma troca podia
  ligar o uuid dele à mensagem enfileirada para o Claude, e um rewind mandaria um id local ao Claude.
- **Refutação 2**: provou com `fake-claude` que as linhas do filho antigo chegam *depois* que a
  nova rota conecta (o motor as drena no relaunch). **High**: um pedido de permissão do filho local
  podia ser respondido para o novo filho Claude com o input local. Correção: o motor emite
  `Switched` quando solta o filho antigo; até lá o chat descarta as linhas dele (só ecos da mesma
  sessão ficam) e nenhuma pergunta antiga sobrevive ao attach.
- **Refutação 3**: duas trocas seguidas, ou troca durante a espera de restart, ainda vazavam ou
  deixavam o chat surdo. Correção: o chat conta os relaunches (uma entrada por relaunch até o
  `Switched` dele) e todo caminho de relaunch do motor emite `Switched`. Um quarto refutador
  confirmou que a contagem não sai de passo e achou um medium (troca que falha podia ficar
  "ocupada"), corrigido.

Provas de mutação: 17 de 17 ficaram vermelhas (mais 5 das correções das lentes). Suite: 1.035
testes passam, clippy `-D warnings` e fmt limpos.

## Medido (release, nesta sandbox)

| Meta | Limite | Medido |
|---|---|---|
| Primeiro quadro p95 de 20 | < 50 ms | 13,0 ms |
| Tecla até quadro p99 a 5.000 tok/s | < 16 ms | 4,3 ms |
| Quadro de rolagem p99, 10.000 mensagens | < 16 ms | 2,2 ms |
| RSS com 10.000 mensagens | < 60 MB | CI (14,1 MB em 9f86b14) |

## Não verificado

- Teclas Option do macOS e terminais que mandam Alt como prefixo ESC.
- Digitar caracteres AltGr (já existia; a correção só impede que redimensionem o painel).
- Desempenho em terminais muito largos.
- A janela de contexto local (o Ollama não informa; a caixa diz isso).
- Se uma troca falha, a resposta que o filho antigo imprimiu enquanto a nova rota era preparada
  não aparece (foi descartada como da conversa sendo deixada). Conhecido, baixo.
- Superado: `crates/turbid-chat/tests/real_launcher.rs` agora exercita de ponta a ponta o launcher
  real do `turbid run` (job `chat-gates` do CI). Quando este relatório foi escrito esse teste não
  existia, e o `Switched` do início limpo só era coberto pelos testes PTY.
