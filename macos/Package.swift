// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "Seam",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "Seam", targets: ["Seam"]),
    ],
    targets: [
        // Control API client, models and daemon supervisor. No UI.
        .target(name: "SeamKit"),
        // The menu bar app.
        .executableTarget(name: "Seam", dependencies: ["SeamKit"]),
        .testTarget(name: "SeamKitTests", dependencies: ["SeamKit"]),
    ]
)
