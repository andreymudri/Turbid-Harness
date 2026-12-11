# Modo API key

> [Read in English](api-key-mode.md)

No modo API key o Claude Code fala com um pequeno proxy compatível com a Anthropic dentro do
daemon do turbid, em vez de falar com a Anthropic. Para cada requisição o proxy decide o destino:
um modelo local (Ollama ou llama.cpp) ou o Claude, que o proxy alcança com a sua API key da
Anthropic. Cada decisão fica num trace e pode ser explicada com `turbid why`, e o tuner
transforma o que observa em mudanças de config que você revisa antes de valerem.

O modo assinatura (o padrão, veja [usage.pt-BR.md](usage.pt-BR.md)) não muda: nele o Claude Code
mantém o próprio login e só as ferramentas MCP rodam localmente.

## Avisos de política

- **A Anthropic não dá suporte a rodar o Claude Code contra modelos que não são Claude atrás de
  um gateway.** O modo API key faz exatamente isso para as classes de requisição que você manda
  para um modelo local. A escolha e o risco são seus; quando uma resposta local não for boa o
  bastante, devolva aquela classe para o Claude.
- **Credenciais de assinatura nunca passam pelo proxy.** O proxy só aceita o token por execução
  que o `turbid run` entrega ao Claude Code, e fala com a Anthropic só com a API key do seu
  ambiente. Um login ou token OAuth do claude.ai não é aceito, e o token que o Claude Code envia
  nunca é repassado adiante.

## Configuração

1. Configure um backend local (`turbid init`), como no modo assinatura.
2. Exporte a sua API key da Anthropic. A variável é `ANTHROPIC_API_KEY`, a não ser que você
   indique outra em `proxy.api_key_env`; a chave vem só do ambiente, nunca de um arquivo de
   config.
