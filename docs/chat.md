# Turbid's chat

`turbid run` opens Turbid's own chat: a full-screen terminal interface that drives Claude Code
headless (`claude -p` over stream-json). Claude Code still does the work, with your login
(subscription or API key), your plugins, skills, tools and settings; Turbid draws the
conversation, asks for permissions and moves the chat between Claude and your local models.

`turbid run --claude-ui` opens Claude Code's own interface instead, with the same arguments,
environment and settings. Use it if the chat misbehaves with a Claude Code version outside the
tested range (`turbid doctor` checks it: `>=2.1.346,<2.2`).

## The screen

From the top: the conversation, a permission or plan panel when Claude Code asks, the input,
and the status bar (route, model, permission mode, tokens, todos). At 120 columns or more the
todo list sits to the right of the conversation. The route is coloured: teal for local, amber
for Claude. With `NO_COLOR` set, no colour is used and everything colour said is also said in
text.

The first frame is drawn before the route is ready. Type at once: what you send is queued and
goes out when Claude Code is ready.

## Keys

| Key | What it does |
|---|---|
| Enter | send |
| Shift+Enter, Ctrl+J, `\` at the end | new line |
| Esc | interrupt Claude; twice on an empty, idle input: rewind files to an earlier message |
| Ctrl+C | clear the input, then interrupt, then twice to quit |
| Ctrl+D | quit (on an empty input) |
| Ctrl+O | show or hide tool details |
| Shift+Tab | next permission mode |
| Ctrl+T | next route (Claude, each local backend) |
| PgUp / PgDn, mouse wheel | scroll |
| Ctrl+R | search earlier prompts (all sessions) and put one back in the input |
| Ctrl+F | find text in the conversation: Enter older, Shift+Enter newer, Esc close |
| Ctrl+V | paste an image from the clipboard (needs `wl-paste` or `xclip`) |
| `@` | attach a file: a fuzzy list of the project's files (ignores what git ignores) |
| `/` | commands: Turbid's, then Claude Code's (built-ins, yours, plugin skills) |
| F2 | Turbid's management screens; q, F2 or Ctrl+C come back |
| Ctrl+Z | suspend; `fg` resumes |

Permission prompts take y (allow), n or Esc (deny), the number of a listed choice, or the
arrows and Enter. A prompt that just
appeared ignores keys for 400 ms, so a key meant for the input never allows a tool.

## Files and images

- **`@path`**: Claude Code reads the file itself. Paths with spaces are quoted for you.
- **Images**: paste the path of a png, jpg, gif or webp file (terminals paste dropped files this
  way), or press Ctrl+V with an image on the clipboard. An `[image N]` chip appears in the
  input; delete the chip to drop the image. Images over 5 MB are refused.

## Commands

Turbid's own: `/model`, `/permissions`, `/resume`, `/route claude|local[:backend]`, `/clear`,
`/help`. Any other `/command` goes to Claude Code as typed.

## Routes and privacy

- Switching from a **local route to Claude** starts a fresh session: nothing from the local
  conversation is sent, messages still queued are dropped, and a banner says so.
- Switching from **Claude to local** (or local to local) continues the same session.
- `turbid run --local` never offers Claude.
- A session that ever ran on a local route, or that Turbid cannot prove ran only on Claude,
  resumes only on a local route.

## Suspending

Ctrl+Z (or `kill -TSTP`) gives the terminal back and stops the chat; `fg` brings it back. When
the terminal has no job control, such as `tmux new 'turbid run'`, nothing could resume a
stopped chat, so it does not stop and says why.

## Measured targets

Checked on every push by the `chat-gates` CI job, in a real pseudo-terminal on a release build
(`crates/turbid-chat/tests/perf.rs` and `pty.rs`):

| Target | Limit |
|---|---|
| First frame (p95 of 20 launches, route preparation slowed to 2 s) | < 50 ms |
| Key to frame while Claude streams 5,000 tokens/s (p99) | < 16 ms |
| Scroll frame over 10,000 messages (p99) | < 16 ms |
| Resident memory holding 10,000 messages | < 60 MB |
| Terminal restored after SIGTERM, SIGHUP, a panic and Ctrl+Z | always |

Colours come only from the theme (`crates/turbid-tui/src/theme.rs`); a test fails on any other
colour literal.
