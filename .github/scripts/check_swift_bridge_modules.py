#!/usr/bin/env python3

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
from collections import defaultdict
from pathlib import Path


IGNORED_DIRECTORIES = {".build", ".git", "node_modules", "target"}
STATIC_LIBRARY = re.compile(r"\.library\([^)]*type:\s*\.static")
TARGET = re.compile(r"\.target\(\s*name:\s*\"([^\"]+)\"")
PRIVATE_DISCRIMINATOR = re.compile(r"33_[0-9A-F]{32}LL")
WHY = (
    "Swift bridges linked into one binary need distinct module names: private "
    "declarations with the same name in files with the same name otherwise get "
    "identical symbols, and the linker keeps one bridge's helpers for both."
)


def module_name(target: str) -> str:
    name = re.sub(r"\W", "_", target, flags=re.ASCII)
    return f"_{name}" if name[:1].isdigit() else name


def bridge_manifests(root: Path) -> list[Path]:
    paths = []
    for current, directories, filenames in os.walk(root):
        directories[:] = [
            directory
            for directory in directories
            if directory not in IGNORED_DIRECTORIES
        ]
        if "Package.swift" in filenames:
            path = Path(current) / "Package.swift"
            if STATIC_LIBRARY.search(path.read_text()):
                paths.append(path)
    return sorted(paths)


def check_module_names(root: Path) -> list[str]:
    root = root.resolve()
    owners: dict[str, list[str]] = defaultdict(list)
    for path in bridge_manifests(root):
        for target in TARGET.findall(path.read_text()):
            owners[module_name(target)].append(
                f"{path.relative_to(root)} (target {target})"
            )
    return [
        f"Swift module {module} is built by {' and '.join(packages)}"
        for module, packages in sorted(owners.items())
        if len(packages) > 1
    ]


def bridge_archives(target_dir: Path) -> dict[str, Path]:
    archives: dict[str, list[Path]] = defaultdict(list)
    for package_dir in target_dir.glob("build/*/out/swift-rs/*"):
        library = f"lib{package_dir.name}.a"
        for depth in range(4):
            archives[package_dir.name].extend(package_dir.glob("*/" * depth + library))
    return {
        product: max(paths, key=lambda path: path.stat().st_mtime)
        for product, paths in sorted(archives.items())
        if paths
    }


def private_symbols(nm_output: str) -> set[str]:
    return {
        line.split()[-1]
        for line in nm_output.splitlines()
        if PRIVATE_DISCRIMINATOR.search(line)
    }


def check_private_symbols(nm_outputs: dict[str, str]) -> list[str]:
    owners: dict[str, list[str]] = defaultdict(list)
    for product, output in sorted(nm_outputs.items()):
        for symbol in private_symbols(output):
            owners[symbol].append(product)
    return [
        f"{symbol} is defined in {' and '.join(products)}"
        for symbol, products in sorted(owners.items())
        if len(products) > 1
    ]


def nm(archive: Path) -> str:
    return subprocess.run(
        ["nm", "--extern-only", "--defined-only", str(archive)],
        check=True,
        capture_output=True,
        text=True,
    ).stdout


def fail(title: str, errors: list[str]) -> None:
    print(f"{title}:", file=sys.stderr)
    for error in errors[:20]:
        print(f"- {error}", file=sys.stderr)
    if len(errors) > 20:
        print(f"- and {len(errors) - 20} more", file=sys.stderr)
    print(WHY, file=sys.stderr)
    raise SystemExit(1)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--archives",
        type=Path,
        help="Cargo profile directory whose swift-rs archives to inspect",
    )
    arguments = parser.parse_args()

    if arguments.archives is None:
        root = Path(__file__).resolve().parents[2]
        errors = check_module_names(root)
        if errors:
            fail("Swift bridge module name check failed", errors)
        print("Swift bridge module name check passed")
        return

    archives = bridge_archives(arguments.archives)
    if not archives:
        raise SystemExit(
            f"Swift bridge symbol check failed: no swift-rs archives under {arguments.archives}"
        )
    errors = check_private_symbols(
        {product: nm(archive) for product, archive in archives.items()}
    )
    if errors:
        fail("Swift bridge symbol check failed", errors)
    print(f"Swift bridge symbol check passed for {', '.join(sorted(archives))}")


if __name__ == "__main__":
    main()
