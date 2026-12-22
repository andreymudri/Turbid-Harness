# Turbid no Windows

[English](windows.md)

O Turbid roda direto no Windows x64, sem WSL: o chat, o painel, o daemon, o proxy do modo API
key, os gates de qualidade e o `turbid update`. Esta página lista o que muda em relação aos
outros guias, escritos para Linux.

## Instalação

```powershell
npm i -g @andreymudri/turbid
turbid init
turbid doctor
turbid run
```

- **Terminal**: o Windows Terminal é a melhor escolha; a janela de console antiga também funciona.
- **Git for Windows** é recomendado. Com ele, os comandos `!` e os comandos dos gates rodam no Git
  Bash, como no Linux; sem ele, rodam no `cmd.exe`. O `turbid doctor` diz qual está em uso.
- **O PowerShell diz que "a execução de scripts foi desabilitada neste sistema"**: o npm instala
  um lançador `.ps1`, que essa política bloqueia, como bloqueia o próprio `npm`. Digite
  `turbid.cmd`, ou libere scripts locais com
  `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned`.
- **Do código-fonte**: `cargo install --path crates/turbid-cli` precisa do Rust e do Visual
  Studio Build Tools com a carga de trabalho de C++.

No Windows, o comando do npm começa pelo Node, que então roda o `turbid.exe`.

## Teclas no chat

| Tecla | No Windows |
|---|---|
| Alt+V | cola uma imagem da área de transferência. Os terminais usam Ctrl+V para colar texto |
| Ctrl+V | a colagem do próprio terminal; um texto de várias linhas fica no campo e não envia nada |
| Ctrl+Z | desfaz a última edição do campo; o Windows não suspende programas |
| Ctrl+G | edita o campo no `$VISUAL` ou `$EDITOR`, senão no Bloco de Notas: salve e feche para voltar |

O console do Windows não marca o texto colado, então o Turbid reconhece uma colagem pela
velocidade com que as teclas chegam. Caracteres digitados com AltGr funcionam normalmente. A cópia
usa a área de transferência do Windows.

## Onde ficam os arquivos

| Os outros guias dizem | No Windows |
|---|---|
| `~/.config/turbid/` | `%APPDATA%\turbid\config\` |
| `~/.local/share/turbid/` | `%APPDATA%\turbid\data\` |
| `~/.claude/` | `%USERPROFILE%\.claude\` |

Em arquivos TOML, escreva um caminho do Windows entre aspas simples (`'C:\tools\plugin.exe'`): entre
aspas duplas, cada `\` começa um escape.

O `TURBID_HOME` põe tudo em uma pasta só, como no Linux. Os arquivos recebem as permissões da
pasta em que estão, que no seu perfil só você, os administradores e o sistema podem abrir; os
modos `0600` e `0700` dos guias não se aplicam.

O daemon escuta em um named pipe com nome aleatório. O `turbid.sock` é um arquivo pequeno com o
nome do pipe e um segredo que os dois lados precisam provar que conhecem.

## Segurança

- A checagem de [risco de comandos](reliability.pt-BR.md) cobre a ferramenta `PowerShell` do
  Claude Code além da `Bash`, e conhece comandos do PowerShell e do `cmd`, como
  `Remove-Item -Recurse -Force`, `rd /s /q` e `format`, e caminhos do Windows.
- Os caminhos são comparados sem diferenciar maiúsculas e com qualquer uma das barras, então um
  caminho só-local no `.turbid.toml` pode ser escrito `secret/**` em qualquer sistema.

## O que não há no Windows

- **systemd**: o `turbid init --systemd` é recusado. O `turbid run` sobe o daemon e o sobe de
  novo se ele cair.
- **Plugins** ([plugins.pt-BR.md](plugins.pt-BR.md)) precisam ser arquivos `.exe`, `.cmd`, `.bat`
  ou `.com`. Para um script, crie ao lado dele um arquivo `.cmd` com
  `@python "%~dp0office-hours.py"`.
