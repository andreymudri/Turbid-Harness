# Chat do Turbid: validação C3 (recursos de entrada e metas medidas)

Data: 2026-12-12. Branch `claude/project-thread-faflvv`. Tarefas 9–10 do plano
`docs/plans/2026-12-12-turbid-chat.md`. Guia de uso: [docs/chat.pt-BR.md](../chat.pt-BR.md).

## O que o C3 traz

- **`@` arquivos**: menu fuzzy sobre os arquivos do projeto (respeita o gitignore, pula `.git`,
  lista links para arquivos, não entra em pastas linkadas, pula nomes que não são UTF-8, no
  máximo 20.000). O próprio Claude Code expande `@caminho` (fixture `mention.jsonl`), então o
  texto vai como foi digitado.
- **Imagens**: um caminho colado (puro, entre aspas, com `\ `, ou URL `file://` com
  percent-encoding) para um arquivo comum png/jpg/gif/webp de até 5 MB, ou Ctrl+V via `wl-paste`
  / `xclip` (limite de 2 s, lido enquanto roda). Um chip `[image N]` entra no campo.
- **Ctrl+R** busca prompts anteriores no journal; **Ctrl+F** busca na conversa (Enter mais
  antigo, Shift+Enter mais novo) e mostra o topo de um resultado mais alto que a tela.
- **Teclas desenham na hora**; o streaming continua desenhando no máximo a cada 16 ms.
- **Suspender**: Ctrl+Z e um SIGTSTP externo restauram o terminal e param com SIGSTOP quando um
  shell consegue retomar o job (grupo de processos não órfão, conferido em `/proc`, inclusive com
  wrappers como `sh -c`); senão, um aviso e nada de parar.
- **Portões**: `turbid-chat-harness` (binário só para testes, sobre o `fake-claude`), testes em
  PTY, lint de tema (`Color::` e `Stylize` só em `turbid-tui/src/theme.rs`), job de CI
  `chat-gates`, e o `turbid doctor` conferindo o Claude Code contra `>=2.1.346,<2.2`.

## Regras de privacidade das imagens (novas)

Imagens só vão com o texto e a rota para os quais foram anexadas:

- um relançamento em chat novo (local → Claude, `/clear`, retomar sessão) descarta as imagens,
  com aviso;
- um campo vazio as descarta; um prompt recuperado com Up ou Ctrl+R as descarta;
- uma leitura da área de transferência iniciada antes de qualquer relançamento é anulada: a
  resposta não é anexada;
- uma troca de rota que falhou descarta as imagens anexadas para a rota que falhou.

## Medições (release, neste sandbox, 4 núcleos)

| Meta | Limite | Medido |
|---|---|---|
| Primeiro quadro p95 de 20, preparo da rota 2 s | < 50 ms | 7,9–9,5 ms (lente com 4 núcleos ocupados: 36,9 ms) |
| Tecla até o quadro p99 a 5.000 tok/s | < 16 ms | 2,96–4,09 ms |
| Quadro de rolagem p99, 10.000 mensagens | < 16 ms | 0,81–3,17 ms |
| RSS com 10.000 mensagens | < 60 MB | 12,6–12,8 MB |
| Restauração após SIGTERM, SIGHUP, panic (hook), Ctrl+Z no bash, recusa sem controle de jobs | sempre | 5/5 testes, 11 execuções seguidas limpas |

Suíte: 980 passaram, 0 falharam (`cargo test --workspace`); clippy `-D warnings` e fmt limpos.

## Phase gate

Quatro lentes em paralelo (corretude, segurança/privacidade, multiplataforma, qualidade dos
testes), cada uma na própria worktree. **Primeiro veredito: REPROVADO** (2 altos).

| # | Lente | Sev | Achado | Correção e prova |
|---|---|---|---|---|
| F1 | segurança + corretude | alta | Uma imagem anexada numa rota local, com o chip apagado, seguia escondida e ia para o Claude com um prompt `[image 1]` recuperado | Imagens descartadas em chat novo, campo vazio, recuperação com Up/Ctrl+R. Testes `an_image_attached_on_a_local_route_never_reaches_claude`, `an_image_does_not_outlive_its_input`; cada uma das 4 regras revertida sozinha ficou vermelha |
| F2 | corretude | alta | `token_at_cursor` cortava dentro de U+00A0/U+3000: o chat dava panic | Início ciente de caracteres. `multi_byte_spaces_do_not_crash_the_menus`; reverter fica vermelho |
| F3 | qualidade dos testes | média | Teste PTY do Ctrl+Z instável (prompt na mesma leitura que "Stopped"), deixando um harness parado | Espera no buffer inteiro após "Stopped"; o drop do `Pty` mata processos na pasta dele. 11 execuções limpas |
| F4 | corretude | baixa | Resultado de busca num bloco alto ficava fora da tela | Rola até o topo do bloco. Teste + reversão vermelha |
| F5 | corretude | baixa | `job_control` recusava sob wrappers no mesmo job | Varredura de grupo órfão em `/proc`. Teste unitário + reversão vermelha |
| F6 | multiplataforma | baixa | URLs `file://` sem percent-decoding, host `localhost` recusado | Decodificadas. Teste unitário + reversão vermelha |
| F7 | multiplataforma | baixa | Nomes não UTF-8 oferecidos corrompidos; arquivos via symlink faltando | Pulados / incluídos. Teste unitário + reversão vermelha (os dois) |
| F8 | qualidade dos testes | baixa | O teste de panic nunca exercitava o hook | O harness dá panic em outra thread e sai sem desempilhar o chat. Reverter o hook fica vermelho |
| F9 | qualidade dos testes | baixa | O teste de desempenho da rolagem passava com a rolagem quebrada | Espera texto de mensagem no quadro. Reverter o PgUp fica vermelho |
| F10 | qualidade dos testes | baixa | O lint não pegava cores via `Stylize` | Sinalizado. Reversão vermelha |
| F11 | multiplataforma | baixa (não reproduzido) | Números de sinal só valiam no Linux | Constantes por SO; macOS não compilado nem testado |

**Rodada de refutação** (agente independente, nas duas correções altas): F2 SE SUSTENTA (fuzz de
3.000 rodadas com entrada multibyte e desenho, sem panic). F1 QUEBRADO por um caminho novo: uma
leitura de Ctrl+V em andamento durante a troca local → Claude anexava a resposta no Claude (R1,
média); e imagens anexadas para uma troca Claude → local que falhou iam para o Claude (R2, baixa).
As duas corrigidas (`a_clipboard_read_started_before_a_switch_to_claude_is_dropped`,
`images_meant_for_a_failed_local_switch_do_not_go_to_claude`), as duas reversões vermelhas.

**Veredito final: APROVADO.** Nenhum alto ou médio aberto. 15 provas de mutação, todas vermelhas.

## Não verificado

- macOS: não compilado; as constantes de sinal vêm do código da libc; `stty -F` e `/proc` nos
  testes são só Linux. A documentação só promete Linux.
- `wl-paste`/`xclip` reais com uma área de transferência de verdade (sem display aqui); só a
  lógica de pipe, prazo e assinatura PNG é testada.
- Tempo dos runners do GitHub: as metas foram medidas aqui e passaram até com 4 núcleos ocupados,
  mas a variação do runner só se conhece com histórico de CI.
- Como o Claude Code interpreta `@"…"` quando o próprio caminho tem aspas.
- Um `kill -TSTP` externo sob um shell com controle de jobs: mesmo caminho do Ctrl+Z, sem teste
  separado.
