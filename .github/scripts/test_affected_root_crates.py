#!/usr/bin/env python3

from __future__ import annotations

import unittest

from affected_root_crates import affected_packages


def package(name: str, directory: str, *path_dependencies: str) -> dict:
    return {
        "name": name,
        "manifest_path": f"/repo/{directory}/Cargo.toml",
        "dependencies": [
            {"name": "serde", "kind": None},
            *(
                {"name": dependency, "kind": "dev", "path": f"/repo/{dependency}"}
                for dependency in path_dependencies
            ),
        ],
    }


METADATA = {
    "workspace_root": "/repo",
    "packages": [
        package("api", "apps/api", "crates/api-error"),
        package("api-error", "crates/api-error"),
        package("listener-core", "crates/listener-core", "crates/audio"),
        package(
            "transcription-core", "crates/transcription-core", "crates/listener-core"
        ),
        package("audio", "crates/audio"),
        package("tiptap", "crates/tiptap"),
    ],
}


def affected(*changed_files: str, excluded: frozenset[str] = frozenset()) -> list[str]:
    return affected_packages(METADATA, list(changed_files), set(excluded))


class AffectedRootCratesTests(unittest.TestCase):
    def test_a_crate_change_tests_the_crate_and_everything_that_depends_on_it(
        self,
    ) -> None:
        self.assertEqual(
            affected("crates/audio/src/lib.rs"),
            ["audio", "listener-core", "transcription-core"],
        )

    def test_files_outside_the_root_crates_test_nothing(self) -> None:
        self.assertEqual(
            affected(
                "apps/desktop-gpui/src/main.rs", "apps/api-docs/index.md", "README.md"
            ),
            [],
        )

    def test_a_vendored_tree_belongs_to_the_crate_that_holds_it(self) -> None:
        self.assertEqual(affected("crates/tiptap/vendor/mdast/src/lib.rs"), ["tiptap"])

    def test_a_workspace_manifest_or_lockfile_change_tests_every_crate(self) -> None:
        self.assertEqual(len(affected("Cargo.lock")), len(METADATA["packages"]))

    def test_excluded_crates_are_left_out_but_their_dependents_still_run(self) -> None:
        self.assertEqual(
            affected("crates/audio/build.rs", excluded=frozenset({"audio"})),
            ["listener-core", "transcription-core"],
        )

    def test_an_exclusion_that_names_no_crate_fails(self) -> None:
        with self.assertRaises(SystemExit):
            affected("crates/audio/src/lib.rs", excluded=frozenset({"audio-renamed"}))


if __name__ == "__main__":
    unittest.main()
