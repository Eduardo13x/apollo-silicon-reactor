import Foundation

public enum BrokerProtocol {
    public static let schemaVersion = 1
    public static let maxRequestBytes = 64 * 1024
    public static let maxReplyBytes = 32 * 1024
    public static let timeoutSeconds = 2

    public static var socketPath: String {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/Apollo/companion-v1.sock").path
    }
}

public enum BrokerError: Error, Sendable, Equatable, LocalizedError {
    case unavailable
    case unsafeSocket
    case permissionDenied
    case timeout
    case oversizedRequest
    case oversizedReply
    case malformedReply
    case incompatibleVersion
    case mismatchedRequest
    case invalidSession
    case disconnected
    case serverRejected(String)

    public var errorDescription: String? {
        switch self {
        case .unavailable: return "El broker local no está conectado. El Command Center permanece disponible sin capturar ni ejecutar acciones."
        case .unsafeSocket: return "La ruta del socket no cumple los permisos privados requeridos."
        case .permissionDenied: return "No fue posible verificar que el broker pertenece a esta cuenta."
        case .timeout: return "La respuesta del broker excedió el límite de dos segundos."
        case .oversizedRequest: return "La petición supera el límite de 64 KiB."
        case .oversizedReply: return "La respuesta supera el límite de 32 KiB."
        case .malformedReply: return "El broker devolvió un mensaje incompleto o no válido."
        case .incompatibleVersion: return "La versión del broker no es compatible con esta app."
        case .mismatchedRequest: return "El identificador de respuesta no corresponde a la petición."
        case .invalidSession: return "El broker no confirmó una sesión válida."
        case .disconnected: return "La conexión con el broker se cerró inesperadamente."
        case .serverRejected(let code):
            if code == "stale-routine-preview" {
                return "El borrador de rutina expiró, cambió su contexto o fue invalidado. Previsualiza nuevamente antes de ensayar."
            }
            return "El broker rechazó la solicitud: \(code)"
        }
    }
}

public struct BrokerCommand: Codable, Sendable, Equatable {
    public let type: String
    public let fields: [String: JSONValue]

    public init(_ type: String, fields: [String: JSONValue] = [:]) {
        self.type = type
        self.fields = fields
    }

    private struct DynamicKey: CodingKey {
        let stringValue: String
        init?(stringValue: String) { self.stringValue = stringValue }
        var intValue: Int? { nil }
        init?(intValue: Int) { return nil }
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: DynamicKey.self)
        guard let key = DynamicKey(stringValue: "type") else { throw BrokerError.malformedReply }
        self.type = try container.decode(String.self, forKey: key)
        var values: [String: JSONValue] = [:]
        for item in container.allKeys where item.stringValue != "type" {
            values[item.stringValue] = try container.decode(JSONValue.self, forKey: item)
        }
        self.fields = values
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: DynamicKey.self)
        try container.encode(type, forKey: DynamicKey(stringValue: "type")!)
        for (name, value) in fields {
            guard name != "type", let key = DynamicKey(stringValue: name) else { continue }
            try container.encode(value, forKey: key)
        }
    }
}

public struct BrokerRequest: Encodable, Sendable {
    public let schema_version: Int
    public let request_id: UInt64
    public let session: UInt64
    public let command: BrokerCommand

    public init(id: UInt64, session: UInt64, command: BrokerCommand) {
        self.schema_version = BrokerProtocol.schemaVersion
        self.request_id = id
        self.session = session
        self.command = command
    }
}

public struct BrokerReply: Decodable, Sendable {
    public let schema_version: Int
    public let request_id: UInt64
    public let ok: Bool
    public let result: JSONValue?
    public let error: JSONValue?
    public let operation_receipt: JSONValue?

    public func verify(requestID: UInt64) throws -> JSONValue {
        guard schema_version == BrokerProtocol.schemaVersion else { throw BrokerError.incompatibleVersion }
        guard request_id == requestID else { throw BrokerError.mismatchedRequest }
        guard ok else {
            // Never show untrusted echoed payloads; only a bounded error code.
            let code = error?.stringValue ?? error?["code"]?.stringValue ?? "rejected"
            throw BrokerError.serverRejected(String(code.prefix(80)))
        }
        guard let result else { throw BrokerError.malformedReply }
        if let operation_receipt, case .object(var fields) = result {
            // Broker receipts are envelope metadata. Preserve the existing result
            // structure while surfacing the actual broker decision in every view.
            fields["operation_receipt"] = operation_receipt
            return .object(fields)
        }
        return result
    }
}

