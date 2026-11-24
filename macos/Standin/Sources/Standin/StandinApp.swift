import SwiftUI
import StandinCore

/// A menu bar item with no Dock icon (`LSUIElement` in Info.plist) and no windows.
struct StandinApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @StateObject private var model = AppModel()

    var body: some Scene {
        MenuBarExtra {
            StandinMenu(model: model)
        } label: {
            MenuBarLabel(model: model)
        }
        .menuBarExtraStyle(.menu)
    }
}

/// Stops the daemon on every way out of the app: the Quit item, Cmd-Q, Activity Monitor's Quit,
/// or logout. While the app is open it keeps the daemon running; see `AppModel.pollForever`.
final class AppDelegate: NSObject, NSApplicationDelegate {
    func applicationWillTerminate(_ notification: Notification) {
        LoginItem.stopDaemon()
    }
}

/// The icon in the menu bar, with the pending card count next to it when there is one.
struct MenuBarLabel: View {
    @ObservedObject var model: AppModel

    var body: some View {
        if let badge = model.summary.badge {
            HStack(spacing: 2) {
                Image(systemName: model.symbolName)
                Text("\(badge)")
            }
        } else {
            Image(systemName: model.symbolName)
        }
    }
}

struct StandinMenu: View {
    @ObservedObject var model: AppModel

    var body: some View {
        Text(model.summary.headline)
        ForEach(model.summary.pauseReasons, id: \.self) { reason in
            Text(reason)
        }
        Text(model.summary.pending)
        if let activity = model.summary.activity {
            Text(activity)
        }
        if !model.summary.usage.isEmpty {
            Text(model.summary.usage)
        }

        Divider()

        if model.summary.ownerPaused {
            Button("Resume") { model.setPaused(false) }
                .disabled(model.busy)
        } else {
            Button("Pause") { model.setPaused(true) }
                .disabled(model.busy)
        }
        Button("Open Log") { model.openLog() }
        Button("Open Config Folder") { model.openConfigFolder() }
        Button(model.doctorRunning ? "Running Doctor..." : "Run Doctor") { model.runDoctor() }
            .disabled(model.doctorRunning)

        Divider()

        Toggle("Start at Login", isOn: Binding(
            get: { model.loginItem == .enabled },
            set: { model.setStartAtLogin($0) }
        ))
        if model.loginItem == .requiresApproval {
            Button("Allow in System Settings...") { model.openLoginItemsSettings() }
        }
        if model.cliAgentInstalled {
            Text("Also installed with \"standin install\"")
            Text("Run \"standin uninstall\" to keep one copy")
        }

        Divider()

        Text("Standin \(model.appVersion)")
        Button("Quit Standin") { NSApplication.shared.terminate(nil) }
            .keyboardShortcut("q")
    }
}
