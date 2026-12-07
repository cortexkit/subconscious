import Foundation

/// Shared account refusals from the push service. A pending deletion refuses
/// enrollment or pairing for that attempt only; it does not sign out a device.
public enum FedPushServiceRefusal: String, Error, Sendable {
    case accountDeleted = "account_deleted"
    case accountDeletionPending = "account_deletion_pending"
    case devicePending = "device_pending"

    /// Classify a push-service HTTP reply before the app has an enrolled client.
    /// Once enrolled, use `FedRendezvousClient.handlePushServiceReply` instead.
    public static func classify(statusCode: Int, body: Data) -> Self? {
        guard statusCode == 403 || statusCode == 409,
              let object = try? RdvJSONValue.parseObject(body),
              let refusal = try? decode(object, statusCode: statusCode) else { return nil }
        return refusal
    }

    private static func decode(_ object: RdvJSONObject, statusCode: Int) throws -> Self? {
        var fields = RdvFieldDecoder(object)
        let code = try fields.string("error")
        try fields.finish()
        switch (statusCode, Self(rawValue: code)) {
        case (403, .accountDeleted): return .accountDeleted
        case (409, .accountDeletionPending): return .accountDeletionPending
        case (403, .devicePending): return .devicePending
        default: return nil
        }
    }

    static func isAccountDeleted(_ error: Error) -> Bool {
        (error as? Self) == .accountDeleted || (error as? FedWebSocketError) == .close(.accountDeleted)
            || (error as? FedFailure) == .accountDeleted || (error as? FedCarrierError) == .relayClosed(.accountDeleted)
    }
}

/// The service's account deletion view. All members are required, including
/// explicit nulls for `automatic_hold` and `cancel_reason` when not applicable.
public struct FedAccountDeletionView: Sendable, Equatable {
    public enum State: String, Sendable { case pending, cancelled, erasing, erased }
    public enum Hold: String, Sendable {
        case coverageIncomplete = "coverage_incomplete"
        case securityEmailUnavailable = "security_email_unavailable"
    }
    public enum SignInMethod: String, Sendable { case github, google, apple, email, passkey }
    public enum CancelReason: String, Sendable {
        case requested
        case orgAdminRequired = "org_admin_required"
    }

    public let deletionID: String
    public let account: String
    public let state: State
    public let stateVersion: String
    public let createdAtMS: String
    public let executeAfterMS: String
    public let automaticHold: Hold?
    public let requestedMethod: SignInMethod
    public let cancelReason: CancelReason?

    public init(json: Data) throws {
        try self.init(RdvJSONValue.parseObject(json))
    }

    init(_ object: RdvJSONObject) throws {
        var fields = RdvFieldDecoder(object)
        deletionID = try DeviceApprovalGrammar.ulid(fields.string("deletion_id"), field: "deletion_id").rawValue
        account = try DeviceApprovalGrammar.ulid(fields.string("account"), field: "account").rawValue
        state = try fields.rawRepresentable("state")
        stateVersion = try DeviceApprovalGrammar.decimal(fields.string("state_version"), field: "state_version", positive: true).rawValue
        createdAtMS = try DeviceApprovalGrammar.decimal(fields.string("created_at_ms"), field: "created_at_ms").rawValue
        executeAfterMS = try DeviceApprovalGrammar.decimal(fields.string("execute_after_ms"), field: "execute_after_ms").rawValue
        automaticHold = try Self.nullableEnum(&fields, "automatic_hold")
        requestedMethod = try fields.rawRepresentable("requested_method")
        cancelReason = try Self.nullableEnum(&fields, "cancel_reason")
        try approvalRequire((state == .cancelled) == (cancelReason != nil), "cancel_reason")
        try fields.finish()
    }

    private static func nullableEnum<T: RawRepresentable>(_ fields: inout RdvFieldDecoder, _ key: String) throws -> T?
    where T.RawValue == String {
        switch try fields.value(key) {
        case .null: return nil
        case .string(let value):
            if let result = T(rawValue: value) { return result }
            fallthrough
        default: throw DeviceApprovalError(code: .invalidField, field: key)
        }
    }
}

