import Foundation
import XCTest
@testable import SubcFed

final class FedSessionEngineTests: XCTestCase {
    private let localKey = Data(repeating: 0x11, count: 32)
    private let responderKey = Data(repeating: 0x22, count: 32)
    private let peerIncarnation = "00000000-0000-4000-8000-0000000000aa"
    private let peerLedgerEpoch = "00000000-0000-4000-8000-0000000000bb"

    func testHelloFirstOrderingAndExactV1Fields() async throws {
        let transport = FedLoopbackByteTransport()
        let store = FedMemoryStateStore()
        let clock = FedFakeClock()
        let policy = try FedHelloPolicy()
        let attemptID = FedHelloCodec.mintConnectionAttemptID(entropy: Data(repeating: 0xAB, count: 16))
        XCTAssertEqual(attemptID.count, 32)
        XCTAssertTrue(attemptID.unicodeScalars.allSatisfy {
            (0x30...0x39).contains($0.value) || (0x61...0x66).contains($0.value)
        })

        let engine = FedSessionEngine(deps: .init(
            transport: transport,
            store: store,
            clock: clock,
            localPublicKey: localKey,
            responderStaticPublicKey: responderKey,
            helloPolicy: policy,
            connectionAttemptID: attemptID
        ))

        let establish = Task { try await engine.establish() }
        // The computer's hello comes first, and ours only then. A catalog
        // before the hello would be a protocol violation.
        try await feed(transport, frame: remoteHelloFrame(), negotiationComplete: false)
        try await waitUntil {
            try await !transport.sentFrames(negotiationComplete: true, features: ["mgmt-v1", "effects-v1"]).isEmpty
        }

        let localHello = try await transport.sentFrames(
            negotiationComplete: true, features: ["mgmt-v1", "effects-v1"]
        ).first { $0.knownType == .hello }!
        XCTAssertEqual(localHello.header["versions"], .array([.integer(1)]))
        // Additive features are advertised by default but used only when both
        // hellos carry them. An origin announces no serving subscription cap.
        XCTAssertEqual(
            localHello.header["features"],
            .array([.string("mgmt-v1"), .string("effects-v1"), .string("effects-v2"), .string("subscribe-v1"), .string("framed-calls-v1")])
        )
        XCTAssertNil(localHello.header["max_subscriptions"])
        XCTAssertEqual(localHello.header["max_body_bytes"], .integer(16_777_216))
        XCTAssertEqual(localHello.header["max_in_flight"], .integer(64))
        XCTAssertEqual(localHello.header["keepalive_interval_ms"], .integer(15_000))
        XCTAssertEqual(localHello.header["connection_attempt_id"], .string(attemptID))
        if case .string(let incarnation) = localHello.header["incarnation"] {
            XCTAssertNotNil(UUID(uuidString: incarnation))
        } else {
            XCTFail("missing incarnation")
        }
        if case .string(let epoch) = localHello.header["ledger_epoch"] {
            XCTAssertFalse(epoch.isEmpty)
        } else {
            XCTFail("missing ledger_epoch")
        }

        try await waitUntil {
            let sent = try await transport.sentFrames(
                negotiationComplete: true,
                features: ["mgmt-v1", "effects-v1"]
            )
            return sent.contains { $0.knownType == .catalog }
        }
        let catalog = try await transport.sentFrames(
            negotiationComplete: true,
            features: ["mgmt-v1", "effects-v1"]
        ).first { $0.knownType == .catalog }!
        XCTAssertEqual(catalog.body, FedCatalogCodec.emptyBody)

        try await feed(
            transport,
            frame: remoteCatalogFrame(modulesJSON: """
            {"modules":[{"module_id":"prefrontal-core","management":{"operations":[
              {"name":"board.state","kind":"query"},
              {"name":"board.post","kind":"mutate"}
            ]}}]}
            """),
            negotiationComplete: true
        )
        try await establish.value
        let phase = await engine.currentPhase
        XCTAssertEqual(phase, .ready)

        let remote = await engine.remoteCatalog
        XCTAssertEqual(remote?.modules.count, 1)
        XCTAssertEqual(remote?.lookup(moduleID: "prefrontal-core", operation: "board.state")?.kind, "query")
        XCTAssertEqual(remote?.lookup(moduleID: "prefrontal-core", operation: "board.post")?.kind, "mutate")
    }

    func testHelloFirstRejectsNonHello() throws {
        var gate = FedHelloGate()
        let policy = try FedHelloPolicy()
        let catalog = FedCatalogCodec.emptySnapshotFrame(generation: 1)
        XCTAssertThrowsError(try gate.acceptRemote(
            frame: catalog,
            localPolicy: policy,
            localIncarnation: peerIncarnation,
            localLedgerEpoch: peerLedgerEpoch,
            connectionAttemptID: nil,
            hasUnresolvedEffects: false
        )) { error in
            XCTAssertEqual(error as? FedFailure, .protocolViolation(byeCode: "fed_bad_frame"))
        }
    }

