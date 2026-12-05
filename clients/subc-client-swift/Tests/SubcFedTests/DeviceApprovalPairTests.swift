import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

/// A computer joining with one approval: its machine key and Connected Devices
/// keys travel together as one `pair` target under one code.
final class DeviceApprovalPairTests: XCTestCase {
    private func vectors(_ file: String) throws -> [String: Any] {
        let url = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .appendingPathComponent("../../../../vectors/device-approval-pair-v1/\(file)").standardizedFileURL
        return try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: Any])
    }

    private func json(_ object: Any) throws -> Data {
        try JSONSerialization.data(withJSONObject: object, options: .sortedKeys)
    }

    private func bytes(_ hex: String) -> Data { DeviceApprovalGrammar.bytes(hex) }

    private func target(_ row: [String: Any]) throws -> DeviceApprovalTarget {
        var values: [String: Any] = [
            "target_roster": "pair",
            "target_device_id": row["device_id"] ?? row["x25519_hex"]!,
            "ed25519_pubkey_hex": row["ed25519_hex"]!,
            "x25519_pubkey_hex": row["x25519_hex"]!,
            "machine": ["key_id": "01ARZ3NDEKTSV4RRFFQ69G5FB0", "ed25519_pubkey_hex": row["machine_ed25519_hex"]!],
        ]
        values["target_approval_fingerprint"] = row["fingerprint_hex"]
            ?? (try? DeviceApprovalFingerprint(roster: .pair, ed25519Hex: row["ed25519_hex"] as! String,
                                                x25519Hex: row["x25519_hex"] as? String,
                                                machineEd25519Hex: row["machine_ed25519_hex"] as? String).hex)
            ?? String(repeating: "0", count: 64)
        return try DeviceApprovalTarget(ApprovalJSONObject(values: values))
    }

    func testPairFingerprintAndCodeMatchThePublishedVectors() throws {
        let rows = try XCTUnwrap(vectors("pair-fingerprint.json")["cases"] as? [[String: Any]])
        XCTAssertEqual(rows.count, 4)
        for row in rows {
            let name = try XCTUnwrap(row["name"] as? String)
            if row["ok"] as? Bool == true {
                let value = try DeviceApprovalFingerprint(
                    roster: .pair, ed25519Hex: XCTUnwrap(row["ed25519_hex"] as? String),
                    x25519Hex: row["x25519_hex"] as? String, machineEd25519Hex: row["machine_ed25519_hex"] as? String)
                XCTAssertEqual(value.hex, row["fingerprint_hex"] as? String, name)
                XCTAssertEqual(value.comparisonCode, row["code"] as? String, name)
                XCTAssertEqual(approvalHex(SHA256.hash(data: Data(try XCTUnwrap(row["preimage"] as? String).utf8))), value.hex, name)
                XCTAssertEqual(try target(row).fingerprint, value, name)
            } else {
                XCTAssertThrowsError(try target(row), name)
            }
        }
    }

    func testPairFingerprintNeedsTheMachineKeyAndRefusesItElsewhere() throws {
        let row = try XCTUnwrap((vectors("pair-fingerprint.json")["cases"] as? [[String: Any]])?.first)
        let ed = try XCTUnwrap(row["ed25519_hex"] as? String)
        let x = try XCTUnwrap(row["x25519_hex"] as? String)
        let machine = try XCTUnwrap(row["machine_ed25519_hex"] as? String)
        XCTAssertThrowsError(try DeviceApprovalFingerprint(roster: .pair, ed25519Hex: ed, x25519Hex: x)) {
            XCTAssertEqual($0 as? DeviceApprovalError, DeviceApprovalError(code: .missingMember, field: "machine.ed25519_pubkey_hex"))
        }
        XCTAssertThrowsError(try DeviceApprovalFingerprint(roster: .rendezvous, ed25519Hex: ed, x25519Hex: x, machineEd25519Hex: machine)) {
            XCTAssertEqual($0 as? DeviceApprovalError, DeviceApprovalError(code: .unknownMember, field: "machine"))
        }
    }

    func testPairActionTranscriptsAndSignaturesMatchThePublishedVectors() throws {
        let file = try vectors("pair-actions.json")
        let keys = try XCTUnwrap(file["keys"] as? [String: String])
        let rows = try XCTUnwrap(file["cases"] as? [[String: Any]])
        XCTAssertEqual(rows.count, 6)
        for row in rows {
            let tag = try XCTUnwrap(row["tag"] as? String)
            var fields = try XCTUnwrap(row["fields"] as? [String: String])
            fields.removeValue(forKey: "audience")
            let built = try ApprovalTranscriptBuilder.build(family: "A", tag: tag, fields: fields)
            let expected = try XCTUnwrap(row["transcript"] as? String)
            XCTAssertEqual(built.string, expected, tag)
            let signature = bytes(try XCTUnwrap(row["signature_hex"] as? String))
            let actor = try XCTUnwrap(row["actor"] as? [String: Any])
            switch actor["algorithm"] as? String {
            case "p256":
                let key = try P256.Signing.PrivateKey(rawRepresentation: bytes(XCTUnwrap(keys["phone_p256_private_hex"])))
                XCTAssertTrue(key.publicKey.isValidSignature(try P256.Signing.ECDSASignature(rawRepresentation: signature),
                                                             for: built.utf8), tag)
            default:
                let seed = tag.hasPrefix("cortexkit-machine") ? keys["machine_ed25519_seed_hex"] : keys["computer_ed25519_seed_hex"]
                let key = try Curve25519.Signing.PrivateKey(rawRepresentation: bytes(XCTUnwrap(seed)))
                XCTAssertTrue(key.publicKey.isValidSignature(signature, for: built.utf8), tag)
            }
        }
        let refusals = try XCTUnwrap(file["refusals"] as? [[String: Any]])
        XCTAssertEqual(refusals.count, 1)
        for refusal in refusals {
            var fields = try XCTUnwrap(refusal["fields"] as? [String: String])
            fields.removeValue(forKey: "audience")
            XCTAssertThrowsError(try ApprovalTranscriptBuilder.build(family: "A", tag: "ck-device-approval-v1", fields: fields)) {
                XCTAssertEqual($0 as? DeviceApprovalError, DeviceApprovalError(code: .invalidField, field: "predecessor"))
            }
        }
    }

    /// The phone signs only through a closed challenge: decode the pair challenge
    /// a phone receives and check it rebuilds the published phone transcript.
    func testPhoneDecodesAPairApproveChallengeIntoThePublishedTranscript() throws {
        let file = try vectors("pair-actions.json")
        let pairTarget = try XCTUnwrap(file["target"] as? [String: String])
        let rows = try XCTUnwrap(file["cases"] as? [[String: Any]])
        for action in ["approve", "cancel"] {
            let tag = action == "approve" ? "ck-phone-device-approval-v1" : "ck-phone-device-cancel-v1"
            let row = try XCTUnwrap(rows.first { $0["tag"] as? String == tag })
            var body: [String: Any] = try XCTUnwrap(row["fields"] as? [String: String])
            body.removeValue(forKey: "audience")
            ["predecessor_device_id_or_dash", "predecessor_approval_generation_or_dash",
             "predecessor_approval_fingerprint_or_dash"].forEach { body.removeValue(forKey: $0) }
            body["action"] = action
            body["predecessor"] = NSNull()
            body["ed25519_pubkey_hex"] = pairTarget["ed25519_hex"]
            body["x25519_pubkey_hex"] = pairTarget["x25519_hex"]
            body["machine"] = ["key_id": "01ARZ3NDEKTSV4RRFFQ69G5FB0", "ed25519_pubkey_hex": pairTarget["machine_ed25519_hex"]!]
            body["transcript"] = row["transcript"]
            let challenge = try ActionChallenge(json: json(body))
            XCTAssertEqual(challenge.transcript.string, row["transcript"] as? String)
            XCTAssertEqual(challenge.target.roster, .pair)
            XCTAssertEqual(challenge.target.machine?.ed25519PublicKey.rawValue, pairTarget["machine_ed25519_hex"])

            var noMachine = body
            noMachine.removeValue(forKey: "machine")
            XCTAssertThrowsError(try ActionChallenge(json: json(noMachine)), action)
        }
    }

    private func pairView(_ change: (inout [String: Any]) -> Void = { _ in }) throws -> Data {
        let pairTarget = try XCTUnwrap(vectors("pair-actions.json")["target"] as? [String: String])
        var view: [String: Any] = [
            "enrollment_id": "01ARZ3NDEKTSV4RRFFQ69G5FAW", "account": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "roster": "pair", "device_id": pairTarget["x25519_hex"]!,
            "fingerprint": "bda8f9387e66df73d48532a2094e306f8bd22d6a7865f46d042b818527f84a97",
            "ed25519_pubkey_hex": pairTarget["ed25519_hex"]!, "x25519_pubkey_hex": pairTarget["x25519_hex"]!,
            "machine": ["key_id": "01ARZ3NDEKTSV4RRFFQ69G5FB0", "ed25519_pubkey_hex": pairTarget["machine_ed25519_hex"]!],
            "device_name": "Studio", "platform": "macos", "signin_method": "github",
            "created_at_ms": "1000", "activate_after_ms": "2000", "state": "pending", "state_version": "1",
            "installation_acknowledged": false, "access_ready": false, "automatic_hold": NSNull(),
            "predecessor": NSNull(), "projection_failure": NSNull(),
        ]
        change(&view)
        return try json(view)
    }

    func testPairEnrollmentViewDecodesAndRefusesWhatAPairCannotBe() throws {
        let view = try DeviceApprovalEnrollmentView(json: pairView())
        XCTAssertEqual(view.target.roster, .pair)
        XCTAssertEqual(view.target.fingerprint.comparisonCode, "0902-8992-6003")

        // The server can't show one key set and have another signed.
        XCTAssertThrowsError(try DeviceApprovalEnrollmentView(json: pairView { $0["fingerprint"] = String(repeating: "a", count: 64) })) {
            XCTAssertEqual($0 as? DeviceApprovalError, DeviceApprovalError(code: .fingerprintMismatch, field: "fingerprint"))
        }
        XCTAssertThrowsError(try DeviceApprovalEnrollmentView(json: pairView { $0.removeValue(forKey: "machine") }))
        XCTAssertThrowsError(try DeviceApprovalEnrollmentView(json: pairView {
            $0["predecessor"] = ["device_id": $0["device_id"]!, "approval_generation": "1", "approval_fingerprint": $0["fingerprint"]!]
        })) {
            XCTAssertEqual($0 as? DeviceApprovalError, DeviceApprovalError(code: .invalidField, field: "predecessor"))
        }
        // The machine member belongs to pairs only.
        XCTAssertThrowsError(try DeviceApprovalEnrollmentView(json: pairView { $0["roster"] = "rendezvous" }))
    }

    func testPairIsNeverAnApproverOrARemovalTarget() throws {
        let row = try XCTUnwrap((vectors("pair-actions.json")["cases"] as? [[String: Any]])?.first)
        var fields = try XCTUnwrap(row["fields"] as? [String: String])
        fields.removeValue(forKey: "audience")
        fields["approver_roster"] = "pair"
        XCTAssertThrowsError(try ApprovalTranscriptBuilder.build(family: "A", tag: "ck-device-approval-v1", fields: fields)) {
            XCTAssertEqual($0 as? DeviceApprovalError, DeviceApprovalError(code: .invalidField, field: "approver_roster"))
        }
        let removal: [String: Any] = [
            "removal_id": "01ARZ3NDEKTSV4RRFFQ69G5FAW", "account": "01ARZ3NDEKTSV4RRFFQ69G5FAV", "target_roster": "pair",
            "target_device_id": row["fields"].map { ($0 as! [String: String])["target_device_id"]! }!,
            "target_approval_generation": "1",
            "target_approval_fingerprint": "bda8f9387e66df73d48532a2094e306f8bd22d6a7865f46d042b818527f84a97",
        ]
        XCTAssertThrowsError(try DeviceApprovalRemovalView(json: json(removal))) {
            XCTAssertEqual($0 as? DeviceApprovalError, DeviceApprovalError(code: .invalidField, field: "target_roster"))
        }
    }

    /// Replies recorded from the account service's real routes: the approving
    /// computer's list, its approve challenge, and the joining computer's status.
    private func recorded(_ name: String) throws -> (status: Int, body: Data) {
        let url = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .appendingPathComponent("../../../../vectors/device-approval-pair-v2/pair-replies.json").standardizedFileURL
        let file = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: Any])
        let reply = try XCTUnwrap(file[name] as? [String: Any])
        return (try XCTUnwrap(reply["status"] as? Int), Data(try XCTUnwrap(reply["body"] as? String).utf8))
    }

    func testRecordedPairListChallengeAndStatusDecode() throws {
        let list = try recorded("approvals_list")
        guard case .approvals(let views, let cursor) = try DeviceApprovalRequests.approvals()
            .decodeReply(list.body, statusCode: list.status) else { return XCTFail("approvals reply") }
        XCTAssertNil(cursor)
        let view = try XCTUnwrap(views.first)
        XCTAssertEqual(views.count, 1)
        XCTAssertEqual(view.target.roster, .pair)
        XCTAssertEqual(view.target.fingerprint.hex, "2b962523606032db28b6f80807f3d5126917c6f6dda626f8a35337cda5ac9652")
        XCTAssertEqual(view.target.machine?.ed25519PublicKey.rawValue, "8ca63145907a2e6c5fb3dc0791c0189b8252da3e4143704b3b2ca4e526f25dd1")

        // The recorded approver is a computer, so its challenge signs the computer
        // tag; rebuilding it from the challenge's own fields must give the same line,
        // and its pair target must be the card the list showed.
        let body = try XCTUnwrap(JSONSerialization.jsonObject(with: recorded("approval_challenge").body) as? [String: Any])
        let target = try DeviceApprovalTarget(ApprovalJSONObject(values: body))
        XCTAssertEqual(target, view.target)
        var fields: [String: String] = [:]
        for name in ApprovalTranscriptBuilder.orders["A"]! where !name.hasPrefix("predecessor_") {
            fields[name] = try XCTUnwrap(body[name] as? String, name)
        }
        ["predecessor_device_id_or_dash", "predecessor_approval_generation_or_dash",
         "predecessor_approval_fingerprint_or_dash"].forEach { fields[$0] = "-" }
        let built = try ApprovalTranscriptBuilder.build(family: "A", tag: "ck-device-approval-v1", fields: fields)
        XCTAssertEqual(built.string, body["transcript"] as? String)
        // The phone's own decoder signs only phone-tagged lines, never a computer's challenge.
        XCTAssertThrowsError(try ActionChallenge(json: recorded("approval_challenge").body))

        let status = try recorded("status_after_collect")
        guard case .enrollment(let joined, _) = try DeviceApprovalRequests.enrollmentStatus(enrollmentID: "01Q9GD6E00XDRGGMZKQ66FMS85")
            .decodeReply(status.body, statusCode: status.status) else { return XCTFail("status reply") }
        XCTAssertEqual(joined.state, "active")
        XCTAssertTrue(joined.accessReady)
        XCTAssertEqual(joined.target, view.target)
    }
}
