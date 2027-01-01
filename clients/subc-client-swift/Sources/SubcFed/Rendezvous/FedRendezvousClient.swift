import Foundation
import CryptoKit
import OSLog

/// The identity material the control-WS client consumes from enrollment. The
/// device token is opaque — it is sent verbatim as the `Authorization: Bearer`
/// credential and never interpreted (docs/rdv-wire.md §3.3). The hello PoP
/// context fields (`account_id`, `token_id`, `token_version`) are supplied
/// alongside the token so the client can build the §2.3 hello context without
/// decoding the sealed token.
public struct FedRendezvousIdentity: @unchecked Sendable {
    public let accountId: String
    public let tokenId: String
    public let tokenVersion: String
    public let deviceToken: String
    public let x25519Key: FedNoiseKeyPair
    public let ed25519PrivateKey: Curve25519.Signing.PrivateKey

    public init(
        accountId: String,
        tokenId: String,
        tokenVersion: String,
        deviceToken: String,
        x25519Key: FedNoiseKeyPair,
        ed25519PrivateKey: Data
    ) throws {
        self.accountId = accountId
        self.tokenId = tokenId
        self.tokenVersion = tokenVersion
        self.deviceToken = deviceToken
        self.x25519Key = x25519Key
        self.ed25519PrivateKey = try Curve25519.Signing.PrivateKey(rawRepresentation: ed25519PrivateKey)
    }
}

/// Lifecycle states of the rendezvous control-WS client. The client is not
/// usable for discovery until it reaches `.ready` (the registry barrier has
/// landed). `.lockout` is the fatal §2.2 account_key_mismatch condition.
public enum FedRendezvousState: Sendable, Equatable {
    case disconnected
    case connecting
    case awaitingHelloChallenge
    case awaitingBarrier
    case ready
    case resyncing
    case lockout(RdvSignatureError)
    /// The account was deleted. This enrolled client will never dial again.
    case accountDeleted
    case failed(String)

    public static func == (lhs: FedRendezvousState, rhs: FedRendezvousState) -> Bool {
        switch (lhs, rhs) {
        case (.disconnected, .disconnected),
             (.connecting, .connecting),
             (.awaitingHelloChallenge, .awaitingHelloChallenge),
             (.awaitingBarrier, .awaitingBarrier),
             (.ready, .ready),
             (.resyncing, .resyncing),
             (.accountDeleted, .accountDeleted):
            return true
        case (.lockout(let lhsError), .lockout(let rhsError)):
            return lhsError == rhsError
        case (.failed(let lhsMessage), .failed(let rhsMessage)):
            return lhsMessage == rhsMessage
        default:
            return false
        }
    }
}

public enum FedRendezvousError: Error, Equatable, Sendable {
    case closedBeforeHelloChallenge
    case closedBeforeBarrier
    case malformedMessage
    case barrierViolation
    case refused(RdvRefusal)
    /// `relay_open` (and other post-barrier signaling) requires the `.ready`
    /// state — the registry barrier must have landed before the client may open
    /// a relay pipe toward a peer it has discovered.
    case relayOpenRequiresReady
    /// A pending `awaitRelayGrant` waiter was released because the control
    /// session tore down (disconnect/resync) before a grant arrived. Grants are
    /// session-scoped signaling; the dial re-drives a fresh relay_open after
    /// reconnect rather than acting on a stale grant.
    case relayGrantSessionEnded
}

