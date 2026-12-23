import Foundation
import XCTest
@testable import SubcFed

final class PairingBatchSessionTests: XCTestCase {
    func testNoPinProviderCannotOpenWatch() async throws {
        let h = try await BatchTestHarness.make(rdv: RemotePairingFixture(), pins: nil)
        do {
            _ = try await h.client.pairingOffers(rendezvous: h.rdv.rendezvous)
            XCTFail("batch cannot classify pins without the app's pin provider")
        } catch { XCTAssertEqual(error as? FedRemotePairingError, .unavailable) }
        let count = await h.c.count("subscribe")
        XCTAssertEqual(count, 0)
        await h.shutdown()
    }

    func testRegistryIdentityAndClaimedNameCannotChangeDeclinePartition() async throws {
        let h = try await BatchTestHarness.make(rdv: RemotePairingFixture())
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        let key = h.rdv.targetKey.publicKey
        let before = Date()
        try await h.notice(BatchPreview.adapted("registry-01-offered") { index, target in
            if index == 0 { target["target_key"] = .string(key.lowercaseHex) }
            else { target["fingerprint"] = .string(String(repeating: "0", count: 32)) }
        }, id: id)
        let initial = await updates.next()
        let offer = try XCTUnwrap(initial)
        XCTAssertEqual(offer.state, .offered)
        XCTAssertEqual(offer.targets[0].name, "Selected Computer")
        XCTAssertNil(offer.targets[0].offeredName)
        let absent = offer.targets[1]
        XCTAssertEqual(absent.state, .keyDisagrees)
        XCTAssertNil(absent.name)
        XCTAssertEqual(absent.shortFingerprint, "85e7eac2")
        XCTAssertEqual(absent.offeredName, "Example desktop")
        XCTAssertTrue(offer.securityAlert)
        XCTAssertGreaterThanOrEqual(offer.offerEndsBy, before.addingTimeInterval(120))
        XCTAssertLessThanOrEqual(offer.offerEndsBy, Date().addingTimeInterval(120))

        let decline = Task { try await h.client.declinePairingOffer(offer.id) }
        defer { decline.cancel() }
        let (request, partition) = try await h.call(BatchTestHarness.acceptOp)
        XCTAssertEqual(partition, ["batch_id": .string(offer.id), "targets": .array([]), "excluded": .array([
            .object(["target_key": .string(key.lowercaseHex), "reason": .string("declined")]),
            .object(["target_key": .string(absent.key.lowercaseHex), "reason": .string("key_disagrees")]),
        ])])
        try await h.reply(request)
        try await decline.value
        try await h.notice(BatchPreview.adapted("declined-02-not-now") { index, target in
            if index == 0 { target["target_key"] = .string(key.lowercaseHex) }
            else { target["state"] = .string("key_disagrees") }
        }, id: id)
        let ended = try await final(&updates)
        XCTAssertEqual(ended.state, .ended(.declined))
        XCTAssertEqual(ended.offerEndsBy, offer.offerEndsBy)
        XCTAssertEqual(ended.targets.map(\.state), [.declined, .keyDisagrees])
        XCTAssertTrue(ended.securityAlert)
        await h.shutdown()
    }

    func testUnsafeRegistryNamesUseTargetKeyFallback() async throws {
        let keys = [Data(repeating: 0xab, count: 32), Data(repeating: 0xcd, count: 32)]
        let rows = [BatchPreview.row(keys[0], name: "Line\u{2028}separator"),
                    BatchPreview.row(keys[1], name: "Bidi\u{202E}override")]
        let h = try await BatchTestHarness.make(rdv: RemotePairingFixture(extraRows: rows))
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        try await h.notice(BatchPreview.substitute("registry-01-offered", keys: keys), id: id)
        let next = await updates.next()
        let offer = try XCTUnwrap(next)
        XCTAssertEqual(offer.targets.map(\.state), [.willPair, .willPair])
        XCTAssertEqual(offer.targets.map(\.name), ["abababababab", "cdcdcdcdcdcd"])
        await watch.cancel()
        await h.shutdown()
    }