    func testFeatureDowngradeWithUnresolvedEffects() async throws {
        let store = FedMemoryStateStore()
        _ = try await store.open(localPublicKey: localKey)
        let log = FedOriginEffectLog(store: store, responderStaticPublicKey: responderKey)
        _ = try await log.beginMutation(peerIncarnation: peerIncarnation, peerLedgerEpoch: peerLedgerEpoch)

        let policy = try FedHelloPolicy()
        let remote = FedHelloCodec.buildLocalHello(
            policy: try FedHelloPolicy(features: ["mgmt-v1"]),
            incarnation: peerIncarnation,
            ledgerEpoch: peerLedgerEpoch,
            connectionAttemptID: nil
        )
        XCTAssertThrowsError(try FedHelloCodec.negotiate(
            localPolicy: policy,
            localIncarnation: "00000000-0000-4000-8000-000000000001",
            localLedgerEpoch: "00000000-0000-4000-8000-000000000002",
            connectionAttemptID: nil,
            remote: remote,
            requireEffectsIfUnresolved: true,
            hasUnresolvedEffects: true
        )) { error in
            XCTAssertEqual(error as? FedFailure, .protocolViolation(byeCode: "fed_feature_downgrade"))
        }
    }

    /// Without a common version, the versions in the computer's hello tell which
    /// side has to be updated. A computer that refuses our hello says only that.
    func testNoCommonVersionSaysWhichSideIsOlder() throws {
        func hello(_ versions: [UInt64]) throws -> FedFrame {
            var fields = FedHelloCodec.buildLocalHello(
                policy: try FedHelloPolicy(), incarnation: peerIncarnation, ledgerEpoch: peerLedgerEpoch, connectionAttemptID: nil
            ).header.dictionary
            fields["versions"] = .array(versions.map { .integer($0) })
            return FedFrame(type: "hello", fields: fields)
        }
        let refusal = FedFrame(type: "bye", fields: ["code": .string("fed_version_unsupported")])
        for (frame, older) in [(try hello([2, 3]), FedOlderSide.us), (try hello([0]), .them), (refusal, .unknown)] {
            var gate = FedHelloGate()
            XCTAssertThrowsError(try gate.acceptRemote(
                frame: frame, localPolicy: try FedHelloPolicy(), localIncarnation: peerIncarnation,
                localLedgerEpoch: peerLedgerEpoch, connectionAttemptID: nil, hasUnresolvedEffects: false
            )) { error in
                let failure = error as? FedFailure
                XCTAssertEqual(failure, .noCommonVersion(older: older))
                XCTAssertEqual(failure?.isTerminalProfileFailure, true, "another path or attempt can't help")
                XCTAssertEqual(try? JSONDecoder().decode(FedFailure.self, from: JSONEncoder().encode(failure)), failure)
            }
        }
        // Another refusal in place of a hello keeps its reason.
        var gate = FedHelloGate()
        XCTAssertThrowsError(try gate.acceptRemote(
            frame: FedFrame(type: "bye", fields: ["code": .string("fed_tombstoned")]), localPolicy: try FedHelloPolicy(),
            localIncarnation: peerIncarnation, localLedgerEpoch: peerLedgerEpoch, connectionAttemptID: nil, hasUnresolvedEffects: false
        )) { XCTAssertEqual($0 as? FedFailure, .protocolViolation(byeCode: "fed_tombstoned")) }
    }

    func testRemoteCatalogFilteringDropsInvalidAndDuplicateRules() throws {
        let good = try FedCatalogCodec.parseRemote(
            frame: remoteCatalogFrame(modulesJSON: """
            {"modules":[
              {"module_id":"prefrontal-core","management":{"operations":[
                {"name":"board.state","kind":"query"},
                {"name":"ask.get","kind":"query"},
                {"name":"bad","kind":"unknown"},
                {"name":"","kind":"query"}
              ]}}
            ]}
            """),
            peerIncarnation: peerIncarnation,
            peerFeatures: ["mgmt-v1", "effects-v1"]
        )
        XCTAssertEqual(good.modules.first?.operations.map(\.name), ["board.state", "ask.get"])

        let ambiguous = try FedCatalogCodec.parseRemote(
            frame: remoteCatalogFrame(modulesJSON: """
            {"modules":[
              {"module_id":"dup","management":{"operations":[{"name":"a","kind":"query"}]}},
              {"module_id":"dup","management":{"operations":[{"name":"b","kind":"query"}]}}
            ]}
            """),
            peerIncarnation: peerIncarnation,
            peerFeatures: ["mgmt-v1"]
        )
        XCTAssertTrue(ambiguous.modules.isEmpty)
    }

