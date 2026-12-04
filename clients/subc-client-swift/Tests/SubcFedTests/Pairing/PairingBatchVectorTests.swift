import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

final class PairingBatchVectorTests: XCTestCase {
    func testEveryPreviewSequenceAndChecksum() throws {
        let manifest = try BatchPreview.data("SHA256SUMS")
        XCTAssertEqual(Data(SHA256.hash(data: manifest)).lowercaseHex,
                       "9ac44aaed4441fdf6d67a4ecf915681e62d95762d22cc24032a13a3dfd4e451e")
        var notices = 0
        var noNotice: Set<String> = []
        let checksums = String(decoding: manifest, as: UTF8.self).split(separator: "\n")
        XCTAssertEqual(checksums.count, 29)
        for line in checksums {
            let parts = line.split(separator: " ")
            XCTAssertEqual(parts.count, 2)
            let file = String(parts[1])
            let data = try BatchPreview.data(file)
            XCTAssertEqual(Data(SHA256.hash(data: data)).lowercaseHex, String(parts[0]), file)
            if file == "operations.json" { continue }
            let envelope = try FedJSONObject(jsonData: data)
            if let watch = envelope["d_watch"] {
                let state = try FedPairingBatchCodec.Notice(BatchPreview.object(watch).jsonData())
                XCTAssertEqual(state.id, BatchPreview.id, file)
                notices += 1
            } else {
                noNotice.insert(file)
            }
        }
        XCTAssertEqual(notices, 24)
        XCTAssertEqual(noNotice, ["prompt-01-confirming.json", "prompt-02-declined.json",
                                  "channel-loss-02-disconnected.json", "channel-loss-03-ended.json"])
    }

    func testOperationRepliesAndUnknownStateCannotCarryAVerdict() throws {
        let operations = try BatchPreview.sample("operations")
        for name in [BatchTestHarness.acceptOp, BatchTestHarness.reportOp] {
            let operation = try BatchPreview.object(operations[name])
            let replies = try BatchPreview.array(operation["replies"]).map(BatchPreview.object)
            for example in replies {
                let bytes = try BatchPreview.object(example["payload"]).jsonData()
                if example["error_contains"] == nil { XCTAssertNoThrow(try FedPairingBatchCodec.checkReply(bytes)) }
                else { XCTAssertThrowsError(try FedPairingBatchCodec.checkReply(bytes)) }
            }
        }
        let operation = try BatchPreview.object(operations[BatchTestHarness.watchOp])
        let replies = try BatchPreview.array(operation["replies"]).map(BatchPreview.object)
        for example in replies {
            let bytes = try BatchPreview.object(example["payload"]).jsonData()
            if case .string(let error) = example["error_contains"] {
                if error == "unknown variant `failed`" {
                    let decoded = try FedPairingBatchCodec.Notice(bytes)
                    XCTAssertNil(decoded.targets.first?.state)
                    XCTAssertNil(decoded.targets.first?.verdict)
                } else { XCTAssertThrowsError(try FedPairingBatchCodec.Notice(bytes), error) }
            } else {
                XCTAssertEqual(try FedPairingBatchCodec.Notice(bytes).targets.first?.state, .matched)
            }
        }
    }

    func testStrictClosedWatchMembers() throws {
        let original = try BatchPreview.watch("relay-01-offered")
        var extra = original.dictionary
        extra["unexpected"] = .string("ignored by some decoders")
        XCTAssertThrowsError(try FedPairingBatchCodec.Notice(FedJSONObject(extra).jsonData()))
        let unknownTarget = try BatchPreview.adapted("relay-01-offered") { _, target in target["extra"] = .null }
        XCTAssertThrowsError(try FedPairingBatchCodec.Notice(unknownTarget.jsonData()))
        let text = String(decoding: try original.jsonData(), as: UTF8.self)
        let duplicate = Data((String(text.dropLast()) + #", "state": "offered"}"#).utf8)
        XCTAssertThrowsError(try FedPairingBatchCodec.Notice(duplicate))
        let badKey = try BatchPreview.adapted("relay-01-offered") { _, target in target["target_key"] = .string("a0") }
        XCTAssertThrowsError(try FedPairingBatchCodec.Notice(badKey.jsonData()))
        var null = original.dictionary
        null["outcome"] = .null
        XCTAssertThrowsError(try FedPairingBatchCodec.Notice(FedJSONObject(null).jsonData()))
        var repeated = original.dictionary
        let targets = try BatchPreview.array(repeated["targets"])
        repeated["targets"] = .array(targets + targets)
        XCTAssertThrowsError(try FedPairingBatchCodec.Notice(FedJSONObject(repeated).jsonData()))
        repeated["targets"] = .array(Array(repeating: targets[0], count: 17))
        XCTAssertThrowsError(try FedPairingBatchCodec.Notice(FedJSONObject(repeated).jsonData()))
    }
}
