import Foundation

/// What the reply frame that finished a management call carried, for logging.
/// Never the body itself: only its size.
public struct FedReplyFacts: Sendable, Equatable {
    /// The terminal kind the wire spells `k` (for example `response` or `error`).
    /// Defaults to `error` when `k` is missing.
    public let kind: String
    /// The error code of an error reply, if present. Nil for success replies.
    public let errorCode: String?
    /// True when the reply carried no body bytes.
    public let bodyOmitted: Bool
    /// The reply body's size in bytes.
    public let bodyBytes: Int

    public init(kind: String, errorCode: String?, bodyOmitted: Bool, bodyBytes: Int) {
        self.kind = kind
        self.errorCode = errorCode
        self.bodyOmitted = bodyOmitted
        self.bodyBytes = bodyBytes
    }
}

/// Where the time went in one completed management call, in milliseconds.
///
/// The phases are consecutive, so a slow call shows which one was slow:
/// - `admitMs`: from the call starting to its request being ready to send. For a
///   mutation this includes waiting for reconnect reconciliation, the admission
///   permit and the durable intent write.
/// - `roundTripMs`: from handing the request to the transport to the reply's
///   bytes arriving. This is the network plus the peer.
/// - `queuedMs`: from the reply's bytes arriving to this client starting to
///   handle them (decoding, and any earlier frame in the same read).
/// - `terminalMs`: handling the reply. For a mutation this is the durable
///   terminal commit.
/// - `totalMs`: from the call starting to its reply being handled.
///
/// `reply` describes the terminal reply frame without exposing its body.
///
/// Measured on the client's monotonic clock. The dispatch runs concurrently
/// with the reply's arrival, so the local durable "sent" write can overlap
/// `roundTripMs` rather than add to it.
public struct FedCallTimings: Sendable, Equatable {
    public let method: String
    public let isMutation: Bool
    public let admitMs: UInt64
    public let roundTripMs: UInt64
    public let queuedMs: UInt64
    public let terminalMs: UInt64
    public let totalMs: UInt64
    public let reply: FedReplyFacts

    public init(
        method: String,
        isMutation: Bool,
        admitMs: UInt64,
        roundTripMs: UInt64,
        queuedMs: UInt64,
        terminalMs: UInt64,
        totalMs: UInt64,
        reply: FedReplyFacts
    ) {
        self.method = method
        self.isMutation = isMutation
        self.admitMs = admitMs
        self.roundTripMs = roundTripMs
        self.queuedMs = queuedMs
        self.terminalMs = terminalMs
        self.totalMs = totalMs
        self.reply = reply
    }
}
