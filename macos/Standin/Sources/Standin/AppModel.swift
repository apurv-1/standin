import AppKit
import Foundation
import StandinCore

/// The menu's state. It reads everything through the bundled `standin` binary, so the app and
/// the CLI never disagree about the status.
@MainActor
final class AppModel: ObservableObject {
    /// How often the status is read, and the daemon started again when it is down.
    static let pollInterval: UInt64 = 30
    /// How long a start waits for the daemon to report itself running.
    static let startWait = 15

    @Published private(set) var summary = MenuSummary(error: "Reading the status...")
    @Published private(set) var report: StatusReport?
    @Published private(set) var loginItem: LoginItemState = .disabled
    @Published private(set) var cliAgentInstalled = false
    @Published private(set) var busy = false
    @Published private(set) var doctorRunning = false

    let environment: StandinEnvironment
    let binary: URL?
    let appVersion: String

    init() {
        let userHome = FileManager.default.homeDirectoryForCurrentUser.path
        environment = StandinEnvironment(
            processEnvironment: ProcessInfo.processInfo.environment,
            userHome: userHome
        )
        binary = AppModel.findBinary()
        appVersion = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "dev"
        Task { await self.pollForever() }
    }

    /// The daemon binary inside the app. `STANDIN_BIN` overrides it for `swift run` during
    /// development, where there is no bundle.
    private static func findBinary() -> URL? {
        let bundled = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/standin")
        if FileManager.default.isExecutableFile(atPath: bundled.path) {
            return bundled
        }
        if let path = ProcessInfo.processInfo.environment["STANDIN_BIN"], !path.isEmpty,
           FileManager.default.isExecutableFile(atPath: path) {
            return URL(fileURLWithPath: path)
        }
        return nil
    }

    var symbolName: String {
        guard let report else { return "exclamationmark.circle" }
        if !report.daemonRunning { return "exclamationmark.circle" }
        if report.paused { return "pause.circle" }
        return "bubble.left.and.text.bubble.right"
    }

    // MARK: - Status

    /// Quitting the app stops the daemon, so while the app is open it keeps the daemon running.
    /// A start can find the daemon from the last quit still finishing its shutdown, which makes
    /// the start do nothing, so every poll that finds the daemon down starts it again.
    private func pollForever() async {
        await keepDaemonRunning()
        while !Task.isCancelled {
            try? await Task.sleep(nanoseconds: AppModel.pollInterval * 1_000_000_000)
            await refresh()
            if loginItem == .enabled, report?.daemonRunning == false {
                await keepDaemonRunning()
            }
        }
    }

    /// Starts the daemon when Start at Login is on, then reads the status every second until it
    /// is up, for at most `startWait` seconds, so the menu does not show it as down while it starts.
    private func keepDaemonRunning() async {
        guard LoginItem.state == .enabled else {
            await refresh()
            return
        }
        _ = await Task.detached(priority: .utility) { LoginItem.startDaemon() }.value
        for _ in 0..<AppModel.startWait {
            await refresh()
            if report?.daemonRunning == true { return }
            try? await Task.sleep(nanoseconds: 1_000_000_000)
        }
    }

    func refresh() async {
        loginItem = LoginItem.state
        cliAgentInstalled = FileManager.default.fileExists(
            atPath: FileManager.default.homeDirectoryForCurrentUser
                .appendingPathComponent("Library/LaunchAgents/\(StandinEnvironment.cliAgentLabel).plist").path
        )
        let result = await standin(["status", "--json"], timeout: 20)
        guard result.succeeded else {
            report = nil
            summary = MenuSummary(error: firstLine(of: result.combinedOutput, or: "standin status failed"))
            return
        }
        do {
            let decoded = try StatusReport.decode(Data(result.stdout.utf8))
            report = decoded
            summary = MenuSummary(report: decoded)
        } catch {
            report = nil
            summary = MenuSummary(error: "The status output was not understood")
        }
    }

    // MARK: - Actions

    func setPaused(_ paused: Bool) {
        busy = true
        Task {
            let result = await standin([paused ? "pause" : "resume"], timeout: 20)
            busy = false
            if !result.succeeded {
                showText(title: paused ? "Could not pause" : "Could not resume", text: result.combinedOutput)
            }
            await refresh()
        }
    }

