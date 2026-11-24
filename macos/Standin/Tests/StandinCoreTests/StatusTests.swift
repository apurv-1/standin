import XCTest
@testable import StandinCore

final class StatusTests: XCTestCase {
    /// The shape `standin status --json` prints, taken from the Rust `cli::Status` struct.
    let running = """
    {
      "version": "0.2.0",
      "home": "/Users/me/Library/Application Support/Standin",
      "daemon_running": true,
      "paused": true,
      "pause_reasons": [
        { "reason": "owner" },
        { "reason": "daily_budget", "spent_usd": 20.5, "cap_usd": 20.0 },
        { "reason": "daily_runs", "runs": 40, "cap": 40 },
        { "reason": "pause_file" }
      ],
      "queued_events": 3,
      "running_events": 1,
      "pending_cards": 2,
      "usage_24h": { "runs": 7, "cost_usd": 1.234 },
      "caps": { "runs_per_day": 40, "daily_usd": 20.0 },
      "config_error": null
    }
    """

    func testDecodesEveryField() throws {
        let report = try StatusReport.decode(Data(running.utf8))
        XCTAssertTrue(report.daemonRunning)
        XCTAssertEqual(report.pendingCards, 2)
        XCTAssertEqual(report.usage24h, .init(runs: 7, costUsd: 1.234))
        XCTAssertEqual(report.caps, .init(runsPerDay: 40, dailyUsd: 20))
        XCTAssertEqual(report.pauseReasons, [
            .owner,
            .dailyBudget(spentUsd: 20.5, capUsd: 20),
            .dailyRuns(runs: 40, cap: 40),
            .pauseFile,
        ])
    }

    func testSummaryOfAPausedDaemon() throws {
        let summary = MenuSummary(report: try StatusReport.decode(Data(running.utf8)))
        XCTAssertEqual(summary.headline, "standin is paused")
        XCTAssertTrue(summary.ownerPaused)
        XCTAssertEqual(summary.pending, "2 cards waiting for you")
        XCTAssertEqual(summary.badge, 2)
        XCTAssertEqual(summary.activity, "1 in a run, 3 queued")
        XCTAssertEqual(summary.usage, "Last 24 hours: 7 runs, $1.23 of 40 runs and $20.00")
        XCTAssertEqual(summary.pauseReasons.first, "Paused: You paused it.")
        XCTAssertEqual(
            summary.pauseReasons[1],
            "Paused: The daily budget is used up ($20.50 of $20.00 in the last 24 hours)."
        )
    }

    func testSummaryOfAStoppedDaemonWithABrokenConfig() throws {
        let json = """
        {"version":"0.2.0","home":"/h","daemon_running":false,"paused":false,"pause_reasons":[],
         "queued_events":0,"running_events":0,"pending_cards":0,
         "usage_24h":{"runs":0,"cost_usd":0.0},"caps":null,"config_error":"no config.toml"}
        """
        let summary = MenuSummary(report: try StatusReport.decode(Data(json.utf8)))
        XCTAssertEqual(summary.headline, "standin is not running: the config needs attention")
        XCTAssertFalse(summary.ownerPaused)
        XCTAssertNil(summary.badge)
        XCTAssertNil(summary.activity)
        XCTAssertEqual(summary.pending, "No cards waiting for you")
        XCTAssertEqual(summary.usage, "Last 24 hours: 0 runs, $0.00")
    }

    func testAnUnknownPauseReasonStillDecodes() throws {
        let reason = try JSONDecoder().decode(PauseReason.self, from: Data(#"{"reason":"new_kind"}"#.utf8))
        XCTAssertEqual(reason, .other("new_kind"))
        XCTAssertEqual(reason.text, "new kind")
    }

    func testGarbageIsAnError() {
        XCTAssertThrowsError(try StatusReport.decode(Data("standin is running.".utf8)))
    }
}
