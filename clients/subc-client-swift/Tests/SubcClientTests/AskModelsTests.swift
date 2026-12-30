import CryptoKit
import Foundation
import XCTest
@testable import SubcChatAskSupport

final class AskModelsTests: XCTestCase {
    func testRevisionAndUpdateTimestampValidation() throws {
        let base: [String: Any] = ["requestID": "ask-validation", "question": "q", "askedAt": 1]
        let absent = try decodeAsk(base)
        XCTAssertNil(absent.revision)
        XCTAssertNil(absent.answeredRevision)
        XCTAssertNil(absent.updatedAtMs)

        let valid = try decodeAsk(base.merging([
            "revision": 2, "answeredRevision": 2, "updatedAtMs": 0,
        ]) { _, new in new })
        XCTAssertEqual(valid.revision, 2)
        XCTAssertEqual(valid.answeredRevision, 2)
        XCTAssertEqual(valid.updatedAtMs, 0)

        for key in ["revision", "answeredRevision", "updatedAtMs"] {
            let invalidValues: [Any] = key == "updatedAtMs" ? [NSNull(), -5] : [NSNull(), 0, -1]
            for value in invalidValues {
                var object = base
                object[key] = value
                XCTAssertThrowsError(try decodeAsk(object), "\(key): \(value)") { error in
                    let context: DecodingError.Context
                    switch error {
                    case DecodingError.valueNotFound(_, let detail): context = detail
                    case DecodingError.dataCorrupted(let detail): context = detail
                    default:
                        return XCTFail("Unexpected error for \(key): \(error)")
                    }
                    XCTAssertEqual(context.codingPath.last?.stringValue, key)
                    if !(value is NSNull) {
                        guard case DecodingError.dataCorrupted = error else {
                            return XCTFail("Expected dataCorrupted for \(key): \(value)")
                        }
                    }
                }
            }
        }
    }

    func testDecodesFullAskRecord() throws {
        let ask = try decodeAsk([
            "requestID": "ask-full",
            "purpose": "general",
            "recipientKind": "user",
            "askerSessionID": "alfonso-session-123",
            "taskID": "task-42",
            "question": "Which rollout should we use?",
            "context": "The launch window is this afternoon.",
            "whyItMatters": "The choice changes customer impact.",
            "reversibility": 0.3,
            "scope": "production rollout",
            "materialDamage": true,
            "refs": ["docs/launch.md", "runbook#rollback"],
            "defaultDecision": "Use the staged rollout.",
            "options": [["label": "Staged"], ["label": "Immediate"]],
            "answerKind": "choice",
            "urgency": "high",
            "blocking": true,
            "askedAt": 1_725_000_000_123 as Int64,
            "silencePolicy": [
                "mode": "veto_window",
                "waitUntil": 1_725_000_360_123 as Int64,
                "effectiveAutonomy": ["mode": "proceed"],
            ],
            "state": "pending",
        ])

        XCTAssertEqual(ask.requestID, "ask-full")
        XCTAssertEqual(ask.question, "Which rollout should we use?")
        XCTAssertEqual(ask.askerSessionID, "alfonso-session-123")
        XCTAssertEqual(ask.reversibility, 0.3)
        XCTAssertEqual(ask.refs ?? [], ["docs/launch.md", "runbook#rollback"])
        XCTAssertEqual(ask.silencePolicy?.waitUntil, 1_725_000_360_123)
        XCTAssertEqual(ask.state, "pending")
    }

    func testDecodesWorkerAskHeadAgentIdAndLeavesItNilWhenAbsent() throws {
        let worker = try decodeAsk([
            "requestID": "ask-worker",
            "question": "May I read the file?",
            "askedAt": 1_700_000_000_000 as Int64,
            "headAgentId": "agent_lead",
        ])
        XCTAssertEqual(worker.headAgentId, "agent_lead")

        let head = try decodeAsk([
            "requestID": "ask-head",
            "question": "Continue?",
            "askedAt": 1_700_000_000_000 as Int64,
        ])
        XCTAssertNil(head.headAgentId)

        // Only the producer's exact spelling is read, so a differently cased key is
        // not mistaken for it.
        let misspelled = try decodeAsk([
            "requestID": "ask-other",
            "question": "Continue?",
            "askedAt": 1_700_000_000_000 as Int64,
            "headAgentID": "agent_lead",
        ])
        XCTAssertNil(misspelled.headAgentId)
    }

