#!/usr/bin/env python3
"""Fail a change that adds wall-clock waits or `allow_parking` calls to the desktop tests.

Both counts are on their way under 120 (plans/rust-architecture-zed.md, phase 1). Until then,
neither may grow: each total at HEAD must not exceed the base's. In a pull request checkout HEAD is
the merge commit, so HEAD^1 is the base branch.

Usage: check_test_waits.py [BASE]   (default HEAD^1)
"""

import subprocess
import sys

DESKTOP = "apps/desktop-gpui"
CHECKS = [
    ("allow_parking", r"allow_parking", [f"{DESKTOP}/*.rs"]),
    (
        "wall-clock waits",
        r"thread::sleep|tokio::time::sleep|Instant::now|timeout\(",
        [f"{DESKTOP}/tests/*.rs", f"{DESKTOP}/src/*tests.rs"],
    ),
]


def counts(rev, pattern, paths):
    """Matching lines per file at `rev`."""
    grep = subprocess.run(
        ["git", "grep", "-c", "-E", pattern, rev, "--", *paths],
        capture_output=True,
        text=True,
    )
    if grep.returncode not in (0, 1):
        sys.exit(f"git grep at {rev} failed: {grep.stderr.strip()}")
    found = {}
    for line in grep.stdout.splitlines():
        _, path, count = line.rsplit(":", 2)
        found[path] = int(count)
    return found


def main():
    base = sys.argv[1] if len(sys.argv) > 1 else "HEAD^1"
    grew = False
    for name, pattern, paths in CHECKS:
        before = counts(base, pattern, paths)
        after = counts("HEAD", pattern, paths)
        total_before, total_after = sum(before.values()), sum(after.values())
        print(f"{name}: {total_after} (base {total_before})")
        if total_after <= total_before:
            continue
        grew = True
        for path, count in sorted(after.items()):
            if count > before.get(path, 0):
                print(
                    f"::error file={path}::{name} in this file went from "
                    f"{before.get(path, 0)} to {count}, raising the desktop total from "
                    f"{total_before} to {total_after}. Wait on a condition instead "
                    "(src/test_support.rs wait_until)."
                )
    return 1 if grew else 0


if __name__ == "__main__":
    sys.exit(main())
