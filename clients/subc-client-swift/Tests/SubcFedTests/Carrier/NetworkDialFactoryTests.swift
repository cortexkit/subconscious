import Foundation
import Network
import XCTest
@testable import SubcFed

/// End-to-end and boundary tests for FedNetworkDialFactory.
///
/// The full-path test runs the entire production wiring over a real localhost
/// socket: NWConnection byte stream → TCP outer records → Noise IK handshake →
/// record session → session engine hello+catalog to .ready, against an in-test
/// responder that speaks the daemon side of the protocol.
final class NetworkDialFactoryTests: XCTestCase {
    private let initiatorPrivateKey = Data(repeating: 0x11, count: 32)
    private let responderPrivateKey = Data(repeating: 0x22, count: 32)

    func testFullDialHandshakeAndEstablishOverRealSocketReachesReady() async throws {
        let responderKey = try FedNoiseKeyPair(privateKey: responderPrivateKey)
        let listener = try await TestTCPListener.start { connection in
            Task {
                try await Self.runResponderDaemon(
                    connection: connection,
                    staticKey: responderKey
                )
            }
        }
        defer { listener.stop() }

        let factory = FedNetworkDialFactory()
        let candidate = FedPeerCandidate.lanDirect(
            try FedLANDirectCandidate(candidateID: "lan-live", host: "127.0.0.1", port: listener.port)
        )
        let context = try makeContext(role: .initiator)

        let dialed = try await fedTestWithTimeout(nanoseconds: 20_000_000_000) {
            try await factory.dial(candidate: candidate, context: context)
        }
        try await fedTestWithTimeout(nanoseconds: 20_000_000_000) {
            try await dialed.engine.establish()
        }
        let phase = await dialed.engine.currentPhase
        XCTAssertEqual(phase, .ready)
        await dialed.engine.disconnect(reason: .disconnected)
        await dialed.transport.close()
    }

    func testDialRefusesGarbageHandshakeResponseAsResponderKeyMismatch() async throws {
        // A responder that lacks the pinned static key cannot produce a valid
        // IK message2. Simulate it answering message1 with well-framed garbage:
        // classification must be responderKeyMismatch (pinning), never a
        // generic transport error and never success.
        let listener = try await TestTCPListener.start { connection in
            Task {
                let stream = try await FedNetworkByteStream.start(connection)
                let carrier = FedTCPRecordCarrier(stream: stream)
                _ = try await carrier.receiveNoiseMessage()
                try await carrier.sendNoiseMessage(Data(repeating: 0x5A, count: 48))
            }
        }
        defer { listener.stop() }

        let factory = FedNetworkDialFactory()
        let candidate = FedPeerCandidate.lanDirect(
            try FedLANDirectCandidate(candidateID: "lan-evil", host: "127.0.0.1", port: listener.port)
        )
        let context = try makeContext(role: .initiator)

        do {
            _ = try await fedTestWithTimeout(nanoseconds: 20_000_000_000) {
                try await factory.dial(candidate: candidate, context: context)
            }
            XCTFail("dial against a responder without the pinned key must fail")
        } catch let failure as FedFailure {
            XCTAssertEqual(failure, .responderKeyMismatch)
        }
    }

