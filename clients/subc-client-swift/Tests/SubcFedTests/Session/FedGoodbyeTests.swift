import Foundation
import XCTest
@testable import SubcFed

/// What the computer reads when the app calls `suspend()` or `disconnect()`.
///
/// Every session here is a real client and engine over a real Noise record
/// session; only the carrier is scripted. The client's clock is a fake one, so
/// no test waits for the goodbye's time limit.
final class FedGoodbyeTests: XCTestCase {
    private enum Ending: CaseIterable {
        case suspend, disconnect

        func run(_ client: SubcFedClient) async {
            switch self {
            case .suspend: await client.suspend()
            case .disconnect: await client.disconnect()
            }
        }

        var state: FedConnectionState { self == .suspend ? .dormant : .idle }
        var reason: FedFailure { self == .suspend ? .suspended : .disconnected }
    }

    func testGoodbyeIsTheLastFrameAndAWrittenMutationStaysIndeterminate() async throws {
        for ending in Ending.allCases {
            let h = try await Harness.connected()
            let mutation = h.call("change")
            try await require { await h.peer.types.last == "call" }
            await ending.run(h.client)

            let frames = await h.peer.read
            XCTAssertEqual(frames.map(\.typeName), ["hello", "catalog", "call", "bye"])
            XCTAssertEqual(frames.last?.byeCode, "fed_shutdown")
            let closes = await h.peer.closes
            XCTAssertEqual(closes, 1, "the transport is closed when the call returns")
            let state = await h.client.state
            XCTAssertEqual(state, ending.state)
            try await require { await mutation.finished }
            let failure = await mutation.failure
            XCTAssertEqual(failure, .indeterminateMutation)
        }
    }

    /// The started write is finished before the goodbye. The mutation that
    /// waited behind it never leaves the phone. Both callers get their answers
    /// while the goodbye is still waiting.
    func testAMutationWaitingBehindAStartedWriteIsNotSent() async throws {
        for ending in Ending.allCases {
            let h = try await Harness.connected()
            await h.peer.hold("call")
            let read = h.call("read")
            try await require { await h.peer.isHolding }
            let mutation = h.call("change")
            try await require { await h.engine.frameWriterWaiterCount == 1 }

            let ended = Finished { await ending.run(h.client) }
            try await require { await mutation.finished }
            try await require { await read.finished }
            let mutationFailure = await mutation.failure
            let readFailure = await read.failure
            XCTAssertEqual(mutationFailure, .mutationNotSent(code: "session_lost_before_write"))
            XCTAssertEqual(readFailure, ending.reason)
            try await require { await h.client.state == ending.state }
            let endedEarly = await ended.finished
            XCTAssertFalse(endedEarly, "the call returns only after the transport is closed")

            await h.peer.release()
            try await require { await ended.finished }
            let types = await h.peer.types
            XCTAssertEqual(types, ["hello", "catalog", "call", "bye"])
        }
    }

    /// A computer that restarts while the app connects says goodbye in the place
    /// of its catalog. The app connects again by itself. A computer that has
    /// taken away the phone's access says so, and the app doesn't try again.
    func testAGoodbyeWhileConnecting() async throws {
        for code in ["fed_shutdown", "fed_rekey", "fed_rekey_needed"] {
            let h = try await Harness.make()
            await h.peer.refuse(code)
            try? await h.client.connect()
            // The failed attempt shows for a moment before the next one is planned.
            try await require {
                if case .reconnectWaiting = await h.client.state { return true }
                return false
            }
        }
        let h = try await Harness.make()
        await h.peer.refuse("fed_tombstoned")
        do { try await h.client.connect(); XCTFail("connected") } catch {
            XCTAssertEqual(error as? FedFailure, .protocolViolation(byeCode: "fed_tombstoned"))
        }
        let state = await h.client.state
        XCTAssertEqual(state, .disconnected(reason: .protocolViolation(byeCode: "fed_tombstoned")))
    }