    func openLog() {
        let log = environment.logFile
        if FileManager.default.fileExists(atPath: log.path) {
            NSWorkspace.shared.open(log)
        } else {
            showText(
                title: "No log yet",
                text: "The daemon writes its log to \(log.path) once it has started. Turn on Start at Login to start it."
            )
        }
    }

    /// Opens the standin home in the Finder. When there is no config.toml yet, it first copies
    /// the annotated template there, as `standin install` does, so there is something to edit.
    func openConfigFolder() {
        let manager = FileManager.default
        do {
            try manager.createDirectory(
                at: environment.home,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            let config = environment.configFile
            if !manager.fileExists(atPath: config.path),
               let template = Bundle.main.url(forResource: "config.example", withExtension: "toml") {
                try manager.copyItem(at: template, to: config)
                try manager.setAttributes([.posixPermissions: 0o600], ofItemAtPath: config.path)
            }
            if manager.fileExists(atPath: config.path) {
                NSWorkspace.shared.activateFileViewerSelecting([config])
            } else {
                NSWorkspace.shared.open(environment.home)
            }
        } catch {
            showText(title: "Could not open the config folder", text: error.localizedDescription)
        }
    }

    func runDoctor() {
        doctorRunning = true
        Task {
            let result = await standin(["doctor"], timeout: 120)
            doctorRunning = false
            let title: String
            if result.timedOut {
                title = "Doctor did not finish within two minutes"
            } else if result.succeeded {
                title = "Doctor found no failures"
            } else {
                title = "Doctor found problems"
            }
            showText(title: title, text: result.combinedOutput, monospaced: true)
        }
    }

    func setStartAtLogin(_ enabled: Bool) {
        Task {
            do {
                if enabled {
                    try LoginItem.register()
                } else {
                    try await LoginItem.unregister()
                }
            } catch {
                showText(
                    title: enabled ? "Could not turn on Start at Login" : "Could not turn off Start at Login",
                    text: error.localizedDescription
                )
            }
            loginItem = LoginItem.state
            if enabled && loginItem == .requiresApproval {
                LoginItem.openSettings()
            }
            // Give launchd a moment to start or stop the daemon before reading the status.
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            await refresh()
        }
    }

    func openLoginItemsSettings() {
        LoginItem.openSettings()
    }

    // MARK: - Helpers

    private func standin(_ arguments: [String], timeout: TimeInterval) async -> CommandResult {
        guard let binary else {
            return CommandResult(
                exitCode: -1,
                stdout: "",
                stderr: "The standin binary is missing from the app bundle",
                timedOut: false
            )
        }
        let environment = self.environment.childEnvironment
        return await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .utility).async {
                continuation.resume(returning: CommandRunner.run(
                    executable: binary,
                    arguments: arguments,
                    environment: environment,
                    timeout: timeout
                ))
            }
        }
    }

    private func firstLine(of text: String, or fallback: String) -> String {
        let line = text.split(separator: "\n").first.map(String.init) ?? ""
        return line.isEmpty ? fallback : line
    }

    /// Shows a message with the app in front. Long or monospaced text goes in a scroll view.
    private func showText(title: String, text: String, monospaced: Bool = false) {
        let alert = NSAlert()
        alert.messageText = title
        alert.addButton(withTitle: "OK")
        if monospaced || text.count > 400 {
            let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 560, height: 320))
            scroll.hasVerticalScroller = true
            scroll.borderType = .bezelBorder
            let view = NSTextView(frame: scroll.bounds)
            view.isEditable = false
            view.isSelectable = true
            view.autoresizingMask = [.width]
            view.font = monospaced
                ? .monospacedSystemFont(ofSize: NSFont.smallSystemFontSize, weight: .regular)
                : .systemFont(ofSize: NSFont.smallSystemFontSize)
            view.string = text.isEmpty ? "(no output)" : text
            scroll.documentView = view
            alert.accessoryView = scroll
        } else {
            alert.informativeText = text
        }
        NSApplication.shared.activate(ignoringOtherApps: true)
        alert.runModal()
    }
}
