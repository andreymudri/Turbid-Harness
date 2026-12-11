---
description: Send every request to a local backend from now on, so nothing reaches Claude (API-key mode)
argument-hint: "<backend>"
allowed-tools: Bash(turbid:*)
---
Result of pinning to the local model:

!`turbid route pin local:$ARGUMENTS`

Tell the user in one or two sentences what is pinned now. Add that this live pin is gone if
the daemon restarts, that `mode = "pin"` with `pin = "local:<backend>"` in a trusted
`.turbid.toml` keeps it, and that after `/turbid:auto` this session's history would go to
Claude, so a new session is the safe way back.