    func testDecodesAskerAgentAndDeliverKeepingUnknownDeliverValues() throws {
        let ask = try decodeAsk([
            "requestID": "ask-worker",
            "question": "May I read the file?",
            "askedAt": 1_700_000_000_000 as Int64,
            "askerAgentID": "agent_filer",
            "headAgentId": "agent_lead",
            "deliver": "phone",
        ])
        XCTAssertEqual(ask.askerAgentID, "agent_filer")
        XCTAssertEqual(ask.deliver, "phone")
        XCTAssertEqual(ask.headAgentId, "agent_lead")

        // A routing value this library has never seen still decodes as its string.
        let future = try decodeAsk([
            "requestID": "ask-future",
            "question": "Continue?",
            "askedAt": 1_700_000_000_000 as Int64,
            "deliver": "watch",
        ])
        XCTAssertEqual(future.deliver, "watch")
        XCTAssertNil(future.askerAgentID)

        let older = try decodeAsk([
            "requestID": "ask-older",
            "question": "Continue?",
            "askedAt": 1_700_000_000_000 as Int64,
        ])
        XCTAssertNil(older.askerAgentID)
        XCTAssertNil(older.deliver)

        // Only the producer's exact spelling is read.
        let misspelled = try decodeAsk([
            "requestID": "ask-other",
            "question": "Continue?",
            "askedAt": 1_700_000_000_000 as Int64,
            "askerAgentId": "agent_filer",
        ])
        XCTAssertNil(misspelled.askerAgentID)

        let reencoded = try JSONDecoder().decode(AskRequest.self, from: JSONEncoder().encode(ask))
        XCTAssertEqual(reencoded, ask)
    }

    func testDecodesReviewAskReviewAndRoundTripsIt() throws {
        let review = try decodeAsk([
            "requestID": "ask-review",
            "question": "Approve the review findings?",
            "askedAt": 1_700_000_000_000 as Int64,
            "review": "<review-4>",
        ])
        XCTAssertEqual(review.review, "<review-4>")

        // Encoding is synthesized from CodingKeys, so a missing key would drop the
        // field on a round trip even though decoding reads it.
        let reencoded = try JSONDecoder().decode(AskRequest.self, from: JSONEncoder().encode(review))
        XCTAssertEqual(reencoded.review, "<review-4>")

        let plain = try decodeAsk([
            "requestID": "ask-plain",
            "question": "Continue?",
            "askedAt": 1_700_000_000_000 as Int64,
        ])
        XCTAssertNil(plain.review)
    }

    func testDecodesMinimalAskRecordWithOnlyRequiredFields() throws {
        let ask = try decodeAsk([
            "requestID": "ask-minimal",
            "question": "Continue?",
            "askedAt": 1_700_000_000_000 as Int64,
        ])

        XCTAssertEqual(ask.requestID, "ask-minimal")
        XCTAssertEqual(ask.question, "Continue?")
        XCTAssertNil(ask.purpose)
        XCTAssertNil(ask.options)
        XCTAssertNil(ask.silencePolicy)
    }

    func testDecodesOptionsAndPreservesRecommendedFlag() throws {
        let ask = try decodeAsk([
            "requestID": "ask-options",
            "question": "Pick a plan.",
            "askedAt": 1_700_000_000_000 as Int64,
            "options": [
                ["label": "Conservative", "description": "Lower risk", "recommended": false],
                ["label": "Balanced", "tradeoff": "Moderate speed", "recommended": true],
            ],
        ])

        XCTAssertEqual(ask.options?.map(\.label), ["Conservative", "Balanced"])
        XCTAssertEqual(ask.options?[1].recommended, true)
        XCTAssertEqual(ask.options?[1].tradeoff, "Moderate speed")
    }

    func testDecodesVetoWindowSilencePolicy() throws {
        let ask = try decodeAsk([
            "requestID": "ask-veto",
            "question": "Veto this?",
            "askedAt": 1_700_000_000_000 as Int64,
            "silencePolicy": [
                "mode": "veto_window",
                "waitUntil": 1_700_000_600_000 as Int64,
                "effectiveAutonomy": true,
            ],
        ])

        XCTAssertEqual(ask.silencePolicy?.mode, "veto_window")
        XCTAssertEqual(ask.silencePolicy?.waitUntil, 1_700_000_600_000)
        XCTAssertEqual(ask.silencePolicy?.effectiveAutonomy, .bool(true))
    }

    func testUnknownEnumStringsRemainAvailable() throws {
        let ask = try decodeAsk([
            "requestID": "ask-future-enum",
            "question": "Can a newer policy decode?",
            "askedAt": 1_700_000_000_000 as Int64,
            "purpose": "future_purpose",
            "urgency": "immediate_plus",
            "answerKind": "future_answer_kind",
            "silencePolicy": ["mode": "future_silence_mode"],
        ])

        XCTAssertEqual(ask.purpose, "future_purpose")
        XCTAssertEqual(ask.urgency, "immediate_plus")
        XCTAssertEqual(ask.answerKind, "future_answer_kind")
        XCTAssertEqual(ask.silencePolicy?.mode, "future_silence_mode")
    }

