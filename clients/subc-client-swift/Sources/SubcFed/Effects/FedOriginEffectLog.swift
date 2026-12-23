import Foundation

/// Whether a control-class error was emitted before local dispatch began.
/// Provenance decides not_sent versus non-settling for fed_target_unavailable
/// and fed_internal.
public enum FedDispatchProvenance: String, Sendable, Equatable {
    /// Refusal occurred before any admitted-row or dispatch (proof of non-execution).
    case provablyBeforeDispatch
    /// Dispatch may have started; outcome cannot be treated as not_sent.
    case afterDispatchOrUnknown
    /// Error body originated from the remote module (recorded outcome).
    case moduleOriginated
}

/// Capability returned after a durable intent commit. The holder may perform the
/// first network write; the ordered mutating lane stays claimed until settle.
public struct FedMutationSendCapability: Sendable, Equatable {
    public let effect: FedEffectID

    public init(effect: FedEffectID) {
        self.effect = effect
    }
}

/// Origin-side effects-v1 send-log and recovery. Mutations reserve a sequence,
/// commit intent before the first network write, commit terminal disposition
/// before surfacing, and reconcile without blind replay after loss.
public actor FedOriginEffectLog {
    static let mutationFenceFailure = FedFailure.mutationNotSent(code: "fenced_by_unknown_effect")

    /// The fence as the library sees it, with the open effects that raised it.
    /// Callers of the public API get `mutationFenceFailure` instead.
    struct MutationFence: Error {
        let effects: [FedEffectID]
    }

    public struct CallClassification: Sendable, Equatable {
        public let isMutation: Bool
        public let refusal: FedFailure?

        public static let pureQuery = CallClassification(isMutation: false, refusal: nil)
        public static func mutation() -> CallClassification {
            CallClassification(isMutation: true, refusal: nil)
        }
        public static func refused(_ failure: FedFailure) -> CallClassification {
            CallClassification(isMutation: false, refusal: failure)
        }
    }

    /// Codes that always prove non-execution and settle as not_sent.
    public static let alwaysNotSentCodes: Set<String> = [
        "fed_not_exposed",
        "fed_unknown_module",
        "fed_bad_call",
        "fed_busy",
        "fed_ledger_full",
        "fed_duplicate_effect",
        // fed-wire §8.8 mutability fence: the serving side refuses, before
        // dispatch, a declared-pure call whose current surface is mutating.
        // Zero-dispatch by contract (no permit, no admitted row), so it proves
        // non-execution. Ordinarily it arrives on pure calls (no settlement
        // path); it is in this set so that if it ever reaches a mutating-
        // declared call, the intent settles not_sent instead of indeterminate.
        // Today that arm is unreachable by construction: the serving gate is
        // guarded on declared-pure (forwarder declared_pure && current-surface
        // check), so there is NO deploy-order constraint for this code. If the
        // fence is ever widened past declared-pure, the constraint switches on
        // and this entry becomes load-bearing rather than defence-in-depth.
        "fed_mutability_stale",
    ]

    /// Codes that settle as not_sent only when provenance is provably-before-dispatch.
    public static let conditionalNotSentCodes: Set<String> = [
        "fed_target_unavailable",
        "fed_internal",
    ]

    /// Codes that settle as ambiguous without retry.
    public static let ambiguousCodes: Set<String> = [
        "fed_seq_fenced",
        "fed_outcome_expired",
    ]

    /// Exhaustive non-settling advisory list per fed-wire §8.8: deadline,
    /// cancelled, session-ended, dispatch_ambiguous. Any other fed_ control code
    /// is unknown and classifies as non-settling, never recorded.
    ///
    /// `fed_session_closed` and `fed_shutdown` are TWO DISTINCT CONDITIONS that
    /// until now shared one spelling, and BOTH ARE PERMANENT:
    ///
    ///   fed_session_closed  this peer session ended while the call was in
    ///                       flight (per-session forwarder teardown; ordinary
    ///                       transport turnover, the serving process is fine)
    ///   fed_shutdown        the serving runtime itself is going away
    ///
    /// The split exists because "shutdown" was being emitted for the first case,
    /// where it reads as the daemon restarting under load -- a wrong turn an
    /// operator takes precisely during an incident, when it costs most.
    ///
    /// Both classify identically HERE, since neither is an outcome: a call
    /// interrupted by session teardown and one interrupted by runtime teardown
    /// are equally un-settled. They differ in what they tell a human reading a
    /// log, which is the entire point of separating them.
    ///
    /// Listing them here is NOT what makes this safe. An unrecognised `fed_`-
    /// prefixed code already falls through to the same disposition (see the
    /// prefix branch in `classify`), so this seam would have survived the rename
    /// even if nobody touched this set -- it is defended by the fallback rather
    /// than by the name, measured rather than assumed. That is worth stating
    /// because it is easy to mistake for a guarantee: the day someone narrows
    /// the unknown-code default, every seam relying on that accident breaks
    /// silently and this one does not.
    public static let nonSettlingCodes: Set<String> = [
        "fed_deadline",
        "fed_cancelled",
        "fed_session_closed",
        "fed_shutdown",
        "fed_dispatch_ambiguous",
    ]

    /// Closed set of known fed_ control codes. Anything else prefixed fed_ is
    /// treated as an unknown protocol control code (non-settling).
    public static let knownFedControlCodes: Set<String> =
        alwaysNotSentCodes
        .union(conditionalNotSentCodes)
        .union(ambiguousCodes)
        .union(nonSettlingCodes)
        .union([
            "fed_body_too_large",
            "fed_deadline",
            "fed_effects_unsupported",
            "fed_feature_downgrade",
        ])

    private let store: any FedStateStore
    private let responderStaticPublicKey: Data
    // An engine marks its scope ended before awaiting any teardown work. A
    // shared log can reject that engine's waiters without closing other engines.
    final class LaneSession: @unchecked Sendable {
        static let endedFailure = FedFailure.mutationNotSent(code: FedSessionEngine.sessionLostBeforeWriteCode)

        private let lock = NSLock()
        private var ended = false

        var isEnded: Bool { lock.withLock { ended } }
        func end() { lock.withLock { ended = true } }
    }

    private struct LaneTurn {
        let id = UUID()
        let session: LaneSession?
    }

    private struct LaneWaiter {
        let turn: LaneTurn
        let continuation: CheckedContinuation<Void, Error>
    }

    private var laneClaim: UUID?
    private var nextLaneTurn: LaneTurn?
    private var laneWaiters: [LaneWaiter] = []
    private var openMutatingSequences: Set<UInt64> = []
    private var cancelled = false
    private var sharedAcrossSessions = false
    /// Reconciliation barrier: while a reconnect reconciliation is in flight, new
    /// mutating admissions wait on it. Pure queries never touch this barrier.
    private var reconciliationInProgress = false
    private var reconciliationWaiters: [CheckedContinuation<Void, Never>] = []

    public init(store: any FedStateStore, responderStaticPublicKey: Data) {
        self.store = store
        self.responderStaticPublicKey = responderStaticPublicKey
    }

    /// Classifies a catalog operation. Mutations against a peer lacking
    /// effects-v1 fail locally without emitting a call.
    public static func classify(
        operationKind: String?,
        peerFeatures: Set<String>
    ) -> CallClassification {
        let isMutation: Bool
        switch operationKind {
        case "mutate", "mutating", "unfenceable":
            isMutation = true
        case "query", "pure", .none:
            isMutation = false
        default:
            return .refused(.catalogTargetUnavailable)
        }
        if isMutation && !peerFeatures.contains("effects-v1") {
            return .refused(.fedEffectsUnsupported)
        }
        return isMutation ? .mutation() : .pureQuery
    }

    /// Atomically claims the ordered mutating lane, reserves a sequence, and
    /// commits the intent row before returning a send capability. Concurrent
    /// callers wait on the lane rather than check-then-act across awaits.
    /// With `retainingOutcome` the same write also asks the store to keep the
    /// mutation's outcome once it settles (`FedRetainedOutcome`).
    public func claimMutationAndCommitIntent(
        peerIncarnation: String?,
        peerLedgerEpoch: String?,
        retainingOutcome: Bool = false
    ) async throws -> FedMutationSendCapability {
        do {
            return try await claimMutationAndCommitIntent(
                peerIncarnation: peerIncarnation,
                peerLedgerEpoch: peerLedgerEpoch,
                retainingOutcome: retainingOutcome,
                laneSession: nil
            )
        } catch is MutationFence {
            throw Self.mutationFenceFailure
        }
    }

    func claimMutationAndCommitIntent(
        peerIncarnation: String?,
        peerLedgerEpoch: String?,
        retainingOutcome: Bool,
        laneSession: LaneSession?
    ) async throws -> FedMutationSendCapability {
        let claim = try await acquireLane(session: laneSession)
        do {
            let unsettled = try await store.unsettledEffects(
                forResponderPublicKey: responderStaticPublicKey
            )
            try checkLaneAvailability(for: laneSession)
            guard laneClaim == claim else { throw FedFailure.cancelled }
            guard unsettled.isEmpty else { throw MutationFence(effects: unsettled.map(\.effect)) }

            // One call, so a store that can reserve and commit the intent in
            // a single durable write does (the SQLite store does).
            let effect: FedEffectID
            if retainingOutcome {
                effect = try await store.reserveEffectSequenceAndCommitIntent(
                    responderStaticPublicKey: responderStaticPublicKey,
                    peerLedgerEpoch: peerLedgerEpoch,
                    peerIncarnation: peerIncarnation,
                    retainingOutcome: true
                )
            } else {
                effect = try await store.reserveEffectSequenceAndCommitIntent(
                    responderStaticPublicKey: responderStaticPublicKey,
                    peerLedgerEpoch: peerLedgerEpoch,
                    peerIncarnation: peerIncarnation
                )
            }
            if laneClaim == claim { openMutatingSequences.insert(effect.seq) }
            return FedMutationSendCapability(effect: effect)
        } catch {
            releaseLane(claim: claim)
            throw error
        }
    }

    /// Compatibility wrapper around claimMutationAndCommitIntent.
    public func beginMutation(
        peerIncarnation: String?,
        peerLedgerEpoch: String?
    ) async throws -> FedEffectID {
        try await claimMutationAndCommitIntent(
            peerIncarnation: peerIncarnation,
            peerLedgerEpoch: peerLedgerEpoch
        ).effect
    }

    /// Pure-query correlation id. Never touches the durable send-log or lane.
    public func mintPureCorrelation() async throws -> FedEffectID {
        if cancelled { throw FedFailure.cancelled }
        let reservation = try await store.reserveEffectSequence()
        let snapshot = try await store.snapshot()
        return FedEffectID(
            incarnation: snapshot.global.localIncarnation,
            seq: reservation.value
        )
    }

    /// Marks intent as sent after the first network write of the call frame.
    public func markSent(_ effect: FedEffectID) async throws {
        try await store.markSent(
            effect: effect,
            responderStaticPublicKey: responderStaticPublicKey
        )
    }

    /// Commits terminal disposition before the caller observes the outcome.
    public func commitTerminal(
        _ effect: FedEffectID,
        disposition: FedEffectDisposition,
        body: Data? = nil,
        kind: String? = nil,
        code: String? = nil
    ) async throws {
        try await store.commitTerminal(
            effect: effect,
            responderStaticPublicKey: responderStaticPublicKey,
            disposition: disposition,
            terminalBody: body,
            terminalKind: kind,
            terminalCode: code
        )
        // Anyone waiting in `SubcFedClient.settledOutcome(of:)` reads the
        // store again; the outcome is durable by now.
        FedOutcomeSettlementSignal.shared.notify()
        releaseLane(for: effect)
    }

    /// Classifies a terminal call_frame for a ledgered mutation.
    ///
    /// - Parameters:
    ///   - provenance: Required for control codes whose settlement depends on
    ///     whether dispatch had begun. Module errors use `.moduleOriginated`.
    public nonisolated static func classifyTerminalFrame(
        kind: String,
        body: Data,
        bodyOmitted: Bool,
        errorCode: String?,
        provenance: FedDispatchProvenance = .afterDispatchOrUnknown
    ) -> (disposition: FedEffectDisposition?, settle: Bool) {
        if bodyOmitted {
            return (nil, false)
        }
        if kind == "response" {
            return (.recorded, true)
        }
        guard kind == "error", let code = errorCode else {
            return (nil, false)
        }

        if Self.nonSettlingCodes.contains(code) {
            return (nil, false)
        }
        if Self.alwaysNotSentCodes.contains(code) {
            return (.notSent, true)
        }
        if Self.conditionalNotSentCodes.contains(code) {
            if provenance == .provablyBeforeDispatch {
                return (.notSent, true)
            }
            // After dispatch (or unknown): leave unsettled for reconciliation.
            return (nil, false)
        }
        if Self.ambiguousCodes.contains(code) {
            return (.ambiguous, true)
        }
        if code == "fed_body_too_large" {
            // Oversized-body rejection is a recorded serving-side outcome, not
            // an ambiguous transport failure.
            return (.recorded, true)
        }
        if code.hasPrefix("fed_") {
            // Unknown fed_-reserved control code: never fabricate a recorded outcome.
            return (nil, false)
        }
        // Non-fed error codes are module-originated and recorded.
        if provenance == .moduleOriginated || !code.hasPrefix("fed_") {
            return (.recorded, true)
        }
        return (nil, false)
    }

    /// Applies a terminal frame: durable commit first, then returns the body
    /// that may be surfaced. Never surfaces before commit.
    public func applyTerminalFrame(
        effect: FedEffectID,
        kind: String,
        body: Data,
        bodyOmitted: Bool,
        errorCode: String?,
        provenance: FedDispatchProvenance = .afterDispatchOrUnknown
    ) async throws -> (disposition: FedEffectDisposition, body: Data)? {
        guard let settled = try await settleTerminalFrame(
            effect: effect,
            kind: kind,
            body: body,
            bodyOmitted: bodyOmitted,
            errorCode: errorCode,
            provenance: provenance
        ) else {
            return nil
        }
        return (settled.disposition, body)
    }

    /// Settles a terminal frame exactly as ``applyTerminalFrame`` does and
    /// returns the outcome as the durable log now holds it, so the caller is
    /// answered from the settled row rather than from the inbound frame.
    func settleTerminalFrame(
        effect: FedEffectID,
        kind: String,
        body: Data,
        bodyOmitted: Bool,
        errorCode: String?,
        provenance: FedDispatchProvenance = .afterDispatchOrUnknown
    ) async throws -> FedSettledMutationOutcome? {
        let classification = Self.classifyTerminalFrame(
            kind: kind,
            body: body,
            bodyOmitted: bodyOmitted,
            errorCode: errorCode,
            provenance: provenance
        )
        guard classification.settle, let disposition = classification.disposition else {
            return nil
        }
        try await commitTerminal(
            effect,
            disposition: disposition,
            body: disposition == .recorded ? body : nil,
            kind: kind,
            code: errorCode
        )
        // The same fields the stores keep: body and kind only for a recorded
        // outcome, the code always.
        let recorded = disposition == .recorded
        return FedSettledMutationOutcome(
            disposition: disposition,
            kind: recorded ? kind : nil,
            code: errorCode,
            body: recorded ? body : nil
        )
    }

    /// Ends the in-memory wait for a ledgered mutation without changing its
    /// durable row. Releasing the ordered lane lets queued mutations reach the
    /// durable fence, which refuses them until reconciliation settles the row.
    public func noteIndeterminateLoss(_ effect: FedEffectID) {
        releaseLane(for: effect)
    }

    /// Pure query loss: no durable row; caller receives disconnected/indeterminate.
    public func notePureQueryLoss(_ effect: FedEffectID) {
        _ = effect
    }

    public var hasOpenMutatingLane: Bool { laneClaim != nil || nextLaneTurn != nil || !openMutatingSequences.isEmpty }
    var mutationLaneWaiterCount: Int { laneWaiters.count }

    public func lowestOpenMutatingSequence() -> UInt64? {
        openMutatingSequences.min()
    }

    /// Whether a new mutation may enter the network toward this peer.
    public func canAdmitNewMutation() -> Bool {
        !hasOpenMutatingLane
    }

    /// Confirmed watermark that is already durably committed, if any.
    public func durableConfirmedWatermark() async throws -> FedConfirmedWatermark? {
        try await store.destination(forResponderPublicKey: responderStaticPublicKey)?.confirmedWatermark
    }

    /// What a `call` or `keepalive` tells an effects-v2 peer about settlement:
    /// the durable watermark and the lowest confirmed ranges above it, coalesced
    /// as `FedSettlementRules.frameRanges` describes, at most
    /// `FedEffectsV2Codec.maximumConfirmedRangesPerFrame` of them. Nothing is
    /// confirmed while a ledger epoch of the peer is poisoned.
    public func durableConfirmations(localIncarnation: String) async throws -> (
        watermark: FedConfirmedWatermark?,
        ranges: [FedConfirmedEffectRange]
    ) {
        guard let destination = try await store.destination(forResponderPublicKey: responderStaticPublicKey) else {
            return (nil, [])
        }
        guard destination.poisonedLedgerEpochs.isEmpty else {
            return (destination.confirmedWatermark, [])
        }
        return (
            destination.confirmedWatermark,
            FedSettlementRules.frameRanges(of: destination, localIncarnation: localIncarnation)
        )
    }

    /// Unsettled rows that must be reconciled before new mutations.
    public func unsettled() async throws -> [FedUnresolvedEffectRecord] {
        try await store.unsettledEffects(forResponderPublicKey: responderStaticPublicKey)
    }

    /// Whether effects-v1 may be dropped on a new hello from this peer.
    public func allowsFeatureDowngrade() async throws -> Bool {
        let unsettled = try await unsettled()
        return unsettled.isEmpty
    }

    // MARK: - Reconciliation barrier

    /// Raises the reconciliation barrier. New mutating admissions wait on it
    /// until ``finishReconciliationBarrier()`` is called. Pure queries are never
    /// gated by this barrier. Idempotent.
    public func beginReconciliationBarrier() {
        reconciliationInProgress = true
    }

    /// Suspends until the reconciliation barrier is released. Returns immediately
    /// when no reconciliation is in progress. New mutating admissions call this
    /// before acquiring an admission permit so they do not consume budget while
    /// waiting; pure queries never call it.
    public func awaitReconciliationBarrier() async {
        if !reconciliationInProgress { return }
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            reconciliationWaiters.append(continuation)
        }
    }

    /// Releases the reconciliation barrier, admitting every waiting mutation.
    public func finishReconciliationBarrier() {
        reconciliationInProgress = false
        let waiters = reconciliationWaiters
        reconciliationWaiters.removeAll()
        for waiter in waiters {
            waiter.resume()
        }
    }

    /// Whether a reconciliation barrier is currently raised (test observability).
    public var isReconciliationInProgress: Bool { reconciliationInProgress }

    /// Highest durably-recorded effect at the live epoch, used as the regression
    /// sentinel. If the peer reports this already-settled effect as not_found with
    /// a complete ledger at the same epoch, the serving ledger has regressed and
    /// the epoch must be poisoned. Returns nil when no recorded row matches.
    ///
    /// The selection lives in `FedSettledRecordPruning` because the stores
    /// must never prune the record it picks; sharing it keeps the two in step.
    public func regressionSentinel(liveEpoch: String) async throws -> FedEffectID? {
        let destination = try await store.destination(forResponderPublicKey: responderStaticPublicKey)
        return FedSettledRecordPruning.regressionSentinel(
            in: destination?.unresolvedEffects ?? [],
            liveEpoch: liveEpoch
        )?.effect
    }

    /// Reconciles one effect_status_result without ever blind-replaying a call.
    public func applyStatusResult(
        effect: FedEffectID,
        status: String,
        ledgerComplete: Bool,
        resultLedgerEpoch: String,
        liveHelloEpoch: String,
        kind: String?,
        body: Data?,
        bodyOmitted: Bool
    ) async throws -> FedEffectDisposition? {
        let destination = try await store.destination(forResponderPublicKey: responderStaticPublicKey)
        let row = destination?.unresolvedEffects.first(where: { $0.effect == effect })
        let intentEpoch = row?.peerLedgerEpoch

        if status == "confirmed" {
            // The peer says this phone confirmed the id earlier, which it only
            // does for an outcome it holds. If the row still holds that outcome
            // the effect is settled and nothing changes. If it does not (a store
            // restored from elsewhere, say), the outcome is gone: the effect
            // must never be re-sent and never read as not executed, so it
            // settles ambiguous, the terminal for an unrecoverable outcome.
            if let row, FedSettlementRules.holdsOutcome(row.disposition) {
                return row.disposition
            }
            try await commitTerminal(effect, disposition: .ambiguous)
            return .ambiguous
        }

        if resultLedgerEpoch != liveHelloEpoch {
            try await commitTerminal(effect, disposition: .ambiguous)
            return .ambiguous
        }
        if let poisoned = destination?.poisonedLedgerEpochs, poisoned.contains(resultLedgerEpoch) {
            try await commitTerminal(effect, disposition: .ambiguous)
            return .ambiguous
        }

        switch status {
        case "recorded":
            if bodyOmitted {
                return nil
            }
            try await commitTerminal(
                effect,
                disposition: .recorded,
                body: body,
                kind: kind
            )
            return .recorded
        case "not_found":
            if ledgerComplete,
               intentEpoch == resultLedgerEpoch,
               intentEpoch == liveHelloEpoch
            {
                try await commitTerminal(effect, disposition: .notSent)
                return .notSent
            }
            try await commitTerminal(effect, disposition: .ambiguous)
            return .ambiguous
        case "expired":
            try await commitTerminal(effect, disposition: .ambiguous)
            return .ambiguous
        case "fed_seq_fenced", "fed_outcome_expired":
            // Neither status proves non-execution, so both settle ambiguous and
            // never not_sent. A fenced sequence or an expired retained outcome
            // means the mutation may have executed.
            try await commitTerminal(effect, disposition: .ambiguous)
            return .ambiguous
        case "busy":
            return nil
        default:
            return nil
        }
    }

    /// Serving-ledger regression tripwire: a same-epoch not_found for a
    /// previously recorded effect poisons the epoch permanently.
    public func evaluateRegressionSentinel(
        effect: FedEffectID,
        status: String,
        ledgerComplete: Bool,
        resultLedgerEpoch: String,
        previouslyRecorded: Bool
    ) async throws {
        guard previouslyRecorded,
              status == "not_found",
              ledgerComplete
        else { return }
        try await store.poisonLedgerEpoch(
            responderStaticPublicKey: responderStaticPublicKey,
            epoch: resultLedgerEpoch
        )
    }

    public func shutdown() {
        cancelled = true
        openMutatingSequences.removeAll()
        laneClaim = nil
        nextLaneTurn = nil
        let waiters = laneWaiters
        laneWaiters.removeAll()
        for waiter in waiters {
            waiter.continuation.resume(throwing: FedFailure.cancelled)
        }
        // Release any mutations waiting on reconciliation so they proceed to the
        // cancelled lane check instead of stranding on a dead session.
        finishReconciliationBarrier()
    }

    public func resetForReconnect() {
        cancelled = false
        // A previous session may have raised the barrier and died mid-reconciliation;
        // clear it so the new session starts from a clean barrier and raises its own.
        finishReconciliationBarrier()
    }

    func attachSharedSession() {
        sharedAcrossSessions = true
        resetForReconnect()
    }

    func shutdownIfUnshared() {
        if !sharedAcrossSessions { shutdown() }
    }

    // MARK: - Ordered lane

    func retireLaneWaiters(for session: LaneSession) {
        let retired = laneWaiters.filter { $0.turn.session === session }
        laneWaiters.removeAll { $0.turn.session === session }
        for waiter in retired {
            waiter.continuation.resume(throwing: LaneSession.endedFailure)
        }
        if nextLaneTurn?.session === session {
            nextLaneTurn = nil
            offerNextLaneTurn()
        }
    }

    private func checkLaneAvailability(for session: LaneSession?) throws {
        try Task.checkCancellation()
        if session?.isEnded == true { throw LaneSession.endedFailure }
        if cancelled { throw FedFailure.cancelled }
    }

    private func acquireLane(session: LaneSession?) async throws -> UUID {
        try checkLaneAvailability(for: session)
        let turn = LaneTurn(session: session)
        if hasOpenMutatingLane {
            do {
                try await withTaskCancellationHandler {
                    try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                        do {
                            try checkLaneAvailability(for: session)
                            laneWaiters.append(LaneWaiter(turn: turn, continuation: continuation))
                            offerNextLaneTurn()
                        } catch {
                            continuation.resume(throwing: error)
                        }
                    }
                } onCancel: {
                    Task { await self.cancelLaneWaiter(turn.id) }
                }
                try checkLaneAvailability(for: session)
                guard nextLaneTurn?.id == turn.id else { throw FedFailure.cancelled }
            } catch {
                abandonLaneTurn(turn.id)
                try Task.checkCancellation()
                throw error
            }
            nextLaneTurn = nil
        }
        laneClaim = turn.id
        return turn.id
    }

    private func cancelLaneWaiter(_ id: UUID) {
        if let index = laneWaiters.firstIndex(where: { $0.turn.id == id }) {
            laneWaiters.remove(at: index).continuation.resume(throwing: CancellationError())
        } else {
            abandonLaneTurn(id)
        }
    }

    private func abandonLaneTurn(_ id: UUID) {
        guard nextLaneTurn?.id == id else { return }
        nextLaneTurn = nil
        offerNextLaneTurn()
    }

    private func releaseLane(for effect: FedEffectID) {
        guard openMutatingSequences.remove(effect.seq) != nil, openMutatingSequences.isEmpty,
              let laneClaim else { return }
        releaseLane(claim: laneClaim)
    }

    private func releaseLane(claim: UUID) {
        guard laneClaim == claim else { return }
        laneClaim = nil
        offerNextLaneTurn()
    }

    private func offerNextLaneTurn() {
        guard !hasOpenMutatingLane else { return }
        // Reserve the next turn for the oldest waiter so a new caller cannot
        // overtake it. Only the waiter can claim after checking its cancellation.
        while !laneWaiters.isEmpty {
            let waiter = laneWaiters.removeFirst()
            if waiter.turn.session?.isEnded == true {
                waiter.continuation.resume(throwing: LaneSession.endedFailure)
                continue
            }
            nextLaneTurn = waiter.turn
            waiter.continuation.resume()
            return
        }
    }
}

