import Foundation
import XCTest
@testable import SubcFed

final class FedAdmissionAndEffectLogTests: XCTestCase {
    private let responder = Data(repeating: 0xCD, count: 32)
    private let localKey = Data(repeating: 0x11, count: 32)

    func testAdmissionIsResponderKeyScopedAcrossRoles() async throws {
        let clock = FedFakeClock()
        let policy = try FedAdmissionPolicySnapshot(queueCapacity: 4, defaultDeadlineMs: 30_000)
        let controller = FedAdmissionController(
            responderStaticPublicKey: responder,
            configuration: .init(policy: policy, peerMaxInFlight: 1),
            clock: clock
        )

        let primary = try await controller.acquire()
        let inFlight1 = await controller.inFlightCount
        XCTAssertEqual(inFlight1, 1)

        // Same budget applies whether the call sits on primary, draining, or
        // replacement — capacity is peer-key scoped, not session scoped.
        let queued = Task { try await controller.acquire() }
        // Give the queue a turn.
        try await Task.sleep(nanoseconds: 10_000_000)
        let queuedCount = await controller.queuedCount
        XCTAssertEqual(queuedCount, 1)

        await controller.release(primary)
        let second = try await queued.value
        let inFlight2 = await controller.inFlightCount
        XCTAssertEqual(inFlight2, 1)
        await controller.release(second)
    }

    func testQueueCapacityTimeoutCancellationAndDeadlineSnapshot() async throws {
        let clock = FedFakeClock(nowNanoseconds: 1_000)
        let policy = try FedAdmissionPolicySnapshot(
            queueCapacity: 1,
            queueWaitTimeoutMs: 50,
            defaultDeadlineMs: 12_345
        )
        let controller = FedAdmissionController(
            responderStaticPublicKey: responder,
            configuration: .init(policy: policy, peerMaxInFlight: 1),
            clock: clock
        )

        let first = try await controller.acquire(policy: policy)
        XCTAssertEqual(first.deadlineMs, 12_345)

        // Capacity zero fails immediately without call emission.
        let zeroPolicy = try FedAdmissionPolicySnapshot(queueCapacity: 0, defaultDeadlineMs: 1_000)
        do {
            _ = try await controller.acquire(policy: zeroPolicy)
            XCTFail("expected queue full")
        } catch let error as FedFailure {
            XCTAssertEqual(error, .admissionQueueFull)
        }

        // Fill the single queue slot, then one more fails as full.
        let waiter = Task { try await controller.acquire(policy: policy) }
        try await Task.sleep(nanoseconds: 5_000_000)
        do {
            _ = try await controller.acquire(policy: policy)
            XCTFail("expected queue full at capacity")
        } catch let error as FedFailure {
            XCTAssertEqual(error, .admissionQueueFull)
        }

        // Timeout wins before permit.
        clock.advance(byMilliseconds: 50)
        do {
            _ = try await waiter.value
            XCTFail("expected timeout")
        } catch let error as FedFailure {
            XCTAssertEqual(error, .admissionQueueTimedOut)
        }

        // Cancellation before permit emits neither call nor cancel.
        let cancellable = Task { try await controller.acquire(policy: policy) }
        try await Task.sleep(nanoseconds: 5_000_000)
        cancellable.cancel()
        do {
            _ = try await cancellable.value
            XCTFail("expected cancellation")
        } catch let error as FedFailure {
            XCTAssertEqual(error, .cancelled)
        } catch is CancellationError {
            // Task cancellation may surface as CancellationError depending on timing.
        }

        await controller.release(first)
        await controller.shutdown(with: .suspended)
        let inFlightAfter = await controller.inFlightCount
        let queuedAfter = await controller.queuedCount
        XCTAssertEqual(inFlightAfter, 0)
        XCTAssertEqual(queuedAfter, 0)
    }

