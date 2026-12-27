# Turbid Navigate

> [Read in English](navigate.md)

O Turbid Navigate deixa o Claude, ou um modelo local, usar o seu próprio Chrome: ler, pesquisar,
clicar e preencher formulários, com os seus logins. Ele responde com resumos curtos da página e
com o que mudou, em vez de páginas inteiras ou screenshots, para gastar poucos tokens.

Fica desligado até você ligar.

## Como configurar

É preciso o Chrome 125 ou mais novo.

1. Rode `turbid navigate install`. Ele grava os arquivos da extensão e registra o turbid no
   Chrome (no Windows, uma chave em `HKCU\Software\Google\Chrome\NativeMessagingHosts`).
2. Abra `chrome://extensions`, ligue o Modo do desenvolvedor, escolha "Carregar sem compactação"
   e selecione a pasta que o comando mostrou.
3. Rode `turbid feature navigate on` e inicie o `turbid run`.

O `turbid navigate status` diz se os três passos estão feitos. Depois de um `turbid update`, rode
o install de novo e recarregue a extensão. O `turbid navigate uninstall` desfaz o passo 1.

No Windows, um install feito pelo turbid 0.9.0 ou anterior impede o npm de atualizar o turbid
enquanto o Chrome está conectado (`EBUSY`). Desligue a extensão em `chrome://extensions`, rode
`turbid update` e `turbid navigate install` e ligue-a de novo. Installs feitos por versões
posteriores não precisam disso.

Para ele poder enviar arquivos, ligue também "Permitir acesso a URLs de arquivo" nos detalhes da
extensão.

Vários navegadores ou perfis podem ficar conectados, cada um com a extensão. Dê um nome a cada um
no popup da extensão: com mais de um, o Claude pergunta qual usar. Enquanto o Turbid age, o Chrome mostra uma barra
dizendo que a extensão está depurando o navegador: é assim que cliques e teclas de verdade são
enviados. O botão Cancelar dessa barra para o Turbid até você escolher Resume na extensão.

## O que ele pode tocar

- **Abas:** só as do grupo de abas "Turbid", as abertas a partir delas e as que você entregar pelo
  botão da extensão. Ele não consegue nem saber que as outras existem.
- **Sites:** cada site novo pergunta antes, para esta sessão do navegador ou para sempre. Dá para
  revogar na extensão.
- **Ações sensíveis:** enviar um formulário que não seja de busca, e botões ou links curtos que
  pareçam comprar, enviar, publicar, apagar ou dar acesso (em inglês e português), perguntam
  sempre.
- **Senhas e cartões:** nunca são lidos nem preenchidos, e ficam escondidos em screenshots, PDFs e
  gravações. Preencha você.
- **Arquivos que ele envia:** só do projeto, das pastas temporárias do próprio Claude Code e do que
  o Turbid salvou. Pergunta sempre, com nomes, tamanhos e site. Arquivos cobertos por
  `privacy.local_only`, `.env` e arquivos de chave são recusados.
- **Arquivos que ele salva:** cada download pergunta. Tudo vai para `navigate/files` na pasta de
  dados do Turbid; nenhum arquivo é substituído nem aberto.
- **Frames de outros sites:** cada um pergunta pelo próprio site, e só quando o Claude decide lê-lo.
- **Scripts e corpo das respostas:** "acesso de desenvolvedor", uma pergunta separada da do site,
  que vale no máximo até o Chrome fechar.

As perguntas aparecem numa janela da extensão, nunca no chat, então nem o modelo nem uma página
conseguem respondê-las. Sem resposta em um minuto, vale não.

**O que isso não garante.** Quais ações são sensíveis e quais campos guardam segredos é um palpite
feito a partir de nomes, tipos e formulários. Um botão com nome incomum, ou em outro idioma, pode
passar, e alguns inofensivos vão perguntar. Com o acesso de desenvolvedor, um script lê tudo que a
página lê, inclusive uma senha sendo digitada, e age sem perguntar de novo: libere para sites que
você está desenvolvendo, não para o seu banco. As credenciais são tiradas das listas de console e
rede pelo nome e pela aparência, e alguma pode escapar. Um site liberado é usado com o seu login. O texto de
uma página pode tentar enganar o modelo; ele vai marcado como conteúdo da página, o que reduz esse
risco, mas não o elimina.

## As ferramentas

O `browse` recebe uma lista de passos e para no primeiro que falhar:

| Passo | O que faz |
| --- | --- |
| `open <url>`, `back`, `forward` | Navega na aba atual, ou numa nova quando não há nenhuma |
| `click T`, `fill T 'texto'`, `select T 'opção'` | Age num controle |
| `press <tecla>`, `type 'texto'` | Teclas (`Enter`, `Ctrl+a`, `ArrowDown x3`); texto onde está o foco |
| `scroll up\|down\|left\|right [n]`, `scroll to T` | Rolagem |
| `wait 'texto'`, `wait 3` | Espera o texto aparecer, no máximo 10 s; ou alguns segundos |
| `find 'texto'`, `read [T]` | Procura algo, ou os controles mais parecidos; lê a página ou um elemento |
| `see`, `shot [T]`, `tabs`, `close` | O resumo de novo; um screenshot; as abas ao alcance; fecha esta |
| `help [mouse\|files\|dev\|record\|device]` | Os passos abaixo, contados ao Claude só quando ele precisa |
| `hover T`, `rightclick T`, `doubleclick T`, `tripleclick T`, `click T with ctrl`, `drag T to T` | O resto do mouse |
| `shot x,y,l,a`, `window 900x700` | Parte do último screenshot, ampliada; o tamanho da janela |
| `browsers`, `use 'nome'` | Os navegadores conectados; escolhe um |
| `upload T 'caminho'`, `upload T shot`, `drop T 'caminho'` | Envia arquivos, ou o último screenshot |
| `download T`, `pdf ['nome']`, `save shot ['nome']` | Salva arquivos |
| `console ['texto'] [errors]`, `network ['texto']` | O que a página registrou e pediu, desde o primeiro uso naquela aba |
| `response <n>`, `js <código>` | O corpo de uma resposta; um script. Os dois exigem acesso de desenvolvedor |
| `record start`, `record stop`, `record save ['nome']` | Um GIF dos últimos 50 quadros, com os cliques marcados |
| `phone [390x844]`, `phone off` | Tela, toque e user agent de um celular |

`T` é uma referência como `e5`, um nome entre aspas como `'Entrar'`, ou um ponto como `@120,340` no
último screenshot. `tab: 0` pede uma aba nova.

O `local_browse` entrega uma tarefa inteira a um modelo local e devolve só a resposta e as páginas
usadas. Escolha o backend em `[agents.browse]`. Ele recusa um backend fora desta máquina, que
receberia o texto das páginas, a menos que você defina `navigate.allow_remote_backend = true`.

Com `privacy_routing` ligado, passos que contenham conteúdo só-local são recusados.

Shadow roots fechados e frames em sandbox não são lidos; o resumo avisa quando algum frame foi
pulado. `console`, `network` e `js` tratam da própria página, não dos frames de outros sites. O
`find` compara palavras e não chama nenhum modelo, então uma descrição sem nenhuma palavra em comum
com a página não acha nada.

## Tokens

O `bench/navigate/` o compara com o Claude in Chrome: veja o
[README](../bench/navigate/README.md) (em inglês).
