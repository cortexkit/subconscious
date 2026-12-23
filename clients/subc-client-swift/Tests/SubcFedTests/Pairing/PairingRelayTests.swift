import Foundation
import XCTest
@testable import SubcFed

/// Pairing by code over the addresses in the code and a relay pipe beside them.
final class PairingRelayTests: XCTestCase {
    private typealias Fixture = PairingRelayFixture

    private func start(_ client: SubcFedClient, _ code: FedPairingQR, _ fixture: Fixture) -> Task<FedPendingPairing, Error> {
        Task { try await client.pair(qr: code, rendezvous: fixture.rendezvous) }
    }

    /// `task.value` alone would hang the suite when the code under test never ends.
    private func value<T: Sendable>(_ task: Task<T, Error>) async throws -> T {
        let done = Done()
        let watch = Task { _ = await task.result; await done.set() }
        defer { watch.cancel() }
        try await Fixture.waitFor { await done.isSet }
        return try await task.value
    }

    private actor Done {
        private(set) var isSet = false
        func set() { isSet = true }
    }

    private func assertFails<T: Sendable>(_ task: Task<T, Error>, _ expected: FedFailure, _ message: String = "",
                                          file: StaticString = #filePath, line: UInt = #line) async {
        do {
            _ = try await value(task)
            XCTFail("unexpectedly paired \(message)", file: file, line: line)
        } catch { XCTAssertEqual(error as? FedFailure, expected, message, file: file, line: line) }
    }

    /// The relay pipe is closed and carried nothing that the test hasn't read.
    private func assertRelayClosedWithoutAnotherMessage(_ fixture: Fixture, _ message: String = "",
                                                        file: StaticString = #filePath, line: UInt = #line) async {
        let closed = await fixture.relay.client.closed
        XCTAssertTrue(closed, message, file: file, line: line)
        let sent = await fixture.relay.server.tryReceiveNow()
        XCTAssertNil(sent, message, file: file, line: line)
    }

    /// Lets the work that is already due run, before a test asserts that
    /// something did not happen.
    private func settle() async { for _ in 0..<200 { await Task.yield() } }

