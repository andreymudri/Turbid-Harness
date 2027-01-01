# Configuração

> [Read in English](configuration.md)

O Turbid lê sua política de quatro camadas. Cada uma pode ser parcial: só precisa das chaves que
muda.

## As quatro camadas

A camada posterior vence:

| # | Camada | Onde | Conteúdo típico |
| --- | --- | --- | --- |
| 1 | Padrão | embutida no binário | todas as chaves abaixo, com o padrão indicado |
| 2 | Usuário | `~/.config/turbid/config.toml` (ou `$TURBID_HOME/config/config.toml`) | backends, agentes, ferramentas, preços |
| 3 | Repositório | `.turbid.toml`, procurado do diretório atual para cima | rotas, modo, features |
| 4 | Ao vivo | definida em execução, pela TUI ou por `turbid feature ... --session-only` | um ajuste temporário |

Como as camadas se combinam:

- **Tabelas se mesclam chave a chave.** Um arquivo de repositório que define
  `[backends.qwen8b] url = "..."` muda só essa URL; o modelo e o contexto do seu arquivo de
  usuário continuam valendo.
- **Arrays substituem o array inteiro.** `routes`, `tools`, `match.class`, `privacy.local_only` e
  qualquer outra lista vêm inteiras da última camada que as define; nunca são concatenadas.
- **Chaves desconhecidas são erro.** Um erro de digitação como `vualt = true` interrompe o
  carregamento com uma mensagem que nomeia a chave e o arquivo, em vez de ser ignorado.
- **Erros de sintaxe nomeiam o arquivo e a linha.**

`turbid config explain` mostra o valor efetivo de cada chave e a camada de onde ele veio.

## Chaves que exigem confiança

Um arquivo de repositório sempre pode definir `mode`, `auth`, `features`, `routes`, `privacy`,
`escalation`, `pricing`, `quota`, `probes`, `shadow`, `command_risk`, `prefix_cache` e
`schema_dialects`. As chaves abaixo podem executar código ou abrir conexões; por isso, num
arquivo de repositório, elas são ignoradas até você rodar `turbid trust` nesse repositório
(ADR-017):

- `backends`
- `agents`
- `tools`
- `vault`
- `plugins`
- `proxy`
- `pin`
- `capture`
- `otel`
- `self_repair`
- `claude_plugins`
- os comandos em `gates.rust`, `gates.ts`, `gates.python` e `gates.go`, e
  `gates.duplication_command`

Enquanto não for confiado, um arquivo de repositório também não consegue afrouxar ajustes de
segurança abaixo do que a sua configuração de usuário e os ajustes ao vivo definem: ele não
desliga `features.command_risk`, não rebaixa `command_risk.action` (`off` < `warn` < `block`) e
não liga `privacy.allow_summaries` (essas chaves são ignoradas e listadas como as de cima), e as
listas `privacy.local_only` e `command_risk.extra_tools` dele somam às suas em vez de
substituí-las. Desligar `features.privacy_routing` num arquivo de repositório mantém o conteúdo
só local filtrado sempre que outra camada o ligou.

A confiança é registrada sobre o conteúdo do arquivo e de cada manifesto de ferramenta que as
entradas de `tools` trazem do repositório (um arquivo listado, ou os `*.toml` de uma pasta
listada): quando o arquivo ou um desses manifestos muda, ou um manifesto é adicionado, ele
precisa ser confiado de novo. O daemon confere isso toda vez que carrega a config de um
repositório, então uma edição feita com ele rodando também é pega. Se você definir `features.repo_trust = false` na configuração de usuário (ou ao vivo), os
arquivos de repositório passam a valer sem esse passo; um arquivo de repositório não consegue
desligar isso para si mesmo.

## Todas as chaves

### Nível superior

