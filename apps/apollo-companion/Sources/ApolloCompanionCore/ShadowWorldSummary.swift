import Foundation

/// A closed, fictional state projection. Parsing validates transitions rather
/// than treating a daemon/broker-supplied JSON object as observed progress.
/// No part of this type invokes macOS, acts on applications or grants authority.
public struct ShadowWorldSummary: Sendable {
    private struct State: Equatable, Sendable {
        let revision: UInt64
        let imitationChecks: UInt64
        let hypotheses: UInt64
        let evidenceAvailable: Bool
        let prerequisiteReady: Bool

        init?(_ value: JSONValue?) {
            guard let object = value?.objectValue,
                  Set(object.keys) == [
                      "revision", "hypothetical_imitation_checks", "hypothetical_hypotheses",
                      "evidence_available", "prerequisite_ready"
                  ],
                  let revision = object["revision"]?.uintValue, revision <= 8,
                  let imitation = object["hypothetical_imitation_checks"]?.uintValue, imitation <= 8,
                  let hypotheses = object["hypothetical_hypotheses"]?.uintValue, hypotheses <= 8,
                  let evidence = object["evidence_available"]?.boolValue,
                  let prerequisite = object["prerequisite_ready"]?.boolValue
            else { return nil }
            self.revision = revision
            imitationChecks = imitation
            self.hypotheses = hypotheses
            evidenceAvailable = evidence
            prerequisiteReady = prerequisite
        }

        func describe() -> String {
            "revisión \(revision), comprobaciones ficticias \(imitationChecks), "
                + "hipótesis ficticias \(hypotheses), evidencia del escenario "
                + (evidenceAvailable ? "disponible" : "ausente")
                + ", prerrequisito ficticio " + (prerequisiteReady ? "listo" : "bloqueado")
        }

        func applying(_ kind: String) -> State? {
            guard revision < 8 else { return nil }
            switch kind {
            case "imitation":
                return State(revision: revision + 1, imitationChecks: imitationChecks + 1,
                             hypotheses: hypotheses, evidenceAvailable: evidenceAvailable,
                             prerequisiteReady: prerequisiteReady)
            case "alternative-hypothesis":
                return State(revision: revision + 1, imitationChecks: imitationChecks,
                             hypotheses: hypotheses + 1, evidenceAvailable: evidenceAvailable,
                             prerequisiteReady: prerequisiteReady)
            default: return nil
            }
        }

        private init(revision: UInt64, imitationChecks: UInt64, hypotheses: UInt64,
                     evidenceAvailable: Bool, prerequisiteReady: Bool) {
            self.revision = revision
            self.imitationChecks = imitationChecks
            self.hypotheses = hypotheses
            self.evidenceAvailable = evidenceAvailable
            self.prerequisiteReady = prerequisiteReady
        }
    }

    private struct Transition: Sendable {
        let index: UInt64
        let label: String
        let before: State
        let after: State
        let applied: Bool
    }

    private let initial: State
    private let finalState: State
    private let applied: UInt64
    private let transitions: [Transition]

    /// The previous broker omits the state entirely. Partial metadata, however,
    /// is a malformed response and must not be displayed as established progress.
    public static func hasMetadata(_ result: JSONValue) -> Bool {
        result["shadow_world"] != nil ||
            (result["synthetic_step_receipts"]?.arrayValue?.contains {
                $0["shadow_before"] != nil || $0["shadow_after"] != nil
                    || $0["shadow_transition"] != nil
            } ?? false)
    }

