import CryptoKit
import XCTest
@testable import SubcFed

final class FedAccountKeyCheckTests: XCTestCase {
    private struct Samples: Decodable {
        struct Case: Decodable {
            struct Reply: Decodable { let body: String }
            let name: String
            let accountID: String
            let reply: Reply
            let expected: String

            var accepted: Bool { expected == "accept" }

            enum CodingKeys: String, CodingKey { case name, reply, expected, accountID = "account_id" }
        }

        let list: String
        let cases: [Case]
    }

    private func samples() throws -> Samples {
        let folder = try XCTUnwrap(Bundle.module.url(forResource: "account-key-v1", withExtension: nil))
        let bytes = try Data(contentsOf: folder.appendingPathComponent("cases.json"))
        let sums = try String(contentsOf: folder.appendingPathComponent("SHA256SUMS"), encoding: .utf8)
        let digest = SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
        XCTAssertEqual(sums, "\(digest)  cases.json\n")
        return try JSONDecoder().decode(Samples.self, from: bytes)
    }

    /// The app checks the list itself, so this only reads the active account keys out of it.
    private func activeKeys(_ list: String) throws -> [String: Data] {
        struct Envelope: Decodable { let document: String }
        struct Document: Decodable {
            struct Key: Decodable {
                let purpose: String, state: String, keyID: String, publicKey: String

                enum CodingKeys: String, CodingKey {
                    case purpose, state, keyID = "key_id", publicKey = "public_key"
                }
            }

            let keys: [Key]
        }
        let envelope = try JSONDecoder().decode(Envelope.self, from: Data(list.utf8))
        let document = try JSONDecoder().decode(Document.self, from: Data(envelope.document.utf8))
        let keys = document.keys.filter { $0.purpose == FedAccountKeyCheck.keyPurpose && $0.state == "active" }
        return try Dictionary(uniqueKeysWithValues: keys.map { ($0.keyID, try Data(hex: $0.publicKey)) })
    }

    func testTheAccountServicesSamplesAreAcceptedOrRefusedAsItSays() throws {
        let samples = try samples()
        let keys = try activeKeys(samples.list)
        XCTAssertEqual(keys.count, 1)
        XCTAssertGreaterThan(samples.cases.filter(\.accepted).count, 1)
        XCTAssertGreaterThan(samples.cases.filter { !$0.accepted }.count, 10)
        var unknownIssuers = 0
        for sample in samples.cases {
            let check = FedAccountKeyCheck(accountID: sample.accountID) { keys[$0] }
            let body = Data(sample.reply.body.utf8)
            if sample.accepted {
                let proven = try check.provenKey(inReply: body)
                XCTAssertFalse(proven.keyId.isEmpty, sample.name)
                continue
            }
            XCTAssertThrowsError(try check.provenKey(inReply: body), sample.name) { error in
                let code = (error as? DeviceApprovalError)?.code
                XCTAssertTrue(code == .accountKeyUnproven || code == .accountKeyIssuerUnknown, "\(sample.name): \(error)")
                if code == .accountKeyIssuerUnknown { unknownIssuers += 1 }
            }
        }
        // A key for something else, a retired one and one that isn't listed at all.
        XCTAssertEqual(unknownIssuers, 3)
    }

    func testAKeyOfTheWrongLengthProvesNothing() throws {
        let sample = try XCTUnwrap(samples().cases.first { $0.accepted })
        let check = FedAccountKeyCheck(accountID: sample.accountID) { _ in Data([1, 2, 3]) }
        XCTAssertThrowsError(try check.provenKey(inReply: Data(sample.reply.body.utf8))) {
            XCTAssertEqual(($0 as? DeviceApprovalError)?.code, .accountKeyUnproven)
        }
    }
}