    func testOfferedNameOmitsQuotesUnsafeAndOverlongNames() async throws {
        let h = try await BatchTestHarness.make(rdv: RemotePairingFixture())
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        var notice = try BatchPreview.watch("registry-01-offered").dictionary
        let names = ["claimed", "quoted\"\u{0301}", "invisible\u{200B}", String(repeating: "é", count: 81)]
        notice["targets"] = .array(names.enumerated().map { index, name in
            .object(["target_key": .string(Data(repeating: UInt8(index + 1), count: 32).lowercaseHex),
                     "name": .string(name), "fingerprint": .string(String(repeating: "0", count: 32)), "state": .string("waiting")])
        })
        try await h.notice(FedJSONObject(notice), id: id)
        let first = await updates.next()
        let offered = try XCTUnwrap(first)
        XCTAssertEqual(offered.targets.map(\.state), Array(repeating: .keyDisagrees, count: 4))
        XCTAssertEqual(offered.targets.map(\.offeredName), ["claimed", nil, nil, nil])
        XCTAssertTrue(offered.targets.allSatisfy { $0.name == nil })
        await watch.cancel()
        await h.shutdown()
    }

    func testAcceptRechecksPinsAndDoesNotDeleteLegacyReceipt() async throws {
        let extra = Data(repeating: 0x20, count: 32)
        let pins = BatchTestPins()
        let h = try await BatchTestHarness.make(rdv: RemotePairingFixture(extraRows: [BatchPreview.row(extra, name: "From mirror")]),
                                               pins: { pins.load() })
        let key = h.rdv.targetKey.publicKey
        let legacy = FedRemotePairReceipt(windowID: h.window.id, generation: h.window.generation,
                                         transcriptHash: Data(repeating: 0x56, count: 32), targetKey: extra, matched: true)
        let bytes = try JSONEncoder().encode(legacy)
        try h.rdv.store.replace(scope: h.rdv.scope, record: bytes)
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        try await h.notice(BatchPreview.substitute("already-paired-01-offered", keys: [key]), id: id)
        let first = await updates.next()
        let offered = try XCTUnwrap(first)
        XCTAssertEqual(offered.targets.map(\.state), [.willPair, .alreadyPaired])
        pins.insert(key)

        let accept = Task { try await h.client.acceptPairingOffer(offered.id, rendezvous: h.rdv.rendezvous) }
        defer { accept.cancel() }
        let (request, partition) = try await h.call(BatchTestHarness.acceptOp)
        XCTAssertEqual(partition, ["batch_id": .string(offered.id), "targets": .array([]), "excluded": .array([key, extra].map {
            .object(["target_key": .string($0.lowercaseHex), "reason": .string("already_paired")])
        })])
        try await h.reply(request)
        try await accept.value
        try await h.notice(BatchPreview.substitute("already-paired-02-excluded", keys: [key]), id: id)
        let ended = try await final(&updates)
        XCTAssertEqual(ended.targets.map(\.state), [.alreadyPaired, .alreadyPaired])
        XCTAssertEqual(try h.rdv.store.load(scope: h.rdv.scope), bytes)
        let hasReceipt = try await h.client.hasRemotePairingReceipt(rendezvous: h.rdv.rendezvous)
        XCTAssertTrue(hasReceipt)
        await h.shutdown()
    }

    func testEarlyRightKeyGrantAndGrantedWatchCannotPair() async throws {
        let pipe = RemotePairingPipe()
        let h = try await directHarness([pipe])
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        let accepted = try await acceptDirect(h, id: id, updates: &updates)
        let target = try await exchange(h, pipe: pipe)
        let report = try await checkedReport(h, transcript: target.hash)
        let key = h.rdv.targetKey.publicKey
        try await h.notice(progress(h, "early-grant-01-opened"), id: id)
        try await target.wire.send(h.rdv.result("granted", machineID: Self.machineID))
        try await fedTestWithTimeout { while !(await pipe.closed) { try Task.checkCancellation(); await Task.yield() } }
        try await h.notice(progress(h, "early-grant-02-ignored"), id: id)
        try await h.reply(report)
        try await h.notice(progress(h, "lost-grant", hash: target.hash), id: id)
        let ended = try await final(&updates)
        XCTAssertEqual(ended.targets.map(\.state), [.notGranted(code: "fed_pairing_failed")])
        XCTAssertNil(try FedRemotePairReceipt.load(h.rdv.store.load(scope: h.scoped(key))))
        let writes = await pipe.writes
        XCTAssertEqual(writes[0], 3, "Noise, commit and reveal only; no match")
        XCTAssertEqual(accepted.targets[0].state, .willPair)
        await h.shutdown()
    }

