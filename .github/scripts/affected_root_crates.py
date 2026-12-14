#!/usr/bin/env python3
"""Print the root workspace packages a change can break: the ones it edits and their dependents."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

# Every package builds against these, so a change to one tests the whole workspace.
WORKSPACE_FILES = {
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    ".cargo/config.toml",
}


def affected_packages(
    metadata: dict, changed_files: list[str], excluded: set[str]
) -> list[str]:
    root = Path(metadata["workspace_root"])

    def relative(path: str) -> str:
        return Path(os.path.relpath(path, root)).as_posix()

    package_at = {
        relative(Path(package["manifest_path"]).parent): package["name"]
        for package in metadata["packages"]
    }
    unknown = excluded - set(package_at.values())
    if unknown:
        raise SystemExit(
            f"excluded packages not in the workspace: {', '.join(sorted(unknown))}"
        )

    dependents: dict[str, set[str]] = defaultdict(set)
    for package in metadata["packages"]:
        for dependency in package["dependencies"]:
            target = (
                package_at.get(relative(dependency["path"]))
                if "path" in dependency
                else None
            )
            if target:
                dependents[target].add(package["name"])

    affected: set[str] = set()
    for file in changed_files:
        if file in WORKSPACE_FILES:
            affected.update(package_at.values())
            continue
        for directory in Path(file).parents:
            if directory.as_posix() in package_at:
                affected.add(package_at[directory.as_posix()])
                break

    pending = list(affected)
    while pending:
        for dependent in dependents[pending.pop()] - affected:
            affected.add(dependent)
            pending.append(dependent)

    return sorted(affected - excluded)


def main() -> None:
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--no-deps"],
            check=True,
            stdout=subprocess.PIPE,
            text=True,
        ).stdout
    )
    changed_files = [line for line in sys.stdin.read().splitlines() if line]
    excluded = set(os.environ.get("ROOT_TEST_EXCLUDES", "").split())
    print(" ".join(affected_packages(metadata, changed_files, excluded)))


if __name__ == "__main__":
    main()
