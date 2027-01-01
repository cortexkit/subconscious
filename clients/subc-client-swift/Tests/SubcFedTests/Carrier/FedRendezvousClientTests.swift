import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

/// State-machine tests for the rendezvous control-WS client (docs/rdv-wire.md
/// §4). A scripted in-memory WebSocket peer drives the connection: no live
/// network. The peer plays the AccountDO — it issues the hello_challenge,
/// verifies the client's hello dual-PoP server-side, then pushes signed
/// registry state. These prove the connection state machine: the hello PoP
/// handshake, the registry_snapshot truth barrier, delta application, the
/// per-recipient server_seq cursor (gap → resync, regression → drop), the
/// key_id lockout, notice-only device_joined, tombstones, and refresh.
final class FedRendezvousClientTests: XCTestCase {

    private let pubkeyA = String(repeating: "1", count: 64)
    private let pubkeyB = String(repeating: "2", count: 64)
    private let pubkeyC = String(repeating: "3", count: 64)

    // MARK: - Setup helpers

    private func makeIdentity() throws -> (FedRendezvousIdentity, Curve25519.Signing.PublicKey) {
        let deviceX25519 = try FedNoiseKeyPair(privateKey: Data(repeating: 0x11, count: 32))
        let ed25519Bytes = Data(repeating: 0x22, count: 32)
        let deviceEd25519 = try Curve25519.Signing.PrivateKey(rawRepresentation: ed25519Bytes)
        let identity = try FedRendezvousIdentity(
            accountId: "acct-test",
            tokenId: "token-test",
            tokenVersion: "5",
            deviceToken: "opaque-device-token",
            x25519Key: deviceX25519,
            ed25519PrivateKey: ed25519Bytes
        )
        return (identity, deviceEd25519.publicKey)
    }

    private func signingPin() throws -> RdvAccountSigningKeyPin {
        let key = try RdvWireFixtures.signingKey()
        return RdvAccountSigningKeyPin(keyId: key.keyId, ed25519PublicKey: key.publicKey)
    }

    private func makeClient(identity: FedRendezvousIdentity, pin: RdvAccountSigningKeyPin) -> (FedRendezvousClient, RdvServerPeerRegistry) {
        let registry = RdvServerPeerRegistry()
        let configuration = FedRendezvousClient.Configuration(
            controlURL: URL(string: "wss://rdv.test.invalid/v1/ws")!,
            identity: identity,
            signingKeyPin: pin
        )
        let client = FedRendezvousClient(configuration: configuration) { _ in
            let pair = LoopbackWebSocketPair()
            await registry.add(pair.server)
            return pair.client
        }
        return (client, registry)
    }

    private func awaitPeer(registry: RdvServerPeerRegistry, index: Int) async throws -> LoopbackWebSocketStream {
        try await fedTestWithTimeout(nanoseconds: 10_000_000_000) { () -> LoopbackWebSocketStream in
            while true {
                if let peer = await registry.peer(at: index) { return peer }
                try await Task.sleep(nanoseconds: 2_000_000)
            }
        }
    }

    private func waitFor(_ condition: @escaping @Sendable () async -> Bool) async throws {
        try await fedTestWithTimeout(nanoseconds: 10_000_000_000) {
            while !(await condition()) {
                try await Task.sleep(nanoseconds: 2_000_000)
            }
        }
    }

    /// Drive the server half of the hello handshake: issue the challenge, read
    /// the client's hello, and verify its dual-PoP exactly as the AccountDO would
    /// (reconstruct the §2.3 hello context, verify both proofs). Returns the hello.
    @discardableResult
    private func driveHello(
        server: LoopbackWebSocketStream,
        identity: FedRendezvousIdentity,
        deviceEd25519Pub: Curve25519.Signing.PublicKey
    ) async throws -> RdvHello {
        let serverEphPriv = Curve25519.KeyAgreement.PrivateKey()
        let serverEphPubHex = serverEphPriv.publicKey.rawRepresentation.lowercaseHex
        let challengeId = "01HZTESTCHALLENGE"
        let nonce = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
        let challengeText = try RdvTestSigning.helloChallengeText(
            challengeId: challengeId,
            nonce: nonce,
            serverEphX25519PubkeyHex: serverEphPubHex
        )
        try await server.send(.text(challengeText))

        // Bounded so a client that fails to answer surfaces as a test failure
        // instead of hanging the suite.
        let message = try await fedTestWithTimeout { () -> FedWebSocketMessage? in
            try await server.receive()
        }
        guard let message, case .text(let helloText) = message else {
            throw FedCarrierError.carrierClosed
        }
        let hello = try RdvHello.decode(try RdvJSONValue.parseObject(Data(helloText.utf8)))

        // Server-side dual-PoP verification.
        XCTAssertEqual(hello.seq, "1", "hello consumes per-session seq 1")
        XCTAssertEqual(hello.challengeId, challengeId)
        let context: [String: String] = [
            "domain": "rdv-v1/hello",
            "account_id": identity.accountId,
            "token_id": identity.tokenId,
            "token_version": identity.tokenVersion,
            "challenge_id": hello.challengeId,
            "nonce": nonce,
            "server_eph_x25519_pubkey": serverEphPubHex,
            "x25519_pubkey_hex": identity.x25519Key.publicKey.lowercaseHex,
        ]
        let canonical = try RdvCanonicalJSON.canonicalize(.object(RdvJSONObject(context.mapValues { RdvJSONValue.string($0) })))
        let contextHash = Data(SHA256.hash(data: canonical))
        XCTAssertTrue(
            deviceEd25519Pub.isValidSignature(try Data(hex: hello.ed25519SigHex), for: contextHash),
            "hello ed25519 signature must verify against the reconstructed hello context"
        )
        let deviceX25519Pub = try Curve25519.KeyAgreement.PublicKey(rawRepresentation: identity.x25519Key.publicKey)
        let dh = try serverEphPriv.sharedSecretFromKeyAgreement(with: deviceX25519Pub).withUnsafeBytes { Data($0) }
        let hmacKey = Data(SHA256.hash(data: Data(FedDualPoP.proofKeyDomain.utf8) + dh))
        let expectedProof = Data(HMAC<SHA256>.authenticationCode(for: contextHash, using: SymmetricKey(data: hmacKey)))
        XCTAssertEqual(try Data(hex: hello.x25519ProofHex), expectedProof, "hello x25519 proof must verify server-side")

        return hello
    }

    /// Push a plain (unsigned) `refusal`. Like `relay_grant`, a refusal is
    /// dispatched through the per-recipient queue and consumes a `server_seq`
    /// from the contiguous space.
    private func sendRefusal(
        server: LoopbackWebSocketStream,
        serverSeq: String,
        ofType: String,
        ofSeq: String,
        code: String
    ) async throws {
        let fields: [String: RdvJSONValue] = [
            "type": .string("refusal"),
            "server_seq": .string(serverSeq),
            "of_type": .string(ofType),
            "of_seq": .string(ofSeq),
            "code": .string(code),
            "message": .string("peer unreachable"),
        ]
        let text = try RdvCanonicalJSON.canonicalString(.object(RdvJSONObject(fields)))
        try await server.send(.text(text))
    }