/// The rendezvous control-WS client (docs/rdv-wire.md §4). This is a CONNECTION
/// STATE MACHINE over one persistent WebSocket with push-based registry state —
/// NOT a fetch/publish RPC set. The server pushes every account device's
/// registry row; the client keeps a local MIRROR the server updates.
///
/// Lifecycle: connect (Bearer device token) → answer the `hello_challenge` with
/// the dual-PoP hello → apply the signed `registry_snapshot` barrier as truth →
/// consume signed deltas maintaining the per-recipient contiguous `server_seq`
/// cursor. A `server_seq` gap quarantines the stream and resyncs (reconnect for
/// a fresh barrier). A differing signed `key_id` is the fatal account_key_mismatch
/// lockout. `refresh()` tears down and reconnects (the app calls it on network
/// change); a fresh connect re-barriers with a new snapshot.
public actor FedRendezvousClient {
    public struct Configuration: @unchecked Sendable {
        /// Base control-WS URL, e.g. `wss://rdv.cortexkit.io/v1/ws`. Tests point
        /// this elsewhere; the transport factory receives it verbatim.
        public var controlURL: URL
        public var identity: FedRendezvousIdentity
        public var signingKeyPin: RdvAccountSigningKeyPin
        /// Nil by default: enabling approvals requires a durable store and a
        /// presentation sink, not merely recognizing the wire vocabulary.
        public var deviceApprovals: DeviceApprovalNoticeHandling?
        /// Install alongside `DeviceCapabilitiesUpdate.accountDeletion`. Return
        /// after accepting the notice, or throw to leave it unacknowledged. The
        /// service can replay a notice across sessions; handle `noticeID`
        /// idempotently if the app persists or presents a notification.
        public var accountDeletionNotice: (@Sendable (FedAccountDeletionNotice) throws -> Void)?
        /// Install alongside `DeviceCapabilitiesUpdate.computerAdded`. The same rules as for `accountDeletionNotice`: return after accepting
        /// the notice, throw to leave it unacknowledged, and expect one `noticeID` more than once.
        public var computerAddedNotice: (@Sendable (FedComputerAddedNotice) throws -> Void)?
        /// Called once when this enrolled client's state becomes `.accountDeleted`.
        public var onAccountDeleted: (@Sendable () -> Void)?

        public init(controlURL: URL, identity: FedRendezvousIdentity, signingKeyPin: RdvAccountSigningKeyPin) {
            self.controlURL = controlURL
            self.identity = identity
            self.signingKeyPin = signingKeyPin
        }
    }

    private let configuration: Configuration
    private let streamFactory: @Sendable (URL) async throws -> any FedWebSocketStream
    private let readDeletionAfterForbiddenUpgrade: @Sendable () async -> (status: Int, body: Data)?
    private let verifier: RdvSignedEnvelopeVerifier
    private let clock: any FedMonotonicClock

    private var stream: (any FedWebSocketStream)?
    private var readTask: Task<Void, Never>?

    private struct Attempt {
        let id = UUID()
        let task: Task<Void, Error>
    }
    /// The `connect()` or `refresh()` that is running. There is only one at a
    /// time, because two would read from and close each other's socket.
    private var attempt: Attempt?
    /// The latest teardown. The next one, and so the next attempt, starts only
    /// after it, or its late cleanup would hit the new session. A teardown waits
    /// only for the teardown and the attempt that were there when it was queued,
    /// so no two can wait for each other.
    private var lastTeardown: Task<Void, Never>?

    private(set) public var state: FedRendezvousState = .disconnected
    private var mirror: [String: RdvRegistryRow] = [:]
    private var expectedNextSeq: UInt64?
    private var sessionSeq: UInt64 = 0
    private var quarantined = false
    /// When the current session had its snapshot, and how many sessions in a row ended in a resync soon after that.
    private var sessionBegan: UInt64?
    private var shortSessions = 0
    private var lockoutError: RdvSignatureError?

    // Observable signal counts and surfaced state (read by tests and by the
    // notice/tombstone obligations the fed-module slices enforce).
    private(set) public var resyncCount = 0
    private(set) public var gapCount = 0
    private(set) public var droppedFrameCount = 0
    private(set) public var invalidSignatureCount = 0
    private(set) public var joinNotices: [RdvDeviceJoined] = []
    private(set) public var tombstones: [RdvTombstone] = []
    /// Verified `epoch_push` payloads received (membership revocations). This
    /// client has no org membership, so each is a logged no-op; the array makes
    /// receipt observable to tests and to the notice obligations above.
    private(set) public var epochPushes: [RdvEpochPush] = []

    /// Signature-verified payloads this client could not decode. Non-zero means
    /// the server is emitting a shape this build does not understand, and the
    /// client is silently acting on none of it — including, potentially, a
    /// revocation.
    private(set) public var undecodablePayloadCount = 0
    /// Verified notice deliveries discarded because the app has not configured
    /// approval handling. No seen mark or acknowledgement is emitted for them.
    private(set) public var unhandledDeviceApprovalNoticeCount = 0
    private var loggedUnhandledDeviceApprovalNotice = false
    private(set) public var lastRefusal: RdvRefusal?
    private(set) public var lastJoinReceipt: RdvDeviceJoinedReceipt?

    /// Loud, greppable line for an epoch_push that names an org this device is
    /// not a member of (every epoch push, for this non-member client). The fixed
    /// `RDV_EPOCH_PUSH_NOOP` token is what operators grep for.
    private let epochPushLog = Logger(subsystem: "io.cortexkit.subcfed", category: "rendezvous")
    private let payloadLog = Logger(subsystem: "io.cortexkit.subcfed", category: "rendezvous")

    // Relay grants belong to the control session that issued them. The ledger
    // enforces single use and expiry at redemption time.
    private var grantLedger = FedRelayGrantLedger()
    private struct RelayWaiter {
        let id: UUID
        let peer: String
        let continuation: CheckedContinuation<RdvRelayGrant, Error>
    }
    private var grantWaiters: [String: RelayWaiter] = [:]
    private struct PairRelayWaiter {
        let id: UUID
        let peer: String
        let sequence: String?
        let continuation: CheckedContinuation<RdvRelayGrant, Error>
    }
    private var pairRelayWaiters: [UUID: PairRelayWaiter] = [:]
    private struct PairRelayReservation {
        let owner: UUID
        var grant: RdvRelayGrant?
    }
    private var pairRelayReservations: [String: PairRelayReservation] = [:]
    var pendingPairRelayWaiterCount: Int { pairRelayWaiters.count }
    private struct PairHandshakeBudget {
        let lastUpdate: UInt64
        let credit: UInt64
    }
    private var pairHandshakeBudgets: [Data: PairHandshakeBudget] = [:]
    private var pairHandshakesInProgress = 0
    /// The most recent grant delivered to a matching ordinary dial waiter.
    private(set) public var lastRelayGrant: RdvRelayGrant?
    /// Count of relay_grant frames accepted off the control WS (both sides).
    private(set) public var relayGrantCount = 0

    /// Designated initializer with an injectable transport factory. Tests supply
    /// a scripted in-memory peer; production uses the URLSession convenience
    /// initializer below.
    public init(
        configuration: Configuration,
        streamFactory: @escaping @Sendable (URL) async throws -> any FedWebSocketStream
    ) {
        self.configuration = configuration
        self.streamFactory = streamFactory
        self.readDeletionAfterForbiddenUpgrade = Self.deletionReader(for: configuration)
        self.verifier = RdvSignedEnvelopeVerifier(pin: configuration.signingKeyPin)
        clock = SystemFedMonotonicClock()
    }

    init(
        configuration: Configuration, clock: any FedMonotonicClock = SystemFedMonotonicClock(),
        streamFactory: @escaping @Sendable (URL) async throws -> any FedWebSocketStream,
        readDeletionAfterForbiddenUpgrade: @escaping @Sendable () async -> (status: Int, body: Data)?
    ) {
        self.configuration = configuration
        self.streamFactory = streamFactory
        self.readDeletionAfterForbiddenUpgrade = readDeletionAfterForbiddenUpgrade
        self.verifier = RdvSignedEnvelopeVerifier(pin: configuration.signingKeyPin)
        self.clock = clock
    }

    /// Production initializer: upgrades with the native URLSessionWebSocketTask
    /// transport, authenticating the upgrade with the device token.
    public init(configuration: Configuration) {
        let deviceToken = configuration.identity.deviceToken
        self.configuration = configuration
        self.streamFactory = { url in
            try await FedURLSessionWebSocketStream.connect(url: url, bearerToken: deviceToken)
        }
        self.readDeletionAfterForbiddenUpgrade = Self.deletionReader(for: configuration)
        self.verifier = RdvSignedEnvelopeVerifier(pin: configuration.signingKeyPin)
        clock = SystemFedMonotonicClock()
    }

    /// Call before sending an app-owned push-service request for this enrollment.
    /// A later sign-in uses a new client with its own pass and signing key pin.
    public func requireActiveAccount() throws {
        if state == .accountDeleted { throw FedPushServiceRefusal.accountDeleted }
    }

    /// Feed in the HTTP response before route-specific decoding or retry logic.
    /// Use only with responses from the push service for this client's account.
    @discardableResult
    public func handlePushServiceReply(statusCode: Int, body: Data) async -> FedPushServiceRefusal? {
        if state == .accountDeleted { return .accountDeleted }
        let refusal = FedPushServiceRefusal.classify(statusCode: statusCode, body: body)
        if refusal == .accountDeleted { await markAccountDeleted() }
        return refusal
    }

    func markAccountDeleted() async {
        guard state != .accountDeleted else { return }
        state = .accountDeleted
        readTask?.cancel()
        let currentStream = stream
        stream = nil
        grantLedger = FedRelayGrantLedger()
        endRelayGrantWaits(throwing: FedPushServiceRefusal.accountDeleted)
        configuration.onAccountDeleted?()
        if let currentStream { await currentStream.close() }
    }

    // MARK: - Connection lifecycle

    /// Open the control WS, complete the hello dual-PoP, and apply the registry
    /// barrier. Returns once the client is `.ready`; a background read loop then
    /// consumes the server's pushed deltas for the life of the session.
    ///
    /// An open control WS is closed first. While another `connect()` or
    /// `refresh()` is running, this waits for that one and gets its result.
    /// `disconnect()` ends it; cancelling a caller's task does not.
    public func connect() async throws {
        try requireActiveAccount()
        try await outcome(of: attempt ?? startAttempt())
    }

    /// Ends the running attempt, if any, and makes a new one.
    ///
    /// The teardown goes into the queue here and not in the new task, because
    /// other calls can run before that task's first turn. A `disconnect()` among
    /// them waits for the task, so the task must not wait for anything behind it.
    private func startAttempt() -> Attempt {
        let previous = attempt?.task
        previous?.cancel()
        let ended = queueTeardown(ending: previous)
        let started = Attempt(task: Task {
            await ended.value
            try Task.checkCancellation()
            try await establishSession()
            try requireActiveAccount()
            startReadLoop()
        })
        attempt = started
        return started
    }

    /// Waits for an attempt or, if a newer one has replaced it, for that one.
    private func outcome(of started: Attempt) async throws {
        var current = started
        while true {
            let result = await current.task.result
            guard let newer = attempt, newer.id != current.id else {
                attempt = nil
                return try result.get()
            }
            current = newer
        }
    }

    /// Refresh on network change: tear down the current control WS and reconnect.
    /// A fresh connect re-barriers with a new authoritative snapshot. The app
    /// calls this when the phone hops networks. If a `connect()` or `refresh()`
    /// is still running, its socket may belong to the network that has just gone,
    /// so this starts over and both calls get the new connection.
    public func refresh() async throws {
        try requireActiveAccount()
        try await outcome(of: startAttempt())
    }

    /// Tear down the session and stop consuming. The mirror is retained (R1:
    /// local state keeps working while discovery is down).
    public func disconnect() async {
        let running = attempt?.task
        attempt = nil
        running?.cancel()
        await queueTeardown(ending: running).value
    }

    /// Keepalive cadence for the control WS. This is a LONG-LIVED reused
    /// socket answering mirror lookups from its session snapshot, so a
    /// half-open link (server evicted without a close frame) must be detected
    /// and killed rather than waited on: quiet past one interval+deadline
    /// (~40s) fails the pending receive, the read supervisor lands in
    /// `.disconnected`, and the next lookup redials for a fresh barrier.
    static let keepaliveInterval: TimeInterval = 30
    static let keepalivePongDeadline: TimeInterval = 10

    private func establishSession() async throws {
        do {
            try await establishUnconfirmedSession()
        } catch {
            if FedPushServiceRefusal.isAccountDeleted(error) {
                await markAccountDeleted()
            } else if (error as? FedWebSocketError) == .upgradeForbidden, state != .accountDeleted,
                      let reply = await readDeletionAfterForbiddenUpgrade() {
                await handlePushServiceReply(statusCode: reply.status, body: reply.body)
            }
            let unfinished = stream
            stream = nil
            await unfinished?.close()
            try requireActiveAccount()
            state = Task.isCancelled ? .disconnected : .failed("\(error)")
            throw error
        }
    }

    private func establishUnconfirmedSession() async throws {
        try requireActiveAccount()
        if let handling = configuration.deviceApprovals {
            try await handling.store.pruneDeviceApprovalNotices(nowMS: handling.nowMS())
        }
        try requireActiveAccount()
        state = .connecting
        let stream = try await streamFactory(configuration.controlURL)
        // A teardown can close only the socket it finds in `self.stream`. One
        // that opens after it is this method's to close.
        if state == .accountDeleted || Task.isCancelled {
            await stream.close()
            try requireActiveAccount()
            throw CancellationError()
        }
        self.stream = stream
        loggedUnhandledDeviceApprovalNotice = false
        // Probe from connect, not from `.ready`: a link that dies during the
        // hello/barrier exchange hangs those awaits exactly like a dead ready
        // session, and the probe's kill fails them identically.
        await stream.startKeepalive(
            interval: Self.keepaliveInterval,
            pongDeadline: Self.keepalivePongDeadline
        )

        try requireActiveAccount()
        state = .awaitingHelloChallenge
        let challenge = try await readHelloChallenge(from: stream)
        try requireActiveAccount()
        try await sendHello(answering: challenge, on: stream)

        try requireActiveAccount()
        state = .awaitingBarrier
        try await awaitBarrier(on: stream)
        try requireActiveAccount()
        try Task.checkCancellation()
        sessionBegan = clock.nowNanoseconds()
        state = .ready
    }

    private func queueTeardown(ending attempt: Task<Void, Error>?) -> Task<Void, Never> {
        let previous = lastTeardown
        let task = Task {
            await previous?.value
            await endSession(awaiting: attempt)
        }
        lastTeardown = task
        return task
    }

    private func endSession(awaiting attempt: Task<Void, Error>?) async {
        let task = readTask
        readTask = nil
        task?.cancel()
        let currentStream = stream
        stream = nil
        if state != .accountDeleted { endRelayGrantWaits() }
        if let currentStream {
            await currentStream.close()
        }
        // Wait for the old supervisor to finish so its cleanup (which closes the
        // stream and resets state) cannot race with a subsequent connect()'s new
        // session — refresh() reconnects immediately after teardown. The same
        // goes for a cancelled attempt.
        _ = await task?.value
        _ = await attempt?.result
        if state != .accountDeleted { state = .disconnected }
        expectedNextSeq = nil
        quarantined = false
        sessionSeq = 0
    }

    private func endRelayGrantWaits(throwing error: Error = FedRendezvousError.relayGrantSessionEnded) {
        // A replacement session reuses sequence numbers, not pending opens.
        let waiters = grantWaiters
        grantWaiters = [:]
        let pairingWaiters = pairRelayWaiters
        pairRelayWaiters = [:]
        pairRelayReservations.removeAll()
        for waiter in waiters.values {
            waiter.continuation.resume(throwing: error)
        }
        for waiter in pairingWaiters.values {
            waiter.continuation.resume(throwing: error)
        }
    }

    private func startReadLoop() {
        readTask?.cancel()
        readTask = Task { await self.readLoopSupervisor() }
    }

    // MARK: - Hello handshake

    private func readHelloChallenge(from stream: any FedWebSocketStream) async throws -> RdvHelloChallenge {
        while true {
            guard let message = try await stream.receive() else {
                throw FedRendezvousError.closedBeforeHelloChallenge
            }
            guard case .text(let text) = message else { continue }
            let object = try Self.parseObject(text)
            guard case .string(let type)? = object["type"] else { throw FedRendezvousError.malformedMessage }
            switch type {
            case "hello_challenge":
                return try RdvHelloChallenge.decode(object)
            case "refusal":
                throw FedRendezvousError.refused(try RdvRefusal.decode(object))
            default:
                // Ignore unexpected pre-hello frames (forward-compat).
                continue
            }
        }
    }

    private func sendHello(answering challenge: RdvHelloChallenge, on stream: any FedWebSocketStream) async throws {
        // The hello PoP context (docs/rdv-wire.md §2.3): all fields required, all
        // strings. The domain tag binds this proof to the control-WS hello surface.
        let context: [String: String] = [
            "domain": "rdv-v1/hello",
            "account_id": configuration.identity.accountId,
            "token_id": configuration.identity.tokenId,
            "token_version": configuration.identity.tokenVersion,
            "challenge_id": challenge.challengeId,
            "nonce": challenge.nonce,
            "server_eph_x25519_pubkey": challenge.serverEphX25519Pubkey,
            "x25519_pubkey_hex": configuration.identity.x25519Key.publicKey.lowercaseHex,
        ]
        let proof = try FedDualPoP(
            context: context,
            ed25519PrivateKey: configuration.identity.ed25519PrivateKey,
            x25519Key: configuration.identity.x25519Key,
            serverEphemeralX25519PublicKey: Data(hex: challenge.serverEphX25519Pubkey)
        )
        // hello consumes per-session seq "1".
        let hello = RdvHello(
            seq: "1",
            challengeId: challenge.challengeId,
            ed25519SigHex: proof.ed25519Signature.lowercaseHex,
            x25519ProofHex: proof.x25519Proof.lowercaseHex
        )
        try await stream.send(.text(try hello.encode()))
        sessionSeq = 1
    }

    /// Read post-hello frames until the signed registry_snapshot barrier lands and
    /// is applied as truth. The barrier is always the first server_seq frame the
    /// server sends after hello (§4 client cursor); anything signed before it is a
    /// protocol violation.
    private func awaitBarrier(on stream: any FedWebSocketStream) async throws {
        while true {
            guard let message = try await stream.receive() else {
                throw FedRendezvousError.closedBeforeBarrier
            }
            try requireActiveAccount()
            guard case .text(let text) = message else { continue }
            let object = try Self.parseObject(text)
            guard case .string(let type)? = object["type"] else { throw FedRendezvousError.malformedMessage }
            guard type == "signed" else { continue }
            let envelope = try RdvSignedEnvelope.decode(object)
            try verifier.verify(envelope) // key_id pin + signature; lockout throws
            let payload = try RdvSignedPayload.decode(envelope.payload)
            guard case .registrySnapshot(let snapshot) = payload else {
                throw FedRendezvousError.barrierViolation
            }
            applySnapshot(snapshot)
            return
        }
    }

    // MARK: - Post-barrier read loop

    private enum ReadLoopOutcome {
        case needsResync
        case lockout
        case closed
    }

    private func readLoopSupervisor() async {
        while !Task.isCancelled {
            let outcome = await runReadLoop()
            guard state != .accountDeleted else { return }
            let currentStream = stream
            stream = nil
            endRelayGrantWaits()
            if let currentStream { await currentStream.close() }
            guard state != .accountDeleted else { return }
            switch outcome {
            case .needsResync:
                resyncCount += 1
                state = .resyncing
                do {
                    try await waitBeforeResync()
                    try await establishSession()
                } catch {
                    return
                }
            case .lockout:
                if let lockoutError {
                    state = .lockout(lockoutError)
                } else {
                    state = .disconnected
                }
                return
            case .closed:
                state = .disconnected
                return
            }
        }
    }

    /// A fresh session repairs a gap, so the first one comes at once. But if what
    /// this build can't read waits in every session, each of them ends the same
    /// way within a moment. Then every further one waits longer, up to a minute.
    private func waitBeforeResync() async throws {
        let now = clock.nowNanoseconds(), second: UInt64 = 1_000_000_000
        if let sessionBegan, now &- sessionBegan < 60 * second {
            shortSessions += 1
        } else {
            shortSessions = 0
        }
        guard shortSessions > 1 else { return }
        try await clock.sleep(untilNanoseconds: now + min(60, 1 << min(shortSessions - 2, 6)) * second)
    }

    private func runReadLoop() async -> ReadLoopOutcome {
        guard let stream else { return .closed }
        while true {
            let message: FedWebSocketMessage?
            do {
                message = try await stream.receive()
            } catch {
                if FedPushServiceRefusal.isAccountDeleted(error) { await markAccountDeleted() }
                return .closed
            }
            guard state != .accountDeleted else { return .closed }
            guard let message else { return .closed }
            // The control WS is text-only; binary frames belong to the relay pipe.
            guard case .text(let text) = message else { continue }
            if let outcome = await processInbound(text) { return outcome }
        }
    }

    /// Process one inbound text frame. Returns a terminal outcome only when the
    /// stream must stop (resync, lockout); nil means keep reading.
    private func processInbound(_ text: String) async -> ReadLoopOutcome? {
        guard let object = try? Self.parseObject(text) else { return nil }
        guard case .string(let type)? = object["type"] else { return nil }
        switch type {
        case "signed":
            return await processSigned(object)
        case "relay_grant":
            return processRelayGrant(object)
        case "refusal":
            return processRefusal(object)
        default:
            return nil
        }
    }

    /// Handle a plain (unsigned) `relay_grant` control frame (§6.6). The grant
    /// carries a per-recipient `server_seq` and participates in the contiguous
    /// cursor exactly like a signed frame; because it is unsigned, a gap
    /// quarantines by sequence alone (§4 plain-frame rule). Every in-sequence
    /// grant advances the cursor, even when it is refused or has no waiter.
    private func processRelayGrant(_ object: RdvJSONObject) -> ReadLoopOutcome? {
        guard let grant = try? RdvRelayGrant.decode(object) else { return nil }
        if quarantined { return nil }
        switch classifyCursor(grant.serverSeq) {
        case .uninitialized, .dropped:
            return nil
        case .gap:
            return .needsResync
        case .apply:
            deliverRelayGrant(grant)
            advanceCursor()
            return nil
        }
    }

    /// Handle a plain (unsigned) `refusal` control frame (§8.1). A refusal is
    /// dispatched through the same per-recipient queue as signed payloads and
    /// `relay_grant`, so it consumes a `server_seq` from the contiguous space and
    /// must advance the cursor. Skipping it leaves the cursor behind and makes the
    /// NEXT frame read as a gap — and refusals cluster exactly when the network is
    /// already degraded (a dial ladder falling through rungs, rate-limited
    /// requests), so a burst would otherwise turn into a burst of full registry
    /// resyncs over a metered link.
    ///
    /// The cursor is processed BEFORE and INDEPENDENT of any interest in the
    /// refusal's contents: a kind this client ignores still consumed a sequence
    /// number. A replayed refusal after a reconnect classifies as `.dropped` and
    /// must not be surfaced again, or a pending relay_open would complete twice.
    private func processRefusal(_ object: RdvJSONObject) -> ReadLoopOutcome? {
        guard let refusal = try? RdvRefusal.decode(object) else { return nil }
        if quarantined { return nil }
        switch classifyCursor(refusal.serverSeq) {
        case .uninitialized, .dropped:
            return nil
        case .gap:
            return .needsResync
        case .apply:
            lastRefusal = refusal
            if let waiter = pairRelayWaiters.values.first(where: { $0.sequence == refusal.ofSeq && $0.sequence != nil }) {
                endPairRelayWait(waiter.id, .failure(FedRemotePairingError.unavailable))
            }
            advanceCursor()
            return nil
        }
    }

    /// Classify a frame's `server_seq` against the per-recipient contiguous
    /// cursor (§4), recording the drop/gap side effects (counts, quarantine).
    /// `.apply` means act on the frame and then call `advanceCursor()`.
    private enum CursorDisposition {
        case apply, dropped, gap, uninitialized
    }

    private func classifyCursor(_ serverSeq: String) -> CursorDisposition {
        guard let expected = expectedNextSeq else { return .uninitialized }
        guard let seq = try? RdvSessionSequence.parse(serverSeq, field: "server_seq") else { return .uninitialized }
        if seq < expected {
            droppedFrameCount += 1
            return .dropped
        }
        if seq > expected {
            quarantined = true
            gapCount += 1
            return .gap
        }
        return .apply
    }

    private func advanceCursor() {
        if let expected = expectedNextSeq {
            expectedNextSeq = expected + 1
        }
    }

    /// Route an in-sequence grant to a matching pairing waiter first: opener
    /// replies must match its `of_seq`, and unsolicited side-b grants must name
    /// its selected peer. No other side-b grant is redeemable by this dial-only
    /// SDK. An ordinary side-a grant can only answer a pending open.
    private func deliverRelayGrant(_ grant: RdvRelayGrant) {
        relayGrantCount += 1
        if let waiter = pairRelayWaiters.values.first(where: {
            $0.peer == grant.peer && $0.sequence == grant.ofSeq && grant.side == ($0.sequence == nil ? .b : .a)
        }) {
            endPairRelayWait(waiter.id, .success(grant))
            return
        }
        if grant.side == .b, grant.ofSeq == nil, var reservation = pairRelayReservations[grant.peer] {
            // The target may open its relay before the phone receives the
            // offering computer's accept reply.
            // Hold one grant for that pending start, without redeeming it.
            if reservation.grant == nil {
                reservation.grant = grant
                pairRelayReservations[grant.peer] = reservation
            }
            return
        }
        guard grant.side == .a, let sequence = grant.ofSeq,
              let waiter = grantWaiters[sequence], waiter.peer == grant.peer else { return }
        lastRelayGrant = grant
        endRelayGrantWait(sequence: sequence, id: waiter.id, result: .success(grant))
    }

    private func processSigned(_ object: RdvJSONObject) async -> ReadLoopOutcome? {
        guard let envelope = try? RdvSignedEnvelope.decode(object) else { return nil }

        // key_id pin FIRST: a differing key_id is the account_key_mismatch lockout
        // — stop consuming ALL cloud state for this account (§2.2).
        do {
            try RdvSignedEnvelopeVerifier.verifyKeyId(envelope.keyId, pinned: verifier.pin.keyId)
        } catch let error as RdvSignatureError {
            lockoutError = error
            return .lockout
        } catch {
            return .lockout
        }

        // Verify the signature over the canonical payload. An invalid signature is
        // dropped and counted — never acted on, never advances the cursor.
        do {
            try RdvSignedEnvelopeVerifier.verifySignature(
                payload: envelope.payload,
                signatureHex: envelope.signatureHex,
                publicKey: verifier.pin.ed25519PublicKey
            )
        } catch {
            invalidSignatureCount += 1
            return nil
        }

        // Keep the new notice vocabulary separate from the public payload enum:
        // applications already switch exhaustively over its existing cases.
        if case .string(let type)? = envelope.payload["type"], DeviceApprovalNotice.isNoticeType(type) {
            let notice: DeviceApprovalNotice
            do { notice = try DeviceApprovalNotice.decode(envelope.payload) }
            catch { return skipUnreadableNotice(envelope.payload) }
            return await processDeviceApprovalNotice(notice)
        }
        if case .string(let type)? = envelope.payload["type"], FedAccountDeletionNotice.isNoticeType(type) {
            guard let accept = configuration.accountDeletionNotice else {
                return passOverNotice(envelope.payload)
            }
            guard let notice = try? FedAccountDeletionNotice(envelope.payload) else {
                return skipUnreadableNotice(envelope.payload)
            }
            return await processNotice(notice.serverSeq, accept: { try accept(notice) }, receipt: notice.encodeReceipt)
        }
        if case .string(let type)? = envelope.payload["type"], FedComputerAddedNotice.isNoticeType(type) {
            guard let accept = configuration.computerAddedNotice else {
                return passOverNotice(envelope.payload)
            }
            guard let notice = try? FedComputerAddedNotice(envelope.payload) else {
                return skipUnreadableNotice(envelope.payload)
            }
            return await processNotice(notice.serverSeq, accept: { try accept(notice) }, receipt: notice.encodeReceipt)
        }

        // A notice from before notices had an id can't be acknowledged, so the service sends it with every session.
        if case .string("device_joined")? = envelope.payload["type"], envelope.payload["join_event_id"] == nil {
            return skipUnreadableNotice(envelope.payload)
        }

        // The envelope's signature has already verified, so these bytes genuinely
        // came from the account key: an undecodable payload here is the server
        // speaking a shape this client was never taught, not a forgery.
        //
        // rdv-wire refuses unknown fields by design, which is right for rows
        // carrying identity — but on a REVOCATION that strictness inverts into a
        // liveness hazard: a revocation this client cannot parse is a revocation
        // it never applies. Dropping it silently would leave no trace of the one
        // event whose whole purpose is to be acted on, so it is counted and
        // logged loudly. The drop itself is still correct: acting on a payload
        // this client cannot fully read would be worse than not acting.
        guard let payload = try? RdvSignedPayload.decode(envelope.payload) else {
            undecodablePayloadCount += 1
            payloadLog.error("RDV_VERIFIED_PAYLOAD_UNDECODABLE: a signature-verified payload could not be decoded; this client is behind the server's wire shape and is acting on nothing")
            return nil
        }

        // A VERIFIED registry_snapshot is always authoritative: it resets the
        // cursor, applies as truth, and ends any quarantine — even mid-gap, without
        // a reconnect (§4 verified-snapshot exception).
        if case .registrySnapshot(let snapshot) = payload {
            applySnapshot(snapshot)
            return nil
        }

        // Quarantined after a gap: act on nothing but a verified snapshot.
        if quarantined { return nil }

        // An epoch_push from an older service has no server_seq. It took no number
        // then, so it's applied without touching the cursor.
        guard let seqString = payload.serverSeq else {
            return applyPayload(payload)
        }

        guard let expected = expectedNextSeq else { return nil }
        guard let seq = try? RdvSessionSequence.parse(seqString, field: "server_seq") else { return nil }

        if seq < expected {
            // Regression or duplicate → drop + count, never act.
            droppedFrameCount += 1
            return nil
        }
        if seq > expected {
            // GAP → quarantine and resync (reconnect for a fresh barrier snapshot).
            quarantined = true
            gapCount += 1
            return .needsResync
        }

        // seq == expected: apply and advance the contiguous cursor.
        let outcome = applyPayload(payload)
        if outcome == nil {
            expectedNextSeq = expected + 1
        }
        return outcome
    }

    /// A notice for people that this build can't read, for example with a member
    /// that a newer service added. It costs only itself: it isn't shown and gets
    /// no receipt, so the account sends it again to a build that can read it.
    ///
    /// Payloads that decide access (snapshots, deltas, removals of keys) never
    /// come here. Skipping one of those would leave this device with old access
    /// rules, so an unreadable one still leads to a gap and a fresh snapshot.
    private func skipUnreadableNotice(_ payload: RdvJSONObject) -> ReadLoopOutcome? {
        undecodablePayloadCount += 1
        payloadLog.error("RDV_NOTICE_UNREADABLE: a signed notice has a shape that this build doesn't know; it isn't shown or acknowledged")
        return passOverNotice(payload)
    }

    /// Counts a notice in the account's sequence without acting on it. Otherwise
    /// the next message of any kind would look like a gap and end the connection.
    private func passOverNotice(_ payload: RdvJSONObject) -> ReadLoopOutcome? {
        guard !quarantined, case .string(let serverSeq)? = payload["server_seq"] else { return nil }
        switch classifyCursor(serverSeq) {
        case .gap: return .needsResync
        case .apply: advanceCursor()
        case .dropped, .uninitialized: break
        }
        return nil
    }

    private func processDeviceApprovalNotice(_ notice: DeviceApprovalNotice) async -> ReadLoopOutcome? {
        if quarantined { return nil }
        let disposition = classifyCursor(notice.serverSeq)
        switch disposition {
        case .uninitialized: return nil
        case .gap: return .needsResync
        case .apply, .dropped: break
        }
        guard let handling = configuration.deviceApprovals else {
            unhandledDeviceApprovalNoticeCount += 1
            if !loggedUnhandledDeviceApprovalNotice {
                payloadLog.error("RDV_DEVICE_APPROVAL_NOTICE_UNHANDLED: approval handling is not configured; notices are not presented, recorded or acknowledged in this session")
                loggedUnhandledDeviceApprovalNotice = true
            }
            // Discarding presentation does not discard cursor participation.
            // Leave the server's notice unacknowledged for a configured session.
            if case .apply = disposition { advanceCursor() }
            return nil
        }
        do {
            // With configured handling, the cursor advances only after a durable
            // commit. A same-session duplicate therefore needs just another
            // receipt, not another write. Fresh-sequence replays consult the store.
            if case .apply = disposition {
                try await handling.store.processDeviceApprovalNotice(
                    notice, account: configuration.identity.accountId, nowMS: handling.nowMS(), present: handling.present
                )
            }
            guard let stream else { return .closed }
            sessionSeq += 1
            let ack = try DeviceApprovalNoticeAck(notice: notice, seq: String(sessionSeq))
            try await sendControl(.text(try ack.encode()), on: stream)
            if case .apply = disposition { advanceCursor() }
            return nil
        } catch {
            // Without a durable mark there can be no receipt. A new session
            // replays the server inbox; no client ack outbox is necessary.
            return .closed
        }
    }

    private func processNotice(
        _ serverSeq: String, accept: @Sendable () throws -> Void, receipt: (_ seq: String) throws -> String
    ) async -> ReadLoopOutcome? {
        guard !quarantined, let stream else { return nil }
        let disposition = classifyCursor(serverSeq)
        do {
            switch disposition {
            case .uninitialized: return nil
            case .gap: return .needsResync
            case .apply: try accept()
            case .dropped: break
            }
            // Like approval receipts, a duplicate uses a fresh client seq; no
            // receipt outbox is needed because the service replays after the barrier.
            sessionSeq += 1
            try await sendControl(.text(try receipt(String(sessionSeq))), on: stream)
            if case .apply = disposition { advanceCursor() }
            return nil
        } catch {
            return .closed
        }
    }

    /// Apply a verified, in-sequence signed payload to local state. Returns
    /// `.needsResync` only for `resync_required`; nil otherwise.
    private func applyPayload(_ payload: RdvSignedPayload) -> ReadLoopOutcome? {
        switch payload {
        case .registrySnapshot(let snapshot):
            applySnapshot(snapshot)
            return nil
        case .registryDelta(let delta):
            applyDelta(delta)
            return nil
        case .deviceJoined(let notice):
            // NOTICE-ONLY: surface the un-dismissible join notice; never overwrite
            // registry truth from it (§5.5 rematerialized-notice rule).
            joinNotices.append(notice)
            return nil
        case .deviceJoinedReceipt(let receipt):
            lastJoinReceipt = receipt
            return nil
        case .tombstone(let tombstone):
            tombstones.append(tombstone)
            let key = Self.mirrorKey(tombstone.x25519PubkeyHex)
            if let row = mirror[key], !tombstone.isSuperseded(by: row) { mirror[key] = nil }
            return nil
        case .resyncRequired:
            quarantined = true
            return .needsResync
        case .epochPush(let push):
            // An epoch_push is a MEMBERSHIP REVOCATION for the receiving
            // device's own org — NOT a peer-registry change. This
            // client (the phone) is a statically-paired Local(Verified) peer
            // with NO org membership, so every epoch push names an org it is
            // not a member of: a logged no-op. Receipt is NEVER grounds to
            // widen, reset, or refresh local trust.
            epochPushes.append(push)
            // SEAM — org-membership hard-stop (NOT implemented): if/when this
            // client gains org membership, THIS is the point that must hard-stop
            // its own sessions when `push.org` / `push.account` match its own
            // membership (the Mac daemon drains and fences live sessions here).
            // Until then there is no membership to revoke, so this stays a no-op.
            epochPushLog.notice("RDV_EPOCH_PUSH_NOOP org=\(push.org, privacy: .public) account=\(push.account, privacy: .public) new_epoch=\(push.newEpoch, privacy: .public) reason=\(push.reason.rawValue, privacy: .public): no membership in this org; logged no-op, no trust change")
            return nil
        }
    }

    // MARK: - Mirror mutation

    // Mirror keys are lowercase hex by WIRE GUARANTEE: the rendezvous worker's
    // requireHex refuses uppercase at every enrollment route (protocol.ts
    // HEX_RE = /^[0-9a-f]+$/) and registry rows echo the stored, validated key
    // verbatim. The lowercasing below is therefore a NO-OP for conforming
    // servers — it exists so that a future server-side regression (or a
    // non-conforming test double) degrades to a still-correct lookup instead
    // of a silent per-consumer key mismatch, which renders as "0 candidates"
    // and is byte-identical to a peer that publishes nothing.
    private static func mirrorKey(_ pubkeyHex: String) -> String {
        pubkeyHex.lowercased()
    }

    /// Apply the barrier snapshot as truth: it supersedes the entire prior mirror.
    private func applySnapshot(_ snapshot: RdvRegistrySnapshot) {
        var next: [String: RdvRegistryRow] = [:]
        for device in snapshot.devices {
            next[Self.mirrorKey(device.x25519PubkeyHex)] = device
        }
        mirror = next
        if let seq = try? RdvSessionSequence.parse(snapshot.serverSeq, field: "server_seq") {
            expectedNextSeq = seq + 1
        }
        quarantined = false
    }

    private func applyDelta(_ delta: RdvRegistryDelta) {
        switch delta.change {
        case .removed:
            mirror[Self.mirrorKey(delta.device.x25519PubkeyHex)] = nil
        case .added, .updated, .online, .offline:
            mirror[Self.mirrorKey(delta.device.x25519PubkeyHex)] = delta.device
        }
    }

    // MARK: - Candidate mirror query (read by the dial ladder built on this client)

    /// The current candidates for a peer by its X25519 pubkey hex, or nil if the
    /// peer is not in the mirror. This is the query the dial ladder (built on this
    /// client) uses to find a peer's reachability candidates.
    ///
    /// nil and `[]` are DIFFERENT answers and callers must not collapse them:
    /// nil = the peer is not in the mirror at all (unknown key, or no snapshot
    /// yet) — a lookup/identity problem; `[]` = the peer IS known and its row
    /// holds zero candidates — a publication problem. Rendering both as
    /// "0 candidates" sent a live incident to two wrong components before the
    /// distinction was surfaced.
    public func candidates(forPubkey pubkey: String) -> [RdvCandidate]? {
        mirror[Self.mirrorKey(pubkey)]?.candidates
    }

    /// The full registry row for a peer by its X25519 pubkey hex.
    public func deviceRow(forPubkey pubkey: String) -> RdvRegistryRow? {
        mirror[Self.mirrorKey(pubkey)]
    }

    /// A snapshot of the whole mirror (every account device's registry row).
    public func currentMirror() -> [RdvRegistryRow] {
        Array(mirror.values)
    }

    public var isReady: Bool {
        state == .ready
    }

    // MARK: - Relay signaling (relay_open / relay_grant)

    /// Send `relay_open` and await its matching side-a grant. The dial ladder
    /// only calls this for the peer with the lexicographically lower X25519
    /// public key. The caller supplies a new 16-byte hex nonce for each open.
    /// Cancellation abandons the open; `relayGrantSessionEnded` means the
    /// control session ended before the grant.
    public func openRelayAndAwaitGrant(to peerPubkey: String, nonce: String) async throws -> RdvRelayGrant {
        try requireActiveAccount()
        try Task.checkCancellation()
        guard state == .ready, let stream else { throw FedRendezvousError.relayOpenRequiresReady }
        sessionSeq += 1
        let open = RdvRelayOpen(seq: String(sessionSeq), to: peerPubkey, nonce: nonce)
        let message = FedWebSocketMessage.text(try open.encode())
        let id = UUID()
        let grant: RdvRelayGrant = try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                guard !Task.isCancelled else {
                    continuation.resume(throwing: CancellationError())
                    return
                }
                // The server can reply before send finishes, so install the
                // waiter before handing the open to the WebSocket.
                grantWaiters[open.seq] = RelayWaiter(id: id, peer: peerPubkey, continuation: continuation)
                Task {
                    guard grantWaiters[open.seq]?.id == id else { return }
                    do { try await sendControl(message, on: stream) }
                    catch { endRelayGrantWait(sequence: open.seq, id: id, result: .failure(error)) }
                }
            }
        } onCancel: {
            Task { await self.endRelayGrantWait(sequence: open.seq, id: id, result: .failure(CancellationError())) }
        }
        try Task.checkCancellation()
        try requireActiveAccount()
        return grant
    }

    private func endRelayGrantWait(sequence: String, id: UUID, result: Result<RdvRelayGrant, Error>) {
        // Cancellation or send failure can arrive after a reconnect has reused
        // the same sequence. Only the original open's waiter may be resumed.
        guard grantWaiters[sequence]?.id == id else { return }
        grantWaiters.removeValue(forKey: sequence)?.continuation.resume(with: result)
    }

    func remotePairIdentity() -> FedRendezvousIdentity { configuration.identity }

    func admitRemotePairHandshake(target: Data, now: UInt64) throws {
        try requireActiveAccount()
        // fed-wire §3.10 “Admission, ownership and consume” imports §3.4:
        // 6 message-1 trials/minute (burst 12), before DH, and 32 half-opens.
        // A relay hides the source IP; use the lower-key opener named by the
        // grant. Keep the budget here so a new pairing start cannot reset it.
        let cost: UInt64 = 10_000_000_000
        let burst = 12 * cost
        guard pairHandshakesInProgress < 32 else { throw FedRemotePairingError.unavailable }
        pairHandshakeBudgets = pairHandshakeBudgets.filter { _, budget in
            now < budget.lastUpdate || now - budget.lastUpdate < burst
        }
        let previous = pairHandshakeBudgets[target]
        let elapsed = previous.map { now >= $0.lastUpdate ? now - $0.lastUpdate : 0 } ?? 0
        let credit = min(burst, (previous?.credit ?? burst) + min(burst, elapsed))
        guard credit >= cost else { throw FedRemotePairingError.unavailable }
        pairHandshakeBudgets[target] = PairHandshakeBudget(lastUpdate: now, credit: credit - cost)
        pairHandshakesInProgress += 1
    }

    func finishRemotePairHandshake() { pairHandshakesInProgress -= 1 }

    func remotePairTarget(_ key: Data) throws -> RdvRegistryRow {
        try requireActiveAccount()
        guard state == .ready, !quarantined else { throw FedRemotePairingError.unavailable }
        guard let row = deviceRow(forPubkey: key.lowercaseHex), row.servesFed,
              ["macos", "windows", "linux"].contains(row.platform) else { throw FedRemotePairingError.invalidTarget }
        return row
    }

    func remotePairTargets(_ keys: [Data]) throws -> [Data: RdvRegistryRow] {
        try requireActiveAccount()
        guard state == .ready, !quarantined else { throw FedRemotePairingError.unavailable }
        return Dictionary(uniqueKeysWithValues: keys.compactMap { key in
            (try? remotePairTarget(key)).map { (key, $0) }
        })
    }

    func reserveRemotePairRelays(_ targets: [Data], owner: UUID) throws {
        try requireActiveAccount()
        guard state == .ready, !quarantined else { throw FedRemotePairingError.unavailable }
        let device = configuration.identity.x25519Key.publicKey
        let peers = targets.filter { $0.lexicographicallyPrecedes(device) }.map(\.lowercaseHex)
        guard peers.allSatisfy({ peer in
            pairRelayReservations[peer] == nil && !pairRelayWaiters.values.contains { $0.peer == peer }
        }) else { throw FedRemotePairingError.unavailable }
        for peer in peers { pairRelayReservations[peer] = PairRelayReservation(owner: owner) }
    }

    func releaseRemotePairRelays(owner: UUID, target: Data? = nil) {
        if let target {
            let peer = target.lowercaseHex
            if pairRelayReservations[peer]?.owner == owner { pairRelayReservations[peer] = nil }
        } else {
            pairRelayReservations = pairRelayReservations.filter { $0.value.owner != owner }
        }
    }

    func remotePairRelay(
        peer: String, openNonce: String?, clock: any FedMonotonicClock, timeout: Duration, reservation: UUID? = nil
    ) async throws -> (FedRelayCandidate, Data) {
        try requireActiveAccount()
        let id = UUID()
        guard let peerKey = FedRemotePairCodec.hex(peer, count: 32),
              let mode = try? FedRemotePairMode.relay(device: configuration.identity.x25519Key.publicKey, target: peerKey),
              (openNonce != nil) == (mode == .deviceRelay) else { throw FedRemotePairingError.invalidTarget }
        guard state == .ready, !quarantined, let stream,
               !pairRelayWaiters.values.contains(where: { $0.peer == peer }) else { throw FedRemotePairingError.unavailable }
        let held = pairRelayReservations[peer]
        guard held?.owner == reservation else { throw FedRemotePairingError.unavailable }
        pairRelayReservations[peer]?.grant = nil
        let open: RdvRelayOpen?
        if let openNonce {
            sessionSeq += 1
            open = RdvRelayOpen(seq: String(sessionSeq), to: peer, nonce: openNonce)
        } else {
            open = nil
        }
        let deadline = clock.nowNanoseconds().addingReportingOverflow(fedDurationNanoseconds(timeout))
        let timer = Task {
            do {
                try await clock.sleep(untilNanoseconds: deadline.overflow ? UInt64.max : deadline.partialValue)
                endPairRelayWait(id, .failure(FedRemotePairingError.unavailable))
            } catch { }
        }
        defer { timer.cancel() }
        let grant: RdvRelayGrant = try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<RdvRelayGrant, Error>) in
                guard !Task.isCancelled else { continuation.resume(throwing: CancellationError()); return }
                if let grant = held?.grant, let expiry = UInt64(grant.expiresAtMs),
                   expiry > UInt64(Date().timeIntervalSince1970 * 1_000) {
                    continuation.resume(returning: grant)
                    return
                }
                pairRelayWaiters[id] = PairRelayWaiter(id: id, peer: peer, sequence: open?.seq, continuation: continuation)
                if let open {
                    Task {
                        do { try await sendControl(.text(try open.encode()), on: stream) }
                        catch { endPairRelayWait(id, .failure(error)) }
                    }
                }
            }
        } onCancel: {
            Task { await self.endPairRelayWait(id, .failure(CancellationError())) }
        }
        try Task.checkCancellation()
        let now = UInt64(Date().timeIntervalSince1970 * 1_000)
        try redeemRelayGrant(grant, nowMs: now)
        let identity = configuration.identity
        let pin = configuration.signingKeyPin
        guard let url = URL(string: grant.relayURL), let version = UInt64(identity.tokenVersion),
              let expiry = UInt64(grant.expiresAtMs), expiry > now else { throw FedRemotePairingError.unavailable }
        let candidate = try FedRelayCandidate(candidateID: grant.pipeID, relayURL: url,
            pipeToken: Data(grant.pipeToken.utf8), accountID: identity.accountId, pipeID: grant.pipeID, side: grant.side,
            tokenVersion: version, accountSigningPublicKey: pin.ed25519PublicKey.rawRepresentation, accountKeyID: pin.keyId,
            peerBarrierTimeout: .milliseconds(Int64(min(expiry - now, 60_000))), peerBarrierDeadlineEpochMs: expiry)
        return (try bindRelay(candidate), identity.ed25519PrivateKey.rawRepresentation)
    }

    private func endPairRelayWait(_ id: UUID, _ result: Result<RdvRelayGrant, Error>) {
        pairRelayWaiters.removeValue(forKey: id)?.continuation.resume(with: result)
    }

    /// Validate and record redemption of `grant` at wall-clock `nowMs`
    /// (server-authoritative time, §1.2). Enforces grant single-use and the
    /// redemption-TTL expiry: a reused grant throws `alreadyRedeemed` and is
    /// never retried; an expired grant (zero remaining ms) throws `expired`.
    public func redeemRelayGrant(_ grant: RdvRelayGrant, nowMs: UInt64) throws {
        try requireActiveAccount()
        try grantLedger.redeem(grant: grant, nowMs: nowMs)
    }

    /// Bind an app-supplied pipe to this enrollment so a relay can report 4011
    /// back to the control client and cannot open after that client signs out.
    public func bindRelay(_ candidate: FedRelayCandidate) throws -> FedRelayCandidate {
        try requireActiveAccount()
        guard candidate.accountID == configuration.identity.accountId,
              candidate.tokenVersion == UInt64(configuration.identity.tokenVersion),
              candidate.accountKeyID == configuration.signingKeyPin.keyId,
              candidate.accountSigningPublicKey == configuration.signingKeyPin.ed25519PublicKey.rawRepresentation,
              candidate.accountBinding?.client === self || candidate.accountBinding == nil
        else { throw FedFailure.invalidProfile(field: "relay enrollment") }
        var bound = candidate
        bound.accountBinding = FedRelayAccountBinding(client: self)
        return bound
    }

    /// Bind a pipe used directly with `FedRelayRecordCarrier`.
    public func bindRelay(_ material: FedRelayMaterial) throws -> FedRelayMaterial {
        try requireActiveAccount()
        guard material.accountID == configuration.identity.accountId,
              material.tokenVersion == UInt64(configuration.identity.tokenVersion),
              material.x25519Key.publicKey == configuration.identity.x25519Key.publicKey,
              material.ed25519Key.publicKey.rawRepresentation == configuration.identity.ed25519PrivateKey.publicKey.rawRepresentation,
              material.accountBinding?.client === self || material.accountBinding == nil
        else { throw FedFailure.invalidProfile(field: "relay enrollment") }
        var bound = material
        bound.accountBinding = FedRelayAccountBinding(client: self)
        return bound
    }

    /// Whether a pipe has already been redeemed on this device (single-use).
    public func isGrantRedeemed(pipeID: String) -> Bool {
        grantLedger.isRedeemed(pipeID: pipeID)
    }

    /// True once the client has entered the fatal §2.2 account_key_mismatch
    /// lockout (a signed envelope arrived with a key_id differing from the pin).
    public var isLockedOut: Bool {
        if case .lockout = state { return true }
        return false
    }

    // MARK: - Helpers

    private func sendControl(_ message: FedWebSocketMessage, on stream: any FedWebSocketStream) async throws {
        try requireActiveAccount()
        do { try await stream.send(message) }
        catch {
            if FedPushServiceRefusal.isAccountDeleted(error) { await markAccountDeleted() }
            try requireActiveAccount()
            throw error
        }
    }

    // URLSession reports the upgrade status but drops the body. A single
    // authenticated read distinguishes deletion from other HTTP 403 refusals.
    private static func deletionReader(for configuration: Configuration) -> @Sendable () async -> (Int, Data)? {
        let url = configuration.controlURL
        let token = configuration.identity.deviceToken
        return { await readDeletion(controlURL: url, bearerToken: token) }
    }

    private static func readDeletion(controlURL: URL, bearerToken: String) async -> (Int, Data)? {
        guard var url = URLComponents(url: controlURL, resolvingAgainstBaseURL: false), url.scheme == "wss" else {
            return nil
        }
        url.scheme = "https"
        url.path = FedAccountDeletionRequest.read.path
        url.query = nil
        url.fragment = nil
        guard let endpoint = url.url else { return nil }
        var request = URLRequest(url: endpoint)
        request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        let configuration = URLSessionConfiguration.ephemeral
        configuration.timeoutIntervalForResource = FedURLSessionWebSocketStream.defaultUpgradeTimeout
        let session = URLSession(configuration: configuration)
        defer { session.finishTasksAndInvalidate() }
        guard let (body, response) = try? await session.data(for: request, delegate: NoDeletionConfirmationRedirects()),
              let response = response as? HTTPURLResponse else { return nil }
        return (response.statusCode, body)
    }

    private static func parseObject(_ text: String) throws -> RdvJSONObject {
        try RdvJSONValue.parseObject(Data(text.utf8))
    }
}

private final class NoDeletionConfirmationRedirects: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping @Sendable (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}
