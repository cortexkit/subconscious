import CryptoKit
import Foundation

/// The account service's part in adding a computer with one scan. The new computer shows a code; this device takes its request up, the two
/// exchange five messages through the service, and this device approves.
///
/// The messages and the statements are `cortexkit-add-computer`'s and stay opaque here. Nothing in this file sends anything: each call
/// says what to send with the device's token and reads the answer.
public struct DeviceAddCall<Value: Sendable>: Sendable {
    public let method: String
    public let path: String
    public let body: Data?
    let read: @Sendable (Data) throws -> Value

    init(_ path: String, method: String = "POST", body: Data? = nil, read: @escaping @Sendable (Data) throws -> Value) {
        self.method = method
        self.path = path
        self.body = body
        self.read = read
    }

    /// Throws if the answer says nothing for certain: the call may have counted, and the same bytes can be sent again.
    public func decodeReply(_ body: Data, statusCode: Int) throws -> DeviceAddReply<Value> {
        switch statusCode {
        case 200, 204: .success(try read(body))
        case 400..<500, 503: .refused(try DeviceAddRefusal(json: body, statusCode: statusCode))
        default: throw DeviceApprovalError(code: .invalidField, field: "status")
        }
    }
}

public enum DeviceAddReply<Value: Sendable>: Sendable {
    case success(Value)
    case refused(DeviceAddRefusal)
}

/// The service did nothing. Its codes can grow, so one that the app doesn't know is a refusal all the same.
public struct DeviceAddRefusal: Error, Equatable, Sendable {
    public let code: String
    public let statusCode: Int
    public let retryAfterSeconds: UInt64?

    init(json: Data, statusCode: Int) throws {
        let object = try ApprovalJSONObject(json: json)
        code = try object.string("error")
        try approvalRequire(DeviceApprovalGrammar.matches(code, "[a-z0-9_]{1,64}"), "error")
        self.statusCode = statusCode
        retryAfterSeconds = object.values["retry_after_s"] == nil ? nil : try object.integer("retry_after_s")
    }
}

/// The new computer as its own sealed message described it.
public struct DeviceAddComputer: Equatable, Sendable {
    public let deviceKeyHex: String
    public let ed25519Hex: String
    public let machineKeyHex: String
    public let name: String
    public let platform: String
    let fingerprint: DeviceApprovalFingerprint

    /// Refuses keys that nobody can sign or agree with, and one key for two purposes.
    public init(deviceKeyHex: String, ed25519Hex: String, machineKeyHex: String, name: String, platform: String) throws {
        fingerprint = try DeviceApprovalFingerprint(roster: .pair, ed25519Hex: ed25519Hex, x25519Hex: deviceKeyHex, machineEd25519Hex: machineKeyHex)
        try approvalRequire((1...64).contains(name.utf8.count) && !name.contains("|"), "name")
        try approvalRequire(!name.unicodeScalars.contains { $0.properties.generalCategory == .control }, "name")
        try approvalRequire(["macos", "windows", "linux"].contains(platform), "platform")
        (self.deviceKeyHex, self.ed25519Hex, self.machineKeyHex, self.name, self.platform) = (deviceKeyHex, ed25519Hex, machineKeyHex, name, platform)
    }

    static func metadataHash(name: String, platform: String) throws -> String {
        let text = try RdvCanonicalJSON.canonicalString(.object(RdvJSONObject(["name": .string(name), "platform": .string(platform)])))
        return approvalHex(SHA256.hash(data: Data(text.utf8)))
    }
}

/// Where the service sees the new computer.
public enum DeviceAddNetwork: Equatable, Sendable {
    /// At the same public address as this device. Two strangers can share one, in a café for example.
    case same
    /// Anything else, an answer that this version doesn't know included. The place is guessed from the address.
    case other(city: String?, country: String?)

    init(_ object: ApprovalJSONObject) throws {
        guard object.values["kind"] as? String == "same" else {
            self = .other(city: object.values["city"] as? String, country: object.values["country"] as? String)
            return
        }
        self = .same
    }
}

/// What this device says about the network when it approves.
public enum DeviceAddNearness: String, Sendable {
    case same
    /// This device has reached the computer on the local network by itself, and both have proved there that they hold the key which their exchange with the code has made.
    case sameProved = "same_proved"
    /// The other computers let it in after ten minutes.
    case other

    public var waitMS: UInt64 { self == .other ? 600_000 : 0 }
}