    func testRelayCandidateIsRoutedToTheRelayUpgradeNotRefused() async throws {
        // SUPERSEDES Slice-1's `testRelayCandidateGetsTypedUnsupportedRefusal…`.
        // Slice 1 typed-refused relay candidates with `unsupportedCandidateClass`
        // because the relay carrier was not wired yet; Slice 2 implements that
        // path, so a relay candidate must now be ROUTED to the relay-pipe upgrade
        // (never the direct TCP connect, never refused). We observe the routing
        // via the injected seams: the relay upgrade is invoked exactly once and
        // the direct connect is never invoked for a relay candidate.
        let connectCount = CallCounter()
        let relayUpgradeCount = CallCounter()
        let factory = FedNetworkDialFactory(
            connect: { _, _ in
                await connectCount.increment()
                throw FedFailure.disconnected
            },
            relayUpgrade: { _ in
                await relayUpgradeCount.increment()
                throw FedFailure.disconnected
            }
        )
        let relay = FedPeerCandidate.relay(try FedRelayCandidate(
            candidateID: "relay-1",
            relayURL: URL(string: "wss://relay.example/pipe")!,
            pipeToken: Data(FedPublicTestSupport.pipeTokenWireText(
                pipeID: String(repeating: "0", count: 26),
                side: .a,
                deviceX25519PublicKey: try FedPublicTestSupport.localPublicKey(),
                tokenVersion: 1).utf8),
            accountID: "acct",
            pipeID: String(repeating: "0", count: 26),
            side: .a,
            tokenVersion: 1,
            accountSigningPublicKey: Data(repeating: 0x01, count: 32),
            accountKeyID: "key-1"
        ))

        // A relay dial needs the companion Ed25519 key for the relay PoP; supply
        // one so the path reaches the upgrade seam rather than refusing earlier.
        _ = try? await factory.dial(candidate: relay, context: try makeContext(role: .initiator, withCompanionKey: true))

        let relayCalls = await relayUpgradeCount.count
        let directCalls = await connectCount.count
        XCTAssertEqual(relayCalls, 1, "a relay candidate must take the relay-pipe upgrade path")
        XCTAssertEqual(directCalls, 0, "a relay candidate must never open a direct TCP socket")
    }

    func testRelayDialWithoutCompanionKeyRefusesBeforeConnecting() async throws {
        // The relay PoP answers the relay challenge with the companion Ed25519
        // key; a profile lacking it cannot redeem a pipe and must fail closed
        // BEFORE any relay socket is opened.
        let relayUpgradeCount = CallCounter()
        let factory = FedNetworkDialFactory(
            connect: { _, _ in throw FedFailure.disconnected },
            relayUpgrade: { _ in
                await relayUpgradeCount.increment()
                throw FedFailure.disconnected
            }
        )
        let relay = FedPeerCandidate.relay(try FedRelayCandidate(
            candidateID: "relay-1",
            relayURL: URL(string: "wss://relay.example/pipe")!,
            pipeToken: Data(FedPublicTestSupport.pipeTokenWireText(
                pipeID: String(repeating: "0", count: 26),
                side: .a,
                deviceX25519PublicKey: try FedPublicTestSupport.localPublicKey(),
                tokenVersion: 1).utf8),
            accountID: "acct",
            pipeID: String(repeating: "0", count: 26),
            side: .a,
            tokenVersion: 1,
            accountSigningPublicKey: Data(repeating: 0x01, count: 32),
            accountKeyID: "key-1"
        ))

        do {
            _ = try await factory.dial(candidate: relay, context: try makeContext(role: .initiator, withCompanionKey: false))
            XCTFail("a relay dial without the companion key must fail closed")
        } catch let failure as FedFailure {
            XCTAssertEqual(failure, .invalidProfile(field: "companionSigningPrivateKey"))
        }
        let relayCalls = await relayUpgradeCount.count
        XCTAssertEqual(relayCalls, 0, "no relay socket may open without the companion key")
    }

