import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

final class FedAccountDeletionTests: XCTestCase {
    private let account = "01ARZ3NDEKTSV4RRFFQ69G5FAV"

    private struct HTTPReply: Decodable {
        let method: String
        let path: String
        let status: Int
        let body: [String: String]

        var data: Data { get throws { try JSONEncoder().encode(body) } }
    }

    private func fixtures(_ kind: String) throws -> [Data] {
        let url = URL(fileURLWithPath: RdvWireFixtures.directory).deletingLastPathComponent()
            .appendingPathComponent("account-deletion-handwritten.jsonl")
        return try String(contentsOf: url, encoding: .utf8).split(separator: "\n")
            .map { Data($0.utf8) }.filter { try ApprovalJSONObject(json: $0).string("kind") == kind }
    }

    private struct Harness {
        let client: FedRendezvousClient
        let pair: LoopbackWebSocketPair
        let events: AccountDeletionEvents
    }

    private func makeClient(
        account: String? = nil, optedIn: Bool = false, store: FedMemoryStateStore? = nil,
        upgradeError: FedWebSocketError? = nil, confirmation: (Int, Data)? = nil
    ) throws -> Harness {
        let account = account ?? self.account
        let identity = try FedRendezvousIdentity(accountId: account, tokenId: "token-\(account)",
            tokenVersion: "1", deviceToken: "test-pass-\(account)",
            x25519Key: FedNoiseKeyPair(privateKey: Data(repeating: 5, count: 32)),
            ed25519PrivateKey: Data(repeating: 6, count: 32))
        let signingKey = try RdvWireFixtures.signingKey()
        var configuration = FedRendezvousClient.Configuration(controlURL: URL(string: "wss://rdv.test.invalid/v1/ws")!, identity: identity,
            signingKeyPin: RdvAccountSigningKeyPin(keyId: signingKey.keyId, ed25519PublicKey: signingKey.publicKey))
        let pair = LoopbackWebSocketPair()
        let events = AccountDeletionEvents()
        configuration.onAccountDeleted = { events.record("deleted") }
        if optedIn { configuration.accountDeletionNotice = { events.record($0.noticeID) } }
        if let store { configuration.deviceApprovals = DeviceApprovalNoticeHandling(store: store) { _ in } }
        let client = FedRendezvousClient(configuration: configuration, streamFactory: { _ in
            events.record("upgrade")
            if let upgradeError { throw upgradeError }
            return pair.client
        }, readDeletionAfterForbiddenUpgrade: {
            events.record("confirm")
            return confirmation
        })
        return Harness(client: client, pair: pair, events: events)
    }

    private func connect(_ harness: Harness) async throws {
        let ephemeral = Curve25519.KeyAgreement.PrivateKey()
        try await harness.pair.server.send(.text(RdvTestSigning.helloChallengeText(serverEphX25519PubkeyHex: ephemeral.publicKey.rawRepresentation.lowercaseHex)))
        let snapshot = RdvTestSigning.registrySnapshotPayload(serverSeq: "100", devices: [])
        try await harness.pair.server.send(.text(RdvTestSigning.signedEnvelopeText(signPayload: snapshot)))
        try await harness.client.connect()
        _ = try await harness.pair.server.receive()
    }

    private func assertDeleted(_ operation: () async throws -> Void, file: StaticString = #filePath, line: UInt = #line) async {
        do {
            try await operation()
            XCTFail("Deleted enrollment must stop without an attempt", file: file, line: line)
        } catch {
            XCTAssertEqual(error as? FedPushServiceRefusal, .accountDeleted, file: file, line: line)
        }
    }