/// A settled mutation's outcome as the durable send-log holds it, and what a
/// caller receives for it.
///
/// A module refusal settles a mutation like any recorded outcome, but it is
/// still a refusal: handing its error envelope back as a successful body lets a
/// caller that does not look for a top-level `code` treat the refusal as
/// success. Pure queries already throw the refusal; ``callerResult(message:detail:)``
/// also throws for settled mutation errors, distinguishing a module refusal
/// from a call that never reached the module or an indeterminate outcome,
/// whether settled from a live terminal frame or adopted during reconciliation.
struct FedSettledMutationOutcome: Sendable, Equatable {
    let disposition: FedEffectDisposition
    /// Kept only for a recorded outcome, as the stores keep it.
    let kind: String?
    let code: String?
    /// Kept only for a recorded outcome, as the stores keep it.
    let body: Data?

    init(disposition: FedEffectDisposition, kind: String?, code: String?, body: Data?) {
        self.disposition = disposition
        self.kind = kind
        self.code = code
        self.body = body
    }

    /// The outcome held by a settled send-log row; nil while it is unsettled.
    init?(record: FedUnresolvedEffectRecord) {
        guard record.isSettled else { return nil }
        self.init(
            disposition: record.disposition,
            kind: record.terminalKind,
            code: record.terminalCode,
            body: record.terminalBody
        )
    }

