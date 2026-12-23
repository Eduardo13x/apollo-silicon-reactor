import Foundation
import XCTest
import ApolloCompanionCore

final class ProtocolTests: XCTestCase {
    func testHelloAndTaggedCommandAreExactlyVersionOne() throws {
        let hello = BrokerRequest(id: 17, session: 0, command: .init("hello"))
        let data = try JSONEncoder().encode(hello)
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        XCTAssertEqual(object["schema_version"] as? Int, 1)
        XCTAssertEqual(object["request_id"] as? Int, 17)
        XCTAssertEqual(object["session"] as? Int, 0)
        XCTAssertEqual((object["command"] as? [String: Any])?["type"] as? String, "hello")

        let grant = Commands.grant(source: "manual", revision: 3, learn: true, recommend: false)
        let encoded = try JSONEncoder().encode(grant)
        let fields = try XCTUnwrap(JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        XCTAssertEqual(fields["type"] as? String, "grant-source")
        XCTAssertEqual(fields["source_revision"] as? Int, 3)
        XCTAssertEqual(fields["learn"] as? Bool, true)
        XCTAssertEqual(fields["recommend"] as? Bool, false)
        XCTAssertNil(fields["payload"])
        XCTAssertNil(fields["execute"])
    }

    func testCorrectionAndClearUseDifferentShapes() throws {
        let correction = BehaviorCorrection(sourceID: "manual", sourceRevision: 1,
                                             task: .debug, context: .ambiguous,
                                             strategy: .gatherEvidence, kind: "avoid")
        let apply = try XCTUnwrap(try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(Commands.correct(correction))) as? [String: Any])
        XCTAssertNotNil(apply["correction"])
        let clear = try XCTUnwrap(try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(Commands.correct(correction, clear: true))) as? [String: Any])
        XCTAssertNil(clear["correction"])
        XCTAssertEqual(clear["source_id"] as? String, "manual")
        XCTAssertEqual(clear["strategy"] as? String, "gather-evidence")
        XCTAssertNil(clear["kind"])
    }

    func testSimulationAuthorityAndAuditCommandsHaveExactFields() throws {
        let grant = try XCTUnwrap(try JSONSerialization.jsonObject(with:
            JSONEncoder().encode(Commands.grantSimulation(source: "manual", revision: 7))) as? [String: Any])
        XCTAssertEqual(Set(grant.keys), Set(["type", "source_id", "source_revision"]))
        XCTAssertEqual(grant["type"] as? String, "grant-simulation")
        XCTAssertEqual(grant["source_revision"] as? Int, 7)
        XCTAssertNil(grant["execute"])
        XCTAssertNil(grant["recommend"])

        let revoke = try XCTUnwrap(try JSONSerialization.jsonObject(with:
            JSONEncoder().encode(Commands.revokeSimulation(source: "manual"))) as? [String: Any])
        XCTAssertEqual(Set(revoke.keys), Set(["type", "source_id"]))
        XCTAssertEqual(revoke["type"] as? String, "revoke-simulation")
        let audit = try XCTUnwrap(try JSONSerialization.jsonObject(with:
            JSONEncoder().encode(Commands.operationAudit())) as? [String: Any])
        XCTAssertEqual(audit as NSDictionary, ["type": "operation-audit"] as NSDictionary)
    }

    func testHReadOnlyAuthorityQueryAndStrictScopeFreeResponse() throws {
        let command = Commands.sourceAuthorityStatus(source: "manual", revision: 18)
        let fields = try XCTUnwrap(JSONSerialization.jsonObject(
            with: JSONEncoder().encode(command)) as? [String: Any])
        XCTAssertEqual(Set(fields.keys), Set(["type", "source_id", "source_revision"]))
        XCTAssertEqual(fields["type"] as? String, "source-authority-status")
        XCTAssertEqual(fields["source_id"] as? String, "manual")
        XCTAssertEqual(fields["source_revision"] as? Int, 18)
        XCTAssertNil(fields["execute"])
        XCTAssertNil(fields["learn"])
        XCTAssertNil(fields["grant"])

        let status: [String: JSONValue] = [
            "type": .string("source-authority-status"),
            "broker_instance_id": .unsigned(9002), "authority_epoch": .unsigned(4),
            "learn": .bool(false), "recommend": .bool(true), "simulate": .bool(false),
            "execute": .bool(false), "volatile": .bool(true),
            "os_user_presence_verified": .bool(false)
        ]
        let snapshot = try XCTUnwrap(SourceAuthoritySnapshot(.object(status)))
        XCTAssertEqual(snapshot.brokerInstanceID, 9002)
        XCTAssertEqual(snapshot.authorityEpoch, 4)
        XCTAssertFalse(snapshot.learn)
        XCTAssertTrue(snapshot.recommend)
        XCTAssertFalse(snapshot.simulate)
        XCTAssertTrue(snapshot.lines.joined().contains("instante de consulta"))
        XCTAssertFalse(snapshot.lines.joined().contains("desbloqueada y verificada"))

        var withReceipt = status
        withReceipt["operation_receipt"] = .object(["broker_instance_id": .unsigned(9002)])
        XCTAssertNotNil(SourceAuthoritySnapshot(.object(withReceipt)))

        for (field, invalid) in [
            ("type", JSONValue.string("source-grant")),
            ("learn", .string("true")),
            ("recommend", .null),
            ("simulate", .unsigned(1)),
            ("execute", .bool(true)),
            ("volatile", .bool(false)),
            ("os_user_presence_verified", .bool(true)),
            ("broker_instance_id", .string("9002")),
            ("authority_epoch", .number(-1))
        ] {
            var corrupted = status
            corrupted[field] = invalid
            XCTAssertNil(SourceAuthoritySnapshot(.object(corrupted)), "must reject \(field)")
        }
        for missing in status.keys {
            var incomplete = status
            incomplete.removeValue(forKey: missing)
            XCTAssertNil(SourceAuthoritySnapshot(.object(incomplete)), "missing \(missing)")
        }
        for forbidden in ["source_id", "source_revision", "stored_examples", "durable", "approved_by_os"] {
            var leaked = status
            leaked[forbidden] = .string("private")
            XCTAssertNil(SourceAuthoritySnapshot(.object(leaked)), "reject extra \(forbidden)")
        }
        XCTAssertNil(SourceAuthoritySnapshot(.object(["type": .string("source-authority-status")])))
        XCTAssertTrue(ResponseSummary.lines(for: .object(["type": .string("source-authority-status")]))
            .joined().contains("incompatible"))
    }

    func testEnvelopeReceiptAndBoundedVolatileAuditArePresentedWithoutPresenceClaim() throws {
        let receipt: JSONValue = .object([
            "broker_instance_id": .unsigned(902), "sequence": .unsigned(1),
            "request_id": .unsigned(17), "operation": .string("grant-simulation"),
            "decision": .string("accepted"), "effect": .string("volatile-grant-only"),
            "durable_commit": .string("not-applicable"), "verified_user_presence": .bool(false),
            "real_action_receipt": .bool(false), "causal_proof": .bool(false)
        ])
        let raw: JSONValue = .object([
            "kind": .string("simulation-grant"), "operation_receipt": receipt
        ])
        let reply = try JSONDecoder().decode(BrokerReply.self, from: Data("""
        {"schema_version":1,"request_id":17,"ok":true,"result":{"kind":"simulation-grant"},
         "operation_receipt":{"broker_instance_id":902,"sequence":1,"request_id":17,
         "operation":"grant-simulation","decision":"accepted","effect":"volatile-grant-only",
         "durable_commit":"not-applicable","verified_user_presence":false,"real_action_receipt":false,"causal_proof":false}}
        """.utf8))
        XCTAssertEqual(try reply.verify(requestID: 17), raw)
        let lines = ResponseSummary.lines(for: raw).joined(separator: "\n")
        XCTAssertTrue(lines.contains("Recibo de decisión"))
        XCTAssertTrue(lines.contains("escritura duradera: no aplica"))
        XCTAssertTrue(lines.contains("no acredita presencia humana"))

        let audit = JSONValue.object([
            "kind": .string("operation-audit"), "broker_instance_id": .unsigned(902),
            "volatile": .bool(true), "durable": .bool(false),
            "tamper_evident": .bool(false), "user_presence_verified": .bool(false),
            "observed_effect_verified": .bool(false), "core_decision_id": .bool(false),
            "entries": .array([receipt])
        ])
        XCTAssertTrue(ResponseSummary.lines(for: audit).joined().contains("1 decisiones"))
        XCTAssertTrue(ResponseSummary.lines(for: audit).joined().contains("se pierde al reiniciar"))
        let excessive = JSONValue.object([
            "kind": .string("operation-audit"), "broker_instance_id": .unsigned(902),
            "volatile": .bool(true), "durable": .bool(false),
            "tamper_evident": .bool(false), "user_presence_verified": .bool(false),
            "observed_effect_verified": .bool(false), "core_decision_id": .bool(false),
            "entries": .array(Array(repeating: receipt, count: 33))
        ])
        XCTAssertTrue(ResponseSummary.lines(for: excessive).joined().contains("incompatible o excesiva"))
        var spoofed = receipt.objectValue!
        spoofed["verified_user_presence"] = .bool(true)
        XCTAssertTrue(OperationAuditSummary.receiptLines(.object(spoofed)).joined().contains("incompatible"))
    }

    func testTypedExampleAndTrialEvaluationAreNotActions() throws {
        let example = BehaviorExample(eventID: 2, sourceID: "manual", sourceRevision: 1,
                                      sequence: 2, task: .review, context: .collaborative,
                                      strategy: .consult, origin: .apolloSuggested, feedback: .unknown)
        let command = try XCTUnwrap(try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(Commands.demonstrate(example))) as? [String: Any])
        let payload = try XCTUnwrap(command["example"] as? [String: Any])
        XCTAssertEqual(payload["origin"] as? String, "apollo-suggested")
        XCTAssertEqual(payload["task"] as? String, "review")

        let trial = TrialContract(trialID: 1, sourceID: "manual", sourceRevision: 1,
                                  task: .debug, context: .ambiguous, metric: .durationMs,
                                  minimumPracticalGain: 100, registeredAtNs: 25)
        let trialCommand = try XCTUnwrap(try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(Commands.registerTrial(trial))) as? [String: Any])
        let trialFields = try XCTUnwrap(trialCommand["contract"] as? [String: Any])
        XCTAssertEqual(trialFields["metric"] as? String, "duration-ms")
        XCTAssertEqual(trialFields["direction"] as? String, "lower-is-better")
        let outcome = TrialOutcome(outcomeID: 1, episodeID: 2, trialID: 1,
                                   sourceID: "manual", sourceRevision: 1,
                                   sequence: 1, observedAtNs: 30,
                                   task: .debug, context: .ambiguous, arm: .manual, value: 1500)
        let outcomeCommand = try XCTUnwrap(try JSONSerialization.jsonObject(
            with: JSONEncoder().encode(Commands.recordOutcome(outcome))) as? [String: Any])
        let observed = try XCTUnwrap(outcomeCommand["outcome"] as? [String: Any])
        XCTAssertEqual(observed["origin"] as? String, "user-reported")
        XCTAssertNil(observed["simulation"])
    }

    func testUInt64SessionAndUnknownFutureVersionAreNotTruncated() throws {
        let token: UInt64 = 18_000_000_000_000_000_001
        let encoded = try JSONEncoder().encode(JSONValue.object(["session": .unsigned(token)]))
        let decoded = try JSONDecoder().decode(JSONValue.self, from: encoded)
        XCTAssertEqual(decoded["session"]?.uintValue, token)

        let reply = """
        {"schema_version":2,"request_id":17,"ok":true,"result":{"type":"session","session":8}}
        """
        let parsed = try JSONDecoder().decode(BrokerReply.self, from: Data(reply.utf8))
        XCTAssertThrowsError(try parsed.verify(requestID: 17)) { error in
            XCTAssertEqual(error as? BrokerError, .incompatibleVersion)
        }
        XCTAssertThrowsError(try parsed.verify(requestID: 18)) { error in
            XCTAssertEqual(error as? BrokerError, .incompatibleVersion)
        }
    }

    func testReplyRequestIDAndRejectionAreVerified() throws {
        let badID = try JSONDecoder().decode(BrokerReply.self, from: Data(
            #"{"schema_version":1,"request_id":2,"ok":true,"result":{"kind":"broker-health"}}"#.utf8))
        XCTAssertThrowsError(try badID.verify(requestID: 1)) {
            XCTAssertEqual($0 as? BrokerError, .mismatchedRequest)
        }
        let rejection = try JSONDecoder().decode(BrokerReply.self, from: Data(
            #"{"schema_version":1,"request_id":1,"ok":false,"error":"source-grant-rejected"}"#.utf8))
        XCTAssertThrowsError(try rejection.verify(requestID: 1)) {
            XCTAssertEqual($0 as? BrokerError, .serverRejected("source-grant-rejected"))
        }
    }

    func testConsoleHelloMetadataIsNotAnUnlockOrPresenceAttestation() throws {
        let reply = try JSONDecoder().decode(BrokerReply.self, from: Data("""
        {"schema_version":1,"request_id":23,"ok":true,
         "result":{"type":"session","session":123,
                   "console_eligibility":"primary-quartz-session-not-screen-unlock",
                   "screen_unlock_verified":false,"mutations":"user-presence-not-verified"}}
        """.utf8))
        let hello = try reply.verify(requestID: 23)
        XCTAssertEqual(hello["screen_unlock_verified"]?.boolValue, false)
        XCTAssertEqual(hello["console_eligibility"]?.stringValue,
                       "primary-quartz-session-not-screen-unlock")
        let text = ResponseSummary.lines(for: hello).joined(separator: "\n")
        XCTAssertFalse(text.contains("Presencia humana verificada"))
        XCTAssertFalse(text.contains("Pantalla desbloqueada"))
        let health = JSONValue.object([
            "kind": .string("broker-health"), "status": .string("ready"),
            "live_grants": .unsigned(0),
            "console_session": .string("primary-eligible-at-dispatch-not-unlock-proof"),
            "screen_unlock_verified": .bool(false), "user_presence_verified": .bool(false)
        ])
        XCTAssertTrue(ResponseSummary.lines(for: health).joined().contains(
            "NO acredita pantalla desbloqueada ni presencia"))
    }

    func testLateSelectionResultsAndDeniedOperationReceiptCannotReauthorize() throws {
        var generation = ResponseGeneration()
        let submittedForOldSource = generation.value
        generation.invalidate()
        XCTAssertFalse(generation.accepts(submittedForOldSource))
        let submittedForOldTask = generation.value
        generation.invalidate()
        XCTAssertFalse(generation.accepts(submittedForOldTask))
        XCTAssertTrue(generation.accepts(generation.value))

        // A denied command may carry an audit receipt, but it must never
        // produce a success result containing an old grant/provenance payload.
        let denied = try JSONDecoder().decode(BrokerReply.self, from: Data("""
        {"schema_version":1,"request_id":27,"ok":false,
         "error":"source-recommend-grant-required",
         "operation_receipt":{"broker_instance_id":2,"sequence":1,"request_id":27,
            "operation":"advise","decision":"rejected","effect":"none-confirmed",
            "durable_commit":"not-committed","verified_user_presence":false,
            "real_action_receipt":false,"causal_proof":false}}
        """.utf8))
        XCTAssertThrowsError(try denied.verify(requestID: 27)) { error in
            XCTAssertEqual(error as? BrokerError,
                           .serverRejected("source-recommend-grant-required"))
        }
    }

    func testUnavailableBrokerNeverCreatesASession() {
        let path = FileManager.default.temporaryDirectory
            .appendingPathComponent("nonexistent-apollo-\(UUID().uuidString)/missing.sock").path
        XCTAssertThrowsError(try UnixBrokerTransport(socketPath: path)
            .exchange(command: .init("system-status"), requestID: 1))
    }
}