    /// The call that asks keeps its permit until the answer has arrived, so the answer must not wait for one.
    func testOneAnswerGoesBeyondTheCapacityWhileItsQuestionIsOpen() async throws {
        let policy = try FedAdmissionPolicySnapshot(queueCapacity: 4, defaultDeadlineMs: 30_000)
        let controller = FedAdmissionController(
            responderStaticPublicKey: responder,
            configuration: .init(policy: policy, peerMaxInFlight: 1),
            clock: FedFakeClock()
        )
        func acquire(_ role: FedAdmissionRole, isLedgered: Bool = false) -> Task<FedAdmissionPermit, Error> {
            Task { try await controller.acquire(policy: nil, isLedgered: isLedgered, role: role) }
        }
        func waits(_ count: Int) async throws {
            for _ in 0..<200 where await controller.queuedCount != count { try await Task.sleep(nanoseconds: 2_000_000) }
            let queued = await controller.queuedCount
            XCTAssertEqual(queued, count)
        }

        // Without an open question an answer waits like any other call.
        let read = try await controller.acquire()
        let early = acquire(.answersThePerson)
        try await waits(1)
        await controller.release(read)
        await controller.release(try await early.value)

        let question = try await acquire(.asksThePerson, isLedgered: true).value
        let other = acquire(.ordinary)
        try await waits(1)
        let answer = try await acquire(.answersThePerson).value
        let inFlight = await controller.inFlightCount
        XCTAssertEqual(inFlight, 1, "the answer took the place of an ordinary call")

        // Only one at a time. The next one passes the ordinary call that waits longer.
        let second = acquire(.answersThePerson)
        try await waits(2)
        await controller.release(answer)
        let secondAnswer = try await second.value
        try await waits(1)

        // A lost connection takes the answer's permit along. The outcome of the call that asks is still unknown, so its question stays
        // open and another answer can go out.
        await controller.teardownSession()
        do {
            _ = try await other.value
            XCTFail("a call of the lost connection was admitted")
        } catch let error as FedFailure {
            XCTAssertEqual(error, .disconnected)
        }
        await controller.release(secondAnswer)
        let third = try await acquire(.answersThePerson).value
        await controller.release(question)

        // The question is over, and its place is free for one call.
        let last = try await controller.acquire()
        await controller.release(third)
        let late = acquire(.answersThePerson)
        try await waits(1)
        await controller.release(last)
        _ = try await late.value
    }

