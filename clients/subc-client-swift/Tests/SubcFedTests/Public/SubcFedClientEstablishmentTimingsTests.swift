import Foundation
import Network
import XCTest
@testable import SubcFed

final class SubcFedClientEstablishmentTimingsTests: XCTestCase {
    func testReadySnapshotSeparatesAttestAndLateCatalog() async throws {
        let timings = try await establish(appAttestResult: .success(Data([1, 2, 3])))
        XCTAssertEqual(timings.transportReadyAtMs, 1_000)
        XCTAssertEqual(timings.peerHelloReceivedAtMs, 1_120)
        XCTAssertEqual(timings.appAttest, .sent)
        XCTAssertEqual(timings.appAttestReturnedAtMs, 1_120 + 350)
        XCTAssertEqual(timings.localCatalogSentAtMs, 1_470 + 55)
        XCTAssertEqual(timings.peerCatalogAppliedAtMs, 1_525 + 900)
        XCTAssertEqual(timings.readyPublishedAtMs, 2_425 + 19)
    }

    func testReadySnapshotWithoutAppAttestHasNoProviderTimestamp() async throws {
        let timings = try await establish()
        XCTAssertEqual(timings.appAttest, .notConfigured)
        XCTAssertNil(timings.appAttestReturnedAtMs)
        XCTAssertEqual(timings.localCatalogSentAtMs, 1_120)
        XCTAssertEqual(timings.peerCatalogAppliedAtMs, 1_120 + 900)
    }

    func testReadySnapshotWithThrowingAppAttestHasNoProviderTimestamp() async throws {
        let error = NSError(domain: "TestAppAttest", code: -42)
        let timings = try await establish(appAttestResult: .failure(error))
        XCTAssertEqual(timings.appAttest, .failed(.init(kind: .unclassified, code: nil)))
        XCTAssertNil(timings.appAttestReturnedAtMs)
    }

    func testReadySnapshotWithClassifiedAppAttestFailureReportsKindAndCode() async throws {
        let error = FedAppAttestProviderError(kind: .keychainUnavailable, code: -25308)
        let timings = try await establish(appAttestResult: .failure(error))
        XCTAssertEqual(timings.appAttest, .failed(.init(kind: .keychainUnavailable, code: -25308)))
        XCTAssertNil(timings.appAttestReturnedAtMs)
    }

    func testReadySnapshotWithEmptyAppAttestReportsUnclassifiedFailure() async throws {
        let timings = try await establish(appAttestResult: .success(Data()))
        XCTAssertEqual(timings.appAttest, .failed(.init(kind: .unclassified, code: nil)))
        XCTAssertNil(timings.appAttestReturnedAtMs)
    }

    func testNegotiationTimesOutWaitingForPeerHello() async throws {
        try await assertNegotiationDeadline(deliverPeerHello: false)
    }

    func testNegotiationTimesOutWaitingForPeerCatalog() async throws {
        try await assertNegotiationDeadline(deliverPeerHello: true)
    }

    func testConnectionStateFailureDuringNegotiationSchedulesReconnect() async throws {
        let listener = try await TestTCPListener.start { connection in
            _ = Task {
                let peer = try await FedNetworkByteStream.start(connection)
                // Consume our hello, but give no reply or EOF until the client closes.
                while try await peer.read() != nil {}
                await peer.close()
            }
        }
        defer { listener.stop() }
        let port = try XCTUnwrap(NWEndpoint.Port(rawValue: listener.port))
        let connection = NWConnection(host: "127.0.0.1", port: port, using: .tcp)
        let queue = DispatchQueue(label: "test.establishment.failure")
        let stream = try await FedNetworkByteStream.start(connection, queue: queue)
        let transport = NetworkEstablishmentTransport(stream: stream)
        let clock = FedFakeClock(nowNanoseconds: 1_000_000_000)
        defer { clock.advance(byMilliseconds: 10_000) }
        let client = try makeClient(clock: clock) { _ in transport }
        let connecting = Task { try await client.connect() }
        do {
            try await waitUntil("wait for hello over TCP") { await transport.receiveCount == 1 }
            let reset = NWError.posix(.ECONNRESET)
            // Report the state change without generating an actual socket event.
            // A real loopback RST normally also delivers a receive error, so it
            // would not catch losing the state watcher after .ready.
            await withCheckedContinuation { completed in
                queue.async {
                    connection.stateUpdateHandler?(.failed(reset))
                    completed.resume()
                }
            }
            // Leave the fake clock frozen: the socket state, not the negotiation
            // deadline, must unblock the read and send the client to reconnect.
            try await waitUntil("schedule reconnect after the TCP failure") {
                if case .reconnectWaiting = await client.state { return true }
                return false
            }
            let failure = FedFailure.allCandidatesFailed([
                CandidateFailure(candidateID: "lan-1", stage: .carrierConnect, reason: .transport(.otherTransport)),
            ])
            switch await connecting.result {
            case .success: XCTFail("connect succeeded after its socket failed")
            case .failure(let error): XCTAssertEqual(error as? FedFailure, failure)
            }
            let readFailure = await transport.readFailure
            XCTAssertEqual(readFailure, reset)
            let snapshot = await client.connection
            if case .reconnectWaiting(let deadline, let lastFailure) = snapshot.state {
                XCTAssertEqual(lastFailure, failure)
                XCTAssertGreaterThan(deadline, clock.nowNanoseconds())
            } else {
                XCTFail("reconnect state was not retained while its clock was frozen")
            }
            XCTAssertNil(snapshot.establishmentTimings)
        } catch {
            await client.disconnect()
            _ = await connecting.result
            throw error
        }
        await client.disconnect()
    }

