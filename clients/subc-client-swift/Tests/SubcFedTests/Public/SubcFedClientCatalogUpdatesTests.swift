import Foundation
import XCTest
@testable import SubcFed

final class SubcFedClientCatalogUpdatesTests: XCTestCase {
    private let features: Set<String> = ["mgmt-v1", "effects-v1"]
    private let addedOperation = #"{"modules":[{"module_id":"catalog-test","management":{"operations":[{"name":"key.status","kind":"query"}]}}]}"#
    private let queryAndMutation = #"{"modules":[{"module_id":"catalog-test","management":{"operations":[{"name":"key.status","kind":"query"},{"name":"key.update","kind":"mutate"}]}}]}"#

    func testCatalogStampRefusesIdenticalSnapshotReappliedBeforePreparation() async throws {
        let (client, session, store) = try await connectForStampTest()
        let proof = try await client.appliedCatalog()
        XCTAssertEqual(try proof.lookupOperation(moduleID: "catalog-test", method: "key.status").kind, "query")
        _ = try await session.engine.processInboundBytes(snapshot(generation: 42, body: queryAndMutation))

        let before = try await store.snapshot()
        let effect = try await captureCatalogRefusal(proof.stamp) {
            try await client.callManagementTracked(method: "key.status", params: [:], requireCatalog: proof.stamp)
        }
        XCTAssertNil(effect)
        let after = try await store.snapshot()
        XCTAssertEqual(after, before)
        try await assertNoCalls(on: session)
    }

    func testCatalogStampRefusesRestoredOperationBeforeMutationIntent() async throws {
        let (client, session, store) = try await connectForStampTest()
        let target = try FedManagementTarget(moduleID: "catalog-test")
        let proof = try await client.appliedCatalog()
        let operation = try proof.lookupOperation(moduleID: target.moduleID, method: "key.update")
        _ = try await session.engine.processInboundBytes(snapshot(generation: 42, body: addedOperation))
        let removed = try await client.appliedCatalog()
        XCTAssertThrowsError(try removed.lookupOperation(moduleID: target.moduleID, method: "key.update")) {
            XCTAssertEqual($0 as? FedFailure, .catalogTargetUnavailable)
        }
        XCTAssertEqual(try proof.lookupOperation(moduleID: target.moduleID, method: "key.update"), operation)
        _ = try await session.engine.processInboundBytes(snapshot(generation: 43, body: queryAndMutation))
        let restored = try await client.lookupOperation(moduleID: target.moduleID, method: "key.update")
        XCTAssertEqual(restored, operation)

        let before = try await store.snapshot()
        let effect = try await captureCatalogRefusal(proof.stamp) {
            try await client.callManagementTracked(target: target, method: "key.update", params: [:], requireCatalog: proof.stamp)
        }
        XCTAssertNil(effect)
        let after = try await store.snapshot()
        XCTAssertEqual(after, before, "a preparation refusal must not even reserve an effect sequence")
        let nextEffect = FedEffectID(incarnation: before.global.localIncarnation, seq: before.global.nextEffectSequence)
        let retained = try await store.retainedOutcome(of: nextEffect)
        XCTAssertNil(retained)
        try await assertNoCalls(on: session)
    }

    func testCatalogStampFromPreviousSessionIsRefusedAfterRedial() async throws {
        let store = FedMemoryStateStore()
        let sessions = try await makeSessions(store: store, count: 2, initialCatalog: queryAndMutation)
        let client = try makeClient(store: store, sessions: sessions)
        addTeardownBlock { await client.disconnect() }
        try await client.connect()
        let proof = try await client.appliedCatalog()
        let target = try FedManagementTarget(moduleID: "catalog-test")
        _ = try proof.lookupOperation(moduleID: target.moduleID, method: "key.status")
        await client.disconnect()
        try await client.connect()

        // Even when the fresh session installs the same wire catalog and generation,
        // it cannot satisfy a proof taken on the old connection.
        let effect = try await captureCatalogRefusal(proof.stamp) {
            try await client.callManagementTracked(
                target: target, method: "key.status", params: [:], payload: Data([1]), requireCatalog: proof.stamp)
        }
        XCTAssertNil(effect)
        for session in sessions { try await assertNoCalls(on: session) }
    }

