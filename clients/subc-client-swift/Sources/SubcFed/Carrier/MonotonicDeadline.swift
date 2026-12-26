import Foundation

public protocol FedMonotonicClock: Sendable {
    func nowNanoseconds() -> UInt64
    func sleep(untilNanoseconds: UInt64) async throws
}

public struct SystemFedMonotonicClock: FedMonotonicClock, Sendable {
    public init() {}

    public func nowNanoseconds() -> UInt64 {
        DispatchTime.now().uptimeNanoseconds
    }

    public func sleep(untilNanoseconds: UInt64) async throws {
        let now = nowNanoseconds()
        guard untilNanoseconds > now else { return }
        try await Task.sleep(nanoseconds: untilNanoseconds - now)
    }
}

/// A stage policy is expressed as Duration so tests can use millisecond-sized
/// budgets without depending on a wall clock or Date arithmetic.
public struct FedStageDeadlinePolicy: Sendable, Equatable {
    public var carrierConnect: Duration
    public var webSocketUpgrade: Duration
    public var relayAuthentication: Duration
    public var noiseHandshake: Duration
    public var fedNegotiation: Duration
    /// Budget for each of the relay WebSocket upgrade and challenge/proof
    /// exchange. The wait for the peer to arrive has its own deadline.
    public var relayConnect: Duration

    public init(
        carrierConnect: Duration = .seconds(3),
        webSocketUpgrade: Duration = .seconds(3),
        relayAuthentication: Duration = .seconds(3),
        noiseHandshake: Duration = .seconds(10),
        fedNegotiation: Duration = .seconds(10),
        relayConnect: Duration = .seconds(3)
    ) {
        self.carrierConnect = carrierConnect
        self.webSocketUpgrade = webSocketUpgrade
        self.relayAuthentication = relayAuthentication
        self.noiseHandshake = noiseHandshake
        self.fedNegotiation = fedNegotiation
        self.relayConnect = relayConnect
    }

    public func duration(for stage: FedCandidateStage) -> Duration {
        switch stage {
        case .carrierConnect: return carrierConnect
        case .webSocketUpgrade: return webSocketUpgrade
        case .relayAuthentication: return relayAuthentication
        case .noiseHandshake: return noiseHandshake
        case .fedNegotiation: return fedNegotiation
        }
    }

    public func nanoseconds(for stage: FedCandidateStage) -> UInt64 {
        fedDurationNanoseconds(duration(for: stage))
    }
}

/// The public dial policy is an alias so deadline code stays independent of the
/// higher-level connection state machine.
public typealias FedDialPolicy = FedStageDeadlinePolicy

public func fedDurationNanoseconds(_ duration: Duration) -> UInt64 {
    let components = duration.components
    guard components.seconds >= 0, components.attoseconds >= 0 else { return 0 }
    let seconds = UInt64(components.seconds)
    let whole = seconds.multipliedReportingOverflow(by: 1_000_000_000)
    guard !whole.overflow else { return UInt64.max }
    let nanos = UInt64(components.attoseconds / 1_000_000_000)
    let result = whole.partialValue.addingReportingOverflow(nanos)
    return result.overflow ? UInt64.max : result.partialValue
}

public struct FedStageDeadlineRunner: Sendable {
    public let clock: any FedMonotonicClock

    public init(clock: any FedMonotonicClock) {
        self.clock = clock
    }

    public func run<Value: Sendable>(
        stage: FedCandidateStage,
        duration: Duration,
        operation: @escaping @Sendable () async throws -> Value
    ) async throws -> Value {
        try await run(stage: stage, duration: duration, discard: nil, operation: operation)
    }

    /// For an operation that opens something: `discard` gets a value that comes
    /// after the deadline, because nobody else could close it.
    func run<Value: Sendable>(
        stage: FedCandidateStage,
        duration: Duration,
        discard: (@Sendable (Value) async -> Void)?,
        operation: @escaping @Sendable () async throws -> Value
    ) async throws -> Value {
        let now = clock.nowNanoseconds()
        let delta = fedDurationNanoseconds(duration)
        let deadline: UInt64
        let sum = now.addingReportingOverflow(delta)
        deadline = sum.overflow ? UInt64.max : sum.partialValue

        return try await run(stage: stage, deadline: deadline, race: FedDeadlineRace(), discard: discard, operation: operation)
    }

