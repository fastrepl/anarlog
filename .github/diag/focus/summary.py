import collections
import csv
import pathlib
import sys

root = pathlib.Path(sys.argv[1])
phases = collections.defaultdict(list)
with (root / "trace.csv").open() as trace:
    for row in csv.DictReader(trace):
        phases[row["phase"]].append(row)

print("|Phase|ms|Foreground samples|Panel samples|Size|Affinity|")
print("|---|---|---|---|---|---|")
for phase, rows in phases.items():
    count = collections.Counter(r["role"] for r in rows)
    focus = ", ".join(f"{k}: {v}" for k, v in count.items())
    panels = [r for r in rows if int(r["bar"])]
    sizes = ", ".join(sorted({f"{r['width']}x{r['height']}" for r in panels}))
    affinity = ", ".join(sorted({r["affinity"] for r in panels}))
    ms = int(rows[-1]["ms"]) - int(rows[0]["ms"])
    print(f"|{phase}|{ms}|{focus}|{len(panels)}/{len(rows)}|{sizes}|{affinity}|")

with (root / "events.csv").open() as events:
    focus = collections.Counter(
        r["role"] for r in csv.DictReader(events) if r["event"] == "3"
    )
    print(f"\nForeground events: {dict(focus)}")
