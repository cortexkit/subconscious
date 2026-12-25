import Foundation

public struct FedShareCallResult: Sendable, Equatable {
    public let shareID: String
    public let claim: UInt64?
    public let outcome: FedShareOutcome
}

public struct FedShareSessionReport: Sendable, Equatable {
    public let calls: [FedShareCallResult]
    /// Includes unrecognized bye codes verbatim, without granting fallback.
    public let byeCode: String?
    public var knownByeCode: FedShareByeCode? { byeCode.flatMap(FedShareByeCode.init(rawValue:)) }
    /// The computer did not advertise share-v1; no connection was attempted.
    public let notSupportedByComputer: Bool
    /// Whether the session's keys also came from the quantum-safe exchange
    /// (ML-KEM-768). False if no session got ready.
    public let hasQuantumSafeLink: Bool

    init(calls: [FedShareCallResult], byeCode: String?, notSupportedByComputer: Bool = false,
         hasQuantumSafeLink: Bool = false) {
        self.calls = calls
        self.byeCode = byeCode
        self.notSupportedByComputer = notSupportedByComputer
        self.hasQuantumSafeLink = hasQuantumSafeLink
    }
}

/// Short-lived direct-only share origin. This never touches SubcFedClient's
/// ordinary session, origin store, rendezvous control socket, or relay grants.
/// Both processes use the same Keychain identity and App Group share ledger.
public struct FedShareClient: Sendable {
    typealias Dial = @Sendable (FedPeerCandidate, Data, Data) async throws -> any FedSessionByteTransport
    private enum Dialer: Sendable {
        case network(FedNetworkDialFactory, any FedNoiseEntropy)
        case injected(Dial)
    }
    let keyStore: any FedPrivateKeyStore
    let ledger: FedShareLedger
    let policy: FedHelloPolicy
    let dialPolicy: FedDialPolicy
    let clock: any FedMonotonicClock
    private let dialer: Dialer
    private let observedNetwork: SubcFedClient.ObservedNetworkProvider
    // Lets tests advance the clock after an outcome is durably recorded.
    private let didRecord: (@Sendable () -> Void)?
    /// How this side answers the computer's quantum-safe offer.
    var link = FedLinkSupport()

    /// Uses a fresh local subnet snapshot for each dial unless `observedNetwork`
    /// supplies one, for example from the same provider as the main session.
    public init(keyStore: any FedPrivateKeyStore, ledger: FedShareLedger,
                helloPolicy: FedHelloPolicy, dialPolicy: FedDialPolicy = FedDialPolicy(),
                clock: any FedMonotonicClock = SystemFedMonotonicClock(),
                entropy: any FedNoiseEntropy = SystemFedNoiseEntropy(),
                observedNetwork: SubcFedClient.ObservedNetworkProvider? = nil) {
        self.init(keyStore: keyStore, ledger: ledger, helloPolicy: helloPolicy, dialPolicy: dialPolicy, clock: clock,
                  entropy: entropy, observedNetwork: observedNetwork ?? { .localInterfaces() }, networkFactory: .init())
    }

    init(keyStore: any FedPrivateKeyStore, ledger: FedShareLedger, helloPolicy: FedHelloPolicy,
         dialPolicy: FedDialPolicy = FedDialPolicy(), clock: any FedMonotonicClock = SystemFedMonotonicClock(),
         entropy: any FedNoiseEntropy = SystemFedNoiseEntropy(),
         observedNetwork: @escaping SubcFedClient.ObservedNetworkProvider, networkFactory: FedNetworkDialFactory) {
        self.keyStore = keyStore; self.ledger = ledger; self.policy = helloPolicy
        self.dialPolicy = dialPolicy; self.clock = clock; self.observedNetwork = observedNetwork
        self.dialer = .network(networkFactory, entropy)
        self.didRecord = nil
        self.link.kem = networkFactory.linkKEM
        self.link.entropy = entropy
    }

