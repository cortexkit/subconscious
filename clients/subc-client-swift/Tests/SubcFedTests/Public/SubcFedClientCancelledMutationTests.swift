import Foundation
import XCTest
@testable import SubcFed

/// A mutation whose calling task is cancelled.
///
/// The caller always gets `CancellationError` at once. What these tests are
/// about is what stays behind: an open row in the send log refuses every later
/// mutation, so something must still settle it. After the request was written
/// that is its reply, its deadline or the next session. Before, the request is
/// never written and the row is settled as not sent.
///
/// Each test drives a real client, session engine and store against a scripted
/// computer that answers a call only when the test says so.
final class SubcFedClientCancelledMutationTests: XCTestCase {
    private let ok = Data(#"{"ok":true}"#.utf8)

    // MARK: - Cancelled after the write

    func testReplyAfterCancellationSettlesTheRowAndLetsTheNextMutationThrough() async throws {
        let fixture = try await Fixture()
        let first = try await fixture.peer.transport(at: 0)
        let cancelled = fixture.startMutation()
        let effect = try await first.waitForMutation()
        cancelled.cancel()
        await assertCancelled(cancelled, effect: effect)
        let pending = await fixture.client.pendingCallCount
        XCTAssertEqual(pending, 1, "the written call still waits for its reply")

        let log = try await fixture.effectLog()
        let next = fixture.startMutation()
        try await waitUntil("the next mutation must queue behind the open one") { await log.mutationLaneWaiterCount == 1 }
        try await first.reply(to: effect, body: ok)
        let nextEffect = try await first.waitForMutation(index: 1)
        try await first.reply(to: nextEffect, body: ok)
        let result = try await withTimeout { try await next.value.get() }
        XCTAssertEqual(result, FedTrackedCallResult(body: ok, effect: nextEffect))

        let settled = await fixture.store.committedTerminal(for: effect)
        XCTAssertEqual(settled, .init(disposition: .recorded, body: ok, kind: "response"))
        try await fixture.assertNothingLeftOpen(dials: 1)
    }

    func testMissingReplyStartsRecoveryAtTheDeadlineAndLaterMutationsWork() async throws {
        let fixture = try await Fixture(status: .recorded(ok))
        let first = try await fixture.peer.transport(at: 0)
        let cancelled = fixture.startMutation()
        let effect = try await first.waitForMutation()
        cancelled.cancel()
        await assertCancelled(cancelled, effect: effect)
        let early = await fixture.peer.dialCount
        XCTAssertEqual(early, 1, "cancelling alone must not replace the session")

        fixture.clock.advance(byNanoseconds: 305_000_000_000) // The 300 s deadline plus the reply grace.
        try await waitUntil("the deadline must start a recovery") { await fixture.peer.dialCount == 2 }
        let second = try await fixture.peer.transport(at: 1)
        try await waitUntil("the recovery must settle the row") {
            await fixture.store.committedTerminal(for: effect)?.disposition == .recorded
        }
        let waiters = await fixture.client.mutationRecoveryWaiterCount
        XCTAssertEqual(waiters, 0, "nobody waits for the cancelled call")
        let asked = await second.statusQueries
        XCTAssertEqual(asked, [effect])
        try await fixture.assertMutationSucceeds(on: second)
        try await fixture.assertNothingLeftOpen(dials: 2)
    }

    func testSeveralCancelledMutationsLeaveNothingBehind() async throws {
        let fixture = try await Fixture()
        let first = try await fixture.peer.transport(at: 0)
        let log = try await fixture.effectLog()
        let written = fixture.startMutation()
        let effect = try await first.waitForMutation()
        let queued = [fixture.startMutation(), fixture.startMutation()]
        try await waitUntil { await log.mutationLaneWaiterCount == 2 }
        for call in queued + [written] { call.cancel() }
        await assertCancelled(written, effect: effect)
        for call in queued { await assertCancelled(call, effect: nil) }

        try await first.reply(to: effect, body: ok)
        try await fixture.assertMutationSucceeds(on: first, index: 1)
        try await fixture.assertNothingLeftOpen(dials: 1)
    }

    func testReplyThatIsAlreadyBeingRecordedWinsOverCancellation() async throws {
        let fixture = try await Fixture()
        let first = try await fixture.peer.transport(at: 0)
        await fixture.store.holdNextCommit()
        let call = fixture.startMutation()
        let effect = try await first.waitForMutation()
        try await first.reply(to: effect, body: ok)
        try await waitUntil("the reply must reach the store") { await fixture.store.isHoldingCommit }
        call.cancel()
        await fixture.store.releaseHeldCommit()
        let result = try await withTimeout { try await call.value.get() }
        XCTAssertEqual(result, FedTrackedCallResult(body: ok, effect: effect))
        try await fixture.assertMutationSucceeds(on: first, index: 1)
        try await fixture.assertNothingLeftOpen(dials: 1)
    }

    func testSessionLostAfterCancellationIsReconciledByTheNextSession() async throws {
        let fixture = try await Fixture(status: .recorded(ok))
        let first = try await fixture.peer.transport(at: 0)
        let cancelled = fixture.startMutation()
        let effect = try await first.waitForMutation()
        cancelled.cancel()
        await assertCancelled(cancelled, effect: effect)
        await first.loseConnection()
        let second = try await fixture.waitForReplacement()
        try await fixture.assertMutationSucceeds(on: second)
        let asked = await second.statusQueries
        XCTAssertEqual(asked, [effect])
        try await fixture.assertNothingLeftOpen(dials: 2)
    }

    func testCancellationDuringSessionLossIsReconciledByTheNextSession() async throws {
        let fixture = try await Fixture(status: .recorded(ok))
        let first = try await fixture.peer.transport(at: 0)
        let call = fixture.startMutation()
        let effect = try await first.waitForMutation()
        await first.holdClose()
        await first.loseConnection()
        try await waitUntil("the lost session must have taken the call") {
            guard await first.isHoldingClose else { return false }
            return await fixture.client.pendingCallCount == 0
        }
        call.cancel()
        await first.releaseClose()
        await assertCancelled(call, effect: effect)
        let second = try await fixture.waitForReplacement()
        try await fixture.assertMutationSucceeds(on: second)
        let asked = await second.statusQueries
        XCTAssertEqual(asked, [effect])
        try await fixture.assertNothingLeftOpen(dials: 2)
    }

    func testSuspendWithACancelledMutationOpenLeavesItToTheNextSession() async throws {
        let fixture = try await Fixture(status: .recorded(ok))
        let first = try await fixture.peer.transport(at: 0)
        let cancelled = fixture.startMutation()
        let effect = try await first.waitForMutation()
        cancelled.cancel()
        await assertCancelled(cancelled, effect: effect)
        try await withTimeout { await fixture.client.suspend() }
        let pending = await fixture.client.pendingCallCount
        XCTAssertEqual(pending, 0)
        let open = try await fixture.openEffects()
        XCTAssertEqual(open, [effect], "leaving the app decides nothing about a written mutation")

        try await withTimeout { try await fixture.client.resume() }
        let second = try await fixture.peer.transport(at: 1)
        try await fixture.assertMutationSucceeds(on: second)
        let asked = await second.statusQueries
        XCTAssertEqual(asked, [effect])
        try await fixture.assertNothingLeftOpen(dials: 2)
    }

    func testACancelledMutationDoesNotKeepAReleasedClientAlive() async throws {
        let peer = CancelPeer(status: .none)
        let box = WeakClient()
        try await {
            let client = try await Fixture.connect(
                to: peer, store: FedTerminalCommitRecorder(wrapping: FedMemoryStateStore()), clock: FedFakeClock()
            )
            box.client = client
            let call = Fixture.startMutation(on: client)
            let effect = try await peer.transport(at: 0).waitForMutation()
            call.cancel()
            await assertCancelled(call, effect: effect)
            let pending = await client.pendingCallCount
            XCTAssertEqual(pending, 1)
        }()
        try await waitUntil("the client must be released while its cancelled call is open") { box.client == nil }
        try await peer.transport(at: 0).loseConnection()
    }

    // MARK: - Cancelled before the write

    func testCancellationBeforeTheWriteSendsNothingAndSettlesTheRowNotSent() async throws {
        let fixture = try await Fixture()
        let first = try await fixture.peer.transport(at: 0)
        let engine = try await fixture.engine()
        let read = try await fixture.startStuckRead(on: first)
        let cancelled = fixture.startMutation()
        try await waitUntil("the mutation must wait for the writer") { await engine.frameWriterWaiterCount == 1 }
        cancelled.cancel()
        let effect = try await cancelledEffect(of: cancelled)
        let stillStuck = await first.isHoldingWrite
        XCTAssertTrue(stillStuck, "the caller must not wait for the stuck write")
        try await waitUntil("the row must be settled while the write is stuck") {
            await fixture.store.committedTerminal(for: effect)?.disposition == .notSent
        }

        let next = fixture.startMutation()
        try await waitUntil { await engine.frameWriterWaiterCount == 2 }
        await first.releaseWrite()
        let nextEffect = try await first.waitForMutation()
        XCTAssertNotEqual(nextEffect, effect)
        try await first.reply(to: nextEffect, body: ok)
        let result = try await withTimeout { try await next.value.get() }
        XCTAssertEqual(result.effect, nextEffect)
        try await first.reply(to: try await first.waitForRead(), body: ok)
        _ = try await withTimeout { try await read.value }

        let written = await first.mutations
        XCTAssertEqual(written, [nextEffect], "the cancelled request must never be written")
        let codes = await fixture.store.committedCodes(for: effect)
        XCTAssertEqual(codes, ["fed_pre_send_vetoed"], "the row is settled once")
        try await fixture.assertNothingLeftOpen(dials: 1)
    }

    /// The write that the cancellation stopped then also fails, because the
    /// session ends. That must not settle the row a second time.
    func testSessionLostAfterCancellationBeforeTheWriteSettlesTheRowOnce() async throws {
        let fixture = try await Fixture(status: .recorded(ok))
        let first = try await fixture.peer.transport(at: 0)
        let engine = try await fixture.engine()
        let read = try await fixture.startStuckRead(on: first)
        let cancelled = fixture.startMutation()
        try await waitUntil { await engine.frameWriterWaiterCount == 1 }
        await fixture.store.holdNextCommit()
        cancelled.cancel()
        let effect = try await cancelledEffect(of: cancelled)
        try await waitUntil { await fixture.store.isHoldingCommit }
        await first.loseConnection()
        await first.releaseWrite()
        _ = try await withTimeout { await read.result }
        try await waitUntil { await engine.frameWriterWaiterCount == 0 }
        await fixture.store.releaseHeldCommit()
        try await waitUntil { await fixture.store.committedTerminal(for: effect) != nil }

        let second = try await fixture.waitForReplacement()
        try await fixture.assertMutationSucceeds(on: second)
        let codes = await fixture.store.committedCodes(for: effect)
        XCTAssertEqual(codes, ["fed_pre_send_vetoed"])
        let written = await first.mutations
        XCTAssertEqual(written, [])
        try await fixture.assertNothingLeftOpen(dials: 2)
    }

    /// The write fails before the request is handed over, and its dispatch is
    /// already settling the row when the caller is cancelled. The reads are
    /// still open, so the client has not noticed a lost session and the call is
    /// still registered. The cancellation must leave the row to the dispatch.
    func testCancellationWhileAFailedDispatchSettlesTheRowDoesNotSettleItAgain() async throws {
        let fixture = try await Fixture(status: .recorded(ok))
        let first = try await fixture.peer.transport(at: 0)
        let engine = try await fixture.engine()
        let read = try await fixture.startStuckRead(on: first)
        let call = fixture.startMutation()
        try await waitUntil("the mutation must wait for the writer") { await engine.frameWriterWaiterCount == 1 }
        await fixture.store.holdNextCommit()
        await first.releaseWrite(failing: true)
        _ = try await withTimeout { await read.result }
        try await waitUntil("the dispatch must be settling the row") { await fixture.store.isHoldingCommit }
        let registered = await fixture.client.pendingCallCount
        XCTAssertEqual(registered, 1, "the client must still have the call when it is cancelled")
        guard case .ready = await fixture.client.state else { return XCTFail("the session must still look alive") }

        call.cancel()
        let effect = try await cancelledEffect(of: call)
        let stillHeld = await fixture.store.isHoldingCommit
        XCTAssertTrue(stillHeld, "the caller must not wait for the store")
        await fixture.store.releaseHeldCommit()
        try await waitUntil("the dispatch must settle the row") {
            await fixture.store.committedCodes(for: effect).contains("session_lost_before_write")
        }

        // Nothing more can be written on this session, so the next mutation
        // needs a new one.
        await first.loseConnection()
        let second = try await fixture.waitForReplacement()
        try await fixture.assertMutationSucceeds(on: second)
        let codes = await fixture.store.committedCodes(for: effect)
        XCTAssertEqual(codes, ["session_lost_before_write"], "the row is settled once")
        let written = await first.mutations
        XCTAssertEqual(written, [])
        let asked = await second.statusQueries
        XCTAssertEqual(asked, [], "a settled row is not asked about")
        try await fixture.assertNothingLeftOpen(dials: 2)
    }

    /// Either the write or the cancellation gets the request, never both.
    func testTheGateLetsOnlyOneOfWriteAndCancellationThrough() throws {
        let stamp = FedCatalogStamp(session: UUID(), generation: 1)
        let writtenFirst = FedManagementPreSendGate(check: nil, requiredCatalog: nil)
        try writtenFirst.checkAndNoteWriteAttempt(appliedCatalog: stamp)
        XCTAssertFalse(writtenFirst.cancelBeforeWrite())
        XCTAssertFalse(writtenFirst.wasCancelledBeforeWrite)

        let cancelledFirst = FedManagementPreSendGate(check: nil, requiredCatalog: nil)
        XCTAssertTrue(cancelledFirst.cancelBeforeWrite())
        XCTAssertTrue(cancelledFirst.wasCancelledBeforeWrite)
        XCTAssertThrowsError(try cancelledFirst.checkAndNoteWriteAttempt(appliedCatalog: stamp))

        // A request the app's own check refused is settled by its dispatch.
        let refused = FedManagementPreSendGate(check: { false }, requiredCatalog: nil)
        XCTAssertThrowsError(try refused.checkAndNoteWriteAttempt(appliedCatalog: stamp))
        XCTAssertFalse(refused.cancelBeforeWrite())
        XCTAssertFalse(refused.wasCancelledBeforeWrite)
    }

    // MARK: - A fence with nothing behind it

    func testFenceWithNothingBehindItStartsOneRecovery() async throws {
        let fixture = try await Fixture(status: .recorded(ok))
        let orphan = try await fixture.openRowThatNobodyWaitsFor()
        try await assertFenced(fixture.startMutation())
        try await waitUntil("the refusal must start a recovery") { await fixture.peer.dialCount == 2 }
        let second = try await fixture.peer.transport(at: 1)
        try await waitUntil { await fixture.store.committedTerminal(for: orphan)?.disposition == .recorded }
        try await fixture.assertMutationSucceeds(on: second)
        let asked = await second.statusQueries
        XCTAssertEqual(asked, [orphan])
        let resent = await second.mutations
        XCTAssertFalse(resent.contains(orphan))
        try await fixture.assertNothingLeftOpen(dials: 2)
    }

    /// The computer's answer cannot settle the row, so the replacement session
    /// refuses mutations as well. It has asked already, so a retry must not
    /// replace it too.
    func testFenceOnTheReplacementSessionStartsNothing() async throws {
        let fixture = try await Fixture(status: .bodyOmitted)
        let orphan = try await fixture.openRowThatNobodyWaitsFor()
        try await assertFenced(fixture.startMutation())
        try await waitUntil { await fixture.peer.dialCount == 2 }
        try await waitUntil("the recovery must end without an outcome") {
            guard case .ready = await fixture.client.state else { return false }
            return await fixture.client.recovery == nil
        }
        for _ in 0..<3 {
            try await assertFenced(fixture.startMutation())
            // A refusal registers its recovery before it reaches the caller.
            let recovery = await fixture.client.recovery
            XCTAssertNil(recovery)
        }
        let dials = await fixture.peer.dialCount
        XCTAssertEqual(dials, 2)
        let open = try await fixture.openEffects()
        XCTAssertEqual(open, [orphan])
        await fixture.client.disconnect()
    }

    // MARK: - Helpers

    private func cancelledEffect(of call: Fixture.Call) async throws -> FedEffectID {
        let error = try await trackedError(of: call)
        XCTAssertTrue(error.underlying is CancellationError, "expected CancellationError, got \(error.underlying)")
        return try XCTUnwrap(error.effect)
    }

    private func assertCancelled(
        _ call: Fixture.Call, effect: FedEffectID?, file: StaticString = #filePath, line: UInt = #line
    ) async {
        do {
            let error = try await trackedError(of: call)
            XCTAssertTrue(error.underlying is CancellationError, "got \(error.underlying)", file: file, line: line)
            XCTAssertEqual(error.effect, effect, file: file, line: line)
        } catch {
            XCTFail("the cancelled call must end at once: \(error)", file: file, line: line)
        }
    }

    private func assertFenced(
        _ call: Fixture.Call, file: StaticString = #filePath, line: UInt = #line
    ) async throws {
        let error = try await trackedError(of: call)
        XCTAssertEqual(error.failure, .mutationNotSent(code: "fenced_by_unknown_effect"), file: file, line: line)
        XCTAssertNil(error.effect, file: file, line: line)
    }

    private func trackedError(of call: Fixture.Call) async throws -> FedTrackedCallError {
        switch try await withTimeout({ await call.value }) {
        case .success(let result):
            XCTFail("expected a failure, got \(result)")
            throw FedFailure.disconnected
        case .failure(let error):
            return try XCTUnwrap(error as? FedTrackedCallError)
        }
    }
}

private final class WeakClient {
    weak var client: SubcFedClient?
}

/// One connected client with its store, clock and scripted computer.
private struct Fixture {
    typealias Call = Task<Result<FedTrackedCallResult, Error>, Never>

