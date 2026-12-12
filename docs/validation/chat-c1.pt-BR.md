# Validação: chat do Turbid, fases C0 e C1

> [Read in English](chat-c1.md)

Data: 2026-12-12. Claude Code 2.1.346. Spec: `docs/specs/2026-12-12-turbid-chat-design.md`.
Plano: `docs/plans/2026-12-12-turbid-chat.md` (tarefas 1 a 5).

## O que foi conferido contra o `claude` real

Cada checagem rodou o binário real em modo headless, apontado para um mock local da Messages API
(sem conta Anthropic), e as linhas estão commitadas como fixtures em
`crates/turbid-engine/tests/fixtures/`.

| Checagem | Resultado |
| --- | --- |
| `initialize` devolve comandos, modelos, agents, modo de permissão | Sim: 125 comandos (42 nativos), modelos com níveis de effort |
| Uma tool que precisa de permissão chega ao host como `can_use_tool` | Só com `--permission-prompt-tool stdio`. Com `--permission-prompts host` sozinho a tool é negada e nenhum pedido chega. O motor passa `stdio` |
| O `uuid` do host numa mensagem de usuário volta no replay | Sim, então o journal consegue confirmar |
| `set_permission_mode`, `get_context_usage`, `interrupt` respondidos por `request_id` | Sim; `set_model` responde erro contra o mock (ele valida o modelo) |
| `@hello.txt` num prompt stream-json | O próprio Claude Code expande (acrescenta um Read do arquivo). Isso responde a pergunta aberta do plano: a Tarefa 9 manda menções como texto |
| Arquivos de sessão para resume | `~/.claude/projects/<cwd com / virando ->/<sessão>.jsonl`, um objeto JSON por linha |

Ponta a ponta num pseudo-terminal (100×30, `pty` + `pyte` em Python): `turbid run` com o `claude`
real e a API mock. O primeiro frame mostrou o prompt e "starting Claude Code" antes de o Claude
Code responder; o prompt "Create hello.txt with hi" fez stream da resposta, o painel de permissão
mostrou o diff do Write, `1` permitiu, o arquivo foi escrito, o texto final saiu em markdown, e
dois Ctrl+C saíram com status 0 e a tela alternativa fechada.

Esse teste achou dois problemas, ambos corrigidos: uma linha `command_lifecycle` aparecia três
vezes como evento não suportado (agora é ruído conhecido, e qualquer tipo desconhecido aparece uma
vez só), e o modelo ficava em branco até o primeiro turno (agora vem o modelo `default` do
`initialize`).

## Testes

| Área | Onde | O que prova |
| --- | --- | --- |
| Contrato | `turbid-engine/tests/protocol.rs` | Toda linha gravada é lida; cada tipo de que o chat depende mantém seus campos (campo renomeado falha); linhas arbitrárias e truncadas nunca dão panic (proptest) |
| Motor | `turbid-engine/tests/driver.rs` | Flags headless; `initialize`; ida e volta de permissão; control requests desconhecidos respondidos com erro; 20 pontos de morte (antes e depois do eco) sem mensagem perdida nem duplicada; desiste depois de três reinícios; relançar num chat novo não envia nada do antigo |
| Lançamento | `turbid-cli/src/run.rs` (`chat_launch_tests`) | Em assinatura, API key e local-only o chat inicia o `claude` com exatamente o argv e o ambiente que o `--claude-ui` usaria; `/route claude` passa por cima de um pin local; um pin não confiável ignorado continua recusando |
| Chat | `turbid-chat/tests/state.rs` | O turno gravado monta a transcrição e o pedido de permissão; permitir, lembrar, negar; Esc interrompe; Ctrl+C limpa e depois sai; Shift+Tab alterna modos; mensagens na fila; subagents aninhados; reinícios e morte |
| Telas | `turbid-chat/tests/snapshots.rs` | Painel de permissão e turno terminado em 80×24, 120×40 e 200×60; paridade de markdown (títulos, listas, tarefas, citação, código, tabela, linha); streaming; badge teal/âmbar; nenhuma cor sob `NO_COLOR` |

## Desvios do plano

- Teste de contrato: em vez de structs espelho com `deny_unknown_fields` (que falhariam em todo
  campo que o Turbid não lê), cada tipo de linha precisa ter os caminhos JSON de que o chat depende.
- Expandir diffs: Ctrl+O mostra a saída e o diff completos de todas as tools (a tecla do próprio
  Claude Code), em vez de Enter num bloco.
- Negar: "No" nega e para o turno, e o próximo prompt diz o que fazer, como no Claude Code; não há
  campo de motivo separado.
- Dependência nova `unicode-width` (já vinha pela ratatui) para largura de colunas.
- `turbid run` também abre o Claude Code direto quando não está num terminal ou com `-p`, então
  scripts e os testes de CLI existentes continuam funcionando sem `--claude-ui`.

## Não verificado

- Um turno com modelo real na Anthropic (o sandbox não tem login) e num backend local; a API mock
  faz o papel dos dois.
- Imagens da área de transferência e Ctrl+Z ficam para fases seguintes (C3).

## Phase gate (C0+C1)

Quatro revisores (correção, segurança e privacidade, multiplataforma, qualidade dos testes)
leram o diff. Nenhum achado grave. Corrigido, cada um com um teste que falha quando o fix é
revertido:

- Relançar no mesmo chat podia enviar duas vezes uma mensagem já confirmada.
- O encerramento esperava o backoff de reinício (até 5 s).
- Mensagem enviada com o Claude Code morto deixava o chat "ocupado" e o Ctrl+C não saía.
- Um pedido de permissão de um processo que caiu continuava capturando teclas após o reinício.
- Uma tecla destinada ao input ("y", um dígito, Enter) podia aprovar uma ferramenta que surgiu
  entre duas teclas: as teclas de aprovar agora esperam 400 ms; as de negar valem na hora.
- Mostrar uma edição lia o arquivo alvo sem checagem: um FIFO travava a UI e `/dev/zero`
  crescia a memória. Agora só arquivos regulares de até 1 MiB.
- O journal do chat (prompts em texto puro, inclusive os locais) era legível por todos: agora
  0600 num diretório 0700, como os outros stores privados.
- Ctrl+Z sem job control (`tmux new 'turbid run'`) travava o chat: a espera pelo SIGCONT tem
  limite.
- Testes que faltavam: rota de cada launch do chat, igualdade do dry-run com `--claude-ui`,
  valores e reset do backoff, saída do estado morto, AttachFailed, paste, janela de saída,
  leitura do NO_COLOR.

Adiado: handler de SIGTSTP externo e teste PTY do Ctrl+Z (Task 10), cursor por grapheme para
sequências de emoji (C3), teste automático do encerramento.
