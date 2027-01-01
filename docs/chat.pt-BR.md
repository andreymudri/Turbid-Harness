# O chat do Turbid

`turbid run` abre o chat próprio do Turbid: uma interface de terminal em tela cheia que controla
o Claude Code em modo headless (`claude -p` com stream-json). O trabalho continua sendo do Claude
Code, com o seu login (assinatura ou chave de API), seus plugins, skills, ferramentas e
configurações; o Turbid desenha a conversa, pede as permissões e move o chat entre o Claude e os
seus modelos locais.

`turbid run --claude-ui` abre a interface do próprio Claude Code, com os mesmos argumentos,
ambiente e configurações. Use se o chat se comportar mal com uma versão do Claude Code fora da
faixa testada (o `turbid doctor` confere: `>=2.1.346,<2.2`).

`turbid run --worktree [nome]` trabalha numa worktree git nova, `.turbid/worktrees/<nome>` no
branch `turbid/<nome>` (um nome `wt-…` aleatório quando nenhum é dado), criada a partir do
`HEAD`. O chat, o Claude Code, o `/diff` e o `/review` rodam todos lá; a pasta tem um
`.gitignore`, então o seu checkout fica limpo. Quando a execução termina, uma worktree sem
mudanças, sem arquivos novos e sem commits novos é removida junto com o branch; qualquer outra fica,
e o Turbid mostra o caminho, o branch e como removê-la. Arquivos ignorados contam como novos, menos o
que um build, uma execução de testes ou uma instalação faz de novo, como `target`, `node_modules` e
`.venv`.

As que ficam ocupam disco, muitas vezes com um build cada. O `turbid worktrees` lista as deste
repositório, com o tamanho e o que você perderia. O `turbid worktrees clean` pergunta e então apaga só
as que não têm nada a perder: nenhum arquivo seu sem commit ou ignorado, todos os commits num remoto,
numa tag ou em outro branch, e nenhum chat do Turbid aberto nelas. Ele não enxerga outros programas,
então feche-os antes. Depois de apagada, as conversas daquela worktree não podem mais ser continuadas.

O `turbid run --auto` trabalha numa worktree assim sem ninguém presente
([auto-mode.pt-BR.md](auto-mode.pt-BR.md)).

## A tela

De cima para baixo: um cabeçalho (projeto, branch, sessão, tokens, tempo, custo), a conversa, um
painel de permissão ou de plano quando o Claude Code pergunta, o campo de texto e a barra de
status. A rota tem cor: verde-água para local, âmbar para Claude. Com `NO_COLOR`, nenhuma cor é
usada e tudo o que a cor diz também aparece em texto (negrito, sublinhado, `░`).

**A conversa é uma linha do tempo.** Cada turno abre com um separador que diz o número, a rota
em que rodou, quanto tempo levou e quanto custou (`free` numa rota local). Um trilho à esquerda
tem a cor da rota de cada turno, então uma troca aparece onde aconteceu. As respostas são
markdown renderizado (títulos, listas, tabelas, citações, blocos de código, código em linha). Um
cursor `▌` acompanha a resposta enquanto chega.

**Ferramentas se dobram.** As chamadas aparecem desde o início como uma linha, com o estado de cada uma (`▸ 3 tools ✓ Read config.rs …`);
uma edição mostra o diff quando aberta. Sessões anteriores (por exemplo, os turnos locais
deixados para trás numa troca para o Claude) viram uma linha cada e nunca são enviadas.
Alt+↑/↓ percorrem os grupos dobrados, Enter abre ou fecha o selecionado, Esc para de selecionar.
Um resultado de busca dentro de um grupo dobrado abre o grupo.

**O raciocínio fica fora da conversa.** Enquanto o Claude pensa, os últimos pensamentos aparecem
ao vivo numa caixa *thinking* na coluna da direita; um clique abre o bloco inteiro, outro dobra.
Ctrl+O devolve os blocos de raciocínio à conversa.

