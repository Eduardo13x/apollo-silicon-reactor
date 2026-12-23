import Foundation
import Darwin
import ApolloCompanionCore

func require(_ condition: @autoclosure () -> Bool, _ message: String) {
    if !condition() {
        fputs("FAIL \(message)\n", stderr)
        exit(1)
    }
}

func hypotheticalState(_ revision: UInt64, imitation: UInt64, hypotheses: UInt64,
                       evidence: Bool = true, prerequisite: Bool = true) -> JSONValue {
    .object([
        "revision": .unsigned(revision),
        "hypothetical_imitation_checks": .unsigned(imitation),
        "hypothetical_hypotheses": .unsigned(hypotheses),
        "evidence_available": .bool(evidence),
        "prerequisite_ready": .bool(prerequisite)
    ])
}

func hypotheticalWorld(initial: JSONValue, final: JSONValue, applied: UInt64) -> JSONValue {
    .object([
        "kind": .string("closed-memory-only"), "origin": .string("fictional-preset"),
        "initial": initial, "final_state": final, "transitions_applied": .unsigned(applied),
        "real_environment_observed": .bool(false),
        "user_outcome_observed": .bool(false), "external_effects": .bool(false)
    ])
}

func fakeSocketResponse(_ result: JSONValue) throws -> [String: Any] {
    guard let dict = try JSONSerialization.jsonObject(with: JSONEncoder().encode(result))
        as? [String: Any] else { throw BrokerError.malformedReply }
    return dict
}

final class FakeBroker: @unchecked Sendable {
    let directory: URL
    let path: String
    let listener: Int32
    let done = DispatchSemaphore(value: 0)
    let token: UInt64 = 18_000_000_000_000_000_003
    let malformedCommandReply: Bool
    let rejectedCommand: String?
    let response: [String: Any]
    var hello: [String: Any]?
    var command: [String: Any]?

    init(malformedCommandReply: Bool = false,
         rejectedCommand: String? = nil,
         response: [String: Any] = ["kind": "broker-health", "status": "ready"]) throws {
        self.malformedCommandReply = malformedCommandReply
        self.rejectedCommand = rejectedCommand
        self.response = response
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("apollo-smoke-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(
            at: directory, withIntermediateDirectories: false,
            attributes: [.posixPermissions: NSNumber(value: 0o700)])
        path = directory.appendingPathComponent("companion.sock").path
        listener = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard listener >= 0 else { throw BrokerError.unavailable }
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8) + [0]
        let fits = withUnsafeMutableBytes(of: &address.sun_path) { destination -> Bool in
            guard bytes.count <= destination.count else { return false }
            destination.copyBytes(from: bytes)
            return true
        }
        guard fits else { throw BrokerError.unsafeSocket }
        let status = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(listener, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard status == 0, Darwin.listen(listener, 1) == 0 else { throw BrokerError.unavailable }
        require(chmod(path, 0o600) == 0, "set socket mode")
    }

    func start() {
        Thread.detachNewThread { [self] in
            defer { done.signal() }
            let fd = Darwin.accept(listener, nil, nil)
            guard fd >= 0 else { return }
            defer { _ = Darwin.close(fd) }
            guard let first = read(fd) else { return }
            hello = first
            let firstID = first["request_id"] as? UInt64 ?? 0
            reply(fd, ["schema_version": 1, "request_id": firstID, "ok": true,
                       "result": ["type": "session", "session": token, "capabilities": ["health"],
                                  "console_eligibility": "primary-quartz-session-not-screen-unlock",
                                  "screen_unlock_verified": false,
                                  "mutations": "user-presence-not-verified"]])
            guard let second = read(fd) else { return }
            command = second
            let secondID = second["request_id"] as? UInt64 ?? 0
            if malformedCommandReply {
                reply(fd, ["schema_version": 1, "request_id": secondID + 1, "ok": true,
                           "result": ["kind": "broker-health"]])
            } else if let rejectedCommand {
                reply(fd, ["schema_version": 1, "request_id": secondID, "ok": false,
                           "error": rejectedCommand,
                           "operation_receipt": ["broker_instance_id": 902,
                                                 "request_id": secondID, "sequence": 2,
                                                 "operation": "advise", "decision": "rejected",
                                                 "effect": "none-confirmed", "durable_commit": "not-committed",
                                                 "verified_user_presence": false,
                                                 "real_action_receipt": false, "causal_proof": false]])
            } else {
                reply(fd, ["schema_version": 1, "request_id": secondID, "ok": true,
                           "result": response])
            }
        }
    }

    private func read(_ fd: Int32) -> [String: Any]? {
        var data = Data()
        while data.count < BrokerProtocol.maxRequestBytes {
            var byte: UInt8 = 0
            guard Darwin.recv(fd, &byte, 1, 0) == 1 else { return nil }
            if byte == 0x0A {
                return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
            }
            data.append(byte)
        }
        return nil
    }

    private func reply(_ fd: Int32, _ value: [String: Any]) {
        guard let encoded = try? JSONSerialization.data(withJSONObject: value) else { return }
        var line = encoded
        line.append(0x0A)
        line.withUnsafeBytes { bytes in
            guard let address = bytes.baseAddress else { return }
            var sent = 0
            while sent < line.count {
                let length = Darwin.send(fd, address.advanced(by: sent), line.count - sent, 0)
                guard length > 0 else { return }
                sent += length
            }
        }
    }

    func close() {
        require(done.wait(timeout: .now() + .seconds(3)) == .success, "fake broker finish")
        _ = Darwin.close(listener)
        try? FileManager.default.removeItem(at: directory)
    }
}

