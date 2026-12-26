import Foundation

public typealias FedFrameHeader = FedJSONObject

public enum FedFrameType: String, Sendable, Equatable, CaseIterable {
    case hello
    case bye
    case pairingResult = "pairing_result"
    case keepalive
    case catalog
    case call
    case callFrame = "call_frame"
    case callCancel = "call_cancel"
    case effectStatus = "effect_status"
    case effectStatusResult = "effect_status_result"
}

public enum FedFrameError: Error, Equatable, Sendable, CustomStringConvertible {
    case incompleteFrame
    case multipleFrames
    case headerTooLarge(declared: UInt32, maximum: UInt32)
    case bodyTooLarge(declared: UInt32, maximum: UInt32)
    case catalogBodyTooLarge(declared: UInt32, maximum: UInt32)
    case bodylessFrame(type: String, declared: UInt32)
    case invalidHeader(FedJSONError)
    case missingType
    case invalidHeaderField(type: String, field: String)
    case unknownTypeBeforeNegotiation(String)
    case invalidCatalog(FedJSONError)
    case invalidCatalogShape
    case effectResultBodyNotAllowed

    public var description: String {
        switch self {
        case .incompleteFrame: return "incomplete fed frame"
        case .multipleFrames: return "more than one fed frame"
        case .headerTooLarge(let declared, let maximum):
            return "fed frame header length \(declared) exceeds \(maximum)"
        case .bodyTooLarge(let declared, let maximum):
            return "fed frame body length \(declared) exceeds \(maximum)"
        case .catalogBodyTooLarge(let declared, let maximum):
            return "fed catalog body length \(declared) exceeds \(maximum)"
        case .bodylessFrame(let type, let declared):
            return "bodyless fed frame \(type) declared \(declared) bytes"
        case .invalidHeader(let error): return "invalid fed frame header: \(error)"
        case .missingType: return "fed frame header has no string type"
        case .invalidHeaderField(let type, let field):
            return "invalid required field \(field) in fed frame \(type)"
        case .unknownTypeBeforeNegotiation(let type):
            return "unknown fed frame type before negotiation: \(type)"
        case .invalidCatalog(let error): return "invalid fed catalog JSON: \(error)"
        case .invalidCatalogShape: return "invalid fed catalog shape"
        case .effectResultBodyNotAllowed: return "effect_status_result cannot carry this body"
        }
    }
}

public struct FedFrame: Sendable, Equatable {
    public let header: FedJSONObject
    public let body: Data

    public init(header: FedJSONObject, body: Data = Data()) {
        self.header = header
        self.body = body
    }

    public init(type: String, fields: [String: FedJSONValue] = [:], body: Data = Data()) {
        var header = fields
        header["type"] = .string(type)
        self.init(header: FedJSONObject(header), body: body)
    }

    public var typeName: String? {
        guard case .string(let type) = header["type"] else { return nil }
        return type
    }

    public var knownType: FedFrameType? {
        guard let typeName else { return nil }
        return FedFrameType(rawValue: typeName)
    }

    /// The terminal kind of a `call_frame`, read from the wire's `k` field.
    ///
    /// This accessor exists so every reader shares one spelling. The wire writes
    /// `k` and nothing else; a reader that spelled it `kind` silently got its own
    /// fallback for EVERY terminal frame, which left mutations unsettleable while
    /// leaving pure queries unaffected — they only branch on the error case. Two
    /// call sites reading the same field under two names is what allowed that to
    /// survive, so the field is no longer addressed by literal outside this type.
    public var terminalKind: String? {
        guard case .string(let value) = header["k"] else { return nil }
        return value
    }

    /// Whether this `call_frame`'s kind SETTLES the call, mirroring fed-core's
    /// `CallFrameKind::is_terminal()`.
    ///
    /// The codec above allowlists all five spec kinds, including the three
    /// non-terminal ones (`push`, `stream_data`, `stream_end`). Before this
    /// existed, the consumer settled on ANY kind that was not `error` — so a
    /// spec-legal `stream_data` was validated here, passed up, and marked a live
    /// call complete, while every later frame of the stream found no pending
    /// effect and was discarded. A vocabulary implemented in the validator and
    /// not in the consumer, with the two disagreeing silently.
    ///
    /// `stream_end` IS terminal: it is how a stream finishes, so it settles the
    /// call exactly as `response` does.
    ///
    /// A missing or unknown kind is treated as terminal deliberately. This
    /// accessor must never keep a call pending on a frame it does not
    /// understand — an unsettleable call is worse than an early settle, and the
    /// codec already refuses an absent `k` before reaching here.
    public var isTerminalKind: Bool {
        switch terminalKind {
        case "push", "stream_data":
            return false
        default:
            return true
        }
    }

    /// The error code of a terminal `call_frame`, absent on success kinds.
    ///
    /// A `call_frame` error carries its code in the BODY (`{"code":..,"message":..}`),
    /// not the header. `bye` and `goodbye` frames put a `code` in the header, and
    /// reading that spelling here returned nil for every module error — which
    /// silently classified them as unsettleable rather than as refusals. The two
    /// frame families genuinely differ, so each is addressed by its own accessor
    /// and neither field is read by literal outside this type.
    public var terminalCode: String? {
        errorBodyField("code")
    }