3. Crie rotas para as classes que você quer rodar localmente (veja [Roteamento](#roteamento)).
   Sem nenhuma rota, toda requisição vai para o Claude.
4. Rode as probes no modelo local para que as rotas possam usá-lo:
   `turbid probe local:<backend>`.
5. Abra o Claude Code com `turbid run --api-key`, ou defina `auth = "api-key"` na config e use o
   `turbid run` normal.

```toml
# ~/.config/turbid/config.toml
auth = "api-key"

[proxy]
listen = "127.0.0.1:4791"      # o padrão

[[routes]]
match.class = ["auxiliary", "compaction"]
to = ["local:qwen8b", "claude:haiku"]

[[routes]]
match.class = "subagent"
match.agent_type = "Explore"
to = ["local:qwen8b", "claude:sonnet"]
```

O `turbid run --api-key`:

1. para com erro quando a variável da chave não está definida ou está vazia;
2. garante que um daemon responde e que o proxy dele escuta em `proxy.listen` (ele liga o modo
   API key num daemon em execução quando precisa);
3. registra no daemon um token aleatório novo (32 bytes, em 64 dígitos hexadecimais), junto com
   o diretório em que foi iniciado;
4. abre o `claude` com `ANTHROPIC_BASE_URL=http://<endereço do proxy>`,
   `ANTHROPIC_AUTH_TOKEN=<token>`, `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1` e
   `ANTHROPIC_DEFAULT_HAIKU_MODEL` (`proxy.models.haiku`, senão o Haiku mais novo da lista de
   modelos da Anthropic, senão `claude-haiku-4-5`), e sem
   `ANTHROPIC_API_KEY` nem a variável da chave, para que o Claude Code nunca veja a chave;
5. registra as ferramentas MCP como no modo assinatura;
6. retira o token quando o `claude` termina.

O proxy roteia as requisições de cada token pela config do diretório em que o `turbid run` foi
iniciado, não pela do daemon: o arquivo do usuário, o `.turbid.toml` daquele repo (as chaves que
exigem confiança só quando ele é confiável) e os ajustes ao vivo. As `routes`, o `mode`, o `pin`
e a privacidade daquele repo valem mesmo quando o daemon foi iniciado em outro lugar.

O `turbid run --api-key --dry-run` mostra esse ambiente (com um token de exemplo) e a linha de
comando do `claude` sem iniciar nada.

Os tokens ficam só na memória do daemon. Quando o daemon reinicia, ele os esquece; um daemon que
o `turbid run` subiu e supervisiona tem o proxy reaberto e o token registrado de novo depois de
reiniciar. Mantenha `proxy.listen` numa porta fixa: com a porta `0` o proxy ganha uma porta nova
a cada início, e uma sessão do Claude Code já aberta continua chamando a antiga.

O daemon lê a API key do próprio ambiente. Um daemon que o `turbid run` subiu herda a chave; um
daemon iniciado de outro jeito (systemd, outro terminal) também precisa da variável, senão todo
alvo Claude conta como indisponível.

## O que o proxy atende

O proxy escuta só em loopback (`127.0.0.1`, `::1` ou `localhost`) e atende dois endpoints:

| Endpoint | O que faz |
| --- | --- |
| `POST /v1/messages` | Roteia a requisição e responde, com ou sem streaming |
| `POST /v1/messages/count_tokens` | Conta tokens (veja [count_tokens](#count_tokens)) |

Qualquer outro caminho recebe um 404 `not_found_error`, e uma requisição sem token registrado
recebe um 401 `authentication_error`. Todo erro mantém o formato da Anthropic,
`{"type":"error","error":{"type":...,"message":...}}`, para que a lógica de nova tentativa e de
recuperação do próprio Claude Code continue funcionando.

Raciocínio no Ollama: os modelos Claude só raciocinam quando o pedido solicita, mas o Qwen3 e
outros modelos com raciocínio no Ollama raciocinam por padrão. Um pedido sem o campo `thinking` é
enviado ao Ollama com `"thinking": {"type": "disabled"}` (o Ollama usa o nível mais baixo do modelo
quando ele não consegue desligar o raciocínio). Sem isso, pedidos curtos, como títulos de sessão,
gastam todo o `max_tokens` raciocinando e voltam vazios. Pedidos que pedem raciocínio o mantêm.

## Roteamento

O proxy lê a classe da requisição do cabeçalho `x-claude-code-request-class`, que o Claude Code
envia quando `CLAUDE_CODE_GATEWAY_HINT_HEADERS=1` está definido (o `turbid run` define):
`main`, `subagent`, `workflow`, `compaction`, `auxiliary` ou `mcp`. Uma requisição sem ele conta
como `main`. O tipo de subagente vem de `x-claude-code-agent-type`, e a sessão de
`x-claude-code-session-id`, senão do `metadata.user_id` do corpo.

A decisão segue esta ordem:

1. **Pin.** Um pin ao vivo da sessão, senão o pin ao vivo global, senão `pin` quando
   `mode = "pin"`. Um alvo fixado é usado sozinho (regra `pin`).
2. **Regras.** A primeira entrada de `[[routes]]` cujo `match.class` contém a classe e cujo
   `match.agent_type`, quando definido, é igual ao tipo de subagente (sem diferenciar maiúsculas).
   A lista `to` dela é a lista ordenada de candidatos (regra `routes[<índice>]`). Quando nenhuma
   rota casa, a requisição vai para `claude:<apelido do modelo pedido>` (regra `default`).
3. **Cache sticky** (`features.cache_sticky`). O alvo que esta sessão usou para esta classe nos
   últimos 5 minutos passa para a frente enquanto estiver disponível, para o cache de prompt da
   Anthropic continuar quente (regra `sticky`). Uma requisição com pin não deixa sticky para
   trás, e definir ou limpar um pin esquece os alvos sticky da sessão (de todas as sessões, para
   o pin global), então o `turbid route auto` volta de fato às regras.
4. **Cota** (`features.quota_routing`). Quando a fração usada da janela de rate limit da
   Anthropic chega a `quota.threshold` (padrão 0.8) e a classe está em `quota.classes` (padrão
   `auxiliary`, `compaction`, `subagent`), os candidatos locais passam para a frente (regra
   `quota`). A fração vem dos cabeçalhos `anthropic-ratelimit-*-limit` e `-remaining` da última
   resposta da Anthropic; vale o limite mais usado.
5. **Preferir local** (`mode = "prefer-local"`). Os candidatos locais passam para a frente
   (regra `prefer-local`).
6. **Disponibilidade e probes.** Candidatos indisponíveis saem: um backend local desativado, fora
   do ar, ou pausado porque outro programa ocupa a GPU (ou com `features.local_agents`
   desligada), e todo alvo Claude enquanto não houver API key. Com `probes.required` (o padrão)
   um candidato local também sai quando não tem um scorecard recente e aprovado para a classe;
   um alvo fixado por pin não depende das probes.
7. **Privacidade** (`features.privacy_routing`). Uma requisição que carrega conteúdo só-local
   perde os candidatos Claude (regra `privacy`); veja [Privacidade](#privacidade).
8. O primeiro candidato que sobra atende a requisição; os outros são os fallbacks dela. Quando
   não sobra nenhum, o Claude Code recebe um 529 `overloaded_error` dizendo por que cada
   candidato foi pulado.

### Alvos locais

Para um alvo local, o `model` do corpo da requisição vira o `model` do backend, e o `model` da
resposta volta a ser o que o Claude Code pediu. A requisição espera uma vaga na fila do backend:
compaction antes de trabalho auxiliar. Os streams passam evento a evento, sem buffer, e enquanto
o modelo local não envia nada (ou a requisição espera vaga) o proxy envia um `event: ping` a cada
5 segundos.

Erros locais são reescritos do jeito que a Anthropic diria: estouro de contexto vira um 400
`invalid_request_error` com as contagens de tokens (`prompt is too long: N tokens > M maximum`,
lidas pelo texto do servidor, seja qual for a ordem em que ele as dá; quando o servidor não dá a
contagem, N fica um acima do limite), outro 4xx vira um 400
`invalid_request_error`, e o resto um 529 `overloaded_error`.

### Alvos Claude

Para um alvo `claude:` a requisição vai para `proxy.upstream` com a API key em `x-api-key`, e a
resposta da Anthropic passa sem mudança. Quando o apelido do alvo (`haiku`, `sonnet`, `opus`) é
diferente do apelido do modelo pedido, o modelo vira `proxy.models.<apelido>` quando definido
(`proxy.haiku_model` também vale para o Haiku), senão o modelo mais novo dessa família na lista
`GET /v1/models` da Anthropic (guardada por uma hora), senão `claude-haiku-4-5`,
`claude-sonnet-4-5` ou `claude-opus-4-5`; outro nome de alvo é enviado como está escrito.

### Fallback

Quando um alvo falha antes de qualquer conteúdo chegar ao Claude Code, o próximo candidato
assume a requisição de forma transparente; um 429 ou 5xx da Anthropic também cai para o próximo
enquanto houver candidato. O trace fica com o veredito `escalated`, cita o primeiro alvo e
registra o que atendeu. Depois que algum conteúdo foi enviado, uma falha encerra o stream com um
evento `error` da Anthropic, já que bytes enviados não voltam.

Um stream 200 da Anthropic cujo primeiro evento (fora os `ping`) é um `error` também cai para o
próximo candidato enquanto houver um; o proxy segura o stream até esse primeiro evento. Sem
candidato, ele passa como veio. Todo evento `error` que chega ao Claude Code deixa o trace com o
veredito `failed`.

### count_tokens

O `POST /v1/messages/count_tokens` é roteado como uma mensagem. Ele pergunta ao backend local
escolhido quando esse backend sabe contar tokens, senão à Anthropic (com chave, só quando a
requisição não tem conteúdo só-local, e nunca quando ela é roteada para um alvo local), senão
responde uma estimativa de um token a cada quatro caracteres de texto.

## Pins

```sh
turbid route pin local:qwen8b                 # toda sessão, até `route auto` ou um restart
turbid route pin claude:opus --session <id>   # só uma sessão do Claude Code
turbid route auto                             # volta às regras para toda sessão
turbid route auto --session <id>
```

Os pins são ao vivo: ficam no daemon em execução e somem quando ele reinicia. Um pin local
precisa citar um backend configurado. Para um pin que dure, defina `mode = "pin"` e
`pin = "<alvo>"` na config; um pin ao vivo tem precedência sobre ele. O `turbid why` e a tela
Traffic da TUI mostram a sessão de cada requisição.

### Mantendo uma tarefa longe do Claude

Para trabalho que só o modelo local deve ver (por exemplo, tarefas que um modelo de nuvem recusa),
escolha o modelo local você mesmo antes de começar. O Turbid nunca detecta recusas e nunca
reenvia nada por conta própria.

- **Duradouro (recomendado):** uma pasta para esse trabalho com um `.turbid.toml` contendo
  `mode = "pin"` e `pin = "local:<backend>"`, confiado com `turbid trust` (a chave `pin` exige
  confiança). Toda requisição de toda sessão iniciada ali vai para o local, desde a primeira, e
  isso sobrevive a um restart do daemon. Se o pin faltar (por exemplo, o arquivo não é confiado),
  `mode = "pin"` responde um erro em vez de rotear pelas regras.
- **Ao vivo:** `/turbid:local <backend>` (ou `turbid route pin local:<backend>`) antes do primeiro
  prompt. Um pin ao vivo some quando o daemon reinicia, e aí as requisições seguem as regras.

Uma requisição fixada não tem fallback, nunca inicia um cool-off de escalonamento, e o
`count_tokens` dela é estimado em vez de ir para a Anthropic. Depois de `/turbid:auto`, o próximo
turno da mesma sessão manda todo o histórico para onde as regras apontarem, Claude incluído:
comece uma sessão nova. O modo assinatura não faz isso, porque nele o Claude Code fala direto com
o Claude.

## Probes

Uma probe é uma pequena bateria de admissão rodada contra um alvo local: `echo` e `title`
(auxiliary), `summary` e `long_context` (compaction), `tool_call` e `json_args` (subagent). Um
alvo passa numa classe quando todos os casos daquela classe passam; o scorecard (alvo, modelo,
horário, resultados e classes aprovadas) fica em `scorecards.json`.

```sh
turbid probe local:qwen8b   # roda a bateria agora e mostra cada caso
turbid probes               # o último scorecard de cada alvo testado
```

Com `probes.required` ligado, um alvo local só recebe uma classe quando o scorecard dele para
aquela classe passou e tem menos de `probes.max_age_days` (padrão 14). Classes fora da bateria
(`main`, `workflow`, `mcp`) nunca passam, então com probes obrigatórias só um pin as manda para um
modelo local. O daemon roda de novo, em prioridade de segundo plano, as probes de todo alvo local
usado nas rotas cujo scorecard falta ou venceu: um minuto depois de iniciar e então a cada 10
minutos, enquanto `probes.required` estiver ligado. Na tela Probes da TUI (`3`), `r` roda de novo
as probes do alvo selecionado.

## Privacidade

Com `features.privacy_routing` ligada e rótulos em `privacy.local_only` (globs de caminho,
`vault:<glob>` ou `tag:<nome>`), o turbid tira impressões digitais do conteúdo só-local que as
próprias ferramentas dele leem: arquivos lidos ou buscados pelos agentes locais e pelo
`local_summarize`, e notas do vault lidas pelo turbid. Um rótulo de caminho é comparado com o
caminho canônico do arquivo dentro do repo, então `src/../secrets/db.md`, um caminho absoluto ou
um symlink para o arquivo conta como `secrets/db.md`. O armazenamento, `fingerprints.db`, guarda
o nome da origem e hashes, nunca o texto:

- um hash por janela de 12 palavras do texto (em minúsculas, espaços colapsados);
- um hash por linha de pelo menos 8 caracteres (aparada, espaços colapsados, em minúsculas);
- um hash por token separado por espaço de pelo menos 12 caracteres que tenha um dígito ou um
  símbolo, como `DB_PASSWORD=hunter2-prod-Xk29`.

O proxy confere cada requisição contra esse armazenamento quando qualquer camada de config
daquela requisição (o arquivo do usuário, o do repo ou um ajuste ao vivo) define
`features.privacy_routing = true`, mesmo que uma camada posterior a desligue: a privacidade falha
fechada. Uma requisição carrega conteúdo com impressão digital quando divide pelo menos três
janelas de 12 palavras com uma origem, tem uma das linhas dela como linha própria, ou tem um dos
tokens dela. Essa requisição só pode ir para um alvo local; quando nenhum alvo local pode
atender, o Claude Code recebe um 400 `invalid_request_error` e nada é enviado à Anthropic.

As ferramentas MCP também seguram esse conteúdo longe do Claude. A resposta de uma execução de
agente local que leu um arquivo só-local (ou recebeu uma nota só-local do vault entre os
resultados da busca) é retida, citando o conteúdo ou não, a menos que `privacy.allow_summaries`
esteja ligada; com ela ligada, só são retidas as respostas que carregam conteúdo com impressão
digital.

A detecção tem limites:

- Só o conteúdo que as ferramentas do turbid leram ganha impressão digital. Um arquivo que o
  Claude Code lê com as próprias ferramentas, e que o turbid nunca viu, não é reconhecido.
- Um trecho menor que três janelas (umas 14 palavras seguidas) só é reconhecido por uma linha
  inteira ou um token marcante. Um segredo curto feito só de letras, ou com menos de 12
  caracteres, dentro de uma linha maior não é reconhecido; nem conteúdo reescrito, traduzido,
  recodificado ou quebrado em linhas de outro jeito.
- Linhas curtas também ganham impressão digital, então uma linha comum de um arquivo só-local
  (um título, uma tag de fechamento) também mantém na máquina a requisição que a contém.

## Traces e `turbid why`

Cada mensagem que passa pelo proxy gera um trace com origem `proxy`: classe, tipo de subagente,
sessão, alvo, regra, motivo, tokens, tempo até o primeiro token, duração e veredito. Os traces
guardam só metadados, nunca o texto do prompt ou da resposta.

```sh
turbid traces --origin proxy
turbid why                 # a requisição mais recente
turbid why <id-do-trace>   # uma requisição
```

O `turbid why` mostra o trace e explica a decisão uma frase por linha, por exemplo
`routes[0] matched class auxiliary`, `local:qwen8b skipped: never probed for auxiliary` ou
`fell back to claude:haiku`. A tela Traffic da TUI mostra a mesma regra e o mesmo motivo da
requisição selecionada, e a Overview mostra o endereço do proxy e os pins ativos.

## O tuner e as propostas

Com `features.tuner` ligada, o daemon roda o tuner a cada 6 horas; o `turbid tune` roda agora.
Ele lê os traces dos últimos 7 dias e os scorecards e, com pelo menos 20 traces de evidência,
pode propor:

- mandar primeiro para um alvo local uma classe que foi para o Claude, quando esse alvo tem um
  scorecard recente e aprovado para a classe, falha em menos de 2% das outras requisições dele e
  tem um shadow replay recente e aprovado da classe (veja
  [reliability.pt-BR.md](reliability.pt-BR.md));
- tirar um alvo local da rota de uma classe quando ele falhou ou escalou pelo menos 10% dela;
- transformar em regra um pin que toda requisição de uma classe usou.

Uma proposta é um diff do arquivo que tem as rotas (o `.turbid.toml` do repositório quando as
rotas vêm dele, senão o `config.toml`), com a justificativa e os ids de trace que a sustentam.
Ela parte das rotas desse arquivo como ele está no disco (das carregadas só quando o arquivo não
tem nenhuma), então rotas que você adicionou à mão ficam, e reescreve só as entradas
`[[routes]]`: comentários, layout e todas as outras chaves ficam como estão. Nada muda até você
aprovar:

```sh
turbid proposals                 # lista
turbid proposals show <id>       # justificativa, evidência e diff
turbid proposals approve <id>    # grava o arquivo e recarrega a config
turbid proposals reject <id>
```

A tela Proposals da TUI (`4`) mostra o mesmo, com `a` para aprovar e `x` para rejeitar, cada um
confirmado com `y`. Uma proposta cujo arquivo mudou depois que ela foi feita vira `stale` e não
pode mais ser aprovada; rode `turbid tune` de novo. Um arquivo de repositório só é editado
enquanto é confiável, e uma mudança que não carrega é desfeita. As propostas ficam em
`proposals/` no diretório de dados.

## `turbid doctor` no modo API key

Com `auth = "api-key"`, o `doctor` também verifica se a variável da chave está definida (ele
nunca mostra o valor), se o proxy do daemon está escutando e se todo alvo local usado nas rotas
tem um scorecard recente.

## Arquivos

| O quê | Onde |
| --- | --- |
| Scorecards | `~/.local/share/turbid/scorecards.json` |
| Propostas | `~/.local/share/turbid/proposals/` |
| Impressões digitais do conteúdo só-local | `~/.local/share/turbid/fingerprints.db` |

Com `TURBID_HOME` definido, eles ficam nessa pasta, como os outros arquivos de dados.

## Resolvendo problemas

- **`API-key mode needs your Anthropic API key in $ANTHROPIC_API_KEY`.** Exporte a chave, ou
  indique em `proxy.api_key_env` a variável que você usa.
- **Toda requisição falha com um 529 `overloaded_error` citando `claude:...`.** O daemon não tem
  a API key no ambiente. Pare o daemon (`turbid daemon stop`) e abra o Claude Code de novo com
  `turbid run --api-key` num shell em que a chave esteja exportada.
- **Uma rota nunca usa o modelo local.** Rode `turbid why`: `never probed for <classe>` ou
  `probe not passed for <classe>` quer dizer que o alvo precisa passar nas probes
  (`turbid probe local:<backend>`); `unavailable` quer dizer que o backend está fora do ar,
  desativado ou pausado.
- **`could not listen on 127.0.0.1:4791`.** Outro programa usa a porta; mude `proxy.listen`.
- **O Claude Code recebe 401 `authentication_error`.** O token dele não está registrado: o daemon
  reiniciou, ou o Claude Code não foi aberto pelo `turbid run`. Abra de novo com
  `turbid run --api-key`.
- **Uma requisição com conteúdo só-local é recusada.** Nenhum alvo local pôde atender; ative um
  backend local para essa classe, ou tire o rótulo de `privacy.local_only`.