    init(keyStore: any FedPrivateKeyStore, ledger: FedShareLedger, helloPolicy: FedHelloPolicy,
         dialPolicy: FedDialPolicy = FedDialPolicy(), clock: any FedMonotonicClock = SystemFedMonotonicClock(),
         observedNetwork: @escaping SubcFedClient.ObservedNetworkProvider = { .init() },
         didRecord: (@Sendable () -> Void)? = nil,
         dial: @escaping Dial) {
        self.keyStore = keyStore; self.ledger = ledger; self.policy = helloPolicy
        self.dialPolicy = dialPolicy; self.clock = clock; self.observedNetwork = observedNetwork
        self.dialer = .injected(dial)
        self.didRecord = didRecord
    }

    /// Requests beyond the negotiated session budget are left unattempted. Once
    /// an id has a durable ledger mark binding its request, keys and epoch, it
    /// remains share-only even if discovery is stale or a connection never gets ready.
    /// Storage failure throws rather than returning an unsafe fallback outcome.
    public func send(_ requests: [FedShareRequest], to computer: FedShareDirectoryEntry) async throws -> FedShareSessionReport {
        guard Set(requests.map(\.shareID)).count == requests.count else { throw FedShareError.invalidRequest }
        let expired = try await FedShareFiles.perform {
            try ledger.withLedgerLock { transaction in
                guard try requests.allSatisfy({ try transaction.uploadOwner(of: $0.shareID) == nil }) else {
                    throw FedShareError.invalidRequest
                }
                return try Set(requests.filter {
                    try transaction.isExpired($0.shareID) || ($0.framed && transaction.uploadHorizonPassed($0.shareID))
                }.map(\.shareID))
            }
        }
        let report = try await sendRecent(requests.filter { !expired.contains($0.shareID) }, to: computer)
        let recent = Dictionary(uniqueKeysWithValues: report.calls.map { ($0.shareID, $0) })
        return FedShareSessionReport(calls: requests.map {
            recent[$0.shareID] ?? FedShareCallResult(shareID: $0.shareID, claim: nil, outcome: FedShareOutcome(.unknown))
        }, byeCode: report.byeCode, notSupportedByComputer: report.notSupportedByComputer,
           hasQuantumSafeLink: report.hasQuantumSafeLink)
    }

    private func sendRecent(_ requests: [FedShareRequest], to computer: FedShareDirectoryEntry) async throws -> FedShareSessionReport {
        if requests.isEmpty { return FedShareSessionReport(calls: [], byeCode: nil) }
        let privateKey = try await keyStore.staticPrivateKey()
        let ownKey = try FedNoiseKeyPair(privateKey: privateKey).publicKey
        guard computer.advertisedShareV1, ownKey == computer.ownPublicKey else {
            return FedShareSessionReport(calls: try await unattempted(requests, code: nil,
                bindingChanged: ownKey != computer.ownPublicKey),
                byeCode: nil, notSupportedByComputer: !computer.advertisedShareV1)
        }
        let (connection, remote): (FedShareConnection, FedShareRemote)
        do {
            (connection, remote) = try await openShare(to: computer, privateKey: privateKey, reportProtocolViolation: true)
        } catch let failure as FedShareDialFailed {
            return FedShareSessionReport(calls: try await unattempted(requests, code: failure.bye?.code), byeCode: failure.bye?.code)
        }
        return try await withTaskCancellationHandler {
            do {
                let report = try await exchange(requests, computer: computer, ownKey: ownKey, connection: connection, remote: remote)
                await connection.close()
                return report
            } catch {
                await connection.close()
                throw error
            }
        } onCancel: { Task { await connection.close() } }
    }