    /// Bounds an operation without waiting for it to cooperate with cancellation.
    func runCancellable<Value: Sendable>(
        stage: FedCandidateStage,
        deadline: UInt64,
        operation: @escaping @Sendable () async throws -> Value
    ) async throws -> Value {
        let race = FedDeadlineRace<Value>()
        return try await withTaskCancellationHandler {
            try Task.checkCancellation()
            return try await run(stage: stage, deadline: deadline, race: race, discard: nil, operation: operation)
        } onCancel: {
            Task { await race.finish(.failure(CancellationError())) }
        }
    }

    private func run<Value: Sendable>(
        stage: FedCandidateStage,
        deadline: UInt64,
        race: FedDeadlineRace<Value>,
        discard: (@Sendable (Value) async -> Void)?,
        operation: @escaping @Sendable () async throws -> Value
    ) async throws -> Value {
        try await withCheckedThrowingContinuation { continuation in

            // These are intentionally unstructured. A task group waits for every
            // child after cancellation, but carrier I/O is not required to honor
            // cancellation. The caller's failure path closes any carrier owned by
            // an operation that remains suspended after this deadline returns.
            let operationTask = Task {
                do {
                    try Task.checkCancellation()
                    let value = try await operation()
                    if await !race.finish(.success(value)) { await discard?(value) }
                } catch {
                    await race.finish(.failure(error))
                }
            }
            let timeoutTask = Task {
                do {
                    try await clock.sleep(untilNanoseconds: deadline)
                    await race.finish(.failure(FedDeadlineError.timedOut(stage)))
                } catch is CancellationError {
                    // Another racer completed first and cancelled this timer.
                } catch {
                    await race.finish(.failure(error))
                }
            }
            Task {
                await race.install(continuation, tasks: [operationTask, timeoutTask])
            }
        }
    }

    public func run<Value: Sendable>(
        stage: FedCandidateStage,
        policy: FedStageDeadlinePolicy,
        operation: @escaping @Sendable () async throws -> Value
    ) async throws -> Value {
        try await run(stage: stage, duration: policy.duration(for: stage), operation: operation)
    }
}

private actor FedDeadlineRace<Value: Sendable> {
    private var continuation: CheckedContinuation<Value, Error>?
    private var earlyResult: Result<Value, Error>?
    private var didFinish = false
    private var tasks: [Task<Void, Never>] = []

    func install(_ continuation: CheckedContinuation<Value, Error>, tasks: [Task<Void, Never>]) {
        if let earlyResult {
            self.earlyResult = nil
            tasks.forEach { $0.cancel() }
            continuation.resume(with: earlyResult)
        } else {
            self.continuation = continuation
            self.tasks = tasks
        }
    }

    /// Whether this result is the one that the caller gets.
    @discardableResult
    func finish(_ result: Result<Value, Error>) -> Bool {
        guard !didFinish else { return false }
        didFinish = true
        guard let continuation else {
            earlyResult = result
            return true
        }
        self.continuation = nil
        let tasks = tasks
        self.tasks.removeAll()
        tasks.forEach { $0.cancel() }
        continuation.resume(with: result)
        return true
    }
}

public struct FedCandidateFailureAccumulator: Sendable {
    private var failures: [CandidateFailure] = []

    public init() {}

    public mutating func append(candidateID: String, stage: FedCandidateStage, reason: CandidateFailureReason) {
        failures.append(CandidateFailure(candidateID: candidateID, stage: stage, reason: reason))
    }

    public var orderedFailures: [CandidateFailure] { failures }

    public var aggregateFailure: FedFailure? {
        guard !failures.isEmpty else { return nil }
        return .allCandidatesFailed(failures)
    }

    public var hasRetryablePartition: Bool {
        failures.contains { $0.reason.permitsAutomaticReconnect }
    }
}