    func testCatalogStampMismatchAtFirstMutationWriteRetainsNotSent() async throws {
        let (client, session, store) = try await connectForStampTest()
        let proof = try await client.appliedCatalog()
        _ = try proof.lookupOperation(moduleID: "catalog-test", method: "key.update")
        let (transport, blocker) = try await holdFrameWriter(on: session)
        let call = Task {
            try await captureCatalogRefusal(proof.stamp) {
                try await client.callManagementTracked(method: "key.update", params: [:], requireCatalog: proof.stamp)
            }
        }
        try await waitForStampCondition { await session.engine.frameWriterWaiterCount == 1 }
        _ = try await session.engine.processInboundBytes(snapshot(generation: 42, body: addedOperation))
        await transport.releaseHeldSend()
        try await blocker.value

        let assigned = try await call.value
        let calls = try await transport.sentFrames().filter { $0.knownType == .call }
        XCTAssertEqual(calls.count, 1, "only the unrelated call that held the writer was sent")
        let effect = try XCTUnwrap(assigned)
        let retained = try await store.retainedOutcome(of: effect)
        guard retained?.disposition == .notSent else {
            XCTFail("expected a retained not-sent outcome, got \(String(describing: retained?.disposition))")
            return
        }
        do {
            _ = try await client.settledOutcome(of: effect, timeout: .seconds(2))
            XCTFail("a first-write catalog refusal must settle as not sent")
        } catch {
            XCTAssertEqual(error as? FedFailure, .mutationNotSent(code: "fed_catalog_changed"))
        }
    }

    func testCatalogStampMismatchSkipsPreSendCheckBeforeConsumerSeesReplacement() async throws {
        let (client, session, store) = try await connectForStampTest()
        let updates = await client.catalogUpdates()
        let installed = try await nextUpdate(from: updates)
        XCTAssertEqual(installed?.generation, 1)
        let target = try FedManagementTarget(moduleID: "catalog-test")
        let proof = try await client.appliedCatalog()
        _ = try proof.lookupOperation(moduleID: target.moduleID, method: "key.status")
        let (transport, blocker) = try await holdFrameWriter(on: session)
        let before = try await store.snapshot()
        let probe = FedPreSendProbe()
        let call = Task {
            try await captureCatalogRefusal(proof.stamp) {
                try await client.callManagementTracked(
                    target: target, method: "key.status", params: [:], preSendCheck: { probe.check() }, requireCatalog: proof.stamp)
            }
        }
        try await waitForStampCondition { await session.engine.frameWriterWaiterCount == 1 }
        let replacement = #"{"modules":[{"module_id":"catalog-test","management":{"operations":[{"name":"key.status","kind":"mutate"}]}}]}"#
        _ = try await session.engine.processInboundBytes(snapshot(generation: 42, body: replacement))
        // The app has not pulled the replacement update from the stream yet.
        await transport.releaseHeldSend()
        try await blocker.value
        let effect = try await call.value
        XCTAssertNil(effect)
        XCTAssertTrue(probe.events.isEmpty, "a stale stamp must veto before the app's check")
        let after = try await store.snapshot()
        XCTAssertEqual(after.destinations, before.destinations, "the refused query must leave no ledger row")
        let queryID = FedEffectID(incarnation: before.global.localIncarnation, seq: before.global.nextEffectSequence)
        let retained = try await store.retainedOutcome(of: queryID)
        XCTAssertNil(retained)
        let calls = try await transport.sentFrames().filter { $0.knownType == .call }
        XCTAssertEqual(calls.count, 1, "only the unrelated call that held the writer was sent")
        let updated = try await nextUpdate(from: updates)
        XCTAssertEqual(updated?.generation, 2)
    }