    func testKeepaliveCadenceWatermarkGatingAndStaleness() throws {
        var keepalive = FedKeepaliveController(
            localIntervalMs: 15_000,
            peerIntervalMs: 15_000,
            effectsEnabled: true,
            nowNanoseconds: 0
        )
        XCTAssertFalse(keepalive.needsKeepalive(at: 14_999_000_000))
        XCTAssertTrue(keepalive.needsKeepalive(at: 15_000_000_000))

        let without = keepalive.makeKeepalive(confirmedWatermark: nil)
        XCTAssertNil(without.header["confirmed_watermark"])

        let watermark = FedConfirmedWatermark(
            incarnation: peerIncarnation,
            seq: 7
        )
        let with = keepalive.makeKeepalive(confirmedWatermark: watermark)
        XCTAssertEqual(
            with.header["confirmed_watermark"],
            .object(watermark.asJSONObject)
        )

        // Effects disabled: watermark must not be asserted.
        let noEffects = FedKeepaliveController(
            localIntervalMs: 15_000,
            peerIntervalMs: 15_000,
            effectsEnabled: false,
            nowNanoseconds: 0
        )
        let gated = noEffects.makeKeepalive(confirmedWatermark: watermark)
        XCTAssertNil(gated.header["confirmed_watermark"])

        keepalive.noteOutboundFrame(at: 15_000_000_000)
        XCTAssertFalse(keepalive.needsKeepalive(at: 15_000_000_000))
        XCTAssertTrue(keepalive.needsKeepalive(at: 30_000_000_000))

        // Staleness = 3 × peer interval.
        XCTAssertFalse(keepalive.isStale(at: 44_999_000_000))
        XCTAssertTrue(keepalive.isStale(at: 45_000_000_000))

        keepalive.cancel()
        XCTAssertFalse(keepalive.needsKeepalive(at: 100_000_000_000))
        XCTAssertFalse(keepalive.isStale(at: 100_000_000_000))
    }

    func testEffectsOnlyRekeyDrain() throws {
        var drain = FedRekeyDrainPolicy(
            drainStartedAt: 0,
            admittedEffectSequences: [10, 11]
        )
        XCTAssertTrue(drain.permitsOutbound(frameType: .keepalive, effectSeq: nil))
        XCTAssertTrue(drain.permitsOutbound(frameType: .call, effectSeq: 10))
        XCTAssertFalse(drain.permitsOutbound(frameType: .call, effectSeq: 99))
        XCTAssertFalse(drain.permitsOutbound(frameType: .catalog, effectSeq: nil))
        XCTAssertFalse(drain.permitsOutbound(frameType: .hello, effectSeq: nil))
        XCTAssertFalse(drain.permitsOutbound(frameType: .call, effectSeq: nil))

        // Pure queries do not continue on the draining session.
        XCTAssertEqual(FedRekeyDrainPolicy.terminatePureQueryOnDrain(), .disconnected)

        drain.noteEffectSettled(10)
        drain.noteEffectSettled(11)
        XCTAssertTrue(drain.shouldClose(at: 1))

        let timed = FedRekeyDrainPolicy(drainStartedAt: 0, admittedEffectSequences: [1])
        XCTAssertTrue(timed.isExpired(at: FedRekeyDrainPolicy.maximumDrainNanoseconds))
        XCTAssertTrue(timed.shouldClose(at: FedRekeyDrainPolicy.maximumDrainNanoseconds))

        XCTAssertTrue(FedRekeyDrainPolicy.shouldTriggerRekey(
            sessionAgeNanoseconds: FedRekeyDrainPolicy.rekeyAgeNanoseconds,
            nextSendNonce: 0,
            receivedRekeyNeeded: false
        ))
        XCTAssertTrue(FedRekeyDrainPolicy.shouldTriggerRekey(
            sessionAgeNanoseconds: 0,
            nextSendNonce: FedRekeyDrainPolicy.rekeyMessageCount,
            receivedRekeyNeeded: false
        ))
        XCTAssertTrue(FedRekeyDrainPolicy.shouldTriggerRekey(
            sessionAgeNanoseconds: 0,
            nextSendNonce: 0,
            receivedRekeyNeeded: true
        ))

        var roles = FedSessionRoleTable()
        roles.setPrimary("old")
        roles.promoteReplacement("new", oldAdmittedEffects: [5], now: 0)
        XCTAssertEqual(roles.role(for: "new"), .primary)
        XCTAssertEqual(roles.role(for: "old"), .draining)
        XCTAssertFalse(roles.mayAdmitNewCall(on: "old"))
        XCTAssertTrue(roles.mayAdmitNewCall(on: "new"))
    }

