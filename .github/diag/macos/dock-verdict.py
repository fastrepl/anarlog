"""Judges dock-check.sh's checks.txt.

  dock-verdict.py target <control|candidate> <checks.txt>   the target's verdict; exit 1 unless all pass
  dock-verdict.py ab <control-dir> <candidate-dir>           a Markdown A/B table; exit 1 unless both pass

ANAR-96 dock run: the control is main 06442d5f9 and the candidate is feat/dock-record-button. Both
must reach every shot: Home, a new note's page idle, and that note recording.
"""

import pathlib
import sys

CHECKS = ["build-sha", "home", "note-idle", "note-recording"]
# Reported without judging: whether the runner let another process hold the microphone.
INFO = ["home-mic"]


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
    control_dir, candidate_dir = map(pathlib.Path, sys.argv[2:4])
    control = load(control_dir / "checks.txt")
    candidate = load(candidate_dir / "checks.txt")
    heads = [judge("control", control), judge("candidate", candidate)]
    ok = not heads[0][1] and not heads[1][1]
    print(f"## Dock A/B: {'as expected' if ok else 'NOT as expected'}")
    print()
    for headline, _ in heads:
        print(f"- **{headline}**")
    print()
    print("| check | control | candidate |")
    print("| --- | --- | --- |")
    for name in CHECKS + INFO:
        print(f"| {name} | {control.get(name, 'MISSING')} | {candidate.get(name, 'MISSING')} |")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
