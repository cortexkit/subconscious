import Foundation

/// Closed public connection-state vocabulary. Machine-readable and Sendable.
public enum FedConnectionState: Sendable, Equatable {
    case idle
    case dialing(attemptID: String, candidateID: String, stage: FedCandidateStage)
    case authenticating(attemptID: String, candidateID: String, kind: FedAuthenticationKind)
    /// Authenticated on a relay pipe and waiting for the PEER to arrive on it.
    ///
    /// Distinct from `authenticating` because it is a different axis: the other
    /// dial states describe work THIS side is doing, where slowness is
    /// suspicious. This one describes being finished and waiting on someone
    /// else, where waiting is expected for the whole window and means nothing is
    /// wrong. Reporting the two as one term is what lets a healthy meeting read
    /// as a stall.
    ///
    /// `untilEpochMs` is an ABSOLUTE wall-clock instant taken from the grant's
    /// expiry — the same value the barrier itself is bounded by, and the same
    /// one the peer holds. A remaining-duration would reintroduce, at the
    /// observation layer, exactly the drift that anchoring the barrier removed:
    /// an observer computing `now + remaining` lands on a different instant than
    /// the peer.
    ///
    /// A consumer must NOT retry while in this state. Retrying mints a fresh
    /// grant and therefore a fresh pipe id, so the peer arrives at a pipe this
    /// side has already abandoned — it does not merely fail to help, it
    /// guarantees the miss. `isRetryable` answers this from the state alone.
    case awaitingPeer(attemptID: String, candidateID: String, pipeID: String, untilEpochMs: UInt64)
    case negotiating(attemptID: String, candidateID: String)
    case ready(sessionID: String)
    case reconnectWaiting(deadlineNanoseconds: UInt64, lastFailure: FedFailure)
    case dormant
    case disconnected(reason: FedFailure)

    /// Whether a consumer may start a new dial attempt from this state.
    ///
    /// False during `awaitingPeer` for the reason above: a retry there destroys
    /// a meeting that was about to succeed. False during states that are already
    /// making progress, since a second attempt would race the first.
    public var isRetryable: Bool {
        switch self {
        case .idle, .dormant, .disconnected, .reconnectWaiting:
            return true
        case .dialing, .authenticating, .awaitingPeer, .negotiating, .ready:
            return false
        }
    }
}

/// Role of an established Noise+fed session relative to rekey.
public enum FedSessionRole: String, Sendable, Equatable {
    case primary
    case draining
    case replacement
}

/// The app's version and build number, as it tells them to a computer so that
/// a person can see which build a device runs. It's only what the app says of
/// itself: a computer may show it, but decides nothing by it.
public struct FedAppVersion: Sendable, Equatable {
    public let version: String
    public let build: String

    /// Nil unless both have 1 to 32 characters of `A-Z a-z 0-9 . _ + -`.
    /// Connected Devices ignores any other, so it isn't sent.
    public init?(version: String, build: String) {
        let allowed = Set("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._+-")
        guard [version, build].allSatisfy({ (1...32).contains($0.count) && $0.allSatisfy(allowed.contains) }) else { return nil }
        self.version = version
        self.build = build
    }
}

/// Local hello policy values validated before dialing.
public struct FedHelloPolicy: Sendable, Equatable {
    public var maxBodyBytes: UInt64
    public var maxInFlight: UInt64
    public var keepaliveIntervalMs: UInt64
    public var deviceName: String
    public var features: [String]
    /// Goes out in the hello of ordinary sessions, not of share sessions. Nil,
    /// the default, sends nothing. Computers that don't know it ignore it.
    public var appVersion: FedAppVersion?
    /// Whether sessions answer a computer that offers the quantum-safe
    /// exchange. On by default. Off makes this device look like an older
    /// version: it connects, and only the handshake's own key exchange protects
    /// the session. It never enters the hello.
    public var quantumSafeLink = true

    public static let defaultMaxBodyBytes: UInt64 = 16_777_216
    public static let defaultMaxInFlight: UInt64 = 64
    public static let defaultKeepaliveIntervalMs: UInt64 = 15_000

    public init(
        maxBodyBytes: UInt64 = defaultMaxBodyBytes,
        maxInFlight: UInt64 = defaultMaxInFlight,
        keepaliveIntervalMs: UInt64 = defaultKeepaliveIntervalMs,
        deviceName: String = "subc-fed",
        // `effects-v2` is used only when the peer's hello carries it too.
        features: [String] = ["mgmt-v1", "effects-v1", FedEffectsV2Codec.feature, "subscribe-v1", FedFramedBodyCodec.feature]
    ) throws {
        guard (4_096...UInt64(UInt32.max)).contains(maxBodyBytes) else {
            throw FedFailure.invalidProfile(field: "max_body_bytes")
        }
        guard (1...4_096).contains(maxInFlight) else {
            throw FedFailure.invalidProfile(field: "max_in_flight")
        }
        guard (1_000...60_000).contains(keepaliveIntervalMs) else {
            throw FedFailure.invalidProfile(field: "keepalive_interval_ms")
        }
        guard deviceName.utf8.count <= 256 else {
            throw FedFailure.invalidProfile(field: "device_name")
        }
        guard features.count <= 64 else {
            throw FedFailure.invalidProfile(field: "features")
        }
        self.maxBodyBytes = maxBodyBytes
        self.maxInFlight = maxInFlight
        self.keepaliveIntervalMs = keepaliveIntervalMs
        self.deviceName = deviceName
        self.features = features
    }
}

/// Result of processing both hellos.
public struct FedNegotiatedSession: Sendable, Equatable {
    public let version: UInt64
    public let features: Set<String>
    /// Every feature the peer's own hello listed, before intersecting with
    /// ours. Use it to learn what the peer can serve on other session kinds:
    /// a computer lists `share-v1` here although an ordinary session never
    /// negotiates it, because share frames belong only on a share session.
    public var peerAdvertisedFeatures: Set<String> = []
    public let peerMaxBodyBytes: UInt64
    public let peerMaxInFlight: UInt64
    public var peerMaxSubscriptions: UInt64? = nil
    public let peerKeepaliveIntervalMs: UInt64
    public let peerIncarnation: String
    public let peerLedgerEpoch: String
    public let peerDeviceName: String
    /// The peer's announced machine name, not a trust or pinning authority.
    /// Nil when the hello did not announce one (normal for older peers and phones).
    public let peerMachineID: String?
    public let localMaxBodyBytes: UInt64
    public let localKeepaliveIntervalMs: UInt64
    public let connectionAttemptID: String?

    public var effectsEnabled: Bool { features.contains("effects-v1") }
    public var managementEnabled: Bool { features.contains("mgmt-v1") }
}