    func testInstallAndSecondSnapshotPublishAfterOperationsAreAvailable() async throws {
        let store = FedMemoryStateStore()
        let sessions = try await makeSessions(store: store)
        let client = try makeClient(store: store, sessions: sessions)
        let updates = await client.catalogUpdates()
        addTeardownBlock { await client.disconnect() }

        try await client.connect()
        let installed = try await nextUpdate(from: updates)
        XCTAssertEqual(installed?.generation, 1)
        do {
            _ = try await client.lookupOperation(moduleID: "catalog-test", method: "key.status")
            XCTFail("operation must not exist in the initial empty catalog")
        } catch {
            XCTAssertEqual(error as? FedFailure, .catalogTargetUnavailable)
        }

        let transport = try XCTUnwrap(sessions[0].transport as? FedLoopbackByteTransport)
        await transport.enqueueInbound(try snapshot(generation: 42, body: addedOperation))
        let changed = try await nextUpdate(from: updates)
        XCTAssertEqual(changed?.generation, 2)
        let operation = try await client.lookupOperation(moduleID: "catalog-test", method: "key.status")
        XCTAssertEqual(operation.name, "key.status")
    }

    func testUnchangedSnapshotsAdvanceGenerationAndBufferOnlyNewest() async throws {
        let store = FedMemoryStateStore()
        let sessions = try await makeSessions(store: store)
        let client = try makeClient(store: store, sessions: sessions)
        let updates = await client.catalogUpdates()
        addTeardownBlock { await client.disconnect() }
        try await client.connect()
        let installed = try await nextUpdate(from: updates)
        XCTAssertEqual(installed?.generation, 1)

        // Both snapshots arrive in one transport chunk, with unchanged contents.
        let bytes = try snapshot(generation: 42) + snapshot(generation: 43)
        _ = try await sessions[0].engine.processInboundBytes(bytes)
        let newest = try await nextUpdate(from: updates)
        XCTAssertEqual(newest?.generation, 3)
        let lateUpdates = await client.catalogUpdates()
        let replayed = try await nextUpdate(from: lateUpdates)
        XCTAssertEqual(replayed?.generation, 3)
    }

    func testRejectedAndMalformedSnapshotsDoNotYield() async throws {
        let store = FedMemoryStateStore()
        let sessions = try await makeSessions(store: store)
        var client: SubcFedClient? = try makeClient(store: store, sessions: sessions)
        addTeardownBlock { [weak client] in await client?.disconnect() }
        let updates = await client!.catalogUpdates()
        try await client!.connect()
        let installed = try await nextUpdate(from: updates)
        XCTAssertEqual(installed?.generation, 1)

        for generation in [UInt64(41), 40] {
            _ = try await sessions[0].engine.processInboundBytes(snapshot(generation: generation, body: addedOperation))
        }
        var malformed = try snapshot(generation: 42)
        malformed[malformed.count - 1] = 0x7B
        do {
            _ = try await sessions[0].engine.processInboundBytes(malformed)
            XCTFail("malformed snapshot must fail")
        } catch {
            guard case .invalidCatalog? = error as? FedFrameError else { throw error }
        }
        do {
            _ = try await client!.lookupOperation(moduleID: "catalog-test", method: "key.status")
            XCTFail("rejected snapshots must not add operations")
        } catch {
            XCTAssertEqual(error as? FedFailure, .catalogTargetUnavailable)
        }

        // Finish and drain the stream, rather than timing an absence of events.
        await client!.disconnect()
        client = nil
        let unexpected = try await nextUpdate(from: updates)
        XCTAssertNil(unexpected)
    }

