# Turbid on Windows

[Português (Brasil)](windows.pt-BR.md)

Turbid runs natively on Windows x64, without WSL: the chat, the dashboard, the daemon, the
API-key proxy, the quality gates and `turbid update`. This page lists what differs from the
other guides, which are written for Linux.

## Install

```powershell
npm i -g @andreymudri/turbid
turbid init
turbid doctor
turbid run
```

- **Terminal**: Windows Terminal is the best choice; the old console window works too.
- **Git for Windows** is recommended. `!` commands and the gates' commands then run in Git Bash,
  as on Linux; without it they run in `cmd.exe`. `turbid doctor` says which one is in use.
- **PowerShell says "running scripts is disabled on this system"**: npm installs a `.ps1`
  launcher, which that policy blocks, as it blocks `npm` itself. Type `turbid.cmd`, or allow
  local scripts with `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned`.
- **From source**: `cargo install --path crates/turbid-cli` needs Rust and the Visual Studio
  Build Tools with the C++ workload.

On Windows the npm command starts through Node, then runs `turbid.exe`.

## Keys in the chat

| Key | On Windows |
|---|---|
| Alt+V | paste an image from the clipboard. Terminals keep Ctrl+V for pasting text |
| Ctrl+V | the terminal's own paste; a paste of several lines stays in the input and sends nothing |
| Ctrl+Z | undo the last edit of the input; Windows cannot suspend a program |
| Ctrl+G | edit the input in `$VISUAL` or `$EDITOR`, else Notepad: save and close it to come back |

The Windows console does not mark pasted text, so Turbid recognises a paste by how fast the keys
arrive. Characters typed with AltGr work as usual. Copying uses the Windows clipboard.

## Where files are

| Other guides say | On Windows |
|---|---|
| `~/.config/turbid/` | `%APPDATA%\turbid\config\` |
| `~/.local/share/turbid/` | `%APPDATA%\turbid\data\` |
| `~/.claude/` | `%USERPROFILE%\.claude\` |

In TOML files, write a Windows path in single quotes (`'C:\tools\plugin.exe'`): in double quotes
every `\` starts an escape.

`TURBID_HOME` puts them all under one folder, as on Linux. Files get the permissions of the folder
they are in, which only you, administrators and the system can open under your user profile; the
`0600` and `0700` modes in the guides do not apply.

The daemon listens on a named pipe with a random name. `turbid.sock` is a small file that holds
the pipe's name and a secret both sides must prove they know.

## Safety

- The [command risk](reliability.md#command-risk) check covers Claude Code's `PowerShell` tool as
  well as `Bash`, and knows PowerShell and `cmd` commands, such as `Remove-Item -Recurse -Force`,
  `rd /s /q` and `format`, and Windows paths.
- Paths match without regard to case and with either slash, so a local-only path in
  `.turbid.toml` can be written `secret/**` on every system.

## Not on Windows

- **systemd**: `turbid init --systemd` is refused. `turbid run` starts the daemon and starts it
  again if it dies.
- **Plugins** ([plugins.md](plugins.md)) must be `.exe`, `.cmd`, `.bat` or `.com` files. For a
  script, write a `.cmd` file next to it with `@python "%~dp0office-hours.py"`.
