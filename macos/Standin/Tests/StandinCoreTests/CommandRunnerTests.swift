import XCTest
@testable import StandinCore

final class CommandRunnerTests: XCTestCase {
    func testCollectsBothStreamsAndTheExitCode() {
        let result = CommandRunner.run(
            executable: URL(fileURLWithPath: "/bin/sh"),
            arguments: ["-c", "echo out; echo err >&2; exit 3"],
            environment: [:],
            timeout: 10
        )
        XCTAssertEqual(result.exitCode, 3)
        XCTAssertEqual(result.stdout, "out\n")
        XCTAssertEqual(result.stderr, "err\n")
        XCTAssertFalse(result.succeeded)
        XCTAssertEqual(result.combinedOutput, "out\n\nerr")
    }

    func testLargeOutputDoesNotStall() {
        let result = CommandRunner.run(
            executable: URL(fileURLWithPath: "/bin/sh"),
            arguments: ["-c", "yes standin | head -n 200000"],
            environment: [:],
            timeout: 20
        )
        XCTAssertTrue(result.succeeded)
        XCTAssertEqual(result.stdout.split(separator: "\n").count, 200_000)
    }

    func testStopsAChildThatRunsTooLong() {
        let result = CommandRunner.run(
            executable: URL(fileURLWithPath: "/bin/sleep"),
            arguments: ["30"],
            environment: [:],
            timeout: 0.5
        )
        XCTAssertTrue(result.timedOut)
        XCTAssertFalse(result.succeeded)
    }

    func testAMissingProgramIsAnError() {
        let result = CommandRunner.run(
            executable: URL(fileURLWithPath: "/nonexistent/standin"),
            arguments: [],
            environment: [:],
            timeout: 1
        )
        XCTAssertEqual(result.exitCode, -1)
        XCTAssertTrue(result.stderr.hasPrefix("Could not start /nonexistent/standin"))
    }
}
