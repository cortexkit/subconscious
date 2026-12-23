import Foundation

/// Finds the connection for one pairing by code. Two legs run side by side: the
/// addresses in the code, one after the other, and a relay pipe from the account
/// service for computers that those addresses don't reach. The pairing itself is
/// the same on both; only the carrier differs.
///
/// Both legs may connect at the same time, but only one at a time may shake
/// hands. The computer uses the code up before it answers the first handshake
/// message, so a second handshake in parallel could spend the code on the
/// connection that loses.
actor FedPairingRace {
    typealias Connected = (session: FedNoiseRecordSession, handshakeHash: Data)

    /// How long the first address may try alone. A computer in the same network
    /// answers well within it, so the usual pairing asks for no relay pipe.
    static let relayHeadStart: UInt64 = 1_000_000_000

    private let qr: FedPairingQR
    private let staticKey: FedNoiseKeyPair
    private let factory: FedNetworkDialFactory
    /// Nil when this phone can't open a relay pipe to the computer.
    private let rendezvous: FedRendezvousClient?
    private let clock: any FedMonotonicClock
    private let policy: FedDialPolicy
    private let entropy: any FedNoiseEntropy

    private var outcome: Result<Connected, Error>?
    private var continuation: CheckedContinuation<Result<Connected, Error>, Never>?
    private var directEnded = false
    private var relayStarted = false
    private var relayEnded = false
    private var relayTimer: Task<Void, Never>?
    private var relayGrant: Task<(FedRelayCandidate, Data), Error>?
    private var sockets: [ObjectIdentifier: FedPairingSocket] = [:]
    private var shakingHands = false
    /// The leg that has a connection while the other one shakes hands.
    private var waitingForTurn: CheckedContinuation<Bool, Never>?
    var isWaitingForTurn: Bool { waitingForTurn != nil }

    init(qr: FedPairingQR, staticKey: FedNoiseKeyPair, factory: FedNetworkDialFactory, rendezvous: FedRendezvousClient?,
         clock: any FedMonotonicClock, policy: FedDialPolicy, entropy: any FedNoiseEntropy) {
        self.qr = qr
        self.staticKey = staticKey
        self.factory = factory
        // Of two devices only the one with the lower key may open a pipe.
        self.rendezvous = FedDialLadder.relayInitiatesOpen(
            localPublicKey: staticKey.publicKey, responderPublicKey: qr.computerStaticPublicKey) ? rendezvous : nil
        self.clock = clock
        self.policy = policy
        self.entropy = entropy
    }

    /// Returns the first connection whose handshake completes; the caller owns
    /// it. Throws `.pairingNotAccepted(reason: .noAnswer)` once both legs have
    /// failed, and `.cancelled` after `cancel()` or when its task is cancelled.
    func run() async throws -> Connected {
        let result = await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                if let outcome {
                    continuation.resume(returning: outcome)
                } else {
                    self.continuation = continuation
                    start()
                }
            }
        } onCancel: {
            Task { await self.finish(.failure(FedFailure.cancelled)) }
        }
        await cleanUp()
        return try result.get()
    }

    /// Ends both legs. When it returns, their open carriers are closed and the
    /// rendezvous client no longer waits for a pipe.
    func cancel() async {
        finish(.failure(FedFailure.cancelled))
        await cleanUp()
    }

    // MARK: - Legs

    private func start() {
        if !qr.hints.isEmpty, rendezvous != nil {
            let start = clock.nowNanoseconds().addingReportingOverflow(Self.relayHeadStart)
            let clock = clock
            relayTimer = Task {
                // A timer that fails must not keep the relay from being tried.
                try? await clock.sleep(untilNanoseconds: start.overflow ? .max : start.partialValue)
                guard !Task.isCancelled else { return }
                startRelay()
            }
        }
        Task { await runDirect() }
    }

    private func runDirect() async {
        let clock = clock, policy = policy
        for hint in qr.hints {
            await attempt { try await $0.openPairingTCP(host: hint.ipv4, port: hint.port, clock: clock, policy: policy) }
        }
        directEnded = true
        startRelay()
    }

    private func startRelay() {
        guard outcome == nil, !relayStarted else { return }
        relayStarted = true
        relayTimer?.cancel()
        Task {
            await runRelay()
            relayEnded = true
            endIfBothLegsFailed()
        }
    }

    private func runRelay() async {
        guard outcome == nil, let rendezvous else { return }
        let staticKey = staticKey, clock = clock, policy = policy, entropy = entropy
        let computer = qr.computerStaticPublicKey.lowercaseHex
        let grant = Task {
            // The pipe is issued to the key that the control connection signed in with.
            guard await rendezvous.remotePairIdentity().x25519Key.publicKey == staticKey.publicKey else {
                throw FedRemotePairingError.unavailable
            }
            let nonce = try entropy.randomBytes(count: 16).lowercaseHex
            try Task.checkCancellation()
            return try await rendezvous.remotePairRelay(peer: computer, openNonce: nonce, clock: clock,
                                                        timeout: policy.carrierConnect)
        }
        relayGrant = grant
        guard let (candidate, companionKey) = try? await grant.value else { return }
        await attempt {
            try await $0.openPairingRelay(candidate, staticKey: staticKey, companionKey: companionKey,
                                          clock: clock, policy: policy)
        }
    }

    /// One connection: open it, wait for the turn, shake hands. A failure is
    /// only this connection's. It never rules out the next one, because a
    /// device in between can answer at a private address of the computer.
    private func attempt(
        _ open: @Sendable (FedNetworkDialFactory) async throws -> any FedNoiseMessageCarrier
    ) async {
        guard outcome == nil else { return }
        let socket = FedPairingSocket()
        let id = ObjectIdentifier(socket)
        sockets[id] = socket
        if let carrier = try? await open(factory.opening(in: socket)), await takeTurn() {
            if outcome == nil, let connected = try? await factory.shakePairingHands(
                on: carrier, qr: qr, staticKey: staticKey, clock: clock, policy: policy, entropy: entropy) {
                if outcome == nil {
                    // The caller owns this connection now, so cleaning up must not close it.
                    sockets[id] = nil
                    finish(.success(connected))
                    return
                }
                await connected.session.close()
            }
            await socket.abandon()
            passTurn()
        }
        await socket.abandon()
        sockets[id] = nil
    }

    // MARK: - The turn to shake hands

    /// False if the race ended before the turn came.
    private func takeTurn() async -> Bool {
        guard outcome == nil else { return false }
        guard shakingHands else {
            shakingHands = true
            return true
        }
        // Each leg has at most one connection, so nobody else can be waiting.
        return await withCheckedContinuation { waitingForTurn = $0 }
    }

    private func passTurn() {
        guard let next = waitingForTurn else {
            shakingHands = false
            return
        }
        waitingForTurn = nil
        next.resume(returning: true)
    }

    // MARK: - End

    private func endIfBothLegsFailed() {
        guard directEnded, relayEnded else { return }
        finish(.failure(FedFailure.pairingNotAccepted(reason: .noAnswer)))
    }

    private func finish(_ result: Result<Connected, Error>) {
        guard outcome == nil else { return }
        outcome = result
        relayTimer?.cancel()
        relayGrant?.cancel()
        waitingForTurn?.resume(returning: false)
        waitingForTurn = nil
        continuation?.resume(returning: result)
        continuation = nil
    }

    /// Waits for the relay request too: the rendezvous client allows one per
    /// computer, so one that is still ending would cost the next pairing its relay.
    private func cleanUp() async {
        for socket in sockets.values { await socket.abandon() }
        _ = await relayGrant?.result
    }
}