    private func finishOnRelay(_ fixture: Fixture, _ pairing: Task<FedPendingPairing, Error>) async throws {
        let (words, session) = try await fixture.accept(fixture.relayMessage1(), on: fixture.relayCarrier)
        let pending = try await value(pairing)
        XCTAssertEqual(pending.words, words)
        try await session.sendTransportPayload(
            PairingSessionTests.rawFrame(#"{"type":"pairing_result","outcome":"granted"}"#))
        let grant = try await pending.result()
        XCTAssertEqual(grant.computerStaticPublicKey, fixture.computer.publicKey)
    }

    // MARK: - When the relay leg starts

    func testRelayStartsOneSecondAfterAHangingAddressAndPairsToTheEnd() async throws {
        let fixture = try await Fixture()
        let client = try fixture.client()
        let pairing = start(client, try fixture.code(Fixture.first), fixture)
        try await Fixture.waitFor { fixture.clock.deadlines.contains(1_000_000_000) }
        fixture.clock.advance(999)
        await settle()
        await fixture.assertNoRelayAsked("the address has one second for itself")

        fixture.clock.advance(1)
        try await fixture.connectRelay()
        try await finishOnRelay(fixture, pairing)

        let late = RemotePairingPipe()
        try await Fixture.waitFor { await fixture.routes.dialed == [Fixture.first] }
        await fixture.routes.arrive(Fixture.first, late)
        try await Fixture.waitFor { await late.closed }
        let writes = await late.writes
        XCTAssertEqual(writes[0], 0, "a connection that loses must not spend the code")
        await fixture.rendezvous.disconnect()
    }

    func testRelayStartsAtOnceWhenAllAddressesFailed() async throws {
        let fixture = try await Fixture()
        await fixture.routes.refuse(Fixture.first, Fixture.second)
        let client = try fixture.client()
        let pairing = start(client, try fixture.code(Fixture.first, Fixture.second), fixture)
        // The clock stands still, so only the failures can have started the relay.
        try await fixture.connectRelay()
        let dialed = await fixture.routes.dialed
        XCTAssertEqual(dialed, [Fixture.first, Fixture.second])
        try await finishOnRelay(fixture, pairing)
        await fixture.rendezvous.disconnect()
    }

    func testRelayStartsAtOnceWhenTheCodeNamesNoAddress() async throws {
        let fixture = try await Fixture()
        let client = try fixture.client()
        let pairing = start(client, try fixture.code(), fixture)
        try await fixture.connectRelay()
        try await finishOnRelay(fixture, pairing)
        await fixture.rendezvous.disconnect()
    }

    // MARK: - One handshake at a time

    func testRelayWaitsForTheDirectHandshakeAndIsClosedAfterItSucceeds() async throws {
        let fixture = try await Fixture()
        let direct = RemotePairingPipe()
        await fixture.routes.connect(Fixture.first, to: direct)
        let race = fixture.race(try fixture.code(Fixture.first))
        let pairing = Task { try await race.run() }
        let message1 = try await fixture.directMessage1(direct)
        fixture.clock.advance(1_000)
        try await fixture.connectRelay()
        try await Fixture.waitFor { await race.isWaitingForTurn }
        let early = await fixture.relay.server.tryReceiveNow()
        XCTAssertNil(early, "a second handshake message could spend the code")

        _ = try await fixture.accept(message1, on: FedTCPRecordCarrier(stream: direct.target))
        let connected = try await value(pairing)
        await assertRelayClosedWithoutAnotherMessage(fixture)
        let directClosed = await direct.closed
        XCTAssertFalse(directClosed, "the winner belongs to the caller")
        await connected.session.close()
        await fixture.rendezvous.disconnect()
    }

    func testAddressWaitsForTheRelayHandshakeAndIsClosedAfterItSucceeds() async throws {
        let fixture = try await Fixture()
        let race = fixture.race(try fixture.code(Fixture.first))
        let pairing = Task { try await race.run() }
        try await Fixture.waitFor { await fixture.routes.dialed == [Fixture.first] }
        fixture.clock.advance(1_000)
        try await fixture.connectRelay()
        let message1 = try await fixture.relayMessage1()
        let direct = RemotePairingPipe()
        await fixture.routes.arrive(Fixture.first, direct)
        try await Fixture.waitFor { await race.isWaitingForTurn }

        _ = try await fixture.accept(message1, on: fixture.relayCarrier)
        let connected = try await value(pairing)
        let closed = await direct.closed, writes = await direct.writes
        XCTAssertTrue(closed)
        XCTAssertEqual(writes[0], 0)
        await connected.session.close()
        await fixture.rendezvous.disconnect()
    }

    // MARK: - A failed handshake is only this connection's

    func testRelayPairsAfterTheDirectHandshakeIsRefused() async throws {
        let fixture = try await Fixture()
        let direct = RemotePairingPipe()
        await fixture.routes.connect(Fixture.first, to: direct)
        let client = try fixture.client()
        let pairing = start(client, try fixture.code(Fixture.first), fixture)
        _ = try await fixture.directMessage1(direct)
        fixture.clock.advance(1_000)
        try await fixture.connectRelay()
        try await FedTCPRecordCarrier(stream: direct.target).sendNoiseMessage(Fixture.wrongMessage2)
        try await finishOnRelay(fixture, pairing)
        let closed = await direct.closed
        XCTAssertTrue(closed)
        await fixture.rendezvous.disconnect()
    }

    func testAddressPairsAfterTheRelayHandshakeIsRefused() async throws {
        let fixture = try await Fixture()
        let client = try fixture.client()
        let pairing = start(client, try fixture.code(Fixture.first), fixture)
        try await Fixture.waitFor { await fixture.routes.dialed == [Fixture.first] }
        fixture.clock.advance(1_000)
        try await fixture.connectRelay()
        _ = try await fixture.relayMessage1()
        try await fixture.relayCarrier.sendNoiseMessage(Fixture.wrongMessage2)
        try await Fixture.waitFor { await fixture.relay.client.closed }

        let direct = RemotePairingPipe()
        await fixture.routes.arrive(Fixture.first, direct)
        let (words, _) = try await fixture.accept(fixture.directMessage1(direct), on: FedTCPRecordCarrier(stream: direct.target))
        let pending = try await value(pairing)
        XCTAssertEqual(pending.words, words)
        await pending.cancel()
        await fixture.rendezvous.disconnect()
    }

    // MARK: - No relay, and no answer at all

    func testWithoutARelayOnlyTheAddressesAreTriedAndTheErrorIsNoAnswer() async throws {
        for scenario in ["higher key", "no rendezvous client", "not ready"] {
            let fixture = try await Fixture(phoneHigher: scenario == "higher key")
            await fixture.routes.refuse(Fixture.first, Fixture.second)
            if scenario == "not ready" { await fixture.rendezvous.disconnect() }
            let client = try fixture.client()
            let code = try fixture.code(Fixture.first, Fixture.second)
            let rendezvous = scenario == "no rendezvous client" ? nil : fixture.rendezvous
            await assertFails(Task { try await client.pair(qr: code, rendezvous: rendezvous) },
                              .pairingNotAccepted(reason: .noAnswer), scenario)
            let dialed = await fixture.routes.dialed
            XCTAssertEqual(dialed, [Fixture.first, Fixture.second], scenario)
            await settle()
            await fixture.assertNoRelayAsked(scenario)
            await fixture.rendezvous.disconnect()
        }
    }

    func testNoAnswerOnceBothLegsFailed() async throws {
        for scenario in ["no grant", "target offline", "pipe refused", "handshake refused", "computer never arrives"] {
            let fixture = try await Fixture()
            await fixture.routes.refuse(Fixture.first)
            if scenario == "pipe refused" { await fixture.upgrades.refuseAll() }
            let client = try fixture.client()
            let pairing = start(client, try fixture.code(Fixture.first), fixture)
            let open = try await fixture.nextRelayOpen()
            switch scenario {
            case "no grant": fixture.clock.advance(3_000)
            case "target offline": try await fixture.harness.refuseRelay(serverSeq: "2", ofSeq: open.seq)
            case "pipe refused": try await fixture.grant(open)
            case "handshake refused":
                try await fixture.grant(open)
                try await fixture.authenticateRelay()
                _ = try await fixture.relayMessage1()
                try await fixture.relayCarrier.sendNoiseMessage(Fixture.wrongMessage2)
            default:
                try await fixture.grant(open)
                try await fixture.authenticateRelay(computerArrives: false)
                try await Fixture.waitFor { fixture.clock.deadlines.contains { $0 > 30_000_000_000 } }
                fixture.clock.advance(60_000)
            }
            await assertFails(pairing, .pairingNotAccepted(reason: .noAnswer), scenario)
            await fixture.rendezvous.disconnect()
        }
    }

    func testAFailedRelayDoesNotEndThePairingWhileAnAddressIsStillTried() async throws {
        let fixture = try await Fixture()
        let client = try fixture.client()
        let pairing = start(client, try fixture.code(Fixture.first), fixture)
        try await Fixture.waitFor { await fixture.routes.dialed == [Fixture.first] }
        fixture.clock.advance(1_000)
        let open = try await fixture.nextRelayOpen()
        try await fixture.harness.refuseRelay(serverSeq: "2", ofSeq: open.seq)
        try await Fixture.waitFor { await fixture.rendezvous.pendingPairRelayWaiterCount == 0 }
        await settle()
        let direct = RemotePairingPipe()
        await fixture.routes.arrive(Fixture.first, direct)
        _ = try await fixture.accept(fixture.directMessage1(direct), on: FedTCPRecordCarrier(stream: direct.target))
        await (try await value(pairing)).cancel()
        await fixture.rendezvous.disconnect()
    }

    // MARK: - Cancellation

    /// The three ways in which a pairing ends early.
    private enum Ending: CaseIterable { case cancelPairing, newerPairing, cancelledTask }

    /// Ends `pairing` and returns once it has thrown. Its error is asserted here.
    private func end(_ ending: Ending, _ pairing: Task<FedPendingPairing, Error>, _ client: SubcFedClient,
                     _ fixture: Fixture) async throws {
        switch ending {
        case .cancelPairing: await client.cancelPairing()
        case .newerPairing:
            // This one is refused for its time, after it has replaced the first.
            let expired = try fixture.code(expired: true)
            do { _ = try await client.pair(qr: expired); XCTFail("an expired code was used") }
            catch { XCTAssertEqual(error as? FedPairingQR.Refusal, .pastExpiry) }
        case .cancelledTask: pairing.cancel()
        }
        await assertFails(pairing, .cancelled, "\(ending)")
    }

    func testCancellingInTheFirstSecondAsksForNoRelay() async throws {
        for ending in Ending.allCases {
            let fixture = try await Fixture()
            let client = try fixture.client()
            let pairing = start(client, try fixture.code(Fixture.first), fixture)
            try await Fixture.waitFor { await fixture.routes.dialed == [Fixture.first] }
            try await Fixture.waitFor { fixture.clock.deadlines.contains(1_000_000_000) }
            try await end(ending, pairing, client, fixture)

            fixture.clock.advance(1_000)
            let late = RemotePairingPipe()
            await fixture.routes.arrive(Fixture.first, late)
            try await Fixture.waitFor { await late.closed }
            await settle()
            await fixture.assertNoRelayAsked("\(ending)")
            await fixture.rendezvous.disconnect()
        }
    }

    func testCancellingWhileWaitingForTheGrantLeavesNoWaiter() async throws {
        for ending in Ending.allCases {
            let fixture = try await Fixture()
            let client = try fixture.client()
            let pairing = start(client, try fixture.code(), fixture)
            let open = try await fixture.nextRelayOpen()
            let before = await fixture.rendezvous.pendingPairRelayWaiterCount
            XCTAssertEqual(before, 1)
            try await end(ending, pairing, client, fixture)
            let after = await fixture.rendezvous.pendingPairRelayWaiterCount
            XCTAssertEqual(after, 0, "\(ending)")

            try await fixture.grant(open)
            try await Fixture.waitFor { await fixture.rendezvous.relayGrantCount == 1 }
            await settle()
            let upgrades = await fixture.upgrades.count
            XCTAssertEqual(upgrades, 0, "a grant that comes too late must not be used")
            await fixture.rendezvous.disconnect()
        }
    }

    func testANewerPairingCanAskForItsOwnRelayAtOnce() async throws {
        let fixture = try await Fixture()
        let client = try fixture.client()
        let old = start(client, try fixture.code(), fixture)
        let abandoned = try await fixture.nextRelayOpen()
        let current = start(client, try fixture.code(), fixture)
        let open = try await fixture.nextRelayOpen()
        XCTAssertNotEqual(open.seq, abandoned.seq)
        await assertFails(old, .cancelled)
        try await fixture.grant(open)
        try await fixture.authenticateRelay()
        try await finishOnRelay(fixture, current)
        await fixture.rendezvous.disconnect()
    }

    func testCancellingWhileThePipeWaitsForTheComputerClosesIt() async throws {
        for ending in Ending.allCases {
            let fixture = try await Fixture()
            let client = try fixture.client()
            let pairing = start(client, try fixture.code(), fixture)
            try await fixture.grant(fixture.nextRelayOpen())
            try await fixture.authenticateRelay(computerArrives: false)
            try await end(ending, pairing, client, fixture)
            await assertRelayClosedWithoutAnotherMessage(fixture, "\(ending)")
            await fixture.rendezvous.disconnect()
        }
    }

    func testCancellingWhileWaitingForTheOtherHandshakeClosesBothCarriers() async throws {
        for cancelsTask in [false, true] {
            let fixture = try await Fixture()
            let direct = RemotePairingPipe()
            await fixture.routes.connect(Fixture.first, to: direct)
            let race = fixture.race(try fixture.code(Fixture.first))
            let pairing = Task { try await race.run() }
            _ = try await fixture.directMessage1(direct)
            fixture.clock.advance(1_000)
            try await fixture.connectRelay()
            try await Fixture.waitFor { await race.isWaitingForTurn }

            if cancelsTask { pairing.cancel() } else { await race.cancel() }
            await assertFails(pairing, .cancelled)
            await assertRelayClosedWithoutAnotherMessage(fixture)
            let closed = await direct.closed
            XCTAssertTrue(closed)
            let waiting = await race.isWaitingForTurn, waiters = await fixture.rendezvous.pendingPairRelayWaiterCount
            XCTAssertFalse(waiting)
            XCTAssertEqual(waiters, 0)
            await fixture.rendezvous.disconnect()
        }
    }

    // MARK: - Before anything is dialed

    func testACodeWhoseTimeHasPassedIsRefusedBeforeEitherLeg() async throws {
        let fixture = try await Fixture()
        let client = try fixture.client()
        do {
            _ = try await client.pair(qr: fixture.code(Fixture.first, expired: true), rendezvous: fixture.rendezvous)
            XCTFail("an expired code was used")
        } catch { XCTAssertEqual(error as? FedPairingQR.Refusal, .pastExpiry) }
        fixture.clock.advance(1_000)
        await settle()
        let dialed = await fixture.routes.dialed
        XCTAssertTrue(dialed.isEmpty)
        await fixture.assertNoRelayAsked("expired")
        await fixture.rendezvous.disconnect()
    }

    /// The scripted computer agrees with the published vectors, so pairing with
    /// it says something about real computers.
    func testScriptedComputerMatchesTheHandshakeVector() throws {
        for id in ["one_bit_a", "distinct_inputs"] {
            let vector = try PairingVectors.handshake(id)
            let key = try PairingVectors.hex(PairingVectors.object(vector["responder_static"])["private"])
            let ephemeral = try PairingVectors.hex(PairingVectors.object(vector["responder_ephemeral"])["private"])
            let answer = try PairingCodeResponder(key: FedNoiseKeyPair(privateKey: key),
                                                  secret: PairingVectors.hex(vector["secret"]), ephemeral: ephemeral)
                .respond(to: PairingVectors.hex(vector["message1"]))
            XCTAssertEqual(answer.message2, try PairingVectors.hex(vector["message2"]), id)
            XCTAssertEqual(answer.hash, try PairingVectors.hex(vector["handshake_hash"]), id)
        }
    }
}