    /// Whether the settled outcome is an error rather than a result: a
    /// recorded outcome of kind `error`, or a not_sent or ambiguous settlement.
    /// Those two keep no kind or body, and only an error frame or a
    /// reconciliation miss ever settles a row that way, so they are always
    /// errors. ``callerResult(message:detail:)`` decides which failure each is.
    var isError: Bool {
        disposition != .recorded || kind == "error"
    }

    /// What the caller receives for the settled outcome:
    ///
    /// - recorded with kind `error`: the module's refusal, thrown as
    ///   `FedFailure.moduleError`.
    /// - not_sent: `FedFailure.mutationNotSent` with the settling code. The call
    ///   provably never reached the module and is safe to send as a new call;
    ///   this is not a module refusal.
    /// - ambiguous: `FedFailure.indeterminateMutation`. The module may already
    ///   have received the call, so reporting it as a refusal would invite a
    ///   resend that could apply the effect twice.
    /// - recorded with any other kind: the stored body.
    ///
    /// For `moduleError` and `mutationNotSent`, a message or detail passed in
    /// (read from the terminal frame) is preferred; otherwise both are read
    /// from the stored error body.
    /// A reconciled refusal is stored without a code, so the code is read from
    /// the body too. The host-refusal hint is never carried here: it is
    /// informational and only pure queries report it.
    func callerResult(message: String? = nil, detail: FedJSONValue? = nil) throws -> Data {
        switch disposition {
        case .recorded where kind != "error":
            return body ?? Data()
        case .ambiguous, .unknown:
            // An unsettled row never reaches here (both initializers require a
            // settled disposition); it would mean the same as ambiguous.
            throw FedFailure.indeterminateMutation
        case .recorded, .notSent:
            let stored = body.map {
                FedFrame(type: FedFrameType.callFrame.rawValue, fields: [:], body: $0)
            }
            if disposition == .notSent {
                throw FedFailure.mutationNotSent(
                    code: code ?? stored?.terminalCode ?? "unspecified",
                    message: message ?? stored?.terminalMessage,
                    detail: detail ?? stored?.terminalDetail
                )
            }
            throw FedFailure.moduleError(
                code: code ?? stored?.terminalCode ?? "unspecified",
                message: message ?? stored?.terminalMessage,
                hostRefusal: nil,
                detail: detail ?? stored?.terminalDetail
            )
        }
    }
}

