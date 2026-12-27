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

    /// The words of a notice or a card, by which an app says it in the person's language.
    func testPhrasesStayAsTheyCame() throws {
        let words: [String: Any] = ["title": ["code": "chat_waits", "values": ["next_try": 5]]]
        let camelized = try XCTUnwrap(JSONKeyNormalizer.camelize(["notice_rows": [["created_at": 1, "words": words]]]) as? NSDictionary)
        XCTAssertEqual(camelized, ["noticeRows": [["createdAt": 1, "words": words]]])
        XCTAssertEqual(JSONKeyNormalizer.camelize(["words": ["amber", "river_side"]]) as? NSDictionary, ["words": ["amber", "river_side"]])
    }
}
