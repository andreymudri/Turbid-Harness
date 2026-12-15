# Chat do Turbid: validação da rodada de UX (2026-12-14)

Branch `claude/project-thread-2mqcv4`. Origem: a auditoria de UX do chat de 2026-12-14 (14
itens, todos aceitos). Guia: [docs/chat.pt-BR.md](../chat.pt-BR.md).

## O que mudou

- AskUserQuestion abre um seletor (abas, opções com descrição, `Other`, aba de revisão) e
  responde por `updatedInput.answers`; antes, uma permissão com JSON cru não devolvia resposta.
- O medidor de contexto vem só do `get_context_usage` do Claude Code (depois de cada turno,
  compactação e relançamento, conferido por época); nenhuma janela adivinhada pelo modelo.
- O raciocínio foi para uma caixa ao vivo na coluna da direita; caixas vazias somem; a coluna
  fecha quando não sobra nada.
- Enquanto o Claude trabalha: uma linha acima do campo (atividade, tempo, tokens de saída) com a
  lista de tarefas embaixo, alimentada por `TodoWrite`, `TaskCreate`, `TaskUpdate` e `TaskList`.
- Cliques: grupos de ferramentas, opções de permissão, opções e abas de pergunta, linhas do menu
  `/`, blocos da barra de status, caixa de raciocínio, caminhos e URLs (editor na linha, ou o
  navegador para http/https).
- Campo em caixa, cartão de boas-vindas, Bash como descrição mais passos com selo de risco,
  ferramentas MCP como `servidor › ferramenta` com campos, cores de títulos e rótulo de código.

## Revisão

Três lentes (correção, segurança/privacidade, testes) no primeiro commit e uma nas correções. A
lente de testes não devolveu achados (sem arquivo de spec); as mensagens de commit valem como
critério de aceite.

| Achado | Gravidade | Correção | Prova por mutação |
|---|---|---|---|
| Um pedido na fila era armado na chegada, então o segundo clique de um duplo clique o liberava sem ser lido | alta | `pop_prompt` rearma o próximo; teclas e eventos do engine atualizam `now_ms` | `a_double_click_never_allows_the_next_queued_prompt` falha sem ela |
| Pergunta de escolha única podia mandar opção e texto juntos | média | digitar em `Other` limpa a opção | `single_choice_never_sends_a_pick_and_own_text_together` |
| Lista de tarefas passava para uma sessão nova ou retomada | média | limpa no Attached de sessão nova; chamadas pendentes sempre | `a_fresh_session_starts_its_own_task_list` |
| Seletor empurrava campo e barra de status para fora num terminal baixo | baixa | painel limitado às linhas que sobram, rolando com o cursor | `the_picker_leaves_the_input_and_status_bar_on_a_short_terminal` |
| Lista de tarefas empurrava o campo para fora num terminal de 12 linhas | baixa | limitada às linhas que sobram | `the_task_list_never_pushes_the_input_off_a_short_screen` |
| Ctrl+F achava raciocínio escondido e pulava para nada | baixa | a busca ignora raciocínio sem detalhes | `find_skips_thinking_that_is_not_in_the_conversation` |
| Link `caminho:linha:coluna` abria como inexistente | baixa | coluna descartada, linha mantida | `a_path_with_line_and_column_opens_at_the_line` |

Conferido sem problema: links e arquivos abrem sem shell, só http/https vão para o abridor,
arquivos viram caminho absoluto; o ratatui descarta caracteres de controle do texto do modelo;
`get_context_usage` nunca é enviado numa rota local e respostas velhas são descartadas.

## Não verificado

O Claude Code do container não tem login, então o formato de `answers` e a resposta do
`get_context_usage` vieram dos tipos do Agent SDK 0.3.347, não de uma sessão real. Capturas:
`turbid/ux-fixes-2026-12-14/` nos arquivos do projeto.

Checagens: `cargo fmt`, `cargo clippy --workspace --all-targets -D warnings`, `cargo test
--workspace` (1.106 passaram, 0 falharam).