**Enquanto o Claude trabalha**, uma linha acima do campo de texto diz o que ele está fazendo, há
quanto tempo e quantos tokens escreveu (`✻ Running the tests… (7m 24s · ↓ 23.6k tokens ·
thinking)`). A lista de tarefas do Claude fica na caixa *plan* da coluna da direita. Sem a
coluna (abaixo de 120 colunas, ou escondida com Alt+P), ela vai para baixo da linha de trabalho:
a última concluída (riscada), a em andamento, as próximas e `… +N tasks (X open, Y done)` para o
resto; quando nenhum dos dois tem espaço, a barra de status diz `☐ N todos`. A lista acompanha o
`TodoWrite` e as ferramentas de tarefas (`TaskCreate`, `TaskUpdate`, `TaskList`).

**A coluna da direita** (120 colunas ou mais) mostra só as caixas que têm algo a dizer:
*goal* (o `/goal` que o Claude Code está perseguindo, quantas checagens o acharam ainda não
cumprido e o que a última disse; um clique mostra inteiro), *thinking*, *plan* (a lista de tarefas, enquanto o Claude trabalha e depois), *routes* (só depois de
usar as duas rotas, por tokens), *pace* (tokens por segundo dos turnos locais recentes) e
*context*. Sem nada para mostrar, a coluna fecha e a conversa ocupa a largura. A caixa de contexto
vem do próprio Claude Code (o mesmo pedido `get_context_usage` por trás do `/context`): a janela,
o que a ocupa por categoria e o espaço livre. O Turbid nunca adivinha a janela pelo nome do
modelo; até o Claude Code responder, a barra de status mostra só os tokens em uso (`ctx 84.9k`).
Ele pergunta de novo depois de cada turno, de cada compactação e de cada relançamento, com a
contagem completa que o `/context` usa, e toma a janela que as linhas somam. A última resposta
fica em `context-usage.json`, ao lado do journal (`~/.local/share/turbid/`, ou
`$TURBID_HOME/data`; legível só por você), para quando o medidor e
o `/context` discordarem.
Alt+, e Alt+. (ou Alt+< e Alt+>) estreitam e alargam a coluna, Alt+P esconde ou mostra, e a
borda esquerda pode ser arrastada com o mouse. A largura fica salva entre execuções
(`chat-layout.json`, ao lado do journal).

**O campo de texto** fica numa caixa com a cor da rota. Enquanto um pedido ou pergunta está
aberto acima dele, a caixa escurece e diz `answer above`.

**Perguntas.** Quando o Claude pergunta com AskUserQuestion, o painel é um seletor, não uma
permissão: uma aba por pergunta, ↑↓ para mover, Enter ou um clique para escolher (Espaço marca e
desmarca numa pergunta de múltipla escolha), `Other` para digitar a sua resposta, ←→ entre
perguntas e uma última aba para revisar e enviar. Esc dispensa a pergunta e o Claude segue. A
resposta volta ao Claude Code como `answers` da ferramenta, e a conversa guarda uma linha com o
que você escolheu.

**Comandos** ocupam uma linha: uma chamada Bash mostra a descrição (ou o primeiro passo e `+N
steps`); Ctrl+O mostra o comando dividido em `&&`, `||`, `;` e `|`, uma linha `$` por passo, e o
painel de permissão sempre mostra. As respostas quebram em cerca de 110 colunas, por mais largo
que seja o terminal. O painel de permissão acrescenta um selo de
risco (safe, caution, destructive). Ferramentas sem resumo próprio (as de MCP, por exemplo)
aparecem como `servidor › ferramenta` com os primeiros campos, nunca como JSON cru.

**Cliques.** Quase tudo na tela aceita clique: um grupo de ferramentas ou sessão dobrada abre, uma
opção de permissão ou de pergunta é escolhida, uma linha do menu `/` é escolhida, a caixa de
raciocínio abre. Na barra de status, a rota abre o seletor de rotas, o modelo abre `/model`, o
modo avança (fora do `default`, que não tem bloco: Shift+Tab), o goal abre a caixa *goal*, o
medidor de contexto abre `/context`. Caminhos de arquivo e URLs nas respostas
ficam sublinhados: um clique abre a URL no navegador e o arquivo no `$VISUAL` ou `$EDITOR` (na
linha, quando o caminho diz `arquivo.rs:42` e o editor aceita `+N`). Um clique age quando o botão sobe sem mover.

**Copiar código.** Cada bloco de código de uma resposta tem um botão `copy` à direita da primeira
linha: um clique copia o código como foi escrito, sem o recuo, as quebras de linha da tela nem a
quebra de linha final.