    /// The human-readable reason from a terminal `call_frame` error body.
    ///
    /// The code says which refusal; the message says what to do about it. A caller
    /// showing this to a person wants the message.
    public var terminalMessage: String? {
        errorBodyField("message")
    }

    /// The module's JSON error context, preserving objects, arrays and scalars.
    /// Missing or null detail and unreadable error bodies have no context.
    public var terminalDetail: FedJSONValue? {
        guard let object = try? FedJSONObject(jsonData: body),
              let detail = object["detail"], detail != .null
        else {
            return nil
        }
        return detail
    }

    /// The host-warming hint from a terminal `call_frame` error body, applying
    /// the closed-set decoding rule documented on `FedHostRefusalHint`.
    ///
    /// Returns nil unless the body's code is exactly `fed_target_unavailable`
    /// and its `detail.host_refusal` is one of the known values. A malformed or
    /// unknown hint never fails the call; it is simply absent.
    public var terminalHostRefusal: FedHostRefusalHint? {
        guard terminalCode == "fed_target_unavailable",
              let object = errorBodyObject(),
              let detail = object["detail"] as? [String: Any],
              let refusalText = detail["host_refusal"] as? String,
              let refusal = FedHostRefusalHint.HostRefusal(rawValue: refusalText)
        else {
            return nil
        }
        var reason: FedHostRefusalHint.HostReason?
        if refusal == .moduleWarming, let reasonText = detail["host_reason"] as? String {
            reason = FedHostRefusalHint.HostReason(rawValue: reasonText)
        }
        return FedHostRefusalHint(hostRefusal: refusal, hostReason: reason)
    }

    /// The code of a `bye`/`goodbye` frame, which genuinely lives in the header.
    public var byeCode: String? {
        guard case .string(let value) = header["code"] else { return nil }
        return value
    }

    /// Why the computer ends the session with this frame; nil if it doesn't.
    /// A computer can say goodbye at any moment, also in the place of its hello
    /// or its catalog, and the person should hear the same reason each time.
    var endOfSession: FedFailure? {
        guard knownType == .bye, byeCode != "fed_rekey_needed" else { return nil }
        // Nobody knows which side is the older one.
        if byeCode == "fed_version_unsupported" { return .noCommonVersion(older: .unknown) }
        return .protocolViolation(byeCode: byeCode ?? "fed_goodbye")
    }

    /// Whether the computer says that this phone may not connect any more. After any other goodbye the client tries again.
    var takesAccessAway: Bool { knownType == .bye && byeCode == "fed_tombstoned" }

    /// The same for a frame that comes before the session is ready. A computer
    /// that restarts at that very moment, or wants new keys, isn't refusing
    /// anybody: that counts as a lost connection, and the client tries again.
    var endOfOpening: FedFailure? {
        guard knownType == .bye else { return nil }
        switch byeCode {
        case "fed_shutdown", "fed_rekey", "fed_rekey_needed": return .disconnected
        default: return endOfSession
        }
    }

    private func errorBodyObject() -> [String: Any]? {
        guard !body.isEmpty,
              let parsed = try? JSONSerialization.jsonObject(with: body)
        else {
            return nil
        }
        return parsed as? [String: Any]
    }

    private func errorBodyField(_ name: String) -> String? {
        guard let object = errorBodyObject(),
              let value = object[name] as? String,
              !value.isEmpty
        else {
            return nil
        }
        return value
    }
}

/// The byte codec for the fed inner frame. It is independent of Noise and can
/// therefore be tested with arbitrary decrypted stream segments.
public enum FedFrameCodec {
    public static let maximumHeaderLength: UInt32 = 65_536
    public static let defaultMaximumBodyLength: UInt32 = 16_777_216
    public static let maximumCatalogBodyLength: UInt32 = 1_048_576

    public static func encode(
        _ frame: FedFrame,
        negotiatedMaximumBodyLength: UInt32 = defaultMaximumBodyLength,
        negotiationComplete: Bool = true,
        negotiatedFeatures: Set<String> = []
    ) throws -> Data {
        try encode(
            header: frame.header,
            body: frame.body,
            negotiatedMaximumBodyLength: negotiatedMaximumBodyLength,
            negotiationComplete: negotiationComplete,
            negotiatedFeatures: negotiatedFeatures
        )
    }

    public static func encode(
        header: FedJSONObject,
        body: Data = Data(),
        negotiatedMaximumBodyLength: UInt32 = defaultMaximumBodyLength,
        negotiationComplete: Bool = true,
        negotiatedFeatures: Set<String> = []
    ) throws -> Data {
        guard let type = header.typeName else { throw FedFrameError.missingType }
        try validateHeader(
            header,
            type: type,
            negotiationComplete: negotiationComplete,
            negotiatedFeatures: negotiatedFeatures
        )
        let headerData: Data
        do {
            headerData = try header.jsonData()
        } catch let error as FedJSONError {
            throw FedFrameError.invalidHeader(error)
        }
        guard headerData.count <= Int(maximumHeaderLength) else {
            throw FedFrameError.headerTooLarge(
                declared: UInt32(min(headerData.count, Int(UInt32.max))),
                maximum: maximumHeaderLength
            )
        }
        let bodyLimit = effectiveBodyLimit(
            for: type,
            header: header,
            negotiatedMaximumBodyLength: negotiatedMaximumBodyLength
        )
        guard UInt64(body.count) <= UInt64(bodyLimit) else {
            if type == FedFrameType.catalog.rawValue {
                throw FedFrameError.catalogBodyTooLarge(
                    declared: UInt32(min(body.count, Int(UInt32.max))),
                    maximum: bodyLimit
                )
            }
            throw FedFrameError.bodyTooLarge(
                declared: UInt32(min(body.count, Int(UInt32.max))),
                maximum: bodyLimit
            )
        }
        try validateBody(body, type: type, header: header)

        var result = Data(capacity: 8 + headerData.count + body.count)
        appendUInt32(UInt32(headerData.count), to: &result)
        result.append(headerData)
        appendUInt32(UInt32(body.count), to: &result)
        result.append(body)
        return result
    }

