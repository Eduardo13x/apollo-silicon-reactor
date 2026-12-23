import Foundation
import Darwin
import XCTest
import ApolloCompanionCore

/// A real local Unix listener: these tests exercise both lines on the SAME
/// connection; no production broker or daemon is started.
private final class FakeBroker: @unchecked Sendable {
    let directory: URL
    let path: String
    let listener: Int32
    let done = DispatchSemaphore(value: 0)
    let token: UInt64 = 18_000_000_000_000_000_003
    var seenHello: [String: Any]?
    var seenCommand: [String: Any]?
    let response: [String: Any]
    let mismatch: Bool
    let invalidSession: Bool
    let hugeReply: Bool
    let shortened: Bool

    init(response: [String: Any] = ["kind": "broker-health", "status": "ready"],
         mismatch: Bool = false, invalidSession: Bool = false,
         hugeReply: Bool = false, shortened: Bool = false) throws {
        self.response = response
        self.mismatch = mismatch
        self.invalidSession = invalidSession
        self.hugeReply = hugeReply
        self.shortened = shortened
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("ac-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: NSNumber(value: 0o700)])
        path = directory.appendingPathComponent("broker.sock").path
        listener = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard listener >= 0 else { throw BrokerError.unavailable }
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8) + [0]
        let valid = withUnsafeMutableBytes(of: &address.sun_path) { region -> Bool in
            guard bytes.count <= region.count else { return false }
            region.copyBytes(from: bytes)
            return true
        }
        guard valid else { throw BrokerError.unsafeSocket }
        let result = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(listener, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard result == 0, Darwin.listen(listener, 1) == 0 else { throw BrokerError.unavailable }
        _ = chmod(path, 0o600)
    }

    func start() {
        Thread.detachNewThread { [self] in
            defer { done.signal() }
            let fd = Darwin.accept(listener, nil, nil)
            guard fd >= 0 else { return }
            defer { _ = Darwin.close(fd) }
            guard let first = readLine(fd), let parsed = parse(first) else { return }
            seenHello = parsed
            let helloID = parsed["request_id"] as? UInt64 ?? UInt64(parsed["request_id"] as? Int ?? 0)
            let session = invalidSession ? 0 : token
            writeLine(fd, [
                "schema_version": 1, "request_id": helloID, "ok": true,
                "result": ["type": "session", "session": session, "capabilities": ["system-status"]]
            ])
            guard let second = readLine(fd), let command = parse(second) else { return }
            seenCommand = command
            let secondID = command["request_id"] as? UInt64 ?? UInt64(command["request_id"] as? Int ?? 0)
            let receivedResult: [String: Any] = hugeReply
                ? ["payload": String(repeating: "X", count: 40_000)] : response
            let output = [
                "schema_version": 1,
                "request_id": mismatch ? secondID + 1 : secondID,
                "ok": true,
                "result": receivedResult
            ] as [String: Any]
            if shortened {
                _ = "partial".withCString { Darwin.send(fd, $0, 7, 0) }
            } else { writeLine(fd, output) }
        }
    }

    private func parse(_ data: Data) -> [String: Any]? {
        (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
    }

    private func readLine(_ fd: Int32) -> Data? {
        var result = Data()
        while result.count < 65_536 {
            var byte: UInt8 = 0
            guard Darwin.recv(fd, &byte, 1, 0) == 1 else { return nil }
            if byte == 0x0A { return result }
            result.append(byte)
        }
        return nil
    }

    private func writeLine(_ fd: Int32, _ payload: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: payload) else { return }
        var line = data
        line.append(0x0A)
        line.withUnsafeBytes { bytes in
            guard let base = bytes.baseAddress else { return }
            var offset = 0
            while offset < line.count {
                let count = Darwin.send(fd, base.advanced(by: offset), line.count - offset, 0)
                guard count > 0 else { return }
                offset += count
            }
        }
    }

    func close() {
        _ = done.wait(timeout: .now() + .seconds(3))
        _ = Darwin.close(listener)
        try? FileManager.default.removeItem(at: directory)
    }
}

final class UnixSocketTests: XCTestCase {
    func testRealTwoStepHandshakeAndCommandOnOneConnection() throws {
        let server = try FakeBroker()
        server.start()
        defer { server.close() }
        let reply = try UnixBrokerTransport(socketPath: server.path)
            .exchange(command: .init("system-status"), requestID: 101)
        XCTAssertEqual(reply["kind"]?.stringValue, "broker-health")
        XCTAssertEqual(server.seenHello?["session"] as? Int, 0)
        XCTAssertEqual((server.seenHello?["command"] as? [String: Any])?["type"] as? String, "hello")
        XCTAssertEqual((server.seenCommand?["command"] as? [String: Any])?["type"] as? String, "system-status")
        XCTAssertEqual(server.seenCommand?["session"] as? UInt64, server.token)
    }

    func testWrongResponseIDRejected() throws {
        let server = try FakeBroker(mismatch: true)
        server.start()
        defer { server.close() }
        XCTAssertThrowsError(try UnixBrokerTransport(socketPath: server.path)
            .exchange(command: .init("health"), requestID: 9)) {
            XCTAssertEqual($0 as? BrokerError, .mismatchedRequest)
        }
    }

    func testInvalidHelloSessionDenied() throws {
        let server = try FakeBroker(invalidSession: true)
        server.start()
        defer { server.close() }
        XCTAssertThrowsError(try UnixBrokerTransport(socketPath: server.path)
            .exchange(command: .init("health"), requestID: 9)) {
            XCTAssertEqual($0 as? BrokerError, .invalidSession)
        }
    }

    func testOversizedReplyRejected() throws {
        let server = try FakeBroker(hugeReply: true)
        server.start()
        defer { server.close() }
        XCTAssertThrowsError(try UnixBrokerTransport(socketPath: server.path)
            .exchange(command: .init("health"), requestID: 9)) {
            XCTAssertEqual($0 as? BrokerError, .oversizedReply)
        }
    }

    func testTruncatedReplyRejected() throws {
        let server = try FakeBroker(shortened: true)
        server.start()
        defer { server.close() }
        XCTAssertThrowsError(try UnixBrokerTransport(socketPath: server.path)
            .exchange(command: .init("health"), requestID: 9)) {
            XCTAssertEqual($0 as? BrokerError, .disconnected)
        }
    }

    func testSocketWithWrongDirectoryPermissionsRejectedBeforeConnect() throws {
        let server = try FakeBroker()
        _ = chmod(server.directory.path, 0o755)
        defer { server.close() }
        XCTAssertThrowsError(try UnixBrokerTransport(socketPath: server.path)
            .exchange(command: .init("health"), requestID: 9)) {
            XCTAssertEqual($0 as? BrokerError, .unsafeSocket)
        }
    }
}
