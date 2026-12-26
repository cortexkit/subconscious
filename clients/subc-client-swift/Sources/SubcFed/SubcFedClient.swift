import Foundation
import OSLog

/// Context supplied to an injected dial factory for one candidate attempt.
public struct FedDialAttemptContext: Sendable {
    public let attemptID: String
    public let localPublicKey: Data
    public let localPrivateKey: Data
    public let responderStaticPublicKey: Data
    public let companionSigningPrivateKey: Data?
    public let dialPolicy: FedDialPolicy
    public let helloPolicy: FedHelloPolicy
    public let clock: any FedMonotonicClock
    public let entropy: any FedNoiseEntropy
    public let stateStore: any FedStateStore
    public let observedNetwork: FedObservedNetworkSnapshot
    /// Whether this side initiates the candidate or, for a relay candidate it does
    /// not initiate, redeems a grant the remote side opened. The factory must not
    /// send connect_request / relay_open when this is `.responder`.
    public let initiationRole: FedDialInitiationRole
    /// Reports dial phases as they are entered, so the client can publish them.
    ///
    /// Declared with a default so the memberwise initializer keeps working for
    /// callers that do not observe progress — adding a required parameter here
    /// would be a source break for every existing construction.
    public var progress: FedDialProgress? = nil
    /// Optional App Attest provider for the session assertion. Nil sends none.
    public var appAttestProvider: (any FedAppAttestProvider)? = nil
}

/// Result of a successful candidate dial through Noise and fed negotiation.
public struct FedDialedSession: Sendable {
    public let engine: FedSessionEngine
    public let transport: any FedSessionByteTransport

    public init(engine: FedSessionEngine, transport: any FedSessionByteTransport) {
        self.engine = engine
        self.transport = transport
    }
}

/// Injected dial factory. Production wires TCP/WebSocket carriers; tests inject
/// scripted peers. The factory must not be invoked until ownership, enrollment,
/// and eligibility checks have passed and an attempt identifier has been minted.
public protocol FedCandidateDialFactory: Sendable {
    func dial(
        candidate: FedPeerCandidate,
        context: FedDialAttemptContext
    ) async throws -> FedDialedSession
}

/// Default factory that refuses real network work. Embeddings and tests replace
/// it with a carrier-backed implementation.
public struct FedUnimplementedDialFactory: FedCandidateDialFactory {
    public init() {}

    public func dial(
        candidate: FedPeerCandidate,
        context: FedDialAttemptContext
    ) async throws -> FedDialedSession {
        throw FedFailure.disconnected
    }
}

/// A lost-answer recovery in progress: the client is replacing its session to
/// learn what happened to writes whose answer was lost.
public struct FedRecovery: Sendable, Equatable {
    /// Writes awaiting an outcome from this recovery.
    public let effects: Int
    /// When recovery gives up, on the same monotonic clock as
    /// `FedConnectionState.reconnectWaiting`. Unresolved writes then settle unknown.
    public let deadlineNanoseconds: UInt64
}

/// One consistent look at the client: all values come from the same actor turn.
public struct FedConnectionSnapshot: Sendable, Equatable {
    public let state: FedConnectionState
    public let recovery: FedRecovery?

    /// The latest ready session's timings. Nil before the first ready session;
    /// retained while disconnected or recovering until another session is ready.
    public let establishmentTimings: FedSessionEstablishmentTimings?
}