public struct DeviceAddTaken: Equatable, Sendable {
    public let requestID: DeviceApprovalValue
    public let firstMessage: Data
    public let expiresAtMS: DeviceApprovalValue
}

public struct DeviceAddProgress: Equatable, Sendable {
    public struct Message: Equatable, Sendable {
        public let number: UInt64
        public let body: Data
    }

    /// `taken`, `declined`, `approved` or `ended`. A request that has run out is refused with `add_not_found`.
    public let state: String
    public let expiresAtMS: DeviceApprovalValue
    public let messages: [Message]
    /// There from the new computer's first own message on. Without it, count the computer as in another network.
    public let network: DeviceAddNetwork?
}

/// A computer that somebody has added, as every device of the account can read it for seven days.
public struct DeviceAddView: Equatable, Sendable {
    public let requestID: DeviceApprovalValue
    public let account: DeviceApprovalValue
    public let deviceID: DeviceApprovalValue
    public let name: String
    public let platform: String
    public let network: String
    /// `waiting` until `worksAtMS`, then `ready` until it has `joined`. `cancelled` and `expired` end it. More can come.
    public let state: String
    public let approvedAtMS: DeviceApprovalValue
    public let worksAtMS: DeviceApprovalValue
    public let approverDeviceID: DeviceApprovalValue
    public let approverName: String

    init(_ object: ApprovalJSONObject) throws {
        requestID = try object.ulid("request_id")
        account = try object.ulid("account")
        deviceID = try DeviceApprovalGrammar.hex32(object.string("device_id"), field: "device_id")
        name = try object.string("name")
        platform = try object.string("platform")
        network = try object.string("network")
        state = try object.string("state")
        approvedAtMS = try object.decimal("approved_at_ms")
        worksAtMS = try object.decimal("works_at_ms")
        let approver = try object.object("approved_by")
        approverDeviceID = try DeviceApprovalGrammar.hex32(approver.string("device_id"), field: "approved_by.device_id")
        approverName = try approver.string("name")
    }
}

/// What the service asks this device to sign, checked against what the person was shown.
public struct DeviceAddChallenge: Sendable {
    public enum Action: String, Sendable { case approve, cancel }
    public let action: Action
    public let requestID: DeviceApprovalValue
    public let transcript: DeviceApprovalTranscript
    /// The device and its key that the service expects to sign. An app compares both with its own before it asks the person.
    public let signerDeviceID: DeviceApprovalValue
    public let signerKeyID: DeviceApprovalValue
    let challengeID: DeviceApprovalValue

    fileprivate struct Shown: Sendable {
        let action: Action
        let requestID: String
        let account: String
        let name: String
        let platform: String
        /// Nil when an approval is taken back: another device may have given it, and that one alone knows the rest.
        var approval: (network: DeviceAddNearness, firstMessageHash: String, fingerprint: String)?
    }

    fileprivate init(json: Data, shown: Shown) throws {
        let object = try ApprovalJSONObject(json: json)
        action = shown.action
        for (field, value) in [("action", shown.action.rawValue), ("request_id", shown.requestID), ("account", shown.account),
                               ("name", shown.name), ("platform", shown.platform)] {
            try approvalRequire(object.string(field).utf8.elementsEqual(value.utf8), field)
        }
        requestID = try object.ulid("request_id")
        challengeID = try object.ulid("challenge_id")
        let network = try object.string("network"), wait = try object.decimal("wait_ms").rawValue
        guard let nearness = DeviceAddNearness(rawValue: network) else { throw DeviceApprovalError(code: .invalidField, field: "network") }
        try approvalRequire(wait == String(nearness.waitMS), "wait_ms")
        let firstMessage = try DeviceApprovalGrammar.hex32(object.string("m0_sha256"), field: "m0_sha256").rawValue
        let fingerprint = try DeviceApprovalGrammar.hex32(object.string("target_approval_fingerprint"), field: "target_approval_fingerprint").rawValue
        if let approval = shown.approval {
            try approvalRequire(nearness == approval.network, "network")
            try approvalRequire(firstMessage == approval.firstMessageHash, "m0_sha256")
            try approvalRequire(fingerprint == approval.fingerprint, "target_approval_fingerprint", .fingerprintMismatch)
        }
        // A phone has a key of its own for approvals, and `-` stands for a computer's.
        signerKeyID = try object.ulid("actor_key_id")
        signerDeviceID = try DeviceApprovalGrammar.hex32(object.string("approver_device_id"), field: "approver_device_id")
        let tag = action == .approve ? "ck-phone-device-add-v1" : "ck-phone-device-add-cancel-v1"
        let fields: [String] = try [
            tag, "account.cortexkit.io", shown.account, object.decimal("lifecycle_generation").rawValue, requestID.rawValue, firstMessage,
            fingerprint, DeviceAddComputer.metadataHash(name: shown.name, platform: shown.platform), network, wait,
            signerDeviceID.rawValue, object.decimal("approver_generation", positive: true).rawValue, signerKeyID.rawValue, challengeID.rawValue,
            DeviceApprovalGrammar.nonce(object.string("nonce")).rawValue, object.decimal("expires_at_ms").rawValue,
        ]
        let built = fields.joined(separator: "|")
        try approvalRequire(built.utf8.elementsEqual(object.string("transcript").utf8), "transcript", .transcriptMismatch)
        transcript = DeviceApprovalTranscript(built)
    }
}