    func testRelayDialUsesCustomBudgetForSlowUpgradeAndProof() async throws {
        let pair = LoopbackWebSocketPair()
        let clock = SessionTimerClock()
        let factory = Self.slowRelayFactory(clock: clock, stream: pair.client)
        let context = try makeContext(role: .initiator, withCompanionKey: true,
                                      dialPolicy: FedDialPolicy(relayConnect: .seconds(10)), clock: clock)
        let candidate = try relayCandidate(for: context)
        let finished = XCTestExpectation(description: "relay dial finished")
        let dial = Task {
            defer { finished.fulfill() }
            return try await factory.dial(candidate: candidate, context: context)
        }
        defer {
            dial.cancel()
            clock.advance(seconds: 100)
            Task { await pair.client.close() }
        }

        // The clock starts at 1 s. Don't advance past the old timeout until
        // both upgrade timers are installed, or the race can hide a short budget.
        let upgradeTimers = try await relayTimers(clock) { $0.count == 2 }
        guard upgradeTimers == [5_000_000_000, 11_000_000_000] else {
            return XCTFail("expected a 10 s upgrade budget, got deadlines \(upgradeTimers)")
        }
        clock.advance(seconds: 4)

        // The challenge arrives another four seconds later. Its deadline must
        // start after the upgrade, not reuse the time left over from that step.
        let proofTimers = try await relayTimers(clock) { !$0.isEmpty && $0 != [11_000_000_000] }
        XCTAssertEqual(proofTimers, [15_000_000_000], "the proof exchange needs a fresh relay budget")
        clock.advance(seconds: 4)

        let responderKey = try FedNoiseKeyPair(privateKey: responderPrivateKey)
        let challenge = """
        {"type":"relay_challenge","challenge_id":"01HZRELAYCHALLENGE","nonce":"rr112233445566778899aabbccddeeff00112233445566778899aabbccddeeff","server_eph_x25519_pubkey":"\(responderKey.publicKey.lowercaseHex)","expires_at_ms":"1700000005000"}
        """
        let peer = Task {
            try await pair.server.send(.text(challenge))
            guard case .text? = try await pair.server.receive() else { throw FedCarrierError.carrierClosed }
            try await pair.server.send(.text("{\"type\":\"relay_ready\"}"))
            let carrier = FedWebSocketRecordCarrier(stream: pair.server)
            let message1 = try await carrier.receiveNoiseMessage()
            let response = try SessionNoiseResponder(staticKey: responderKey).respond(toMessage1: message1)
            try await carrier.sendNoiseMessage(response.message2)
        }

        guard await XCTWaiter.fulfillment(of: [finished], timeout: 2) == .completed else {
            return XCTFail("relay dial did not finish after the upgrade and proof")
        }
        let dialed = try await dial.value
        await dialed.transport.close()
        try await peer.value
    }

    func testRelayDialDefaultBudgetTimesOutAtThreeSeconds() async throws {
        let pair = LoopbackWebSocketPair()
        let clock = SessionTimerClock()
        let factory = Self.slowRelayFactory(clock: clock, stream: pair.client)
        let context = try makeContext(role: .initiator, withCompanionKey: true, clock: clock)
        let candidate = try relayCandidate(for: context)
        let finished = XCTestExpectation(description: "relay dial timed out")
        let dial = Task {
            defer { finished.fulfill() }
            return try await factory.dial(candidate: candidate, context: context)
        }
        defer {
            dial.cancel()
            clock.advance(seconds: 100)
            Task { await pair.client.close() }
        }

        let timers = try await relayTimers(clock) { $0.count == 2 }
        XCTAssertEqual(timers, [4_000_000_000, 5_000_000_000])
        clock.advance(seconds: 3)
        guard await XCTWaiter.fulfillment(of: [finished], timeout: 2) == .completed else {
            return XCTFail("relay dial did not time out at three seconds while the upgrade was pending")
        }
        do {
            _ = try await dial.value
            XCTFail("the default budget should time out before the upgrade completes")
        } catch let error as FedCarrierError {
            XCTAssertEqual(error, .timeout(.webSocketUpgrade))
        }
    }

    func testResponderRoleOnDirectCandidateIsRefusedWithoutConnecting() async throws {
        let connectCount = CallCounter()
        let factory = FedNetworkDialFactory(connect: { _, _ in
            await connectCount.increment()
            throw FedFailure.disconnected
        })
        let candidate = FedPeerCandidate.lanDirect(
            try FedLANDirectCandidate(candidateID: "lan-1", host: "192.168.1.10", port: 7700)
        )

        do {
            _ = try await factory.dial(candidate: candidate, context: try makeContext(role: .responder))
            XCTFail("a direct candidate this side does not initiate must be refused")
        } catch let failure as FedFailure {
            XCTAssertEqual(failure, .notDialOwner)
        }
        let calls = await connectCount.count
        XCTAssertEqual(calls, 0, "initiation withheld means no socket may be opened")
    }

