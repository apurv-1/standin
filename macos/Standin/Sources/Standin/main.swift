import Foundation
import StandinCore

// `Standin --version` prints the version and exits without starting the menu bar item, so
// scripts can check a built app without a UI.
if CommandLine.arguments.dropFirst().contains(where: { $0 == "--version" || $0 == "-V" }) {
    let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String
    print("Standin \(version ?? "dev")")
    exit(0)
}

StandinApp.main()
