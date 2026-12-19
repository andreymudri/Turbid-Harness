# Execuções só-local

> [Read in English](local-only.md)

Uma execução só-local serve para trabalho que só o seu modelo local deve ver, por exemplo
tarefas que um modelo de nuvem recusa. Você escolhe isso antes de começar. O Turbid nunca detecta
recusas e nunca reenvia nada por conta própria.

## Como iniciar

Escolha um dos dois jeitos:

- **Uma pasta sempre local:** rode `turbid init --local` nela. Isso grava um `.turbid.toml` com
  `mode = "pin"` e `pin = "local:<backend>"` e o marca como confiável. A partir daí, todo
  `turbid run` iniciado ali é só-local.
- **Uma execução:** use `turbid run --local [backend]`. Com um único backend habilitado, pode
  omitir o nome. Coloque os argumentos do próprio Claude Code depois de `--`, como em
  `turbid run --local -- --resume <id>`.

Nenhum dos dois precisa de chave da API da Anthropic. Se a sua chave estiver no ambiente, o
Turbid a remove do ambiente do Claude Code.

Ao iniciar, a execução imprime uma linha como esta, e a status line mostra
`[LOCAL-ONLY local:<backend>]`:

```
turbid: local-only run: every request goes to local:qwen (qwen3:8b); nothing is sent to Anthropic
```

## O que é garantido

O token do proxy da execução fica preso ao backend local. Para toda requisição com esse token:

- ela vai só para esse backend, sem fallback e sem cool-off de escalonamento;
- nenhum pin ao vivo a altera: um `/turbid:pin claude:opus` digitado em outra janela não vale;
- o `count_tokens` é estimado ou perguntado ao backend local, nunca à Anthropic;
- se o backend estiver fora, a requisição falha com erro (status 529). Ela não vai para o Claude;
- se o backend não existir, a requisição falha com status 400.
- se o backend sai desta máquina (um backend `anthropic`, um modelo de nuvem do Ollama como
  `gpt-oss:cloud`, uma URL em outro host ou um túnel `ssh` sem `trusted_remote`), o `turbid run` avisa ao
  começar, e uma requisição com conteúdo local-only (`privacy.local_only`) falha em vez de ir
  para lá. Conteúdo local-only também nunca vai para esse backend pelo roteamento, pelas
  ferramentas MCP nem pelos agentes locais.

A amarração sobrevive à queda do daemon para o `turbid run` que o iniciou: ele reinicia o daemon
e registra o token de novo. Qualquer outra execução, e qualquer daemon que você mesmo reinicia
(pelo systemd, por exemplo), perde o token: as requisições dela passam a falhar com 401 em vez de
ir para algum lugar, e você inicia essa execução de novo.

Se o `.turbid.toml` da pasta não for confiável, ou tiver mudado depois que você confiou nele, o
pin é ignorado. O `turbid run` ali então se recusa a iniciar e manda rodar `turbid trust`, mesmo
quando outra camada da config fixa o Claude. Ele não volta para o Claude.

As configurações do próprio Claude Code não conseguem redirecionar a execução. O `turbid run`
grava o endereço e o token do proxy no `env` do seu próprio arquivo `--settings`, que vence um
`ANTHROPIC_BASE_URL` em `~/.claude/settings.json` ou no `.claude/settings.json` do repositório.
Ele também desliga `CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX` e
`CLAUDE_CODE_USE_FOUNDRY`. O `turbid doctor --local` avisa sobre arquivos de configuração que
apontam um endpoint ou um provedor, porque o `claude` puro ainda os seguiria.

O Claude Code é iniciado enxuto:

