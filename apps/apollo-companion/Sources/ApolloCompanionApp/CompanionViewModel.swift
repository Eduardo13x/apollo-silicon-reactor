import Foundation
import SwiftUI
import ApolloCompanionCore

enum ResultSlot: String {
    case health, system, coverage, evidence, permissions, demonstration, advice, correction, goal
    case routine, rehearsal, syntheticReplay, trial, outcome, evaluation, forget, simulationPermission, operationAudit, authorityStatus
    case prospectiveStart, prospectiveRecovery, prospectiveTerminal, prospectiveEvaluation
}

private struct ProspectiveSelection: Equatable {
    let trialID: UInt64
    let sourceID: String
    let sourceRevision: UInt64
    let task: WorkTask
    let context: WorkContext
}

struct SourceAuthorityScope: Equatable {
    let source: String
    let revision: UInt64
}

@MainActor
final class CompanionViewModel: ObservableObject {
    @Published private(set) var busy = false
    @Published private(set) var lastError: String?
    @Published private(set) var connected = false
    @Published private(set) var results: [ResultSlot: JSONValue] = [:]
    @Published private(set) var recentOperation: String = "Sin solicitudes"
    @Published private(set) var routineSession = RoutineSession()
    @Published private(set) var authorityScope: SourceAuthorityScope?
    @Published private(set) var prospectiveAttempt: ProspectiveTaskBinding?

    private let client = CompanionClient()
    private var responseGeneration = ResponseGeneration()
    private var prospectiveSelection: ProspectiveSelection?
    private var pendingProspectiveTerminal: ProspectiveTaskBinding?

    /// A session retirement can remove every volatile grant and every draft
    /// without terminating the broker process. Cached user-specific results
    /// must never become current again merely because a health request works.
    private func discardScopedResults(includeHealth: Bool = true) {
        routineSession.invalidate()
        authorityScope = nil
        prospectiveAttempt = nil
        pendingProspectiveTerminal = nil
        prospectiveSelection = nil
        for slot in [ResultSlot.health, .permissions, .simulationPermission,
                     .operationAudit, .authorityStatus, .demonstration, .advice, .correction, .goal,
                     .routine, .rehearsal, .syntheticReplay, .trial, .outcome,
                     .evaluation, .prospectiveStart, .prospectiveRecovery, .prospectiveTerminal,
                     .prospectiveEvaluation, .forget] {
            if !includeHealth && slot == .health { continue }
            results[slot] = nil
        }
    }

    func result(_ slot: ResultSlot) -> JSONValue? { results[slot] }

    func consoleSessionChanged() {
        // NSWorkspace lifecycle notifications are only a cue to discard UI
        // state. They are not proof of lock, unlock or user presence.
        responseGeneration.invalidate()
        connected = false
        discardScopedResults()
        lastError = "La sesión de consola cambió o se reactivó; consulta nuevamente el broker y solicita permisos nuevos si hace falta."
    }

    /// Navigation is not a renewed broker grant. Leaving a scope invalidates
    /// ephemeral attempt bindings and drops responses still in flight; the
    /// person can explicitly recover a still-Open attempt on return.
    func screenChanged() {
        responseGeneration.invalidate()
        discardScopedResults(includeHealth: false)
        lastError = nil
    }

    func selectRoutineScope(task: WorkTask, context: WorkContext) {
        let scope = RoutineScope(task: task.rawValue, context: context.rawValue)
        if routineSession.select(scope) {
            prospectiveSelection = nil
            prospectiveAttempt = nil
            pendingProspectiveTerminal = nil
            for slot in [ResultSlot.prospectiveStart, .prospectiveRecovery, .prospectiveTerminal, .prospectiveEvaluation] {
                results[slot] = nil
            }
            responseGeneration.invalidate()
            authorityScope = nil
            results[.authorityStatus] = nil
            results[.routine] = nil
            results[.rehearsal] = nil
            results[.syntheticReplay] = nil
            results[.advice] = nil
            results[.goal] = nil
            results[.evaluation] = nil
        }
    }