| Chave | Padrão | Significado |
| --- | --- | --- |
| `mode` | `"auto"` | `auto` (regras de rota), `pin` (um alvo para a sessão) ou `prefer-local` |
| `auth` | `"subscription"` | `subscription` (o Claude Code faz o próprio login) ou `api-key` (proxy do M2) |
| `tools` | `[]` | Caminhos de manifestos de ferramentas: um arquivo `.toml` ou um diretório deles |
| `pin` | nenhum | O alvo de todas as requisições quando `mode = "pin"`, como `"claude:sonnet"` ou `"local:qwen8b"`. Um pin ao vivo (`turbid route pin`) tem precedência |

### `[features]`

Toda capacidade é um toggle (ADR-015). Uma feature desligada não custa nada em execução.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `local_agents` | `true` | `local_explore` / `local_review` e a orientação de delegação |
| `repo_trust` | `true` | Exige `turbid trust` para as chaves restritas do repositório |
| `gpu_scheduler` | `true` | Fila por prioridade em cada backend; pausa os backends desta máquina enquanto outro processo usa a GPU |
| `privacy_routing` | `false` | Mantém local o conteúdo de `privacy.local_only` (M2) |
| `cache_sticky` | `true` | Prefere o backend que já tem o cache do prompt |
| `quota_routing` | `true` | Leva em conta a cota da assinatura (M2) |
| `tuner` | `true` | Propõe mudanças de rota como diffs, nunca as aplica ao vivo |
| `self_repair` | `"manual"` | `off` ou `manual`; `scheduled` está reservado e por enquanto age como `manual` |
| `vault` | `true` | Reexpõe o vault-mcp só para leitura e embasa o `local_ask` nele |
| `socket_activation` | `true` | Permite ativação do daemon por socket do systemd |
| `self_update` | `"notify"` | Reservado: aceito, mas ainda sem efeito; atualize com `turbid update` |
| `otel` | `false` | Exportação OpenTelemetry (M3) |
| `served_context` | `true` | Descobre o contexto que o servidor local serve de verdade, limita o tamanho do prompt a ele (as ferramentas locais e o chat dimensionam os prompts por ele também) e sinaliza respostas que parecem truncadas |
| `command_risk` | `true` | Classifica toda chamada de `Bash` de um modelo local pelo estrago que ela pode fazer e age conforme `command_risk.action` |
| `schema_dialects` | `true` | Reescreve os schemas das ferramentas com as palavras-chave de JSON Schema que cada tipo de backend local aceita, e aprende as que um backend rejeita |
| `prefix_monitor` | `true` | Estima quanto de cada prompt local o cache de prefixo do servidor consegue reaproveitar e diz a causa quando não consegue |
| `quality_gates` | `false` | Dá a todo `turbid run` os hooks dos gates de qualidade e as regras de código ([gates.pt-BR.md](gates.pt-BR.md)); `turbid run --gates` faz isso num run |
| `navigate` | `false` | Oferece `browse` e `local_browse`, que usam o seu Chrome pela extensão do Turbid ([navigate.pt-BR.md](navigate.pt-BR.md)). Um arquivo de repositório só consegue ligar depois de confiado |

