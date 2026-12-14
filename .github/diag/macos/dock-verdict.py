"""Judges dock-check.sh's checks.txt.

  dock-verdict.py target <side> <checks.txt>   the target's verdict; exit 1 unless all pass
  dock-verdict.py table <dir>...               a Markdown table of each diag-dock-<side> dir; exit 1 unless all pass

ANAR-96 dock run: the control is main 06442d5f9, variant-a is the previous head 24ccd9d54 and the
candidate is the head after John's 12-14 evening notes (a raised Ask field, the mic level centred,
a filled Stop). Each must reach every shot: Home, a new note's page idle, and
that note recording.
"""

import pathlib
import sys

CHECKS = ["build-sha", "home", "note-idle", "note-recording"]
# Reported without judging: whether the runner let another process hold the microphone.
# and what the dock's first button made then.
INFO = ["home-mic", "home-mic-hover", "home-mic-clip", "home-mic-new", "note-ask"]


def load(path):
    results = {}
    path = pathlib.Path(path)
    if path.is_file():
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            status, _, rest = line.partition(" ")
            name = rest.split(":", 1)[0]
            if status in ("PASS", "FAIL", "SKIP") and name:
                results[name] = status
    return results


def judge(target, results):
    deviations = [
        f"{name}: {results.get(name, 'MISSING')}"
        for name in CHECKS
        if results.get(name) != "PASS"
    ]
    headline = (
        f"{target}: ALL PASS ({len(CHECKS)} checks)"
        if not deviations
        else f"{target}: NOT all pass ({len(deviations)} of {len(CHECKS)})"
    )
    return headline, deviations


def main():
    if sys.argv[1] == "target":
        headline, deviations = judge(sys.argv[2], load(sys.argv[3]))
        print(headline)
        for line in deviations:
            print(f"  deviation {line}")
        sys.exit(1 if deviations else 0)
    dirs = [pathlib.Path(arg) for arg in sys.argv[2:]]
    sides = [d.name.removeprefix("diag-dock-") for d in dirs]
    results = [load(d / "checks.txt") for d in dirs]
    heads = [judge(side, result) for side, result in zip(sides, results)]
    ok = all(not deviations for _, deviations in heads)
    print(f"## Dock: {'as expected' if ok else 'NOT as expected'}")
    print()
    for headline, _ in heads:
        print(f"- **{headline}**")
    print()
    print("| check | " + " | ".join(sides) + " |")
    print("| --- |" + " --- |" * len(sides))
    for name in CHECKS + INFO:
        print(f"| {name} | " + " | ".join(r.get(name, "MISSING") for r in results) + " |")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