    func testWrongKeyGrantDoesNotPairEvenAfterDurableMatch() async throws {
        let pipe = RemotePairingPipe()
        let h = try await directHarness([pipe])
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        _ = try await acceptDirect(h, id: id, updates: &updates)
        let target = try await exchange(h, pipe: pipe)
        let report = try await checkedReport(h, transcript: target.hash)
        let key = h.rdv.targetKey.publicKey
        let store = h.rdv.store, scope = h.scoped(key)
        await pipe.sampleWrites { try? store.load(scope: scope) }
        try await h.reply(report)
        try await h.notice(progress(h, "wrong-session-04-matched", hash: target.hash), id: id)
        let match = try await target.wire.receive()
        XCTAssertEqual(match.typeName, "remote_pair_match")
        XCTAssertEqual(match.header["match"], .boolean(true))
        let records = await pipe.deviceWriteRecords
        let receipt = try FedRemotePairReceipt.load(records.last ?? nil)
        XCTAssertEqual(receipt?.targetKey, key)
        XCTAssertEqual(receipt?.transcriptHash, target.hash, "the match must be durable before its write")
        try await target.wire.send(h.rdv.result("granted_wrong_key", machineID: Self.machineID))
        try await h.notice(progress(h, "lost-grant", hash: target.hash), id: id)
        let ended = try await final(&updates)
        XCTAssertEqual(ended.targets.map(\.state), [.notGranted(code: "fed_pairing_failed")])
        await h.shutdown()
    }

    func testLostResultKeepsPerTargetReceiptAndCheckAgainDoesNotStartPairing() async throws {
        let pipe = RemotePairingPipe(), status = RemotePairingPipe()
        let h = try await directHarness([pipe, status])
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        _ = try await acceptDirect(h, id: id, updates: &updates)
        let target = try await exchange(h, pipe: pipe)
        let report = try await checkedReport(h, transcript: target.hash)
        for sample in ["wrong-session-01-opened", "wrong-session-02-ignored", "wrong-session-03-stale"] {
            try await h.notice(progress(h, sample), id: id)
        }
        try await h.reply(report)
        try await h.notice(progress(h, "relay-04-matched", hash: target.hash), id: id)
        let match = try await target.wire.receive()
        XCTAssertEqual(match.header["match"], .boolean(true))
        let key = h.rdv.targetKey.publicKey
        let receipt = try XCTUnwrap(FedRemotePairReceipt.load(h.rdv.store.load(scope: h.scoped(key))))
        let otherKey = Data(repeating: 0x20, count: 32)
        let other = FedRemotePairReceipt(windowID: h.window.id, generation: 1, transcriptHash: target.hash, targetKey: otherKey, matched: true)
        let otherBytes = try JSONEncoder().encode(other)
        try h.rdv.store.replace(scope: h.scoped(otherKey), record: otherBytes)
        try await h.notice(progress(h, "result-unknown", hash: target.hash), id: id)
        await target.wire.close()
        let ended = try await final(&updates)
        XCTAssertEqual(ended.targets.map(\.state), [.resultUnknown])
        XCTAssertEqual(try FedRemotePairReceipt.load(h.rdv.store.load(scope: h.scoped(key))), receipt)
        XCTAssertNil(try h.rdv.store.load(scope: h.rdv.scope))

        let query = Task { try await h.client.remotePairingStatus(target: key, rendezvous: h.rdv.rendezvous) }
        defer { query.cancel() }
        let (wire, _) = try await h.rdv.targetWire(FedTCPRecordCarrier(stream: status.target), status: true)
        let statusRequest = try await wire.receive()
        XCTAssertEqual(statusRequest, receipt.request)
        try await wire.send(h.rdv.result("granted", machineID: Self.machineID))
        let outcome = try await query.value
        guard case .granted(let grant) = outcome else { return XCTFail("expected the T status grant, got \(outcome)") }
        XCTAssertEqual(grant.computerStaticPublicKey, key)
        XCTAssertEqual(grant.computerMachineID, Self.machineID)
        XCTAssertNil(try h.rdv.store.load(scope: h.scoped(key)))
        XCTAssertEqual(try h.rdv.store.load(scope: h.scoped(otherKey)), otherBytes)
        await h.shutdown()
    }

