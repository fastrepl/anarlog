#!/usr/bin/env python3

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from check_swift_bridge_modules import check_module_names, check_private_symbols


def bridge_manifest(product: str, target: str) -> str:
    return f"""// swift-tools-version:5.9
import PackageDescription

let package = Package(
  name: "{product}",
  products: [
    .library(
      name: "{product}",
      type: .static,
      targets: ["{target}"])
  ],
  targets: [
    .target(
      name: "{target}",
      path: "src"
    ),
    .testTarget(
      name: "swift-lib-tests",
      dependencies: ["{target}"],
      path: "tests"
    ),
  ]
)
"""


STATUS_PAYLOAD_DESTROY = (
    "$s9swift_lib13StatusPayload33_0123456789ABCDEF0123456789ABCDEFLLVWOh"
)
SWIFT_RS_SYMBOL = "$s8SwiftRs8SRStringCMa"


class SwiftBridgeModuleTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary_directory = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary_directory.name)

    def tearDown(self) -> None:
        self.temporary_directory.cleanup()

    def write_package(self, directory: str, manifest: str) -> None:
        path = self.root / directory / "Package.swift"
        path.parent.mkdir(parents=True)
        path.write_text(manifest)

    def test_rejects_two_bridges_compiled_into_the_same_module(self) -> None:
        self.write_package(
            "crates/soniqo/swift-lib", bridge_manifest("soniqo-swift", "swift-lib")
        )
        self.write_package(
            "crates/speech/swift-lib",
            bridge_manifest("apple-speech-swift", "swift_lib"),
        )

        errors = check_module_names(self.root)

        self.assertEqual(len(errors), 1)
        self.assertIn("Swift module swift_lib", errors[0])
        self.assertIn("crates/soniqo/swift-lib/Package.swift", errors[0])
        self.assertIn("crates/speech/swift-lib/Package.swift", errors[0])

    def test_accepts_distinct_bridges_and_ignores_test_and_executable_targets(
        self,
    ) -> None:
        self.write_package(
            "crates/soniqo/swift-lib",
            bridge_manifest("soniqo-swift", "soniqo-bridge"),
        )
        self.write_package(
            "crates/speech/swift-lib",
            bridge_manifest("apple-speech-swift", "apple-speech-bridge"),
        )
        self.write_package(
            "tools/capture",
            'let package = Package(name: "capture", products: '
            '[.executable(name: "capture", targets: ["soniqo-bridge"])], '
            'targets: [.target(name: "soniqo-bridge")])\n',
        )

        self.assertEqual(check_module_names(self.root), [])

    def test_rejects_private_symbol_defined_by_two_bridge_archives(self) -> None:
        errors = check_private_symbols(
            {
                "apple-speech-swift": "\n".join(
                    [
                        "lib.swift.o:",
                        f"0000000000000100 T _{STATUS_PAYLOAD_DESTROY}",
                        f"0000000000000200 T _{SWIFT_RS_SYMBOL}",
                    ]
                ),
                "soniqo-swift": "\n".join(
                    [
                        "lib.swift.o:",
                        f"0000000000000300 T _{STATUS_PAYLOAD_DESTROY}",
                        f"0000000000000400 T _{SWIFT_RS_SYMBOL}",
                    ]
                ),
                "tcc-swift": "0000000000000500 T _$s10tcc_bridge5check33_FEDCBA9876543210FEDCBA9876543210LLyyF",
            }
        )

        self.assertEqual(
            errors,
            [
                f"_{STATUS_PAYLOAD_DESTROY} is defined in apple-speech-swift and soniqo-swift"
            ],
        )


if __name__ == "__main__":
    unittest.main()
