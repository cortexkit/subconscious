import Foundation
import XCTest
@testable import SubcFed

/// `SubcFedClient.callManagementTracked` and `settledOutcome(of:)`: a mutation
/// whose reply was lost is resolved once reconciliation settles it, without
/// calling the module again. A result or refusal is the one the module
/// recorded; "not sent" and "may have arrived" are conclusions reconciliation
/// reaches when the module recorded nothing it can report.
///
/// Each test drives a real client, session engine and store against a
/// scripted computer (`ScriptedPeerTransport`). If the transport closes before
/// a reply, or a reply does not settle the mutation, the next session reconciles
/// the unsettled mutation over `effect_status`.
final class SubcFedClientSettledOutcomeTests: XCTestCase {
    private let peerIncarnation = "00000000-0000-4000-8000-0000000000aa"
    private let liveEpoch = "00000000-0000-4000-8000-0000000000bb"
    private let restartedIncarnation = "00000000-0000-4000-8000-0000000000cc"
    private let restartedEpoch = "00000000-0000-4000-8000-0000000000ee"
    private let catalogJSON = """
    {"modules":[{"module_id":"example-module","management":{"operations":[
      {"name":"item.update","kind":"mutate"},
      {"name":"item.list","kind":"query"}
    ]}}]}
    """

    // MARK: - Lost reply, recovered

    func testConnectionObserverKeepsRecoveringClientAndGetsRecordedResult() async throws {
        let clock = FedFakeClock()
        let body = Data(#"{"recovered":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: true)
        }
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock)
        addTeardownBlock { await client.disconnect() }
        let originalSession = try await readySessionID(of: client)
        let states = await client.states()
        let observedNonReady = FinishFlag()
        let observerFinished = FinishFlag()
        let observer = Task {
            var events: [FedConnectionState] = []
            for await state in states {
                events.append(state)
                let snapshot = await client.connection
                if case .ready = snapshot.state {
                    // Keep consuming the state stream through the actual ready publication.
                    if case .ready(let id) = state, id != originalSession { break }
                } else {
                    if snapshot.recovery == nil {
                        await client.disconnect()
                        await observerFinished.mark()
                        return (events, true)
                    }
                    await observedNonReady.mark()
                }
            }
            await observerFinished.mark()
            return (events, false)
        }
        defer { observer.cancel() }

        let target = try FedManagementTarget(moduleID: "example-module")
        let first = try await peer.transport(at: 0)
        let (call, finished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: first, mutating: true)
        await first.close()
        try await waitUntil {
            if case .reconnectWaiting = await client.state { return true }
            return await observerFinished.isSet
        }
        if await observerFinished.isSet {
            return XCTFail("the app disconnected a client whose write was still recovering")
        }
        try await waitUntil { await observedNonReady.isSet }
        let waiting = await client.connection
        let recovery = try XCTUnwrap(waiting.recovery)
        XCTAssertEqual(recovery.effects, 1)

