import Foundation

/// The bounded stages of one candidate dial. Keeping the stage vocabulary closed
/// lets callers distinguish a retryable network partition from an authenticated
/// protocol failure without inspecting platform error strings.
public enum FedCandidateStage: String, Codable, Sendable, Equatable {
    case carrierConnect
    case webSocketUpgrade
    case relayAuthentication
    case noiseHandshake
    case fedNegotiation
}

public enum CandidateRejectionReason: String, Codable, Sendable, Equatable {
    /// A direct candidate (LAN-direct or public-direct) was offered for a peer
    /// whose profile is not verified. The name predates public-direct; it is
    /// kept so embeddings that switch over this enum need no new case.
    case unverifiedPeerLAN
    case missingObservedPrivateSubnet
    case invalidAddress
    case addressClassNotAllowed
    case outsideObservedPrivateSubnet
    case unsupportedCandidateClass
}

public enum CandidateTransportFailureKind: String, Codable, Sendable, Equatable {
    case dns
    case connectionRefused
    case networkUnreachable
    case connectionReset
    case eof
    case tls
    case webSocket
    case relayPressure
    case otherTransport
}

public enum CandidateFailureReason: Codable, Sendable, Equatable {
    case rejected(CandidateRejectionReason)
    case timedOut(FedCandidateStage)
    case transport(CandidateTransportFailureKind)
    case relayAuthenticationFailed(code: String)
    case responderKeyMismatch
    case noiseAuthenticationFailed
    /// Close 4002: another connection completed hello with the SAME device key
    /// and the server evicted this one.
    ///
    /// This is deliberately its own case rather than a transport kind, because a
    /// transport kind would inherit `permitsAutomaticReconnect` and reconnecting
    /// is precisely what must not happen here. The server evicts on the new
    /// socket's hello, so reconnecting opens a socket that evicts the next one,
    /// which reports 4002, which reconnects: a self-sustaining loop with no
    /// network fault anywhere in it.
    ///
    /// The cause is always a second holder of the device key -- the same process
    /// racing itself across a background/foreground cycle, or two processes
    /// pointed at one key file. None of those are fixed by retrying, and all of
    /// them are made worse by it.
    case supersededBySecondConnection

    private enum CodingKeys: String, CodingKey {
        case kind
        case value
    }

    private enum Kind: String, Codable {
        case rejected
        case timedOut
        case transport
        case relayAuthenticationFailed
        case responderKeyMismatch
        case noiseAuthenticationFailed
        case supersededBySecondConnection
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try container.decode(Kind.self, forKey: .kind)
        switch kind {
        case .rejected:
            self = .rejected(try container.decode(CandidateRejectionReason.self, forKey: .value))
        case .timedOut:
            self = .timedOut(try container.decode(FedCandidateStage.self, forKey: .value))
        case .transport:
            self = .transport(try container.decode(CandidateTransportFailureKind.self, forKey: .value))
        case .relayAuthenticationFailed:
            self = .relayAuthenticationFailed(code: try container.decode(String.self, forKey: .value))
        case .responderKeyMismatch:
            self = .responderKeyMismatch
        case .noiseAuthenticationFailed:
            self = .noiseAuthenticationFailed
        case .supersededBySecondConnection:
            self = .supersededBySecondConnection
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .rejected(let reason):
            try container.encode(Kind.rejected, forKey: .kind)
            try container.encode(reason, forKey: .value)
        case .timedOut(let stage):
            try container.encode(Kind.timedOut, forKey: .kind)
            try container.encode(stage, forKey: .value)
        case .transport(let kind):
            try container.encode(Kind.transport, forKey: .kind)
            try container.encode(kind, forKey: .value)
        case .relayAuthenticationFailed(let code):
            try container.encode(Kind.relayAuthenticationFailed, forKey: .kind)
            try container.encode(code, forKey: .value)
        case .responderKeyMismatch:
            try container.encode(Kind.responderKeyMismatch, forKey: .kind)
        case .noiseAuthenticationFailed:
            try container.encode(Kind.noiseAuthenticationFailed, forKey: .kind)
        case .supersededBySecondConnection:
            try container.encode(Kind.supersededBySecondConnection, forKey: .kind)
        }
    }

/// Authentication failures apply only to the current candidate. They close that
/// carrier but still allow another configured endpoint expected to authenticate
/// as the same pinned responder to be tried.
    public var permitsCandidateFallback: Bool {
        switch self {
        case .rejected, .timedOut, .transport, .relayAuthenticationFailed,
             .responderKeyMismatch, .noiseAuthenticationFailed:
            return true
        case .supersededBySecondConnection:
            // Eviction is scoped to the DEVICE KEY, not to the candidate, so no
            // other endpoint can succeed while the second holder is live.
            // Falling through the remaining candidates only opens more sockets
            // for the server to evict.
            return false
        }
    }

