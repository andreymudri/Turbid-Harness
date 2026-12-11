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

## M1: modo assinatura

- [ ] Um dia inteiro de trabalho com `turbid run` na sua assinatura. Passa se: nenhuma sessão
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

- [ ] `turbid run --api-key` por um dia com `auxiliary` e `compaction` roteados para o Qwen3 8B.
      Passa se: nenhuma sessão quebrar, e `turbid why` explicar cada rota.
- [ ] Confira se o Claude Code realmente envia `x-claude-code-request-class` (o Traffic mostra
      classes além de `main`).
- [ ] Roteamento de privacidade num repositório com uma pasta `local_only`: esse conteúdo nunca
      chega ao Claude (os traces mostram alvos locais ou uma recusa).
- [ ] Aprove uma proposta do Tuner (`turbid proposals`) e confira se o diff foi para o arquivo
      certo com seus comentários intactos.

## M3: confiabilidade e autorreparo

- [ ] Os comandos `/turbid:status`, `/turbid:why`, `/turbid:pin`, `/turbid:auto` e
      `/turbid:proposals` dentro de uma sessão real do `turbid run`.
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