    func testEveryHTTP403RouteLatchesOnceAndBlocksOldCredentials() async throws {
        let replies = try fixtures("http").map { try JSONDecoder().decode(HTTPReply.self, from: $0) }
        for reply in replies.filter({ $0.status == 403 }) {
            let harness = try makeClient()
            let refusal = await harness.client.handlePushServiceReply(statusCode: reply.status, body: try reply.data)
            XCTAssertEqual(refusal, .accountDeleted, "\(reply.method) \(reply.path)")
            _ = await harness.client.handlePushServiceReply(statusCode: reply.status, body: try reply.data)
            await harness.client.disconnect()
            await assertDeleted { try await harness.client.connect() }
            await assertDeleted { try await harness.client.refresh() }
            await assertDeleted { try await harness.client.requireActiveAccount() }
            await assertDeleted { _ = try await harness.client.openRelayAndAwaitGrant(to: "b", nonce: "test") }
            let state = await harness.client.state
            let lockedOut = await harness.client.isLockedOut
            XCTAssertEqual(state, .accountDeleted)
            XCTAssertFalse(lockedOut)
            XCTAssertEqual(harness.events.read(), ["deleted"], "No control or confirmation dial on \(reply.path)")
        }
    }

    func testPendingEnrollmentAndPairAreTypedWithoutSigningOut() async throws {
        let pending = try fixtures("http").map { try JSONDecoder().decode(HTTPReply.self, from: $0) }.filter { $0.status == 409 }
        XCTAssertEqual(pending.map(\.path), ["/v1/device/enroll", "/v1/device/pair"])
        let harness = try makeClient()
        for reply in pending {
            XCTAssertEqual(FedPushServiceRefusal.classify(statusCode: reply.status, body: try reply.data), .accountDeletionPending)
            let refusal = await harness.client.handlePushServiceReply(statusCode: reply.status, body: try reply.data)
            XCTAssertEqual(refusal, .accountDeletionPending)
        }
        try await harness.client.requireActiveAccount()
        XCTAssertEqual(harness.events.read(), [])
    }