    func testCandidateFallbackAndReconnectSuppression() {
        var planner = FedDialCyclePlanner()
        let lanFacts = FedSuppressionFactDigest(
            candidateClass: .lanDirect,
            endpointDigest: FedSuppressionFactDigest.digest(string: "10.0.0.5:7700"),
            materialDigest: FedSuppressionFactDigest.digest(string: "lan-material"),
            networkSnapshotDigest: FedSuppressionFactDigest.digest(string: "net-1")
        )
        let relayFacts = FedSuppressionFactDigest(
            candidateClass: .relay,
            endpointDigest: FedSuppressionFactDigest.digest(string: "wss://relay"),
            materialDigest: FedSuppressionFactDigest.digest(string: "relay-material")
        )

        // First cycle: both eligible.
        let first = planner.planEligible(
            profileOrder: ["lan", "relay"],
            classForID: { $0 == "lan" ? .lanDirect : .relay },
            factsForID: { $0 == "lan" ? lanFacts : relayFacts },
            networkSnapshotDigest: lanFacts.networkSnapshotDigest
        )
        guard case .success(let eligible) = first else {
            return XCTFail("expected eligible candidates")
        }
        XCTAssertEqual(eligible, ["lan", "relay"])

        // Terminal LAN failure suppresses only LAN.
        planner.noteFailure(
            candidateID: "lan",
            candidateClass: .lanDirect,
            failure: CandidateFailure(
                candidateID: "lan",
                stage: .noiseHandshake,
                reason: .responderKeyMismatch
            ),
            facts: lanFacts
        )
        let second = planner.planEligible(
            profileOrder: ["lan", "relay"],
            classForID: { $0 == "lan" ? .lanDirect : .relay },
            factsForID: { $0 == "lan" ? lanFacts : relayFacts },
            networkSnapshotDigest: lanFacts.networkSnapshotDigest
        )
        guard case .success(let afterSuppress) = second else {
            return XCTFail("relay should remain eligible")
        }
        XCTAssertEqual(afterSuppress, ["relay"])

        // Unrelated policy update retains suppression (same facts).
        let third = planner.planEligible(
            profileOrder: ["lan", "relay"],
            classForID: { $0 == "lan" ? .lanDirect : .relay },
            factsForID: { $0 == "lan" ? lanFacts : relayFacts },
            networkSnapshotDigest: lanFacts.networkSnapshotDigest
        )
        guard case .success(let retained) = third else {
            return XCTFail("suppression should retain")
        }
        XCTAssertEqual(retained, ["relay"])

        // Network snapshot change re-enables LAN only.
        let newNet = FedSuppressionFactDigest.digest(string: "net-2")
        let fourth = planner.planEligible(
            profileOrder: ["lan", "relay"],
            classForID: { $0 == "lan" ? .lanDirect : .relay },
            factsForID: {
                if $0 == "lan" {
                    return FedSuppressionFactDigest(
                        candidateClass: .lanDirect,
                        endpointDigest: lanFacts.endpointDigest,
                        materialDigest: lanFacts.materialDigest,
                        networkSnapshotDigest: newNet
                    )
                }
                return relayFacts
            },
            networkSnapshotDigest: newNet
        )
        guard case .success(let reenabled) = fourth else {
            return XCTFail("LAN should re-enable")
        }
        XCTAssertEqual(reenabled, ["lan", "relay"])

        // No eligible candidates → typed failure with retained history.
        var emptyPlanner = FedDialCyclePlanner()
        emptyPlanner.noteFailure(
            candidateID: "only",
            candidateClass: .relay,
            failure: CandidateFailure(
                candidateID: "only",
                stage: .relayAuthentication,
                reason: .relayAuthenticationFailed(code: "bad_token")
            ),
            facts: relayFacts
        )
        let none = emptyPlanner.planEligible(
            profileOrder: ["only"],
            classForID: { _ in .relay },
            factsForID: { _ in relayFacts },
            networkSnapshotDigest: nil
        )
        guard case .failure(let failure) = none else {
            return XCTFail("expected noEligibleCandidates")
        }
        if case .noEligibleCandidates(let retainedFailures) = failure {
            XCTAssertEqual(retainedFailures.count, 1)
        } else {
            XCTFail("wrong failure \(failure)")
        }

        // Backoff bounds: 1, 2, 4 ... capped at 60s with ±20% jitter.
        var backoff = FedReconnectBackoff()
        let d0 = backoff.nextDelayNanoseconds(jitterUnit: 0.5)
        XCTAssertTrue(FedReconnectBackoff.isJitterWithinBounds(delay: d0, nominal: 1_000_000_000))
        let d1 = backoff.nextDelayNanoseconds(jitterUnit: 0.5)
        XCTAssertTrue(FedReconnectBackoff.isJitterWithinBounds(delay: d1, nominal: 2_000_000_000))
    }

