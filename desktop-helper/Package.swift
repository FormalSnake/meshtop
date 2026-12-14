// swift-tools-version:5.9
import PackageDescription

let package = Package(
  name: "MeshtopDesktop",
  platforms: [.macOS(.v14)],
  targets: [
    .target(name: "DesktopStreamCore"),
    .executableTarget(name: "MeshtopDesktop", dependencies: ["DesktopStreamCore"]),
    .testTarget(name: "DesktopStreamCoreTests", dependencies: ["DesktopStreamCore"]),
  ]
)