    /// Transport failures authorize automatic reconnect. A FED negotiation timeout
    /// is treated like a lost connection because Noise already reached and
    /// authenticated the pinned peer. Earlier timeouts do not authorize a retry.
    /// A key or proof failure needs changed profile material, and an eviction
    /// needs the second key holder resolved (see `supersededBySecondConnection`).
    public var permitsAutomaticReconnect: Bool {
        switch self {
        case .transport, .timedOut(.fedNegotiation): return true
        default: return false
        }
    }
}

public struct CandidateFailure: Codable, Sendable, Equatable {
    public let candidateID: String
    public let stage: FedCandidateStage
    public let reason: CandidateFailureReason

    public init(candidateID: String, stage: FedCandidateStage, reason: CandidateFailureReason) {
        self.candidateID = candidateID
        self.stage = stage
        self.reason = reason
    }
}

/// Which side of a connection is too old, when the two speak no common version.
public enum FedOlderSide: String, Codable, Sendable, Equatable {
    /// This app: it has to be updated.
    case us
    /// The computer: its CortexKit has to be updated.
    case them
    /// The other side refused first and didn't say which versions it speaks.
    case unknown
}

public enum FedFailure: Error, Codable, Sendable, Equatable {
    /// Open raw values let callers retain future pairing refusals without a new enum case.
    public struct PairingNotAcceptedReason: RawRepresentable, Codable, Sendable, Equatable, Hashable {
        public let rawValue: String
        public init(rawValue: String) { self.rawValue = rawValue }
        public static let noAnswer = Self(rawValue: "no_answer")
        public static let declined = Self(rawValue: "declined")
        public static let expired = Self(rawValue: "expired")
        public init(from decoder: Decoder) throws {
            self.init(rawValue: try decoder.singleValueContainer().decode(String.self))
        }
        public func encode(to encoder: Encoder) throws {
            var c = encoder.singleValueContainer()
            try c.encode(rawValue)
        }
    }

    case pairingNotAccepted(reason: PairingNotAcceptedReason)
    case notDialOwner
    case unsupportedEnrollmentClass
    case storeLossReenrollmentRequired
    case invalidProfile(field: String)
    case candidateRejected(reason: CandidateRejectionReason)
    case candidateTimedOut(stage: FedCandidateStage)
    case relayAuthenticationFailed(code: String)
    case responderKeyMismatch
    case accountKeyMismatch
    case accountDeleted
    case noiseAuthenticationFailed
    case framingViolation
    case protocolViolation(byeCode: String)
    /// The app and the computer speak no common version of the protocol.
    /// Connecting again can't help before one of them is updated.
    case noCommonVersion(older: FedOlderSide)
    case catalogTargetUnavailable
    case fedBodyTooLarge
    case fedEffectsUnsupported
    case storeCorrupt
    case storeUnavailable
    case storeMigrationFailed
    /// The existing state database could not be opened or read, as before the
    /// device's first unlock after a restart. The database may be intact;
    /// retry later. Never a sign that there is no stored state.
    case storeLocked
    case reservationFailed
    case persistenceFailed
    case cancelled
    case suspended
    case disconnected
    /// No reply arrived within the management call's wire deadline plus five
    /// seconds of local grace. The session remains usable; mutations report uncertainty.
    case callTimedOut
    /// The remote module answered this call with an error envelope.
    ///
    /// Distinct from `disconnected`, which means the session went away without a
    /// reply. Collapsing the two makes every module-level refusal read as a
    /// network problem, and the module's own reason — the only thing that says
    /// what to do about it — is discarded on the way back to the caller.
    ///
    /// The code identifies which refusal; the message is the module's own prose
    /// and is what a caller should show a person. The message is optional because
    /// a module may send a code alone.
    ///
    /// `hostRefusal` is present only for a `fed_target_unavailable` refusal whose
    /// body carried a known host-warming hint (see `FedHostRefusalHint`). It is
    /// informational and never changes how the call settled.
    ///
    /// `detail` preserves the module's JSON error context without restricting it
    /// to an object. An absent or null wire detail is represented by nil.
    case moduleError(code: String, message: String? = nil, hostRefusal: FedHostRefusalHint? = nil, detail: FedJSONValue? = nil)
    /// The mutating call settled `not_sent`, so it provably never reached the
    /// module and is safe to send again as a new call. `code` is the refusal
    /// that proved it, kept for diagnostics; callers must not treat this as a
    /// module refusal.
    case mutationNotSent(code: String, message: String? = nil, detail: FedJSONValue? = nil)
    case indeterminateMutation
    case admissionQueueFull
    case admissionQueueTimedOut
    case noEligibleCandidates([CandidateFailure])
    case allCandidatesFailed([CandidateFailure])

