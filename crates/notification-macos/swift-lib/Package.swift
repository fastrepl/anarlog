// swift-tools-version:5.9

import PackageDescription

let package = Package(
  name: "notification-swift",
  platforms: [.macOS("14.2")],
  products: [
    .library(
      name: "notification-swift",
      type: .static,
      targets: ["notification-bridge"])
  ],
  dependencies: [
    .package(
      url: "https://github.com/Brendonovich/swift-rs",
      revision: "207e4bfe5d36fdd0cc08f28d1849ff94ac7e24b8")
  ],
  targets: [
    .target(
      name: "notification-bridge",
      dependencies: [
        .product(name: "SwiftRs", package: "swift-rs")
      ],
      path: "src"
    ),
    .testTarget(
      name: "swift-lib-tests",
      dependencies: ["notification-bridge"],
      path: "tests"
    ),
  ]
)
