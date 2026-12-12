# O chat do Turbid

`turbid run` abre o chat próprio do Turbid: uma interface de terminal em tela cheia que controla
o Claude Code em modo headless (`claude -p` com stream-json). O trabalho continua sendo do Claude
Code, com o seu login (assinatura ou chave de API), seus plugins, skills, ferramentas e
configurações; o Turbid desenha a conversa, pede as permissões e move o chat entre o Claude e os
seus modelos locais.

`turbid run --claude-ui` abre a interface do próprio Claude Code, com os mesmos argumentos,
ambiente e configurações. Use se o chat se comportar mal com uma versão do Claude Code fora da
faixa testada (o `turbid doctor` confere: `>=2.1.346,<2.2`).

## A tela

De cima para baixo: a conversa, um painel de permissão ou de plano quando o Claude Code pergunta,
o campo de texto e a barra de status (rota, modelo, modo de permissão, tokens, todos). Com 120
colunas ou mais, a lista de todos fica à direita da conversa. A rota tem cor: verde-água para
local, âmbar para Claude. Com `NO_COLOR`, nenhuma cor é usada e tudo o que a cor diria também
aparece em texto.

O primeiro quadro é desenhado antes de a rota ficar pronta. Digite logo: o que você enviar entra
na fila e sai quando o Claude Code estiver pronto.

## Teclas

| Tecla | O que faz |
|---|---|
| Enter | envia |
| Shift+Enter, Ctrl+J, `\` no fim | nova linha |
| Esc | interrompe o Claude; duas vezes com o campo vazio e parado: volta os arquivos a uma mensagem anterior |
| Ctrl+C | limpa o campo, depois interrompe, depois duas vezes para sair |
| Ctrl+D | sai (com o campo vazio) |
| Ctrl+O | mostra ou esconde os detalhes das ferramentas |
| Shift+Tab | próximo modo de permissão |
| Ctrl+T | próxima rota (Claude, cada backend local) |
| PgUp / PgDn, roda do mouse | rola |
| Ctrl+R | busca prompts anteriores (todas as sessões) e põe um de volta no campo |
| Ctrl+F | busca texto na conversa: Enter mais antigo, Shift+Enter mais novo, Esc fecha |
| Ctrl+V | cola uma imagem da área de transferência (precisa de `wl-paste` ou `xclip`) |
| `@` | anexa um arquivo: lista fuzzy dos arquivos do projeto (ignora o que o git ignora) |
| `/` | comandos: os do Turbid, depois os do Claude Code (embutidos, seus, skills de plugins) |
| F2 | telas de gestão do Turbid; q, F2 ou Ctrl+C voltam |
| Ctrl+Z | suspende; `fg` retoma |

Pedidos de permissão aceitam y (permite), n ou Esc (nega), o número de uma opção listada, ou as
setas e Enter. Um pedido que acabou de
aparecer ignora teclas por 400 ms, para que uma tecla digitada para o campo nunca libere uma
ferramenta.

## Arquivos e imagens

- **`@caminho`**: o próprio Claude Code lê o arquivo. Caminhos com espaço são postos entre aspas
  para você.
- **Imagens**: cole o caminho de um arquivo png, jpg, gif ou webp (terminais colam arquivos
  arrastados assim), ou aperte Ctrl+V com uma imagem na área de transferência. Aparece um chip
  `[image N]` no campo; apague o chip para descartar a imagem. Imagens acima de 5 MB são
  recusadas.

## Comandos

Os do Turbid: `/model`, `/permissions`, `/resume`, `/route claude|local[:backend]`, `/clear`,
`/help`. Qualquer outro `/comando` vai para o Claude Code como foi digitado.

## Rotas e privacidade

- Trocar de uma **rota local para o Claude** começa uma sessão nova: nada da conversa local é
  enviado, mensagens ainda na fila são descartadas, e um aviso diz isso.
- Trocar do **Claude para local** (ou de local para local) continua a mesma sessão.
- `turbid run --local` nunca oferece o Claude.
- Uma sessão que já rodou numa rota local, ou que o Turbid não consegue provar que rodou só no
  Claude, só é retomada numa rota local.

## Suspender

Ctrl+Z (ou `kill -TSTP`) devolve o terminal e para o chat; `fg` traz de volta. Quando o terminal
não tem controle de jobs, como em `tmux new 'turbid run'`, nada poderia retomar um chat parado,
então ele não para e explica o motivo.

## Metas medidas

Conferidas a cada push pelo job de CI `chat-gates`, num pseudoterminal real com build release
(`crates/turbid-chat/tests/perf.rs` e `pty.rs`):

| Meta | Limite |
|---|---|
| Primeiro quadro (p95 de 20 aberturas, preparo da rota atrasado em 2 s) | < 50 ms |
| Tecla até o quadro com o Claude transmitindo 5.000 tokens/s (p99) | < 16 ms |
| Quadro de rolagem com 10.000 mensagens (p99) | < 16 ms |
| Memória residente com 10.000 mensagens | < 60 MB |
| Terminal restaurado após SIGTERM, SIGHUP, panic e Ctrl+Z | sempre |

As cores vêm só do tema (`crates/turbid-tui/src/theme.rs`); um teste falha com qualquer outra cor
literal.
