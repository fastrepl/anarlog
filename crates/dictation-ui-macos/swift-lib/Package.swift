// swift-tools-version:5.9

import PackageDescription

let package = Package(
  name: "dictation-ui-swift",
  platforms: [.macOS("14.2")],
  products: [
    .library(
      name: "dictation-ui-swift",
      type: .static,
      targets: ["DictationUiBridge"])
  ],
  dependencies: [
    .package(
      url: "https://github.com/Brendonovich/swift-rs",
      revision: "207e4bfe5d36fdd0cc08f28d1849ff94ac7e24b8")
  ],
  targets: [
    .target(
      name: "DictationUiBridge",
      dependencies: [
        .product(name: "SwiftRs", package: "swift-rs")
      ],
      path: "src"
    ),
    .testTarget(
      name: "ClipboardSnapshotTests",
      dependencies: ["DictationUiBridge"],
      path: "Tests"
    ),
  ]
)