    private enum CodingKeys: String, CodingKey { case kind, field, code, message, hostRefusal, detail, stage, failures }
    private enum Kind: String, Codable {
        case notDialOwner, unsupportedEnrollmentClass, storeLossReenrollmentRequired, invalidProfile, candidateRejected,
             candidateTimedOut, relayAuthenticationFailed, responderKeyMismatch,
             accountKeyMismatch, accountDeleted, noiseAuthenticationFailed, framingViolation,
             protocolViolation, noCommonVersion, catalogTargetUnavailable, fedBodyTooLarge,
             fedEffectsUnsupported, storeCorrupt, storeUnavailable, storeMigrationFailed,
             storeLocked, reservationFailed, persistenceFailed, cancelled, suspended, disconnected, callTimedOut,
             moduleError, mutationNotSent, indeterminateMutation, admissionQueueFull, admissionQueueTimedOut,
             noEligibleCandidates, allCandidatesFailed, pairingNotAccepted
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        switch try c.decode(Kind.self, forKey: .kind) {
        case .pairingNotAccepted: self = .pairingNotAccepted(reason: try c.decode(PairingNotAcceptedReason.self, forKey: .code))
        case .notDialOwner: self = .notDialOwner
        case .unsupportedEnrollmentClass: self = .unsupportedEnrollmentClass
        case .storeLossReenrollmentRequired: self = .storeLossReenrollmentRequired
        case .invalidProfile: self = .invalidProfile(field: try c.decode(String.self, forKey: .field))
        case .candidateRejected: self = .candidateRejected(reason: try c.decode(CandidateRejectionReason.self, forKey: .code))
        case .candidateTimedOut: self = .candidateTimedOut(stage: try c.decode(FedCandidateStage.self, forKey: .stage))
        case .relayAuthenticationFailed: self = .relayAuthenticationFailed(code: try c.decode(String.self, forKey: .code))
        case .responderKeyMismatch: self = .responderKeyMismatch
        case .accountKeyMismatch: self = .accountKeyMismatch
        case .accountDeleted: self = .accountDeleted
        case .noiseAuthenticationFailed: self = .noiseAuthenticationFailed
        case .framingViolation: self = .framingViolation
        case .protocolViolation: self = .protocolViolation(byeCode: try c.decode(String.self, forKey: .code))
        case .noCommonVersion: self = .noCommonVersion(older: try c.decode(FedOlderSide.self, forKey: .code))
        case .catalogTargetUnavailable: self = .catalogTargetUnavailable
        case .fedBodyTooLarge: self = .fedBodyTooLarge
        case .fedEffectsUnsupported: self = .fedEffectsUnsupported
        case .storeCorrupt: self = .storeCorrupt
        case .storeUnavailable: self = .storeUnavailable
        case .storeMigrationFailed: self = .storeMigrationFailed
        case .storeLocked: self = .storeLocked
        case .reservationFailed: self = .reservationFailed
        case .persistenceFailed: self = .persistenceFailed
        case .cancelled: self = .cancelled
        case .suspended: self = .suspended
        case .disconnected: self = .disconnected
        case .callTimedOut: self = .callTimedOut
        case .moduleError:
            self = .moduleError(
                code: try c.decode(String.self, forKey: .code),
                message: try c.decodeIfPresent(String.self, forKey: .message),
                // Absent in failures persisted before the hint existed.
                hostRefusal: try c.decodeIfPresent(FedHostRefusalHint.self, forKey: .hostRefusal),
                detail: try c.decodeIfPresent(FedJSONValue.self, forKey: .detail)
            )
        case .mutationNotSent:
            self = .mutationNotSent(
                code: try c.decode(String.self, forKey: .code),
                message: try c.decodeIfPresent(String.self, forKey: .message),
                detail: try c.decodeIfPresent(FedJSONValue.self, forKey: .detail)
            )
        case .indeterminateMutation: self = .indeterminateMutation
        case .admissionQueueFull: self = .admissionQueueFull
        case .admissionQueueTimedOut: self = .admissionQueueTimedOut
        case .noEligibleCandidates: self = .noEligibleCandidates(try c.decode([CandidateFailure].self, forKey: .failures))
        case .allCandidatesFailed: self = .allCandidatesFailed(try c.decode([CandidateFailure].self, forKey: .failures))
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .pairingNotAccepted(let reason):
            try c.encode(Kind.pairingNotAccepted, forKey: .kind); try c.encode(reason, forKey: .code)
        case .notDialOwner: try c.encode(Kind.notDialOwner, forKey: .kind)
        case .unsupportedEnrollmentClass: try c.encode(Kind.unsupportedEnrollmentClass, forKey: .kind)
        case .storeLossReenrollmentRequired: try c.encode(Kind.storeLossReenrollmentRequired, forKey: .kind)
        case .invalidProfile(let field):
            try c.encode(Kind.invalidProfile, forKey: .kind); try c.encode(field, forKey: .field)
        case .candidateRejected(let reason):
            try c.encode(Kind.candidateRejected, forKey: .kind); try c.encode(reason, forKey: .code)
        case .candidateTimedOut(let stage):
            try c.encode(Kind.candidateTimedOut, forKey: .kind); try c.encode(stage, forKey: .stage)
        case .relayAuthenticationFailed(let code):
            try c.encode(Kind.relayAuthenticationFailed, forKey: .kind); try c.encode(code, forKey: .code)
        case .responderKeyMismatch: try c.encode(Kind.responderKeyMismatch, forKey: .kind)
        case .accountKeyMismatch: try c.encode(Kind.accountKeyMismatch, forKey: .kind)
        case .accountDeleted: try c.encode(Kind.accountDeleted, forKey: .kind)
        case .noiseAuthenticationFailed: try c.encode(Kind.noiseAuthenticationFailed, forKey: .kind)
        case .framingViolation: try c.encode(Kind.framingViolation, forKey: .kind)
        case .protocolViolation(let code):
            try c.encode(Kind.protocolViolation, forKey: .kind); try c.encode(code, forKey: .code)
        case .noCommonVersion(let older):
            try c.encode(Kind.noCommonVersion, forKey: .kind); try c.encode(older, forKey: .code)
        case .catalogTargetUnavailable: try c.encode(Kind.catalogTargetUnavailable, forKey: .kind)
        case .fedBodyTooLarge: try c.encode(Kind.fedBodyTooLarge, forKey: .kind)
        case .fedEffectsUnsupported: try c.encode(Kind.fedEffectsUnsupported, forKey: .kind)
        case .storeCorrupt: try c.encode(Kind.storeCorrupt, forKey: .kind)
        case .storeUnavailable: try c.encode(Kind.storeUnavailable, forKey: .kind)
        case .storeMigrationFailed: try c.encode(Kind.storeMigrationFailed, forKey: .kind)
        case .storeLocked: try c.encode(Kind.storeLocked, forKey: .kind)
        case .reservationFailed: try c.encode(Kind.reservationFailed, forKey: .kind)
        case .persistenceFailed: try c.encode(Kind.persistenceFailed, forKey: .kind)
        case .cancelled: try c.encode(Kind.cancelled, forKey: .kind)
        case .suspended: try c.encode(Kind.suspended, forKey: .kind)
        case .disconnected: try c.encode(Kind.disconnected, forKey: .kind)
        case .callTimedOut: try c.encode(Kind.callTimedOut, forKey: .kind)
        case .moduleError(let code, let message, let hostRefusal, let detail):
            try c.encode(Kind.moduleError, forKey: .kind)
            try c.encode(code, forKey: .code)
            try c.encodeIfPresent(message, forKey: .message)
            try c.encodeIfPresent(hostRefusal, forKey: .hostRefusal)
            try c.encodeIfPresent(detail, forKey: .detail)
        case .mutationNotSent(let code, let message, let detail):
            try c.encode(Kind.mutationNotSent, forKey: .kind)
            try c.encode(code, forKey: .code)
            try c.encodeIfPresent(message, forKey: .message)
            try c.encodeIfPresent(detail, forKey: .detail)
        case .indeterminateMutation: try c.encode(Kind.indeterminateMutation, forKey: .kind)
        case .admissionQueueFull: try c.encode(Kind.admissionQueueFull, forKey: .kind)
        case .admissionQueueTimedOut: try c.encode(Kind.admissionQueueTimedOut, forKey: .kind)
        case .noEligibleCandidates(let failures):
            try c.encode(Kind.noEligibleCandidates, forKey: .kind); try c.encode(failures, forKey: .failures)
        case .allCandidatesFailed(let failures):
            try c.encode(Kind.allCandidatesFailed, forKey: .kind); try c.encode(failures, forKey: .failures)
        }
    }