    // Retry only before share_ready: no request or ledger mark belongs to a
    // failed connection yet. The directory contains no relay candidates.
    func openShare(to computer: FedShareDirectoryEntry, privateKey: Data, reportProtocolViolation: Bool = false)
        async throws -> (FedShareConnection, FedShareRemote) {
        let snapshot = await observedNetwork()
        let candidates = computer.lanCandidates.map(FedPeerCandidate.lanDirect)
            + computer.publicCandidates.map(FedPeerCandidate.publicDirect)
        // send and sendUpload check the paired directory entry's binding to our
        // local key before dialing its pinned peer key.
        var remaining = candidates.indices.filter {
            candidates[$0].directHygieneRejection(peerVerified: true, snapshot: snapshot) == nil
        }
        var failures: [Int: CandidateFailure] = [:]
        var bye: ShareClose?
        while !remaining.isEmpty {
            try Task.checkCancellation()
            let index: Int
            let transport: any FedSessionByteTransport
            switch dialer {
            case .network(let factory, let entropy):
                let result = try await factory.raceDirect(remaining.map { candidates[$0] }, clock: clock, policy: dialPolicy)
                for (offset, failure) in result.failures { failures[remaining[offset]] = failure }
                guard let winner = result.winner else {
                    remaining.removeAll()
                    continue
                }
                index = remaining.remove(at: winner.index)
                remaining.removeAll { failures[$0] != nil }
                do {
                    transport = try await factory.dialShare(carrier: winner.carrier, privateKey: privateKey,
                        responderKey: computer.publicKey, clock: clock, policy: dialPolicy, entropy: entropy)
                } catch is CancellationError {
                    throw CancellationError()
                } catch {
                    failures[index] = shareCandidateFailure(candidates[index], stage: .noiseHandshake, error: error)
                    continue
                }
            case .injected(let dial):
                index = remaining.removeFirst()
                do { transport = try await dial(candidates[index], privateKey, computer.publicKey) }
                catch is CancellationError { throw CancellationError() }
                catch {
                    failures[index] = shareCandidateFailure(candidates[index], stage: .carrierConnect, error: error)
                    continue
                }
            }
            let connection = FedShareConnection(transport: transport, maximumBodyBytes: UInt32(policy.maxBodyBytes), clock: clock)
            do {
                let remote = try await withTaskCancellationHandler {
                    try Task.checkCancellation()
                    return try await negotiate(computer: computer, connection: connection)
                } onCancel: { Task { await connection.close() } }
                try Task.checkCancellation()
                return (connection, remote)
            } catch {
                if Task.isCancelled || error is CancellationError {
                    await connection.close()
                    throw CancellationError()
                }
                let byeCode = shareCloseCode(error)
                bye = ShareClose(code: byeCode)
                if reportProtocolViolation && byeCode == "fed_protocol_violation" {
                    await connection.sayGoodbyeBeforeReady("fed_protocol_violation")
                }
                await connection.close()
                // Another address cannot cure an authenticated refusal or a
                // malformed hello. Only a transport loss before readiness can.
                switch error {
                case FedFailure.disconnected, FedNoiseError.transportClosed, FedCarrierError.carrierClosed,
                     FedDeadlineError.timedOut(.fedNegotiation), FedCarrierError.timeout(.fedNegotiation):
                    break
                default:
                    throw FedShareDialFailed.refused(ShareClose(code: byeCode))
                }
                failures[index] = shareCandidateFailure(candidates[index], stage: .fedNegotiation, error: error)
            }
        }
        try Task.checkCancellation()
        let ordered = candidates.indices.compactMap { failures[$0] }
        throw FedShareDialFailed.candidates(ordered.isEmpty ? .noEligibleCandidates([]) : .allCandidatesFailed(ordered), bye)
    }

    private func shareCandidateFailure(_ candidate: FedPeerCandidate, stage: FedCandidateStage, error: Error) -> CandidateFailure {
        let id = candidate.candidateID
        let reason = fedCandidateFailure(candidateID: id, stage: stage, error: error) ?? .transport(.otherTransport)
        return CandidateFailure(candidateID: id, stage: stage, reason: reason)
    }

    private func unattempted(_ requests: [FedShareRequest], code: String?, bindingChanged: Bool = false) async throws -> [FedShareCallResult] {
        try await FedShareFiles.perform {
            try requests.map { try unattempted($0, code: code, bindingChanged: bindingChanged) }
        }
    }