/// Device-pass request descriptions; the app supplies the Bearer credential and
/// HTTP transport, as for the other device approval requests.
public enum FedAccountDeletionRequest: Sendable {
    case read, cancel

    public var method: String { self == .read ? "GET" : "POST" }
    public var path: String { self == .read ? "/v1/device/deletion" : "/v1/device/deletion/cancel" }
    public var body: Data? { self == .read ? nil : Data("{}".utf8) }

    public func decodeReply(_ json: Data, statusCode: Int) throws -> FedAccountDeletionView? {
        if let refusal = FedPushServiceRefusal.classify(statusCode: statusCode, body: json) { throw refusal }
        let object = try ApprovalJSONObject(json: json)
        guard statusCode == 200 else {
            let retryAfterSeconds = object.values["retry_after_s"] != nil ? try object.integer("retry_after_s") : nil
            throw FedAccountDeletionHTTPError(statusCode: statusCode, code: try object.string("error"),
                                              retryAfterSeconds: retryAfterSeconds)
        }
        // The reply wrapper can grow without changing the closed deletion view.
        if object.values["deletion"] is NSNull { return nil }
        guard let value = object.values["deletion"] as? [String: Any] else {
            throw DeviceApprovalError(code: .invalidField, field: "deletion")
        }
        let view = try FedAccountDeletionView(json: JSONSerialization.data(withJSONObject: value))
        try approvalRequire(view.state == .pending || view.state == .cancelled, "deletion.state")
        return view
    }
}

public struct FedAccountDeletionHTTPError: Error, Sendable, Equatable {
    public let statusCode: Int
    public let code: String
    public let retryAfterSeconds: UInt64?
}

/// A verified account deletion notice, not an instruction to erase local data.
/// Read the current view before showing the app's card; the pending frame only
/// carries the view as it was when the deletion was requested.
public struct FedAccountDeletionNotice: Sendable, Equatable {
    public static let capability = "account-deletion-v1"

    public enum Item: Sendable, Equatable {
        case pending(FedAccountDeletionView)
        case cancelled
    }

    public let noticeID: String
    public let serverSeq: String
    public let deletionID: String
    public let stateVersion: String
    public let item: Item

    static func isNoticeType(_ type: String) -> Bool {
        type == "account_deletion_pending" || type == "account_deletion_resolved"
    }

    init(_ payload: RdvJSONObject) throws {
        var fields = RdvFieldDecoder(payload)
        let type = try fields.string("type")
        noticeID = try DeviceApprovalGrammar.ulid(fields.string("notice_id"), field: "notice_id").rawValue
        serverSeq = try fields.sequenceString("server_seq")
        switch type {
        case "account_deletion_pending":
            let view = try FedAccountDeletionView(fields.object("deletion"))
            try approvalRequire(view.state == .pending, "deletion.state")
            deletionID = view.deletionID
            stateVersion = view.stateVersion
            item = .pending(view)
        case "account_deletion_resolved":
            deletionID = try DeviceApprovalGrammar.ulid(fields.string("deletion_id"), field: "deletion_id").rawValue
            stateVersion = try DeviceApprovalGrammar.decimal(fields.string("state_version"), field: "state_version", positive: true).rawValue
            try approvalRequire(try fields.string("state") == "cancelled", "state")
            item = .cancelled
        default: throw DeviceApprovalError(code: .invalidField, field: "type")
        }
        try fields.finish()
    }

    func encodeReceipt(seq: String) throws -> String {
        _ = try RdvSessionSequence.parse(seq, field: "seq")
        return try RdvCanonicalJSON.canonicalString(.object(RdvJSONObject([
            "type": .string("account_deletion_ack"), "seq": .string(seq),
            "notice_id": .string(noticeID), "deletion_id": .string(deletionID),
            "state_version": .string(stateVersion),
        ])))
    }
}
