import Foundation
import Darwin

/// A single request opens a new connection. Both hello and its command are
/// exchanged on that same socket, never over independent connections.
public struct UnixBrokerTransport: Sendable {
    public let socketPath: String

    public init(socketPath: String = BrokerProtocol.socketPath) {
        self.socketPath = socketPath
    }

    public func exchange(command: BrokerCommand, requestID: UInt64) throws -> JSONValue {
        guard requestID > 0 && requestID < UInt64.max else { throw BrokerError.mismatchedRequest }
        try validateLocalSocket()
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw BrokerError.unavailable }
        defer { _ = Darwin.close(fd) }

        var timeout = timeval(tv_sec: BrokerProtocol.timeoutSeconds, tv_usec: 0)
        _ = withUnsafePointer(to: &timeout) {
            Darwin.setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, $0, socklen_t(MemoryLayout<timeval>.size))
        }
        _ = withUnsafePointer(to: &timeout) {
            Darwin.setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, $0, socklen_t(MemoryLayout<timeval>.size))
        }
        var noSigpipe: Int32 = 1
        _ = withUnsafePointer(to: &noSigpipe) {
            Darwin.setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, $0, socklen_t(MemoryLayout<Int32>.size))
        }

        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = Array(socketPath.utf8) + [0]
        let addressFits = withUnsafeMutableBytes(of: &address.sun_path) { bytes -> Bool in
            guard pathBytes.count <= bytes.count else { return false }
            bytes.copyBytes(from: pathBytes)
            return true
        }
        guard addressFits else { throw BrokerError.unsafeSocket }

        let connected = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard connected == 0 else { throw mapSocketError() }

        var peer: uid_t = 0
        var group: gid_t = 0
        guard Darwin.getpeereid(fd, &peer, &group) == 0,
              peer == Darwin.geteuid() else { throw BrokerError.permissionDenied }

        // The complete two-frame exchange shares one deadline; a peer cannot
        // extend a connection indefinitely by trickling a byte every 1.9s.
        let deadlineNs = DispatchTime.now().uptimeNanoseconds
            &+ UInt64(BrokerProtocol.timeoutSeconds) * 1_000_000_000
        try send(fd: fd, request: BrokerRequest(id: requestID, session: 0, command: BrokerCommand("hello")),
                 deadlineNs: deadlineNs)
        let helloResult = try receive(fd: fd, requestID: requestID, deadlineNs: deadlineNs)
        guard helloResult["type"]?.stringValue == "session",
              let session = helloResult["session"]?.uintValue, session > 0 else {
            throw BrokerError.invalidSession
        }
        // A fresh connection and a new positive request_id for every command.
        try send(fd: fd, request: BrokerRequest(id: requestID + 1, session: session, command: command),
                 deadlineNs: deadlineNs)
        return try receive(fd: fd, requestID: requestID + 1, deadlineNs: deadlineNs)
    }

    private func validateLocalSocket() throws {
        let parent = (socketPath as NSString).deletingLastPathComponent
        var parentInfo = stat()
        guard lstat(parent, &parentInfo) == 0 else {
            if errno == ENOENT { throw BrokerError.unavailable }
            throw BrokerError.unsafeSocket
        }
        guard parentInfo.st_uid == Darwin.geteuid(),
              parentInfo.st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR),
              parentInfo.st_mode & 0o077 == 0 else { throw BrokerError.unsafeSocket }
        var socketInfo = stat()
        guard lstat(socketPath, &socketInfo) == 0 else { throw BrokerError.unavailable }
        guard socketInfo.st_uid == Darwin.geteuid(),
              socketInfo.st_mode & mode_t(S_IFMT) == mode_t(S_IFSOCK),
              socketInfo.st_mode & 0o077 == 0 else { throw BrokerError.unsafeSocket }
    }

    private func waitForSocket(fd: Int32, event: Int16, deadlineNs: UInt64) throws {
        while true {
            let now = DispatchTime.now().uptimeNanoseconds
            guard now < deadlineNs else { throw BrokerError.timeout }
            let remainingMs = Int32(min((deadlineNs - now + 999_999) / 1_000_000, UInt64(Int32.max)))
            var pollInfo = pollfd(fd: fd, events: event, revents: 0)
            let status = Darwin.poll(&pollInfo, 1, remainingMs)
            if status > 0 {
                if pollInfo.revents & Int16(POLLNVAL) != 0 { throw BrokerError.disconnected }
                return
            }
            if status == 0 { throw BrokerError.timeout }
            if errno != EINTR { throw mapSocketError() }
        }
    }

    private func send(fd: Int32, request: BrokerRequest, deadlineNs: UInt64) throws {
        let encoded: Data
        do { encoded = try JSONEncoder().encode(request) }
        catch { throw BrokerError.oversizedRequest }
        guard !encoded.isEmpty, encoded.count + 1 <= BrokerProtocol.maxRequestBytes else {
            throw BrokerError.oversizedRequest
        }
        var line = encoded
        line.append(0x0A)
        try line.withUnsafeBytes { rawBuffer in
            guard let base = rawBuffer.baseAddress else { throw BrokerError.malformedReply }
            var sent = 0
            while sent < line.count {
                try waitForSocket(fd: fd, event: Int16(POLLOUT), deadlineNs: deadlineNs)
                let count = Darwin.send(fd, base.advanced(by: sent), line.count - sent, 0)
                if count > 0 { sent += count }
                else if count < 0 && errno == EINTR { continue }
                else { throw mapSocketError() }
            }
        }
    }

    private func receive(fd: Int32, requestID: UInt64, deadlineNs: UInt64) throws -> JSONValue {
        var data = Data()
        while data.count <= BrokerProtocol.maxReplyBytes {
            try waitForSocket(fd: fd, event: Int16(POLLIN), deadlineNs: deadlineNs)
            var buffer = [UInt8](repeating: 0, count: 4 * 1024)
            let received = Darwin.recv(fd, &buffer, buffer.count, 0)
            if received > 0 {
                let bytes = Array(buffer.prefix(received))
                if let newline = bytes.firstIndex(of: 0x0A) {
                    guard newline == bytes.count - 1 else { throw BrokerError.malformedReply }
                    guard data.count + newline <= BrokerProtocol.maxReplyBytes else {
                        throw BrokerError.oversizedReply
                    }
                    data.append(contentsOf: bytes.prefix(newline))
                    guard !data.isEmpty else { throw BrokerError.malformedReply }
                    do {
                        return try JSONDecoder().decode(BrokerReply.self, from: data)
                            .verify(requestID: requestID)
                    } catch let error as BrokerError {
                        throw error
                    } catch { throw BrokerError.malformedReply }
                }
                guard data.count + bytes.count <= BrokerProtocol.maxReplyBytes else {
                    throw BrokerError.oversizedReply
                }
                data.append(contentsOf: bytes)
            } else if received == 0 { throw BrokerError.disconnected }
            else if errno != EINTR { throw mapSocketError() }
        }
        throw BrokerError.oversizedReply
    }

    private func mapSocketError() -> BrokerError {
        switch errno {
        case EAGAIN, EWOULDBLOCK, ETIMEDOUT: return .timeout
        case EACCES, EPERM: return .permissionDenied
        case ENOENT, ECONNREFUSED: return .unavailable
        default: return .disconnected
        }
    }
}

/// Isolation boundary: the UI never sends raw daemon requests.
public actor CompanionClient {
    private let transport: UnixBrokerTransport
    // Broker deduplicates request IDs across connections. A random process
    // starting point prevents an app restart or second client from replaying
    // deterministic IDs 1,3,5 against the still-running broker.
    private var nextID: UInt64

    public init(socketPath: String = BrokerProtocol.socketPath) {
        self.transport = UnixBrokerTransport(socketPath: socketPath)
        self.nextID = UInt64.random(in: 1...(UInt64.max - 3))
    }

    public func call(_ command: BrokerCommand) async throws -> JSONValue {
        let id = nextID
        nextID = (nextID >= UInt64.max - 3)
            ? UInt64.random(in: 1...(UInt64.max - 3))
            : nextID + 2
        let transport = self.transport
        // Synchronous BSD sockets never block the main actor or the actor's executor.
        return try await Task.detached(priority: .userInitiated) {
            try transport.exchange(command: command, requestID: id)
        }.value
    }
}
