import Foundation

/// The selection is local UI state, never a source of action authority.
public struct RoutineScope: Equatable, Sendable {
    public let task: String
    public let context: String

    public init(task: String, context: String) {
        self.task = task
        self.context = context
    }
}

/// A transient server-issued draft handle. Never serialized or persisted.
public struct RoutineBinding: Equatable, Sendable {
    public let draftID: UInt64
    public let revision: UInt64
    public let scope: RoutineScope
    public let expiresAtNanoseconds: UInt64

    public init?(preview: JSONValue, scope: RoutineScope, now: UInt64) {
        guard preview["kind"]?.stringValue == "routine-preview",
              preview["status"]?.stringValue == "ready",
              preview["available"]?.boolValue == true,
              preview["preview_binding"]?.stringValue == "explicit",
              let id = preview["draft_id"]?.uintValue, id > 0,
              let revision = preview["draft_revision"]?.uintValue, revision > 0,
              let seconds = preview["expires_in_seconds"]?.uintValue, (1...60).contains(seconds),
              preview["task"]?.stringValue == scope.task,
              preview["context"]?.stringValue == scope.context,
              let steps = preview["typed_steps"]?.arrayValue,
              !steps.isEmpty, steps.count <= 8,
              steps.enumerated().allSatisfy({ offset, step in
                  guard step["index"]?.uintValue == UInt64(offset + 1),
                        let kind = step["kind"]?.stringValue,
                        ["imitation", "alternative-hypothesis"].contains(kind),
                        let strategy = step["strategy"]?.stringValue, !strategy.isEmpty,
                        let basis = step["basis"]?.stringValue, !basis.isEmpty,
                        let evidence = step["evidence_ids"]?.arrayValue,
                        evidence.count <= 8,
                        evidence.allSatisfy({ $0.uintValue != nil })
                  else { return false }
                  return step["execution_available"]?.boolValue != true
                      && step["estimated_effect"]?.stringValue != "real"
              })
        else { return nil }
        self.draftID = id
        self.revision = revision
        self.scope = scope
        self.expiresAtNanoseconds = now &+ seconds * 1_000_000_000
    }

    public func isCurrent(scope: RoutineScope, now: UInt64) -> Bool {
        self.scope == scope && now < expiresAtNanoseconds
    }
}

/// One screen/session's ephemeral binding. Mutation, scope change, expiry and
/// broker loss eliminate the old ID; legacy clients remain able to rehearse
/// without draft_id, explicitly as an *unbound* structural rehearsal.
public struct RoutineSession: Sendable {
    public private(set) var selectedScope: RoutineScope?
    public private(set) var binding: RoutineBinding?

    public init() {}

    @discardableResult
    public mutating func select(_ scope: RoutineScope) -> Bool {
        if selectedScope == scope { return false }
        selectedScope = scope
        binding = nil
        return true
    }

    public mutating func invalidate() { binding = nil }

    @discardableResult
    public mutating func acceptPreview(_ result: JSONValue, scope: RoutineScope,
                                       now: UInt64 = DispatchTime.now().uptimeNanoseconds) -> Bool {
        guard selectedScope == scope else { return false }
        binding = RoutineBinding(preview: result, scope: scope, now: now)
        return binding != nil
    }

    public func rehearsalCommand(scope: RoutineScope,
                                 now: UInt64 = DispatchTime.now().uptimeNanoseconds) -> BrokerCommand {
        let id = binding.flatMap { $0.isCurrent(scope: scope, now: now) ? $0.draftID : nil }
        return Commands.rehearse(task: scope.task, context: scope.context, draftID: id)
    }
}
