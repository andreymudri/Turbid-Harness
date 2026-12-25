# Turbid Navigate: everything Claude in Chrome does, and more

Date: 2026-12-25. Status: approved in conversation; this file records it. Builds on
[the first design](2026-12-24-turbid-navigate-design.md), whose rules hold unless changed here.

## Goal

`browse` can do whatever Claude in Chrome's tools can, plus four things they cannot, and still
costs fewer tokens.

**Mandatory, or it does not ship:**

- Each new group (mouse, files, development, recording) uses at most **50%** of Claude in Chrome's
  tokens on the same tasks, with no fewer tasks done.
- The six tasks of the first benchmark cost at most **5%** more than in 0.7.0.

The extras have no counterpart, so their cost is only recorded.

## Decisions

| Decision | Choice |
| --- | --- |
| Interface | Still one tool. Its description gains one line; `help <topic>` gives the rest when needed |
| JavaScript and response bodies | "Developer access": asked once per site and browser session, apart from site approval |
| Upload | Only files in the project or the session's temp folder; asked every time |
| Files made here | `<data_dir>/navigate/files`, never the repository; never opened |
| Extras | Frames of other sites, response bodies, downloads and PDF, phone emulation |
| Auto mode | Unchanged: with nobody there, a question is a no |

## Parity

| Claude in Chrome | `browse` |
| --- | --- |
| `navigate` | `open`, `back`, `forward` |
| `computer` clicks, hover, drag | `click`, `rightclick`, `doubleclick`, `tripleclick`, `hover`, `drag T to T`; `click T with ctrl+shift` |
| `computer` type, key, scroll, wait | `type 'text'`, `press K x3`, `scroll up\|down\|left\|right [n]`, `scroll to T`, `wait 3` |
| `computer` screenshot, zoom, save to disk | `shot [T]`, `shot x,y,w,h`, `save shot ['name']` |
| `read_page`, `get_page_text` | `see`, `read [T]` |
| `find` in natural language | `find 'text'`; with no exact match, the controls that share most words with it |
| `form_input` | `fill`, `select`, `click` |
| `file_upload`, `upload_image` | `upload T 'path'...`, `upload T shot`, `drop T 'path'...` |
| `read_console_messages` | `console ['pattern'] [errors]` |
| `read_network_requests` | `network ['text']` |
| `javascript_tool` | `js <code>` |
| `gif_creator` | `record start`, `record stop`, `record save ['name']` |
| `tabs_*`, `resize_window` | `tabs`, `open` with `tab: 0`, `close`, `window 900x700` |
| `list_connected_browsers`, `select_browser`, `switch_browser` | `browsers`, `use 'name'` |
| `browser_batch` | Every call is a batch |

`find` calls no model: Claude in Chrome's understands descriptions, ours compares words. A
description that shares no word with the page finds nothing, and the answer says so.

**Extras:** `response <n>` (a body from the `network` list), `download T`, `pdf ['name']`,
`phone [WxH]` and `phone off`, and frames of other sites in every step.

## Targets

A target may also be a point, `@120,340`, in pixels of the last `shot` of that tab. With no shot
since the page last changed document, it fails. The extension finds the element under the point and
applies the same rules as for a ref: site approval, sensitive actions, secret fields. A canvas or a
frame it cannot read counts as a control without a name, so it asks.

## Permissions

- **Developer access** is its own question, which says that a script can read what the page can,
  passwords being typed included, and act without further questions. It covers `js` and `response`.
  It ends with the browser session and has no "always".
- `console` and `network` need only site approval. The network list hides query values that look
  like credentials, and never has cookies or authorization headers.
- `js` runs with a time limit, and its result is cut like a `read`.
- **Upload** is checked twice: turbid-mcp resolves links and refuses a path outside the two folders,
  one that `privacy.local_only` covers, or a `.env` or key file; the extension then shows names,
  sizes and site. The file must be the same when it is sent as when it was approved.
- **Download** asks with the name and the site. An existing file is never overwritten.
- `drag` onto a control, `drop` and the clicks above use the sensitive-action check of `click`.
- **Frames of other sites** each need their own site approval before anything of them is read.

## How it works

Measured on 2026-12-25 with Chrome 159 on Windows, in a throwaway profile
(`node bench/navigate/feasible.mjs`):

| Question | Answer |
| --- | --- |
| `DOM.setFileInputFiles` from an extension | Works when the extension has file access, as it had here |
| Frames of other sites | `executeScript` reaches them; a click at the frame's place reaches the button |
| Response bodies, console, exceptions, PDF, phone size and touch | Work through `chrome.debugger` |
| A script that never ends | Stopped by its time limit |
| A GIF without a new dependency | Pixels come from `OffscreenCanvas`; a frame took about 0.1 s |

Whether an extension loaded by hand has file access by default was not measured. When it has not,
`upload` says which switch to turn on.

- Refs of a frame are numbered with the tab's others, and remember their frame.
- Console and network are recorded while the debugger is attached to a tab: from the first step that
  needs it, not before. The answer says since when. At most 500 entries are kept per tab.
- A recording keeps at most 50 frames, one per action, and is encoded in the extension.
- Files travel from the extension in pieces, since one message to the native host is limited.
- Several browsers may be attached. With more than one and none chosen, `browse` lists them and asks
  Claude to ask the user.

## Tests

- Rust: the grammar, `help`, path checks (links, `..`, case, local-only), several browsers.
- Extension under `node --test`: the GIF encoder, redaction and the point rules.
- End to end in a throwaway Chrome: each step, and each refusal.
- Benchmark: at least two tasks per new group, 5 runs per side, and the first six again.

## Out of scope

| Item | Why |
| --- | --- |
| Claude in Chrome's shortcuts and scheduled tasks | Not among the tools it gives Claude Code |
| Editing requests on their way | Neither tool does it, and it needs a design of its own |
| Reading closed shadow roots | Unchanged; the outline cannot see them |
