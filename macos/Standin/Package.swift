// swift-tools-version:5.9
// The standin menu bar app. scripts/make-dmg.sh builds it and wraps it into Standin.app.

import PackageDescription

let package = Package(
    name: "Standin",
    platforms: [.macOS(.v13)],
    targets: [
        // The app: a menu bar item with no Dock icon and no main window.
        .executableTarget(
            name: "Standin",
            dependencies: ["StandinCore"]
        ),
        // Everything that does not need AppKit, so it can be tested without a UI.
        .target(name: "StandinCore"),
        .testTarget(
            name: "StandinCoreTests",
            dependencies: ["StandinCore"]
        ),
    ]
)