public enum WorkTask: String, CaseIterable, Identifiable, Sendable {
    case plan, research, implement, debug, review, communicate, learn
    public var id: String { rawValue }
}

public enum WorkContext: String, CaseIterable, Identifiable, Sendable {
    case normal, ambiguous, incident, collaborative
    case timeConstrained = "time-constrained"
    public var id: String { rawValue }
}

public enum WorkStrategy: String, CaseIterable, Identifiable, Sendable {
    case explore, outline, prototype, implement, test, consult, delegate, pause
    case gatherEvidence = "gather-evidence"
    public var id: String { rawValue }
}

public enum ExampleOrigin: String, CaseIterable, Identifiable, Sendable {
    case userDemonstration = "user-demonstration"
    case apolloSuggested = "apollo-suggested"
    public var id: String { rawValue }
}

public enum ExampleFeedback: String, CaseIterable, Identifiable, Sendable {
    case helpful, unhelpful, unknown
    public var id: String { rawValue }
}

public struct BehaviorExample: Encodable, Sendable, Equatable {
    public let event_id: UInt64
    public let source_id: String
    public let source_revision: UInt64
    public let source_sequence: UInt64
    public let task: String
    public let context: String
    public let strategy: String
    public let origin: String
    public let feedback: String

    public init(eventID: UInt64, sourceID: String, sourceRevision: UInt64,
                sequence: UInt64, task: WorkTask, context: WorkContext,
                strategy: WorkStrategy, origin: ExampleOrigin, feedback: ExampleFeedback) {
        event_id = eventID
        source_id = sourceID
        source_revision = sourceRevision
        source_sequence = sequence
        self.task = task.rawValue
        self.context = context.rawValue
        self.strategy = strategy.rawValue
        self.origin = origin.rawValue
        self.feedback = feedback.rawValue
    }

    public var json: JSONValue {
        .object([
            "event_id": .unsigned(event_id),
            "source_id": .string(source_id),
            "source_revision": .unsigned(source_revision),
            "source_sequence": .unsigned(source_sequence),
            "task": .string(task),
            "context": .string(context),
            "strategy": .string(strategy),
            "origin": .string(origin),
            "feedback": .string(feedback)
        ])
    }
}

public struct BehaviorCorrection: Sendable, Equatable {
    public let sourceID: String
    public let sourceRevision: UInt64
    public let task: WorkTask
    public let context: WorkContext
    public let strategy: WorkStrategy
    public let kind: String

    public init(sourceID: String, sourceRevision: UInt64, task: WorkTask, context: WorkContext,
                strategy: WorkStrategy, kind: String) {
        self.sourceID = sourceID
        self.sourceRevision = sourceRevision
        self.task = task
        self.context = context
        self.strategy = strategy
        self.kind = kind
    }

    public var json: JSONValue {
        .object([
            "source_id": .string(sourceID), "source_revision": .unsigned(sourceRevision),
            "task": .string(task.rawValue), "context": .string(context.rawValue),
            "strategy": .string(strategy.rawValue), "kind": .string(kind)
        ])
    }

    public var clearFields: [String: JSONValue] {
        [
            "source_id": .string(sourceID), "source_revision": .unsigned(sourceRevision),
            "task": .string(task.rawValue), "context": .string(context.rawValue),
            "strategy": .string(strategy.rawValue)
        ]
    }
}

public enum OutcomeMetric: String, CaseIterable, Identifiable, Sendable {
    case durationMs = "duration-ms"
    case errorCount = "error-count"
    case interruptions
    case qualityPercent = "quality-percent"
    public var id: String { rawValue }
    public var direction: String { self == .qualityPercent ? "higher-is-better" : "lower-is-better" }
}

public enum OutcomeArm: String, CaseIterable, Identifiable, Sendable {
    case manual, advisory
    public var id: String { rawValue }
}

