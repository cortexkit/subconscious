import Foundation

struct FedUnsettledMutationTerminal: Error {
    let underlying: any Error
}

/// Byte-level duplex used by the session engine. Production wires this to a
/// Noise record session; tests inject a scripted peer.
public protocol FedSessionByteTransport: Sendable {
    func send(_ bytes: Data) async throws
    func receive() async throws -> Data
    func close() async
}

/// In-memory duplex for deterministic session tests.
public actor FedLoopbackByteTransport: FedSessionByteTransport {
    private var inbound: [Data] = []
    private var waiters: [CheckedContinuation<Data, Error>] = []
    private var closed = false
    public private(set) var sent: [Data] = []
    /// When true, send throws before recording bytes (simulates failure before
    /// the first network write reaches the wire).
    public var failNextSend = false
    /// When true, send records bytes then throws (simulates failure after the
    /// first network write).
    public var failAfterSend = false
    private var holdNextSend = false
    private var heldSend: CheckedContinuation<Void, Never>?
    private(set) var releasedSendCount = 0

    var isSendHeld: Bool { heldSend != nil }
    func setHoldNextSend() { holdNextSend = true }
    func releaseHeldSend() {
        let pending = heldSend
        heldSend = nil
        pending?.resume()
    }

    public init() {}

    public func enqueueInbound(_ bytes: Data) {
        if let waiter = waiters.first {
            waiters.removeFirst()
            waiter.resume(returning: bytes)
        } else {
            inbound.append(bytes)
        }
    }

    public func setFailNextSend(_ value: Bool) { failNextSend = value }
    public func setFailAfterSend(_ value: Bool) { failAfterSend = value }

    public func send(_ bytes: Data) async throws {
        if closed { throw FedFailure.disconnected }
        if holdNextSend {
            holdNextSend = false
            // Deliberately ignores cancellation and close, like a stuck carrier.
            await withCheckedContinuation { heldSend = $0 }
            releasedSendCount += 1
        }
        if failNextSend {
            failNextSend = false
            throw FedFailure.disconnected
        }
        sent.append(bytes)
        if failAfterSend {
            failAfterSend = false
            throw FedFailure.disconnected
        }
    }

    public func receive() async throws -> Data {
        if closed { throw FedFailure.disconnected }
        if !inbound.isEmpty {
            return inbound.removeFirst()
        }
        return try await withCheckedThrowingContinuation { continuation in
            waiters.append(continuation)
        }
    }

    public func close() async {
        closed = true
        let pending = waiters
        waiters.removeAll()
        for waiter in pending {
            waiter.resume(throwing: FedFailure.disconnected)
        }
    }

    public func sentFrames(
        negotiatedMaximumBodyLength: UInt32 = FedFrameCodec.defaultMaximumBodyLength,
        negotiationComplete: Bool = true,
        features: Set<String> = ["mgmt-v1", "effects-v1"]
    ) throws -> [FedFrame] {
        var decoder = FedFrameStreamDecoder(
            negotiatedMaximumBodyLength: negotiatedMaximumBodyLength,
            negotiationComplete: negotiationComplete,
            negotiatedFeatures: features
        )
        var frames: [FedFrame] = []
        for chunk in sent {
            frames.append(contentsOf: try decoder.append(chunk))
        }
        return frames
    }

    public func clearSent() {
        sent.removeAll()
    }
}

/// Header fields of an outbound `call`. `mutating` is nil when effects-v1 is
/// not negotiated, and `confirmedEffects` is non-empty only toward an
/// effects-v2 peer; an empty list adds no field.
enum FedCallHeader {
    static func fields(
        effect: FedEffectID,
        module: String,
        surface: String?,
        deadlineMs: UInt64,
        mutating: Bool?,
        confirmedWatermark: FedConfirmedWatermark?,
        confirmedEffects: [FedConfirmedEffectRange]
    ) -> [String: FedJSONValue] {
        var fields: [String: FedJSONValue] = [
            "effect": .object(effect.asJSONObject),
            "module": .string(module),
            "deadline_ms": .integer(deadlineMs),
        ]
        if let surface {
            fields["surface"] = .string(surface)
        }
        if let mutating {
            fields["mutating"] = .boolean(mutating)
        }
        if let confirmedWatermark {
            fields["confirmed_watermark"] = .object(confirmedWatermark.asJSONObject)
        }
        if !confirmedEffects.isEmpty {
            fields["confirmed_effects"] = FedEffectsV2Codec.confirmedEffectsValue(confirmedEffects)
        }
        return fields
    }
}

/// An admitted management call whose request frame is encoded but not yet
/// written to the wire. The caller registers its response continuation under
/// `effect.seq` BEFORE dispatching so a fast response can never be processed
/// before the continuation exists.
public struct FedPreparedManagementCall: Sendable {
    public let effect: FedEffectID
    public let permit: FedAdmissionPermit
    public let isMutation: Bool
    let frame: FedFrame
    let preSendGate: FedManagementPreSendGate?
    /// Shared by every copy of this prepared call, so it remembers a write
    /// made on any session, including one dispatched before a reconnect.
    let writeRecord = FedRequestWriteRecord()

    init(effect: FedEffectID, permit: FedAdmissionPermit, isMutation: Bool, frame: FedFrame,
         preSendCheck: (@Sendable () -> Bool)? = nil, requiredCatalog: FedCatalogStamp? = nil) {
        self.effect = effect
        self.permit = permit
        self.isMutation = isMutation
        self.frame = frame
        // Every mutation has a gate, because cancelling one must be able to
        // stop its write even if the caller asked for no check of its own.
        self.preSendGate = isMutation || preSendCheck != nil || requiredCatalog != nil
            ? FedManagementPreSendGate(check: preSendCheck, requiredCatalog: requiredCatalog) : nil
    }
}

private struct FedPreSendRejection: Error {
    let mayHaveArrived: Bool
    let catalogChange: FedCatalogChanged?
    /// The caller was cancelled. Whoever cancelled the write also settles the
    /// mutation, because the write itself may be stuck behind another frame.
    var isCancellation = false
}

/// Whether a prepared call's request frame ever reached `transport.send`.
/// It is set before the transport is entered, not after it returns, because
/// a send that throws may still have delivered some bytes.
final class FedRequestWriteRecord: @unchecked Sendable {
    private let lock = NSLock()
    private var reached = false

    var reachedTransport: Bool {
        lock.lock()
        defer { lock.unlock() }
        return reached
    }

    func noteReachedTransport() {
        lock.lock()
        reached = true
        lock.unlock()
    }
}

/// Copies of a prepared call share write provenance, even on a replacement
/// session. A throwing transport send may have delivered bytes before failing,
/// so provenance changes before entering the transport, not after it returns.
final class FedManagementPreSendGate: @unchecked Sendable {
    private let lock = NSLock()
    private let check: (@Sendable () -> Bool)?
    private let requiredCatalog: FedCatalogStamp?
    private var attemptedWrite = false
    private var rejection: FedPreSendRejection?

    init(check: (@Sendable () -> Bool)?, requiredCatalog: FedCatalogStamp?) {
        self.check = check
        self.requiredCatalog = requiredCatalog
    }

    func checkAndNoteWriteAttempt(appliedCatalog: @autoclosure () -> FedCatalogStamp) throws {
        lock.lock()
        defer { lock.unlock() }
        // A veto is terminal: redispatch must not resurrect a settled call.
        if let rejection { throw rejection }
        let catalogChange: FedCatalogChanged? = requiredCatalog.flatMap {
            $0 == appliedCatalog() ? nil : FedCatalogChanged(required: $0)
        }
        guard catalogChange == nil, check?() != false else {
            let veto = FedPreSendRejection(mayHaveArrived: attemptedWrite, catalogChange: catalogChange)
            rejection = veto
            throw veto
        }
        attemptedWrite = true
    }

    /// Stops a write that has not been attempted yet. The lock makes this and
    /// the write attempt exclude each other: after `true` the request is never
    /// written, and `false` means that it was already written or refused.
    func cancelBeforeWrite() -> Bool {
        lock.withLock {
            guard !attemptedWrite, rejection == nil else { return false }
            rejection = FedPreSendRejection(mayHaveArrived: false, catalogChange: nil, isCancellation: true)
            return true
        }
    }

    var wasCancelledBeforeWrite: Bool { lock.withLock { rejection?.isCancellation == true } }
}

