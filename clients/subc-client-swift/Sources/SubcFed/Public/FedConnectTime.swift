/// How long one connection took, for comparing connections with and without the
/// quantum-safe exchange. See `SubcFedClient.setConnectTimeHandler(_:)`.
public struct FedConnectTime: Sendable, Equatable {
    /// Whether the session has the quantum-safe exchange.
    public let hasQuantumSafeLink: Bool
    /// The kind of path that the session uses. Only compare the same kind.
    public let candidateClass: FedCandidateClass
    /// Paths that failed earlier in the same attempt. Their time is in the
    /// durations, so leave a connection out of a comparison unless this is 0.
    public let failedCandidates: Int
    /// From opening the first carrier to the session being ready for calls.
    public let dialToReady: Duration
    /// From opening the first carrier to the arrival of the first answer to a
    /// call. It includes the time until the app makes that call.
    public let dialToFirstAnswer: Duration
}