    func testFinishingDuringPairingRejectsStaleVerdictAndEndsWatch() async throws {
        let pipe = RemotePairingPipe()
        let h = try await directHarness([pipe])
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        let offer = try await acceptDirect(h, id: id, updates: &updates)
        let target = try await exchange(h, pipe: pipe)
        let report = try await checkedReport(h, transcript: target.hash)
        try await h.reply(report)
        let staleHash = Data(target.hash.map { $0 ^ 0xff })
        try await h.notice(progress(h, "wrong-session-04-matched", hash: staleHash), id: id)
        let final = try await fedTestWithTimeout { await h.client.finishPairingBatch(offer.id) }
        XCTAssertEqual(final.state, .ended(.cancelled))
        XCTAssertEqual(final.targets.map(\.state), [.expired])
        XCTAssertNil(try FedRemotePairReceipt.load(h.rdv.store.load(scope: h.scoped(h.rdv.targetKey.publicKey))))
        let next = await updates.next()
        XCTAssertEqual(next, final)
        let end = await updates.next()
        XCTAssertNil(end)
        _ = try await h.sent("unsubscribe")
        await h.shutdown()
    }

    func testModeTwoRelayIsReadyBeforeAcceptAndRefusesConcurrentSingleFlow() async throws {
        let rdv = try await RemotePairingFixture(targetLower: true, advertiseDirect: false)
        let pair = LoopbackWebSocketPair(), pipeID = String(repeating: "6", count: 26)
        let h = try await BatchTestHarness.make(rdv: rdv, upgrade: { candidate in
            XCTAssertEqual(candidate.pipeID, pipeID)
            return pair.client
        })
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        let offerKey = rdv.targetKey.publicKey.lowercaseHex
        try await h.notice(BatchPreview.substitute("relay-01-offered", keys: [rdv.targetKey.publicKey]), id: id)
        let initial = await updates.next()
        let offer = try XCTUnwrap(initial)
        XCTAssertEqual(offer.targets.map(\.state), [.willPair])
        let accepting = Task { try await h.client.acceptPairingOffer(offer.id, rendezvous: rdv.rendezvous) }
        defer { accepting.cancel() }
        let (request, partition) = try await h.call(BatchTestHarness.acceptOp)
        let recorded = try BatchPreview.object(BatchPreview.sample("relay-02-ready")["accept"])
        XCTAssertEqual(partition["batch_id"], recorded["batch_id"])
        XCTAssertEqual(partition["excluded"], recorded["excluded"])
        XCTAssertEqual(partition["targets"], .array([.string(offerKey)]))

        do {
            _ = try await h.client.pair(remote: rdv.target, rendezvous: rdv.rendezvous)
            XCTFail("single pairing ran during a batch")
        } catch { XCTAssertEqual(error as? FedRemotePairingError, .unavailable) }

        // The relay grant arrives before accept has a reply. Without a pending
        // start registered at accept time, rendezvous has nowhere to route it.
        try await RemotePairingSessionTests.pushGrant(rdv, serverSeq: "2", ofSeq: nil, side: .b, pipeID: pipeID)
        try await fedTestWithTimeout {
            while await rdv.rendezvous.relayGrantCount == 0 { try Task.checkCancellation(); await Task.yield() }
        }
        try await h.reply(request)
        try await accepting.value
        try await RemotePairingSessionTests.readyRelay(pair.server)
        let (wire, handshake) = try await rdv.targetWire(FedWebSocketRecordCarrier(stream: pair.server), mode: .targetRelay)
        try await h.notice(progress(h, "relay-03-opened"), id: id)
        let (hash, _) = try await rdv.exchangeAsTarget(wire: wire, handshakeHash: handshake, mode: .targetRelay, batchWindow: h.window)
        let report = try await checkedReport(h, transcript: hash)
        try await h.reply(report)
        try await h.notice(progress(h, "relay-04-matched", hash: hash), id: id)
        let match = try await wire.receive()
        XCTAssertEqual(match.header["match"], .boolean(true))
        try await wire.send(rdv.result("granted", machineID: Self.machineID))
        try await h.notice(progress(h, "relay-05-granted", hash: hash), id: id)
        let ended = try await final(&updates)
        guard case .paired(let grant) = ended.targets[0].state else { return XCTFail("expected the T grant: \(ended)") }
        XCTAssertEqual(grant.computerStaticPublicKey, rdv.targetKey.publicKey)
        XCTAssertEqual(grant.computerMachineID, Self.machineID)
        XCTAssertEqual(grant.displayName, "Selected Computer")
        await h.shutdown()
    }