    /// A computer that takes the phone's access away says so on the open
    /// session, and only there: a phone that dials afterwards gets no answer.
    /// After any other goodbye the app connects again by itself.
    func testAGoodbyeOnAnOpenSession() async throws {
        for code in ["fed_tombstoned", "fed_shutdown", "fed_rekey", "fed_protocol_violation"] {
            let h = try await Harness.connected()
            var states = await h.client.states().makeAsyncIterator()
            _ = await states.next()
            try await h.peer.push(FedFrame(type: "bye", fields: ["code": .string(code)]))
            let state = await states.next()
            if code == "fed_tombstoned" {
                XCTAssertEqual(state, .disconnected(reason: .protocolViolation(byeCode: code)))
                await drainRunnableWork()
                let later = await h.client.state
                XCTAssertEqual(later, state, "it doesn't try again")
            } else {
                XCTAssertEqual(state, .disconnected(reason: .disconnected), code)
                guard case .reconnectWaiting = await states.next() else { XCTFail(code); continue }
            }
            await h.client.disconnect()
        }
    }

    func testAMutationWhoseWriteHasStartedIsIndeterminateAndGoesOutBeforeTheGoodbye() async throws {
        for ending in Ending.allCases {
            let h = try await Harness.connected()
            await h.peer.hold("call")
            let mutation = h.call("change")
            try await require { await h.peer.isHolding }
            let ended = Finished { await ending.run(h.client) }
            try await require { await mutation.finished }
            let failure = await mutation.failure
            XCTAssertEqual(failure, .indeterminateMutation)
            await h.peer.release()
            try await require { await ended.finished }
            let types = await h.peer.types
            XCTAssertEqual(types, ["hello", "catalog", "call", "bye"])
        }
    }

    /// `stuck` is the frame the computer never reads: the goodbye itself, or
    /// one whose write had started before it.
    func testAPeerThatNeverReadsHoldsTheTransportForAtMostTheLimit() async throws {
        for ending in Ending.allCases {
            for stuck in ["bye", "call"] {
                let h = try await Harness.connected()
                await h.peer.hold(stuck)
                if stuck == "call" {
                    _ = h.call("read")
                    try await require { await h.peer.isHolding }
                }
                let ended = Finished { await ending.run(h.client) }
                try await require { await h.client.state == ending.state }
                h.clock.advance(byMilliseconds: 499)
                await drainRunnableWork()
                let closedEarly = await h.peer.closes
                XCTAssertEqual(closedEarly, 0, "\(stuck): the goodbye gets its whole time")
                h.clock.advance(byMilliseconds: 1)
                try await require { await ended.finished }
                let closes = await h.peer.closes
                XCTAssertEqual(closes, 1, "\(stuck)")

                // A write that ends after the limit must not let the goodbye follow.
                await h.peer.release()
                await drainRunnableWork()
                let byes = await h.peer.started.filter { $0 == "bye" }.count
                XCTAssertEqual(byes, stuck == "bye" ? 1 : 0)
            }
        }
    }

    func testNoGoodbyeFollowsAStartedWriteThatFails() async throws {
        let h = try await Harness.connected()
        await h.peer.hold("call")
        _ = h.call("read")
        try await require { await h.peer.isHolding }
        let ended = Finished { await h.client.suspend() }
        try await require { await h.client.state == .dormant }
        await h.peer.release(failing: true)
        try await require { await ended.finished }
        let started = await h.peer.started
        XCTAssertEqual(started, ["hello", "catalog", "call"])
        let closes = await h.peer.closes
        XCTAssertEqual(closes, 1)
    }

