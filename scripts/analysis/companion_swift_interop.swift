// Executable cross-language fixture: real Swift Foundation client -> real Rust
// Apollo Companion user broker on a disposable HOME. No root or GUI involved.
import Foundation
import ApolloCompanionCore

@main
struct CompanionSwiftInterop {
    static func main() throws {
        guard let path = ProcessInfo.processInfo.environment["APOLLO_COMPANION_SOCKET"] else {
            fatalError("Temporary broker socket is required")
        }
        let client = UnixBrokerTransport(socketPath: path)
        var nextRequest = UInt64.random(in: 1...(UInt64.max - 64))
        func exchange(_ command: BrokerCommand) throws -> JSONValue {
            defer { nextRequest += 2 }
            return try client.exchange(command: command, requestID: nextRequest)
        }
        let health = try exchange(Commands.simple("health"))
        precondition(health["status"]?.stringValue == "ready", "broker health")
        let source = "swift-e2e"
        let granted = try exchange(Commands.grant(source: source, revision: 1, learn: true, recommend: true))
        precondition(granted["kind"]?.stringValue == "source-grant", "explicit source grant")
        let demonstration = BehaviorExample(
            eventID: 401, sourceID: source, sourceRevision: 1, sequence: 1,
            task: .debug, context: .ambiguous, strategy: .gatherEvidence,
            origin: .userDemonstration, feedback: .helpful)
        let accepted = try exchange(Commands.demonstrate(demonstration))
        precondition(accepted["kind"]?.stringValue == "demonstration-recorded", "demonstration")
        let advice = try exchange(Commands.task("advise", task: .debug, context: .ambiguous))
        precondition(
            advice["advice"]?["imitation"]?["strategy"]?.stringValue == "gather-evidence",
            "observed strategy imitation")
        let trial = TrialContract(
            trialID: 711, sourceID: source, sourceRevision: 1,
            task: .debug, context: .ambiguous,
            metric: .durationMs, minimumPracticalGain: 30,
            registeredAtNs: 10)
        _ = try exchange(Commands.registerTrial(trial))
        for (index, item) in [
            (OutcomeArm.manual, 300.0),
            (OutcomeArm.manual, 290.0),
            (OutcomeArm.advisory, 215.0),
            (OutcomeArm.advisory, 205.0)
        ].enumerated() {
            let reported = TrialOutcome(
                outcomeID: UInt64(1000 + index), episodeID: UInt64(2000 + index),
                trialID: 711, sourceID: source, sourceRevision: 1,
                sequence: UInt64(index + 1), observedAtNs: UInt64(20 + index * 10),
                task: .debug, context: .ambiguous,
                arm: item.0, value: item.1)
            _ = try exchange(Commands.recordOutcome(reported))
        }
        let evaluation = try exchange(Commands.evaluateTrial(711))
        precondition(evaluation["causal_proof"]?.boolValue == false, "no causal authority")
        precondition(evaluation["evaluation"]?["manual"]?["count"]?.uintValue == 2, "manual count")
        precondition(evaluation["evaluation"]?["advisory"]?["count"]?.uintValue == 2, "advisory count")
        _ = try exchange(Commands.source("revoke-source", source: source))
        do {
            _ = try exchange(Commands.evaluateTrial(711))
            fatalError("revoked source must not expose personal evaluation")
        } catch BrokerError.serverRejected(let code) {
            precondition(code == "source-recommend-grant-required", "revocation source scope")
        }
        _ = try exchange(Commands.source("forget-source", source: source))
        print("SWIFT-RUST-E2E PASS: UID socket, typed grant, demonstration, advice, preregistered trial, 4 reports, revoked evaluation denied, forget")
    }
}