    public init?(_ result: JSONValue) {
        guard result["kind"]?.stringValue == "synthetic-routine-replay",
              result["mode"]?.stringValue == "synthetic-fixture-only",
              result["environment_simulated"]?.boolValue == false,
              result["execution_enabled"]?.boolValue == false,
              result["real_action_receipt"]?.boolValue == false,
              result["gold_evidence"]?.boolValue == false,
              result["causal_proof"]?.boolValue == false,
              result["observed_outcome"] == .null,
              result["utility_estimate"] == .null,
              result["action_authority"]?.boolValue != true,
              result["live_machine_data_used"]?.boolValue != true,
              let fixture = result["fixture"]?.stringValue,
              ["nominal", "missing-evidence", "blocked-prerequisite", "forced-step-failure"].contains(fixture),
              let world = result["shadow_world"]?.objectValue,
              world["kind"]?.stringValue == "closed-memory-only",
              world["origin"]?.stringValue == "fictional-preset",
              world["real_environment_observed"]?.boolValue == false,
              world["user_outcome_observed"]?.boolValue == false,
              world["external_effects"]?.boolValue == false,
              let initial = State(world["initial"]),
              let finalState = State(world["final_state"]),
              let applied = world["transitions_applied"]?.uintValue, applied <= 8,
              let receipts = result["synthetic_step_receipts"]?.arrayValue,
              receipts.count <= 8,
              let considered = result["steps_considered"]?.uintValue, considered <= 8,
              let status = result["status"]?.stringValue,
              ["shadow-completed", "shadow-rejected", "shadow-cancelled",
               "shadow-budget-exceeded", "insufficient-evidence"].contains(status),
              initial.revision == 0 && initial.imitationChecks == 0 && initial.hypotheses == 0,
              initial.evidenceAvailable == (fixture != "missing-evidence"),
              initial.prerequisiteReady == (fixture != "blocked-prerequisite")
        else { return nil }

        var current = initial
        var transitions: [Transition] = []
        var appliedCount: UInt64 = 0
        var consideredCount: UInt64 = 0
        var terminal: String?
        for (offset, receipt) in receipts.enumerated() {
            guard terminal == nil,
                  receipt["index"]?.uintValue == UInt64(offset + 1),
                  receipt["synthetic"]?.boolValue == true,
                  let kind = receipt["kind"]?.stringValue,
                  ["imitation", "alternative-hypothesis"].contains(kind),
                  let stepStatus = receipt["status"]?.stringValue,
                  let transition = receipt["shadow_transition"]?.stringValue,
                  let before = State(receipt["shadow_before"]),
                  let after = State(receipt["shadow_after"]),
                  before == current
            else { return nil }

            let shouldApply = stepStatus == "would-consider"
            let expectedTransition = shouldApply
                ? (kind == "imitation" ? "considered-imitation" : "considered-alternative")
                : "no-change"
            guard transition == expectedTransition else { return nil }
            if shouldApply {
                guard let advanced = before.applying(kind), advanced == after else { return nil }
                appliedCount += 1
            } else {
                guard ["blocked", "failed", "cancelled", "budget-exceeded"].contains(stepStatus),
                      before == after else { return nil }
                terminal = stepStatus
            }
            if stepStatus != "cancelled" && stepStatus != "budget-exceeded" {
                consideredCount += 1
            }
            transitions.append(Transition(
                index: UInt64(offset + 1),
                label: transition,
                before: before, after: after, applied: shouldApply
            ))
            current = after
        }
        guard finalState == current, applied == appliedCount, considered == consideredCount
        else { return nil }
        switch status {
        case "shadow-completed": guard terminal == nil, !receipts.isEmpty else { return nil }
        case "shadow-rejected": guard terminal == "blocked" || terminal == "failed" else { return nil }
        case "shadow-cancelled": guard terminal == "cancelled" else { return nil }
        case "shadow-budget-exceeded": guard terminal == "budget-exceeded" else { return nil }
        case "insufficient-evidence": guard receipts.isEmpty, applied == 0 else { return nil }
        default: return nil
        }

        self.initial = initial
        self.finalState = finalState
        self.applied = applied
        self.transitions = transitions
    }

    public var lines: [String] {
        var lines = [
            "MUNDO FICTICIO CERRADO EN MEMORIA: origen fictional-preset; no es un estado observado de macOS ni de otras aplicaciones.",
            "Estado virtual inicial: \(initial.describe())."
        ]
        for transition in transitions {
            lines.append(
                "Paso \(transition.index), transición hipotética \(transition.label): "
                    + "\(transition.before.describe()) → \(transition.after.describe()). "
                    + (transition.applied ? "Solo cambió el contador virtual." : "Sin cambio de estado virtual.")
            )
        }
        lines.append("Estado virtual final: \(finalState.describe()).")
        lines.append("Transiciones ficticias aplicadas: \(applied); NO son acciones ni efectos externos.")
        lines.append("No se observó el entorno real ni un resultado del usuario; no hay beneficio medido, prueba causal ni recibos de ejecución.")
        return lines
    }
}