    private func sendSigned(
        server: LoopbackWebSocketStream,
        payload: RdvJSONObject,
        wirePayload: RdvJSONObject? = nil,
        keyId: String? = nil
    ) async throws {
        let text = try RdvTestSigning.signedEnvelopeText(signPayload: payload, wirePayload: wirePayload, keyId: keyId)
        try await server.send(.text(text))
    }

    /// Full connect dance: spawn connect, drive the hello handshake on the new
    /// peer, push the barrier snapshot, and await readiness. Returns the server
    /// peer for further driving.
    @discardableResult
    private func connectWithBarrier(
        client: FedRendezvousClient,
        registry: RdvServerPeerRegistry,
        identity: FedRendezvousIdentity,
        deviceEd25519Pub: Curve25519.Signing.PublicKey,
        snapshotPayload: RdvJSONObject,
        peerIndex: Int = 0
    ) async throws -> LoopbackWebSocketStream {
        let connectTask = Task { try await client.connect() }
        let server = try await awaitPeer(registry: registry, index: peerIndex)
        try await driveHello(server: server, identity: identity, deviceEd25519Pub: deviceEd25519Pub)
        try await sendSigned(server: server, payload: snapshotPayload)
        try await fedTestWithTimeout { try await connectTask.value }
        return server
    }

    private func rowA(candidateCount: Int) -> RdvJSONObject {
        var candidates: [RdvJSONObject] = [RdvTestSigning.candidate(kind: "relay", provenance: "observed")]
        for i in 0..<candidateCount {
            candidates.append(RdvTestSigning.candidate(kind: "lan", provenance: "observed", addr: "192.168.1.\(i):7841"))
        }
        return RdvTestSigning.registryRow(x25519: pubkeyA, name: "mac", candidates: candidates)
    }

    private func rowB() -> RdvJSONObject {
        RdvTestSigning.registryRow(x25519: pubkeyB, name: "phone")
    }

    private func rowC() -> RdvJSONObject {
        RdvTestSigning.registryRow(x25519: pubkeyC, name: "tablet")
    }

    private func snapshot(_ serverSeq: String, _ devices: [RdvJSONObject]) -> RdvJSONObject {
        RdvTestSigning.registrySnapshotPayload(serverSeq: serverSeq, devices: devices)
    }

    private func delta(_ serverSeq: String, _ device: RdvJSONObject, _ change: String) -> RdvJSONObject {
        RdvTestSigning.registryDeltaPayload(serverSeq: serverSeq, device: device, change: change)
    }

    // MARK: - epoch_push JWS builders

    /// base64url (RFC 4648 §5, no padding) encode — the compact-JWS segment
    /// alphabet the client's epoch_push parser decodes.
    private func base64URLEncode(_ data: Data) -> String {
        data.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    /// Build a compact CKCRED-shaped JWS whose payload segment encodes `claims`.
    /// The header and signature segments are opaque filler: the client parses
    /// the payload but does NOT verify the signature (the worker does that), so
    /// their contents are irrelevant to decoding.
    private func epochPushJWS(claims: [String: Any]) throws -> String {
        let payloadData = try JSONSerialization.data(withJSONObject: claims)
        let header = base64URLEncode(Data(#"{"alg":"EdDSA"}"#.utf8))
        let payload = base64URLEncode(payloadData)
        let signature = base64URLEncode(Data(repeating: 0xAB, count: 64))
        return "\(header).\(payload).\(signature)"
    }

    /// A well-formed epoch_push CKCRED claims set (every field valid).
    private func validEpochPushClaims() -> [String: Any] {
        [
            "typ": "epoch_push",
            "org": "org-acme",
            "account": "acct-123",
            "new_epoch": "8",
            "reason": "revoked",
        ]
    }

    /// The rdv-wire signed-payload object for an epoch_push carrying `jws`.
    private func epochPushObject(jws: String) -> RdvJSONObject {
        RdvJSONObject(["type": .string("epoch_push"), "jws": .string(jws)])
    }

    // MARK: - Tests

    func testConnectHandshakeBarrierAndMirrorQuery() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        let isReady = await client.isReady
        XCTAssertTrue(isReady)
        let state = await client.state
        XCTAssertEqual(state, .ready)

        // Candidate-mirror query API (the dial ladder reads this): candidates by
        // pubkey.
        let candidates = await client.candidates(forPubkey: pubkeyA)
        XCTAssertEqual(candidates?.count, 2) // relay + 1 lan
        let row = await client.deviceRow(forPubkey: pubkeyA)
        XCTAssertEqual(row?.name, "mac")
        let mirror = await client.currentMirror()
        XCTAssertEqual(mirror.count, 1)
        let missing = await client.candidates(forPubkey: pubkeyB)
        XCTAssertNil(missing)

        await client.disconnect()
        let disconnected = await client.state
        XCTAssertEqual(disconnected, .disconnected)
    }

    // Case robustness, both halves. The fixture key MUST contain hex letters:
    // an all-digit key (like pubkeyA) is unchanged by .uppercased(), which
    // makes any case test over it vacuous — the first draft of this test had
    // exactly that defect.
    //
    // Insert half: a NON-CONFORMING server sending uppercase pubkey hex (the
    // wire guarantee says lowercase — the worker's requireHex refuses
    // uppercase at enrollment; this defends against a server-side regression)
    // must still produce rows findable by conforming lowercase lookups.
    // Query half: a caller passing uppercase hex must find a
    // conformingly-stored row. A miss on either half renders as "0
    // candidates", byte-identical to a peer publishing nothing — the exact
    // two-states-one-output confusion that misdirected a live incident.
    func testMirrorKeyCaseNormalizationBothHalves() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let letteredKey = String(repeating: "ab", count: 32)
        let row = RdvTestSigning.registryRow(
            x25519: letteredKey.uppercased(), // non-conforming server case
            name: "mac",
            candidates: [
                RdvTestSigning.candidate(kind: "relay", provenance: "observed"),
                RdvTestSigning.candidate(kind: "lan", provenance: "observed", addr: "192.168.1.0:7841"),
            ]
        )
        try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [row])
        )

