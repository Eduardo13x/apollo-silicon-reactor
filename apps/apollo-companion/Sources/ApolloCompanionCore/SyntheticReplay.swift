import Foundation

/// Closed fictional fixtures. None contains application, process, file or
/// hardware state and none can grant authority to act on the user's device.
public enum SyntheticFixture: String, CaseIterable, Identifiable, Codable, Sendable {
    case nominal
    case missingEvidence = "missing-evidence"
    case blockedPrerequisite = "blocked-prerequisite"
    case forcedStepFailure = "forced-step-failure"

    public var id: String { rawValue }
    public var displayName: String {
        switch self {
        case .nominal: return "Nominal (hipotético)"
        case .missingEvidence: return "Evidencia sintética faltante"
        case .blockedPrerequisite: return "Prerrequisito sintético bloqueado"
        case .forcedStepFailure: return "Fallo sintético del primer paso"
        }
    }
}

public struct SyntheticReplayOptions: Equatable, Sendable {
    public let fixture: SyntheticFixture
    public let budgetSteps: UInt8
    public let cancelBeforeStep: UInt8?

    public init?(fixture: SyntheticFixture, budgetSteps: Int, cancelBeforeStep: Int?) {
        guard (1...8).contains(budgetSteps),
              cancelBeforeStep.map({ (1...8).contains($0) }) ?? true
        else { return nil }
        self.fixture = fixture
        self.budgetSteps = UInt8(budgetSteps)
        self.cancelBeforeStep = cancelBeforeStep.map(UInt8.init)
    }
}

public extension RoutineSession {
    /// New command demands an explicit valid preview. Unlike legacy structural
    /// rehearsal there is NEVER an implicit/no-ID fallback.
    func syntheticReplayCommand(
        scope: RoutineScope,
        options: SyntheticReplayOptions,
        now: UInt64 = DispatchTime.now().uptimeNanoseconds
    ) -> BrokerCommand? {
        guard selectedScope == scope,
              let binding, binding.isCurrent(scope: scope, now: now) else { return nil }
        var fields: [String: JSONValue] = [
            "draft_id": .unsigned(binding.draftID),
            "task": .string(scope.task),
            "context": .string(scope.context),
            "fixture": .string(options.fixture.rawValue),
            "budget_steps": .unsigned(UInt64(options.budgetSteps))
        ]
        if let cancellation = options.cancelBeforeStep {
            fields["cancel_before_step"] = .unsigned(UInt64(cancellation))
        }
        return BrokerCommand("replay-synthetic-routine", fields: fields)
    }
}