    let store = FedTerminalCommitRecorder(wrapping: FedMemoryStateStore())
    let clock = FedFakeClock()
    let peer: CancelPeer
    let client: SubcFedClient

    init(status: CancelPeer.StatusAnswer = .none) async throws {
        peer = CancelPeer(status: status)
        client = try await Self.connect(to: peer, store: store, clock: clock)
    }

    static func connect(
        to peer: CancelPeer, store: any FedStateStore, clock: FedFakeClock
    ) async throws -> SubcFedClient {
        let factory = RecordingDialFactory { _, context in
            let transport = await peer.nextTransport()
            let engine = FedSessionEngine(deps: .init(
                transport: transport,
                store: context.stateStore,
                // This clock never moves, so only the test ends a session.
                clock: FedFakeClock(),
                localPublicKey: context.localPublicKey,
                responderStaticPublicKey: context.responderStaticPublicKey,
                helloPolicy: try FedHelloPolicy(),
                connectionAttemptID: context.attemptID
            ))
            await peer.record(engine)
            return FedDialedSession(engine: engine, transport: transport)
        }
        let client = SubcFedClient(
            profile: try FedPublicTestSupport.humanProfile(),
            keyStore: try FedPublicTestSupport.keyStore(),
            stateStore: store,
            observedNetwork: { try! FedPublicTestSupport.observedHomeLAN() },
            clock: clock,
            dialFactory: factory
        )
        try await withTimeout { try await client.connect() }
        return client
    }

