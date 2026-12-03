// swift-tools-version:5.9

import PackageDescription

let package = Package(
  name: "apple-speech-swift",
  platforms: [.macOS("14.2")],
  products: [
    .library(
      name: "apple-speech-swift",
      type: .static,
      targets: ["apple-speech-bridge"])
  ],
  dependencies: [
    .package(
      url: "https://github.com/Brendonovich/swift-rs",
      revision: "207e4bfe5d36fdd0cc08f28d1849ff94ac7e24b8")
  ],
  targets: [
    .target(
      name: "apple-speech-bridge",
      dependencies: [
        .product(name: "SwiftRs", package: "swift-rs")
      ],
      path: "src"
    )
  ]
)
