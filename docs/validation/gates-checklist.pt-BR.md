# Checklist de gates para o Andrey

> [Read in English](gates-checklist.md)

Tudo o que o Claude conseguiu verificar sem o seu hardware, suas contas ou seu julgamento está nos
relatórios dos marcos ([M1](m1.pt-BR.md), [M2](m2.pt-BR.md), [M3](m3.pt-BR.md)). Estas são as
verificações que dependem de você, na ordem que destrava mais coisas.

## Antes de começar

- [ ] Compile e instale: `cargo install --path crates/turbid-cli` (coloca o `turbid` no PATH).
- [ ] `turbid init` num repositório, depois `turbid doctor --fix`. O esperado é encontrar seu
      backend Ollama e o modelo Qwen3 8B.
- [ ] `turbid probe local:<nome>` no `richardyoung/qwen3-8b-abliterated:Q4_K_M`. Anote quais
      classes passam. Na placa de 8 GB, `compaction` pode falhar pelo tamanho do contexto; é esperado.

## Seu uso real: tarefas que os modelos de nuvem recusam

Este é o gate principal de uso real. Você usa o modelo local para o que o Claude não faz, e
escolhe o local você mesmo antes de começar. O Turbid não detecta recusas e não reenvia nada por
conta própria (não existe código para isso). Veja [local-only.pt-BR.md](../local-only.pt-BR.md).

- [ ] Sirva uma janela que caiba a primeira requisição do Claude Code (uns 15-20 mil tokens): no
      Ollama com 8 GB, `OLLAMA_CONTEXT_LENGTH=<tokens> OLLAMA_FLASH_ATTENTION=1
      OLLAMA_KV_CACHE_TYPE=q8_0` ou `PARAMETER num_ctx <tokens>` no Modelfile do modelo, o maior
      que couber (32768 ou mais), e deixe o `context` do backend sem valor para o Turbid
      acompanhar. O `turbid doctor --local` não deve mostrar aviso.
- [ ] Crie uma pasta para esse trabalho e rode `turbid init --local` nela.
- [ ] Prove que nada sai: na sua config de usuário defina `[proxy] upstream = "http://127.0.0.1:9"`
      (um endereço que não responde nada). Depois rode `turbid run` nessa pasta e faça uma tarefa
      real. Passa quando funciona e o `turbid traces` mostra só `local:<backend>` com a regra
      `local-only`. Volte o upstream depois.
- [ ] Use de verdade, com o upstream normal, por um dia ou uma semana das suas tarefas. Passa
      quando:
      - a status line sempre mostra `[LOCAL-ONLY local:<backend>]`;
      - o `turbid traces` mostra toda requisição dessas sessões com a regra `local-only`,
        inclusive as pequenas de `auxiliary` (títulos, resumos);
      - o console da Anthropic não mostra uso vindo dessas sessões;
      - o modelo abliterated ainda chama ferramentas bem o bastante para suas tarefas (anote quais
        falham, e se o guard de loop dispara em saída legítima).
- [ ] Tire a confiança da pasta (`turbid untrust`) e rode `turbid run` ali: ele tem de se recusar
      a iniciar e citar `turbid trust`.
- [ ] De outro terminal, rode `turbid route pin claude:opus` durante uma sessão só-local: essa
      sessão tem de continuar local. Desfaça com `turbid route auto`.

## M1: modo assinatura

- [ ] Opcional, só se você também quiser que o Claude delegue trabalho de código: um dia de
      trabalho com `turbid run` na sua assinatura. Passa se: nenhuma sessão
      quebrar, e o Claude delegar pelo menos parte da exploração ao `local_explore` (veja `turbid traces`).
- [ ] Opcional, gasta tokens: adicione um secret `ANTHROPIC_API_KEY` ao repositório e rode o job
      `delegation-check` do CI manualmente. Ele verifica se o Claude Code headless chama as
      ferramentas locais.
- [ ] Abra um jogo e confirme que o agendador de GPU pausa o trabalho local (o status mostra
      pausado) e retoma quando você sai.
- [ ] Ativação por socket do systemd: `systemctl --user enable --now turbid.socket`, depois mate o
      daemon durante uma sessão e veja as requisições esperarem e se recuperarem.
- [ ] A TUI (`turbid`) contra o daemon ativo: Overview, Traffic, Probes, Proposals, Incidents.
- [ ] O vault-mcp real: `turbid doctor` o mostra, e `local_ask` responde com citações do vault.

## M2: modo chave de API

- [ ] Opcional, só para código misturando nuvem e local: `turbid run --api-key` por um dia com
      `auxiliary` e `compaction` roteados para o Qwen3 8B.
      Passa se: nenhuma sessão quebrar, e `turbid why` explicar cada rota.
- [ ] Confira se o Claude Code realmente envia `x-claude-code-request-class` (o Traffic mostra
      classes além de `main`).
- [ ] Roteamento de privacidade num repositório com uma pasta `local_only`: esse conteúdo nunca
      chega ao Claude (os traces mostram alvos locais ou uma recusa).
- [ ] Aprove uma proposta do Tuner (`turbid proposals`) e confira se o diff foi para o arquivo
      certo com seus comentários intactos.

## M3: confiabilidade e autorreparo

- [ ] Os comandos `/turbid:status`, `/turbid:why`, `/turbid:pin`, `/turbid:local`, `/turbid:auto`
      e `/turbid:proposals` dentro de uma sessão real do `turbid run`.
- [ ] Transforme um incidente real num PR de correção mergeado: aponte `self_repair.repo` para o
      seu checkout do Turbid-Harness, rode `turbid improve <id>`, revise o PR em rascunho (primeiro
      o teste que falha, depois a correção) e faça o merge você mesmo. Precisa de `claude` e `gh`
      logados e gasta tokens.
- [ ] Uma GPU classe Spark ou alugada passando no probe `subagent` (o mais provável é vLLM ou
      SGLang com um modelo maior: `kind = "vllm"` ou `"sglang"` em `[backends]`).
- [ ] Opcional: `features.otel = true` com um coletor local (por exemplo `grafana/otel-lgtm`), e
      confira se os spans chegam sem texto de prompt.
- [ ] Opcional, quando o vault deixar de ser somente leitura para o desenvolvimento:
      `vault.learn = true`, e confirme que o `vault_learn` aceita `{domain, title, body, preview}`
      (isso só foi verificado contra um servidor falso).

## Decisões que só você pode tomar

- [ ] Se adiciona o secret `ANTHROPIC_API_KEY` ao CI (o job `delegation-check` gasta tokens).
- [ ] Quando liberar releases e publicação (releases assinados e auto-update, ADR-022, ficaram de
      fora de propósito).
- [ ] Se a chave SSH de assinatura da sandbox continua na sua conta do GitHub. Ela vive numa
      sandbox efêmera; quando esta sandbox acabar, você pode removê-la.