    func testInjectedConnectReceivesCandidateHostAndPort() async throws {
        let recorded = EndpointRecorder()
        let factory = FedNetworkDialFactory(connect: { host, port in
            await recorded.record(host: host, port: port)
            throw FedFailure.disconnected
        })
        let candidate = FedPeerCandidate.lanDirect(
            try FedLANDirectCandidate(candidateID: "lan-1", host: "10.0.0.7", port: 4433)
        )

        _ = try? await factory.dial(candidate: candidate, context: try makeContext(role: .initiator))
        let endpoint = await recorded.endpoint
        XCTAssertEqual(endpoint?.host, "10.0.0.7")
        XCTAssertEqual(endpoint?.port, 4433)
    }

    // MARK: - Public-direct

    func testPublicDirectNonGlobalHostIsRefusedWithoutConnecting() async throws {
        let connectCount = CallCounter()
        let factory = FedNetworkDialFactory(connect: { _, _ in
            await connectCount.increment()
            throw FedFailure.disconnected
        })
        let cases: [(String, CandidateRejectionReason)] = [
            ("10.0.0.1", .addressClassNotAllowed),
            ("::ffff:127.0.0.1", .addressClassNotAllowed),
            ("example.com", .invalidAddress),
        ]
        for (host, expected) in cases {
            let candidate = FedPeerCandidate.publicDirect(
                try FedPublicDirectCandidate(candidateID: "pub-1", host: host, port: 7841)
            )
            do {
                _ = try await factory.dial(candidate: candidate, context: try makeContext(role: .initiator))
                XCTFail("\(host) must be refused before connecting")
            } catch let failure as FedFailure {
                XCTAssertEqual(failure, .candidateRejected(reason: expected), host)
            }
        }
        let calls = await connectCount.count
        XCTAssertEqual(calls, 0, "a refused public-direct host must never open a socket")
    }

    func testPublicDirectResponderRoleIsRefusedWithoutConnecting() async throws {
        let connectCount = CallCounter()
        let factory = FedNetworkDialFactory(connect: { _, _ in
            await connectCount.increment()
            throw FedFailure.disconnected
        })
        let candidate = FedPeerCandidate.publicDirect(
            try FedPublicDirectCandidate(candidateID: "pub-1", host: "93.184.215.14", port: 7841)
        )
        do {
            _ = try await factory.dial(candidate: candidate, context: try makeContext(role: .responder))
            XCTFail("a direct candidate this side does not initiate must be refused")
        } catch let failure as FedFailure {
            XCTAssertEqual(failure, .notDialOwner)
        }
        let calls = await connectCount.count
        XCTAssertEqual(calls, 0)
    }

    func testPublicDirectGlobalHostTakesTheDirectConnectPath() async throws {
        let recorded = EndpointRecorder()
        let factory = FedNetworkDialFactory(connect: { host, port in
            await recorded.record(host: host, port: port)
            throw FedFailure.disconnected
        })
        let candidate = FedPeerCandidate.publicDirect(
            try FedPublicDirectCandidate(candidateID: "pub-1", host: "93.184.215.14", port: 7841)
        )
        _ = try? await factory.dial(candidate: candidate, context: try makeContext(role: .initiator))
        let endpoint = await recorded.endpoint
        XCTAssertEqual(endpoint?.host, "93.184.215.14")
        XCTAssertEqual(endpoint?.port, 7841)
    }

