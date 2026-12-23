import Foundation
import CryptoKit

public struct FedPairingBatch: Sendable, Equatable {
    public let id: String
    public let state: State
    public let targets: [FedPairingBatchTarget]
    public let offerEndsBy: Date

    public var securityAlert: Bool {
        targets.contains { $0.state == .keyDisagrees || $0.state == .mismatch }
    }

    public enum State: Sendable, Equatable { case offered, pairing, ended(Outcome) }
    public enum Outcome: Sendable, Equatable { case completed, declined, cancelled }
}

public struct FedPairingBatchTarget: Sendable, Equatable {
    public let key: Data
    public let shortFingerprint: String
    public let name: String?
    /// The offering computer's unverified name claim, shown only with the rejected key's fingerprint.
    public let offeredName: String?
    public let state: FedPairingTargetState

    static func fingerprint(_ key: Data) -> String {
        Data(SHA256.hash(data: key).prefix(4)).lowercaseHex
    }
}

/// A transient stream on one pinned session. It does not reopen on reconnect.
public actor FedPairingOfferWatch: AsyncSequence {
    public typealias Element = FedPairingBatch
    public typealias AsyncIterator = AsyncStream<Element>.Iterator

    private nonisolated let stream: AsyncStream<Element>
    private let close: @Sendable () async -> Void

    init(stream: AsyncStream<Element>, close: @escaping @Sendable () async -> Void) {
        self.stream = stream
        self.close = close
    }

    public nonisolated func makeAsyncIterator() -> AsyncIterator { stream.makeAsyncIterator() }

    public func cancel() async { await close() }

    deinit {
        let close = close
        Task { await close() }
    }
}

public enum FedPairingTargetState: Sendable, Equatable {
    case willPair, alreadyPaired, keyDisagrees, declined
    case waiting, pairing
    case paired(FedPairingGrant)
    case notGranted(code: String)
    case skipped(code: String)
    case expired, mismatch, resultUnknown
    /// The app ended this pairing itself, as it had no proof for it
    /// (`FedPairingProofUnavailable`).
    case proofUnavailable
}
