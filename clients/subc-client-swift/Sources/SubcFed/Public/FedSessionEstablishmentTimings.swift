/// Establishment facts for one ready FED session.
///
/// All timestamps use the same client monotonic clock as `FedCallTimings`.
/// Subtract timestamps within the session to get elapsed milliseconds.
public struct FedSessionEstablishmentTimings: Sendable, Equatable {
    /// When the transport became ready and FED establishment began.
    public let transportReadyAtMs: UInt64
    /// When the client received the peer's FED hello.
    public let peerHelloReceivedAtMs: UInt64
    /// The outcome of the optional App Attest session assertion.
    public let appAttest: FedAppAttestOutcome
    /// When the provider returned the non-empty assertion, only if its frame
    /// was successfully written. This timestamp excludes the transport write.
    public let appAttestReturnedAtMs: UInt64?
    /// When the client finished sending its initial catalog.
    public let localCatalogSentAtMs: UInt64
    /// When the peer's initial catalog was fully applied.
    public let peerCatalogAppliedAtMs: UInt64
    /// When the client published the ready snapshot.
    public let readyPublishedAtMs: UInt64
    /// Encoded body bytes in the local initial catalog, across all pieces.
    public let localCatalogBytes: Int
    /// Encoded body bytes in the peer's initial catalog, across all pieces.
    public let peerCatalogBytes: Int
}

/// What the client did with the App Attest session assertion.
public enum FedAppAttestOutcome: Sendable, Equatable {
    /// No provider or no handshake hash was available.
    case notConfigured
    /// The assertion was written to the transport. This does not confirm peer validation.
    case sent
    /// The provider threw or returned an empty assertion; no assertion was sent.
    case failed(FedAppAttestFailure)
}

/// App Attest failure facts for connection logs, without error text.
public struct FedAppAttestFailure: Sendable, Equatable {
    public enum Kind: Sendable, Equatable {
        /// No stored App Attest key reference was found.
        case keyMissing
        /// The stored key is invalid and needs attesting again.
        case keyInvalid
        /// Apple's App Attest service is unreachable or busy.
        case serviceUnavailable
        /// Keychain access failed, for example while the device was locked.
        case keychainUnavailable
        /// App Attest is unsupported on this device.
        case notSupported
        /// The assertion failed without a more specific classification.
        case unclassified
    }

    public let kind: Kind
    /// An optional numeric error code supplied by the app's provider.
    public let code: Int?

    public init(kind: Kind, code: Int? = nil) {
        self.kind = kind
        self.code = code
    }
}