    /// A Noise session keeps its writes in order and closes after a failed one.
    /// This transport does neither, so the engine has to.
    func testTheEngineItselfKeepsTheGoodbyeBehindTheStartedWrite() async throws {
        for writeFails in [false, true] {
            let transport = FedLoopbackByteTransport()
            let engine = try GoodbyePeer.engine(
                transport: transport, clock: FedFakeClock(), store: FedMemoryStateStore())
            await transport.enqueueInbound(try FedFrameCodec.encode(GoodbyePeer.hello(), negotiationComplete: false))
            await transport.enqueueInbound(try FedFrameCodec.encode(
                GoodbyePeer.catalog, negotiationComplete: true, negotiatedFeatures: GoodbyePeer.features))
            try await engine.establish()
            await transport.setHoldNextSend()
            let call = Finished {
                _ = try? await engine.admitManagementCall(
                    moduleID: "sample", method: "read", params: [:],
                    policy: FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000))
            }
            try await require { await transport.isSendHeld }
            let closing = await engine.disconnectSayingGoodbye(reason: .suspended)
            await drainRunnableWork()
            let early = try await transport.sentFrames().compactMap(\.typeName)
            XCTAssertEqual(early, ["hello", "catalog"], "the goodbye must not overtake the started write")
            if writeFails { await transport.setFailNextSend(true) }
            await transport.releaseHeldSend()
            await closing?.value
            try await require { await call.finished }
            let types = try await transport.sentFrames().compactMap(\.typeName)
            XCTAssertEqual(types, writeFails ? ["hello", "catalog"] : ["hello", "catalog", "call", "bye"])
        }
    }

    /// The session's receive loop is still reading. A record that arrives now
    /// must neither close the transport nor be handled.
    func testARecordArrivingDuringTheGoodbyeDoesNotCutItOff() async throws {
        let h = try await Harness.connected()
        try await require { await h.peer.pendingReads == 1 }
        await h.peer.hold("bye")
        let ended = Finished { await h.client.suspend() }
        try await require { await h.peer.isHolding }
        try await h.peer.push(FedFrame(type: "keepalive"))
        await drainRunnableWork()
        let closes = await h.peer.closes
        XCTAssertEqual(closes, 0)
        await h.peer.release()
        try await require { await ended.finished }
        let types = await h.peer.types
        XCTAssertEqual(types.last, "bye")
    }

    /// The timer loop wakes while the goodbye is still being written, finds that
    /// its session is no longer the active one, and leaves.
    func testATimerThatComesDueDuringTheGoodbyeDoesNotCutItOff() async throws {
        let h = try await Harness.connected()
        let deadline = await h.engine.nextTimerDeadline()
        let due = try XCTUnwrap(deadline)
        // Let the loop go to sleep, then leave less time than the goodbye has.
        await drainRunnableWork()
        h.clock.advance(byNanoseconds: due - h.clock.nowNanoseconds() - 100_000_000)
        await drainRunnableWork()
        try await assertGoodbyeSurvives(on: h) { h.clock.advance(byMilliseconds: 100) }
    }

    /// Reading fails while the carrier can still write, as when the computer has
    /// closed only its sending side.
    func testAFailedReadDuringTheGoodbyeDoesNotCutItOff() async throws {
        let reads = AsyncStream<FailableReadTransport>.makeStream()
        let h = try await Harness.make { base in
            let transport = FailableReadTransport(base)
            reads.continuation.yield(transport)
            return transport
        }
        var made = reads.stream.makeAsyncIterator()
        let first = await made.next()
        let transport = try XCTUnwrap(first)
        try await h.client.connect()
        try await require { await h.peer.pendingReads == 1 }
        try await assertGoodbyeSurvives(on: h) { await transport.failRead() }
    }

    /// A keepalive is being written when the app suspends. The timer loop gets
    /// that write's error while the goodbye waits behind it.
    func testAStartedKeepaliveDoesNotCutTheGoodbyeOff() async throws {
        let h = try await Harness.connected()
        await h.peer.hold("keepalive")
        h.clock.advance(byMilliseconds: 15_000)
        try await require { await h.peer.isHolding }
        let ended = Finished { await h.client.suspend() }
        try await require { await h.client.state == .dormant }
        await drainRunnableWork()
        let closes = await h.peer.closes
        XCTAssertEqual(closes, 0)
        await h.peer.release()
        try await require { await ended.finished }
        let types = await h.peer.types
        XCTAssertEqual(types, ["hello", "catalog", "keepalive", "bye"])
    }

    /// The client asks only for the goodbye of a session that was ready, so this
    /// asks the engine itself, in both phases before that.
    func testTheEngineSaysNoGoodbyeBeforeTheSessionIsEstablished() async throws {
        let transport = FedLoopbackByteTransport()
        let engine = try GoodbyePeer.engine(
            transport: transport, clock: FedFakeClock(), store: FedMemoryStateStore())
        let establishing = Finished { try? await engine.establish() }
        let answers = [
            // The phone writes nothing before the computer's hello, and then its
            // own hello and catalog.
            (phase: FedSessionEngine.Phase.negotiating, sent: 0, frame: try FedFrameCodec.encode(
                GoodbyePeer.hello(), negotiationComplete: false)),
            (phase: .exchangingCatalog, sent: 2, frame: try FedFrameCodec.encode(
                GoodbyePeer.catalog, negotiationComplete: true, negotiatedFeatures: GoodbyePeer.features)),
        ]
        for answer in answers {
            try await require { await transport.sent.count == answer.sent }
            let before = await engine.currentPhase
            XCTAssertEqual(before, answer.phase)
            let goodbye = await engine.disconnectSayingGoodbye(reason: .suspended)
            XCTAssertNil(goodbye, "\(answer.phase)")
            await drainRunnableWork()
            let after = await engine.currentPhase
            XCTAssertEqual(after, answer.phase, "the session must be left as it was")
            await transport.enqueueInbound(answer.frame)
        }
        // Establishment goes on as if nothing had been asked.
        try await require { await establishing.finished }
        let phase = await engine.currentPhase
        XCTAssertEqual(phase, .ready)
        let types = try await transport.sentFrames().compactMap(\.typeName)
        XCTAssertEqual(types, ["hello", "catalog"])
        await engine.disconnect()
    }

    func testEndingTwiceSaysOneGoodbye() async throws {
        for second in Ending.allCases {
            let h = try await Harness.connected()
            await h.peer.hold("bye")
            let first = Finished { await h.client.suspend() }
            try await require { await h.peer.isHolding }
            let again = Finished { await second.run(h.client) }
            try await require { await h.client.state == second.state }
            await drainRunnableWork()
            let returnedEarly = await again.finished
            XCTAssertFalse(returnedEarly, "the transport is still open")
            await h.peer.release()
            try await require { await first.finished }
            try await require { await again.finished }
            await second.run(h.client)
            let started = await h.peer.started
            XCTAssertEqual(started, ["hello", "catalog", "bye"])
            let closes = await h.peer.closes
            XCTAssertEqual(closes, 1)
            let state = await h.client.state
            XCTAssertEqual(state, second.state, "the first call must not overwrite the later state")
        }
    }

    func testCancellingTheCallerStillClosesTheTransport() async throws {
        for peerReads in [true, false] {
            let h = try await Harness.connected()
            await h.peer.hold("bye")
            let ended = Finished { await h.client.suspend() }
            try await require { await h.peer.isHolding }
            ended.task.cancel()
            if peerReads { await h.peer.release() } else { h.clock.advance(byMilliseconds: 500) }
            try await require { await ended.finished }
            let closes = await h.peer.closes
            XCTAssertEqual(closes, 1)
        }
        // Cancelled before it starts.
        let h = try await Harness.connected()
        let gate = AsyncStream<Void>.makeStream()
        let ended = Finished {
            for await _ in gate.stream {}
            await h.client.suspend()
        }
        ended.task.cancel()
        try await require { await ended.finished }
        let types = await h.peer.types
        XCTAssertEqual(types.last, "bye")
        let closes = await h.peer.closes
        XCTAssertEqual(closes, 1)
    }

    func testASessionThatEndsByItselfGetsNoGoodbye() async throws {
        let losses: [(String, @Sendable (Harness) async throws -> Void)] = [
            ("reset", { await $0.peer.reset() }),
            ("peer bye", { try await $0.peer.push(FedFrame(type: "bye", fields: ["code": .string("fed_shutdown")])) }),
            ("violation", { try await $0.peer.pushHello() }),
            ("silence", { $0.clock.advance(byMilliseconds: 45_000) }),
        ]
        for (name, lose) in losses {
            let h = try await Harness.connected()
            try await require { await h.peer.pendingReads == 1 }
            await drainRunnableWork()
            try await lose(h)
            try await require {
                if case .ready = await h.client.state { return false }
                return true
            }
            await h.client.suspend()
            await h.client.disconnect()
            let started = await h.peer.started
            XCTAssertFalse(started.contains("bye"), name)
            let closes = await h.peer.closes
            XCTAssertEqual(closes, 1, name)
        }
    }

    func testASessionStillBeingSetUpGetsNoGoodbye() async throws {
        for ending in Ending.allCases {
            let h = try await Harness.make()
            await h.peer.hold("catalog")
            let connect = Finished { try? await h.client.connect() }
            try await require { await h.peer.isHolding }
            await ending.run(h.client)
            let closes = await h.peer.closes
            XCTAssertEqual(closes, 1)
            await h.peer.release()
            try await require { await connect.finished }
            let started = await h.peer.started
            XCTAssertEqual(started, ["hello", "catalog"])
        }
    }

    func testAReplacedSessionGetsNoGoodbye() async throws {
        let h = try await Harness.connected()
        try await h.client.connect()
        let started = await h.peer.started
        XCTAssertEqual(started, ["hello", "catalog"])
        let closes = await h.peer.closes
        XCTAssertEqual(closes, 1)
        await h.client.disconnect()
    }

    // MARK: - Helpers

    /// Suspends, lets `event` happen while the computer has not read the goodbye
    /// yet, and checks that the transport is closed once, and only after it.
    private func assertGoodbyeSurvives(
        on h: Harness, event: () async -> Void, file: StaticString = #filePath, line: UInt = #line
    ) async throws {
        await h.peer.hold("bye")
        let ended = Finished { await h.client.suspend() }
        try await require({ await h.peer.isHolding }, file: file, line: line)
        await event()
        await drainRunnableWork()
        let early = await h.peer.closes
        XCTAssertEqual(early, 0, "closed before the goodbye was read", file: file, line: line)
        await h.peer.release()
        try await require({ await ended.finished }, file: file, line: line)
        let types = await h.peer.types
        XCTAssertEqual(types, ["hello", "catalog", "bye"], file: file, line: line)
        let closes = await h.peer.closes
        XCTAssertEqual(closes, 1, file: file, line: line)
    }

    private func require(
        _ condition: () async throws -> Bool, file: StaticString = #filePath, line: UInt = #line
    ) async throws {
        for _ in 0..<50_000 {
            if try await condition() { return }
            await Task.yield()
        }
        XCTFail("the session did not reach the expected point", file: file, line: line)
        throw FedFailure.disconnected
    }

    /// Lets everything that can run now run, before asserting that something
    /// did not happen.
    private func drainRunnableWork() async {
        for _ in 0..<2_000 { await Task.yield() }
    }
}

