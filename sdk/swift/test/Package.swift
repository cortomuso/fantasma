// swift-tools-version:6.0
import PackageDescription

let fantasma = Target.Dependency.product(name: "Fantasma", package: "Fantasma")

let package = Package(
    name: "FantasmaTest",
    platforms: [.macOS(.v10_15)],
    dependencies: [.package(name: "Fantasma", path: "../../..")],
    targets: [
        .executableTarget(name: "Check", dependencies: [fantasma]),
        .executableTarget(name: "Readme", dependencies: [fantasma]),
    ]
)
