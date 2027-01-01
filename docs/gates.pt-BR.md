# Gates de qualidade

> [Read in English](gates.md)

Os gates de qualidade prendem o Claude Code que o `turbid run` inicia (ou o modelo local por trás
dele) à tarefa. Eles conferem as escritas, rodam seus checks e testes antes de deixar a sessão
parar e bloqueiam só o que ela piorou. São hooks do Claude Code que o `turbid run` acrescenta ao
lançamento; os seus próprios hooks continuam rodando junto.

## Como ligar

Os gates vêm desligados. Use um destes:

- **Num run:** `turbid run --gates`.
- **Sempre:** `turbid feature quality_gates on`, ou `features.quality_gates = true` no seu config
  ou no `.turbid.toml` de um repo.

Com os gates ligados, o Turbid também acrescenta regras de código ao system prompt do Claude Code
(depois da orientação de delegação). Elas cobrem o que um hook não confere: reusar antes de
escrever, nenhuma abstração nova sem dois chamadores, nenhuma checagem defensiva que os tipos já
descartam e a menor mudança que passa. Elas também pedem ao Claude que termine um plano com uma
lista `Files:` e um `Estimate:`.

## A tarefa

A tarefa diz aos gates o que o run pode mudar. Sem ela, o check de escopo e o orçamento do diff
ficam desligados e todos os outros gates continuam rodando.

Escreva uma em `.turbid/task.toml`:

```toml
files = ["src/router/**", "tests/router.rs"]   # caminhos ou globs que o run pode mudar
tests = ["tests/router.rs"]                    # testes existentes que ele pode mudar
estimate_lines = 120                           # o tamanho esperado do diff
allow_test_edits = false                       # qualquer teste existente pode mudar
allow_config_edits = false                     # configs de lint, formatação e CI podem mudar
```

Ou passe um plano com `turbid run --gates --task plano.md`. O Turbid lê a lista `Files:` dele
(e também as linhas `Create:`, `Modify:` e `Test:` de um plano do fleetmates) e o
`Estimate: ~N lines`.

No chat, quando você aprova um plano com "run it on local", um plano que termina com `Files:` e
`Estimate:` grava o `.turbid/task.toml` antes de o modelo local começar.

## O que cada hook faz

**Antes de uma escrita** (Edit, Write, MultiEdit, NotebookEdit), a escrita é recusada quando:

- o caminho está fora do `files` da tarefa;
- o arquivo é um teste existente que a tarefa não nomeia (arquivos de teste novos sempre passam);
- o arquivo define as regras que os gates conferem: `clippy.toml`, o `[lints]` do `Cargo.toml`,
  `rustfmt.toml`, configs de eslint, biome, prettier, ruff, mypy, pyright e golangci,
  `tsconfig*.json`, `.github/workflows/**` e `.turbid.toml`. Uma tarefa libera um deles
  nomeando-o exatamente em `files`, ou todos com `allow_config_edits`. No `Cargo.toml` e no
  `pyproject.toml` só contam as tabelas de lint: o hook monta o arquivo depois da edição e
  compara essas tabelas, então subir uma dependência passa, e uma edição dentro de `[lints]` é
  recusada mesmo quando o texto novo não cita a tabela.

Os caminhos são julgados depois de resolver `.` e `..`, então `src/../Cargo.toml` é o
`Cargo.toml`.