/// Runs work in its own task and says when it is done, so a hang fails a test
/// instead of blocking it.
private final class Finished: Sendable {
    private actor Flag {
        private(set) var isSet = false
        func set() { isSet = true }
    }
    private let flag = Flag()
    let task: Task<Void, Never>
    var finished: Bool { get async { await flag.isSet } }

    init(_ work: @escaping @Sendable () async -> Void) {
        let flag = flag
        task = Task { await work(); await flag.set() }
    }
}

private actor CallAnswer {
    private var error: Error?
    private(set) var finished = false
    var failure: FedFailure? { error as? FedFailure }
    func finish(_ error: Error?) { self.error = error; finished = true }
}

private struct Harness: Sendable {
    let client: SubcFedClient
    let engine: FedSessionEngine
    let peer: GoodbyePeer
    let clock: FedFakeClock

    static func connected() async throws -> Self {
        let h = try await make()
        try await h.client.connect()
        return h
    }

    /// The first dial gets `peer` and `engine`; a later one gets a peer of its own.
    /// `wrapping` can put a transport of the test's own around the first one.
    static func make(
        wrapping: (any FedSessionByteTransport) -> any FedSessionByteTransport = { $0 }
    ) async throws -> Self {
        let clock = FedFakeClock(nowNanoseconds: 1_000_000_000)
        let store = FedMemoryStateStore()
        let peer = GoodbyePeer()
        let first = try session(peer: peer, clock: clock, store: store, wrapping: wrapping)
        let spare = try session(peer: GoodbyePeer(), clock: clock, store: store)
        let dials = Dials([first, spare])
        let network = try FedPublicTestSupport.observedHomeLAN()
        let client = SubcFedClient(
            profile: try FedPublicTestSupport.humanProfile(), keyStore: try FedPublicTestSupport.keyStore(),
            stateStore: store, observedNetwork: { network }, clock: clock,
            dialFactory: RecordingDialFactory { _, _ in try await dials.next() }
        )
        return Self(client: client, engine: first.engine, peer: peer, clock: clock)
    }

