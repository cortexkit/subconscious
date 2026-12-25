import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

private final class LinkTestTimes: @unchecked Sendable {
    private let lock = NSLock()
    private var stored: [FedConnectTime] = []
    var all: [FedConnectTime] { lock.withLock { stored } }
    func add(_ time: FedConnectTime) { lock.withLock { stored.append(time) } }
}

/// Hands out one prepared connection for each dial.
private actor LinkTestSockets {
    private var ends: [LinkTestEnd]
    private(set) var dials = 0
    init(_ ends: [LinkTestEnd]) { self.ends = ends }
    func next() throws -> LinkTestEnd {
        dials += 1
        guard !ends.isEmpty else { throw FedCarrierError.carrierClosed }
        return ends.removeFirst()
    }
}

/// The app's own ways into a session: the client on a direct connection, the
/// client's dial through a relay, and a share session.
final class LinkKEMClientTests: XCTestCase {
    // MARK: - The client

    /// The app sees whether the session has the exchange, and gets one
    /// measurement for each connection while it asks for them.
    func testTheClientSaysWhetherItHasTheExchangeAndHowLongConnectingTook() async throws {
        for (switchedOn, measuring) in [(true, true), (false, true), (true, false)] {
            let offer = try LinkTestOffer.make()
            let (phoneEnd, computerEnd) = LinkTestEnd.pair()
            let client = try makeClient(LinkTestSockets([phoneEnd]), switchedOn: switchedOn)
            let times = LinkTestTimes()
            if measuring { await client.setConnectTimeHandler { times.add($0) } }
            let computer = Task {
                let computer = try await LinkTestComputer.accept(on: FedTCPRecordCarrier(stream: computerEnd), offer: offer)
                let hello = try await computer.exchangeHellos()
                XCTAssertEqual(hello.header["link_kem"] != nil, switchedOn)
                return try await computer.serve()
            }
            let before = await client.hasQuantumSafeLink
            XCTAssertFalse(before)
            try await client.connect()
            let protected = await client.hasQuantumSafeLink
            XCTAssertEqual(protected, switchedOn)
            XCTAssertEqual(times.all, [], "no call is answered yet")
            for _ in 0..<2 {
                let body = try await client.callManagement(target: FedManagementTarget(moduleID: "sample"), method: "read", params: [:])
                XCTAssertEqual(body, Data(#"{"ok":true}"#.utf8))
            }
            XCTAssertEqual(times.all.count, measuring ? 1 : 0)
            if let time = times.all.first {
                XCTAssertEqual(time.hasQuantumSafeLink, switchedOn)
                XCTAssertEqual(time.candidateClass, .lanDirect)
                XCTAssertEqual(time.failedCandidates, 0)
                XCTAssertGreaterThan(time.dialToReady, .zero)
                XCTAssertGreaterThan(time.dialToFirstAnswer, time.dialToReady)
            }
            await client.disconnect()
            let after = await client.hasQuantumSafeLink
            XCTAssertFalse(after)
            // The goodbye is under the new key as well, or it couldn't be read.
            let types = try await computer.value
            XCTAssertEqual(types, ["catalog", "call", "call", "bye"])
        }
    }

    /// After a broken offer the client reports the reason. It doesn't dial again
    /// by itself, and above all not without the exchange.
    func testABrokenOfferIsntRetriedWithoutTheExchange() async throws {
        let offer = try LinkTestOffer.make()
        let (phoneEnd, computerEnd) = LinkTestEnd.pair()
        let sockets = LinkTestSockets([phoneEnd])
        let client = try makeClient(sockets)
        let computer = Task {
            let computer = try await LinkTestComputer.accept(on: FedTCPRecordCarrier(stream: computerEnd), offer: offer)
            try await computer.sendBytes(computer.helloBytes(link: .null))
            return try await computer.next()
        }
        do {
            try await client.connect()
            XCTFail("a broken offer must not lead to a session")
        } catch {
            XCTAssertEqual(error as? FedFailure, .protocolViolation(byeCode: "fed_limits_unsupported"))
        }
        let bye = try await computer.value
        XCTAssertEqual(bye.byeCode, "fed_limits_unsupported")
        for _ in 0..<200 { await Task.yield() }
        let dials = await sockets.dials
        XCTAssertEqual(dials, 1)
        let state = await client.state
        XCTAssertEqual(state, .disconnected(reason: .protocolViolation(byeCode: "fed_limits_unsupported")))
        await client.disconnect()
    }

    /// Bytes that aren't a hello can come from a fault that passes, so the app may
    /// connect again. That connection has the exchange like the first one.
    func testTheNextDialAfterAnUnreadableHelloStillHasTheExchange() async throws {
        let offer = try LinkTestOffer.make()
        let (firstEnd, firstComputer) = LinkTestEnd.pair(), (secondEnd, secondComputer) = LinkTestEnd.pair()
        let client = try makeClient(LinkTestSockets([firstEnd, secondEnd]))
        let refused = Task {
            let computer = try await LinkTestComputer.accept(on: FedTCPRecordCarrier(stream: firstComputer), offer: offer)
            try await computer.sendBytes(LinkTestComputer.frameBytes(Data(#"{"type":"hello""#.utf8)))
            return try await computer.next()
        }
        do {
            try await client.connect()
            XCTFail("a hello that can't be read must not lead to a session")
        } catch {}
        let bye = try await refused.value
        XCTAssertEqual(bye.typeName, "bye")
        XCTAssertEqual(bye.byeCode, "fed_protocol_violation")

        let answered = Task {
            let computer = try await LinkTestComputer.accept(on: FedTCPRecordCarrier(stream: secondComputer), offer: offer)
            let hello = try await computer.exchangeHellos()
            _ = try await computer.next()
            try await computer.sendCatalog()
            return hello
        }
        try await client.connect()
        let hello = try await answered.value
        XCTAssertNotNil(hello.header["link_kem"])
        let protected = await client.hasQuantumSafeLink
        XCTAssertTrue(protected)
        await client.disconnect()
    }

    /// A dial that ends in the middle of the hellos closes the connection. The
    /// computer gets no goodbye, because nobody knows which keys it would be under.
    func testADialThatEndsInTheMiddleOfTheHellos() async throws {
        enum Ending: CaseIterable { case cancelledInTheComputersHello, cancelledInOurHello, timeLimit }
        for ending in Ending.allCases {
            let offer = try LinkTestOffer.make()
            let (phoneEnd, computerEnd) = LinkTestEnd.pair()
            let policy = ending == .timeLimit ? FedDialPolicy(fedNegotiation: .milliseconds(200)) : FedDialPolicy()
            let client = try makeClient(LinkTestSockets([phoneEnd]), dialPolicy: policy)
            let connecting = Task { try await client.connect() }
            let computer = try await LinkTestComputer.accept(on: FedTCPRecordCarrier(stream: computerEnd), offer: offer)
            let hello = try computer.helloBytes()
            if ending == .cancelledInOurHello {
                await computerEnd.inbox.hold()
                try await computer.sendBytes(hello)
                try await linkTestWait { await computerEnd.inbox.heldWrites == 1 }
            } else {
                try await computer.sendBytes(Data(hello.prefix(900)))
                try await linkTestWait { await computerEnd.outbox.isDrained }
            }
            if ending != .timeLimit { connecting.cancel() }
            do {
                try await connecting.value
                XCTFail("\(ending): the dial must fail")
            } catch {
                if ending == .timeLimit {
                    XCTAssertEqual(error as? FedFailure, .allCandidatesFailed([
                        CandidateFailure(candidateID: "lan-1", stage: .fedNegotiation, reason: .timedOut(.fedNegotiation)),
                    ]))
                } else {
                    XCTAssertEqual(error as? FedFailure, .cancelled, "\(ending)")
                }
            }
            let closed = await computerEnd.inbox.isClosed
            XCTAssertTrue(closed, "\(ending)")
            let written = await computerEnd.inbox.history.count
            XCTAssertEqual(written, 1, "\(ending): only the handshake's first message")
            let protected = await client.hasQuantumSafeLink
            XCTAssertFalse(protected)
            await client.disconnect()
        }
    }

    private func makeClient(_ sockets: LinkTestSockets, switchedOn: Bool = true,
                            dialPolicy: FedDialPolicy = FedDialPolicy()) throws -> SubcFedClient {
        let base = try FedPublicTestSupport.humanProfile()
        var policy = try FedHelloPolicy(deviceName: "Phone")
        XCTAssertTrue(policy.quantumSafeLink, "the exchange is on unless the app switches it off")
        policy.quantumSafeLink = switchedOn
        let profile = try FedPeerProfile(
            peerIdentity: base.peerIdentity, responderStaticPublicKey: base.responderStaticPublicKey,
            enrollmentClass: base.enrollmentClass, isVerified: true, candidates: base.candidates, helloPolicy: policy
        )
        let network = try FedPublicTestSupport.observedHomeLAN()
        return SubcFedClient(
            profile: profile, dialPolicy: dialPolicy, keyStore: try FedPublicTestSupport.keyStore(),
            stateStore: FedMemoryStateStore(), observedNetwork: { network },
            dialFactory: FedNetworkDialFactory(connect: { _, _ in try await sockets.next() })
        )
    }

    // MARK: - A relay

    /// Over a relay nothing differs: the same factory and engine do the exchange
    /// inside the pipe.
    func testARelayedSession() async throws {
        let offer = try LinkTestOffer.make()
        let pair = LoopbackWebSocketPair()
        let factory = FedNetworkDialFactory(connect: { _, _ in throw FedFailure.disconnected }, relayUpgrade: { _ in pair.client })
        let pipeID = String(repeating: "0", count: 26)
        let token = FedPublicTestSupport.pipeTokenWireText(
            pipeID: pipeID, side: .a, deviceX25519PublicKey: try FedPublicTestSupport.localPublicKey(), tokenVersion: 1)
        let candidate = FedPeerCandidate.relay(try FedRelayCandidate(
            candidateID: "relay-1", relayURL: URL(string: "wss://relay.example/pipe")!, pipeToken: Data(token.utf8),
            accountID: "acct", pipeID: pipeID, side: .a, tokenVersion: 1,
            accountSigningPublicKey: Data(repeating: 0x01, count: 32), accountKeyID: "key-1"))
        let context = FedDialAttemptContext(
            attemptID: String(repeating: "a", count: 32), localPublicKey: try FedPublicTestSupport.localPublicKey(),
            localPrivateKey: FedPublicTestSupport.localPrivateKey,
            responderStaticPublicKey: try FedPublicTestSupport.responderPublicKey(),
            companionSigningPrivateKey: Data(repeating: 0x33, count: 32), dialPolicy: FedDialPolicy(),
            helloPolicy: try FedHelloPolicy(), clock: SystemFedMonotonicClock(), entropy: SystemFedNoiseEntropy(),
            stateStore: FedMemoryStateStore(), observedNetwork: try FedPublicTestSupport.observedHomeLAN(), initiationRole: .initiator)
        let relayKey = try FedPublicTestSupport.responderPublicKey().lowercaseHex
        let challenge = """
        {"type":"relay_challenge","challenge_id":"01HZRELAYCHALLENGE","nonce":"rr112233445566778899aabbccddeeff00112233445566778899aabbccddeeff","server_eph_x25519_pubkey":"\(relayKey)","expires_at_ms":"1700000005000"}
        """
        let computer = Task {
            try await pair.server.send(.text(challenge))
            guard case .text? = try await pair.server.receive() else { throw FedCarrierError.carrierClosed }
            try await pair.server.send(.text("{\"type\":\"relay_ready\"}"))
            let computer = try await LinkTestComputer.accept(on: FedWebSocketRecordCarrier(stream: pair.server), offer: offer)
            let hello = try await computer.exchangeHellos()
            let catalog = try await computer.next()
            try await computer.sendCatalog()
            return [hello, catalog].map(\.typeName)
        }
        let dialed = try await factory.dial(candidate: candidate, context: context)
        try await dialed.engine.establish()
        let types = try await computer.value
        XCTAssertEqual(types, ["hello", "catalog"])
        let protected = await dialed.engine.hasQuantumSafeLink
        XCTAssertTrue(protected)
        await dialed.engine.disconnect()
    }
}

// MARK: - A share session

extension FedShareTests {
    private func shareClient(at directory: URL, sockets: [LinkTestEnd], log: LinkTestLog, switchedOn: Bool = true) throws -> FedShareClient {
        let network = try FedPublicTestSupport.observedHomeLAN()
        let sockets = LinkTestSockets(sockets)
        var policy = try FedHelloPolicy(deviceName: "Phone")
        policy.quantumSafeLink = switchedOn
        var client = FedShareClient(
            keyStore: try FedMemoryPrivateKeyStore(noisePrivateKey: ownPrivate), ledger: shareTestLedger(directoryURL: directory),
            helloPolicy: policy, observedNetwork: { network }, networkFactory: .init(connect: { _, _ in try await sockets.next() }))
        client.link.log = { log.add($0) }
        return client
    }

    /// The share extension does the same exchange. The computer's
    /// `share_ready`, the call and its result are under the new keys.
    func testAShareSessionHasTheExchange() async throws {
        for switchedOn in [true, false] {
            let directory = try directory(), log = LinkTestLog()
            let (phoneEnd, computerEnd) = LinkTestEnd.pair()
            let offer = try LinkTestOffer.make()
            let computer = Task {
                let computer = try await LinkTestComputer.accept(on: FedTCPRecordCarrier(stream: computerEnd), offer: offer)
                let hello = try await computer.exchangeHellos()
                try await computer.send(FedFrame(type: "share_ready"))
                let call = try await computer.next()
                try await computer.send(FedFrame(type: "share_result", fields: [
                    "share_id": try XCTUnwrap(call.header["share_id"]), "k": .string("response"),
                ]))
                let bye = try await computer.next()
                return [hello, call, bye]
            }
            let target = try await entry(at: directory, key: FedPublicTestSupport.responderPublicKey())
            let report = try await shareClient(at: directory, sockets: [phoneEnd], log: log, switchedOn: switchedOn)
                .send([request()], to: target)
            XCTAssertEqual(report.calls.map(\.outcome.disposition), [.sent])
            XCTAssertEqual(report.hasQuantumSafeLink, switchedOn)
            let frames = try await computer.value
            XCTAssertEqual(frames.map(\.typeName), ["hello", "share_call", "bye"])
            XCTAssertEqual(frames[0].header["session_kind"], .string("share"))
            XCTAssertEqual(frames[0].header["link_kem"] != nil, switchedOn)
            XCTAssertEqual(log.lines, [switchedOn
                ? "Hello of a share session, with the quantum-safe exchange"
                : "Hello of a share session, without the quantum-safe exchange: it's switched off in this app"])
        }
    }

    /// A share session refuses the same way: a goodbye in the place of the hello
    /// or behind it, and no attempt at the computer's other address.
    func testAShareSessionRefusesABrokenHello() async throws {
        let offer = try LinkTestOffer.make()
        let cases: [(FedJSONValue?, [String: FedJSONValue], [String], String)] = [
            (.null, [:], ["bye"], "fed_limits_unsupported"),
            (nil, ["versions": .array([.integer(2)])], ["hello", "bye"], "fed_version_unsupported"),
            (nil, ["max_in_flight": .integer(0)], ["hello", "bye"], "fed_limits_unsupported"),
        ]
        for (link, changes, expected, code) in cases {
            let directory = try directory(), log = LinkTestLog()
            let (phoneEnd, computerEnd) = LinkTestEnd.pair()
            let (spare, _) = LinkTestEnd.pair()
            let computer = Task {
                let computer = try await LinkTestComputer.accept(on: FedTCPRecordCarrier(stream: computerEnd), offer: offer)
                try await computer.sendBytes(computer.helloBytes(link: link, changes: changes))
                var frames = [try await computer.next()]
                if frames[0].typeName == "hello" {
                    try await computer.takeAnswer(from: frames[0])
                    frames.append(try await computer.next())
                }
                return frames
            }
            let target = try await entry(at: directory, key: FedPublicTestSupport.responderPublicKey())
            let report = try await shareClient(at: directory, sockets: [phoneEnd, spare], log: log).send([request()], to: target)
            let frames = try await computer.value
            XCTAssertEqual(frames.compactMap(\.typeName), expected, code)
            XCTAssertEqual(frames.last?.byeCode, code)
            XCTAssertEqual(report.calls.map(\.outcome.disposition), [.outbox], code)
            XCTAssertFalse(report.hasQuantumSafeLink)
            let secondAddress = await spare.outbox.history
            XCTAssertEqual(secondAddress, [], "another address can't cure it")
        }
    }

    /// The published shapes of an offer in front of a share session: it runs with
    /// the exchange, or it ends with the goodbye and nothing is sent.
    func testAShareSessionAndEveryPublishedOffer() async throws {
        let sample = try LinkSample(), offers = try LinkSample.offers()
        XCTAssertEqual(offers.count, 21)
        for offer in offers {
            let directory = try directory(), log = LinkTestLog()
            let (phoneEnd, computerEnd) = LinkTestEnd.pair()
            let (spare, _) = LinkTestEnd.pair()
            let published = try sample.computer(for: offer)
            let computer = Task {
                let computer = try await LinkTestComputer.accept(on: FedTCPRecordCarrier(stream: computerEnd), offer: published)
                try await computer.sendBytes(computer.helloBytes(link: offer.value))
                let first = try await computer.next()
                guard first.typeName == "hello" else { return [first] }
                try await computer.takeAnswer(from: first)
                try await computer.send(FedFrame(type: "share_ready"))
                let call = try await computer.next()
                try await computer.send(FedFrame(type: "share_result", fields: [
                    "share_id": try XCTUnwrap(call.header["share_id"]), "k": .string("response"),
                ]))
                return [first, call, try await computer.next()]
            }
            let target = try await entry(at: directory, key: FedPublicTestSupport.responderPublicKey())
            let report = try await shareClient(at: directory, sockets: [phoneEnd, spare], log: log).send([request()], to: target)
            let frames = try await computer.value
            switch offer.outcome {
            case .accepted:
                XCTAssertEqual(frames.map(\.typeName), ["hello", "share_call", "bye"], offer.name)
                XCTAssertEqual(report.calls.map(\.outcome.disposition), [.sent], offer.name)
                XCTAssertTrue(report.hasQuantumSafeLink, offer.name)
            case .refused(let byeCode):
                XCTAssertEqual(frames.map(\.typeName), ["bye"], offer.name)
                XCTAssertEqual(frames.last?.byeCode, byeCode, offer.name)
                XCTAssertEqual(report.calls.map(\.outcome.disposition), [.outbox], offer.name)
                XCTAssertFalse(report.hasQuantumSafeLink, offer.name)
                let written = await computerEnd.inbox.history.count
                XCTAssertEqual(written, 2, "\(offer.name): the handshake's first message and the goodbye")
            }
            let secondAddress = await spare.outbox.history
            XCTAssertEqual(secondAddress, [], offer.name)
        }
    }

    /// The computer's hello shows that it takes no shares. The phone has nothing
    /// to say then: no hello, and no goodbye either when something else in the
    /// computer's hello is wrong.
    func testAComputerWithoutSharesGetsNoFrame() async throws {
        let others = FedJSONValue.array([.string("mgmt-v1")])
        let cases: [(String, FedJSONValue?, FedJSONValue, Data)] = [
            ("a good offer", nil, others, Data()),
            ("a broken offer", .null, others, Data()),
            ("bytes behind an offer", nil, others, Data([0])),
            ("no list of features", nil, .null, Data()),
        ]
        for (name, link, features, behind) in cases {
            let directory = try directory(), log = LinkTestLog()
            let (phoneEnd, computerEnd) = LinkTestEnd.pair()
            let offer = try LinkTestOffer.make()
            let computer = Task {
                let computer = try await LinkTestComputer.accept(on: FedTCPRecordCarrier(stream: computerEnd), offer: offer)
                try await computer.sendBytes(computer.helloBytes(link: link, changes: ["features": features]) + behind)
            }
            let target = try await entry(at: directory, key: FedPublicTestSupport.responderPublicKey())
            let report = try await shareClient(at: directory, sockets: [phoneEnd], log: log).send([request()], to: target)
            try await computer.value
            XCTAssertEqual(report.calls.map(\.outcome.disposition), [.outbox], name)
            let written = await computerEnd.inbox.history.count
            XCTAssertEqual(written, 1, "\(name): only the handshake's first message")
        }
    }
}