    func testMismatchRaisesAlertAndAnotherTargetStillPairs() async throws {
        let f = try await twoComputers()
        let (watch, id) = try await f.h.open()
        var updates = watch.makeAsyncIterator()
        let peers = try await startTwo(f, id: id, updates: &updates)
        try await f.h.notice(twoProgress(f, "mismatch-01-opened"), id: id)
        try await f.h.notice(twoProgress(f, "mismatch-02-isolated", hashes: [nil, peers[1].hash]), id: id)
        let answer = try await peers[1].wire.receive()
        XCTAssertEqual(answer.header["match"], .boolean(true))
        try await peers[1].wire.send(secondGrant(f))
        try await f.h.notice(twoProgress(f, "mismatch-03-completed", hashes: [nil, peers[1].hash]), id: id)
        let ended = try await final(&updates)
        XCTAssertTrue(ended.securityAlert)
        XCTAssertEqual(ended.targets[0].state, .mismatch)
        guard case .paired(let grant) = ended.targets[1].state else { return XCTFail("independent child failed: \(ended)") }
        XCTAssertEqual(grant.computerStaticPublicKey, f.extra.publicKey)
        XCTAssertEqual(grant.computerMachineID, Self.machineID)
        XCTAssertEqual(grant.displayName, "Second signed row")
        let writes = await f.first.writes
        XCTAssertEqual(writes[0], 3)
        await f.h.shutdown()
    }

    func testPairAllSettlesEachAttestationWithItsOwnTargetVerdict() async throws {
        let provider = FakeAppAttestProvider(pairingResult: .success(RemotePairingFixture.proof))
        let f = try await twoComputers(provider: provider)
        let (watch, id) = try await f.h.open()
        var updates = watch.makeAsyncIterator()
        let peers = try await startTwo(f, id: id, updates: &updates)
        for peer in peers {
            let bytes = try await peer.wire.session.receiveTransportPayload()
            XCTAssertEqual(FedRemotePairCodec.decodeProof(try RemotePairingVectors.frame(bytes, slot: true)), RemotePairingFixture.proof)
        }
        let attested = provider.recordedPairingCalls().map(\.target)
        XCTAssertEqual(attested.count, 2)
        XCTAssertEqual(Set(attested), Set(f.keys))
        XCTAssertTrue(provider.recordedSettlements().isEmpty)

        try await f.h.notice(twoProgress(f, "channel-loss-01-pairing", hashes: [peers[0].hash, nil]), id: id)
        try await peers[1].wire.send(f.h.rdv.result("not_granted"))
        let match = try await peers[0].wire.receive()
        XCTAssertEqual(match.header["match"], .boolean(true))
        try await peers[0].wire.send(f.h.rdv.result("granted", machineID: Self.machineID))

        let settlements = try await provider.waitForSettlements(2)
        XCTAssertEqual(settlements.count, 2)
        XCTAssertTrue(settlements.contains(.init(target: f.keys[0], outcome: .accepted)))
        XCTAssertTrue(settlements.contains(.init(target: f.keys[1], outcome: .refused)))
        await f.h.shutdown()
    }

    func testATargetWithoutAProofEndsAloneAndSaysWhy() async throws {
        let provider = FakeAppAttestProvider(pairingResult: .failure(FedPairingProofUnavailable()))
        let f = try await twoComputers(provider: provider)
        let (watch, id) = try await f.h.open()
        var updates = watch.makeAsyncIterator()
        try await f.h.notice(BatchPreview.substitute("registry-01-offered", keys: f.keys), id: id)
        _ = await updates.next()
        let accept = Task { try await f.h.client.acceptPairingOffer(BatchPreview.id, rendezvous: f.h.rdv.rendezvous) }
        defer { accept.cancel() }
        let (request, _) = try await f.h.call(BatchTestHarness.acceptOp)
        try await f.h.reply(request)
        try await accept.value
        _ = try await exchange(f.h, pipe: f.first)
        var states: [FedPairingTargetState] = []
        while let batch = await updates.next() {
            states = batch.targets.map(\.state)
            if states.first == .proofUnavailable { break }
        }
        XCTAssertEqual(states.first, .proofUnavailable)
        XCTAssertNotEqual(states.last, .proofUnavailable, "the other computer's pairing hasn't asked for a proof yet")
        XCTAssertEqual(provider.recordedPairingCalls().map(\.target), [f.keys[0]])
        await f.h.shutdown()
    }