    func testSubscriberAfterInstallImmediatelyReceivesCurrentGeneration() async throws {
        let store = FedMemoryStateStore()
        let sessions = try await makeSessions(store: store)
        let client = try makeClient(store: store, sessions: sessions)
        addTeardownBlock { await client.disconnect() }
        try await client.connect()

        let updates = await client.catalogUpdates()
        let installed = try await nextUpdate(from: updates)
        XCTAssertEqual(installed?.generation, 1)
    }

    func testStreamAndGenerationSurviveDisconnectAndReconnect() async throws {
        let store = FedMemoryStateStore()
        let sessions = try await makeSessions(store: store, count: 2)
        let client = try makeClient(store: store, sessions: sessions)
        let updates = await client.catalogUpdates()
        addTeardownBlock { await client.disconnect() }
        try await client.connect()
        let first = try await nextUpdate(from: updates)
        XCTAssertEqual(first?.generation, 1)

        await client.disconnect()
        try await client.connect()
        let reconnected = try await nextUpdate(from: updates)
        XCTAssertEqual(reconnected?.generation, 2)
        _ = try await sessions[1].engine.processInboundBytes(snapshot(generation: 42))
        let changed = try await nextUpdate(from: updates)
        XCTAssertEqual(changed?.generation, 3)
    }

    func testUninstalledClientFinishesStreamOnDeinitWithoutAnUpdate() async throws {
        var client: SubcFedClient? = try makeClient(store: FedMemoryStateStore(), sessions: [])
        let updates = await client!.catalogUpdates()
        client = nil
        let update = try await nextUpdate(from: updates)
        XCTAssertNil(update)
    }
}

private extension SubcFedClientCatalogUpdatesTests {
    func connectForStampTest() async throws -> (SubcFedClient, FedDialedSession, FedMemoryStateStore) {
        let store = FedMemoryStateStore()
        let sessions = try await makeSessions(store: store, initialCatalog: queryAndMutation)
        let client = try makeClient(store: store, sessions: sessions)
        addTeardownBlock { await client.disconnect() }
        try await client.connect()
        return (client, sessions[0], store)
    }

    func holdFrameWriter(on session: FedDialedSession) async throws -> (FedLoopbackByteTransport, Task<Void, Error>) {
        let transport = try XCTUnwrap(session.transport as? FedLoopbackByteTransport)
        let first = try await session.engine.prepareManagementCall(
            moduleID: "catalog-test", method: "key.status", params: [:], policy: FedAdmissionPolicySnapshot())
        await transport.setHoldNextSend()
        let blocker = Task { try await session.engine.dispatchPreparedCall(first) }
        addTeardownBlock {
            await transport.releaseHeldSend()
            _ = await blocker.result
            await session.engine.releasePermit(first.permit)
        }
        try await waitForStampCondition { await transport.isSendHeld }
        return (transport, blocker)
    }

    func captureCatalogRefusal(
        _ required: FedCatalogStamp, file: StaticString = #filePath, line: UInt = #line,
        call: @escaping @Sendable () async throws -> FedTrackedCallResult
    ) async throws -> FedEffectID? {
        do {
            _ = try await withThrowingTaskGroup(of: FedTrackedCallResult.self) { group in
                group.addTask { try await call() }
                group.addTask {
                    try await Task.sleep(nanoseconds: 3_000_000_000)
                    throw StampTestTimedOut()
                }
                defer { group.cancelAll() }
                return try await group.next()!
            }
            XCTFail("a stale catalog stamp must refuse the call", file: file, line: line)
            return nil
        } catch let error as FedTrackedCallError {
            XCTAssertEqual(error.underlying as? FedCatalogChanged, FedCatalogChanged(required: required), file: file, line: line)
            return error.effect
        } catch {
            XCTFail("expected a tracked catalog refusal, got \(error)", file: file, line: line)
            return nil
        }
    }

    struct StampTestTimedOut: Error {}

    func waitForStampCondition(_ ready: () async -> Bool) async throws {
        let start = DispatchTime.now().uptimeNanoseconds
        while await !ready() {
            guard DispatchTime.now().uptimeNanoseconds - start < 3_000_000_000 else { throw StampTestTimedOut() }
            try await Task.sleep(nanoseconds: 2_000_000)
        }
    }