    func testDisconnectCancelsAllSessionActivity() async throws {
        let transport = FedLoopbackByteTransport()
        let store = FedMemoryStateStore()
        let clock = FedFakeClock()
        let engine = FedSessionEngine(deps: .init(
            transport: transport,
            store: store,
            clock: clock,
            localPublicKey: localKey,
            responderStaticPublicKey: responderKey,
            helloPolicy: try FedHelloPolicy(),
            connectionAttemptID: String(repeating: "a", count: 32)
        ))

        let establish = Task { try await engine.establish() }
        try await feed(transport, frame: remoteHelloFrame(), negotiationComplete: false)
        try await waitUntil {
            let sent = try await transport.sentFrames(
                negotiationComplete: true,
                features: ["mgmt-v1", "effects-v1"]
            )
            return sent.contains { $0.knownType == .catalog }
        }
        try await feed(
            transport,
            frame: remoteCatalogFrame(modulesJSON: #"{"modules":[]}"#),
            negotiationComplete: true
        )
        try await establish.value

        await engine.disconnect(reason: .cancelled)
        let cancelled = await engine.isCancelled
        let closedPhase = await engine.currentPhase
        XCTAssertTrue(cancelled)
        XCTAssertEqual(closedPhase, .closed)

        // Further timer polls and admits fail closed.
        let frame = try await engine.pollTimers()
        XCTAssertNil(frame)
        do {
            _ = try await engine.admitManagementCall(
                moduleID: "prefrontal-core",
                method: "board.state",
                params: FedJSONObject(),
                policy: try FedAdmissionPolicySnapshot()
            )
            XCTFail("admit after disconnect")
        } catch let error as FedFailure {
            XCTAssertTrue([FedFailure.cancelled, .disconnected, .suspended].contains(error))
        }
    }

    func testDrainTerminatesPureQueriesAndKeepsEffects() async throws {
        let transport = FedLoopbackByteTransport()
        let store = FedMemoryStateStore()
        let clock = FedFakeClock()
        let engine = FedSessionEngine(deps: .init(
            transport: transport,
            store: store,
            clock: clock,
            localPublicKey: localKey,
            responderStaticPublicKey: responderKey,
            helloPolicy: try FedHelloPolicy(),
            connectionAttemptID: String(repeating: "b", count: 32)
        ))
        let establish = Task { try await engine.establish() }
        try await completeEstablish(transport: transport, task: establish)

        await engine.beginDrain(at: 0)
        let role = await engine.sessionRole
        let drainPhase = await engine.currentPhase
        XCTAssertEqual(role, .draining)
        XCTAssertEqual(drainPhase, .draining)

        do {
            _ = try await engine.admitManagementCall(
                moduleID: "x",
                method: "y",
                params: FedJSONObject(),
                policy: try FedAdmissionPolicySnapshot()
            )
            XCTFail("no new calls on draining session")
        } catch let error as FedFailure {
            XCTAssertEqual(error, .disconnected)
        }
    }

    func testMutationSendLogOnReadySession() async throws {
        let transport = FedLoopbackByteTransport()
        let store = FedMemoryStateStore()
        let clock = FedFakeClock()
        let engine = FedSessionEngine(deps: .init(
            transport: transport,
            store: store,
            clock: clock,
            localPublicKey: localKey,
            responderStaticPublicKey: responderKey,
            helloPolicy: try FedHelloPolicy(),
            connectionAttemptID: String(repeating: "c", count: 32)
        ))
        let establish = Task { try await engine.establish() }
        try await completeEstablish(
            transport: transport,
            task: establish,
            modulesJSON: """
            {"modules":[{"module_id":"prefrontal-core","management":{"operations":[
              {"name":"board.post","kind":"mutate"},
              {"name":"board.state","kind":"query"}
            ]}}]}
            """
        )

        let policy = try FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000)
        let admitted = try await engine.admitManagementCall(
            moduleID: "prefrontal-core",
            method: "board.post",
            params: FedJSONObject(["text": .string("hi")]),
            policy: policy
        )
        XCTAssertTrue(admitted.isMutation)
        XCTAssertEqual(admitted.permit.deadlineMs, 60_000)

        let unsettled = try await store.unsettledEffects(forResponderPublicKey: responderKey)
        XCTAssertEqual(unsettled.count, 1)
        XCTAssertEqual(unsettled[0].phase, .sent)

        // Mutation against peer without effects is refused locally.
        let queryOnly = FedOriginEffectLog.classify(
            operationKind: "mutate",
            peerFeatures: ["mgmt-v1"]
        )
        XCTAssertEqual(queryOnly.refusal, .fedEffectsUnsupported)

        await engine.releasePermit(admitted.permit)
    }

    // MARK: - Helpers

    private func remoteHelloFrame(features: [String] = ["mgmt-v1", "effects-v1"], maxInFlight: UInt64 = 64) throws -> FedFrame {
        FedHelloCodec.buildLocalHello(
            policy: try FedHelloPolicy(maxInFlight: maxInFlight, features: features),
            incarnation: peerIncarnation,
            ledgerEpoch: peerLedgerEpoch,
            connectionAttemptID: String(repeating: "d", count: 32)
        )
    }

    private func remoteCatalogFrame(modulesJSON: String) -> FedFrame {
        FedFrame(
            type: FedFrameType.catalog.rawValue,
            fields: ["generation": .integer(1)],
            body: Data(modulesJSON.utf8)
        )
    }

    private func feed(
        _ transport: FedLoopbackByteTransport,
        frame: FedFrame,
        negotiationComplete: Bool
    ) async throws {
        let bytes = try FedFrameCodec.encode(
            frame,
            negotiationComplete: negotiationComplete,
            negotiatedFeatures: negotiationComplete ? ["mgmt-v1", "effects-v1"] : []
        )
        await transport.enqueueInbound(bytes)
    }

    private func completeEstablish(
        transport: FedLoopbackByteTransport,
        task: Task<Void, Error>,
        modulesJSON: String = #"{"modules":[]}"#,
        features: [String] = ["mgmt-v1", "effects-v1"],
        maxInFlight: UInt64 = 64
    ) async throws {
        // A computer sends its hello before it has read anything.
        try await feed(transport, frame: remoteHelloFrame(features: features, maxInFlight: maxInFlight), negotiationComplete: false)
        try await waitUntil {
            let sent = try await transport.sentFrames(
                negotiationComplete: true,
                features: Set(features)
            )
            return sent.contains { $0.knownType == .catalog }
        }
        try await feed(
            transport,
            frame: remoteCatalogFrame(modulesJSON: modulesJSON),
            negotiationComplete: true
        )
        try await task.value
    }

    private func waitUntil(
        timeoutNanoseconds: UInt64 = 2_000_000_000,
        _ predicate: @escaping () async throws -> Bool
    ) async throws {
        let start = DispatchTime.now().uptimeNanoseconds
        while true {
            if try await predicate() { return }
            if DispatchTime.now().uptimeNanoseconds &- start > timeoutNanoseconds {
                XCTFail("timeout waiting for condition")
                return
            }
            try await Task.sleep(nanoseconds: 2_000_000)
        }
    }
}