    func testOnlyExactCodeAndStatusCanSignOut() async throws {
        let harness = try makeClient()
        for (status, json) in [(401, #"{"error":"account_deleted"}"#), (403, #"{"error":"device_pending","message":"account_deleted"}"#),
                               (403, #"{"message":"account_deleted"}"#), (403, #"{"error":"account_key_mismatch"}"#),
                               (403, #"{"error":"account_deleted","error":"device_pending"}"#)] {
            let refusal = await harness.client.handlePushServiceReply(statusCode: status, body: Data(json.utf8))
            XCTAssertNil(refusal, "\(status) \(json)")
        }
        try await harness.client.requireActiveAccount()
        XCTAssertEqual(harness.events.read(), [])
    }

    func testForbiddenUpgradeRequiresOneConfirmation() async throws {
        let body = Data(#"{"error":"account_deleted"}"#.utf8)
        let confirmed = try makeClient(upgradeError: .upgradeForbidden, confirmation: (403, body))
        await assertDeleted { try await confirmed.client.connect() }
        await assertDeleted { try await confirmed.client.refresh() }
        XCTAssertEqual(confirmed.events.read(), ["upgrade", "confirm", "deleted"])

        for error in [FedWebSocketError.upgradeForbidden, .connectionFailed, .close(.revoked)] {
            let other = try makeClient(upgradeError: error, confirmation: (401, body))
            do {
                try await other.client.connect()
                XCTFail("Expected the ordinary upgrade error")
            } catch let failure {
                XCTAssertEqual(failure as? FedWebSocketError, error)
            }
            try await other.client.requireActiveAccount()
            XCTAssertEqual(other.events.read(), error == .upgradeForbidden ? ["upgrade", "confirm"] : ["upgrade"])
        }
    }

    func testControlCloseKeepsStoreAndOnlyNewEnrollmentCanDial() async throws {
        let store = FedMemoryStateStore()
        _ = try await store.open(localPublicKey: Data(repeating: 5, count: 32))
        _ = try await store.reserveCatalogGeneration()
        _ = try await store.reserveEffectSequence()
        let before = try await store.snapshot()
        let old = try makeClient(store: store)
        try await connect(old)
        let code = try XCTUnwrap(FedWebSocketCloseCode(rawValue: 4011))
        await old.pair.client.inbox.close(error: .close(code))
        // The end of the outgoing queue is observable only after cleanup.
        let outgoing = try await old.pair.server.receive()
        XCTAssertNil(outgoing)
        await old.client.disconnect()
        await assertDeleted { try await old.client.refresh() }
        let after = try await store.snapshot()
        XCTAssertEqual(after, before)
        XCTAssertEqual(old.events.read(), ["upgrade", "deleted"])

        let replacement = try makeClient(account: "01ARZ3NDEKTSV4RRFFQ69G5FAZ", store: store)
        try await connect(replacement)
        let replacementState = await replacement.client.state
        let oldState = await old.client.state
        XCTAssertEqual(replacementState, .ready)
        XCTAssertEqual(oldState, .accountDeleted)
        await replacement.client.disconnect()
    }

    func testControlCloseDuringHandshakeIsNotAnUpgradeRejection() async throws {
        for afterChallenge in [false, true] {
            let harness = try makeClient()
            if afterChallenge {
                let ephemeral = Curve25519.KeyAgreement.PrivateKey()
                let challenge = try RdvTestSigning.helloChallengeText(serverEphX25519PubkeyHex: ephemeral.publicKey.rawRepresentation.lowercaseHex)
                try await harness.pair.server.send(.text(challenge))
            }
            await harness.pair.client.inbox.close(error: .close(.accountDeleted))
            await assertDeleted { try await harness.client.connect() }
            await assertDeleted { try await harness.client.refresh() }
            XCTAssertEqual(harness.events.read(), ["upgrade", "deleted"])
        }
    }

    func testCandidateProvidersDoNotConvertAccountDeletionIntoAReconnect() async throws {
        for lazy in [false, true] {
            let events = AccountDeletionEvents()
            let profile = try FedPublicTestSupport.humanProfile()
            let client = SubcFedClient(profile: profile, keyStore: try FedPublicTestSupport.keyStore(),
                stateStore: FedMemoryStateStore(), observedNetwork: { try! FedPublicTestSupport.observedHomeLAN() },
                clock: FedFakeClock(), dialFactory: RecordingDialFactory { _, _ in
                    events.record("direct")
                    throw FedFailure.noiseAuthenticationFailed
                }, dialCandidates: { _ in
                    events.record("lookup")
                    if lazy { return profile.candidates }
                    throw FedPushServiceRefusal.accountDeleted
                }, relayCandidate: { _ in
                    events.record("relay")
                    throw FedPushServiceRefusal.accountDeleted
                })
            do {
                try await client.connect()
                XCTFail("Expected a terminal dial failure")
            } catch {
                XCTAssertEqual(error as? FedFailure, .accountDeleted)
            }
            let state = await client.state
            XCTAssertEqual(state, .disconnected(reason: .accountDeleted))
            XCTAssertEqual(events.read(), lazy ? ["lookup", "direct", "relay"] : ["lookup"])
            await client.disconnect()
        }
    }

    func testSignedDeletionFramesRequireOptInAndAckExactlyTheReceiptMembers() async throws {
        let rows = try fixtures("control").map { try RdvJSONValue.parseObject($0) }
        XCTAssertEqual(rows.count, 2)
        for optedIn in [false, true] {
            let harness = try makeClient(optedIn: optedIn)
            try await connect(harness)
            for row in rows {
                guard case .object(let payload)? = row["payload"] else { return XCTFail("Missing fixture payload") }
                var invalid = payload.storage
                invalid["future"] = .boolean(true)
                try await harness.pair.server.send(.text(RdvTestSigning.signedEnvelopeText(signPayload: RdvJSONObject(invalid))))
                try await harness.pair.server.send(.text(RdvTestSigning.signedEnvelopeText(signPayload: payload)))
            }
            await harness.pair.client.inbox.close(error: .close(.accountDeleted))
            var receipts: [RdvJSONValue] = []
            while let message = try await harness.pair.server.receive() {
                guard case .text(let text) = message else { return XCTFail("Expected text receipt") }
                receipts.append(.object(try RdvJSONValue.parseObject(Data(text.utf8))))
            }
            let decodeFailures = await harness.client.undecodablePayloadCount
            XCTAssertEqual(decodeFailures, optedIn ? 2 : 0)
            XCTAssertEqual(receipts, optedIn ? rows.compactMap { $0["ack"] } : [])
            let presented = ["01ARZ3NDEKTSV4RRFFQ69G5FAX", "01ARZ3NDEKTSV4RRFFQ69G5FAY"]
            XCTAssertEqual(harness.events.read(), ["upgrade"] + (optedIn ? presented : []) + ["deleted"])
            await harness.client.disconnect()
        }
        let added = try DeviceCapabilitiesUpdate.accountDeletion(enabled: true, current: ["fed-serve"])
        XCTAssertEqual(added.capabilities, ["account-deletion-v1", "fed-serve"])
        XCTAssertEqual(try DeviceCapabilitiesUpdate.accountDeletion(enabled: false, current: added.capabilities).capabilities, ["fed-serve"])
    }

    func testSameSessionNoticeDuplicateGetsNewSequenceWithoutPresentingAgain() async throws {
        let row = try XCTUnwrap(try fixtures("control").first)
        guard case .object(let payload)? = try RdvJSONValue.parseObject(row)["payload"] else { return XCTFail("Missing payload") }
        let harness = try makeClient(optedIn: true)
        try await connect(harness)
        let text = try RdvTestSigning.signedEnvelopeText(signPayload: payload)
        try await harness.pair.server.send(.text(text))
        try await harness.pair.server.send(.text(text))
        await harness.pair.client.inbox.close()
        var clientSequences: [RdvJSONValue] = []
        while let message = try await harness.pair.server.receive() {
            guard case .text(let receipt) = message else { return XCTFail("Expected text receipt") }
            clientSequences += [try XCTUnwrap(RdvJSONValue.parseObject(Data(receipt.utf8))["seq"])]
        }
        XCTAssertEqual(clientSequences, [.string("2"), .string("3")])
        XCTAssertEqual(harness.events.read(), ["upgrade", "01ARZ3NDEKTSV4RRFFQ69G5FAX"])
        await harness.client.disconnect()
    }

    func testReadAndCancelDecodeOpenReplyAndClosedView() throws {
        let row = try XCTUnwrap(try fixtures("control").first)
        guard case .object(let payload)? = try RdvJSONValue.parseObject(row)["payload"],
              case .object(let view)? = payload["deletion"] else { return XCTFail("Missing pending view") }
        let read = FedAccountDeletionRequest.read
        let cancel = FedAccountDeletionRequest.cancel
        XCTAssertEqual(read.method, "GET")
        XCTAssertEqual(read.path, "/v1/device/deletion")
        XCTAssertNil(read.body)
        XCTAssertEqual(cancel.method, "POST")
        XCTAssertEqual(cancel.path, "/v1/device/deletion/cancel")
        XCTAssertEqual(cancel.body, Data("{}".utf8))
        func reply(_ view: RdvJSONObject) throws -> Data {
            let viewData = try RdvCanonicalJSON.canonicalize(.object(view))
            return Data("{\"deletion\":\(String(decoding: viewData, as: UTF8.self)),\"future\":1}".utf8)
        }
        let pending = try XCTUnwrap(read.decodeReply(reply(view), statusCode: 200))
        XCTAssertEqual(pending.state, .pending)
        XCTAssertEqual(pending.automaticHold, .coverageIncomplete)
        XCTAssertEqual(pending.requestedMethod, .apple)
        XCTAssertNil(pending.cancelReason)
        XCTAssertNil(try read.decodeReply(Data(#"{"deletion":null}"#.utf8), statusCode: 200))
        var cancelled = view.storage
        cancelled["state"] = .string("cancelled")
        cancelled["state_version"] = .string("2")
        cancelled["cancel_reason"] = .string("requested")
        cancelled["automatic_hold"] = .null
        XCTAssertEqual(try cancel.decodeReply(reply(RdvJSONObject(cancelled)), statusCode: 200)?.cancelReason, .requested)
        cancelled["future"] = .null
        XCTAssertThrowsError(try cancel.decodeReply(reply(RdvJSONObject(cancelled)), statusCode: 200))
        for route in [read, cancel] {
            XCTAssertThrowsError(try route.decodeReply(Data(#"{"error":"device_pending"}"#.utf8), statusCode: 403)) { error in
                XCTAssertEqual(error as? FedPushServiceRefusal, .devicePending)
            }
        }
    }
}

private final class AccountDeletionEvents: @unchecked Sendable {
    private let lock = NSLock()
    private var values: [String] = []

    func record(_ value: String) { lock.lock(); defer { lock.unlock() }; values.append(value) }
    func read() -> [String] { lock.lock(); defer { lock.unlock() }; return values }
}