    // A SETTLED RECORD MUST NOT REPORT ITSELF PENDING WHEN `state` IS ABSENT.
    //
    // `ask.get` returns the producer's stored record, and that type has no
    // `state` field at all, so every record fetched by id arrived with state nil
    // and isPending returned true regardless of how it had settled. On the phone
    // a dismissed ask kept rendering "if you don't answer...", and the branch
    // that would have shown the resolution was unreachable for the same reason.
    //
    // A dismissal writes canceledAt and leaves answeredAt NULL, so answeredAt
    // alone cannot see it -- which is why this asserts the cancel path
    // specifically rather than settlement in general.
    func testCanceledRecordWithoutStateIsNotPending() throws {
        let ask = try decodeAsk([
            "requestID": "ask-cancel",
            "question": "Deploy now?",
            "askedAt": 1_786_219_000_000,
            "canceledAt": 1_786_219_586_479,
            "answer": "dismissed from the phone",
        ])

        // The VALUE must arrive, not merely be tolerated: the additive-tolerance
        // test passes on a payload carrying this field without consuming it.
        XCTAssertEqual(ask.canceledAt, 1_786_219_586_479)
        XCTAssertNil(ask.answeredAt)
        XCTAssertNil(ask.state)
        XCTAssertFalse(ask.isPending, "a record with canceledAt is settled even with no state")
    }

    func testAutoProceededRecordWithoutStateIsNotPending() throws {
        let ask = try decodeAsk([
            "requestID": "ask-auto",
            "question": "Ship it?",
            "askedAt": 1_786_219_000_000,
            "autoProceededAt": 1_786_219_900_000,
        ])

        XCTAssertEqual(ask.autoProceededAt, 1_786_219_900_000)
        XCTAssertFalse(ask.isPending)
    }

    // The other half of the pair: without this, an implementation that reported
    // EVERYTHING settled would satisfy both tests above.
    func testRecordWithNoTerminalTimestampStaysPending() throws {
        let ask = try decodeAsk([
            "requestID": "ask-open",
            "question": "Still waiting?",
            "askedAt": 1_786_219_000_000,
        ])

        XCTAssertNil(ask.canceledAt)
        XCTAssertTrue(ask.isPending)
    }

    func testEpochMillisecondsConvertToDate() throws {
        let askedAt: Int64 = 1_700_000_123_456
        let ask = try decodeAsk([
            "requestID": "ask-date",
            "question": "What time is this?",
            "askedAt": askedAt,
        ])

        XCTAssertEqual(ask.askedDate.timeIntervalSince1970, 1_700_000_123.456, accuracy: 0.001)
    }

    func testPersistAnswerNewAnswerOutcome() throws {
        let outcome = try AskPersistAnswerReplyParser.parse([
            "ok": true,
            "alreadyAnswered": false,
            "request": resolvedRequest(state: "answered", answer: "yes"),
        ])

        guard case let .answered(request, alreadyAnswered) = outcome else {
            return XCTFail("expected an answered outcome")
        }
        XCTAssertFalse(alreadyAnswered)
        XCTAssertEqual(request.answer, "yes")
        XCTAssertEqual(outcome.presentation, "Answer sent.")
    }

    func testPersistAnswerReplayOutcomeIsAnswered() throws {
        let outcome = try AskPersistAnswerReplyParser.parse([
            "ok": true,
            "alreadyAnswered": true,
            "request": resolvedRequest(state: "answered", answer: "same answer"),
        ])

        guard case let .answered(request, alreadyAnswered) = outcome else {
            return XCTFail("expected an answered replay outcome")
        }
        XCTAssertTrue(alreadyAnswered)
        XCTAssertEqual(request.answer, "same answer")
        XCTAssertEqual(outcome.presentation, "Answer already recorded.")
    }

    func testPersistAnswerConflictIsNormalAnsweredElsewhereOutcome() throws {
        let outcome = try AskPersistAnswerReplyParser.parse([
            "ok": false,
            "code": "conflict",
            "request": resolvedRequest(state: "auto_proceeded", answer: "Use the default"),
        ])

        switch outcome {
        case let .answeredElsewhereOrAutoProceeded(request):
            XCTAssertEqual(request.state, "auto_proceeded")
            XCTAssertEqual(request.answer, "Use the default")
            XCTAssertEqual(outcome.presentation, "Answered elsewhere or auto-proceeded")
        case .answered, .canceled, .notFound:
            XCTFail("A conflict must be presented as answered elsewhere or auto-proceeded, not as an error.")
        }
    }

    func testPersistAnswerCanceledOutcome() throws {
        let outcome = try AskPersistAnswerReplyParser.parse([
            "ok": false,
            "code": "canceled",
            "request": resolvedRequest(state: "canceled"),
        ])

        guard case let .canceled(request) = outcome else {
            return XCTFail("expected a canceled outcome")
        }
        XCTAssertEqual(request.state, "canceled")
        XCTAssertEqual(outcome.presentation, "Ask was canceled by the asker.")
    }