- `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, que desliga telemetria, relatórios de erro,
  atualizações e feature flags;
- `--strict-mcp-config` sem servidores MCP, então nem as ferramentas do turbid nem os seus
  servidores são carregados, a não ser os servidores dos plugins do Claude Code que você põe em
  `claude_plugins.local_mcp` (as skills, comandos, agents e hooks dos seus plugins continuam
  carregando; veja [claude-plugins.pt-BR.md](claude-plugins.pt-BR.md));
- as ferramentas `WebFetch` e `WebSearch` ficam desligadas;
- sem a skill de delegação;
- `CLAUDE_CODE_MAX_CONTEXT_TOKENS` recebe a janela que o backend serve, para o Claude Code
  compactar antes de ela encher. Com `features.served_context` ligado (o padrão), o `turbid run`
  antes pergunta ao servidor quanto ele serve de verdade (a espera é de no máximo 2 s). Com o
  `context` do backend sem valor, essa janela servida é o limite, seja qual for o tamanho; quando
  um modelo do Ollama ainda não está carregado, o `turbid run` carrega antes (até 120 s, sem
  mandar `num_ctx`) para conseguir ler. Com `context` definido, vale o menor dos dois, e uma
  linha avisa quando eles diferem, como
  `turbid: qwen serves 4096 tokens of context, less than the configured 16384; see turbid doctor`
  ou `turbid: qwen serves 40960 tokens of context, but backends.qwen.context = 32768 caps this
  run at 32768; remove it to follow the server (turbid doctor --fix)`. Quando o servidor não
  informa, vale o `context` configurado.

## Comandos destrutivos são bloqueados

Numa execução só-local, quem escreve os seus comandos de shell é um modelo local, muitas vezes
um modelo abliterado: um modelo sem as recusas, que é justamente o motivo de você rodá-lo
localmente. Nada num modelo assim o impede de responder a um "limpa isso aí" com `rm -rf ~`, e o
Claude Code roda a chamada de `Bash` que receber, dentro das suas configurações de permissão.
Por isso, com `features.command_risk` ligado (o padrão), toda chamada de `Bash` do modelo local
é classificada antes, e com o padrão `command_risk.action = "block"` uma chamada destrutiva
nunca chega ao Claude Code: ele recebe no lugar um aviso que cita o comando, e o turno termina
quando aquela era a única chamada de ferramenta. Apagar fora do workspace ou o workspace inteiro,
`git push --force`, `git reset --hard`, sobrescrever arquivos fora do workspace, mandar um
download direto para um shell e `sudo` em volta de um comando arriscado são destrutivos; apagar
dentro do workspace ou em `/tmp` e instalar pacotes só ficam marcados. O `turbid why` mostra a
categoria, nunca o comando. As regras completas e os limites estão em
[reliability.pt-BR.md](reliability.pt-BR.md#risco-de-comandos); é uma checagem do texto do
comando, não um sandbox.

Para mudar isso, na sua config ou no `.turbid.toml` do repositório:

```toml
[command_risk]
action = "warn"     # let destructive calls through, but mark them in the trace
# action = "off"    # no check at all
```

`turbid feature command_risk off` também desliga a checagem. Quando o Turbid bloquear um comando
que você quer mesmo rodar, rode ele você mesmo: o aviso mostra qual é.

## O que não é coberto

- **`claude` puro.** O Claude Code iniciado sem `turbid run` fala direto com a Anthropic. Sempre
  inicie pelo `turbid run`.
- **Modo assinatura.** Uma execução só-local usa o proxy. Não existe equivalente no modo
  assinatura, porque nele o Claude Code fala direto com o Claude.
- **Pins ao vivo.** `/turbid:local` e `turbid route local` criam um pin ao vivo. Um pin ao vivo é
  mais fraco que uma execução só-local: se o comando falhar (por um nome de backend errado, por
  exemplo), aquele turno já foi para onde as regras apontam. Prefira `turbid run --local` ou
  `turbid init --local`. O daemon nunca apaga um pin local ao vivo, nem o troca por um pin do
  Claude, para nenhuma sessão coberta por ele, a menos que você passe `--force`. Uma requisição já
  em andamento quando você fixa o local não cai para o Claude. Os pins ao vivo são mantidos entre
  restarts do daemon, num arquivo que só você lê.
- **Voltar para o Claude.** Não tire o pin de uma sessão sensível. O próximo turno dela levaria
  todo o histórico para o Claude. Comece uma sessão nova para trabalho na nuvem.

## GPUs pequenas (8 GB)

A primeira requisição do próprio Claude Code, o system prompt mais os schemas das ferramentas,
tem uns 15 a 20 mil tokens. Um backend com `context = 8192` não comporta isso. O Turbid estima
cada requisição contra `backends.<nome>.context`, ou contra o contexto que o servidor serve de
verdade quando ele é menor e o Turbid já leu esse valor (veja
[reliability.pt-BR.md](reliability.pt-BR.md#contexto-servido-e-truncamento)), e responde
`prompt is too long` antes de chamar o backend. Rode `turbid doctor --local` para conferir.

Para o Ollama em 8 GB, sirva uma janela maior usando menos memória. A janela é definida no
servidor, de um de dois jeitos; use quantos tokens couberem na VRAM (32768 é um começo seguro em
8 GB):

```sh
# 1. Para todo modelo que o servidor roda (no systemd: no Environment= do serviço)
OLLAMA_CONTEXT_LENGTH=32768 OLLAMA_FLASH_ATTENTION=1 OLLAMA_KV_CACHE_TYPE=q8_0 ollama serve

# 2. Para um modelo só, no Modelfile dele (vence o OLLAMA_CONTEXT_LENGTH)
printf 'FROM richardyoung/qwen3-8b-abliterated:Q4_K_M\nPARAMETER num_ctx 40960\n' > Modelfile
ollama create qwen3-8b-40k -f Modelfile   # depois defina backends.<nome>.model = "qwen3-8b-40k"
```

Depois deixe o `context` desse backend sem valor: o Turbid lê a janela do Ollama e acompanha,
então aumentar no servidor basta, sem número nenhum para manter em sincronia na config. Defina
`context` só para limitar o Turbid abaixo do servidor. O Ollama não serve mais do que o modelo
foi treinado (40960 tokens no Qwen3 8B), peça o que pedir em qualquer um dos dois; o
`turbid doctor` diz de onde vem a janela e avisa quando o `context` passa disso.

O Turbid nunca manda `num_ctx` por conta própria: o Ollama recarrega um modelo cujas opções
diferem das da próxima requisição, e as requisições pelo endpoint compatível com a Anthropic não
levam nenhuma, então um `num_ctx` mandado ao carregar voltaria à janela do servidor no turno
seguinte.

Se um modelo 8B escrever HTML, código ou
tabelas repetitivas que disparem o guard de loop, aumente `escalation.loop_repeats`, ou defina
`escalation.loop_window = 0` para desligar a checagem de loop no texto.

## Incidentes

Incidentes de requisições fixadas no local ou vindas de uma execução só-local são marcados como
`local_only`. O `turbid improve` os deixa de fora a menos que você cite um, porque rascunhar uma
correção manda o fixture redigido para o Claude Code headless e para um pull request.

## Confira você mesmo

Aponte o upstream do proxy para um endereço que não responde nada e use a execução normalmente:

```toml
[proxy]
upstream = "http://127.0.0.1:9"
```

Uma execução só-local continua funcionando. Qualquer requisição que tentasse chegar à Anthropic
falharia e apareceria no `turbid traces`.
