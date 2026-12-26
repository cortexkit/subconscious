import CryptoKit
import Foundation
import Network
import XCTest
@testable import SubcFed

/// Exercises FedURLSessionWebSocketStream against a real localhost WebSocket
/// echo server — the only tests that traverse the kernel for the WebSocket
/// transport. They prove the byte-stream contract the control client and relay
/// pipe build on: a validated upgrade, text vs binary messages round-tripping
/// distinctly, send/receive over a real socket, and clean close. Same discipline
/// as the TCP FedNetworkByteStream localhost tests.
///
/// The echo server is a minimal standards-compliant RFC 6455 server over a plain
/// TCP NWListener (manual HTTP upgrade + frame codec). URLSessionWebSocketTask
/// interoperates with it directly; (NWProtocolWebSocket server-side does not
/// interoperate with URLSessionWebSocketTask on this platform — the connection
/// fails with EIO after the first frame — so the handshake and framing are done
/// by hand here.)
final class FedURLSessionWebSocketStreamTests: XCTestCase {

    /// The relay's connection belongs to URLSession, which offers no setting for
    /// TCP_NODELAY. This looks at the real socket, so a system that stops
    /// setting it shows up here: small Noise messages would then be held back.
    func testURLSessionSendsSmallPacketsAtOnce() async throws {
        let server = try await ManualWebSocketEchoServer.start()
        defer { server.stop() }
        let url = URL(string: "ws://127.0.0.1:\(server.port)/")!
        let stream = try await fedTestWithTimeout {
            try await FedURLSessionWebSocketStream.connect(url: url, bearerToken: "test-device-token")
        }

        var settings: [Int32] = []
        for descriptor in 0..<min(getdtablesize(), 4_096) {
            var peer = sockaddr_in()
            var length = socklen_t(MemoryLayout<sockaddr_in>.size)
            let result = withUnsafeMutablePointer(to: &peer) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { getpeername(descriptor, $0, &length) }
            }
            guard result == 0, peer.sin_family == sa_family_t(AF_INET), UInt16(bigEndian: peer.sin_port) == server.port else { continue }
            var value: Int32 = 0
            var size = socklen_t(MemoryLayout<Int32>.size)
            XCTAssertEqual(getsockopt(descriptor, IPPROTO_TCP, TCP_NODELAY, &value, &size), 0)
            settings.append(value)
        }
        await stream.close()
        guard !settings.isEmpty else { throw XCTSkip("this system doesn't show URLSession's sockets") }
        XCTAssertFalse(settings.contains(0), "\(settings)")
    }

    func testTextAndBinaryMessagesEchoOverRealSocket() async throws {
        let server = try await ManualWebSocketEchoServer.start()
        defer { server.stop() }

        let url = URL(string: "ws://127.0.0.1:\(server.port)/")!
        let stream = try await fedTestWithTimeout {
            try await FedURLSessionWebSocketStream.connect(url: url, bearerToken: "test-device-token")
        }

        // Text round-trips as text.
        try await stream.send(.text("hello rendezvous"))
        let textEcho = try await fedTestWithTimeout { try await stream.receive() }
        XCTAssertEqual(textEcho, .text("hello rendezvous"))

        // Binary round-trips as binary (distinct from text).
        let payload = Data([0x00, 0x01, 0x02, 0xFF, 0xFE])
        try await stream.send(.binary(payload))
        let binaryEcho = try await fedTestWithTimeout { try await stream.receive() }
        XCTAssertEqual(binaryEcho, .binary(payload))

        await stream.close()
    }

    func testLocalCloseMakesReceiveReturnNil() async throws {
        let server = try await ManualWebSocketEchoServer.start()
        defer { server.stop() }

        let url = URL(string: "ws://127.0.0.1:\(server.port)/")!
        let stream = try await fedTestWithTimeout {
            try await FedURLSessionWebSocketStream.connect(url: url, bearerToken: "test-device-token")
        }

        await stream.close()
        // After a clean local close, receive reports EOF (nil), not an error.
        let after = try await fedTestWithTimeout { try await stream.receive() }
        XCTAssertNil(after)
    }

    /// Upgrade validation must NOT depend on a pong. Both surfaces this transport
    /// serves are server-speaks-first, so a ping-based validator waits for a pong
    /// while an unread server frame is already queued — and a server whose pong
    /// never arrives leaves connect() hanging on a socket that is fully open.
    /// Measured on a real device: a bare upgrade received the server's first frame
    /// in 0.17s while a ping-validated connect could not finish in 20s.
    func testConnectSucceedsAgainstServerThatIgnoresPings() async throws {
        let server = try await ManualWebSocketEchoServer.start(answersPings: false)
        defer { server.stop() }

        let url = URL(string: "ws://127.0.0.1:\(server.port)/")!
        // A generous bound that still fails long before the transport's own
        // deadline: if validation waits on a pong this cannot pass.
        let stream = try await fedTestWithTimeout(nanoseconds: 8_000_000_000) {
            try await FedURLSessionWebSocketStream.connect(url: url, bearerToken: "token")
        }

        // The socket is genuinely usable, not merely constructed.
        try await stream.send(.text("after-open"))
        let echoed = try await fedTestWithTimeout(nanoseconds: 5_000_000_000) {
            try await stream.receive()
        }
        guard case .text(let text)? = echoed else {
            return XCTFail("expected the echo of a message sent after a pong-less upgrade")
        }
        XCTAssertEqual(text, "after-open")
        await stream.close()
    }

    func testConnectToClosedPortFailsFast() async throws {
        // Bind then release an ephemeral port so nothing is listening.
        let server = try await ManualWebSocketEchoServer.start()
        let port = server.port
        server.stop()
        try await Task.sleep(nanoseconds: 50_000_000)

        let url = URL(string: "ws://127.0.0.1:\(port)/")!
        do {
            _ = try await fedTestWithTimeout(nanoseconds: 8_000_000_000) {
                try await FedURLSessionWebSocketStream.connect(url: url, bearerToken: "token")
            }
            XCTFail("connect to a closed port must throw")
        } catch is FedTestTimeout {
            XCTFail("connect must fail fast, not hang")
        } catch let error as FedWebSocketError {
            // The transport must report WHY, not just that it failed: an outer
            // deadline cannot distinguish a refused connection from a blocked
            // one, which is exactly the ambiguity a bare failure produces.
            guard case .upgradeFailed(let urlErrorCode, _) = error else {
                return XCTFail("expected a typed upgrade failure, got \(error)")
            }
            XCTAssertEqual(
                urlErrorCode, URLError.cannotConnectToHost.rawValue,
                "nothing listening must surface as cannot-connect, not an opaque failure"
            )
        } catch {
            // Any surfaced error is acceptable so long as it fails fast.
        }
    }

    /// A caller whose time is over cancels the upgrade. The socket must not go
    /// on opening, because the caller would never close it.
    func testCancellingAnUpgradeEndsItsSocket() async throws {
        let asked = XCTestExpectation(description: "the server has the upgrade request")
        let left = XCTestExpectation(description: "the client has closed the socket")
        let server = try await ManualWebSocketEchoServer.start(
            holdsUpgrade: { asked.fulfill() }, onDisconnect: { left.fulfill() })
        defer { server.stop() }
        let url = URL(string: "ws://127.0.0.1:\(server.port)/")!
        let connecting = Task { try await FedURLSessionWebSocketStream.connect(url: url, bearerToken: "token") }
        await fulfillment(of: [asked], timeout: 10)
        connecting.cancel()
        await fulfillment(of: [left], timeout: 10)
        do {
            _ = try await connecting.value
            XCTFail("the server did not upgrade")
        } catch {
            XCTAssertTrue(error is CancellationError, "\(error)")
        }
    }

    func testAClosedStreamEndsTheSessionMadeForItAndNoOther() async throws {
        let server = try await ManualWebSocketEchoServer.start()
        defer { server.stop() }
        let url = URL(string: "ws://127.0.0.1:\(server.port)/")!
        for ownsSession in [true, false] {
            let ended = SessionEnd()
            let session = URLSession(configuration: .ephemeral, delegate: ended, delegateQueue: nil)
            let stream = try await fedTestWithTimeout {
                try await FedURLSessionWebSocketStream.open(
                    url: url, bearerToken: "token", subprotocol: nil, session: session, ownsSession: ownsSession)
            }
            await stream.close()
            if ownsSession {
                await fulfillment(of: [ended.invalidated], timeout: 10)
            } else {
                // The caller's session still opens sockets.
                let next = try await fedTestWithTimeout {
                    try await FedURLSessionWebSocketStream.connect(url: url, bearerToken: "token", session: session)
                }
                await next.close()
                session.invalidateAndCancel()
            }
        }
    }

    func testCloseCodeSurfaceMapsRdvWireCodes() {
        // The transport surfaces the rdv-wire application close codes (§9) as
        // typed errors; normalClosure/goingAway (1000/1001) are clean EOF, not
        // application codes.
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4000), .idle)
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4001), .revoked)
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4002), .superseded)
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4003), .authFailed)
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4004), .consumed)
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4005), .peerClosed)
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4008), .violation)
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4009), .frameCap)
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4010), .pressure)
        XCTAssertEqual(FedWebSocketCloseCode(rawValue: 4011), .accountDeleted)
        XCTAssertNil(FedWebSocketCloseCode(rawValue: 1000))
        XCTAssertNil(FedWebSocketCloseCode(rawValue: 1001))
    }

    func testNativeUpgradeReportsHTTP403AsForbidden() async throws {
        let sample = try AccountDeletionRecording.load().sample("control-connect-account-deleted")
        let request = try XCTUnwrap(sample.request)
        let reply = try XCTUnwrap(sample.reply)
        XCTAssertEqual(reply.status, 403)
        let server = try await ManualWebSocketEchoServer.start(rejectUpgradeWith: reply)
        defer { server.stop() }
        let url = URL(string: "ws://127.0.0.1:\(server.port)\(request.path)")!
        do {
            _ = try await FedURLSessionWebSocketStream.connect(url: url, bearerToken: "test-device-token", upgradeTimeout: 5)
            XCTFail("The server did not upgrade")
        } catch {
            XCTAssertEqual(error as? FedWebSocketError, .upgradeForbidden)
        }
    }

    func testNativeUpgradeReportsHTTP426AsUpgradeRequired() async throws {
        let reply = try JSONDecoder().decode(AccountDeletionRecording.Sample.Reply.self, from: Data(#"""
        {"status": 426, "headers": {"content-type": "application/json"}, "body": "{\"error\":\"upgrade_required\"}"}
        """#.utf8))
        let server = try await ManualWebSocketEchoServer.start(rejectUpgradeWith: reply)
        defer { server.stop() }
        do {
            _ = try await FedURLSessionWebSocketStream.connect(
                url: URL(string: "ws://127.0.0.1:\(server.port)/v1/control")!, bearerToken: "test-device-token", upgradeTimeout: 5)
            XCTFail("The server did not upgrade")
        } catch {
            XCTAssertEqual(error as? FedWebSocketError, .upgradeRequired)
        }
    }
}

private final class SessionEnd: NSObject, URLSessionDelegate, @unchecked Sendable {
    let invalidated = XCTestExpectation(description: "the session is invalid")

    func urlSession(_ session: URLSession, didBecomeInvalidWithError error: Error?) { invalidated.fulfill() }
}

// MARK: - Minimal RFC 6455 WebSocket echo server

/// Per-connection receive buffer and handshake state. NWConnection delivers
/// callbacks serially on the connection's queue, so no extra locking is needed.
private final class WebSocketConnectionState: @unchecked Sendable {
    var buffer = Data()
    var handshakeDone = false
}

/// A localhost WebSocket echo server implementing the RFC 6455 handshake and
/// frame codec by hand over a plain TCP NWListener. It echoes each text/binary
/// frame back with the same opcode, answers pings with pongs (so the client's
/// upgrade-validation ping succeeds), and echoes close frames.
private final class ManualWebSocketEchoServer: @unchecked Sendable {
    private static let websocketGUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

    private let listener: NWListener
    private let queue = DispatchQueue(label: "test.ws.manual")
    /// When false the server completes the upgrade and serves frames normally but
    /// NEVER answers a client ping, reproducing a server whose pong the client
    /// cannot rely on. Upgrade validation must not depend on a pong.
    private let answersPings: Bool
    private let upgradeRejection: AccountDeletionRecording.Sample.Reply?
    /// Called for an upgrade request, which then never gets an answer.
    private let holdsUpgrade: (@Sendable () -> Void)?
    private let onDisconnect: (@Sendable () -> Void)?
    let port: UInt16

    private init(listener: NWListener, port: UInt16, answersPings: Bool, upgradeRejection: AccountDeletionRecording.Sample.Reply?,
                 holdsUpgrade: (@Sendable () -> Void)? = nil, onDisconnect: (@Sendable () -> Void)? = nil) {
        self.listener = listener
        self.port = port
        self.answersPings = answersPings
        self.upgradeRejection = upgradeRejection
        self.holdsUpgrade = holdsUpgrade
        self.onDisconnect = onDisconnect
    }

    static func start(
        answersPings: Bool = true, rejectUpgradeWith reply: AccountDeletionRecording.Sample.Reply? = nil,
        holdsUpgrade: (@Sendable () -> Void)? = nil, onDisconnect: (@Sendable () -> Void)? = nil
    ) async throws -> ManualWebSocketEchoServer {
        let listener = try NWListener(using: .tcp)
        let server = ManualWebSocketEchoServer(listener: listener, port: 0, answersPings: answersPings, upgradeRejection: reply,
                                               holdsUpgrade: holdsUpgrade, onDisconnect: onDisconnect)
        listener.newConnectionHandler = { connection in
            let state = WebSocketConnectionState()
            connection.start(queue: server.queue)
            server.receiveLoop(connection: connection, state: state)
        }

        let gate = EchoListenerGate()
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            gate.install(continuation)
            listener.stateUpdateHandler = { state in
                switch state {
                case .ready: gate.finish(.success(()))
                case .failed(let error): gate.finish(.failure(error))
                case .cancelled: gate.finish(.failure(FedCarrierError.carrierClosed))
                default: break
                }
            }
            listener.start(queue: server.queue)
        }
        listener.stateUpdateHandler = nil
        guard let port = listener.port?.rawValue else {
            listener.cancel()
            throw FedCarrierError.carrierClosed
        }
        return ManualWebSocketEchoServer(listener: listener, port: port, answersPings: answersPings, upgradeRejection: reply)
    }

    func stop() {
        listener.cancel()
    }

    private func receiveLoop(connection: NWConnection, state: WebSocketConnectionState) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 65_536) { data, _, isComplete, error in
            if let data, !data.isEmpty {
                state.buffer.append(data)
                if !state.handshakeDone {
                    state.handshakeDone = self.completeHandshakeIfNeeded(connection: connection, state: state)
                }
                if state.handshakeDone {
                    self.processFrames(connection: connection, state: state)
                }
                self.receiveLoop(connection: connection, state: state)
            } else if isComplete || error != nil {
                self.onDisconnect?()
                connection.cancel()
            } else {
                self.receiveLoop(connection: connection, state: state)
            }
        }
    }

    // MARK: Handshake

    private func completeHandshakeIfNeeded(connection: NWConnection, state: WebSocketConnectionState) -> Bool {
        let bytes = Array(state.buffer)
        let separator: [UInt8] = [0x0D, 0x0A, 0x0D, 0x0A] // \r\n\r\n
        guard let headerEnd = indexOf(separator, in: bytes).map({ $0 + separator.count }) else {
            return false
        }
        if let holdsUpgrade {
            holdsUpgrade()
            return false
        }
        if let reply = upgradeRejection {
            let headers = reply.headers.map { "\($0.key): \($0.value)\r\n" }.joined()
            let response = "HTTP/1.1 \(reply.status) Forbidden\r\n\(headers)Content-Length: \(reply.data.count)\r\nConnection: close\r\n\r\n"
            connection.send(content: Data(response.utf8) + reply.data, completion: .contentProcessed { _ in connection.cancel() })
            return false
        }
        let headerText = String(decoding: bytes[0..<headerEnd], as: UTF8.self)
        let key = headerValue(named: "Sec-WebSocket-Key", in: headerText) ?? ""
        let requestedProtocol = headerValue(named: "Sec-WebSocket-Protocol", in: headerText)

        let accept = Data(Insecure.SHA1.hash(data: Data((key + Self.websocketGUID).utf8))).base64EncodedString()
        var response = "HTTP/1.1 101 Switching Protocols\r\n"
        response += "Upgrade: websocket\r\n"
        response += "Connection: Upgrade\r\n"
        response += "Sec-WebSocket-Accept: \(accept)\r\n"
        if let requestedProtocol {
            // Echo the first offered subprotocol so the client's negotiation succeeds.
            let selected = requestedProtocol.split(separator: ",").first.map { $0.trimmingCharacters(in: .whitespaces) } ?? requestedProtocol
            response += "Sec-WebSocket-Protocol: \(selected)\r\n"
        }
        response += "\r\n"
        connection.send(content: Data(response.utf8), completion: .contentProcessed { _ in })
        state.buffer.removeFirst(headerEnd)
        return true
    }

    private func headerValue(named name: String, in headerText: String) -> String? {
        for line in headerText.split(separator: "\r\n") {
            let parts = line.split(separator: ":", maxSplits: 1).map { $0.trimmingCharacters(in: .whitespaces) }
            if parts.count == 2, parts[0].lowercased() == name.lowercased() {
                return parts[1]
            }
        }
        return nil
    }

    private func indexOf(_ needle: [UInt8], in haystack: [UInt8]) -> Int? {
        guard !needle.isEmpty, haystack.count >= needle.count else { return nil }
        for start in 0...(haystack.count - needle.count) {
            if Array(haystack[start..<(start + needle.count)]) == needle { return start }
        }
        return nil
    }

    // MARK: Frame codec

    private func processFrames(connection: NWConnection, state: WebSocketConnectionState) {
        while true {
            let bytes = Array(state.buffer)
            guard bytes.count >= 2 else { return }
            let opcode = bytes[0] & 0x0F
            let masked = (bytes[1] & 0x80) != 0
            var payloadLength = Int(bytes[1] & 0x7F)
            var offset = 2
            if payloadLength == 126 {
                guard bytes.count >= offset + 2 else { return }
                payloadLength = (Int(bytes[offset]) << 8) | Int(bytes[offset + 1])
                offset += 2
            } else if payloadLength == 127 {
                guard bytes.count >= offset + 8 else { return }
                var length: UInt64 = 0
                for i in 0..<8 { length = (length << 8) | UInt64(bytes[offset + i]) }
                payloadLength = Int(length)
                offset += 8
            }
            var maskKey: [UInt8] = []
            if masked {
                guard bytes.count >= offset + 4 else { return }
                maskKey = Array(bytes[offset..<(offset + 4)])
                offset += 4
            }
            guard bytes.count >= offset + payloadLength else { return } // incomplete frame
            var payload = Array(bytes[offset..<(offset + payloadLength)])
            if masked {
                for i in 0..<payload.count { payload[i] ^= maskKey[i % 4] }
            }
            state.buffer.removeFirst(offset + payloadLength)

            switch opcode {
            case 0x1, 0x2: // text / binary → echo with the same opcode
                sendFrame(connection: connection, opcode: opcode, payload: payload)
            case 0x8: // close → echo close, then tear down
                sendFrame(connection: connection, opcode: 0x8, payload: payload)
                connection.cancel()
                return
            case 0x9: // ping → pong with the same payload
                if answersPings {
                    sendFrame(connection: connection, opcode: 0xA, payload: payload)
                }
            case 0xA: // pong → nothing to do
                break
            default:
                break
            }
        }
    }

    private func sendFrame(connection: NWConnection, opcode: UInt8, payload: [UInt8]) {
        // Server→client frames are unmasked, FIN set.
        var frame: [UInt8] = [0x80 | opcode]
        if payload.count < 126 {
            frame.append(UInt8(payload.count))
        } else if payload.count <= 0xFFFF {
            frame.append(126)
            frame.append(UInt8((payload.count >> 8) & 0xFF))
            frame.append(UInt8(payload.count & 0xFF))
        } else {
            frame.append(127)
            for shift in (0..<8).reversed() {
                frame.append(UInt8((UInt64(payload.count) >> (UInt64(shift) * 8)) & 0xFF))
            }
        }
        frame.append(contentsOf: payload)
        connection.send(content: Data(frame), completion: .contentProcessed { _ in })
    }
}

private final class EchoListenerGate: @unchecked Sendable {
    private let lock = NSLock()
    private var continuation: CheckedContinuation<Void, Error>?

    func install(_ continuation: CheckedContinuation<Void, Error>) {
        lock.lock()
        self.continuation = continuation
        lock.unlock()
    }

    func finish(_ result: Result<Void, Error>) {
        lock.lock()
        let continuation = self.continuation
        self.continuation = nil
        lock.unlock()
        continuation?.resume(with: result)
    }
}
