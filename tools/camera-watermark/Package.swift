// swift-tools-version: 5.9

import PackageDescription

let package = Package(
  name: "AnarlogCamera",
  platforms: [.macOS("14.0")],
  products: [
    .executable(name: "anarlog-camera", targets: ["WatermarkHelper"]),
    .executable(name: "anarlog-camera-extension", targets: ["WatermarkExtension"]),
  ],
  targets: [
    .target(name: "WatermarkKit"),
    .executableTarget(name: "WatermarkHelper", dependencies: ["WatermarkKit"]),
    .executableTarget(name: "WatermarkExtension", dependencies: ["WatermarkKit"]),
    .testTarget(name: "WatermarkKitTests", dependencies: ["WatermarkKit"]),
  ]
)