public func fedCandidateFailure(
    candidateID: String,
    stage: FedCandidateStage,
    error: Error
) -> CandidateFailureReason? {
    if FedPushServiceRefusal.isAccountDeleted(error) { return nil }
    if let deadline = error as? FedDeadlineError {
        return .timedOut(deadlineStage(deadline))
    }
    if let noise = error as? FedNoiseError {
        switch noise {
        case .pinnedResponderKeyMismatch:
            return .responderKeyMismatch
        case .authenticationFailed, .invalidMessage, .invalidHandshakePayload:
            return .noiseAuthenticationFailed
        default:
            break
        }
    }
    if let carrier = error as? FedCarrierError {
        switch carrier {
        case .timeout(let timedOutStage): return .timedOut(timedOutStage)
        case .webSocketText, .webSocketMessageEmpty, .webSocketRecordMismatch,
             .webSocketRecordSplit, .webSocketMultipleRecords, .emptyRecord,
             .recordTooLarge, .incompleteRecord:
            return .transport(.webSocket)
        case .carrierClosed: return .transport(.eof)
        case .relayNotReady, .invalidRelayChallenge, .invalidRelayProof, .relayReadyMissing:
            return .relayAuthenticationFailed(code: "relay_authentication_failed")
        case .relayClosed(let outcome): return relayCloseFailureReason(outcome)
        }
    }
    if let failure = error as? FedFailure {
        switch failure {
        case .candidateRejected(let reason): return .rejected(reason)
        case .candidateTimedOut(let timedOutStage): return .timedOut(timedOutStage)
        case .relayAuthenticationFailed(let code): return .relayAuthenticationFailed(code: code)
        case .responderKeyMismatch: return .responderKeyMismatch
        case .noiseAuthenticationFailed: return .noiseAuthenticationFailed
        default: return nil
        }
    }
    if let webSocket = error as? FedWebSocketError {
        return webSocketFailureReason(webSocket)
    }
    return .transport(.otherTransport)
}

/// Map a WebSocket transport failure into the candidate-failure vocabulary. An
/// upgrade failure carries the URLError code precisely so the cause survives to
/// the caller: without this arm it collapses into `otherTransport` and the code
/// is discarded, which is the difference between naming a DNS or refused-
/// connection fault and reporting an unhelpful catch-all.
private func webSocketFailureReason(_ error: FedWebSocketError) -> CandidateFailureReason? {
    switch error {
    case .close(let code):
        // Auth-class closes must not be reported as ordinary transport faults:
        // they suppress reconnect until a fresh grant is minted, whereas a
        // partition-equivalent close is safe to fall through and retry.
        switch code {
        case .accountDeleted:
            return nil
        case .authFailed, .revoked, .consumed, .violation:
            return .relayAuthenticationFailed(code: "relay_close_\(code.rawValue)")
        case .pressure:
            return .transport(.relayPressure)
        case .superseded:
            // 4002 is NOT a transport fault, and classifying it as one is a loop:
            // the server evicts when a SECOND socket completes hello, so a
            // reconnect opens a socket that evicts the next one, reporting 4002
            // again. Its own reason keeps it out of permitsAutomaticReconnect.
            return .supersededBySecondConnection
        case .idle, .peerClosed, .frameCap:
            return .transport(.webSocket)
        }
    case .unsupportedMessage:
        return .transport(.webSocket)
    case .connectionFailed, .upgradeForbidden, .upgradeRequired:
        return .transport(.webSocket)
    case .upgradeFailed(let urlErrorCode, _):
        guard let urlErrorCode else { return .transport(.webSocket) }
        switch urlErrorCode {
        case URLError.cannotFindHost.rawValue, URLError.dnsLookupFailed.rawValue:
            return .transport(.dns)
        case URLError.cannotConnectToHost.rawValue:
            return .transport(.connectionRefused)
        case URLError.networkConnectionLost.rawValue:
            return .transport(.connectionReset)
        case URLError.notConnectedToInternet.rawValue:
            return .transport(.networkUnreachable)
        case URLError.secureConnectionFailed.rawValue,
             URLError.serverCertificateUntrusted.rawValue,
             URLError.serverCertificateHasBadDate.rawValue,
             URLError.serverCertificateNotYetValid.rawValue,
             URLError.serverCertificateHasUnknownRoot.rawValue:
            return .transport(.tls)
        default:
            // Still better than the catch-all: the failure is known to be the
            // WebSocket upgrade rather than an unclassified transport fault.
            return .transport(.webSocket)
        }
    }
}