    public var isTerminalProfileFailure: Bool {
        switch self {
        case .notDialOwner, .unsupportedEnrollmentClass, .storeLossReenrollmentRequired, .invalidProfile, .accountKeyMismatch,
             .accountDeleted, .protocolViolation, .noCommonVersion, .storeCorrupt, .storeUnavailable, .storeMigrationFailed,
             .reservationFailed, .persistenceFailed, .cancelled, .suspended:
            return true
        case .storeLocked:
            // No candidate can get past a store that cannot be read, so this
            // ends the dial attempt like the other store failures. It is
            // retryable one level up: the client has not recorded an opened
            // store, so its next connect opens the store again.
            return true
        default:
            return false
        }
    }
}

public enum FedAuthenticationKind: String, Codable, Sendable, Equatable {
    case relay
    case noise
}

public enum FedCarrierKind: String, Codable, Sendable, Equatable {
    case tcp
    case webSocket
}

public enum FedCandidateAttemptResult<Value: Sendable>: Sendable {
    case ready(Value)
    case candidateFailure(CandidateFailureReason)
    case terminal(FedFailure)
}

public enum FedDeadlineError: Error, Sendable, Equatable {
    case timedOut(FedCandidateStage)
}

public enum FedCarrierError: Error, Sendable, Equatable {
    case emptyRecord
    case recordTooLarge(declared: UInt32, maximum: UInt32)
    case incompleteRecord(expected: Int, actual: Int)
    case webSocketText
    case webSocketMessageEmpty
    case webSocketRecordMismatch(declared: UInt32, actualPayload: Int)
    case webSocketRecordSplit
    case webSocketMultipleRecords
    case carrierClosed
    case relayNotReady
    case invalidRelayChallenge
    case invalidRelayProof
    case relayReadyMissing
    /// The relay pipe closed with a typed rdv-wire application close code. The
    /// ladder and app classify dormancy vs partition vs auth/dead-pipe from it.
    case relayClosed(FedRelayCloseOutcome)
    case timeout(FedCandidateStage)
}

