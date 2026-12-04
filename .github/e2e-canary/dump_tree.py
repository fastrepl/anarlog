"""Dumps a running app's accessibility tree with xa11y.

Polls until the tree settles: GPUI builds its tree lazily, so the first query after a client
connects sees only the root. Writes the nodes (with each node's platform raw data) as JSON and
xa11y's own text rendering beside it, then prints one CANARY_SUMMARY line.
"""

import collections
import json
import os
import sys
import time

import xa11y

pid, out_path = int(sys.argv[1]), sys.argv[2]
budget = float(sys.argv[3]) if len(sys.argv) > 3 else 120.0
print(f"client={os.path.realpath(sys.executable)} pid={os.getpid()} target={pid}", flush=True)

start = time.monotonic()
app = xa11y.App.by_pid(pid, timeout=budget)
print(f"attached after {time.monotonic() - start:.1f} s: {app.name!r}", flush=True)
polls, best = [], None
while time.monotonic() - start < budget:
    capture = app.capture(max_nodes=5000, timeout=60)
    polls.append([round(time.monotonic() - start, 1), len(capture)])
    print(f"poll {len(polls)}: {len(capture)} nodes at {polls[-1][0]} s", flush=True)
    if best is None or len(capture) > len(best):
        best = capture
    if len(polls) >= 3 and len(capture) > 1 and polls[-1][1] == polls[-2][1] == polls[-3][1]:
        break
    time.sleep(2)

ID_KEYS = ("ax_identifier", "automation_id", "accessible_id", "AXIdentifier", "author_id")
nodes, raw_keys, identifiers = [], collections.Counter(), []
for node in best.nodes:
    entry = {"depth": node.depth, "role": str(node.role), "name": node.name}
    try:
        element = node.element
        entry["stable_id"] = element.stable_id
        raw = dict(element.raw or {})
        entry["raw"] = raw
        raw_keys.update(raw.keys())
        for key in ID_KEYS:
            if raw.get(key):
                identifiers.append(f"{key}={raw[key]}")
                break
    except Exception as error:  # A node can vanish between the capture and the raw read.
        entry["error"] = repr(error)
    nodes.append(entry)

with open(out_path, "w", encoding="utf-8") as handle:
    json.dump({"pid": pid, "polls": polls, "nodes": nodes}, handle, indent=2, default=str)
with open(os.path.splitext(out_path)[0] + ".txt", "w", encoding="utf-8") as handle:
    try:
        handle.write(app.dump())
    except Exception as error:
        handle.write(f"dump failed: {error!r}\n")

roles = collections.Counter(entry["role"] for entry in nodes)
names = [entry["name"] for entry in nodes if entry.get("name")]
print("raw keys seen:", dict(raw_keys), flush=True)
print("identifiers:", identifiers[:40], flush=True)
print(
    "CANARY_SUMMARY "
    + json.dumps(
        {
            "nodes": len(nodes),
            "first_poll": polls[0][1] if polls else 0,
            "polls": polls,
            "roles": dict(roles.most_common(8)),
            "names": names[:12],
            "with_identifier": len(identifiers),
            "identifier_sample": identifiers[:5],
        }
    ),
    flush=True,
)