    /// Encode with a caller-supplied JSON header while still applying the
    /// strict object/schema checks. This preserves fixture bytes when a vector
    /// intentionally pins member order or escaping.
    public static func encode(
        headerData: Data,
        body: Data = Data(),
        negotiatedMaximumBodyLength: UInt32 = defaultMaximumBodyLength,
        negotiationComplete: Bool = true,
        negotiatedFeatures: Set<String> = []
    ) throws -> Data {
        try encode(headerData: headerData, body: body, negotiatedMaximumBodyLength: negotiatedMaximumBodyLength,
                   negotiationComplete: negotiationComplete, negotiatedFeatures: negotiatedFeatures, headerPolicy: nil)
    }

    static func encode(
        headerData: Data, body: Data = Data(), negotiatedMaximumBodyLength: UInt32,
        negotiationComplete: Bool = false, negotiatedFeatures: Set<String> = [],
        headerPolicy: FedFrameHeaderPolicy?
    ) throws -> Data {
        let header: FedJSONObject
        do {
            header = try FedJSONObject(jsonData: headerData)
        } catch let error as FedJSONError {
            throw FedFrameError.invalidHeader(error)
        }
        guard let type = header.typeName else { throw FedFrameError.missingType }
        if let headerPolicy {
            try headerPolicy.validate(header, type, headerData.count, true)
        } else {
            try validateHeader(header, type: type, negotiationComplete: negotiationComplete,
                               negotiatedFeatures: negotiatedFeatures)
        }
        guard headerData.count <= Int(maximumHeaderLength) else {
            throw FedFrameError.headerTooLarge(
                declared: UInt32(min(headerData.count, Int(UInt32.max))),
                maximum: maximumHeaderLength
            )
        }
        let bodyLimit = effectiveBodyLimit(
            for: type,
            header: header,
            negotiatedMaximumBodyLength: negotiatedMaximumBodyLength
        )
        guard UInt64(body.count) <= UInt64(bodyLimit) else {
            if type == FedFrameType.catalog.rawValue {
                throw FedFrameError.catalogBodyTooLarge(
                    declared: UInt32(min(body.count, Int(UInt32.max))),
                    maximum: bodyLimit
                )
            }
            throw FedFrameError.bodyTooLarge(
                declared: UInt32(min(body.count, Int(UInt32.max))),
                maximum: bodyLimit
            )
        }
        try validateBody(body, type: type, header: header)
        var result = Data(capacity: 8 + headerData.count + body.count)
        appendUInt32(UInt32(headerData.count), to: &result)
        result.append(headerData)
        appendUInt32(UInt32(body.count), to: &result)
        result.append(body)
        return result
    }

    public static func encode(
        type: String,
        fields: [String: FedJSONValue] = [:],
        body: Data = Data(),
        negotiatedMaximumBodyLength: UInt32 = defaultMaximumBodyLength,
        negotiationComplete: Bool = true,
        negotiatedFeatures: Set<String> = []
    ) throws -> Data {
        try encode(
            FedFrame(type: type, fields: fields, body: body),
            negotiatedMaximumBodyLength: negotiatedMaximumBodyLength,
            negotiationComplete: negotiationComplete,
            negotiatedFeatures: negotiatedFeatures
        )
    }

    /// Decode exactly one complete frame. For a stream containing multiple
    /// frames use FedFrameStreamDecoder directly or decodeFrames(_:).
    public static func decode(
        _ bytes: Data,
        negotiatedMaximumBodyLength: UInt32 = defaultMaximumBodyLength,
        negotiationComplete: Bool = false,
        negotiatedFeatures: Set<String> = []
    ) throws -> FedFrame {
        var decoder = FedFrameStreamDecoder(
            negotiatedMaximumBodyLength: negotiatedMaximumBodyLength,
            negotiationComplete: negotiationComplete,
            negotiatedFeatures: negotiatedFeatures
        )
        let frames = try decoder.append(bytes)
        try decoder.finish()
        guard frames.count == 1 else {
            if frames.isEmpty { throw FedFrameError.incompleteFrame }
            throw FedFrameError.multipleFrames
        }
        return frames[0]
    }

    public static func decodeFrames(
        _ bytes: Data,
        negotiatedMaximumBodyLength: UInt32 = defaultMaximumBodyLength,
        negotiationComplete: Bool = false,
        negotiatedFeatures: Set<String> = []
    ) throws -> [FedFrame] {
        var decoder = FedFrameStreamDecoder(
            negotiatedMaximumBodyLength: negotiatedMaximumBodyLength,
            negotiationComplete: negotiationComplete,
            negotiatedFeatures: negotiatedFeatures
        )
        let frames = try decoder.append(bytes)
        try decoder.finish()
        return frames
    }