    private func unattempted(_ request: FedShareRequest, code: String?, bindingChanged: Bool = false) throws -> FedShareCallResult {
        try ledger.withLedgerLock { transaction in
            if try transaction.isExpired(request.shareID) || (request.framed && transaction.uploadHorizonPassed(request.shareID)) {
                return FedShareCallResult(shareID: request.shareID, claim: nil, outcome: FedShareOutcome(.unknown))
            }
            if try transaction.entry(shareID: request.shareID)?.moved == true {
                return FedShareCallResult(shareID: request.shareID, claim: nil, outcome: FedShareOutcome(.discarded))
            }
            if try !transaction.mayReplay(request.shareID, nowNanoseconds: clock.nowNanoseconds()) {
                if bindingChanged { try transaction.blockRetries(request.shareID) }
                return FedShareCallResult(shareID: request.shareID, claim: nil, outcome: FedShareOutcome(.unknown))
            }
            let claim = try transaction.claim(request.shareID)
            let marked = try transaction.entry(shareID: request.shareID)?.mark != nil
            if marked && bindingChanged { try transaction.blockRetries(request.shareID) }
            let outcome = try transaction.record(FedShareOutcome(marked ? .unknown : .outbox, code: code),
                                                 shareID: request.shareID, claim: claim)
            return FedShareCallResult(shareID: request.shareID, claim: claim, outcome: outcome)
        }
    }