public enum DeviceAdds {
    /// The four digits come from the code. A code that the person got wrong costs nothing here, but only 20 tries an hour are allowed.
    public static func take(finder: String) throws -> DeviceAddCall<DeviceAddTaken> {
        try approvalRequire(DeviceApprovalGrammar.matches(finder, "[0-9]{4}"), "find")
        return DeviceAddCall(path("take"), body: approvalRequestBody([("find", finder)])) { json in
            let object = try ApprovalJSONObject(json: json)
            return DeviceAddTaken(requestID: try object.ulid("request_id"), firstMessage: try bytes(object, "m0"),
                                  expiresAtMS: try object.decimal("expires_at_ms"))
        }
    }

    /// Sending the same bytes again is the same message; other bytes are refused.
    public static func send(_ message: Data, number: UInt64, request: DeviceApprovalValue) -> DeviceAddCall<Void> {
        let body = Data(#"{"n":\#(number),"body":"\#(FedAppAttestCodec.base64URLEncode(message))"}"#.utf8)
        return DeviceAddCall(path(request, "/messages"), body: body) { _ in }
    }

    /// Answers at once if there's a later message of the other side, otherwise when something changes or after `waitSeconds`, 25 at most.
    public static func read(request: DeviceApprovalValue, after number: UInt64, waitSeconds: Int) -> DeviceAddCall<DeviceAddProgress> {
        DeviceAddCall(path(request, "?after=\(number)&wait_s=\(min(max(waitSeconds, 0), 25))"), method: "GET") { json in
            let object = try ApprovalJSONObject(json: json)
            try approvalRequire(object.ulid("request_id") == request, "request_id")
            guard let messages = object.values["messages"] as? [[String: Any]] else {
                throw DeviceApprovalError(code: .invalidField, field: "messages")
            }
            return DeviceAddProgress(state: try object.string("state"), expiresAtMS: try object.decimal("expires_at_ms"), messages: try messages.map {
                let message = ApprovalJSONObject(values: $0)
                return .init(number: try message.integer("n"), body: try bytes(message, "body"))
            }, network: object.values["network"] == nil ? nil : try DeviceAddNetwork(object.object("network")))
        }
    }

    /// The person said no, or this device gives up. The new computer can show another code at once.
    public static func decline(request: DeviceApprovalValue) -> DeviceAddCall<Void> {
        DeviceAddCall(path(request, "/decline")) { _ in }
    }

    /// Asks for what is to be signed. The refusals say what the person has to know before the question.
    public static func challenge(approving computer: DeviceAddComputer, network: DeviceAddNearness, taken: DeviceAddTaken,
                                 account: String) throws -> DeviceAddCall<DeviceAddChallenge> {
        let members: [String: RdvJSONValue] = [
            "action": .string("approve"), "x25519_pubkey_hex": .string(computer.deviceKeyHex), "ed25519_pubkey_hex": .string(computer.ed25519Hex),
            "machine_ed25519_pubkey_hex": .string(computer.machineKeyHex), "name": .string(computer.name), "platform": .string(computer.platform),
            "network": .string(network.rawValue),
        ]
        let body = Data(try RdvCanonicalJSON.canonicalString(.object(RdvJSONObject(members))).utf8)
        let shown = DeviceAddChallenge.Shown(
            action: .approve, requestID: taken.requestID.rawValue, account: account, name: computer.name, platform: computer.platform,
            approval: (network, approvalHex(SHA256.hash(data: taken.firstMessage)), computer.fingerprint.hex))
        return DeviceAddCall(path(taken.requestID, "/challenge"), body: body) { try DeviceAddChallenge(json: $0, shown: shown) }
    }

    /// Takes an approval back while the computer hasn't joined. Every active device of the account can do that.
    public static func challenge(cancelling view: DeviceAddView) -> DeviceAddCall<DeviceAddChallenge> {
        let shown = DeviceAddChallenge.Shown(action: .cancel, requestID: view.requestID.rawValue, account: view.account.rawValue,
                                             name: view.name, platform: view.platform)
        return DeviceAddCall(path(view.requestID, "/challenge"), body: approvalRequestBody([("action", "cancel")])) {
            try DeviceAddChallenge(json: $0, shown: shown)
        }
    }

    /// Signs with the phone's approval key under the person's check. When no answer comes, send the returned call again, unchanged.
    public static func sign(_ challenge: DeviceAddChallenge, keyData: Data, check: DeviceApprovalCheck) throws -> DeviceAddCall<DeviceAddView> {
        try decision(challenge, signature: DeviceApprovalActionSigner.sign(challenge.transcript, keyData: keyData, check: check))
    }

    package static func decision(_ challenge: DeviceAddChallenge, signature: String) throws -> DeviceAddCall<DeviceAddView> {
        try approvalRequire(DeviceApprovalGrammar.matches(signature, "[0-9a-f]{128}"), "signature", .invalidSignature)
        let body = approvalRequestBody([("challenge_id", challenge.challengeID.rawValue), ("signature", signature)])
        return decision(challenge.action, request: challenge.requestID, body: body)
    }

    /// An approval that was signed before the app ended, from the `body` that ``sign(_:keyData:check:)`` gave. The service takes the same bytes
    /// again, also after the request itself has run out.
    public static func approval(request: DeviceApprovalValue, body: Data) -> DeviceAddCall<DeviceAddView> {
        decision(.approve, request: request, body: body)
    }

    /// The id of a request as the app has stored it.
    public static func request(_ id: String) throws -> DeviceApprovalValue { try DeviceApprovalGrammar.ulid(id, field: "request_id") }

    private static func decision(_ action: DeviceAddChallenge.Action, request: DeviceApprovalValue, body: Data) -> DeviceAddCall<DeviceAddView> {
        DeviceAddCall(path(request, "/" + action.rawValue), body: body) { json in
            let view = try DeviceAddView(ApprovalJSONObject(json: json).object("add"))
            try approvalRequire(view.requestID == request, "request_id")
            return view
        }
    }

    /// Leaves the signed statements for the account's other computers, those that are away included. Once for a request.
    public static func leave(statements: Data, request: DeviceApprovalValue) -> DeviceAddCall<Void> {
        DeviceAddCall(path(request, "/statement"), body: approvalRequestBody([("statement", FedAppAttestCodec.base64URLEncode(statements))])) { _ in }
    }

    /// Newest first. An entry that this version can't read is left out, so that it doesn't hide the others.
    public static func list() -> DeviceAddCall<[DeviceAddView]> {
        DeviceAddCall("/v1/device/adds", method: "GET") { json in
            guard let adds = try ApprovalJSONObject(json: json).values["adds"] as? [[String: Any]] else {
                throw DeviceApprovalError(code: .invalidField, field: "adds")
            }
            return adds.compactMap { try? DeviceAddView(ApprovalJSONObject(values: $0)) }
        }
    }

    private static func path(_ rest: String) -> String { "/v1/device/adds/" + rest }
    private static func path(_ request: DeviceApprovalValue, _ rest: String) -> String { path(request.rawValue + rest) }

    private static func bytes(_ object: ApprovalJSONObject, _ field: String) throws -> Data {
        let text = try object.string(field)
        try approvalRequire(DeviceApprovalGrammar.matches(text, "[A-Za-z0-9_-]+"), field)
        let padding = String(repeating: "=", count: (4 - text.utf8.count % 4) % 4)
        let base64 = text.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/") + padding
        guard let bytes = Data(base64Encoded: base64), FedAppAttestCodec.base64URLEncode(bytes) == text else {
            throw DeviceApprovalError(code: .invalidField, field: field)
        }
        return bytes
    }
}
