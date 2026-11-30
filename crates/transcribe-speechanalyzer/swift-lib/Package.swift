// swift-tools-version:5.9

import PackageDescription

// The target name is the Swift module name, and it must differ from every other swift-rs
// package linked into the app. Packages that shared the module `swift_lib` and a `lib.swift`
// file mangled their `private` types identically, so the linker coalesced their outlined
// copy/destroy helpers across packages and Apple Speech could release a payload with
// Soniqo's layout (EXC_BAD_ACCESS in `swift_bridgeObjectRelease`).

let package = Package(
  name: "apple-speech-swift",
  platforms: [.macOS("14.2")],
  products: [
    .library(
      name: "apple-speech-swift",
      type: .static,
      targets: ["AppleSpeechBridge"])
  ],
  dependencies: [
    .package(
      url: "https://github.com/Brendonovich/swift-rs",
      revision: "207e4bfe5d36fdd0cc08f28d1849ff94ac7e24b8")
  ],
  targets: [
    .target(
      name: "AppleSpeechBridge",
      dependencies: [
        .product(name: "SwiftRs", package: "swift-rs")
      ],
      path: "src"
    )
  ]
)
