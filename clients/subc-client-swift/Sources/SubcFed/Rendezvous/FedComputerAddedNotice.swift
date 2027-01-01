import Foundation

/// A verified notice that somebody has added a computer to the account, or that the adding was taken back (`add.state` is `cancelled`).
///
/// Every other device of the account gets it when the person approves, not only when the computer joins. For a computer from another network
/// there are ten minutes in which it can still be taken back. The view is as it was at that moment; read ``DeviceAdds/list()`` for the
/// latest state.
public struct FedComputerAddedNotice: Sendable, Equatable {
    public static let capability = "computer-added-v1"

    public let noticeID: String
    public let serverSeq: String
    public let add: DeviceAddView

    static func isNoticeType(_ type: String) -> Bool { type == "computer_added" }

    init(_ payload: RdvJSONObject) throws {
        var fields = RdvFieldDecoder(payload)
        try approvalRequire(Self.isNoticeType(fields.string("type")), "type")
        noticeID = try DeviceApprovalGrammar.ulid(fields.string("notice_id"), field: "notice_id").rawValue
        serverSeq = try fields.sequenceString("server_seq")
        add = try DeviceAddView(ApprovalJSONObject(json: RdvCanonicalJSON.canonicalize(.object(fields.object("add")))))
        try fields.finish()
    }

    func encodeReceipt(seq: String) throws -> String {
        _ = try RdvSessionSequence.parse(seq, field: "seq")
        return try RdvCanonicalJSON.canonicalString(.object(RdvJSONObject([
            "type": .string("computer_added_ack"), "seq": .string(seq), "notice_id": .string(noticeID),
        ])))
    }
}