/// Builds effect_status query frames for recovery.
public enum FedEffectStatusCodec {
    public static func statusQuery(effect: FedEffectID) -> FedFrame {
        FedFrame(
            type: FedFrameType.effectStatus.rawValue,
            fields: ["effect": .object(effect.asJSONObject)]
        )
    }

    public static func parseStatusResult(_ frame: FedFrame) -> (
        effect: FedEffectID,
        status: String,
        ledgerComplete: Bool,
        ledgerEpoch: String,
        kind: String?,
        bodyOmitted: Bool
    )? {
        guard frame.knownType == .effectStatusResult,
              let effectValue = frame.header["effect"],
              let effect = FedEffectID.fromJSON(effectValue),
              case .string(let status) = frame.header["status"],
              case .string(let epoch) = frame.header["ledger_epoch"]
        else { return nil }
        let complete: Bool
        if case .boolean(let value) = frame.header["ledger_complete"] {
            complete = value
        } else {
            complete = false
        }
        let kind: String?
        if let value = frame.terminalKind {
            kind = value
        } else {
            kind = nil
        }
        let omitted: Bool
        if case .boolean(let value) = frame.header["body_omitted"] {
            omitted = value
        } else {
            omitted = false
        }
        return (effect, status, complete, epoch, kind, omitted)
    }
}
