import Foundation

/// What `standin status --json` prints. Field names match the Rust `cli::Status` struct.
public struct StatusReport: Decodable, Equatable {
    public var version: String
    public var home: String
    public var daemonRunning: Bool
    public var paused: Bool
    public var pauseReasons: [PauseReason]
    public var queuedEvents: Int
    public var runningEvents: Int
    public var pendingCards: Int
    public var usage24h: Usage
    public var caps: Caps?
    public var configError: String?

    enum CodingKeys: String, CodingKey {
        case version, home, paused, caps
        case daemonRunning = "daemon_running"
        case pauseReasons = "pause_reasons"
        case queuedEvents = "queued_events"
        case runningEvents = "running_events"
        case pendingCards = "pending_cards"
        case usage24h = "usage_24h"
        case configError = "config_error"
    }

    public struct Usage: Decodable, Equatable {
        public var runs: Int
        public var costUsd: Double

        enum CodingKeys: String, CodingKey {
            case runs
            case costUsd = "cost_usd"
        }
    }

    public struct Caps: Decodable, Equatable {
        public var runsPerDay: Int
        public var dailyUsd: Double

        enum CodingKeys: String, CodingKey {
            case runsPerDay = "runs_per_day"
            case dailyUsd = "daily_usd"
        }
    }

    /// Decodes the command output. Throws when it is not the expected JSON.
    public static func decode(_ data: Data) throws -> StatusReport {
        try JSONDecoder().decode(StatusReport.self, from: data)
    }
}

/// Why standin is paused. The Rust enum is tagged by a "reason" field.
public enum PauseReason: Decodable, Equatable {
    case owner
    case pauseFile
    case dailyBudget(spentUsd: Double, capUsd: Double)
    case dailyRuns(runs: Int, cap: Int)
    /// A reason this version of the app does not know yet. It still counts as paused.
    case other(String)

    enum CodingKeys: String, CodingKey {
        case reason
        case spentUsd = "spent_usd"
        case capUsd = "cap_usd"
        case runs, cap
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let reason = try container.decode(String.self, forKey: .reason)
        switch reason {
        case "owner":
            self = .owner
        case "pause_file":
            self = .pauseFile
        case "daily_budget":
            self = .dailyBudget(
                spentUsd: try container.decode(Double.self, forKey: .spentUsd),
                capUsd: try container.decode(Double.self, forKey: .capUsd)
            )
        case "daily_runs":
            self = .dailyRuns(
                runs: try container.decode(Int.self, forKey: .runs),
                cap: try container.decode(Int.self, forKey: .cap)
            )
        default:
            self = .other(reason)
        }
    }

    /// The same wording as `daemon::describe_pause` in the Rust daemon.
    public var text: String {
        switch self {
        case .owner:
            return "you paused it"
        case .pauseFile:
            return "a PAUSE file exists in the state directory"
        case let .dailyBudget(spent, cap):
            return "the daily budget is used up (\(dollars(spent)) of \(dollars(cap)) in the last 24 hours)"
        case let .dailyRuns(runs, cap):
            return "the daily run cap is reached (\(runs) of \(cap) runs in the last 24 hours)"
        case let .other(reason):
            return reason.replacingOccurrences(of: "_", with: " ")
        }
    }
}

func dollars(_ value: Double) -> String {
    String(format: "$%.2f", value)
}

/// The lines the menu shows, worked out from one status report.
public struct MenuSummary: Equatable {
    /// The first line: running, paused, or not running.
    public var headline: String
    /// Cards waiting for the owner's tap.
    public var pending: String
    /// Queued and running events, or nil when there are none.
    public var activity: String?
    /// Runs and spend in the last 24 hours.
    public var usage: String
    /// Each pause reason as a sentence, for the menu to list.
    public var pauseReasons: [String]
    /// True when the owner paused standin, so the menu offers Resume instead of Pause.
    /// Other reasons, such as a used up budget, are not undone by Resume.
    public var ownerPaused: Bool
    /// The pending count for the menu bar title, or nil when it is zero.
    public var badge: Int?

    public init(report: StatusReport) {
        let ownerPaused = report.pauseReasons.contains(.owner)
        self.ownerPaused = ownerPaused
        pauseReasons = report.pauseReasons.map { reason in
            let text = reason.text
            return "Paused: " + text.prefix(1).uppercased() + text.dropFirst() + "."
        }
        if !report.daemonRunning {
            headline = report.configError == nil
                ? "standin is not running"
                : "standin is not running: the config needs attention"
        } else if report.paused {
            headline = "standin is paused"
        } else {
            headline = "standin is running"
        }
        switch report.pendingCards {
        case 0: pending = "No cards waiting for you"
        case 1: pending = "1 card waiting for you"
        default: pending = "\(report.pendingCards) cards waiting for you"
        }
        badge = report.pendingCards > 0 ? report.pendingCards : nil
        if report.queuedEvents == 0 && report.runningEvents == 0 {
            activity = nil
        } else {
            activity = "\(report.runningEvents) in a run, \(report.queuedEvents) queued"
        }
        var usage = "Last 24 hours: \(report.usage24h.runs) runs, \(dollars(report.usage24h.costUsd))"
        if let caps = report.caps {
            usage += " of \(caps.runsPerDay) runs and \(dollars(caps.dailyUsd))"
        }
        self.usage = usage
    }

    /// The summary when the status command itself failed.
    public init(error: String) {
        headline = "Could not read the status"
        pending = error
        activity = nil
        usage = ""
        pauseReasons = []
        ownerPaused = false
        badge = nil
    }
}