    private func assertNegotiationDeadline(deliverPeerHello: Bool) async throws {
        let attempts = NegotiationAttempts()
        let transport = attempts.first
        let clock = FedFakeClock(nowNanoseconds: 1_000_000_000)
        defer { clock.advance(byMilliseconds: 10_000) }
        let client = try makeClient(clock: clock,
                                    dialPolicy: FedDialPolicy(fedNegotiation: .milliseconds(20))) { candidate in
            await attempts.transport(for: candidate.candidateID)
        }
        let connecting = Task { try await client.connect() }
        do {
            try await waitUntil("wait for peer hello") { await transport.receiveCount == 1 }
            clock.advance(byMilliseconds: 15)
            if deliverPeerHello {
                try await sendPeerHello(to: transport)
                try await waitUntil("wait for peer catalog") { await transport.receiveCount == 2 }
            }
            // The same 20 ms budget applies whether the client is still waiting
            // for hello or has moved on to the catalog.
            clock.advance(byMilliseconds: 5)
            try await waitUntil("report the negotiation timeout") {
                switch await client.state {
                case .disconnected, .reconnectWaiting: return true
                default: return false
                }
            }
            let failure = FedFailure.allCandidatesFailed([
                CandidateFailure(candidateID: "lan-1", stage: .fedNegotiation, reason: .timedOut(.fedNegotiation)),
            ])
            switch await connecting.result {
            case .success: XCTFail("connect succeeded without the full negotiation")
            case .failure(let error): XCTAssertEqual(error as? FedFailure, failure)
            }
            let closed = await transport.isClosed
            XCTAssertTrue(closed, "the timed-out candidate must close its transport")
            try await waitUntil("schedule reconnect after the negotiation timeout") {
                if case .reconnectWaiting = await client.state { return true }
                return false
            }
            let connection = await client.connection
            guard case .reconnectWaiting(let deadline, let lastFailure) = connection.state else {
                XCTFail("client left reconnect waiting before its clock advanced")
                throw FedFailure.disconnected
            }
            XCTAssertEqual(lastFailure, failure)
            XCTAssertNil(connection.establishmentTimings)
            let firstDial = await attempts.candidateIDs
            XCTAssertEqual(firstDial, ["lan-1"])

            try await sendPeerHello(to: attempts.retry)
            await attempts.retry.loopback.enqueueInbound(try encodedPeerCatalog())
            let now = clock.nowNanoseconds()
            XCTAssertGreaterThan(deadline, now)
            clock.advance(byNanoseconds: max(deadline, now) - now + 1)
            try await waitUntil("finish the scheduled retry") {
                switch await client.state {
                case .ready, .disconnected(reason: .noEligibleCandidates): return true
                default: return false
                }
            }
            // The profile and network facts are unchanged. Reaching the same
            // candidate a second time proves the timeout did not suppress it.
            let dials = await attempts.candidateIDs
            XCTAssertEqual(dials, ["lan-1", "lan-1"])
            let retryState = await client.state
            guard case .ready = retryState else {
                XCTFail("scheduled retry did not become ready: \(retryState)")
                throw FedFailure.disconnected
            }
        } catch {
            await client.disconnect()
            _ = await connecting.result
            throw error
        }
        await client.disconnect()
    }

