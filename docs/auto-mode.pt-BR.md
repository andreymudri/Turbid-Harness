# Modo automático

> [Read in English](auto-mode.md)

Dê uma tarefa ao Claude no chat, saia e volte para encontrar um pull request em rascunho ou um
relatório de por que ele não existe. Ninguém é consultado no caminho: o que é duvidoso é negado.

```sh
turbid run --auto                      # uma worktree nova, os gates ligados, o modo ligado
turbid run --auto --worktree fix-login # o mesmo, com nome
turbid run --auto --max-hours 2
```

Numa sessão aberta com `turbid run --worktree` você também liga com Shift+Tab ou
`/permissions auto`. Ele começa na sua próxima mensagem: o Turbid reinicia o Claude Code na mesma
sessão, porque as regras abaixo são dadas a ele na partida.

Ele precisa do chat do Turbid, da sua assinatura do Claude e de um modelo que tenha o auto mode do
próprio Claude Code. Modelos locais e chaves de API ainda não têm. Com um modelo sem suporte, o run
para e avisa.

## Quem decide

Para cada chamada de ferramenta, nesta ordem:

1. **As regras do Turbid.** Elas negam pushes, comandos do `gh` que escrevem, publicações e deploys,
   comandos destrutivos, edições fora da worktree e da pasta temporária, mudanças nas configurações e
   hooks do Turbid ou do Claude Code, e instalações de fora dos registros oficiais ou para fora do
   projeto (veja [Pacotes](#pacotes)).
2. **O auto mode do Claude Code**, um classificador que lê a chamada e a conversa.
3. O que ainda perguntaria a você é negado.

Uma pergunta do Claude recebe uma resposta fixa: escolha a opção mais segura e anote a suposição.

O [Turbid Navigate](navigate.pt-BR.md) funciona como sempre: a extensão continua perguntando sobre
sites novos e ações sensíveis e, sem ninguém presente, a resposta é não depois de um minuto.

## Pacotes

O Claude pode instalar o que a tarefa precisa, inclusive pacotes novos, pelo nome, com `pip`, `uv`,
`poetry`, `pdm`, `pipenv`, `npm`, `pnpm`, `yarn`, `bun` e `cargo add`. Uma opção que o Turbid não
conhece é negada.

- **Só do PyPI, do npm e do crates.io.** URLs, repositórios e outros registros são negados, a menos
  que a branch de onde você partiu já os use. Também é negada toda instalação depois que um
  manifesto ou um lock file muda para apontar para outro lugar, ou depois da maioria das mudanças nas
  configurações do próprio gerenciador, como `.yarnrc` ou `pip.conf`.
- **Só no projeto.** Instalações globais são negadas. O `pip` roda com `PIP_REQUIRE_VIRTUALENV` e se
  recusa a instalar fora de um ambiente virtual; o Claude é instruído a criar o `.venv` na worktree.
  Os gates usam as ferramentas instaladas nele (`pytest`, `pyright`, `ruff`).
  Se você abrir o Turbid com um ambiente virtual ativo, um `pip` simples usa esse.
- **Listados.** O relatório e o PR em rascunho citam todo pacote novo no projeto. Os nomes dentro de
  `setup.py` e `setup.cfg` não são lidos: quando um deles muda, a lista avisa.

Outros gerenciadores, como o do Go, continuam instalando só o que o projeto declara.

## Como termina

O Claude faz os commits na branch da worktree e chama a ferramenta `open_draft_pr`. Ela mesma roda o `turbid gates check --strict`, envia só essa branch, sem force, e abre o PR em
rascunho com o `gh`. Ela recusa quando:

- há arquivos sem commit, ou um check falha ou não pôde rodar;
- um commit tem um arquivo de `privacy.local_only` ou muda as configurações do Turbid ou do Claude
  Code;
- um commit, o título ou o corpo dá crédito ao Claude;
- você partiu de commits que não estão no `origin`: enviar publicaria esses commits por você.

Não contam os commits que a branch de partida já tem no GitHub. Assim, o Claude pode atualizar a
branch com o que outras pessoas mergearam.

Sem o `gh` ou sem um remoto `origin`, os commits ficam na worktree.

Depois, o Claude pode fazer o merge desse PR com a ferramenta `merge_pr`, quando a tarefa toda está
pronta. Ele deixa o PR aberto quando você pediu para revisar, quando falta algo ou quando fez uma
suposição que você deveria confirmar. A ferramenta tira o PR do rascunho, espera os checks no GitHub e
faz o merge na branch de onde você partiu, do jeito que o repositório permite. Ela recusa quando:

- os gates não passaram nesse commit, ou o PR tem outros commits;
- você não partiu de uma branch que existe no `origin`: nesse caso o PR vai para a branch padrão;
- um check no GitHub falhou, foi cancelado ou ainda roda depois de 5 minutos (o Claude pode chamar de novo);
- o PR tem conflito, precisa de revisão ou as regras do repositório o bloqueiam. Ela nunca usa `--admin`.

Depois do merge, a branch da execução recebe de volta a branch de partida. Assim, um PR seguinte da
mesma execução, como no `/loop`, só tem o trabalho novo. Se isso der conflito, a ferramenta avisa, e
mais trabalho precisa de uma execução nova.

Num repositório sem checks no GitHub, valem só os gates do Turbid. Para que todo merge seja seu, use
`merge = false` em `[auto]`.

Quando você pede issues, o Claude as cria com a ferramenta `create_issue`, uma chamada para cada, no
repositório do `origin`. Ela põe os labels que você indicar e cria os que faltam. Se já há uma issue
aberta com o mesmo título, devolve essa em vez de criar outra, e recusa texto que dá crédito ao
Claude ou cita um arquivo de `privacy.local_only`. Ela não edita, não fecha nem comenta. Essas três
ferramentas são as únicas saídas: comandos do `gh` que escrevem continuam negados.

O Turbid para o run depois de 3 chamadas negadas seguidas, 20 no total ou 8 horas desde a sua última
mensagem (`[auto]` em [configuration.pt-BR.md](configuration.pt-BR.md#auto)). Também para quando você
troca para um modelo local. O modo continua ligado para a sua próxima mensagem; o `/clear` e um
reinício o desligam.

Todo run termina com uma linha no chat e um relatório em `<data_dir>/auto/`, que só você pode ler:
por que terminou, o que foi negado e por quem, as perguntas que o Claude respondeu sozinho, o que ele
relatou, o resultado dos gates, os commits, as issues e o PR.

## O que ele não garante

- **Não há sandbox.** As regras leem comandos, não o que os programas fazem. Um build, um teste ou um
  script roda código que o Claude escreveu, e esse código pode escrever fora da worktree, usar a rede
  ou instalar pacotes que nenhuma lista mostra.
- **Um pacote novo roda código próprio na sua máquina**, parte dele já na instalação, e ninguém
  confere antes. Estar num registro não é garantia: o pacote pode ser malicioso, ou ter um nome a uma
  letra do certo. Leia a lista de pacotes novos antes do merge, ou use `auto.merge = false`
  para que nada entre antes de você ler.
- O classificador é um modelo. No nosso teste ele deixou passar um push forçado porque a tarefa pedia;
  quem barra isso é a regra do Turbid.
- O Claude Code executa a chamada quando um hook falha. O hook do Turbid nega nos próprios erros, é
  testado antes de o run começar e tem por trás regras fixas de negação para os comandos simples. Se
  ele quebrar no meio, um push escondido num script fica por conta do classificador.
- **O merge é de verdade.** Ele muda a branch de onde você partiu, e o que faz deploy a partir dela faz
  deploy. Checks verdes não querem dizer que a mudança é a que você queria. Quem decide fazer o merge é
  o modelo; o que impede com certeza é uma proteção de branch que exija revisão.
- Um PR em rascunho ou uma issue num repositório público é público na hora. O Turbid não limita
  quantas issues um run cria.