        // Insert half: lowercase lookup finds the uppercase-inserted row.
        let viaLower = await client.candidates(forPubkey: letteredKey)
        XCTAssertEqual(viaLower?.count, 2, "uppercase server key must normalize on insert")
        // Query half: uppercase lookup finds the same row.
        let viaUpper = await client.candidates(forPubkey: letteredKey.uppercased())
        XCTAssertEqual(viaUpper?.count, 2, "uppercase caller key must normalize at query")
        // nil vs [] is load-bearing: an absent peer answers nil, never [].
        let absent = await client.candidates(forPubkey: String(repeating: "cd", count: 32))
        XCTAssertNil(absent)
        await client.disconnect()
    }

    func testRegistrySnapshotSupersedesPriorMirror() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1), rowB()])
        )
        let initialMirror = await client.currentMirror()
        XCTAssertEqual(initialMirror.count, 2)

        // A later VERIFIED snapshot is authoritative: it supersedes the whole
        // prior mirror and resets the cursor (even at a non-contiguous seq).
        try await sendSigned(server: server, payload: snapshot("5", [rowC()]))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyC) != nil }

        let finalMirror = await client.currentMirror()
        XCTAssertEqual(finalMirror.count, 1)
        let a = await client.deviceRow(forPubkey: pubkeyA)
        let b = await client.deviceRow(forPubkey: pubkeyB)
        let c = await client.deviceRow(forPubkey: pubkeyC)
        XCTAssertNil(a)
        XCTAssertNil(b)
        XCTAssertNotNil(c)
        await client.disconnect()
    }

    func testDeltaApplication() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        // updated A (more candidates) at seq 2.
        try await sendSigned(server: server, payload: delta("2", rowA(candidateCount: 3), "updated"))
        try await waitFor { await client.candidates(forPubkey: self.pubkeyA)?.count == 4 }

        // added B at seq 3.
        try await sendSigned(server: server, payload: delta("3", rowB(), "added"))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyB) != nil }

        // removed A at seq 4.
        try await sendSigned(server: server, payload: delta("4", rowA(candidateCount: 3), "removed"))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyA) == nil }

        let b = await client.deviceRow(forPubkey: pubkeyB)
        XCTAssertNotNil(b)
        let mirror = await client.currentMirror()
        XCTAssertEqual(mirror.count, 1)
        await client.disconnect()
    }

    func testSeqGapTriggersResync() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        // In-sequence delta at seq 2.
        try await sendSigned(server: server, payload: delta("2", rowA(candidateCount: 2), "updated"))
        try await waitFor { await client.candidates(forPubkey: self.pubkeyA)?.count == 3 }

        // Gap: a frame at seq 5 (skips 3 and 4) → quarantine + resync. The client
        // tears down this peer and reconnects, creating a second server peer.
        try await sendSigned(server: server, payload: delta("5", rowA(candidateCount: 3), "updated"))

        let server2 = try await awaitPeer(registry: registry, index: 1)
        try await driveHello(server: server2, identity: identity, deviceEd25519Pub: edPub)
        // Fresh barrier on the new session supersedes the old mirror.
        try await sendSigned(server: server2, payload: snapshot("1", [rowC()]))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyC) != nil }

        let resyncCount = await client.resyncCount
        let gapCount = await client.gapCount
        let peerCount = await registry.count
        let ready = await client.isReady
        let a = await client.deviceRow(forPubkey: pubkeyA)
        let c = await client.deviceRow(forPubkey: pubkeyC)
        XCTAssertEqual(resyncCount, 1)
        XCTAssertEqual(gapCount, 1)
        XCTAssertEqual(peerCount, 2)
        XCTAssertTrue(ready)
        XCTAssertNil(a, "old mirror superseded by the fresh barrier")
        XCTAssertNotNil(c)
        await client.disconnect()
    }

    /// What waits for a phone that has seen the computer A removed twice and joined again. The service sends all of it with every session.
    private func replay(_ second: RdvJSONObject) -> [RdvJSONObject] {
        func tombstone(_ seq: String, generation: String, supersession: String, enrollment: String) -> RdvJSONObject {
            RdvJSONObject(["type": .string("tombstone"), "server_seq": .string(seq), "x25519_pubkey_hex": .string(pubkeyA),
                           "enrollment_id": .string(enrollment), "generation": .string(generation),
                           "supersession_generation": .string(supersession), "issued_at_ms": .string("1783419580000")])
        }
        return [tombstone("2", generation: "1", supersession: "4", enrollment: "01HZFIRST"), second,
                tombstone("4", generation: "2", supersession: "9", enrollment: "01HZSECOND")]
    }

    private func rowA(enrollment: String, supersession: String) -> RdvJSONObject {
        var fields = rowA(candidateCount: 1).storage
        fields["enrollment_id"] = .string(enrollment)
        fields["supersession_generation"] = .string(supersession)
        return RdvJSONObject(fields)
    }

    func testRemovalsThatWaitAreReadAndLeaveAComputerThatJoinedAgain() async throws {
        let (identity, edPub) = try makeIdentity()
        for (row, stays) in [(rowA(enrollment: "01HZTHIRD", supersession: "11"), true), (rowA(enrollment: "01HZSECOND", supersession: "8"), false)] {
            let (client, registry) = makeClient(identity: identity, pin: try signingPin())
            let server = try await connectWithBarrier(client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
                                                      snapshotPayload: snapshot("1", [row]))
            for payload in replay(delta("3", rowC(), "added")) { try await sendSigned(server: server, payload: payload) }
            try await sendSigned(server: server, payload: delta("5", rowB(), "added"))
            try await waitFor { await client.deviceRow(forPubkey: self.pubkeyB) != nil }
            let (kept, unread, resyncs) = (await client.deviceRow(forPubkey: pubkeyA), await client.undecodablePayloadCount, await client.resyncCount)
            XCTAssertEqual(kept != nil, stays)
            XCTAssertEqual(unread, 0)
            XCTAssertEqual(resyncs, 0)
            await client.disconnect()
        }
    }

    /// Something that this build can't read waits in every session, and another message waits behind it.
    func testSessionsThatEndAtOnceFollowEachOtherMoreAndMoreSlowly() async throws {
        let (identity, edPub) = try makeIdentity(), pin = try signingPin()
        let registry = RdvServerPeerRegistry(), clock = PairingRelayClock()
        let client = FedRendezvousClient(configuration: .init(controlURL: URL(string: "wss://rdv.test.invalid/v1/ws")!, identity: identity,
                                                              signingKeyPin: pin), clock: clock, streamFactory: { _ in
            let pair = LoopbackWebSocketPair()
            await registry.add(pair.server)
            return pair.client
        }, readDeletionAfterForbiddenUpgrade: { nil })
        var unreadable = rowA(candidateCount: 1).storage
        unreadable["new_lineage_field"] = .string("1")
        let waiting = [delta("2", RdvJSONObject(unreadable), "updated"), delta("3", rowB(), "added")]
        var server = try await connectWithBarrier(client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
                                                  snapshotPayload: snapshot("1", []))
        let second: UInt64 = 1_000_000_000
        for (session, wait) in [0, 1, 2, 4, 8, 16, 32, 60, 60].enumerated() {
            for payload in waiting { try await sendSigned(server: server, payload: payload) }
            if wait > 0 {
                try await waitFor { clock.deadlines.count == session }
                XCTAssertEqual(clock.deadlines.last, clock.nowNanoseconds() + UInt64(wait) * second)
                let opened = await registry.count
                XCTAssertEqual(opened, session + 1)
                clock.advance(UInt64(wait) * 1_000)
            }
            server = try await awaitPeer(registry: registry, index: session + 1)
            try await driveHello(server: server, identity: identity, deviceEd25519Pub: edPub)
            try await sendSigned(server: server, payload: snapshot("1", []))
            try await waitFor { await client.isReady }
        }
        // A session that held for a minute is a good one, so the next gap is repaired at once.
        clock.advance(60_000)
        for payload in waiting { try await sendSigned(server: server, payload: payload) }
        _ = try await awaitPeer(registry: registry, index: 10)
        await client.disconnect()
    }

    func testKeyIdMismatchIsLockout() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        // A correctly-signed payload but a key_id differing from the pin → the
        // §2.2 account_key_mismatch lockout: stop consuming cloud state.
        try await sendSigned(server: server, payload: delta("2", rowA(candidateCount: 2), "updated"), keyId: "ffffffffffffffff")
        try await waitFor { await client.isLockedOut }

        let state = await client.state
        guard case .lockout(let error) = state else {
            XCTFail("expected lockout state, got \(state)")
            return
        }
        guard case .accountKeyMismatch(let received, _) = error else {
            XCTFail("expected accountKeyMismatch, got \(error)")
            return
        }
        XCTAssertEqual(received, "ffffffffffffffff")
        // The delta was NOT applied (lockout stops consumption): mirror keeps the
        // barrier value (relay + 1 lan = 2 candidates).
        let candidates = await client.candidates(forPubkey: pubkeyA)
        XCTAssertEqual(candidates?.count, 2)
    }

    func testInvalidSignatureDroppedAndCursorNotAdvanced() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        // Tampered delta at seq 2: signed bytes differ from the wire payload, so
        // verification fails — dropped, counted, and the cursor does NOT advance.
        let realDelta = delta("2", rowA(candidateCount: 2), "updated")
        let tamperedDelta = delta("2", rowA(candidateCount: 3), "updated")
        try await sendSigned(server: server, payload: realDelta, wirePayload: tamperedDelta)
        try await waitFor { await client.invalidSignatureCount == 1 }
        let candidatesAfterTamper = await client.candidates(forPubkey: pubkeyA)
        XCTAssertEqual(candidatesAfterTamper?.count, 2, "tampered delta must not apply")

        // A valid delta at the SAME seq 2 now applies — proving the bad frame did
        // not consume the cursor.
        try await sendSigned(server: server, payload: realDelta)
        try await waitFor { await client.candidates(forPubkey: self.pubkeyA)?.count == 3 }
        let invalidCount = await client.invalidSignatureCount
        XCTAssertEqual(invalidCount, 1)
        await client.disconnect()
    }

    func testRegressionIsDropped() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        try await sendSigned(server: server, payload: delta("2", rowA(candidateCount: 2), "updated"))
        try await waitFor { await client.candidates(forPubkey: self.pubkeyA)?.count == 3 }

        // A regression (seq 2 again) is dropped + counted, never acted on.
        try await sendSigned(server: server, payload: delta("2", rowA(candidateCount: 3), "updated"))
        try await waitFor { await client.droppedFrameCount == 1 }
        let candidates = await client.candidates(forPubkey: pubkeyA)
        XCTAssertEqual(candidates?.count, 3, "regression must not change the mirror")
        await client.disconnect()
    }

    func testDeviceJoinedIsNoticeOnly() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        // device_joined is NOTICE-ONLY: surfaced, but never overwrites registry truth.
        let joined = RdvJSONObject([
            "type": .string("device_joined"),
            "server_seq": .string("2"),
            "join_event_id": .string("01HZJOINEVENT"),
            "device": .object(rowB()),
            "issued_at_ms": .string("1783419580000"),
        ])
        try await sendSigned(server: server, payload: joined)
        try await waitFor { await client.joinNotices.count == 1 }

        let bRow = await client.deviceRow(forPubkey: pubkeyB)
        XCTAssertNil(bRow, "device_joined must not add to the mirror")
        let notices = await client.joinNotices
        XCTAssertEqual(notices.first?.joinEventId, "01HZJOINEVENT")
        await client.disconnect()
    }

    func testTombstoneRemovesFromMirror() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1), rowB()])
        )

        let tombstone = RdvJSONObject([
            "type": .string("tombstone"),
            "server_seq": .string("2"),
            "x25519_pubkey_hex": .string(pubkeyA),
            "enrollment_id": .string("01HZENROLL"),
            "generation": .string("3"),
            "issued_at_ms": .string("1783419580000"),
        ])
        try await sendSigned(server: server, payload: tombstone)
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyA) == nil }

        let bRow = await client.deviceRow(forPubkey: pubkeyB)
        XCTAssertNotNil(bRow)
        let tombstones = await client.tombstones
        XCTAssertEqual(tombstones.count, 1)
        await client.disconnect()
    }

    func testRefreshTearsDownAndReconnects() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )
        let initialPeers = await registry.count
        XCTAssertEqual(initialPeers, 1)

        // refresh() (the app calls this on network change): tear down + reconnect.
        // A fresh connect re-barriers with a new snapshot on a new peer.
        let refreshTask = Task { try await client.refresh() }
        let server2 = try await awaitPeer(registry: registry, index: 1)
        try await driveHello(server: server2, identity: identity, deviceEd25519Pub: edPub)
        try await sendSigned(server: server2, payload: snapshot("1", [rowC()]))
        try await fedTestWithTimeout { try await refreshTask.value }

        let ready = await client.isReady
        let peerCount = await registry.count
        let cRow = await client.deviceRow(forPubkey: pubkeyC)
        let aRow = await client.deviceRow(forPubkey: pubkeyA)
        XCTAssertTrue(ready)
        XCTAssertEqual(peerCount, 2)
        XCTAssertNotNil(cRow)
        XCTAssertNil(aRow)
        await client.disconnect()
    }

    // MARK: - Overlapping calls and sockets that nobody owns

    /// A client whose socket number `held` (from 0) opens only when `gate` does,
    /// also if the client no longer wants it.
    private func makeClient(
        identity: FedRendezvousIdentity, holding held: Int, gate: SocketGate
    ) throws -> (FedRendezvousClient, RdvServerPeerRegistry) {
        let registry = RdvServerPeerRegistry()
        let dials = SocketGate.Counter()
        let configuration = FedRendezvousClient.Configuration(
            controlURL: URL(string: "wss://rdv.test.invalid/v1/ws")!,
            identity: identity,
            signingKeyPin: try signingPin()
        )
        let client = FedRendezvousClient(configuration: configuration) { _ in
            if await dials.next() == held { await gate.pass() }
            let pair = LoopbackWebSocketPair()
            await registry.add(pair.server)
            return pair.client
        }
        return (client, registry)
    }

    /// The client's end closes both queues of the pair.
    private func assertClosed(_ server: LoopbackWebSocketStream, _ message: String = "the client left its socket open",
                              file: StaticString = #filePath, line: UInt = #line) async {
        do {
            try await server.send(.text("{}"))
            XCTFail(message, file: file, line: line)
        } catch {}
    }

    private func assertFollowsDeltas(_ client: FedRendezvousClient, on server: LoopbackWebSocketStream) async throws {
        try await sendSigned(server: server, payload: delta("2", rowB(), "added"))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyB) != nil }
        let ready = await client.isReady
        XCTAssertTrue(ready)
    }

    func testOverlappingRefreshesEndOnOneConnection() async throws {
        let (identity, edPub) = try makeIdentity()
        for firstSocketIsOpen in [true, false] {
            let gate = SocketGate()
            let (client, registry) = try makeClient(identity: identity, holding: 0, gate: gate)
            if firstSocketIsOpen { await gate.open() }
            let begun = expectation(description: "the second refresh has begun")
            let finished = XCTestExpectation(description: "both refreshes have returned")
            finished.expectedFulfillmentCount = 2

            let first = await client.start(refreshing: true, finished: finished)
            if firstSocketIsOpen {
                _ = try await awaitPeer(registry: registry, index: 0)
            } else {
                try await waitFor { await gate.isHolding }
            }
            let second = await client.start(refreshing: true, begun: begun, finished: finished)
            await fulfillment(of: [begun], timeout: 10)
            _ = await client.state // the second call is in the client now
            await gate.open()

            let server = try await awaitPeer(registry: registry, index: 1)
            try await driveHello(server: server, identity: identity, deviceEd25519Pub: edPub)
            try await sendSigned(server: server, payload: snapshot("1", [rowA(candidateCount: 1)]))
            guard await XCTWaiter.fulfillment(of: [finished], timeout: 10) == .completed else {
                return XCTFail("a refresh waits for an answer that another reader took")
            }
            try await first.value
            try await second.value

            let peerCount = await registry.count
            XCTAssertEqual(peerCount, 2)
            let abandoned = try await awaitPeer(registry: registry, index: 0)
            await assertClosed(abandoned)
            try await assertFollowsDeltas(client, on: server)
            await client.disconnect()
        }
    }

    func testOverlappingConnectsShareOneConnection() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())
        let begun = expectation(description: "the second connect has begun")
        let finished = XCTestExpectation(description: "both connects have returned")
        finished.expectedFulfillmentCount = 2

        let first = await client.start(refreshing: false, finished: finished)
        let server = try await awaitPeer(registry: registry, index: 0)
        let second = await client.start(refreshing: false, begun: begun, finished: finished)
        await fulfillment(of: [begun], timeout: 10)
        _ = await client.state

        try await driveHello(server: server, identity: identity, deviceEd25519Pub: edPub)
        try await sendSigned(server: server, payload: snapshot("1", [rowA(candidateCount: 1)]))
        guard await XCTWaiter.fulfillment(of: [finished], timeout: 10) == .completed else {
            return XCTFail("the second connect opened a socket of its own")
        }
        try await first.value
        try await second.value
        let peerCount = await registry.count
        XCTAssertEqual(peerCount, 1)
        try await assertFollowsDeltas(client, on: server)
        await client.disconnect()
    }

    func testConnectWhileConnectedMovesToTheNewSocket() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())
        let old = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )
        let new = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowC()]), peerIndex: 1
        )
        await assertClosed(old)
        // The service ends the replaced session.
        await old.outbox.close(error: .close(.superseded))
        try await assertFollowsDeltas(client, on: new)
        await client.disconnect()
    }

    func testDisconnectClosesASocketThatAResyncOpensAfterwards() async throws {
        let (identity, edPub) = try makeIdentity()
        let gate = SocketGate()
        let (client, registry) = try makeClient(identity: identity, holding: 1, gate: gate)
        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )
        try await sendSigned(server: server, payload: delta("5", rowB(), "added")) // a gap
        try await waitFor { await gate.isHolding }

        let begun = expectation(description: "disconnect has begun")
        let finished = XCTestExpectation(description: "disconnect has returned")
        await client.startDisconnect(begun: begun, finished: finished)
        await fulfillment(of: [begun], timeout: 10)
        _ = await client.state
        await gate.open()
        guard await XCTWaiter.fulfillment(of: [finished], timeout: 10) == .completed else {
            return XCTFail("disconnect waits for a session that it should have ended")
        }

        let late = try await awaitPeer(registry: registry, index: 1)
        await assertClosed(late, "the device still looks online")
        let state = await client.state
        XCTAssertEqual(state, .disconnected)
    }

    func testDisconnectEndsARunningConnect() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())
        let finished = expectation(description: "connect has returned")
        let connecting = await client.start(refreshing: false, finished: finished)
        let server = try await awaitPeer(registry: registry, index: 0)
        await client.disconnect()
        await fulfillment(of: [finished], timeout: 10)
        do {
            try await connecting.value
            XCTFail("disconnect ended the connection first")
        } catch {}
        await assertClosed(server)
        let state = await client.state
        XCTAssertEqual(state, .disconnected)

        let next = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)]), peerIndex: 1
        )
        try await assertFollowsDeltas(client, on: next)
        await client.disconnect()
    }

    func testCallsInAnyOrderAllReturnAndTheClientConnectsAgain() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())
        let priorities: [[TaskPriority]] = [[.medium, .medium, .medium], [.low, .medium, .high]]
        for number in 0..<(27 * priorities.count) {
            let calls = [number / 9 % 3, number / 3 % 3, number % 3].map { ClientCall.allCases[$0] }
            let name = "\(calls), priorities \(number / 27)"
            let begun = expectation(description: "\(name) have begun")
            let finished = XCTestExpectation(description: "\(name) have returned")
            begun.expectedFulfillmentCount = calls.count
            finished.expectedFulfillmentCount = calls.count
            await client.startAll(Array(zip(calls, priorities[number / 27])), begun: begun, finished: finished)
            await fulfillment(of: [begun], timeout: 10)

            // No server answers here, so this has to end a connect that is still running.
            let disconnecting = expectation(description: "the last disconnect has begun")
            let disconnected = XCTestExpectation(description: "the last disconnect has returned")
            await client.startDisconnect(begun: disconnecting, finished: disconnected)
            await fulfillment(of: [disconnecting], timeout: 10)
            guard await XCTWaiter.fulfillment(of: [finished, disconnected], timeout: 10) == .completed else {
                return XCTFail("\(name): the client waits for itself")
            }
            let state = await client.state
            XCTAssertEqual(state, .disconnected, name)
        }

        let peers = await registry.count
        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)]), peerIndex: peers
        )
        try await assertFollowsDeltas(client, on: server)
        await client.disconnect()
    }

    func testARefusedConnectClosesItsSocketAndSaysSo() async throws {
        let (identity, _) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())
        let connecting = Task { try await client.connect() }
        let server = try await awaitPeer(registry: registry, index: 0)
        try await sendRefusal(server: server, serverSeq: "1", ofType: "hello", ofSeq: "1", code: "unauthorized")
        do {
            try await connecting.value
            XCTFail("expected the refusal")
        } catch {
            guard case FedRendezvousError.refused(let refusal) = error else { return XCTFail("\(error)") }
            XCTAssertEqual(refusal.code, "unauthorized")
        }
        await assertClosed(server)
        let state = await client.state
        guard case .failed = state else { return XCTFail("the client still says \(state)") }
    }

    // MARK: - epoch_push (membership revocation)

    /// An earlier contract had no server_seq here.
    func testEpochPushFromAnOlderServiceDecodesWithoutServerSeq() throws {
        let jws = try epochPushJWS(claims: validEpochPushClaims())
        let payload = try RdvSignedPayload.decode(epochPushObject(jws: jws))
        guard case .epochPush(let push) = payload else {
            return XCTFail("expected epochPush, got \(payload)")
        }
        // The parsed CKCRED revocation claims.
        XCTAssertEqual(push.org, "org-acme")
        XCTAssertEqual(push.account, "acct-123")
        XCTAssertEqual(push.newEpoch, "8")
        XCTAssertEqual(push.reason, .revoked)
        XCTAssertNil(payload.serverSeq)
    }

    func testEpochPushClaimsMatchProducerMintedVectors() throws {
        // Every other epoch_push test here hand-builds its claims, so they encode
        // what this repo BELIEVES the producer emits. This one reads the vectors
        // the producing repo mints, which is the only source that can disagree.
        //
        // It disagreed: the credential producer serializes `new_epoch` as a JSON
        // NUMBER, and the hand-built claims all used a string. Because the claim
        // rides a REVOCATION, refusing the producer's shape drops the revocation
        // and the device keeps serving -- strictness on this one field fails OPEN,
        // which is why fed-core accepts both shapes and normalizes at the parse
        // boundary.
        let lines = try RdvWireFixtures.jsonlLines("epoch-push-claims.jsonl")
        XCTAssertEqual(lines.count, 15, "vendored vector count changed; re-sync from subc-federation")

        var okCount = 0
        var rejectCount = 0
        for line in lines {
            guard let vector = try JSONSerialization.jsonObject(with: line) as? [String: Any],
                  let vectorId = vector["vector_id"] as? String,
                  let expected = vector["expected"] as? String,
                  let claimBytes = Self.rawJSONObjectSlice(of: "jws_payload", in: line)
            else {
                return XCTFail("malformed vector line")
            }
            // The claim bytes are carried through VERBATIM rather than parsed and
            // re-encoded. Foundation's JSON writer renders an integral double as
            // `7`, so a round trip through `[String: Any]` erases exactly the
            // distinction two of these vectors exist to test -- the assertion
            // would still pass, over an input the decoder can no longer receive.
            let object = epochPushObject(jws: Self.compactJWS(payload: claimBytes))

            if expected == "ok" {
                okCount += 1
                let push = try XCTUnwrap(
                    try? RdvEpochPush.decode(object),
                    "\(vectorId): producer-minted claims must decode"
                )
                // Both wire shapes normalize to the same canonical text, so
                // nothing downstream can observe which one arrived.
                XCTAssertEqual(
                    push.newEpoch,
                    vector["expected_new_epoch"] as? String,
                    "\(vectorId): new_epoch must normalize to the canonical decimal text"
                )
            } else {
                rejectCount += 1
                XCTAssertThrowsError(
                    try RdvEpochPush.decode(object),
                    "\(vectorId): out-of-contract claims must be refused"
                )
            }
        }
        // Both outcomes must be present, or the loop proves only that the decoder
        // is constant in one direction.
        XCTAssertEqual(okCount, 4)
        XCTAssertEqual(rejectCount, 11)
    }

    /// The raw bytes of the JSON object stored at `key`, sliced out of `line`
    /// without parsing, so number literals keep the exact form the producer
    /// wrote (`7.0` stays a float, not an integer).
    private static func rawJSONObjectSlice(of key: String, in line: Data) -> Data? {
        let bytes = [UInt8](line)
        guard let marker = "\"\(key)\":".data(using: .utf8).map({ [UInt8]($0) }),
              let start = Self.firstIndex(of: marker, in: bytes)
        else { return nil }
        var index = start + marker.count
        while index < bytes.count, bytes[index] == UInt8(ascii: " ") { index += 1 }
        guard index < bytes.count, bytes[index] == UInt8(ascii: "{") else { return nil }
        // Brace matching is safe here only because these fixtures carry no braces
        // inside string values; the reader below rejects anything unbalanced.
        var depth = 0
        var cursor = index
        while cursor < bytes.count {
            if bytes[cursor] == UInt8(ascii: "{") { depth += 1 }
            if bytes[cursor] == UInt8(ascii: "}") {
                depth -= 1
                if depth == 0 { return Data(bytes[index...cursor]) }
            }
            cursor += 1
        }
        return nil
    }

    private static func firstIndex(of needle: [UInt8], in haystack: [UInt8]) -> Int? {
        guard !needle.isEmpty, haystack.count >= needle.count else { return nil }
        for start in 0...(haystack.count - needle.count)
        where Array(haystack[start..<(start + needle.count)]) == needle {
            return start
        }
        return nil
    }

    /// A compact JWS whose payload segment is exactly `payload`. Header and
    /// signature are opaque filler: the client parses the payload and does not
    /// verify the signature (the worker does), so their contents cannot matter.
    private static func compactJWS(payload: Data) -> String {
        func encode(_ data: Data) -> String {
            data.base64EncodedString()
                .replacingOccurrences(of: "+", with: "-")
                .replacingOccurrences(of: "/", with: "_")
                .replacingOccurrences(of: "=", with: "")
        }
        return "\(encode(Data(#"{"alg":"EdDSA"}"#.utf8))).\(encode(payload)).\(encode(Data(repeating: 0xAB, count: 64)))"
    }

    func testEpochPushJWSValidationRejectsBadClaims() throws {
        func object(overriding overrides: [String: Any]) throws -> RdvJSONObject {
            var claims = validEpochPushClaims()
            for (key, value) in overrides { claims[key] = value }
            return epochPushObject(jws: try epochPushJWS(claims: claims))
        }

        // 1. typ != "epoch_push" → REJECT.
        XCTAssertThrowsError(try RdvEpochPush.decode(try object(overriding: ["typ": "not_epoch_push"]))) { error in
            guard case RdvJSONError.wrongType(let field) = error else { return XCTFail("got \(error)") }
            XCTAssertEqual(field, "typ")
        }
        // 2. empty org → REJECT.
        XCTAssertThrowsError(try RdvEpochPush.decode(try object(overriding: ["org": ""]))) { error in
            guard case RdvJSONError.missingField(let field) = error else { return XCTFail("got \(error)") }
            XCTAssertEqual(field, "org")
        }
        // 3. empty account → REJECT.
        XCTAssertThrowsError(try RdvEpochPush.decode(try object(overriding: ["account": ""]))) { error in
            guard case RdvJSONError.missingField(let field) = error else { return XCTFail("got \(error)") }
            XCTAssertEqual(field, "account")
        }
        // 4. UNKNOWN reason → REFUSE, fail closed (never ignore).
        XCTAssertThrowsError(try RdvEpochPush.decode(try object(overriding: ["reason": "frobnicated"]))) { error in
            guard case RdvJSONError.wrongType(let field) = error else { return XCTFail("got \(error)") }
            XCTAssertEqual(field, "reason")
        }

        // Robustness: a malformed JWS (not three non-empty segments) and a
        // non-decimal new_epoch also reject.
        XCTAssertThrowsError(try RdvEpochPush.decode(epochPushObject(jws: "only-one-segment")))
        XCTAssertThrowsError(try RdvEpochPush.decode(try object(overriding: ["new_epoch": "8.0"])))
    }

    /// A `refusal` is dispatched through the same per-recipient queue as signed
    /// payloads and `relay_grant`, so it consumes a `server_seq` and MUST advance
    /// the cursor. Before the fix the handler stored the refusal and returned
    /// without advancing, so the very next frame read as a gap — and because
    /// refusals arrive in bursts exactly when a dial ladder is falling through
    /// rungs on a bad link, that turned into a burst of full registry resyncs
    /// over a metered connection.
    func testRefusalAdvancesCursorAndDoesNotTripResync() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        // A refusal at seq 2 consumes that sequence number (cursor → 3).
        try await sendRefusal(
            server: server, serverSeq: "2", ofType: "relay_open", ofSeq: "7",
            code: "peer_unreachable"
        )
        try await waitFor { await client.lastRefusal?.code == "peer_unreachable" }

        // The next in-sequence frame is seq 3, which applies ONLY if the refusal
        // advanced the cursor to 3. Under the old code the cursor was still at 2,
        // so this delta read as seq > expected → gap → resync.
        try await sendSigned(server: server, payload: delta("3", rowB(), "added"))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyB) != nil }

        let gapCount = await client.gapCount
        let resyncCount = await client.resyncCount
        XCTAssertEqual(gapCount, 0, "a refusal must not leave the cursor behind")
        XCTAssertEqual(resyncCount, 0, "a refusal must not trigger a resync")
        await client.disconnect()
    }

    /// A refusal replayed after a reconnect classifies as already-seen and must
    /// not be surfaced a second time — a duplicate would otherwise double-complete
    /// a pending relay_open.
    func testReplayedRefusalIsDroppedNotResurfaced() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        try await sendRefusal(
            server: server, serverSeq: "2", ofType: "relay_open", ofSeq: "7",
            code: "peer_unreachable"
        )
        try await waitFor { await client.lastRefusal?.code == "peer_unreachable" }

        // Replay the SAME sequence number carrying a different code. It is behind
        // the cursor, so it must be dropped rather than replacing lastRefusal.
        try await sendRefusal(
            server: server, serverSeq: "2", ofType: "relay_open", ofSeq: "7",
            code: "rate_limited"
        )
        try await sendSigned(server: server, payload: delta("3", rowB(), "added"))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyB) != nil }

        let lastCode = await client.lastRefusal?.code
        let resyncCount = await client.resyncCount
        XCTAssertEqual(lastCode, "peer_unreachable", "a replayed refusal must not be resurfaced")
        XCTAssertEqual(resyncCount, 0, "a replayed refusal must not trigger a resync")
        await client.disconnect()
    }

    func testEpochPushKeepsTheSequenceWithAndWithoutItsOwnNumber() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        // In-sequence delta at seq 2 (cursor → 3).
        try await sendSigned(server: server, payload: delta("2", rowA(candidateCount: 2), "updated"))
        try await waitFor { await client.candidates(forPubkey: self.pubkeyA)?.count == 3 }

        // One from an older service, without a server_seq, lands between seq 2
        // and seq 3.
        let jws = try epochPushJWS(claims: validEpochPushClaims())
        try await sendSigned(server: server, payload: epochPushObject(jws: jws))
        try await waitFor { await client.epochPushes.count == 1 }

        // Had it advanced the cursor, seq 3 would be a regression and be dropped.
        try await sendSigned(server: server, payload: delta("3", rowB(), "added"))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyB) != nil }

        // Today's service gives it a number of its own. Without counting it, seq 5 would be a gap.
        var numbered = epochPushObject(jws: jws).storage
        numbered["server_seq"] = .string("4")
        try await sendSigned(server: server, payload: RdvJSONObject(numbered))
        try await sendSigned(server: server, payload: delta("5", rowC(), "added"))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyC) != nil }

        let gapCount = await client.gapCount
        let resyncCount = await client.resyncCount
        let dropped = await client.droppedFrameCount
        let peerCount = await registry.count
        let pushes = await client.epochPushes
        XCTAssertEqual(gapCount, 0, "epoch_push must not trip gap detection")
        XCTAssertEqual(resyncCount, 0, "epoch_push must not trigger a resync")
        XCTAssertEqual(dropped, 0, "neither an epoch_push nor a delta is dropped")
        XCTAssertEqual(peerCount, 1, "no reconnect: the epoch_push did not quarantine the stream")
        XCTAssertEqual(pushes.map(\.serverSeq), [nil, "4"])
        XCTAssertEqual(pushes.first?.org, "org-acme")
        XCTAssertEqual(pushes.first?.reason, .revoked)
        await client.disconnect()
    }

    func testInvalidEpochPushIsDroppedWithoutResync() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        // An epoch_push whose JWS carries an UNKNOWN reason must be refused (fail
        // closed): dropped at decode, never recorded, and — carrying no
        // server_seq — it must not disturb the cursor or trip a resync.
        var claims = validEpochPushClaims()
        claims["reason"] = "frobnicated"
        let jws = try epochPushJWS(claims: claims)
        try await sendSigned(server: server, payload: epochPushObject(jws: jws))

        // The next in-sequence delta at seq 2 still applies — proving the
        // refused epoch_push neither advanced the cursor nor quarantined the
        // stream.
        try await sendSigned(server: server, payload: delta("2", rowA(candidateCount: 2), "updated"))
        try await waitFor { await client.candidates(forPubkey: self.pubkeyA)?.count == 3 }

        let pushes = await client.epochPushes
        let gapCount = await client.gapCount
        let resyncCount = await client.resyncCount
        XCTAssertEqual(pushes.count, 0, "refused epoch_push must not be recorded")
        XCTAssertEqual(gapCount, 0)
        XCTAssertEqual(resyncCount, 0)
        await client.disconnect()
    }

    /// rdv-wire refuses unknown fields in registry rows by design, because those
    /// decide who may connect.
    ///
    /// The drop itself is correct — acting on a payload the client cannot fully
    /// read would be worse. What must not happen is dropping it SILENTLY, so a
    /// signature-verified payload that fails to decode is counted, leaving
    /// evidence that this build is behind the server's wire shape.
    func testAVerifiedButUndecodablePayloadIsCountedRatherThanDroppedSilently() async throws {
        let (identity, edPub) = try makeIdentity()
        let (client, registry) = makeClient(identity: identity, pin: try signingPin())

        let server = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        let before = await client.undecodablePayloadCount
        XCTAssertEqual(before, 0)

        // A field beside the row is a newer service's, and older clients ignore it.
        var beside = delta("2", rowB(), "added").storage
        beside["some_future_field"] = .string("value")
        try await sendSigned(server: server, payload: RdvJSONObject(beside))
        try await waitFor { await client.deviceRow(forPubkey: self.pubkeyB) != nil }

        // The same inside the row can't be read. It is correctly signed, so it passes verification.
        var row = rowA(candidateCount: 2).storage
        row["some_future_field"] = .string("value")
        try await sendSigned(server: server, payload: delta("3", RdvJSONObject(row), "updated"))

        try await waitFor { await client.undecodablePayloadCount == 1 }

        // And it genuinely did not apply: the registry still holds what the
        // barrier snapshot established, compared against that same row rather
        // than a hand-counted number.
        let expected = await { () -> Int in
            let baseline = self.rowA(candidateCount: 1)
            guard case .array(let list)? = baseline["candidates"] else { return -1 }
            return list.count
        }()
        let candidates = await client.candidates(forPubkey: pubkeyA)
        XCTAssertEqual(candidates?.count, expected, "an undecodable payload must not apply")
    }

    // MARK: - Keepalive wiring

    /// The control stream MUST have liveness probing started by the client.
    /// This fences the wiring, not the probe: the original hole was a fully
    /// written `ping()` with zero call sites, so an assertion that the probe
    /// WORKS proves nothing about whether anything STARTS it. Recorded on the
    /// fake the factory hands out; asserted against the client's published
    /// cadence constants so a drive-by constant change shows up here too.
    func testControlStreamKeepaliveIsWired() async throws {
        let (identity, edPub) = try makeIdentity()
        let registry = RdvServerPeerRegistry()
        let capturedClientEnds = RdvCapturedStreams()
        let configuration = FedRendezvousClient.Configuration(
            controlURL: URL(string: "wss://rdv.test.invalid/v1/ws")!,
            identity: identity,
            signingKeyPin: try signingPin()
        )
        let client = FedRendezvousClient(configuration: configuration) { _ in
            let pair = LoopbackWebSocketPair()
            await registry.add(pair.server)
            await capturedClientEnds.add(pair.client)
            return pair.client
        }

        _ = try await connectWithBarrier(
            client: client, registry: registry, identity: identity, deviceEd25519Pub: edPub,
            snapshotPayload: snapshot("1", [rowA(candidateCount: 1)])
        )

        let maybeControlEnd = await capturedClientEnds.first
        let controlEnd = try XCTUnwrap(maybeControlEnd)
        let starts = await controlEnd.keepaliveStarts
        XCTAssertEqual(starts.count, 1, "control stream keepalive must be started exactly once")
        XCTAssertEqual(starts.first?.0, FedRendezvousClient.keepaliveInterval)
        XCTAssertEqual(starts.first?.1, FedRendezvousClient.keepalivePongDeadline)

        await client.disconnect()
    }

    /// Both polarities of the liveness verdict. `pongProves` is the pure core
    /// of the URLSession keepalive loop (the loop itself needs a live socket):
    /// a pong stamped after the ping proves the link; an older pong is stale
    /// evidence from a previous cycle; no pong is no evidence.
    func testKeepalivePongVerdictBothPolarities() {
        let before = ContinuousClock.now
        let pingAt = before.advanced(by: .milliseconds(5))
        let after = pingAt.advanced(by: .milliseconds(5))
        XCTAssertTrue(FedURLSessionWebSocketStream.pongProves(lastPong: after, pingSentAt: pingAt))
        XCTAssertTrue(FedURLSessionWebSocketStream.pongProves(lastPong: pingAt, pingSentAt: pingAt))
        XCTAssertFalse(FedURLSessionWebSocketStream.pongProves(lastPong: before, pingSentAt: pingAt))
        XCTAssertFalse(FedURLSessionWebSocketStream.pongProves(lastPong: nil, pingSentAt: pingAt))
    }
}

