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

Só um perfil do Chrome fica conectado por vez. Enquanto o Turbid age, o Chrome mostra uma barra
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
- **Senhas e cartões:** nunca são lidos nem preenchidos. Preencha você.

As perguntas aparecem numa janela da extensão, nunca no chat, então nem o modelo nem uma página
conseguem respondê-las. Sem resposta em um minuto, vale não.

**O que isso não garante.** Quais ações são sensíveis e quais campos guardam segredos é um palpite
feito a partir de nomes, tipos e formulários. Um botão com nome incomum, ou em outro idioma, pode
passar, e alguns inofensivos vão perguntar. Um site liberado é usado com o seu login. O texto de
uma página pode tentar enganar o modelo; ele vai marcado como conteúdo da página, o que reduz esse
risco, mas não o elimina.

## As ferramentas

O `browse` recebe uma lista de passos e para no primeiro que falhar:

| Passo | O que faz |
| --- | --- |
| `open <url>`, `back` | Navega na aba atual, ou numa nova quando não há nenhuma |
| `click T`, `fill T 'texto'`, `select T 'opção'` | Age num controle |
| `press <tecla>`, `scroll up\|down` | Teclado (`Enter`, `Escape`, `Ctrl+a`…) e rolagem |
| `wait 'texto'` | Espera o texto aparecer, no máximo 10 s |
| `find 'texto'`, `read [T]` | Procura algo; lê a página ou um elemento |
| `see`, `shot [T]`, `tabs` | O resumo de novo; um screenshot; as abas ao alcance |

`T` é uma referência como `e5` ou um nome entre aspas como `'Entrar'`. `tab: 0` pede uma aba nova.

O `local_browse` entrega uma tarefa inteira a um modelo local e devolve só a resposta e as páginas
usadas. Escolha o backend em `[agents.browse]`. Ele recusa um backend fora desta máquina, que
receberia o texto das páginas, a menos que você defina `navigate.allow_remote_backend = true`.

Com `privacy_routing` ligado, passos que contenham conteúdo só-local são recusados.

Frames de outros sites e shadow roots fechados não são lidos; o resumo avisa quando algum frame
foi pulado.

## Tokens

O `bench/navigate/` o compara com o Claude in Chrome: veja o
[README](../bench/navigate/README.md) (em inglês).