    func testPersistAnswerNotFoundOutcome() throws {
        let outcome = try AskPersistAnswerReplyParser.parse([
            "ok": false,
            "code": "not_found",
        ])

        guard case .notFound = outcome else {
            return XCTFail("expected a not-found outcome")
        }
        XCTAssertEqual(outcome.presentation, "Ask no longer exists")
    }

    private func decodeAsk(_ object: [String: Any]) throws -> AskRequest {
        let data = try JSONSerialization.data(withJSONObject: object)
        return try JSONDecoder().decode(AskRequest.self, from: data)
    }

    private func resolvedRequest(state: String, answer: String? = nil) -> [String: Any] {
        var request: [String: Any] = [
            "requestID": "ask-outcome",
            "question": "Should this happen?",
            "askedAt": 1_700_000_000_000 as Int64,
            "state": state,
        ]
        if let answer { request["answer"] = answer }
        return request
    }
}

// MARK: - Ask evidence (attachments + clarification thread, contract 35346fa0)

extension AskModelsTests {
    /// Decoded from wire-shaped bytes rather than constructed, because the rule under
    /// test is that the hand-written decode path DOES NOT DROP these keys — a
    /// constructed value cannot fail that way.
    func testDecodesAttachmentsAndThread() throws {
        let ask = try decodeAsk([
            "requestID": "ask-evidence",
            "question": "Approve the diff?",
            "askedAt": 1_755_300_000_000,
            "attachments": [
                ["index": 0, "title": "diff.patch", "mime": "text/x-patch", "byteCount": 8_192],
                ["index": 1, "title": "screenshot.png", "mime": "image/png", "byteCount": 204_800],
            ],
            "thread": [
                [
                    "who": "user", "text": "What does the second hunk change?",
                    "atMs": 1_755_300_100_000,
                ],
                [
                    "who": "agent", "text": "It renames the flag; see the attachment.",
                    "atMs": 1_755_300_160_000, "attachmentIndexes": [0],
                ],
            ],
        ])
        XCTAssertEqual(ask.attachments?.count, 2)
        XCTAssertEqual(ask.attachments?[1].mime, "image/png")
        XCTAssertEqual(ask.attachments?[1].byteCount, 204_800)
        XCTAssertEqual(ask.thread?.count, 2)
        XCTAssertEqual(ask.thread?[0].who, "user")
        XCTAssertEqual(ask.thread?[1].attachmentIndexes, [0])
        XCTAssertNil(ask.thread?[0].attachmentIndexes)
    }

    /// THE SHAPE THAT BLANKED THE PHONE: an artifact pointer carries `artifactID`
    /// and NO `index`. With index required, one such element threw
    /// keyNotFound('index') and took the whole ask -- and the app's list with it.
    /// Measured against the live store at the time: every attachment on the wire was
    /// this shape, and the operator saw zero of 24 pending asks.
    func testDecodesArtifactPointerAttachmentWithoutIndex() throws {
        let data = try JSONSerialization.data(withJSONObject: [
            "requestID": "ask_ptr", "question": "Approve?", "askedAt": 1_700_000_000_000,
            "attachments": [
                ["artifactID": "art_9f2", "title": "review.md", "mime": "text/markdown", "byteCount": 4_096, "sealed": false],
            ],
        ])
        let ask = try JSONDecoder().decode(AskRequest.self, from: data)
        let attachment = try XCTUnwrap(ask.attachments?.first)
        XCTAssertEqual(attachment.artifactID, "art_9f2")
        XCTAssertNil(attachment.index, "a pointer must NOT be given a synthetic index: it would occupy the ordinal space thread attachmentIndexes joins against")
        XCTAssertEqual(attachment.title, "review.md")
        XCTAssertEqual(attachment.sealed, false)
    }

    /// An updated ask carries its revision, the time of the update, and the
    /// superseded versions; an answered one also names the revision answered. The
    /// superseded history is not modelled yet and must not stop the record decoding.
    func testDecodesAskRevisionFields() throws {
        let data = try JSONSerialization.data(withJSONObject: [
            "requestID": "ask_rev", "question": "Start?", "askedAt": 1_700_000_000_000,
            "revision": 2, "updatedAtMs": 1_700_000_060_000, "answeredRevision": 2,
            "options": [["id": "start", "label": "I'm at the Mac, start"]],
            "revisions": [["question": "Start?", "options": [["id": "start", "label": "Window done, I'm at the Mac, start"]]]],
        ])
        let ask = try JSONDecoder().decode(AskRequest.self, from: data)
        XCTAssertEqual(ask.revision, 2)
        XCTAssertEqual(ask.updatedAtMs, 1_700_000_060_000)
        XCTAssertEqual(ask.answeredRevision, 2)
        XCTAssertEqual(ask.askedAt, 1_700_000_000_000, "askedAt keeps the original time across updates")
    }