    private func makeClient(
        clock: FedFakeClock, appAttestResult: Result<Data, Error>? = nil,
        dialPolicy: FedDialPolicy = FedDialPolicy(),
        catalogApplyDelayMs: UInt64 = 0,
        transportForCandidate: @escaping @Sendable (FedPeerCandidate) async -> any FedSessionByteTransport
    ) throws -> SubcFedClient {
        let factory = RecordingDialFactory { candidate, context in
            let transport = await transportForCandidate(candidate)
            let engine = FedSessionEngine(deps: .init(
                transport: transport,
                store: context.stateStore,
                clock: context.clock,
                localPublicKey: context.localPublicKey,
                responderStaticPublicKey: context.responderStaticPublicKey,
                helloPolicy: context.helloPolicy,
                connectionAttemptID: context.attemptID,
                handshakeHash: Data(repeating: 0x5a, count: 32),
                appAttestProvider: context.appAttestProvider
            ))
            // Spend time after applying the catalog so publishing readiness
            // cannot use the catalog's timestamp as a substitute.
            if catalogApplyDelayMs > 0 {
                await engine.setCatalogApplied { clock.advance(byMilliseconds: catalogApplyDelayMs) }
            }
            return FedDialedSession(engine: engine, transport: transport)
        }
        return SubcFedClient(
            profile: try FedPublicTestSupport.humanProfile(),
            dialPolicy: dialPolicy,
            keyStore: try FedPublicTestSupport.keyStore(),
            stateStore: FedMemoryStateStore(),
            observedNetwork: { try! FedPublicTestSupport.observedHomeLAN() },
            clock: clock,
            dialFactory: factory,
            appAttestProvider: appAttestResult.map { TimedAppAttestProvider(clock: clock, result: $0) }
        )
    }

    private func establish(appAttestResult: Result<Data, Error>? = nil) async throws -> FedSessionEstablishmentTimings {
        let transport = EstablishmentTransport()
        let clock = FedFakeClock(nowNanoseconds: 1_000_000_000)
        defer { clock.advance(byMilliseconds: 10_000) }
        let client = try makeClient(clock: clock, appAttestResult: appAttestResult, catalogApplyDelayMs: 19) { _ in transport }
        let initial = await client.connection
        XCTAssertNil(initial.establishmentTimings)

        let connecting = Task { try await client.connect() }
        do {
            let holdAssertionSend: Bool
            if case .success(let assertion) = appAttestResult {
                holdAssertionSend = !assertion.isEmpty
            } else {
                holdAssertionSend = false
            }
            try await driveHandshake(transport: transport, clock: clock, holdAssertionSend: holdAssertionSend, client: client)
            try await waitUntil("ready snapshot") {
                if case .ready = await client.connection.state { return true }
                return false
            }
            let ready = await client.connection
            let timings = try XCTUnwrap(ready.establishmentTimings)
            try await connecting.value
            let sent = try await transport.loopback.sentFrames()
            let frameTypes = holdAssertionSend ? ["hello", "session_assertion", "catalog"] : ["hello", "catalog"]
            XCTAssertEqual(sent.map(\.typeName), frameTypes)
            let localCatalog = try XCTUnwrap(sent.first { $0.knownType == .catalog })
            XCTAssertEqual(timings.localCatalogBytes, localCatalog.body.count)
            XCTAssertEqual(timings.peerCatalogBytes, peerCatalogBody.count)

            await client.disconnect()
            let disconnected = await client.connection
            XCTAssertEqual(disconnected.establishmentTimings, timings)
            return timings
        } catch {
            connecting.cancel()
            await transport.loopback.releaseHeldSend()
            await client.disconnect()
            throw error
        }
    }