**Selecionar texto.** Arraste sobre a conversa (ou a coluna da direita) para selecionar: a seleção
aparece invertida e é copiada quando o botão sobe, pelo terminal (OSC 52) e pelo `wl-copy` ou
`xclip` quando existem; a barra de status diz quanto foi copiado. Ctrl+C logo depois de
selecionar copia de novo e não interrompe nada. Shift+arrastar ainda dá a seleção do próprio
terminal na maioria dos terminais.

**A barra de status** é uma fileira de blocos: rota, modelo (não numa rota local, onde o Claude
Code ainda diz um modelo Claude), o modo de permissão quando não é `default`, o goal enquanto há
um `/goal` (`◎ goal · 2 checks`, ou `⏸ goal paused`; um clique abre a caixa *goal* ou, abaixo de
120 colunas, escreve o goal na conversa), um medidor de contexto (com 100 colunas ou mais), o que
o Claude Code está fazendo (`waiting for you` enquanto um pedido ou pergunta está aberto) e as
dicas, que saem inteiras a partir do fim quando a linha é curta. Quando uma tecla
faz algo agora (um pedido de permissão, saída armada, uma seleção, um turno rodando), a dica
nunca é cortada: os outros blocos cedem antes.

**O limite de uso do Claude** vem do `rate_limit_event` do Claude Code. Passado um limiar de
aviso, a barra mostra `usage 85%`; no limite, mostra `limit · resets in 2h 5m`, e o chat avisa
uma vez que Ctrl+T continua num modelo local. Nada troca sozinho, e nada volta sozinho quando o
limite renova. Só assinaturas recebem esse evento, e o `total_cost_usd` de uma assinatura não é
conta a pagar: a partir do primeiro, nenhum valor em dólar aparece no cabeçalho, nos separadores
de turno nem no `/status`.

**O cartão de boas-vindas** abre um chat novo: o logo, onde o chat roda e as primeiras teclas.
Enquanto o chat carrega, gotas ondulam o logo; quando o Claude Code fica pronto, um último anel o
atravessa e ele para (cerca de 2,6 segundos, e nada espera por isso). Abaixo de 80x24, uma linha de
título ocupa o lugar do logo. As notas da inicialização aparecem sob o cartão quando os dois cabem,
e a primeira mensagem o substitui.

O primeiro quadro é desenhado antes de a rota ficar pronta. Digite logo: o que você enviar entra
na fila e sai quando o Claude Code estiver pronto.

**Editar uma mensagem na fila.** Uma mensagem enviada enquanto o Claude trabalha mostra `(queued)`
até o Claude começar nela. ↑ com o campo vazio traz de volta a última da fila, com as imagens e a
saída dos comandos `!`: edite e aperte Enter para enviar de novo, ou Ctrl+C para descartar. Se o
Claude já a recebeu, a barra de status avisa e nada muda.

## Teclas