/// Public fed-wire origin client. Owns session lifecycle, profile activation,
/// candidate suppression, and management-call admission for one peer identity.
public actor SubcFedClient {
    public typealias ObservedNetworkProvider = @Sendable () async -> FedObservedNetworkSnapshot
    /// Supplies dial candidates for the trusted peer, including fresh relay grants.
    public typealias DialCandidatesProvider = @Sendable (FedPeerProfile) async throws -> [FedPeerCandidate]
    /// Supplies a fresh relay grant after the direct attempts in one cycle fail.
    public typealias RelayCandidateProvider = @Sendable (FedPeerProfile) async throws -> FedPeerCandidate?
    /// Returns the app's current saved computer pins for this account, including
    /// pins saved from earlier batch grants. Return 32-byte public keys without I/O.
    public typealias PairingPinsProvider = @Sendable () -> Set<Data>

    private let keyStore: any FedPrivateKeyStore
    private let stateStore: any FedStateStore
    private let observedNetworkProvider: ObservedNetworkProvider
    private let dialCandidatesProvider: DialCandidatesProvider?
    private let relayCandidateProvider: RelayCandidateProvider?
    private let dialPolicy: FedDialPolicy
    private let clock: any FedMonotonicClock
    private let entropy: any FedNoiseEntropy
    private let dialFactory: any FedCandidateDialFactory
    private let pairingDialFactory: FedNetworkDialFactory
    private let appAttestProvider: (any FedAppAttestProvider)?
    private let remotePairingStore: any FedRemotePairingStore
    private let pairingPins: PairingPinsProvider?
    private var batchWatchOpening: UUID?
    private var pairingBatch: PairingBatchRun?
    private var finishedPairingBatch: FedPairingBatch?
    private var remotePairingStart: UUID?
    private var pairingGeneration: UInt64 = 0
    private var pairingRace: FedPairingRace?
    private var pendingPairing: FedPendingPairing?
    private var remotePairingAttempt: FedRemotePairAttempt?
    private var remotePairingPending: FedPendingRemotePairing?
    private var remotePairingStatusID: UUID?
    private var remotePairingStatusWire: FedRemotePairWire?
    private var pairingRetirement: Task<Void, Never>?
    private var defaultManagementTarget: FedManagementTarget?
    /// The single authority for whether this client observed its state document
    /// minted fresh. Do not re-derive this from a later snapshot or revision:
    /// only `FedStateStore.open` can distinguish a mint from a loaded document.
    private var stateDocumentCreatedInClientLifetime: Bool?
    private var reenrollmentAcknowledgment: FedReenrollmentAcknowledgment?

    private var activeProfile: FedPeerProfile
    private var pendingProfile: FedPeerProfile?
    private var profileGeneration: UInt64 = 1
    /// Bumped on disconnect/suspend/profile-change to invalidate in-flight dial
    /// cycles. A dial cycle captures the generation at start and aborts once it
    /// goes stale, so a concurrent disconnect cannot be resurrected into a ready
    /// session and overlapping connects cannot mint two attempt IDs.
    private var dialGeneration: UInt64 = 0
    /// The generation of the dial cycle currently running, if any. A second
    /// connect for the same generation joins the running cycle instead of starting
    /// a parallel one.
    private var activeDialGeneration: UInt64?
    private var planner = FedDialCyclePlanner()
    private var connectionState: FedConnectionState = .idle
    private var lastEstablishmentTimings: FedSessionEstablishmentTimings?
    private var explicitlyDisconnected = true
    private var reconnectTask: Task<Void, Never>?
    private var candidateAcquisition: (generation: UInt64, task: Task<[FedPeerCandidate], Error>)?
    private var attemptedRelayPipes: Set<String> = []
    /// Test-only hook awaited by the reconnect task immediately before it would
    /// publish .reconnectWaiting, so a test can force a concurrent disconnect to
    /// land first and prove the stale task no longer stomps the published state.
    /// Never set in production.
    private var reconnectTestBarrier: (@Sendable () async -> Void)?
    private var activeSession: FedDialedSession?
    private var establishingSession: FedDialedSession?
    /// Sessions the app ended on purpose whose transport is still open for the
    /// goodbye, by engine. Each task ends once the transport is closed. Until
    /// then the session's own loops must not close the transport.
    private var goodbyes: [ObjectIdentifier: Task<Void, Never>] = [:]
    /// Counts `suspend()` and `disconnect()` calls. When two overlap, only the
    /// later one publishes its state, so a suspend that finishes late cannot
    /// make an explicitly disconnected client resumable.
    private var endRequests: UInt64 = 0
    private var receiveTask: Task<Void, Never>?
    private var receiveSessionEngine: FedSessionEngine?
    private var timerTask: Task<Void, Never>?
    private var timerSignal: FedSessionTimerSignal?
    private var sessionLossLogger: @Sendable (String) -> Void = { cause in
        Logger(subsystem: "io.cortexkit.subcfed", category: "session")
            .error("Session lost: \(cause, privacy: .public)")
    }
    private var pendingCalls: [UInt64: PendingCall] = [:]
    private var automaticRecovery: MutationRecovery?
    private var recoveryLifetime: UInt64 = 0
    private weak var lostRecoverySource: FedSessionEngine?
    private var handlingRecoverableLoss = false
    /// The reconnect that waits out its delay, if any. Only this one may publish
    /// the wait and dial at its end. The outcome of any other dial replaces it,
    /// because `connect()` can be called during the wait.
    private var pendingReconnect: UUID?
    private weak var timedOutReconciliation: FedSessionEngine?
    /// The session whose fence last started a recovery, so that one session
    /// does it at most once.
    private weak var fenceRecoverySource: FedSessionEngine?

    private struct MutationNeedsRecovery: Error {}

    private struct MutationRecoveryWait: Error {
        let recoveryID: UUID
        let waiterID: UUID
        let reports: AsyncThrowingStream<MutationRecovery.Report, Error>
    }

    private final class CallCancellation: @unchecked Sendable {
        private let lock = NSLock()
        private var cancelled = false
        var isCancelled: Bool { lock.withLock { cancelled } }
        func cancel() { lock.withLock { cancelled = true } }
    }

    private final class MutationRecovery {
        typealias Report = FedSessionEngine.ReconciliationReport
        let id = UUID()
        let source: FedSessionEngine
        let peer: String
        let deadline: UInt64
        var effects = Set<FedEffectID>()
        weak var replacement: FedSessionEngine?
        var report: Report?
        var dialTask: Task<Void, Never>?
        var timeoutTask: Task<Void, Never>?
        var waiters: [UUID: AsyncThrowingStream<Report, Error>.Continuation] = [:]
        var readyWaiters: [UUID: AsyncThrowingStream<Report, Error>.Continuation] = [:]

        init(source: FedSessionEngine, peer: String, deadline: UInt64) {
            self.source = source
            self.peer = peer
            self.deadline = deadline
        }

        func addWaiter(untilReady: Bool = false) -> MutationRecoveryWait {
            let waiterID = UUID()
            let (stream, continuation) = AsyncThrowingStream<Report, Error>.makeStream(bufferingPolicy: .bufferingNewest(1))
            if untilReady {
                readyWaiters[waiterID] = continuation
            } else {
                waiters[waiterID] = continuation
            }
            return MutationRecoveryWait(recoveryID: id, waiterID: waiterID, reports: stream)
        }

        @discardableResult
        func removeWaiter(_ id: UUID) -> AsyncThrowingStream<Report, Error>.Continuation? {
            waiters.removeValue(forKey: id) ?? readyWaiters.removeValue(forKey: id)
        }

        func finishReadyWaiters() {
            for waiter in readyWaiters.values { waiter.finish() }
            readyWaiters.removeAll()
        }
    }
    private var subscriptions: [UInt64: SubscriptionRecord] = [:]
    private var subscriptionGeneration = UUID()
    private var nextSubscriptionID: UInt64 = 1
    private var subscriptionOutbox: [(id: UInt64, frame: FedFrame)] = []
    private var subscriptionWriter: Task<Void, Never>?

    private final class SubscriptionRecord {
        let storage = FedSubscriptionStorage()
        var wire = FedSubscriptionWireState()
        var opening: CheckedContinuation<Void, Error>?
        var writeStarted = false
        var closing = false
    }
    private var stateContinuations: [UUID: AsyncStream<FedConnectionState>.Continuation] = [:]
    private var recoveryContinuations: [UUID: AsyncStream<FedRecovery?>.Continuation] = [:]
    private var catalogGeneration: UInt64 = 0
    private var catalogContinuations: [UUID: AsyncStream<FedCatalogUpdate>.Continuation] = [:]
    /// Non-terminal `call_frame`s (`push` / `stream_data`) received while no
    /// subscription surface exists to deliver them to.
    ///
    /// This is the phase-1 tolerance counter. It must stay at zero in ordinary
    /// operation: nothing emits these today, so a non-zero value means either
    /// phase 2 has begun somewhere or a peer is emitting frames this client has
    /// no consumer for. Either way the operator should be able to SEE it, which
    /// is why the frames are counted rather than dropped in silence.
    public private(set) var nonTerminalFramesWithoutConsumer: UInt64 = 0
    /// Counts carrier operations started after attempt-ID minting (tests assert zero
    /// on pre-carrier refusals).
    public private(set) var carrierOperationsStarted: UInt64 = 0
    /// Last minted attempt identifier, if any. Pre-carrier refusals leave this nil
    /// for the refused cycle.
    public private(set) var lastAttemptID: String?
    /// Where the time went in the most recent mutating management call that
    /// completed (success or failure). Nil until one has.
    ///
    /// It exists to split a slow call into "waiting on the peer" and "working
    /// locally" from the device itself, which no Mac-side log can see.
    public private(set) var lastMutationTimings: FedCallTimings?
    /// The same split for the most recent completed pure (read-only) call.
    public private(set) var lastPureCallTimings: FedCallTimings?
    /// The hello features the current session negotiated, sorted, for example
    /// `["effects-v1", "effects-v2", "mgmt-v1"]`. Empty while no session is
    /// ready. It is the only place the device can see which effect wire a
    /// session uses; the Mac-side log does not record it either.
    public private(set) var negotiatedFeatures: [String] = []
    /// Every feature the computer listed in the current session's
    /// authenticated hello, sorted, before intersecting with this device's
    /// own list. Empty while no session is ready. Check this, not
    /// `negotiatedFeatures`, for capabilities served on a separate session
    /// kind: a computer that serves share sessions lists `share-v1` here, but
    /// the ordinary session never negotiates it because this device's
    /// ordinary hello must not offer it.
    public private(set) var peerAdvertisedFeatures: [String] = []
    /// The current authenticated session's announced machine name. Nil while no
    /// session is ready or when the peer omitted it; never a pinning authority.
    public private(set) var peerMachineID: String?
    /// Whether the keys of the current session also come from the quantum-safe
    /// exchange (ML-KEM-768). False while no session is ready, when the computer
    /// doesn't offer the exchange, when this system can't do it (before iOS 26
    /// and macOS 26), and when `FedHelloPolicy.quantumSafeLink` is off.
    public private(set) var hasQuantumSafeLink = false
    private var connectTimeHandler: (@Sendable (FedConnectTime) -> Void)?
    private var dialStartedAtNs: UInt64?
    /// The connection that waits for its first answered call.
    private var connectTime: (startedAtNs: UInt64, readyAtNs: UInt64, candidateClass: FedCandidateClass, failedCandidates: Int)?

    private struct PendingCall {
        let effect: FedEffectID
        let isMutation: Bool
        let permit: FedAdmissionPermit
        /// The session engine the request was dispatched on, and the request
        /// itself; together they decide what a mutation's caller is told when
        /// that session ends with no answer.
        let engine: FedSessionEngine
        let prepared: FedPreparedManagementCall
        let cancellation: CallCancellation
        let recoveryLifetime: UInt64
        /// Nil once a written mutation's caller was cancelled and answered. The
        /// call stays here, because only its reply, its deadline or the end of
        /// the session can settle its row and release its permit and lane.
        var continuation: CheckedContinuation<Data, Error>?
        let method: String
        let startedAtNs: UInt64
        let admittedAtNs: UInt64
        let dispatchStartedAtNs: UInt64
        let deadlineTask: Task<Void, Never>
    }

    var pendingCallCount: Int { pendingCalls.count }
    var mutationRecoveryWaiterCount: Int {
        automaticRecovery.map { $0.waiters.count + $0.readyWaiters.count } ?? 0
    }

    public init(
        profile: FedPeerProfile,
        dialPolicy: FedDialPolicy = FedDialPolicy(),
        keyStore: any FedPrivateKeyStore,
        stateStore: any FedStateStore,
        observedNetwork: @escaping ObservedNetworkProvider,
        managementTarget: FedManagementTarget? = nil,
        clock: any FedMonotonicClock = SystemFedMonotonicClock(),
        entropy: any FedNoiseEntropy = SystemFedNoiseEntropy(),
        dialFactory: any FedCandidateDialFactory = FedUnimplementedDialFactory(),
        pairingDialFactory: FedNetworkDialFactory = FedNetworkDialFactory(),
        appAttestProvider: (any FedAppAttestProvider)? = nil,
        pairingPins: PairingPinsProvider? = nil
    ) {
        self.init(profile: profile, dialPolicy: dialPolicy, keyStore: keyStore, stateStore: stateStore,
                  observedNetwork: observedNetwork, managementTarget: managementTarget, clock: clock,
                  entropy: entropy, dialFactory: dialFactory, pairingDialFactory: pairingDialFactory,
                  appAttestProvider: appAttestProvider, dialCandidates: nil, pairingPins: pairingPins)
    }

    /// When supplied, `dialCandidates` replaces the profile's candidates for each
    /// dial cycle, including reconnects. Return current endpoints and, when using
    /// a relay, a newly issued grant. Use distinct candidate IDs. The callback is
    /// bounded by the carrier-connect budget (and any earlier recovery deadline).
    /// A failed or empty lookup backs off before retrying. Without a provider, a
    /// profile's relay pipe can be tried only once per client.
    public init(
        profile: FedPeerProfile,
        dialPolicy: FedDialPolicy = FedDialPolicy(),
        keyStore: any FedPrivateKeyStore,
        stateStore: any FedStateStore,
        observedNetwork: @escaping ObservedNetworkProvider,
        managementTarget: FedManagementTarget? = nil,
        clock: any FedMonotonicClock = SystemFedMonotonicClock(),
        entropy: any FedNoiseEntropy = SystemFedNoiseEntropy(),
        dialFactory: any FedCandidateDialFactory = FedUnimplementedDialFactory(),
        pairingDialFactory: FedNetworkDialFactory = FedNetworkDialFactory(),
        appAttestProvider: (any FedAppAttestProvider)? = nil,
        dialCandidates: DialCandidatesProvider?,
        pairingPins: PairingPinsProvider? = nil
    ) {
        self.init(profile: profile, dialPolicy: dialPolicy, keyStore: keyStore, stateStore: stateStore,
                  observedNetwork: observedNetwork, managementTarget: managementTarget, clock: clock,
                  entropy: entropy, dialFactory: dialFactory, pairingDialFactory: pairingDialFactory,
                  appAttestProvider: appAttestProvider, dialCandidates: dialCandidates, relayCandidate: nil,
                  pairingPins: pairingPins)
    }

    /// `relayCandidate` is called at most once per cycle, only after direct
    /// attempts fail with candidate-local errors and no relay has been tried.
    /// Return a fresh `.relay` or `nil`. The callback gets a carrier-connect
    /// budget starting at invocation, capped by any earlier recovery deadline.
    public init(
        profile: FedPeerProfile,
        dialPolicy: FedDialPolicy = FedDialPolicy(),
        keyStore: any FedPrivateKeyStore,
        stateStore: any FedStateStore,
        observedNetwork: @escaping ObservedNetworkProvider,
        managementTarget: FedManagementTarget? = nil,
        clock: any FedMonotonicClock = SystemFedMonotonicClock(),
        entropy: any FedNoiseEntropy = SystemFedNoiseEntropy(),
        dialFactory: any FedCandidateDialFactory = FedUnimplementedDialFactory(),
        pairingDialFactory: FedNetworkDialFactory = FedNetworkDialFactory(),
        appAttestProvider: (any FedAppAttestProvider)? = nil,
        dialCandidates: DialCandidatesProvider? = nil,
        relayCandidate: RelayCandidateProvider?,
        pairingPins: PairingPinsProvider? = nil
    ) {
        self.init(profile: profile, dialPolicy: dialPolicy, keyStore: keyStore, stateStore: stateStore,
                  observedNetwork: observedNetwork, managementTarget: managementTarget, clock: clock,
                  entropy: entropy, dialFactory: dialFactory, pairingDialFactory: pairingDialFactory,
                  appAttestProvider: appAttestProvider, dialCandidates: dialCandidates, relayCandidate: relayCandidate,
                   remotePairingStore: FedKeychainRemotePairingStore(), pairingPins: pairingPins)
    }

    init(
        profile: FedPeerProfile,
        dialPolicy: FedDialPolicy = FedDialPolicy(),
        keyStore: any FedPrivateKeyStore,
        stateStore: any FedStateStore,
        observedNetwork: @escaping ObservedNetworkProvider,
        managementTarget: FedManagementTarget? = nil,
        clock: any FedMonotonicClock = SystemFedMonotonicClock(),
        entropy: any FedNoiseEntropy = SystemFedNoiseEntropy(),
        dialFactory: any FedCandidateDialFactory = FedUnimplementedDialFactory(),
        pairingDialFactory: FedNetworkDialFactory = FedNetworkDialFactory(),
        appAttestProvider: (any FedAppAttestProvider)? = nil,
        dialCandidates: DialCandidatesProvider? = nil,
        relayCandidate: RelayCandidateProvider? = nil,
        remotePairingStore: any FedRemotePairingStore,
        pairingPins: PairingPinsProvider? = nil
    ) {
        self.activeProfile = profile
        self.dialPolicy = dialPolicy
        self.keyStore = keyStore
        self.stateStore = stateStore
        self.observedNetworkProvider = observedNetwork
        self.dialCandidatesProvider = dialCandidates
        self.relayCandidateProvider = relayCandidate
        self.defaultManagementTarget = managementTarget
        self.clock = clock
        self.entropy = entropy
        self.dialFactory = dialFactory
        self.pairingDialFactory = pairingDialFactory
        self.appAttestProvider = appAttestProvider
        self.remotePairingStore = remotePairingStore
        self.pairingPins = pairingPins
    }

    deinit {
        subscriptionWriter?.cancel()
        reconnectTask?.cancel()
        receiveTask?.cancel()
        timerTask?.cancel()
        // Calls whose callers were cancelled can outlive every caller.
        for call in pendingCalls.values { call.deadlineTask.cancel() }
        for continuation in catalogContinuations.values {
            continuation.finish()
        }
        for continuation in recoveryContinuations.values { continuation.finish() }
    }

    public var state: FedConnectionState { connectionState }

    /// Non-nil before any non-ready state is published for a lost-answer
    /// recovery. It clears when the replacement is ready and its recovery
    /// queries finish, at the deadline, or when the client is explicitly stopped.
    /// While recovering, management calls wait for the replacement; writes also
    /// wait for reconciliation. `disconnect()` cancels recovery and makes the
    /// written calls still awaiting an outcome settle unknown.
    public var recovery: FedRecovery? {
        automaticRecovery.map { FedRecovery(effects: $0.effects.count, deadlineNanoseconds: $0.deadline) }
    }

    /// Read this snapshot to decide whether to keep a non-ready client and to
    /// get the latest ready session's timings. Separate reads of `state` and
    /// `recovery` can straddle a transition.
    public var connection: FedConnectionSnapshot {
        FedConnectionSnapshot(state: connectionState, recovery: recovery, establishmentTimings: lastEstablishmentTimings)
    }

    /// Yields the current recovery immediately (including nil), then each change
    /// to it. Use `connection` to read recovery and state together.
    public func recoveryUpdates() -> AsyncStream<FedRecovery?> {
        let id = UUID()
        return AsyncStream { continuation in
            recoveryContinuations[id] = continuation
            continuation.yield(recovery)
            continuation.onTermination = { [weak self] _ in
                Task { await self?.removeRecoveryContinuation(id) }
            }
        }
    }

    /// Observes connection-state transitions. The stream yields the current state
    /// immediately, then every subsequent publication.
    public func states() -> AsyncStream<FedConnectionState> {
        let id = UUID()
        return AsyncStream { continuation in
            stateContinuations[id] = continuation
            continuation.yield(connectionState)
            continuation.onTermination = { [weak self] _ in
                Task { await self?.removeStateContinuation(id) }
            }
        }
    }

    /// Observes successfully applied session catalog snapshots. The first update
    /// follows session installation; every later applied snapshot yields, even
    /// when its contents are unchanged. Failed or rejected snapshots do not yield.
    /// Generations start at 1 per client and keep increasing across reconnects.
    /// A late subscriber immediately receives the latest generation, if any.
    /// Only the newest update is buffered, so gaps reveal missed snapshots.
    /// The stream survives disconnect/connect and finishes when the client is
    /// deinitialized. Each call creates an independent stream.
    public func catalogUpdates() -> AsyncStream<FedCatalogUpdate> {
        let id = UUID()
        return AsyncStream(bufferingPolicy: .bufferingNewest(1)) { continuation in
            catalogContinuations[id] = continuation
            if catalogGeneration > 0 {
                continuation.yield(FedCatalogUpdate(generation: catalogGeneration))
            }
            continuation.onTermination = { [weak self] _ in
                Task { await self?.removeCatalogContinuation(id) }
            }
        }
    }

    public func connect() async throws {
        try await checkStateStoreLifetime()
        explicitlyDisconnected = false
        try await beginDialCycle()
    }

    /// Call only after checking the QR key against the account's signed device list.
    /// This dials the addresses in the code, in order, and never the profile. With
    /// `rendezvous`, the pairing also goes over a relay pipe between the two
    /// devices of the account, for a computer that those addresses don't reach (a
    /// rented server, mobile data, Wi-Fi that keeps devices apart). The relay is
    /// tried 1 second after the first address, or at once when the code has no
    /// address or all of them have failed. The first completed handshake wins;
    /// words, grant and errors are the same either way.
    ///
    /// There is no relay when `rendezvous` isn't ready at that moment, or when this
    /// phone's public key sorts higher than the computer's: only the lower key may
    /// open a pipe. Relay failures have no error of their own. The pairing throws
    /// `.pairingNotAccepted(reason: .noAnswer)` once nothing is left to try, which
    /// can take as long as the pipe waits for the computer (up to a minute).
    ///
    /// A grant is not a saved pin: the app must still ask for acknowledgement.
    /// The result deadline is injectable but cannot shorten the 130-second minimum.
    public func pair(qr: FedPairingQR, rendezvous: FedRendezvousClient? = nil,
                     resultTimeout: Duration = .seconds(130)) async throws -> FedPendingPairing {
        try await checkStateStoreLifetime()
        let resultTimeout = max(resultTimeout, .seconds(130))
        let generation = await supersedePairing()
        guard pairingGeneration == generation else { throw FedFailure.cancelled }
        guard Double(qr.expiryUnix) > Date().timeIntervalSince1970 else { throw FedPairingQR.Refusal.pastExpiry }
        let key = try await keyStore.staticPrivateKey()
        guard pairingGeneration == generation else { throw FedFailure.cancelled }
        let staticKey = try FedNoiseKeyPair(privateKey: key)
        try Task.checkCancellation()
        let race = FedPairingRace(qr: qr, staticKey: staticKey, factory: pairingDialFactory, rendezvous: rendezvous,
                                  clock: clock, policy: dialPolicy, entropy: entropy)
        pairingRace = race
        defer { if pairingRace === race { pairingRace = nil } }
        let connected = try await race.run()
        guard pairingGeneration == generation, !Task.isCancelled else {
            await connected.session.close()
            throw FedFailure.cancelled
        }
        // Optional pairing attestation: one frame right after message 2,
        // before the pairing words are shown. A missing provider or a failure
        // sends nothing and the pairing completes without a pairing attestation,
        // unless the provider says that it must not.
        let settlement: FedPairingAttestationSettlement?
        do {
            settlement = try await sendPairingAttestationIfConfigured(
                session: connected.session, handshakeHash: connected.handshakeHash, target: qr.computerStaticPublicKey
            )
        } catch {
            await connected.session.close()
            throw error
        }
        guard pairingGeneration == generation, !Task.isCancelled else {
            settlement?.finish(.unknown)
            await connected.session.close()
            throw FedFailure.cancelled
        }
        let pending: FedPendingPairing
        do {
            pending = try FedPendingPairing(qr: qr, session: connected.session, handshakeHash: connected.handshakeHash,
                                            clock: clock, resultTimeout: resultTimeout, attestationSettlement: settlement)
        } catch {
            // The session was established but nothing owns it yet: close it
            // here, or the computer's pairing window stays claimed by a
            // connection the phone has abandoned.
            settlement?.finish(.unknown)
            await connected.session.close()
            throw error
        }
        pendingPairing = pending
        return pending
    }

    public func pair(qr scan: String, rendezvous: FedRendezvousClient? = nil,
                     resultTimeout: Duration = .seconds(130)) async throws -> FedPendingPairing {
        try await pair(qr: FedPairingQR.parse(scan), rendezvous: rendezvous, resultTimeout: resultTimeout)
    }

    public func cancelPairing() async {
        _ = await supersedePairing()
    }

    private func supersedePairing() async -> UInt64 {
        pairingGeneration &+= 1
        let generation = pairingGeneration
        let race = pairingRace
        let pending = pendingPairing
        let remoteAttempt = remotePairingAttempt
        let remotePending = remotePairingPending
        let statusWire = remotePairingStatusWire
        pairingRace = nil
        pendingPairing = nil
        remotePairingAttempt = nil
        remotePairingPending = nil
        remotePairingStatusID = nil
        remotePairingStatusWire = nil
        let previous = pairingRetirement
        let retirement = Task {
            await race?.cancel()
            await previous?.value
            await remotePending?.cancel()
            await remoteAttempt?.cancel()
            await statusWire?.close()
            await pending?.cancel()
        }
        pairingRetirement = retirement
        await retirement.value
        if pairingGeneration == generation { pairingRetirement = nil }
        return generation
    }

    /// Starts a new ceremony with the selected key from the signed account
    /// device list. The carrier resolves fresh candidates from the same mirror.
    /// Starting over deletes any old lookup receipt, without querying its status.
    public func pair(remote target: RdvRegistryRow, rendezvous: FedRendezvousClient,
                     deviceClass: FedRemotePairingClass = .phone) async throws -> FedPendingRemotePairing {
        guard pairingBatch?.hasAttempt != true else { throw FedRemotePairingError.unavailable }
        let start = UUID()
        remotePairingStart = start
        defer { if remotePairingStart == start { remotePairingStart = nil } }
        let generation = await supersedePairing()
        let (key, scope) = try await remotePairIdentity(rendezvous)
        try checkRemotePairGeneration(generation)
        try remotePairingStore.replace(scope: scope, record: nil)
        guard let targetKey = FedRemotePairCodec.hex(target.x25519PubkeyHex, count: 32), targetKey != key.publicKey else {
            throw FedRemotePairingError.invalidTarget
        }
        let dial = try await remotePairDial(key: key, target: targetKey, rendezvous: rendezvous)
        try checkRemotePairGeneration(generation)
        let attempt = FedRemotePairAttempt(targetKey: targetKey, store: remotePairingStore, scope: scope)
        remotePairingAttempt = attempt
        let provider = appAttestProvider
        do {
            let pending = try await withTaskCancellationHandler {
                try await FedStageDeadlineRunner(clock: clock).run(stage: .fedNegotiation, duration: .seconds(120)) {
                    try await attempt.run(dial: dial, deviceClass: deviceClass, provider: provider, resultTimeout: .seconds(120))
                }
            } onCancel: {
                Task { await attempt.cancel() }
            }
            do { try checkRemotePairGeneration(generation) }
            catch { await pending.cancel(); throw error }
            remotePairingPending = pending
            return pending
        } catch {
            await attempt.cancel()
            if pairingGeneration == generation { remotePairingAttempt = nil }
            if error is FedDeadlineError { throw FedRemotePairingError.unavailable }
            throw error
        }
    }

    /// Whether there is a saved positive match whose result can be checked.
    public func hasRemotePairingReceipt(rendezvous: FedRendezvousClient) async throws -> Bool {
        if let remotePairingPending, !(await remotePairingPending.canCheckStatus) { return false }
        let (_, scope) = try await remotePairIdentity(rendezvous)
        return try FedRemotePairReceipt.load(remotePairingStore.load(scope: scope)) != nil
    }

    /// Looks up only the saved receipt, using its authenticated T key. Never
    /// starts a new pairing or changes the active profile.
    public func remotePairingStatus(rendezvous: FedRendezvousClient) async throws -> FedRemotePairingOutcome {
        try await remotePairingStatus(batchTarget: nil, rendezvous: rendezvous)
    }

    /// Checks only the selected target's saved batch receipt. Never starts a pairing.
    public func remotePairingStatus(target: Data, rendezvous: FedRendezvousClient) async throws -> FedRemotePairingOutcome {
        guard pairingPins != nil else { throw FedRemotePairingError.unavailable }
        guard target.count == 32 else { throw FedRemotePairingError.invalidTarget }
        guard pairingBatch?.children[target]?.attempt == nil else { throw FedRemotePairingError.statusUnavailable }
        return try await remotePairingStatus(batchTarget: target, rendezvous: rendezvous)
    }

    private func remotePairingStatus(batchTarget: Data?, rendezvous: FedRendezvousClient) async throws -> FedRemotePairingOutcome {
        guard remotePairingStatusID == nil else { throw FedRemotePairingError.statusUnavailable }
        let operation = UUID()
        let generation = pairingGeneration
        remotePairingStatusID = operation
        defer {
            if remotePairingStatusID == operation {
                remotePairingStatusID = nil
                remotePairingStatusWire = nil
            }
        }
        if batchTarget == nil, let remotePairingPending, !(await remotePairingPending.canCheckStatus) {
            throw FedRemotePairingError.noReceipt
        }
        let (key, identityScope) = try await remotePairIdentity(rendezvous)
        let scope = batchTarget.map { FedRemotePairReceipt.batchScope(identityScope, target: $0) } ?? identityScope
        try checkRemotePairGeneration(generation)
        guard let receipt = try FedRemotePairReceipt.load(remotePairingStore.load(scope: scope)) else {
            throw FedRemotePairingError.noReceipt
        }
        guard batchTarget == nil || receipt.targetKey == batchTarget else { throw FedRemotePairingError.noReceipt }
        let dial: FedRemotePairDial
        let link: FedRemotePairLink
        do {
            dial = try await remotePairDial(key: key, target: receipt.targetKey, rendezvous: rendezvous)
            try checkRemotePairGeneration(generation)
            if let direct = try await dial.direct(status: true) { link = direct }
            else { link = try await dial.relay(status: true) }
        } catch {
            try checkRemotePairGeneration(generation)
            if FedPushServiceRefusal.isAccountDeleted(error) { throw FedPushServiceRefusal.accountDeleted }
            throw FedRemotePairingError.statusUnavailable
        }
        do {
            try checkRemotePairGeneration(generation)
            remotePairingStatusWire = link.wire
            let frame = try await FedStageDeadlineRunner(clock: clock).run(stage: .fedNegotiation, duration: .seconds(5)) {
                try await link.wire.send(receipt.request)
                let frame = try await link.wire.receive()
                try await link.wire.requireNoBufferedInput()
                return frame
            }
            let result = try FedPendingRemotePairing.grantedResult(frame)
            await link.wire.close()
            try checkRemotePairGeneration(generation)
            // A later start or terminal ceremony may have replaced this record
            // while the separate status link was in flight.
            guard try FedRemotePairReceipt.load(remotePairingStore.load(scope: scope)) == receipt else {
                throw FedRemotePairingError.noReceipt
            }
            if let result {
                guard receipt.matched, result.key == receipt.targetKey, result.key == link.authenticatedTarget else {
                    throw FedRemotePairingError.wrongTargetKey
                }
                try remotePairingStore.replace(scope: scope, record: nil)
                return .granted(dial.target.remotePairGrant(result.key, machineID: result.machineID))
            }
            try remotePairingStore.replace(scope: scope, record: nil)
            return .notGranted
        } catch {
            await link.wire.close()
            if FedPushServiceRefusal.isAccountDeleted(error) { throw FedPushServiceRefusal.accountDeleted }
            if let error = error as? FedRemotePairingError { throw error }
            try checkRemotePairGeneration(generation)
            throw FedRemotePairingError.statusUnavailable
        }
    }

    private func checkRemotePairGeneration(_ generation: UInt64) throws {
        guard pairingGeneration == generation, !Task.isCancelled else { throw FedRemotePairingError.cancelled }
    }

    private func remotePairIdentity(_ rendezvous: FedRendezvousClient) async throws -> (FedNoiseKeyPair, String) {
        let identity = await rendezvous.remotePairIdentity()
        let key = try FedNoiseKeyPair(privateKey: await keyStore.staticPrivateKey())
        guard !identity.accountId.isEmpty, key.publicKey == identity.x25519Key.publicKey else {
            throw FedRemotePairingError.invalidTarget
        }
        return (key, "\(identity.accountId):\(key.publicKey.lowercaseHex)")
    }

    private func remotePairDial(key: FedNoiseKeyPair, target: Data, rendezvous: FedRendezvousClient) async throws -> FedRemotePairDial {
        let row = try await rendezvous.remotePairTarget(target)
        return FedRemotePairDial(factory: pairingDialFactory, rendezvous: rendezvous, staticKey: key, targetKey: target,
                               target: row, clock: clock, policy: dialPolicy, entropy: entropy,
                               observedNetwork: await observedNetworkProvider())
    }

    // MARK: - Phone batch remote pairing

    private final class PairingBatchRun {
        enum Phase { case watching, preparing, accepted, stopping }

        struct Child {
            let offer: FedPairingBatchCodec.Target
            var wire: FedPairingBatchCodec.Target
            var local: FedPairingTargetState?
            var attempt: FedRemotePairAttempt?
            var pending: FedPendingRemotePairing?
            var task: Task<Void, Never>?
            var reportReplied = false
            var matching = false
            var stopping = false
        }

        let token: UUID
        let session: FedSessionEngine
        let confirmer: Data
        let identity: FedNoiseKeyPair
        let scope: String
        let rendezvous: FedRendezvousClient
        let subscription: FedSubscription
        let output: AsyncStream<FedPairingBatch>.Continuation
        let gate = CallCancellation()
        var watchTask: Task<Void, Never>?
        var deadline: Task<Void, Never>?
        var finish: Task<FedPairingBatch, Never>?
        var phase = Phase.watching
        var id: String?
        var state = FedPairingBatch.State.offered
        var endsBy = Date()
        var keys: [Data] = []
        var rows: [Data: RdvRegistryRow] = [:]
        var children: [Data: Child] = [:]
        var hasAttempt: Bool { phase != .watching }

        init(token: UUID, session: FedSessionEngine, confirmer: Data, identity: FedNoiseKeyPair, scope: String,
             rendezvous: FedRendezvousClient, subscription: FedSubscription, output: AsyncStream<FedPairingBatch>.Continuation) {
            self.token = token
            self.session = session
            self.confirmer = confirmer
            self.identity = identity
            self.scope = scope
            self.rendezvous = rendezvous
            self.subscription = subscription
            self.output = output
        }
    }

    /// Opens one offer watch on the current verified session. The app supplies
    /// its saved pins at client construction; without them no watch is opened.
    public func pairingOffers(rendezvous: FedRendezvousClient) async throws -> FedPairingOfferWatch {
        guard pairingPins != nil, pairingBatch == nil, batchWatchOpening == nil,
              activeProfile.isVerified, case .ready = connectionState, let session = activeSession?.engine else {
            throw FedRemotePairingError.unavailable
        }
        let confirmer = activeProfile.responderStaticPublicKey
        let token = UUID()
        batchWatchOpening = token
        defer { batchWatchOpening = nil }
        let (identity, scope) = try await remotePairIdentity(rendezvous)
        let subscription = try await subscribe(module: "callosum", op: FedPairingBatchCodec.watch,
                                               body: Data("{}".utf8), requiredSession: session)
        guard activeSession?.engine === session, !Task.isCancelled else {
            await subscription.cancel()
            throw FedRemotePairingError.unavailable
        }
        let (stream, output) = AsyncStream<FedPairingBatch>.makeStream(bufferingPolicy: .bufferingNewest(1))
        let run = PairingBatchRun(token: token, session: session, confirmer: confirmer, identity: identity,
                                  scope: scope, rendezvous: rendezvous, subscription: subscription, output: output)
        pairingBatch = run
        let close: @Sendable () async -> Void = { [weak self] in await self?.cancelPairingOfferWatch(token) }
        output.onTermination = { _ in Task { await close() } }
        run.watchTask = Task { [weak self] in
            do {
                for try await notice in subscription {
                    // Measure from notice arrival, not from completion of the
                    // lookup in the signed account device list.
                    let firstSeen = Date()
                    let decoded = try FedPairingBatchCodec.Notice(notice.body)
                    try await self?.receivePairingOffer(decoded, token: token, firstSeen: firstSeen)
                }
            } catch { /* No stream on a successor session can resume this batch. */ }
            await self?.offerChannelEnded(token)
        }
        return FedPairingOfferWatch(stream: stream, close: close)
    }

    /// Accepts every eligible key from the offer; the caller cannot select a subset.
    public func acceptPairingOffer(_ batchID: String, rendezvous: FedRendezvousClient) async throws {
        try await answerPairingOffer(batchID, rendezvous: rendezvous, decline: false)
    }

    public func declinePairingOffer(_ batchID: String) async throws {
        try await answerPairingOffer(batchID, rendezvous: nil, decline: true)
    }

    private func answerPairingOffer(_ batchID: String, rendezvous: FedRendezvousClient?, decline: Bool) async throws {
        guard let pins = pairingPins, let run = pairingBatch, run.id == batchID, run.phase == .watching,
              run.state == .offered, !run.gate.isCancelled, Date() < run.endsBy,
              rendezvous == nil || rendezvous === run.rendezvous else { throw FedRemotePairingError.unavailable }
        run.phase = .preparing
        var sendStarted = false
        do {
            if !decline {
                guard remotePairingStart == nil else { throw FedRemotePairingError.unavailable }
                if let pending = remotePairingPending, await pending.isActive { throw FedRemotePairingError.unavailable }
            }
            run.rows = try await run.rendezvous.remotePairTargets(run.keys)
            try checkPairingOffer(run)
            let initialPins = pins()
            let candidates = try run.keys.filter { try classifyOfferedTarget($0, run: run, pins: initialPins) == .willPair }
            if !decline { try await run.rendezvous.reserveRemotePairRelays(candidates, owner: run.token) }
            try checkPairingOffer(run)
            var targets: [Data] = []
            var excluded: [(Data, FedPairingBatchCodec.Exclusion)] = []
            let savedPins = pins()
            for key in run.keys {
                let eligibility = try classifyOfferedTarget(key, run: run, pins: savedPins)
                switch eligibility {
                case .keyDisagrees:
                    excluded.append((key, .keyDisagrees))
                    run.children[key]?.local = eligibility
                case .alreadyPaired:
                    excluded.append((key, .alreadyPaired))
                    run.children[key]?.local = eligibility
                case .willPair where !decline && candidates.contains(key):
                    targets.append(key)
                    let scope = FedRemotePairReceipt.batchScope(run.scope, target: key)
                    run.children[key]?.attempt = FedRemotePairAttempt(targetKey: key, store: remotePairingStore,
                                                                      scope: scope, expectedConfirmer: run.confirmer,
                                                                      relayReservation: run.token)
                default:
                    excluded.append((key, .declined))
                    run.children[key]?.local = eligibility == .willPair ? .declined : eligibility
                }
            }
            run.phase = .accepted
            run.state = .pairing
            armPairingBatchDeadline(run, after: .seconds(120))
            publishPairingBatch(run)
            sendStarted = true
            let params = FedPairingBatchCodec.acceptParams(id: batchID, targets: targets, excluded: excluded)
            try await callPairingOffer(run, method: FedPairingBatchCodec.accept, params: params)
            guard pairingBatch === run, run.phase == .accepted, !run.gate.isCancelled else { return }
            for key in targets {
                guard let attempt = run.children[key]?.attempt else { continue }
                let token = run.token
                run.children[key]?.task = Task { [weak self] in await self?.runPairingBatchTarget(token, key: key, attempt: attempt) }
            }
            publishPairingBatch(run)
        } catch {
            if pairingBatch === run, run.phase != .stopping {
                if sendStarted || run.gate.isCancelled {
                    _ = await finishPairingBatch(batchID)
                } else {
                    await run.rendezvous.releaseRemotePairRelays(owner: run.token)
                    if pairingBatch === run, run.phase == .preparing {
                        for key in run.keys { run.children[key]?.attempt = nil; run.children[key]?.local = nil }
                        run.phase = .watching
                    }
                }
            } else {
                await run.rendezvous.releaseRemotePairRelays(owner: run.token)
            }
            throw error
        }
    }

    private func checkPairingOffer(_ run: PairingBatchRun) throws {
        try Task.checkCancellation()
        guard pairingBatch === run, run.phase == .preparing, run.state == .offered,
              !run.gate.isCancelled, Date() < run.endsBy else { throw FedRemotePairingError.unavailable }
    }

    private func callPairingOffer(_ run: PairingBatchRun, method: String, params: FedJSONObject) async throws {
        let gate = run.gate
        guard !gate.isCancelled else { throw FedRemotePairingError.unavailable }
        let reply = try await runManagementCall(target: FedManagementTarget(moduleID: "callosum"), method: method,
                                                params: params, payload: nil, preSendCheck: { !gate.isCancelled },
                                                retainingOutcome: false, requiredSession: run.session, onEffectAssigned: { _ in })
        try FedPairingBatchCodec.checkReply(reply)
    }

    private func classifyOfferedTarget(_ key: Data, run: PairingBatchRun, pins: Set<Data>) throws -> FedPairingTargetState {
        guard run.rows[key] != nil, key != run.identity.publicKey else { return .keyDisagrees }
        if pins.contains(key) || key == run.confirmer { return .alreadyPaired }
        let legacy = try FedRemotePairReceipt.load(remotePairingStore.load(scope: run.scope))
        let scoped = try FedRemotePairReceipt.load(remotePairingStore.load(scope: FedRemotePairReceipt.batchScope(run.scope, target: key)))
        if let scoped, scoped.targetKey != key { throw FedRemotePairingError.storageUnavailable }
        if legacy?.targetKey == key || scoped?.targetKey == key { return .alreadyPaired }
        return run.children[key]?.offer.state == .waiting ? .willPair : .notGranted(code: FedRemotePairCodec.failureBye)
    }

    private func receivePairingOffer(_ notice: FedPairingBatchCodec.Notice, token: UUID, firstSeen: Date) async throws {
        guard let run = pairingBatch, run.token == token, run.phase != .stopping, !run.gate.isCancelled else { return }
        if run.id == nil {
            guard notice.state == .offered else { throw FedRemotePairingError.protocolViolation }
            let keys = notice.targets.map(\.key)
            let rows = try await run.rendezvous.remotePairTargets(keys)
            guard pairingBatch === run, !run.gate.isCancelled else { return }
            run.id = notice.id
            run.endsBy = firstSeen.addingTimeInterval(120)
            run.keys = keys
            run.rows = rows
            for target in notice.targets { run.children[target.key] = .init(offer: target, wire: target) }
            armPairingBatchDeadline(run, after: .seconds(max(0, run.endsBy.timeIntervalSinceNow)))
            publishPairingBatch(run)
            return
        }
        guard run.id == notice.id, Set(run.keys) == Set(notice.targets.map(\.key)) else {
            throw FedRemotePairingError.protocolViolation
        }
        if case .ended = run.state { return }
        if run.phase == .watching, notice.state == .offered {
            let rows = try await run.rendezvous.remotePairTargets(run.keys)
            guard pairingBatch === run, run.phase == .watching, !run.gate.isCancelled else { return }
            run.rows = rows
        }
        if notice.state != .offered { run.state = notice.state }
        for target in notice.targets {
            let key = target.key
            run.children[key]?.wire = target
            if let local = run.children[key]?.local {
                // The target may close its link before the offering computer
                // explains why it cancelled the window. Keep the mismatch warning.
                if target.state == .mismatch, case .notGranted = local { run.children[key]?.local = .mismatch }
                continue
            }
            if let failure = Self.wirePairingFailure(target) {
                await stopPairingBatchTarget(run, key: key, keepMatched: true, fallback: failure)
            } else {
                matchPairingBatchTarget(run, key: key)
                if case .ended = notice.state, run.children[key]?.matching != true,
                   target.verdict == nil || run.children[key]?.attempt == nil {
                    await stopPairingBatchTarget(run, key: key, keepMatched: true, fallback: .expired)
                }
            }
            guard pairingBatch === run, run.phase != .stopping else { return }
        }
        await updatePairingBatch(run)
    }

    private static func wirePairingFailure(_ target: FedPairingBatchCodec.Target) -> FedPairingTargetState? {
        switch target.state {
        case .skipped: return .skipped(code: target.code ?? FedRemotePairCodec.failureBye)
        case .notGranted: return .notGranted(code: target.code ?? FedRemotePairCodec.failureBye)
        case .expired: return .expired
        case .mismatch: return .mismatch
        case nil: return .notGranted(code: FedRemotePairCodec.failureBye)
        // Exclusions are local decisions. The offering computer's snapshot
        // cannot mark a key pinned or supply a grant or a receipt.
        default: return nil
        }
    }

    private func runPairingBatchTarget(_ token: UUID, key: Data, attempt: FedRemotePairAttempt) async {
        guard let run = pairingBatch, run.token == token, run.children[key]?.attempt === attempt, let id = run.id else { return }
        do {
            let dial = try await remotePairDial(key: run.identity, target: key, rendezvous: run.rendezvous)
            guard canAdvancePairingTarget(run, key: key, attempt: attempt) else { return }
            let provider = appAttestProvider
            let pending = try await FedStageDeadlineRunner(clock: clock).run(stage: .fedNegotiation, duration: .seconds(120)) {
                try await attempt.run(dial: dial, deviceClass: .phone, provider: provider, resultTimeout: .seconds(120))
            }
            guard canAdvancePairingTarget(run, key: key, attempt: attempt) else {
                await pending.cancel()
                return
            }
            run.children[key]?.pending = pending
            let params = FedPairingBatchCodec.reportParams(id: id, receipt: pending.receipt)
            try await callPairingOffer(run, method: FedPairingBatchCodec.report, params: params)
            guard canAdvancePairingTarget(run, key: key, attempt: attempt) else { return }
            run.children[key]?.reportReplied = true
            matchPairingBatchTarget(run, key: key)
        } catch {
            guard canAdvancePairingTarget(run, key: key, attempt: attempt) else { return }
            let failure = FedPendingRemotePairing.batchState(.failure(error))
            await stopPairingBatchTarget(run, key: key, keepMatched: false, fallback: failure)
            await updatePairingBatch(run)
        }
    }

    private func canAdvancePairingTarget(_ run: PairingBatchRun, key: Data, attempt: FedRemotePairAttempt) -> Bool {
        pairingBatch === run && run.phase == .accepted && !run.gate.isCancelled && !Task.isCancelled
            && run.children[key]?.attempt === attempt && run.children[key]?.stopping != true
    }

    private func matchPairingBatchTarget(_ run: PairingBatchRun, key: Data) {
        guard let child = run.children[key], child.reportReplied, !child.matching, !child.stopping,
              let attempt = child.attempt, canAdvancePairingTarget(run, key: key, attempt: attempt),
              let pending = child.pending, let verdict = child.wire.verdict, verdict.matches(pending.receipt) else { return }
        run.children[key]?.matching = true
        let token = run.token
        let gate = run.gate
        run.children[key]?.task = Task { [weak self] in
            let outcome: Result<FedRemotePairingOutcome, Error>
            do { outcome = .success(try await pending.confirmBatchMatch(verdict, admitted: { !gate.isCancelled })) }
            catch { outcome = .failure(error) }
            await self?.pairingBatchTargetEnded(token, key: key, outcome: outcome)
        }
    }

    private func pairingBatchTargetEnded(_ token: UUID, key: Data, outcome: Result<FedRemotePairingOutcome, Error>) async {
        guard let run = pairingBatch, run.token == token, run.phase != .stopping,
              run.children[key]?.attempt != nil else { return }
        // Losing the session to the offering computer is not a target refusal.
        // The channel loss path will mark the unconfirmed child expired.
        if run.gate.isCancelled, case .failure(FedRemotePairingError.cancelled) = outcome { return }
        retirePairingBatchTarget(run, key: key, state: FedPendingRemotePairing.batchState(outcome))
        await updatePairingBatch(run)
    }

    private func stopPairingBatchTarget(_ run: PairingBatchRun, key: Data, keepMatched: Bool,
                                       fallback: FedPairingTargetState) async {
        guard let child = run.children[key], child.local == nil else { return }
        run.children[key]?.stopping = true
        var state = fallback
        if let pending = child.pending {
            let result = await pending.stopBatchWaiting(keepMatched: keepMatched, fallback: fallback)
            guard pairingBatch === run, run.children[key]?.attempt === child.attempt else { return }
            switch result {
            case .waitingForResult:
                run.children[key]?.stopping = false
                return
            case .finished(let result):
                if case .paired = result { state = result }
                else if result == .resultUnknown || fallback != .mismatch { state = result }
            }
        }
        // Mark the old start inactive before freeing its slot. A slow carrier
        // close must not be able to overwrite a later start's match receipt.
        await child.attempt?.stopBatchAttempt()
        guard pairingBatch === run, run.children[key]?.attempt === child.attempt else { return }
        retirePairingBatchTarget(run, key: key, state: state)
    }

    private func retirePairingBatchTarget(_ run: PairingBatchRun, key: Data, state: FedPairingTargetState) {
        guard let child = run.children[key] else { return }
        run.children[key]?.local = state
        run.children[key]?.task = nil
        run.children[key]?.attempt = nil
        run.children[key]?.pending = nil
        child.task?.cancel()
        let (rendezvous, token) = (run.rendezvous, run.token)
        Task {
            await rendezvous.releaseRemotePairRelays(owner: token, target: key)
            await child.attempt?.cancel()
        }
    }

    /// Stops local waiting and retains any durable match whose result is still
    /// unknown. Does not wait for any peer or carrier to acknowledge shutdown.
    public func finishPairingBatch(_ batchID: String) async -> FedPairingBatch {
        guard let run = pairingBatch, run.id == batchID else {
            if let finishedPairingBatch, finishedPairingBatch.id == batchID { return finishedPairingBatch }
            return FedPairingBatch(id: batchID, state: .ended(.cancelled), targets: [], offerEndsBy: Date())
        }
        if let finish = run.finish { return await finish.value }
        run.phase = .stopping
        run.gate.cancel()
        let finish = Task {
            self.preserveOfferExclusions(run)
            for key in run.keys {
                await self.stopPairingBatchTarget(run, key: key, keepMatched: false, fallback: .expired)
            }
            if case .ended = run.state {} else { run.state = .ended(.cancelled) }
            let batch = self.snapshotPairingBatch(run, id: batchID)
            await self.closePairingBatch(run, final: batch)
            return batch
        }
        run.finish = finish
        return await finish.value
    }

    private func cancelPairingOfferWatch(_ token: UUID) async {
        guard let run = pairingBatch, run.token == token else { return }
        if let id = run.id { _ = await finishPairingBatch(id) }
        else { await closePairingBatch(run, final: nil) }
    }

    private func offerChannelEnded(_ token: UUID) async {
        guard let run = pairingBatch, run.token == token, run.phase != .stopping else { return }
        if case .ended = run.state, !run.gate.isCancelled { return }
        guard run.id != nil else { await closePairingBatch(run, final: nil); return }
        run.gate.cancel()
        run.state = .ended(.cancelled)
        preserveOfferExclusions(run)
        for key in run.keys {
            await stopPairingBatchTarget(run, key: key, keepMatched: true, fallback: .expired)
            guard pairingBatch === run, run.phase != .stopping else { return }
        }
        await updatePairingBatch(run)
    }

    private func armPairingBatchDeadline(_ run: PairingBatchRun, after duration: Duration) {
        run.deadline?.cancel()
        let until = Self.deadline(from: clock.nowNanoseconds(), adding: fedDurationNanoseconds(duration))
        let token = run.token
        run.deadline = Task { [weak self, clock] in
            do {
                try await clock.sleep(untilNanoseconds: until)
                try Task.checkCancellation()
                await self?.cancelPairingOfferWatch(token)
            } catch { }
        }
    }

    private func preserveOfferExclusions(_ run: PairingBatchRun) {
        let pins = pairingPins?() ?? []
        for key in run.keys where run.children[key]?.local == nil && run.children[key]?.attempt == nil {
            let eligibility = try? classifyOfferedTarget(key, run: run, pins: pins)
            if eligibility == .alreadyPaired || eligibility == .keyDisagrees { run.children[key]?.local = eligibility }
        }
    }

    private func snapshotPairingBatch(_ run: PairingBatchRun, id: String) -> FedPairingBatch {
        let pins = pairingPins?() ?? []
        let targets = run.keys.compactMap { key -> FedPairingBatchTarget? in
            guard let child = run.children[key] else { return nil }
            let state: FedPairingTargetState
            if let local = child.local { state = local }
            else if child.attempt != nil {
                state = child.task != nil || child.wire.state == .opened ? .pairing : .waiting
            } else {
                state = (try? classifyOfferedTarget(key, run: run, pins: pins)) ?? .notGranted(code: FedRemotePairCodec.failureBye)
            }
            let name = run.rows[key].map { row in
                FedRemotePairCodec.displaySafe(row.name) ? row.name : String(key.lowercaseHex.prefix(12))
            }
            return FedPairingBatchTarget(key: key, shortFingerprint: FedPairingBatchTarget.fingerprint(key),
                                         name: state == .keyDisagrees ? nil : name,
                                         offeredName: state == .keyDisagrees ? child.offer.offeredName : nil, state: state)
        }
        let waiting = run.children.values.contains { $0.attempt != nil }
        let state: FedPairingBatch.State
        if case .ended = run.state, waiting { state = .pairing } else { state = run.state }
        return FedPairingBatch(id: id, state: state, targets: targets, offerEndsBy: run.endsBy)
    }

    private func publishPairingBatch(_ run: PairingBatchRun) {
        if let id = run.id { run.output.yield(snapshotPairingBatch(run, id: id)) }
    }

    private func updatePairingBatch(_ run: PairingBatchRun) async {
        guard pairingBatch === run, run.phase != .stopping, let id = run.id else { return }
        let batch = snapshotPairingBatch(run, id: id)
        if case .ended = batch.state { await closePairingBatch(run, final: batch) }
        else { run.output.yield(batch) }
    }

    private func closePairingBatch(_ run: PairingBatchRun, final: FedPairingBatch?) async {
        guard pairingBatch === run else { return }
        pairingBatch = nil
        if let final {
            finishedPairingBatch = final
            run.output.yield(final)
        }
        run.output.finish()
        run.gate.cancel()
        run.watchTask?.cancel()
        run.deadline?.cancel()
        let (rendezvous, token) = (run.rendezvous, run.token)
        Task { await rendezvous.releaseRemotePairRelays(owner: token) }
        await run.subscription.cancel()
    }

    /// Sends one pairing attestation frame when possible. Throws only the
    /// provider's `FedPairingProofUnavailable`, which ends the pairing.
    private func sendPairingAttestationIfConfigured(
        session: FedNoiseRecordSession, handshakeHash: Data, target: Data
    ) async throws -> FedPairingAttestationSettlement? {
        guard let provider = appAttestProvider else { return nil }
        let clientDataHash = FedAppAttestCodec.pairingClientDataHash(handshakeHash: handshakeHash)
        guard let attestation = try await provider.pairingAttestation(clientDataHash: clientDataHash, target: target)
        else { return nil }
        let settlement = FedPairingAttestationSettlement(provider: provider, target: target)
        do {
            guard !attestation.keyID.isEmpty, !attestation.attestation.isEmpty else { return nil }
            let frame = FedAppAttestCodec.pairingAttestationFrame(keyID: attestation.keyID, attestation: attestation.attestation)
            let bytes = try FedFrameCodec.encode(
                frame,
                negotiatedMaximumBodyLength: FedFrameCodec.defaultMaximumBodyLength,
                negotiationComplete: false,
                negotiatedFeatures: []
            )
            try await session.sendTransportPayload(bytes)
            return settlement
        } catch {
            return nil
        }
    }

    /// Records that the embedding completed device re-enrollment after local
    /// federation state was lost. The enrollment identifier is retained for audit;
    /// it is not matched against a remote value by this client.
    public func acknowledgeReenrollment(enrollmentID: String) async throws {
        try await checkStateStoreLifetime()
        guard !enrollmentID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw FedFailure.invalidProfile(field: "enrollmentID")
        }
        let localPublicKey = try await keyStore.staticPublicKey()
        guard localPublicKey.count == 32 else {
            throw FedFailure.invalidProfile(field: "localPublicKey")
        }
        try await openStateDocumentIfNeeded(localPublicKey: localPublicKey)
        let acknowledgment = FedReenrollmentAcknowledgment(
            enrollmentID: enrollmentID,
            atMs: UInt64(Date().timeIntervalSince1970 * 1_000)
        )
        try await stateStore.acknowledgeReenrollment(acknowledgment)
        reenrollmentAcknowledgment = acknowledgment
    }

    /// Ends the connection until the next `connect()`. The computer is told that
    /// the app left on purpose; that takes at most half a second, and the
    /// transport is closed when this returns, also when the caller is cancelled.
    public func disconnect() async {
        endRequests &+= 1
        let request = endRequests
        explicitlyDisconnected = true
        dialGeneration &+= 1
        cancelMutationRecovery()
        cancelBackgroundWork()
        await tearDownSession(reason: .disconnected, sayingGoodbye: true)
        await cancelPairing()
        if request == endRequests { publish(.idle) }
        await waitForGoodbyes()
    }

    /// Ends the connection until `resume()`, for example when the app leaves the
    /// screen. It ends the session as `disconnect()` does. Keep the app's
    /// background time until this returns.
    public func suspend() async {
        endRequests &+= 1
        let request = endRequests
        explicitlyDisconnected = false
        dialGeneration &+= 1
        cancelMutationRecovery()
        cancelBackgroundWork()
        await tearDownSession(reason: .suspended, sayingGoodbye: true)
        await cancelPairing()
        if request == endRequests { publish(.dormant) }
        await waitForGoodbyes()
    }

    public func resume() async throws {
        try await checkStateStoreLifetime()
        // Explicit disconnect leaves idle; resume must not dial from that state.
        if case .idle = connectionState {
            return
        }
        guard case .dormant = connectionState else {
            // Resume is only defined from dormancy; other states are no-ops.
            if case .ready = connectionState { return }
            return
        }
        explicitlyDisconnected = false
        try await beginDialCycle()
    }

    public func updateProfile(_ profile: FedPeerProfile) async throws {
        try await checkStateStoreLifetime()
        guard activeProfile.isSamePeer(as: profile) else {
            throw FedFailure.invalidProfile(field: "peerIdentity")
        }
        // Validation already ran in FedPeerProfile.init.
        profileGeneration &+= 1
        if isDialCycleActive || candidateAcquisition != nil {
            // The running dial cycle activates the pending profile at its next
            // checkpoint; do not invalidate its generation mid-flight.
            pendingProfile = profile
            return
        }
        // Invalidate any pending reconnect for the old profile.
        dialGeneration &+= 1
        cancelBackgroundWork()
        activeProfile = profile
        pendingProfile = nil
        try await maybeRedialAfterProfileActivation()
    }

    /// Looks up a management operation in the authenticated remote catalog.
    ///
    /// While the client replaces its session after a lost answer, this waits for
    /// the new session, as `callManagement` does for a query, and answers from
    /// that session's catalog. It throws `FedFailure.disconnected` if there is no
    /// session, or none came of the replacement, and `FedFailure.callTimedOut`
    /// when the profile's default deadline passes first.
    public func lookupOperation(moduleID: String, method: String) async throws -> FedCatalogOperation {
        try await checkStateStoreLifetime()
        let session = try await sessionAfterRecovery()
        return try await session.engine.lookupOperation(moduleID: moduleID, method: method)
    }

    /// Captures the active session's applied catalog and its stamp together.
    /// Waits for a session that is being replaced, as `lookupOperation` does.
    /// Throws `FedFailure.disconnected` if there is no active session.
    public func appliedCatalog() async throws -> FedAppliedCatalog {
        try await checkStateStoreLifetime()
        let session = try await sessionAfterRecovery()
        let catalog = try await session.engine.appliedCatalog()
        guard isCurrentSession(session) else { throw FedFailure.disconnected }
        return catalog
    }

    /// Issues one management call. Params must already be a strict FedJSONObject;
    /// invalid values never reach this method from the worker adapter.
    /// `preSendCheck` runs synchronously on the session executor immediately
    /// before each request write attempt, after admission and writer waits.
    /// A veto throws `FedPreSendVetoed` before any write, or
    /// `FedFailure.indeterminateMutation` after a possibly delivered write.
    ///
    /// If a possibly delivered mutation loses its answer, the client waits for
    /// one bounded session replacement to recover the outcome, without resending
    /// the mutation. The call returns the recorded result or throws the recorded
    /// module error, `mutationNotSent(code: "fed_recovery_not_executed")` when
    /// reconciliation proves non-execution, or `indeterminateMutation` otherwise.
    /// A write stopped by the local fence instead throws `mutationNotSent(code:
    /// "fenced_by_unknown_effect")`; nothing was sent for that call.
    ///
    /// Session loss before the first write still throws `mutationNotSent(code:
    /// "session_lost_before_write")`, or the store's error if the outcome could
    /// not be recorded. A read-only call throws `disconnected` on session loss or
    /// `callTimedOut` after its wire deadline plus five seconds of reply grace.
    ///
    /// Cancelling the calling task throws `CancellationError` at once. A
    /// mutation that was not written yet is then never sent. One that was
    /// written may still run on the computer; the client keeps waiting for its
    /// answer, and later mutations queue behind it as behind any other.
    public func callManagement(
        method: String,
        params: FedJSONObject,
        preSendCheck: (@Sendable () -> Bool)? = nil
    ) async throws -> Data {
        try await checkStateStoreLifetime()
        guard let target = defaultManagementTarget else {
            throw FedFailure.catalogTargetUnavailable
        }
        return try await callManagement(target: target, method: method, params: params, preSendCheck: preSendCheck)
    }

    /// Management calls that already know their target module.
    /// The optional `preSendCheck` has the same contract as the default-target form.
    public func callManagement(
        target: FedManagementTarget,
        method: String,
        params: FedJSONObject,
        preSendCheck: (@Sendable () -> Bool)? = nil
    ) async throws -> Data {
        try await callManagementImpl(target: target, method: method, params: params, payload: nil, preSendCheck: preSendCheck)
    }

    /// Sends raw bytes only to a payload-declaring operation on a session that
    /// negotiated framed-calls-v1. Local refusals happen before admission or writes.
    /// The optional `preSendCheck` runs at the same writer boundary as other calls.
    public func callManagement(
        target: FedManagementTarget,
        method: String,
        params: FedJSONObject,
        payload: Data,
        preSendCheck: (@Sendable () -> Bool)? = nil
    ) async throws -> Data {
        try await callManagementImpl(target: target, method: method, params: params, payload: payload, preSendCheck: preSendCheck)
    }

    private func callManagementImpl(
        target: FedManagementTarget,
        method: String,
        params: FedJSONObject,
        payload: Data?,
        preSendCheck: (@Sendable () -> Bool)?
    ) async throws -> Data {
        try await runManagementCall(
            target: target,
            method: method,
            params: params,
            payload: payload,
            preSendCheck: preSendCheck,
            retainingOutcome: false,
            onEffectAssigned: { _ in }
        )
    }

    // MARK: - Tracked mutations

    /// `callManagement(method:params:)`, but the result carries the effect id
    /// of a mutation and failures are thrown as `FedTrackedCallError`, so a
    /// mutation whose reply was lost can be resolved later with
    /// ``settledOutcome(of:timeout:)``. A tracked mutation's outcome is kept
    /// in the state store for at most seven days after it settles; the
    /// 256-row limit can remove it sooner (see `FedOutcomeRetention`).
    ///
    /// Without `requireCatalog`, retries, admission and the mapping of outcomes
    /// to errors are those of `callManagement`; only the error is wrapped.
    /// Pass a stamp from `appliedCatalog()` to require the catalog used to
    /// validate the operation. The stamp is checked at preparation and again
    /// immediately before writing, before `preSendCheck` runs. A mismatch before
    /// the first write throws `FedCatalogChanged` as the underlying error and
    /// is not retried. The check is point-in-time: an update applied after the
    /// final check while the frame is being written is not caught.
    public func callManagementTracked(
        method: String,
        params: FedJSONObject,
        preSendCheck: (@Sendable () -> Bool)? = nil,
        requireCatalog: FedCatalogStamp? = nil
    ) async throws -> FedTrackedCallResult {
        do {
            try await checkStateStoreLifetime()
        } catch {
            throw FedTrackedCallError(effect: nil, underlying: error)
        }
        guard let target = defaultManagementTarget else {
            throw FedTrackedCallError(effect: nil, underlying: FedFailure.catalogTargetUnavailable)
        }
        return try await callManagementTracked(
            target: target, method: method, params: params, preSendCheck: preSendCheck, requireCatalog: requireCatalog
        )
    }

    /// Tracked form of `callManagement(target:method:params:)`; see
    /// ``callManagementTracked(method:params:preSendCheck:requireCatalog:)``.
    public func callManagementTracked(
        target: FedManagementTarget,
        method: String,
        params: FedJSONObject,
        preSendCheck: (@Sendable () -> Bool)? = nil,
        requireCatalog: FedCatalogStamp? = nil
    ) async throws -> FedTrackedCallResult {
        try await callManagementTrackedImpl(
            target: target, method: method, params: params, payload: nil, preSendCheck: preSendCheck, requireCatalog: requireCatalog
        )
    }

    /// Tracked form of `callManagement(target:method:params:payload:)`; see
    /// ``callManagementTracked(method:params:preSendCheck:requireCatalog:)``.
    public func callManagementTracked(
        target: FedManagementTarget,
        method: String,
        params: FedJSONObject,
        payload: Data,
        preSendCheck: (@Sendable () -> Bool)? = nil,
        requireCatalog: FedCatalogStamp? = nil
    ) async throws -> FedTrackedCallResult {
        try await callManagementTrackedImpl(
            target: target, method: method, params: params, payload: payload, preSendCheck: preSendCheck, requireCatalog: requireCatalog
        )
    }

    private func callManagementTrackedImpl(
        target: FedManagementTarget,
        method: String,
        params: FedJSONObject,
        payload: Data?,
        preSendCheck: (@Sendable () -> Bool)?,
        requireCatalog: FedCatalogStamp?
    ) async throws -> FedTrackedCallResult {
        var assigned: FedEffectID?
        do {
            let body = try await runManagementCall(
                target: target,
                method: method,
                params: params,
                payload: payload,
                preSendCheck: preSendCheck,
                retainingOutcome: true,
                requireCatalog: requireCatalog,
                onEffectAssigned: { assigned = $0 }
            )
            return FedTrackedCallResult(body: body, effect: assigned)
        } catch {
            throw FedTrackedCallError(effect: assigned, underlying: error)
        }
    }

    /// The outcome of a mutation sent with `callManagementTracked`, as that
    /// call would have reported it: the body for a recorded result,
    /// `FedFailure.moduleError` for a recorded refusal,
    /// `FedFailure.mutationNotSent` when it provably never reached the module,
    /// and `FedFailure.indeterminateMutation` when reconciliation could only
    /// settle it as possibly delivered.
    /// A first-write veto is retained as `mutationNotSent` with code
    /// `fed_pre_send_vetoed`, rather than the immediate `FedPreSendVetoed` error.
    /// A first-write catalog mismatch is retained as `mutationNotSent` with
    /// code `fed_catalog_changed`, rather than the immediate `FedCatalogChanged`.
    /// A mutation whose session ended before its request was written is
    /// retained as `mutationNotSent` with code `session_lost_before_write`.
    ///
    /// A result or a refusal is the one the module recorded. "Not sent" and
    /// "may have arrived" are not module records: they are what reconciliation
    /// or a local pre-send veto concluded about the call. The outcome is read
    /// from the state store, never from the computer, so it can be read any number of times
    /// while the store keeps it: at most seven days after it settles, less if
    /// the 256-row limit removes it sooner. Only `FedSQLiteStateStore` keeps
    /// it across a relaunch (a new store over the same directory);
    /// `FedMemoryStateStore` loses it with the process, and a custom store
    /// using the default `FedStateStore` implementations keeps nothing.
    ///
    /// A refusal whose body was over 64 KiB keeps only its code, so the thrown
    /// `moduleError` may then lack the message and detail.
    ///
    /// When the mutation has not settled yet (its reply was lost and
    /// reconciliation has not run), this waits until reconciliation settles
    /// it, on this session or a later one after reconnecting. The wait ends
    /// with `CancellationError` when the task is cancelled and with
    /// `FedSettledOutcomeError.timedOut` when `timeout` elapses; neither
    /// decides anything about the mutation.
    ///
    /// Throws `FedSettledOutcomeError.unknownEffect` for an id the store keeps
    /// no outcome for, `.resultNotRetained` for a result over 64 KiB, and
    /// `.storeClosed` once the state store is closed.
    public func settledOutcome(of effect: FedEffectID, timeout: Duration? = nil) async throws -> Data {
        try await openStoreForOutcomeLookup()
        let store = stateStore
        guard let timeout else {
            return try await Self.waitForSettledOutcome(of: effect, in: store)
        }
        return try await withThrowingTaskGroup(of: Data.self) { group in
            group.addTask { try await Self.waitForSettledOutcome(of: effect, in: store) }
            group.addTask {
                try await Task.sleep(for: timeout)
                throw FedSettledOutcomeError.timedOut
            }
            defer { group.cancelAll() }
            guard let first = try await group.next() else { throw FedSettledOutcomeError.timedOut }
            return first
        }
    }

    /// ``settledOutcome(of:timeout:)`` for an id saved with
    /// `FedEffectID.persistentString`. Text that is not a saved id throws
    /// `FedSettledOutcomeError.unknownEffect`.
    public func settledOutcome(ofPersistentString saved: String, timeout: Duration? = nil) async throws -> Data {
        guard let effect = FedEffectID(persistentString: saved) else {
            throw FedSettledOutcomeError.unknownEffect
        }
        return try await settledOutcome(of: effect, timeout: timeout)
    }

    /// Opens the state document the way `connect` does, so an outcome can be
    /// read after a relaunch before any session exists.
    private func openStoreForOutcomeLookup() async throws {
        if let sqlite = stateStore as? FedSQLiteStateStore {
            do {
                try await sqlite.checkNotClosed()
            } catch is FedStateStoreClosed {
                throw FedSettledOutcomeError.storeClosed
            }
        }
        do {
            try await openStateDocumentIfNeeded(localPublicKey: try await keyStore.staticPublicKey())
        } catch is FedStateStoreClosed {
            throw FedSettledOutcomeError.storeClosed
        }
    }

    /// Reads the retained outcome until it is settled, sleeping on
    /// `FedOutcomeSettlementSignal` between reads.
    private static func waitForSettledOutcome(
        of effect: FedEffectID,
        in store: any FedStateStore
    ) async throws -> Data {
        let signal = FedOutcomeSettlementSignal.shared
        while true {
            try Task.checkCancellation()
            // Read before the store so a commit during the read is not missed.
            let observed = signal.generation
            let outcome: FedRetainedOutcome?
            do {
                outcome = try await store.retainedOutcome(of: effect)
            } catch is FedStateStoreClosed {
                throw FedSettledOutcomeError.storeClosed
            }
            guard let outcome else { throw FedSettledOutcomeError.unknownEffect }
            if outcome.isSettled {
                return try FedOutcomeRetention.callerResult(outcome)
            }
            try await signal.wait(after: observed)
        }
    }

    /// Runs one management call. `onEffectAssigned` is called with a
    /// mutation's effect id as soon as it has one, before the request is
    /// written, so a tracked caller can report it with any later failure.
    private func runManagementCall(
        target: FedManagementTarget,
        method: String,
        params: FedJSONObject,
        payload: Data?,
        preSendCheck: (@Sendable () -> Bool)?,
        retainingOutcome: Bool,
        requiredSession: FedSessionEngine? = nil,
        requireCatalog: FedCatalogStamp? = nil,
        onEffectAssigned: (FedEffectID) -> Void
    ) async throws -> Data {
        try await checkStateStoreLifetime()
        var policy = activeProfile.admissionPolicy
        let startedAtNs = clock.nowNanoseconds()
        let lifetime = recoveryLifetime
        let recoveryAdmissionDeadline = Self.deadline(from: startedAtNs, adding: policy.defaultDeadlineMs * 1_000_000)
        if requiredSession != nil, automaticRecovery != nil { throw FedFailure.disconnected }
        // A mutation also waits until the new session has settled the lost one.
        let waitedForRecovery = try await waitForRecovery(until: recoveryAdmissionDeadline) { engine in
            !(await engine.wasMutation(moduleID: target.moduleID, method: method))
        }
        if waitedForRecovery {
            let now = clock.nowNanoseconds()
            guard now < recoveryAdmissionDeadline else { throw FedFailure.callTimedOut }
            policy = try FedAdmissionPolicySnapshot(
                queueCapacity: policy.queueCapacity,
                queueWaitTimeoutMs: policy.queueWaitTimeoutMs,
                defaultDeadlineMs: max(1, (recoveryAdmissionDeadline - now) / 1_000_000)
            )
        }
        guard let session = activeSession else { throw FedFailure.disconnected }
        guard requiredSession == nil || session.engine === requiredSession else { throw FedFailure.disconnected }
        guard case .ready = connectionState else { throw FedFailure.disconnected }
        if session.engine === timedOutReconciliation,
           await session.engine.wasMutation(moduleID: target.moduleID, method: method),
           try await !stateStore.unsettledEffects(forResponderPublicKey: activeProfile.responderStaticPublicKey).isEmpty {
            throw FedOriginEffectLog.mutationFenceFailure
        }

        // First admit (acquire permit, mint effect, encode the request frame) but
        // do NOT write it to the wire yet. On admission failure this throws and
        // the engine has already released/retained the permit, so nothing leaks
        // and no continuation is created.
        let prepared: FedPreparedManagementCall
        do {
            prepared = try await session.engine.prepareManagementCall(
                moduleID: target.moduleID,
                method: method,
                params: params,
                policy: policy,
                payload: payload,
                retainingOutcome: retainingOutcome,
                preSendCheck: preSendCheck,
                requiringMutation: requiredSession != nil,
                requireCatalog: requireCatalog
            )
        } catch let failure as FedPreparedEffectFailure {
            onEffectAssigned(failure.effect)
            throw failure.underlying
        } catch let fence as FedOriginEffectLog.MutationFence {
            await recoverFencingEffects(fence.effects, on: session.engine, lifetime: lifetime)
            throw FedOriginEffectLog.mutationFenceFailure
        }
        if prepared.isMutation {
            onEffectAssigned(prepared.effect)
        }
        let admittedAtNs = clock.nowNanoseconds()

        // Then register the response continuation under the actor's isolation
        // BEFORE the first network write, and dispatch. Registering first is what
        // closes the race: a fast response cannot be processed before the
        // continuation exists, and a session-loss drain either resumes it
        // (completePendingCalls) or leaves it for the dispatch-failure abort below.
        // The dispatch-failure path keeps permit cleanup mutation-aware (release
        // pure / retain ledgered), and abortInstalledCall is idempotent with a
        // concurrent drain, so the continuation resumes exactly once with no leak.
        let effect = prepared.effect
        do {
            return try await awaitManagementReply(
                prepared, on: session, method: method, startedAtNs: startedAtNs,
                admittedAtNs: admittedAtNs, recoveryLifetime: lifetime
            )
        } catch let wait as MutationRecoveryWait {
            if requiredSession != nil { throw FedFailure.disconnected }
            return try await recoveredResult(for: effect, wait: wait, lifetime: lifetime)
        }
    }

    private func awaitManagementReply(
        _ prepared: FedPreparedManagementCall, on session: FedDialedSession, method: String,
        startedAtNs: UInt64, admittedAtNs: UInt64, recoveryLifetime: UInt64
    ) async throws -> Data {
        let effect = prepared.effect
        let cancellation = CallCancellation()
        return try await withTaskCancellationHandler(
            operation: {
                try await withCheckedThrowingContinuation { continuation in
                    // The wire budget cannot bound a lost reply on a live
                    // session. Grace allows a terminal frame already in flight
                    // to arrive without turning a local timeout into a redial.
                    let sum = admittedAtNs.addingReportingOverflow((prepared.permit.deadlineMs + 5_000) * 1_000_000)
                    let deadline = sum.overflow ? UInt64.max : sum.partialValue
                    let deadlineTask = Task { [weak self, clock] in
                        do {
                            try await clock.sleep(untilNanoseconds: deadline)
                            try Task.checkCancellation()
                            await self?.resolvePendingCall(effect: effect) { pending in
                                let error = await pending.engine.expireManagementCall(pending.prepared)
                                return .failure(Self.sessionLossResult(for: pending, error: error))
                            }
                        } catch {
                            // Reply, cancellation, or teardown removed the call.
                        }
                    }
                    pendingCalls[effect.seq] = PendingCall(
                        effect: effect,
                        isMutation: prepared.isMutation,
                        permit: prepared.permit,
                        engine: session.engine,
                        prepared: prepared,
                        cancellation: cancellation,
                        recoveryLifetime: recoveryLifetime,
                        continuation: continuation,
                        method: method,
                        startedAtNs: startedAtNs,
                        admittedAtNs: admittedAtNs,
                        dispatchStartedAtNs: clock.nowNanoseconds(),
                        deadlineTask: deadlineTask
                    )
                    Task { [weak self] in
                        do {
                            try await session.engine.dispatchPreparedCall(prepared)
                        } catch {
                            await self?.abortInstalledCall(effect: effect, error: error)
                        }
                    }
                }
            },
            onCancel: { [weak self] in
                cancellation.cancel()
                Task { [weak self] in await self?.cancelPendingCall(effect) }
            }
        )
    }

    /// Answers a cancelled caller at once. A mutation that was not written yet
    /// is stopped and settled as not sent. One that was written stays pending
    /// without a caller: dropping it here would leave its row open with nothing
    /// to settle it, and that row refuses every later mutation.
    private func cancelPendingCall(_ effect: FedEffectID) async {
        guard let call = pendingCalls[effect.seq], call.effect == effect else { return }
        guard call.isMutation else {
            await resolvePendingCall(effect: effect) { pending in
                await pending.engine.releasePermit(pending.permit)
                return .failure(CancellationError())
            }
            return
        }
        guard call.prepared.preSendGate?.cancelBeforeWrite() == true else {
            pendingCalls[effect.seq]?.continuation = nil
            call.continuation?.resume(throwing: CancellationError())
            return
        }
        pendingCalls.removeValue(forKey: effect.seq)
        call.deadlineTask.cancel()
        call.continuation?.resume(throwing: CancellationError())
        await call.engine.settleCancelledBeforeWrite(call.prepared)
    }

    // MARK: - Subscriptions

    /// Opens a catalog-advertised management watch. Payloads and cursors are opaque;
    /// no handle escapes until the peer accepts with `open`.
    public func subscribe(module: String, op: String, body: Data) async throws -> FedSubscription {
        try await subscribe(module: module, op: op, body: body, requiredSession: nil)
    }

    private func subscribe(module: String, op: String, body: Data, requiredSession: FedSessionEngine?) async throws -> FedSubscription {
        try await checkStateStoreLifetime()
        try Task.checkCancellation()
        guard let session = activeSession ?? establishingSession else {
            throw FedSubscriptionFailure(reason: .sessionLost, underlying: .disconnected)
        }
        guard requiredSession == nil || session.engine === requiredSession else {
            throw FedSubscriptionFailure(reason: .sessionLost, underlying: .disconnected)
        }
        let generation = subscriptionGeneration
        let cap = try await session.engine.subscriptionAdmission(module: module, op: op, bodyBytes: body.count)
        try Task.checkCancellation()
        guard generation == subscriptionGeneration, isCurrentSession(session) else {
            throw FedSubscriptionFailure(reason: .sessionLost, underlying: .disconnected)
        }
        guard subscriptions.count < Int(cap) else { throw FedSubscriptionFailure(reason: .subscriptionLimit) }
        guard nextSubscriptionID <= FedSubscriptionCodec.maximumID else {
            throw FedSubscriptionFailure(reason: .subscriptionLimit)
        }
        let id = nextSubscriptionID
        nextSubscriptionID += 1
        let record = SubscriptionRecord()
        subscriptions[id] = record
        let frame = FedFrame(type: "subscribe", fields: [
            "id": .integer(id), "module": .string(module), "op": .string(op),
        ], body: body)
        try record.wire.receive(frame)
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                record.opening = continuation
                if Task.isCancelled {
                    cancelSubscription(id: id, generation: generation)
                } else {
                    subscriptionOutbox.append((id, frame))
                    startSubscriptionWriter(session: session, generation: generation)
                }
            }
        } onCancel: { [weak self] in
            Task { await self?.cancelSubscription(id: id, generation: generation) }
        }
        if Task.isCancelled {
            cancelSubscription(id: id, generation: generation)
            throw CancellationError()
        }
        return FedSubscription(storage: record.storage) { [weak self] in
            await self?.cancelSubscription(id: id, generation: generation)
        }
    }

    private func isCurrentSession(_ session: FedDialedSession) -> Bool {
        activeSession?.engine === session.engine
    }

    private func cancelSubscription(id: UInt64, generation: UUID) {
        guard generation == subscriptionGeneration, let record = subscriptions[id], !record.closing else { return }
        record.opening?.resume(throwing: CancellationError())
        record.opening = nil
        closeSubscription(id: id, record: record, reason: .unsubscribed)
    }

    private func closeSubscription(id: UInt64, record: SubscriptionRecord, reason: FedSubscriptionReason) {
        guard !record.closing else { return }
        record.closing = true
        record.storage.settle(.success(FedSubscriptionEnd(reason: reason, source: .local, body: Data(), moduleError: nil)))
        if !record.writeStarted {
            subscriptionOutbox.removeAll { $0.id == id }
            subscriptions.removeValue(forKey: id)
            return
        }
        record.wire.unsubscribe()
        subscriptionOutbox.append((id, FedFrame(type: "unsubscribe", fields: ["id": .integer(id)])))
        if let session = activeSession { startSubscriptionWriter(session: session, generation: subscriptionGeneration) }
    }

    private func receiveSubscription(_ frame: FedFrame) throws {
        guard case .integer(let id) = frame.header["id"], let record = subscriptions[id] else {
            throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
        }
        try record.wire.receive(frame)
        switch frame.typeName {
        case "open":
            record.opening?.resume()
            record.opening = nil
        case "subscription_refused":
            guard case .string(let code) = frame.header["code"] else { return }
            let failure = FedSubscriptionFailure(reason: .init(rawValue: code), source: .peer)
            record.opening?.resume(throwing: failure)
            record.opening = nil
            record.storage.settle(.failure(failure))
            subscriptions.removeValue(forKey: id)
            subscriptionOutbox.removeAll { $0.id == id }
        case "notice":
            if !record.closing, !record.storage.offer(frame.body) {
                closeSubscription(id: id, record: record, reason: .lagged)
            }
        case "end":
            guard case .string(let reason) = frame.header["reason"] else { return }
            let moduleError = reason == "module_error" ? try FedSubscriptionCodec.moduleError(frame.body) : nil
            record.storage.settle(.success(FedSubscriptionEnd(
                reason: .init(rawValue: reason), source: .peer, body: frame.body, moduleError: moduleError
            )))
            subscriptions.removeValue(forKey: id)
            // A queued unsubscribe is unnecessary once the peer has ended the watch.
            subscriptionOutbox.removeAll { $0.id == id }
        default: throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
        }
    }

    /// At most one writer and one coalesced unsubscribe per reserved id. The reader
    /// only offers/enqueues; a stalled carrier is closed by the monotonic deadline.
    private func startSubscriptionWriter(session: FedDialedSession, generation: UUID) {
        guard subscriptionWriter == nil else { return }
        subscriptionWriter = Task { [weak self] in
            await self?.writeSubscriptions(session: session, generation: generation)
        }
    }

    private func writeSubscriptions(session: FedDialedSession, generation: UUID) async {
        while generation == subscriptionGeneration, isCurrentSession(session), !Task.isCancelled {
            guard !subscriptionOutbox.isEmpty else { subscriptionWriter = nil; return }
            let command = subscriptionOutbox.removeFirst()
            guard let record = subscriptions[command.id] else { continue }
            if command.frame.typeName == "subscribe" { record.writeStarted = true }
            do {
                try await FedStageDeadlineRunner(clock: clock).run(stage: .carrierConnect, duration: .seconds(15)) {
                    try await session.engine.sendSubscriptionFrame(command.frame)
                }
            } catch {
                guard generation == subscriptionGeneration, isCurrentSession(session) else { return }
                await handleSessionLoss(error, context: "subscription write", session: session)
                return
            }
        }
    }

    var subscriptionReservationCount: Int { subscriptions.count }
    var subscriptionWaiterCount: Int { subscriptions.values.reduce(0) { $0 + $1.storage.waitingConsumers } }
    func waitForSubscriptionWriter() async { await subscriptionWriter?.value }

    // MARK: - Automatic mutation recovery

    private static func deadline(from now: UInt64, adding duration: UInt64) -> UInt64 {
        let sum = now.addingReportingOverflow(duration)
        return sum.overflow ? UInt64.max : sum.partialValue
    }

    private var mutationRecoveryBudget: UInt64 {
        // Combine the configured dial stages with one extra negotiation budget
        // for asking the peer about unresolved effects and committing its answers.
        // Traffic on the new session cannot extend this deadline.
        [dialPolicy.carrierConnect, dialPolicy.webSocketUpgrade, dialPolicy.relayAuthentication,
         dialPolicy.noiseHandshake, dialPolicy.fedNegotiation, dialPolicy.fedNegotiation]
            .reduce(0) { Self.deadline(from: $0, adding: fedDurationNanoseconds($1)) }
    }

    /// The active session, after waiting for one that is being replaced.
    private func sessionAfterRecovery() async throws -> FedDialedSession {
        let deadline = Self.deadline(from: clock.nowNanoseconds(),
                                     adding: activeProfile.admissionPolicy.defaultDeadlineMs * 1_000_000)
        _ = try await waitForRecovery(until: deadline) { _ in true }
        guard let session = activeSession else { throw FedFailure.disconnected }
        return session
    }

    /// Waits while the client replaces its session after a lost answer. Once the
    /// new session is ready, `mayUse` says whether the caller can go on with it
    /// or needs the whole recovery to end. Returns whether it waited; without a
    /// recovery it returns at once.
    private func waitForRecovery(until deadline: UInt64, mayUse: (FedSessionEngine) async -> Bool) async throws -> Bool {
        let lifetime = recoveryLifetime
        var waited = false
        while let recovery = automaticRecovery {
            let readyEngine: FedSessionEngine? = if case .ready = connectionState,
                                                    activeSession?.engine === recovery.replacement {
                activeSession?.engine
            } else { nil }
            let wait = recovery.addWaiter(untilReady: readyEngine == nil)
            defer { recovery.removeWaiter(wait.waiterID) }
            if let readyEngine, await mayUse(readyEngine) {
                if automaticRecovery != nil, activeSession?.engine !== readyEngine { continue }
                break
            }
            try await waitForMutationRecovery(wait, until: deadline)
            guard lifetime == recoveryLifetime else { throw FedFailure.disconnected }
            waited = true
        }
        return waited
    }

    private func waitForMutationRecovery(_ wait: MutationRecoveryWait, until deadline: UInt64) async throws {
        let (recoveryID, waiterID) = (wait.recoveryID, wait.waiterID)
        // Do not await a cancelled clock sleep: a clock can remain parked
        // until its deadline even after the recovery has finished.
        let timer = Task { [weak self, clock] in
            do {
                try await clock.sleep(untilNanoseconds: deadline)
                try Task.checkCancellation()
                await self?.expireMutationRecoveryWaiter(waiterID, recoveryID: recoveryID)
            } catch {
                // Recovery finished or the caller left before the deadline.
            }
        }
        defer { timer.cancel() }
        var iterator = wait.reports.makeAsyncIterator()
        _ = try await iterator.next()
        try Task.checkCancellation()
    }

    private func expireMutationRecoveryWaiter(_ waiterID: UUID, recoveryID: UUID) {
        guard automaticRecovery?.id == recoveryID else { return }
        automaticRecovery?.removeWaiter(waiterID)?.finish(throwing: FedFailure.callTimedOut)
    }

    /// Starts a recovery of `effects` from the session `source`, or adds them
    /// to the one already running for it. Returns nil when that session can no
    /// longer be recovered from. The recovery runs with or without waiters.
    private func registerMutationRecovery(
        of effects: [FedEffectID], from source: FedSessionEngine, lifetime: UInt64
    ) -> MutationRecovery? {
        guard lifetime == recoveryLifetime, !explicitlyDisconnected else { return nil }
        let recovery: MutationRecovery
        if let running = automaticRecovery {
            guard running.source === source else { return nil }
            recovery = running
        } else {
            guard activeSession?.engine === source || lostRecoverySource === source else {
                return nil
            }
            let deadline = Self.deadline(from: clock.nowNanoseconds(), adding: mutationRecoveryBudget)
            recovery = MutationRecovery(source: source, peer: activeProfile.peerIdentity, deadline: deadline)
            automaticRecovery = recovery
            recovery.replacement = establishingSession?.engine
            let id = recovery.id
            let clock = self.clock
            recovery.timeoutTask = Task { [weak self] in
                do {
                    try await clock.sleep(untilNanoseconds: deadline)
                    try Task.checkCancellation()
                    await self?.expireMutationRecovery(id)
                } catch {
                    // Completion or explicit disconnect cancelled the timer.
                }
            }
            startRecoveryDialIfNeeded(recovery)
        }

        let known = recovery.effects.count
        recovery.effects.formUnion(effects)
        if recovery.effects.count != known { publishRecovery() }
        return recovery
    }

    /// Recovers the open effects that made the fence refuse a mutation, if
    /// nothing else will settle them on this session.
    ///
    /// Effects that this session already asked the computer about don't count.
    /// Its answer could not settle them, and a new session would only ask the
    /// same question again, so every retry of a refused mutation would replace
    /// the session and fail the reads that are open on it.
    private func recoverFencingEffects(_ effects: [FedEffectID], on engine: FedSessionEngine, lifetime: UInt64) async {
        let unasked = await engine.effectsNotReconciled(among: effects)
        guard automaticRecovery == nil, activeSession?.engine === engine, fenceRecoverySource !== engine else { return }
        let unattended = unasked.filter { pendingCalls[$0.seq]?.effect != $0 }
        guard !unattended.isEmpty else { return }
        fenceRecoverySource = engine
        _ = registerMutationRecovery(of: unattended, from: engine, lifetime: lifetime)
    }

    private func recoveredResult(for effect: FedEffectID, wait: MutationRecoveryWait, lifetime: UInt64) async throws -> Data {
        defer {
            if automaticRecovery?.id == wait.recoveryID {
                automaticRecovery?.waiters.removeValue(forKey: wait.waiterID)
            }
        }
        var iterator = wait.reports.makeAsyncIterator()
        let report = try await iterator.next()
        try Task.checkCancellation()
        guard lifetime == recoveryLifetime, let outcome = report?[effect] else { throw FedFailure.indeterminateMutation }
        switch outcome.disposition {
        case .notSent:
            throw FedFailure.mutationNotSent(code: "fed_recovery_not_executed")
        case .recorded where outcome.body != nil:
            // A retained error envelope throws the same module error as a
            // live reply; without the envelope we cannot reproduce the error.
            return try outcome.callerResult()
        default:
            throw FedFailure.indeterminateMutation
        }
    }

    private func startRecoveryDialIfNeeded(_ recovery: MutationRecovery) {
        // Session loss already owns carrier teardown and may schedule the
        // ordinary reconnect. Don't replace that attempt with another dial.
        guard !handlingRecoverableLoss, pendingReconnect == nil,
              activeDialGeneration != dialGeneration, recovery.dialTask == nil else { return }
        let id = recovery.id
        recovery.dialTask = Task { [weak self] in await self?.runRecoveryDial(id) }
    }

    private func runRecoveryDial(_ id: UUID) async {
        guard let recovery = automaticRecovery, recovery.id == id else { return }
        defer { recovery.dialTask = nil }
        guard !handlingRecoverableLoss, pendingReconnect == nil else {
            // The carrier failed before this task could replace it. Let
            // session-loss handling choose the reconnect now.
            return
        }
        if activeSession?.engine === recovery.source {
            dialGeneration &+= 1
            cancelBackgroundWork()
            let generation = dialGeneration
            await tearDownSession(reason: .disconnected, recoverMutations: true)
            guard !isDialStale(generation), automaticRecovery?.id == id else { return }
            publish(.disconnected(reason: .disconnected))
        }
        do {
            try await beginDialCycle()
        } catch {
            // Retryable dial failures already scheduled backoff. A terminal
            // failure still cannot tell us what happened to the lost writes.
        }
    }

    private func reconciliationCompleted(on engine: FedSessionEngine, report: MutationRecovery.Report) {
        guard let recovery = automaticRecovery, recovery.replacement === engine,
              clock.nowNanoseconds() < recovery.deadline else { return }
        recovery.report = report
        if activeSession?.engine === engine { finishMutationRecovery(with: report) }
    }

    private func expireMutationRecovery(_ id: UUID) async {
        guard let recovery = automaticRecovery, recovery.id == id else { return }
        let retireDial = recovery.dialTask != nil && activeSession == nil && pendingReconnect == nil
        timedOutReconciliation = recovery.replacement
        finishMutationRecovery()
        if retireDial {
            dialGeneration &+= 1
            let generation = dialGeneration
            await tearDownSession(reason: .disconnected)
            if generation == dialGeneration, !explicitlyDisconnected, activeSession == nil {
                publish(.disconnected(reason: .disconnected))
            }
        }
    }

    private func finishMutationRecovery(with report: MutationRecovery.Report? = nil) {
        guard let recovery = automaticRecovery else { return }
        automaticRecovery = nil
        publishRecovery()
        if lostRecoverySource === recovery.source { lostRecoverySource = nil }
        recovery.timeoutTask?.cancel()
        recovery.dialTask?.cancel()
        let outcomes = report ?? [:]
        let effects = recovery.effects.union(outcomes.keys)
        let recorded = outcomes.values.count { $0.disposition == .recorded && $0.body != nil }
        let notSent = outcomes.values.count { $0.disposition == .notSent }
        Logger(subsystem: "io.cortexkit.subcfed", category: "session")
            .info("Mutation recovery for \(recovery.peer, privacy: .private(mask: .hash)): effects=\(effects.count), recorded=\(recorded), not_sent=\(notSent), indeterminate=\(effects.count - recorded - notSent)")
        for waiter in recovery.waiters.values {
            if let report { waiter.yield(report) }
            waiter.finish()
        }
        recovery.waiters.removeAll()
        recovery.finishReadyWaiters()
    }

    private func cancelMutationRecovery() {
        recoveryLifetime &+= 1
        lostRecoverySource = nil
        handlingRecoverableLoss = false
        timedOutReconciliation = nil
        finishMutationRecovery()
    }

    // MARK: - Dial cycle

    private var isDialCycleActive: Bool {
        switch connectionState {
        case .dialing, .authenticating, .awaitingPeer, .negotiating:
            return true
        default:
            return false
        }
    }

    /// One candidate cleared for dialing this cycle, with the role this side
    /// plays for it (initiate, or redeem a relay grant).
    private struct FedEligibleCandidate {
        let candidate: FedPeerCandidate
        let role: FedDialInitiationRole
    }

    /// Whether a dial cycle started at `generation` must abort: the generation was
    /// invalidated (disconnect/suspend/profile-change), the peer was explicitly
    /// disconnected, or the task was cancelled.
    private func isDialStale(_ generation: UInt64) -> Bool {
        generation != dialGeneration || explicitlyDisconnected || Task.isCancelled
    }

    private func beginDialCycle() async throws {
        activatePendingProfileIfNeeded()

        // Serialize dial cycles: only one per generation. A concurrent connect for
        // an already-active generation joins the running cycle instead of minting
        // a second attempt ID.
        let generation = dialGeneration
        guard activeDialGeneration != generation else { return }
        activeDialGeneration = generation
        let recoveryDeadline = automaticRecovery?.deadline
        defer {
            if activeDialGeneration == generation { activeDialGeneration = nil }
        }

        // Ownership and enrollment use the live key-store public key and the
        // profile-pinned responder key before any attempt identifier is minted
        // and before any carrier or DNS work begins.
        let localPublicKey = try await keyStore.staticPublicKey()
        if isDialStale(generation) { throw FedFailure.cancelled }
        guard localPublicKey.count == 32 else {
            throw finishPreCarrier(with: .invalidProfile(field: "localPublicKey"))
        }

        if !activeProfile.enrollmentClass.isHuman {
            throw finishPreCarrier(with: .unsupportedEnrollmentClass)
        }

        try await openStateDocumentIfNeeded(localPublicKey: localPublicKey)
        if isDialStale(generation) { throw FedFailure.cancelled }
        // This fence protects configurations whose key store reports provenance.
        // An embedder that cannot report it yields `.unknown`, which must not fence
        // every fresh install. A fresh device can crash after key creation but before
        // its first store commit, then relaunch as preexisting-key plus fresh-store;
        // fencing that benign case is intentional because enrollment is exactly the
        // ceremony a fresh device still needs, and a completed enrollment clears it.
        if await keyStore.noiseKeyProvenance() == .preexisting,
           stateDocumentCreatedInClientLifetime == true,
           reenrollmentAcknowledgment == nil
        {
            throw finishPreCarrier(with: .storeLossReenrollmentRequired)
        }

        let snapshot = await observedNetworkProvider()
        if isDialStale(generation) { throw FedFailure.cancelled }
        let profile = activeProfile
        let candidates: [FedPeerCandidate]
        if let provider = dialCandidatesProvider {
            do {
                candidates = try await acquireDialCandidates(from: provider, profile: profile, generation: generation)
            } catch {
                if isDialStale(generation) { throw FedFailure.cancelled }
                throw finishCandidateAcquisition(with: error)
            }
        } else {
            candidates = profile.candidates
        }
        if isDialStale(generation) { throw FedFailure.cancelled }
        let fresh = candidates.filter { isUnusedRelayPipe($0) }
        if dialCandidatesProvider != nil,
           fresh.isEmpty || Set(fresh.map(\.candidateID)).count != fresh.count {
            throw finishCandidateAcquisition()
        }

        // Ownership is evaluated per candidate class inside eligibility: a peer
        // that does not own a direct candidate may still redeem a relay grant, so
        // a single notDialOwner gate no longer refuses the whole cycle.
        let eligibility = evaluateEligibility(candidates: fresh, profile: profile, snapshot: snapshot, localPublicKey: localPublicKey)
        switch eligibility {
        case .failure(let failure):
            throw finishPreCarrier(with: failure)
        case .success(let eligible):
            try await runEligibleDial(
                eligible: eligible,
                localPublicKey: localPublicKey,
                snapshot: snapshot,
                generation: generation,
                recoveryDeadline: recoveryDeadline
            )
        }
    }

    private func acquireDialCandidates(
        from provider: @escaping DialCandidatesProvider, profile: FedPeerProfile, generation: UInt64,
        recoveryDeadline: UInt64? = nil
    ) async throws -> [FedPeerCandidate] {
        let clock = self.clock
        let deadline = min(
            Self.deadline(from: clock.nowNanoseconds(), adding: fedDurationNanoseconds(dialPolicy.carrierConnect)),
            automaticRecovery?.deadline ?? UInt64.max,
            recoveryDeadline ?? UInt64.max
        )
        let task = Task {
            try await FedStageDeadlineRunner(clock: clock).runCancellable(stage: .carrierConnect, deadline: deadline) {
                guard clock.nowNanoseconds() < deadline else { throw FedDeadlineError.timedOut(.carrierConnect) }
                let candidates = try await provider(profile)
                guard clock.nowNanoseconds() < deadline else { throw FedDeadlineError.timedOut(.carrierConnect) }
                return candidates
            }
        }
        candidateAcquisition = (generation, task)
        defer {
            if candidateAcquisition?.generation == generation { candidateAcquisition = nil }
        }
        return try await withTaskCancellationHandler {
            try await task.value
        } onCancel: {
            task.cancel()
        }
    }

    private func isUnusedRelayPipe(_ candidate: FedPeerCandidate) -> Bool {
        guard case .relay(let relay) = candidate, attemptedRelayPipes.contains(relay.pipeID) else { return true }
        Logger(subsystem: "io.cortexkit.subcfed", category: "session")
            .info("Skipping relay candidate: relay pipe already attempted")
        return false
    }

    private func openStateDocumentIfNeeded(localPublicKey: Data) async throws {
        try await checkStateStoreLifetime()
        guard stateDocumentCreatedInClientLifetime == nil else { return }
        let result = try await stateStore.open(localPublicKey: localPublicKey)
        stateDocumentCreatedInClientLifetime = result.created
        reenrollmentAcknowledgment = result.document.reenrollmentAcknowledgment
    }

    private func checkStateStoreLifetime() async throws {
        guard let sqlite = stateStore as? FedSQLiteStateStore else { return }
        do {
            try await sqlite.checkNotClosed()
        } catch let error as FedStateStoreClosed {
            await handleSessionLoss(error)
            throw error
        }
    }

    private func evaluateEligibility(
        candidates: [FedPeerCandidate],
        profile: FedPeerProfile,
        snapshot: FedObservedNetworkSnapshot,
        localPublicKey: Data
    ) -> Result<[FedEligibleCandidate], FedFailure> {
        let order = candidates.map(\.candidateID)
        let byID = Dictionary(uniqueKeysWithValues: candidates.map { ($0.candidateID, $0) })
        let planned = planner.planEligible(
            profileOrder: order,
            classForID: { id in byID[id]?.candidateClass },
            factsForID: { id in
                guard let candidate = byID[id] else { return nil }
                return suppressionFacts(for: candidate, snapshot: snapshot, profile: profile)
            },
            networkSnapshotDigest: snapshot.digest
        )
        switch planned {
        case .failure(let failure):
            return .failure(failure)
        case .success(let ids):
            // Apply LAN hygiene and per-candidate ownership without minting an
            // attempt ID. Hygiene-rejected candidates are suppressed; ownership
            // decides whether this side may initiate (or, for relay, redeem) each
            // remaining candidate.
            var eligible: [FedEligibleCandidate] = []
            var hygieneFailures: [CandidateFailure] = []
            var ownershipBlocked = false
            for id in ids {
                guard let candidate = byID[id] else { continue }
                if let reason = candidate.directHygieneRejection(peerVerified: profile.isVerified, snapshot: snapshot) {
                    let failure = CandidateFailure(
                        candidateID: id,
                        stage: .carrierConnect,
                        reason: .rejected(reason)
                    )
                    hygieneFailures.append(failure)
                    planner.noteFailure(
                        candidateID: id,
                        candidateClass: candidate.candidateClass,
                        failure: failure,
                        facts: suppressionFacts(for: candidate, snapshot: snapshot, profile: profile)
                    )
                    continue
                }
                let role = FedDialOwnership.initiationRole(
                    for: candidate.candidateClass,
                    localPublicKey: localPublicKey,
                    responderPublicKey: profile.responderStaticPublicKey,
                    facts: profile.dialOwnership
                )
                // Actionable if we may initiate, or it is a relay candidate we may
                // redeem a grant for (initiation withheld on the higher-key side).
                let actionable: Bool
                switch (role, candidate.candidateClass) {
                case (.initiator, _):
                    actionable = true
                case (.responder, .relay):
                    actionable = true
                case (.responder, .lanDirect), (.responder, .publicDirect):
                    // Direct candidates keep the single-dialer rule.
                    actionable = false
                }
                if !actionable {
                    ownershipBlocked = true
                    continue
                }
                eligible.append(FedEligibleCandidate(candidate: candidate, role: role))
            }
            if eligible.isEmpty {
                if !hygieneFailures.isEmpty {
                    // All candidates rejected during hygiene — still no attempt ID.
                    let retained = planner.suppression.retainedFailures(
                        inProfileOrder: order
                    )
                    return .failure(.noEligibleCandidates(retained.isEmpty ? hygieneFailures : retained))
                }
                if ownershipBlocked {
                    // Candidates exist but this side may neither initiate nor redeem
                    // any of them — refuse before minting an attempt ID or opening a
                    // carrier.
                    return .failure(.notDialOwner)
                }
                let retained = planner.suppression.retainedFailures(
                    inProfileOrder: order
                )
                return .failure(.noEligibleCandidates(retained))
            }
            return .success(eligible)
        }
    }

    private func runEligibleDial(
        eligible: [FedEligibleCandidate],
        localPublicKey: Data,
        snapshot: FedObservedNetworkSnapshot,
        generation: UInt64,
        recoveryDeadline: UInt64?
    ) async throws {
        if isDialStale(generation) { throw FedFailure.cancelled }
        let attemptEntropy = try entropy.randomBytes(count: 16)
        let attemptID = FedHelloCodec.mintConnectionAttemptID(entropy: attemptEntropy)
        lastAttemptID = attemptID
        dialStartedAtNs = nil
        let localPrivateKey = try await keyStore.staticPrivateKey()
        let companionKey = try await keyStore.companionSigningPrivateKey()

        var failures: [String: CandidateFailure] = [:]
        let orderedCandidates = eligible.map { ($0.candidate, $0.role) }
        let networkFactory = dialFactory as? FedNetworkDialFactory
        var remaining = orderedCandidates
        if networkFactory != nil {
            // Keep the order within each class, with the existing direct ladder
            // (LAN then public) ahead of relay. Custom factories keep profile order.
            remaining = [.lanDirect, .publicDirect, .relay].flatMap { candidateClass in
                orderedCandidates.filter { $0.0.candidateClass == candidateClass }
            }
        }
        let dialOrder = remaining.map { $0.0.candidateID }
        var relayProvider = relayCandidateProvider
        var dialingLazyRelay = false
        var lazyRelayFailures: [CandidateFailure] = []

        func recordFailure(_ failure: CandidateFailure, for candidate: FedPeerCandidate) {
            if dialingLazyRelay {
                // A fresh grant has no retained failure, and a spent pipe cannot
                // be tried again. Do not let its ID overwrite a direct failure.
                lazyRelayFailures.append(failure)
                return
            }
            if !failure.reason.permitsCandidateFallback { relayProvider = nil }
            failures[failure.candidateID] = failure
            planner.noteFailure(candidateID: failure.candidateID, candidateClass: candidate.candidateClass,
                failure: failure, facts: suppressionFacts(for: candidate, snapshot: snapshot, profile: activeProfile))
        }

        while !remaining.isEmpty || (relayProvider != nil && !failures.isEmpty) {
            if isDialStale(generation) {
                throw FedFailure.cancelled
            }
            guard let first = remaining.first else {
                guard let provider = relayProvider else { break }
                relayProvider = nil
                let profile = activeProfile
                let offered: [FedPeerCandidate]
                do {
                    offered = try await acquireDialCandidates(from: { profile in
                        if let relay = try await provider(profile) { return [relay] }
                        return []
                    }, profile: profile, generation: generation, recoveryDeadline: recoveryDeadline)
                } catch {
                    if isDialStale(generation) || error is CancellationError || (error as? FedFailure) == .cancelled {
                        throw FedFailure.cancelled
                    }
                    if FedPushServiceRefusal.isAccountDeleted(error) {
                        throw finishAttempt(with: .accountDeleted, attemptID: attemptID)
                    }
                    lazyRelayFailures.append(candidateAcquisitionFailure(error))
                    break
                }
                if isDialStale(generation) { throw FedFailure.cancelled }
                guard let candidate = offered.first, case .relay = candidate, isUnusedRelayPipe(candidate) else { break }

                let role = FedDialOwnership.initiationRole(
                    for: .relay, localPublicKey: localPublicKey,
                    responderPublicKey: profile.responderStaticPublicKey, facts: profile.dialOwnership
                )
                dialingLazyRelay = true
                remaining = [(candidate, role)]
                continue
            }
            let (candidate, role): (FedPeerCandidate, FedDialInitiationRole)
            let directCarrier: FedTCPRecordCarrier?
            if let networkFactory, first.0.candidateClass != .relay {
                let direct = remaining.prefix { $0.0.candidateClass != .relay }.map { $0.0 }
                let result: FedDirectConnectResult
                do {
                    result = try await networkFactory.raceDirect(direct, clock: clock, policy: dialPolicy) { candidate in
                        try await self.startCarrier(candidate, attemptID: attemptID, generation: generation)
                    }
                } catch is CancellationError {
                    throw FedFailure.cancelled
                }
                if isDialStale(generation) {
                    await result.winner?.carrier.close()
                    throw FedFailure.cancelled
                }
                for (index, failure) in result.failures {
                    recordFailure(failure, for: direct[index])
                }
                if let winner = result.winner {
                    (candidate, role) = remaining[winner.index]
                    directCarrier = winner.carrier
                    // A later racer may have published its connect stage first.
                    publish(.dialing(attemptID: attemptID, candidateID: candidate.candidateID, stage: .noiseHandshake))
                    remaining.remove(at: winner.index)
                } else {
                    remaining.removeFirst(direct.count)
                    continue
                }
                remaining.removeAll { failures[$0.0.candidateID] != nil }
            } else {
                (candidate, role) = remaining.removeFirst()
                directCarrier = nil
                // The factory may have redeemed the pipe even when dialing fails.
                // Reserve it before handing it over, including on cancellation.
                guard isUnusedRelayPipe(candidate) else { continue }
                try startCarrier(candidate, attemptID: attemptID, generation: generation)
                if case .relay(let relay) = candidate {
                    attemptedRelayPipes.insert(relay.pipeID)
                    relayProvider = nil
                }
            }
            let context = FedDialAttemptContext(
                attemptID: attemptID,
                localPublicKey: localPublicKey,
                localPrivateKey: localPrivateKey,
                responderStaticPublicKey: activeProfile.responderStaticPublicKey,
                companionSigningPrivateKey: companionKey,
                dialPolicy: dialPolicy,
                helloPolicy: activeProfile.helloPolicy,
                clock: clock,
                entropy: entropy,
                stateStore: stateStore,
                observedNetwork: snapshot,
                initiationRole: role,
                // The carrier reports phases as it enters them; publishing is
                // the client's job, since only it holds the attempt identity.
                progress: { [weak self] phase in
                    guard let self else { return }
                    Task { await self.publish(phase, attemptID: attemptID, candidateID: candidate.candidateID) }
                },
                appAttestProvider: appAttestProvider
            )
            do {
                let dialed: FedDialedSession
                if let directCarrier, let networkFactory {
                    dialed = try await networkFactory.dialDirect(carrier: directCarrier, context: context)
                } else {
                    dialed = try await dialFactory.dial(candidate: candidate, context: context)
                }
                // A cancelled dial can still return a carrier. Close it before
                // establishment, which could otherwise wait forever for hello.
                if isDialStale(generation) {
                    await dialed.transport.close()
                    await dialed.engine.disconnect(reason: .cancelled)
                    throw FedFailure.cancelled
                }
                establishingSession = dialed
                if let recovery = automaticRecovery {
                    recovery.replacement = dialed.engine
                    recovery.report = nil
                }
                defer {
                    if establishingSession?.engine === dialed.engine { establishingSession = nil }
                }
                let establishment: FedSessionEngine.EstablishmentFacts
                do {
                    let completed: (@Sendable (FedSessionEngine.ReconciliationReport) async -> Void)?
                    if automaticRecovery != nil || lostRecoverySource != nil {
                        completed = { [weak self, weak engine = dialed.engine] report in
                            guard let engine else { return }
                            await self?.reconciliationCompleted(on: engine, report: report)
                        }
                    } else {
                        completed = nil
                    }
                    let clock = self.clock
                    let started = clock.nowNanoseconds()
                    let deadline = Self.deadline(from: started, adding: dialPolicy.nanoseconds(for: .fedNegotiation))
                    establishment = try await FedStageDeadlineRunner(clock: clock).runCancellable(
                        stage: .fedNegotiation, deadline: deadline
                    ) {
                        guard clock.nowNanoseconds() < deadline else { throw FedDeadlineError.timedOut(.fedNegotiation) }
                        let facts = try await dialed.engine.establish(
                            transportReadyAtMs: started / 1_000_000, reconciliationCompleted: completed
                        )
                        guard clock.nowNanoseconds() < deadline else { throw FedDeadlineError.timedOut(.fedNegotiation) }
                        return facts
                    }
                } catch {
                    await dialed.transport.close()
                    await dialed.engine.disconnect()
                    if isDialStale(generation) { throw FedFailure.cancelled }
                    throw error
                }
                // Re-validate after the establish await: a concurrent disconnect or
                // a newer dial generation must not be resurrected into a ready
                // session. Tear the just-established session down and abort.
                if isDialStale(generation) {
                    await dialed.transport.close()
                    await dialed.engine.disconnect(reason: .cancelled)
                    throw FedFailure.cancelled
                }
                let features = await dialed.engine.negotiatedFeatures
                let advertisedFeatures = await dialed.engine.peerAdvertisedFeatures
                let machineID = await dialed.engine.peerMachineID
                let quantumSafe = await dialed.engine.hasQuantumSafeLink
                let sessionID = await dialed.engine.sessionID
                await dialed.engine.setCatalogApplied { [weak self, weak engine = dialed.engine] in
                    guard let engine else { return }
                    await self?.catalogApplied(on: engine)
                }
                // A second explicit connect can replace a ready session. Retire
                // its carrier before publishing the replacement or starting loops.
                if activeSession != nil {
                    await tearDownSession(reason: .disconnected, preservingEstablishing: dialed.engine)
                }
                if isDialStale(generation) {
                    await dialed.transport.close()
                    await dialed.engine.disconnect(reason: .cancelled)
                    throw FedFailure.cancelled
                }
                if establishingSession?.engine === dialed.engine { establishingSession = nil }
                activeSession = dialed
                handlingRecoverableLoss = false
                pendingReconnect = nil
                negotiatedFeatures = features
                peerAdvertisedFeatures = advertisedFeatures
                peerMachineID = machineID
                hasQuantumSafeLink = quantumSafe
                startReceiveLoop(session: dialed)
                startTimerLoop(session: dialed)
                planner.resetBackoff()
                lastEstablishmentTimings = FedSessionEstablishmentTimings(
                    transportReadyAtMs: establishment.transportReadyAtMs,
                    peerHelloReceivedAtMs: establishment.peerHelloReceivedAtMs,
                    appAttest: establishment.appAttest,
                    appAttestReturnedAtMs: establishment.appAttestReturnedAtMs,
                    localCatalogSentAtMs: establishment.localCatalogSentAtMs,
                    peerCatalogAppliedAtMs: establishment.peerCatalogAppliedAtMs,
                    readyPublishedAtMs: clock.nowNanoseconds() / 1_000_000,
                    localCatalogBytes: establishment.localCatalogBytes,
                    peerCatalogBytes: establishment.peerCatalogBytes
                )
                if connectTimeHandler != nil, let dialStartedAtNs {
                    connectTime = (dialStartedAtNs, clock.nowNanoseconds(), candidate.candidateClass,
                                   failures.count + lazyRelayFailures.count)
                }
                publish(.ready(sessionID: sessionID))
                automaticRecovery?.finishReadyWaiters()
                publishCatalogUpdate()
                activatePendingProfileIfNeeded()
                if let recovery = automaticRecovery, recovery.replacement === dialed.engine,
                   clock.nowNanoseconds() < recovery.deadline, let report = recovery.report {
                    finishMutationRecovery(with: report)
                }
                if automaticRecovery == nil { lostRecoverySource = nil }
                return
            } catch is CancellationError {
                throw FedFailure.cancelled
            } catch let error as FedStateStoreClosed {
                await handleSessionLoss(error)
                throw error
            } catch {
                if FedPushServiceRefusal.isAccountDeleted(error) {
                    throw finishAttempt(with: .accountDeleted, attemptID: attemptID)
                }
                if let failure = error as? FedFailure {
                    if failure == .cancelled {
                        // The invalidating event owns the published state. Do not
                        // overwrite it or schedule a reconnect from this attempt.
                        throw failure
                    }
                    if failure.isTerminalProfileFailure {
                        throw finishAttempt(with: failure, attemptID: attemptID)
                    }
                }
                let reason = fedCandidateFailure(
                    candidateID: candidate.candidateID,
                    stage: .carrierConnect,
                    error: error
                )
                // An unmapped FedFailure still gets the legacy aggregate reason,
                // but it must not authorize opening a new relay grant.
                if reason == nil { relayProvider = nil }
                let recordedReason = reason ?? .transport(.otherTransport)
                let recorded = CandidateFailure(
                    candidateID: candidate.candidateID,
                    stage: failureStage(recordedReason),
                    reason: recordedReason
                )
                recordFailure(recorded, for: candidate)
            }
        }

        let orderedFailures = dialOrder.compactMap { failures[$0] } + lazyRelayFailures
        let aggregate: FedFailure = orderedFailures.isEmpty ? .disconnected : .allCandidatesFailed(orderedFailures)
        throw finishAttempt(with: aggregate, attemptID: attemptID, scheduleReconnect: !orderedFailures.isEmpty)
    }

    private func startCarrier(_ candidate: FedPeerCandidate, attemptID: String, generation: UInt64) throws {
        guard !isDialStale(generation) else { throw FedFailure.cancelled }
        publish(.dialing(attemptID: attemptID, candidateID: candidate.candidateID, stage: .carrierConnect))
        carrierOperationsStarted &+= 1
        if dialStartedAtNs == nil { dialStartedAtNs = clock.nowNanoseconds() }
    }

    // MARK: - Receive / calls

    private func startTimerLoop(session: FedDialedSession) {
        let signal = FedSessionTimerSignal()
        timerSignal = signal
        let clock = self.clock
        timerTask = Task { [weak self] in
            do {
                try Task.checkCancellation()
                await session.engine.setTimerDeadlineChanged { [weak self] in
                    Task { await self?.restartTimerLoopIfCurrent(session: session) }
                }
                while !Task.isCancelled {
                    let revision = await signal.currentRevision()
                    guard let deadline = await session.engine.nextTimerDeadline() else { break }
                    try await signal.wait(until: deadline, revision: revision, clock: clock)
                    try Task.checkCancellation()
                    guard await self?.isCurrentSession(session) == true else { break }
                    _ = try await session.engine.pollTimers()
                }
            } catch {
                let cause = await session.engine.timerFailureCause
                await self?.handleSessionLoss(error, context: cause ?? "session timer", session: session)
            }
            await self?.sessionLoopEnded(session)
            await signal.stop()
            guard await self?.isSayingGoodbye(on: session) != true else { return }
            // Retirement normally closes first. Keep this defense-in-depth
            // cleanup for a task whose client or session ownership disappears.
            await session.transport.close()
            await session.engine.disconnect()
        }
    }

    private func restartTimerLoopIfCurrent(session: FedDialedSession) async {
        guard isCurrentSession(session) else { return }
        await timerSignal?.wake()
    }

    func startReceiveLoop(session: FedDialedSession) {
        guard isCurrentSession(session), receiveSessionEngine !== session.engine else { return }
        receiveSessionEngine = session.engine
        receiveTask = Task { [weak self] in
            do {
                while !Task.isCancelled, await self?.isCurrentSession(session) == true {
                    let chunk = try await session.transport.receive()
                    try Task.checkCancellation()
                    guard let self, await self.isCurrentSession(session) else { break }
                    // Stamped as soon as the bytes arrive, before decoding, so a
                    // slow call's time splits into the network's share and ours.
                    let receivedAtNs = await self.clock.nowNanoseconds()
                    let frames = try await session.engine.processInboundBytes(chunk)
                    try await self.handleInboundFrames(frames, session: session, receivedAtNs: receivedAtNs)
                }
            } catch {
                let cause = await session.engine.timerFailureCause
                await self?.handleSessionLoss(error, context: cause ?? "receive", session: session)
            }
            await self?.sessionLoopEnded(session)
            guard await self?.isSayingGoodbye(on: session) != true else { return }
            // Retirement normally closes first. Keep this defense-in-depth
            // cleanup for a task whose client or session ownership disappears.
            await session.transport.close()
            await session.engine.disconnect()
        }
    }

    private func sessionLoopEnded(_ session: FedDialedSession) async {
        guard isCurrentSession(session) else { return }
        await handleSessionLoss(FedFailure.disconnected, context: "session loop ended", session: session)
    }

    /// Test seam: run only one loop so its cleanup cannot be supplied by the
    /// other loop. The caller joins the returned task before checking closure.
    func startIsolatedSessionLoopForTesting(session: FedDialedSession, receive: Bool) -> Task<Void, Never> {
        precondition(activeSession == nil && receiveTask == nil && timerTask == nil)
        activeSession = session
        if receive {
            startReceiveLoop(session: session)
            return receiveTask!
        }
        startTimerLoop(session: session)
        return timerTask!
    }

    /// Test seam: clear the active session without closing it, so the test can
    /// verify that the loop's final cleanup closes the transport.
    func abandonSessionForTesting() {
        activeSession = nil
    }

    /// Handle decoded frames. Internal so tests can exercise the handler's
    /// defensive fallback without changing which frames the wire codec accepts.
    func handleInboundFrames(
        _ frames: [FedFrame],
        session: FedDialedSession,
        receivedAtNs: UInt64
    ) async throws {
        for frame in frames {
            guard isCurrentSession(session) else { return }
            if FedSubscriptionCodec.frameTypes.contains(frame.typeName ?? "") {
                try receiveSubscription(frame)
                continue
            }
            guard frame.knownType == .callFrame else { continue }
            guard let effectValue = frame.header["effect"],
                  let effect = FedEffectID.fromJSON(effectValue)
            else {
                continue
            }
            // A NON-TERMINAL frame must not settle the call. `resolvePendingCall`
            // REMOVES the pending entry before it runs its closure, so resolving here
            // on a `stream_data` would mark a live call complete and leave every
            // later frame of that stream with nothing to find.
            //
            // This is phase 1 of a two-phase wire operation: every deployed client
            // must TOLERATE non-terminal frames before anything emits one. Until
            // phase 2 there is no subscription surface to deliver the body to, so
            // the frame is counted rather than silently discarded — a receiver that
            // cannot tell "nothing arrived" from "something was dropped" is the
            // dead-stream-that-looks-alive failure this whole lane exists to avoid.
            guard frame.isTerminalKind else {
                nonTerminalFramesWithoutConsumer &+= 1
                continue
            }
            // The wire spells the terminal kind `k`; read it through the shared
            // accessor so this path cannot drift from the effect_status path again.
            // A missing kind is a malformed frame rather than a success: defaulting
            // it to a value that classifies as non-terminal is what previously left
            // every mutation permanently unsettled.
            let kind = frame.terminalKind ?? "error"
            let code = frame.terminalCode
            let bodyOmitted = frame.body.isEmpty
            let message = frame.terminalMessage
            let hostRefusal = frame.terminalHostRefusal
            let detail = frame.terminalDetail
            await resolvePendingCall(effect: effect) { pending in
                let handlingStartedAtNs = self.clock.nowNanoseconds()
                defer {
                    self.recordTimings(
                        pending,
                        receivedAtNs: receivedAtNs,
                        handlingStartedAtNs: handlingStartedAtNs,
                        handledAtNs: self.clock.nowNanoseconds(),
                        reply: FedReplyFacts(
                            kind: kind,
                            errorCode: kind == "error" ? code : nil,
                            bodyOmitted: bodyOmitted,
                            bodyBytes: frame.body.count
                        )
                    )
                }
                do {
                    let body = try await session.engine.resolveInboundTerminal(
                        effect: effect,
                        kind: kind,
                        body: frame.body,
                        bodyOmitted: bodyOmitted,
                        errorCode: code,
                        errorMessage: message,
                        hostRefusal: hostRefusal,
                        errorDetail: detail,
                        isMutation: pending.isMutation,
                        permit: pending.permit
                    )
                    return .success(body)
                } catch let unsettled as FedUnsettledMutationTerminal {
                    if pending.prepared.writeRecord.reachedTransport, !(unsettled.underlying is FedStateStoreClosed) {
                        return .failure(MutationNeedsRecovery())
                    }
                    return .failure(unsettled.underlying)
                } catch {
                    return .failure(error)
                }
            }
        }
    }

    /// Reports how long each connection takes, from opening its first carrier to
    /// the first answered call, once per connection. Off until a handler is set;
    /// nil switches it off again. To see what the quantum-safe exchange costs,
    /// compare connections with `FedHelloPolicy.quantumSafeLink` on and off.
    /// The handler runs on this client and must return quickly.
    public func setConnectTimeHandler(_ handler: (@Sendable (FedConnectTime) -> Void)?) {
        connectTimeHandler = handler
        if handler == nil { connectTime = nil }
    }

    private func reportConnectTime(firstAnswerAtNs: UInt64) {
        guard let time = connectTime, let handler = connectTimeHandler else { return }
        connectTime = nil
        func elapsed(_ end: UInt64) -> Duration {
            .nanoseconds(Int64(clamping: end >= time.startedAtNs ? end - time.startedAtNs : 0))
        }
        handler(FedConnectTime(
            hasQuantumSafeLink: hasQuantumSafeLink, candidateClass: time.candidateClass,
            failedCandidates: time.failedCandidates, dialToReady: elapsed(time.readyAtNs),
            dialToFirstAnswer: elapsed(firstAnswerAtNs)
        ))
    }

    private func recordTimings(
        _ pending: PendingCall,
        receivedAtNs: UInt64,
        handlingStartedAtNs: UInt64,
        handledAtNs: UInt64,
        reply: FedReplyFacts
    ) {
        func ms(_ from: UInt64, _ to: UInt64) -> UInt64 { to >= from ? (to - from) / 1_000_000 : 0 }
        reportConnectTime(firstAnswerAtNs: receivedAtNs)
        let timings = FedCallTimings(
            method: pending.method,
            isMutation: pending.isMutation,
            admitMs: ms(pending.startedAtNs, pending.admittedAtNs),
            roundTripMs: ms(pending.dispatchStartedAtNs, receivedAtNs),
            queuedMs: ms(receivedAtNs, handlingStartedAtNs),
            terminalMs: ms(handlingStartedAtNs, handledAtNs),
            totalMs: ms(pending.startedAtNs, handledAtNs),
            reply: reply
        )
        if pending.isMutation {
            lastMutationTimings = timings
        } else {
            lastPureCallTimings = timings
        }
    }

    func setSessionLossLogger(_ logger: @escaping @Sendable (String) -> Void) {
        sessionLossLogger = logger
    }

    private func handleSessionLoss(_ error: Error, context: String = "receive", session: FedDialedSession? = nil) async {
        var error = error
        // The engine closes the transport on the computer's goodbye, so the loops of the session only see a closed transport.
        if let reason = await session?.engine.accessTakenAway { error = reason }
        if let session, !isCurrentSession(session) {
            guard !isSayingGoodbye(on: session) else { return }
            await session.transport.close()
            await session.engine.disconnect()
            return
        }
        let lostSession = session ?? activeSession
        // Error descriptions can contain peer addresses or payloads. Keep the
        // original error's type and case, not its associated values, in the log.
        var kind = Mirror(reflecting: error).children.first?.label
        if let failure = error as? FedFailure {
            switch failure {
            case .disconnected: kind = "disconnected"
            case .suspended: kind = "suspended"
            case .cancelled: kind = "cancelled"
            default: break
            }
        }
        var rawCause = String(reflecting: type(of: error)) + (kind.map { "." + $0 } ?? "")
        if let noise = error as? FedNoiseError {
            // Explicit names stay payload-free even if an error later gains data.
            let name: String
            switch noise {
            case .invalidKeyLength: name = "invalidKeyLength"
            case .invalidMessage: name = "invalidMessage"
            case .handshakeState: name = "handshakeState"
            case .authenticationFailed: name = "authenticationFailed"
            case .pinnedResponderKeyMismatch: name = "pinnedResponderKeyMismatch"
            case .invalidHandshakePayload: name = "invalidHandshakePayload"
            case .hardBackstop: name = "hardBackstop"
            case .rekeyRequired: name = "rekeyRequired"
            case .transportClosed: name = "transportClosed"
            }
            rawCause = "FedNoiseError." + name
        }
        if let body = error as? FedFramedBodyError {
            let name: String
            switch body {
            case .shortBody: name = "shortBody"
            case .emptyHead: name = "emptyHead"
            case .headTooLarge: name = "headTooLarge"
            case .headLongerThanBody: name = "headLongerThanBody"
            case .invalidJSON: name = "invalidJSON"
            case .headNotObject: name = "headNotObject"
            }
            rawCause = "FedFramedBodyError." + name
        }
        if let ladder = error as? FedDialLadderError {
            switch ladder {
            case .allRungsFailed: rawCause = "FedDialLadderError.allRungsFailed"
            case .noRungs: rawCause = "FedDialLadderError.noRungs"
            }
        }
        if let urlError = error as? URLError { rawCause = "URLError(code: \(urlError.code.rawValue))" }
        // Detach before awaiting closure: late errors from this session must not
        // tear down a replacement that becomes ready during the await.
        dialGeneration &+= 1
        cancelBackgroundWork()
        let generation = dialGeneration
        var failure: FedFailure = FedPushServiceRefusal.isAccountDeleted(error) ? .accountDeleted : (error as? FedFailure) ?? .disconnected
        // The app's own cancelling doesn't come through here. This is a write or
        // a read that the ending session itself cancelled, seen before the reason
        // why it ended. For whoever waits, the connection was lost.
        if failure == .cancelled { failure = .disconnected }
        let canRecover = !explicitlyDisconnected && failure != .suspended && failure != .accountDeleted && !(error is FedStateStoreClosed)
        if failure == .accountDeleted { finishMutationRecovery() }
        if let recovery = automaticRecovery, let lost = lostSession?.engine, recovery.replacement === lost {
            // A lost replacement cannot finish its queries. Let the next dial
            // reconcile the remaining effects under the original deadline.
            recovery.replacement = nil
            recovery.report = nil
        }
        lostRecoverySource = canRecover ? lostSession?.engine : nil
        handlingRecoverableLoss = lostRecoverySource != nil
        await tearDownSession(reason: failure, pendingError: error is FedStateStoreClosed ? error : nil, recoverMutations: canRecover)
        if let transport = lostSession?.transport as? FedNoiseSessionByteTransport {
            rawCause += " " + (await transport.nonceSummary)
        }
        sessionLossLogger("\(context): \(rawCause)")
        guard generation == dialGeneration, activeSession == nil else { return }
        handlingRecoverableLoss = false
        if error is FedStateStoreClosed {
            // Store closure is a local lifetime boundary, not a retryable network
            // loss. Preserve the typed error for calls already awaiting replies.
            await disconnect()
            return
        }
        if explicitlyDisconnected {
            publish(.idle)
            return
        }
        if case .suspended = failure {
            publish(.dormant)
            return
        }
        publish(.disconnected(reason: failure))
        scheduleReconnectIfNeeded(after: failure)
        if let recovery = automaticRecovery { startRecoveryDialIfNeeded(recovery) }
    }

    private func completePendingCalls(with failure: FedFailure) async {
        await resolvePendingCall { _ in .failure(failure) }
    }

    /// Takes selected pending calls out of the actor-isolated map before running
    /// resolution work, so no competing path can resume a continuation twice.
    private func resolvePendingCall(
        effect: FedEffectID? = nil,
        producing result: (PendingCall) async -> Result<Data, Error>
    ) async {
        let pending: [PendingCall]
        if let effect {
            guard let call = pendingCalls[effect.seq] else { return }
            guard call.effect == effect else {
                Logger(subsystem: "io.cortexkit.subcfed", category: "session")
                    .debug("Ignoring mismatched call effect \(effect.persistentString, privacy: .public); pending effect is \(call.effect.persistentString, privacy: .public)")
                return
            }
            pendingCalls.removeValue(forKey: effect.seq)
            pending = [call]
        } else {
            pending = Array(pendingCalls.values)
            pendingCalls.removeAll()
        }
        for call in pending {
            call.deadlineTask.cancel()
            let result = await result(call)
            complete(call, with: result)
        }
    }

    private func complete(_ call: PendingCall, with result: Result<Data, Error>) {
        guard case .failure(is MutationNeedsRecovery) = result else {
            call.continuation?.resume(with: result)
            return
        }
        // The effect needs an outcome even if nobody waits for it, because its
        // open row refuses every later mutation.
        let recovery = registerMutationRecovery(of: [call.effect], from: call.engine, lifetime: call.recoveryLifetime)
        guard let continuation = call.continuation else { return }
        if call.cancellation.isCancelled {
            continuation.resume(throwing: CancellationError())
        } else if let recovery {
            continuation.resume(throwing: recovery.addWaiter())
        } else {
            continuation.resume(throwing: FedFailure.indeterminateMutation)
        }
    }

    /// Resumes a registered call after dispatch failure. dispatchPreparedCall has
    /// already released a pure permit or retained a mutation for recovery.
    private func abortInstalledCall(effect: FedEffectID, error: Error) async {
        await resolvePendingCall(effect: effect) { pending in
            .failure(Self.sessionLossResult(for: pending, error: error))
        }
    }

    private static func sessionLossResult(for call: PendingCall, error: Error) -> Error {
        guard call.isMutation, call.prepared.writeRecord.reachedTransport,
              error as? FedFailure == .indeterminateMutation else { return error }
        return MutationNeedsRecovery()
    }

    // MARK: - State helpers

    private func finishPreCarrier(with failure: FedFailure) -> FedFailure {
        lastAttemptID = nil
        pendingReconnect = nil
        publish(.disconnected(reason: failure))
        activatePendingProfileIfNeeded()
        return failure
    }

    private func candidateAcquisitionFailure(_ error: Error?) -> CandidateFailure {
        let reason: CandidateFailureReason = error is FedDeadlineError
            ? .timedOut(.carrierConnect) : .transport(.otherTransport)
        return CandidateFailure(candidateID: "candidate-provider", stage: .carrierConnect, reason: reason)
    }

    private func finishCandidateAcquisition(with error: Error? = nil) -> FedFailure {
        if let error, FedPushServiceRefusal.isAccountDeleted(error) {
            finishMutationRecovery()
            return finishPreCarrier(with: .accountDeleted)
        }
        let failure = FedFailure.allCandidatesFailed([candidateAcquisitionFailure(error)])
        lastAttemptID = nil
        activatePendingProfileIfNeeded()
        scheduleReconnectIfNeeded(after: failure, retryCandidateLookup: true)
        return failure
    }

    private func finishAttempt(
        with failure: FedFailure,
        attemptID: String,
        scheduleReconnect: Bool = false
    ) -> FedFailure {
        if failure == .accountDeleted { finishMutationRecovery() }
        pendingReconnect = nil
        publish(.disconnected(reason: failure))
        activatePendingProfileIfNeeded()
        if scheduleReconnect && !explicitlyDisconnected {
            scheduleReconnectIfNeeded(after: failure)
        }
        return failure
    }

    private func scheduleReconnectIfNeeded(after failure: FedFailure, retryCandidateLookup: Bool = false) {
        guard !explicitlyDisconnected else { return }
        if case .dormant = connectionState, !retryCandidateLookup { return }
        let retryable: Bool
        switch failure {
        case .allCandidatesFailed(let failures):
            retryable = failures.contains {
                // A timed-out replacement can still be tried again within the
                // recovery budget. Do not retry terminal authentication failures.
                if case .timedOut = $0.reason, automaticRecovery != nil { return true }
                return $0.reason.permitsAutomaticReconnect
            }
        case .disconnected:
            retryable = true
        default:
            retryable = false
        }
        guard retryable || retryCandidateLookup else { return }

        // Capture the generation this reconnect belongs to. A concurrent
        // disconnect/suspend/profile-change bumps it; the task body re-checks it
        // after every await and bails when stale, so it never publishes
        // .reconnectWaiting over a state a disconnect already owns, nor starts a
        // dial cycle that was superseded. Task cancellation alone is not enough:
        // cancelling a running task with no cancellation checks does not stop it.
        // The generation stays the same when another dial finishes meanwhile, so
        // the body also checks that it is still the pending reconnect.
        let generation = dialGeneration
        let id = UUID()
        reconnectTask?.cancel()
        pendingReconnect = id
        reconnectTask = Task { [weak self] in
            guard let self else { return }
            // Deterministic midpoint jitter for production path; tests inject clocks.
            let delay = await self.nextReconnectDelay()
            if await self.isReconnectStale(id, generation: generation) { return }
            let now = await self.currentClockNanoseconds()
            if await self.isReconnectStale(id, generation: generation) { return }
            let deadline = now &+ delay
            await self.runReconnectBarrier()
            if await self.isReconnectStale(id, generation: generation) { return }
            await self.publishReconnectWaiting(id, deadline: deadline, failure: failure, generation: generation)
            do {
                try await self.clock.sleep(untilNanoseconds: deadline)
                // A disconnect during the sleep must not start a fresh dial cycle.
                // beginDialCycle also guards on the generation, but bailing here
                // avoids spinning up a doomed cycle at all.
                if await self.isReconnectStale(id, generation: generation) { return }
                try await self.runScheduledReconnect(id, generation: generation)
            } catch {
                // The dial handled the failure, including any further backoff.
            }
        }
    }

    private func isReconnectStale(_ id: UUID, generation: UInt64) -> Bool {
        pendingReconnect != id || isDialStale(generation)
    }

    private func runScheduledReconnect(_ id: UUID, generation: UInt64) async throws {
        guard !isReconnectStale(id, generation: generation) else { return }
        pendingReconnect = nil
        try await beginDialCycle()
    }

    private func nextReconnectDelay() -> UInt64 {
        planner.nextReconnectDelay(jitterUnit: 0.5) ?? 1_000_000_000
    }

    private func currentClockNanoseconds() -> UInt64 {
        clock.nowNanoseconds()
    }

    /// Test seam: install (or clear, with nil) the barrier awaited just before the
    /// reconnect task publishes .reconnectWaiting.
    func setReconnectTestBarrier(_ barrier: (@Sendable () async -> Void)?) {
        reconnectTestBarrier = barrier
    }

    /// Test seam: returns when the latest scheduled reconnect has run or given up.
    func waitForReconnect() async { await reconnectTask?.value }

    private func runReconnectBarrier() async {
        if let barrier = reconnectTestBarrier {
            await barrier()
        }
    }

    private func publishReconnectWaiting(_ id: UUID, deadline: UInt64, failure: FedFailure, generation: UInt64) {
        // Runs on the actor, so this check is race-free: refuse to stomp a state a
        // concurrent disconnect/suspend, a finished dial or a running one owns.
        guard !isReconnectStale(id, generation: generation), activeDialGeneration != dialGeneration else { return }
        publish(.reconnectWaiting(deadlineNanoseconds: deadline, lastFailure: failure))
    }

    private func maybeRedialAfterProfileActivation() async throws {
        if explicitlyDisconnected { return }
        if case .dormant = connectionState { return }
        if case .ready = connectionState { return }
        if case .reconnectWaiting = connectionState {
            try await beginDialCycle()
            return
        }
        if case .disconnected(let reason) = connectionState {
            switch reason {
            case .noEligibleCandidates, .allCandidatesFailed, .notDialOwner,
                 .unsupportedEnrollmentClass:
                try await beginDialCycle()
            default:
                break
            }
        }
    }

    private func activatePendingProfileIfNeeded() {
        if let pending = pendingProfile {
            activeProfile = pending
            pendingProfile = nil
        }
    }

    private func tearDownSession(
        reason: FedFailure,
        pendingError: Error? = nil,
        preservingEstablishing: FedSessionEngine? = nil,
        recoverMutations: Bool = false,
        sayingGoodbye: Bool = false
    ) async {
        let session = activeSession
        if let pairingBatch, pairingBatch.session === session?.engine { pairingBatch.gate.cancel() }
        let establishing = establishingSession?.engine === preservingEstablishing ? nil : establishingSession
        activeSession = nil
        if establishingSession?.engine !== preservingEstablishing { establishingSession = nil }
        let loops = [receiveTask, timerTask].compactMap { $0 }
        receiveTask = nil
        receiveSessionEngine = nil
        timerTask = nil
        let signal = timerSignal
        timerSignal = nil
        // Must start before the first suspension below: once `activeSession` is
        // nil, a loop that notices it would close the transport.
        var ending: Task<Task<Void, Never>?, Never>?
        if sayingGoodbye, let session {
            ending = startGoodbye(on: session, reason: reason, loops: loops, signal: signal)
        } else {
            loops.forEach { $0.cancel() }
        }
        subscriptionWriter?.cancel()
        subscriptionWriter = nil
        subscriptionOutbox.removeAll()
        subscriptionGeneration = UUID()
        nextSubscriptionID = 1
        let lost = FedSubscriptionFailure(reason: .sessionLost, underlying: reason)
        for record in subscriptions.values {
            record.opening?.resume(throwing: lost)
            record.opening = nil
            record.storage.settle(.failure(lost))
        }
        subscriptions.removeAll()
        let pending = Array(pendingCalls.values)
        pendingCalls.removeAll()
        // A mutation is answered only after its engine is disconnected below,
        // because only then can the engine tell for certain whether the
        // request ever reached the transport. A store that closed under the
        // calls keeps its own typed error, as before.
        var lostMutations: [PendingCall] = []
        for call in pending {
            call.deadlineTask.cancel()
            if call.isMutation, pendingError == nil {
                lostMutations.append(call)
            } else {
                call.continuation?.resume(throwing: pendingError ?? reason)
            }
        }
        negotiatedFeatures = []
        peerAdvertisedFeatures = []
        peerMachineID = nil
        hasQuantumSafeLink = false
        connectTime = nil
        if let ending {
            _ = await ending.value
        } else {
            // Closing the carrier first unblocks pending I/O even if engine/store
            // cleanup suspends. Task cancellation alone cannot cancel a socket read.
            await session?.transport.close()
        }
        if let establishing, establishing.engine !== session?.engine {
            await establishing.transport.close()
            await establishing.engine.disconnect(reason: reason)
        }
        if ending == nil {
            await signal?.stop()
            await session?.engine.disconnect(reason: reason)
        }
        // A mutation that may have reached the computer must not be reported
        // as a plain disconnect, which reads as "nothing happened, safe to
        // send again". The engine answers indeterminateMutation for those,
        // and mutationNotSent only for a request that provably never left.
        for call in lostMutations {
            let error = await call.engine.resolveMutationLostWithSession(call.prepared)
            complete(call, with: .failure(recoverMutations ? Self.sessionLossResult(for: call, error: error) : error))
        }
    }

    /// Ends `session` with a goodbye if it can still say one, and otherwise as a
    /// lost session is ended. The returned task ends as soon as the engine can
    /// no longer send a request, so callers get their answers without waiting
    /// for the goodbye; `goodbyes` tracks the transport until it is closed.
    ///
    /// The session's loops keep running until then. Cancelling a pending read
    /// closes a Noise session when the next record arrives, which would cut the
    /// goodbye off. Neither loop handles a frame of a session that is not active.
    private func startGoodbye(
        on session: FedDialedSession,
        reason: FedFailure,
        loops: [Task<Void, Never>],
        signal: FedSessionTimerSignal?
    ) -> Task<Task<Void, Never>?, Never> {
        let id = ObjectIdentifier(session.engine)
        let ending = Task { () -> Task<Void, Never>? in
            if let closing = await session.engine.disconnectSayingGoodbye(reason: reason) { return closing }
            await session.transport.close()
            await session.engine.disconnect(reason: reason)
            return nil
        }
        goodbyes[id] = Task {
            await ending.value?.value
            await session.transport.close()
            loops.forEach { $0.cancel() }
            await signal?.stop()
            goodbyes[id] = nil
        }
        return ending
    }

    private func isSayingGoodbye(on session: FedDialedSession) -> Bool {
        goodbyes[ObjectIdentifier(session.engine)] != nil
    }

    private func waitForGoodbyes() async {
        for goodbye in goodbyes.values { await goodbye.value }
    }

    private func cancelBackgroundWork() {
        reconnectTask?.cancel()
        reconnectTask = nil
        pendingReconnect = nil
        candidateAcquisition?.task.cancel()
        candidateAcquisition = nil
    }

    /// Maps a carrier-reported dial phase onto published connection state,
    /// supplying the attempt identity the carrier does not have.
    ///
    /// Late reports are dropped: a phase from a superseded attempt must not
    /// overwrite the current state, and the dial that reported it may already
    /// have failed or been replaced by a newer attempt before this runs.
    private func publish(_ phase: FedDialPhase, attemptID: String, candidateID: String) {
        guard attemptID == lastAttemptID, activeDialGeneration == dialGeneration, isDialCycleActive else { return }
        switch phase {
        case .authenticating(let kind):
            publish(.authenticating(attemptID: attemptID, candidateID: candidateID, kind: kind))
        case .awaitingPeer(let pipeID, let untilEpochMs):
            publish(.awaitingPeer(
                attemptID: attemptID,
                candidateID: candidateID,
                pipeID: pipeID,
                untilEpochMs: untilEpochMs))
        }
    }

    private func publish(_ state: FedConnectionState) {
        connectionState = state
        for continuation in stateContinuations.values {
            continuation.yield(state)
        }
    }

    private func removeStateContinuation(_ id: UUID) {
        stateContinuations[id] = nil
    }

    private func publishRecovery() {
        let current = recovery
        for continuation in recoveryContinuations.values { continuation.yield(current) }
    }

    private func removeRecoveryContinuation(_ id: UUID) {
        recoveryContinuations[id] = nil
    }

    private func catalogApplied(on engine: FedSessionEngine) {
        guard activeSession?.engine === engine else { return }
        publishCatalogUpdate()
    }

    private func publishCatalogUpdate() {
        catalogGeneration += 1
        let update = FedCatalogUpdate(generation: catalogGeneration)
        for continuation in catalogContinuations.values {
            continuation.yield(update)
        }
    }

    private func removeCatalogContinuation(_ id: UUID) {
        catalogContinuations[id] = nil
    }

    private func suppressionFacts(
        for candidate: FedPeerCandidate,
        snapshot: FedObservedNetworkSnapshot,
        profile: FedPeerProfile
    ) -> FedSuppressionFactDigest {
        switch candidate {
        case .lanDirect(let lan):
            var material = Data(lan.host.utf8)
            material.append(contentsOf: withUnsafeBytes(of: lan.port.bigEndian) { Data($0) })
            material.append(profile.isVerified ? 1 : 0)
            return FedSuppressionFactDigest(
                candidateClass: .lanDirect,
                endpointDigest: FedSuppressionFactDigest.digest(string: "\(lan.host):\(lan.port)"),
                materialDigest: FedSuppressionFactDigest.digest(material),
                networkSnapshotDigest: snapshot.digest
            )
        case .publicDirect(let publicDirect):
            // Whether a public address is reachable depends on the network the
            // device is on (the embedding probes it per path), so the snapshot
            // digest is part of the facts: a failure suppressed on one network
            // is lifted when the device moves to another.
            var material = Data(publicDirect.host.utf8)
            material.append(contentsOf: withUnsafeBytes(of: publicDirect.port.bigEndian) { Data($0) })
            material.append(profile.isVerified ? 1 : 0)
            return FedSuppressionFactDigest(
                candidateClass: .publicDirect,
                endpointDigest: FedSuppressionFactDigest.digest(
                    string: "\(publicDirect.host):\(publicDirect.port)"),
                materialDigest: FedSuppressionFactDigest.digest(material),
                networkSnapshotDigest: snapshot.digest
            )
        case .relay(let relay):
            var material = Data(relay.relayURL.absoluteString.utf8)
            material.append(relay.pipeToken)
            material.append(contentsOf: relay.accountID.utf8)
            material.append(contentsOf: relay.pipeID.utf8)
            material.append(contentsOf: relay.side.rawValue.utf8)
            material.append(relay.accountSigningPublicKey)
            return FedSuppressionFactDigest(
                candidateClass: .relay,
                endpointDigest: FedSuppressionFactDigest.digest(string: relay.relayURL.absoluteString),
                materialDigest: FedSuppressionFactDigest.digest(material),
                networkSnapshotDigest: nil
            )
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
