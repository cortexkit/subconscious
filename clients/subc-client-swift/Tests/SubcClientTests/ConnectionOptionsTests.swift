import Darwin
import Foundation
import XCTest
@testable import SubcClient

private enum FakeDaemonError: Error {
    case systemCall(String, Int32)
    case badMessage
}

private let testKey = Data(repeating: 0xab, count: MIN_KEY_LEN)
private let testDaemonId = Data(repeating: 0x11, count: DAEMON_ID_LEN)

private func requireSuccess(_ result: Int32, _ name: String) throws {
    if result != 0 { throw FakeDaemonError.systemCall(name, errno) }
}

private func writeConnectionFile(_ url: URL, host: String, port: UInt16, key: Data = testKey) throws {
    let json: [String: Any] = [
        "schema": SCHEMA_VERSION,
        "endpoints": [["host": host, "port": Int(port)]],
        "key": Array(key),
        "daemon_id": Array(testDaemonId),
    ]
    try JSONSerialization.data(withJSONObject: json).write(to: url, options: .atomic)
    try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
}

private func listenOnLoopback(ipv6: Bool) throws -> (fd: Int32, port: UInt16) {
    let fd = socket(ipv6 ? AF_INET6 : AF_INET, SOCK_STREAM, 0)
    guard fd >= 0 else { throw FakeDaemonError.systemCall("socket", errno) }
    do {
        func bindAndReadPort<T>(_ address: inout T, port: (T) -> UInt16) throws -> UInt16 {
            var size = socklen_t(MemoryLayout<T>.size)
            try withUnsafeMutablePointer(to: &address) {
                try $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    try requireSuccess(Darwin.bind(fd, $0, size), "bind")
                    try requireSuccess(Darwin.getsockname(fd, $0, &size), "getsockname")
                }
            }
            return UInt16(bigEndian: port(address))
        }

        let port: UInt16
        if ipv6 {
            var address = sockaddr_in6()
            address.sin6_len = UInt8(MemoryLayout<sockaddr_in6>.size)
            address.sin6_family = sa_family_t(AF_INET6)
            address.sin6_addr = in6addr_loopback
            port = try bindAndReadPort(&address, port: { $0.sin6_port })
        } else {
            var address = sockaddr_in()
            address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
            address.sin_family = sa_family_t(AF_INET)
            address.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
            port = try bindAndReadPort(&address, port: { $0.sin_port })
        }
        try requireSuccess(Darwin.listen(fd, 1), "listen")
        return (fd, port)
    } catch {
        Darwin.close(fd)
        throw error
    }
}

private func capTestIO(_ fd: Int32, option: Int32) throws {
    var timeout = timeval(tv_sec: 3, tv_usec: 0)
    try requireSuccess(setsockopt(fd, SOL_SOCKET, option, &timeout, socklen_t(MemoryLayout<timeval>.size)), "setsockopt(timeout)")
}

private func authenticatePeer(_ peer: POSIXTransport, beforeProof: () -> Void = {}) throws {
    func authMessage() throws -> [String: Any] {
        let prefix = try peer.readExact(4)
        let length = prefix.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self) }.littleEndian
        guard length <= MAX_AUTH_MESSAGE_LEN,
              let body = try JSONSerialization.jsonObject(with: peer.readExact(Int(length))) as? [String: Any]
        else { throw FakeDaemonError.badMessage }
        return body
    }

    let hello = try authMessage()
    let clientNonce = Data(try XCTUnwrap(hello["client_nonce"] as? [UInt8]))
    let serverNonce = Data(repeating: 0x22, count: NONCE_LEN)
    let proof = computeProof(key: testKey, domain: SERVER_PROOF_DOMAIN, clientNonce: clientNonce,
                             serverNonce: serverNonce, daemonId: testDaemonId)
    let body = try JSONSerialization.data(withJSONObject: [
        "daemon_id": Array(testDaemonId), "server_nonce": Array(serverNonce), "server_proof": Array(proof),
    ])
    var length = UInt32(body.count).littleEndian
    beforeProof()
    try peer.writeAll(withUnsafeBytes(of: &length) { Data($0) } + body)
    let auth = try authMessage()
    let expected = computeProof(key: testKey, domain: CLIENT_AUTH_DOMAIN, clientNonce: clientNonce,
                                 serverNonce: serverNonce, daemonId: testDaemonId)
    XCTAssertEqual(auth["client_auth"] as? [UInt8], Array(expected))
}