| Tecla | O que faz |
|---|---|
| Enter | envia |
| Shift+Enter, Ctrl+J, `\` no fim | nova linha |
| Esc | interrompe o Claude; duas vezes com o campo vazio e parado: volta os arquivos a uma mensagem anterior |
| Ctrl+C | limpa o campo, depois interrompe, depois duas vezes para sair |
| Ctrl+D | sai (com o campo vazio) |
| Ctrl+O | mostra ou esconde os detalhes das ferramentas |
| Alt+↑ / Alt+↓ | seleciona o grupo de ferramentas ou sessão dobrada anterior / seguinte |
| Enter (campo vazio, algo selecionado) | abre ou fecha o selecionado |
| Alt+, / Alt+. | estreita / alarga a coluna da direita |
| Alt+P | esconde ou mostra a coluna da direita |
| Shift+Tab | próximo modo de permissão (`auto` só numa sessão em worktree: [auto-mode.pt-BR.md](auto-mode.pt-BR.md)) |
| ↑ (campo vazio) | edita a última mensagem na fila; sem nenhuma na fila, o prompt anterior |
| Ctrl+T | próxima rota (Claude, cada backend local) |
| PgUp / PgDn, roda do mouse | rola |
| Ctrl+R | busca prompts anteriores (todas as sessões) e põe um de volta no campo |
| Ctrl+F | busca texto na conversa: Enter mais antigo, Shift+Enter mais novo, Esc fecha |
| Ctrl+V | cola uma imagem da área de transferência (precisa de `wl-paste` ou `xclip`; Alt+V no Windows) |
| `@` | anexa um arquivo: lista fuzzy dos arquivos do projeto (ignora o que o git ignora) |
| `/` | comandos: os do Turbid, depois os do Claude Code (embutidos, seus, skills de plugins) |
| F2 | telas de gestão do Turbid; q, F2 ou Ctrl+C voltam |
| Ctrl+Z | suspende; `fg` retoma (desfaz no Windows) |
| Ctrl+K / Ctrl+Y | recorta do cursor até o fim da linha / cola o que foi recortado (Ctrl+U e Ctrl+W também recortam) |
| Ctrl+_ (ou Ctrl+/) | desfaz a última edição do campo |
| Ctrl+S | guarda o rascunho e limpa o campo; Ctrl+S com o campo vazio traz de volta o último (vários rascunhos se empilham) |
| Ctrl+G | edita o campo no `$VISUAL` ou `$EDITOR` (senão `vi`, ou o Bloco de Notas no Windows), rodado pelo `sh` como o git faz; Ctrl+C lá é do editor, Ctrl+Z suspende o editor e o chat juntos |
| `!comando` | roda o comando na pasta do projeto, sem o terminal (um pedido de senha falha em vez de ler suas teclas); é parado junto com tudo o que iniciou após 120 s; a saída vai junto com a sua próxima mensagem. Enquanto a entrada começa com `!`, a caixa fica roxa e mostra `bash mode`; apague o `!` para sair |

Ctrl+T, Ctrl+R, Ctrl+F, Ctrl+O, Alt+P, Ctrl+S, Ctrl+_, Ctrl+K, Ctrl+Y, Ctrl+G, F2 e Ctrl+V
podem ir para outras teclas em `[chat.keys]` (veja [configuration.pt-BR.md](configuration.pt-BR.md#chat));
o `/help` lista as teclas em uso. Enter, Esc, Ctrl+C, Ctrl+D, Ctrl+Z, as setas, as teclas Emacs
do campo e o painel de permissão ficam como estão, assim como Ctrl+M, Ctrl+I, Ctrl+[ e Ctrl+H,
que o terminal envia como Enter, Tab, Esc e Backspace.

Pedidos de permissão aceitam y (permite), n ou Esc (nega), o número de uma opção listada, ou as
setas e Enter. Um pedido que acabou de
aparecer ignora teclas por 400 ms, para que uma tecla digitada para o campo nunca libere uma
ferramenta.

Um plano que o Claude propõe na rota Claude, com um backend local ativo, também pode ser
aprovado com "Yes, and run it on local:<backend>": o plano é aprovado com edições aceitas, a
rota passa para o modelo local na mesma sessão, e "Go ahead with the plan." entra na fila para
ele. O que o Claude ainda estava escrevendo é cortado pela troca.

## Arquivos e imagens

- **`@caminho`**: o próprio Claude Code lê o arquivo. Caminhos com espaço são postos entre aspas
  para você.
- **Imagens**: cole o caminho de um arquivo png, jpg, gif ou webp (terminais colam arquivos
  arrastados assim), ou aperte Ctrl+V com uma imagem na área de transferência. Aparece um chip
  `[image N]` no campo; apague o chip para descartar a imagem. Imagens acima de 5 MB depois
  de codificadas em base64 (cerca de 3,75 MB em disco) são recusadas.

## Comandos

Os do Turbid: `/model`, `/permissions`, `/resume`, `/route claude|local[:backend]`, `/clear`,
`/help`, `/exit` e `/quit`. `/clear`, `/resume` e uma troca de rota mantêm o modelo escolhido no
`/model` e o modo de permissão (menos o bypass de permissões), como o `/clear` do Claude Code.
Qualquer outro `/comando` vai para o Claude Code como foi digitado.

O modo headless do Claude Code recusa alguns dos próprios comandos ("isn't available in this
environment"), então o Turbid faz esses ele mesmo:

| Comando | O que faz |
|---|---|
| `/memory [project\|local\|user]` | abre `./CLAUDE.md`, `./CLAUDE.local.md` ou `~/.claude/CLAUDE.md` no seu editor; o Claude Code lê o arquivo na próxima vez que iniciar (`/clear` ou uma troca de rota) |
| `/add-dir <caminho>` | reinicia o Claude Code na mesma rota e sessão com `--add-dir <caminho>`; os próximos inícios mantêm a pasta, mas uma pasta adicionada numa rota local nunca vai para o Claude; uma pasta que sumiu é pulada com um aviso |
| `/rewind` | a lista de rewind, como Esc duas vezes: arquivos de volta para antes de uma mensagem |
| `/review [ref]` | um modelo local revisa o `git diff HEAD` (ou o diff contra um ref) pelo daemon; os achados aparecem no chat e, com o campo vazio, preenchem o campo com "Fix these review findings: …" para você enviar ou apagar. Um diff maior do que cabe no contexto do modelo local (de `backends.<nome>.context`, senão 200 KB) é cortado e a resposta avisa; arquivos não rastreados também são revisados. Nada vai para o Claude até você apertar Enter |
| `/recap` | um modelo local resume em uma linha onde a sessão parou. Também aparece sozinho quando você volta ao terminal depois de `chat.recap_after_min` minutos fora (15 por padrão; 0 desliga) |
| `/btw <pergunta>` | um modelo local responde uma pergunta paralela a partir da conversa recente, numa caixa que o Esc fecha; funciona com o Claude trabalhando, e nada entra na conversa nem vai para o Claude |
| `/handoff` | um modelo local escreve uma nota de passagem (objetivo, feito, falta, arquivos); uma sessão nova começa na mesma rota com a nota no campo, para enviar ou editar. Nunca leva uma sessão local para o Claude |
| `/diff` | um painel de tela cheia com os arquivos alterados contra o `HEAD` (`+adicionadas −removidas`) e o diff do arquivo escolhido: ↑↓ arquivo, PgUp/PgDn rola, Esc ou q fecha. Arquivos não rastreados (e não ignorados) aparecem como novos |
| `/stats` | um painel de tela cheia com os últimos 14 dias: tokens lidos e escritos pelo Claude (sessões desta pasta que rodaram só no Claude, dos arquivos do próprio Claude Code) e pedidos, tokens e custo evitado locais (do daemon), com totais |
| `/fork` | continua a conversa numa sessão nova, na mesma rota (`--fork-session`); a original continua no `/resume` |
| `/rename <nome>` | dá um nome à sessão; o `/resume` e o `/status` mostram o nome |
| `/loop [intervalo] <mensagem>` | envia a mensagem agora e de novo após cada intervalo (`5m`, `2h`, `1d`; `10m` se omitido, no mínimo `1m`), contado do fim da rodada anterior. Só `/loop clear` o encerra: Esc para a rodada, não o loop, e ele continua depois de `/clear`, `/resume` e troca de rota. `/loop` sozinho diz o que está rodando, e a barra de status mostra `↻ loop 5m`. Um loop iniciado numa rota local espera enquanto o chat está no Claude. Ele vive no chat aberto: fechar o Turbid o encerra. Cada rodada gasta sua cota do Claude como qualquer mensagem e, no auto mode, cada rodada é um run próprio, com os próprios limites. Substitui o `/loop` do Claude Code |
| `/copy [N]` | copia a última resposta (ou a N-ésima mais recente) para a área de transferência, em Markdown, pelo terminal (OSC 52, funciona por ssh) e pelo `wl-copy` ou `xclip` quando existem |
| `/export [arquivo]` | grava a conversa em Markdown (por padrão `turbid-export-<hora>.md` na pasta do projeto; `~/` funciona); o arquivo só pode ser lido por você e nunca substitui um arquivo existente |
| `/status` | versão do Claude Code, rota, modelo, modo, sessão, contexto e pastas adicionadas |
| `/hooks` | lista os hooks das suas configurações de usuário, projeto e locais (só leitura) |

`/statusline` mostra quais itens a barra de status tem e como mudar (`[chat] status_items`).
`/vim`, `/terminal-setup` e `/bashes` respondem por que o Turbid não tem esses comandos.

Quando um turno termina, ou o Claude pede uma permissão, com o terminal sem foco, o Turbid toca o
sino e manda uma notificação de desktop (OSC 777 no foot e rxvt, OSC 9 nos demais; terminais ignoram o
que não conhecem). Um
terminal que não informa o foco só recebe o aviso em turnos de mais de 30 s.

Privacidade: a saída de `!` rodado numa conversa local nunca vai para o Claude: ela é descartada
quando você troca de local para o Claude, e quando uma troca falha. Pastas adicionadas com `/add-dir`
numa rota local também não vão para um início no Claude (troca, `/clear` ou `/resume`).

## Rotas e privacidade

- Trocar de uma **rota local para o Claude** começa uma sessão nova: nada da conversa local é
  enviado, mensagens ainda na fila são descartadas, e um aviso diz isso.
- Trocar do **Claude para local** (ou de local para local) continua a mesma sessão.
- Durante uma troca, o que o Claude Code que está sendo deixado ainda imprime (resposta, ecos,
  resultados, pedidos de permissão, id de sessão) é descartado assim que a nova rota conecta, e
  uma pergunta dele nunca é respondida para o novo. Uma mensagem descartada assim aparece como
  `(not sent)`.
- `turbid run --local` nunca oferece o Claude.
- Uma sessão que já rodou numa rota local, ou que o Turbid não consegue provar que rodou só no
  Claude, só é retomada numa rota local.

## Depois de uma queda

Se o chat, o terminal ou a máquina cair, o próximo `turbid run` na mesma pasta oferece a conversa
acima do cartão de boas-vindas. Enter com a entrada vazia reabre; digitar começa um chat novo.

- **O que volta:** a conversa, com as mensagens anteriores, e na entrada as mensagens que o Claude
  Code não tinha confirmado e o texto que você estava digitando. Nada é enviado sozinho: uma
  mensagem pode ter chegado logo antes da queda, então leia antes. Imagens não são guardadas.
- **O que é oferecido:** um chat que você não encerrou com `/exit`, `/quit`, Ctrl+D ou Ctrl+C duas
  vezes, por sete dias. Fechar a janela conta como interrupção. Um chat ainda aberto nunca aparece.
- **Os outros:** o `/resume` lista todas as sessões da pasta e marca as interrompidas.
- **Rotas:** uma conversa que rodou num modelo local só reabre numa rota local.
- **O que é salvo:** o texto não enviado, um segundo depois de mudar, no `chat.db` da pasta de dados
  do Turbid. Ele já guarda seus prompts, e só o seu usuário consegue ler. Comandos `!` não são
  salvos.

Uma execução com `--worktree` pertence à worktree dela: rode `turbid run` naquela pasta para receber
a oferta. O `turbid run --auto` não oferece nada.

Pela linha de comando, `turbid run -- --continue` abre a sessão mais nova da pasta,
`turbid run -- --resume <id>` abre aquela, pelo id ou pelo nome do `/rename`, e
`turbid run -- --resume` abre a lista. A regra das conversas locais também vale aqui. No modo com API
key, toda sessão passou pelo proxy, então conta como possivelmente local.

## Suspender

Não existe no Windows, onde Ctrl+Z desfaz a última edição do campo ([windows.pt-BR.md](windows.pt-BR.md)).

Ctrl+Z (ou `kill -TSTP`) devolve o terminal e para o chat; `fg` traz de volta. Quando o terminal
não tem controle de jobs, como em `tmux new 'turbid run'`, nada poderia retomar um chat parado,
então ele não para e explica o motivo.

## Metas medidas

Conferidas a cada push pelo job de CI `chat-gates`, num pseudoterminal real com build release
(`crates/turbid-chat/tests/perf.rs` e `pty.rs`):

| Meta | Limite |
|---|---|
| Primeiro quadro (p95 de 20 aberturas, preparo da rota atrasado em 2 s) | < 50 ms |
| Tecla até o quadro com o Claude transmitindo 5.000 tokens/s (p99) | < 16 ms (< 32 ms por um pseudoconsole do Windows, que soma até 16 ms) |
| Quadro de rolagem com 10.000 mensagens (p99) | < 16 ms |
| Memória residente com 10.000 mensagens | < 60 MB |
| Terminal restaurado após SIGTERM, SIGHUP, panic e Ctrl+Z | sempre |

As cores vêm só do tema (`crates/turbid-tui/src/theme.rs`); um teste falha com qualquer outra cor
literal.
