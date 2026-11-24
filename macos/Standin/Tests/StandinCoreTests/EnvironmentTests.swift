import XCTest
@testable import StandinCore

final class EnvironmentTests: XCTestCase {
    func testDefaultHomeIsApplicationSupport() {
        let env = StandinEnvironment(processEnvironment: ["PATH": "/usr/bin:/bin"], userHome: "/Users/me")
        XCTAssertEqual(env.home.path, "/Users/me/Library/Application Support/Standin")
        XCTAssertEqual(env.configFile.path, "/Users/me/Library/Application Support/Standin/config.toml")
        XCTAssertEqual(
            env.logFile.path,
            "/Users/me/Library/Application Support/Standin/state/logs/daemon.log"
        )
        XCTAssertEqual(env.childEnvironment["STANDIN_HOME"], env.home.path)
    }

    func testStandinHomeWinsAndExpandsTilde() {
        let env = StandinEnvironment(processEnvironment: ["STANDIN_HOME": "~/dev/standin"], userHome: "/Users/me")
        XCTAssertEqual(env.home.path, "/Users/me/dev/standin")
        let absolute = StandinEnvironment(processEnvironment: ["STANDIN_HOME": "/opt/s"], userHome: "/Users/me")
        XCTAssertEqual(absolute.home.path, "/opt/s")
    }

    func testARelativeStandinHomeIsIgnored() {
        let env = StandinEnvironment(processEnvironment: ["STANDIN_HOME": "relative"], userHome: "/Users/me")
        XCTAssertEqual(env.home.path, "/Users/me/Library/Application Support/Standin")
    }

    func testPathGainsTheUsualClaudeFoldersOnce() {
        let env = StandinEnvironment(
            processEnvironment: ["PATH": "/opt/homebrew/bin:/usr/bin"],
            userHome: "/Users/me"
        )
        XCTAssertEqual(
            env.childEnvironment["PATH"],
            "/opt/homebrew/bin:/usr/bin:/Users/me/.local/bin:/Users/me/.claude/local:/usr/local/bin"
        )
    }

    func testAnEmptyPathGetsTheSystemFolders() {
        XCTAssertEqual(
            StandinEnvironment.mergedPath("", extra: ["/x"]),
            "/usr/bin:/bin:/usr/sbin:/sbin:/x"
        )
    }
}
