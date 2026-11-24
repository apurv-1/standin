import Foundation

/// The `launchctl` commands that tie the daemon to the app: opening the app starts it, and
/// quitting the app stops it.
///
/// They act only on the agent the app registers for Start at Login, never on the one
/// `standin install` writes to `~/Library/LaunchAgents`.
public enum DaemonControl {
    public static let launchctl = URL(fileURLWithPath: "/bin/launchctl")

    /// The agent in the owner's login session.
    public static func serviceTarget(uid: uid_t) -> String {
        "gui/\(uid)/\(StandinEnvironment.agentLabel)"
    }

    /// Starts the daemon when it is not running. Without `-k`, a running daemon is left alone.
    public static func startArguments(uid: uid_t) -> [String] {
        ["kickstart", serviceTarget(uid: uid)]
    }

    /// Asks the daemon to stop. It finishes or hands back its work and exits with status 0, and
    /// the agent's KeepAlive restarts it only after a failed exit, so it stays stopped until the
    /// app opens again or the owner logs in again.
    public static func stopArguments(uid: uid_t) -> [String] {
        ["kill", "SIGTERM", serviceTarget(uid: uid)]
    }
}