/// Established-session state machine: hello-first negotiation, empty local
/// catalog, remote catalog filtering, keepalive/staleness, admission hooks,
/// effects-only drain, and full activity cancellation on disconnect/suspend.
public actor FedSessionEngine {
    public struct Dependencies: Sendable {
        public var transport: any FedSessionByteTransport
        public var store: any FedStateStore
        public var clock: any FedMonotonicClock
        /// Bounds a carrier write even when its send ignores task cancellation.
        public var transportWriteTimeout: Duration
        public var localPublicKey: Data
        public var responderStaticPublicKey: Data
        public var helloPolicy: FedHelloPolicy
        public var connectionAttemptID: String
        public var sessionID: String
        /// Peer-scoped admission budget shared across primary/draining/replacement.
        public var sharedAdmission: FedAdmissionController?
        /// Peer-scoped origin effect log shared across sessions for one responder.
        public var sharedEffectLog: FedOriginEffectLog?
        /// Noise IK handshake hash for this session. The session assertion
        /// derives its client-data hash from it. Nil skips the assertion.
        public var handshakeHash: Data?
        /// Optional App Attest provider. Nil sends no session assertion.
        /// Share sessions never reach this engine (`FedShareClient` runs its
        /// own session and takes no provider), so they never send one.
        public var appAttestProvider: (any FedAppAttestProvider)?
        /// How this side answers the computer's quantum-safe offer.
        var link = FedLinkSupport()

        public init(
            transport: any FedSessionByteTransport,
            store: any FedStateStore,
            clock: any FedMonotonicClock,
            localPublicKey: Data,
            responderStaticPublicKey: Data,
            helloPolicy: FedHelloPolicy,
            connectionAttemptID: String,
            sessionID: String = UUID().uuidString.lowercased(),
            sharedAdmission: FedAdmissionController? = nil,
            sharedEffectLog: FedOriginEffectLog? = nil,
            handshakeHash: Data? = nil,
            appAttestProvider: (any FedAppAttestProvider)? = nil,
            transportWriteTimeout: Duration = .seconds(10)
        ) {
            self.transport = transport
            self.store = store
            self.clock = clock
            self.transportWriteTimeout = transportWriteTimeout
            self.localPublicKey = localPublicKey
            self.responderStaticPublicKey = responderStaticPublicKey
            self.helloPolicy = helloPolicy
            self.connectionAttemptID = connectionAttemptID
            self.sessionID = sessionID
            self.sharedAdmission = sharedAdmission
            self.sharedEffectLog = sharedEffectLog
            self.handshakeHash = handshakeHash
            self.appAttestProvider = appAttestProvider
        }
    }

    public enum Phase: String, Sendable, Equatable {
        case negotiating
        case exchangingCatalog
        case ready
        case draining
        case closed
    }

    private let deps: Dependencies
    private var phase: Phase = .negotiating
    private var helloGate = FedHelloGate()
    private var negotiation: FedNegotiatedSession?
    private var catalogTracker = FedCatalogTracker()
    private let catalogSessionID = UUID()
    private var appliedCatalogGeneration: UInt64 = 0
    private var catalogApplied: (@Sendable () async -> Void)?
    private var keepalive: FedKeepaliveController?
    private var streamDecoder = FedFrameStreamDecoder(negotiationComplete: false)
    private var writingFrame = false
    private var writeWaiters: [CheckedContinuation<Void, Error>] = []
    private var frameWriteID: UUID?
    private var frameWriteContinuation: CheckedContinuation<Void, Error>?
    private var frameWriteTasks: [Task<Void, Never>] = []
    var frameWriterWaiterCount: Int { writeWaiters.count }
    private var role: FedSessionRole = .primary
    private var drain: FedRekeyDrainPolicy?
    private var admission: FedAdmissionController?
    private var effectLog: FedOriginEffectLog?
    private let mutationLaneSession = FedOriginEffectLog.LaneSession()
    private var ownsAdmission = false
    private var localCatalogSent = false
    private var remoteCatalogReceived = false
    private var cancelledActivities = false
    private var admittedEffectSequences: Set<UInt64> = []
    private var openPureQuerySequences: Set<UInt64> = []
    /// Set once a `transport.send` has thrown or timed out. It may have written part
    /// of a frame, so anything written after it would be misframed; no
    /// further write is attempted on this session. It also means a request
    /// still waiting to write will never leave the device on this session.
    private var transportWriteFailed = false
    /// What `resolveMutationLostWithSession` decided for each mutation, so the
    /// session teardown and the call's own failed dispatch, which can both
    /// ask, get the same answer and the not-sent outcome is committed once.
    private var lostMutationOutcomes: [UInt64: Task<any Error, Never>] = [:]
    private var receiveTask: Task<Void, Never>?
    /// Closing the transport can wake the reader before the timer task catches
    /// its error, so both paths need the original timeout reason for logging.
    private(set) var timerFailureCause: String?
    /// The most time a goodbye may keep the transport open, counted from the
    /// request to disconnect. iOS gives an app only moments when it leaves the
    /// screen.
    static let goodbyeTimeout: Duration = .milliseconds(500)
    /// Set while a goodbye is being written. Whichever of the write and its
    /// timer ends first takes it, so the transport is closed once.
    private var goodbyeWaiter: CheckedContinuation<Void, Never>?
    private var goodbyeTasks: [Task<Void, Never>] = []
    private var timerDeadlineChanged: (@Sendable () -> Void)?
    private var pollingTimers = false
    /// In-flight origin-side reconciliation for this reconnect, if any. Present
    /// between sending the effect_status queries and collecting every answer.
    private var reconciliation: FedPendingReconciliation?
    /// The open effects this session asked the peer about when it was established.
    private var reconciledEffects: Set<FedEffectID> = []
    /// Local incarnation read when the session was established.
    private var localIncarnation: String?
    /// Next effects-v2 list `query_id` of this session. Starts at 1, only
    /// grows, and never passes `FedEffectsV2Codec.maximumSafeInteger`.
    private var nextListQueryID: UInt64 = 1
    /// List queries on the wire and not yet answered, keyed by `query_id`,
    /// with the ids each asked about.
    private var outstandingListQueries: [UInt64: [FedEffectID]] = [:]
    /// Effects a list reply marked `body_deferred`, asked about again on their own.
    private var deferredStatusQueries: Set<FedEffectID> = []
    /// Delay before re-sending a list the peer answered `busy`.
    private var listBusyBackoff = FedReconnectBackoff()
    private var listBusyRetryTasks: [Task<Void, Never>] = []
    public private(set) var lastFailure: FedFailure?
    /// Why the computer took this phone's access away, if it ended the session for that.
    private(set) var accessTakenAway: FedFailure?
    /// The frames this session has sent. A hello is kept without the answer to
    /// the quantum-safe offer, because that holds a secret of the connection.
    public private(set) var emittedFrames: [FedFrame] = []
    /// Whether the keys of this session also come from the quantum-safe
    /// exchange (ML-KEM-768). False until the hellos are through.
    public private(set) var hasQuantumSafeLink = false
    /// What came behind the computer's hello in the same message. Only a
    /// computer without the quantum-safe exchange may send any.
    private var bytesBehindHello = Data()

    public init(deps: Dependencies) {
        self.deps = deps
    }

    public var currentPhase: Phase { phase }
    public var sessionID: String { deps.sessionID }

    /// The features both hellos agreed on, sorted; empty until the hello
    /// exchange completes. Whether `effects-v2` is in it decides which effect
    /// wire this session uses, and nothing else on the device records that.
    public var negotiatedFeatures: [String] { (negotiation?.features ?? []).sorted() }
    /// The features the peer's hello listed, sorted, before intersecting with
    /// ours; empty until the hello exchange completes. Frame checks never read
    /// it: only `negotiatedFeatures` decides what this session may carry.
    public var peerAdvertisedFeatures: [String] { (negotiation?.peerAdvertisedFeatures ?? []).sorted() }
    public var peerMachineID: String? { negotiation?.peerMachineID }
    public var negotiated: FedNegotiatedSession? { negotiation }
    public var remoteCatalog: FedRemoteCatalog? { catalogTracker.applied }
    public var isCancelled: Bool { cancelledActivities }
    public var sessionRole: FedSessionRole { role }
    public var admissionController: FedAdmissionController? { admission }
    public var originEffectLog: FedOriginEffectLog? { effectLog }

    /// Whether both hellos carried `effects-v2` (on top of `effects-v1`). Every
    /// v2 frame and field is sent only when this is true.
    var effectsV2Enabled: Bool {
        guard let negotiation else { return false }
        return negotiation.effectsEnabled && negotiation.features.contains(FedEffectsV2Codec.feature)
    }

    /// Runs hello exchange and initial catalog exchange until ready or failure.
    public func establish() async throws {
        _ = try await establish(reconciliationCompleted: nil)
    }

    struct EstablishmentFacts: Sendable {
        let transportReadyAtMs: UInt64
        let peerHelloReceivedAtMs: UInt64
        let appAttest: FedAppAttestOutcome
        let appAttestReturnedAtMs: UInt64?
        let localCatalogSentAtMs: UInt64
        let peerCatalogAppliedAtMs: UInt64
        let localCatalogBytes: Int
        let peerCatalogBytes: Int
    }

    typealias ReconciliationReport = [FedEffectID: FedSettledMutationOutcome]
    private var reconciliationCompleted: (@Sendable (ReconciliationReport) async -> Void)?

    func establish(
        transportReadyAtMs: UInt64? = nil,
        reconciliationCompleted: (@Sendable (ReconciliationReport) async -> Void)?
    ) async throws -> EstablishmentFacts {
        try checkEstablishmentActive()
        let transportReadyAtMs = transportReadyAtMs ?? establishmentNowMs()
        self.reconciliationCompleted = reconciliationCompleted
        _ = try await deps.store.open(localPublicKey: deps.localPublicKey)
        let snapshot = try await deps.store.snapshot()
        localIncarnation = snapshot.global.localIncarnation
        let hasUnresolved = try await deps.store
            .unsettledEffects(forResponderPublicKey: deps.responderStaticPublicKey)
            .isEmpty == false
        try checkEstablishmentActive()

        let localHello = FedHelloCodec.buildLocalHello(
            policy: deps.helloPolicy,
            incarnation: snapshot.global.localIncarnation,
            ledgerEpoch: snapshot.global.localLedgerEpoch,
            connectionAttemptID: deps.connectionAttemptID
        )
        // The computer's hello goes first, because it can hold an offer that
        // ours has to answer. It comes right behind the handshake, so waiting
        // for it costs no round trip.
        let (remoteHello, answer, protection) = try await receivePeerHello()
        let peerHelloReceivedAtMs = establishmentNowMs()
        var write: (@Sendable () async throws -> Void)?
        if let answer { write = { try await answer.send(localHello) } }
        try await sendFrame(localHello, negotiationComplete: false, writing: write)
        helloGate.noteLocalHelloSent()
        hasQuantumSafeLink = answer != nil
        deps.link.log("Hello of an ordinary session, \(protection.logText)")

        do {
            try FedFrameCodec.validateHeader(remoteHello.header, type: FedFrameType.hello.rawValue,
                                             negotiationComplete: false, negotiatedFeatures: [])
            try helloGate.acceptRemote(
                frame: remoteHello,
                localPolicy: deps.helloPolicy,
                localIncarnation: snapshot.global.localIncarnation,
                localLedgerEpoch: snapshot.global.localLedgerEpoch,
                connectionAttemptID: deps.connectionAttemptID,
                hasUnresolvedEffects: hasUnresolved
            )
        } catch {
            // Our hello had to go first, so that the computer knows which keys
            // this goodbye is under.
            await sayGoodbyeBeforeReady(FedHelloRefused.byeCode(forContentError: error))
            throw error
        }
        guard let negotiated = helloGate.negotiation else {
            throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
        }
        self.negotiation = negotiated
        streamDecoder.setNegotiation(complete: true, features: negotiated.features)

        try await deps.store.observePeerHello(
            responderStaticPublicKey: deps.responderStaticPublicKey,
            peerIncarnation: negotiated.peerIncarnation,
            peerLedgerEpoch: negotiated.peerLedgerEpoch,
            peerMachineID: negotiated.peerMachineID
        )
        try checkEstablishmentActive()

        if let shared = deps.sharedAdmission {
            admission = shared
            ownsAdmission = false
            await shared.updatePeerMaxInFlight(Int(negotiated.peerMaxInFlight))
            try checkEstablishmentActive()
            await shared.resetForReconnect()
        } else {
            admission = FedAdmissionController(
                responderStaticPublicKey: deps.responderStaticPublicKey,
                configuration: .init(
                    policy: try FedAdmissionPolicySnapshot(
                        defaultDeadlineMs: FedAdmissionPolicySnapshot.defaultDeadlineMs
                    ),
                    peerMaxInFlight: Int(negotiated.peerMaxInFlight)
                ),
                clock: deps.clock
            )
            ownsAdmission = true
        }
        try checkEstablishmentActive()

        if let sharedLog = deps.sharedEffectLog {
            effectLog = sharedLog
            await sharedLog.attachSharedSession()
        } else {
            effectLog = FedOriginEffectLog(
                store: deps.store,
                responderStaticPublicKey: deps.responderStaticPublicKey
            )
        }
        try checkEstablishmentActive()

        phase = .exchangingCatalog
        let appAttest = try await sendSessionAssertionIfConfigured()
        try checkEstablishmentActive()
        let generation = try await deps.store.reserveCatalogGeneration()
        try checkEstablishmentActive()
        let emptyCatalog = FedCatalogCodec.emptySnapshotFrame(generation: generation.value)
        try await sendFrame(emptyCatalog)
        let localCatalogSentAtMs = establishmentNowMs()
        localCatalogSent = true

        let remoteCatalogFrame = try await receiveOneFrame()
        if let ended = remoteCatalogFrame.endOfOpening { throw ended }
        let remoteCatalog = try FedCatalogCodec.parseRemote(
            frame: remoteCatalogFrame,
            peerIncarnation: negotiated.peerIncarnation,
            peerFeatures: negotiated.features
        )
        let catalogChanged = applyCatalog(remoteCatalog)
        let peerCatalogAppliedAtMs = establishmentNowMs()
        if catalogChanged {
            await catalogApplied?()
        }
        remoteCatalogReceived = true

        // Origin-side reconciliation (fed-wire §8.8): on every reconnect that has
        // unsettled rows for this peer, query the peer for each unsettled effect
        // and settle from its authoritative answer BEFORE admitting new mutating
        // calls. This raises the mutating-admission barrier (pure calls are not
        // gated) and puts the effect_status queries on the wire; answers are
        // collected through the inbound frame path and finalize settlement.
        try await startReconciliation()
        try checkEstablishmentActive()

        let now = deps.clock.nowNanoseconds()
        keepalive = FedKeepaliveController(
            localIntervalMs: negotiated.localKeepaliveIntervalMs,
            peerIntervalMs: negotiated.peerKeepaliveIntervalMs,
            effectsEnabled: negotiated.effectsEnabled,
            nowNanoseconds: now
        )
        phase = .ready
        // Frame bodies retain their encoded size, even if the transport split
        // the bytes across reads or the catalog parser filtered out entries.
        return EstablishmentFacts(
            transportReadyAtMs: transportReadyAtMs,
            peerHelloReceivedAtMs: peerHelloReceivedAtMs,
            appAttest: appAttest.outcome,
            appAttestReturnedAtMs: appAttest.returnedAtMs,
            localCatalogSentAtMs: localCatalogSentAtMs,
            peerCatalogAppliedAtMs: peerCatalogAppliedAtMs,
            localCatalogBytes: emptyCatalog.body.count,
            peerCatalogBytes: remoteCatalogFrame.body.count
        )
    }

    /// Reads the computer's hello and works out our answer to its offer. If the
    /// hello can't be read or its offer is broken, the computer gets a `bye` in
    /// the place of our hello, still under the handshake's keys.
    private func receivePeerHello() async throws
        -> (hello: FedFrame, answer: FedLinkAnswer?, protection: FedLinkProtection) {
        do {
            let first = try await receivePeerFirstFrame()
            guard first.frame.knownType == .hello else {
                // The computer has ended the session, so it gets nothing more.
                // This throws the reason that its goodbye gives.
                try helloGate.acceptRemote(
                    frame: first.frame, localPolicy: deps.helloPolicy, localIncarnation: "",
                    localLedgerEpoch: "", connectionAttemptID: nil, hasUnresolvedEffects: false
                )
                throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
            }
            let (answer, protection) = try await deps.link.answer(
                to: first, enabled: deps.helloPolicy.quantumSafeLink, on: deps.transport
            )
            try checkEstablishmentActive()
            bytesBehindHello = first.bytesBehind
            return (first.frame, answer, protection)
        } catch let refused as FedHelloRefused {
            deps.link.log("Refused the computer's hello of an ordinary session: \(refused.byeCode)")
            await sayGoodbyeBeforeReady(refused.byeCode)
            await disconnect(reason: refused.underlying as? FedFailure ?? .framingViolation)
            throw refused.underlying
        }
    }

    private func receivePeerFirstFrame() async throws -> FedPeerFirstFrame {
        var reader = FedPeerHelloReader()
        while true {
            try checkEstablishmentActive()
            var bytes = try await deps.transport.receive()
            try checkEstablishmentActive()
            if let first = try reader.append(&bytes) { return first }
        }
    }

    /// Best effort: the session ends for a reason that the caller reports, and
    /// a goodbye that can't be written changes nothing about it.
    private func sayGoodbyeBeforeReady(_ code: String) async {
        let bye = FedFrame(type: FedFrameType.bye.rawValue, fields: ["code": .string(code)])
        try? await sendFrame(bye, negotiationComplete: false)
    }

    private func establishmentNowMs() -> UInt64 { deps.clock.nowNanoseconds() / 1_000_000 }

    // The deadline can retire this engine while a transport or provider operation
    // is suspended. Do not advance establishment when that operation returns late.
    private func checkEstablishmentActive() throws {
        if cancelledActivities { throw FedFailure.cancelled }
        try Task.checkCancellation()
    }

    private var catalogStamp: FedCatalogStamp {
        FedCatalogStamp(session: catalogSessionID, generation: appliedCatalogGeneration)
    }

    private func applyCatalog(_ catalog: FedRemoteCatalog) -> Bool {
        guard catalogTracker.apply(catalog) else { return false }
        appliedCatalogGeneration += 1
        return true
    }

    func appliedCatalog() throws -> FedAppliedCatalog {
        guard phase == .ready || phase == .draining, let catalog = catalogTracker.applied else {
            throw FedFailure.disconnected
        }
        return FedAppliedCatalog(stamp: catalogStamp, catalog: catalog)
    }

    private func checkRequiredCatalog(_ required: FedCatalogStamp?) throws {
        if let required, required != catalogStamp { throw FedCatalogChanged(required: required) }
    }

    /// Looks up a management operation in the filtered remote catalog.
    public func lookupOperation(moduleID: String, method: String) throws -> FedCatalogOperation {
        guard phase == .ready || phase == .draining else {
            throw FedFailure.disconnected
        }
        guard let operation = catalogTracker.applied?.lookup(moduleID: moduleID, operation: method) else {
            throw FedFailure.catalogTargetUnavailable
        }
        return operation
    }

    // The retiring session's catalog still identifies mutations while no
    // replacement session is ready. Admission revalidates on the new catalog.
    func wasMutation(moduleID: String, method: String) -> Bool {
        guard let kind = catalogTracker.applied?.lookup(moduleID: moduleID, operation: method)?.kind else { return false }
        return FedOriginEffectLog.classify(operationKind: kind, peerFeatures: negotiation?.features ?? []).isMutation
    }

    /// Admits a management call under the peer-scoped budget and dispatches it.
    /// Mutations claim the ordered lane and commit intent before the first network
    /// write. This is the combined prepare-then-dispatch path; callers that must
    /// register a response continuation before the first write use
    /// prepareManagementCall and dispatchPreparedCall directly.
    public func admitManagementCall(
        moduleID: String,
        method: String,
        params: FedJSONObject,
        policy: FedAdmissionPolicySnapshot,
        preSendCheck: (@Sendable () -> Bool)? = nil
    ) async throws -> (effect: FedEffectID, permit: FedAdmissionPermit, isMutation: Bool) {
        let prepared = try await prepareManagementCall(
            moduleID: moduleID,
            method: method,
            params: params,
            policy: policy,
            preSendCheck: preSendCheck
        )
        try await dispatchPreparedCall(prepared)
        return (prepared.effect, prepared.permit, prepared.isMutation)
    }

    /// Admits a management call (acquire permit, mint effect, encode the request
    /// frame) WITHOUT writing it to the wire. The caller must register its response
    /// continuation under the returned effect.seq and then call
    /// dispatchPreparedCall so a fast response can never be processed before the
    /// continuation exists. On any failure here the permit is released (or retained
    /// for an indeterminate mutation) and nothing is sent.
    ///
    /// With `retainingOutcome`, a mutation's intent commit also asks the store
    /// to keep its outcome (`FedRetainedOutcome`), and a failure after that
    /// commit is thrown as `FedPreparedEffectFailure` so the caller learns the
    /// effect id the mutation was given. Without it, errors are thrown as is.
    /// `preSendCheck` is kept for dispatch, not called during preparation. It
    /// must be synchronous and nonblocking; it runs after the frame-writer wait.
    public func prepareManagementCall(
        moduleID: String,
        method: String,
        params: FedJSONObject,
        policy: FedAdmissionPolicySnapshot,
        payload: Data? = nil,
        retainingOutcome: Bool = false,
        preSendCheck: (@Sendable () -> Bool)? = nil
    ) async throws -> FedPreparedManagementCall {
        do {
            return try await prepareManagementCall(moduleID: moduleID, method: method, params: params, policy: policy,
                                                   payload: payload, retainingOutcome: retainingOutcome,
                                                   preSendCheck: preSendCheck, requiringMutation: false)
        } catch is FedOriginEffectLog.MutationFence {
            throw FedOriginEffectLog.mutationFenceFailure
        }
    }

    /// Like the public form, but a mutation refused by the durable fence
    /// throws `FedOriginEffectLog.MutationFence`, which names the open effects.
    func prepareManagementCall(
        moduleID: String,
        method: String,
        params: FedJSONObject,
        policy: FedAdmissionPolicySnapshot,
        payload: Data?,
        retainingOutcome: Bool,
        preSendCheck: (@Sendable () -> Bool)?,
        requiringMutation: Bool,
        requireCatalog: FedCatalogStamp? = nil
    ) async throws -> FedPreparedManagementCall {
        guard phase == .ready, role == .primary else {
            throw FedFailure.disconnected
        }
        guard let negotiation, let admission, let effectLog else {
            throw FedFailure.disconnected
        }

        try checkRequiredCatalog(requireCatalog)
        let operation = try lookupOperation(moduleID: moduleID, method: method)
        if let payload {
            guard negotiation.features.contains(FedFramedBodyCodec.feature) else {
                throw FedFramedCallError.featureNotNegotiated
            }
            guard let declaration = operation.payload else {
                throw FedFramedCallError.payloadNotAccepted
            }
            guard payload.count <= declaration.maxBytes else {
                throw FedFramedCallError.payloadTooLarge(maxBytes: declaration.maxBytes)
            }
        }
        guard operation.delivery != .watch else { throw FedFailure.catalogTargetUnavailable }
        let head = try FedManagementCallBody(method: method, params: params).jsonData()
        let body: Data
        if let payload {
            body = try FedFramedBodyCodec.encode(head: FedJSONObject(jsonData: head), payload: payload)
            guard UInt64(body.count) <= negotiation.peerMaxBodyBytes else {
                throw FedFrameError.bodyTooLarge(declared: UInt32(clamping: body.count), maximum: UInt32(clamping: negotiation.peerMaxBodyBytes))
            }
        } else {
            body = head
        }
        let classification = FedOriginEffectLog.classify(
            operationKind: operation.kind,
            peerFeatures: negotiation.features
        )
        if let refusal = classification.refusal {
            throw refusal
        }
        if requiringMutation, !classification.isMutation { throw FedFailure.catalogTargetUnavailable }

        if classification.isMutation {
            // New mutating admissions wait for any in-flight reconciliation to
            // settle the peer's unsettled rows first. Pure queries skip this
            // barrier entirely so reads are never stalled by a reconnect. The wait
            // happens before permit acquisition so waiting mutations do not consume
            // admission budget.
            await effectLog.awaitReconciliationBarrier()
            // The session may have gone away while we waited; fail closed rather
            // than admit a mutation on a dead session.
            guard phase == .ready, role == .primary else {
                throw FedFailure.disconnected
            }
        }

        let permit = try await admission.acquire(
            policy: policy,
            isLedgered: classification.isMutation,
            role: FedAdmissionRole(moduleID: moduleID, method: method)
        )
        var intentCommitted = false
        var effectID: FedEffectID?
        do {
            // Admission may suspend while the engine receives a new snapshot.
            try checkRequiredCatalog(requireCatalog)
            let effect: FedEffectID
            if classification.isMutation {
                // Lane claim + intent commit are one atomic API on the effect log.
                let capability = try await effectLog.claimMutationAndCommitIntent(
                    peerIncarnation: negotiation.peerIncarnation,
                    peerLedgerEpoch: negotiation.peerLedgerEpoch,
                    retainingOutcome: retainingOutcome,
                    laneSession: mutationLaneSession
                )
                effect = capability.effect
                intentCommitted = true
            } else {
                effect = try await effectLog.mintPureCorrelation()
                openPureQuerySequences.insert(effect.seq)
            }
            effectID = effect

            var watermark: FedConfirmedWatermark?
            var confirmedRanges: [FedConfirmedEffectRange] = []
            if negotiation.effectsEnabled {
                (watermark, confirmedRanges) = try await settlementReport(effectLog)
            }
            var fields = FedCallHeader.fields(
                effect: effect,
                module: moduleID,
                surface: "management",
                deadlineMs: permit.deadlineMs,
                mutating: negotiation.effectsEnabled ? classification.isMutation : nil,
                confirmedWatermark: watermark,
                confirmedEffects: confirmedRanges
            )
            if payload != nil { fields["framed"] = .boolean(true) }
            let frame = FedFrame(type: FedFrameType.call.rawValue, fields: fields, body: body)
            // Intent is durable for mutations; the first network write happens in
            // dispatchPreparedCall, after the caller registers its continuation.
            return FedPreparedManagementCall(
                effect: effect,
                permit: permit,
                isMutation: classification.isMutation,
                frame: frame,
                preSendCheck: preSendCheck,
                requiredCatalog: requireCatalog
            )
        } catch {
            if classification.isMutation {
                if intentCommitted, let effect = effectID {
                    // Leave durable row for reconciliation; retain permit.
                    await effectLog.noteIndeterminateLoss(effect)
                    await admission.retainLedgeredForRecovery(permit)
                    if retainingOutcome {
                        throw FedPreparedEffectFailure(effect: effect, underlying: error)
                    }
                } else {
                    await admission.release(permit)
                }
            } else {
                await admission.release(permit)
            }
            throw error
        }
    }

    /// Writes a prepared management call's request frame and performs the
    /// post-send mutation bookkeeping. The caller must have registered its
    /// response continuation under prepared.effect.seq before calling this. On
    /// send failure the permit is released (pure query) or retained for recovery
    /// (mutation whose intent is already durable); the caller resumes its own
    /// continuation with the thrown error. A mutation whose write failed, or
    /// whose session ended before the write, throws what
    /// `resolveMutationLostWithSession` decides instead of the transport error.
    /// A pre-send veto instead commits a terminal not-sent or ambiguous outcome
    /// before releasing the permit and throwing the corresponding caller error.
    /// A mutation cancelled before its write throws `CancellationError` and is
    /// settled by `settleCancelledBeforeWrite` instead.
    public func dispatchPreparedCall(_ prepared: FedPreparedManagementCall) async throws {
        guard let admission, let effectLog else {
            throw FedFailure.disconnected
        }
        do {
            try await sendFrame(
                prepared.frame,
                preSendGate: prepared.preSendGate,
                writeRecord: prepared.writeRecord
            )
        } catch let veto as FedPreSendRejection where !veto.isCancellation {
            if prepared.isMutation {
                do {
                    try await effectLog.commitTerminal(
                        prepared.effect,
                        disposition: veto.mayHaveArrived ? .ambiguous : .notSent,
                        code: veto.catalogChange == nil ? Self.preSendVetoedCode : "fed_catalog_changed"
                    )
                } catch {
                    await effectLog.noteIndeterminateLoss(prepared.effect)
                    await admission.retainLedgeredForRecovery(prepared.permit)
                    throw error
                }
                noteEffectSettledOnDrain(prepared.effect.seq)
            } else {
                openPureQuerySequences.remove(prepared.effect.seq)
            }
            await admission.release(prepared.permit)
            if veto.mayHaveArrived { throw FedFailure.indeterminateMutation }
            if let catalogChange = veto.catalogChange { throw catalogChange }
            throw FedPreSendVetoed()
        } catch {
            if prepared.preSendGate?.wasCancelledBeforeWrite == true { throw CancellationError() }
            if prepared.isMutation {
                if cancelledActivities || transportWriteFailed || prepared.writeRecord.reachedTransport {
                    // This session can no longer write (it is disconnected, or
                    // an earlier write on its transport failed), or this
                    // request reached the transport before failing. Either
                    // way the caller must learn whether the call can have
                    // arrived, not see a bare transport error that reads as
                    // "nothing sent".
                    throw await resolveMutationLostWithSession(prepared)
                }
                // Intent is already durable; leave the row for reconciliation.
                await effectLog.noteIndeterminateLoss(prepared.effect)
                await admission.retainLedgeredForRecovery(prepared.permit)
            } else {
                await admission.release(prepared.permit)
            }
            throw error
        }
        if prepared.isMutation {
            do {
                try await effectLog.markSent(prepared.effect)
            } catch {
                // Transport succeeded; row stays reconcilable, permit retained.
                await admission.retainLedgeredForRecovery(prepared.permit)
                admittedEffectSequences.insert(prepared.effect.seq)
                throw error
            }
            admittedEffectSequences.insert(prepared.effect.seq)
        }
    }

    public func releasePermit(_ permit: FedAdmissionPermit) async {
        await admission?.release(permit)
    }

    /// A lost reply does not make a mutation safe to repeat, even while the
    /// session is healthy. Keep its intent for the usual reconnect reconciliation.
    func expireManagementCall(_ prepared: FedPreparedManagementCall) async -> any Error {
        if prepared.isMutation { return await resolveMutationLostWithSession(prepared) }
        openPureQuerySequences.remove(prepared.effect.seq)
        await releasePermit(prepared.permit)
        return FedFailure.callTimedOut
    }

    /// The `mutationNotSent` code for a mutation whose session ended before
    /// its request reached the transport. It is local to this library and
    /// never appears on the wire.
    static let sessionLostBeforeWriteCode = "session_lost_before_write"
    /// The recorded code of a mutation stopped at the pre-send gate, by the
    /// app's check or because its caller was cancelled.
    private static let preSendVetoedCode = "fed_pre_send_vetoed"

    /// The error for a mutation whose session ended (or whose write failed)
    /// with no answer. Asking twice for one call returns the same error.
    ///
    /// - `FedFailure.indeterminateMutation` when the request reached the
    ///   transport, on this session or an earlier one: the computer may have
    ///   received and run it, so the row is left for reconciliation on the
    ///   next session.
    /// - `FedFailure.mutationNotSent(code: sessionLostBeforeWriteCode)` when
    ///   it never did and this session can no longer write: it is
    ///   disconnected, or an earlier write on its transport failed. That is
    ///   proof the request never left the device, so it is settled not sent
    ///   here, as a pre-send veto is, and is safe to send again.
    /// - The store's error if that settlement cannot be committed; the row
    ///   is then left for reconciliation.
    ///
    /// While the session can still write, a write could yet start, so the
    /// call is treated as possibly delivered.
    func resolveMutationLostWithSession(_ prepared: FedPreparedManagementCall) async -> any Error {
        let effect = prepared.effect
        if let decided = lostMutationOutcomes[effect.seq] {
            return await decided.value
        }
        // Decided before the first suspension, from state that cannot change
        // once the session can no longer write.
        let canStillWrite = !cancelledActivities && !transportWriteFailed
        let mayHaveArrived = prepared.writeRecord.reachedTransport || canStillWrite
        let decision = Task { () -> any Error in
            await self.settleMutationLostWithSession(
                effect: effect,
                permit: prepared.permit,
                mayHaveArrived: mayHaveArrived
            )
        }
        lostMutationOutcomes[effect.seq] = decision
        return await decision.value
    }

    private func settleMutationLostWithSession(
        effect: FedEffectID,
        permit: FedAdmissionPermit,
        mayHaveArrived: Bool
    ) async -> any Error {
        guard effectLog != nil, admission != nil else { return FedFailure.indeterminateMutation }
        if mayHaveArrived {
            await retainMutationForRecovery(effect, permit: permit)
            return FedFailure.indeterminateMutation
        }
        do {
            try await settleNotSent(effect, permit: permit, code: Self.sessionLostBeforeWriteCode)
        } catch {
            return error
        }
        return FedFailure.mutationNotSent(code: Self.sessionLostBeforeWriteCode)
    }

    /// Settles a mutation that provably never reached the transport and frees
    /// its permit and lane. If the store cannot record it, the row is left for
    /// reconciliation and the store's error is thrown.
    private func settleNotSent(_ effect: FedEffectID, permit: FedAdmissionPermit, code: String) async throws {
        do {
            try await effectLog?.commitTerminal(effect, disposition: .notSent, code: code)
        } catch {
            await retainMutationForRecovery(effect, permit: permit)
            throw error
        }
        noteEffectSettledOnDrain(effect.seq)
        await admission?.release(permit)
    }

    /// Settles a mutation whose write `cancelBeforeWrite` stopped. Its caller
    /// is already answered, so a store error has nobody to report to; the row
    /// is then left for reconciliation.
    func settleCancelledBeforeWrite(_ prepared: FedPreparedManagementCall) async {
        // The dispatch may have failed and settled the call just before the
        // write was stopped. Settling it again would change its recorded code.
        if let decided = lostMutationOutcomes[prepared.effect.seq] {
            _ = await decided.value
            return
        }
        try? await settleNotSent(prepared.effect, permit: prepared.permit, code: Self.preSendVetoedCode)
    }

    func effectsNotReconciled(among effects: [FedEffectID]) -> [FedEffectID] {
        effects.filter { !reconciledEffects.contains($0) }
    }

    private func retainMutationForRecovery(_ effect: FedEffectID, permit: FedAdmissionPermit) async {
        await effectLog?.noteIndeterminateLoss(effect)
        await admission?.retainLedgeredForRecovery(permit)
    }

    public func handleInboundTerminal(
        effect: FedEffectID,
        kind: String,
        body: Data,
        bodyOmitted: Bool,
        errorCode: String?,
        errorMessage: String? = nil,
        hostRefusal: FedHostRefusalHint? = nil,
        errorDetail: FedJSONValue? = nil,
        isMutation: Bool,
        permit: FedAdmissionPermit,
        provenance: FedDispatchProvenance = .afterDispatchOrUnknown
    ) async throws -> Data {
        do {
            return try await resolveInboundTerminal(
                effect: effect, kind: kind, body: body, bodyOmitted: bodyOmitted,
                errorCode: errorCode, errorMessage: errorMessage, hostRefusal: hostRefusal,
                errorDetail: errorDetail, isMutation: isMutation, permit: permit, provenance: provenance
            )
        } catch let unsettled as FedUnsettledMutationTerminal {
            throw unsettled.underlying
        }
    }

    func resolveInboundTerminal(
        effect: FedEffectID,
        kind: String,
        body: Data,
        bodyOmitted: Bool,
        errorCode: String?,
        errorMessage: String?,
        hostRefusal: FedHostRefusalHint?,
        errorDetail: FedJSONValue?,
        isMutation: Bool,
        permit: FedAdmissionPermit,
        provenance: FedDispatchProvenance = .afterDispatchOrUnknown
    ) async throws -> Data {
        if isMutation, let effectLog {
            let settlement: FedSettledMutationOutcome?
            do {
                settlement = try await effectLog.settleTerminalFrame(
                    effect: effect,
                    kind: kind,
                    body: body,
                    bodyOmitted: bodyOmitted,
                    errorCode: errorCode,
                    provenance: provenance
                )
            } catch {
                await retainMutationForRecovery(effect, permit: permit)
                throw FedUnsettledMutationTerminal(underlying: error)
            }
            if let settled = settlement {
                admittedEffectSequences.remove(effect.seq)
                if var activeDrain = drain {
                    activeDrain.noteEffectSettled(effect.seq)
                    drain = activeDrain
                }
                // Durable settle releases the ledgered permit.
                await admission?.release(permit)
                // Only now, with the row settled and the permit released, is
                // the caller answered, judged by the settled row rather than
                // the frame. A recorded error throws moduleError as a pure
                // query's does; not_sent throws mutationNotSent because the
                // call provably never arrived. An ambiguous settlement throws
                // indeterminateMutation because the call may have arrived.
                // The message and detail come from the frame because
                // a not_sent row keeps no body; no host-refusal hint is carried
                // on this path.
                return try settled.callerResult(message: errorMessage, detail: errorDetail)
            }
            // The reply ended the call, but only reconciliation can settle it.
            // Release the lane so the next mutation sees the durable fence.
            await retainMutationForRecovery(effect, permit: permit)
            throw FedUnsettledMutationTerminal(underlying: FedFailure.indeterminateMutation)
        }
        openPureQuerySequences.remove(effect.seq)
        await admission?.release(permit)
        if kind == "error" {
            // A module that answers with an error envelope is not a lost session.
            // Reporting it as one converts every remote refusal into a network
            // fault, so the caller retries a call that will refuse identically and
            // never learns the reason. Carry the module's own code through.
            // The host-refusal hint is informational only: it rides on the failure
            // and changes no disposition (the mutating path above never carries it).
            throw FedFailure.moduleError(
                code: errorCode ?? "unspecified",
                message: errorMessage,
                hostRefusal: hostRefusal,
                detail: errorDetail
            )
        }
        return body
    }

    // MARK: - Origin-side reconciliation (fed-wire §8.8)

    /// Starts origin-side reconciliation for this reconnect. When the peer has
    /// unsettled rows, raises the mutating-admission barrier and puts an
    /// `effect_status` query on the wire for each unsettled effect plus the
    /// regression sentinel. Answers are collected via ``handleInboundStatusResult``
    /// and settlement is finalized once every query is answered. Pure calls are
    /// never gated; only new mutating admissions wait on the barrier.
    ///
    /// With effects-v2 the same ids go out as list queries of at most
    /// `FedEffectsV2Codec.maximumEffectsPerList` ids each, all on the wire at
    /// once, and every per-item answer is settled by the same code the
    /// single-id path uses.
    private func startReconciliation() async throws {
        try checkEstablishmentActive()
        guard let effectLog, let negotiation else { return }
        let unsettled = try await effectLog.unsettled()
        try checkEstablishmentActive()
        guard !unsettled.isEmpty else {
            await deliverReconciliationReport([:])
            return
        }
        let liveEpoch = negotiation.peerLedgerEpoch
        let sentinel = try await effectLog.regressionSentinel(liveEpoch: liveEpoch)
        try checkEstablishmentActive()

        // Raise the barrier before any query is sent so a mutating admission that
        // races the reconnect waits for settlement rather than slipping through.
        await effectLog.beginReconciliationBarrier()
        try checkEstablishmentActive()

        // A peer that answers nothing leaves the barrier up until the session is
        // torn down by staleness; record the pending state before the first
        // query so inbound results can finalize settlement.
        reconciliation = FedPendingReconciliation(
            liveEpoch: liveEpoch,
            unsettled: unsettled,
            sentinel: sentinel
        )
        var effects = unsettled.map(\.effect)
        reconciledEffects = Set(effects)
        if let sentinel, !effects.contains(sentinel) {
            effects.append(sentinel)
        }
        if effectsV2Enabled {
            let size = FedEffectsV2Codec.maximumEffectsPerList
            for start in stride(from: 0, to: effects.count, by: size) {
                try await sendListQuery(Array(effects[start..<min(start + size, effects.count)]))
            }
            return
        }
        for effect in effects {
            try await sendFrame(FedEffectStatusCodec.statusQuery(effect: effect))
        }
    }

    /// Puts one list query on the wire under a fresh `query_id`.
    private func sendListQuery(_ effects: [FedEffectID]) async throws {
        guard nextListQueryID <= FedEffectsV2Codec.maximumSafeInteger else {
            // Unreachable in practice (2^53 queries in one session); failing
            // is still better than reusing an id or sending one a JSON decoder
            // would round.
            throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
        }
        let queryID = nextListQueryID
        nextListQueryID += 1
        outstandingListQueries[queryID] = effects
        try await sendFrame(FedEffectsV2Codec.listQuery(queryID: queryID, effects: effects))
    }

    /// Collects one `effect_status_list_result`. A reply must echo a `query_id`
    /// that is on the wire and answer exactly the ids that query asked about;
    /// anything else is a protocol violation that ends the session. `busy`
    /// covers the whole reply: the same ids are asked again under a new
    /// `query_id` after a backoff. An item whose body did not fit
    /// (`body_deferred`) is asked about again on its own; one whose body is
    /// over the cap (`body_omitted`) is settled as the single-id path settles it.
    private func handleInboundListResult(_ frame: FedFrame) async throws {
        guard let result = FedEffectsV2Codec.parseListResult(frame),
              let asked = outstandingListQueries.removeValue(forKey: result.queryID)
        else {
            throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
        }
        if result.busy {
            scheduleListRetryAfterBusy(asked)
            return
        }
        let answered = result.items.map(\.effect)
        guard answered.count == asked.count, Set(answered) == Set(asked) else {
            throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
        }
        listBusyBackoff.reset()
        guard var pending = reconciliation else { return }
        var deferred: [FedEffectID] = []
        for item in result.items {
            if item.bodyDeferred {
                deferred.append(item.effect)
                continue
            }
            pending.record(FedEffectStatusAnswer(
                effect: item.effect,
                status: item.status,
                ledgerComplete: item.ledgerComplete,
                ledgerEpoch: result.ledgerEpoch,
                kind: item.kind,
                body: item.body,
                bodyOmitted: item.bodyOmitted
            ))
        }
        reconciliation = pending
        for effect in deferred {
            deferredStatusQueries.insert(effect)
            try await sendFrame(FedEffectStatusCodec.statusQuery(effect: effect))
        }
        try await finalizeReconciliationIfComplete()
    }

    /// Re-sends a list the peer answered `busy`, under a new `query_id`, after
    /// the reconnect backoff's next delay.
    private func scheduleListRetryAfterBusy(_ effects: [FedEffectID]) {
        let delay = listBusyBackoff.nextDelayNanoseconds(jitterUnit: Double.random(in: 0...1))
        let due = deps.clock.nowNanoseconds() &+ delay
        let clock = deps.clock
        listBusyRetryTasks.append(Task { [weak self] in
            do {
                try await clock.sleep(untilNanoseconds: due)
            } catch {
                return
            }
            await self?.resendListAfterBusy(effects)
        })
    }

    private func resendListAfterBusy(_ effects: [FedEffectID]) async {
        guard !cancelledActivities, reconciliation != nil else { return }
        // A failed send means the session is going away; its teardown owns the
        // failure, and the next session reconciles from the store again.
        try? await sendListQuery(effects)
    }

    /// The watermark and, with effects-v2, the confirmed ranges a `call` or
    /// `keepalive` carries. An effects-v1 peer gets the watermark alone.
    private func settlementReport(
        _ effectLog: FedOriginEffectLog
    ) async throws -> (FedConfirmedWatermark?, [FedConfirmedEffectRange]) {
        guard effectsV2Enabled, let localIncarnation else {
            return (try await effectLog.durableConfirmedWatermark(), [])
        }
        let report = try await effectLog.durableConfirmations(localIncarnation: localIncarnation)
        return (report.watermark, report.ranges)
    }

    /// Collects one inbound `effect_status_result` answer. When every outstanding
    /// query has been answered, finalizes settlement: the regression sentinel is
    /// evaluated first (it may poison the epoch), then each unsettled miss is
    /// settled through the effect log's existing guards, and the mutating-admission
    /// barrier is released.
    private func handleInboundStatusResult(_ frame: FedFrame) async throws {
        if effectsV2Enabled {
            // With effects-v2 a single-id reply only ever answers a deferred body.
            guard let effectValue = frame.header["effect"],
                  let effect = FedEffectID.fromJSON(effectValue),
                  deferredStatusQueries.remove(effect) != nil
            else {
                throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
            }
        }
        guard var pending = reconciliation else { return }
        guard let answer = FedEffectStatusAnswer(frame: frame) else { return }
        pending.record(answer)
        reconciliation = pending
        try await finalizeReconciliationIfComplete()
    }

    private func finalizeReconciliationIfComplete() async throws {
        guard let pending = reconciliation, pending.isComplete else { return }
        reconciliation = nil
        try await finalizeReconciliation(pending)
    }

    /// Settles a completed reconciliation. The sentinel is evaluated before any
    /// miss is classified so a proven serving-ledger regression poisons the epoch
    /// first; the effect log's poisoned-epoch guard then forces subsequent misses
    /// at that epoch to ambiguous. Settlement of every disposition advances the
    /// durable watermark (handled by the store on terminal commit). Finally the
    /// mutating-admission barrier is released.
    private func finalizeReconciliation(_ pending: FedPendingReconciliation) async throws {
        guard let effectLog else { return }
        // Sentinel first: a same-epoch not_found for a durably recorded effect is
        // proof the serving ledger regressed; poison before classifying misses.
        if let sentinel = pending.sentinel, let answer = pending.sentinelAnswer {
            try await effectLog.evaluateRegressionSentinel(
                effect: sentinel,
                status: answer.status,
                ledgerComplete: answer.ledgerComplete,
                resultLedgerEpoch: answer.ledgerEpoch,
                previouslyRecorded: true
            )
        }
        // Then settle each unsettled miss from the peer's authoritative answer.
        // applyStatusResult preserves the epoch-mismatch and poisoned-epoch guards
        // and never blind-replays a call.
        var report = ReconciliationReport()
        for record in pending.unsettled {
            guard let answer = pending.answers[record.effect.seq] else { continue }
            let disposition = try await effectLog.applyStatusResult(
                effect: record.effect,
                status: answer.status,
                ledgerComplete: answer.ledgerComplete,
                resultLedgerEpoch: answer.ledgerEpoch,
                liveHelloEpoch: pending.liveEpoch,
                kind: answer.kind,
                body: answer.body,
                bodyOmitted: answer.bodyOmitted
            )
            if reconciliationCompleted != nil {
                // The send log can prune an outcome in the terminal commit,
                // and an untracked call has no separate retained outcome.
                report[record.effect] = FedSettledMutationOutcome(
                    disposition: disposition ?? .unknown,
                    kind: answer.kind, code: nil, body: answer.status == "recorded" ? answer.body : nil
                )
            }
        }
        await effectLog.finishReconciliationBarrier()
        await deliverReconciliationReport(report)
    }

    private func deliverReconciliationReport(_ report: ReconciliationReport) async {
        let completed = reconciliationCompleted
        reconciliationCompleted = nil
        await completed?(report)
    }

    /// Begins effects-only drain after a replacement becomes primary.
    public func beginDrain(at now: UInt64? = nil) async {
        let now = now ?? deps.clock.nowNanoseconds()
        role = .draining
        phase = .draining
        openPureQuerySequences.removeAll()
        drain = FedRekeyDrainPolicy(
            drainStartedAt: now,
            admittedEffectSequences: admittedEffectSequences
        )
        timerDeadlineChanged?()
        await admission?.cancelAllQueued(with: .disconnected)
    }

    public func noteEffectSettledOnDrain(_ seq: UInt64) {
        if var activeDrain = drain {
            activeDrain.noteEffectSettled(seq)
            drain = activeDrain
            if activeDrain.shouldClose(at: deps.clock.nowNanoseconds()) { timerDeadlineChanged?() }
        }
        admittedEffectSequences.remove(seq)
    }

    public func drainShouldClose(at now: UInt64? = nil) -> Bool {
        let now = now ?? deps.clock.nowNanoseconds()
        return drain?.shouldClose(at: now) ?? true
    }

    /// Cancels every carrier, keepalive, staleness, assembly, drain, retry,
    /// queue, and continuation activity owned by this session.
    public func disconnect(reason: FedFailure = .disconnected) async {
        guard !cancelledActivities else { return }
        stopActivities(reason: reason)
        await effectLog?.retireLaneWaiters(for: mutationLaneSession)
        // Close I/O before durable cleanup can suspend. Cancellation does not
        // interrupt a carrier read, and a lost session must not send a goodbye.
        await deps.transport.close()
        await releaseSharedResources(reason: reason)
    }

    /// Ends an established session because the app asked for it: the same as
    /// `disconnect`, except that the peer first gets `bye` with the code
    /// `fed_shutdown`, so it does not take the closed transport for a lost
    /// connection.
    ///
    /// No other frame can start once this is called. A frame whose write has
    /// already started is finished first, because a goodbye inside it would
    /// garble both; frames still waiting to write fail as `disconnect` fails
    /// them. Only the closing of the transport waits for the goodbye, and only
    /// for `goodbyeTimeout`: the returned task ends once the transport is closed.
    ///
    /// Returns nil, and changes nothing, when the session is not established,
    /// has already ended, or can no longer write.
    func disconnectSayingGoodbye(reason: FedFailure) async -> Task<Void, Never>? {
        guard !cancelledActivities, !transportWriteFailed, phase == .ready || phase == .draining else { return nil }
        let bye = FedFrame(
            type: FedFrameType.bye.rawValue,
            fields: ["code": .string("fed_shutdown")]
        )
        guard let bytes = try? encodeForPeer(bye) else { return nil }
        let startedWrite = frameWriteTasks.first
        stopActivities(reason: reason, keepingStartedWrite: true)
        let closing = startGoodbye(bye, bytes: bytes, after: startedWrite)
        // The transport closes on its own task, so nothing here can hold it open.
        await effectLog?.retireLaneWaiters(for: mutationLaneSession)
        await releaseSharedResources(reason: reason)
        return closing
    }

    /// The tasks here are not children of the caller's task, so cancelling the
    /// caller neither stops the goodbye nor leaves the transport open.
    private func startGoodbye(_ bye: FedFrame, bytes: Data, after startedWrite: Task<Void, Never>?) -> Task<Void, Never> {
        let deadline = deadline(after: Self.goodbyeTimeout)
        return Task {
            await withCheckedContinuation { waiter in
                goodbyeWaiter = waiter
                goodbyeTasks = [Task {
                    await startedWrite?.value
                    // The started write may have failed partway, or may have
                    // returned only after the time was up.
                    if goodbyeWaiter != nil, !transportWriteFailed,
                       (try? await deps.transport.send(bytes)) != nil, goodbyeWaiter != nil {
                        emittedFrames.append(bye)
                    }
                    finishGoodbye()
                }, Task {
                    // A clock that cannot sleep must not keep the transport open.
                    try? await deps.clock.sleep(untilNanoseconds: deadline)
                    finishGoodbye()
                }]
            }
            startedWrite?.cancel()
            await deps.transport.close()
        }
    }

    private func finishGoodbye() {
        guard let waiter = goodbyeWaiter else { return }
        goodbyeWaiter = nil
        goodbyeTasks.forEach { $0.cancel() }
        goodbyeTasks.removeAll()
        waiter.resume()
    }

    /// Runs without suspending, so once it returns no request can reach the
    /// transport any more. `keepingStartedWrite` leaves a carrier write that is
    /// already running alone; its caller is answered either way.
    private func stopActivities(reason: FedFailure, keepingStartedWrite: Bool = false) {
        cancelledActivities = true
        reconciliationCompleted = nil
        catalogApplied = nil
        timerDeadlineChanged = nil
        lastFailure = reason
        phase = .closed
        mutationLaneSession.end()
        if let id = frameWriteID {
            finishFrameWrite(id: id, result: .failure(reason), keepingStartedWrite: keepingStartedWrite)
        }
        for waiter in writeWaiters { waiter.resume(throwing: reason) }
        writeWaiters.removeAll()
        if var activeKeepalive = keepalive {
            activeKeepalive.cancel()
            keepalive = activeKeepalive
        }
        if var activeDrain = drain {
            activeDrain.forceClose()
            drain = activeDrain
        }
        receiveTask?.cancel()
        receiveTask = nil
        for task in listBusyRetryTasks {
            task.cancel()
        }
        listBusyRetryTasks.removeAll()
    }

    private func releaseSharedResources(reason: FedFailure) async {
        // Peer-scoped admission: tear down session permits without dropping
        // ledgered recovery ownership. Full shutdown only if we own the controller.
        if ownsAdmission {
            await admission?.shutdown(with: reason)
        } else {
            await admission?.teardownSession(with: reason)
        }
        // A replacement can borrow even a log created by this engine.
        await effectLog?.shutdownIfUnshared()
    }

    public func suspend() async {
        await disconnect(reason: .suspended)
    }

    /// Drain completion can bring a deadline forward. Idle traffic only moves
    /// deadlines later, so the driver may recheck those on its existing wake.
    func setTimerDeadlineChanged(_ callback: @escaping @Sendable () -> Void) {
        guard !cancelledActivities else { return }
        timerDeadlineChanged = callback
    }

    // The client publishes the initial snapshot only after installing the
    // session, so an observer can immediately look up its operations.
    func setCatalogApplied(_ callback: @escaping @Sendable () async -> Void) {
        guard !cancelledActivities else { return }
        catalogApplied = callback
    }

    /// Absolute deadline for the client-owned timer driver. Traffic can postpone
    /// idle deadlines; a wake at the previous deadline simply rechecks them.
    func nextTimerDeadline() -> UInt64? {
        guard !cancelledActivities, let keepalive, phase == .ready || phase == .draining else {
            return nil
        }
        var deadline = min(keepalive.nextKeepaliveDeadline(), keepalive.nextStalenessDeadline())
        if let started = keepalive.assemblyStartedNanoseconds {
            deadline = min(deadline, started &+ FedKeepaliveController.assemblyBudgetNanoseconds)
        }
        if phase == .draining, let drain {
            let close = drain.shouldClose(at: deps.clock.nowNanoseconds())
                ? deps.clock.nowNanoseconds()
                : drain.drainStartedAt &+ FedRekeyDrainPolicy.maximumDrainNanoseconds
            deadline = min(deadline, close)
        }
        return deadline
    }

    /// Tick keepalive and staleness using the injected clock.
    public func pollTimers() async throws -> FedFrame? {
        guard !pollingTimers else { return nil }
        pollingTimers = true
        defer { pollingTimers = false }
        guard !cancelledActivities, let keepalive, phase == .ready || phase == .draining else {
            return nil
        }
        let now = deps.clock.nowNanoseconds()
        if keepalive.assemblyTimedOut(at: now) {
            timerFailureCause = "assembly timeout"
            await disconnect(reason: .protocolViolation(byeCode: "fed_bad_frame"))
            throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
        }
        if keepalive.isStale(at: now) {
            timerFailureCause = "stale timeout"
            await disconnect(reason: .disconnected)
            throw FedFailure.disconnected
        }
        if phase == .draining, drainShouldClose(at: now) {
            let bye = FedFrame(
                type: FedFrameType.bye.rawValue,
                fields: ["code": .string("fed_rekey")]
            )
            try await sendFrame(bye)
            await disconnect(reason: .disconnected)
            return bye
        }
        if keepalive.needsKeepalive(at: now) {
            var watermark: FedConfirmedWatermark?
            var confirmedRanges: [FedConfirmedEffectRange] = []
            if let effectLog {
                (watermark, confirmedRanges) = try await settlementReport(effectLog)
            }
            let frame = keepalive.makeKeepalive(
                confirmedWatermark: watermark,
                confirmedEffects: confirmedRanges
            )
            try await sendFrame(frame)
            return frame
        }
        return nil
    }

    public func processInboundBytes(_ bytes: Data) async throws -> [FedFrame] {
        guard !cancelledActivities else { throw FedFailure.cancelled }
        if var activeKeepalive = keepalive {
            activeKeepalive.noteAssemblyProgress(at: deps.clock.nowNanoseconds())
            keepalive = activeKeepalive
        }
        let frames = try await appendOrdinaryFrames(bytes)
        for frame in frames {
            if var activeKeepalive = keepalive {
                activeKeepalive.noteInboundFrame(at: deps.clock.nowNanoseconds())
                keepalive = activeKeepalive
            }
            try await handleInboundFrame(frame)
        }
        return frames
    }

    private func appendOrdinaryFrames(_ bytes: Data) async throws -> [FedFrame] {
        do { return try streamDecoder.append(bytes) }
        catch FedFrameError.invalidHeaderField(let type, _) where FedRemotePairCodec.standaloneTypes.contains(type) {
            let failure = FedFailure.protocolViolation(byeCode: "fed_bad_frame")
            await disconnect(reason: failure)
            throw failure
        }
    }

    // MARK: - Internals

    private func handleInboundFrame(_ frame: FedFrame) async throws {
        try FedSubscriptionCodec.validateDirection(frame, fromOrigin: false)
        switch frame.knownType {
        case .pairingResult:
            await disconnect(reason: .protocolViolation(byeCode: "fed_bad_frame"))
            throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
        case .hello:
            if helloGate.remoteHelloReceived {
                throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
            }
        case .catalog:
            guard let negotiation else {
                throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
            }
            let catalog = try FedCatalogCodec.parseRemote(
                frame: frame,
                peerIncarnation: negotiation.peerIncarnation,
                peerFeatures: negotiation.features
            )
            if applyCatalog(catalog) {
                await catalogApplied?()
            }
        case .bye:
            if frame.byeCode == "fed_rekey_needed" {
                return
            }
            if let ended = frame.endOfSession {
                if frame.takesAccessAway { accessTakenAway = ended }
                await disconnect(reason: ended)
            }
        case .keepalive:
            return
        case .effectStatusResult:
            try await handleInboundStatusResult(frame)
        default:
            if frame.typeName == FedEffectsV2Codec.listResultType {
                try await handleInboundListResult(frame)
            }
            return
        }
    }

    /// `write` replaces the plain write of the encoded frame, for the hello that
    /// carries the answer to the quantum-safe offer. `frame` is what gets recorded.
    private func sendFrame(
        _ frame: FedFrame,
        negotiationComplete: Bool? = nil,
        preSendGate: FedManagementPreSendGate? = nil,
        writeRecord: FedRequestWriteRecord? = nil,
        writing write: (@Sendable () async throws -> Void)? = nil
    ) async throws {
        if cancelledActivities { throw FedFailure.cancelled }
        if FedSubscriptionCodec.frameTypes.contains(frame.typeName ?? "") {
            try FedSubscriptionCodec.validateDirection(frame, fromOrigin: true)
            if role == .draining, frame.typeName != "unsubscribe" {
                throw FedFailure.disconnected
            }
        } else if let drain, role == .draining {
            let type = frame.knownType ?? .bye
            let seq: UInt64?
            if let effectValue = frame.header["effect"],
               let effect = FedEffectID.fromJSON(effectValue)
            {
                seq = effect.seq
            } else {
                seq = nil
            }
            guard drain.permitsOutbound(frameType: type, effectSeq: seq) else {
                throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
            }
        }
        let bytes = write == nil ? try encodeForPeer(frame, negotiationComplete: negotiationComplete) : Data()
        try await acquireFrameWriter()
        defer { releaseFrameWriter() }
        guard !cancelledActivities else { throw FedFailure.cancelled }
        guard !transportWriteFailed else { throw FedFailure.disconnected }
        let deadline = deadline(after: deps.transportWriteTimeout)
        try await withCheckedThrowingContinuation { continuation in
            let id = UUID()
            frameWriteID = id
            frameWriteContinuation = continuation
            // A task group would wait for a cancellation-insensitive send even
            // after its timer won. Only the winner can resume this write; a late
            // carrier completion cannot update frame history or keepalive state.
            frameWriteTasks = [Task {
                guard !cancelledActivities, frameWriteID == id else { return }
                do {
                    // This task inherits the engine actor. No catalog apply can
                    // interleave between the stamp check and transport handoff.
                    try preSendGate?.checkAndNoteWriteAttempt(appliedCatalog: catalogStamp)
                    writeRecord?.noteReachedTransport()
                    do {
                        if let write { try await write() } else { try await deps.transport.send(bytes) }
                    } catch {
                        // Also when the caller was already answered: a goodbye
                        // waiting behind this write must not follow half a frame.
                        transportWriteFailed = true
                        throw error
                    }
                    finishFrameWrite(id: id, result: .success(()))
                } catch {
                    finishFrameWrite(id: id, result: .failure(error))
                }
            }, Task {
                do {
                    try await deps.clock.sleep(untilNanoseconds: deadline)
                    try Task.checkCancellation()
                    guard frameWriteID == id else { return }
                    transportWriteFailed = true
                    timerFailureCause = "write timeout"
                    await disconnect(reason: .disconnected)
                } catch is CancellationError {
                    // A completed write or teardown cancels its timer.
                } catch {
                    guard frameWriteID == id else { return }
                    transportWriteFailed = true
                    timerFailureCause = "write timer failure"
                    await disconnect(reason: .disconnected)
                }
            }]
        }
        guard !cancelledActivities else { throw lastFailure ?? FedFailure.disconnected }
        // Watch requests must not accumulate payload history for the life of a session.
        if !FedSubscriptionCodec.frameTypes.contains(frame.typeName ?? "") { emittedFrames.append(frame) }
        if var activeKeepalive = keepalive {
            activeKeepalive.noteOutboundFrame(at: deps.clock.nowNanoseconds())
            keepalive = activeKeepalive
        }
    }

    private func encodeForPeer(_ frame: FedFrame, negotiationComplete: Bool? = nil) throws -> Data {
        let peerCap = negotiation?.peerMaxBodyBytes ?? UInt64(FedFrameCodec.defaultMaximumBodyLength)
        return try FedFrameCodec.encode(
            frame,
            negotiatedMaximumBodyLength: UInt32(clamping: peerCap),
            negotiationComplete: negotiationComplete ?? helloGate.isComplete,
            negotiatedFeatures: negotiation?.features ?? []
        )
    }

    private func deadline(after duration: Duration) -> UInt64 {
        let sum = deps.clock.nowNanoseconds().addingReportingOverflow(fedDurationNanoseconds(duration))
        return sum.overflow ? UInt64.max : sum.partialValue
    }

    /// `frameWriteTasks` holds the carrier write first, then its timer.
    private func finishFrameWrite(id: UUID, result: Result<Void, Error>, keepingStartedWrite: Bool = false) {
        guard frameWriteID == id else { return }
        frameWriteID = nil
        let continuation = frameWriteContinuation
        frameWriteContinuation = nil
        let tasks = frameWriteTasks
        frameWriteTasks.removeAll()
        tasks.dropFirst(keepingStartedWrite ? 1 : 0).forEach { $0.cancel() }
        continuation?.resume(with: result)
    }

    private func acquireFrameWriter() async throws {
        if writingFrame {
            try await withCheckedThrowingContinuation { writeWaiters.append($0) }
        } else {
            writingFrame = true
        }
    }

    private func releaseFrameWriter() {
        if !writeWaiters.isEmpty { writeWaiters.removeFirst().resume() }
        else { writingFrame = false }
    }

    func sendSubscriptionFrame(_ frame: FedFrame) async throws {
        try await sendFrame(frame)
    }

    /// Sends the optional session assertion as the first frame after hello.
    /// Report provider failure without interrupting establishment. Transport
    /// errors still propagate because the session needs a working transport.
    private func sendSessionAssertionIfConfigured() async throws -> (outcome: FedAppAttestOutcome, returnedAtMs: UInt64?) {
        guard let provider = deps.appAttestProvider,
              let handshakeHash = deps.handshakeHash
        else { return (.notConfigured, nil) }
        let assertion: Data
        do {
            let clientDataHash = FedAppAttestCodec.sessionClientDataHash(handshakeHash: handshakeHash)
            assertion = try await provider.sessionAssertion(clientDataHash: clientDataHash)
        } catch let error as FedAppAttestProviderError {
            return (.failed(.init(kind: error.kind, code: error.code)), nil)
        } catch {
            return (.failed(.init(kind: .unclassified)), nil)
        }
        guard !assertion.isEmpty else { return (.failed(.init(kind: .unclassified)), nil) }
        let returnedAtMs = establishmentNowMs()
        try checkEstablishmentActive()
        try await sendFrame(FedAppAttestCodec.sessionAssertionFrame(assertion: assertion))
        return (.sent, returnedAtMs)
    }

    func subscriptionAdmission(module: String, op: String, bodyBytes: Int) throws -> UInt64 {
        guard let negotiation, negotiation.features.contains("subscribe-v1"), negotiation.managementEnabled else {
            throw FedSubscriptionFailure(reason: .unsupported)
        }
        guard let catalog = catalogTracker.applied else {
            throw FedSubscriptionFailure(reason: .catalogUnavailable)
        }
        guard phase == .ready, role == .primary else {
            throw FedSubscriptionFailure(reason: .sessionLost, underlying: lastFailure ?? .disconnected)
        }
        guard FedCatalogCodec.isValidIdentifier(module), !module.contains("."), FedCatalogCodec.isValidOperationName(op),
              let operation = catalog.lookup(moduleID: module, operation: op),
              operation.kind == "query", operation.delivery == .watch else {
            throw FedSubscriptionFailure(reason: .notWatch)
        }
        guard UInt64(bodyBytes) <= negotiation.peerMaxBodyBytes else {
            throw FedFrameError.bodyTooLarge(declared: UInt32(clamping: bodyBytes), maximum: UInt32(clamping: negotiation.peerMaxBodyBytes))
        }
        guard let cap = negotiation.peerMaxSubscriptions else {
            throw FedFailure.protocolViolation(byeCode: "fed_limits_unsupported")
        }
        return cap
    }

    private func receiveOneFrame() async throws -> FedFrame {
        while true {
            try checkEstablishmentActive()
            let chunk: Data
            if bytesBehindHello.isEmpty {
                chunk = try await deps.transport.receive()
                try checkEstablishmentActive()
            } else {
                chunk = bytesBehindHello
                bytesBehindHello = Data()
            }
            let frames = try await appendOrdinaryFrames(chunk)
            if frames.contains(where: { $0.knownType == .pairingResult }) {
                await disconnect(reason: .protocolViolation(byeCode: "fed_bad_frame"))
                throw FedFailure.protocolViolation(byeCode: "fed_bad_frame")
            }
            if let first = frames.first {
                if var activeKeepalive = keepalive {
                    activeKeepalive.noteInboundFrame(at: deps.clock.nowNanoseconds())
                    keepalive = activeKeepalive
                }
                return first
            }
        }
    }
}