    // Include whitespace and a discarded module so counting a parsed catalog
    // rather than its wire body would yield a different size.
    private let peerCatalogBody = Data(#"{ "modules" : [null] }"#.utf8)

    private let features = ["mgmt-v1", "effects-v1"]

    private func encodedPeerCatalog() throws -> Data {
        let catalog = FedFrame(type: "catalog", fields: ["generation": .integer(1)], body: peerCatalogBody)
        return try FedFrameCodec.encode(catalog, negotiatedFeatures: Set(features))
    }

    private func sendPeerHello(to transport: EstablishmentTransport) async throws {
        let hello = FedHelloCodec.buildLocalHello(
            policy: try FedHelloPolicy(features: features),
            incarnation: "00000000-0000-4000-8000-0000000000aa",
            ledgerEpoch: "00000000-0000-4000-8000-0000000000bb",
            connectionAttemptID: String(repeating: "d", count: 32)
        )
        await transport.loopback.enqueueInbound(try FedFrameCodec.encode(hello, negotiationComplete: false))
    }

    private func driveHandshake(
        transport: EstablishmentTransport, clock: FedFakeClock, holdAssertionSend: Bool, client: SubcFedClient
    ) async throws {
        try await waitUntil("receive peer hello") { await transport.receiveCount == 1 }
        // The assertion is the first frame behind our hello.
        if holdAssertionSend { await transport.holdSend(number: 2) }
        clock.advance(byMilliseconds: 120)
        try await sendPeerHello(to: transport)
        if holdAssertionSend {
            try await waitUntil("send session assertion") { await transport.loopback.isSendHeld }
            clock.advance(byMilliseconds: 55)
            await transport.loopback.releaseHeldSend()
        }

        let encoded = try encodedPeerCatalog()
        try await waitUntil("receive peer catalog") { await transport.receiveCount == 2 }
        await transport.loopback.enqueueInbound(encoded.dropLast(5))
        try await waitUntil("receive remainder of peer catalog") { await transport.receiveCount == 3 }
        let incomplete = await client.connection
        XCTAssertNil(incomplete.establishmentTimings)
        if case .ready = incomplete.state { XCTFail("client is ready before the full catalog arrived") }
        clock.advance(byMilliseconds: 900)
        await transport.loopback.enqueueInbound(Data(encoded.suffix(5)))
    }

    private func waitUntil(_ milestone: String, _ predicate: () async -> Bool) async throws {
        let deadline = DispatchTime.now().uptimeNanoseconds + 5_000_000_000
        while await !predicate() {
            guard DispatchTime.now().uptimeNanoseconds < deadline else {
                XCTFail("timeout waiting to \(milestone)")
                throw FedFailure.disconnected
            }
            try await Task.sleep(nanoseconds: 2_000_000)
        }
    }
}

private actor NegotiationAttempts {
    let first = EstablishmentTransport()
    let retry = EstablishmentTransport()
    private(set) var candidateIDs: [String] = []

    func transport(for id: String) -> EstablishmentTransport {
        candidateIDs.append(id)
        return candidateIDs.count == 1 ? first : retry
    }
}

private actor NetworkEstablishmentTransport: FedSessionByteTransport {
    let stream: FedNetworkByteStream
    private(set) var receiveCount = 0
    private(set) var readFailure: NWError?

    init(stream: FedNetworkByteStream) { self.stream = stream }

    func send(_ bytes: Data) async throws { try await stream.write(bytes) }

    func receive() async throws -> Data {
        receiveCount += 1
        do {
            guard let chunk = try await stream.read() else { throw FedCarrierError.carrierClosed }
            return chunk
        } catch {
            readFailure = error as? NWError
            throw error
        }
    }

    func close() async { await stream.close() }
}

// Observe when the engine starts each read so advancing the clock cannot race
// the engine recording the preceding milestone.
private actor EstablishmentTransport: FedSessionByteTransport {
    let loopback = FedLoopbackByteTransport()
    private(set) var receiveCount = 0
    private(set) var isClosed = false
    private var sendCount = 0
    private var heldSend: Int?

    func holdSend(number: Int) { heldSend = number }

    func send(_ bytes: Data) async throws {
        sendCount += 1
        if sendCount == heldSend { await loopback.setHoldNextSend() }
        try await loopback.send(bytes)
    }

    func receive() async throws -> Data {
        receiveCount += 1
        return try await loopback.receive()
    }

    func close() async {
        isClosed = true
        await loopback.close()
    }
}

private struct TimedAppAttestProvider: FedAppAttestProvider {
    let clock: FedFakeClock
    let result: Result<Data, Error>

    func attestPairing(clientDataHash: Data, target: Data) async throws -> FedPairingAttestation {
        throw FakeAttestError()
    }

    func pairingAttestationSettled(target: Data, outcome: FedPairingAttestationOutcome) async {}

    func sessionAssertion(clientDataHash: Data) async throws -> Data {
        clock.advance(byMilliseconds: 350)
        return try result.get()
    }
}