    /// A producer that predates revisions sends none of the fields.
    func testAskWithoutRevisionFieldsDecodesToNil() throws {
        let data = try JSONSerialization.data(withJSONObject: [
            "requestID": "ask_old", "question": "Approve?", "askedAt": 1_700_000_000_000,
        ])
        let ask = try JSONDecoder().decode(AskRequest.self, from: data)
        XCTAssertNil(ask.revision)
        XCTAssertNil(ask.updatedAtMs)
        XCTAssertNil(ask.answeredRevision)
    }

    /// Both identities on one ask, which is the mixed state the producer can emit
    /// once inline attachments return: the inline element keeps its ordinal and the
    /// pointer keeps its id, with no collision between them.
    func testDecodesMixedInlineAndPointerAttachments() throws {
        let data = try JSONSerialization.data(withJSONObject: [
            "requestID": "ask_mix", "question": "Approve?", "askedAt": 1_700_000_000_000,
            "attachments": [
                ["index": 0, "title": "diff.patch", "mime": "text/x-patch", "byteCount": 8_192],
                ["artifactID": "art_7c1", "title": "log.txt", "mime": "text/plain"],
            ],
        ])
        let ask = try JSONDecoder().decode(AskRequest.self, from: data)
        XCTAssertEqual(ask.attachments?.count, 2)
        XCTAssertEqual(ask.attachments?[0].index, 0)
        XCTAssertNil(ask.attachments?[0].artifactID)
        XCTAssertEqual(ask.attachments?[1].artifactID, "art_7c1")
        XCTAssertNil(ask.attachments?[1].index)
        XCTAssertNil(ask.attachments?[1].byteCount, "byteCount is nullable on the producer, so its absence is not an error")
    }

    /// An element carrying NEITHER identity decodes rather than throwing. It is
    /// unfetchable and the caller can say so; a throw would take the ask, which is
    /// the failure this whole change exists to remove.
    func testAttachmentWithNoIdentityStillDecodes() throws {
        let data = try JSONSerialization.data(withJSONObject: [
            "requestID": "ask_none", "question": "Approve?", "askedAt": 1_700_000_000_000,
            "attachments": [["title": "mystery", "mime": "application/octet-stream"]],
        ])
        let ask = try JSONDecoder().decode(AskRequest.self, from: data)
        let attachment = try XCTUnwrap(ask.attachments?.first)
        XCTAssertNil(attachment.index)
        XCTAssertNil(attachment.artifactID)
        XCTAssertEqual(attachment.title, "mystery")
    }

    /// A consumer that camel-cases a snake_case wire produces `artifactId`; the
    /// board decoder had to learn the same lesson, so the ask decoder learns it
    /// here rather than on the operator's phone.
    func testDecodesArtifactIdUnderAlternateSpellings() throws {
        for spelling in ["artifactID", "artifactId", "artifact_id"] {
            let data = try JSONSerialization.data(withJSONObject: [
                "requestID": "ask_\(spelling)", "question": "Approve?", "askedAt": 1_700_000_000_000,
                "attachments": [[spelling: "art_abc", "title": "t", "mime": "text/plain"]],
            ])
            let ask = try JSONDecoder().decode(AskRequest.self, from: data)
            XCTAssertEqual(ask.attachments?.first?.artifactID, "art_abc", "spelling \(spelling) must decode")
        }
    }

    /// A link pointer has no bytes behind it: fetching it is refused, so the client
    /// must be able to tell it from a file and open its URL instead. Both shapes on
    /// one ask, as the producer emits them.
    func testDecodesLinkAndFilePointerKinds() throws {
        let data = try JSONSerialization.data(withJSONObject: [
            "requestID": "ask_kinds", "question": "Merge PR #284 into main?", "askedAt": 1_700_000_000_000,
            "attachments": [
                ["artifactID": "art_e14", "title": "284", "mime": "text/uri-list", "kind": "link",
                 "url": "https://github.com/cortexkit/anthropic-auth/pull/284", "sealed": true],
                ["artifactID": "art_f22", "title": "diff.patch", "mime": "text/x-patch", "kind": "file", "byteCount": 512],
            ],
        ])
        let ask = try JSONDecoder().decode(AskRequest.self, from: data)
        let link = try XCTUnwrap(ask.attachments?[0])
        XCTAssertEqual(link.kind, AskAttachment.linkKind)
        XCTAssertEqual(link.url, "https://github.com/cortexkit/anthropic-auth/pull/284")
        XCTAssertTrue(link.isLink)
        let file = try XCTUnwrap(ask.attachments?[1])
        XCTAssertEqual(file.kind, AskAttachment.fileKind)
        XCTAssertNil(file.url)
        XCTAssertFalse(file.isLink)
    }