    fileprivate static func effectiveBodyLimit(
        for type: String,
        header: FedJSONObject,
        negotiatedMaximumBodyLength: UInt32
    ) -> UInt32 {
        if type == "share_call" {
            return min(negotiatedMaximumBodyLength, header["framed"] == .boolean(true)
                ? FedShareCodec.maximumFramedRequestBytes : FedShareCodec.maximumRequestBytes)
        }
        if type == "share_result" { return min(negotiatedMaximumBodyLength, FedShareCodec.maximumOutcomeBytes) }
        if type == "share_ready" { return 0 }
        if FedAppAttestCodec.frameTypes.contains(type) { return 0 }
        if type == FedFrameType.catalog.rawValue {
            return min(negotiatedMaximumBodyLength, maximumCatalogBodyLength)
        }
        return negotiatedMaximumBodyLength
    }

    static func validateHeader(
        _ header: FedJSONObject,
        type: String,
        negotiationComplete: Bool,
        negotiatedFeatures: Set<String>
    ) throws {
        guard !FedRemotePairCodec.standaloneTypes.contains(type) else {
            throw FedFrameError.invalidHeaderField(type: type, field: "type")
        }
        if FedShareCodec.frameTypes.contains(type) {
            try FedShareCodec.validateHeader(header, type: type, complete: negotiationComplete, features: negotiatedFeatures)
            return
        }
        if FedSubscriptionCodec.frameTypes.contains(type) {
            try FedSubscriptionCodec.validateHeader(header, type: type, complete: negotiationComplete, features: negotiatedFeatures)
            return
        }
        if FedAppAttestCodec.frameTypes.contains(type) {
            try FedAppAttestCodec.validateHeader(
                header,
                type: type,
                negotiationComplete: negotiationComplete,
                negotiatedFeatures: negotiatedFeatures
            )
            return
        }
        guard let knownType = FedFrameType(rawValue: type) else {
            if FedEffectsV2Codec.frameTypes.contains(type) {
                try FedEffectsV2Codec.validateListHeader(
                    header,
                    type: type,
                    negotiationComplete: negotiationComplete,
                    negotiatedFeatures: negotiatedFeatures
                )
                return
            }
            if !negotiationComplete { throw FedFrameError.unknownTypeBeforeNegotiation(type) }
            return
        }

        switch knownType {
        case .pairingResult:
            guard Set(header.keys) == ["type", "outcome"], header["outcome"] == .string("granted") else {
                throw FedFrameError.invalidHeaderField(type: type, field: "outcome")
            }
        case .hello:
            if let cap = header["max_subscriptions"] {
                guard case .integer(let value) = cap, (1...64).contains(value) else {
                    throw FedFrameError.invalidHeaderField(type: type, field: "max_subscriptions")
                }
            }
            try requireArray(header, key: "versions", type: type) { values in
                guard !values.isEmpty, values.count <= 16 else { return false }
                return values.allSatisfy { if case .integer = $0 { return true }; return false }
            }
            try requireArray(header, key: "features", type: type) { values in
                values.count <= 64 && values.allSatisfy { if case .string = $0 { return true }; return false }
            }
            let maxBody = try requireInteger(header, key: "max_body_bytes", type: type)
            guard maxBody >= 4_096, maxBody <= UInt64(UInt32.max) else {
                throw FedFrameError.invalidHeaderField(type: type, field: "max_body_bytes")
            }
            let maxInFlight = try requireInteger(header, key: "max_in_flight", type: type)
            guard (1...4_096).contains(maxInFlight) else {
                throw FedFrameError.invalidHeaderField(type: type, field: "max_in_flight")
            }
            let keepalive = try requireInteger(header, key: "keepalive_interval_ms", type: type)
            guard (1_000...60_000).contains(keepalive) else {
                throw FedFrameError.invalidHeaderField(type: type, field: "keepalive_interval_ms")
            }
            try requireUUID(header, key: "incarnation", type: type)
            try requireNonEmptyString(header, key: "ledger_epoch", type: type)
            let deviceName = try requireString(header, key: "device_name", type: type)
            guard deviceName.data(using: .utf8)?.count ?? Int.max <= 256 else {
                throw FedFrameError.invalidHeaderField(type: type, field: "device_name")
            }
            if let attempt = header["connection_attempt_id"] {
                guard case .string(let value) = attempt,
                      value.count == 32,
                      value.unicodeScalars.allSatisfy({
                          (0x30...0x39).contains($0.value) || (0x61...0x66).contains($0.value)
                      })
                else {
                    throw FedFrameError.invalidHeaderField(type: type, field: "connection_attempt_id")
                }
            }
            if let kind = header["session_kind"] {
                guard kind == .string("share"), header["connection_attempt_id"] == nil else {
                    throw FedFrameError.invalidHeaderField(type: type, field: "session_kind")
                }
            }
        case .bye:
            try requireNonEmptyString(header, key: "code", type: type)
        case .keepalive:
            if let watermark = header["confirmed_watermark"] {
                if negotiationComplete && !negotiatedFeatures.contains("effects-v1") {
                    throw FedFrameError.invalidHeaderField(type: type, field: "confirmed_watermark")
                }
                try validateWatermark(watermark, type: type, field: "confirmed_watermark")
            }
            try FedEffectsV2Codec.validateConfirmedEffects(
                header,
                type: type,
                negotiationComplete: negotiationComplete,
                negotiatedFeatures: negotiatedFeatures
            )
        case .catalog:
            _ = try requireInteger(header, key: "generation", type: type)
        case .call:
            if let framed = header["framed"] {
                guard case .boolean(let enabled) = framed,
                      !enabled || (negotiationComplete && negotiatedFeatures.contains(FedFramedBodyCodec.feature))
                else { throw FedFrameError.invalidHeaderField(type: type, field: "framed") }
            }
            try validateEffect(header, type: type)
            try requireNonEmptyString(header, key: "module", type: type)
            if let surface = header["surface"] {
                guard case .string(let surface) = surface,
                      surface == "tool" || surface == "management"
                else { throw FedFrameError.invalidHeaderField(type: type, field: "surface") }
                if surface == "management" && !negotiatedFeatures.contains("mgmt-v1") {
                    throw FedFrameError.invalidHeaderField(type: type, field: "surface")
                }
            }
            if negotiatedFeatures.contains("effects-v1"), negotiationComplete,
               header["mutating"] == nil
            {
                throw FedFrameError.invalidHeaderField(type: type, field: "mutating")
            }
            if let mutating = header["mutating"] {
                guard case .boolean = mutating else {
                    throw FedFrameError.invalidHeaderField(type: type, field: "mutating")
                }
                if case .boolean(true) = mutating,
                   !negotiatedFeatures.contains("effects-v1"),
                   negotiationComplete
                {
                    throw FedFrameError.invalidHeaderField(type: type, field: "mutating")
                }
            }
            if let watermark = header["confirmed_watermark"] {
                if negotiationComplete && !negotiatedFeatures.contains("effects-v1") {
                    throw FedFrameError.invalidHeaderField(type: type, field: "confirmed_watermark")
                }
                try validateWatermark(watermark, type: type, field: "confirmed_watermark")
            }
            try FedEffectsV2Codec.validateConfirmedEffects(
                header,
                type: type,
                negotiationComplete: negotiationComplete,
                negotiatedFeatures: negotiatedFeatures
            )
            try validateDeadline(header, type: type)
        case .callFrame:
            try validateEffect(header, type: type)
            guard let kind = header["k"], case .string(let kind) = kind,
                  ["response", "error", "push", "stream_data", "stream_end"].contains(kind)
            else { throw FedFrameError.invalidHeaderField(type: type, field: "k") }
            try requireBoolean(header, key: "binary", type: type)
            try requireBoolean(header, key: "last", type: type)
            if let omitted = header["body_omitted"] {
                guard case .boolean = omitted else {
                    throw FedFrameError.invalidHeaderField(type: type, field: "body_omitted")
                }
            }
        case .callCancel:
            try validateEffect(header, type: type)
        case .effectStatus:
            if negotiationComplete && !negotiatedFeatures.contains("effects-v1") {
                throw FedFrameError.invalidHeaderField(type: type, field: "type")
            }
            try validateEffect(header, type: type)
        case .effectStatusResult:
            if negotiationComplete && !negotiatedFeatures.contains("effects-v1") {
                throw FedFrameError.invalidHeaderField(type: type, field: "type")
            }
            try validateEffect(header, type: type)
            // Status grammar per fed-wire §8.8. recorded/not_found/expired are the
            // ledger-answer statuses; fed_seq_fenced and fed_outcome_expired are
            // served when the queried sequence was fenced or its retained outcome
            // expired. Both reconcile to ambiguous (never not_sent), so admitting
            // them here carries no double-execution risk. `confirmed` exists only
            // under effects-v2: the id is one this phone confirmed earlier, which
            // needs a complete ledger and carries no terminal kind.
            var statuses: Set<String> = ["recorded", "not_found", "expired", "fed_seq_fenced", "fed_outcome_expired"]
            if negotiatedFeatures.contains(FedEffectsV2Codec.feature) {
                statuses.insert("confirmed")
            }
            guard let status = header["status"], case .string(let status) = status,
                  statuses.contains(status)
            else { throw FedFrameError.invalidHeaderField(type: type, field: "status") }
            if status == "confirmed" {
                guard case .boolean(true) = header["ledger_complete"] else {
                    throw FedFrameError.invalidHeaderField(type: type, field: "ledger_complete")
                }
                if header["k"] != nil {
                    throw FedFrameError.invalidHeaderField(type: type, field: "k")
                }
            }
            if let omitted = header["body_omitted"] {
                guard case .boolean = omitted else {
                    throw FedFrameError.invalidHeaderField(type: type, field: "body_omitted")
                }
            }
        }
    }

