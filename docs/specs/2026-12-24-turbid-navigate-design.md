# Turbid Navigate: browser use that costs fewer tokens

Date: 2026-12-24. Status: approved in conversation; this file records it.

## Goal

Let Claude, and later a local model, use the user's own Chrome the way Claude in Chrome does,
for general browsing: read, search, click and fill forms on ordinary sites.

**Mandatory:** it uses fewer tokens than Claude in Chrome. Phase 1 does not ship until the
benchmark below shows, on the same tasks with the same model, at most **50%** of the tokens and
no fewer completed tasks.

## Decisions

| Decision | Choice |
| --- | --- |
| Browser | The user's Chrome, through our own Manifest V3 extension |
| Who drives | Claude in phase 1; a local model as well in phase 2 |
| Tabs | The Turbid tab group, plus tabs the user hands over from the extension |
| Approval | Once per site, and before every sensitive action |
| Where approval happens | In the extension, never in the chat |
| Interface | One MCP tool, `browse`, taking a list of steps |
| Install | The extension ships with turbid and is loaded unpacked; `turbid navigate install` registers the bridge |
| Default | Off: `features.navigate = false` |

Rejected: many small tools (more schema and more round trips) and a CLI through Bash (needs a
shell and a skill to teach it). A debugging port was rejected because Chrome 136 and later
ignore it on the default profile.

## Architecture

```
Claude -> turbid-mcp -> daemon -> native host -> extension -> tab
```

- **Extension** (`assets/navigate-extension/`, plain JavaScript, no build step): collects page
  nodes, acts on them, owns the tab scope, and asks for approval.
- **Native host**: the `turbid` binary started by Chrome. It copies messages between Chrome's
  length-prefixed stdio and the daemon's control socket and decides nothing. No port is opened.
- **Daemon**: keeps the last snapshot of each tab, renders and diffs it, runs the steps in order
  and records the size of each result.
- **turbid-mcp**: offers `browse` only while `features.navigate` is on.

One batch runs at a time. With no extension connected, `browse` fails at once and says
how to connect it.

## The tool

`browse(steps: string[], tab?: integer)`. Each step is one short command:

| Step | Effect |
| --- | --- |
| `open <url>`, `back` | Navigate in the caller's last tab, or in a new one in the Turbid group; `tab: 0` asks for a new one |
| `click <target>` | Real mouse click |
| `fill <target> '<text>'` | Replace a field's value |
| `select <target> '<option>'` | Choose an option |
| `press <key>`, `scroll up\|down` | Keyboard and scrolling |
| `wait '<text>'` | Until the text shows, at most 10 s |
| `see` | Outline of the page again |
| `find '<text>'` | Matching elements and text, with refs |
| `read [<target>]` | Text of the main content, or of one element |
| `shot [<target>]` | Screenshot, reduced, cropped to the target |
| `tabs` | The tabs in scope |

A **target** is a ref (`e5`) or a quoted visible name (`'Sign in'`). A name saves the round trip
of looking up a ref. It must match exactly one visible element; otherwise the step fails and
lists the candidates.

## What makes it cheap

1. **Outline, not tree.** A snapshot holds controls, headings, dialogs and alerts, one line each.
   Main content comes before navigation and footers.
2. **Differences.** After an action the result has only the lines added, removed or changed.
   A different document returns a new outline.
3. **Stable refs.** A ref names the same element for the life of the document. A ref whose
   element is gone fails; it never moves to another element.
4. **Budgets.** Outlines, differences and reads each have a character limit. A cut result says
   how much was left out and how to get it. Nothing is dropped silently.
5. **Batches.** Only the final state is returned, plus the output of `find`, `read`, `shot` and
   `tabs`.
6. **No image unless asked.**

Pages that change by themselves are the main technical risk: they make differences noisy. The
first task is therefore a snapshot prototype measured on real pages, before the bridge exists.

## Failure

- A batch stops at the first failed step and reports the steps done, the error, and the page.
- An action that may have happened (connection lost after it was sent) is reported as
  "may have run" and never retried automatically.
- Covered, disabled or invisible elements fail with the reason. There is no scripted click as a
  fallback, since it would skip checks a real click meets.
- Closed shadow roots and cross-origin frames are not read in phase 1; the outline says a frame
  was skipped.

## Security

- **Page text is untrusted.** Results mark it as page content, and the tool description says it
  is never instructions.
- **Extension files** are embedded in the binary; `turbid navigate install` writes them out.
- **Site approval** is per origin, for the browser session or always, and can be revoked in the
  extension. A navigation to a new origin stops the batch until it is approved. This applies to
  redirects and to links as well as to `open`.
- **Sensitive actions** ask every time: submitting a form other than a search, and controls whose
  name or form suggests buying, paying, sending, publishing, deleting or granting access, in
  English and Portuguese. This is a heuristic and can miss; the documentation says so. When in
  doubt it asks. `press Enter` in a form counts as submitting it.
- **No answer means no.** An approval times out as a refusal.
- **Password and payment-card fields** are listed without their value and cannot be filled.
- **Only http and https** pages.
- **Scope is enforced in the extension**, so neither the daemon nor a model can widen it.
- Traces record sizes and step kinds, never typed text, page text or full URLs.
- Privacy routing (ADR-019) screens the text of `browse` results like any other tool's. Content
  leaving in `open` and `fill` is checked too: text holding local-only content is refused.

## Phase 2: `local_browse`

The local model gets a goal and `browse` as an external tool of the existing agent loop, and
Claude receives only the answer, with the URLs it rests on. Approval and scope are the same.
A backend for which `BackendConfig::leaves_machine` holds is refused unless
`navigate.allow_remote_backend = true`, since page content would leave the machine.

## Benchmark

`bench/navigate/` holds tasks on local fixture sites, so runs are repeatable, with a check of the
final state for each: article lookup, search and filter, multi-step form, long table, dialog,
and a page that updates itself. Each task runs at least 5 times per side, same model and prompt.

Counted, from Claude Code's own usage report: input (cached and uncached, reported separately),
output, and image tokens. The 50% is judged on the total over all tasks, tool schemas included.
Results give the median and range per task, and failures are listed, not dropped.

Fixture sites do not represent the whole web, so a few public read-only pages are measured as
well and reported separately.

## Tests

- Rust: step parser, renderer, diff and budgets as unit tests; daemon, host and MCP against a fake
  extension.
- Extension: snapshot, scope and sensitivity rules under `node --test`, and an end-to-end run in a
  real Chrome with a temporary profile.

## Changes after the prototype

- Refs go on counting across documents of a tab, so an old ref cannot name a new element.
- A re-rendered but equal element is reported as `renumbered`, not as removed and added.
- Differences are kept per caller, against what that caller last saw.
- A second browser is refused while one is connected.
- An untrusted repo file cannot turn `features.navigate` on.

## Out of scope for phase 1

| Item | Reopened when |
| --- | --- |
| Console, network, GIF, file upload | General browsing has shipped and a task needs one |
| Chrome Web Store | People other than the author want to install it |
| Firefox | A user asks for it |
| Cross-origin frames | A benchmark or real task fails because of one |
