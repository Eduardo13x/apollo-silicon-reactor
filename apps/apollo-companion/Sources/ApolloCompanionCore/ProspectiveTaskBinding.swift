import Foundation

/// Ephemeral, typed UI binding to ONE broker-issued voluntary attempt.
/// This is neither an authenticated independent TaskId nor an authority
/// grant. Every finish/cancel must still be authorized by the live broker.
public struct ProspectiveTaskBinding: Sendable, Equatable {
    public let attemptID: UInt64
    public let trialID: UInt64
    public let sourceID: String
    public let sourceRevision: UInt64
    public let issuedAtNs: UInt64
    public let arm: String
    public let cohort: String
    public let metric: OutcomeMetric
    public let task: WorkTask
    public let context: WorkContext

    public init?(_ result: JSONValue) {
        guard let kind = result["kind"]?.stringValue,
              ["prospective-task-started", "prospective-task-recovered"].contains(kind),
              (kind != "prospective-task-recovered"
                || result["recovery"]?.stringValue == "read-only-original-broker-receipt"),
              result["persistent"]?.boolValue == true,
              result["original_clock"]?.stringValue == "broker-monotonic",
              result["identity"]?.stringValue == "user-initiated-receipt-not-independent-task",
              result["no_action_effect_verified"]?.boolValue == false,
              result["action_authorized"]?.boolValue == false,
              let metricName = result["metric"]?.stringValue,
              let metric = OutcomeMetric(rawValue: metricName),
              let taskName = result["task"]?.stringValue,
              let task = WorkTask(rawValue: taskName),
              let contextName = result["context"]?.stringValue,
              let context = WorkContext(rawValue: contextName),
              let attempt = result["attempt"],
              let attemptID = attempt["attempt_id"]?.uintValue, attemptID > 0,
              let trialID = attempt["trial_id"]?.uintValue, trialID > 0,
              let sourceID = attempt["source_id"]?.stringValue,
              !sourceID.isEmpty, sourceID.utf8.count <= 64,
              let sourceRevision = attempt["source_revision"]?.uintValue, sourceRevision > 0,
              let issuedAtNs = attempt["issued_at_ns"]?.uintValue, issuedAtNs > 0,
              let arm = attempt["arm"]?.stringValue, ["manual", "advisory"].contains(arm),
              let cohort = attempt["cohort"]?.stringValue, ["exploratory", "heldout"].contains(cohort),
              attempt["terminal"]?.stringValue == "open",
              attempt["terminal_at_ns"] == .null,
              attempt["reported_value"] == .null
        else { return nil }
        self.attemptID = attemptID
        self.trialID = trialID
        self.sourceID = sourceID
        self.sourceRevision = sourceRevision
        self.issuedAtNs = issuedAtNs
        self.arm = arm
        self.cohort = cohort
        self.metric = metric
        self.task = task
        self.context = context
    }

    public func matches(trialID: UInt64, sourceID: String, sourceRevision: UInt64) -> Bool {
        self.trialID == trialID && self.sourceID == sourceID && self.sourceRevision == sourceRevision
    }

    /// Distinguish registered human workflow scope from a mutable view-picker.
    /// Neither field asserts independently attested real-world task identity.
    public func matches(task: WorkTask, context: WorkContext) -> Bool {
        self.task == task && self.context == context
    }

    public func terminalCommand(value: Double?) -> BrokerCommand? {
        if let value, (!value.isFinite || value < 0) { return nil }
        return Commands.finishProspectiveTask(
            attemptID: attemptID, trialID: trialID, issuedAtNs: issuedAtNs, sourceID: sourceID,
            sourceRevision: sourceRevision, reportedValue: value)
    }

    public func validatesTerminal(_ result: JSONValue, submittedValue: JSONValue) -> Bool {
        guard result["kind"]?.stringValue == "prospective-task-terminal",
              result["persistent"]?.boolValue == true,
              result["measurement_source"]?.stringValue == "explicit-user-report",
              result["independent_task_verified"]?.boolValue == false,
              result["no_action_effect_verified"]?.boolValue == false,
              result["action_authorized"]?.boolValue == false,
              let attempt = result["attempt"],
              attempt["attempt_id"]?.uintValue == attemptID,
              attempt["trial_id"]?.uintValue == trialID,
              attempt["source_id"]?.stringValue == sourceID,
              attempt["source_revision"]?.uintValue == sourceRevision,
              attempt["issued_at_ns"]?.uintValue == issuedAtNs,
              attempt["arm"]?.stringValue == arm,
              attempt["cohort"]?.stringValue == cohort,
              let endedAt = attempt["terminal_at_ns"]?.uintValue, endedAt > issuedAtNs,
              let terminal = attempt["terminal"]?.stringValue,
              ["completed", "censored"].contains(terminal)
        else { return false }
        if submittedValue == .null {
            // A user-requested CENSOR must never display a positive completion.
            return terminal == "censored" && attempt["reported_value"] == .null
        }
        guard case .number(let submitted) = submittedValue,
              submitted.isFinite, submitted >= 0 else { return false }
        if terminal == "censored" {
            // The broker can censor an already-expired (>24h) attempt even if
            // the user supplied a value. A timely silent downgrade is invalid.
            return attempt["reported_value"] == .null
                && endedAt - issuedAtNs > 24 * 60 * 60 * 1_000_000_000
        }
        let returned: Double
        switch attempt["reported_value"] {
        case .number(let value): returned = value
        case .unsigned(let value): returned = Double(value)
        case .integer(let value): returned = Double(value)
        default: return false
        }
        return terminal == "completed" && returned.isFinite && returned == submitted
    }
}

