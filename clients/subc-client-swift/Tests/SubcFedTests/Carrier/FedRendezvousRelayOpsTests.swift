import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

/// Control-WS relay-signaling tests for FedRendezvousClient (docs/rdv-wire.md
/// §6.6): opener sequence matching, exclusion of unsolicited side-b grants
/// from ordinary dials, cursor progression, and single-use grant redemption.
final class FedRendezvousRelayOpsTests: XCTestCase {

    private let peerPubkey = String(repeating: "2", count: 64)

    private func waitFor(_ condition: @escaping @Sendable () async -> Bool) async throws {
        try await fedTestWithTimeout(nanoseconds: 10_000_000_000) {
            while !(await condition()) {
                try await Task.sleep(nanoseconds: 2_000_000)
            }
        }
    }

    private func startRelayOpen(_ harness: RelayOpsHarness, nonceByte: String = "ab") -> Task<RdvRelayGrant, Error> {
        Task { [peerPubkey] in
            try await fedTestWithTimeout {
                try await harness.client.openRelayAndAwaitGrant(to: peerPubkey, nonce: String(repeating: nonceByte, count: 16))
            }
        }
    }

    // MARK: - relay_open send

    func testRelayOpenConsumesTheNextSessionSeqAndCarriesToAndNonce() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        let pending = startRelayOpen(harness)
        let open = try await harness.awaitRelayOpen()
        // hello consumed seq "1"; relay_open is the next device→server message.
        XCTAssertEqual(open.seq, "2", "relay_open consumes the next per-session seq after hello")
        XCTAssertEqual(open.to, peerPubkey)
        XCTAssertEqual(open.nonce, String(repeating: "ab", count: 16))
        try await harness.sendRelayGrant(serverSeq: "2", ofSeq: open.seq, side: .a, peer: peerPubkey)
        _ = try await pending.value
    }

    func testRelayOpenBeforeReadyIsRefused() async throws {
        // A client that has not reached the registry barrier may not open a relay
        // pipe toward a peer it has not discovered yet.
        let registry = RdvServerPeerRegistry()
        let identity = try FedRendezvousIdentity(
            accountId: "acct", tokenId: "tok", tokenVersion: "1", deviceToken: "opaque",
            x25519Key: try FedNoiseKeyPair(privateKey: Data(repeating: 0x11, count: 32)),
            ed25519PrivateKey: Data(repeating: 0x22, count: 32)
        )
        let key = try RdvWireFixtures.signingKey()
        let client = FedRendezvousClient(
            configuration: .init(
                controlURL: URL(string: "wss://rdv.test.invalid/v1/ws")!,
                identity: identity,
                signingKeyPin: RdvAccountSigningKeyPin(keyId: key.keyId, ed25519PublicKey: key.publicKey)
            )
        ) { _ in
            let pair = LoopbackWebSocketPair()
            await registry.add(pair.server)
            return pair.client
        }
        // Never connected → not ready.
        do {
            _ = try await client.openRelayAndAwaitGrant(to: peerPubkey, nonce: String(repeating: "00", count: 16))
            XCTFail("relay_open before ready must be refused")
        } catch let error as FedRendezvousError {
            XCTAssertEqual(error, .relayOpenRequiresReady)
        }
    }

    // MARK: - relay_grant handling, both sides

    func testDeadlineDropsLateGrantAndNextDialRedeemsItsOwnGrant() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        let clock = FedFakeClock()
        let deadline = FedStageDeadlineRunner(clock: clock)
        let ladder = FedDialLadder(rungTimeout: .seconds(15), clock: clock)
        let localKey = Data(repeating: 0x11, count: 32)
        let peerKey = Data(repeating: 0x22, count: 32)
        let completion = AsyncStream<Bool>.makeStream()
        let first = Task {
            try await deadline.run(stage: .relayAuthentication, duration: .seconds(15)) {
                defer { completion.continuation.finish() }
                do {
                    return try await ladder.establishRelayGrant(
                        client: harness.client, responderPublicKey: peerKey, localPublicKey: localKey,
                        nonce: String(repeating: "aa", count: 16), nowMs: 1_700_000_000_000
                    )
                } catch is CancellationError {
                    completion.continuation.yield(true)
                    throw CancellationError()
                }
            }
        }
        let abandoned = try await harness.awaitRelayOpen()
        clock.advance(byMilliseconds: 15_000)
        do {
            _ = try await first.value
            XCTFail("the first dial must hit the relay authentication deadline")
        } catch let error as FedDeadlineError {
            XCTAssertEqual(error, .timedOut(.relayAuthentication))
        }
        // The deadline can return before its operation unwinds. Observe the
        // cancellation before giving the server's late reply to the client.
        do {
            let cancelled = try await fedTestWithTimeout {
                var completions = completion.stream.makeAsyncIterator()
                return await completions.next()
            }
            XCTAssertEqual(cancelled, true)
        } catch is FedTestTimeout {
            XCTFail("the cancelled dial kept waiting for its relay grant")
        }

        try await harness.sendRelayGrant(serverSeq: "2", ofSeq: abandoned.seq, side: .a, peer: peerPubkey)
        try await waitFor { await harness.client.relayGrantCount == 1 }
        let lateGrant = await harness.client.lastRelayGrant
        XCTAssertNil(lateGrant, "a grant for the abandoned open must not be delivered or buffered")

        let second = Task {
            try await ladder.establishRelayGrant(
                client: harness.client, responderPublicKey: peerKey, localPublicKey: localKey,
                nonce: String(repeating: "bb", count: 16), nowMs: 1_700_000_000_000
            )
        }
        let retry = try await harness.awaitRelayOpen()
        let retryPipeID = "01HZRETRYRETRYRETRYRETRY00"
        try await harness.sendRelayGrant(serverSeq: "3", ofSeq: retry.seq, side: .a, peer: peerPubkey, pipeID: retryPipeID)
        let grant = try await fedTestWithTimeout { try await second.value }
        XCTAssertEqual(grant.ofSeq, retry.seq)
        XCTAssertEqual(grant.pipeID, retryPipeID)
        let redeemed = await harness.client.isGrantRedeemed(pipeID: retryPipeID)
        XCTAssertTrue(redeemed)
    }

    func testOutOfOrderOpenerGrantsAreDeliveredByOfSeq() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        let first = startRelayOpen(harness)
        let firstOpen = try await harness.awaitRelayOpen()
        let second = startRelayOpen(harness, nonceByte: "cd")
        let secondOpen = try await harness.awaitRelayOpen()

        try await harness.sendRelayGrant(serverSeq: "2", ofSeq: secondOpen.seq, side: .a, peer: peerPubkey)
        try await harness.sendRelayGrant(serverSeq: "3", ofSeq: firstOpen.seq, side: .a, peer: peerPubkey)
        let grant = try await first.value
        let secondGrant = try await second.value

        XCTAssertEqual(grant.side, .a)
        XCTAssertEqual(grant.ofSeq, firstOpen.seq)
        XCTAssertEqual(secondGrant.ofSeq, secondOpen.seq)
        XCTAssertTrue(grant.isOpenerGrant)
        XCTAssertEqual(grant.peer, peerPubkey)
    }

    func testTargetSideBUnsolicitedGrantIsNotDeliveredToOrdinaryDial() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        let pending = startRelayOpen(harness)
        let open = try await harness.awaitRelayOpen()
        try await harness.sendRelayGrant(serverSeq: "2", ofSeq: nil, side: .b, peer: peerPubkey)
        try await waitFor { await harness.client.relayGrantCount == 1 }
        let published = await harness.client.lastRelayGrant
        XCTAssertNil(published)
        try await harness.sendRelayGrant(serverSeq: "3", ofSeq: open.seq, side: .a, peer: peerPubkey)
        let grant = try await pending.value
        XCTAssertEqual(grant.side, .a)
        XCTAssertEqual(grant.serverSeq, "3")
    }

    func testGrantArrivingBeforeOpenSendReturnsIsDelivered() async throws {
        let sendGate = AsyncStream<Void>.makeStream()
        defer { sendGate.continuation.finish() }
        let harness = try await RelayOpsHarness.connect(
            localX25519Priv: Data(repeating: 0x11, count: 32)
        ) { message in
            guard case .text(let text) = message,
                  (try? RdvRelayOpen.decode(RdvJSONValue.parseObject(Data(text.utf8)))) != nil else { return }
            // The server has the open, but the send has not returned to the client.
            var releases = sendGate.stream.makeAsyncIterator()
            _ = await releases.next()
        }
        defer { Task { await harness.client.disconnect() } }

        let pending = startRelayOpen(harness)
        let open = try await harness.awaitRelayOpen()
        try await harness.sendRelayGrant(serverSeq: "2", ofSeq: open.seq, side: .a, peer: peerPubkey)
        try await waitFor { await harness.client.relayGrantCount == 1 }
        sendGate.continuation.finish()
        let grant = try await pending.value
        XCTAssertEqual(grant.ofSeq, open.seq)
    }

    func testGrantRacingCancellationSettlesOnlyItsOwnOpen() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        let pending = startRelayOpen(harness)
        let open = try await harness.awaitRelayOpen()
        async let reply: Void = harness.sendRelayGrant(serverSeq: "2", ofSeq: open.seq, side: .a, peer: peerPubkey)
        pending.cancel()
        try await reply
        do {
            let grant = try await pending.value
            XCTAssertEqual(grant.ofSeq, open.seq)
        } catch is CancellationError {
            // Either completion can win the race.
        }

        let retry = startRelayOpen(harness, nonceByte: "cd")
        let retryOpen = try await harness.awaitRelayOpen()
        try await harness.sendRelayGrant(serverSeq: "3", ofSeq: retryOpen.seq, side: .a, peer: peerPubkey)
        let grant = try await retry.value
        XCTAssertEqual(grant.ofSeq, retryOpen.seq)
    }

    func testClosingControlSocketEndsPendingRelayOpen() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        let pending = startRelayOpen(harness)
        _ = try await harness.awaitRelayOpen()
        await harness.server.close()
        do {
            _ = try await pending.value
            XCTFail("a relay open must end when its control socket closes")
        } catch let error as FedRendezvousError {
            XCTAssertEqual(error, .relayGrantSessionEnded)
        }
    }

    // MARK: - relay_grant participates in the server_seq cursor

    func testInSequenceRelayGrantAdvancesTheCursorForLaterSignedFrames() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        // Barrier was server_seq 1 → cursor expects 2. A relay_grant at 2 applies
        // and advances the cursor to 3…
        try await harness.sendRelayGrant(serverSeq: "2", ofSeq: nil, side: .b, peer: peerPubkey)
        try await waitFor { await harness.client.relayGrantCount == 1 }

        // …so a signed delta at 3 is in-sequence (applied, no resync). Were the
        // grant not counted, this delta would read as a gap and force a resync.
        let device = RdvTestSigning.registryRow(x25519: peerPubkey, name: "phone")
        let delta = RdvTestSigning.registryDeltaPayload(serverSeq: "3", device: device, change: "added")
        try await harness.sendSignedPayload(delta)
        try await waitFor { [peerPubkey] in await harness.client.deviceRow(forPubkey: peerPubkey) != nil }

        let resyncs = await harness.client.resyncCount
        XCTAssertEqual(resyncs, 0, "the relay_grant must advance the cursor, not open a gap")
    }

    func testRegressionRelayGrantIsDroppedWithoutResync() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        // Cursor expects 2; a grant replaying server_seq 1 is a regression →
        // dropped + counted, never acted on, no resync.
        try await harness.sendRelayGrant(serverSeq: "1", ofSeq: nil, side: .b, peer: peerPubkey)
        try await waitFor { await harness.client.droppedFrameCount == 1 }
        let grants = await harness.client.relayGrantCount
        XCTAssertEqual(grants, 0, "a regressed grant is dropped, not delivered")
        let resyncs = await harness.client.resyncCount
        XCTAssertEqual(resyncs, 0)
    }

    // MARK: - grant single-use + expiry

    func testExpiredGrantIsRefusedAtRedemption() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        let pending = startRelayOpen(harness)
        let open = try await harness.awaitRelayOpen()
        try await harness.sendRelayGrant(serverSeq: "2", ofSeq: open.seq, side: .a, peer: peerPubkey)
        let grant = try await pending.value

        // The grant's redemption TTL ends at expires_at_ms (1700000060000 in the
        // harness); redeeming at/after it is expired (zero remaining ms).
        do {
            try await harness.client.redeemRelayGrant(grant, nowMs: 1_700_000_060_000)
            XCTFail("an expired grant must be refused")
        } catch let error as FedRelayGrantLedger.RedemptionError {
            XCTAssertEqual(error, .expired)
        }
        let redeemed = await harness.client.isGrantRedeemed(pipeID: grant.pipeID)
        XCTAssertFalse(redeemed, "a refused redemption must not mark the pipe spent")
    }

    func testGrantIsSingleUseAcrossRedemptions() async throws {
        let harness = try await RelayOpsHarness.connect(localX25519Priv: Data(repeating: 0x11, count: 32))
        defer { Task { await harness.client.disconnect() } }

        let pending = startRelayOpen(harness)
        let open = try await harness.awaitRelayOpen()
        try await harness.sendRelayGrant(serverSeq: "2", ofSeq: open.seq, side: .a, peer: peerPubkey)
        let grant = try await pending.value

        // First redemption inside the TTL succeeds…
        try await harness.client.redeemRelayGrant(grant, nowMs: 1_700_000_000_000)
        let redeemed = await harness.client.isGrantRedeemed(pipeID: grant.pipeID)
        XCTAssertTrue(redeemed)

        // …a second attempt on the same pipe is refused as already redeemed and is
        // never retried (single-use), even though the TTL has not elapsed.
        do {
            try await harness.client.redeemRelayGrant(grant, nowMs: 1_700_000_000_000)
            XCTFail("a redeemed grant must not be redeemable again")
        } catch let error as FedRelayGrantLedger.RedemptionError {
            XCTAssertEqual(error, .alreadyRedeemed)
        }
    }
}

extension RelayOpsHarness {
    /// Send a signed payload (e.g. a registry_delta) through the test signing key.
    func sendSignedPayload(_ payload: RdvJSONObject) async throws {
        try await server.send(.text(try RdvTestSigning.signedEnvelopeText(signPayload: payload)))
    }
}