    fileprivate static func validateBody(_ body: Data, type: String, header: FedJSONObject) throws {
        if FedShareCodec.frameTypes.contains(type) {
            try FedShareCodec.validateBody(body, type: type, header: header)
            return
        }
        if FedSubscriptionCodec.frameTypes.contains(type) {
            try FedSubscriptionCodec.validateBody(body, type: type, header: header)
            return
        }
        if FedAppAttestCodec.frameTypes.contains(type) {
            try FedAppAttestCodec.validateBody(body, type: type)
            return
        }
        let bodyless = [
            FedFrameType.pairingResult.rawValue,
            FedFrameType.hello.rawValue,
            FedFrameType.bye.rawValue,
            FedFrameType.keepalive.rawValue,
            FedFrameType.callCancel.rawValue,
            FedFrameType.effectStatus.rawValue,
            FedEffectsV2Codec.listQueryType,
        ]
        if bodyless.contains(type), !body.isEmpty {
            throw FedFrameError.bodylessFrame(type: type, declared: UInt32(body.count))
        }
        if type == FedFrameType.catalog.rawValue {
            do {
                _ = try FedCatalogCodec.parseRemoteBody(body)
            } catch let error as FedFrameError {
                throw error
            } catch let error as FedJSONError {
                throw FedFrameError.invalidCatalog(error)
            }
        }
        if type == FedFrameType.callFrame.rawValue,
           case .boolean(true) = header["body_omitted"],
           !body.isEmpty
        {
            throw FedFrameError.effectResultBodyNotAllowed
        }
        if type == FedFrameType.effectStatusResult.rawValue {
            let status: String? = if case .string(let value) = header["status"] { value } else { nil }
            let omitted = if case .boolean(true) = header["body_omitted"] { true } else { false }
            if status != "recorded" || omitted, !body.isEmpty {
                throw FedFrameError.effectResultBodyNotAllowed
            }
        }
        if type == FedEffectsV2Codec.listResultType,
           FedEffectsV2Codec.declaredBodyLength(of: header) != UInt64(body.count)
        {
            throw FedFrameError.effectResultBodyNotAllowed
        }
    }