    func testChannelLossExpiresUnmatchedAndWaitsForAlreadyMatchedTarget() async throws {
        let f = try await twoComputers()
        let (watch, id) = try await f.h.open()
        var updates = watch.makeAsyncIterator()
        let peers = try await startTwo(f, id: id, updates: &updates)
        try await f.h.notice(twoProgress(f, "channel-loss-01-pairing", hashes: [peers[0].hash, nil]), id: id)
        let answer = try await peers[0].wire.receive()
        XCTAssertEqual(answer.header["match"], .boolean(true))
        await f.h.c.failInbound(FedFailure.disconnected)
        while let snapshot = await updates.next() {
            if snapshot.targets[1].state == .expired {
                XCTAssertEqual(snapshot.state, .pairing)
                break
            }
        }
        await peers[0].wire.close()
        let ended = try await final(&updates)
        XCTAssertEqual(ended.state, .ended(.cancelled))
        XCTAssertEqual(ended.targets.map(\.state), [.resultUnknown, .expired])
        let keys = [f.h.rdv.targetKey.publicKey, f.extra.publicKey]
        let retained = try FedRemotePairReceipt.load(f.h.rdv.store.load(scope: f.h.scoped(keys[0])))
        XCTAssertEqual(retained?.transcriptHash, peers[0].hash)
        XCTAssertNil(try FedRemotePairReceipt.load(f.h.rdv.store.load(scope: f.h.scoped(keys[1]))))
        let calls = await f.h.c.count("call")
        XCTAssertEqual(calls, 3, "no attempt is restarted on a successor session")
        await f.h.shutdown()
    }

    func testFinishReturnsPromptlyWithBothDurableReceipts() async throws {
        let f = try await twoComputers()
        let (watch, id) = try await f.h.open()
        var updates = watch.makeAsyncIterator()
        let peers = try await startTwo(f, id: id, updates: &updates)
        let opened = try twoProgress(f, "channel-loss-01-pairing", hashes: [peers[0].hash, peers[1].hash])
        var notice = opened.dictionary
        notice["targets"] = .array(try BatchPreview.array(notice["targets"]).map {
            var target = try BatchPreview.object($0).dictionary
            target["state"] = .string("matched")
            return .object(FedJSONObject(target))
        })
        try await f.h.notice(FedJSONObject(notice), id: id)
        for peer in peers {
            let match = try await peer.wire.receive()
            XCTAssertEqual(match.header["match"], .boolean(true))
        }
        let ended = try await fedTestWithTimeout { await f.h.client.finishPairingBatch(BatchPreview.id) }
        XCTAssertEqual(ended.targets.map(\.state), [.resultUnknown, .resultUnknown])
        let watched = try await final(&updates)
        XCTAssertEqual(watched, ended)
        for (index, key) in f.keys.enumerated() {
            let receipt = try FedRemotePairReceipt.load(f.h.rdv.store.load(scope: f.h.scoped(key)))
            XCTAssertEqual(receipt?.targetKey, key)
            XCTAssertEqual(receipt?.transcriptHash, peers[index].hash)
        }
        await f.h.shutdown()
    }

    func testUnknownTargetStateFailsClosedAndDoesNotAuthorizeMatch() async throws {
        let pipe = RemotePairingPipe()
        let h = try await directHarness([pipe])
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        _ = try await acceptDirect(h, id: id, updates: &updates)
        let peer = try await exchange(h, pipe: pipe)
        let report = try await checkedReport(h, transcript: peer.hash)
        try await h.reply(report)
        let unknown = try BatchPreview.adapted("lost-grant") { _, target in
            target["target_key"] = .string(h.rdv.targetKey.publicKey.lowercaseHex)
            target["state"] = .string("unknown_to_this_client")
            BatchPreview.coordinates(h.window, hash: peer.hash, to: &target)
        }
        try await h.notice(unknown, id: id)
        let ended = try await final(&updates)
        XCTAssertEqual(ended.targets.map(\.state), [.notGranted(code: "fed_pairing_failed")])
        let writes = await pipe.writes
        XCTAssertEqual(writes[0], 3)
        await h.shutdown()
    }