    func testMutationIntentBeforeWriteAndTerminalBeforeSurface() async throws {
        let store = FedMemoryStateStore()
        _ = try await store.open(localPublicKey: localKey)
        let log = FedOriginEffectLog(store: store, responderStaticPublicKey: responder)

        let effect = try await log.beginMutation(
            peerIncarnation: "00000000-0000-4000-8000-0000000000aa",
            peerLedgerEpoch: "00000000-0000-4000-8000-0000000000bb"
        )
        var unsettled = try await log.unsettled()
        XCTAssertEqual(unsettled.count, 1)
        XCTAssertEqual(unsettled[0].phase, .intent)

        // Simulate first network write, then mark sent.
        try await log.markSent(effect)
        unsettled = try await log.unsettled()
        XCTAssertEqual(unsettled[0].phase, .sent)

        let body = Data(#"{"result":1}"#.utf8)
        let applied = try await log.applyTerminalFrame(
            effect: effect,
            kind: "response",
            body: body,
            bodyOmitted: false,
            errorCode: nil
        )
        XCTAssertEqual(applied?.disposition, .recorded)
        XCTAssertEqual(applied?.body, body)

        // After terminal commit the row is settled and watermark may advance.
        unsettled = try await log.unsettled()
        XCTAssertTrue(unsettled.isEmpty)
        let watermark = try await log.durableConfirmedWatermark()
        XCTAssertEqual(watermark?.seq, effect.seq)
    }

    func testReconciliationWithoutBlindReplay() async throws {
        let store = FedMemoryStateStore()
        _ = try await store.open(localPublicKey: localKey)
        let log = FedOriginEffectLog(store: store, responderStaticPublicKey: responder)
        let effect = try await log.beginMutation(
            peerIncarnation: "00000000-0000-4000-8000-0000000000aa",
            peerLedgerEpoch: "epoch-1"
        )
        try await log.markSent(effect)
        await log.noteIndeterminateLoss(effect)

        // not_found + complete + matching epochs → not_sent (never auto-replayed).
        let disposition = try await log.applyStatusResult(
            effect: effect,
            status: "not_found",
            ledgerComplete: true,
            resultLedgerEpoch: "epoch-1",
            liveHelloEpoch: "epoch-1",
            kind: nil,
            body: nil,
            bodyOmitted: false
        )
        XCTAssertEqual(disposition, .notSent)

        // recorded body is recovered byte-verbatim.
        let effect2 = try await log.beginMutation(
            peerIncarnation: "00000000-0000-4000-8000-0000000000aa",
            peerLedgerEpoch: "epoch-1"
        )
        try await log.markSent(effect2)
        let recovered = Data([0xDE, 0xAD, 0xBE, 0xEF])
        let recorded = try await log.applyStatusResult(
            effect: effect2,
            status: "recorded",
            ledgerComplete: true,
            resultLedgerEpoch: "epoch-1",
            liveHelloEpoch: "epoch-1",
            kind: "response",
            body: recovered,
            bodyOmitted: false
        )
        XCTAssertEqual(recorded, .recorded)
        let dest = try await store.destination(forResponderPublicKey: responder)
        let row = dest?.unresolvedEffects.first { $0.effect == effect2 }
        XCTAssertEqual(row?.terminalBody, recovered)
    }

    func testFeatureDowngradeAndCallRefusalClassification() async throws {
        let unsupported = FedOriginEffectLog.classify(
            operationKind: "mutate",
            peerFeatures: ["mgmt-v1"]
        )
        XCTAssertEqual(unsupported.refusal, .fedEffectsUnsupported)

        let pure = FedOriginEffectLog.classify(
            operationKind: "query",
            peerFeatures: ["mgmt-v1"]
        )
        XCTAssertFalse(pure.isMutation)
        XCTAssertNil(pure.refusal)

        let mutation = FedOriginEffectLog.classify(
            operationKind: "mutate",
            peerFeatures: ["mgmt-v1", "effects-v1"]
        )
        XCTAssertTrue(mutation.isMutation)

        let store = FedMemoryStateStore()
        _ = try await store.open(localPublicKey: localKey)
        let log = FedOriginEffectLog(store: store, responderStaticPublicKey: responder)
        _ = try await log.beginMutation(peerIncarnation: nil, peerLedgerEpoch: "e1")
        let allows = try await log.allowsFeatureDowngrade()
        XCTAssertFalse(allows)
    }

    func testNotSentAndAmbiguousAndNonSettlingCodes() async throws {
        let busy = FedOriginEffectLog.classifyTerminalFrame(
            kind: "error",
            body: Data(),
            bodyOmitted: false,
            errorCode: "fed_busy"
        )
        XCTAssertEqual(busy.disposition, .notSent)
        XCTAssertTrue(busy.settle)

            let fenced = FedOriginEffectLog.classifyTerminalFrame(
                kind: "error",
                body: Data(),
                bodyOmitted: false,
                errorCode: "fed_seq_fenced"
            )
            XCTAssertEqual(fenced.disposition, .ambiguous)

            // fed-wire §8.8 mutability fence (CALLO 7298c3e): zero-dispatch by
            // contract, so it proves non-execution. Ordinarily arrives on pure
            // calls (no settlement path); this pins the defensive arm — if it
            // ever reaches a mutating-declared call, the intent settles not_sent
            // rather than indeterminate.
            let mutabilityStale = FedOriginEffectLog.classifyTerminalFrame(
                kind: "error",
                body: Data(),
                bodyOmitted: false,
                errorCode: "fed_mutability_stale"
            )
            XCTAssertEqual(mutabilityStale.disposition, .notSent)
            XCTAssertTrue(mutabilityStale.settle)

        // fed_target_unavailable is not_sent only when provably before dispatch.
        let before = FedOriginEffectLog.classifyTerminalFrame(
            kind: "error",
            body: Data(),
            bodyOmitted: false,
            errorCode: "fed_target_unavailable",
            provenance: .provablyBeforeDispatch
        )
        XCTAssertEqual(before.disposition, .notSent)

        let after = FedOriginEffectLog.classifyTerminalFrame(
            kind: "error",
            body: Data(),
            bodyOmitted: false,
            errorCode: "fed_target_unavailable",
            provenance: .afterDispatchOrUnknown
        )
        XCTAssertNil(after.disposition)
        XCTAssertFalse(after.settle)

        let internalAfter = FedOriginEffectLog.classifyTerminalFrame(
            kind: "error",
            body: Data(),
            bodyOmitted: false,
            errorCode: "fed_internal",
            provenance: .afterDispatchOrUnknown
        )
        XCTAssertNil(internalAfter.disposition)

            // Session teardown and runtime teardown classify identically.
            //
            // These are two DISTINCT conditions -- fed_session_closed is this
            // peer session ending mid-call, fed_shutdown is the serving runtime
            // going away -- and both are permanent, not a migration pair. They
            // agree here because neither is an outcome: an interrupted call is
            // equally un-settled either way. They differ only in what they tell
            // a human reading a log.
            //
            // THIS PINS THE OUTCOME, NOT THE SET MEMBERSHIP, and the difference
            // is measured rather than assumed: deleting "fed_session_closed"
            // from nonSettlingCodes leaves all 308 tests green, because the
            // fed_-prefix fallback in classify already returns the same
            // disposition for any unrecognised control code. So this seam is
            // defended by the fallback, and the set entry states intent.
            //
            // Worth keeping regardless: the fallback is a general default
            // someone may reasonably narrow later; the day it stops covering
            // unknown codes, every seam relying on it breaks silently and this
            // assertion breaks loudly instead.
            for code in ["fed_shutdown", "fed_session_closed"] {
                let ended = FedOriginEffectLog.classifyTerminalFrame(
                    kind: "error",
                    body: Data(),
                    bodyOmitted: false,
                    errorCode: code
                )
                XCTAssertNil(ended.disposition, "\(code) must not record a disposition")
                XCTAssertFalse(ended.settle, "\(code) must not settle")
            }

            // Unknown fed_ control codes never become recorded.
            let unknown = FedOriginEffectLog.classifyTerminalFrame(
            kind: "error",
            body: Data(),
            bodyOmitted: false,
            errorCode: "fed_future_control_xyz"
        )
        XCTAssertNil(unknown.disposition)
        XCTAssertFalse(unknown.settle)

        // Module-originated non-fed errors are recorded.
        let module = FedOriginEffectLog.classifyTerminalFrame(
            kind: "error",
            body: Data(),
            bodyOmitted: false,
            errorCode: "module_boom",
            provenance: .moduleOriginated
        )
        XCTAssertEqual(module.disposition, .recorded)

        let omitted = FedOriginEffectLog.classifyTerminalFrame(
            kind: "response",
            body: Data(),
            bodyOmitted: true,
            errorCode: nil
        )
        XCTAssertFalse(omitted.settle)
    }

    func testPermitReleaseOnShutdownCancelsQueue() async throws {
        let clock = FedFakeClock()
        let policy = try FedAdmissionPolicySnapshot(queueCapacity: 8, defaultDeadlineMs: 1_000)
        let controller = FedAdmissionController(
            responderStaticPublicKey: responder,
            configuration: .init(policy: policy, peerMaxInFlight: 1),
            clock: clock
        )
        let held = try await controller.acquire()
        let waiter = Task { try await controller.acquire(policy: policy) }
        try await Task.sleep(nanoseconds: 5_000_000)
        await controller.shutdown(with: .disconnected)
        do {
            _ = try await waiter.value
            XCTFail("queued request should complete locally")
        } catch let error as FedFailure {
            XCTAssertEqual(error, .disconnected)
        }
        await controller.release(held)
        let remaining = await controller.queuedCount
        XCTAssertEqual(remaining, 0)
    }
}