/// The socket of one connection attempt, from the moment it starts to open.
/// `abandon()` closes it at any stage. A socket that opens only afterwards is
/// closed on arrival, since opening one isn't required to honor cancellation.
final class FedPairingSocket: @unchecked Sendable {
    private let lock = NSLock()
    private var abandoned = false
    private var cancelOpening: (() -> Void)?
    private var close: (@Sendable () async -> Void)?
    private var closing: Task<Void, Never>?

    func open<Stream: Sendable>(
        _ connect: @escaping @Sendable () async throws -> Stream, close: @escaping @Sendable (Stream) async -> Void
    ) async throws -> Stream {
        let opening: Task<Stream, Error> = try lock.withLock {
            guard !abandoned else { throw CancellationError() }
            let opening = Task {
                let stream = try await connect()
                guard self.keep({ await close(stream) }) else {
                    await close(stream)
                    throw CancellationError()
                }
                return stream
            }
            cancelOpening = { opening.cancel() }
            return opening
        }
        return try await opening.value
    }

    private func keep(_ close: @escaping @Sendable () async -> Void) -> Bool {
        lock.withLock {
            guard !abandoned else { return false }
            self.close = close
            return true
        }
    }

    func abandon() async {
        let closing = lock.withLock { () -> Task<Void, Never>? in
            abandoned = true
            cancelOpening?()
            cancelOpening = nil
            if let close { self.closing = Task { await close() } }
            close = nil
            return self.closing
        }
        await closing?.value
    }
}