@main
struct Smoke {
    static func main() throws {
        require(CompanionQuestion("Apollo, ¿por qué sube el swap cuando abro Codex si todavía hay RAM disponible?") == .swap,
                "natural swap question")
        require(CompanionQuestion("  ¿Qué EVIDÉNCIA tienes?  ") == .evidence, "case and accents")
        require(CompanionQuestion("¿Cómo está mi Mac?") == .status, "natural status question")
        require(CompanionQuestion("¿Qué aprendiste hoy?") == nil, "unsupported topic")
        require(CompanionQuestion("ejecuta sudo purge") == nil, "no arbitrary execution")
        require(CompanionQuestion("swapper") == nil, "whole-word topic")
        require(CompanionQuestion("¿Cómo está mi macro?") == nil, "whole-word phrase")
        require(CompanionQuestion("swap y evidencia") == nil, "ambiguous topics")
        require(CompanionQuestion(" \n ") == nil, "empty question")
        require(CompanionQuestion("swap " + String(repeating: "x", count: 512)) == nil,
                "overlong question rejected, not truncated")
        let now = Date(timeIntervalSince1970: 1_700_000_000)
        let measured = SwapReading(usedBytes: 512 * 1_048_576, totalBytes: 1_073_741_824, at: now)
        require(measured?.answer.contains("512 MiB") == true, "known swap quantity")
        require(measured?.answer.contains("macOS") == true, "explicit origin")
        require(measured?.answer.contains("no puedo saber si subió ni qué lo causó") == true,
                "one sample cannot establish increase or cause")
        require(SwapReading(usedBytes: 0, totalBytes: 0, at: now)?.answer.contains("0 MiB") == true,
                "measured zero is distinct from missing")
        require(SwapReading(usedBytes: 1, totalBytes: 0, at: now) == nil, "inconsistent sample rejected")
        require(SwapReading.unavailableAnswer.contains("No pude medir"), "missing does not mean zero")
        let source = Commands.grant(source: "manual", revision: 1, learn: true, recommend: false)
        let payload = try JSONEncoder().encode(source)
        let object = try JSONSerialization.jsonObject(with: payload) as? [String: Any]
        require(object?["type"] as? String == "grant-source", "typed grant command")
        require(object?["execute"] == nil, "no implicit execution authority")
        require(object?["learn"] as? Bool == true, "learn enabled explicitly")
        require(object?["recommend"] as? Bool == false, "recommend separate")

        // O01/O05: independent, exact simulation scope and read-only audit wire.
        let simulateWire = try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(Commands.grantSimulation(source: "manual", revision: 7)))
            as? [String: Any]
        require(simulateWire.map { Set($0.keys) } == Set(["type", "source_id", "source_revision"]),
                "Simulate grant has exactly source and revision")
        require(simulateWire?["type"] as? String == "grant-simulation"
                && simulateWire?["source_revision"] as? Int == 7,
                "Simulate grant exact wire")
        let revokeSimulateWire = try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(Commands.revokeSimulation(source: "manual")))
            as? [String: Any]
        require(revokeSimulateWire.map { Set($0.keys) } == Set(["type", "source_id"]),
                "Simulate revoke does not send revision")
        let auditWire = try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(Commands.operationAudit())) as? [String: Any]
        require(auditWire.map { Set($0.keys) } == Set(["type"])
                && auditWire?["type"] as? String == "operation-audit",
                "audit is a zero-input read-only command")

        // H: read-only query with exact source/revision, strict field-level
        // projection, no source-identifying or durable broker output.
        let authorityCommand = Commands.sourceAuthorityStatus(source: "manual", revision: 7)
        let authorityWire = try JSONSerialization.jsonObject(with: JSONEncoder().encode(authorityCommand))
            as? [String: Any]
        require(authorityWire.map { Set($0.keys) } == Set(["type", "source_id", "source_revision"])
                && authorityWire?["type"] as? String == "source-authority-status"
                && authorityWire?["source_id"] as? String == "manual"
                && authorityWire?["source_revision"] as? Int == 7,
                "H query wire contains only source+revision, no grants or execute")
        let authorityResult: [String: JSONValue] = [
            "type": .string("source-authority-status"), "broker_instance_id": .unsigned(918),
            "authority_epoch": .unsigned(8), "learn": .bool(true),
            "recommend": .bool(false), "simulate": .bool(false),
            "execute": .bool(false), "volatile": .bool(true),
            "os_user_presence_verified": .bool(false)
        ]
        let snapshot = SourceAuthoritySnapshot(.object(authorityResult))
        require(snapshot?.brokerInstanceID == 918 && snapshot?.authorityEpoch == 8
                && snapshot?.learn == true && snapshot?.recommend == false
                && snapshot?.simulate == false,
                "H exact query-time grant flags decoded")
        require(ResponseSummary.lines(for: .object(authorityResult)).joined().contains("instante de consulta"),
                "H display states volatility and query-time scope only")
        for (field, value) in [
            ("execute", JSONValue.bool(true)),
            ("volatile", .bool(false)),
            ("os_user_presence_verified", .bool(true)),
            ("simulate", .string("true")),
            ("authority_epoch", .number(-1))
        ] {
            var invalid = authorityResult
            invalid[field] = value
            require(SourceAuthoritySnapshot(.object(invalid)) == nil,
                    "H fail closed on malformed \(field)")
        }
        for missing in authorityResult.keys {
            var absent = authorityResult
            absent.removeValue(forKey: missing)
            require(SourceAuthoritySnapshot(.object(absent)) == nil,
                    "H missing \(missing) fails closed")
        }
        for forbidden in ["source_id", "source_revision", "durable", "stored_examples"] {
            var leaked = authorityResult
            leaked[forbidden] = .string("should-not-exist")
            require(SourceAuthoritySnapshot(.object(leaked)) == nil,
                    "H rejects hidden source/durable field \(forbidden)")
        }

        let decisionReceipt: JSONValue = .object([
            "broker_instance_id": .unsigned(902), "sequence": .unsigned(1),
            "request_id": .unsigned(17), "operation": .string("grant-simulation"),
            "decision": .string("accepted"), "effect": .string("volatile-grant-only"),
            "durable_commit": .string("not-applicable"), "verified_user_presence": .bool(false),
            "real_action_receipt": .bool(false), "causal_proof": .bool(false)
        ])
        let receiptEnvelope = try JSONDecoder().decode(BrokerReply.self, from: Data("""
        {"schema_version":1,"request_id":17,"ok":true,"result":{"kind":"simulation-grant"},
         "operation_receipt":{"broker_instance_id":902,"sequence":1,"request_id":17,
         "operation":"grant-simulation","decision":"accepted","effect":"volatile-grant-only",
         "durable_commit":"not-applicable","verified_user_presence":false,"real_action_receipt":false,"causal_proof":false}}
        """.utf8))
        let visibleReceipt = try receiptEnvelope.verify(requestID: 17)
        require(visibleReceipt["operation_receipt"] == decisionReceipt,
                "envelope decision receipt preserved in success result")
        let visibleReceiptText = ResponseSummary.lines(for: visibleReceipt).joined(separator: "\n")
        require(visibleReceiptText.contains("escritura duradera: no aplica")
                && visibleReceiptText.contains("no acredita presencia humana"),
                "Simulate receipt is volatile and not user presence")
        let audit = JSONValue.object([
            "kind": .string("operation-audit"), "broker_instance_id": .unsigned(902),
            "volatile": .bool(true), "durable": .bool(false),
            "tamper_evident": .bool(false), "user_presence_verified": .bool(false),
            "observed_effect_verified": .bool(false), "core_decision_id": .bool(false),
            "entries": .array([decisionReceipt])
        ])
        require(ResponseSummary.lines(for: audit).joined().contains("se pierde al reiniciar"),
                "operation audit explicitly volatile")
        let excessive = JSONValue.object([
            "kind": .string("operation-audit"), "broker_instance_id": .unsigned(902),
            "volatile": .bool(true), "durable": .bool(false),
            "tamper_evident": .bool(false), "user_presence_verified": .bool(false),
            "observed_effect_verified": .bool(false), "core_decision_id": .bool(false),
            "entries": .array(Array(repeating: decisionReceipt, count: 33))
        ])
        require(ResponseSummary.lines(for: excessive).joined().contains("incompatible o excesiva"),
                "oversized operation audit rejected for display")

        let trial = TrialContract(trialID: 1, sourceID: "manual", sourceRevision: 1,
                                  task: .debug, context: .ambiguous,
                                  metric: .durationMs, minimumPracticalGain: 100,
                                  registeredAtNs: 10)
        let trialWire = try JSONEncoder().encode(Commands.registerTrial(trial))
        let trialObject = try JSONSerialization.jsonObject(with: trialWire) as? [String: Any]
        let details = trialObject?["contract"] as? [String: Any]
        require(details?["direction"] as? String == "lower-is-better", "typed metric direction")
        require(details?["metric"] as? String == "duration-ms", "canonical trial metric")

        // E17 v2: a bound routine is neither a mutable grant nor an action.
        let preview: JSONValue = .object([
            "kind": .string("routine-preview"),
            "status": .string("ready"),
            "available": .bool(true),
            "preview_binding": .string("explicit"),
            "draft_id": .unsigned(18_000_000_000_000_000_011),
            "draft_revision": .unsigned(7),
            "expires_in_seconds": .unsigned(60),
            "task": .string("debug"),
            "context": .string("ambiguous"),
            "typed_steps": .array([
                .object([
                    "index": .unsigned(1), "kind": .string("imitation"),
                    "strategy": .string("gather-evidence"),
                    "basis": .string("demonstrated"),
                    "evidence_ids": .array([.unsigned(1), .unsigned(2)]),
                    "evidence_provenance": .string("user-supplied-typed-example"),
                    "estimated_effect": .string("unknown"),
                    "execution_available": .bool(false)
                ])
            ]),
            "uncertainty": .string("no-external-validation"),
            "execution_enabled": .bool(false),
            "real_action_receipt": .bool(false),
            "gold_evidence": .bool(false)
        ])
        let scope = RoutineScope(task: "debug", context: "ambiguous")
        var routine = RoutineSession()
        require(routine.select(scope), "first scope selection")
        require(routine.acceptPreview(preview, scope: scope, now: 100), "typed draft accepted")
        require(routine.binding?.draftID == 18_000_000_000_000_000_011, "full-width draft ID")
        let bound = routine.rehearsalCommand(scope: scope, now: 1_000)
        require(bound.fields["draft_id"]?.uintValue == 18_000_000_000_000_000_011,
                "rehearsal uses exact draft ID")
        require(bound.fields["task"]?.stringValue == "debug"
                && bound.fields["context"]?.stringValue == "ambiguous", "exact rehearsal scope")
        let summary = ResponseSummary.routineLines(preview).joined(separator: "\n")
        require(summary.contains("gather-evidence") && summary.contains("evidencia IDs: 1, 2"),
                "steps and evidence visible without expanding JSON")
        require(summary.contains("Incertidumbre"), "uncertainty is not omitted")
        require(summary.contains("Origen de evidencia: user-supplied-typed-example"),
                "provenance is not omitted")
        require(summary.contains("Ejecución: deshabilitada"), "no execution claim")
        let expired = routine.rehearsalCommand(scope: scope, now: 60_000_000_101)
        require(expired.fields["draft_id"] == nil, "expired draft cannot be transmitted")
        routine.invalidate()
        require(routine.rehearsalCommand(scope: scope, now: 1_000).fields["draft_id"] == nil,
                "grant/revoke/correction/forget invalidation removes binding")
        require(routine.acceptPreview(preview, scope: scope, now: 100), "new preview rebinds")
        require(routine.select(RoutineScope(task: "review", context: "ambiguous")),
                "changing task invalidates binding")
        require(routine.rehearsalCommand(scope: scope, now: 1_000).fields["draft_id"] == nil,
                "old task cannot replay draft")
        require(!routine.acceptPreview(preview, scope: scope, now: 100),
                "late response cannot restore stale task")
        routine.select(scope)
        var insufficient = preview.objectValue!
        insufficient["status"] = .string("insufficient-evidence")
        insufficient["draft_id"] = .null
        require(!routine.acceptPreview(.object(insufficient), scope: scope, now: 100),
                "no evidence cannot create draft")
        let rehearsal: JSONValue = .object([
            "kind": .string("routine-rehearsal"),
            "status": .string("shadow-checked"), "preview_binding": .string("explicit"),
            "environment_simulated": .bool(false), "structural_checks_passed": .bool(true),
            "observed_outcome": .null, "estimated_effect": .string("unknown"),
            "real_action_receipt": .bool(false), "gold_evidence": .bool(false)
        ])
        let rehearsalSummary = ResponseSummary.routineLines(rehearsal).joined(separator: "\n")
        require(rehearsalSummary.contains("NO fue simulado")
                && rehearsalSummary.contains("Resultado observado: ninguno")
                && rehearsalSummary.contains("Gold/beneficio causal: no demostrado"),
                "structural rehearsal cannot masquerade as real effect")

        // The new synthetic replay is separate from the legacy structural
        // rehearsal, requires a bound ephemeral ID and never issues actuations.
        let replayOptions = SyntheticReplayOptions(
            fixture: .forcedStepFailure, budgetSteps: 2, cancelBeforeStep: 2)!
        require(SyntheticReplayOptions(fixture: .nominal, budgetSteps: 0, cancelBeforeStep: nil) == nil,
                "reject zero budget")
        require(SyntheticReplayOptions(fixture: .nominal, budgetSteps: 9, cancelBeforeStep: nil) == nil,
                "reject >8 budget")
        require(SyntheticReplayOptions(fixture: .nominal, budgetSteps: 1, cancelBeforeStep: 9) == nil,
                "reject >8 cancellation index")
        require(routine.syntheticReplayCommand(scope: scope, options: replayOptions, now: 1_000) == nil,
                "no synthetic replay without valid preview")
        require(routine.acceptPreview(preview, scope: scope, now: 100),
                "explicit preview restored")
        let replayCommand = routine.syntheticReplayCommand(scope: scope, options: replayOptions, now: 1_000)!
        require(replayCommand.fields["draft_id"]?.uintValue == 18_000_000_000_000_000_011,
                "synthetic replay binds exact UInt64 token")
        require(replayCommand.fields["fixture"]?.stringValue == "forced-step-failure",
                "closed fixture enum")
        require(replayCommand.fields["budget_steps"]?.uintValue == 2
                && replayCommand.fields["cancel_before_step"]?.uintValue == 2,
                "bounded failure and cancellation options")
        require(replayCommand.fields["execute"] == nil && replayCommand.fields["script"] == nil,
                "synthetic request contains no action fields")
        let syntheticAnswer: JSONValue = .object([
            "kind": .string("synthetic-routine-replay"),
            "draft_id": .unsigned(18_000_000_000_000_000_011),
            "mode": .string("synthetic-fixture-only"),
            "fixture": .string("forced-step-failure"),
            "status": .string("shadow-rejected"),
            "budget_steps": .unsigned(2),
            "steps_considered": .unsigned(1),
            "synthetic_step_receipts": .array([
                .object([
                    "index": .unsigned(1), "strategy": .string("gather-evidence"),
                    "kind": .string("imitation"), "status": .string("failed"),
                    "reason": .string("synthetic-step-failure"), "synthetic": .bool(true)
                ])
            ]),
            "synthetic_fixture_replayed": .bool(true),
            "environment_simulated": .bool(false),
            "observed_outcome": .null,
            "utility_estimate": .null,
            "execution_enabled": .bool(false),
            "real_action_receipt": .bool(false),
            "gold_evidence": .bool(false),
            "causal_proof": .bool(false)
        ])
        let replaySummary = ResponseSummary.lines(for: syntheticAnswer).joined(separator: "\n")
        require(replaySummary.contains("shadow-rejected")
                && replaySummary.contains("synthetic-step-failure"),
                "synthetic failure receipt and closed reason visible")
        require(replaySummary.contains("Entorno real simulado: NO")
                && replaySummary.contains("Resultado real observado: ninguno"),
                "fiction cannot imply observed external machine effects")
        let cancelSummary = ResponseSummary.lines(for: .object([
            "kind": .string("synthetic-routine-replay"),
            "status": .string("shadow-cancelled"), "fixture": .string("nominal"),
            "synthetic_step_receipts": .array([
                .object(["index": .unsigned(1), "kind": .string("imitation"),
                         "strategy": .string("gather-evidence"),
                         "status": .string("cancelled"),
                         "reason": .string("explicit-cancellation"),
                         "synthetic": .bool(true)])
            ])
        ])).joined(separator: "\n")
        require(cancelSummary.contains("shadow-cancelled")
                && cancelSummary.contains("explicit-cancellation"),
                "synthetic cancellation is not reported as success")

        // W01/W03/W07: the NEW adapter provides bounded, fictional state and
        // consistent per-step transitions, not progress in real applications.
        let shadow0 = hypotheticalState(0, imitation: 0, hypotheses: 0)
        let shadow1 = hypotheticalState(1, imitation: 1, hypotheses: 0)
        let shadow2 = hypotheticalState(2, imitation: 1, hypotheses: 1)
        let firstVirtualStep: JSONValue = .object([
            "index": .unsigned(1), "kind": .string("imitation"),
            "strategy": .string("gather-evidence"), "status": .string("would-consider"),
            "reason": .string("synthetic-assumption-only"), "synthetic": .bool(true),
            "shadow_transition": .string("considered-imitation"),
            "shadow_before": shadow0, "shadow_after": shadow1
        ])
        let secondVirtualStep: JSONValue = .object([
            "index": .unsigned(2), "kind": .string("alternative-hypothesis"),
            "strategy": .string("prototype"), "status": .string("would-consider"),
            "reason": .string("synthetic-assumption-only"), "synthetic": .bool(true),
            "shadow_transition": .string("considered-alternative"),
            "shadow_before": shadow1, "shadow_after": shadow2
        ])
        let fullShadowResponse: JSONValue = .object([
            "kind": .string("synthetic-routine-replay"),
            "draft_id": .unsigned(18_000_000_000_000_000_011),
            "mode": .string("synthetic-fixture-only"), "fixture": .string("nominal"),
            "status": .string("shadow-completed"), "budget_steps": .unsigned(2),
            "steps_considered": .unsigned(2),
            "synthetic_step_receipts": .array([firstVirtualStep, secondVirtualStep]),
            "shadow_world": hypotheticalWorld(initial: shadow0, final: shadow2, applied: 2),
            "synthetic_fixture_replayed": .bool(true), "environment_simulated": .bool(false),
            "execution_enabled": .bool(false), "real_action_receipt": .bool(false),
            "gold_evidence": .bool(false), "causal_proof": .bool(false),
            "observed_outcome": .null, "utility_estimate": .null,
            "live_machine_data_used": .bool(false), "action_authority": .bool(false)
        ])
        require(ShadowWorldSummary(fullShadowResponse) != nil,
                "two-step fictional transitions validate as a closed state")
        let shadowLines = ResponseSummary.lines(for: fullShadowResponse).joined(separator: "\n")
        require(shadowLines.contains("MUNDO FICTICIO CERRADO EN MEMORIA")
                && shadowLines.contains("revisión 0")
                && shadowLines.contains("revisión 1")
                && shadowLines.contains("revisión 2")
                && shadowLines.contains("considered-imitation")
                && shadowLines.contains("considered-alternative")
                && shadowLines.contains("Transiciones ficticias aplicadas: 2")
                && shadowLines.contains("no es un estado observado de macOS")
                && shadowLines.contains("no hay beneficio medido")
                && !shadowLines.contains("metadatos de estado o transición inválidos"),
                "typed Foundation summary labels both state changes as purely fictional")

        var cancelledShadow = fullShadowResponse.objectValue!
        cancelledShadow["status"] = .string("shadow-cancelled")
        cancelledShadow["steps_considered"] = .unsigned(1)
        cancelledShadow["shadow_world"] =
            hypotheticalWorld(initial: shadow0, final: shadow1, applied: 1)
        cancelledShadow["synthetic_step_receipts"] = .array([
            firstVirtualStep,
            .object([
                "index": .unsigned(2), "kind": .string("alternative-hypothesis"),
                "strategy": .string("prototype"), "status": .string("cancelled"),
                "reason": .string("explicit-cancellation"), "synthetic": .bool(true),
                "shadow_transition": .string("no-change"),
                "shadow_before": shadow1, "shadow_after": shadow1
            ])
        ])
        let cancelledVirtualResponse = JSONValue.object(cancelledShadow)
        require(ShadowWorldSummary(cancelledVirtualResponse) != nil,
                "cancelled synthetic step does not change the closed memory state")
        let cancelledVirtualLines =
            ResponseSummary.lines(for: cancelledVirtualResponse).joined(separator: "\n")
        require(cancelledVirtualLines.contains("Transiciones ficticias aplicadas: 1")
                && cancelledVirtualLines.contains("no-change")
                && cancelledVirtualLines.contains("Sin cambio de estado virtual")
                && cancelledVirtualLines.contains("revisión 1")
                && !cancelledVirtualLines.contains("revisión 2"),
                "cancelled virtual step never reports a second transition")

        // W07: an inconsistent or forged state is rejected as a whole. The UI
        // must not display its individual counters as hypothetical progress.
        var forgedShadow = fullShadowResponse.objectValue!
        var forgedWorld = forgedShadow["shadow_world"]!.objectValue!
        forgedWorld["real_environment_observed"] = .bool(true)
        forgedShadow["shadow_world"] = .object(forgedWorld)
        let corrupted = JSONValue.object(forgedShadow)
        require(ShadowWorldSummary(corrupted) == nil,
                "forged macOS observation is not accepted as fictional state")
        let corruptedSummary = ResponseSummary.lines(for: corrupted).joined(separator: "\n")
        require(corruptedSummary.contains("metadatos de estado o transición inválidos")
                && corruptedSummary.contains("no se ejecutó ni simuló macOS")
                && !corruptedSummary.contains("Transiciones ficticias aplicadas: 2"),
                "malformed world fails closed instead of showing invented progress")
        var missingTransition = fullShadowResponse.objectValue!
        var incompleteSteps = missingTransition["synthetic_step_receipts"]!.arrayValue!
        var incompleteSecond = incompleteSteps[1].objectValue!
        incompleteSecond.removeValue(forKey: "shadow_after")
        incompleteSteps[1] = .object(incompleteSecond)
        missingTransition["synthetic_step_receipts"] = .array(incompleteSteps)
        require(ShadowWorldSummary(.object(missingTransition)) == nil,
                "partial per-step metadata cannot silently pass validation")

        let trialReceipt = JSONValue.object([
            "kind": .string("trial-registered"), "persistent": .bool(true),
            "measurement_source": .string("user-reported")
        ])
        let trialReceiptText = ResponseSummary.lines(for: trialReceipt).joined(separator: "\n")
        require(trialReceiptText.contains("almacenamiento privado duradero"),
                "trial private durability disclosed")
        require(trialReceiptText.contains("NO se restauran"),
                "durable trial cannot imply durable runtime grants")
        require(trialReceiptText.contains("no verifica"),
                "durable trial does not prove outcomes")
        let outcomeReceipt = JSONValue.object([
            "kind": .string("outcome-recorded"), "persisted": .bool(true),
            "source": .string("explicit-user-report"),
            "observed_effect_verified": .bool(false)
        ])
        let outcomeText = ResponseSummary.lines(for: outcomeReceipt).joined(separator: "\n")
        require(outcomeText.contains("almacenamiento privado duradero"),
                "outcome durability disclosed")
        require(outcomeText.contains("independientemente"),
                "outcome remains an unverified report")
        let health = JSONValue.object([
            "kind": .string("broker-health"), "status": .string("ready"),
            "trial_outcomes_persisted": .bool(true), "live_grants": .unsigned(0),
            "recommend_visible_trials": .unsigned(0),
            "recommend_visible_outcomes": .unsigned(0)
        ])
        let healthText = ResponseSummary.lines(for: health).joined(separator: "\n")
        require(healthText.contains("NO restaura permisos"),
                "health distinguishes durable data from ephemeral authorization")
        require(healthText.contains("0 no demuestra"),
                "zero visible trials does not mean empty durable storage")
        let legacyReceipt = JSONValue.object([
            "kind": .string("trial-registered"), "persistent": .bool(false)
        ])
        require(!ResponseSummary.lines(for: legacyReceipt).joined().contains("almacenamiento privado duradero"),
                "negative legacy receipt cannot claim persistence")
        let evaluation = JSONValue.object([
            "kind": .string("trial-evaluation"),
            "evaluation": .object([
                "trial_id": .unsigned(3), "metric": .string("duration-ms"),
                "verdict": .string("insufficient-evidence"),
                "manual": .object(["count": .unsigned(1), "mean": .number(250)]),
                "advisory": .object(["count": .unsigned(0), "mean": .null]),
                "descriptive_gain": .null, "uncertainty": .null,
                "insufficient_support": .bool(true), "potential_harm": .bool(false)
            ])
        ])
        let evaluationSummary = ResponseSummary.lines(for: evaluation).joined(separator: "\n")
        require(evaluationSummary.contains("Manual: n=1")
                && evaluationSummary.contains("Con consejo: n=0")
                && evaluationSummary.contains("Soporte insuficiente: true"),
                "evaluation counts and uncertainty shown")

        let startCommand = Commands.startProspectiveTask(trialID: 42, sourceID: "manual", sourceRevision: 1)
        let startWire = try JSONSerialization.jsonObject(with: JSONEncoder().encode(startCommand)) as? [String: Any]
        require(startWire?["type"] as? String == "start-prospective-task"
                && startWire?["arm"] == nil && startWire?["observed_at_ns"] == nil,
                "Swift does not supply prospective arm or event timestamp")
        let recoverWire = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            Commands.recoverProspectiveTask(trialID: 42, sourceID: "manual", sourceRevision: 1))) as? [String: Any]
        require(recoverWire?["type"] as? String == "recover-prospective-task"
                && recoverWire?["arm"] == nil && recoverWire?["attempt_id"] == nil
                && recoverWire?["issued_at_ns"] == nil,
                "read-only recovery cannot fabricate ID, arm, timestamp or a new attempt")
        let finishWire = try JSONSerialization.jsonObject(with: JSONEncoder().encode(
            Commands.finishProspectiveTask(attemptID: 1, trialID: 42, issuedAtNs: 100_000,
                                           sourceID: "manual", sourceRevision: 1, reportedValue: nil))) as? [String: Any]
        require(finishWire?["type"] as? String == "finish-prospective-task"
                && finishWire?["arm"] == nil && finishWire?["terminal_at_ns"] == nil
                && finishWire?["trial_id"] as? NSNumber == 42
                && finishWire?["issued_at_ns"] as? NSNumber == 100_000,
                "Swift echoes only the original broker START clock/trial and cannot forge a terminal stamp or arm")
        let beganReceipt: JSONValue = .object([
            "kind": .string("prospective-task-started"), "persistent": .bool(true),
            "metric": .string("duration-ms"),
            "task": .string("debug"), "context": .string("ambiguous"),
            "original_clock": .string("broker-monotonic"),
            "identity": .string("user-initiated-receipt-not-independent-task"),
            "no_action_effect_verified": .bool(false), "action_authorized": .bool(false),
            "attempt": .object([
                "attempt_id": .unsigned(19), "trial_id": .unsigned(42),
                "source_id": .string("manual"), "source_revision": .unsigned(1),
                "issued_at_ns": .unsigned(100_000), "terminal_at_ns": .null,
                "terminal": .string("open"), "reported_value": .null,
                "arm": .string("manual"), "cohort": .string("exploratory")
            ])
        ])
        let activeTask = ProspectiveTaskBinding(beganReceipt)
        require(activeTask?.attemptID == 19
                && activeTask?.matches(trialID: 42, sourceID: "manual", sourceRevision: 1) == true
                && activeTask?.metric == .durationMs
                && activeTask?.matches(task: .debug, context: .ambiguous) == true,
                "native UI binds exact broker start receipt, not guessed TaskId or arm")
        require(activeTask?.matches(task: .research, context: .incident) == false,
                "a task selected after registering another task cannot claim the original receipt")
        var alteredScope = beganReceipt.objectValue!
        alteredScope["task"] = .string("independently-attested-human-task")
        require(ProspectiveTaskBinding(.object(alteredScope)) == nil,
                "unrecognized declared trial task fails closed")
        alteredScope["task"] = .string("debug")
        alteredScope.removeValue(forKey: "context")
        require(ProspectiveTaskBinding(.object(alteredScope)) == nil,
                "missing immutable context cannot be invented by a UI selector")
        var recovered = beganReceipt.objectValue!
        recovered["kind"] = .string("prospective-task-recovered")
        recovered["recovery"] = .string("read-only-original-broker-receipt")
        require(ProspectiveTaskBinding(.object(recovered)) == activeTask,
                "read-only recovery binds exactly the original Open attempt and immutable metric")
        recovered["metric"] = .string("quality-percent")
        require(ProspectiveTaskBinding(.object(recovered))?.metric == .qualityPercent
                && activeTask?.metric == .durationMs,
                "the persisted metric in a receipt, not an editable UI selector, labels the attempt")
        recovered["recovery"] = .string("replayed-client-stamp")
        require(ProspectiveTaskBinding(.object(recovered)) == nil,
                "forged recovery provenance fails closed")
        recovered["recovery"] = .string("read-only-original-broker-receipt")
        recovered["attempt"] = .object(["attempt_id": .unsigned(19)])
        require(ProspectiveTaskBinding(.object(recovered)) == nil,
                "partial recovery cannot invent the broker's original Open receipt")
        require(activeTask?.matches(trialID: 43, sourceID: "manual", sourceRevision: 1) == false,
                "editing selected trial invalidates the prior task binding")
        require(activeTask?.terminalCommand(value: nil)?.fields["reported_value"] == .null,
                "Cancel explicitly passes nil for censored, never an invented zero")
        require(activeTask?.terminalCommand(value: nil)?.fields["trial_id"] == .unsigned(42)
                && activeTask?.terminalCommand(value: nil)?.fields["issued_at_ns"] == .unsigned(100_000),
                "FINISH carries original broker-issued trial and timestamp to prevent ABA after forget-all")
        require(activeTask?.terminalCommand(value: .nan) == nil,
                "nonfinite values never become user-reported terminal commands")
        let completedReceipt: JSONValue = .object([
            "kind": .string("prospective-task-terminal"), "persistent": .bool(true),
            "measurement_source": .string("explicit-user-report"),
            "independent_task_verified": .bool(false),
            "no_action_effect_verified": .bool(false), "action_authorized": .bool(false),
            "attempt": .object([
                "attempt_id": .unsigned(19), "trial_id": .unsigned(42),
                "source_id": .string("manual"), "source_revision": .unsigned(1),
                "issued_at_ns": .unsigned(100_000), "terminal_at_ns": .unsigned(120_000),
                "terminal": .string("completed"), "reported_value": .number(90.0),
                "arm": .string("manual"), "cohort": .string("exploratory")
            ])
        ])
        require(activeTask?.validatesTerminal(completedReceipt, submittedValue: .number(90.0)) == true,
                "native UI only accepts a matching genuine scoped terminal")
        require(activeTask?.validatesTerminal(completedReceipt, submittedValue: .null) == false,
                "a user-requested censorship cannot become a fabricated completed outcome")
        require(activeTask?.validatesTerminal(completedReceipt, submittedValue: .number(91.0)) == false,
                "a different returned measurement cannot masquerade as the consented report")
        var censoredReceipt = completedReceipt.objectValue!
        var censoredAttempt = censoredReceipt["attempt"]!.objectValue!
        censoredAttempt["terminal"] = .string("censored")
        censoredAttempt["reported_value"] = .null
        censoredReceipt["attempt"] = .object(censoredAttempt)
        require(activeTask?.validatesTerminal(.object(censoredReceipt), submittedValue: .null) == true
                && activeTask?.validatesTerminal(.object(censoredReceipt), submittedValue: .number(90)) == false,
                "early censorship is accepted only when requested, never as an unrequested numeric downgrade")
        var tamperedTask = completedReceipt.objectValue!
        var tamperedAttempt = tamperedTask["attempt"]!.objectValue!
        tamperedAttempt["arm"] = .string("advisory")
        tamperedTask["attempt"] = .object(tamperedAttempt)
        require(activeTask?.validatesTerminal(.object(tamperedTask), submittedValue: .number(90.0)) == false,
                "late forged manual/advice arm never changes an originally issued receipt")
        let prospectiveView: JSONValue = .object([
            "kind": .string("prospective-task-evaluation"),
            "source": .string("broker-anchored-user-reported-task-attempts"),
            "source_id": .string("manual"), "source_revision": .unsigned(1),
            "task": .string("debug"), "context": .string("ambiguous"),
            "metric": .string("duration-ms"),
            "causal_proof": .bool(false), "system_core_authority": .bool(false),
            "evaluation": .object([
                "trial_id": .unsigned(42), "attempts": .unsigned(8),
                "censored": .unsigned(1), "awaiting_terminal": .unsigned(0),
                "independently_verified_tasks": .bool(false),
                "causal_verified": .bool(false), "net_benefit_verified": .bool(false),
                "action_authorized": .bool(false), "promoted_to_core": .bool(false),
                "arm_frozen_before_outcome": .bool(true),
                "cohort_frozen_before_outcome": .bool(true),
                "broker_clock_boundaries": .bool(true),
                "exploratory_manual": .object(["count": .unsigned(3), "mean": .number(100)]),
                "exploratory_advisory": .object(["count": .unsigned(4), "mean": .number(90)]),
                "heldout_manual": .object(["count": .unsigned(0), "mean": .null]),
                "heldout_advisory": .object(["count": .unsigned(0), "mean": .null]),
                "heldout_gain": .null, "heldout_descriptive_standard_error": .null,
                "verdict": .string("insufficient-evidence")
            ])
        ])
        let prospectiveLines = ResponseSummary.lines(for: prospectiveView).joined(separator: "\n")
        require(ProspectiveTaskEvaluation(prospectiveView)?.matches(
            trialID: 42, sourceID: "manual", sourceRevision: 1,
            task: .debug, context: .ambiguous) == true,
            "prospective evaluation is bound to registered exact broker scope")
        require(ProspectiveTaskEvaluation(prospectiveView)?.matches(
            trialID: 42, sourceID: "manual", sourceRevision: 1,
            task: .research, context: .incident) == false,
            "evaluation of old trial cannot be displayed under a different selected task")
        var invalidEvaluationScope = prospectiveView.objectValue!
        invalidEvaluationScope["context"] = .string("forged-OS-context")
        require(ProspectiveTaskEvaluation(.object(invalidEvaluationScope)) == nil,
                "unknown evaluation scope fails closed instead of inheriting UI selection")
        require(prospectiveLines.contains("AUTORREPORTES")
                && prospectiveLines.contains("no prueban tareas independientes")
                && prospectiveLines.contains("NO verificados"),
                "private prospective evidence stays explicitly noncausal in native UI")
        var fraudulentView = prospectiveView.objectValue!
        var fraudulent = fraudulentView["evaluation"]!.objectValue!
        fraudulent["causal_verified"] = .bool(true)
        fraudulentView["evaluation"] = .object(fraudulent)
        require(ProspectiveTaskEvaluation(.object(fraudulentView)) == nil
                && ResponseSummary.lines(for: .object(fraudulentView)).joined().contains("no interpretable"),
                "forged causal proof cannot become a positive native evaluation")

        // M01-M08: this is an aggregate GetMetrics projection, never a root
        // GetUnderstanding request or a source of causal/benefit evidence.
        let evidenceCommand = Commands.machineEvidence()
        let evidenceWire = try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(evidenceCommand)) as? [String: Any]
        require(evidenceWire?["type"] as? String == "machine-evidence"
                && evidenceWire?.count == 1, "machine evidence has no inputs or authority")
        let offlineEvidence: JSONValue = .object([
            "kind": .string("machine-evidence"), "schema_version": .unsigned(1),
            "source": .string("daemon-get-metrics"), "scope": .string("aggregate-read-only"),
            "available": .bool(false), "daemon_available": .bool(false),
            "machine_understanding_available": .bool(false),
            "reason": .string("daemon-metrics-unavailable"),
            "sample_age_ms": .null, "daemon_epoch": .null,
            "coverage": .null, "self_model": .null,
            "personal_content": .bool(false), "action_authority": .bool(false),
            "observed_user_benefit": .bool(false), "causal_benefit_proven": .bool(false)
        ])
        let offlineLines = ResponseSummary.lines(for: offlineEvidence).joined(separator: "\n")
        require(offlineLines.contains("métricas del daemon no disponibles")
                && offlineLines.contains("Cobertura y estados de fuentes: desconocidos")
                && offlineLines.contains("Costo operacional de Apollo: no disponible")
                && !offlineLines.contains("100.0%"), "offline has no invented coverage or cost")

        var missingModel = offlineEvidence.objectValue!
        missingModel["daemon_available"] = .bool(true)
        missingModel["reason"] = .string("machine-understanding-unavailable")
        missingModel["sample_age_ms"] = .unsigned(100)
        let missingLines = ResponseSummary.lines(for: .object(missingModel)).joined(separator: "\n")
        require(missingLines.contains("daemon disponible; modelo de comprensión no disponible")
                && missingLines.contains("desconocidos"),
                "fresh daemon alone does not imply model coverage")

        // A missing model must never confer freshness upon expired, missing
        // or negative daemon timestamps, even if daemon_available says true.
        for age in [JSONValue.unsigned(5_001), .null, .integer(-1)] {
            var expiredMissingModel = missingModel
            expiredMissingModel["sample_age_ms"] = age
            let expiredReply = JSONValue.object(expiredMissingModel)
            require(MachineEvidenceSnapshot(expiredReply) == nil,
                    "unavailable model with stale/unknown age is not live daemon evidence")
            let rejected = ResponseSummary.lines(for: expiredReply).joined(separator: "\n")
            require(rejected.contains("no interpretable")
                    && !rejected.contains("daemon disponible; modelo"),
                    "stale missing-model reply cannot be labeled daemon available")
        }

        var freshEvidence = missingModel
        freshEvidence["available"] = .bool(true)
        freshEvidence["machine_understanding_available"] = .bool(true)
        freshEvidence["reason"] = .string("fresh")
        freshEvidence["daemon_epoch"] = .unsigned(9)
        freshEvidence["model_sample_age_ms"] = .unsigned(120)
        freshEvidence["model_freshness"] = .string("model-monotonic-watermark-and-epoch")
        freshEvidence["coverage"] = .object([
            "sources_verified": .unsigned(3), "sources_partial": .unsigned(1),
            "sources_unavailable": .unsigned(2), "sources_total": .unsigned(6),
            "verified_source_fraction": .number(0.5),
            "process_census": .object(["observed": .unsigned(4), "expected": .unsigned(7)]),
            "service_census": .object(["observed": .unsigned(1), "expected": .unsigned(2)])
        ])
        freshEvidence["self_model"] = .object([
            "measurement": .string("apollo-runtime-own-cost-only"),
            "own_cycle_us": .unsigned(75), "own_rss_bytes": .unsigned(4096)
        ])
        let full = MachineEvidenceSnapshot(.object(freshEvidence))
        require(full?.fresh == true && full?.coverage?.total == 6
                && full?.coverage?.verifiedFraction == 0.5, "typed verified/partial/unavailable model")
        let joint: JSONValue = .object([
            "kind": .string("technical-joint-rss-pressure-prequential"),
            "scope": .string("bounded-500ms-sensor-age-process-host-observations"),
            "baseline": .string("observational-last-value-not-no-intervention"),
            "cohorts_started": .unsigned(3),
            "pair_count": .unsigned(17), "training_resolved": .unsigned(8),
            "heldout_scored": .unsigned(8), "censored": .unsigned(0),
            "historical_censored": .unsigned(2), "retired_cohorts": .unsigned(2),
            "historical_completed": .unsigned(1),
            "historical_rss_model_worse": .unsigned(1),
            "historical_pressure_model_worse": .unsigned(0),
            "live": .bool(false), "source_1_and_6_direct": .bool(false),
            "rss_model_mae_bytes": .number(1024),
            "rss_persistence_mae_bytes": .number(2048),
            "pressure_model_mae_fraction": .number(0.04),
            "pressure_persistence_mae_fraction": .number(0.05),
            "independent_task_verified": .bool(false), "causal_proof": .bool(false),
            "net_benefit_verified": .bool(false), "core_authority": .bool(false)
        ])
        var jointEvidence = freshEvidence
        jointEvidence["joint_resources"] = joint
        let parsedJoint = MachineEvidenceSnapshot(.object(jointEvidence))
        require(parsedJoint?.jointResources?.heldout == 8
                && parsedJoint?.jointResources?.historicalCensored == 2
                && parsedJoint?.jointResources?.cohortsStarted == 3,
                "typed frozen 8+8 joint resource evidence is descriptive")
        let jointText = ResponseSummary.lines(for: .object(jointEvidence)).joined(separator: "\n")
        require(jointText.contains("RSS MAE modelo") && jointText.contains("NO causal"),
                "joint resource view cannot imply a causal experiment")
        var invalidJoint = joint.objectValue!
        invalidJoint["causal_proof"] = .bool(true)
        jointEvidence["joint_resources"] = .object(invalidJoint)
        require(MachineEvidenceSnapshot(.object(jointEvidence)) == nil,
                "forged causal joint-resource assertion must fail closed")
        invalidJoint["causal_proof"] = .bool(false)
        invalidJoint["heldout_scored"] = .unsigned(7)
        invalidJoint["pair_count"] = .unsigned(16)
        jointEvidence["joint_resources"] = .object(invalidJoint)
        require(MachineEvidenceSnapshot(.object(jointEvidence)) == nil,
                "partial reserved holdout cannot export joint MAE")
        invalidJoint = joint.objectValue!
        invalidJoint["cohorts_started"] = .unsigned(0)
        jointEvidence["joint_resources"] = .object(invalidJoint)
        require(MachineEvidenceSnapshot(.object(jointEvidence)) == nil,
                "completed histories without a started longitudinal cohort are forged")
        invalidJoint = joint.objectValue!
        invalidJoint["historical_rss_model_worse"] = .unsigned(2)
        jointEvidence["joint_resources"] = .object(invalidJoint)
        require(MachineEvidenceSnapshot(.object(jointEvidence)) == nil,
                "model-worse count cannot exceed completed cohorts")
        invalidJoint = joint.objectValue!
        invalidJoint["retired_cohorts"] = .unsigned(4)
        jointEvidence["joint_resources"] = .object(invalidJoint)
        require(MachineEvidenceSnapshot(.object(jointEvidence)) == nil,
                "retired cohort count cannot exceed all started cohorts")
        // Model freshness independently protects historical-only counters.
        var historyOnlyJoint = joint.objectValue!
        historyOnlyJoint["pair_count"] = .unsigned(0)
        historyOnlyJoint["training_resolved"] = .unsigned(0)
        historyOnlyJoint["heldout_scored"] = .unsigned(0)
        historyOnlyJoint["rss_model_mae_bytes"] = .null
        historyOnlyJoint["rss_persistence_mae_bytes"] = .null
        historyOnlyJoint["pressure_model_mae_fraction"] = .null
        historyOnlyJoint["pressure_persistence_mae_fraction"] = .null
        jointEvidence["joint_resources"] = .object(historyOnlyJoint)
        require(MachineEvidenceSnapshot(.object(jointEvidence))?.jointResources?.historicalCompleted == 1,
                "historical-only view retains completion without reviving live MAE")
        var staleModelDespiteFreshDaemon = freshEvidence
        staleModelDespiteFreshDaemon["model_sample_age_ms"] = .unsigned(60_000)
        require(MachineEvidenceSnapshot(.object(staleModelDespiteFreshDaemon)) == nil,
                "old model age cannot inherit a fresh daemon's authority or technical task view")
        staleModelDespiteFreshDaemon["model_sample_age_ms"] = .unsigned(1)
        staleModelDespiteFreshDaemon["model_freshness"] = .string("unverified")
        require(MachineEvidenceSnapshot(.object(staleModelDespiteFreshDaemon)) == nil,
                "contradictory model provenance fails closed even with a fresh wall sample")
        let freshLines = ResponseSummary.lines(for: .object(freshEvidence)).joined(separator: "\n")
        require(freshLines.contains("verificadas 3, parciales 1, no disponibles 2")
                && freshLines.contains("50.0%") && freshLines.contains("NO es cobertura total")
                && freshLines.contains("Procesos: 4 observados de 7")
                && freshLines.contains("Servicios: 1 observados de 2")
                && freshLines.contains("75 µs") && freshLines.contains("4096 bytes RSS")
                && freshLines.contains("no son mediciones de beneficio"),
                "typed status, provenance, partial limitations and own operational cost")

        let technical: JSONValue = .object([
            "kind": .string("technical-launchd-scan-readonly"),
            "scope": .string("actual-worker-begin-terminal-only"),
            "begins": .unsigned(6), "succeeded": .unsigned(4),
            "failed": .unsigned(1), "censored": .unsigned(1), "pending": .unsigned(0),
            "restored_historical_only": .unsigned(0),
            "event_delivery_loss_count": .unsigned(0),
            "complete_event_stream": .bool(true),
            "heldout_prequential_scored": .unsigned(0),
            "heldout_model_mae_ms": .null, "heldout_persistence_mae_ms": .null,
            "independent_human_tasks_verified": .bool(false),
            "distinct_machines_verified": .bool(false),
            "causal_proof": .bool(false), "net_benefit_verified": .bool(false),
            "authority": .bool(false)
        ])
        var technicalEvidence = freshEvidence
        technicalEvidence["technical_worker_tasks"] = technical
        let technicalSnapshot = MachineEvidenceSnapshot(.object(technicalEvidence))
        require(technicalSnapshot?.technicalTasks?.begins == 6,
                "typed authentic read-only worker receipts are visible without action authority")
        let technicalLines = ResponseSummary.lines(for: .object(technicalEvidence)).joined(separator: "\n")
        require(technicalLines.contains("TÉCNICAS") && technicalLines.contains("NO son tareas de usuario")
                && technicalLines.contains("fallidas 1"),
                "technical job status displays negative results and no fake independent TaskId")
        var lostWorker = technical.objectValue!
        lostWorker["event_delivery_loss_count"] = .unsigned(2)
        lostWorker["complete_event_stream"] = .bool(false)
        var lossEvidence = technicalEvidence
        lossEvidence["technical_worker_tasks"] = .object(lostWorker)
        let incompleteWorker = MachineEvidenceSnapshot(.object(lossEvidence))
        require(incompleteWorker?.technicalTasks?.lostEvents == 2
                && incompleteWorker?.technicalTasks?.streamComplete == false,
                "bounded event loss remains explicit unknown coverage")
        let lossLines = ResponseSummary.lines(for: .object(lossEvidence)).joined(separator: "\n")
        require(lossLines.contains("Cobertura DESCONOCIDA")
                && lossLines.contains("no hay puntaje prospectivo válido"),
                "GUI must not advertise complete technical heldout after a lost worker")
        lostWorker["heldout_prequential_scored"] = .unsigned(1)
        lossEvidence["technical_worker_tasks"] = .object(lostWorker)
        require(MachineEvidenceSnapshot(.object(lossEvidence)) == nil,
                "lost events with a claimed scored heldout are rejected, not displayed")
        lostWorker["heldout_prequential_scored"] = .unsigned(0)
        lostWorker["complete_event_stream"] = .bool(true)
        lossEvidence["technical_worker_tasks"] = .object(lostWorker)
        require(MachineEvidenceSnapshot(.object(lossEvidence)) == nil,
                "contradictory source-completeness metadata fail closed")
        var overflow = technical.objectValue!
        overflow["succeeded"] = .unsigned(UInt64.max)
        overflow["failed"] = .unsigned(1)
        var forgedTechnicalEvidence = technicalEvidence
        forgedTechnicalEvidence["technical_worker_tasks"] = .object(overflow)
        require(MachineEvidenceSnapshot(.object(forgedTechnicalEvidence)) == nil,
                "max UInt64 malformed worker counters fail closed without Swift overflow trap")

        var unknownCoverage = freshEvidence
        unknownCoverage["coverage"] = .object([
            "sources_verified": .unsigned(0), "sources_partial": .unsigned(0),
            "sources_unavailable": .unsigned(0), "sources_total": .null,
            "verified_source_fraction": .null,
            "process_census": .object(["observed": .unsigned(9), "expected": .unsigned(4)])
        ])
        unknownCoverage["self_model"] = .null
        let unknownLines = ResponseSummary.lines(for: .object(unknownCoverage)).joined(separator: "\n")
        require(unknownLines.contains("Cobertura y estados de fuentes: desconocidos")
                && unknownLines.contains("Cobertura del censo de procesos: desconocida")
                && unknownLines.contains("Costo operacional de Apollo: no disponible"),
                "zero denominator, invalid census and missing self cost stay unknown")

        var staleEvidence = freshEvidence
        staleEvidence["available"] = .bool(false)
        staleEvidence["daemon_available"] = .bool(false)
        staleEvidence["machine_understanding_available"] = .bool(false)
        staleEvidence["reason"] = .string("stale-or-unknown-timestamp")
        staleEvidence["sample_age_ms"] = .unsigned(100_000)
        let staleLines = ResponseSummary.lines(for: .object(staleEvidence)).joined(separator: "\n")
        require(staleLines.contains("muestra obsoleta")
                && staleLines.contains("desconocidos")
                && !staleLines.contains("verificadas 3")
                && !staleLines.contains("75 µs"), "stale sample hides old coverage and cost")
        var unsafeEvidence = freshEvidence
        unsafeEvidence["action_authority"] = .bool(true)
        let badLines = ResponseSummary.lines(for: .object(unsafeEvidence)).joined(separator: "\n")
        require(badLines.contains("no interpretable") && !badLines.contains("50.0%"),
                "forged authority does not become displayed evidence")
        var futureEvidence = freshEvidence
        futureEvidence["sample_age_ms"] = .integer(-1)
        require(MachineEvidenceSnapshot(.object(futureEvidence)) == nil,
                "negative/future age cannot be treated as fresh")

        let largeToken: UInt64 = 18_000_000_000_000_000_003
        let value = JSONValue.object(["session": .unsigned(largeToken)])
        let roundtrip = try JSONDecoder().decode(JSONValue.self, from: JSONEncoder().encode(value))
        require(roundtrip["session"]?.uintValue == largeToken, "full 64-bit session")

        let server = try FakeBroker()
        server.start()
        let response = try UnixBrokerTransport(socketPath: server.path)
            .exchange(command: .init("health"), requestID: 51)
        require(response["kind"]?.stringValue == "broker-health", "real Unix reply")
        server.close()
        require((server.hello?["command"] as? [String: Any])?["type"] as? String == "hello", "first hello command")
        require(server.hello?["session"] as? UInt64 == 0, "hello session zero")
        require((server.command?["command"] as? [String: Any])?["type"] as? String == "health", "second command")
        require(server.command?["session"] as? UInt64 == largeToken, "command uses server token")
        require(server.command?["request_id"] as? UInt64 == 52, "new request ID")

        // H integration: the same authenticated two-frame Foundation socket
        // returns one exact, scoped, volatile authority status. Its payload
        // does not reveal the persisted source or its true revision.
        let authorityServer = try FakeBroker(response: try fakeSocketResponse(.object(authorityResult)))
        authorityServer.start()
        let authorityReply = try UnixBrokerTransport(socketPath: authorityServer.path)
            .exchange(command: authorityCommand, requestID: 111)
        let receivedStatus = SourceAuthoritySnapshot(authorityReply)
        require(receivedStatus?.brokerInstanceID == 918 && receivedStatus?.authorityEpoch == 8
                && receivedStatus?.learn == true && receivedStatus?.simulate == false,
                "real local Unix IPC H read-only typed status")
        authorityServer.close()
        let submittedAuthority = authorityServer.command?["command"] as? [String: Any]
        require(submittedAuthority.map { Set($0.keys) } == Set(["type", "source_id", "source_revision"])
                && submittedAuthority?["source_id"] as? String == "manual"
                && submittedAuthority?["source_revision"] as? Int == 7,
                "H fake broker received exact scoped query, no extra grants")
        require(authorityReply["source_id"] == nil && authorityReply["source_revision"] == nil,
                "H result never echoes source or persistent revision")

        // Revoked/wrong-source status is represented by all false, without
        // leaking whether a durable source exists or which revision is real.
        let allDenied = JSONValue.object(authorityResult.merging([
            "learn": .bool(false), "recommend": .bool(false), "simulate": .bool(false)
        ]) { _, newer in newer })
        require(SourceAuthoritySnapshot(allDenied)?.learn == false
                && SourceAuthoritySnapshot(allDenied)?.recommend == false
                && SourceAuthoritySnapshot(allDenied)?.simulate == false,
                "H all-denied authority is unambiguously false, not an inferred grant")

        // L/E03: HELLO console-eligible is explicitly NOT a screen unlock or
        // human-presence claim. Foundation must only use the opaque session
        // token to send the command and never surface HELLO as a permission.
        var presentationEpoch = ResponseGeneration()
        let sourceRevisionOne = presentationEpoch.value
        presentationEpoch.invalidate() // source/revision selector changed during IPC
        require(!presentationEpoch.accepts(sourceRevisionOne),
                "late old-source success cannot restore a grant or draft")
        let taskRevisionTwo = presentationEpoch.value
        presentationEpoch.invalidate() // task/context selector changed during IPC
        require(!presentationEpoch.accepts(taskRevisionTwo),
                "late old-task success cannot restore personalized advice")
        require(presentationEpoch.accepts(presentationEpoch.value),
                "fresh UI response generation remains usable")

        let rejectedServer = try FakeBroker(rejectedCommand: "source-recommend-grant-required")
        rejectedServer.start()
        do {
            _ = try UnixBrokerTransport(socketPath: rejectedServer.path).exchange(
                command: Commands.task("advise", task: .debug, context: .ambiguous),
                requestID: 105)
            require(false, "denied fresh-session advice must not be displayed as success")
        } catch BrokerError.serverRejected(let reason) {
            require(reason == "source-recommend-grant-required",
                    "fresh HELLO alone cannot restore a Recommend grant")
        }
        rejectedServer.close()
        require((rejectedServer.command?["command"] as? [String: Any])?["type"] as? String == "advise",
                "Unix broker really rejected scoped advice after a valid HELLO")
        // A new successful technical response is possible after denial, but
        // cannot itself establish any renewed personal authorization.
        let recoveredServer = try FakeBroker(response: [
            "kind": "broker-health", "status": "ready", "live_grants": 0,
            "live_simulation_grants": 0, "console_session": "primary-eligible-at-dispatch-not-unlock-proof",
            "screen_unlock_verified": false, "user_presence_verified": false
        ])
        recoveredServer.start()
        let recoveredHealth = try UnixBrokerTransport(socketPath: recoveredServer.path)
            .exchange(command: Commands.simple("health"), requestID: 107)
        let recoveredText = ResponseSummary.lines(for: recoveredHealth).joined(separator: "\n")
        require(recoveredText.contains("NO acredita pantalla desbloqueada")
                && recoveredHealth["live_grants"]?.uintValue == 0,
                "post-rejection health explicitly denies unlock/presence inference")
        recoveredServer.close()

        let evidenceServer = try FakeBroker(response: [
            "kind": "machine-evidence", "schema_version": 1,
            "scope": "aggregate-read-only", "source": "daemon-get-metrics",
            "available": false, "daemon_available": false,
            "machine_understanding_available": false,
            "reason": "daemon-metrics-unavailable",
            "sample_age_ms": NSNull(), "daemon_epoch": NSNull(),
            "coverage": NSNull(), "self_model": NSNull(),
            "personal_content": false, "action_authority": false,
            "observed_user_benefit": false, "causal_benefit_proven": false
        ])
        evidenceServer.start()
        let evidenceReply = try UnixBrokerTransport(socketPath: evidenceServer.path)
            .exchange(command: Commands.machineEvidence(), requestID: 53)
        require(MachineEvidenceSnapshot(evidenceReply) != nil, "typed offline Unix reply")
        evidenceServer.close()
        let evidenceSent = evidenceServer.command?["command"] as? [String: Any]
        require(evidenceSent?["type"] as? String == "machine-evidence"
                && evidenceSent?.count == 1,
                "mock Unix broker received only read-only no-input command")

        let rehearsalServer = try FakeBroker(response: [
            "kind": "routine-rehearsal",
            "status": "shadow-checked",
            "draft_id": 18_000_000_000_000_000_011 as UInt64,
            "preview_binding": "explicit",
            "environment_simulated": false,
            "real_action_receipt": false
        ])
        rehearsalServer.start()
        let rehearsalReply = try UnixBrokerTransport(socketPath: rehearsalServer.path)
            .exchange(command: bound, requestID: 61)
        require(rehearsalReply["kind"]?.stringValue == "routine-rehearsal",
                "real socket rehearsal result")
        rehearsalServer.close()
        let rehearsalWire = rehearsalServer.command?["command"] as? [String: Any]
        require(rehearsalWire?["type"] as? String == "rehearse-routine",
                "bound command transmitted to broker socket")
        require(rehearsalWire?["draft_id"] as? UInt64 == 18_000_000_000_000_000_011,
                "64-bit draft ID crosses real Unix socket")
        require(rehearsalWire?["task"] as? String == "debug"
                && rehearsalWire?["context"] as? String == "ambiguous",
                "bound rehearsal transmits exact scope")

        let replayServer = try FakeBroker(response: [
            "kind": "synthetic-routine-replay", "status": "shadow-rejected",
            "mode": "synthetic-fixture-only",
            "fixture": "forced-step-failure",
            "draft_id": 18_000_000_000_000_000_011 as UInt64,
            "budget_steps": 2, "steps_considered": 1,
            "synthetic_fixture_replayed": true,
            "environment_simulated": false, "observed_outcome": NSNull(),
            "real_action_receipt": false, "gold_evidence": false,
            "causal_proof": false, "utility_estimate": NSNull()
        ])
        replayServer.start()
        let replayReply = try UnixBrokerTransport(socketPath: replayServer.path)
            .exchange(command: replayCommand, requestID: 81)
        require(replayReply["kind"]?.stringValue == "synthetic-routine-replay",
                "real socket synthetic answer")
        replayServer.close()
        let replayWire = replayServer.command?["command"] as? [String: Any]
        require(replayWire?["type"] as? String == "replay-synthetic-routine"
                && replayWire?["draft_id"] as? UInt64 == 18_000_000_000_000_000_011,
                "real socket transmits explicit bound replay token")
        require(replayWire?["fixture"] as? String == "forced-step-failure"
                && replayWire?["budget_steps"] as? UInt64 == 2
                && replayWire?["cancel_before_step"] as? UInt64 == 2,
                "real socket transmits only typed synthetic replay parameters")

        // Three real local Unix exchanges with a MOCK broker. These are
        // fictional snapshots; they never talk to the daemon or real apps.
        for (index, replyValue, expectedValid) in [
            (0, fullShadowResponse, true),
            (1, cancelledVirtualResponse, true),
            (2, corrupted, false)
        ] {
            let fake = try FakeBroker(response: fakeSocketResponse(replyValue))
            fake.start()
            let reply = try UnixBrokerTransport(socketPath: fake.path)
                .exchange(command: replayCommand, requestID: UInt64(91 + index * 2))
            let summary = ResponseSummary.lines(for: reply).joined(separator: "\n")
            require((ShadowWorldSummary(reply) != nil) == expectedValid,
                    "fake Unix broker shadow metadata passes only valid states")
            require(expectedValid
                    ? summary.contains("MUNDO FICTICIO CERRADO EN MEMORIA")
                    : summary.contains("metadatos de estado o transición inválidos"),
                    "fake Unix reply renders valid virtual states and rejects forged metadata")
            fake.close()
            let sent = fake.command?["command"] as? [String: Any]
            require(sent?["type"] as? String == "replay-synthetic-routine"
                    && sent?["execute"] == nil && sent?["script"] == nil
                    && sent?["shadow_world"] == nil,
                    "fake Unix replay stays the same command with no action or state inputs")
        }

        let bad = try FakeBroker(malformedCommandReply: true)
        bad.start()
        do {
            _ = try UnixBrokerTransport(socketPath: bad.path)
                .exchange(command: .init("health"), requestID: 71)
            require(false, "mismatched IDs must reject")
        } catch BrokerError.mismatchedRequest {
            // Expected: a response cannot be accepted for a different request.
        }
        bad.close()

        let insecure = try FakeBroker()
        require(chmod(insecure.directory.path, 0o755) == 0, "mark directory insecure")
        do {
            _ = try UnixBrokerTransport(socketPath: insecure.path)
                .exchange(command: .init("health"), requestID: 81)
            require(false, "insecure directory must reject")
        } catch BrokerError.unsafeSocket {
            // Expected before connecting, so no server thread is started.
        }
        _ = Darwin.close(insecure.listener)
        try? FileManager.default.removeItem(at: insecure.directory)
        print("PASS: typed grants/trials, E17 bound drafts, W01/W03/W07 fictional state transitions/cancel/fail-closed Unix mock, M01-M08 aggregate evidence, no live effects or causal claims")
    }
}
