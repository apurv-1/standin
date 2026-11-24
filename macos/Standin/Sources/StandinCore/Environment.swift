import Foundation

/// The folders and environment the app shares with the daemon.
public struct StandinEnvironment: Equatable {
    /// The standin home: config.toml, .env and the state directory.
    public var home: URL
    /// The environment for `standin` child processes.
    public var childEnvironment: [String: String]

    /// The LaunchAgent label of the daemon that the app registers as a login item.
    /// It differs from `dev.standin.daemon`, the label `standin install` uses, so the two never
    /// replace each other's plist.
    public static let agentLabel = "dev.standin.app.daemon"
    /// The plist name inside `Standin.app/Contents/Library/LaunchAgents`.
    public static let agentPlistName = "\(agentLabel).plist"
    /// The label `standin install` uses for a LaunchAgent in `~/Library/LaunchAgents`.
    public static let cliAgentLabel = "dev.standin.daemon"

    /// Folders where the `claude` CLI is usually installed. Apps started from the Finder get a
    /// bare PATH without them, and `standin doctor` would then report that claude is missing.
    /// The LaunchAgent script in Resources/standin-agent uses the same list.
    public static func extraPathEntries(userHome: String) -> [String] {
        [
            "\(userHome)/.local/bin",
            "\(userHome)/.claude/local",
            "/opt/homebrew/bin",
            "/usr/local/bin",
        ]
    }

    /// Builds the environment from the app's own process environment.
    /// `STANDIN_HOME` wins when set, as it does for the daemon; `~/` at its start is expanded.
    public init(processEnvironment env: [String: String], userHome: String) {
        let defaultHome = "\(userHome)/Library/Application Support/Standin"
        var homePath = defaultHome
        if let value = env["STANDIN_HOME"], !value.isEmpty {
            if value == "~" {
                homePath = userHome
            } else if value.hasPrefix("~/") {
                homePath = userHome + "/" + value.dropFirst(2)
            } else if value.hasPrefix("/") {
                homePath = value
            }
        }
        home = URL(fileURLWithPath: homePath, isDirectory: true)

        var child = env
        // Pin the home, so the daemon binary and the app read the same folder.
        child["STANDIN_HOME"] = homePath
        child["PATH"] = StandinEnvironment.mergedPath(
            env["PATH"] ?? "",
            extra: StandinEnvironment.extraPathEntries(userHome: userHome)
        )
        childEnvironment = child
    }

    /// Appends the extra folders that are not already on PATH, keeping the existing order first.
    static func mergedPath(_ path: String, extra: [String]) -> String {
        var entries = path.split(separator: ":").map(String.init).filter { !$0.isEmpty }
        if entries.isEmpty {
            entries = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        }
        for entry in extra where !entries.contains(entry) {
            entries.append(entry)
        }
        return entries.joined(separator: ":")
    }

    public var stateDirectory: URL { home.appendingPathComponent("state", isDirectory: true) }
    public var logFile: URL {
        stateDirectory.appendingPathComponent("logs", isDirectory: true)
            .appendingPathComponent("daemon.log")
    }
    public var configFile: URL { home.appendingPathComponent("config.toml") }
}