extension FedSessionEngineTests {
    /// The computer takes one call at a time, and its question about pairing two computers comes to this device.
    func testTheAnswerToAnIntroductionReachesAComputerThatTakesOneCallAtATime() async throws {
        let transport = FedLoopbackByteTransport()
        let store = FedMemoryStateStore()
        let engine = FedSessionEngine(deps: .init(
            transport: transport, store: store, clock: FedFakeClock(), localPublicKey: localKey,
            responderStaticPublicKey: responderKey, helloPolicy: try FedHelloPolicy(),
            connectionAttemptID: String(repeating: "c", count: 32)))
        let establish = Task { try await engine.establish() }
        try await completeEstablish(transport: transport, task: establish, modulesJSON: """
            {"modules":[{"module_id":"callosum","management":{"operations":[
              {"name":"callosum.phone_introduce","kind":"mutate"},
              {"name":"callosum.presence_answer","kind":"query"},
              {"name":"callosum.paired_devices","kind":"query"}
            ]}}]}
            """, maxInFlight: 1)
        addTeardownBlock { await engine.disconnect() }
        let policy = try FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000)
        func call(_ method: String) -> Task<FedPreparedManagementCall, Error> {
            Task {
                let call = try await engine.prepareManagementCall(moduleID: "callosum", method: method, params: [:], policy: policy)
                try await engine.dispatchPreparedCall(call)
                return call
            }
        }
        func sent() async throws -> [String] {
            try await transport.sentFrames(negotiationComplete: true, features: ["mgmt-v1", "effects-v1"])
                .filter { $0.knownType == .call }
                .compactMap { try FedJSONObject(jsonData: $0.body)["method"] }
                .compactMap { if case let .string(name) = $0 { name } else { nil } }
        }