    private static func validateEffect(_ header: FedJSONObject, type: String) throws {
        guard let effect = header["effect"], case .object(let object) = effect else {
            throw FedFrameError.invalidHeaderField(type: type, field: "effect")
        }
        try requireUUID(object, key: "incarnation", type: type)
        _ = try requireInteger(object, key: "seq", type: type)
    }

    private static func validateWatermark(_ value: FedJSONValue, type: String, field: String) throws {
        guard case .object(let object) = value else {
            throw FedFrameError.invalidHeaderField(type: type, field: field)
        }
        try requireUUID(object, key: "incarnation", type: type)
        _ = try requireInteger(object, key: "seq", type: type)
    }

    private static func validateDeadline(_ header: FedJSONObject, type: String) throws {
        let value = try requireInteger(header, key: "deadline_ms", type: type)
        guard (1...3_600_000).contains(value) else {
            throw FedFrameError.invalidHeaderField(type: type, field: "deadline_ms")
        }
    }

    private static func requireString(_ object: FedJSONObject, key: String, type: String) throws -> String {
        guard let value = object[key], case .string(let value) = value else {
            throw FedFrameError.invalidHeaderField(type: type, field: key)
        }
        return value
    }

    private static func requireNonEmptyString(_ object: FedJSONObject, key: String, type: String) throws {
        let value = try requireString(object, key: key, type: type)
        guard !value.isEmpty else {
            throw FedFrameError.invalidHeaderField(type: type, field: key)
        }
    }

    private static func requireUUID(_ object: FedJSONObject, key: String, type: String) throws {
        let value = try requireString(object, key: key, type: type)
        guard let uuid = UUID(uuidString: value), uuid.uuidString.lowercased() == value else {
            throw FedFrameError.invalidHeaderField(type: type, field: key)
        }
    }

    private static func requireInteger(_ object: FedJSONObject, key: String, type: String) throws -> UInt64 {
        guard let value = object[key], case .integer(let value) = value else {
            throw FedFrameError.invalidHeaderField(type: type, field: key)
        }
        return value
    }

    private static func requireBoolean(_ object: FedJSONObject, key: String, type: String) throws {
        guard let value = object[key], case .boolean = value else {
            throw FedFrameError.invalidHeaderField(type: type, field: key)
        }
    }

    private static func requireArray(
        _ object: FedJSONObject,
        key: String,
        type: String,
        predicate: ([FedJSONValue]) -> Bool
    ) throws {
        guard let value = object[key], case .array(let values) = value, predicate(values) else {
            throw FedFrameError.invalidHeaderField(type: type, field: key)
        }
    }

    private static func appendUInt32(_ value: UInt32, to data: inout Data) {
        var littleEndian = value.littleEndian
        withUnsafeBytes(of: &littleEndian) { data.append(contentsOf: $0) }
    }
}

/// Policy for a standalone session that does not negotiate ordinary frame types.
struct FedFrameHeaderPolicy: Sendable {
    let maximumLength: UInt32
    let firstFrameMaximumLength: UInt32?
    let validate: @Sendable (FedJSONObject, String, Int, Bool) throws -> Void
}

/// Incremental parser for the logical decrypted fed byte stream. It only
/// allocates a header after the bounded header length is known, and only
/// allocates a body after both the negotiated and catalog-specific caps pass.
public struct FedFrameStreamDecoder: Sendable {
    public let negotiatedMaximumBodyLength: UInt32
    public private(set) var negotiationComplete: Bool
    public private(set) var negotiatedFeatures: Set<String>

