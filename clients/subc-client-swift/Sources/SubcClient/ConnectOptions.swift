import Foundation

extension SubcClient {
    public struct ConnectOptions: Sendable {
        /// Dial only the first endpoint, and only if it is a numeric loopback address.
        public let requireLocalEndpoint: Bool
        /// A fresh budget for connecting, each route open, and each unary RPC.
        /// A nonpositive duration expires before socket I/O.
        public let timeout: Duration?

        public init(requireLocalEndpoint: Bool = false, timeout: Duration? = nil) {
            self.requireLocalEndpoint = requireLocalEndpoint
            self.timeout = timeout
        }
    }
}

public enum LocalEndpointError: LocalizedError, Equatable, CustomStringConvertible {
    case nonNumericHost
    case nonLoopbackIPv4
    case nonLoopbackIPv6
    case nonLoopbackMappedIPv6

    public var description: String {
        switch self {
        case .nonNumericHost: "local-only connection requires a numeric loopback address; host name or invalid address refused"
        case .nonLoopbackIPv4: "local-only connection refused a non-loopback IPv4 endpoint"
        case .nonLoopbackIPv6: "local-only connection refused a non-loopback IPv6 endpoint"
        case .nonLoopbackMappedIPv6: "local-only connection refused a non-loopback IPv4-mapped IPv6 endpoint"
        }
    }

    public var errorDescription: String? { description }
}

/// A deadline expired and the client closed the connection.
public enum SubcTimeoutError: LocalizedError, Equatable, CustomStringConvertible {
    case connect
    case routeOpen
    /// No bytes of the request were accepted for transmission.
    case callNotSent
    /// Request bytes were accepted for transmission, but no terminal reply was observed.
    case callOutcomeUnknown

    public var description: String {
        switch self {
        case .connect: "connection timed out"
        case .routeOpen: "route open timed out"
        case .callNotSent: "call timed out: not sent"
        case .callOutcomeUnknown: "call timed out: outcome unknown"
        }
    }

    public var errorDescription: String? { description }
}

func socketDeadline(after duration: Duration) -> TimeInterval {
    let parts = duration.components
    let seconds = Double(parts.seconds) + Double(parts.attoseconds) / 1e18
    return ProcessInfo.processInfo.systemUptime + seconds
}
