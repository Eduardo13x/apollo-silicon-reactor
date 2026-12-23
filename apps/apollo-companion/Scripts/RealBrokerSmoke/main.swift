import Foundation
import ApolloCompanionCore

// The integration harness passes its disposable, user-owned Unix socket path.
// This executable has no GUI, daemon startup, TCC request or external actions.
guard CommandLine.arguments.count >= 3 && CommandLine.arguments.count <= 6 else {
    fputs("Usage: ApolloRealBrokerSmoke <socket-path> <health|machine-evidence|grant|grant-simulation|revoke-simulation|source-authority-status|operation-audit|demonstrate|advise|revoke|forget|trial|routine-preview|synthetic-replay> [source-id/replay-draft-id] [revision/fixture] [budget:1..8]\n", stderr)
    exit(2)
}

let path = CommandLine.arguments[1]
let operation = CommandLine.arguments[2]
let command: BrokerCommand
switch operation {
case "health":
    command = BrokerCommand("health")
case "machine-evidence":
    guard CommandLine.arguments.count == 3 else { exit(2) }
    command = Commands.machineEvidence()
case "grant":
    command = BrokerCommand("grant-source", fields: [
        "source_id": .string("manual"),
        "source_revision": .unsigned(1),
        "learn": .bool(true),
        "recommend": .bool(true)
    ])
case "grant-simulation":
    guard CommandLine.arguments.count == 3 else { exit(2) }
    command = Commands.grantSimulation(source: "manual", revision: 1)
case "revoke-simulation":
    guard CommandLine.arguments.count == 3 else { exit(2) }
    command = Commands.revokeSimulation(source: "manual")
case "source-authority-status":
    guard CommandLine.arguments.count <= 5,
          let revision = CommandLine.arguments.count >= 5
              ? UInt64(CommandLine.arguments[4]) : UInt64(1), revision > 0
    else { exit(2) }
    let source = CommandLine.arguments.count >= 4 ? CommandLine.arguments[3] : "manual"
    guard !source.isEmpty else { exit(2) }
    command = Commands.sourceAuthorityStatus(source: source, revision: revision)
case "operation-audit":
    guard CommandLine.arguments.count == 3 else { exit(2) }
    command = Commands.operationAudit()
case "demonstrate":
    let example = BehaviorExample(
        eventID: 1, sourceID: "manual", sourceRevision: 1, sequence: 1,
        task: .debug, context: .ambiguous, strategy: .gatherEvidence,
        origin: .userDemonstration, feedback: .helpful
    )
    command = BrokerCommand("demonstrate", fields: ["example": example.json])
case "advise":
    command = BrokerCommand("advise", fields: [
        "task": .string("debug"), "context": .string("ambiguous")
    ])
case "revoke":
    command = BrokerCommand("revoke-source", fields: ["source_id": .string("manual")])
case "forget":
    command = BrokerCommand("forget-source", fields: ["source_id": .string("manual")])
case "trial":
    command = BrokerCommand("evaluate-outcome", fields: ["trial_id": .unsigned(999)])
case "routine-preview":
    guard CommandLine.arguments.count == 3 else { exit(2) }
    command = Commands.task("preview-routine", task: .debug, context: .ambiguous)
case "synthetic-replay":
    guard CommandLine.arguments.count >= 4,
          let id = UInt64(CommandLine.arguments[3]), id > 0,
          let fixture = SyntheticFixture(rawValue:
              CommandLine.arguments.count >= 5 ? CommandLine.arguments[4] : "nominal"),
          let options = SyntheticReplayOptions(
              fixture: fixture,
              budgetSteps: CommandLine.arguments.count >= 6
                  ? (Int(CommandLine.arguments[5]) ?? 0) : 8,
              cancelBeforeStep: nil
          )
    else {
        fputs("synthetic-replay requires an explicit positive draft-id, known fixture and budget 1..8\n", stderr)
        exit(2)
    }
    command = BrokerCommand("replay-synthetic-routine", fields: [
        "draft_id": .unsigned(id), "task": .string(WorkTask.debug.rawValue),
        "context": .string(WorkContext.ambiguous.rawValue),
        "fixture": .string(options.fixture.rawValue),
        "budget_steps": .unsigned(UInt64(options.budgetSteps))
    ])
default:
    fputs("Unknown typed command\n", stderr)
    exit(2)
}

do {
    let reply = try UnixBrokerTransport(socketPath: path)
        .exchange(command: command, requestID: UInt64.random(in: 1..<(UInt64.max - 2)))
    if operation == "source-authority-status",
       SourceAuthoritySnapshot(reply) == nil {
        // A read-only status may be answered only with the exact narrow H
        // projection. A structurally accepted IPC reply is not a valid grant.
        throw BrokerError.malformedReply
    }
    let output = try JSONEncoder().encode(reply)
    FileHandle.standardOutput.write(output)
    FileHandle.standardOutput.write(Data([0x0A]))
} catch {
    fputs("BROKER ERROR: \(error.localizedDescription)\n", stderr)
    exit(1)
}