private func response(to request: Frame, _ json: [String: Any]) throws -> Data {
    try encodeFrame(ty: .response, flags: 0, channel: request.header.channel, epoch: request.header.epoch,
                    corr: request.header.corr, body: JSONSerialization.data(withJSONObject: json))
}

private func answerDescribe(_ peer: POSIXTransport) throws {
    let request = try readFrame(from: peer)
    let body = try JSONSerialization.jsonObject(with: request.body) as? [String: Any]
    XCTAssertEqual(body?["op"] as? String, "server.describe")
    try peer.writeAll(response(to: request, ["capabilities": []]))
}

private func answerRouteOpen(_ peer: POSIXTransport) throws {
    let request = try readFrame(from: peer)
    let body = try JSONSerialization.jsonObject(with: request.body) as? [String: Any]
    XCTAssertEqual(body?["op"] as? String, "route.open")
    try peer.writeAll(response(to: request, ["route_channel": 7, "route_epoch": 1]))
}

private func expectPeerEOF(_ peer: POSIXTransport) {
    XCTAssertThrowsError(try peer.readExact(1)) {
        XCTAssertTrue(($0 as? TransportError)?.message.hasPrefix("peer closed (EOF)") == true, "expected EOF, got \($0)")
    }
}

final class ConnectionOptionsTests: XCTestCase {
    private func withConnectionFile(_ run: (URL) throws -> Void) throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        try run(directory.appendingPathComponent("connection.json"))
    }

    private func withDaemon(
        ipv6: Bool = false,
        serve: @escaping @Sendable (POSIXTransport) throws -> Void,
        run: (UInt16) throws -> Void
    ) throws {
        let listener = try listenOnLoopback(ipv6: ipv6)
        defer { Darwin.close(listener.fd) }
        let completed = expectation(description: "fake daemon finished")
        DispatchQueue.global().async {
            defer { completed.fulfill() }
            var waiting = pollfd(fd: listener.fd, events: Int16(POLLIN), revents: 0)
            guard Darwin.poll(&waiting, 1, 3_000) == 1 else { return XCTFail("daemon did not receive a connection") }
            let fd = Darwin.accept(listener.fd, nil, nil)
            guard fd >= 0 else { return XCTFail("accept failed: \(errno)") }
            let peer = POSIXTransport(connectedSocket: fd)
            defer { peer.close() }
            do {
                var noSigPipe: Int32 = 1
                try requireSuccess(setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size)), "setsockopt(SO_NOSIGPIPE)")
                try capTestIO(fd, option: SO_RCVTIMEO)
                try capTestIO(fd, option: SO_SNDTIMEO)
                try serve(peer)
            } catch { XCTFail("fake daemon failed: \(error)") }
        }
        defer { wait(for: [completed], timeout: 7) }
        try run(listener.port)
    }

    private func open(_ client: SubcClient) throws -> RouteHandle {
        try client.routeOpenManagementSurface(moduleId: "fixture", projectRoot: "/", harness: "test", session: "session")
    }

    func testLocalOnlyDialsIPv4IPv6AndMappedLoopback() throws {
        XCTAssertNoThrow(try NumericSocketAddress(host: "127.90.10.2", port: 1, requireLocal: true))
        for (host, ipv6) in [("127.0.0.1", false), ("0:0:0:0:0:0:0:1", true), ("::ffff:127.0.0.1", false)] {
            try withDaemon(ipv6: ipv6, serve: { peer in
                try authenticatePeer(peer)
                try answerDescribe(peer)
            }) { port in
                try withConnectionFile { file in
                    try writeConnectionFile(file, host: host, port: port)
                    let client = try SubcClient.connect(connectionFilePath: file.path, options: .init(requireLocalEndpoint: true))
                    client.close()
                }
            }
        }
    }

    func testLocalOnlyRefusesNonLoopbackAndNamesWithoutDialing() throws {
        let cases: [(String, LocalEndpointError)] = [
            ("192.0.2.1", .nonLoopbackIPv4), ("0.0.0.0", .nonLoopbackIPv4),
            ("2001:db8::1", .nonLoopbackIPv6), ("::", .nonLoopbackIPv6),
            ("::ffff:192.0.2.1", .nonLoopbackMappedIPv6),
            ("localhost", .nonNumericHost), ("127.0.0.1\0.example", .nonNumericHost),
        ]
        try withConnectionFile { file in
            for (host, expected) in cases {
                try writeConnectionFile(file, host: host, port: 0)
                // A zero dial budget also prevents a test failure from reaching the network.
                XCTAssertThrowsError(try SubcClient.connect(connectionFilePath: file.path,
                                                            options: .init(requireLocalEndpoint: true, timeout: .zero))) {
                    XCTAssertEqual($0 as? LocalEndpointError, expected, host)
                }
            }
        }
    }

    func testLocalOnlyUsesTheOriginalReadAfterThePathIsReplaced() throws {
        try withDaemon(serve: { peer in
            try authenticatePeer(peer)
            try answerDescribe(peer)
        }) { port in
            try withConnectionFile { file in
                try writeConnectionFile(file, host: "127.0.0.1", port: port)
                let client = try SubcClient.connect(connectionFilePath: file.path,
                                                    options: .init(requireLocalEndpoint: true, timeout: .seconds(1))) { path in
                    let original = try readConnectionFile(path)
                    try writeConnectionFile(file, host: "localhost", port: 0, key: Data(repeating: 0x55, count: MIN_KEY_LEN))
                    return original
                }
                client.close()
            }
        }
    }

    func testSilentHandshakeTimesOutAndClosesSocket() throws {
        try withDaemon(serve: { peer in
            let prefix = try peer.readExact(4)
            let length = prefix.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self) }.littleEndian
            guard length <= MAX_AUTH_MESSAGE_LEN else { throw FakeDaemonError.badMessage }
            _ = try peer.readExact(Int(length))
            expectPeerEOF(peer)
        }) { port in
            try withConnectionFile { file in
                try writeConnectionFile(file, host: "127.0.0.1", port: port)
                XCTAssertThrowsError(try SubcClient.connect(connectionFilePath: file.path, options: .init(timeout: .milliseconds(300)))) {
                    XCTAssertEqual($0 as? SubcTimeoutError, .connect)
                }
            }
        }
    }

    func testCapabilityProbeSharesTheHandshakeDeadline() throws {
        try withDaemon(serve: { peer in
            try authenticatePeer(peer) { Thread.sleep(forTimeInterval: 0.6) }
            _ = try readFrame(from: peer)
            expectPeerEOF(peer)
        }) { port in
            try withConnectionFile { file in
                try writeConnectionFile(file, host: "127.0.0.1", port: port)
                let started = ProcessInfo.processInfo.systemUptime
                XCTAssertThrowsError(try SubcClient.connect(connectionFilePath: file.path, options: .init(timeout: .seconds(1)))) {
                    XCTAssertEqual($0 as? SubcTimeoutError, .connect)
                }
                XCTAssertLessThan(ProcessInfo.processInfo.systemUptime - started, 1.45)
            }
        }
    }

    func testSilentRouteOpenTimesOutAndClosesSocket() throws {
        let sawEOF = DispatchSemaphore(value: 0)
        try withDaemon(serve: { peer in
            try authenticatePeer(peer)
            try answerDescribe(peer)
            _ = try readFrame(from: peer)
            expectPeerEOF(peer)
            sawEOF.signal()
        }) { port in
            try withConnectionFile { file in
                try writeConnectionFile(file, host: "127.0.0.1", port: port)
                let client = try SubcClient.connect(connectionFilePath: file.path, options: .init(timeout: .milliseconds(300)))
                defer { client.close() }
                XCTAssertThrowsError(try open(client)) { XCTAssertEqual($0 as? SubcTimeoutError, .routeOpen) }
                XCTAssertEqual(sawEOF.wait(timeout: .now() + 1), .success)
            }
        }
    }

    func testPartialCallReplyTimesOutAsUnknownAndClosesSocket() throws {
        let sawEOF = DispatchSemaphore(value: 0)
        try withDaemon(serve: { peer in
            try authenticatePeer(peer)
            try answerDescribe(peer)
            try answerRouteOpen(peer)
            let call = try readFrame(from: peer)
            try peer.writeAll(Data(response(to: call, ["value": "complete"]).prefix(HEADER_LEN + 2)))
            expectPeerEOF(peer)
            sawEOF.signal()
        }) { port in
            try withConnectionFile { file in
                try writeConnectionFile(file, host: "127.0.0.1", port: port)
                let client = try SubcClient.connect(connectionFilePath: file.path, options: .init(timeout: .milliseconds(300)))
                defer { client.close() }
                let route = try open(client)
                XCTAssertThrowsError(try client.callManagement(route: route, method: "example")) {
                    XCTAssertEqual($0 as? SubcTimeoutError, .callOutcomeUnknown)
                }
                XCTAssertEqual(sawEOF.wait(timeout: .now() + 1), .success)
                XCTAssertThrowsError(try client.closeRoute(route)) {
                    XCTAssertEqual($0 as? ClientLocalError, .routeNotLive(channel: route.channel, epoch: route.epoch))
                }
                XCTAssertThrowsError(try client.catalogList()) { XCTAssertTrue($0 is TransportError) }
            }
        }
    }

    func testRouteAndCallEachReceiveAFreshBudget() throws {
        try withDaemon(serve: { peer in
            try authenticatePeer(peer)
            try answerDescribe(peer)
            Thread.sleep(forTimeInterval: 0.6)
            try answerRouteOpen(peer)
            let call = try readFrame(from: peer)
            Thread.sleep(forTimeInterval: 0.6)
            try peer.writeAll(response(to: call, ["value": "complete"]))
        }) { port in
            try withConnectionFile { file in
                try writeConnectionFile(file, host: "127.0.0.1", port: port)
                let client = try SubcClient.connect(connectionFilePath: file.path, options: .init(timeout: .seconds(1)))
                defer { client.close() }
                let route = try open(client)
                let reply = try client.callManagement(route: route, method: "example")
                XCTAssertEqual(reply["value"] as? String, "complete")
            }
        }
    }

    func testPreSendDeadlineReportsNotSent() throws {
        var sockets: [Int32] = [-1, -1]
        try requireSuccess(socketpair(AF_UNIX, SOCK_STREAM, 0, &sockets), "socketpair")
        let client = SubcClient(transport: POSIXTransport(connectedSocket: sockets[0]), timeout: .zero)
        defer { client.close() }
        let peer = POSIXTransport(connectedSocket: sockets[1])
        defer { peer.close() }
        try capTestIO(sockets[1], option: SO_RCVTIMEO)
        XCTAssertThrowsError(try client.catalogList()) { XCTAssertEqual($0 as? SubcTimeoutError, .callNotSent) }
        expectPeerEOF(peer)
    }

    func testTimedCallSwitchesTheSocketModeOnceEachWay() throws {
        var sockets: [Int32] = [-1, -1]
        try requireSuccess(socketpair(AF_UNIX, SOCK_STREAM, 0, &sockets), "socketpair")
        let transport = POSIXTransport(connectedSocket: sockets[0])
        let client = SubcClient(transport: transport, timeout: .seconds(3))
        defer { client.close() }
        let peerSocket = sockets[1]
        try capTestIO(peerSocket, option: SO_RCVTIMEO)
        let answered = expectation(description: "both calls answered")
        DispatchQueue.global().async {
            defer { answered.fulfill() }
            let peer = POSIXTransport(connectedSocket: peerSocket)
            do {
                for _ in 0..<2 {
                    let request = try readFrame(from: peer)
                    // A frame that isn't the answer adds reads, but no switches.
                    try peer.writeAll(encodeFrame(ty: .push, flags: 0, channel: 0, epoch: 0, corr: 0, body: Data("{}".utf8)))
                    try peer.writeAll(response(to: request, ["modules": []]))
                }
            } catch { XCTFail("fake daemon failed: \(error)") }
        }
        for call in 1...2 {
            XCTAssertTrue(try client.catalogList().isEmpty)
            XCTAssertEqual(transport.modeSwitches, call * 2)
            XCTAssertEqual(Darwin.fcntl(sockets[0], F_GETFL) & O_NONBLOCK, 0, "a call without a deadline must block")
        }
        wait(for: [answered], timeout: 7)
    }

    func testSocketModeIsRestoredWhenTheLastDeadlineEnds() throws {
        var sockets: [Int32] = [-1, -1]
        try requireSuccess(socketpair(AF_UNIX, SOCK_STREAM, 0, &sockets), "socketpair")
        defer { Darwin.close(sockets[1]) }
        let transport = POSIXTransport(connectedSocket: sockets[0])
        defer { transport.close() }
        let deadline = ProcessInfo.processInfo.systemUptime + 3
        transport.beginOperation(until: deadline)
        transport.capabilityProbeDeadline = deadline
        try transport.writeAll(Data([1]))
        transport.capabilityProbeDeadline = nil
        XCTAssertNotEqual(Darwin.fcntl(sockets[0], F_GETFL) & O_NONBLOCK, 0)
        try transport.endOperation()
        XCTAssertEqual(Darwin.fcntl(sockets[0], F_GETFL) & O_NONBLOCK, 0)
        XCTAssertEqual(transport.modeSwitches, 2)
    }

    func testBackpressuredCallWriteSharesTheDeadlineAndReportsUnknown() throws {
        var sockets: [Int32] = [-1, -1]
        try requireSuccess(socketpair(AF_UNIX, SOCK_STREAM, 0, &sockets), "socketpair")
        let client = SubcClient(transport: POSIXTransport(connectedSocket: sockets[0]), timeout: .milliseconds(700))
        defer { client.close() }
        defer { Darwin.close(sockets[1]) }
        var sendBuffer: Int32 = 4096
        try requireSuccess(setsockopt(sockets[0], SOL_SOCKET, SO_SNDBUF, &sendBuffer, socklen_t(MemoryLayout<Int32>.size)), "setsockopt(SO_SNDBUF)")
        try capTestIO(sockets[0], option: SO_SNDTIMEO)
        try capTestIO(sockets[1], option: SO_RCVTIMEO)

        let payload = String(repeating: "a", count: 1_000_000)
        let started = ProcessInfo.processInfo.systemUptime
        XCTAssertThrowsError(try client.catalogList(moduleId: payload)) { XCTAssertEqual($0 as? SubcTimeoutError, .callOutcomeUnknown) }
        XCTAssertLessThan(ProcessInfo.processInfo.systemUptime - started, 1.7, "the write must not wait for the socket's fallback timeout")

        // The peer never reads during the call. Drain afterward to verify that
        // some, but not all, request bytes arrived before the connection closed.
        var buffer = [UInt8](repeating: 0, count: 8192)
        var received = 0
        while true {
            let count = Darwin.recv(sockets[1], &buffer, buffer.count, 0)
            XCTAssertGreaterThanOrEqual(count, 0, "expected EOF, not recv failure errno \(errno)")
            guard count > 0 else { break }
            received += count
        }
        XCTAssertGreaterThan(received, 0)
        XCTAssertLessThan(received, payload.utf8.count)
    }
}
