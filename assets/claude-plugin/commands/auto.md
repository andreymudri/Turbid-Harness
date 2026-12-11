---
description: Go back to routing by the rules after a pin (API-key mode); refuses to clear a local pin
allowed-tools: Bash(turbid:*)
---
Result of unpinning:

!`turbid route auto`

If it refused because a local pin is live, tell the user in one sentence that the pin stays,
and that a new session (not this one) is the way to use Claude. Otherwise tell them in one
sentence that requests route by the rules again.