    /// `kind` is an open string: an unknown kind decodes and is not a link, and a
    /// pointer with no `kind` (every producer before this field) is not a link
    /// either, so it keeps today's fetch. A link with no `url` cannot be opened.
    func testUnknownOrAbsentKindIsNotALink() throws {
        let data = try JSONSerialization.data(withJSONObject: [
            "requestID": "ask_open_kind", "question": "q", "askedAt": 1,
            "attachments": [
                ["artifactID": "art_1", "title": "a", "mime": "text/plain", "kind": "stream"],
                ["artifactID": "art_2", "title": "b", "mime": "text/plain"],
                ["artifactID": "art_3", "title": "c", "mime": "text/uri-list", "kind": "link"],
            ],
        ])
        let attachments = try XCTUnwrap(try JSONDecoder().decode(AskRequest.self, from: data).attachments)
        XCTAssertEqual(attachments[0].kind, "stream")
        XCTAssertFalse(attachments[0].isLink)
        XCTAssertNil(attachments[1].kind)
        XCTAssertFalse(attachments[1].isLink)
        XCTAssertFalse(attachments[2].isLink, "a link without a url is not openable")
    }

    /// A file that the asker replaced names the artifacts that stood in its place
    /// before. An element that can't be read costs only itself.
    func testReplacedFileNamesItsEarlierArtifacts() throws {
        let data = try JSONSerialization.data(withJSONObject: [
            "requestID": "ask-replaced", "question": "q", "askedAt": 1,
            "attachments": [
                ["artifactId": "art_3", "title": "design.md", "mime": "text/markdown", "kind": "file",
                 "earlier": [["artifactId": "art_1", "sha256": "aa", "byteCount": 10, "attachedAtMs": 1], 7,
                             ["artifactId": "art_2", "sha256": "bb", "byteCount": 10, "attachedAtMs": 1]]],
                ["artifactId": "art_4", "title": "b", "mime": "text/plain"],
                ["artifactId": "art_5", "title": "c", "mime": "text/plain", "earlier": "none"],
            ],
        ])
        let attachments = try XCTUnwrap(try JSONDecoder().decode(AskRequest.self, from: data).attachments)
        XCTAssertEqual(attachments.map(\.earlierArtifactIDs), [["art_1", "art_2"], [], []])
        XCTAssertEqual(try JSONDecoder().decode([AskAttachment].self, from: JSONEncoder().encode(attachments)), attachments)
    }

    func testAnAskThatWasOpenedAgainSaysHowItHadEnded() throws {
        func ask(_ members: [String: Any]) throws -> AskRequest {
            let fields: [String: Any] = ["requestID": "ask_1", "question": "Which name?", "askedAt": 1].merging(members) { $1 }
            return try JSONDecoder().decode(AskRequest.self, from: JSONSerialization.data(withJSONObject: fields))
        }
        let reopened = try ask(["revision": 2, "previous": ["answer": "Settings", "at_ms": 20_000, "note": "Wrong option.", "outcome": "answered",
                                                               "reopened_at_ms": 30_000, "reopened_by": "person"]])
        XCTAssertTrue(reopened.isPending)
        XCTAssertEqual(reopened.previous?.answer, "Settings")
        XCTAssertEqual(reopened.previous?.reopenedAtMs, 30_000)
        XCTAssertEqual(reopened.previous?.reopenedBy, "person")
        XCTAssertEqual(try JSONDecoder().decode(AskRequest.self, from: JSONEncoder().encode(reopened)).previous, reopened.previous)
        let form = try ask(["previous": ["answers": ["label": ["source": "person", "value": "Settings"]], "at_ms": 20_000, "outcome": "answered"]])
        XCTAssertEqual(form.previous?.answers?.keys.sorted(), ["label"])

        XCTAssertEqual(try ask(["answeredAt": 5, "reopenable": true]).reopenable, true)
        XCTAssertEqual(try ask(["answeredAt": 5, "reopen_blocked": "hire"]).reopenBlocked, "hire")
        // A shape that this version can't read leaves the ask as it is.
        let unread = try ask(["previous": "answered", "reopenable": "yes", "reopen_blocked": 3])
        XCTAssertTrue(unread.isPending && unread.previous == nil && unread.reopenable == nil && unread.reopenBlocked == nil)
    }

    /// A list of asks says from this alone that a Fonso answered the person's notes. One that can't be read costs only itself, never the ask.
    func testReviewsOfItsDocumentsAreRead() throws {
        func ask(_ reviews: Any?) throws -> AskRequest {
            var fields: [String: Any] = ["requestID": "ask-reviewed", "question": "q", "askedAt": 1]
            fields["reviews"] = reviews
            return try JSONDecoder().decode(AskRequest.self, from: JSONSerialization.data(withJSONObject: fields))
        }
        let read = try ask([
            ["id": "rv_1", "artifact": "art_1", "askRevision": 1, "openNotes": 2, "agentReplies": 4, "lastAgentReplyAtMs": 50],
            ["artifact": "art_2"], 7, ["id": "rv_2", "openNotes": 1, "agentReplies": 0],
        ])
        XCTAssertEqual(read.reviews, [
            .init(id: "rv_1", artifact: "art_1", openNotes: 2, agentReplies: 4, lastAgentReplyAtMs: 50),
            .init(id: "rv_2", openNotes: 1, agentReplies: 0),
        ])
        XCTAssertEqual(try JSONDecoder().decode(AskRequest.self, from: JSONEncoder().encode(read)).reviews, read.reviews)
        XCTAssertNil(try ask(nil).reviews)
        XCTAssertNil(try ask("none").reviews)
    }

