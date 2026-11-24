import Foundation
import ServiceManagement
import StandinCore

/// Whether the bundled daemon LaunchAgent is registered with `SMAppService`.
enum LoginItemState: Equatable {
    case enabled
    /// Registered, but the owner has to allow it in System Settings, Login Items.
    case requiresApproval
    case disabled
}

/// The daemon LaunchAgent in `Standin.app/Contents/Library/LaunchAgents`.
///
/// Registering it starts the daemon now and at every login, from the binary inside the app.
/// Unregistering it stops the daemon. Config and state are left in place either way.
/// While it is registered, opening the app starts the daemon and quitting the app stops it.
enum LoginItem {
    private static var service: SMAppService {
        SMAppService.agent(plistName: StandinEnvironment.agentPlistName)
    }

    static var state: LoginItemState {
        switch service.status {
        case .enabled: return .enabled
        case .requiresApproval: return .requiresApproval
        default: return .disabled
        }
    }

    static func register() throws {
        try service.register()
    }

    static func unregister() async throws {
        try await service.unregister()
    }

    /// Starts the daemon when Start at Login is on and it is not running. Blocking.
    @discardableResult
    static func startDaemon(timeout: TimeInterval = 10) -> CommandResult? {
        launchctl(DaemonControl.startArguments(uid: getuid()), timeout: timeout)
    }

    /// Stops the daemon when Start at Login is on. Blocking.
    @discardableResult
    static func stopDaemon(timeout: TimeInterval = 5) -> CommandResult? {
        launchctl(DaemonControl.stopArguments(uid: getuid()), timeout: timeout)
    }

    /// Runs `launchctl` for the registered agent. `nil` when Start at Login is off, because
    /// launchd then has no such agent to act on.
    private static func launchctl(_ arguments: [String], timeout: TimeInterval) -> CommandResult? {
        guard state == .enabled else { return nil }
        return CommandRunner.run(
            executable: DaemonControl.launchctl,
            arguments: arguments,
            environment: ["PATH": "/usr/bin:/bin:/usr/sbin:/sbin"],
            timeout: timeout
        )
    }

    static func openSettings() {
        SMAppService.openSystemSettingsLoginItems()
    }
}
