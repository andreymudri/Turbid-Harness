# Chat do Turbid: correções da auditoria AAA, validação

Data: 2026-12-14. Branch `claude/project-thread-g71y72`. Parte da auditoria AAA do `main` 82c3b79
(18 metas, 12 passaram, 6 falharam). Guia: [docs/chat.pt-BR.md](../chat.pt-BR.md).

## O que foi corrigido

| Falha da auditoria | Correção | Provado por |
|---|---|---|
| Sem teste de propriedade das trocas de rota; launcher real 32% coberto | `tests/privacy_model.rs`: um modelo do `run.rs` e do engine movido por eventos aleatórios do usuário e do mundo, que confere a cada passo que nada local chega a um filho Claude (mensagens, reenvios do journal, respostas de permissão, ids de rewind, sessões retomadas, saída de `!`, pastas do `/add-dir`). `tests/real_launcher.rs`: local -> Claude de ponta a ponta pelo `turbid run` real. | 3.000 sequências por execução, 200.000 no CI; falhas gravadas são repetidas de forma determinística |
| Medidor de contexto fixo em 200k | A janela vem do `modelUsage.<modelo>.contextWindow` do resultado; zera com modelo ou rota nova | `the_context_meter_follows_the_window_claude_code_reports`, `the_reported_context_window_follows_the_model` |
| Sem saída sincronizada | Todo quadro é uma atualização sincronizada DEC 2026 | `pty.rs every_frame_is_a_synchronized_update` |
| Mensagem "(queued)" para sempre sem Claude Code | Aparece como não enviada, com o que fazer; a saída de `!` fica para a próxima | `when_the_first_launch_fails_nothing_stays_queued_forever`, `bang_output_is_kept_when_the_message_is_not_sent` |
| Paridade: 11 comandos recusados no modo headless | O Turbid faz `/memory`, `/add-dir`, `/export`, `/status`, `/hooks`, `!comando`, Ctrl+G e notificação de fim de turno; `/vim`, `/statusline`, `/terminal-setup`, `/bashes` explicam por que não | `tests/parity.rs`, testes de editor em `pty.rs` |
| Snapshots de só 2 telas | 7 cenas do C4 x 80x24, 120x40, 200x60 e NO_COLOR, com cores e atributos | `tests/styled_snapshots.rs` (28 snapshots) |

O modelo achou dois vazamentos enquanto era construído, ambos corrigidos: o eco de um filho antigo
contava para uma conversa nova no Claude depois de duas trocas rápidas (o rewind podia citar o id de
uma mensagem local), e a saída de `!` sobrevivia a uma troca que falhou.

## Phase gate

Quatro lentes (corretude, segurança/privacidade, multiplataforma, qualidade dos testes) em paralelo,
cada uma no seu worktree, depois refutadores independentes para cada achado alto e para as correções.

Altos (todos confirmados por um refutador, todos corrigidos com um teste que falha sem a correção):

1. Uma pasta adicionada com `/add-dir` numa rota local ia para o novo início no Claude depois de uma
   troca, `/clear` ou `/resume` (o caminho e o acesso de leitura). Agora fica fora de qualquer início
   que não se sabe local, e volta se esse início falhar.
2. Um comando `!` dividia o terminal do chat: um pedido de senha repartia as teclas do usuário com
   o chat, e um pedaço foi enviado ao modelo. Agora roda numa sessão própria (`setsid`), e o grupo
   inteiro é morto no limite de 120 s.
3. As sementes gravadas do modelo de privacidade ficaram obsoletas quando novas operações entraram,
   então desfazer a primeira correção continuava verde no número padrão de casos. As sequências
   reduzidas agora são repetidas num teste determinístico.

Médios, corrigidos: uma pasta do `/add-dir` que sumiu quebrava todo início seguinte (agora é pulada
com aviso); o `/export` gravava 0644, seguia links e sobrescrevia (agora só arquivo novo 0600);
Ctrl+Z dentro do editor travava a sessão e Ctrl+C matava o chat (os dois agora se comportam como o
editor do git); o lado do CLI do `/add-dir` não tinha teste.

Baixos, corrigidos: cronômetro de turno velho podia notificar após um turno de 2 s; valores do
editor com aspas; `~` no `/export`; duas notificações em terminais que conhecem OSC 9 e 777; guarda,
deduplicação, casamento da janela de contexto e pensamento fora do export sem teste.

Prova de mutação: cada correção foi desfeita e o teste dela ficou vermelho. A lente de qualidade
rodou 31 mutações; as 9 que sobreviveram agora são cobertas.

Resultado: 1.062 testes do workspace passam (19 ignorados de PTY/E2E, rodados pelo `chat-gates`);
os passos do `chat-gates` em release passam; o modelo de privacidade com 200.000 sequências passa em
72 s; clippy limpo.

## Não verificado

- macOS: não existe o binário `setsid`, então um comando `!` roda num grupo de processos próprio; ele
  ainda abre o `/dev/tty`, onde uma leitura o para até o limite em vez de pegar teclas.
- Um comando `!` que lê de propósito `/proc/$PPID/fd/0` ou o dispositivo do terminal, ou que se põe
  numa sessão nova, não fica contido: é o comando do próprio usuário, como no Claude Code.
- A escolha entre OSC 9 e OSC 777 em terminais reais (Ghostty, WezTerm, iTerm2).
- Claude Code real com `--add-dir` (só fake-claude).