    static func startMutation(on client: SubcFedClient) -> Call {
        Task {
            do {
                return .success(try await client.callManagementTracked(
                    target: try FedManagementTarget(moduleID: "example-module"), method: "item.update", params: [:]
                ))
            } catch {
                return .failure(error)
            }
        }
    }

    func startMutation() -> Call { Self.startMutation(on: client) }

    func engine() async throws -> FedSessionEngine {
        let engine = await peer.latestEngine
        return try XCTUnwrap(engine)
    }

    func effectLog() async throws -> FedOriginEffectLog {
        let log = try await engine().originEffectLog
        return try XCTUnwrap(log)
    }

    func openEffects() async throws -> [FedEffectID] {
        try await store.unsettledEffects(forResponderPublicKey: FedPublicTestSupport.responderPublicKey()).map(\.effect)
    }

    /// Starts a read whose write never completes, so it holds the frame writer.
    func startStuckRead(on transport: CancelPeerTransport) async throws -> Task<Data, Error> {
        await transport.holdNextCallWrite()
        let client = self.client
        let read = Task {
            try await client.callManagement(
                target: try FedManagementTarget(moduleID: "example-module"), method: "item.list", params: [:]
            )
        }
        try await waitUntil("the read must hold the writer") { await transport.isHoldingWrite }
        return read
    }