        let read = Task { try await client.callManagement(target: target, method: "item.list", params: [:]) }
        defer { read.cancel() }
        try await waitUntil("a query must wait for a replacement instead of failing disconnected") {
            await client.mutationRecoveryWaiterCount == 2
        }
        clock.advance(byMilliseconds: 1_000)
        let replacement = try await waitForRecovery(on: peer, client: client)
        let readEffect = try await waitForCall(on: replacement, mutating: false)
        try await replacement.reply(to: readEffect, body: body)
        let readBody = try await read.value
        XCTAssertEqual(readBody, body)
        let ready = await client.connection
        XCTAssertEqual(ready.recovery, recovery, "ready alone does not finish recovery")
        try await waitUntil { await observerFinished.isSet }
        let (events, disconnected) = await observer.value
        XCTAssertFalse(disconnected)
        XCTAssertTrue(events.contains(.disconnected(reason: .disconnected)))
        XCTAssertTrue(events.contains { if case .dialing = $0 { return true }; return false })
        await replacement.releaseHeld()
        try await waitUntil { await finished.isSet }
        let result = try await call.value.get()
        XCTAssertEqual(result, FedTrackedCallResult(body: body, effect: effect))
        let settled = await client.connection
        XCTAssertEqual(settled.state, ready.state)
        XCTAssertNil(settled.recovery)
    }

    func testRecoveryUpdatesReplayCurrentValueAndYieldSetAndClear() async throws {
        let body = Data(#"{"recorded":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: true)
        }
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer)
        addTeardownBlock { await client.disconnect() }
        let updates = await client.recoveryUpdates()
        let (call, finished, _) = try await startAdvisoryRecovery(client: client, peer: peer)
        let replacement = try await waitForRecovery(on: peer, client: client)
        let visible = await client.recovery
        XCTAssertEqual(visible?.effects, 1)
        let late = await client.recoveryUpdates()
        await replacement.releaseHeld()
        try await waitUntil { await finished.isSet }
        _ = try await call.value.get()
        let history = try await withTimeout {
            var iterator = updates.makeAsyncIterator()
            return [await iterator.next(), await iterator.next(), await iterator.next()]
        }
        let lateHistory = try await withTimeout {
            var iterator = late.makeAsyncIterator()
            return [await iterator.next(), await iterator.next()]
        }
        XCTAssertEqual(history, [.some(nil), .some(visible), .some(nil)])
        XCTAssertEqual(lateHistory, [.some(visible), .some(nil)])
    }

    func testRecoveryRetriesFailedReplacementDialWithinOriginalDeadline() async throws {
        let clock = FedFakeClock()
        let body = Data(#"{"recorded":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: true)
        }
        let dials = DialAttempts(failures: [2])
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock,
                                                   beforeDial: { try await dials.record($0) })
        addTeardownBlock { await client.disconnect() }
        let (call, finished, effect) = try await startAdvisoryRecovery(client: client, peer: peer)
        let retry = try await waitForReconnect(client)
        XCTAssertEqual(retry.recovery.effects, 1)
        XCTAssertLessThan(retry.deadline, retry.recovery.deadlineNanoseconds)
        clock.advance(byNanoseconds: retry.deadline - clock.nowNanoseconds())
        let replacement = try await waitForRecovery(on: peer, client: client)
        let visible = await client.recovery
        XCTAssertEqual(visible, retry.recovery)
        await replacement.releaseHeld()
        try await waitUntil { await finished.isSet }
        let result = try await call.value.get()
        XCTAssertEqual(result, FedTrackedCallResult(body: body, effect: effect))
        let attempted = await dials.candidates
        XCTAssertEqual(attempted.count, 3)
    }

    /// The computer may come back as another version, so a lookup never
    /// answers from the catalog of the session that was lost.
    func testLookupsWaitForTheReplacementAndAnswerFromItsCatalog() async throws {
        let clock = FedFakeClock()
        let body = Data(#"{"recorded":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: true)
        }
        let dials = DialAttempts(failures: [2])
        let client = try await makeConnectedClient(
            store: FedMemoryStateStore(), peer: peer, clock: clock,
            replacementCatalogJSON: catalogJSON.replacingOccurrences(of: #""item.list""#, with: #""item.search""#),
            beforeDial: { try await dials.record($0) })
        addTeardownBlock { await client.disconnect() }
        _ = try await client.lookupOperation(moduleID: "example-module", method: "item.list")
        let (call, finished, _) = try await startAdvisoryRecovery(client: client, peer: peer)
        let retry = try await waitForReconnect(client)

        let new = Task { try await client.lookupOperation(moduleID: "example-module", method: "item.search") }
        let old = Task { try await client.lookupOperation(moduleID: "example-module", method: "item.list") }
        let catalog = Task { try await client.appliedCatalog() }
        try await waitUntil("three lookups wait beside the lost call") { await client.mutationRecoveryWaiterCount == 4 }

        clock.advance(byNanoseconds: retry.deadline - clock.nowNanoseconds())
        let replacement = try await waitForRecovery(on: peer, client: client)
        // The new session is enough: the lost call is still unsettled here.
        let found = try await withTimeout { try await new.value }
        XCTAssertEqual(found.kind, "query")
        let proof = try await withTimeout { try await catalog.value }
        XCTAssertNoThrow(try proof.lookupOperation(moduleID: "example-module", method: "item.search"))
        do {
            _ = try await withTimeout { try await old.value }
            XCTFail("the new catalog doesn't have the old operation")
        } catch {
            XCTAssertNotEqual(error as? FedFailure, .disconnected)
        }
        let settledEarly = await finished.isSet
        XCTAssertFalse(settledEarly)
        await replacement.releaseHeld()
        _ = try await call.value.get()
    }

    func testAWaitingLookupEndsWithTheRecoveryOrItsOwnTask() async throws {
        let clock = FedFakeClock()
        let policy = FedDialPolicy(carrierConnect: .milliseconds(20), webSocketUpgrade: .milliseconds(20),
                                   relayAuthentication: .milliseconds(20), noiseHandshake: .milliseconds(20),
                                   fedNegotiation: .milliseconds(20))
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let dials = DialAttempts(failures: [2])
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock, dialPolicy: policy,
                                                   beforeDial: { try await dials.record($0) })
        addTeardownBlock { await client.disconnect() }
        let (call, finished, _) = try await startAdvisoryRecovery(client: client, peer: peer)
        _ = try await waitForReconnect(client)
        let kept = Task { try await client.lookupOperation(moduleID: "example-module", method: "item.list") }
        let left = Task { try await client.lookupOperation(moduleID: "example-module", method: "item.list") }
        try await waitUntil { await client.mutationRecoveryWaiterCount == 3 }

        left.cancel()
        do {
            _ = try await withTimeout { try await left.value }
            XCTFail("a cancelled lookup must not answer")
        } catch { XCTAssertTrue(error is CancellationError) }

        clock.advance(byMilliseconds: 120)
        do {
            _ = try await withTimeout { try await kept.value }
            XCTFail("no session came of the recovery")
        } catch { XCTAssertEqual(error as? FedFailure, .disconnected) }
        try await waitUntil { await finished.isSet }
        _ = await call.value

        // Nothing is being replaced any more, so there is nothing to wait for.
        do {
            _ = try await withTimeout { try await client.lookupOperation(moduleID: "example-module", method: "item.list") }
            XCTFail("there is no session")
        } catch { XCTAssertEqual(error as? FedFailure, .disconnected) }
    }

    func testRecoveryQueriesAgainIfReadyReplacementLosesStatusAnswers() async throws {
        let clock = FedFakeClock()
        let body = Data(#"{"recorded":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: true)
        }
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock)
        addTeardownBlock { await client.disconnect() }
        let (call, finished, effect) = try await startAdvisoryRecovery(client: client, peer: peer)
        let replacement = try await waitForRecovery(on: peer, client: client)
        let originalRecovery = await client.recovery
        let replacementID = try await readySessionID(of: client)
        await replacement.close()
        let retry = try await waitForReconnect(client)
        XCTAssertEqual(originalRecovery, retry.recovery)
        clock.advance(byNanoseconds: retry.deadline - clock.nowNanoseconds())
        try await waitUntil { await peer.dialCount == 3 }
        let next = try await peer.transport(at: 2)
        try await waitUntil { await next.sentFrames.contains { $0.knownType == .effectStatus } }
        let sent = await next.sentFrames
        XCTAssertEqual(sent.filter { $0.knownType == .effectStatus }.map { $0.header["effect"] }, [.object(effect.asJSONObject)])
        XCTAssertFalse(sent.contains { $0.knownType == .call })
        await next.releaseHeld()
        try await waitUntil { await finished.isSet }
        let result = try await call.value.get()
        XCTAssertEqual(result, FedTrackedCallResult(body: body, effect: effect))
        let nextID = try await readySessionID(of: client)
        XCTAssertNotEqual(nextID, replacementID)
    }

    func testRecoveryDeadlineClearsEvenWhenNoReplacementSessionIsReady() async throws {
        let clock = FedFakeClock()
        let policy = FedDialPolicy(carrierConnect: .milliseconds(20), webSocketUpgrade: .milliseconds(20),
                                   relayAuthentication: .milliseconds(20), noiseHandshake: .milliseconds(20),
                                   fedNegotiation: .milliseconds(20))
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let dials = DialAttempts(failures: [2])
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock, dialPolicy: policy,
                                                   beforeDial: { try await dials.record($0) })
        addTeardownBlock { await client.disconnect() }
        let (call, finished, effect) = try await startAdvisoryRecovery(client: client, peer: peer)
        let retry = try await waitForReconnect(client)
        XCTAssertEqual(retry.recovery.deadlineNanoseconds, 120_000_000)
        XCTAssertLessThan(retry.recovery.deadlineNanoseconds, retry.deadline)
        clock.advance(byMilliseconds: 119)
        let before = await client.recovery
        let finishedEarly = await finished.isSet
        XCTAssertEqual(before, retry.recovery)
        XCTAssertFalse(finishedEarly)
        clock.advance(byMilliseconds: 1)
        try await waitUntil { await finished.isSet }
        let error = try await trackedFailure(from: call)
        XCTAssertEqual(error.effect, effect)
        XCTAssertEqual(error.failure, .indeterminateMutation)
        let after = await client.connection
        XCTAssertNil(after.recovery)
        XCTAssertEqual(after.state, .reconnectWaiting(deadlineNanoseconds: retry.deadline, lastFailure: retry.failure))
    }

    func testDialCandidateProviderRefreshesRelayForOrdinaryReconnectAndRecovery() async throws {
        let clock = FedFakeClock()
        let body = Data(#"{"recorded":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial < 2 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: true)
        }
        let initial = try relayCandidate(id: "relay", pipe: "a")
        let second = try relayCandidate(id: "relay", pipe: "b")
        let third = try relayCandidate(id: "relay", pipe: "c")
        let reusedInitial = try relayCandidate(id: "reused-initial", pipe: "a")
        let reusedSecond = try relayCandidate(id: "reused-second", pipe: "b")
        let offered = CandidateOffers([[initial], [reusedInitial, second], [reusedSecond, third]])
        let attempted = DialAttempts()
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock,
            dialCandidates: { try await offered.next(for: $0) }, beforeDial: { try await attempted.record($0) })
        addTeardownBlock { await client.disconnect() }

        let first = try await peer.transport(at: 0)
        await first.close()
        try await waitUntil {
            if case .reconnectWaiting = await client.state { return true }
            return false
        }
        clock.advance(byMilliseconds: 1_000)
        try await waitUntil { await peer.dialCount == 2 }
        try await waitUntil {
            if case .ready = await client.state { return true }
            return false
        }

        let target = try FedManagementTarget(moduleID: "example-module")
        let connected = try await peer.transport(at: 1)
        let (call, finished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: connected, mutating: true)
        try await sendAdvisory(to: effect, on: connected)
        try await waitUntil { await peer.dialCount == 3 }
        let replacement = try await peer.transport(at: 2)
        try await waitUntil { await replacement.sentFrames.contains { $0.knownType == .effectStatus } }
        let candidates = await attempted.candidates
        XCTAssertEqual(candidates, [initial, second, third], "a new candidate ID must not let a spent pipe through")
        let peers = await offered.peers
        let pinnedPeer = try FedPublicTestSupport.humanProfile().responderStaticPublicKey
        XCTAssertEqual(peers, [pinnedPeer, pinnedPeer, pinnedPeer])
        await replacement.releaseHeld()
        try await waitUntil { await finished.isSet }
        let result = try await call.value.get()
        XCTAssertEqual(result, FedTrackedCallResult(body: body, effect: effect))
    }

    func testLazyRelayDialFallsBackAfterDirectHandshakeFailureInTheSameCycle() async throws {
        let direct = try XCTUnwrap(FedPublicTestSupport.humanProfile().candidates.first)
        let relay = try relayCandidate(id: "relay", pipe: "a")
        let offered = CandidateOffers([[relay]])
        let attempted = DialAttempts(failures: [1], failure: FedFailure.noiseAuthenticationFailed)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try makeClient(store: FedMemoryStateStore(), peer: peer,
            relayCandidate: { try await offered.next(for: $0).first }, beforeDial: { try await attempted.record($0) })
        addTeardownBlock { await client.disconnect() }

        try await withTimeout { try await client.connect() }

        _ = try await readySessionID(of: client)
        await client.disconnect()
        do {
            try await withTimeout { try await client.connect() }
            XCTFail("dialing a fresh relay must not clear the direct candidate's retained failure")
        } catch let failure as FedFailure {
            XCTAssertEqual(failure, .noEligibleCandidates([
                CandidateFailure(candidateID: direct.candidateID, stage: .noiseHandshake, reason: .noiseAuthenticationFailed)
            ]))
        }
        let candidates = await attempted.candidates
        XCTAssertEqual(candidates, [direct, relay])
        let peers = await offered.peers
        XCTAssertEqual(peers, [try FedPublicTestSupport.humanProfile().responderStaticPublicKey])
    }

    func testLazyRelayDialDoesNotRequestGrantAfterDirectSucceeds() async throws {
        let direct = try XCTUnwrap(FedPublicTestSupport.humanProfile().candidates.first)
        let relay = try relayCandidate(id: "relay", pipe: "a")
        let offered = CandidateOffers([[relay]])
        let attempted = DialAttempts()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try makeClient(store: FedMemoryStateStore(), peer: peer,
            relayCandidate: { try await offered.next(for: $0).first }, beforeDial: { try await attempted.record($0) })
        addTeardownBlock { await client.disconnect() }

        try await withTimeout { try await client.connect() }

        _ = try await readySessionID(of: client)
        let candidates = await attempted.candidates
        XCTAssertEqual(candidates, [direct])
        let peers = await offered.peers
        XCTAssertTrue(peers.isEmpty)
    }

    func testLazyRelayDialDoesNotRequestGrantAfterAccountAuthenticationFailure() async throws {
        let relay = try relayCandidate(id: "relay", pipe: "a")
        let offered = CandidateOffers([[relay]])
        let attempted = DialAttempts(failures: [1], failure: FedFailure.accountKeyMismatch)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try makeClient(store: FedMemoryStateStore(), peer: peer,
            relayCandidate: { try await offered.next(for: $0).first }, beforeDial: { try await attempted.record($0) })
        addTeardownBlock { await client.disconnect() }

        do {
            try await withTimeout { try await client.connect() }
            XCTFail("a failed account check must end the dial")
        } catch let failure as FedFailure {
            XCTAssertEqual(failure, .accountKeyMismatch)
        }
        let peers = await offered.peers
        XCTAssertTrue(peers.isEmpty)
    }

    func testLazyRelayDialWithoutOfferPreservesDirectFailure() async throws {
        let direct = try XCTUnwrap(FedPublicTestSupport.humanProfile().candidates.first)
        let offered = CandidateOffers([[]])
        let attempted = DialAttempts(failures: [1], failure: FedFailure.noiseAuthenticationFailed)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try makeClient(store: FedMemoryStateStore(), peer: peer,
            relayCandidate: { try await offered.next(for: $0).first }, beforeDial: { try await attempted.record($0) })
        addTeardownBlock { await client.disconnect() }

        do {
            try await withTimeout { try await client.connect() }
            XCTFail("the cycle must fail without a working candidate")
        } catch let failure as FedFailure {
            XCTAssertEqual(failure, .allCandidatesFailed([
                CandidateFailure(candidateID: direct.candidateID, stage: .noiseHandshake, reason: .noiseAuthenticationFailed)
            ]))
        }
        let candidates = await attempted.candidates
        XCTAssertEqual(candidates, [direct])
        let peers = await offered.peers
        XCTAssertEqual(peers.count, 1)
    }

    func testLazyRelayDialDoesNotRequestGrantAfterAnUpFrontRelayAttempt() async throws {
        let direct = try XCTUnwrap(FedPublicTestSupport.humanProfile().candidates.first)
        let relay = try relayCandidate(id: "relay", pipe: "a")
        let offered = CandidateOffers([[try relayCandidate(id: "fresh", pipe: "b")]])
        let attempted = DialAttempts(failures: [1, 2], failure: FedFailure.noiseAuthenticationFailed)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try makeClient(store: FedMemoryStateStore(), peer: peer,
            dialCandidates: { _ in [direct, relay] }, relayCandidate: { try await offered.next(for: $0).first },
            beforeDial: { try await attempted.record($0) })
        addTeardownBlock { await client.disconnect() }

        do {
            try await withTimeout { try await client.connect() }
            XCTFail("the cycle must fail without a working candidate")
        } catch let failure as FedFailure {
            guard case .allCandidatesFailed(let failures) = failure else { throw failure }
            XCTAssertEqual(failures.map(\.candidateID), [direct.candidateID, relay.candidateID])
        }
        let candidates = await attempted.candidates
        XCTAssertEqual(candidates, [direct, relay])
        let peers = await offered.peers
        XCTAssertTrue(peers.isEmpty)
    }

    func testLazyRelayDialDoesNotReuseAnAttemptedPipe() async throws {
        let direct = try XCTUnwrap(FedPublicTestSupport.humanProfile().candidates.first)
        let relay = try relayCandidate(id: "relay", pipe: "a")
        let offered = CandidateOffers([[try relayCandidate(id: "renamed", pipe: "a")]])
        let initial = CandidateOffers([[relay], [direct]])
        let attempted = DialAttempts(failures: [2], failure: FedFailure.noiseAuthenticationFailed)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer,
            dialCandidates: { try await initial.next(for: $0) }, relayCandidate: { try await offered.next(for: $0).first },
            beforeDial: { try await attempted.record($0) })
        addTeardownBlock { await client.disconnect() }

        do {
            try await withTimeout { try await client.connect() }
            XCTFail("a spent relay pipe must not be dialed again")
        } catch let failure as FedFailure {
            guard case .allCandidatesFailed(let failures) = failure else { throw failure }
            XCTAssertEqual(failures.map(\.candidateID), [direct.candidateID])
        }
        let candidates = await attempted.candidates
        XCTAssertEqual(candidates, [relay, direct])
        let peers = await offered.peers
        XCTAssertEqual(peers.count, 1)
    }

    func testLazyRelayDialCancelsPendingProviderAtItsCarrierConnectDeadline() async throws {
        let clock = FedFakeClock()
        let policy = FedDialPolicy(carrierConnect: .milliseconds(20))
        let direct = try XCTUnwrap(FedPublicTestSupport.humanProfile().candidates.first)
        let relay = try relayCandidate(id: "relay", pipe: "a")
        let blocked = BlockedCandidateProvider()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try makeClient(store: FedMemoryStateStore(), peer: peer, clock: clock, dialPolicy: policy,
            relayCandidate: { _ in await blocked.get(relay) }, beforeDial: { candidate in
                if candidate == direct {
                    clock.advance(byMilliseconds: 50)
                    throw FedFailure.candidateTimedOut(stage: .noiseHandshake)
                }
            })
        addTeardownBlock {
            await client.disconnect()
            await blocked.release()
        }
        let returned = FinishFlag()
        let connect = startConnect(client, finished: returned)
        try await waitUntil { await blocked.isSuspended }
        clock.advance(byMilliseconds: 19)
        let early = await returned.isSet
        XCTAssertFalse(early)
        clock.advance(byMilliseconds: 1)
        try await waitUntil { await returned.isSet }
        try await waitUntil { await blocked.wasCancelled }
        guard case .failure(let error) = await connect.value else {
            return XCTFail("the dial must report a timeout without waiting for the provider to return")
        }
        XCTAssertEqual(error as? FedFailure, .allCandidatesFailed([
            CandidateFailure(candidateID: direct.candidateID, stage: .noiseHandshake, reason: .timedOut(.noiseHandshake)),
            CandidateFailure(candidateID: "candidate-provider", stage: .carrierConnect, reason: .timedOut(.carrierConnect))
        ]))
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 0)
    }

    func testLazyRelayDialAlsoRunsInTheAutomaticRecoveryReconnect() async throws {
        let direct = try XCTUnwrap(FedPublicTestSupport.humanProfile().candidates.first)
        let relay = try relayCandidate(id: "relay", pipe: "a")
        let offered = CandidateOffers([[relay]])
        let attempted = DialAttempts(failures: [2], failure: FedFailure.noiseAuthenticationFailed)
        let body = Data(#"{"recorded":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: false)
        }
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer,
            dialCandidates: { _ in [direct] }, relayCandidate: { try await offered.next(for: $0).first },
            beforeDial: { try await attempted.record($0) })
        addTeardownBlock { await client.disconnect() }
        let initialSessionID = try await readySessionID(of: client)

        let (call, finished, effect) = try await startAdvisoryRecovery(client: client, peer: peer)
        try await waitUntil { await finished.isSet }

        let result = try await call.value.get()
        XCTAssertEqual(result, FedTrackedCallResult(body: body, effect: effect))
        let replacementSessionID = try await readySessionID(of: client)
        XCTAssertNotEqual(replacementSessionID, initialSessionID)
        let candidates = await attempted.candidates
        XCTAssertEqual(candidates, [direct, direct, relay])
        let peers = await offered.peers
        XCTAssertEqual(peers.count, 1)
    }

    func testStaticRelayPipeIsNotReusedAfterProfileUpdate() async throws {
        let clock = FedFakeClock()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let relay = try relayCandidate(id: "relay", pipe: "a")
        let aliased = try relayCandidate(id: "relay-renamed", pipe: "a")
        let direct = try XCTUnwrap(FedPublicTestSupport.humanProfile().candidates.first)
        let attempted = DialAttempts()
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock,
            candidates: [relay], beforeDial: { try await attempted.record($0) })
        addTeardownBlock { await client.disconnect() }
        let first = try await peer.transport(at: 0)
        await first.close()
        try await waitUntil {
            if case .reconnectWaiting = await client.state { return true }
            return false
        }
        try await client.updateProfile(FedPublicTestSupport.humanProfile(candidates: [aliased, direct]))
        _ = try await readySessionID(of: client)
        let candidates = await attempted.candidates
        XCTAssertEqual(candidates, [relay, direct])
    }

    func testCandidateProviderFailureAndEmptyResultBackOffWithoutDisconnecting() async throws {
        let clock = FedFakeClock()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let direct = try XCTUnwrap(FedPublicTestSupport.humanProfile().candidates.first)
        let offered = CandidateOffers([nil, [], [direct]])
        let client = try makeClient(store: FedMemoryStateStore(), peer: peer, clock: clock,
                                    dialCandidates: { try await offered.next(for: $0) })
        addTeardownBlock { await client.disconnect() }
        let states = await client.states()
        do {
            try await client.connect()
            XCTFail("the initial candidate lookup must fail")
        } catch let failure as FedFailure {
            guard case .allCandidatesFailed = failure else { throw failure }
        }
        let initial = try await withTimeout {
            var iterator = states.makeAsyncIterator()
            let initial = await iterator.next()
            for _ in 0..<2 {
                guard case .reconnectWaiting(let deadline, _) = await iterator.next() else {
                    throw FedFailure.disconnected
                }
                clock.advance(byNanoseconds: deadline - clock.nowNanoseconds())
            }
            return initial
        }
        XCTAssertEqual(initial, .idle)
        try await waitUntil {
            if case .ready = await client.state { return true }
            return false
        }
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 1, "neither failed lookup should reach a carrier")
    }

    func testDisconnectCancelsProviderAndReturnsBeforeProviderUnblocks() async throws {
        let clock = FedFakeClock()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let blocked = BlockedCandidateProvider()
        let client = try makeClient(store: FedMemoryStateStore(), peer: peer, clock: clock,
                                    dialCandidates: { await blocked.get($0.candidates) })
        addTeardownBlock {
            await client.disconnect()
            await blocked.release()
        }
        let returned = FinishFlag()
        let connect = startConnect(client, finished: returned)
        try await waitUntil { await blocked.isSuspended }
        await client.disconnect()
        try await waitUntil { await blocked.wasCancelled }
        try await waitUntil("dial must return even though the cancelled provider has not returned") { await returned.isSet }
        guard case .failure(let error) = await connect.value else { return XCTFail("the dial succeeded after disconnect") }
        XCTAssertEqual(error as? FedFailure, .cancelled)
        let idle = await client.state
        XCTAssertEqual(idle, .idle)
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 0)
    }

    func testProviderDeadlineFiresEvenIfProviderIgnoresCancellation() async throws {
        let clock = FedFakeClock()
        let policy = FedDialPolicy(carrierConnect: .milliseconds(20))
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let blocked = BlockedCandidateProvider()
        let client = try makeClient(store: FedMemoryStateStore(), peer: peer, clock: clock, dialPolicy: policy,
                                    dialCandidates: { await blocked.get($0.candidates) })
        addTeardownBlock {
            await client.disconnect()
            await blocked.release()
        }
        let returned = FinishFlag()
        let connect = startConnect(client, finished: returned)
        try await waitUntil { await blocked.isSuspended }
        clock.advance(byMilliseconds: 19)
        let early = await returned.isSet
        XCTAssertFalse(early)
        clock.advance(byMilliseconds: 1)
        try await waitUntil { await returned.isSet }
        try await waitUntil { await blocked.wasCancelled }
        guard case .failure(let error) = await connect.value,
              case .allCandidatesFailed(let failures) = error as? FedFailure else {
            return XCTFail("the failed provider must report a dial attempt failure")
        }
        XCTAssertEqual(failures.map(\.reason), [.timedOut(.carrierConnect)])
        try await waitUntil {
            if case .reconnectWaiting = await client.state { return true }
            return false
        }
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 0)
    }

    func testAutomaticRecoveryReturnsRecordedBodyForUntrackedAdvisory() async throws {
        let body = Data(#"{"recovered":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: false)
        }
        let store = FedMemoryStateStore()
        let client = try await makeConnectedClient(store: store, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let oldSessionID = try await readySessionID(of: client)
        let target = try FedManagementTarget(moduleID: "example-module")
        let transport = try await peer.transport(at: 0)
        let call = Task {
            try await client.callManagement(target: target, method: "item.update", params: [:])
        }
        let effect = try await waitForCall(on: transport, mutating: true)
        try await transport.reply(to: effect, kind: "error", body: Data(#"{"code":"fed_dispatch_ambiguous"}"#.utf8))
        let recovered = try await withTimeout { try await call.value }
        XCTAssertEqual(recovered, body)
        let newSessionID = try await readySessionID(of: client)
        XCTAssertNotEqual(newSessionID, oldSessionID)
        let dialCount = await peer.dialCount
        XCTAssertEqual(dialCount, 2)
        let replacement = try await peer.transport(at: 1)
        let frames = await replacement.sentFrames
        XCTAssertEqual(frames.filter { $0.knownType == .effectStatus }.map { $0.header["effect"] }, [.object(effect.asJSONObject)])
        XCTAssertFalse(frames.contains { $0.knownType == .call }, "recovery must not replay the mutation")
        let retained = try await store.retainedOutcome(of: effect)
        XCTAssertNil(retained, "untracked recovery does not change durable retention")
    }

    func testAutomaticRecoveryAfterLocalReplyDeadlineReturnsRecordedBody() async throws {
        let clock = FedFakeClock()
        let body = Data(#"{"recorded":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: false)
        }
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock)
        addTeardownBlock { await client.disconnect() }
        let first = try await peer.transport(at: 0)
        let target = try FedManagementTarget(moduleID: "example-module")
        let (call, finished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: first, mutating: true)
        clock.advance(byNanoseconds: 305_000_000_000) // The default 300 s deadline plus reply grace.
        try await waitUntil { await finished.isSet }
        let recovered = try await call.value.get()
        XCTAssertEqual(recovered, FedTrackedCallResult(body: body, effect: effect))
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 2)
    }

    func testAutomaticRecoveryCoalescesTwoUnsettledEffectsAndGatesOnlyNewWrites() async throws {
        let body = Data(#"{"recorded":true}"#.utf8)
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: true)
        }
        let client = try await makeConnectedClient(store: store, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let target = try FedManagementTarget(moduleID: "example-module")
        let first = try await peer.transport(at: 0)
        let (original, originalFinished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: first, mutating: true)

        // The ordered lane allows only one live written mutation. Add an
        // already-unknown intent to exercise two effects in one status round.
        let responder = try FedPublicTestSupport.responderPublicKey()
        let previous = try await store.reserveEffectSequenceAndCommitIntent(
            responderStaticPublicKey: responder, peerLedgerEpoch: liveEpoch,
            peerIncarnation: peerIncarnation, retainingOutcome: true
        )
        try await sendAdvisory(to: effect, on: first)
        let replacement = try await waitForRecovery(on: peer, client: client, statusCount: 2)
        let statuses = await replacement.sentFrames.filter { $0.knownType == .effectStatus }
        XCTAssertEqual(Set(statuses.compactMap { $0.header["effect"].flatMap(FedEffectID.fromJSON) }), [effect, previous])

        let (newWrite, newFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil("the new write must wait for recovery") { await client.mutationRecoveryWaiterCount == 2 }
        try await checkQuery(client: client, transport: replacement, target: target)
        let newFinishedEarly = await newFinished.isSet
        XCTAssertFalse(newFinishedEarly)
        let sentNewWriteEarly = await replacement.sentFrames.contains { $0.knownType == .call && $0.header["mutating"] == .boolean(true) }
        XCTAssertFalse(sentNewWriteEarly)

        await replacement.releaseHeld()
        try await waitUntil("the original write must finish after the status round") { await originalFinished.isSet }
        let originalResult = try await original.value.get()
        XCTAssertEqual(originalResult, FedTrackedCallResult(body: body, effect: effect))
        let previousOutcome = try await client.settledOutcome(of: previous)
        XCTAssertEqual(previousOutcome, body)
        try await waitUntil("the new write must dispatch after reconciliation") {
            if await newFinished.isSet { return true }
            return await replacement.sentFrames.contains { $0.knownType == .call && $0.header["mutating"] == .boolean(true) }
        }
        if await newFinished.isSet {
            _ = try await newWrite.value.get()
            return XCTFail("the new write returned before its separate reply")
        }
        let newEffect = try await waitForCall(on: replacement, mutating: true)
        XCTAssertNotEqual(newEffect, effect)
        try await replacement.reply(to: newEffect, body: body)
        try await waitUntil("the new write must finish after its separate reply") { await newFinished.isSet }
        let newResult = try await newWrite.value.get()
        XCTAssertEqual(newResult, FedTrackedCallResult(body: body, effect: newEffect))
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 2)
    }

    func testAutomaticRecoveryReturnsIndeterminateWithoutAnotherReplacementWhenBodyIsOmitted() async throws {
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.bodyOmitted, hold: false)
        }
        let client = try await makeConnectedClient(store: store, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let (call, finished, effect) = try await startAdvisoryRecovery(client: client, peer: peer)
        try await waitUntil { await finished.isSet }
        let error = try await trackedFailure(from: call)
        XCTAssertEqual(error.effect, effect)
        XCTAssertEqual(error.failure, .indeterminateMutation)
        let target = try FedManagementTarget(moduleID: "example-module")
        let (newWrite, newFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await newFinished.isSet }
        let newError = try await trackedFailure(from: newWrite)
        XCTAssertNil(newError.effect)
        XCTAssertEqual(newError.failure, .mutationNotSent(code: "fenced_by_unknown_effect"))
        do {
            _ = try await client.callManagement(target: target, method: "item.update", params: [:])
            XCTFail("the same fence must refuse an untracked write")
        } catch {
            XCTAssertEqual(error as? FedFailure, .mutationNotSent(code: "fenced_by_unknown_effect"))
        }
        let replacement = try await peer.transport(at: 1)
        try await checkQuery(client: client, transport: replacement, target: target)
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 2, "neither an unknown outcome nor a fence refusal dials again")
    }

    func testAutomaticRecoveryWaitIsBoundedAndKeepsTheFenceOnTimeout() async throws {
        let clock = FedFakeClock()
        let policy = FedDialPolicy(carrierConnect: .milliseconds(20), webSocketUpgrade: .milliseconds(20),
                                   relayAuthentication: .milliseconds(20), noiseHandshake: .milliseconds(20),
                                   fedNegotiation: .milliseconds(20))
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock, dialPolicy: policy)
        addTeardownBlock { await client.disconnect() }
        let target = try FedManagementTarget(moduleID: "example-module")
        let first = try await peer.transport(at: 0)
        let (call, finished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: first, mutating: true)
        clock.advance(byNanoseconds: 305_000_000_000)
        let replacement = try await waitForRecovery(on: peer, client: client)
        clock.advance(byNanoseconds: 119_000_000)
        try await checkQuery(client: client, transport: replacement, target: target)
        let early = await finished.isSet
        XCTAssertFalse(early, "the budget includes establishment and reconciliation")
        clock.advance(byNanoseconds: 1_000_000)
        try await waitUntil { await finished.isSet }
        let error = try await trackedFailure(from: call)
        XCTAssertEqual(error.effect, effect)
        XCTAssertEqual(error.failure, .indeterminateMutation)
        let (newWrite, newFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await newFinished.isSet }
        let newError = try await trackedFailure(from: newWrite)
        XCTAssertNil(newError.effect)
        XCTAssertEqual(newError.failure, .mutationNotSent(code: "fenced_by_unknown_effect"))
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 2)
    }

    func testNewMutationTimesOutWithoutDispatchWhileEarlierAdvisoryRecovers() async throws {
        let clock = FedFakeClock()
        let body = Data(#"{"recorded":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: true)
        }
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer, clock: clock, deadlineMs: 10)
        addTeardownBlock { await client.disconnect() }
        let (original, originalFinished, effect) = try await startAdvisoryRecovery(client: client, peer: peer)
        let replacement = try await waitForRecovery(on: peer, client: client)
        let target = try FedManagementTarget(moduleID: "example-module")
        let (newWrite, newFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await client.mutationRecoveryWaiterCount == 2 }
        clock.advance(byMilliseconds: 10)
        try await waitUntil { await newFinished.isSet }
        let newError = try await trackedFailure(from: newWrite)
        XCTAssertNil(newError.effect)
        XCTAssertEqual(newError.failure, .callTimedOut)
        let writes = await replacement.sentFrames.filter { $0.knownType == .call }
        XCTAssertTrue(writes.isEmpty)
        let originalEarly = await originalFinished.isSet
        XCTAssertFalse(originalEarly, "the first dispatch still has its separate recovery budget")
        await replacement.releaseHeld()
        try await waitUntil { await originalFinished.isSet }
        let result = try await original.value.get()
        XCTAssertEqual(result, FedTrackedCallResult(body: body, effect: effect))
    }

    func testExplicitDisconnectCancelsAutomaticRecovery() async throws {
        let body = Data(#"{"recorded":true}"#.utf8)
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: body), hold: true)
        }
        let client = try await makeConnectedClient(store: store, peer: peer)
        let (call, finished, effect) = try await startAdvisoryRecovery(client: client, peer: peer)
        let replacement = try await waitForRecovery(on: peer, client: client)
        let target = try FedManagementTarget(moduleID: "example-module")
        let query = Task { try await client.callManagement(target: target, method: "item.list", params: [:]) }
        _ = try await waitForCall(on: replacement, mutating: false)
        let (newWrite, newFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await client.mutationRecoveryWaiterCount == 2 }
        try await disconnectPromptly(client)
        await replacement.releaseHeld()
        try await waitUntil { await finished.isSet }
        let error = try await trackedFailure(from: call)
        XCTAssertEqual(error.effect, effect)
        XCTAssertEqual(error.failure, .indeterminateMutation)
        try await waitUntil { await newFinished.isSet }
        let newError = try await trackedFailure(from: newWrite)
        XCTAssertNil(newError.effect)
        XCTAssertEqual(newError.failure, .disconnected)
        do {
            _ = try await withTimeout { try await query.value }
            XCTFail("an in-flight query must fail on disconnect")
        } catch {
            XCTAssertEqual(error as? FedFailure, .disconnected)
        }
        let state = await client.state
        XCTAssertEqual(state, .idle)
        let pending = try await store.retainedOutcome(of: effect)
        XCTAssertEqual(pending?.disposition, .unknown)
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 2)
    }

    func testCancellingWrittenMutationDoesNotStartAutomaticRecovery() async throws {
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try await makeConnectedClient(store: store, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let effect = try await sendTrackedApprovalAndCancel(client: client, peer: peer)
        let first = try await peer.transport(at: 0)
        try await checkQuery(client: client, transport: first, target: FedManagementTarget(moduleID: "example-module"))
        try await assertOnlyMutation(effect, on: first, store: store, ignoringQueries: true)
        let dials = await peer.dialCount
        XCTAssertEqual(dials, 1)
    }

    func testPreSendCheckIsForwardedByEveryPublicManagementForm() async throws {
        let target = try FedManagementTarget(moduleID: "example-module")
        let transport = ScriptedPeerTransport(
            behaviour: .answerCalls(.response(Data("unexpected reply".utf8))), liveEpoch: liveEpoch,
            catalogJSON: #"{"modules":[{"module_id":"example-module","management":{"operations":[{"name":"item.update","kind":"mutate","payload":{"max_bytes":32}}]}}]}"#,
            features: ["mgmt-v1", "effects-v1", FedFramedBodyCodec.feature])
        let factory = RecordingDialFactory { _, context in
            let engine = FedSessionEngine(deps: .init(
                transport: transport, store: context.stateStore, clock: FedFakeClock(),
                localPublicKey: context.localPublicKey, responderStaticPublicKey: context.responderStaticPublicKey,
                helloPolicy: try FedHelloPolicy(), connectionAttemptID: context.attemptID))
            return FedDialedSession(engine: engine, transport: transport)
        }
        let client = SubcFedClient(
            profile: try FedPublicTestSupport.humanProfile(), keyStore: try FedPublicTestSupport.keyStore(),
            stateStore: FedMemoryStateStore(), observedNetwork: { try! FedPublicTestSupport.observedHomeLAN() },
            managementTarget: target, clock: FedFakeClock(), dialFactory: factory)
        try await withTimeout { try await client.connect() }
        let probe = FedPreSendProbe()
        probe.setAllowed(false)
        let check: @Sendable () -> Bool = { probe.check() }
        for form in 0..<6 {
            do {
                try await withTimeout {
                    switch form {
                    case 0:
                        _ = try await client.callManagement(method: "item.update", params: [:], preSendCheck: check)
                    case 1:
                        _ = try await client.callManagement(target: target, method: "item.update", params: [:], preSendCheck: check)
                    case 2:
                        _ = try await client.callManagement(target: target, method: "item.update", params: [:], payload: Data([0, 255]), preSendCheck: check)
                    case 3:
                        _ = try await client.callManagementTracked(method: "item.update", params: [:], preSendCheck: check)
                    case 4:
                        _ = try await client.callManagementTracked(target: target, method: "item.update", params: [:], preSendCheck: check)
                    default:
                        _ = try await client.callManagementTracked(target: target, method: "item.update", params: [:], payload: Data([0, 255]), preSendCheck: check)
                    }
                }
                XCTFail("public form \(form) must forward the veto")
            } catch let error as FedTrackedCallError {
                XCTAssertTrue(error.underlying is FedPreSendVetoed)
                XCTAssertNotNil(error.effect)
            } catch {
                XCTAssertTrue(error is FedPreSendVetoed)
            }
        }
        XCTAssertEqual(probe.events, Array(repeating: "check", count: 6))
        let calls = await transport.sentFrames.filter { $0.knownType == .call }
        XCTAssertTrue(calls.isEmpty)
        let pending = await client.pendingCallCount
        XCTAssertEqual(pending, 0)
        await client.disconnect()
    }

    func testPreSendVetoIsTrackedAsNotSentAndSurvivesRelaunchWithoutSending() async throws {
        let directory = try FedStoreUnderTest.temporaryDirectory(removedAfter: self)
        let store = FedSQLiteStateStore(directoryURL: directory)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try await makeConnectedClient(store: store, peer: peer)
        let effect: FedEffectID
        do {
            _ = try await withTimeout {
                try await client.callManagementTracked(
                    target: try FedManagementTarget(moduleID: "example-module"),
                    method: "item.update", params: [:], preSendCheck: { false }
                )
            }
            XCTFail("the caller must receive the veto, not a reply")
            throw FedFailure.disconnected
        } catch let error as FedTrackedCallError {
            XCTAssertTrue(error.underlying is FedPreSendVetoed)
            effect = try XCTUnwrap(error.effect)
        }
        let retained = try await store.retainedOutcome(of: effect)
        XCTAssertEqual(retained?.disposition, .notSent)
        let first = try await peer.transport(at: 0)
        let firstCalls = await first.sentFrames.filter { $0.knownType == .call }
        XCTAssertTrue(firstCalls.isEmpty)
        let responder = try FedPublicTestSupport.responderPublicKey()
        let unsettled = try await store.unsettledEffects(forResponderPublicKey: responder)
        XCTAssertTrue(unsettled.isEmpty, "a veto must not remain recovery work")
        await client.disconnect()
        try await store.close()

        let reopened = FedSQLiteStateStore(directoryURL: directory)
        let recoveryPeer = PeerScript(liveEpoch: liveEpoch) { _ in .answerStatus(.notFound, hold: false) }
        let relaunched = try makeClient(store: reopened, peer: recoveryPeer)
        do {
            _ = try await withTimeout { try await relaunched.settledOutcome(of: effect) }
            XCTFail("a recovered veto must report not sent")
        } catch {
            XCTAssertEqual(error as? FedFailure, .mutationNotSent(code: "fed_pre_send_vetoed"))
        }
        try await relaunched.connect()
        let recovered = try await recoveryPeer.transport(at: 0)
        let recoveryFrames = await recovered.sentFrames
        XCTAssertFalse(recoveryFrames.contains { $0.knownType == .call || $0.knownType == .effectStatus })
        await relaunched.disconnect()
        try await reopened.close()
    }

    func testPreSendVetoOnUntrackedCallThrowsStandaloneError() async throws {
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try await makeConnectedClient(store: store, peer: peer)
        do {
            _ = try await withTimeout {
                try await client.callManagement(
                    target: try FedManagementTarget(moduleID: "example-module"),
                    method: "item.update", params: [:], preSendCheck: { false }
                )
            }
            XCTFail("a veto must fail before writing")
        } catch {
            XCTAssertTrue(error is FedPreSendVetoed)
        }
        let transport = try await peer.transport(at: 0)
        let calls = await transport.sentFrames.filter { $0.knownType == .call }
        XCTAssertTrue(calls.isEmpty)
        let unsettled = try await store.unsettledEffects(forResponderPublicKey: try FedPublicTestSupport.responderPublicKey())
        XCTAssertTrue(unsettled.isEmpty)
        await client.disconnect()
    }

    /// The written mutation and an independent outcome lookup both wait for
    /// the original bytes to be committed after an ordinary reconnect.
    func testLostReplyIsRecoveredWithTheExactRecordedBodyAndOnlyAfterReconciliationCommits() async throws {
        let recorded = Data(#"{"approved":true,"grant":"g-7f3a","ttl_s":300}"#.utf8)
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "response", body: recorded), hold: true)
        }
        let clock = FedFakeClock()
        let client = try await makeConnectedClient(store: store, peer: peer, clock: clock)
        addTeardownBlock { await client.disconnect() }
        let oldSessionID = try await readySessionID(of: client)
        let first = try await peer.transport(at: 0)
        let target = try FedManagementTarget(moduleID: "example-module")
        let (call, callFinished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: first, mutating: true)
        await first.close()
        try await waitUntil {
            if case .reconnectWaiting = await client.state { return true }
            return false
        }
        clock.advance(byNanoseconds: 1_000_000_000)

        let finished = FinishFlag()
        let waiter = Task { () throws -> Data in
            do {
                let body = try await client.settledOutcome(of: effect)
                await finished.mark()
                return body
            } catch {
                await finished.mark()
                throw error
            }
        }
        let pendingRow = try await store.retainedOutcome(of: effect)
        XCTAssertEqual(pendingRow?.isSettled, false, "the tracked mutation is kept pending until it settles")

        let second = try await waitForRecovery(on: peer, client: client)
        let newSessionID = try await readySessionID(of: client)
        XCTAssertNotEqual(newSessionID, oldSessionID)

        // Reconciliation has asked but has no answer yet: the outcome is not
        // committed, so the waiter must still be waiting.
        try await Task.sleep(nanoseconds: 150_000_000)
        let unsettled = try await store.unsettledEffects(forResponderPublicKey: try FedPublicTestSupport.responderPublicKey())
        XCTAssertEqual(unsettled.map(\.effect), [effect], "reconciliation has not committed yet")
        let stillPending = try await store.retainedOutcome(of: effect)
        XCTAssertEqual(stillPending?.isSettled, false)
        let returnedEarly = await finished.isSet
        XCTAssertFalse(returnedEarly, "settledOutcome must not return before reconciliation commits the outcome")
        let callReturnedEarly = await callFinished.isSet
        XCTAssertFalse(callReturnedEarly, "the original call must wait for the committed outcome")

        await second.releaseHeld()
        let body = try await withTimeout { try await waiter.value }
        XCTAssertEqual(body, recorded, "the recovered body is byte for byte what the module recorded")
        try await waitUntil { await callFinished.isSet }
        let result = try await call.value.get()
        XCTAssertEqual(result, FedTrackedCallResult(body: recorded, effect: effect))

        let again = try await client.settledOutcome(of: effect)
        XCTAssertEqual(again, recorded, "the outcome can be read again")
        let third = try await client.settledOutcome(ofPersistentString: effect.persistentString)
        XCTAssertEqual(third, recorded)

        // Recovery never re-sent the mutation: one call frame across both sessions.
        let firstCalls = await first.sentFrames.filter { $0.knownType == .call }.count
        let secondCalls = await second.sentFrames.filter { $0.knownType == .call }.count
        XCTAssertEqual(firstCalls + secondCalls, 1)
        await client.disconnect()
    }

    func testPeerRestartWithCompleteLedgerMissSettlesAmbiguousWithoutReplay() async throws {
        try await assertRecoveryAfterPeerRestart(reply: .notFound, disposition: .ambiguous)
    }

    func testPeerRestartWithRecordedStatusRecoversTheOriginalOutcome() async throws {
        let body = Data(#"{"approved":true}"#.utf8)
        try await assertRecoveryAfterPeerRestart(
            reply: .recorded(kind: "response", body: body), disposition: .recorded, body: body
        )
    }

    func testReconnectWithOnlyNewPeerIncarnationPreservesLedgerAndFetchesCatalog() async throws {
        let store = FedMemoryStateStore()
        let body = Data(#"{"approved":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch, reconnectIncarnation: restartedIncarnation) { _ in
            .answerCalls(.response(body))
        }
        let clock = FedFakeClock()
        let client = try await makeConnectedClient(store: store, peer: peer, clock: clock)
        addTeardownBlock { await client.disconnect() }
        let target = try FedManagementTarget(moduleID: "example-module")
        let result = try await withTimeout {
            try await client.callManagementTracked(target: target, method: "item.update", params: [:])
        }
        let effect = try XCTUnwrap(result.effect)
        let responder = try FedPublicTestSupport.responderPublicKey()
        let before = try await store.destination(forResponderPublicKey: responder)
        var expected = try XCTUnwrap(before)
        XCTAssertEqual(expected.observedPeerIncarnation, peerIncarnation)
        XCTAssertEqual(expected.observedPeerLedgerEpoch, liveEpoch)
        XCTAssertEqual(expected.confirmedWatermark?.seq, effect.seq)
        XCTAssertEqual(expected.unresolvedEffects.map(\.effect), [effect], "the live sentinel is retained")
        expected.observedPeerIncarnation = restartedIncarnation

        try await reconnectAfterClosing(try await peer.transport(at: 0), client: client, clock: clock)
        let second = try await waitForRecovery(on: peer, client: client, statusCount: 0)
        let frames = await second.sentFrames
        XCTAssertEqual(frames.filter { $0.knownType == .catalog }.count, 1)
        XCTAssertFalse(frames.contains { $0.knownType == .call })
        let after = try await store.destination(forResponderPublicKey: responder)
        XCTAssertEqual(after, expected, "only the observed incarnation changes")
        let retained = try await client.settledOutcome(of: effect)
        XCTAssertEqual(retained, body)
    }

    /// A refusal the module recorded for the lost mutation is thrown as the
    /// module's refusal, code, message and detail included, read from the
    /// recorded error body (reconciliation stores no separate code).
    func testRecordedModuleRefusalIsThrownWithItsCode() async throws {
        let refusal = Data(#"{"code":"approval_expired","message":"the request is no longer pending","detail":{"request":"r-12"}}"#.utf8)
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.recorded(kind: "error", body: refusal), hold: false)
        }
        let client = try await makeConnectedClient(store: store, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let (call, finished, effect) = try await startAdvisoryRecovery(client: client, peer: peer)

        let expected = FedFailure.moduleError(
            code: "approval_expired",
            message: "the request is no longer pending",
            hostRefusal: nil,
            detail: .object(FedJSONObject(["request": .string("r-12")]))
        )
        try await waitUntil { await finished.isSet }
        let error = try await trackedFailure(from: call)
        XCTAssertEqual(error.effect, effect)
        XCTAssertEqual(error.failure, expected)
        for _ in 0..<2 {
            do {
                _ = try await withTimeout { try await client.settledOutcome(of: effect) }
                XCTFail("a recorded refusal must throw")
            } catch {
                XCTAssertEqual(error as? FedFailure, expected)
            }
        }
        await client.disconnect()
    }

    /// Reconciliation proves the lost mutation never reached the module: the
    /// outcome is "not sent", never a module refusal.
    func testNotSentIsThrownAsMutationNotSent() async throws {
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            dial == 0 ? .dropCalls : .answerStatus(.notFound, hold: false)
        }
        let client = try await makeConnectedClient(store: store, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let (call, finished, effect) = try await startAdvisoryRecovery(client: client, peer: peer)
        try await waitUntil { await finished.isSet }
        let originalError = try await trackedFailure(from: call)
        XCTAssertEqual(originalError.effect, effect)
        XCTAssertEqual(originalError.failure, .mutationNotSent(code: "fed_recovery_not_executed"))

        do {
            _ = try await withTimeout { try await client.settledOutcome(of: effect) }
            XCTFail("a not-sent mutation must throw")
        } catch {
            XCTAssertEqual(error as? FedFailure, .mutationNotSent(code: "unspecified"))
        }
        await client.disconnect()
    }

    /// A tracked mutation answered on the live session returns its body and
    /// effect id, and the same body is readable afterwards.
    func testAnsweredTrackedMutationReturnsBodyAndEffectAndKeepsTheOutcome() async throws {
        let reply = Data(#"{"approved":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .answerCalls(.response(reply)) }
        let client = try await makeConnectedClient(store: FedMemoryStateStore(), peer: peer)

        let result = try await withTimeout {
            try await client.callManagementTracked(
                target: try FedManagementTarget(moduleID: "example-module"),
                method: "item.update",
                params: FedJSONObject(["request": .string("r-1")])
            )
        }
        XCTAssertEqual(result.body, reply)
        let effect = try XCTUnwrap(result.effect, "a mutation is given an effect id")
        let recovered = try await client.settledOutcome(of: effect)
        XCTAssertEqual(recovered, reply)

        // A read-only query is never given an effect id.
        let query = try await withTimeout {
            try await client.callManagementTracked(
                target: try FedManagementTarget(moduleID: "example-module"),
                method: "item.list",
                params: FedJSONObject()
            )
        }
        XCTAssertNil(query.effect)
        await client.disconnect()
    }

    // MARK: - Unknown ids

    /// Ids the store keeps nothing for throw the typed unknown-effect error:
    /// one that was never minted, a mutation sent with plain `callManagement`
    /// (untracked, so nothing was kept), and saved text that is not an id.
    func testUnknownUntrackedAndMalformedIdsThrowUnknownEffect() async throws {
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .answerCalls(.response(Data("{}".utf8))) }
        let client = try await makeConnectedClient(store: store, peer: peer)

        _ = try await withTimeout {
            try await client.callManagement(
                target: try FedManagementTarget(moduleID: "example-module"),
                method: "item.update",
                params: FedJSONObject()
            )
        }
        let transport = try await peer.transport(at: 0)
        let sentCall = await transport.sentFrames.last { $0.knownType == .call }
        let untracked = try XCTUnwrap(sentCall?.header["effect"].flatMap(FedEffectID.fromJSON))
        let keptForUntracked = try await store.retainedOutcome(of: untracked)
        XCTAssertNil(keptForUntracked, "an untracked mutation leaves no retained outcome")

        let never = FedEffectID(incarnation: "not-this-store", seq: 42)
        for effect in [untracked, never] {
            do {
                _ = try await client.settledOutcome(of: effect)
                XCTFail("an id with no kept outcome must throw")
            } catch {
                XCTAssertEqual(error as? FedSettledOutcomeError, .unknownEffect)
            }
        }
        for saved in ["", "garbage", "fedeffect1:", "fedeffect1:7", "fedeffect1:-1:x", "fedeffect1:07:x", "fedeffect1:1:"] {
            do {
                _ = try await client.settledOutcome(ofPersistentString: saved)
                XCTFail("malformed saved id \(saved.debugDescription) must throw")
            } catch {
                XCTAssertEqual(error as? FedSettledOutcomeError, .unknownEffect, saved)
            }
        }
        await client.disconnect()
    }

    // MARK: - Cancellation and timeout

    /// Waiting on a mutation that has not settled ends on task cancellation
    /// and on the timeout, and neither decides the outcome: the row stays
    /// pending.
    func testPendingWaitEndsOnCancellationAndTimeoutWithoutDecidingTheOutcome() async throws {
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try await makeConnectedClient(store: store, peer: peer)
        let effect = try await sendTrackedApprovalAndCancel(client: client, peer: peer)

        let waiter = Task { try await client.settledOutcome(of: effect) }
        try await Task.sleep(nanoseconds: 50_000_000)
        waiter.cancel()
        do {
            _ = try await withTimeout { try await waiter.value }
            XCTFail("a cancelled wait must throw")
        } catch {
            XCTAssertTrue(error is CancellationError, "cancellation surfaces as CancellationError, got \(error)")
        }

        do {
            _ = try await withTimeout { try await client.settledOutcome(of: effect, timeout: .milliseconds(100)) }
            XCTFail("an expired wait must throw")
        } catch {
            XCTAssertEqual(error as? FedSettledOutcomeError, .timedOut)
        }

        let row = try await store.retainedOutcome(of: effect)
        XCTAssertEqual(row?.isSettled, false, "giving up waiting decides nothing")
        XCTAssertEqual(row?.disposition, .unknown)
        await client.disconnect()
    }

    // MARK: - Terminal replies

    func testAdvisoryTerminalReleasesMutationLaneWithoutSettling() async throws {
        try await checkUnsettledTerminal(
            kind: "error", body: Data(#"{"code":"fed_dispatch_ambiguous"}"#.utf8)
        )
    }

    func testEmptyUnflaggedSuccessReleasesMutationLaneWithoutSettling() async throws {
        try await checkUnsettledTerminal(kind: "response", body: Data())
    }

    func testTerminalCommitFaultReleasesMutationLaneWithoutSettling() async throws {
        try await checkUnsettledTerminal(
            kind: "response", body: Data(#"{"ok":true}"#.utf8), faultCommit: true
        )
    }

    private func checkUnsettledTerminal(kind: String, body: Data, faultCommit: Bool = false) async throws {
        let directory = try FedStoreUnderTest.temporaryDirectory(removedAfter: self)
        let store = FedSQLiteStateStore(directoryURL: directory)
        let faulting = FedFaultInjectingStateStore(wrapping: store)
        let recovered = Data(#"{"recovered":true}"#.utf8)
        let peer = PeerScript(liveEpoch: liveEpoch) { dial in
            if dial == 0 { return .dropCalls }
            return .answerStatus(.recorded(kind: "response", body: recovered), hold: true)
        }
        let client = try await makeConnectedClient(store: faulting, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let transport = try await peer.transport(at: 0)
        let lane = await peer.latestEngine?.originEffectLog
        let log = try XCTUnwrap(lane)
        let target = try FedManagementTarget(moduleID: "example-module")
        let responder = try FedPublicTestSupport.responderPublicKey()

        let (first, firstFinished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: transport, mutating: true)
        let (second, secondFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await log.mutationLaneWaiterCount == 1 }

        if faultCommit { await faulting.fail(.commitTerminal) }
        try await transport.reply(to: effect, kind: kind, body: body)
        let replacement = try await waitForRecovery(on: peer, client: client)
        let finishedEarly = await firstFinished.isSet
        XCTAssertFalse(finishedEarly, "the first call is waiting for reconciliation")

        try await waitUntil("the waiting mutation must leave the retiring lane") {
            await secondFinished.isSet
        }
        let secondResult = await second.value
        guard case .failure(let secondError as FedTrackedCallError) = secondResult else {
            return XCTFail("the waiting mutation must be refused locally")
        }
        XCTAssertNil(secondError.effect)
        XCTAssertTrue(secondError.failure == .mutationNotSent(code: "fenced_by_unknown_effect") ||
                      secondError.failure == .mutationNotSent(code: "session_lost_before_write"))
        let sentCalls = await transport.sentFrames.filter { $0.knownType == .call }
        XCTAssertEqual(sentCalls.count, 1, "the original queued mutation must never be sent")
        let unsettled = try await store.unsettledEffects(forResponderPublicKey: responder)
        XCTAssertEqual(unsettled.map(\.effect), [effect])
        let pending = try await store.retainedOutcome(of: effect)
        XCTAssertEqual(pending?.isSettled, false)
        XCTAssertEqual(pending?.disposition, .unknown)

        await faulting.clearFaults()
        await replacement.releaseHeld()
        try await waitUntil { await firstFinished.isSet }
        let firstResult = try await first.value.get()
        XCTAssertEqual(firstResult, FedTrackedCallResult(body: recovered, effect: effect))
        let outcome = try await withTimeout { try await client.settledOutcome(of: effect) }
        XCTAssertEqual(outcome, recovered)
        let remaining = try await store.unsettledEffects(forResponderPublicKey: responder)
        XCTAssertTrue(remaining.isEmpty)
        let replayedCalls = await replacement.sentFrames.filter { $0.knownType == .call }
        XCTAssertTrue(replayedCalls.isEmpty, "reconciliation must not replay the mutation")
    }

    func testWrongIncarnationTerminalDoesNotConsumeOrSettlePendingMutation() async throws {
        let directory = try FedStoreUnderTest.temporaryDirectory(removedAfter: self)
        let store = FedSQLiteStateStore(directoryURL: directory)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try await makeConnectedClient(store: store, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let transport = try await peer.transport(at: 0)
        let target = try FedManagementTarget(moduleID: "example-module")
        let (call, finished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: transport, mutating: true)
        let wrongEffect = FedEffectID(incarnation: peerIncarnation, seq: effect.seq)
        XCTAssertNotEqual(wrongEffect, effect)
        try await transport.reply(to: wrongEffect, body: Data(#"{"wrong":true}"#.utf8))

        // The receive loop handles the query reply after the wrong reply, so
        // this round trip proves the wrong terminal has already been processed.
        try await checkQuery(client: client, transport: transport, target: target)
        let finishedEarly = await finished.isSet
        XCTAssertFalse(finishedEarly, "a different incarnation cannot consume the waiter")
        let pending = try await store.retainedOutcome(of: effect)
        XCTAssertEqual(pending?.isSettled, false)
        let wrongOutcome = try await store.retainedOutcome(of: wrongEffect)
        XCTAssertNil(wrongOutcome)

        let correct = Data(#"{"correct":true}"#.utf8)
        try await transport.reply(to: effect, body: correct)
        try await waitUntil { await finished.isSet }
        let result = try await call.value.get()
        XCTAssertEqual(result, FedTrackedCallResult(body: correct, effect: effect))
        let persisted = try await withTimeout { try await client.settledOutcome(of: effect) }
        XCTAssertEqual(persisted, correct)
    }

    // MARK: - Queued mutations

    func testCancellingQueuedMutationLeavesNoIntentAndPreservesFIFO() async throws {
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try await makeConnectedClient(store: store, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let transport = try await peer.transport(at: 0)
        let lane = await peer.latestEngine?.originEffectLog
        let log = try XCTUnwrap(lane)
        let target = try FedManagementTarget(moduleID: "example-module")

        let (_, firstFinished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: transport, mutating: true)
        let (cancelled, cancelledFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await log.mutationLaneWaiterCount == 1 }
        let (next, nextFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await log.mutationLaneWaiterCount == 2 }
        let (last, lastFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await log.mutationLaneWaiterCount == 3 }

        cancelled.cancel()
        try await waitUntil("a cancelled lane waiter must finish while the lane is held") {
            await cancelledFinished.isSet
        }
        let error = try await trackedFailure(from: cancelled)
        XCTAssertTrue(error.underlying is CancellationError)
        XCTAssertNil(error.effect)
        let queued = await log.mutationLaneWaiterCount
        XCTAssertEqual(queued, 2)
        try await assertOnlyMutation(effect, on: transport, store: store)

        let body = Data(#"{"ok":true}"#.utf8)
        try await transport.reply(to: effect, body: body)
        try await waitUntil { await firstFinished.isSet }
        let nextEffect = try await waitForCall(on: transport, mutating: true, index: 1)
        try await transport.reply(to: nextEffect, body: body)
        try await waitUntil("the earliest remaining waiter must get the next turn") { await nextFinished.isSet }
        let nextResult = try await next.value.get()
        XCTAssertEqual(nextResult.effect, nextEffect)
        let lastEffect = try await waitForCall(on: transport, mutating: true, index: 2)
        try await transport.reply(to: lastEffect, body: body)
        try await waitUntil { await lastFinished.isSet }
        let lastResult = try await last.value.get()
        XCTAssertEqual(lastResult.effect, lastEffect)
    }

    func testDisconnectRefusesEveryQueuedMutationWithoutAnEffect() async throws {
        let store = FedMemoryStateStore()
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let client = try await makeConnectedClient(store: store, peer: peer)
        addTeardownBlock { await client.disconnect() }
        let transport = try await peer.transport(at: 0)
        let lane = await peer.latestEngine?.originEffectLog
        let log = try XCTUnwrap(lane)
        let target = try FedManagementTarget(moduleID: "example-module")

        let (first, firstFinished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: transport, mutating: true)
        let (second, secondFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await log.mutationLaneWaiterCount == 1 }
        let (third, thirdFinished) = startTrackedMutation(client: client, target: target)
        try await waitUntil { await log.mutationLaneWaiterCount == 2 }

        try await disconnectPromptly(client)
        try await waitUntil("disconnect must finish every queued mutation") {
            let secondDone = await secondFinished.isSet
            let thirdDone = await thirdFinished.isSet
            let firstDone = await firstFinished.isSet
            return firstDone && secondDone && thirdDone
        }
        let writtenError = try await trackedFailure(from: first)
        XCTAssertEqual(writtenError.effect, effect)
        XCTAssertEqual(writtenError.failure, .indeterminateMutation)
        for call in [second, third] {
            let error = try await trackedFailure(from: call)
            XCTAssertNil(error.effect)
            XCTAssertEqual(error.failure, .mutationNotSent(code: "session_lost_before_write"))
        }
        try await assertOnlyMutation(effect, on: transport, store: store)
    }

    func testEndingDrainingSessionRetiresOnlyItsOwnSharedLaneWaiter() async throws {
        for oldOwnsLog in [false, true] {
            try await checkEndingDrainingSession(oldOwnsLog: oldOwnsLog)
        }
    }

    private func checkEndingDrainingSession(oldOwnsLog: Bool) async throws {
        let store = FedMemoryStateStore()
        let responder = try FedPublicTestSupport.responderPublicKey()
        let providedLog = oldOwnsLog ? nil : FedOriginEffectLog(store: store, responderStaticPublicKey: responder)
        let oldPeer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let newPeer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let old = try await makeConnectedClient(store: store, peer: oldPeer, sharedEffectLog: providedLog)
        let oldEngine = await oldPeer.latestEngine
        let draining = try XCTUnwrap(oldEngine)
        let oldLog = await draining.originEffectLog
        let log = try XCTUnwrap(oldLog)
        let replacement = try await makeConnectedClient(store: store, peer: newPeer, sharedEffectLog: log)
        addTeardownBlock {
            await old.disconnect()
            await replacement.disconnect()
            await log.shutdown()
        }
        let oldTransport = try await oldPeer.transport(at: 0)
        let newTransport = try await newPeer.transport(at: 0)
        let target = try FedManagementTarget(moduleID: "example-module")

        // A durable claim keeps the lane held until both waiters are queued.
        let held = try await log.beginMutation(peerIncarnation: peerIncarnation, peerLedgerEpoch: liveEpoch)
        let (oldCall, oldFinished) = startTrackedMutation(client: old, target: target)
        try await waitUntil { await log.mutationLaneWaiterCount == 1 }
        let (newCall, newFinished) = startTrackedMutation(client: replacement, target: target)
        try await waitUntil { await log.mutationLaneWaiterCount == 2 }

        await draining.beginDrain()
        await old.disconnect()
        try await waitUntil("the draining session must retire its own shared lane waiter") {
            await oldFinished.isSet
        }
        let error = try await trackedFailure(from: oldCall)
        XCTAssertNil(error.effect)
        XCTAssertEqual(error.failure, .mutationNotSent(code: "session_lost_before_write"))
        let oldCalls = await oldTransport.sentFrames.filter { $0.knownType == .call }
        XCTAssertTrue(oldCalls.isEmpty)
        let replacementFinishedEarly = await newFinished.isSet
        XCTAssertFalse(replacementFinishedEarly)
        let outstanding = await log.mutationLaneWaiterCount
        XCTAssertEqual(outstanding, 1)
        let unsettled = try await store.unsettledEffects(forResponderPublicKey: responder)
        XCTAssertEqual(unsettled.map(\.effect), [held])

        try await log.commitTerminal(held, disposition: .notSent)
        let effect = try await waitForCall(on: newTransport, mutating: true)
        let body = Data(#"{"ok":true}"#.utf8)
        try await newTransport.reply(to: effect, body: body)
        try await waitUntil { await newFinished.isSet }
        let result = try await newCall.value.get()
        XCTAssertEqual(result, FedTrackedCallResult(body: body, effect: effect))
    }

    // MARK: - Across relaunch

    /// The app saves the effect id before showing "couldn't confirm", and asks
    /// again after a relaunch. Reconciliation settled the mutation before the
    /// relaunch and the send-log record was then pruned (a later recorded
    /// mutation replaced it as the regression sentinel); the outcome still
    /// resolves from a reopened SQLite store, through an id decoded from the
    /// saved bytes and through the saved text.
    func testSavedIdResolvesAfterReconciliationPrunedTheSendLogRowAndTheStoreWasReopened() async throws {
        let directory = try FedStoreUnderTest.temporaryDirectory(removedAfter: self)
        let recorded = Data(#"{"approved":true,"grant":"g-relaunch"}"#.utf8)
        let responder = try FedPublicTestSupport.responderPublicKey()

        let savedJSON: Data
        let savedText: String
        do {
            let store = FedSQLiteStateStore(directoryURL: directory)
            let peer = PeerScript(liveEpoch: liveEpoch) { dial in
                switch dial {
                case 0: return .dropCalls
                default: return .answerStatus(.recorded(kind: "response", body: recorded), hold: false, calls: .response(Data("{}".utf8)))
                }
            }
            let client = try await makeConnectedClient(store: store, peer: peer)
            let effect = try await sendTrackedApprovalAndCancel(client: client, peer: peer)
            savedJSON = try JSONEncoder().encode(effect)
            savedText = effect.persistentString

            await client.disconnect()
            try await client.connect()
            try await waitUntil { (try await store.retainedOutcome(of: effect))?.isSettled == true }

            // A later recorded mutation becomes the sentinel, so the settled
            // send-log record of the recovered one is pruned.
            _ = try await withTimeout {
                try await client.callManagement(
                    target: try FedManagementTarget(moduleID: "example-module"),
                    method: "item.update",
                    params: FedJSONObject(["request": .string("r-2")])
                )
            }
            let records = try await store.destination(forResponderPublicKey: responder)?.unresolvedEffects ?? []
            XCTAssertFalse(records.contains { $0.effect == effect }, "the send-log record was pruned")

            await client.disconnect()
            try await store.close()
            do {
                _ = try await client.settledOutcome(of: effect)
                XCTFail("a closed store must throw")
            } catch {
                XCTAssertEqual(error as? FedSettledOutcomeError, .storeClosed)
            }
        }

        // Relaunch: a new store and a new client over the same directory. No
        // session is needed to read the outcome.
        let reopened = FedSQLiteStateStore(directoryURL: directory)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
        let relaunched = try makeClient(store: reopened, peer: peer)
        let decoded = try JSONDecoder().decode(FedEffectID.self, from: savedJSON)
        let fromJSON = try await relaunched.settledOutcome(of: decoded)
        XCTAssertEqual(fromJSON, recorded)
        let fromText = try await relaunched.settledOutcome(ofPersistentString: savedText)
        XCTAssertEqual(fromText, recorded)
        let dialed = await peer.dialCount
        XCTAssertEqual(dialed, 0, "reading a kept outcome never contacts the computer")
        try await reopened.close()
    }

    /// A mutation whose reply was lost and that the app relaunched over
    /// before any reconciliation: the waiter on the relaunched client returns
    /// once the relaunched client's session reconciles it.
    func testSavedIdOfAnUnsettledMutationResolvesWhenTheRelaunchedClientReconciles() async throws {
        let directory = try FedStoreUnderTest.temporaryDirectory(removedAfter: self)
        let recorded = Data(#"{"approved":false,"reason":"declined"}"#.utf8)

        let savedText: String
        do {
            let store = FedSQLiteStateStore(directoryURL: directory)
            let peer = PeerScript(liveEpoch: liveEpoch) { _ in .dropCalls }
            let client = try await makeConnectedClient(store: store, peer: peer)
            savedText = try await sendTrackedApprovalAndCancel(client: client, peer: peer).persistentString
            await client.disconnect()
            try await store.close()
        }

        let reopened = FedSQLiteStateStore(directoryURL: directory)
        let peer = PeerScript(liveEpoch: liveEpoch) { _ in
            .answerStatus(.recorded(kind: "response", body: recorded), hold: false)
        }
        let relaunched = try makeClient(store: reopened, peer: peer)
        let waiter = Task { try await relaunched.settledOutcome(ofPersistentString: savedText) }
        try await relaunched.connect()
        let body = try await withTimeout { try await waiter.value }
        XCTAssertEqual(body, recorded)
        await relaunched.disconnect()
        try await reopened.close()
    }

    // MARK: - Persistent form

    func testPersistentStringRoundTripsAndRejectsEverythingElse() throws {
        let ids = [
            FedEffectID(incarnation: "1c56cf6c-6d3d-4a9e-9d3a-2f6e9a1d4b42", seq: 1),
            FedEffectID(incarnation: "with:colons:inside", seq: 0),
            FedEffectID(incarnation: "x", seq: UInt64.max),
        ]
        for id in ids {
            XCTAssertEqual(FedEffectID(persistentString: id.persistentString), id)
            let json = try JSONEncoder().encode(id)
            XCTAssertEqual(try JSONDecoder().decode(FedEffectID.self, from: json), id)
        }
        XCTAssertEqual(ids[0].persistentString, "fedeffect1:1:1c56cf6c-6d3d-4a9e-9d3a-2f6e9a1d4b42")
        for text in [
            "", "fedeffect1", "fedeffect1:", "fedeffect1::x", "fedeffect1:1", "fedeffect1:1:",
            "fedeffect2:1:x", "FEDEFFECT1:1:x", "fedeffect1:+1:x", "fedeffect1:01:x", "fedeffect1: 1:x",
            "fedeffect1:١:x", "fedeffect1:18446744073709551616:x",
        ] {
            XCTAssertNil(FedEffectID(persistentString: text), text)
        }
    }

    // MARK: - Helpers

    private func assertRecoveryAfterPeerRestart(
        reply: PeerBehaviour.StatusReply, disposition: FedEffectDisposition, body: Data? = nil
    ) async throws {
        let store = FedMemoryStateStore()
        let freshBody = Data(#"{"updated":true}"#.utf8)
        let peer = PeerScript(
            liveEpoch: liveEpoch, reconnectEpoch: restartedEpoch, reconnectIncarnation: restartedIncarnation
        ) { dial in
            dial == 0 ? .dropCalls : .answerStatus(reply, hold: true, calls: .response(freshBody))
        }
        let clock = FedFakeClock()
        let client = try await makeConnectedClient(store: store, peer: peer, clock: clock)
        addTeardownBlock { await client.disconnect() }
        let first = try await peer.transport(at: 0)
        let target = try FedManagementTarget(moduleID: "example-module")
        let (call, finished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: first, mutating: true)
        let pinnedPeer = try FedPublicTestSupport.humanProfile().responderStaticPublicKey
        let unsettled = try await store.unsettledEffects(forResponderPublicKey: pinnedPeer)
        let pending = unsettled.first { $0.effect == effect }
        XCTAssertEqual(pending?.peerLedgerEpoch, liveEpoch)
        XCTAssertEqual(pending?.peerIncarnation, peerIncarnation)
        XCTAssertEqual(pending?.isSettled, false)
        let before = try await store.snapshot()

        try await reconnectAfterClosing(first, client: client, clock: clock)
        let second = try await waitForRecovery(on: peer, client: client)
        let reconciling = await second.sentFrames
        let query = reconciling.first { $0.knownType == .effectStatus }
        XCTAssertEqual(query?.header["effect"].flatMap(FedEffectID.fromJSON), effect)
        XCTAssertFalse(reconciling.contains { $0.knownType == .call })

        let after = try await store.snapshot()
        XCTAssertEqual(Set(after.destinations.keys), Set(before.destinations.keys))
        let destination = try await store.destination(forResponderPublicKey: pinnedPeer)
        XCTAssertEqual(destination?.responderStaticPublicKey, pinnedPeer)
        XCTAssertEqual(destination?.observedPeerIncarnation, restartedIncarnation)
        XCTAssertEqual(destination?.observedPeerLedgerEpoch, restartedEpoch)

        await second.releaseHeld()
        try await waitUntil { await finished.isSet }
        let settled = try await store.retainedOutcome(of: effect)
        XCTAssertEqual(settled?.disposition, disposition)
        if let body {
            let result = try await call.value.get()
            XCTAssertEqual(result, FedTrackedCallResult(body: body, effect: effect))
        } else {
            let error = try await trackedFailure(from: call)
            XCTAssertEqual(error.effect, effect)
            XCTAssertEqual(error.failure, .indeterminateMutation, "a miss in a fresh epoch is not retry-safe")
        }

        let next = try await withTimeout {
            try await client.callManagementTracked(target: target, method: "item.update", params: [:])
        }
        let nextEffect = try XCTUnwrap(next.effect)
        XCTAssertEqual(next.body, freshBody)
        XCTAssertNotEqual(nextEffect, effect)
        let firstCalls = await first.sentFrames.filter { $0.knownType == .call }
        let secondCalls = await second.sentFrames.filter { $0.knownType == .call }
        XCTAssertEqual(firstCalls.map { $0.header["effect"].flatMap(FedEffectID.fromJSON) }, [effect])
        XCTAssertEqual(secondCalls.map { $0.header["effect"].flatMap(FedEffectID.fromJSON) }, [nextEffect])
    }

    private func reconnectAfterClosing(
        _ transport: ScriptedPeerTransport, client: SubcFedClient, clock: FedFakeClock
    ) async throws {
        await transport.close()
        try await waitUntil {
            if case .reconnectWaiting = await client.state { return true }
            return false
        }
        clock.advance(byMilliseconds: 1_000)
    }

    private func startTrackedMutation(client: SubcFedClient, target: FedManagementTarget)
        -> (Task<Result<FedTrackedCallResult, Error>, Never>, FinishFlag)
    {
        let finished = FinishFlag()
        let task = Task { () -> Result<FedTrackedCallResult, Error> in
            let result: Result<FedTrackedCallResult, Error>
            do {
                result = .success(try await client.callManagementTracked(target: target, method: "item.update", params: [:]))
            } catch {
                result = .failure(error)
            }
            await finished.mark()
            return result
        }
        return (task, finished)
    }

    private func trackedFailure(
        from task: Task<Result<FedTrackedCallResult, Error>, Never>
    ) async throws -> FedTrackedCallError {
        switch await task.value {
        case .failure(let error):
            return try XCTUnwrap(error as? FedTrackedCallError)
        case .success:
            XCTFail("expected a tracked mutation failure")
            throw FedFailure.disconnected
        }
    }

    private func assertOnlyMutation(
        _ effect: FedEffectID, on transport: ScriptedPeerTransport, store: FedMemoryStateStore,
        ignoringQueries: Bool = false
    ) async throws {
        let sent = await transport.sentFrames.filter {
            $0.knownType == .call && (!ignoringQueries || $0.header["mutating"] == .boolean(true))
        }
        XCTAssertEqual(sent.count, 1)
        let unsettled = try await store.unsettledEffects(forResponderPublicKey: FedPublicTestSupport.responderPublicKey())
        XCTAssertEqual(unsettled.map(\.effect), [effect])
    }

    private func waitForCall(on transport: ScriptedPeerTransport, mutating: Bool, index: Int = 0) async throws -> FedEffectID {
        let matches: @Sendable (FedFrame) -> Bool = {
            $0.knownType == .call && $0.header["mutating"] == .boolean(mutating)
        }
        try await waitUntil("missing call frame (mutating: \(mutating), index: \(index))") {
            await transport.sentFrames.filter(matches).count > index
        }
        let calls = await transport.sentFrames.filter(matches)
        return try XCTUnwrap(calls[index].header["effect"].flatMap(FedEffectID.fromJSON))
    }

    private func checkQuery(client: SubcFedClient, transport: ScriptedPeerTransport, target: FedManagementTarget) async throws {
        let query = Task {
            try await withTimeout {
                try await client.callManagement(target: target, method: "item.list", params: [:])
            }
        }
        let effect = try await waitForCall(on: transport, mutating: false)
        let items = Data(#"{"items":[]}"#.utf8)
        try await transport.reply(to: effect, body: items)
        let body = try await query.value
        XCTAssertEqual(body, items)
    }

    private func startAdvisoryRecovery(client: SubcFedClient, peer: PeerScript) async throws
        -> (Task<Result<FedTrackedCallResult, Error>, Never>, FinishFlag, FedEffectID)
    {
        let target = try FedManagementTarget(moduleID: "example-module")
        let first = try await peer.transport(at: 0)
        let (call, finished) = startTrackedMutation(client: client, target: target)
        let effect = try await waitForCall(on: first, mutating: true)
        try await sendAdvisory(to: effect, on: first)
        return (call, finished, effect)
    }

    private func sendAdvisory(to effect: FedEffectID, on transport: ScriptedPeerTransport) async throws {
        try await transport.reply(to: effect, kind: "error", body: Data(#"{"code":"fed_dispatch_ambiguous"}"#.utf8))
    }

    private func waitForRecovery(on peer: PeerScript, client: SubcFedClient, statusCount: Int = 1) async throws -> ScriptedPeerTransport {
        try await waitUntil("automatic recovery must dial a replacement") { await peer.dialCount >= 2 }
        try await waitUntil("the replacement must become ready") {
            if case .ready = await client.state { return true }
            return false
        }
        let replacement = try await peer.transport(at: 1)
        try await waitUntil("the replacement must ask about \(statusCount) effects") {
            await replacement.sentFrames.filter { $0.knownType == .effectStatus }.count == statusCount
        }
        return replacement
    }

    private func readySessionID(of client: SubcFedClient) async throws -> String {
        guard case .ready(let sessionID) = await client.state else {
            XCTFail("the client must be ready")
            throw FedFailure.disconnected
        }
        return sessionID
    }

    private func disconnectPromptly(_ client: SubcFedClient) async throws {
        let finished = FinishFlag()
        let disconnect = Task {
            await client.disconnect()
            await finished.mark()
        }
        defer { disconnect.cancel() }
        try await waitUntil("disconnect must return without waiting for any peer answer") { await finished.isSet }
    }

    /// Leaves an unsettled effect without starting recovery, to exercise later
    /// lookup and relaunch independently of the original call.
    private func sendTrackedApprovalAndCancel(
        client: SubcFedClient,
        peer: PeerScript
    ) async throws -> FedEffectID {
        let dial = await peer.dialCount - 1
        let transport = try await peer.transport(at: dial)
        let call = Task {
            try await client.callManagementTracked(
                target: try FedManagementTarget(moduleID: "example-module"),
                method: "item.update",
                params: FedJSONObject(["request": .string("r-1")])
            )
        }
        try await waitUntil { await transport.sentFrames.contains { $0.knownType == .call } }
        call.cancel()
        do {
            _ = try await withTimeout { try await call.value }
            XCTFail("the cancelled call must not return success")
            throw FedFailure.disconnected
        } catch let error as FedTrackedCallError {
            XCTAssertTrue(error.underlying is CancellationError)
            let sent = await transport.sentFrames.last { $0.knownType == .call }?.header["effect"]
            let effect = try XCTUnwrap(error.effect, "a lost mutation reports its effect id")
            XCTAssertEqual(sent.flatMap(FedEffectID.fromJSON), effect)
            return effect
        }
    }

    private func makeClient(
        store: any FedStateStore, peer: PeerScript, sharedEffectLog: FedOriginEffectLog? = nil,
        clock: FedFakeClock = FedFakeClock(), dialPolicy: FedDialPolicy = FedDialPolicy(),
        deadlineMs: UInt64 = FedAdmissionPolicySnapshot.defaultDeadlineMs,
        candidates: [FedPeerCandidate]? = nil, dialCandidates: SubcFedClient.DialCandidatesProvider? = nil,
        relayCandidate: SubcFedClient.RelayCandidateProvider? = nil, replacementCatalogJSON: String? = nil,
        beforeDial: @escaping @Sendable (FedPeerCandidate) async throws -> Void = { _ in }
    ) throws -> SubcFedClient {
        let catalog = catalogJSON
        let factory = RecordingDialFactory { candidate, context in
            try await beforeDial(candidate)
            let current = await peer.dialCount == 0 ? catalog : replacementCatalogJSON ?? catalog
            let transport = await peer.nextTransport(catalogJSON: current)
            let engine = FedSessionEngine(deps: .init(
                transport: transport,
                store: context.stateStore,
                clock: FedFakeClock(),
                localPublicKey: context.localPublicKey,
                responderStaticPublicKey: context.responderStaticPublicKey,
                helloPolicy: try FedHelloPolicy(),
                connectionAttemptID: context.attemptID,
                sharedEffectLog: sharedEffectLog
            ))
            await peer.recordEngine(engine)
            return FedDialedSession(engine: engine, transport: transport)
        }
        let base = try FedPublicTestSupport.humanProfile(candidates: candidates)
        let profile = try FedPeerProfile(
            peerIdentity: base.peerIdentity, responderStaticPublicKey: base.responderStaticPublicKey,
            enrollmentClass: base.enrollmentClass, isVerified: base.isVerified,
            candidates: base.candidates, defaultDeadlineMs: deadlineMs
        )
        return SubcFedClient(
            profile: profile,
            dialPolicy: dialPolicy,
            keyStore: try FedPublicTestSupport.keyStore(),
            stateStore: store,
            observedNetwork: { try! FedPublicTestSupport.observedHomeLAN() },
            clock: clock,
            dialFactory: factory,
            dialCandidates: dialCandidates,
            relayCandidate: relayCandidate
        )
    }

    private func makeConnectedClient(
        store: any FedStateStore, peer: PeerScript, sharedEffectLog: FedOriginEffectLog? = nil,
        clock: FedFakeClock = FedFakeClock(), dialPolicy: FedDialPolicy = FedDialPolicy(),
        deadlineMs: UInt64 = FedAdmissionPolicySnapshot.defaultDeadlineMs,
        candidates: [FedPeerCandidate]? = nil, dialCandidates: SubcFedClient.DialCandidatesProvider? = nil,
        relayCandidate: SubcFedClient.RelayCandidateProvider? = nil, replacementCatalogJSON: String? = nil,
        beforeDial: @escaping @Sendable (FedPeerCandidate) async throws -> Void = { _ in }
    ) async throws -> SubcFedClient {
        let client = try makeClient(
            store: store, peer: peer, sharedEffectLog: sharedEffectLog,
            clock: clock, dialPolicy: dialPolicy, deadlineMs: deadlineMs,
            candidates: candidates, dialCandidates: dialCandidates, relayCandidate: relayCandidate,
            replacementCatalogJSON: replacementCatalogJSON, beforeDial: beforeDial
        )
        try await withTimeout { try await client.connect() }
        guard case .ready = await client.state else {
            XCTFail("the client did not become ready")
            throw FedFailure.disconnected
        }
        return client
    }

    private func startConnect(_ client: SubcFedClient, finished: FinishFlag) -> Task<Result<Void, Error>, Never> {
        Task {
            let result: Result<Void, Error>
            do {
                try await client.connect()
                result = .success(())
            } catch {
                result = .failure(error)
            }
            await finished.mark()
            return result
        }
    }

    private func waitForReconnect(_ client: SubcFedClient) async throws
        -> (deadline: UInt64, failure: FedFailure, recovery: FedRecovery)
    {
        try await waitUntil {
            if case .reconnectWaiting = await client.state { return true }
            return false
        }
        let snapshot = await client.connection
        guard case .reconnectWaiting(let deadline, let failure) = snapshot.state else { throw FedFailure.disconnected }
        return (deadline, failure, try XCTUnwrap(snapshot.recovery))
    }

    private func relayCandidate(id: String, pipe: String) throws -> FedPeerCandidate {
        let pipeID = String(repeating: pipe, count: 26)
        let token = FedPublicTestSupport.pipeTokenWireText(
            pipeID: pipeID, side: .a, deviceX25519PublicKey: try FedPublicTestSupport.localPublicKey(), tokenVersion: 1
        )
        return .relay(try FedRelayCandidate(
            candidateID: id, relayURL: URL(string: "wss://relay.example.com")!, pipeToken: Data(token.utf8),
            accountID: "acct", pipeID: pipeID, side: .a, tokenVersion: 1,
            accountSigningPublicKey: Data(repeating: 0x33, count: 32), accountKeyID: "key-1"
        ))
    }

    private func waitUntil(
        _ failureMessage: String = "timed out waiting for a condition",
        timeoutNanoseconds: UInt64 = 5_000_000_000,
        _ predicate: @escaping () async throws -> Bool
    ) async throws {
        let start = DispatchTime.now().uptimeNanoseconds
        while true {
            if try await predicate() { return }
            if DispatchTime.now().uptimeNanoseconds &- start > timeoutNanoseconds {
                XCTFail(failureMessage)
                throw FedFailure.disconnected
            }
            try await Task.sleep(nanoseconds: 2_000_000)
        }
    }
}

// MARK: - Scripted computer

private struct TimeoutFailure: Error {}

/// Turns a would-be hang into a test failure.
private func withTimeout<T: Sendable>(
    _ nanoseconds: UInt64 = 5_000_000_000,
    _ operation: @escaping @Sendable () async throws -> T
) async throws -> T {
    try await withThrowingTaskGroup(of: T.self) { group in
        group.addTask { try await operation() }
        group.addTask {
            try await Task.sleep(nanoseconds: nanoseconds)
            throw TimeoutFailure()
        }
        defer { group.cancelAll() }
        guard let result = try await group.next() else { throw TimeoutFailure() }
        return result
    }
}

/// Set by a task when it finishes, so a test can tell it has not, yet.
private actor FinishFlag {
    private(set) var isSet = false
    func mark() { isSet = true }
}

private actor DialAttempts {
    private let failures: Set<Int>
    private let failure: any Error
    private(set) var candidates: [FedPeerCandidate] = []

    init(failures: Set<Int> = [], failure: any Error = URLError(.networkConnectionLost)) {
        self.failures = failures
        self.failure = failure
    }

    func record(_ candidate: FedPeerCandidate) throws {
        candidates.append(candidate)
        if failures.contains(candidates.count) { throw failure }
    }
}

private actor CandidateOffers {
    private var remaining: ArraySlice<[FedPeerCandidate]?>
    private(set) var peers: [Data] = []

    init(_ offers: [[FedPeerCandidate]?]) { remaining = offers[...] }

    func next(for profile: FedPeerProfile) throws -> [FedPeerCandidate] {
        peers.append(profile.responderStaticPublicKey)
        guard let offer = remaining.popFirst(), let offer else { throw URLError(.networkConnectionLost) }
        return offer
    }
}

private actor BlockedCandidateProvider {
    private var continuation: CheckedContinuation<Void, Never>?
    private(set) var wasCancelled = false
    var isSuspended: Bool { continuation != nil }

    func get<Value: Sendable>(_ value: Value) async -> Value {
        await withTaskCancellationHandler {
            await withCheckedContinuation { continuation = $0 }
        } onCancel: {
            Task { await self.markCancelled() }
        }
        return value
    }

    private func markCancelled() { wasCancelled = true }

    func release() {
        continuation?.resume()
        continuation = nil
    }
}

/// How the scripted computer treats one session.
private enum PeerBehaviour: Sendable {
    enum CallReply: Sendable {
        case drop
        case response(Data)
    }

    enum StatusReply: Sendable {
        case recorded(kind: String, body: Data)
        case notFound
        case bodyOmitted
    }

    /// Receives calls and never answers them; ignores status queries.
    case dropCalls
    /// Answers every call.
    case answerCalls(CallReply)
    /// Answers every `effect_status` query; with `hold`, keeps the answers
    /// until `ScriptedPeerTransport.releaseHeld()`.
    case answerStatus(StatusReply, hold: Bool, calls: CallReply = .drop)

    var callReply: CallReply {
        switch self {
        case .dropCalls: return .drop
        case .answerCalls(let reply): return reply
        case .answerStatus(_, _, let calls): return calls
        }
    }
}

/// Hands out one scripted transport per dial; `behaviour` chooses how the
/// computer acts on the session of each dial, counted from zero.
private actor PeerScript {
    private let liveEpoch: String
    private let reconnectEpoch: String?
    private let reconnectIncarnation: String?
    private let behaviour: @Sendable (Int) -> PeerBehaviour
    private var transports: [ScriptedPeerTransport] = []
    private(set) var latestEngine: FedSessionEngine?

    init(
        liveEpoch: String, reconnectEpoch: String? = nil, reconnectIncarnation: String? = nil,
        behaviour: @escaping @Sendable (Int) -> PeerBehaviour
    ) {
        self.liveEpoch = liveEpoch
        self.reconnectEpoch = reconnectEpoch
        self.reconnectIncarnation = reconnectIncarnation
        self.behaviour = behaviour
    }

    var dialCount: Int { transports.count }

    func recordEngine(_ engine: FedSessionEngine) { latestEngine = engine }

    func nextTransport(catalogJSON: String) -> ScriptedPeerTransport {
        let isReconnect = !transports.isEmpty
        let transport = ScriptedPeerTransport(
            behaviour: behaviour(transports.count),
            liveEpoch: isReconnect ? (reconnectEpoch ?? liveEpoch) : liveEpoch,
            catalogJSON: catalogJSON,
            peerIncarnation: isReconnect ? reconnectIncarnation : nil
        )
        transports.append(transport)
        return transport
    }

    func transport(at index: Int) throws -> ScriptedPeerTransport {
        guard transports.indices.contains(index) else { throw FedFailure.disconnected }
        return transports[index]
    }
}

/// The computer's side of one session. Every frame the phone writes is
/// decoded on `send`, and the computer's answers are queued for `receive`.
private actor ScriptedPeerTransport: FedSessionByteTransport {
    private let features: Set<String>
    private let peerIncarnation: String

    private let behaviour: PeerBehaviour
    private let liveEpoch: String
    private let catalogJSON: String
    private var inbound: [Data] = []
    private var waiters: [CheckedContinuation<Data, Error>] = []
    private var closed = false
    private var helloSent = false
    private var helloReceived = false
    private var held: [Data] = []
    private(set) var sentFrames: [FedFrame] = []

    init(behaviour: PeerBehaviour, liveEpoch: String, catalogJSON: String, peerIncarnation: String? = nil,
         features: Set<String> = ["mgmt-v1", "effects-v1"]) {
        self.behaviour = behaviour
        self.liveEpoch = liveEpoch
        self.catalogJSON = catalogJSON
        self.peerIncarnation = peerIncarnation ?? "00000000-0000-4000-8000-0000000000aa"
        self.features = features
    }

    func send(_ bytes: Data) async throws {
        if closed { throw FedFailure.disconnected }
        var decoder = FedFrameStreamDecoder(
            negotiatedMaximumBodyLength: FedFrameCodec.defaultMaximumBodyLength,
            negotiationComplete: helloReceived,
            negotiatedFeatures: features
        )
        for frame in try decoder.append(bytes) {
            sentFrames.append(frame)
            try answer(frame)
        }
    }

    /// A computer sends its hello right behind the handshake, before it has
    /// read anything. The phone waits for it.
    private func sendHelloOnce() throws {
        guard !helloSent else { return }
        helloSent = true
        try enqueue(FedHelloCodec.buildLocalHello(
            policy: try FedHelloPolicy(features: Array(features)),
            incarnation: peerIncarnation,
            ledgerEpoch: liveEpoch,
            connectionAttemptID: String(repeating: "f", count: 32)
        ), negotiationComplete: false)
    }

    func receive() async throws -> Data {
        if closed { throw FedFailure.disconnected }
        try sendHelloOnce()
        if !inbound.isEmpty { return inbound.removeFirst() }
        return try await withCheckedThrowingContinuation { waiters.append($0) }
    }

    func close() async {
        closed = true
        let pending = waiters
        waiters.removeAll()
        for waiter in pending { waiter.resume(throwing: FedFailure.disconnected) }
    }

    /// Delivers the `effect_status` answers held back so far.
    func releaseHeld() {
        let pending = held
        held.removeAll()
        for bytes in pending { enqueue(bytes) }
    }

    func reply(to effect: FedEffectID, kind: String = "response", body: Data) throws {
        try enqueue(FedFrame(
            type: FedFrameType.callFrame.rawValue,
            fields: ["effect": .object(effect.asJSONObject), "k": .string(kind), "binary": .boolean(false), "last": .boolean(true)],
            body: body
        ), negotiationComplete: true)
    }

    private func answer(_ frame: FedFrame) throws {
        switch frame.knownType {
        case .hello:
            helloReceived = true
        case .catalog:
            try enqueue(FedFrame(
                type: FedFrameType.catalog.rawValue,
                fields: ["generation": .integer(1)],
                body: Data(catalogJSON.utf8)
            ), negotiationComplete: true)
        case .call:
            guard case .response(let body) = behaviour.callReply, let effect = frame.header["effect"] else { return }
            try enqueue(FedFrame(
                type: FedFrameType.callFrame.rawValue,
                fields: ["effect": effect, "k": .string("response"), "binary": .boolean(false), "last": .boolean(true)],
                body: body
            ), negotiationComplete: true)
        case .effectStatus:
            guard case .answerStatus(let reply, let hold, _) = behaviour, let effect = frame.header["effect"] else { return }
            var fields: [String: FedJSONValue] = [
                "effect": effect,
                "ledger_epoch": .string(liveEpoch),
                "ledger_complete": .boolean(true),
            ]
            let body: Data
            switch reply {
            case .recorded(let kind, let recorded):
                fields["status"] = .string("recorded")
                fields["k"] = .string(kind)
                body = recorded
            case .notFound:
                fields["status"] = .string("not_found")
                body = Data()
            case .bodyOmitted:
                fields["status"] = .string("recorded")
                fields["k"] = .string("response")
                fields["body_omitted"] = .boolean(true)
                body = Data()
            }
            let bytes = try FedFrameCodec.encode(
                FedFrame(type: FedFrameType.effectStatusResult.rawValue, fields: fields, body: body),
                negotiationComplete: true,
                negotiatedFeatures: features
            )
            if hold { held.append(bytes) } else { enqueue(bytes) }
        default:
            return
        }
    }

    private func enqueue(_ frame: FedFrame, negotiationComplete: Bool) throws {
        enqueue(try FedFrameCodec.encode(
            frame,
            negotiationComplete: negotiationComplete,
            negotiatedFeatures: negotiationComplete ? features : []
        ))
    }

    private func enqueue(_ bytes: Data) {
        if closed { return }
        if let waiter = waiters.first {
            waiters.removeFirst()
            waiter.resume(returning: bytes)
        } else {
            inbound.append(bytes)
        }
    }
}