    /// The new fields survive an encode/decode round trip, so a client that caches
    /// asks does not lose a link's URL.
    func testLinkPointerRoundTrips() throws {
        let original = AskAttachment(artifactID: "art_9", title: "284", mime: "text/uri-list",
                                     kind: AskAttachment.linkKind, url: "https://example.com/pr/284")
        let decoded = try JSONDecoder().decode(AskAttachment.self, from: JSONEncoder().encode(original))
        XCTAssertEqual(decoded, original)
    }// `who` is an open string by producer contract. A speaker value no current
    /// client knows must decode, not throw — an enum here would take the whole
    /// ask down with the first new speaker kind.
    func testUnknownThreadSpeakerDecodesAsPlainString() throws {
        let ask = try decodeAsk([
            "requestID": "ask-open-speaker",
            "question": "q",
            "askedAt": 1,
            "thread": [["who": "supervisor_bot", "text": "escalated", "atMs": 2]],
        ])
        XCTAssertEqual(ask.thread?.first?.who, "supervisor_bot")
    }

    /// Absence semantics: the producer never emits the keys on evidence-less asks,
    /// and both properties must read nil (not empty arrays) so the UI can
    /// distinguish "no evidence" from "evidence with zero entries" if a producer
    /// ever emits [].
    func testAbsentEvidenceKeysDecodeNil() throws {
        let ask = try decodeAsk([
            "requestID": "ask-bare", "question": "q", "askedAt": 1,
        ])
        XCTAssertNil(ask.attachments)
        XCTAssertNil(ask.thread)
    }

