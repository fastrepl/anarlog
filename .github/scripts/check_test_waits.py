#!/usr/bin/env python3
"""Fail a change that adds wall-clock waits or `allow_parking` calls to the desktop tests.

A wall-clock wait is a sleep or an `Instant::now` poll. A bounded wait on a signal, such as
`timeout(…, rx)` or `recv_timeout`, is the shape the tests should take, so it isn't counted. Both
counts are being burned down (plans/rust-architecture-zed.md, phase 1), so neither may grow: each
total at HEAD must not exceed the base's. In a pull request checkout HEAD is the merge commit, so
HEAD^1 is the base branch.

Usage: check_test_waits.py [BASE]   (default HEAD^1)
"""

import re
import subprocess
import sys

WAITS = r"thread::sleep|tokio::time::sleep|Instant::now|park_timeout\("
TEST_MODULE = re.compile(
    r"^(?P<indent> *)#\[cfg\(test\)\]\n(?:(?P=indent)(?:#\[.*\]|//.*)\n)*"
    r"(?P=indent)(pub(\(\w+\))? )?mod \w+ \{$",
    re.M,
)


def git(*args):
    run = subprocess.run(["git", *args], capture_output=True, text=True)
    if run.returncode not in (0, 1):
        sys.exit(f"git {args[0]} failed: {run.stderr.strip()}")
    return run.stdout


def counts(rev, pattern, paths):
    """Matching lines per file at `rev`."""
    found = {}
    for line in git("grep", "-c", "-E", pattern, rev, "--", *paths).splitlines():
        _, path, count = line.rsplit(":", 2)
        found[path] = int(count)
    return found


def inline_test_counts(rev, pattern, paths):
    """Matching lines inside each file's `#[cfg(test)] mod … { … }` blocks, at `rev`."""
    found = {}
    for line in git("grep", "-l", "-E", pattern, rev, "--", *paths).splitlines():
        path = line.split(":", 1)[1]
        source = git("show", f"{rev}:{path}")
        count = 0
        for module in TEST_MODULE.finditer(source):
            close = re.compile(rf"^{module['indent']}\}}[ \t]*(//.*)?$", re.M)
            end = close.search(source, module.end())
            body = source[module.end() : end.start() if end else len(source)]
            count += sum(
                1 for test_line in body.splitlines() if re.search(pattern, test_line)
            )
        if count:
            found[path] = count
    return found


def desktop(rev):
    if git("ls-tree", "--name-only", rev, "apps/desktop/Cargo.toml"):
        return "apps/desktop"
    return "apps/desktop-gpui"


CHECKS = [
    ("allow_parking", lambda rev, app: counts(rev, r"allow_parking", [f"{app}/*.rs"])),
    (
        "wall-clock waits in test files",
        lambda rev, app: counts(
            rev, WAITS, [f"{app}/tests/*.rs", f"{app}/src/*tests.rs"]
        ),
    ),
    (
        "wall-clock waits in inline test modules",
        lambda rev, app: inline_test_counts(
            rev, WAITS, [f"{app}/src/*.rs", f":!{app}/src/*tests.rs"]
        ),
    ),
]


def main():
    base = sys.argv[1] if len(sys.argv) > 1 else "HEAD^1"
    grew = False
    for name, measure in CHECKS:
        before, after = measure(base, desktop(base)), measure("HEAD", desktop("HEAD"))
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
                    "(see src/test_support.rs)."
                )
    return 1 if grew else 0


if __name__ == "__main__":
    sys.exit(main())