    private enum Phase: Sendable {
        case headerLength
        case header
        case bodyLength
        case body
    }

    private var phase: Phase = .headerLength
    private var fourBytePrefix = Data()
    private var headerBuffer = Data()
    private var bodyBuffer = Data()
    private var headerLength: Int = 0
    private var bodyLength: Int = 0
    private var bodyLimit: UInt32 = 0
    private var currentHeader: FedJSONObject?
    private var currentType: String?
    private var discardBody = false
    // Specialized sessions can reject foreign frames before buffering a body.
    var allowedFrameTypes: Set<String>?
    var headerPolicy: FedFrameHeaderPolicy?
    /// False lets a hello through whose fields the caller checks itself.
    var checksHelloFields = true
    private var isFirstFrame = true

    public init(
        negotiatedMaximumBodyLength: UInt32 = FedFrameCodec.defaultMaximumBodyLength,
        negotiationComplete: Bool = false,
        negotiatedFeatures: Set<String> = []
    ) {
        self.negotiatedMaximumBodyLength = negotiatedMaximumBodyLength
        self.negotiationComplete = negotiationComplete
        self.negotiatedFeatures = negotiatedFeatures
    }

    public init(
        maxBodyBytes: UInt32,
        negotiated: Bool = false,
        features: Set<String> = []
    ) {
        self.init(
            negotiatedMaximumBodyLength: maxBodyBytes,
            negotiationComplete: negotiated,
            negotiatedFeatures: features
        )
    }

    public mutating func setNegotiationComplete(_ complete: Bool = true) {
        negotiationComplete = complete
    }

    public mutating func setNegotiation(complete: Bool, features: Set<String>) {
        negotiationComplete = complete
        negotiatedFeatures = features
    }

    public var hasPartialFrame: Bool {
        phase != .headerLength || !fourBytePrefix.isEmpty || !headerBuffer.isEmpty || !bodyBuffer.isEmpty
    }

    public mutating func append(_ bytes: Data) throws -> [FedFrame] {
        try append(bytes, stoppingAfterFirst: false).frames
    }

    /// Reads up to the end of the first frame and returns the bytes behind it
    /// unread, because they can belong to a part of the session with other rules.
    mutating func appendFirstFrame(_ bytes: Data) throws -> (frame: FedFrame?, rest: Data) {
        let bytes = Data(bytes)
        let (frames, consumed) = try append(bytes, stoppingAfterFirst: true)
        return (frames.first, Data(bytes.dropFirst(consumed)))
    }

    private mutating func append(_ bytes: Data, stoppingAfterFirst: Bool) throws -> (frames: [FedFrame], consumed: Int) {
        if bytes.isEmpty { return ([], 0) }
        var frames: [FedFrame] = []
        var offset = 0
        while offset < bytes.count, !(stoppingAfterFirst && !frames.isEmpty) {
            switch phase {
            case .headerLength:
                fourBytePrefix.append(bytes[offset])
                offset += 1
                if fourBytePrefix.count == 4 {
                    let declared = readUInt32(fourBytePrefix)
                    fourBytePrefix.removeAll(keepingCapacity: true)
                    let maximum = (isFirstFrame ? headerPolicy?.firstFrameMaximumLength : nil)
                        ?? headerPolicy?.maximumLength ?? FedFrameCodec.maximumHeaderLength
                    guard declared <= maximum else {
                        throw FedFrameError.headerTooLarge(
                            declared: declared,
                            maximum: maximum
                        )
                    }
                    guard declared > 0 else { throw FedFrameError.invalidHeader(.invalidSyntax) }
                    headerLength = Int(declared)
                    headerBuffer = Data(capacity: headerLength)
                    phase = .header
                }
            case .header:
                let amount = min(headerLength - headerBuffer.count, bytes.count - offset)
                headerBuffer.append(contentsOf: bytes[offset..<(offset + amount)])
                offset += amount
                if headerBuffer.count == headerLength {
                    let header: FedJSONObject
                    do {
                        header = try FedJSONObject(jsonData: headerBuffer)
                    } catch let error as FedJSONError {
                        throw FedFrameError.invalidHeader(error)
                    }
                    guard let type = header.typeName else { throw FedFrameError.missingType }
                    if let allowedFrameTypes, !allowedFrameTypes.contains(type) {
                        throw FedFrameError.invalidHeaderField(type: type, field: "type")
                    }
                    if let headerPolicy {
                        try headerPolicy.validate(header, type, headerLength, isFirstFrame)
                    } else if checksHelloFields || type != FedFrameType.hello.rawValue {
                        try FedFrameCodec.validateHeader(header, type: type, negotiationComplete: negotiationComplete,
                                                         negotiatedFeatures: negotiatedFeatures)
                    }
                    currentHeader = header
                    currentType = type
                    bodyLimit = FedFrameCodec.effectiveBodyLimit(
                        for: type,
                        header: header,
                        negotiatedMaximumBodyLength: negotiatedMaximumBodyLength
                    )
                    phase = .bodyLength
                    fourBytePrefix.removeAll(keepingCapacity: true)
                }
            case .bodyLength:
                fourBytePrefix.append(bytes[offset])
                offset += 1
                if fourBytePrefix.count == 4 {
                    let declared = readUInt32(fourBytePrefix)
                    fourBytePrefix.removeAll(keepingCapacity: true)
                    if currentType == FedFrameType.catalog.rawValue, declared > bodyLimit {
                        throw FedFrameError.catalogBodyTooLarge(declared: declared, maximum: bodyLimit)
                    }
                    guard declared <= bodyLimit else {
                        throw FedFrameError.bodyTooLarge(
                            declared: declared,
                            maximum: bodyLimit
                        )
                    }
                    guard let type = currentType, let header = currentHeader else {
                        throw FedFrameError.invalidSyntaxInvariant
                    }
                    let bodyless = [
                        FedFrameType.pairingResult.rawValue,
                        FedFrameType.hello.rawValue,
                        FedFrameType.bye.rawValue,
                        FedFrameType.keepalive.rawValue,
                        FedFrameType.callCancel.rawValue,
                        FedFrameType.effectStatus.rawValue,
                        FedEffectsV2Codec.listQueryType,
                        FedAppAttestCodec.pairingAttestationType,
                        FedAppAttestCodec.sessionAssertionType,
                    ]
                    if bodyless.contains(type), declared != 0 {
                        throw FedFrameError.bodylessFrame(type: type, declared: declared)
                    }
                    try validateDeclaredBody(declared, type: type, header: header)
                    bodyLength = Int(declared)
                    discardBody = headerPolicy == nil && FedFrameType(rawValue: type) == nil
                        && !FedEffectsV2Codec.frameTypes.contains(type)
                        && !FedSubscriptionCodec.frameTypes.contains(type)
                        && !FedShareCodec.frameTypes.contains(type)
                        && !FedAppAttestCodec.frameTypes.contains(type)
                    bodyBuffer = discardBody ? Data() : Data(capacity: bodyLength)
                    if bodyLength == 0 {
                        try completeBody(&frames)
                    } else {
                        phase = .body
                    }
                }
            case .body:
                let amount = min(bodyLength - bodyBuffer.count, bytes.count - offset)
                if !discardBody {
                    bodyBuffer.append(contentsOf: bytes[offset..<(offset + amount)])
                }
                offset += amount
                if bodyBuffer.count == bodyLength || discardBody && amount > 0 {
                    if discardBody {
                        // For an unknown post-negotiation body, offset is the
                        // only retained state; consume the remaining bytes in
                        // this declaration without allocating them.
                        let remaining = bodyLength - amount
                        let skip = min(remaining, bytes.count - offset)
                        offset += skip
                        bodyLength -= amount + skip
                    }
                    if discardBody && bodyLength > 0 { continue }
                    try completeBody(&frames)
                }
            }
        }
        return (frames, offset)
    }