/// Map a typed relay-pipe close to the candidate-failure vocabulary. Partition-
/// equivalent closes (idle dormancy, peer_closed, pressure, frame cap, generic
/// transport) become ordinary transport failures so the ladder may fall through
/// and the session may reconnect; auth/dead-pipe/revoked/violation closes become
/// relay-authentication failures, which suppress automatic reconnect until a
/// fresh relay_open mints a new grant (docs/rdv-wire.md §7.3).
private func relayCloseFailureReason(_ outcome: FedRelayCloseOutcome) -> CandidateFailureReason? {
    switch outcome {
    case .accountDeleted:
        return nil
    case .idle, .peerClosed:
        return .transport(.eof)
    case .pressure:
        return .transport(.relayPressure)
    case .frameCap, .transport:
        return .transport(.webSocket)
    case .revoked, .authFailed, .deadPipe, .violation:
        return .relayAuthenticationFailed(code: "relay_\(outcome)")
    }
}

private func deadlineStage(_ error: FedDeadlineError) -> FedCandidateStage {
    guard case .timedOut(let stage) = error else { fatalError("unreachable deadline error") }
    return stage
}

/// Runs candidates in supplied order while keeping candidate-local failures
/// separate from profile-wide terminal failures. The caller's attempt closure
/// owns the stage operations; this runner only applies the typed classification.
public struct FedCandidateFallbackRunner: Sendable {
    public let clock: any FedMonotonicClock
    public let policy: FedStageDeadlinePolicy

    public init(clock: any FedMonotonicClock, policy: FedStageDeadlinePolicy = FedStageDeadlinePolicy()) {
        self.clock = clock
        self.policy = policy
    }

    public func run<Value: Sendable>(
        candidateIDs: [String],
        attempt: @escaping @Sendable (String, FedStageDeadlineRunner, FedStageDeadlinePolicy) async throws -> Value
    ) async throws -> Value {
        var failures = FedCandidateFailureAccumulator()
        let stageRunner = FedStageDeadlineRunner(clock: clock)
        for candidateID in candidateIDs {
            do {
                return try await attempt(candidateID, stageRunner, policy)
            } catch is CancellationError {
                throw FedFailure.cancelled
            } catch let failure as FedFailure {
                if failure.isTerminalProfileFailure || !isCandidateLocalFailure(failure) {
                    throw failure
                }
                guard let reason = fedCandidateFailure(candidateID: candidateID, stage: .carrierConnect, error: failure) else {
                    throw failure
                }
                failures.append(candidateID: candidateID, stage: failureStage(reason), reason: reason)
            } catch {
                guard let reason = fedCandidateFailure(candidateID: candidateID, stage: .carrierConnect, error: error) else {
                    throw error
                }
                failures.append(candidateID: candidateID, stage: failureStage(reason), reason: reason)
            }
        }
        throw FedFailure.allCandidatesFailed(failures.orderedFailures)
    }

    private func isCandidateLocalFailure(_ failure: FedFailure) -> Bool {
        switch failure {
        case .candidateRejected, .candidateTimedOut, .relayAuthenticationFailed,
             .responderKeyMismatch, .noiseAuthenticationFailed:
            return true
        default:
            return false
        }
    }

    private func failureStage(_ reason: CandidateFailureReason) -> FedCandidateStage {
        switch reason {
        case .timedOut(let stage): return stage
        case .relayAuthenticationFailed: return .relayAuthentication
        case .responderKeyMismatch, .noiseAuthenticationFailed: return .noiseHandshake
        case .rejected, .transport: return .carrierConnect
        // Eviction happens on the control WebSocket, whose upgrade is the stage
        // this maps to; it is not a fault of the candidate being dialled.
        case .supersededBySecondConnection: return .webSocketUpgrade
        }
    }
}
