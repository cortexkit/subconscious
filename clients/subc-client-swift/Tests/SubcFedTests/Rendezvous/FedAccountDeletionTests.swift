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
        upgradeError: FedWebSocketError? = nil, confirmation: (Int, Data)? = nil,
        signingPin: RdvAccountSigningKeyPin? = nil
    ) throws -> Harness {
        let account = account ?? self.account
        let identity = try FedRendezvousIdentity(accountId: account, tokenId: "token-\(account)",
            tokenVersion: "1", deviceToken: "test-pass-\(account)",
            x25519Key: FedNoiseKeyPair(privateKey: Data(repeating: 5, count: 32)),
            ed25519PrivateKey: Data(repeating: 6, count: 32))
        let pin: RdvAccountSigningKeyPin
        if let signingPin {
            pin = signingPin
        } else {
            let signingKey = try RdvWireFixtures.signingKey()
            pin = RdvAccountSigningKeyPin(keyId: signingKey.keyId, ed25519PublicKey: signingKey.publicKey)
        }
        var configuration = FedRendezvousClient.Configuration(controlURL: URL(string: "wss://rdv.test.invalid/v1/ws")!, identity: identity,
            signingKeyPin: pin)
        let pair = LoopbackWebSocketPair()
        let events = AccountDeletionEvents()
        configuration.onAccountDeleted = { events.record("deleted") }
        if optedIn { configuration.accountDeletionNotice = { events.record($0) } }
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

    private func connect(
        _ harness: Harness, snapshotSeq: String = "100", keyID: String? = nil,
        signingKey: Curve25519.Signing.PrivateKey? = nil
    ) async throws {
        let ephemeral = Curve25519.KeyAgreement.PrivateKey()
        try await harness.pair.server.send(.text(RdvTestSigning.helloChallengeText(serverEphX25519PubkeyHex: ephemeral.publicKey.rawRepresentation.lowercaseHex)))
        let snapshot = RdvTestSigning.registrySnapshotPayload(serverSeq: snapshotSeq, devices: [])
        try await harness.pair.server.send(.text(RdvTestSigning.signedEnvelopeText(
            signPayload: snapshot, keyId: keyID, privateKey: signingKey)))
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
        // URLSession drops the rejected upgrade's body. The confirmation read
        // returns the same status and error code when the account was deleted.
        let reply = try XCTUnwrap(AccountDeletionRecording.load().sample("control-connect-account-deleted").reply)
        let confirmed = try makeClient(upgradeError: .upgradeForbidden, confirmation: (reply.status, reply.data))
        await assertDeleted { try await confirmed.client.connect() }
        await assertDeleted { try await confirmed.client.refresh() }
        XCTAssertEqual(confirmed.events.read(), ["upgrade", "confirm", "deleted"])

        for error in [FedWebSocketError.upgradeForbidden, .connectionFailed, .close(.revoked)] {
            let other = try makeClient(upgradeError: error, confirmation: (401, reply.data))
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
            for (index, row) in rows.enumerated() {
                guard case .object(let payload)? = row["payload"] else { return XCTFail("Missing fixture payload") }
                // Each message has its own place in the sequence, so the readable
                // one arrives only if the one before it was counted.
                var invalid = payload.storage
                invalid["future"] = .boolean(true)
                invalid["server_seq"] = .string(String(101 + 2 * index))
                var valid = payload.storage
                valid["server_seq"] = .string(String(102 + 2 * index))
                try await harness.pair.server.send(.text(RdvTestSigning.signedEnvelopeText(signPayload: RdvJSONObject(invalid))))
                try await harness.pair.server.send(.text(RdvTestSigning.signedEnvelopeText(signPayload: RdvJSONObject(valid))))
            }
            await harness.pair.client.inbox.close(error: .close(.accountDeleted))
            var receipts: [RdvJSONValue] = []
            while let message = try await harness.pair.server.receive() {
                guard case .text(let text) = message else { return XCTFail("Expected text receipt") }
                receipts.append(.object(try RdvJSONValue.parseObject(Data(text.utf8))))
            }
            let decodeFailures = await harness.client.undecodablePayloadCount
            XCTAssertEqual(decodeFailures, optedIn ? 2 : 0)
            let gaps = await harness.client.gapCount
            XCTAssertEqual(gaps, 0)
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

    func testRecordedReadAndCancelReplies() async throws {
        let recording = try AccountDeletionRecording.load()
        let expected: [(String, FedAccountDeletionRequest, FedAccountDeletionView.State?, Int)] = [
            ("device-read-null", .read, nil, 200),
            ("device-cancel-null", .cancel, nil, 404),
            ("device-read-pending", .read, .pending, 200),
            ("device-cancel-pending", .cancel, .cancelled, 200),
            ("device-read-cancelled", .read, .cancelled, 200),
            ("device-cancel-cancelled", .cancel, nil, 404),
        ]
        let deviceReplies = recording.cases.filter { $0.reply != nil && $0.name.hasPrefix("device-") }
        XCTAssertEqual(deviceReplies.map(\.name).sorted(), expected.map { $0.0 }.sorted())
        let harness = try makeClient()
        for (name, route, state, status) in expected {
            let sample = try recording.sample(name)
            let request = try XCTUnwrap(sample.request, name)
            let reply = try XCTUnwrap(sample.reply, name)
            XCTAssertEqual(route.method, request.method, name)
            XCTAssertEqual(route.path, request.path, name)
            XCTAssertEqual(route.body, request.body.map { Data($0.utf8) }, name)
            XCTAssertEqual(reply.status, status, name)
            let refusal = await harness.client.handlePushServiceReply(statusCode: reply.status, body: reply.data)
            XCTAssertNil(refusal, name)
            if status == 404 {
                XCTAssertThrowsError(try route.decodeReply(reply.data, statusCode: reply.status), name) { error in
                    XCTAssertEqual(error as? FedAccountDeletionHTTPError,
                                   FedAccountDeletionHTTPError(statusCode: 404, code: "deletion_not_found", retryAfterSeconds: nil), name)
                }
            } else if let state {
                let view = try XCTUnwrap(route.decodeReply(reply.data, statusCode: reply.status), name)
                assertRecordedView(view, state: state)
            } else {
                XCTAssertNil(try route.decodeReply(reply.data, statusCode: reply.status), name)
            }
        }
        try await harness.client.requireActiveAccount()
        XCTAssertEqual(harness.events.read(), [])
    }

    func testRecordedHTTPRefusalsEndTheAttemptOrAccount() async throws {
        let recording = try AccountDeletionRecording.load()
        let pending = ["enroll-deletion-pending", "pair-deletion-pending"]
        let deleted = ["control-connect-account-deleted", "renewal-challenge-account-deleted",
                       "renewal-account-deleted", "enroll-account-deleted", "pair-account-deleted",
                       "enrollment-read-account-deleted", "enrollment-proof-account-deleted",
                       "enrollment-collect-account-deleted", "enrollment-refresh-account-deleted",
                       "enrollment-cancel-account-deleted"]
        let refusals = recording.cases.filter { $0.reply != nil && !$0.name.hasPrefix("device-") }
        XCTAssertEqual(refusals.map(\.name).sorted(), (pending + deleted).sorted())
        for name in pending + deleted {
            let reply = try XCTUnwrap(recording.sample(name).reply, name)
            let isDeleted = deleted.contains(name)
            let expected: FedPushServiceRefusal = isDeleted ? .accountDeleted : .accountDeletionPending
            XCTAssertEqual(reply.status, isDeleted ? 403 : 409, name)
            XCTAssertEqual(FedPushServiceRefusal.classify(statusCode: reply.status, body: reply.data), expected, name)

            let harness = try makeClient()
            let refusal = await harness.client.handlePushServiceReply(statusCode: reply.status, body: reply.data)
            XCTAssertEqual(refusal, expected, name)
            if isDeleted {
                _ = await harness.client.handlePushServiceReply(statusCode: reply.status, body: reply.data)
                await harness.client.disconnect()
                await assertDeleted { try await harness.client.connect() }
                await assertDeleted { try await harness.client.refresh() }
                await assertDeleted { try await harness.client.requireActiveAccount() }
            } else {
                try await harness.client.requireActiveAccount()
            }
            let state = await harness.client.state
            XCTAssertEqual(state, isDeleted ? .accountDeleted : .disconnected, name)
            XCTAssertEqual(harness.events.read(), isDeleted ? ["deleted"] : [], name)
        }
    }

    private func assertRecordedView(_ view: FedAccountDeletionView, state: FedAccountDeletionView.State) {
        XCTAssertEqual(view.account, "01KDY02188DE1E720000000001")
        XCTAssertEqual(view.deletionID, "01KDY02188DE1E720000000003")
        XCTAssertEqual(view.state, state)
        XCTAssertEqual(view.stateVersion, state == .pending ? "1" : "2")
        XCTAssertEqual(view.createdAtMS, "1800000000000")
        XCTAssertEqual(view.executeAfterMS, "1800172800000")
        XCTAssertEqual(view.automaticHold, state == .pending ? .coverageIncomplete : nil)
        XCTAssertEqual(view.requestedMethod, .email)
        XCTAssertEqual(view.cancelReason, state == .cancelled ? .requested : nil)
    }

    func testRecordedSignedNoticesAndReceipt() async throws {
        let recording = try AccountDeletionRecording.load()
        let pending = "account_deletion_pending"
        let resolved = "account_deletion_resolved"
        let ack = "account_deletion_ack"
        let socketCases = recording.cases.filter { $0.reply == nil }
        XCTAssertEqual(socketCases.map(\.name).sorted(), [pending, resolved, ack].sorted())
        XCTAssertTrue(socketCases.allSatisfy { $0.transport == "websocket" })

        let recordedAck = try recording.sample(ack)
        XCTAssertEqual(recordedAck.direction, "device-to-server")
        let resolvedAck = try XCTUnwrap(recordedAck.body)
        let pendingAck = #"{"type":"account_deletion_ack","seq":"2","notice_id":"01KDY02188DE1E720000000004","deletion_id":"01KDY02188DE1E720000000003","state_version":"1"}"#
        // Each session delivers the recorded notice immediately after its
        // snapshot. Hello uses client seq 1, so the first receipt uses seq 2.
        for (name, snapshotSeq, noticeSeq, noticeID, version, expectedAck) in [
            (pending, "1", "2", "01KDY02188DE1E720000000004", "1", pendingAck),
            (resolved, "2", "3", "01KDY02188DE1E720000000005", "2", resolvedAck),
        ] {
            let sample = try recording.sample(name)
            XCTAssertEqual(sample.direction, "server-to-device", name)
            let frame = try XCTUnwrap(sample.body, name)
            let keyID = "0011223344556677"
            let pin = try RdvAccountSigningKeyPin(keyId: keyID, ed25519PubkeyHex: XCTUnwrap(sample.signingPublicKey))
            // Sign only the setup snapshot with the deterministic fixture key.
            // The notice is sent with the original payload and signature.
            let snapshotKey = try Curve25519.Signing.PrivateKey(rawRepresentation: Data(repeating: 0x11, count: 32))
            XCTAssertEqual(snapshotKey.publicKey.rawRepresentation, pin.ed25519PublicKey.rawRepresentation, name)
            let harness = try makeClient(account: "01KDY02188DE1E720000000001", optedIn: true, signingPin: pin)
            try await connect(harness, snapshotSeq: snapshotSeq, keyID: keyID, signingKey: snapshotKey)
            try await harness.pair.server.send(.text(frame))
            await harness.pair.client.inbox.close()

            let message = try await harness.pair.server.receive()
            guard case .text(let receipt) = message else { return XCTFail("No receipt for \(name)") }
            XCTAssertEqual(try RdvJSONValue.parseObject(Data(receipt.utf8)),
                           try RdvJSONValue.parseObject(Data(expectedAck.utf8)), name)
            let extra = try await harness.pair.server.receive()
            XCTAssertNil(extra, name)
            let notices = harness.events.readNotices()
            XCTAssertEqual(notices.count, 1, name)
            let notice = try XCTUnwrap(notices.first, name)
            XCTAssertEqual(notice.noticeID, noticeID, name)
            XCTAssertEqual(notice.serverSeq, noticeSeq, name)
            XCTAssertEqual(notice.deletionID, "01KDY02188DE1E720000000003", name)
            XCTAssertEqual(notice.stateVersion, version, name)
            if name == pending {
                guard case .pending(let view) = notice.item else { return XCTFail("Expected pending view") }
                assertRecordedView(view, state: .pending)
            } else {
                XCTAssertEqual(notice.item, .cancelled, name)
            }
            try await harness.client.requireActiveAccount()
            XCTAssertEqual(harness.events.read(), ["upgrade", noticeID], name)
            await harness.client.disconnect()
        }
    }
}

private final class AccountDeletionEvents: @unchecked Sendable {
    private let lock = NSLock()
    private var values: [String] = []
    private var notices: [FedAccountDeletionNotice] = []

    func record(_ value: String) { lock.lock(); defer { lock.unlock() }; values.append(value) }
    func record(_ notice: FedAccountDeletionNotice) {
        lock.lock(); defer { lock.unlock() }
        values.append(notice.noticeID)
        notices.append(notice)
    }
    func read() -> [String] { lock.lock(); defer { lock.unlock() }; return values }
    func readNotices() -> [FedAccountDeletionNotice] { lock.lock(); defer { lock.unlock() }; return notices }
}