    private func exchange(_ requests: [FedShareRequest], computer: FedShareDirectoryEntry, ownKey: Data,
                          connection: FedShareConnection, remote: FedShareRemote) async throws -> FedShareSessionReport {
        let runner = FedStageDeadlineRunner(clock: clock)
        var calls: [FedShareCallResult] = []
        var byeCode: String?
        var budget = FedShareBudget(remote: remote)
        for request in requests {
            if !budget.canSend(bodyBytes: request.body.count, now: clock.nowNanoseconds()) {
                break
            }
            try Task.checkCancellation()
            if request.framed && !remote.v2 {
                calls.append(try await unattempted([request], code: nil)[0])
                continue
            }
            try request.checkLimits(computer: computer, maximumBodyBytes: remote.maximum, requireDeclaration: false)
            let bytes = try FedFrameCodec.encode(request.frame, negotiatedMaximumBodyLength: remote.maximum,
                                                  negotiatedFeatures: remote.features)
            let prepared: (UInt64?, FedShareOutcome?) = try await FedShareFiles.perform {
                try ledger.withLedgerLock { transaction in
                    if try transaction.isExpired(request.shareID) { return (nil, FedShareOutcome(.unknown)) }
                    if try transaction.entry(shareID: request.shareID)?.moved == true { return (nil, FedShareOutcome(.discarded)) }
                    if try !transaction.mayReplay(request.shareID, nowNanoseconds: clock.nowNanoseconds()) {
                        return (nil, FedShareOutcome(.unknown))
                    }
                    try request.checkLimits(computer: computer, maximumBodyBytes: remote.maximum,
                        requireDeclaration: transaction.entry(shareID: request.shareID)?.mark == nil)
                    let claim = try transaction.claim(request.shareID)
                    let mark: FedShareMark
                    if request.framed {
                        let payload = try FedFramedBodyCodec.decode(request.body).payload
                        let stored = try FedSharePayloadFiles.store(payload, at: ledger.payloadDirectoryURL)
                        mark = FedShareMark(destinationKey: computer.publicKey, ownKey: ownKey, requestBytes: bytes,
                            epoch: remote.epoch, ref: stored.0, sha256: stored.1, framed: true)
                    } else {
                        mark = FedShareMark(destinationKey: computer.publicKey, ownKey: ownKey, requestBytes: bytes, epoch: remote.epoch)
                    }
                    if try transaction.entry(shareID: request.shareID)?.retriesBlocked == true {
                        return (claim, try transaction.record(FedShareOutcome(.unknown), shareID: request.shareID, claim: claim))
                    }
                    if let previous = try transaction.entry(shareID: request.shareID)?.mark, previous != mark {
                        try transaction.blockRetries(request.shareID)
                        return (claim, try transaction.record(FedShareOutcome(.unknown), shareID: request.shareID, claim: claim))
                    }
                    try transaction.markIfAbsent(request.shareID, mark: mark)
                    return (claim, nil)
                }
            }
            if let outcome = prepared.1 {
                calls.append(FedShareCallResult(shareID: request.shareID, claim: prepared.0, outcome: outcome))
                continue
            }
            let claim = prepared.0!
            let outcome: FedShareOutcome
            do {
                // The synchronous ledger transaction has durably committed and
                // released flock before even the first byte reaches transport.
                // Expiry stops new calls, not the outstanding terminal. Leave
                // room for admission, dispatch and durable settlement to finish.
                let admissionBudget = budget
                budget.charge(bodyBytes: request.body.count)
                try await connection.sendCallBytes(bytes) {
                    admissionBudget.canSend(bodyBytes: request.body.count, now: clock.nowNanoseconds())
                }
                let result = try await runner.run(stage: .fedNegotiation, duration: .seconds(110)) { try await connection.next() }
                guard result.typeName == "share_result", result.header["share_id"] == .string(request.shareID) else {
                    throw FedShareError.invalidFrame
                }
                outcome = try FedShareCodec.outcome(result)
            } catch {
                byeCode = shareCloseCode(error)
                if byeCode == "fed_protocol_violation" {
                    try? await connection.send(FedFrame(type: "bye", fields: ["code": .string("fed_protocol_violation")]), maximum: remote.maximum)
                }
                let failed = FedShareOutcome(.unknown, code: byeCode)
                let unknown = try await FedShareFiles.perform {
                    try ledger.record(failed, shareID: request.shareID, claim: claim)
                }
                calls.append(FedShareCallResult(shareID: request.shareID, claim: claim, outcome: unknown))
                calls.append(contentsOf: try await unattempted(Array(requests.dropFirst(calls.count)), code: byeCode))
                return FedShareSessionReport(calls: calls, byeCode: byeCode, hasQuantumSafeLink: remote.hasQuantumSafeLink)
            }
            let recorded = try await FedShareFiles.perform {
                try ledger.recordOutcome(outcome, shareID: request.shareID, claim: claim, nowNanoseconds: clock.nowNanoseconds())
            }
            calls.append(FedShareCallResult(shareID: request.shareID, claim: claim, outcome: recorded))
            didRecord?()
        }
        calls.append(contentsOf: try await unattempted(Array(requests.dropFirst(calls.count)), code: nil))
        try? await connection.send(FedFrame(type: "bye", fields: ["code": .string(FedShareByeCode.done.rawValue)]), maximum: remote.maximum)
        return FedShareSessionReport(calls: calls, byeCode: FedShareByeCode.done.rawValue,
                                     hasQuantumSafeLink: remote.hasQuantumSafeLink)
    }
}

enum FedShareDialFailed: Error {
    case candidates(FedFailure, ShareClose?)
    case refused(ShareClose)

    var bye: ShareClose? {
        switch self {
        case .candidates(_, let bye): return bye
        case .refused(let bye): return bye
        }
    }
}

struct ShareClose: Error { let code: String? }

func shareCloseCode(_ error: any Error) -> String? {
    if let close = error as? ShareClose { return close.code }
    if case FedFailure.protocolViolation(let code) = error { return code }
    if error is FedFrameError || error is FedJSONError || error as? FedShareError == .invalidFrame {
        return "fed_protocol_violation"
    }
    return nil
}

