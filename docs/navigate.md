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

One Chrome profile is connected at a time. While Turbid acts, Chrome shows a bar saying that the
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
- **Passwords and cards:** never read or filled in. Fill them in yourself.

Questions appear in a window of the extension, never in the chat, so neither the model nor a page
can answer them. No answer within a minute means no.

**What this does not guarantee.** Which action is sensitive, and which field holds a secret, is
guessed from names, types and forms. A button with an unusual name, or in another language, can
slip through, and some harmless ones will ask. A site you allowed is used with your login. Page
text can try to mislead the model; it is marked as page content, which lowers that risk but does
not remove it.

## The tools

`browse` takes a list of steps and stops at the first that fails:

| Step | What it does |
| --- | --- |
| `open <url>`, `back` | Navigate in the current tab, or a new one when there is none |
| `click T`, `fill T 'text'`, `select T 'option'` | Act on a control |
| `press <key>`, `scroll up\|down` | Keyboard (`Enter`, `Escape`, `Ctrl+a`…) and scrolling |
| `wait 'text'` | Until the text shows, at most 10 s |
| `find 'text'`, `read [T]` | Look for something; read the page or one element |
| `see`, `shot [T]`, `tabs` | The outline again; a screenshot; the tabs in reach |

`T` is a ref such as `e5` or a quoted name such as `'Sign in'`. `tab: 0` asks for a new tab.

`local_browse` gives a whole task to a local model and returns only its answer and the pages it
used. Set its backend with `[agents.browse]`. It refuses a backend off this machine, which would
receive the pages' text, unless you set `navigate.allow_remote_backend = true`.

With `privacy_routing` on, steps that hold local-only content are refused.

Frames from other sites and closed shadow roots are not read; an outline says when frames were
skipped.

## Tokens

`bench/navigate/` compares it with Claude in Chrome: see its
[README](../bench/navigate/README.md).
