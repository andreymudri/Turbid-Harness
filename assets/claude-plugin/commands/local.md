---
description: Pin every request to a local backend, so nothing reaches Claude (API-key mode); `turbid run --local` is safer
argument-hint: "[backend]"
allowed-tools: Bash(turbid:*)
---
Result of pinning to the local model:

!`turbid route local $ARGUMENTS`

Tell the user in one or two sentences what is pinned now. If the pin failed, say so plainly
and that this turn did not stay local. Add that `turbid run --local` binds a whole run to the
local model and is the safer way, and that a new session is the safe way back to Claude.
