/// Establishment facts for one ready FED session.
///
/// All timestamps use the same client monotonic clock as `FedCallTimings`.
/// Subtract timestamps within the session to get elapsed milliseconds.
public struct FedSessionEstablishmentTimings: Sendable, Equatable {
    /// When the transport became ready and FED establishment began.
    public let transportReadyAtMs: UInt64
    /// When the client received the peer's FED hello.
    public let peerHelloReceivedAtMs: UInt64
    /// When the App Attest provider returned or threw, or nil if it was not called.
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