/// Only accepts broker-side descriptive comparisons. Never renders a forged
/// positive causal claim or completed heldout on an incomplete/censored arm.
public struct ProspectiveTaskEvaluation: Sendable, Equatable {
    public let trialID: UInt64
    public let sourceID: String
    public let sourceRevision: UInt64
    public let task: WorkTask
    public let context: WorkContext
    public let metric: OutcomeMetric
    public let attempts: UInt64
    public let censored: UInt64
    public let awaitingTerminal: UInt64
    public let heldoutGainPresent: Bool

    public init?(_ result: JSONValue) {
        guard result["kind"]?.stringValue == "prospective-task-evaluation",
              result["causal_proof"]?.boolValue == false,
              result["system_core_authority"]?.boolValue == false,
              result["source"]?.stringValue == "broker-anchored-user-reported-task-attempts",
              let sourceID = result["source_id"]?.stringValue,
              !sourceID.isEmpty, sourceID.utf8.count <= 64,
              let sourceRevision = result["source_revision"]?.uintValue, sourceRevision > 0,
              let taskName = result["task"]?.stringValue,
              let task = WorkTask(rawValue: taskName),
              let contextName = result["context"]?.stringValue,
              let context = WorkContext(rawValue: contextName),
              let metricName = result["metric"]?.stringValue,
              let metric = OutcomeMetric(rawValue: metricName),
              let evaluation = result["evaluation"],
              evaluation["independently_verified_tasks"]?.boolValue == false,
              evaluation["causal_verified"]?.boolValue == false,
              evaluation["net_benefit_verified"]?.boolValue == false,
              evaluation["action_authorized"]?.boolValue == false,
              evaluation["promoted_to_core"]?.boolValue == false,
              evaluation["arm_frozen_before_outcome"]?.boolValue == true,
              evaluation["cohort_frozen_before_outcome"]?.boolValue == true,
              evaluation["broker_clock_boundaries"]?.boolValue == true,
              let trialID = evaluation["trial_id"]?.uintValue, trialID > 0,
              let attempts = evaluation["attempts"]?.uintValue, attempts <= 16,
              let censored = evaluation["censored"]?.uintValue, censored <= attempts,
              let awaiting = evaluation["awaiting_terminal"]?.uintValue, awaiting <= attempts - censored,
              let verdict = evaluation["verdict"]?.stringValue,
              ["insufficient-evidence", "descriptive-practical-gain", "potential-harm", "inconclusive"].contains(verdict)
        else { return nil }
        let keys = ["exploratory_manual", "exploratory_advisory", "heldout_manual", "heldout_advisory"]
        var counts: [UInt64] = []
        for key in keys {
            guard let count = evaluation[key]?["count"]?.uintValue, count <= 4 else { return nil }
            counts.append(count)
        }
        guard counts.reduce(0, +) <= attempts,
              counts.reduce(0, +) + censored + awaiting <= attempts else { return nil }
        let hasGain = evaluation["heldout_gain"] != nil && evaluation["heldout_gain"] != .null
        if hasGain {
            let numericGain: Double?
            switch evaluation["heldout_gain"] {
            case .number(let value): numericGain = value
            case .unsigned(let value): numericGain = Double(value)
            case .integer(let value): numericGain = Double(value)
            default: numericGain = nil
            }
            guard attempts == 16, censored == 0, awaiting == 0,
                  counts.allSatisfy({ $0 == 4 }),
                  numericGain?.isFinite == true,
                  verdict != "insufficient-evidence"
            else { return nil }
        } else if verdict != "insufficient-evidence" { return nil }
        self.trialID = trialID
        self.sourceID = sourceID
        self.sourceRevision = sourceRevision
        self.task = task
        self.context = context
        self.metric = metric
        self.attempts = attempts
        self.censored = censored
        self.awaitingTerminal = awaiting
        self.heldoutGainPresent = hasGain
    }

    public func matches(trialID: UInt64, sourceID: String, sourceRevision: UInt64,
                        task: WorkTask, context: WorkContext) -> Bool {
        self.trialID == trialID && self.sourceID == sourceID
            && self.sourceRevision == sourceRevision
            && self.task == task && self.context == context
    }
}
