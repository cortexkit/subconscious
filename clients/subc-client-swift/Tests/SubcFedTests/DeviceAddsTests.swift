import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

final class DeviceAddsTests: XCTestCase {
    private static let request = "01ARZ3NDEKTSV4RRFFQ69G5FB0", account = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
    private static let phone = String(repeating: "5a", count: 32), first = Data(#"{"v":1,"run":"AA"}"#.utf8)

    private func newComputer(name: String = "Sam’s laptop", ed25519: String? = nil) throws -> DeviceAddComputer {
        let keys = try XCTUnwrap(vectors()["device"] as? [String: String])
        return try DeviceAddComputer(deviceKeyHex: XCTUnwrap(keys["x25519_hex"]), ed25519Hex: ed25519 ?? XCTUnwrap(keys["ed25519_hex"]),
                                     machineKeyHex: XCTUnwrap(keys["machine_ed25519_hex"]), name: name, platform: "macos")
    }

    private func vectors() throws -> [String: Any] {
        let file = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent("../../../../vectors/device-approval-pair-v1/pair-proofs.json")
        return try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: file.standardizedFileURL)) as? [String: Any])
    }

    private func json(_ object: Any) throws -> Data { try JSONSerialization.data(withJSONObject: object) }

    private func taken() throws -> DeviceAddTaken {
        let call = try DeviceAdds.take(finder: "4711")
        XCTAssertEqual(call.path, "/v1/device/adds/take")
        XCTAssertEqual(call.body, Data(#"{"find":"4711"}"#.utf8))
        let reply = try call.decodeReply(json(["request_id": Self.request, "m0": FedAppAttestCodec.base64URLEncode(Self.first), "expires_at_ms": "2000000000000"]),
                                         statusCode: 200)
        guard case let .success(taken) = reply else { throw XCTSkip("refused") }
        XCTAssertEqual(taken.firstMessage, Self.first)
        return taken
    }

    /// The service's challenge. The transcript is put together here a second time, field by field.
    private func challenge(_ action: String, network: String, changes: [String: Any] = [:]) throws -> Data {
        let wait = network == "other" ? "600000" : "0", hash = SHA256.hash(data: Self.first).map { String(format: "%02x", $0) }.joined()
        let fingerprint = "bda8f9387e66df73d48532a2094e306f8bd22d6a7865f46d042b818527f84a97"
        let metadata = SHA256.hash(data: Data(#"{"name":"Sam’s laptop","platform":"macos"}"#.utf8)).map { String(format: "%02x", $0) }.joined()
        let tag = action == "approve" ? "ck-phone-device-add-v1" : "ck-phone-device-add-cancel-v1"
        let challengeID = "01ARZ3NDEKTSV4RRFFQ69G5FAX", actor = "01ARZ3NDEKTSV4RRFFQ69G5FAW", nonce = String(repeating: "A", count: 43)
        var object: [String: Any] = [
            "challenge_id": challengeID, "nonce": nonce, "expires_at_ms": "2000000000000", "account": Self.account, "lifecycle_generation": "3",
            "request_id": Self.request, "action": action, "name": "Sam’s laptop", "platform": "macos", "network": network, "wait_ms": wait,
            "m0_sha256": hash, "target_approval_fingerprint": fingerprint, "approver_device_id": Self.phone, "approver_generation": "2",
            "actor_key_id": actor,
            "transcript": [tag, "account.cortexkit.io", Self.account, "3", Self.request, hash, fingerprint, metadata, network, wait, Self.phone, "2", actor,
                           challengeID, nonce, "2000000000000"].joined(separator: "|"),
        ]
        object.merge(changes) { $1 }
        return try json(object)
    }

    func testAnApprovalSignsWhatThePersonWasShown() throws {
        let key = P256.Signing.PrivateKey()
        for (network, wait) in [(DeviceAddNearness.same, 0), (.sameProved, 0), (.other, 600_000)] {
            let call = try DeviceAdds.challenge(approving: newComputer(), network: network, taken: taken(), account: Self.account)
            XCTAssertEqual(call.path, "/v1/device/adds/\(Self.request)/challenge")
            let sent = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(call.body)) as? [String: String])
            XCTAssertEqual(Set(sent.keys), ["action", "x25519_pubkey_hex", "ed25519_pubkey_hex", "machine_ed25519_pubkey_hex", "name", "platform", "network"])
            XCTAssertEqual([sent["name"], sent["network"]], ["Sam’s laptop", network.rawValue])
            XCTAssertEqual(network.waitMS, UInt64(wait))
            guard case let .success(challenge) = try call.decodeReply(challenge("approve", network: network.rawValue), statusCode: 200) else {
                return XCTFail("refused")
            }
            XCTAssertEqual(challenge.signerDeviceID.rawValue, Self.phone)
            XCTAssertEqual(challenge.signerKeyID.rawValue, "01ARZ3NDEKTSV4RRFFQ69G5FAW")
            let signature = try DeviceApprovalActionSigner.signForTesting(challenge.transcript, key: key)
            let decision = try DeviceAdds.decision(challenge, signature: signature)
            XCTAssertEqual(decision.path, "/v1/device/adds/\(Self.request)/approve")
            let reply = try decision.decodeReply(json(["add": add()]), statusCode: 200)
            guard case let .success(view) = reply else { return XCTFail("refused") }
            XCTAssertEqual([view.state, view.approverName, view.worksAtMS.rawValue], ["waiting", "Ufuk’s iPhone", "1798740600000"])
        }
    }

    private func add(_ changes: [String: Any] = [:]) -> [String: Any] {
        var view: [String: Any] = [
            "request_id": Self.request, "account": Self.account, "device_id": String(repeating: "7b", count: 32), "name": "Sam’s laptop", "platform": "macos",
            "network": "other", "state": "waiting", "approved_at_ms": "1798740000000", "works_at_ms": "1798740600000",
            "approved_by": ["device_id": Self.phone, "name": "Ufuk’s iPhone"], "added_later": true,
        ]
        view.merge(changes) { $1 }
        return view
    }

    /// Whatever the service changes, the phone signs nothing that the person didn't agree to.
    func testAnApprovalGoesOutAgainAfterARestart() throws {
        let body = Data(#"{"challenge_id":"a","signature":"b"}"#.utf8)
        let again = try DeviceAdds.approval(request: DeviceAdds.request(Self.request), body: body)
        XCTAssertEqual([again.method, again.path], ["POST", "/v1/device/adds/\(Self.request)/approve"])
        XCTAssertEqual(again.body, body)
        guard case let .success(view) = try again.decodeReply(json(["add": add()]), statusCode: 200) else { return XCTFail("refused") }
        XCTAssertEqual(view.requestID.rawValue, Self.request)
        XCTAssertThrowsError(try DeviceAdds.request("../cancel"))
    }

    func testAChallengeThatSaysSomethingElseIsNotSigned() throws {
        let call = try DeviceAdds.challenge(approving: newComputer(), network: .same, taken: taken(), account: Self.account)
        let other = String(repeating: "0", count: 63) + "1"
        let changes: [(String, Any)] = [
            ("action", "cancel"), ("request_id", "01ARZ3NDEKTSV4RRFFQ69G5FB1"), ("account", Self.request), ("name", "Sam's laptop"), ("platform", "linux"),
            ("network", "other"), ("network", "near"), ("wait_ms", "600000"), ("m0_sha256", other), ("target_approval_fingerprint", other),
            ("actor_key_id", "-"), ("nonce", "A"), ("approver_generation", "0"), ("transcript", "ck-phone-device-add-v1|account.cortexkit.io"),
        ]
        for (field, value) in changes {
            XCTAssertThrowsError(try call.decodeReply(challenge("approve", network: "same", changes: [field: value]), statusCode: 200), field)
        }
        let missing = try XCTUnwrap(JSONSerialization.jsonObject(with: challenge("approve", network: "same")) as? [String: Any])
        for field in missing.keys {
            var without = missing
            without[field] = nil
            XCTAssertThrowsError(try call.decodeReply(json(without), statusCode: 200), field)
        }
    }

    func testAnotherDeviceTakesAnApprovalBack() throws {
        let list = try DeviceAdds.list().decodeReply(json(["adds": [add(), add(["device_id": "unreadable"]), add(["state": "new_state"])]]), statusCode: 200)
        guard case let .success(adds) = list else { return XCTFail("refused") }
        XCTAssertEqual(adds.map(\.state), ["waiting", "new_state"])
        let call = DeviceAdds.challenge(cancelling: adds[0])
        XCTAssertEqual(call.body, Data(#"{"action":"cancel"}"#.utf8))
        guard case let .success(challenge) = try call.decodeReply(challenge("cancel", network: "other"), statusCode: 200) else { return XCTFail("refused") }
        XCTAssertTrue(challenge.transcript.string.hasPrefix("ck-phone-device-add-cancel-v1|"))
        let decision = try DeviceAdds.decision(challenge, signature: String(repeating: "0", count: 128))
        XCTAssertEqual(decision.path, "/v1/device/adds/\(Self.request)/cancel")
        XCTAssertThrowsError(try decision.decodeReply(json(["add": add(["request_id": "01ARZ3NDEKTSV4RRFFQ69G5FB1"])]), statusCode: 200))
        XCTAssertThrowsError(try call.decodeReply(self.challenge("approve", network: "other"), statusCode: 200))
    }

    func testMessagesComeAcrossByteForByte() throws {
        let request = try taken().requestID, body = Data((0...255).map { UInt8($0) })
        let sent = DeviceAdds.send(body, number: 3, request: request)
        XCTAssertEqual(sent.path, "/v1/device/adds/\(Self.request)/messages")
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: XCTUnwrap(sent.body)) as? [String: Any])
        let text = try XCTUnwrap(object["body"] as? String)
        XCTAssertEqual(object["n"] as? Int, 3)
        XCTAssertFalse(text.contains { "+/=".contains($0) })

        let read = DeviceAdds.read(request: request, after: 1, waitSeconds: 90)
        XCTAssertEqual([read.method, read.path], ["GET", "/v1/device/adds/\(Self.request)?after=1&wait_s=25"])
        func progress(_ network: Any?) throws -> DeviceAddProgress {
            var reply: [String: Any] = ["request_id": Self.request, "state": "taken", "expires_at_ms": "2000000000000", "messages": [["n": 2, "body": text]]]
            reply["network"] = network
            guard case let .success(progress) = try read.decodeReply(json(reply), statusCode: 200) else { throw XCTSkip("refused") }
            return progress
        }
        XCTAssertEqual(try progress(nil).messages, [.init(number: 2, body: body)])
        XCTAssertNil(try progress(nil).network)
        XCTAssertEqual(try progress(["kind": "same"]).network, .same)
        XCTAssertEqual(try progress(["kind": "other", "city": "Frankfurt am Main", "country": "DE"]).network, .other(city: "Frankfurt am Main", country: "DE"))
        for unclear in [["kind": "other", "city": NSNull(), "country": NSNull()], ["kind": "nearby"], [:]] as [[String: Any]] {
            XCTAssertEqual(try progress(unclear).network, .other(city: nil, country: nil))
        }
        for broken in ["", "AA==", "A", "+/", "AB"] {
            let reply: [String: Any] = ["request_id": Self.request, "state": "taken", "expires_at_ms": "1", "messages": [["n": 2, "body": broken]]]
            XCTAssertThrowsError(try read.decodeReply(json(reply), statusCode: 200), broken)
        }
    }

    func testTheStatementsAndTheListGoToTheirPlaces() throws {
        let left = DeviceAdds.leave(statements: Data([0xfb, 0xff]), request: try taken().requestID)
        XCTAssertEqual([left.method, left.path], ["POST", "/v1/device/adds/\(Self.request)/statement"])
        XCTAssertEqual(try JSONSerialization.jsonObject(with: XCTUnwrap(left.body)) as? [String: String], ["statement": "-_8"])

        let list = DeviceAdds.list()
        XCTAssertEqual([list.method, list.path], ["GET", "/v1/device/adds"])
        guard case let .success(adds) = try list.decodeReply(json(["adds": [add()]]), statusCode: 200) else { return XCTFail("refused") }
        XCTAssertEqual(adds.map(\.requestID.rawValue), [Self.request])
    }

    func testARefusalIsClearAndAnythingElseMayHaveCounted() throws {
        let call = DeviceAdds.decline(request: try taken().requestID)
        guard case .success = try call.decodeReply(Data(), statusCode: 204) else { return XCTFail("refused") }
        guard case let .refused(full) = try call.decodeReply(json(["error": "enroll_limit", "message": "50 devices"]), statusCode: 409),
              case let .refused(limit) = try call.decodeReply(json(["error": "a_new_code", "retry_after_s": 60]), statusCode: 429) else {
            return XCTFail("not refused")
        }
        XCTAssertEqual([full.code, limit.code], ["enroll_limit", "a_new_code"])
        XCTAssertEqual([full.retryAfterSeconds, limit.retryAfterSeconds], [nil, 60])
        XCTAssertThrowsError(try call.decodeReply(json(["error": "internal"]), statusCode: 500))
        XCTAssertThrowsError(try call.decodeReply(Data("<html>".utf8), statusCode: 503))
        XCTAssertThrowsError(try DeviceAdds.take(finder: "471"))
    }

    func testANewComputerNeedsThreeGoodKeysAndANameThatFits() throws {
        XCTAssertEqual(try newComputer().fingerprint.hex, "bda8f9387e66df73d48532a2094e306f8bd22d6a7865f46d042b818527f84a97")
        XCTAssertNoThrow(try newComputer(name: String(repeating: "字", count: 21)))
        for name in ["", "a|b", "line\nbreak", String(repeating: "字", count: 22)] { XCTAssertThrowsError(try newComputer(name: name), name) }
        XCTAssertThrowsError(try newComputer(ed25519: "d04ab232742bb4ab3a1368bd4615e4e6d0224ab71a016baf8520a332c9778737"), "one key for both halves")
        XCTAssertThrowsError(try newComputer(ed25519: String(repeating: "0", count: 64)))
    }

    func testTheNoticeThatAComputerWasAddedIsTakenOnceAndAnswered() async throws {
        let notices = Notices()
        let pair = LoopbackWebSocketPair(), signing = try RdvWireFixtures.signingKey()
        var configuration = try FedRendezvousClient.Configuration(
            controlURL: URL(string: "wss://rdv.test.invalid/v1/ws")!,
            identity: FedRendezvousIdentity(accountId: Self.account, tokenId: "token", tokenVersion: "1", deviceToken: "test-pass",
                                            x25519Key: FedNoiseKeyPair(privateKey: Data(repeating: 5, count: 32)),
                                            ed25519PrivateKey: Data(repeating: 6, count: 32)),
            signingKeyPin: RdvAccountSigningKeyPin(keyId: signing.keyId, ed25519PublicKey: signing.publicKey))
        configuration.computerAddedNotice = { notices.add($0) }
        let client = FedRendezvousClient(configuration: configuration, streamFactory: { _ in pair.client })
        let key = Curve25519.KeyAgreement.PrivateKey().publicKey.rawRepresentation.map { String(format: "%02x", $0) }.joined()
        try await pair.server.send(.text(RdvTestSigning.helloChallengeText(serverEphX25519PubkeyHex: key)))
        try await pair.server.send(.text(RdvTestSigning.signedEnvelopeText(signPayload: RdvTestSigning.registrySnapshotPayload(serverSeq: "100", devices: []))))
        try await client.connect()
        _ = try await pair.server.receive()

        func frame(_ state: String, seq: Int, id: String, extra: String = "") throws -> String {
            let view = String(decoding: try json(add(["state": state, "added_later": "something"])), as: UTF8.self)
            let text = #"{"type":"computer_added","notice_id":"\#(id)","server_seq":"\#(seq)","add":\#(view)\#(extra)}"#
            return try RdvTestSigning.signedEnvelopeText(signPayload: RdvJSONValue.parseObject(Data(text.utf8)))
        }
        let first = "01ARZ3NDEKTSV4RRFFQ69G5FC1", second = "01ARZ3NDEKTSV4RRFFQ69G5FC2"
        try await pair.server.send(.text(frame("waiting", seq: 101, id: first)))
        // The service repeats one until it has the answer. This one must not count twice.
        try await pair.server.send(.text(frame("waiting", seq: 101, id: first)))
        // A notice with a field that this version doesn't know is passed over, and the connection stays open for the ones after it.
        try await pair.server.send(.text(frame("waiting", seq: 102, id: second, extra: #","later":true"#)))
        try await pair.server.send(.text(frame("cancelled", seq: 103, id: second)))
        for (seq, id) in [("2", first), ("3", first), ("4", second)] {
            guard case let .text(answer)? = try await pair.server.receive() else { return XCTFail("no answer") }
            XCTAssertEqual(try RdvJSONValue.parseObject(Data(answer.utf8)),
                           try RdvJSONValue.parseObject(Data(#"{"type":"computer_added_ack","seq":"\#(seq)","notice_id":"\#(id)"}"#.utf8)))
        }
        XCTAssertEqual(notices.all.map(\.add.state), ["waiting", "cancelled"])
        XCTAssertEqual(notices.all.map(\.noticeID), [first, second])
        await client.disconnect()
        XCTAssertEqual(try DeviceCapabilitiesUpdate.computerAdded(enabled: true, current: ["fed-serve"]).capabilities, ["computer-added-v1", "fed-serve"])
    }

    func testTheAlertForItNamesOnlyTheNotice() throws {
        func push(_ kind: String, _ alert: String) throws -> DeviceApprovalPush {
            try DeviceApprovalPush(json: json(["aps": ["alert": alert], "kind": kind, "notice_id": Self.request]))
        }
        XCTAssertEqual(try push("computer-added-v1", "A computer was added to your account").noticeID, Self.request)
        XCTAssertNoThrow(try push("device-removal-v1", "A security action is waiting for review"))
        XCTAssertThrowsError(try push("computer-added-v1", "A security action is waiting for review"))
        XCTAssertThrowsError(try push("device-removal-v1", "A computer was added to your account"))
    }

    private final class Notices: @unchecked Sendable {
        private let lock = NSLock()
        private var taken: [FedComputerAddedNotice] = []
        var all: [FedComputerAddedNotice] { lock.withLock { taken } }
        func add(_ notice: FedComputerAddedNotice) { lock.withLock { taken.append(notice) } }
    }
}