/// Exact version-1 evaluation types in engine/behavior_evaluation.rs.
public struct TrialContract: Sendable {
    public let trialID: UInt64
    public let sourceID: String
    public let sourceRevision: UInt64
    public let task: WorkTask
    public let context: WorkContext
    public let metric: OutcomeMetric
    public let minimumPracticalGain: Double
    public let registeredAtNs: UInt64

    public init(trialID: UInt64, sourceID: String, sourceRevision: UInt64,
                task: WorkTask, context: WorkContext, metric: OutcomeMetric,
                minimumPracticalGain: Double, registeredAtNs: UInt64) {
        self.trialID = trialID
        self.sourceID = sourceID
        self.sourceRevision = sourceRevision
        self.task = task
        self.context = context
        self.metric = metric
        self.minimumPracticalGain = minimumPracticalGain
        self.registeredAtNs = registeredAtNs
    }

    public var json: JSONValue {
        .object([
            "trial_id": .unsigned(trialID), "source_id": .string(sourceID),
            "source_revision": .unsigned(sourceRevision),
            "task": .string(task.rawValue), "context": .string(context.rawValue),
            "metric": .string(metric.rawValue), "direction": .string(metric.direction),
            "minimum_practical_gain": .number(minimumPracticalGain),
            "registered_at_ns": .unsigned(registeredAtNs)
        ])
    }
}

public struct TrialOutcome: Sendable {
    public let outcomeID: UInt64
    public let episodeID: UInt64
    public let trialID: UInt64
    public let sourceID: String
    public let sourceRevision: UInt64
    public let sequence: UInt64
    public let observedAtNs: UInt64
    public let task: WorkTask
    public let context: WorkContext
    public let arm: OutcomeArm
    public let value: Double

    public init(outcomeID: UInt64, episodeID: UInt64, trialID: UInt64,
                sourceID: String, sourceRevision: UInt64, sequence: UInt64,
                observedAtNs: UInt64, task: WorkTask, context: WorkContext,
                arm: OutcomeArm, value: Double) {
        self.outcomeID = outcomeID
        self.episodeID = episodeID
        self.trialID = trialID
        self.sourceID = sourceID
        self.sourceRevision = sourceRevision
        self.sequence = sequence
        self.observedAtNs = observedAtNs
        self.task = task
        self.context = context
        self.arm = arm
        self.value = value
    }

    public var json: JSONValue {
        .object([
            "outcome_id": .unsigned(outcomeID), "episode_id": .unsigned(episodeID),
            "trial_id": .unsigned(trialID), "source_id": .string(sourceID),
            "source_revision": .unsigned(sourceRevision), "sequence": .unsigned(sequence),
            "observed_at_ns": .unsigned(observedAtNs),
            "task": .string(task.rawValue), "context": .string(context.rawValue),
            "arm": .string(arm.rawValue), "origin": .string("user-reported"), "value": .number(value)
        ])
    }
}