    func testMainSessionSkipsForeignLANAndRetriesPublicAfterLANWinnerFailsNoise() async throws {
        let candidates = try [.lanDirect(FedLANDirectCandidate(candidateID: "off-subnet", host: "10.0.0.2", port: 9))]
            + directTestCandidates()
        let snapshot = try FedPublicTestSupport.observedHomeLAN()
        let key = try FedNoiseKeyPair(privateKey: responderPrivateKey)
        let pipe = RemotePairingPipe()
        let loser = DirectDialTestEOF()
        let log = DirectDialTestLog()
        let factory = FedNetworkDialFactory(connect: { host, _ in
            await log.record(host)
            if host == "192.168.1.2" { return loser }
            if host == "8.8.8.8" { return pipe.device }
            throw FedCarrierError.carrierClosed
        })
        let client = SubcFedClient(profile: try FedPublicTestSupport.humanProfile(candidates: candidates),
            keyStore: try FedPublicTestSupport.keyStore(), stateStore: FedMemoryStateStore(),
            observedNetwork: { snapshot }, dialFactory: factory)
        let peer = Task { try? await Self.runResponderDaemon(stream: pipe.target, staticKey: key) }
        do {
            try await client.connect()
        } catch {
            await pipe.close()
            throw error
        }
        let state = await client.state
        if case .ready = state {} else { XCTFail("expected ready, got \(state)") }
        let entries = await log.entries
        let writes = await loser.writes
        let closed = await loser.closed
        XCTAssertEqual(entries.map(\.host), ["192.168.1.2", "8.8.8.8"])
        XCTAssertGreaterThan(writes, 0)
        XCTAssertTrue(closed)
        await client.disconnect()
        _ = await peer.value
    }

    func testMainSessionReportsEveryFailedDirectCandidate() async throws {
        let snapshot = try FedPublicTestSupport.observedHomeLAN()
        let client = SubcFedClient(profile: try FedPublicTestSupport.humanProfile(candidates: directTestCandidates()),
            keyStore: try FedPublicTestSupport.keyStore(), stateStore: FedMemoryStateStore(),
            observedNetwork: { snapshot }, dialFactory: FedNetworkDialFactory(connect: { _, _ in throw FedCarrierError.carrierClosed }))
        do {
            try await client.connect()
            XCTFail("expected both direct candidates to fail")
        } catch let failure as FedFailure {
            XCTAssertEqual(failure, .allCandidatesFailed(["lan", "public"].map {
                CandidateFailure(candidateID: $0, stage: .carrierConnect, reason: .transport(.eof))
            }))
        }
        await client.disconnect()
    }

    // MARK: - Responder daemon

    /// Speaks the daemon side of the protocol over one accepted connection:
    /// outer TCP records, Noise IK responder, then a record-session hello and
    /// empty-catalog exchange, so the initiator's engine can reach .ready.
    private static func runResponderDaemon(
        connection: NWConnection,
        staticKey: FedNoiseKeyPair
    ) async throws {
        try await runResponderDaemon(stream: FedNetworkByteStream.start(connection), staticKey: staticKey)
    }