    private static func session(
        peer: GoodbyePeer, clock: FedFakeClock, store: any FedStateStore,
        wrapping: (any FedSessionByteTransport) -> any FedSessionByteTransport = { $0 }
    ) throws -> FedDialedSession {
        let record = try FedNoiseRecordSession(
            transportMaterial: .init(sendKey: GoodbyePeer.key, receiveKey: GoodbyePeer.key), carrier: peer)
        let transport = wrapping(FedNoiseSessionByteTransport(session: record))
        return FedDialedSession(
            engine: try GoodbyePeer.engine(transport: transport, clock: clock, store: store), transport: transport)
    }

    func call(_ method: String) -> CallAnswer {
        let answer = CallAnswer()
        Task {
            do {
                _ = try await client.callManagement(
                    target: FedManagementTarget(moduleID: "sample"), method: method, params: [:])
                await answer.finish(nil)
            } catch {
                await answer.finish(error)
            }
        }
        return answer
    }

    private actor Dials {
        private var sessions: [FedDialedSession]
        init(_ sessions: [FedDialedSession]) { self.sessions = sessions }
        func next() throws -> FedDialedSession {
            guard !sessions.isEmpty else { throw FedFailure.disconnected }
            return sessions.removeFirst()
        }
    }
}

/// Can fail the pending read and leave the transport under it open.
private actor FailableReadTransport: FedSessionByteTransport {
    private let base: any FedSessionByteTransport
    private var reader: CheckedContinuation<Data, Error>?

    init(_ base: any FedSessionByteTransport) { self.base = base }

    func send(_ bytes: Data) async throws { try await base.send(bytes) }
    func close() async { await base.close() }

    func receive() async throws -> Data {
        try await withCheckedThrowingContinuation { continuation in
            reader = continuation
            Task {
                do { finishRead(.success(try await base.receive())) } catch { finishRead(.failure(error)) }
            }
        }
    }

    func failRead() { finishRead(.failure(FedFailure.disconnected)) }

    private func finishRead(_ result: Result<Data, Error>) {
        reader?.resume(with: result)
        reader = nil
    }
}