    func sourceSelectionChanged() {
        // Editing a source selector does not grant or revoke broker authority.
        // It does make previously shown source-specific receipts and derived
        // previews potentially misleading under the new selection.
        responseGeneration.invalidate()
        routineSession.invalidate()
        authorityScope = nil
        prospectiveSelection = nil
        prospectiveAttempt = nil
        pendingProspectiveTerminal = nil
        for slot in [ResultSlot.permissions, .simulationPermission, .authorityStatus, .advice, .goal,
                     .routine, .rehearsal, .syntheticReplay, .evaluation,
                     .demonstration, .correction, .trial, .outcome,
                     .prospectiveStart, .prospectiveRecovery, .prospectiveTerminal, .prospectiveEvaluation, .forget] {
            results[slot] = nil
        }
    }

    var activeDraftID: UInt64? {
        guard let binding = routineSession.binding,
              binding.isCurrent(scope: routineSession.selectedScope ?? binding.scope,
                                now: DispatchTime.now().uptimeNanoseconds)
        else { return nil }
        return binding.draftID
    }

    func querySourceAuthority(source: String, revision: UInt64) async {
        await send(Commands.sourceAuthorityStatus(source: source, revision: revision), to: .authorityStatus)
    }

    func selectProspectiveScope(trialID: UInt64, source: String, revision: UInt64,
                                task: WorkTask, context: WorkContext) {
        let selection = ProspectiveSelection(trialID: trialID, sourceID: source,
                                              sourceRevision: revision, task: task, context: context)
        guard prospectiveSelection != selection else { return }
        responseGeneration.invalidate()
        prospectiveSelection = selection
        prospectiveAttempt = nil
        pendingProspectiveTerminal = nil
        for slot in [ResultSlot.prospectiveStart, .prospectiveRecovery, .prospectiveTerminal, .prospectiveEvaluation] {
            results[slot] = nil
        }
    }

    func startProspectiveTask(trialID: UInt64, source: String, revision: UInt64,
                              task: WorkTask, context: WorkContext) async {
        guard !busy, prospectiveAttempt == nil, !source.isEmpty, source.utf8.count <= 64,
              trialID > 0, revision > 0 else { return }
        selectProspectiveScope(trialID: trialID, source: source, revision: revision,
                               task: task, context: context)
        await send(Commands.startProspectiveTask(trialID: trialID, sourceID: source,
                                                 sourceRevision: revision), to: .prospectiveStart)
    }

    /// An ambiguous START timeout may have committed. Only explicit broker
    /// read-back of the current Open attempt may rebind the client; no retry.
    func recoverProspectiveTask(trialID: UInt64, source: String, revision: UInt64,
                                task: WorkTask, context: WorkContext) async {
        guard !busy, prospectiveAttempt == nil, trialID > 0, revision > 0,
              !source.isEmpty, source.utf8.count <= 64 else { return }
        selectProspectiveScope(trialID: trialID, source: source, revision: revision,
                               task: task, context: context)
        await send(Commands.recoverProspectiveTask(trialID: trialID, sourceID: source,
                                                  sourceRevision: revision), to: .prospectiveRecovery)
    }

    func finishProspectiveTask(value: Double?) async {
        guard !busy, let binding = prospectiveAttempt,
              let scope = prospectiveSelection,
              binding.matches(trialID: scope.trialID, sourceID: scope.sourceID,
                              sourceRevision: scope.sourceRevision),
              binding.matches(task: scope.task, context: scope.context),
              let command = binding.terminalCommand(value: value) else { return }
        // Even a timeout may have durably completed this attempt. Discard
        // local Finish authority *before* submitting; no automatic retry.
        prospectiveAttempt = nil
        pendingProspectiveTerminal = binding
        await send(command, to: .prospectiveTerminal)
    }

    func previewRoutine(task: WorkTask, context: WorkContext) async {
        selectRoutineScope(task: task, context: context)
        await send(Commands.task("preview-routine", task: task, context: context), to: .routine)
    }

    func rehearseRoutine(task: WorkTask, context: WorkContext) async {
        selectRoutineScope(task: task, context: context)
        let scope = RoutineScope(task: task.rawValue, context: context.rawValue)
        await send(routineSession.rehearsalCommand(scope: scope), to: .rehearsal)
    }