    private static func runResponderDaemon(stream: any FedTCPByteStream, staticKey: FedNoiseKeyPair) async throws {
        let carrier = FedTCPRecordCarrier(stream: stream)

        let responder = try SessionNoiseResponder(staticKey: staticKey)
        let message1 = try await carrier.receiveNoiseMessage()
        let (message2, material) = try responder.respond(toMessage1: message1)
        try await carrier.sendNoiseMessage(message2)
        let session = try FedNoiseRecordSession(transportMaterial: material, carrier: carrier)

        // Hello exchange. The computer sends its hello right behind message 2.
        var decoder = FedFrameStreamDecoder(negotiationComplete: false)
        let responderHello = FedHelloCodec.buildLocalHello(
            policy: try FedHelloPolicy(features: ["mgmt-v1", "effects-v1", "effects-v2"]),
            incarnation: "00000000-0000-4000-8000-00000000aaaa",
            ledgerEpoch: "11111111-1111-4111-8111-11111111bbbb",
            connectionAttemptID: nil
        )
        try await session.sendTransportPayload(
            try FedFrameCodec.encode(responderHello, negotiationComplete: false)
        )
        _ = try decoder.append(try await session.receiveTransportPayload())

        // Catalog exchange. Receive the origin's empty catalog, answer with ours.
        decoder.setNegotiation(complete: true, features: ["mgmt-v1", "effects-v1"])
        _ = try decoder.append(try await session.receiveTransportPayload())
        let catalog = FedCatalogCodec.emptySnapshotFrame(generation: 1)
        try await session.sendTransportPayload(
            try FedFrameCodec.encode(
                catalog,
                negotiationComplete: true,
                negotiatedFeatures: ["mgmt-v1", "effects-v1"]
            )
        )

        // Keep serving reads until the origin disconnects so keepalives or the
        // engine's receive loop do not race an early daemon exit.
        while true {
            _ = try await session.receiveTransportPayload()
        }
    }

    // MARK: - Context

    private static func slowRelayFactory(clock: SessionTimerClock, stream: LoopbackWebSocketStream) -> FedNetworkDialFactory {
        FedNetworkDialFactory(connect: { _, _ in throw FedFailure.disconnected }, relayUpgrade: { _ in
            try await clock.sleep(untilNanoseconds: 5_000_000_000)
            return stream
        })
    }

    private func relayTimers(_ clock: SessionTimerClock, matching: @escaping @Sendable ([UInt64]) -> Bool) async throws -> [UInt64] {
        try await fedTestWithTimeout {
            while true {
                let deadlines = clock.deadlines.sorted()
                if matching(deadlines) { return deadlines }
                try Task.checkCancellation()
                await Task.yield()
            }
        }
    }

    private func relayCandidate(for context: FedDialAttemptContext) throws -> FedPeerCandidate {
        let pipeID = String(repeating: "0", count: 26)
        let token = FedPublicTestSupport.pipeTokenWireText(pipeID: pipeID, side: .a,
            deviceX25519PublicKey: context.localPublicKey, tokenVersion: 1)
        return .relay(try FedRelayCandidate(candidateID: "relay-1", relayURL: URL(string: "wss://relay.example/pipe")!,
            pipeToken: Data(token.utf8), accountID: "acct", pipeID: pipeID, side: .a, tokenVersion: 1,
            accountSigningPublicKey: Data(repeating: 0x01, count: 32), accountKeyID: "key-1"))
    }

    private func makeContext(
        role: FedDialInitiationRole, withCompanionKey: Bool = false,
        dialPolicy: FedDialPolicy = FedDialPolicy(), clock: any FedMonotonicClock = SystemFedMonotonicClock()
    ) throws -> FedDialAttemptContext {
        let responderKey = try FedNoiseKeyPair(privateKey: responderPrivateKey)
        let initiatorKey = try FedNoiseKeyPair(privateKey: initiatorPrivateKey)
        return FedDialAttemptContext(
            attemptID: String(repeating: "a", count: 32),
            localPublicKey: initiatorKey.publicKey,
            localPrivateKey: initiatorPrivateKey,
            responderStaticPublicKey: responderKey.publicKey,
            companionSigningPrivateKey: withCompanionKey ? Data(repeating: 0x33, count: 32) : nil,
            dialPolicy: dialPolicy,
            helloPolicy: try FedHelloPolicy(),
            clock: clock,
            entropy: SystemFedNoiseEntropy(),
            stateStore: FedMemoryStateStore(),
            observedNetwork: try FedPublicTestSupport.observedHomeLAN(),
            initiationRole: role
        )
    }
}

private actor CallCounter {
    private(set) var count = 0
    func increment() { count += 1 }
}

private actor EndpointRecorder {
    private(set) var endpoint: (host: String, port: UInt16)?
    func record(host: String, port: UInt16) {
        endpoint = (host, port)
    }
}