    func testDeclineAllEligibleMatchesRecordedNotNow() async throws {
        let keys = [0x10, 0x20].map { Data(repeating: $0, count: 32) }
        let rdv = try await RemotePairingFixture(extraRows: keys.map { BatchPreview.row($0, name: "From mirror") })
        let h = try await BatchTestHarness.make(rdv: rdv)
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        try await h.notice(BatchPreview.watch("registry-01-offered"), id: id)
        let offer = await updates.next()
        XCTAssertEqual(offer?.targets.map(\.state), [.willPair, .willPair])
        let decline = Task { try await h.client.declinePairingOffer(BatchPreview.id) }
        defer { decline.cancel() }
        let (request, params) = try await h.call(BatchTestHarness.acceptOp)
        XCTAssertEqual(params, try BatchPreview.object(BatchPreview.sample("declined-02-not-now")["accept"]))
        try await h.reply(request)
        try await decline.value
        try await h.notice(BatchPreview.watch("declined-02-not-now"), id: id)
        let ended = try await final(&updates)
        XCTAssertEqual(ended.state, .ended(.declined))
        XCTAssertEqual(ended.targets.map(\.state), [.declined, .declined])
        await h.shutdown()
    }

    func testRefusalWithoutGrantUsesRecordedFailure() async throws {
        let pipe = RemotePairingPipe()
        let h = try await directHarness([pipe])
        let (watch, id) = try await h.open()
        var updates = watch.makeAsyncIterator()
        _ = try await acceptDirect(h, id: id, updates: &updates)
        let peer = try await exchange(h, pipe: pipe)
        let report = try await checkedReport(h, transcript: peer.hash)
        try await h.reply(report)
        try await peer.wire.send(h.rdv.result("not_granted"))
        try await h.notice(progress(h, "not-granted"), id: id)
        let ended = try await final(&updates)
        XCTAssertEqual(ended.targets.map(\.state), [.notGranted(code: "fed_pairing_failed")])
        XCTAssertNil(try FedRemotePairReceipt.load(h.rdv.store.load(scope: h.scoped(h.rdv.targetKey.publicKey))))
        await h.shutdown()
    }

    private static let machineID = "fedcba9876543210fedcba9876543210"

    private struct TwoComputers {
        let h: BatchTestHarness
        let extra: FedNoiseKeyPair
        let first: RemotePairingPipe
        let second: RemotePairingPipe
        let secondWindow: FedRemotePairWindow
        var keys: [Data] { [h.rdv.targetKey.publicKey, extra.publicKey] }
        var windows: [FedRemotePairWindow] { [h.window, secondWindow] }
    }

    private func twoComputers(provider: (any FedAppAttestProvider)? = nil) async throws -> TwoComputers {
        let key = try FedNoiseKeyPair(privateKey: Data(repeating: 0x73, count: 32))
        let row = BatchPreview.row(key.publicKey, name: "Second signed row", port: 34568)
        let rdv = try await RemotePairingFixture(extraRows: [row])
        let first = RemotePairingPipe(), second = RemotePairingPipe()
        let sockets = BatchTestSockets([34567: [first], 34568: [second]])
        let h = try await BatchTestHarness.make(rdv: rdv, connector: { try await sockets.next(host: $0, port: $1) }, provider: provider)
        let window = FedRemotePairWindow(id: Data(repeating: 0x32, count: 16), generation: 51, deviceClass: .phone,
                                         confirmerKey: h.window.confirmerKey, confirmerName: h.window.confirmerName)
        return TwoComputers(h: h, extra: key, first: first, second: second, secondWindow: window)
    }

    private func startTwo(_ f: TwoComputers, id: UInt64, updates: inout FedPairingOfferWatch.AsyncIterator) async throws
        -> [(wire: FedRemotePairWire, hash: Data)] {
        let h = f.h
        try await h.notice(BatchPreview.substitute("registry-01-offered", keys: f.keys), id: id)
        let initial = await updates.next()
        XCTAssertEqual(initial?.targets.map(\.state), [.willPair, .willPair])
        let accept = Task { try await h.client.acceptPairingOffer(BatchPreview.id, rendezvous: h.rdv.rendezvous) }
        defer { accept.cancel() }
        let (request, params) = try await h.call(BatchTestHarness.acceptOp)
        XCTAssertEqual(params["targets"], .array(f.keys.map { .string($0.lowercaseHex) }))
        try await h.reply(request)
        try await accept.value
        let first = try await exchange(h, pipe: f.first)
        let (secondWire, secondHandshake) = try await h.rdv.targetWire(FedTCPRecordCarrier(stream: f.second.target), key: f.extra)
        let (secondHash, _) = try await h.rdv.exchangeAsTarget(wire: secondWire, handshakeHash: secondHandshake,
                                                              mode: .direct, batchWindow: f.secondWindow, key: f.extra)
        var seen = Set<Data>()
        for index in 1...2 {
            let (request, params) = try await h.call(BatchTestHarness.reportOp, at: index)
            let key = try BatchPreview.key(params["target_key"])
            XCTAssertTrue(seen.insert(key).inserted)
            XCTAssertEqual(params["transcript_hash"], .string((key == f.keys[0] ? first.hash : secondHash).lowercaseHex))
            try await h.reply(request)
        }
        XCTAssertEqual(seen, Set(f.keys))
        return [first, (wire: secondWire, hash: secondHash)]
    }