/// Coordinates candidate fallback eligibility and reconnect suppression for the
/// dial cycle. Full carrier dialing remains owned by the public client; this
/// type only encodes eligibility and suppression rules.
public struct FedDialCyclePlanner: Sendable {
    public private(set) var suppression = FedCandidateSuppressionTable()
    public private(set) var backoff = FedReconnectBackoff()

    public init() {}

    public mutating func planEligible(
        profileOrder: [String],
        classForID: (String) -> FedCandidateClass?,
        factsForID: (String) -> FedSuppressionFactDigest?,
        networkSnapshotDigest: Data?
    ) -> Result<[String], FedFailure> {
        if let networkSnapshotDigest {
            suppression.applyNetworkSnapshotChange(newDigest: networkSnapshotDigest)
        }
        suppression.activateProfile(
            candidateIDs: profileOrder,
            classForID: classForID,
            factsForID: factsForID
        )
        let eligible = suppression.eligibleIDs(from: profileOrder)
        if eligible.isEmpty {
            let retained = suppression.retainedFailures(inProfileOrder: profileOrder)
            return .failure(.noEligibleCandidates(retained))
        }
        return .success(eligible)
    }

    public mutating func noteFailure(
        candidateID: String,
        candidateClass: FedCandidateClass,
        failure: CandidateFailure,
        facts: FedSuppressionFactDigest
    ) {
        suppression.suppress(FedSuppressionRecord(
            candidateID: candidateID,
            candidateClass: candidateClass,
            failure: failure,
            facts: facts
        ))
    }

    public mutating func nextReconnectDelay(jitterUnit: Double) -> UInt64? {
        return backoff.nextDelayNanoseconds(jitterUnit: jitterUnit)
    }

    public mutating func resetBackoff() {
        backoff.reset()
    }
}