/// Captures the CLIENT ends the stream factory hands to the rendezvous client,
/// so tests can assert what the client did to its own stream.
actor RdvCapturedStreams {
    private var streams: [LoopbackWebSocketStream] = []
    var first: LoopbackWebSocketStream? { streams.first }
    func add(_ stream: LoopbackWebSocketStream) {
        streams.append(stream)
    }
}

/// Holds the opening of a socket, also for a caller that was cancelled.
private actor SocketGate {
    actor Counter {
        private var count = 0
        func next() -> Int { defer { count += 1 }; return count }
    }

    private var waiting: CheckedContinuation<Void, Never>?
    private var isOpen = false
    var isHolding: Bool { waiting != nil }

    func pass() async {
        guard !isOpen else { return }
        await withCheckedContinuation { waiting = $0 }
    }

    func open() {
        isOpen = true
        waiting?.resume()
        waiting = nil
    }
}

private enum ClientCall: CaseIterable {
    case connect, refresh, disconnect
}

/// The calls run on the client's actor from `begun` to their first wait, so once
/// `begun` is fulfilled, any answer from the client means that the call is in it.
private extension FedRendezvousClient {
    func start(refreshing: Bool, begun: XCTestExpectation? = nil, finished: XCTestExpectation) -> Task<Void, Error> {
        Task {
            defer { finished.fulfill() }
            begun?.fulfill()
            if refreshing { try await refresh() } else { try await connect() }
        }
    }

    /// Every call is put into the actor's queue before the one ahead of it runs. So
    /// it comes before the first turn of the task that the earlier call starts, and
    /// with a higher priority its own task comes first, too.
    func startAll(_ calls: [(ClientCall, TaskPriority)], begun: XCTestExpectation, finished: XCTestExpectation) {
        guard let (call, priority) = calls.first else { return }
        Task(priority: priority) {
            startAll(Array(calls.dropFirst()), begun: begun, finished: finished)
            begun.fulfill()
            switch call {
            case .connect: try? await connect()
            case .refresh: try? await refresh()
            case .disconnect: await disconnect()
            }
            finished.fulfill()
        }
    }

    func startDisconnect(begun: XCTestExpectation, finished: XCTestExpectation) {
        Task {
            begun.fulfill()
            await disconnect()
            finished.fulfill()
        }
    }
}
