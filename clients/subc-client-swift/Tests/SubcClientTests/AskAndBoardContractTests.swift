import CryptoKit
import Foundation
import SubcChatAskSupport
import XCTest

final class AskAndBoardContractTests: XCTestCase {
    private let askSamples = "ask-keep-for-later-v1"
    private let boardSamples = "board-wait-root-v1"
    private let markedAtMs: Int64 = 1_700_000_000_000
    private let note = "Waits on the pricing decision."

    private func fixture(_ path: String) throws -> Data {
        let directory = try XCTUnwrap(Bundle.module.resourceURL)
        return try Data(contentsOf: directory.appendingPathComponent(path))
    }

    private struct Capture<Value: Decodable>: Decodable {
        struct Reply: Decodable {
            let result: Value
        }

        let reply: Reply
    }

    private func askReply<Value: Decodable>(_ file: String, as type: Value.Type) throws -> Value {
        let raw = try fixture("\(askSamples)/\(file)")
        // The captures scrub the server timestamp. Restore its numeric wire type
        // in memory so the bundled sample and its checksum stay unchanged.
        let json = String(decoding: raw, as: UTF8.self)
            .replacingOccurrences(of: #""<served-at>""#, with: String(markedAtMs))
        return try JSONDecoder().decode(Capture<Value>.self, from: Data(json.utf8)).reply.result
    }

    private func encodedObject<T: Encodable>(_ value: T) throws -> [String: Any] {
        let data = try JSONEncoder().encode(value)
        return try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    func testReadAndPendingAskRowsDecodeKeptForLater() throws {
        let get = try askReply("get-kept.json", as: AskRequest.self)
        let pending = try askReply("pending-kept.json", as: [AskRequest].self)
        XCTAssertEqual(pending.count, 1)
        for ask in [get, try XCTUnwrap(pending.first)] {
            XCTAssertEqual(ask.requestID, "ask-keep-example")
            XCTAssertTrue(ask.isPending)
            XCTAssertEqual(ask.keptForLater?.atMs, markedAtMs)
            XCTAssertEqual(ask.keptForLater?.note, note)

            let mark = try XCTUnwrap(encodedObject(ask)["kept_for_later"] as? [String: Any])
            XCTAssertEqual(mark["at_ms"] as? Int64, markedAtMs)
            XCTAssertEqual(mark["note"] as? String, note)
        }
    }

    private struct KeepResult: Decodable {
        let keptForLater: AskKeptForLater?

        enum CodingKeys: String, CodingKey {
            case keptForLater = "kept_for_later"
        }
    }

    func testKeepActionSamplesDecodeOptionalNoteAndClear() throws {
        // These success replies carry the mark but not a full ask row. The two
        // refusal captures have no result or ask row, so no Swift model decodes them.
        let withNote = try askReply("keep-with-note.json", as: KeepResult.self)
        XCTAssertEqual(withNote.keptForLater?.atMs, markedAtMs)
        XCTAssertEqual(withNote.keptForLater?.note, note)

        let withoutNote = try askReply("keep-without-note.json", as: KeepResult.self)
        let mark = try XCTUnwrap(withoutNote.keptForLater)
        XCTAssertEqual(mark.atMs, markedAtMs)
        XCTAssertNil(mark.note)
        XCTAssertNil(try encodedObject(mark)["note"])

        let clear = try askReply("clear.json", as: KeepResult.self)
        XCTAssertNil(clear.keptForLater)
    }

    func testUnmarkedAskWatchRowOmitsKeptForLaterWhenEncoded() throws {
        let data = try fixture("ask-thread-delivered-v1/watch-change-landed.json")
        let sample = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let watch = try XCTUnwrap(sample["watch_pending_for_user"] as? [String: Any])
        let changed = try XCTUnwrap(watch["changed"] as? [[String: Any]])
        let row = try XCTUnwrap(changed.first?["row"] as? [String: Any])
        XCTAssertNil(row["kept_for_later"])

        let ask = try JSONDecoder().decode(AskRequest.self, from: JSONSerialization.data(withJSONObject: row))
        XCTAssertEqual(ask.requestID, "ask:thread-delivered-placeholder")
        XCTAssertNil(ask.keptForLater)
        XCTAssertNil(try encodedObject(ask)["kept_for_later"])
    }

    func testBoardStateAndReadDecodeAskAndPeerWaitRoots() throws {
        // The versions watch sends a version notice rather than a board with lanes.
        for file in ["state.json", "read.json"] {
            let data = try fixture("\(boardSamples)/\(file)")
            let board = try JSONDecoder().decode(BoardState.self, from: data)
            let lanes = try XCTUnwrap(board.laneBlocks, file)
            XCTAssertEqual(lanes.count, 1, file)
            guard case .lane(let lane) = try XCTUnwrap(lanes.first, file) else {
                XCTFail("\(file): expected a readable lane")
                continue
            }
            let waits = lane.items.compactMap(\.wait)
            XCTAssertEqual(waits.count, 5, file)
            let askWait = try XCTUnwrap(waits.first, file)
            let peerWait = try XCTUnwrap(waits.dropFirst().first, file)
            XCTAssertEqual(askWait.agentId, "ag_root_bridge", file)
            XCTAssertEqual(askWait.root, BoardLaneWaitRoot(
                kind: "ask",
                sinceMs: 1_699_999_997_000,
                ref: "ask:ask_board_root_sample",
                agentId: "ag_root_leaf",
                ask: .init(
                    id: "ask_board_root_sample",
                    question: "Which release window works for you?",
                    askedAtMs: 1_699_999_995_000
                )
            ), file)
            XCTAssertEqual(peerWait.root, BoardLaneWaitRoot(
                kind: "peer", sinceMs: 1_699_999_998_000, ref: "peer:ag_root_leaf", agentId: "ag_root_leaf"
            ), file)

            let roundTrip = try JSONDecoder().decode(BoardLaneWait.self, from: JSONEncoder().encode(askWait))
            XCTAssertEqual(roundTrip, askWait, file)
            for wait in waits.dropFirst(2) {
                XCTAssertNil(wait.root, file)
                XCTAssertNil(try encodedObject(wait)["root"], file)
            }
        }
    }

    func testBoardWaitRootPreservesUnknownKind() throws {
        let data = try fixture("board-wait-root-unknown-kind.json")
        let item = try JSONDecoder().decode(BoardLaneItem.self, from: data)
        XCTAssertEqual(item.id, "it_future")
        XCTAssertEqual(item.wait?.root?.kind, "external_service")
        XCTAssertEqual(item.wait?.root?.sinceMs, 1_699_999_997_000)
        let roundTrip = try JSONDecoder().decode(BoardLaneItem.self, from: JSONEncoder().encode(item))
        XCTAssertEqual(roundTrip, item)
    }

    func testVendoredWaitRootAndKeepForLaterSamplesMatchChecksums() throws {
        for (directory, sampleCount) in [(askSamples, 7), (boardSamples, 3)] {
            let sums = try fixture("\(directory)/SHA256SUMS")
            let lines = String(decoding: sums, as: UTF8.self).split(separator: "\n")
            XCTAssertEqual(lines.count, sampleCount, directory)
            for line in lines {
                let columns = line.split(separator: " ")
                XCTAssertEqual(columns.count, 2, directory)
                guard columns.count == 2 else { continue }
                let data = try fixture("\(directory)/\(columns[1])")
                let digest = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
                XCTAssertEqual(digest, String(columns[0]), "\(directory)/\(columns[1])")
            }
        }
    }
}
