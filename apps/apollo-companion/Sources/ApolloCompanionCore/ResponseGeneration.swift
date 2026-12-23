import Foundation

/// Marks one native UI selection/authority context. A late broker response
/// cannot restore content for a source, revision or task the user has changed.
/// This is only a presentation guard, never broker authorization.
public struct ResponseGeneration: Sendable {
    public private(set) var value: UInt64 = 1

    public init() {}

    public mutating func invalidate() {
        // All outstanding tickets must become invalid, even on wraparound.
        value = value == UInt64.max ? 1 : value + 1
    }

    public func accepts(_ submitted: UInt64) -> Bool {
        submitted == value
    }
}