        let introduction = try await call("callosum.phone_introduce").value
        let read = call("callosum.paired_devices")
        let answer = call("callosum.presence_answer")
        try await waitUntil { try await sent().count == 2 }
        let first = try await sent()
        XCTAssertEqual(first, ["callosum.phone_introduce", "callosum.presence_answer"], "the read waits for its turn")
        // Without its extra place the answer would wait here for good.
        guard first.count == 2 else { return }
        await engine.releasePermit(try await answer.value.permit)
        let beforeTheEnd = try await sent().count
        XCTAssertEqual(beforeTheEnd, 2, "the end of the answer frees no ordinary place")
        await engine.releasePermit(introduction.permit)
        _ = try await read.value
        let all = try await sent()
        XCTAssertEqual(all.last, "callosum.paired_devices")
    }

    func testCatalogStampMatchPreservesExactWireBytes() async throws {
        let features = ["mgmt-v1", "effects-v1", FedFramedBodyCodec.feature]
        let baseline = FedMemoryStateStore()
        _ = try await baseline.open(localPublicKey: localKey)
        let directory = try FedStoreUnderTest.temporaryDirectory(removedAfter: self)
        try FedSQLiteTestSeed.write(try await baseline.snapshot(), in: directory)
        let checked = FedSQLiteStateStore(directoryURL: directory)
        let declaration = ",\"payload\":{\"max_bytes\":32}"
        let (baselineEngine, baselineTransport) = try await framedSession(
            features: features, declaration: declaration, kind: "query", store: baseline)
        let (checkedEngine, checkedTransport) = try await framedSession(
            features: features, declaration: declaration, kind: "query", store: checked)
        addTeardownBlock {
            await baselineEngine.disconnect()
            await checkedEngine.disconnect()
            try await checked.close()
        }
        let proof = try await checkedEngine.appliedCatalog()
        XCTAssertEqual(try proof.lookupOperation(moduleID: "upload", method: "chunk").payload?.maxBytes, 32)
        let reread = try await checkedEngine.appliedCatalog()
        XCTAssertEqual(reread.stamp, proof.stamp, "lookups do not advance the stamp")
        let policy = try FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000)
        for payload: Data? in [nil, Data([0, 255, 42])] {
            let unchecked = try await baselineEngine.prepareManagementCall(
                moduleID: "upload", method: "chunk", params: ["offset": .integer(17)], policy: policy, payload: payload)
            let stamped = try await checkedEngine.prepareManagementCall(
                moduleID: "upload", method: "chunk", params: ["offset": .integer(17)], policy: policy,
                payload: payload, retainingOutcome: false, preSendCheck: nil, requiringMutation: false,
                requireCatalog: proof.stamp)
            await baselineTransport.clearSent()
            await checkedTransport.clearSent()
            try await baselineEngine.dispatchPreparedCall(unchecked)
            try await checkedEngine.dispatchPreparedCall(stamped)
            let baselineBytes = await baselineTransport.sent
            let checkedBytes = await checkedTransport.sent
            XCTAssertEqual(baselineBytes.count, 1)
            XCTAssertEqual(checkedBytes, baselineBytes)
            await baselineEngine.releasePermit(unchecked.permit)
            await checkedEngine.releasePermit(stamped.permit)
        }
    }

    func testPreSendAcceptingCheckPreservesExactWireBytesWithAndWithoutPayload() async throws {
        let features = ["mgmt-v1", "effects-v1", FedFramedBodyCodec.feature]
        let baselineStore = FedMemoryStateStore()
        _ = try await baselineStore.open(localPublicKey: localKey)
        let directory = try FedStoreUnderTest.temporaryDirectory(removedAfter: self)
        // Share only initial identity/counters; each engine prepares its own frame.
        try FedSQLiteTestSeed.write(try await baselineStore.snapshot(), in: directory)
        let checkedStore = FedSQLiteStateStore(directoryURL: directory)
        let (baselineEngine, baselineTransport) = try await framedSession(features: features,
            declaration: ",\"payload\":{\"max_bytes\":32}", kind: "query", store: baselineStore)
        let (checkedEngine, checkedTransport) = try await framedSession(features: features,
            declaration: ",\"payload\":{\"max_bytes\":32}", kind: "query", store: checkedStore)
        for payload: Data? in [nil, Data(), Data([0, 255, 42])] {
            let probe = FedPreSendProbe()
            let unchecked = try await baselineEngine.prepareManagementCall(
                moduleID: "upload", method: "chunk", params: ["offset": .integer(17)],
                policy: FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000), payload: payload)
            let checked = try await checkedEngine.prepareManagementCall(
                moduleID: "upload", method: "chunk", params: ["offset": .integer(17)],
                policy: FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000), payload: payload,
                preSendCheck: { probe.check() })
            XCTAssertTrue(probe.events.isEmpty, "admission must not run the check")
            await baselineTransport.clearSent()
            await checkedTransport.clearSent()
            try await baselineEngine.dispatchPreparedCall(unchecked)
            let withoutCheck = await baselineTransport.sent
            try await checkedEngine.dispatchPreparedCall(checked)
            let withCheck = await checkedTransport.sent
            XCTAssertEqual(withoutCheck.count, 1)
            XCTAssertEqual(withCheck.count, 1)
            XCTAssertEqual(withCheck, withoutCheck, "compare actual transport bytes, with identical correlation fields")
            XCTAssertEqual(probe.events, ["check"])
            await baselineEngine.releasePermit(unchecked.permit)
            await checkedEngine.releasePermit(checked.permit)
        }
        await baselineEngine.disconnect()
        await checkedEngine.disconnect()
        try await checkedStore.close()
    }

    func testPreSendVetoAfterPossiblyDeliveredWriteOnReplacementSessionSettlesUncertain() async throws {
        try await assertLaterWriteRefusal(setCatalogRequirement: false)
    }

    func testCatalogStampMismatchAfterPossiblyDeliveredWriteSettlesAmbiguous() async throws {
        try await assertLaterWriteRefusal(setCatalogRequirement: true)
    }

    private func assertLaterWriteRefusal(setCatalogRequirement: Bool) async throws {
        let features = ["mgmt-v1", "effects-v1"]
        let (engine, transport, store) = try await framedSession(features: features, declaration: "")
        let probe = FedPreSendProbe()
        let stamp = setCatalogRequirement ? try await engine.appliedCatalog().stamp : nil
        let prepared = try await engine.prepareManagementCall(
            moduleID: "upload", method: "chunk", params: [:],
            policy: FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000), payload: nil, retainingOutcome: true,
            preSendCheck: { probe.check() }, requiringMutation: false, requireCatalog: stamp)
        await transport.setFailAfterSend(true)
        do {
            try await engine.dispatchPreparedCall(prepared)
            XCTFail("the transport must fail after recording the write")
        } catch {
            // The write reached the transport before it failed, so the call
            // may have arrived: that is an undecided mutation, not a plain
            // network failure.
            XCTAssertEqual(error as? FedFailure, .indeterminateMutation)
        }
        let intent = try await store.unsettledEffects(forResponderPublicKey: responderKey)
        XCTAssertEqual(intent.first?.phase, .intent, "a throwing write never reached markSent")
        XCTAssertEqual(probe.events, ["check"])

        let replacementTransport = FedLoopbackByteTransport()
        let replacement = FedSessionEngine(deps: .init(
            transport: replacementTransport, store: store, clock: FedFakeClock(),
            localPublicKey: localKey, responderStaticPublicKey: responderKey,
            helloPolicy: try FedHelloPolicy(), connectionAttemptID: String(repeating: "d", count: 32),
            sharedAdmission: await engine.admissionController, sharedEffectLog: await engine.originEffectLog
        ))
        let establish = Task { try await replacement.establish() }
        try await completeEstablish(transport: replacementTransport, task: establish,
            modulesJSON: #"{"modules":[{"module_id":"upload","management":{"operations":[{"name":"chunk","kind":"mutate"}]}}]}"#)
        if !setCatalogRequirement { probe.setAllowed(false) }
        do {
            try await replacement.dispatchPreparedCall(prepared)
            XCTFail("a resend veto must not report success")
        } catch {
            XCTAssertEqual(error as? FedFailure, .indeterminateMutation)
        }
        XCTAssertEqual(probe.events, setCatalogRequirement ? ["check"] : ["check", "check"],
                       "the app's check must not run when the catalog stamp is stale")
        let firstCalls = try await transport.sentFrames().filter { $0.knownType == .call }
        let secondCalls = try await replacementTransport.sentFrames().filter { $0.knownType == .call }
        XCTAssertEqual(firstCalls.count, 1)
        XCTAssertTrue(secondCalls.isEmpty)
        let outcome = try await store.retainedOutcome(of: prepared.effect)
        XCTAssertEqual(outcome?.disposition, .ambiguous)
        let permits = await replacement.admissionController?.inFlightCount
        XCTAssertEqual(permits, 0)
        await replacement.disconnect()
        await engine.disconnect()
    }

    private func framedSession(features: [String], declaration: String, kind: String = "mutate") async throws -> (FedSessionEngine, FedLoopbackByteTransport, FedMemoryStateStore) {
        let store = FedMemoryStateStore()
        let (engine, transport) = try await framedSession(features: features, declaration: declaration, kind: kind, store: store)
        return (engine, transport, store)
    }

    private func framedSession(features: [String], declaration: String, kind: String, store: any FedStateStore) async throws -> (FedSessionEngine, FedLoopbackByteTransport) {
        let transport = FedLoopbackByteTransport()
        let engine = FedSessionEngine(deps: .init(
            transport: transport, store: store, clock: FedFakeClock(),
            localPublicKey: localKey, responderStaticPublicKey: responderKey,
            helloPolicy: try FedHelloPolicy(), connectionAttemptID: String(repeating: "c", count: 32)
        ))
        let establish = Task { try await engine.establish() }
        try await completeEstablish(transport: transport, task: establish,
            modulesJSON: "{\"modules\":[{\"module_id\":\"upload\",\"management\":{\"operations\":[{\"name\":\"chunk\",\"kind\":\"\(kind)\"\(declaration)}]}}]}",
            features: features)
        return (engine, transport)
    }

    private func assertFramedRefusal(features: [String], declaration: String, payload: Data, expected: FedFramedCallError) async throws {
        let (engine, transport, store) = try await framedSession(features: features, declaration: declaration)
        do {
            let prepared = try await engine.prepareManagementCall(moduleID: "upload", method: "chunk", params: [:],
                policy: FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000), payload: payload)
            try await engine.dispatchPreparedCall(prepared)
            XCTFail("framed call should be refused")
        } catch {
            XCTAssertEqual(error as? FedFramedCallError, expected)
        }
        let count = await engine.admissionController?.inFlightCount
        XCTAssertEqual(count, 0, "refusal must precede admission")
        let rows = try await store.unsettledEffects(forResponderPublicKey: responderKey)
        XCTAssertTrue(rows.isEmpty, "refusal must precede durable intent")
        let frames = try await transport.sentFrames(negotiationComplete: true, features: Set(features))
        XCTAssertFalse(frames.contains { $0.knownType == .call }, "refusal must precede writes")
    }

    func testFramedCallWithoutNegotiationRefusesBeforeAdmission() async throws {
        try await assertFramedRefusal(features: ["mgmt-v1", "effects-v1"],
            declaration: ",\"payload\":{\"max_bytes\":1048576}", payload: Data([0, 255]), expected: .featureNotNegotiated)
    }

    func testFramedCallWithoutDeclarationRefusesBeforeAdmission() async throws {
        try await assertFramedRefusal(features: ["mgmt-v1", "effects-v1", FedFramedBodyCodec.feature],
            declaration: "", payload: Data(), expected: .payloadNotAccepted)
    }

    func testFramedCallOverDeclaredLimitRefusesBeforeAdmission() async throws {
        try await assertFramedRefusal(features: ["mgmt-v1", "effects-v1", FedFramedBodyCodec.feature],
            declaration: ",\"payload\":{\"max_bytes\":1}", payload: Data([0, 255]), expected: .payloadTooLarge(maxBytes: 1))
    }

    func testFramedCallSendsExactPayloadAndUnframedCallRemainsLegal() async throws {
        let features = ["mgmt-v1", "effects-v1", FedFramedBodyCodec.feature]
        let (engine, transport, _) = try await framedSession(features: features,
            declaration: ",\"payload\":{\"max_bytes\":1048576}", kind: "query")
        let payload = Data((0..<1_048_576).map { UInt8(truncatingIfNeeded: $0) })
        let params: FedJSONObject = ["offset": .integer(17)]
        for bytes: Data? in [payload, Data(), nil] {
            let prepared = try await engine.prepareManagementCall(moduleID: "upload", method: "chunk", params: params,
                policy: FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000), payload: bytes)
            try await engine.dispatchPreparedCall(prepared)
            await engine.releasePermit(prepared.permit)
        }
        let frames = try await transport.sentFrames(negotiationComplete: true, features: Set(features))
        let calls = frames.filter { $0.knownType == .call }
        XCTAssertEqual(calls.count, 3)
        let head: FedJSONObject = ["method": .string("chunk"), "params": .object(params)]
        for (call, bytes) in zip(calls.prefix(2), [payload, Data()]) {
            XCTAssertEqual(call.header["framed"], .boolean(true))
            XCTAssertNil(call.header["binary"])
            let decoded = try FedFramedBodyCodec.decode(call.body)
            XCTAssertEqual(decoded.head, head)
            XCTAssertEqual(decoded.payload, bytes)
        }
        XCTAssertNil(calls[2].header["framed"])
        XCTAssertEqual(try FedJSONObject(jsonData: calls[2].body), head)
        let hello = try XCTUnwrap(frames.first { $0.knownType == .hello })
        if case .array(let advertised) = hello.header["features"] {
            XCTAssertTrue(advertised.contains(.string(FedFramedBodyCodec.feature)))
        } else { XCTFail("hello features absent") }
    }
}