    func assertNoCalls(on session: FedDialedSession, file: StaticString = #filePath, line: UInt = #line) async throws {
        let transport = try XCTUnwrap(session.transport as? FedLoopbackByteTransport)
        let calls = try await transport.sentFrames().filter { $0.knownType == .call }
        XCTAssertTrue(calls.isEmpty, "even one call frame means the refusal was too late", file: file, line: line)
    }

    func makeSessions(store: FedMemoryStateStore, count: Int = 1,
                      initialCatalog: String = #"{"modules":[]}"#) async throws -> [FedDialedSession] {
        var sessions: [FedDialedSession] = []
        for _ in 0..<count {
            let transport = FedLoopbackByteTransport()
            let policy = try FedHelloPolicy(features: features.sorted())
            let engine = FedSessionEngine(deps: .init(
                transport: transport, store: store, clock: FedFakeClock(),
                localPublicKey: try FedPublicTestSupport.localPublicKey(),
                responderStaticPublicKey: try FedPublicTestSupport.responderPublicKey(),
                helloPolicy: policy, connectionAttemptID: String(repeating: "c", count: 32)
            ))
            let hello = FedHelloCodec.buildLocalHello(
                policy: policy, incarnation: "00000000-0000-4000-8000-0000000000aa",
                ledgerEpoch: "00000000-0000-4000-8000-0000000000bb",
                connectionAttemptID: String(repeating: "d", count: 32)
            )
            await transport.enqueueInbound(try FedFrameCodec.encode(hello, negotiationComplete: false))
            // Wire generations need not start at 1 or continue across sessions.
            await transport.enqueueInbound(try snapshot(generation: 41, body: initialCatalog))
            sessions.append(FedDialedSession(engine: engine, transport: transport))
        }
        return sessions
    }

    func makeClient(store: FedMemoryStateStore, sessions: [FedDialedSession]) throws -> SubcFedClient {
        let network = try FedPublicTestSupport.observedHomeLAN()
        return SubcFedClient(
            profile: try FedPublicTestSupport.humanProfile(),
            keyStore: try FedPublicTestSupport.keyStore(), stateStore: store,
            observedNetwork: { network }, managementTarget: try FedManagementTarget(moduleID: "catalog-test"), clock: FedFakeClock(),
            dialFactory: CatalogUpdateDialFactory(sessions: sessions)
        )
    }

    func snapshot(generation: UInt64, body: String = #"{"modules":[]}"#) throws -> Data {
        try FedFrameCodec.encode(
            FedFrame(type: FedFrameType.catalog.rawValue, fields: ["generation": .integer(generation)],
                     body: Data(body.utf8)),
            negotiationComplete: true, negotiatedFeatures: features
        )
    }

    struct TimedOutWaitingForCatalogUpdate: Error {}

    func nextUpdate(from updates: AsyncStream<FedCatalogUpdate>) async throws -> FedCatalogUpdate? {
        try await withThrowingTaskGroup(of: FedCatalogUpdate?.self) { group in
            group.addTask {
                var iterator = updates.makeAsyncIterator()
                return await iterator.next()
            }
            group.addTask {
                try await Task.sleep(nanoseconds: 2_000_000_000)
                throw TimedOutWaitingForCatalogUpdate()
            }
            defer { group.cancelAll() }
            return try await group.next()!
        }
    }
}

private actor CatalogUpdateDialFactory: FedCandidateDialFactory {
    private var sessions: [FedDialedSession]

    init(sessions: [FedDialedSession]) {
        self.sessions = sessions
    }

    func dial(candidate: FedPeerCandidate, context: FedDialAttemptContext) async throws -> FedDialedSession {
        guard !sessions.isEmpty else { throw FedFailure.disconnected }
        return sessions.removeFirst()
    }
}