`served_context`, `command_risk`, `schema_dialects` e `prefix_monitor` estão descritas em [reliability.pt-BR.md](reliability.pt-BR.md#contexto-servido-e-truncamento).

### `[backends.<nome>]`

Nenhum backend por padrão; `turbid init` escreve um para o servidor que encontrar.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `kind` | obrigatório | `ollama`, `llama-cpp`, `vllm`, `sglang`, `lm-studio` (`lmstudio` também é aceito), `openai` (qualquer servidor com o `/v1/chat/completions` da OpenAI), `qe` (nosso próprio engine) ou `anthropic` |
| `url` | obrigatório | URL base `http://` ou `https://` do servidor |
| `model` | nenhum | Nome do modelo que o servidor deve usar |
| `context` | nenhum | Janela de contexto em tokens. Sem valor, o Turbid acompanha o que o servidor serve (`/api/ps` do Ollama, `/props` do llama.cpp); com valor, limita o Turbid ao menor entre ele e a janela servida. Veja [reliability.pt-BR.md](reliability.pt-BR.md#contexto-servido-e-truncamento) |
| `slots` | `1` | Quantas requisições ele roda ao mesmo tempo (no mínimo 1; o `qe` atende uma por vez, então 1) |
| `enabled` | `true` | Use `false` para manter um backend declarado mas sem uso |
| `api_key_env` | nenhum | Todo kind menos `anthropic`: variável de ambiente cujo valor vai como `Authorization: Bearer <chave>` em toda requisição, health checks inclusive (nada quando não definida ou vazia) |
| `trusted_remote` | `false` | Backend em outro host que você controla. Conteúdo local-only nunca vai para um backend que sai desta máquina: um backend `anthropic`, um modelo de nuvem do Ollama (`:cloud`, `-cloud`) ou uma URL que não é `localhost`, endereço de loopback ou `unix:`. Um backend com `ssh` também conta como outro host. Com `true`, o conteúdo local-only pode ir para esse host; não vale para modelos de nuvem |
| `ssh` | nenhum | Acessa o servidor por um túnel SSH: `usuario@host` ou um `Host` do `~/.ssh/config`. O daemon roda `ssh -N -L` (sem pedir senha: use chave ou agent) e o reinicia quando cai; a `url` passa a ser o endereço `http://` do servidor visto desse host. Veja [Máquinas de GPU remotas e o qe](#máquinas-de-gpu-remotas-e-o-qe) |

#### Máquinas de GPU remotas e o qe

Backends `qe` e `openai` falam o chat completions da OpenAI: o Turbid traduz cada requisição
e a resposta em streaming de e para o Anthropic Messages, então o stream guard, a escalação
e os traces funcionam como em qualquer outro backend. Imagens não são aceitas, e thinking não
é pedido. Sem `model`, um backend `openai` usa o primeiro modelo que o `/v1/models` lista; um
backend `qe` usa `qe`.

Um backend está *nesta máquina* quando a URL é `localhost`, um endereço de loopback ou
`unix:` e ele não tem `ssh`. Só esses param enquanto outro programa usa a GPU
(`features.gpu_scheduler`): uma DGX ou qualquer outra máquina continua atendendo enquanto você
joga. Quando o primeiro alvo local de uma rota está pausado ou ocupado (todos os slots em uso,
com trabalho esperando), o roteador passa para o próximo alvo local da rota, e o `turbid why`
diz para onde foi (`using local:dgx (via ssh dgx)`).

```toml
# qe nesta máquina
[backends.qe]
kind = "qe"
url = "http://127.0.0.1:11500"

# vLLM numa DGX Spark, por ssh; a porta fica fechada na rede
[backends.dgx]
kind = "vllm"
url = "http://127.0.0.1:8000"     # visto da DGX
ssh = "dgx"                        # um Host do ~/.ssh/config
model = "Qwen/Qwen3-32B"
slots = 8
trusted_remote = true              # máquina sua: conteúdo local-only pode ir para lá

# um servidor de datacenter com API compatível com a OpenAI e uma chave
[backends.h100]
kind = "openai"
url = "https://gpu.example.com"
api_key_env = "H100_API_KEY"
slots = 16

[[routes]]
match.class = ["auxiliary", "compaction"]
to = ["local:qe", "local:dgx", "claude:haiku"]
```

O `turbid doctor` verifica cada um: backends remotos com o tempo de ida e volta, um 401 ou
403 pedindo `api_key_env`, e backends com túnel pelo daemon em execução (inicie-o antes).

### `[[routes]]`

Nenhuma rota por padrão. A primeira rota que casar vence.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `match.class` | `[]` | Uma classe ou uma lista: `main`, `subagent`, `workflow`, `compaction`, `auxiliary`, `mcp` |
| `match.agent_type` | nenhum | Tipo de subagente do Claude Code, como `Explore` |
| `to` | obrigatório | Alvos em ordem: `local:<backend>` ou `claude:<alias>`; não pode ser vazio |

### `[agents.<nome>]`

Agentes locais expostos por MCP (ADR-016), como `explore` e `review`.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `backend` | obrigatório | Nome de uma chave de `backends` |
| `tools` | `["read", "grep", "glob"]` | Subconjunto de `read`, `grep`, `glob`, `list`, `vault_search` |
| `max_steps` | `12` | Orçamento de passos, de 1 a 64 |

### `[privacy]`

| Chave | Padrão | Significado |
| --- | --- | --- |
| `local_only` | `[]` | Globs, `vault:<glob>` ou `tag:<nome>` que devem ficar locais (ADR-019) |
| `allow_summaries` | `false` | Permite que `local_summarize`, e execuções de agentes locais que leram conteúdo só local, devolvam a resposta ao Claude, e permite que `local_ask` use notas só locais do vault como base da resposta (respostas que citam conteúdo com impressão digital continuam retidas) |

Um glob de caminho casa com caminhos relativos ao repositório (`secrets/**`); um glob sem `/`,
como `*.pem`, também casa com esse nome de arquivo em qualquer pasta. `vault:<glob>` casa com
caminhos de notas do vault e `tag:<nome>` com notas que têm essa tag, com ou sem `#`, sem
diferenciar maiúsculas.

### `[proxy]`

O proxy local compatível com a Anthropic com que o Claude Code conversa no modo API key
(`auth = "api-key"`).

| Chave | Padrão | Significado |
| --- | --- | --- |
| `listen` | `"127.0.0.1:4791"` | `host:porta` de loopback onde o proxy escuta (`127.0.0.1`, `[::1]` ou `localhost`) |
| `upstream` | `"https://api.anthropic.com"` | URL base da API da Anthropic para alvos `claude:` |
| `api_key_env` | `"ANTHROPIC_API_KEY"` | Variável de ambiente que guarda a API key da Anthropic |
| `models.haiku` | nenhum | Id do modelo Haiku: o que o alias Haiku do Claude Code recebe, e o que o proxy envia à Anthropic quando um alvo `claude:haiku` atende uma requisição de outra família |
| `models.sonnet` | nenhum | Id do modelo que o proxy envia à Anthropic para um alvo `claude:sonnet` que atende outra família |
| `models.opus` | nenhum | Id do modelo que o proxy envia à Anthropic para um alvo `claude:opus` que atende outra família |
| `haiku_model` | nenhum | Nome antigo de `models.haiku`, ainda lido quando `models.haiku` não está definido |

Uma família sem modelo definido recebe o modelo mais novo dessa família na lista
`GET /v1/models` da Anthropic (que vem do mais novo para o mais antigo; o daemon a guarda por uma
hora) e, quando a lista não pode ser lida, `claude-haiku-4-5`, `claude-sonnet-4-5` ou
`claude-opus-4-5`. O `turbid config check` aponta um id de modelo vazio ou com espaços, e um
`haiku_model` diferente de `models.haiku`. A tabela `[proxy]` inteira, `models` incluído, é
ignorada num arquivo de repo não confiável.

### `[quota]`

Roteamento ciente de cota (ADR-020), ativo enquanto `features.quota_routing` está ligado.
Quando a fração usada da janela de rate limit da Anthropic chega a `threshold`, as requisições
das classes listadas tentam seus alvos locais antes dos alvos Claude.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `threshold` | `0.8` | Fração da janela, de `0.0` a `1.0` |
| `classes` | `["auxiliary", "compaction", "subagent"]` | Classes de requisição que passam a tentar o local primeiro |

### `[probes]`

Probes de admissão: uma bateria curta de requisições por classe (`auxiliary`, `compaction`,
`subagent`) em que um alvo local precisa passar antes de receber essa classe.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `required` | `true` | Pula um alvo local para uma classe até ele ter um scorecard aprovado nela. Um alvo fixado por pin não depende dos probes |
| `max_age_days` | `14` | Um scorecard mais velho que isso conta como ausente (no mínimo 1) |

### `[escalation]`

| Chave | Padrão | Significado |
| --- | --- | --- |
| `max_bad_tool_calls` | `2` | Chamadas de ferramenta inválidas que um agente local pode fazer antes de parar |
| `cooloff_turns` | `3` | Turnos até um alvo que escalou ser tentado de novo (M3) |
| `max_repeats` | `3` | A mesma chamada de ferramenta tantas vezes seguidas é um loop; `0` desliga a checagem |
| `loop_window` | `200` | Caracteres do texto recente da resposta onde se procura um trecho repetido; `0` desliga a checagem de loop no texto |
| `loop_repeats` | `3` | Repetições de um trecho de 40 caracteres dentro de `loop_window` que formam um loop (no mínimo 2) |

### `[plugins]`

Comandos de hook (M3). As quatro listas de hook têm padrão `[]`.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `route`, `request`, `stream_end`, `event` | `[]` | Executáveis de plugin para cada hook |
| `budget_ms` | `20` | Milissegundos que qualquer chamada de hook (`route`, `request`, `stream_end`) pode levar antes de a resposta ser ignorada (no mínimo 1); as notificações `event` não são esperadas |

### `[claude_plugins]`

Quais plugins do Claude Code carregam em cada tipo de run; veja
[claude-plugins.pt-BR.md](claude-plugins.pt-BR.md). O nome pode ser o nome do plugin, o nome
da entrada no marketplace ou o id (`nome@origem`).

| Chave | Padrão | Significado |
| --- | --- | --- |
| `claude_off` | `[]` | Plugins fora dos runs que falam com o Claude |
| `local_off` | `[]` | Plugins fora dos runs local-only |
| `local_mcp` | `[]` | Plugins cujos servidores MCP sobem nos runs local-only |
| `skill_listing` | `"auto"` | `auto` limita a lista de skills de um run local-only a `listing_share` da janela quando a lista dos plugins não cabe nela; `full` nunca limita |
| `listing_share` | `5` | Porcentagem da janela local que a lista pode ocupar com `auto` (1 a 100) |
| `listing_chars` | ausente | Um limite fixo em caracteres para runs local-only, acima de `skill_listing` |

### `[vault]`

| Chave | Padrão | Significado |
| --- | --- | --- |
| `command` | `["npx", "-y", "@andreymudri/vault-mcp"]` | Inicia o vault-mcp por stdio |
| `path` | nenhum | Pasta do vault, para a busca de reserva só de leitura |
| `learn_domain` | `"turbid"` | Domínio usado para as notas do vault sobre o Turbid |
| `learn` | `false` | Registra aprendizados com `vault_learn` em `learn_domain` (M3). Desligado: nada é escrito no vault |

### `[capture]`

O armazenamento de capturas que o shadow replay lê (M3). Desligado por padrão; quando ligado,
corpos de requisição e respostas do Claude ficam em disco em arquivos que só você lê (0600).

| Chave | Padrão | Significado |
| --- | --- | --- |
| `enabled` | `false` | Guarda corpos de requisição e respostas servidos pelo Claude, por classe |
| `max_per_class` | `200` | Capturas mais novas mantidas por classe de requisição (no mínimo 1) |

### `[shadow]`

Quando um shadow replay conta como evidência para mandar uma classe a um alvo local (M3). O
tuner nunca propõe mandar uma classe primeiro para um alvo local sem um run aprovado, seja qual
for o `probes.required`.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `min_agreement` | `0.9` | Fração das requisições reexecutadas em que a resposta local precisa concordar, de `0.0` a `1.0` |
| `min_samples` | `20` | Mínimo de requisições reexecutadas para uma rodada contar (no mínimo 1) |

### `[otel]`

Exportação OpenTelemetry, usada quando `features.otel` está ligado (M3, ADR-023).

| Chave | Padrão | Significado |
| --- | --- | --- |
| `endpoint` | `"http://127.0.0.1:4318/v1/traces"` | Endpoint de traces OTLP/HTTP, `http://` ou `https://` |
| `headers_env` | nenhum | Nome de uma variável de ambiente com cabeçalhos extras no formato `chave=valor,chave2=valor2` |
| `service_name` | `"turbid"` | O atributo de recurso `service.name` |

### `[gates]`

Os gates de qualidade, usados quando `features.quality_gates` está ligado ou com
`turbid run --gates`. Veja [gates.pt-BR.md](gates.pt-BR.md).

| Chave | Padrão | Significado |
| --- | --- | --- |
| `max_blocks` | `3` | Bloqueios seguidos no Stop depois dos quais ele passa com um incidente `gate_forced_release` |
| `budget_factor` | `2.0` | Um diff acima de tantas vezes o `estimate_lines` da tarefa bloqueia o Stop |
| `stop_timeout_s` | `600` | Quanto tempo os passos de check, teste e revisão do Stop podem rodar somados (a base de achados também) |
| `post_timeout_s` | `30` | Quanto tempo o formatador e o linter depois de uma escrita podem rodar, cada um; acima disso só avisam |
| `reviewer` | `"auto"` | Quem responde a revisão de simplificação: `auto`, `local`, `claude` ou `off` |
| `duplication` | `true` | Procura código duplicado no Stop |
| `duplication_command` | nenhum | Um comando de duplicação (`{files}`) no lugar do jscpd pelo `npx`; precisa de `turbid trust` num arquivo de repo |
| `rust`, `ts`, `python`, `go` | detectado | Tabelas de comandos `fmt`, `lint`, `check`, `test` e `dead_code` (`{file}`, `{files}`), cada um substituindo o padrão detectado; precisam de `turbid trust` num arquivo de repo |

### `[auto]`

Quando o Turbid para um run no modo automático. Veja [auto-mode.pt-BR.md](auto-mode.pt-BR.md). Um
arquivo de repo pode baixar esses limites; para aumentar é preciso `turbid trust`.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `max_hours` | `8` | Horas desde a sua última mensagem; `turbid run --auto --max-hours N` define para um run |
| `max_denials_in_a_row` | `3` | Chamadas negadas sem nenhuma permitida no meio |
| `max_denials` | `20` | Chamadas negadas no run inteiro |
| `merge` | `true` | O Claude pode fazer o merge do PR do próprio run depois que os gates e os checks no GitHub passam. Um arquivo de repo pode desligar; para religar é preciso `turbid trust` |

### `[self_repair]`

Como o `turbid improve` prepara uma correção (M3, ADR-013).

| Chave | Padrão | Significado |
| --- | --- | --- |
| `repo` | nenhum | Um checkout git do Turbid-Harness onde as branches de correção são criadas |
| `claude` | `["claude"]` | O comando `claude`, programa primeiro, executado sem interface com `-p` |
| `max_turns` | `40` | `--max-turns` da sessão sem interface (no mínimo 1) |
| `base` | `"main"` | Branch de onde a branch de correção parte |

### `[command_risk]`

A checagem de risco dos comandos de shell que um modelo local escreve, usada quando
`features.command_risk` está ligado. Veja [reliability.pt-BR.md](reliability.pt-BR.md#risco-de-comandos).

| Chave | Padrão | Significado |
| --- | --- | --- |
| `action` | `"block"` | `block` troca uma chamada destrutiva por um aviso para o Claude Code; `warn` deixa passar e marca o trace; `off` desliga a checagem. Uma chamada `caution` só é marcada, mesmo com `block` |
| `extra_tools` | `[]` | Outros nomes de ferramenta checados como o `Bash` do Claude Code; a entrada deles precisa trazer o comando numa string `command` |

### `[prefix_cache]`

O monitor de falhas do cache de prefixo, usado quando `features.prefix_monitor` está ligado.
Veja [reliability.pt-BR.md](reliability.pt-BR.md#cache-de-prefixo).

| Chave | Padrão | Significado |
| --- | --- | --- |
| `min_missed_tokens` | `1024` | Uma falha só é informada, com a causa, quando a requisição tem pelo menos essa quantidade estimada de tokens para reprocessar |

### `[schema_dialects]`

A reescrita dos schemas das ferramentas por tipo de backend, usada quando
`features.schema_dialects` está ligado. Veja [reliability.pt-BR.md](reliability.pt-BR.md#dialetos-de-schema).

| Chave | Padrão | Significado |
| --- | --- | --- |
| `describe_dropped` | `true` | Quando uma restrição como `pattern`, `format` ou `minItems` é removida, acrescenta ela como dica na `description` da propriedade, por exemplo `(must match pattern ^a)` |

### `[chat]`

O chat do `turbid run`.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `recap_after_min` | `15` | Minutos longe do terminal depois dos quais, na volta, um modelo local resume onde a sessão parou (`/recap`). `0` desliga |
| `status_items` | `["route", "model", "mode", "goal", "loop", "context", "usage", "activity", "hints"]` | Quais itens a barra de status mostra, nesta ordem. Uma lista definida antes de `goal` ou `loop` existirem precisa incluí-los para mostrar o `/goal` ou o `/loop` ativo. Sem `hints`, as dicas de teclas somem; uma dica sobre o que uma tecla faz agora (pedido de permissão, saída) continua aparecendo. Item desconhecido ou repetido é erro |

`[chat.keys]` move ações do chat para outras teclas. Cada tecla é `[ctrl+][alt+][shift+]<tecla>`,
onde `<tecla>` é um caractere, `f1`–`f12`, `tab`, `space`, `home`, `end`, `pageup` ou `pagedown`:

```toml
[chat.keys]
route = "f5"
stash = "alt+s"
```

| Ação | Padrão | Ação | Padrão |
| --- | --- | --- | --- |
| `route` | `ctrl+t` | `stash` | `ctrl+s` |
| `history` | `ctrl+r` | `undo` | `ctrl+_` |
| `find` | `ctrl+f` | `cut_to_end` | `ctrl+k` |
| `details` | `ctrl+o` | `paste_cut` | `ctrl+y` |
| `panel` | `alt+p` | `editor` | `ctrl+g` |
| `manage` | `f2` | `image` | `ctrl+v` (`alt+v` no Windows) |

Ação desconhecida, tecla que não se lê, duas ações na mesma tecla, ou uma das teclas fixas do
chat é erro: Ctrl+C/D/Z/J/A/E/U/W, Ctrl+M/I/[/H (o terminal as envia como Enter, Tab, Esc e
Backspace), Alt+B/F/,/./</>, e qualquer tecla sem Ctrl ou Alt exceto
F1–F12. O `turbid config check` aponta esses erros; o chat começa com os padrões e um aviso.

### `[pricing]`

Quanto uma chamada local teria custado num modelo Claude da classe Sonnet, usado nos números de
"custo evitado". Ajuste para o modelo com que você compara.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `reference_input_per_mtok` | `3.0` | USD por milhão de tokens de entrada |
| `reference_output_per_mtok` | `15.0` | USD por milhão de tokens de saída |

## Verificações

Além do schema, uma configuração carregada é verificada quanto a:

- alvos de rota vazios, ou que citam um `local:<backend>` que não está em `backends`;
- agentes cujo `backend` não está em `backends`;
- `slots` igual a 0;
- URLs de backend que não são `http://` nem `https://`, uma URL `https://` com `ssh` (o túnel
  carrega HTTP puro), um `ssh` vazio ou começando com `-`, e um backend `qe` com `slots`
  acima de 1;
- `max_steps` fora de 1 a 64;
- ferramentas de agente fora de `read`, `grep`, `glob`, `list`, `vault_search`;
- um `pin` que cita um `local:<backend>` que não está em `backends`;
- um `proxy.listen` que não é um `host:porta` de loopback;
- um `proxy.upstream` que não é `http://` nem `https://`, ou um `proxy.api_key_env` vazio;
- um `quota.threshold` fora de `0.0` a `1.0`;
- um `probes.max_age_days` igual a 0;
- um `capture.max_per_class` igual a 0;
- um `shadow.min_agreement` fora de `0.0` a `1.0`, ou um `shadow.min_samples` igual a 0;
- um `otel.endpoint` que não é `http://` nem `https://`, ou um `otel.headers_env` ou
  `otel.service_name` vazio;
- um `self_repair.claude` sem programa, um `self_repair.max_turns` igual a 0, ou um
  `self_repair.base` vazio ou com espaços;
- um `plugins.budget_ms` igual a 0.

Cada problema aparece numa linha própria, por exemplo
`routes[1].to[0]: unknown backend "spark2"`.

## Exemplo

Este arquivo de repositório manda o trabalho de fundo para um modelo de 8B hoje e já está pronto
para um segundo backend local depois. Seus `backends`, `agents` e `plugins` só valem depois de
`turbid trust`.

```toml
mode = "auto"                 # auto | pin | prefer-local

[features]                    # ADR-015: every capability can be toggled
local_agents = true
repo_trust = true
gpu_scheduler = true
privacy_routing = true
cache_sticky = true
quota_routing = true
tuner = true                  # proposals only, never live changes
self_repair = "manual"        # off | manual | scheduled
vault = true
otel = false
served_context = true
command_risk = true
schema_dialects = true
prefix_monitor = true

[backends.qwen8b]
kind = "ollama"
url = "http://127.0.0.1:11434"
model = "richardyoung/qwen3-8b-abliterated:Q4_K_M"
# sem `context`: acompanha a janela que o Ollama serve (num_ctx do Modelfile ou OLLAMA_CONTEXT_LENGTH)
slots = 1

[backends.spark]              # future DGX Spark, disabled until it exists
kind = "vllm"
url = "http://spark.lan:8000"
model = "qwen3.6-27b"
slots = 4
enabled = false

[[routes]]
match = { class = ["auxiliary", "compaction"] }
to = ["local:qwen8b", "claude:haiku"]

[[routes]]
match = { class = "subagent", agent_type = "Explore" }
to = ["local:spark", "claude:sonnet"]

[[routes]]
match = { class = "main" }
to = ["claude:opus"]

[agents.explore]              # ADR-016, a local agent exposed over MCP
backend = "qwen8b"
tools = ["read", "grep", "glob", "vault_search"]
max_steps = 12

[privacy]                     # ADR-019
local_only = ["secrets/**", "vault:01-raw/**", "tag:private"]

[escalation]
max_bad_tool_calls = 2
cooloff_turns = 3

[command_risk]                # a destructive Bash call from a local model is blocked
action = "block"              # block | warn | off
extra_tools = ["shell"]       # an MCP tool that also runs a `command`

[prefix_cache]
min_missed_tokens = 2048      # report only misses that cost 2048 tokens or more

[schema_dialects]
describe_dropped = true       # keep a dropped constraint as a hint in the description

[plugins]                     # ignored until `turbid trust` (ADR-017)
route = ["~/.config/turbid/plugins/office-hours"]
```

### `[navigate]`

Ignorada num arquivo de repositório até o `turbid trust`.

| Chave | Padrão | Significado |
| --- | --- | --- |
| `allow_remote_backend` | `false` | Deixa o `local_browse` rodar num backend fora desta máquina, que recebe o texto das páginas visitadas |

## Comandos

| Comando | O que faz |
| --- | --- |
| `turbid config check` | Carrega todas as camadas e mostra cada problema; sai com 1 quando há algum |
| `turbid config explain` | Mostra o valor efetivo de cada chave e a camada de onde ele veio |
| `turbid config schema` | Imprime o JSON Schema, para autocompletar no editor (por exemplo com o taplo) |
| `turbid gates check [--base <ref>] [--task <arquivo>] [--strict]` | Roda os checks do Stop dos gates de qualidade na árvore de trabalho; sai com 1 num bloqueio |
| `turbid navigate install\|uninstall\|status` | Configura, remove ou verifica a extensão do navegador |
| `turbid gates report [--days N]` | Resume o que os gates de qualidade fizeram |

Para ter autocompletar no `.turbid.toml`, salve o schema e aponte o taplo para ele:

```sh
turbid config schema > ~/.config/turbid/schema.json
```