    /// `answerPhotos` decodes both values, and its absence stays distinguishable.
    func testAnswerPhotosFlagDecodesTrueFalseAndAbsent() throws {
        func decode(_ extra: String) throws -> AskRequest {
            let json = #"{"requestID":"a","question":"q","askedAt":1"# + extra + "}"
            return try JSONDecoder().decode(AskRequest.self, from: Data(json.utf8))
        }
        XCTAssertEqual(try decode(#","answerPhotos":true"#).answerPhotos, true)
        XCTAssertEqual(try decode(#","answerPhotos":false"#).answerPhotos, false)
        XCTAssertNil(try decode("").answerPhotos)
    }

    /// The producer's own sample of an ask with clarification and answer photos
    /// (Fixtures/ask-attachments-v1). Both pointer sets must decode in sent order,
    /// and the copy must still match the producer's digest.
    func testAskReadBothDecodesAnswerAndClarificationPhotos() throws {
        let directory = try XCTUnwrap(Bundle.module.resourceURL)
            .appendingPathComponent("ask-attachments-v1", isDirectory: true)
        let data = try Data(contentsOf: directory.appendingPathComponent("ask-read-both.json"))
        let sums = try String(contentsOf: directory.appendingPathComponent("SHA256SUMS"), encoding: .utf8)
        let digest = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
        XCTAssertEqual(sums.split(separator: " ").first.map(String.init), digest, "sample differs from the producer's copy")

        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let reply = try XCTUnwrap(object["reply"] as? [String: Any])
        let result = try XCTUnwrap(reply["result"])
        let ask = try JSONDecoder().decode(
            AskRequest.self, from: JSONSerialization.data(withJSONObject: result))

        XCTAssertEqual(ask.answer, "Here are the photos.")
        XCTAssertEqual(ask.answerArtifactIds, ["<artifact-2>", "<artifact-3>"])
        let answerPhotos = try XCTUnwrap(ask.answerAttachments)
        XCTAssertEqual(answerPhotos.map(\.artifactID), ["<artifact-2>", "<artifact-3>"])
        XCTAssertEqual(answerPhotos.map(\.mime), ["image/png", "image/jpeg"])
        XCTAssertEqual(answerPhotos.map(\.title), ["first.png", "second.jpg"])
        XCTAssertEqual(answerPhotos.map(\.byteCount), [16, 14])
        XCTAssertEqual(answerPhotos.map(\.kind), [AskAttachment.fileKind, AskAttachment.fileKind])
        XCTAssertEqual(answerPhotos.map(\.sealed), [true, true])

        let entry = try XCTUnwrap(ask.thread?.first)
        XCTAssertEqual(entry.who, "user")
        XCTAssertEqual(entry.artifactIds, ["<artifact-1>"])
        let clarificationPhoto = try XCTUnwrap(entry.attachments?.first)
        XCTAssertEqual(clarificationPhoto.artifactID, "<artifact-1>")
        XCTAssertEqual(clarificationPhoto.mime, "image/webp")
        XCTAssertEqual(clarificationPhoto.byteCount, 24)
        XCTAssertNil(entry.attachmentIndexes)

        // This sample predates the `answerPhotos` flag, so it reads as unknown.
        XCTAssertNil(ask.answerPhotos)

        // The ask-wide list still carries every pointer, clarification first.
        XCTAssertEqual(ask.attachments?.map(\.artifactID), ["<artifact-1>", "<artifact-2>", "<artifact-3>"])
    }

    /// The producer's own samples for clarification delivery
    /// (Fixtures/ask-thread-delivered-v1). A person entry confirmed in the
    /// asking Fonso's chat carries `deliveredMs`; every other entry reads
    /// nil, and the copies must still match the producer's digests.
    func testAskThreadDeliveredSamplesDecodeDeliveredMs() throws {
        let directory = try XCTUnwrap(Bundle.module.resourceURL)
            .appendingPathComponent("ask-thread-delivered-v1", isDirectory: true)
        let sums = try String(contentsOf: directory.appendingPathComponent("SHA256SUMS"), encoding: .utf8)
        var digests: [String: String] = [:]
        for line in sums.split(separator: "\n") {
            let fields = line.split(separator: " ", omittingEmptySubsequences: true)
            guard fields.count == 2 else { continue }
            digests[String(fields[1])] = String(fields[0])
        }

        // Entry count and delivered entry indexes per file, checked against both
        // the get reply and every watch change row in that file.
        let expected: [String: (count: Int, delivered: Set<Int>)] = [
            "mixed-thread-not-landed.json": (3, []),
            "watch-change-landed.json": (3, [2]),
            "unconfirmed.json": (4, [2]),
        ]
        XCTAssertEqual(Set(digests.keys), Set(expected.keys), "SHA256SUMS must list exactly the vendored samples")

        for (file, expectation) in expected {
            let data = try Data(contentsOf: directory.appendingPathComponent(file))
            let digest = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
            XCTAssertEqual(digest, digests[file], "\(file) differs from the producer's copy")

            let object = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
            let decoder = JSONDecoder()
            var records: [(label: String, record: [String: Any])] = []
            records.append(("get", try XCTUnwrap(object["get"] as? [String: Any])))
            let watch = try XCTUnwrap(object["watch_pending_for_user"] as? [String: Any])
            let changed = try XCTUnwrap(watch["changed"] as? [[String: Any]])
            for (index, change) in changed.enumerated() {
                records.append(("watch changed[\(index)]", try XCTUnwrap(change["row"] as? [String: Any])))
            }

            for (label, raw) in records {
                let ask = try decoder.decode(AskRequest.self, from: JSONSerialization.data(withJSONObject: raw))
                let thread = try XCTUnwrap(ask.thread, "\(file) \(label) has no thread")
                XCTAssertEqual(thread.count, expectation.count, "\(file) \(label) entry count")
                for (index, entry) in thread.enumerated() {
                    if expectation.delivered.contains(index) {
                        XCTAssertEqual(entry.deliveredMs, 1_700_000_000_000, "\(file) \(label) entry \(index)")
                    } else {
                        XCTAssertNil(entry.deliveredMs, "\(file) \(label) entry \(index)")
                    }
                }

                // Re-encoding keeps the key omitted where it was absent, and
                // keeps the value where it was present.
                let reencoded = try XCTUnwrap(
                    JSONSerialization.jsonObject(with: JSONEncoder().encode(ask)) as? [String: Any])
                let rethread = try XCTUnwrap(reencoded["thread"] as? [[String: Any]])
                XCTAssertEqual(rethread.count, expectation.count)
                for (index, entry) in rethread.enumerated() {
                    if expectation.delivered.contains(index) {
                        XCTAssertEqual(
                            (entry["deliveredMs"] as? NSNumber)?.int64Value,
                            1_700_000_000_000,
                            "\(file) \(label) re-encoded entry \(index)")
                    } else {
                        XCTAssertFalse(
                            entry.keys.contains("deliveredMs"),
                            "\(file) \(label) re-encoded entry \(index) must omit deliveredMs")
                    }
                }
            }
        }

        // A constructed entry without delivery encodes with no such key, so an
        // older producer or consumer never sees an explicit null.
        let undelivered = AskThreadEntry(who: "user", text: "Waiting.", atMs: 1_700_000_000_000)
        XCTAssertNil(undelivered.deliveredMs)
        let undeliveredJSON = try XCTUnwrap(
            JSONSerialization.jsonObject(with: JSONEncoder().encode(undelivered)) as? [String: Any])
        XCTAssertNil(undeliveredJSON["deliveredMs"])

        let delivered = AskThreadEntry(
            who: "user", text: "Sent.", atMs: 1_700_000_000_000, deliveredMs: 1_700_000_000_001)
        XCTAssertEqual(
            try JSONDecoder().decode(AskThreadEntry.self, from: JSONEncoder().encode(delivered)),
            delivered)
    }
}