    public mutating func finish() throws {
        guard !hasPartialFrame else { throw FedFrameError.incompleteFrame }
    }

    private mutating func completeBody(_ frames: inout [FedFrame]) throws {
        isFirstFrame = false
        guard let header = currentHeader, let type = currentType else {
            throw FedFrameError.invalidSyntaxInvariant
        }
        if !discardBody {
            try FedFrameCodec.validateBody(bodyBuffer, type: type, header: header)
            frames.append(FedFrame(header: header, body: bodyBuffer))
        }
        phase = .headerLength
        // The buffer keeps its memory for the next frame, and a hello can carry
        // a random value that is secret for this connection.
        if type == FedFrameType.hello.rawValue { headerBuffer.fedWipe() }
        headerBuffer.removeAll(keepingCapacity: true)
        bodyBuffer.removeAll(keepingCapacity: true)
        currentHeader = nil
        currentType = nil
        bodyLength = 0
        headerLength = 0
        bodyLimit = 0
        discardBody = false
    }

    private func validateDeclaredBody(_ declared: UInt32, type: String, header: FedJSONObject) throws {
        if type == FedFrameType.callFrame.rawValue,
           case .boolean(true) = header["body_omitted"], declared != 0
        {
            throw FedFrameError.effectResultBodyNotAllowed
        }
        if type == FedFrameType.effectStatusResult.rawValue {
            let status: String? = if case .string(let value) = header["status"] { value } else { nil }
            let omitted = if case .boolean(true) = header["body_omitted"] { true } else { false }
            if status != "recorded" || omitted, declared != 0 {
                throw FedFrameError.effectResultBodyNotAllowed
            }
        }
        if type == FedEffectsV2Codec.listResultType,
           FedEffectsV2Codec.declaredBodyLength(of: header) != UInt64(declared)
        {
            throw FedFrameError.effectResultBodyNotAllowed
        }
    }

    private func readUInt32(_ data: Data) -> UInt32 {
        UInt32(data[data.startIndex])
            | (UInt32(data[data.startIndex + 1]) << 8)
            | (UInt32(data[data.startIndex + 2]) << 16)
            | (UInt32(data[data.startIndex + 3]) << 24)
    }
}

public typealias FedFrameDecoder = FedFrameStreamDecoder
public typealias FedFrameParser = FedFrameStreamDecoder
public typealias FedFrameEncoder = FedFrameCodec

private extension FedJSONObject {
    var typeName: String? {
        guard case .string(let type) = self["type"] else { return nil }
        return type
    }
}

private extension FedFrameError {
    static var invalidSyntaxInvariant: FedFrameError { .invalidHeader(.invalidSyntax) }
}
