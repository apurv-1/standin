import XCTest
@testable import StandinCore

final class DaemonControlTests: XCTestCase {
    func testCommandsTargetTheAppAgentInTheLoginSession() {
        XCTAssertEqual(DaemonControl.serviceTarget(uid: 501), "gui/501/dev.standin.app.daemon")
        XCTAssertEqual(DaemonControl.startArguments(uid: 501), ["kickstart", "gui/501/dev.standin.app.daemon"])
        XCTAssertEqual(DaemonControl.stopArguments(uid: 501), ["kill", "SIGTERM", "gui/501/dev.standin.app.daemon"])
    }

    func testStartNeverRestartsARunningDaemon() {
        XCTAssertFalse(DaemonControl.startArguments(uid: 501).contains("-k"))
    }
}
