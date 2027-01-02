import Foundation
import XCTest
@testable import SubcFed

final class OuterRecordCodecTests: XCTestCase {
    func testTCPRecordUsesLittleEndianLengthAndRoundTrips() throws {
        let payload = Data((0..<257).map { UInt8($0 & 0xff) })
        let record = try FedOuterRecordCodec.encode(payload)
        XCTAssertEqual(record.prefix(4), Data([0x01, 0x01, 0x00, 0x00]))
        XCTAssertEqual(try FedOuterRecordCodec.decodeTCPRecord(record), payload)
    }

    func testTCPDecoderAssemblesSplitAndConcatenatedRecords() throws {
        let first = try FedOuterRecordCodec.encode(Data([1, 2, 3]))
        let second = try FedOuterRecordCodec.encode(Data([4, 5]))
        var decoder = FedTCPRecordDecoder()
        XCTAssertEqual(try decoder.append(first.prefix(2)).count, 0)
        let records = try decoder.append(Data(first.dropFirst(2)) + second)
        XCTAssertEqual(records, [Data([1, 2, 3]), Data([4, 5])])
        XCTAssertEqual(records.first?.startIndex, 0)
        try decoder.finish()
    }

    /// A connection can stay open for days. What has been handed on must not stay in memory.
    func testTCPDecoderGivesBackWhatItHandedOn() throws {
        let record = try FedOuterRecordCodec.encode(Data(repeating: 7, count: 60_000))
        var decoder = FedTCPRecordDecoder()
        var received = 0
        let before = Self.footprint()
        // Reads that end in the middle of a record, as they come from a socket.
        var rest = Data()
        for _ in 0..<2_000 {
            let bytes = rest + record
            received += try decoder.append(Data(bytes.prefix(bytes.count - 1_000))).count
            rest = Data(bytes.suffix(1_000))
        }
        XCTAssertEqual(received, 1_999)
        XCTAssertLessThan(Self.footprint() - before, 40_000_000, "120 MB went through it")
        XCTAssertEqual(try decoder.append(rest), [Data(repeating: 7, count: 60_000)])
        try decoder.finish()
    }

    private static func footprint() -> Int {
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<integer_t>.size)
        let result = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count)
            }
        }
        return result == KERN_SUCCESS ? Int(info.phys_footprint) : 0
    }

    func testWebSocketRequiresOneCompleteBinaryRecord() throws {
        let payload = Data([0xaa, 0xbb])
        let record = try FedOuterRecordCodec.encode(payload)
        XCTAssertEqual(try FedOuterRecordCodec.decodeWebSocketMessage(.binary(record)), payload)
        XCTAssertThrowsError(try FedOuterRecordCodec.decodeWebSocketMessage(.text("x"))) { error in
            XCTAssertEqual(error as? FedCarrierError, .webSocketText)
        }
        XCTAssertThrowsError(try FedOuterRecordCodec.decodeWebSocketMessage(.binary(Data()))) { error in
            XCTAssertEqual(error as? FedCarrierError, .webSocketMessageEmpty)
        }
        XCTAssertThrowsError(try FedOuterRecordCodec.decodeWebSocketMessage(.binary(record + record))) { error in
            XCTAssertEqual(error as? FedCarrierError, .webSocketMultipleRecords)
        }
        var mismatch = record
        mismatch[mismatch.startIndex] = 3
        XCTAssertThrowsError(try FedOuterRecordCodec.decodeWebSocketMessage(.binary(mismatch))) { error in
            XCTAssertEqual(error as? FedCarrierError, .webSocketRecordMismatch(declared: 3, actualPayload: 2))
        }
    }

    func testDeclaredLengthIsBoundedBeforeBodyUse() {
        let oversized = Data([0x00, 0x00, 0x01, 0x00])
        XCTAssertThrowsError(try FedOuterRecordCodec.decodeTCPRecord(oversized)) { error in
            XCTAssertEqual(error as? FedCarrierError, .recordTooLarge(declared: 65_536, maximum: 65_535))
        }
    }
}
