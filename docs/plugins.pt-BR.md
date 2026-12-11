# Plugins

> [Read in English](plugins.md)

Um plugin é um programa que você escreve, em qualquer linguagem, que o daemon roda ao lado dele
e consulta em pontos fixos de uma requisição: qual alvo tentar primeiro, se reescreve um corpo
antes de um modelo local ver, se escala depois de uma resposta local e, para cada trace, o que
aconteceu (ADR-007). Plugins podem mudar o roteamento, nunca quebrá-lo: um plugin lento, caído
ou errado é ignorado.

Os hooks `route`, `request` e `stream_end` agem no proxy do modo API key (veja
[api-key-mode.pt-BR.md](api-key-mode.pt-BR.md)); o hook `event` recebe todo trace.

## Configuração

Liste o executável em cada hook que ele trata, no `~/.config/turbid/config.toml`:

```toml
[plugins]
route = ["~/.config/turbid/plugins/office-hours.py"]
event = ["~/.config/turbid/plugins/office-hours.py"]
# request = []
# stream_end = []
budget_ms = 20
```

Um `~` no começo é a sua home. O daemon sobe cada executável distinto uma vez só, então um
arquivo listado em dois hooks roda como um processo. O arquivo precisa existir e ser
executável; o `turbid doctor` confere as duas coisas.

## Protocolo

O daemon fala com o plugin pelo stdin e stdout dele em JSON-RPC 2.0, um objeto JSON por linha.
Uma chamada tem um `id` e espera exatamente uma linha de resposta com o mesmo `id`, com um
`result` ou um `error`. O hook `event` é uma notificação: sem `id`, sem resposta.

```text
→ {"jsonrpc": "2.0", "id": 7, "method": "route", "params": {"class": "compaction", "agent_type": null, "session": "s1", "candidates": ["claude:sonnet", "local:qwen"], "rule": "routes[0]"}}
← {"jsonrpc": "2.0", "id": 7, "result": {"candidates": ["local:qwen", "claude:sonnet"]}}
```

Não escreva nada além das respostas no stdout. Logs vão para o stderr: o daemon copia cada
linha do stderr para o log dele, marcada com o nome do plugin. Linhas com mais de 1 MiB são
puladas. Um resultado vazio, `{}`, sempre quer dizer "deixe como está".

## Hooks

| Hook | Quando | Params | Resultado |
| --- | --- | --- | --- |
| `route` | Depois que o roteador escolheu os alvos candidatos, antes do primeiro ser tentado | `class`, `agent_type`, `session`, `candidates`, `rule` | `candidates`: os mesmos alvos reordenados ou menos deles; ou `veto`: um motivo |
| `request` | Antes de um corpo ser mandado para um alvo local | `class`, `body` | `body`: o corpo reescrito, um objeto JSON |
| `stream_end` | Depois de cada resposta de um alvo local | `trace_id`, `class`, `target`, `verdict`, `guard` | `escalate`: `true` para começar um cool-off |
| `event` | Para cada trace (notificação) | `trace`: o registro do trace | nenhum |

Detalhes:

- **`route`**: os plugins rodam na ordem da config, cada um vendo a lista que o anterior
  deixou. Um resultado só pode citar alvos que eram candidatos, cada um uma vez. Um resultado
  que cita outro alvo, cita um duas vezes ou devolve uma lista vazia sem `veto` é ignorado. Um
  `veto` para na hora: nenhum alvo é tentado, e o Claude Code recebe um 529
  `overloaded_error`; o trace diz que um plugin de rota vetou todos os candidatos.
- **`request`**: roda só para alvos locais, na ordem da config, cada um vendo o corpo que o
  anterior deixou. O corpo já cita o modelo local. Um resultado que não é um objeto JSON é
  ignorado.
- **`stream_end`**: `verdict` é `ok`, `repaired`, `failed` ou `gone` (o Claude Code desligou), e
  `guard` é o detalhe do [stream guard](reliability.pt-BR.md#o-stream-guard), quando há um.
  `{"escalate": true}` de qualquer plugin começa um
  [cool-off](reliability.pt-BR.md#escalonamento-e-cool-off) para o Claude nesta sessão e classe
  de requisição, a não ser que esta requisição já tenha começado um.
- **`event`**: o mesmo registro de trace que o `turbid traces --json` mostra: só metadados,
  nunca texto do prompt. O daemon não espera o plugin; um plugin fora do ar, ou 256 linhas
  atrasado, perde eventos.

## Orçamentos e falha aberta

Cada chamada de hook espera no máximo `plugins.budget_ms` milissegundos (20 por padrão).
Responda rápido: guarde estado em memória e faça o trabalho lento fora da chamada.

Plugins falham abertos. Uma chamada que estoura o tempo, um plugin caído ou ausente, uma
resposta que não é JSON-RPC, uma resposta `error` ou um resultado que não serve para o hook é
ignorado: a requisição segue como se aquele plugin não existisse, e o daemon registra um aviso
no log. Um processo de plugin que sai é iniciado de novo depois de 1 s, depois 2 s, 4 s e assim
por diante até 60 s; a espera volta para 1 s quando um processo roda por 60 s.

## Confiança

Um plugin é um programa que roda como você, e o hook `request` vê corpos de requisição
inteiros, com o texto do prompt. Por isso:

- Plugins da sua config de usuário (`~/.config/turbid/config.toml`) rodam.
- Plugins do `.turbid.toml` de um repositório são ignorados até você rodar `turbid trust` para
  aquele arquivo (veja [usage.pt-BR.md](usage.pt-BR.md)), e de novo depois que ele muda.
- O próprio Turbid nunca registra no log os corpos e prompts que manda para os plugins; o que
  um plugin faz com eles é com o plugin.

## O plugin de exemplo

O [`assets/plugins/example-route-plugin.py`](../assets/plugins/example-route-plugin.py) é um
plugin completo em Python 3 para os hooks `route` e `event`:

- `route`: em horário comercial, uma requisição `compaction` vai primeiro para o primeiro
  candidato local; os outros candidatos mantêm a ordem atrás dele. Outras classes, e todas fora
  do horário comercial, ficam como estão. O horário vem de `TURBID_OFFICE_HOURS` como
  `INÍCIO-FIM` em horas locais inteiras (padrão `09-18`, das 09:00 às 17:59).
- `event`: escreve uma linha por trace no stderr, que vai parar no log do daemon.
- Qualquer outra chamada recebe um erro JSON-RPC `-32601`, que o daemon ignora.

Para usar:

```sh
mkdir -p ~/.config/turbid/plugins
cp assets/plugins/example-route-plugin.py ~/.config/turbid/plugins/office-hours.py
chmod +x ~/.config/turbid/plugins/office-hours.py
```

Depois acrescente a seção `[plugins]` de [Configuração](#configuração). Dá para testar à mão,
sem o daemon:

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"route","params":{"class":"compaction","candidates":["claude:sonnet","local:qwen"]}}' \
  | TURBID_OFFICE_HOURS=00-24 ~/.config/turbid/plugins/office-hours.py
# {"jsonrpc": "2.0", "id": 1, "result": {"candidates": ["local:qwen", "claude:sonnet"]}}
```
