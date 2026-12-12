# Plugins do Claude Code

> [Read in English](claude-plugins.md)

Seus plugins do Claude Code (skills, slash commands, agents, hooks e servidores MCP, como o
fleetmates) continuam funcionando no `turbid run`, inclusive num run local-only. O Turbid nunca
altera um plugin. Ele decide, por rota, quais plugins o Claude Code carrega, quais servidores
MCP deles sobem quando o modelo é local, e quanto de uma janela local pequena a lista de skills
pode ocupar.

Não confunda com os [plugins do próprio Turbid](plugins.pt-BR.md), os programas que se ligam ao
roteamento.

## O que acontece em cada tipo de run

| Run | Skills, comandos, agents, hooks | Servidores MCP dos plugins | Plugins sincronizados |
| --- | --- | --- | --- |
| Assinatura (`turbid run`) | O Claude Code carrega sozinho | Carregam normalmente | Carregam normalmente |
| Roteamento com API key (`turbid run --api-key`) | O Claude Code carrega sozinho | Carregam normalmente | Passados pelo Turbid com `--plugin-dir` |
| Local-only (`turbid run --local`) | O Claude Code carrega sozinho | Desligados, a não ser que você ponha o plugin em `local_mcp` | Passados pelo Turbid com `--plugin-dir` |

Por que as duas últimas colunas:

- **Plugins sincronizados** são os que você liga na sua conta do claude.ai; o Claude Code os
  carrega como `<nome>@synced`. O Claude Code não os carrega numa sessão cujo
  `ANTHROPIC_BASE_URL` aponta para fora da Anthropic, nem com
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` ligado, e todo run com proxy faz as duas coisas.
  Então o Turbid passa cada plugin sincronizado ligado com `--plugin-dir`, e o Claude Code o
  carrega da cópia que já está no disco. Nada é baixado.
- **Servidores MCP** ficam desligados num run local-only porque o run abre o Claude Code com
  `--strict-mcp-config`, que também derruba os servidores de plugins. Um servidor pode acessar
  a rede, então você escolhe plugin por plugin. O Turbid então põe os servidores daquele plugin
  no `--mcp-config` do run, com `${CLAUDE_PLUGIN_ROOT}`, `${CLAUDE_PLUGIN_DATA}` e
  `${CLAUDE_PROJECT_DIR}` preenchidos, com o nome que o próprio Claude Code dá a eles
  (`plugin_<plugin>_<servidor>`). As ferramentas mantêm os nomes que as skills do plugin usam.

Plugins que as configurações do próprio Claude Code desligam (`enabledPlugins`, `/plugin`)
continuam desligados em todo run. Uma lista em `[claude_plugins]` só consegue deixar mais
coisas de fora.

## Escolha o que carrega

```sh
turbid plugins                    # todo plugin, onde carrega, servidores MCP, tamanho
turbid plugins show fleetmates    # skills, comandos, agents, hooks e servidores MCP dele
turbid plugins local legal off    # deixa fora dos runs local-only
turbid plugins claude seo off     # deixa fora dos runs que falam com o Claude
turbid plugins mcp fleetmates on  # sobe os servidores MCP dele nos runs local-only
```

Cada comando grava na sua config de usuário. Os mesmos botões estão na tela **6 Plugins** do
painel (`turbid`): `l` local, `c` Claude, `m` MCP local, para o plugin selecionado. As mudanças
valem a partir do próximo `turbid run`.

```toml
[claude_plugins]
local_off = ["legal", "searchfit-seo"]  # fora dos runs local-only
claude_off = []                         # fora dos runs que falam com o Claude
local_mcp = ["fleetmates"]              # servidores MCP que sobem nos runs local-only
skill_listing = "auto"                  # ou "full"
listing_share = 5                       # porcentagem da janela local, com "auto"
# listing_chars = 6000                  # um limite fixo no lugar
```

O nome pode ser o nome do plugin, o nome da entrada no marketplace ou o id completo
(`fleetmates@synced`). No `.turbid.toml` de um repo a tabela precisa de `turbid trust`, porque
`local_mcp` inicia programas.

Quando dois plugins respondem pelo mesmo nome (o mesmo plugin vindo de dois marketplaces, por
exemplo), os comandos `turbid plugins` gravam o id completo, e um nome compartilhado em
`local_mcp` não inicia os servidores de nenhum dos dois. Os comandos gravam a sua config de
usuário; quando um `.turbid.toml` confiável define a mesma lista, ele vence, e o comando avisa
e sai com 1.

Um plugin sincronizado que você desligou nas suas configurações do Claude Code continua
desligado no Turbid mesmo que o `.claude/settings*.json` de um projeto o ligue: o Turbid
carrega plugins sincronizados por conta própria com `--plugin-dir`, passando por cima dessa
chave. O Turbid só lê arquivos de plugin que sejam arquivos comuns dentro da pasta do plugin,
symlinks incluídos.

## O custo em contexto

O Claude Code põe uma linha por skill, comando e agent (`- plugin:nome: descrição`) em toda
requisição, antes de qualquer trabalho. Um modelo de fronteira nem percebe; um modelo 8B com
janela de 40k percebe. Com onze plugins ligados, só essa lista deu uns 7k tokens, além dos ~13k
que o próprio Claude Code ocupa. O `turbid plugins` mostra a estimativa por plugin (quatro
caracteres por token), e o `turbid doctor` avisa quando os plugins ocupam 15% ou mais da janela
configurada de um backend local.

Três jeitos de diminuir:

1. **Deixe de fora o que você não usa no local**: `turbid plugins local <nome> off`. É o único
   que também tira os hooks do plugin.
2. **O limite da lista** (`skill_listing = "auto"`, o padrão): num run local-only, quando a
   lista dos plugins passaria de `listing_share` por cento da janela, o Turbid define o
   `SLASH_COMMAND_TOOL_CHAR_BUDGET` do Claude Code com essa fatia (40960 tokens × 4 × 5% = 8192
   caracteres). Skills além do limite aparecem só pelo nome, sem a descrição que diz ao modelo
   quando usá-las. Essa é a troca: menor, mas o modelo escolhe skills pior. As skills continuam
   sendo carregadas só quando usadas, como sempre.
3. **Um limite fixo**: `listing_chars`, ou `skill_listing = "full"` para nenhum.

Os hooks são a parte que o Turbid não consegue medir antes: um hook `SessionStart` como o do
fleetmates pode acrescentar texto de qualquer tamanho quando roda. A linha de início nomeia os
plugins com hooks assim.

## O que a linha de início diz

Num run local-only, o `turbid run` diz o que carrega antes de abrir o Claude Code:

```
turbid: plugins: fleetmates, productivity (~1046 tokens of 40960 of skill listing); left out by claude_plugins.local_off: legal
turbid: MCP servers of productivity stay off in a local-only run; `turbid plugins mcp <name> on` starts them
turbid: hooks of fleetmates add text to the context; its size is only known when they run
```

Quando `local_mcp` nomeia um plugin com servidores remotos (`http`, `sse`), uma linha lista os
hosts deles: o que o modelo local manda para eles sai da sua máquina. Essa escolha é sua, plugin
por plugin; nada disso vai para a Anthropic.

## Limites

- **Servidores que precisam das configurações do plugin** (`${user_config.KEY}`, preenchido com
  o que o Claude Code guarda, valores sensíveis no cofre de credenciais dele) nunca sobem num
  run local-only. O `turbid plugins show` e o `turbid doctor` os nomeiam.
- **Pacotes MCP** (`.mcpb`, `.dxt`) não são lidos pelo Turbid; eles continuam carregando nos
  runs que não são local-only.
- **Servidores remotos com OAuth**: não foi verificado se o Claude Code reaproveita o login que
  salvou para o servidor do plugin quando o mesmo servidor vem do `--mcp-config`. Se pedir de
  novo, faça o login uma vez nesse run.
- **Subagents** que as skills de um plugin iniciam (os teammates do fleetmates, por exemplo)
  rodam no mesmo modelo local num run local-only.
- O Turbid lê o layout de plugins que o Claude Code documenta (`installed_plugins.json`, a pasta
  `synced/`, `enabledPlugins` nas configurações de usuário, projeto e local). Um plugin que o
  Claude Code carrega de outro lugar, como um `--plugin-dir` que você mesmo passa, não aparece
  na lista mas carrega mesmo assim.