    private func twoProgress(_ f: TwoComputers, _ name: String, hashes: [Data?] = [nil, nil]) throws -> FedJSONObject {
        var object = try BatchPreview.adapted(name) { index, target in
            guard index < 2 else { return }
            target["target_key"] = .string(f.keys[index].lowercaseHex)
            BatchPreview.coordinates(f.windows[index], hash: hashes[index], to: &target)
        }.dictionary
        object["targets"] = .array(Array(try BatchPreview.array(object["targets"]).prefix(2)))
        return FedJSONObject(object)
    }

    private func secondGrant(_ f: TwoComputers) -> FedFrame {
        FedFrame(type: FedRemotePairCodec.result, fields: ["outcome": .string("granted"),
            "target_key": .string(f.extra.publicKey.lowercaseHex), "machine_id": .string(Self.machineID)])
    }

    private func directHarness(_ pipes: [RemotePairingPipe]) async throws -> BatchTestHarness {
        let sockets = BatchTestSockets([34567: pipes])
        return try await BatchTestHarness.make(rdv: RemotePairingFixture(), connector: { try await sockets.next(host: $0, port: $1) })
    }

    private func acceptDirect(_ h: BatchTestHarness, id: UInt64,
                              updates: inout FedPairingOfferWatch.AsyncIterator) async throws -> FedPairingBatch {
        let key = h.rdv.targetKey.publicKey
        try await h.notice(BatchPreview.substitute("relay-01-offered", keys: [key]), id: id)
        let first = await updates.next()
        let offered = try XCTUnwrap(first)
        let accept = Task { try await h.client.acceptPairingOffer(offered.id, rendezvous: h.rdv.rendezvous) }
        defer { accept.cancel() }
        let (frame, params) = try await h.call(BatchTestHarness.acceptOp)
        XCTAssertEqual(params, ["batch_id": .string(offered.id), "targets": .array([.string(key.lowercaseHex)]), "excluded": .array([])])
        try await h.reply(frame)
        try await accept.value
        return offered
    }

    private func exchange(_ h: BatchTestHarness, pipe: RemotePairingPipe) async throws -> (wire: FedRemotePairWire, hash: Data) {
        let (wire, hash) = try await h.rdv.targetWire(FedTCPRecordCarrier(stream: pipe.target))
        let (transcript, _) = try await h.rdv.exchangeAsTarget(wire: wire, handshakeHash: hash, mode: .direct, batchWindow: h.window)
        return (wire, transcript)
    }

    private func checkedReport(_ h: BatchTestHarness, transcript: Data) async throws -> FedFrame {
        let (report, params) = try await h.call(BatchTestHarness.reportOp, at: 1)
        XCTAssertEqual(params, ["batch_id": .string(BatchPreview.id), "target_key": .string(h.rdv.targetKey.publicKey.lowercaseHex),
                                "window_id": .string(h.window.id.lowercaseHex), "generation": .string(String(h.window.generation)),
                                "transcript_hash": .string(transcript.lowercaseHex)])
        return report
    }

    private func progress(_ h: BatchTestHarness, _ name: String, hash: Data? = nil) throws -> FedJSONObject {
        try BatchPreview.adapted(name) { _, target in
            target["target_key"] = .string(h.rdv.targetKey.publicKey.lowercaseHex)
            BatchPreview.coordinates(h.window, hash: hash, to: &target)
        }
    }

    private func final(_ updates: inout FedPairingOfferWatch.AsyncIterator) async throws -> FedPairingBatch {
        while let batch = await updates.next() {
            if case .ended = batch.state { return batch }
        }
        XCTFail("batch watch ended without a final snapshot")
        throw FedRemotePairingError.unavailable
    }
}