/// Returns whether a failure can advance to another candidate in the same dial.
public func fedFailurePermitsCandidateFallback(_ reason: CandidateFailureReason) -> Bool {
    reason.permitsCandidateFallback
}

/// Only transport failures enter automatic reconnect/backoff. Authentication,
/// responder-key pinning, and malformed or invalid input failures are suppressed
/// until credentials, configuration, or protocol input changes.
public func fedFailurePermitsAutomaticReconnect(_ reason: CandidateFailureReason) -> Bool {
    reason.permitsAutomaticReconnect
}

/// Human-readable text for every failure, written for someone who will read it
/// on a screen rather than in a debugger.
///
/// Without this, Swift renders a failure by dumping the enum's structure, so a
/// correct explanation reaches a person as `moduleError(code: "unknown_member",
/// message: Optional("..."))` — the wrapper is an artifact of how the value was
/// printed, not part of what went wrong, and it makes an accurate sentence read
/// like a crash. Each consumer that cares then writes its own unwrapping, which
/// only helps the consumers that think to write one.
///
/// Where a failure carries the remote module's own prose, that prose is used
/// verbatim: it is the only part of the failure that says what to do about it.
extension FedFailure: CustomStringConvertible {
    public var description: String {
        switch self {
        case .notDialOwner:
            return "This device is not the one responsible for opening the connection."
        case .unsupportedEnrollmentClass:
            return "This device's enrollment is not a kind this connection accepts."
        case .storeLossReenrollmentRequired:
            return "Local federation state was reset while this device's key survived; complete device re-enrollment before dialing. The serving side cannot distinguish this from a rollback replay until re-enrollment bumps the device's registry generation."
        case let .invalidProfile(field):
            return "The connection profile is not usable: '\(field)' is missing or malformed."
        case let .candidateRejected(reason):
            return "No usable network path: \(reason)."
        case let .candidateTimedOut(stage):
            return "Timed out while connecting, during \(stage)."
        case let .relayAuthenticationFailed(code):
            return "The relay refused this connection (\(code))."
        case .responderKeyMismatch:
            return "The remote device presented a different key than expected, so the connection was refused."
        case .accountKeyMismatch:
            return "The remote device belongs to a different account than expected."
        case .accountDeleted:
            return "Signed out."
        case .noiseAuthenticationFailed:
            return "The encrypted handshake failed to authenticate."
        case .pairingNotAccepted(let reason):
            switch reason {
            case .declined: return "The computer didn't accept this phone."
            case .expired: return "The computer didn't confirm in time. Scan a new code."
            default: return "Couldn't reach the computer. Show a new QR code on it, keep both on the same network, and scan again."
            }
        case .framingViolation:
            return "The remote device sent data this version cannot read."
        case let .protocolViolation(byeCode):
            // Two bye codes are authority terminals, not protocol errors, and
            // their SUBJECTS are opposite: `fed_tombstoned` is about the
            // RECIPIENT (this device was revoked by the sender), while
            // `fed_local_membership_fenced` is about the SENDER (its own
            // membership was fenced; this device is healthy). Rendering either
            // with the generic protocol-error text — or worse, each other's
            // text — tells the operator the opposite of the truth and invites
            // re-enrolling a device that has no problem. The strings are
            // pinned producer-side in callosum's test-vectors/fed-wire and
            // vendored in Fixtures/fed-terminal-bye-codes.jsonl.
            // A device that was revoked before it dialed never gets here: the
            // computer closes without a byte, to tell a stranger nothing.
            switch byeCode {
            case "fed_tombstoned":
                return "This device's access was revoked by the remote peer. Reconnecting will not help; re-enroll this device if access should be restored."
            case "fed_local_membership_fenced":
                return "The remote peer ended the session because its own account membership was fenced. No action is needed on this device."
            default:
                return "The connection was closed for a protocol error (\(byeCode))."
            }
        case .noCommonVersion(let older):
            switch older {
            case .us: return "This app is too old to talk to the computer. Update it."
            case .them: return "The computer's CortexKit is too old for this app. Update it there."
            case .unknown: return "This app and the computer have no common version. Update both."
            }
        case .catalogTargetUnavailable:
            return "That service is not currently offered by the remote device."
        case .fedBodyTooLarge:
            return "The message is too large to send over this connection."
        case .fedEffectsUnsupported:
            return "The remote device does not support this kind of request."
        case .storeCorrupt:
            return "Local stored data is damaged and could not be read."
        case .storeUnavailable:
            return "Local storage could not be opened."
        case .storeMigrationFailed:
            return "Local stored data could not be upgraded to the current format."
        case .storeLocked:
            return "Local stored data cannot be read until this device has been unlocked once since it started. Try again after unlocking."
        case .reservationFailed:
            return "Could not reserve capacity to send this request."
        case .persistenceFailed:
            return "Could not record this request locally before sending it."
        case .cancelled:
            return "Cancelled."
        case .suspended:
            return "The connection is suspended."
        case .disconnected:
            return "Disconnected before a reply arrived."
        case .callTimedOut:
            return "Timed out waiting for the remote service to reply."
        case let .moduleError(code, message, _, _):
            // The module's own prose says what to do about it, so prefer it and
            // fall back to the code only when no message was sent.
            return message ?? ScopeBindProofCodes.message(for: code) ?? "The remote service refused this request (\(code))."
        case let .mutationNotSent(code, _, _):
            return "This change was not sent and is safe to send again (\(code))."
        case .indeterminateMutation:
            return "It is not known whether this change was applied."
        case .admissionQueueFull:
            return "Too many requests are already waiting."
        case .admissionQueueTimedOut:
            return "Timed out waiting for an earlier request to finish."
        case let .noEligibleCandidates(failures):
            return "No network path to the remote device was usable (\(failures.count) tried)."
        case let .allCandidatesFailed(failures):
            return "Every network path to the remote device failed (\(failures.count) tried)."
        }
    }
}