public enum Commands {
    public static func simple(_ type: String) -> BrokerCommand { BrokerCommand(type) }
    /// Zero-input, aggregate-only projection; the UI never sends a root request.
    public static func machineEvidence() -> BrokerCommand { BrokerCommand("machine-evidence") }
    public static func task(_ type: String, task: WorkTask, context: WorkContext) -> BrokerCommand {
        BrokerCommand(type, fields: ["task": .string(task.rawValue), "context": .string(context.rawValue)])
    }
    public static func rehearse(task: String, context: String, draftID: UInt64?) -> BrokerCommand {
        var fields: [String: JSONValue] = [
            "task": .string(task), "context": .string(context)
        ]
        if let draftID, draftID > 0 { fields["draft_id"] = .unsigned(draftID) }
        return BrokerCommand("rehearse-routine", fields: fields)
    }
    public static func grant(source: String, revision: UInt64, learn: Bool, recommend: Bool) -> BrokerCommand {
        BrokerCommand("grant-source", fields: [
            "source_id": .string(source), "source_revision": .unsigned(revision),
            "learn": .bool(learn), "recommend": .bool(recommend)
        ])
    }
    /// Development-only local authorization for a closed fictional replay.
    /// The broker must separately enforce an existing Recommend grant at this revision.
    public static func grantSimulation(source: String, revision: UInt64) -> BrokerCommand {
        BrokerCommand("grant-simulation", fields: [
            "source_id": .string(source), "source_revision": .unsigned(revision)
        ])
    }
    public static func revokeSimulation(source: String) -> BrokerCommand {
        BrokerCommand("revoke-simulation", fields: ["source_id": .string(source)])
    }
    /// Query the *current* volatile Learn/Recommend/Simulate grants for this
    /// exact source/revision. No mutation, stored-source lookup or Execute.
    public static func sourceAuthorityStatus(source: String, revision: UInt64) -> BrokerCommand {
        BrokerCommand("source-authority-status", fields: [
            "source_id": .string(source), "source_revision": .unsigned(revision)
        ])
    }
    /// Bounded volatile receipts from this broker instance, never a durable audit log.
    public static func operationAudit() -> BrokerCommand { BrokerCommand("operation-audit") }
    public static func source(_ type: String, source: String) -> BrokerCommand {
        BrokerCommand(type, fields: ["source_id": .string(source)])
    }
    public static func demonstrate(_ example: BehaviorExample) -> BrokerCommand {
        BrokerCommand("demonstrate", fields: ["example": example.json])
    }
    public static func correct(_ correction: BehaviorCorrection, clear: Bool = false) -> BrokerCommand {
        clear
            ? BrokerCommand("clear-correction", fields: correction.clearFields)
            : BrokerCommand("correct", fields: ["correction": correction.json])
    }
    public static func registerTrial(_ contract: TrialContract) -> BrokerCommand {
        BrokerCommand("register-trial", fields: ["contract": contract.json])
    }
    public static func recordOutcome(_ outcome: TrialOutcome) -> BrokerCommand {
        BrokerCommand("record-outcome", fields: ["outcome": outcome.json])
    }
    public static func registerTrial(_ contract: JSONValue) -> BrokerCommand {
        BrokerCommand("register-trial", fields: ["contract": contract])
    }
    public static func recordOutcome(_ outcome: JSONValue) -> BrokerCommand {
        BrokerCommand("record-outcome", fields: ["outcome": outcome])
    }
    public static func evaluateTrial(_ id: UInt64) -> BrokerCommand {
        BrokerCommand("evaluate-outcome", fields: ["trial_id": .unsigned(id)])
    }
    /// Explicit user action, broker stamps BEGIN and freezes arm/cohort.
    /// An attempt receipt is not an independently authenticated TaskId.
    public static func startProspectiveTask(trialID: UInt64, sourceID: String, sourceRevision: UInt64) -> BrokerCommand {
        BrokerCommand("start-prospective-task", fields: [
            "trial_id": .unsigned(trialID), "source_id": .string(sourceID),
            "source_revision": .unsigned(sourceRevision)
        ])
    }
    /// Explicit read-back of a broker-owned Open receipt after an ambiguous IPC
    /// commit. Does not START, modify grants or create a new trial slot.
    public static func recoverProspectiveTask(trialID: UInt64, sourceID: String, sourceRevision: UInt64) -> BrokerCommand {
        BrokerCommand("recover-prospective-task", fields: [
            "trial_id": .unsigned(trialID), "source_id": .string(sourceID),
            "source_revision": .unsigned(sourceRevision)
        ])
    }
    /// nil is censored, not a measured zero; no user-supplied clock or arm.
    public static func finishProspectiveTask(attemptID: UInt64, trialID: UInt64, issuedAtNs: UInt64,
                                             sourceID: String, sourceRevision: UInt64,
                                             reportedValue: Double?) -> BrokerCommand {
        BrokerCommand("finish-prospective-task", fields: [
            "attempt_id": .unsigned(attemptID), "trial_id": .unsigned(trialID),
            "issued_at_ns": .unsigned(issuedAtNs), "source_id": .string(sourceID),
            "source_revision": .unsigned(sourceRevision),
            "reported_value": reportedValue.map { .number($0) } ?? .null
        ])
    }
    public static func evaluateProspectiveTask(trialID: UInt64) -> BrokerCommand {
        BrokerCommand("evaluate-prospective-task", fields: ["trial_id": .unsigned(trialID)])
    }
}
