#!/usr/bin/env python3
"""Example Turbid plugin: the `route` and `event` hooks (ADR-007).

Turbid starts this program once and talks to it over stdio, one JSON-RPC 2.0 object per
line. Register it for one or both hooks in config (user file, or a trusted repo file):

    [plugins]
    route = ["~/.config/turbid/plugins/example-route-plugin.py"]
    event = ["~/.config/turbid/plugins/example-route-plugin.py"]

Both entries name the same file, so Turbid runs one process for both hooks.

route: during office hours, a `compaction` request goes to the first local candidate
first (the other candidates keep their order behind it). Outside office hours, and for
every other class, the candidate list is left alone. Office hours come from the
environment variable TURBID_OFFICE_HOURS as `START-END` in whole local hours, start
included and end excluded: the default `09-18` means 09:00 to 17:59; `00-24` is always and
`00-00` is never.

event: every trace arrives as a notification (no reply expected). This sample writes one
line per trace to stderr, which Turbid copies into its own log tagged with the plugin
name. Traces carry routing metadata only, never prompt text.

Answer fast: route and request calls have a budget of `plugins.budget_ms` (20 ms by
default) and Turbid ignores answers that come later. Never write anything but JSON-RPC
replies to stdout.
"""

import json
import os
import sys
import time


def office_hours():
    """(start, end) hours from TURBID_OFFICE_HOURS, or the 09-18 default."""
    text = os.environ.get("TURBID_OFFICE_HOURS", "09-18")
    try:
        start, end = (int(part) for part in text.split("-", 1))
    except ValueError:
        sys.stderr.write("TURBID_OFFICE_HOURS should look like 09-18; using 09-18\n")
        return 9, 18
    return start, end


def in_office_hours(now=None):
    start, end = office_hours()
    hour = time.localtime(now).tm_hour
    return start <= hour < end


def route(params):
    """Return a result for the `route` hook: {} leaves the candidates as they are."""
    candidates = params.get("candidates", [])
    if params.get("class") != "compaction" or not in_office_hours():
        return {}
    local = next((c for c in candidates if c.startswith("local:")), None)
    if local is None:
        return {}
    return {"candidates": [local] + [c for c in candidates if c != local]}


def event(params):
    trace = params.get("trace", {})
    sys.stderr.write(
        "trace %s: %s on %s\n"
        % (trace.get("id"), trace.get("verdict"), trace.get("target"))
    )
    sys.stderr.flush()


def reply(msg_id, result=None, error=None):
    out = {"jsonrpc": "2.0", "id": msg_id}
    if error is not None:
        out["error"] = error
    else:
        out["result"] = result
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()


def main():
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        method = msg.get("method")
        params = msg.get("params") or {}
        msg_id = msg.get("id")
        if method == "event":
            event(params)
        elif method == "route":
            reply(msg_id, route(params))
        elif msg_id is not None:
            reply(msg_id, error={"code": -32601, "message": "no such hook: %s" % method})


if __name__ == "__main__":
    main()