actor FedShareConnection {
    let transport: any FedSessionByteTransport
    let clock: any FedMonotonicClock
    var decoder: FedFrameStreamDecoder
    var buffered: [FedFrame] = []
    private var keepalive: FedKeepaliveController?
    private var timerTask: Task<Void, Never>?
    private var failure: (any Error)?
    private var writing = false
    private var writeWaiters: [CheckedContinuation<Void, Error>] = []
    private let maximumBodyBytes: UInt32
    private var saidGoodbyeBeforeReady = false

    init(transport: any FedSessionByteTransport, maximumBodyBytes: UInt32, clock: any FedMonotonicClock) {
        self.transport = transport
        self.clock = clock
        self.maximumBodyBytes = maximumBodyBytes
        decoder = FedFrameStreamDecoder(negotiatedMaximumBodyLength: maximumBodyBytes, negotiationComplete: true,
                                         negotiatedFeatures: [FedShareCodec.feature])
        decoder.allowedFrameTypes = ["hello", "share_ready", "share_result", "keepalive", "bye"]
    }

    /// `bytesBehindHello` came in the same message as the computer's hello, and
    /// belongs to the session that starts here.
    func setFeatures(_ features: Set<String>, bytesBehindHello: Data = Data()) throws {
        decoder.setNegotiation(complete: true, features: features)
        buffered += try decoder.append(bytesBehindHello)
    }

    /// Reads the computer's hello and works out our answer to its offer. A
    /// hello that can't be read, or whose offer is broken, gets a `bye` in the
    /// place of our hello, still under the handshake's keys. A computer that
    /// takes no shares gets nothing at all.
    func receiveHello(link: FedLinkSupport, enabled: Bool) async throws
        -> (first: FedPeerFirstFrame, answer: FedLinkAnswer?, protection: FedLinkProtection) {
        do {
            let first = try await receiveFirstFrame()
            // The computer has ended the session, so it gets nothing more.
            guard first.frame.knownType == .hello else { throw ShareClose(code: first.frame.byeCode) }
            // This comes before the offer is looked at: a computer that takes
            // no shares isn't told either that its offer is broken.
            guard case .array(let offered) = first.frame.header["features"],
                  offered.contains(.string(FedShareCodec.feature))
            else { throw ShareClose(code: nil) }
            let (answer, protection) = try await link.answer(to: first, enabled: enabled, on: transport)
            return (first, answer, protection)
        } catch let refused as FedHelloRefused {
            link.log("Refused the computer's hello of a share session: \(refused.byeCode)")
            await sayGoodbyeBeforeReady(refused.byeCode)
            throw refused.underlying
        }
    }

    private func receiveFirstFrame() async throws -> FedPeerFirstFrame {
        var reader = FedPeerHelloReader()
        while true {
            try Task.checkCancellation()
            if let failure { throw failure }
            var bytes = try await transport.receive()
            if let failure { throw failure }
            guard !bytes.isEmpty else { throw FedFailure.disconnected }
            if let first = try reader.append(&bytes) { return first }
        }
    }

    /// With an answer in the hello, the keys change behind it.
    func sendHello(_ hello: FedFrame, answer: FedLinkAnswer?) async throws {
        guard let answer else { return try await send(hello, maximum: maximumBodyBytes, negotiating: true) }
        try await write(mayStart: nil) { try await answer.send(hello) }
    }

    /// Best effort, and only once: the session ends for a reason that the
    /// caller reports.
    func sayGoodbyeBeforeReady(_ code: String) async {
        guard !saidGoodbyeBeforeReady else { return }
        saidGoodbyeBeforeReady = true
        try? await send(FedFrame(type: "bye", fields: ["code": .string(code)]), maximum: maximumBodyBytes, negotiating: true)
    }

    func startTimers(localIntervalMs: UInt64, peerIntervalMs: UInt64) {
        guard failure == nil else { return }
        keepalive = FedKeepaliveController(localIntervalMs: localIntervalMs, peerIntervalMs: peerIntervalMs,
                                           effectsEnabled: false, nowNanoseconds: clock.nowNanoseconds())
        timerTask = Task { [weak self] in
            guard let self else { return }
            do {
                while let deadline = await self.nextTimerDeadline(), !Task.isCancelled {
                    try await self.clock.sleep(untilNanoseconds: deadline)
                    try Task.checkCancellation()
                    try await self.pollTimers()
                }
            } catch {
                if !Task.isCancelled { await self.close(error) }
            }
        }
    }

    private func nextTimerDeadline() -> UInt64? {
        guard failure == nil, let keepalive else { return nil }
        var deadline = min(keepalive.nextKeepaliveDeadline(), keepalive.nextStalenessDeadline())
        if let started = keepalive.assemblyStartedNanoseconds {
            deadline = min(deadline, started &+ FedKeepaliveController.assemblyBudgetNanoseconds)
        }
        return deadline
    }

    private func pollTimers() async throws {
        guard failure == nil, let keepalive else { return }
        let now = clock.nowNanoseconds()
        if keepalive.assemblyTimedOut(at: now) { throw FedShareError.invalidFrame }
        if keepalive.isStale(at: now) { throw FedFailure.disconnected }
        if keepalive.needsKeepalive(at: now) {
            try await send(keepalive.makeKeepalive(confirmedWatermark: nil), maximum: UInt32.max)
        }
    }

    func close(_ error: any Error = FedFailure.disconnected) async {
        guard failure == nil else { return }
        failure = error
        timerTask?.cancel()
        timerTask = nil
        for waiter in writeWaiters { waiter.resume(throwing: error) }
        writeWaiters.removeAll()
        await transport.close()
    }

    func send(_ frame: FedFrame, maximum: UInt32, negotiating: Bool = false) async throws {
        try await sendBytes(FedFrameCodec.encode(frame, negotiatedMaximumBodyLength: maximum,
                                                negotiationComplete: !negotiating, negotiatedFeatures: [FedShareCodec.feature]))
    }

    func sendBytes(_ bytes: Data) async throws {
        try await write(mayStart: nil) { [transport] in try await transport.send(bytes) }
    }

    func sendCallBytes(_ bytes: Data, mayStart: @escaping @Sendable () -> Bool) async throws {
        try await write(mayStart: mayStart) { [transport] in try await transport.send(bytes) }
    }

    private func write(mayStart: (@Sendable () -> Bool)?, _ send: @escaping @Sendable () async throws -> Void) async throws {
        try Task.checkCancellation()
        if let failure { throw failure }
        // The timer and the exchange share one frame writer; a transport send
        // may suspend and must not interleave with a keepalive's bytes.
        if writing { try await withCheckedThrowingContinuation { writeWaiters.append($0) } }
        else { writing = true }
        defer {
            if !writeWaiters.isEmpty { writeWaiters.removeFirst().resume() }
            else { writing = false }
        }
        if let failure { throw failure }
        try Task.checkCancellation()
        if let mayStart, !mayStart() { throw ShareClose(code: FedShareByeCode.expired.rawValue) }
        // Start the progress budget only after acquiring the frame writer. A
        // queued keepalive must not consume any of a call body's fifty seconds.
        do {
            try await FedStageDeadlineRunner(clock: clock).run(stage: .fedNegotiation,
                duration: .seconds(FedShareCodec.writeDeadlineFloorSeconds)) { try await send() }
        } catch {
            await close(error)
            throw error
        }
        keepalive?.noteOutboundFrame(at: clock.nowNanoseconds())
    }

    func next() async throws -> FedFrame {
        while true {
            try Task.checkCancellation()
            if let failure { throw failure }
            if !buffered.isEmpty {
                let frame = buffered.removeFirst()
                if frame.typeName == "bye" { throw ShareClose(code: frame.byeCode) }
                if frame.typeName == "keepalive" { continue }
                return frame
            }
            let bytes = try await transport.receive()
            if let failure { throw failure }
            guard !bytes.isEmpty else { throw FedFailure.disconnected }
            keepalive?.noteAssemblyProgress(at: clock.nowNanoseconds())
            let frames = try decoder.append(bytes)
            if !frames.isEmpty { keepalive?.noteInboundFrame(at: clock.nowNanoseconds()) }
            buffered += frames
        }
    }
}