/// The computer's end of the carrier. It answers the hello and the catalog and
/// never answers a call. A held write returns only when the test releases it:
/// neither cancellation nor closing ends it, like a carrier that is stuck.
private actor GoodbyePeer: FedNoiseMessageCarrier {
    static let key = Data(repeating: 0x55, count: 32)
    static let features: Set<String> = ["mgmt-v1", "effects-v1"]
    static let catalog = FedFrame(type: "catalog", fields: ["generation": .integer(1)], body: Data("""
    {"modules":[{"module_id":"sample","management":{"operations":[
      {"name":"read","kind":"query"},{"name":"change","kind":"mutate"}
    ]}}]}
    """.utf8))

    static func hello() throws -> FedFrame {
        FedHelloCodec.buildLocalHello(
            policy: try FedHelloPolicy(features: features.sorted()),
            incarnation: "00000000-0000-4000-8000-0000000000aa",
            ledgerEpoch: "00000000-0000-4000-8000-0000000000bb",
            connectionAttemptID: String(repeating: "b", count: 32)
        )
    }

    /// The phone's engine for a session with this computer.
    static func engine(
        transport: any FedSessionByteTransport, clock: FedFakeClock, store: any FedStateStore
    ) throws -> FedSessionEngine {
        FedSessionEngine(deps: .init(
            transport: transport, store: store, clock: clock,
            localPublicKey: try FedPublicTestSupport.localPublicKey(),
            responderStaticPublicKey: try FedPublicTestSupport.responderPublicKey(),
            helloPolicy: try FedHelloPolicy(features: features.sorted()),
            connectionAttemptID: String(repeating: "a", count: 32)
        ))
    }

    /// Types of the frames whose write began, and the frames read whole.
    private(set) var started: [String] = []
    private(set) var read: [FedFrame] = []
    private(set) var closes = 0
    private var heldType: String?
    private var held: CheckedContinuation<Void, Error>?
    private var sendNonce: UInt64 = 0
    private var receiveNonce: UInt64 = 0
    private var inbound: [Data] = []
    private var reader: CheckedContinuation<Data, Error>?
    private var helloSent = false
    /// The code of a goodbye in the place of its catalog.
    private var refusal: String?

    func refuse(_ code: String) { refusal = code }

    var types: [String] { read.compactMap(\.typeName) }
    var isHolding: Bool { held != nil }
    var pendingReads: Int { reader == nil ? 0 : 1 }

    func hold(_ type: String) { heldType = type }

    func release(failing: Bool = false) {
        let write = held
        held = nil
        if failing { write?.resume(throwing: FedFailure.disconnected) } else { write?.resume() }
    }

    func sendNoiseMessage(_ message: Data) async throws {
        if closes > 0 { throw FedNoiseError.transportClosed }
        let bytes = try FedNoiseChaChaPoly.open(message, key: Self.key, nonce: sendNonce, authenticatedData: Data())
        sendNonce += 1
        let frame = try FedFrameCodec.decode(
            bytes, negotiationComplete: !read.isEmpty, negotiatedFeatures: read.isEmpty ? [] : Self.features)
        let type = frame.typeName ?? ""
        started.append(type)
        if type == heldType {
            heldType = nil
            try await withCheckedThrowingContinuation { held = $0 }
        }
        read.append(frame)
        switch type {
        case "catalog":
            try push(refusal.map { FedFrame(type: "bye", fields: ["code": .string($0)]) } ?? Self.catalog)
        default: break
        }
    }

    /// A second hello on an established session breaks the protocol.
    func pushHello(negotiated: Bool = true) throws {
        try push(Self.hello(), negotiated: negotiated)
    }

    func push(_ frame: FedFrame, negotiated: Bool = true) throws {
        let bytes = try FedFrameCodec.encode(
            frame, negotiationComplete: negotiated, negotiatedFeatures: negotiated ? Self.features : [])
        let record = try FedNoiseChaChaPoly.seal(bytes, key: Self.key, nonce: receiveNonce, authenticatedData: Data())
        receiveNonce += 1
        if let reader { self.reader = nil; reader.resume(returning: record) } else { inbound.append(record) }
    }

    func receiveNoiseMessage() async throws -> Data {
        if closes > 0 { throw FedNoiseError.transportClosed }
        // A computer sends its hello right behind the handshake, before it has
        // read anything. The phone waits for it.
        if !helloSent {
            helloSent = true
            try pushHello(negotiated: false)
        }
        if !inbound.isEmpty { return inbound.removeFirst() }
        return try await withCheckedThrowingContinuation { reader = $0 }
    }

    func reset() { failRead() }

    func close() async {
        closes += 1
        failRead()
    }

    private func failRead() {
        reader?.resume(throwing: FedNoiseError.transportClosed)
        reader = nil
    }
}