Um Write que cria um arquivo também recebe um ou dois vizinhos (mesma pasta, mesmo sufixo) como
contexto, para o arquivo novo seguir o estilo deles. A primeira escrita da sessão tira a base de
achados (veja [A catraca](#a-catraca)).

**Depois de uma escrita**, os gates rodam o formatador e o linter da linguagem no arquivo. Um
formatador que falha (em geral um erro de sintaxe) bloqueia com a saída dele. Um achado de lint
só bloqueia quando a contagem dele passa da base.

**No Stop**, estes rodam em ordem, parando na primeira falha:

1. Padrões proibidos, contados só nas linhas que o diff acrescenta:
   - testes pulados: `#[ignore]`, `.only(`, `.skip(`, `t.Skip(`, `pytest.mark.skip`,
     `@unittest.skip` (liberados quando a tarefa libera edição de testes);
   - supressões sem motivo (veja [Supressões](#supressões));
   - `as any` em TypeScript;
   - checks afrouxados: `|| true` e `continue-on-error: true` em arquivos de CI, e
     `--exit-zero`.
2. O orçamento: um arquivo mudado fora do escopo da tarefa, ou um diff acima de
   `gates.budget_factor × estimate_lines`.
3. Os comandos de check e de teste, rodados pelo próprio Turbid. Eles só rodam quando a sessão
   mudou algo e a árvore de trabalho mudou desde o último run verde, então um turno que só
   responde uma pergunta não roda os testes.
4. Lint, código morto e duplicação nos arquivos tocados, só achados novos.
5. A revisão de simplificação, uma vez por tarefa (até um Stop passar).

Todo bloqueio tem o mesmo formato: o que está errado, o que fazer no lugar e onde olhar.

```text
gate: `# noqa` without a reason
Instead: fix what the rule reports; if the rule is wrong here, keep the suppression and add the reason (`reason = "…"`, `# noqa: CODE why`, `//nolint:x // why`, `-- why`)
See: app/a.py:1
```

Depois de `gates.max_blocks` bloqueios seguidos (3 por padrão), o Stop passa mesmo assim, com um
aviso e um incidente `gate_forced_release` (`turbid incidents`), então um gate nunca prende uma
sessão. Enquanto nenhum arquivo muda, os próximos Stops não são checados de novo, e um aviso diz isso.

O Stop compara com a árvore de trabalho de quando a sessão começou. Arquivos que já estavam lá,
rastreados ou não, não contam como mudanças da sessão.

## Linguagens

Rust, TypeScript, Python e Go são detectados por `Cargo.toml`, `package.json`,
`pyproject.toml` / `setup.py` / `requirements.txt` e `go.mod` na raiz do repo.

| | fmt | lint | check | test | código morto |
| --- | --- | --- | --- | --- | --- |
| Rust | `rustfmt --edition <a da crate>` | `cargo clippy --all-targets -- -W clippy::cognitive_complexity` | `cargo check --all-targets` | `cargo test` | no lint |
| TS | `biome format`, senão `prettier` | `biome lint`, senão `eslint` | `tsc --noEmit` | `npm test` quando o `package.json` tem script de teste | `knip` |
| Python | `ruff format` | `ruff check --select E,F,C901` | `pyright`, senão `mypy` | `pytest` | `vulture --min-confidence 80` |
| Go | `gofmt -w` | `golangci-lint run` (unused, gocognit), senão `go vet` | `go build ./...` | `go test ./...` | no lint |

A duplicação usa o jscpd pelo `npx` quando os dois estão instalados.

O vulture roda com 80% de confiança: imports sem uso e código inalcançável contam, e nomes sem uso
(muitas vezes API pública) não. Um parâmetro de função sem uso, que o vulture relata como variável
sem uso a 100%, também não conta: ele faz parte da assinatura.

Um padrão cuja ferramenta falta é pulado, e a sessão fica sabendo uma vez. O `turbid doctor`
lista as ferramentas que faltam em cada linguagem detectada. Defina seus próprios comandos por
linguagem, com `{file}` para o arquivo recém-escrito e `{files}` para os arquivos tocados:

```toml
[gates.python]
lint = "uv run ruff check --output-format concise {file}"
test = "uv run pytest -q"
```

No `.turbid.toml` de um repo, os comandos `[gates.<linguagem>]` e o `gates.duplication_command`
só rodam depois do `turbid trust`, como as outras chaves que rodam código.

## A catraca

Achados de lint, código morto e duplicação são contados por ferramenta, regra e arquivo. A base é
tirada na árvore de trabalho antes da primeira edição ou chamada de Bash da sessão, e fica em cache por árvore, então
uma sessão nova na mesma árvore a reaproveita. Um achado só bloqueia quando a contagem dele passa
da base, então um repo com avisos antigos usa os gates sem corrigi-los antes. As contagens só
podem cair.
As ferramentas de código morto julgam o programa inteiro (um nome só fica sem uso se nenhum
arquivo o usa), então no Stop elas também rodam sobre todos os arquivos da linguagem no repo, como
na base; só contam os achados dos arquivos tocados.

Se um comando da base não consegue rodar (programa faltando, ou mais demorado que
`gates.stop_timeout_s`), os achados só avisam naquela sessão.

Os comandos de checagem e de teste também têm base. Antes da primeira edição ou chamada de Bash,
eles rodam na árvore intocada e as linhas de falha ficam registradas: as linhas `FAILED` e `ERROR`
do pytest, `arquivo:linha: error` do mypy e do pyright, testes e erros do cargo (com o arquivo
para onde o erro aponta) e, fora isso, qualquer linha com `error`, `FAIL` ou `panicked`. Códigos
de cor são removidos antes. Uma falha do pytest é o id do teste: um teste que já falhava e passa a
falhar com outra mensagem continua antigo. Números de linha, durações e endereços são ignorados, então um
erro antigo que uma edição deslocou continua antigo. No Stop, um comando que falha só com linhas
que já tinha passa, com uma nota dizendo isso uma vez por sessão. Uma linha que não estava lá
bloqueia, e o bloqueio lista as linhas novas primeiro. Um comando sem base (a rodada passou de
`gates.stop_timeout_s`, ou não conseguiu começar) bloqueia em qualquer falha, como antes; a
próxima sessão na mesma árvore roda o comando de novo para a base. Quando várias primeiras
chamadas chegam juntas (o Claude Code roda em paralelo as chamadas de Bash só de leitura de um
turno), uma tira a base e as outras esperam por ela.

Quando falta disco ou memória, ou o compilador ou o linker trava, e nenhum teste falhou, o bloqueio
diz isso em vez de pedir uma correção, e só bloqueia uma vez: o Stop seguinte passa com "not checked". O `gates check --strict` continua
falhando, e essa execução nunca vira baseline.

Quando o pytest parou na coleta na árvore intocada (erros de coleta, e nenhum teste passou ou
falhou), a base não tem como dizer quais testes falhavam antes. Um teste que falha no Stop então
não bloqueia: todo Stop que o vê o cita numa nota, para o modelo conferir. Um erro de coleta novo
continua bloqueando.

## Supressões

Uma supressão passa quando diz o porquê, e bloqueia quando não diz:

| Linguagem | Passa | Bloqueia |
| --- | --- | --- |
| Rust | `#[expect(clippy::x, reason = "…")]` | `#[allow(clippy::x)]` |
| Python | `# noqa: BLE001 retry loop logs it`, `# type: ignore[attr-defined] stub is wrong` | `# noqa`, `# type: ignore` |
| Go | `//nolint:errcheck // close error is logged` | `//nolint` |
| TS | `// @ts-expect-error the lib's types lag`, `// eslint-disable-next-line no-console -- CLI output` | `// @ts-ignore`, `// eslint-disable-next-line` |

## A revisão de simplificação

No Stop, uma vez por tarefa, um revisor recebe o diff e uma pergunta: o que dá para
apagar sem quebrar um teste ou um requisito? Escolha quem responde com `gates.reviewer`:

- `auto` (padrão): o modelo local quando há um backend ligado, senão o Claude;
- `local`: o modelo local pelo daemon; pulado quando o daemon ou o modelo não respondem;
- `claude`: o Stop pede ao Claude Code um subagente de contexto limpo sobre o `git diff`;
- `off`.

Uma revisão local só conta como achado quando cita um `arquivo:linha`; uma resposta que não
cita nenhum passa, sejam quais forem as palavras.

Uma revisão que acha algo bloqueia uma vez com as sugestões. O próximo Stop passa, mesmo depois
das edições que a revisão pediu; depois que um Stop passa, a revisão volta a rodar quando os
arquivos mudam.

## Fora do Claude Code

O `turbid gates check` roda os checks do Stop na árvore de trabalho, imprime a mesma mensagem e
sai com 1 num bloqueio. Use na CI ou num hook de pre-push:

```sh
turbid gates check                  # contra o HEAD
turbid gates check --base origin/main --task .turbid/task.toml
turbid gates check --strict         # falha também quando os checks não puderam rodar
```

O `--strict` falha quando um comando de check ou de teste não está instalado, quando uma linguagem
que o diff toca não tem nenhum dos dois, ou quando outra execução dos gates segurava a trava.
Linters ausentes só são listados.

Ele não tem sessão: nem revisão nem contagem de bloqueios. Os achados só são comparados quando
existe uma base em cache da árvore base, por exemplo de uma sessão que começou nela; sem ela, não são
comparados, e nada avisa.

O `--merge-base` compara com o commit em que a sua branch saiu de `--base`, para que o que outros
puseram lá depois não conte como seu. O `--diff-only` lê o diff e não roda nada: os padrões proibidos,
e os arquivos e o orçamento da tarefa. Levou 0,6 s neste repo. Com `--strict`, falha num diff
vazio, que não prova nada.

### Num phase gate do fleetmates

O phase gate já roda seus comandos de check e de teste, numa worktree onde o trabalho está commitado.
Acrescente o que ele não tem, os checks do diff, aos `checks` do `fleetmates.gate.json`:

```json
{ "name": "turbid-gates", "kind": "command",
  "run": "turbid gates check --diff-only --strict --merge-base --base main" }
```

## O que os gates fizeram

Toda decisão é uma linha em `<data_dir>/gates/events.jsonl` (hora, sessão, repo, hook, gate,
resultado, tamanho do diff, ferramentas puladas e `old_failures`: linhas de falha que a suíte
imprimiu e que já estavam lá antes da sessão; nada de prompt ou código).

- `turbid gates report [--days N]` resume: tarefas terminadas, a parte que passou de primeira, o
  tamanho médio do diff, liberações forçadas e os bloqueios mais comuns.
- O `/stats` do chat e o painel Today do dashboard mostram o mesmo resumo.

## Configurações

| Chave | Padrão | Significado |
| --- | --- | --- |
| `features.quality_gates` | `false` | Liga os gates em todo `turbid run` |
| `gates.max_blocks` | `3` | Bloqueios seguidos no Stop depois dos quais ele passa com um incidente |
| `gates.budget_factor` | `2.0` | Um diff acima de tantas vezes o `estimate_lines` bloqueia |
| `gates.stop_timeout_s` | `600` | Quanto tempo os checks, testes e a revisão do Stop podem rodar somados (a base também); o timeout do próprio hook é esse mais 60 s |
| `gates.post_timeout_s` | `30` | Quanto tempo o formatador e o linter depois de uma escrita podem rodar, cada um; acima disso só avisam |
| `gates.reviewer` | `"auto"` | `auto`, `local`, `claude` ou `off` |
| `gates.duplication` | `true` | Procura código duplicado no Stop |
| `gates.duplication_command` | nenhum | Seu próprio comando de duplicação (`{files}`) no lugar do jscpd |
| `gates.<linguagem>.fmt` / `lint` / `check` / `test` / `dead_code` | detectado | Comandos para `rust`, `ts`, `python` e `go` |
