# Confiabilidade: o stream guard, os incidentes e o auto-reparo

> [Read in English](reliability.md)

Modelos locais falham de jeitos que o Claude não falha: uma chamada de ferramenta com JSON
quebrado, uma chamada a uma ferramenta que a requisição nem ofereceu, o mesmo texto repetido
sem parar. O marco M3 torna essas falhas seguras para o Claude Code e transforma cada uma em
algo que você pode corrigir. Este guia cobre:

- [o stream guard](#o-stream-guard) e o [escalonamento](#escalonamento-e-cool-off), no modo
  API key;
- os [incidentes](#incidentes) e o fluxo do [`turbid improve`](#turbid-improve);
- as [fixtures de conformidade](#fixtures-de-conformidade) que mantêm as correções corrigidas;
- o [shadow replay](#shadow-replay-e-captura) e o que a captura guarda em disco;
- a [exportação OpenTelemetry](#exportação-opentelemetry);
- os [backends vLLM, SGLang e LM Studio](#backends-novos);
- quatro checagens das respostas locais: [contexto servido e truncamento](#contexto-servido-e-truncamento),
  [risco de comandos](#risco-de-comandos), [dialetos de schema](#dialetos-de-schema) e o
  [cache de prefixo](#cache-de-prefixo).

Toda chave de config citada aqui está descrita em
[configuration.pt-BR.md](configuration.pt-BR.md).

## O stream guard

No modo API key (veja [api-key-mode.pt-BR.md](api-key-mode.pt-BR.md)) toda resposta de um
modelo local passa pelo guard antes de chegar ao Claude Code (ADR-005). Respostas do Claude não
passam pelo guard.

O guard trabalha evento a evento, então o streaming continua sendo streaming:

- Deltas de texto e de thinking saem assim que chegam.
- Um bloco `tool_use` fica retido até o seu `content_block_stop`. Aí o JSON de entrada é lido e
  conferido contra o `input_schema` daquela ferramenta na requisição, e o bloco inteiro sai de
  uma vez, ou não sai.
- Um bloco de texto que começa como uma chamada de ferramenta escrita em texto (`<tool`, `{` ou
  uma cerca ```` ``` ````) fica retido até ficar claro o que ele é. Ele é liberado assim que não
  pode mais ser uma única chamada: a linguagem da cerca não é `json` (nem vazia), vem texto
  depois da cerca, do objeto JSON ou do `</tool_call>` fechados, ou o bloco passa de 4 KB.
  Quando ele é exatamente uma
  chamada a uma ferramenta que a requisição oferece, por exemplo
  `<tool_call>{"name": "read", "arguments": {...}}</tool_call>`, o Claude Code recebe um bloco
  `tool_use` de verdade. O veredito do trace fica `repaired`.
- Os frames `message_start` e `ping` esperam até o primeiro evento de conteúdo, para que uma
  falha antes de qualquer conteúdo ainda possa cair para o próximo alvo sem o Claude Code
  perceber. Enquanto o Claude Code passa 5 s sem receber nada (backend em silêncio ou bloco
  retido), o proxy manda um `ping` para manter a conexão viva.

O guard reprova uma resposta quando:

| Falha | O que aconteceu |
| --- | --- |
| Entrada de ferramenta malformada | A entrada de uma chamada de ferramenta não é JSON válido |
| Violação de schema | A entrada não bate com o `input_schema` da ferramenta (por exemplo, falta uma chave obrigatória) |
| Ferramenta desconhecida | Uma chamada a uma ferramenta que a requisição não oferece |
| Chamada repetida | A mesma ferramenta com a mesma entrada três vezes seguidas, contando as chamadas do fim dos turnos anteriores (qualquer chamada diferente no meio zera a contagem), ou três vezes dentro de uma resposta. Um ciclo de editar e testar, ou reler um arquivo depois de editá-lo, não é repetição |
| Loop de texto | O mesmo trecho de 40 caracteres três vezes dentro dos últimos 200 caracteres de texto. Trechos com menos de 8 caracteres diferentes fora espaços (faixas de `====`, linhas de `----`, indentação profunda) não contam |
| Resposta vazia | A resposta terminou sem nenhum bloco de conteúdo |

O stream guard reprova na primeira chamada de ferramenta ruim; o
`escalation.max_bad_tool_calls` vale para os agentes locais por trás de `local_explore` e
`local_review`, não para o guard.

As falhas do guard, e os detalhes em traces e incidentes, citam ferramentas e chaves de schema,
nunca texto do prompt ou da resposta. O nome de uma ferramenta só aparece quando a requisição
declara essa ferramenta e o nome tem no máximo 64 caracteres de `A-Z a-z 0-9 _ . : -`; qualquer
outro nome (um que o modelo inventou, por exemplo) aparece como um rótulo com o tamanho e um
hash curto, como `<undeclared tool, 42 chars, h:1a2b3c4d>`. Nomes de eventos e campos que um
backend inventa recebem o mesmo tipo de rótulo nos incidentes.

## Escalonamento e cool-off

O que acontece depois de uma falha do guard depende de o Claude Code já ter recebido conteúdo:

- **Antes de qualquer conteúdo.** Nada chegou ao Claude Code ainda, então o proxy tenta o
  próximo alvo da rota, normalmente o Claude. O Claude Code vê uma resposta normal. O veredito
  do trace é `escalated`, com `escalated_to` dizendo qual alvo respondeu.
- **Depois que o conteúdo saiu.** O stream não pode ser desfeito. O proxy encerra ele com um
  evento `overloaded_error`, que o Claude Code tenta de novo, e começa um **cool-off**: as
  próximas `escalation.cooloff_turns` requisições (3 por padrão) da mesma sessão e classe de
  requisição vão para o Claude. A mensagem de erro diz isso, por exemplo "local model qwen
  produced an invalid tool call; Turbid will use Claude for the next 3 turns". Depois do
  cool-off, a classe volta para o modelo local.

Um cool-off precisa de um id de sessão (o Claude Code manda um), e nunca começa para
requisições cujo conteúdo precisa ficar local (`privacy.local_only`). `cooloff_turns = 0`
desliga os cool-offs. Um [plugin `stream_end`](plugins.pt-BR.md) também pode pedir um
cool-off.

Os cool-offs ativos aparecem na status line do Claude Code (`1 escalated to Claude (subagent 2
turns left)`), na tela Overview do painel em Escalations, e no `turbid daemon status --json`.
As requisições que um cool-off manda para o Claude ficam no trace com a regra `escalation`; o
`turbid why` explica cada uma.

## Incidentes

Um incidente é algo que o Turbid não soube tratar (ADR-013). O daemon registra um quando:

| Tipo | Quando |
| --- | --- |
| `guard_failure` | O guard reprovou uma resposta local |
| `unknown_field` | O corpo de uma requisição tem um campo que o Turbid não conhece (em geral, uma versão nova do Claude Code); a requisição é atendida mesmo assim |
| `unparsed_event` | Um backend local mandou um evento SSE que o Turbid não conhece; o stream continua |
| `backend_error` | Um backend local falhou de um jeito para o qual o Turbid não tem tradução (não é estouro de contexto nem servidor fora do ar) |
| `panic` | Um handler de requisição do proxy ou outra tarefa do daemon entrou em pânico. O pânico de um handler é um incidente só, que cita o trace da requisição; o Claude Code recebe um `api_error` e o daemon continua atendendo. Pânicos fora das tarefas do daemon não são registrados |
| `vault_error` | Uma chamada ao vault falhou |
| `context_truncated` | Os tokens de entrada de uma resposta local indicam que o servidor cortou o prompt (veja [contexto servido](#contexto-servido-e-truncamento)). O incidente guarda só números: a estimativa, os tokens de entrada, o contexto servido e o configurado |

O mesmo problema registrado de novo não cria um incidente novo: cada incidente tem um id
estável (como `i-3f2a9c1e`) feito do tipo e da assinatura, e conta quantas vezes foi visto, com
a primeira e a última vez. Ele guarda também as versões do Turbid, do Claude Code e do backend,
o trace da requisição que bateu nele primeiro e uma fixture redigida: a requisição ou o evento
com toda string em `text`, `content`, `input`, `system` e `thinking`, e toda outra string com
mais de 32 caracteres, trocada por `<redacted N chars>`. Incidentes nunca guardam texto do
prompt.

Os incidentes ficam em `~/.local/share/turbid/incidents/`, um arquivo JSON cada (pasta 0700,
arquivos 0600). Para olhar:

```sh
turbid incidents                 # lista, o visto mais recentemente primeiro
turbid incidents show i-3f2a9c1e # versões, id do trace e a fixture redigida
turbid incidents dismiss i-3f2a9c1e
```

O `incidents` funciona sem daemon: ele lê a pasta direto. A tela Incidents do painel (`5`)
mostra a mesma lista, com o detalhe do selecionado; `d` e depois `y` descarta, `i` mostra o
comando `turbid improve` dele. Um incidente fica `open`, `drafted` (uma correção foi
rascunhada), `fixed` ou `dismissed`.

## `turbid improve`

O `turbid improve` rascunha uma correção para um incidente como pull request, com o Claude Code
headless fazendo o trabalho numa worktree git separada. Ele nunca faz merge de nada.

Configure uma vez, em `~/.config/turbid/config.toml`:

```toml
[self_repair]
repo = "~/src/Turbid-Harness"   # o seu clone do Turbid-Harness
# claude = ["claude"]           # o comando que ele roda, programa primeiro
# max_turns = 40
# base = "main"                 # o branch de onde as correções partem
```

Depois:

```sh
turbid improve --dry-run           # mostra o que faria para o incidente aberto mais recente
turbid improve                     # rascunha uma correção para o incidente aberto mais recente
turbid improve i-3f2a9c1e          # para este incidente
turbid improve --all               # para todo incidente aberto, um depois do outro
```

Para cada incidente ele:

1. se recusa quando `features.self_repair = "off"`, quando `self_repair.repo` não está
   definido, ou quando essa pasta não é um checkout git do Turbid-Harness (precisa ter
   `crates/turbid-daemon`);
2. roda `git -C <repo> worktree add -b improve/<id> <data_dir>/improve/improve-<id>-<aleatório> <base>`.
   O `<data_dir>/improve` fica privado para você (0700; um symlink ali é recusado), o sufixo
   aleatório deixa o caminho imprevisível, e um caminho que já existe é recusado;
3. grava o incidente como
   `crates/turbid-daemon/tests/fixtures/conformance/incident-<id>.json` na worktree: os
   metadados e a fixture redigida;
4. roda `claude -p <prompt> --max-turns <max_turns> --permission-mode acceptEdits` na worktree.
   O prompt cita o incidente só pelo id e pelo tipo (o título e a assinatura podem ter nomes
   que um modelo inventou, então o Claude lê esses dados no arquivo da fixture, como dados).
   Ele pede ao Claude para ler as regras do repositório, completar a fixture no
   [formato de conformidade](#fixtures-de-conformidade) e ver ela falhar, corrigir a causa,
   rodar os testes, o fmt e o clippy, fazer commit com a identidade git do repositório e sem
   trailers de atribuição de IA, dar push no branch e abrir um pull request **draft** que cita o
   incidente, e nunca fazer merge, nunca dar push no branch base e nunca marcar o pull request
   como pronto;
5. mostra a saída do Claude, e a URL do pull request quando uma foi impressa. Quando o Claude
   sai com 0 e imprimiu a URL de um pull request, o incidente vira `drafted`. Senão ele
   continua `open`, o `improve` avisa citando a worktree, não registra aprendizado e sai com
   código diferente de zero.

A worktree fica no lugar para você revisar, nos dois casos. O `--dry-run` mostra a worktree, o
branch, o caminho da fixture e os comandos `git` e `claude` exatos sem criar nem rodar nada.
Sem ids, o `improve` pega o incidente aberto mais recente e diz quantos outros estão abertos; o
`--all` pega todos. Incidentes que não estão `open` são pulados, a não ser que você cite eles.

Segurança:

- O Turbid não faz merge de nada nem dá push no branch base; o pull request é um draft para uma
  pessoa revisar.
- A fixture leva só o incidente redigido, nunca texto do prompt.
- O Claude roda com `acceptEdits` dentro da worktree, não na sua cópia de trabalho.
- O `turbid doctor` confere o `self_repair.repo` quando ele está definido.

## Fixtures de conformidade

O `crates/turbid-daemon/tests/conformance.rs` reenvia todo `*.json` de
`crates/turbid-daemon/tests/fixtures/conformance/` pelo proxy de verdade contra backends falsos
e confere o resultado (ADR-011). As fixtures cobrem formatos que o Claude Code e os servidores
locais produzem: rodadas de ferramentas em paralelo, thinking depois texto depois uma chamada
de ferramenta, um stream abortado, texto `<system-reminder>` no meio da conversa, pings de
keepalive, um estouro de contexto e o fallback do `count_tokens`. O formato está no
[README](../crates/turbid-daemon/tests/fixtures/conformance/README.md) daquela pasta (em
inglês).

O `turbid improve` acrescenta arquivos `incident-<id>.json` na mesma pasta. Um arquivo desses
reprova o teste, citando o próprio nome, até ser completado com `request`, `backend` e
`expect`; depois da correção ele passa e fica como o teste de regressão do incidente.

```sh
cargo test -p turbid-daemon --test conformance
```

## Shadow replay e captura

O shadow replay confere, antes de você rotear uma classe para um modelo local, o quanto a
resposta local teria concordado com a do Claude nas suas próprias requisições recentes
(ADR-012).

Ele lê do store de captura, que vem **desligado**. Com ele ligado, toda requisição que o Claude
responde com 2xx pelo proxy é guardada junto com a resposta do Claude, por classe de
requisição, em `~/.local/share/turbid/captures/<classe>/` (pastas 0700, arquivos 0600, só você
lê). Só as `capture.max_per_class` (200) mais novas de cada classe ficam. Esses arquivos têm o
texto completo dos prompts: o store de captura é o único lugar onde o Turbid guarda corpos de
requisição. Ligue só se isso estiver ok para você:

```toml
[capture]
enabled = true
```

Depois reenvie uma classe para um alvo local:

```sh
turbid shadow local:qwen8b --class auxiliary        # as shadow.min_samples capturas mais novas
turbid shadow local:qwen8b --class auxiliary -n 50
turbid shadow runs                                  # todos os runs, o mais novo primeiro
```

Um run manda cada requisição capturada, sem streaming e com o modelo do alvo, só para o alvo
local (nunca para a Anthropic), com prioridade de fundo pela fila do backend; uma requisição
cuja vez chega enquanto o trabalho local está pausado é pulada. Cada resposta local passa pelo
guard e é comparada com a do Claude: quando o Claude chamou ferramentas, a resposta local
precisa chamar as mesmas ferramentas na mesma ordem com entradas válidas; senão ela precisa ter
texto, não ter sido cortada e ter palavras suficientes em comum com a resposta do Claude. Uma
requisição em que o backend local falha conta como discordância, e o motivo cita só o tipo da
falha, como `backend returned 400`, nunca o corpo do erro (que pode citar o prompt). O
`turbid shadow` mostra a tabela de concordância; o run fica em
`~/.local/share/turbid/shadow_runs.json`.

O tuner usa os runs como evidência: ele só propõe mandar uma classe primeiro para um alvo
local depois de um run daquele alvo e classe (seja qual for o `probes.required`), com menos de
7 dias,
pelo menos `shadow.min_samples` (20) amostras e uma concordância de pelo menos
`shadow.min_agreement` (0.9). A proposta cita o run, por exemplo "shadow replay matched Claude
on 19 of 20 captured requests".

## Exportação OpenTelemetry

Com `features.otel` ligado, o daemon exporta cada trace como um span OTLP/HTTP com corpo JSON
(ADR-023):

```toml
[features]
otel = true

[otel]
endpoint = "http://127.0.0.1:4318/v1/traces"   # o padrão
service_name = "turbid"
# headers_env = "TURBID_OTEL_HEADERS"          # uma variável com "chave=valor,chave2=valor2"
```

Cada span se chama `chat <nome do alvo>` e leva os atributos GenAI `gen_ai.operation.name`,
`gen_ai.system` (o tipo do backend, como `ollama` ou `vllm`, ou `anthropic` para o Claude),
`gen_ai.request.model`, `gen_ai.usage.input_tokens` e `gen_ai.usage.output_tokens`, mais
`turbid.class`, `turbid.target`, `turbid.rule`, `turbid.verdict`, `turbid.escalated_to` e
`turbid.origin`. Só essas chaves: spans nunca levam texto do prompt ou da resposta (ADR-009).
Os spans saem em lotes de até 64, no máximo 2 s depois do primeiro entrar na fila; um lote que
falha é tentado mais uma vez e depois descartado, e a fila guarda 1024 traces. O Turbid
continua funcionando com o coletor fora do ar; o `turbid doctor` avisa quando ele não responde.

Para ver os spans no Jaeger:

```sh
docker run --rm -p 16686:16686 -p 4318:4318 jaegertracing/all-in-one:latest
turbid feature otel on
```

Abra `http://localhost:16686` e escolha o serviço `turbid`.

Com o Grafana, a imagem `grafana/otel-lgtm` junta um coletor OTLP, o Tempo e o Grafana:

```sh
docker run --rm -p 3000:3000 -p 4318:4318 grafana/otel-lgtm
```

Abra `http://localhost:3000` (usuário e senha `admin`), depois Explore, Tempo, e procure o
serviço `turbid`.

## Backends novos

O M3 traz três tipos de servidor que falam o `/v1/messages` da Anthropic por conta própria,
como o Ollama:

| Tipo | Servidor | Endereço padrão | Verificação de saúde |
| --- | --- | --- | --- |
| `vllm` | [vLLM](https://docs.vllm.ai) | `http://127.0.0.1:8000` | `GET /health` |
| `sglang` | [SGLang](https://docs.sglang.ai) | `http://127.0.0.1:30000` | `GET /health` |
| `lm-studio` (ou `lmstudio`) | [LM Studio](https://lmstudio.ai) | `http://127.0.0.1:1234` | `GET /v1/models` |

```toml
[backends.big]
kind = "vllm"
url = "http://127.0.0.1:8000"
model = "Qwen/Qwen3-32B"
context = 32768
slots = 4
```

O `turbid init` também procura esses servidores nas portas padrão, e o `turbid doctor` confere
eles como qualquer outro backend. O Turbid lista os modelos deles pelo `GET /v1/models` e não
carrega nem descarrega modelos neles. A contagem de tokens usa o `/v1/messages/count_tokens` do
servidor quando ele oferece um. O `tool_choice` é repassado ao vLLM e ao SGLang; o LM Studio
não recebe. Para um servidor que exige uma API key, defina `api_key_env` no backend com o nome
de uma variável de ambiente que guarda a chave; o Turbid então manda
`Authorization: Bearer <chave>` (nada quando a variável não está definida ou está vazia).

Todo backend, a Anthropic inclusive, tem 2 s para aceitar a conexão e até 10 minutos para
começar a responder (um prompt grande pode levar esse tempo para ser processado localmente).
Não há limite para a duração de uma resposta inteira: um stream que continua chegando nunca é
cortado, e um que fica 2 minutos em silêncio depois de começar falha como stream interrompido.

## Contexto servido e truncamento

O `context` de um backend na config é opcional. Sem valor, o Turbid acompanha a janela que o
servidor serve, seja qual for o tamanho. Com valor, ele é um teto: o Turbid usa o menor entre ele
e a janela servida, então um `context` esquecido num valor antigo deixa o Turbid abaixo de uma
janela que o servidor já aumentou (o `turbid run` e o `turbid doctor` avisam, e o
`turbid doctor --fix` remove). O servidor também pode servir menos que o `context`, e o Ollama não recusa um prompt grande demais: ele corta e responde mesmo
assim, e o modelo trabalha com um prompt sem o começo sem que ninguém perceba. O endpoint
compatível com a Anthropic também não deixa definir `num_ctx` por requisição. Com
`features.served_context` ligado (o padrão), o Turbid pergunta ao servidor quanto ele serve de
verdade:

| Tipo | De onde vem o contexto servido |
| --- | --- |
| `ollama` | `context_length` do modelo configurado em `GET /api/ps`. O Ollama só lista ali os modelos carregados, então o valor fica desconhecido enquanto o modelo não está carregado. Modelos `:cloud` não são consultados |
| `llama-cpp` | `n_ctx` em `GET /props`, dividido por `total_slots`: cada slot fica com a sua parte |
| outros | Não são consultados; vale só o `context` configurado |

O que ele faz com isso, no modo API key e nas [execuções só-local](local-only.pt-BR.md):

- **O limite antecipado.** Toda requisição a um modelo local é estimada (uns quatro caracteres
  por token, contando os schemas das ferramentas) e comparada com o menor entre `context` e o
  contexto servido. Se passar, o backend nem é chamado e a tentativa local falha com um 400
  `invalid_request_error`, por exemplo `prompt is too long: about 5000 tokens > 4096 maximum for
  local model qwen; the server serves only 4096 tokens of context; run /compact or see turbid
  doctor`. Numa execução só-local, é esse o erro que o Claude Code recebe.
- **Quando ele é descoberto.** O proxy nunca espera o servidor antes de uma requisição. Depois de
  cada resposta local, ele lê o contexto servido em segundo plano e guarda o valor por 60 s.
  Por isso, a primeira requisição depois que o daemon sobe, e uma requisição feita mais de 60 s
  depois da leitura, são comparadas só com o `context` (com o `context` sem valor, sem limite até
  o valor ser lido; o `turbid run --local` lê antes de começar).
- **Truncamento.** Depois de uma resposta, o Turbid compara os tokens de entrada que o servidor
  informa com o contexto servido e com a estimativa. Quando eles ficam a 32 tokens ou menos do
  contexto servido, ou abaixo da metade da estimativa (para estimativas de 1024 tokens ou mais),
  o trace é marcado com `truncation suspected`, um [incidente](#incidentes) `context_truncated`
  é registrado só com números, e o contexto servido é lido de novo depois dessa requisição.
- **`turbid run --local`** define `CLAUDE_CODE_MAX_CONTEXT_TOKENS` pelo contexto servido: ele
  inteiro com o `context` sem valor, ou quando ele é menor que o `context` (veja
  [local-only.pt-BR.md](local-only.pt-BR.md#o-que-é-garantido)).

O que você vê: o `turbid why` mostra `served context: 4096 (config says 16384) — see turbid
doctor` quando o servidor serve menos que o configurado, e `truncation suspected`; o detalhe do
trace na TUI ganha as linhas `served` e `truncated`, e a linha compacta do trace termina com
`trunc?`. O `turbid doctor` mede o contexto servido depois de uma requisição de verdade e mostra
a correção do lado do servidor (veja [usage.pt-BR.md](usage.pt-BR.md#verificando-a-instalação-turbid-doctor)).

Limites: no Ollama, o contexto servido é definido no servidor, pelo `PARAMETER num_ctx` no
Modelfile do modelo ou, sem ele, pelo `OLLAMA_CONTEXT_LENGTH`, e nunca passa do contexto com que
o modelo foi treinado. O Turbid só lê esse valor e não tem como aumentá-lo por requisição. Ele
nunca manda um `num_ctx` próprio, nem quando carrega um modelo: o Ollama recarrega um modelo
cujas opções diferem das da próxima requisição, e as requisições pelo endpoint compatível com a
Anthropic não levam nenhuma, então a janela voltaria no turno seguinte. A correção é aumentar a
janela no servidor (veja [local-only.pt-BR.md](local-only.pt-BR.md#gpus-pequenas-8-gb)). A
estimativa de tokens é grosseira, então uma requisição perto do limite pode passar e ainda ser
cortada.

## Risco de comandos

Uma chamada de `Bash` de um modelo local roda na sua máquina com as suas permissões. Numa
[execução só-local](local-only.pt-BR.md) esse modelo muitas vezes é um abliterado, sem as
recusas, então nada no modelo o impede de escrever `rm -rf ~`. Com `features.command_risk`
ligado (o padrão), toda chamada de `Bash` numa resposta local, e toda chamada a uma ferramenta
listada em `command_risk.extra_tools`, é classificada antes de chegar ao Claude Code. As
respostas do Claude não passam por essa checagem.

A checagem lê só o texto do comando: separa em comandos simples (`;`, `&&`, `||`, `|`), passa
por cima de `sudo`, `pkexec`, `env` (também `env -S`), `xargs`, `nsenter`, `taskset`, `firejail`,
`bwrap`, `coproc` e invólucros parecidos até chegar ao comando de dentro, e
confere também o texto de dentro de `sh -c`, `bash -c`, `eval`, `$(…)`, crases e `<(…)`, até
quatro níveis de profundidade (mais fundo que isso conta como destrutivo). Os caminhos são
resolvidos, sem tocar no disco, a partir do diretório de trabalho que o Claude Code informa no
system prompt; `~` e `$HOME` são deduzidos desse caminho quando ele está em `/home/<usuário>`,
`/Users/<usuário>` ou `/root`. Um alvo que não dá para resolver, como `"$BUILD"`, conta como o
pior caso. Cada chamada recebe um de três níveis:

| Nível | Exemplos |
| --- | --- |
| Destrutivo | `rm -rf ~`, `rm -rf /`, apagar fora do workspace (`rm -rf ../outro`, `rm /etc/hosts`, `rm -rf /tmp` em si ou `rm -rf /tmp/*`), `rm -rf .` (o workspace inteiro), `find / -delete`, `dd` em cima de um disco, `mkfs`, `echo oi > /etc/hosts`, `git reset --hard`, `git clean -fdx`, `git push --force`, `git branch -D`, `chmod -R 777 /`, `curl … \| sh` ou `source <(curl …)`, um nome de comando montado por expansão de chaves (`{rm,-rf,~}`), git rodando um programa vindo dos argumentos ou da config (`git -c core.sshCommand='rm -rf ~' fetch`, `git fetch --upload-pack=…`, `git clone -u …`, `git config core.hooksPath …`), uma fork bomb, e `sudo` em volta de qualquer comando que seria cautela, como `sudo apt install jq` ou `sudo rm /tmp/x` |
| Cautela | Apagar dentro do workspace (`rm -rf target`), apagar um caminho com nome dentro de `/tmp` ou `/var/tmp` (`rm -rf /tmp/build`), instalar pacotes (`pip install`, `apt-get install`), `kill -9` e `pkill`, `git checkout -- .`, `git stash drop`, trazer arquivos de fora do workspace com `mv` (`mv ../outro-projeto/src ./vendored`), um comando que não dá para interpretar |
| Seguro | Todo o resto, inclusive os parecidos, como `echo rm -rf /`, `grep -r "rm -rf" .`, `ls > /tmp/listing.txt` e `sudo ls` |

O que acontece depende de `command_risk.action`:

- **`block`** (o padrão): uma chamada destrutiva nunca chega ao Claude Code. No lugar dela, o
  Claude Code recebe um bloco de texto, `[turbid] Blocked a destructive shell command from the
  local model (deletes the root or home directory). Command: rm -rf ~. Run it yourself if you
  really want it.`, e, quando era a única chamada de ferramenta da resposta, o turno termina
  (`stop_reason: end_turn`). O stream guard já retém todo bloco `tool_use` até o JSON fechar,
  então uma chamada em streaming é bloqueada antes de qualquer pedaço dela sair. Chamadas de
  cautela passam e só ficam marcadas.
- **`warn`**: toda chamada passa; o trace fica marcado.
- **`off`**, ou `features.command_risk = false`: nenhuma checagem.

O que você vê: o `turbid why` mostra uma linha como `command risk: blocked destructive: deletes
outside the workspace (h:1a2b3c4d)` ou `command risk: warned caution: installs packages
(h:…)`, da pior chamada da resposta; o detalhe do trace na TUI ganha a linha `risk` e a linha
compacta termina com `risk`. O trace guarda o nível, a categoria e os 8 primeiros dígitos hexa
do SHA-256 do comando, nunca o comando (ADR-009). O rótulo `h:xxxxxxxx` é um prefixo curto de SHA-256, sem salt,
então quem tiver o banco de traces consegue reconhecer um comando comum calculando o hash dele
(o banco tem modo 0600). O comando só aparece no aviso que o Claude Code
recebe.

Limites: **isso não é um sandbox.** A checagem classifica o texto do comando com regras fixas.
Ela não olha dentro de um script que o modelo escreveu antes e depois roda (`bash cleanup.sh` é
seguro para ela), nem no código rodado por um interpretador além de alguns padrões simples (`python3 -c "import
shutil; shutil.rmtree(…)"` é seguro para ela), nem nos alvos do `make`. Ela também não enxerga
ataques em duas etapas, em que uma chamada escreve um script e outra, depois, o executa, nem
comandos rodados em outra máquina (`ssh host 'rm -rf …'`). Ela só conhece dano a arquivos:
`docker system prune` ou `kubectl delete` são seguros para ela. Ela não confere as ferramentas
`Write` e `Edit` do Claude Code. Os pedidos de permissão do próprio Claude Code continuam valendo
por cima dela; mantenha eles ligados com um modelo local.

## Dialetos de schema

Cada servidor local aceita um subconjunto diferente de JSON Schema no `input_schema` de uma
ferramenta, e alguns recusam a requisição inteira quando um schema usa uma palavra-chave que eles
não conhecem. As ferramentas do Claude Code, e mais ainda as ferramentas MCP, usam palavras-chave
como `patternProperties`, `not` ou `$ref`. Com `features.schema_dialects` ligado (o padrão), a
cópia das ferramentas que vai para um backend local é reescrita com as palavras-chave que aquele
tipo de backend aceita. O stream guard continua conferindo as chamadas do modelo contra os
schemas originais, e backends do tipo `anthropic` recebem os schemas intactos.

| Tipo | O que fica |
| --- | --- |
| `llama-cpp`, `vllm`, `sglang`, `lm-studio` | `type`, `properties`, `required`, `items`, `enum`, `const`, `description`, `title`, `default`, `additionalProperties`, `anyOf`, `oneOf`, `allOf`, `$ref`, `$defs`, `definitions`, `nullable`, `format`, `minimum`, `maximum`, `minItems`, `maxItems`, `minLength`, `maxLength`, `pattern`, `examples`, e mais `prefixItems`, `exclusiveMinimum`, `exclusiveMaximum` e `multipleOf` |
| `ollama` | A mesma primeira lista, sem `$ref`, `$defs`, `definitions`, `pattern` e `format`. Um `$ref` para `#/$defs/…` ou `#/definitions/…` é antes trocado pela definição que ele aponta (até 8 níveis; um recursivo vira `{"type": "object"}`), e depois as definições são removidas |

Qualquer outra palavra-chave é removida, em qualquer ponto do schema. Com
`schema_dialects.describe_dropped` ligado (o padrão), uma restrição removida que dá para dizer
em palavras é acrescentada à `description` da propriedade, para o modelo continuar vendo ela. No
Ollama, `pattern` e `format` só sobrevivem assim: `{"description": "Path", "pattern": "^a",
"format": "uri"}` vira `{"description": "Path (format uri), (must match pattern ^a)"}`.

O Turbid também aprende. Quando um backend local responde 400 e o erro cita uma palavra-chave de
schema (como `Unsupported JSON schema keyword: 'maxLength'`), o Turbid anota essa palavra-chave
para aquele backend em `~/.local/share/turbid/schema-quirks.json` (0600) e manda a mesma
requisição ao mesmo backend mais uma vez, sem ela. As requisições seguintes já saem sem ela. Uma
palavra-chave já aprendida não ganha nova tentativa. Para esquecer o que foi aprendido, apague
esse arquivo.

O que você vê: o `turbid why` mostra `schema: dropped patternProperties, not`, e o detalhe do
trace na TUI ganha a linha `schema`.

Limites: uma palavra-chave removida deixa de restringir o que o modelo escreve, então uma chamada
ainda pode quebrar o schema original; nesse caso o guard reprova a chamada, como sempre. Só um
400 cujo texto cita uma palavra-chave ensina alguma coisa.

## Cache de prefixo

Os servidores locais guardam o começo do último prompt num cache e só processam o que vem
depois dele. Quando o começo muda, o prompt inteiro é processado de novo, e um prompt longo do
Claude Code pode levar muitos segundos numa GPU local. Com `features.prefix_monitor` ligado (o
padrão), o Turbid compara cada requisição a um backend local com a anterior da mesma sessão no
mesmo backend, pedaço por pedaço (modelo, system prompt, ferramentas e depois cada
mensagem), e estima quantos tokens o servidor consegue reaproveitar. Quando pelo menos
`prefix_cache.min_missed_tokens` (1024) precisariam ser processados de novo, ele diz a causa:

| Causa | Significado |
| --- | --- |
| `first_request` | A primeira requisição da sessão a esse backend |
| `system_changed` | O system prompt mudou |
| `tools_changed` | A lista de ferramentas ou o schema de alguma mudou |
| `history_rewritten` | Uma mensagem anterior mudou, por exemplo depois de uma compactação |
| `model_changed` | O modelo mudou: nada é reaproveitado |
| `evicted_by_other_session` | Outra sessão usou esse backend no meio do caminho, então o cache provavelmente está com o prompt dela |

Acrescentar algumas mensagens, o andamento normal de uma conversa, não é uma falha. Quando só as
mensagens novas já somam `min_missed_tokens` ou mais (um resultado de ferramenta grande, por
exemplo), o monitor informa uma falha mesmo assim, e chama ela de `history_rewritten` ainda que
nada anterior tenha mudado. Requisições sem id de sessão não são comparadas: aparecem com 0
tokens reaproveitados e sem causa.

O que você vê: o `turbid why` mostra `prefix cache: reused 18200 of 21000 tokens` ou `prefix
cache miss: system_changed, 21000 tokens reprocessed`, seguido de `(server reported 18000
cached)` quando o backend informa `cache_read_input_tokens`; o detalhe do trace na TUI ganha a
linha `prefix` e a linha compacta termina com `miss` quando há falha.

Limites: são estimativas. O Turbid guarda só um hash e uma estimativa de tokens de cada pedaço
(nunca o texto do prompt, e no máximo 256 pares de sessão e backend) e não lê o cache do
servidor: o servidor pode ter descartado o cache por motivos que o Turbid não enxerga, ou
reaproveitar mais do que o estimado. Quando o servidor informa `cache_read_input_tokens`, esse é
o número real.

As ideias por trás dessas quatro checagens, e do `grep` agrupado dos agentes locais, vêm do
[jcode](https://github.com/1jehuang/jcode) (MIT, © 2025 Jeremy Huang).
