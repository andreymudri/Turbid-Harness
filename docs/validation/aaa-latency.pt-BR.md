# Chat do Turbid: latência de tecla em terminal largo, validação

Data: 2026-12-14. Branch `claude/project-thread-g71y72`. Fecha a última meta em aberto da
re-auditoria AAA ([aaa-fixes.pt-BR.md](aaa-fixes.pt-BR.md)): o tempo de uma tecla até o quadro em
320x90, com o Claude em streaming. Antes, 2 de 10 tentativas passavam de 16 ms (17,5 e 18,4 ms).

## Causa

Cada novo pedaço de texto mudava a versão da resposta em streaming e descartava o layout
guardado. Por isso, cada quadro voltava a analisar e quebrar em linhas a resposta inteira, e o
custo crescia junto com a resposta. Medido dentro do processo em 320x90, antes da correção:
`Transcript::visible` custava 0,3 ms por quadro com 100.000 caracteres e 13 ms com 1.000.000.
Uma tecla que chegasse durante um desses quadros esperava ele terminar.

Correção aos números anteriores: a sonda em Python usada na auditoria
(`/tmp/audit/probe/drive.py`) acumulava a saída num `bytes` imutável. Essa cópia também crescia
com a sessão, então a sonda exagerava a latência no fim do streaming (p99 de 138 ms). O teste PTY
em Rust, mais abaixo, não tem esse problema e mostrou o custo real: p99 de 35 ms já bem dentro de
uma resposta longa.

## Correção

- `markdown::render_stream` monta o layout de um texto que cresce por partes. Guarda as linhas dos
  blocos de topo que já fecharam, ou seja, aqueles depois dos quais o parser começou outro bloco
  numa linha completa. A cada quadro, só o texto depois deles é montado de novo. Uma tabela, ou
  uma linha que começa com `|`, também espera a linha seguinte.
- As definições de referência de link (`[1]: url`) que estão no texto guardado são levadas
  adiante e resolvem as referências que vêm depois do corte. Se chegar depois uma definição para
  uma referência num bloco guardado, o layout recomeça, uma única vez. O corte espera todas as
  definições ficarem completas e precisa vir logo depois de uma linha em branco. Um rótulo
  definido dos dois lados de um corte, ou referências que possam chegar ao limite de expansão do
  pulldown-cmark, fazem aquela resposta voltar ao layout completo antigo.
- `block_lines` reaproveita as linhas com o trilho que guardou do quadro anterior.
  `Transcript::visible` copia só as linhas que estão à vista.

Invariante: cada quadro é idêntico a montar o mesmo texto do zero. Isso vale também com mudança
de largura, rolagem, seleção e no fim do streaming.

## Prova

| O quê | Como |
|---|---|
| As mesmas linhas do layout completo, em todo prefixo | `markdown::tests::a_growing_text_lays_out_as_if_whole` (proptest; 600 casos no CI, 30.000 rodados 5 vezes aqui), mais `transcript::tests::a_streaming_answer_draws_as_if_drawn_once` (com redimensionamento e rolagem) |
| Casos de borda achados no gate | `a_line_still_arriving_is_not_cut_off`, `a_table_waits_for_its_delimiter_row`, `a_late_reference_definition_reaches_kept_blocks`, `definitions_keep_the_cache_on`, `references_stop_where_the_whole_text_stops_them`, `a_text_that_changed_starts_over`, `the_cursor_does_not_stay_behind_on_a_kept_line`, `a_long_answer_alone_hides_its_top`, `a_selected_block_is_highlighted`, `a_finished_answer_lets_the_stream_copy_go` |
| Velocidade | Nova meta PTY `typing_stays_fast_deep_into_a_long_answer_on_a_wide_terminal`: 320x90, cerca de 160.000 caracteres já recebidos antes da primeira de 200 amostras. A resposta tem títulos, listas, tabelas, blocos de código (um deles com uma assinatura de índice TypeScript), uma nota de rodapé e uma lista de teclas. Roda no `chat-gates`. |

Prova por mutação: cada proteção foi revertida, e o teste dela ficou vermelho. O teste PTY fica
vermelho com a correção revertida (p99 de 35, 48 e 54 ms em três rodadas) e também com a checagem
textual antiga de definições (32 ms).

## Phase gate

Quatro lentes rodaram em paralelo: corretude, segurança/privacidade, multiplataforma/desempenho e
qualidade dos testes. Depois, quatro rodadas de refutação independente verificaram as correções.
Nenhum achado alto.

- Médios, corrigidos:
  - Uma definição que a checagem textual não via (dentro de lista ou citação, rótulo em duas
    linhas, depois de um CR sozinho) deixava links não resolvidos nos blocos guardados.
  - Uma assinatura de índice TypeScript dentro de um bloco de código desligava o cache (p99 de
    50 ms).
  - Uma nota de rodapé ou uma lista de teclas no começo da resposta também desligava o cache (p99
    de 30 a 46 ms).
  - Um bloco selecionado perdia o destaque no novo caminho curto.
- Baixos, corrigidos:
  - Uma linha `|-` chegando pela metade dividia o parágrafo de cima, e uma linha com `|`
    terminada em barra invertida também.
  - Com URLs de referência muito longas, uma referência podia aparecer como link onde o layout
    completo deixa como texto literal.
  - Ramos sem teste ganharam testes: a impressão digital do texto, o limite de caractere e a cópia
    do stream.
- Lente de segurança: nada encontrado. Nenhum cache é compartilhado entre blocos, sessões ou
  rotas, e o custo no pior caso não ficou maior que antes.

## Re-auditoria (10 tentativas por condição; a pior tentativa decide)

Condições: Xeon 2,30 GHz, 4 vCPU, 15,7 GB, kernel 6.18.44, rustc 1.97.1, build release. Primeiro
com a máquina quieta, depois com 2 de 4 vCPUs ocupadas.

Commit 3153eb3. p99 da tecla até o quadro em ms: mediana das 10 tentativas, depois a pior tentativa.

| Medida | Quieta | 2 de 4 vCPUs ocupadas | Meta |
|---|---|---|---|
| Teste PTY, cerca de 160 mil caracteres dentro de uma resposta longa em markdown | 3,9 / 4,8 | 4,7 / 6,7 | < 16 |
| Sonda (driver corrigido), 40 teclas dentro de um parágrafo único de 600 mil caracteres | 7,0 / 8,0 | 6,9 / 14,7 | < 16 |
| Tentativas acima da meta | 0 de 20 | 0 de 20 | 0 |

Antes da correção, no mesmo teste PTY: p99 de 35, 48 e 54 ms.

Resultado: meta atingida. A nota vai de 17/18 para 18/18.

## Limites

- Uma resposta que é um único bloco gigante aberto não ganha nada: um parágrafo, lista, citação ou
  bloco de código com mais de uns 150.000 caracteres. O custo fica igual ao de antes. Na sonda
  corrigida, um parágrafo único ficou abaixo de 16 ms até uns 150.000 caracteres em 320x90.
- Quando há definições de referência, uma resposta com muitos `]` volta ao layout completo. O
  limite é quando o número de `]` vezes a definição mais longa chega a 100.000: para uma nota de
  rodapé de 30 bytes, cerca de 3.300 `]`.
- Redimensionar monta a resposta de novo, o que não é pior que antes.
- Fins de linha só com CR nunca são cortados, então custam o mesmo que antes.
- O raciocínio (thinking) com Ctrl+O ligado e o texto de um subagente dentro de uma ferramenta
  continuam montando o texto inteiro quando mudam. Os dois não mudaram.
- Medido só em Linux. O CI roda o `chat-gates` em ubuntu-latest.