    /// Opens a row on the live session behind the client's back, as an
    /// interrupted settlement would leave it.
    func openRowThatNobodyWaitsFor() async throws -> FedEffectID {
        try await store.reserveEffectSequenceAndCommitIntent(
            responderStaticPublicKey: FedPublicTestSupport.responderPublicKey(),
            peerLedgerEpoch: CancelPeerTransport.ledgerEpoch,
            peerIncarnation: CancelPeerTransport.incarnation
        )
    }

    /// Lets the client's own backoff pass until its second session is ready.
    func waitForReplacement() async throws -> CancelPeerTransport {
        try await waitUntil("the client must reconnect") {
            if case .reconnectWaiting = await client.state { clock.advance(byNanoseconds: 1_000_000_000) }
            guard await peer.dialCount == 2, case .ready = await client.state else { return false }
            return true
        }
        return try await peer.transport(at: 1)
    }

    func assertMutationSucceeds(on transport: CancelPeerTransport, index: Int = 0) async throws {
        let body = Data(#"{"later":true}"#.utf8)
        let call = startMutation()
        let effect = try await transport.waitForMutation(index: index)
        try await transport.reply(to: effect, body: body)
        let result = try await withTimeout { try await call.value.get() }
        XCTAssertEqual(result, FedTrackedCallResult(body: body, effect: effect))
    }

    /// Everything a call holds is free again, without another session.
    func assertNothingLeftOpen(dials: Int, file: StaticString = #filePath, line: UInt = #line) async throws {
        let open = try await openEffects()
        XCTAssertEqual(open, [], file: file, line: line)
        let pending = await client.pendingCallCount
        XCTAssertEqual(pending, 0, file: file, line: line)
        let laneOpen = try await effectLog().hasOpenMutatingLane
        XCTAssertFalse(laneOpen, file: file, line: line)
        let inFlight = try await engine().admissionController?.inFlightCount
        XCTAssertEqual(inFlight, 0, file: file, line: line)
        let count = await peer.dialCount
        XCTAssertEqual(count, dials, file: file, line: line)
        await client.disconnect()
    }
}

// MARK: - Scripted computer

private struct TimeoutFailure: Error {}

/// Turns a would-be hang into a test failure. It doesn't wait for the operation
/// after the time is up, because waiting for another task's value ignores
/// cancellation.
private func withTimeout<T: Sendable>(_ operation: @escaping @Sendable () async throws -> T) async throws -> T {
    let (results, continuation) = AsyncThrowingStream<T, Error>.makeStream()
    let work = Task {
        do {
            continuation.yield(try await operation())
        } catch {
            continuation.finish(throwing: error)
        }
    }
    let timer = Task {
        try await Task.sleep(nanoseconds: 5_000_000_000)
        continuation.finish(throwing: TimeoutFailure())
    }
    defer {
        work.cancel()
        timer.cancel()
    }
    for try await result in results { return result }
    throw TimeoutFailure()
}

private func waitUntil(
    _ failureMessage: String = "timed out waiting for a condition",
    _ predicate: () async throws -> Bool
) async throws {
    let start = DispatchTime.now().uptimeNanoseconds
    while try await !predicate() {
        if DispatchTime.now().uptimeNanoseconds &- start > 5_000_000_000 {
            XCTFail(failureMessage)
            throw TimeoutFailure()
        }
        try await Task.sleep(nanoseconds: 2_000_000)
    }
}

/// Hands out one scripted transport per dial, counted from zero.
private actor CancelPeer {
    /// How the computer answers an `effect_status` query.
    enum StatusAnswer: Sendable {
        case none
        case recorded(Data)
        case bodyOmitted
    }

    private let status: StatusAnswer
    private var transports: [CancelPeerTransport] = []
    private(set) var latestEngine: FedSessionEngine?
    var dialCount: Int { transports.count }

    init(status: StatusAnswer) { self.status = status }

    func nextTransport() -> CancelPeerTransport {
        let transport = CancelPeerTransport(status: status)
        transports.append(transport)
        return transport
    }

    func record(_ engine: FedSessionEngine) { latestEngine = engine }

    func transport(at index: Int) throws -> CancelPeerTransport {
        guard transports.indices.contains(index) else { throw FedFailure.disconnected }
        return transports[index]
    }
}

/// The computer's side of one session. It answers the hello, the catalog and
/// status queries, and answers a call only through `reply`.
private actor CancelPeerTransport: FedSessionByteTransport {
    static let incarnation = "00000000-0000-4000-8000-0000000000aa"
    static let ledgerEpoch = "00000000-0000-4000-8000-0000000000bb"
    private static let features: Set<String> = ["mgmt-v1", "effects-v1"]
    private static let catalog = """
    {"modules":[{"module_id":"example-module","management":{"operations":[
      {"name":"item.update","kind":"mutate"},
      {"name":"item.list","kind":"query"}
    ]}}]}
    """

    private let status: CancelPeer.StatusAnswer
    private var inbound: [Data] = []
    private var readers: [CheckedContinuation<Data, Error>] = []
    private var helloSent = false
    private var helloReceived = false
    private var lost = false
    private var holdsNextCall = false
    private var heldWrite: CheckedContinuation<Void, Never>?
    private var failsHeldWrite = false
    private var holdsClose = false
    private var heldCloses: [CheckedContinuation<Void, Never>] = []
    private var frames: [FedFrame] = []

    init(status: CancelPeer.StatusAnswer) { self.status = status }

    var isHoldingWrite: Bool { heldWrite != nil }
    var isHoldingClose: Bool { !heldCloses.isEmpty }
    var mutations: [FedEffectID] { effects { $0.knownType == .call && $0.header["mutating"] == .boolean(true) } }
    var reads: [FedEffectID] { effects { $0.knownType == .call && $0.header["mutating"] == .boolean(false) } }
    var statusQueries: [FedEffectID] { effects { $0.knownType == .effectStatus } }

    /// The next call is received, but its write returns only on `releaseWrite`.
    /// With `failing` that write throws, while reads stay open.
    func holdNextCallWrite() { holdsNextCall = true }
    func releaseWrite(failing: Bool = false) {
        failsHeldWrite = failing
        heldWrite?.resume()
        heldWrite = nil
    }

    /// Closing the transport waits for `releaseClose`, so a test can act while
    /// the client is still ending the session.
    func holdClose() { holdsClose = true }
    func releaseClose() {
        holdsClose = false
        heldCloses.forEach { $0.resume() }
        heldCloses.removeAll()
    }

    /// Every read and write fails from now on, as after a peer reset.
    func loseConnection() {
        lost = true
        readers.forEach { $0.resume(throwing: FedFailure.disconnected) }
        readers.removeAll()
    }

    func close() async {
        loseConnection()
        if holdsClose { await withCheckedContinuation { heldCloses.append($0) } }
    }

    func send(_ bytes: Data) async throws {
        if lost { throw FedFailure.disconnected }
        var decoder = FedFrameStreamDecoder(
            negotiatedMaximumBodyLength: FedFrameCodec.defaultMaximumBodyLength,
            negotiationComplete: helloReceived,
            negotiatedFeatures: Self.features
        )
        for frame in try decoder.append(bytes) {
            frames.append(frame)
            try answer(frame)
            if frame.knownType == .call, holdsNextCall {
                holdsNextCall = false
                await withCheckedContinuation { heldWrite = $0 }
                if lost || failsHeldWrite { throw FedFailure.disconnected }
            }
        }
    }

    /// A computer sends its hello right behind the handshake, before it has
    /// read anything. The phone waits for it.
    private func sendHelloOnce() throws {
        guard !helloSent else { return }
        helloSent = true
        enqueue(try FedFrameCodec.encode(FedHelloCodec.buildLocalHello(
            policy: try FedHelloPolicy(features: Self.features.sorted()),
            incarnation: Self.incarnation,
            ledgerEpoch: Self.ledgerEpoch,
            connectionAttemptID: String(repeating: "f", count: 32)
        ), negotiationComplete: false, negotiatedFeatures: []))
    }

    func receive() async throws -> Data {
        if lost { throw FedFailure.disconnected }
        try sendHelloOnce()
        if !inbound.isEmpty { return inbound.removeFirst() }
        return try await withCheckedThrowingContinuation { readers.append($0) }
    }

    nonisolated func waitForMutation(index: Int = 0) async throws -> FedEffectID {
        try await waitUntil("missing mutation \(index)") { await mutations.count > index }
        return await mutations[index]
    }

    nonisolated func waitForRead() async throws -> FedEffectID {
        try await waitUntil("missing read") { await !reads.isEmpty }
        return await reads[0]
    }

    func reply(to effect: FedEffectID, body: Data) throws {
        try enqueue(.callFrame, [
            "effect": .object(effect.asJSONObject), "k": .string("response"),
            "binary": .boolean(false), "last": .boolean(true),
        ], body: body)
    }

    private func effects(where matches: (FedFrame) -> Bool) -> [FedEffectID] {
        frames.filter(matches).compactMap { $0.header["effect"].flatMap(FedEffectID.fromJSON) }
    }

    private func answer(_ frame: FedFrame) throws {
        switch frame.knownType {
        case .hello:
            helloReceived = true
        case .catalog:
            try enqueue(.catalog, ["generation": .integer(1)], body: Data(Self.catalog.utf8))
        case .effectStatus:
            guard let effect = frame.header["effect"] else { return }
            var fields: [String: FedJSONValue] = [
                "effect": effect, "ledger_epoch": .string(Self.ledgerEpoch), "ledger_complete": .boolean(true),
                "status": .string("recorded"), "k": .string("response"),
            ]
            switch status {
            case .none:
                return
            case .recorded(let body):
                try enqueue(.effectStatusResult, fields, body: body)
            case .bodyOmitted:
                fields["body_omitted"] = .boolean(true)
                try enqueue(.effectStatusResult, fields, body: Data())
            }
        default:
            return
        }
    }

    private func enqueue(_ type: FedFrameType, _ fields: [String: FedJSONValue], body: Data) throws {
        enqueue(try FedFrameCodec.encode(
            FedFrame(type: type.rawValue, fields: fields, body: body),
            negotiationComplete: true, negotiatedFeatures: Self.features
        ))
    }

    private func enqueue(_ bytes: Data) {
        if lost { return }
        if readers.isEmpty {
            inbound.append(bytes)
        } else {
            readers.removeFirst().resume(returning: bytes)
        }
    }
}
