# Turbid Navigate

> [Leia em português](navigate.pt-BR.md)

Turbid Navigate lets Claude, or a local model, use your own Chrome: read, search, click and fill
in forms, with your logins. It answers with short outlines and with what changed, not with whole
pages or screenshots, to cost few tokens.

It is off until you turn it on.

## Setting it up

You need Chrome 125 or later.

1. Run `turbid navigate install`. It writes the extension's files and registers turbid with
   Chrome (on Windows, a key under `HKCU\Software\Google\Chrome\NativeMessagingHosts`).
2. Open `chrome://extensions`, turn on Developer mode, choose "Load unpacked" and pick the folder
   the command printed.
3. Run `turbid feature navigate on`, then start `turbid run`.

`turbid navigate status` tells whether all three are done. After `turbid update`, run the install
again and reload the extension. `turbid navigate uninstall` undoes step 1.

On Windows, an install made by turbid 0.9.0 or older keeps npm from updating turbid while Chrome is
connected (`EBUSY`). Turn the extension off in `chrome://extensions`, run `turbid update` and
`turbid navigate install`, then turn it back on. Installs made by later versions do not need this.

To let it send files, also turn on "Allow access to file URLs" in the extension's details.

Several browsers or profiles may be connected, each with the extension. Name them in the
extension's popup: with more than one, Claude asks you which to use. While Turbid acts, Chrome shows a bar saying that the
extension is debugging the browser: that is how real clicks and keys are sent. Its Cancel button
stops Turbid until you choose Resume in the extension.

## What it may touch

- **Tabs:** only those in its "Turbid" tab group, those opened from them, and those you hand over
  with the extension's button. It cannot see that others exist.
- **Sites:** each new site asks first, for this browser session or always. Revoke it in the
  extension.
- **Sensitive actions:** submitting a form other than a search, and buttons or short links that
  sound like buying, sending, publishing, deleting or granting access (English and Portuguese),
  ask every time.
- **Passwords and cards:** never read or filled in, and hidden in screenshots, PDFs and recordings.
  Fill them in yourself.
- **Files it sends:** only from the project, Claude Code's own temporary folders and what Turbid
  saved. Each time asks, with names, sizes and site. Files that `privacy.local_only` covers, `.env`
  and key files are refused.
- **Files it saves:** a download asks each time. Everything goes to `navigate/files` in Turbid's
  data folder; no file is replaced or opened.
- **Frames of other sites:** each asks for its own site, and only when Claude chooses to read it.
- **Scripts and response bodies:** "developer access", a question apart from the site's, that lasts
  until Chrome closes at most.

Questions appear in a window of the extension, never in the chat, so neither the model nor a page
can answer them. No answer within a minute means no.

**What this does not guarantee.** Which action is sensitive, and which field holds a secret, is
guessed from names, types and forms. A button with an unusual name, or in another language, can
slip through, and some harmless ones will ask. With developer access, a script can read all the
page can, a password being typed included, and act without asking again: allow it for sites you
are building, not for your bank. Credentials are taken out of the console and network lists by
their names and looks, which can miss one. A site you allowed is used with your login. Page
text can try to mislead the model; it is marked as page content, which lowers that risk but does
not remove it.

## The tools

`browse` takes a list of steps and stops at the first that fails:

| Step | What it does |
| --- | --- |
| `open <url>`, `back`, `forward` | Navigate in the current tab, or a new one when there is none |
| `click T`, `fill T 'text'`, `select T 'option'` | Act on a control |
| `press <key>`, `type 'text'` | Keys (`Enter`, `Ctrl+a`, `ArrowDown x3`); text where the focus is |
| `scroll up\|down\|left\|right [n]`, `scroll to T` | Scrolling |
| `wait 'text'`, `wait 3` | Until the text shows, at most 10 s; or some seconds |
| `find 'text'`, `read [T]` | Look for something, or for the controls closest to it; read the page or one element |
| `see`, `shot [T]`, `tabs`, `close` | The outline again; a screenshot; the tabs in reach; close this one |
| `help [mouse\|files\|dev\|record\|device]` | The steps below, told to Claude only when it needs them |
| `hover T`, `rightclick T`, `doubleclick T`, `tripleclick T`, `click T with ctrl`, `drag T to T` | The rest of the mouse |
| `shot x,y,w,h`, `window 900x700` | Part of the last screenshot, enlarged; the window's size |
| `browsers`, `use 'name'` | The connected browsers; choose one |
| `upload T 'path'`, `upload T shot`, `drop T 'path'` | Send files, or the last screenshot |
| `download T`, `pdf ['name']`, `save shot ['name']` | Save files |
| `console ['text'] [errors]`, `network ['text']` | What the page logged and requested, from the first use in that tab |
| `response <n>`, `js <code>` | A response's body; a script. Both need developer access |
| `record start`, `record stop`, `record save ['name']` | A GIF of the last 50 frames, with the clicks marked |
| `phone [390x844]`, `phone off` | A phone's screen, touch and user agent |

`T` is a ref such as `e5`, a quoted name such as `'Sign in'`, or a point such as `@120,340` in the
last screenshot. `tab: 0` asks for a new tab.

`local_browse` gives a whole task to a local model and returns only its answer and the pages it
used. Set its backend with `[agents.browse]`. It refuses a backend off this machine, which would
receive the pages' text, unless you set `navigate.allow_remote_backend = true`.

With `privacy_routing` on, steps that hold local-only content are refused.

Closed shadow roots and sandboxed frames are not read; an outline says when frames were skipped.
`console`, `network` and `js` are about the page itself, not about frames of other sites. `find`
compares words and calls no model, so a description that shares no word with the page finds
nothing.

## Tokens

`bench/navigate/` compares it with Claude in Chrome: see its
[README](../bench/navigate/README.md).
