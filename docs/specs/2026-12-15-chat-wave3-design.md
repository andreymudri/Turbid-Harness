# Wave 3: `turbid run --worktree`, configurable status bar, remappable chat keys

Status: approved 2026-12-15. Last of three waves (wave 1: #32, wave 2: #33).

## Decisions

| Decision | Choice |
|---|---|
| Worktree | Native in `turbid run`: Turbid creates the worktree and runs the chat and Claude Code inside it (Claude Code's own `-w` would leave the chat in the original folder) |
| Status bar | `[chat] status_items`: which items show and in what order; `/statusline` shows the list and how to change it |
| Keys | `[chat.keys]` maps chat actions to keys; Enter, Esc, Ctrl+C, Ctrl+D, the arrows and the permission panel stay fixed |

## `turbid run --worktree [name]`

- A name is 1–64 characters of `A-Z a-z 0-9 . _ -`, and cannot start with `.` or `-`.
  Without one, the name is `wt-<8 hex>`.
- Turbid runs `git worktree add -b turbid/<name> <top>/.turbid/worktrees/<name> HEAD`, where
  `<top>` is `git rev-parse --show-toplevel`.
  - A `.gitignore` holding `*` goes in `.turbid/worktrees/`, so the main checkout's
    `git status` stays clean. Nothing in `.git` is edited.
  - It refuses outside a git repository, or when that path or branch already exists.
- The process changes into the worktree before the config and the run are prepared. The
  chat, Claude Code, `/diff`, `/review` and the sessions all belong to it.
- At the end, Turbid checks whether there are changes, ignored files included (`git status --porcelain --ignored`), and whether
  the branch is still at the commit it started from.
  - Nothing changed: `git worktree remove` and `git branch -D turbid/<name>`.
  - Otherwise it is kept, and Turbid prints its path, its branch, and how to remove it.
- `--dry-run` only prints what it would create.

## `[chat] status_items`

- The default is `["route", "model", "mode", "context", "usage", "activity", "hints"]`. The
  list says which items show and in what order. An unknown or repeated item is a config error
  (`turbid config check` and at load).
- Items show in the listed order. Leaving `hints` out hides the key hints, but an urgent hint
  (a permission prompt, quit armed, a flash message) still shows.
- At chat start, a bad list or key map leaves the defaults in place (unknown items are
  dropped) and a warning names the problem.
- `/statusline` stops being "not in Turbid". It shows the current list, every item, and the
  config key.

## `[chat.keys]`

- Actions and their defaults:
  - `route` = `ctrl+t`, `history` = `ctrl+r`, `find` = `ctrl+f`, `details` = `ctrl+o`;
  - `panel` = `alt+p`, `stash` = `ctrl+s`, `undo` = `ctrl+_`, `cut_to_end` = `ctrl+k`;
  - `paste_cut` = `ctrl+y`, `editor` = `ctrl+g`, `manage` = `f2`, `image` = `ctrl+v`.
- A key is `[ctrl+][alt+][shift+]<key>`, where `<key>` is one character, `f1`–`f12`, `tab`,
  `space`, `home`, `end`, `pageup` or `pagedown`.
- Config errors:
  - an unknown action or a key that does not parse;
  - two actions on one key;
  - a key that takes a fixed key: Enter, Esc, Ctrl+C, Ctrl+D, Ctrl+Z, the arrows, Ctrl+J,
    Backspace, Ctrl+A/E/U/W, or a plain character without Ctrl or Alt.
- `/help` lists the keys as configured.

## Testing

- CLI: name validation and random names; a real git repo in a temp dir where the worktree is
  created, then removed when clean and kept with a change.
- Config: defaults, and each error for both lists.
- Chat: the status bar with a custom list, and remapped keys (old key inert, new key works).

## Out of scope

Remapping fixed keys and the permission panel. Worktrees for `turbid improve`, which keeps
its own.
