import Foundation
@testable import SubcChatAskSupport
import XCTest

final class JSONKeyNormalizerTests: XCTestCase {
    func testNamesBecomeCamelCaseButACauseStaysAsItCame() throws {
        let cause: [String: Any] = ["code": "keys_unreadable", "values": ["other_count": 2, "read_at": ["not_before": 5]]]
        let reply: [String: Any] = ["last_run": ["ended_at_ms": 1, "causes": [cause]], "error": ["detail": ["causes": [cause], "retry_after": 3]]]
        let camelized = try XCTUnwrap(JSONKeyNormalizer.camelize(reply) as? NSDictionary)
        XCTAssertEqual(camelized, ["lastRun": ["endedAtMs": 1, "causes": [cause]], "error": ["detail": ["causes": [cause], "retryAfter": 3]]])
    }
}
