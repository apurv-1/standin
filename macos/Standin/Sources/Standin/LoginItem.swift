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

    static func openSettings() {
        SMAppService.openSystemSettingsLoginItems()
    }
}