    func replaySynthetic(
        task: WorkTask, context: WorkContext, fixture: SyntheticFixture,
        budgetSteps: Int, cancelBeforeStep: Int?
    ) async {
        selectRoutineScope(task: task, context: context)
        let scope = RoutineScope(task: task.rawValue, context: context.rawValue)
        guard let options = SyntheticReplayOptions(
                  fixture: fixture, budgetSteps: budgetSteps, cancelBeforeStep: cancelBeforeStep
              ),
              let command = routineSession.syntheticReplayCommand(scope: scope, options: options)
        else {
            lastError = "Previsualiza una rutina vigente antes de reproducir el escenario ficticio. No se envió ninguna petición."
            return
        }
        await send(command, to: .syntheticReplay)
    }

    func send(_ command: BrokerCommand, to slot: ResultSlot) async {
        guard !busy else { return }
        let mutation = ["grant-source", "revoke-source", "grant-simulation", "revoke-simulation",
                        "demonstrate", "correct", "clear-correction", "forget-source", "forget-all",
                        "register-trial", "record-outcome", "start-prospective-task", "finish-prospective-task"]
        if mutation.contains(command.type) {
            responseGeneration.invalidate()
            authorityScope = nil
            results[.authorityStatus] = nil
            // A timed-out mutation may already have committed in the broker;
            // invalidate locally at submission, not only on success.
            routineSession.invalidate()
            results[.routine] = nil
            results[.rehearsal] = nil
            results[.syntheticReplay] = nil
            results[.advice] = nil
            results[.goal] = nil
            results[.evaluation] = nil
            results[.prospectiveEvaluation] = nil
            results[.permissions] = nil
            results[.simulationPermission] = nil
            results[.operationAudit] = nil
            // Historical consent-scoped receipts must not remain visible as
            // if a new grant or revoked scope had authorized their display.
            if ["grant-source", "revoke-source", "forget-source", "forget-all",
                "correct", "clear-correction"].contains(command.type) {
                prospectiveAttempt = nil
                pendingProspectiveTerminal = nil
                prospectiveSelection = nil
                for stale in [ResultSlot.trial, .outcome, .demonstration, .correction,
                              .prospectiveStart, .prospectiveRecovery, .prospectiveTerminal, .prospectiveEvaluation] {
                    results[stale] = nil
                }
            }
            if command.type == "start-prospective-task" {
                results[.prospectiveStart] = nil
                results[.prospectiveRecovery] = nil
                results[.prospectiveTerminal] = nil
            }
            if command.type == "finish-prospective-task" {
                results[.prospectiveStart] = nil
                results[.prospectiveTerminal] = nil
            }
        }
        if ["grant-simulation", "revoke-simulation", "operation-audit",
            "source-authority-status", "recover-prospective-task"].contains(command.type) {
            // Never present an earlier success receipt as confirmation of this request.
            results[slot] = nil
            if command.type == "source-authority-status" { authorityScope = nil }
        }
        busy = true
        lastError = nil
        recentOperation = command.type
        let submittedGeneration = responseGeneration.value
        defer { busy = false }
        do {
            let result = try await client.call(command)
            // A source/revision/task edit while Unix IPC was pending invalidates
            // the submission. Do not redraw an old grant, advice or draft.
            guard responseGeneration.accepts(submittedGeneration) else { return }
            if command.type == "start-prospective-task" || command.type == "recover-prospective-task" {
                guard let selection = prospectiveSelection,
                      result["kind"]?.stringValue == (command.type == "start-prospective-task"
                        ? "prospective-task-started" : "prospective-task-recovered"),
                      command.fields["trial_id"]?.uintValue == selection.trialID,
                      command.fields["source_id"]?.stringValue == selection.sourceID,
                      command.fields["source_revision"]?.uintValue == selection.sourceRevision,
                      let binding = ProspectiveTaskBinding(result),
                      binding.matches(trialID: selection.trialID, sourceID: selection.sourceID,
                                      sourceRevision: selection.sourceRevision),
                      binding.matches(task: selection.task, context: selection.context)
                else { throw BrokerError.malformedReply }
                prospectiveAttempt = binding
            }
            if command.type == "finish-prospective-task" {
                guard let original = pendingProspectiveTerminal,
                      let submittedValue = command.fields["reported_value"],
                      original.validatesTerminal(result, submittedValue: submittedValue),
                      command.fields["attempt_id"]?.uintValue == original.attemptID,
                      command.fields["trial_id"]?.uintValue == original.trialID,
                      command.fields["issued_at_ns"]?.uintValue == original.issuedAtNs,
                      command.fields["source_id"]?.stringValue == original.sourceID,
                      command.fields["source_revision"]?.uintValue == original.sourceRevision
                else { throw BrokerError.malformedReply }
                pendingProspectiveTerminal = nil
            }
            if command.type == "evaluate-prospective-task" {
                guard let evaluation = ProspectiveTaskEvaluation(result),
                      evaluation.trialID == command.fields["trial_id"]?.uintValue,
                      let selection = prospectiveSelection,
                      evaluation.matches(trialID: selection.trialID, sourceID: selection.sourceID,
                                         sourceRevision: selection.sourceRevision,
                                         task: selection.task, context: selection.context)
                else { throw BrokerError.malformedReply }
            }
            if command.type == "source-authority-status" {
                guard SourceAuthoritySnapshot(result) != nil,
                    let source = command.fields["source_id"]?.stringValue,
                    !source.isEmpty,
                    let revision = command.fields["source_revision"]?.uintValue, revision > 0
                else { throw BrokerError.malformedReply }
                // The response intentionally contains no source ID. Retain only
                // this local request scope, subject to the selection generation.
                authorityScope = SourceAuthorityScope(source: source, revision: revision)
            }
            if ["health", "system-status", "machine-coverage", "machine-evidence",
                "operation-audit", "source-authority-status"].contains(command.type) {
                // A new HELLO on the same broker is not evidence the previous
                // console grant epoch survived. Only this fresh reply is valid.
                // Preserve the typed request scope for the current H answer.
                if command.type == "source-authority-status" {
                    let scope = authorityScope
                    discardScopedResults(includeHealth: false)
                    authorityScope = scope
                } else {
                    discardScopedResults(includeHealth: false)
                }
            }
            if command.type == "preview-routine" || command.type == "rehearse-routine"
                || command.type == "replay-synthetic-routine" {
                let scope = RoutineScope(task: command.fields["task"]?.stringValue ?? "",
                                         context: command.fields["context"]?.stringValue ?? "")
                guard routineSession.selectedScope == scope else {
                    // The user changed selectors while the IPC was pending.
                    return
                }
                if command.type == "preview-routine" {
                    routineSession.acceptPreview(result, scope: scope)
                }
            }
            // True server response, never a synthetic UI confirmation.
            // A forgotten/revoked/corrected source must not leave previously
            // rendered suggestions or trial findings in another tab as though
            // they still had current authorization or valid lineage.
            switch command.type {
            case "forget-source", "forget-all":
                results.removeAll()
            case "revoke-source", "grant-source", "grant-simulation", "revoke-simulation",
                 "correct", "clear-correction", "demonstrate":
                results[.advice] = nil
                results[.goal] = nil
                results[.routine] = nil
                results[.rehearsal] = nil
                results[.syntheticReplay] = nil
                results[.evaluation] = nil
                results[.prospectiveEvaluation] = nil
            case "preview-routine":
                // A new preview replaces any synthetic result derived from an
                // earlier frozen draft, even with matching task/context.
                results[.syntheticReplay] = nil
            case "register-trial", "record-outcome", "start-prospective-task", "finish-prospective-task":
                results[.evaluation] = nil
                results[.prospectiveEvaluation] = nil
            default:
                break
            }
            results[slot] = result
            connected = true
        } catch {
            let selectionChanged = !responseGeneration.accepts(submittedGeneration)
            responseGeneration.invalidate()
            connected = false
            discardScopedResults()
            lastError = selectionChanged
                ? "La selección cambió durante la solicitud; se descartó la respuesta anterior y deben consultarse nuevamente los permisos."
                : error.localizedDescription
        }
    }

    func refresh() async {
        await send(.init("health"), to: .health)
        await send(.init("system-status"), to: .system)
        await send(.init("machine-coverage"), to: .coverage)
        await send(Commands.machineEvidence(), to: .evidence)
        await send(Commands.operationAudit(), to: .operationAudit)
    }
}
