import Foundation
import XCTest
@testable import SubcFed

final class SubcFedClientEstablishmentTimingsTests: XCTestCase {
    func testReadySnapshotSeparatesAttestAndLateCatalog() async throws {
        let timings = try await establish(withAppAttest: true)
        XCTAssertEqual(timings.transportReadyAtMs, 1_000)
        XCTAssertEqual(timings.peerHelloReceivedAtMs, 1_120)
        XCTAssertEqual(timings.appAttestReturnedAtMs, 1_120 + 350)
        XCTAssertEqual(timings.localCatalogSentAtMs, 1_470 + 55)
        XCTAssertEqual(timings.peerCatalogAppliedAtMs, 1_525 + 900)
        XCTAssertEqual(timings.readyPublishedAtMs, 2_425 + 19)
    }

    func testReadySnapshotWithoutAppAttestHasNoProviderTimestamp() async throws {
        let timings = try await establish(withAppAttest: false)
        XCTAssertNil(timings.appAttestReturnedAtMs)
        XCTAssertEqual(timings.localCatalogSentAtMs, 1_120)
        XCTAssertEqual(timings.peerCatalogAppliedAtMs, 1_120 + 900)
    }

    private func establish(withAppAttest: Bool) async throws -> FedSessionEstablishmentTimings {
        let transport = EstablishmentTransport()
        let clock = FedFakeClock(nowNanoseconds: 1_000_000_000)
        let factory = RecordingDialFactory { _, context in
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
            await engine.setCatalogApplied { clock.advance(byMilliseconds: 19) }
            return FedDialedSession(engine: engine, transport: transport)
        }
        let client = SubcFedClient(
            profile: try FedPublicTestSupport.humanProfile(),
            keyStore: try FedPublicTestSupport.keyStore(),
            stateStore: FedMemoryStateStore(),
            observedNetwork: { try! FedPublicTestSupport.observedHomeLAN() },
            clock: clock,
            dialFactory: factory,
            appAttestProvider: withAppAttest ? TimedAppAttestProvider(clock: clock) : nil
        )
        let initial = await client.connection
        XCTAssertNil(initial.establishmentTimings)

        let connecting = Task { try await client.connect() }
        do {
            try await driveHandshake(transport: transport, clock: clock, withAppAttest: withAppAttest, client: client)
            try await waitUntil("ready snapshot") {
                if case .ready = await client.connection.state { return true }
                return false
            }
            let ready = await client.connection
            let timings = try XCTUnwrap(ready.establishmentTimings)
            try await connecting.value
            let sent = try await transport.loopback.sentFrames()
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

    private func driveHandshake(
        transport: EstablishmentTransport, clock: FedFakeClock, withAppAttest: Bool, client: SubcFedClient
    ) async throws {
        let features = ["mgmt-v1", "effects-v1"]
        let hello = FedHelloCodec.buildLocalHello(
            policy: try FedHelloPolicy(features: features),
            incarnation: "00000000-0000-4000-8000-0000000000aa",
            ledgerEpoch: "00000000-0000-4000-8000-0000000000bb",
            connectionAttemptID: String(repeating: "d", count: 32)
        )
        try await waitUntil("receive peer hello") { await transport.receiveCount == 1 }
        if withAppAttest { await transport.loopback.setHoldNextSend() }
        clock.advance(byMilliseconds: 120)
        await transport.loopback.enqueueInbound(try FedFrameCodec.encode(hello, negotiationComplete: false))
        if withAppAttest {
            try await waitUntil("send session assertion") { await transport.loopback.isSendHeld }
            clock.advance(byMilliseconds: 55)
            await transport.loopback.releaseHeldSend()
        }

        let catalog = FedFrame(type: "catalog", fields: ["generation": .integer(1)], body: peerCatalogBody)
        let encoded = try FedFrameCodec.encode(catalog, negotiatedFeatures: Set(features))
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

// Observe when the engine starts each read so advancing the clock cannot race
// the engine recording the preceding milestone.
private actor EstablishmentTransport: FedSessionByteTransport {
    let loopback = FedLoopbackByteTransport()
    private(set) var receiveCount = 0

    func send(_ bytes: Data) async throws { try await loopback.send(bytes) }

    func receive() async throws -> Data {
        receiveCount += 1
        return try await loopback.receive()
    }

    func close() async { await loopback.close() }
}

private struct TimedAppAttestProvider: FedAppAttestProvider {
    let clock: FedFakeClock

    func attestPairing(clientDataHash: Data) async throws -> FedPairingAttestation {
        throw FakeAttestError()
    }

    func sessionAssertion(clientDataHash: Data) async throws -> Data {
        clock.advance(byMilliseconds: 350)
        return Data([1, 2, 3])
    }
}
