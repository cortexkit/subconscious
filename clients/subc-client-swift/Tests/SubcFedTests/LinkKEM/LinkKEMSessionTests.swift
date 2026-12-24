import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

private struct NoRandomNumbers: FedNoiseEntropy {
    func randomBytes(count: Int) throws -> Data { throw FedNoiseError.invalidMessage }
}

/// Encapsulates correctly and then damages the ciphertext on its way.
private struct DamagingKEM: FedLinkKEM {
    let base: any FedLinkKEM
    func encapsulate(to encapsulationKey: Data) throws -> (ciphertext: Data, sharedSecret: SymmetricKey) {
        var result = try base.encapsulate(to: encapsulationKey)
        result.ciphertext[result.ciphertext.startIndex + 500] ^= 0x01
        return result
    }
}

/// The phone's engine against a computer that is written from the wire contract.
final class LinkKEMSessionTests: XCTestCase {
    // MARK: - The order of the hellos

    /// A computer of today sends its hello behind the handshake without waiting,
    /// and offers nothing. The phone reads that hello completely before it sends
    /// its own, and then sends its first frame without reading anything more.
    func testTheComputersHelloGoesFirstAlsoWithAComputerOfToday() async throws {
        let (phone, computer) = try await LinkTestPhone.connected(to: nil)
        let establishing = phone.establishing()
        try await computer.sendBytes(computer.helloBytes())
        let hello = try await computer.next()
        let catalog = try await computer.next()
        XCTAssertEqual([hello, catalog].map(\.typeName), ["hello", "catalog"])
        XCTAssertNil(hello.header["link_kem"])
        try await computer.sendCatalog()
        try await establishing.value

        let steps = await phone.trace.steps
        XCTAssertEqual(steps, [.asked, .got, .sent, .sent, .asked, .got])
        let protected = await phone.engine.hasQuantumSafeLink
        XCTAssertFalse(protected)
        XCTAssertEqual(phone.log.lines, [
            "Hello of an ordinary session, without the quantum-safe exchange: the computer didn't offer it",
        ])
    }

    /// The exchange costs no round trip: the phone's hello and the frame behind
    /// it leave without a further read, and that frame is already under the new
    /// key, in a Noise message of its own.
    func testTheFirstFrameLeavesWithTheHelloUnderTheNewKey() async throws {
        let provider = FakeAppAttestProvider(assertionResult: .success(Data("assertion".utf8)))
        let (phone, computer) = try await LinkTestPhone.connected(to: .make(), provider: provider)
        let establishing = phone.establishing()
        let hello = try await computer.exchangeHellos()
        let assertion = try await computer.next()
        XCTAssertEqual(assertion.typeName, "session_assertion")
        let catalog = try await computer.next()
        XCTAssertEqual(catalog.typeName, "catalog")
        try await computer.sendCatalog()
        try await establishing.value

        let steps = await phone.trace.steps
        XCTAssertEqual(steps, [.asked, .got, .sent, .sent, .sent, .asked, .got])
        // The proof of the session stays on the hash of the handshake.
        XCTAssertEqual(provider.recordedAssertionCalls(),
                       [FedAppAttestCodec.sessionClientDataHash(handshakeHash: computer.handshakeHash)])
        // The counters go on behind the change of the keys.
        let sent = await phone.session.nextSendNonce, received = await phone.session.nextReceiveNonce
        XCTAssertEqual(sent, 3)
        XCTAssertEqual(received, 2)
        let protected = await phone.engine.hasQuantumSafeLink
        XCTAssertTrue(protected)
        XCTAssertEqual(phone.log.lines, ["Hello of an ordinary session, with the quantum-safe exchange"])
        await phone.assertNothingSecret(computer, answer: hello)
    }

    // MARK: - What the exchange protects

    /// Somebody records the connection and breaks X25519 later. He reads both
    /// hellos, and nothing behind them.
    func testTheNoiseKeysAloneDontReadTheFirstCall() async throws {
        let (phone, computer) = try await LinkTestPhone.connected(to: .make())
        let establishing = phone.establishing()
        _ = try await computer.exchangeHellos()
        _ = try await computer.next()
        try await computer.sendCatalog()
        try await establishing.value
        let calling = Task { [engine = phone.engine] in
            try await engine.admitManagementCall(moduleID: "sample", method: "read", params: [:],
                                                 policy: FedAdmissionPolicySnapshot(defaultDeadlineMs: 60_000))
        }
        let call = try await computer.next()
        XCTAssertEqual(call.typeName, "call")
        try await computer.answer(call, body: Data("the answer".utf8))
        _ = try await calling.value

        // Without the handshake's two messages.
        let fromPhone = await Array(phone.end.outbox.history.dropFirst())
        let fromComputer = await Array(phone.end.inbox.history.dropFirst())
        XCTAssertEqual([fromPhone.count, fromComputer.count], [3, 3])
        let newKeys = try XCTUnwrap(computer.newKeys)
        for (messages, noiseKey, newKey) in [
            (fromPhone, computer.noiseKeys.receiveKey, newKeys.fromPhone),
            (fromComputer, computer.noiseKeys.sendKey, newKeys.toPhone),
        ] {
            func read(_ index: Int, _ key: SymmetricKey) throws -> Data {
                try FedNoiseChaChaPoly.open(messages[index], key: key, nonce: UInt64(index), authenticatedData: Data())
            }
            let hello = try read(0, SymmetricKey(data: noiseKey))
            XCTAssertEqual(try FedFrameCodec.decode(hello).typeName, "hello")
            for index in 1..<messages.count {
                XCTAssertThrowsError(try read(index, SymmetricKey(data: noiseKey))) {
                    XCTAssertEqual($0 as? FedNoiseError, .authenticationFailed)
                }
                XCTAssertFalse(try read(index, newKey).isEmpty, "the message is readable with the right key")
            }
        }
        await phone.engine.disconnect()
    }

    /// Two sessions, as in a rotation, each with an exchange of its own.
    func testEverySessionHasItsOwnExchange() async throws {
        var answers: [FedJSONValue] = []
        var keys: [Data] = []
        for _ in 0..<2 {
            let (phone, computer) = try await LinkTestPhone.connected(to: .make())
            let establishing = phone.establishing()
            let hello = try await computer.exchangeHellos()
            answers.append(try XCTUnwrap(hello.header["link_kem"]))
            _ = try await computer.next()
            try await computer.sendCatalog()
            try await establishing.value
            keys.append(try XCTUnwrap(computer.newKeys).fromPhone.withUnsafeBytes { Data($0) })
            await phone.engine.disconnect()
        }
        XCTAssertNotEqual(answers[0], answers[1])
        XCTAssertNotEqual(keys[0], keys[1])
    }

    // MARK: - The computer's hello on the wire

    func testAHelloInSeveralNoiseMessages() async throws {
        for cuts in [[1], [3, 4, 9], [700], [600, 1_200, 1_500]] {
            let (phone, computer) = try await LinkTestPhone.connected(to: .make())
            let establishing = phone.establishing()
            try await computer.sendBytes(computer.helloBytes(), cutAt: cuts)
            try await computer.takeAnswer(from: try await computer.next())
            _ = try await computer.next()
            try await computer.sendCatalog()
            try await establishing.value
            let protected = await phone.engine.hasQuantumSafeLink
            XCTAssertTrue(protected)
            let steps = await phone.trace.steps
            let reads = Array(repeating: [LinkTestTrace.Step.asked, .got], count: cuts.count + 1).flatMap { $0 }
            XCTAssertEqual(Array(steps.prefix(reads.count + 2)), reads + [.sent, .sent],
                           "our hello waits for the end of the computer's")
            await phone.engine.disconnect()
        }
    }

    /// The keys change at the end of a hello with an offer, so nothing may stand
    /// behind it in the same Noise message, not even part of a frame.
    func testBytesBehindAHelloWithAnOffer() async throws {
        let catalog = try FedFrameCodec.encode(FedFrame(type: "catalog", fields: ["generation": .integer(1)],
                                                        body: LinkTestComputer.catalog))
        for (behind, cuts) in [(Data([0]), []), (catalog, []), (Data(catalog.prefix(7)), [900])] {
            try await assertRefused("fed_protocol_violation") { try $0.sendingHello($0.helloBytes() + behind, cutAt: cuts) }
        }
    }

    /// A computer without the exchange may send more behind its hello. It isn't lost.
    func testBytesBehindAHelloWithoutAnOffer() async throws {
        let (phone, computer) = try await LinkTestPhone.connected(to: nil)
        let establishing = phone.establishing()
        let catalog = try FedFrameCodec.encode(FedFrame(type: "catalog", fields: ["generation": .integer(1)],
                                                        body: LinkTestComputer.catalog))
        try await computer.sendBytes(computer.helloBytes() + catalog)
        try await establishing.value
        let phase = await phone.engine.currentPhase
        XCTAssertEqual(phase, .ready)
    }

    // MARK: - When something is wrong

    /// Every broken offer ends the session. The phone says why in the place of
    /// its hello, under the handshake's key, and never goes on without the exchange.
    func testEveryMalformedOffer() async throws {
        let offer = try LinkTestOffer.make()
        let key = offer.encapsulationKey, random = offer.random
        let keyText = FedJSONValue.string(LinkTestOffer.text(key))
        let randomText = LinkTestOffer.text(random)
        // The key holds 768 numbers of 12 bits, all below 3329. These are 4095.
        let outOfRange = Data([0xff, 0xff, 0xff]) + key.dropFirst(3)
        // Two bits of the last character carry nothing and must be 0.
        let lastBits = String(randomText.dropLast()) + String(try XCTUnwrap(
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_".drop { $0 != randomText.last }.dropFirst().first))
        let malformed: [(String, FedJSONValue)] = [
            ("null", .null),
            ("not an object", .string("offer")),
            ("a list", .array([keyText, .string(randomText)])),
            ("empty", .object([:])),
            ("no key", .object(["r": .string(randomText)])),
            ("no random value", .object(["ek": keyText])),
            ("a key of null", .object(["ek": .null, "r": .string(randomText)])),
            ("a random value of null", .object(["ek": keyText, "r": .null])),
            ("a number", .object(["ek": keyText, "r": .integer(7)])),
            ("a short key", LinkTestOffer.member(key: Data(key.dropLast()), random: random)),
            ("a long key", LinkTestOffer.member(key: key + [0], random: random)),
            ("a short random value", LinkTestOffer.member(key: key, random: Data(random.dropLast()))),
            ("a long random value", LinkTestOffer.member(key: key, random: random + [0])),
            ("padding", .object(["ek": keyText, "r": .string(randomText + "=")])),
            ("ordinary base64", .object(["ek": keyText, "r": .string("+/" + String(randomText.dropFirst(2)))])),
            ("a second spelling", .object(["ek": keyText, "r": .string(lastBits)])),
            ("the dialer's member", .object(["ct": keyText, "r": .string(randomText)])),
            ("the dialer's member as well", .object(["ek": keyText, "ct": keyText, "r": .string(randomText)])),
            ("a key that isn't one", LinkTestOffer.member(key: outOfRange, random: random)),
        ]
        for (name, member) in malformed {
            try await assertRefused("fed_limits_unsupported", name, offer: offer) {
                try $0.sendingHello($0.helloBytes(link: member))
            }
        }
    }

    /// Members that we don't know inside the offer are for a later version.
    func testUnknownMembersInTheOfferAreIgnored() async throws {
        let offer = try LinkTestOffer.make()
        let (phone, computer) = try await LinkTestPhone.connected(to: offer)
        guard case .object(let member) = offer.member else { return XCTFail("the offer is an object") }
        let extended = FedJSONValue.object(FedJSONObject(member.dictionary.merging(["later": .integer(1)]) { $1 }))
        let establishing = phone.establishing()
        try await computer.sendBytes(computer.helloBytes(link: extended))
        try await computer.takeAnswer(from: try await computer.next())
        _ = try await computer.next()
        try await computer.sendCatalog()
        try await establishing.value
        let protected = await phone.engine.hasQuantumSafeLink
        XCTAssertTrue(protected)
    }

    func testAHelloThatCantBeRead() async throws {
        let catalog = FedFrame(type: "catalog", fields: ["generation": .integer(1)], body: LinkTestComputer.catalog)
        try await assertRefused("fed_protocol_violation", "no JSON") { _ in
            LinkTestComputer.frameBytes(Data(#"{"type":"hello""#.utf8))
        }
        try await assertRefused("fed_protocol_violation", "another frame first") { _ in try FedFrameCodec.encode(catalog) }
        try await assertRefused("fed_protocol_violation", "a header without end") { _ in Data([0xff, 0xff, 0xff, 0xff]) }
    }

    func testNoRandomNumbers() async throws {
        try await assertRefused("fed_internal", entropy: NoRandomNumbers()) { try $0.helloBytes() }
    }

    /// The hello can be read and holds something that we don't accept. Then our
    /// own hello goes first, with the answer, and the goodbye is under the new key.
    func testAHelloWithOtherLimitsStillGetsTheAnswerFirst() async throws {
        let cases: [([String: FedJSONValue], String, @Sendable (any Error) -> Bool)] = [
            (["versions": .array([.integer(2)])], "fed_version_unsupported",
             { $0 as? FedFailure == .noCommonVersion(older: .us) }),
            (["max_body_bytes": .integer(1)], "fed_limits_unsupported",
             { $0 as? FedFrameError == .invalidHeaderField(type: "hello", field: "max_body_bytes") }),
            (["machine_id": .string("short")], "fed_limits_unsupported",
             { $0 as? FedFailure == .protocolViolation(byeCode: "fed_limits_unsupported") }),
        ]
        for offers in [true, false] {
            for (changes, code, isExpected) in cases {
                let (phone, computer) = try await LinkTestPhone.connected(to: offers ? .make() : nil)
                let establishing = phone.establishing()
                try await computer.sendBytes(computer.helloBytes(changes: changes))
                let hello = try await computer.next()
                XCTAssertEqual(hello.typeName, "hello")
                if offers { try await computer.takeAnswer(from: hello) }
                let bye = try await computer.next()
                XCTAssertEqual(bye.typeName, "bye", code)
                XCTAssertEqual(bye.byeCode, code)
                let error = await phone.failure(of: establishing)
                XCTAssertTrue(isExpected(error), "\(code): \(error)")
                await phone.assertNothingSecret(computer, error: error, answer: hello)
            }
        }
    }

    /// The computer changes its keys before it checks anything else in our
    /// hello. So its refusal is under the new key, and the phone can read it.
    func testTheComputerRefusesRightAfterTheHellos() async throws {
        let (phone, computer) = try await LinkTestPhone.connected(to: .make())
        let establishing = phone.establishing()
        _ = try await computer.exchangeHellos()
        try await computer.send(FedFrame(type: "bye", fields: ["code": .string("fed_duplicate_session")]))
        let error = await phone.failure(of: establishing)
        // The refusal was read as a frame. Under a wrong key it would be a
        // failed authentication instead.
        XCTAssertEqual(error as? FedFailure, .protocolViolation(byeCode: "fed_duplicate_session"))
        let received = await phone.session.nextReceiveNonce
        XCTAssertEqual(received, 2)
    }

    /// Whatever moment the computer chooses for its goodbye, the app gets the
    /// same reason, so that it can tell the person what happened.
    func testAGoodbyeWhileTheSessionOpensKeepsItsReason() async throws {
        for (code, expected) in [
            ("fed_tombstoned", FedFailure.protocolViolation(byeCode: "fed_tombstoned")),
            ("fed_version_unsupported", .noCommonVersion(older: .unknown)),
            ("fed_shutdown", .disconnected),
        ] {
            for behindTheHellos in [false, true] {
                let (phone, computer) = try await LinkTestPhone.connected(to: .make())
                let establishing = phone.establishing()
                if behindTheHellos { _ = try await computer.exchangeHellos() }
                try await computer.send(FedFrame(type: "bye", fields: ["code": .string(code)]))
                let error = await phone.failure(of: establishing)
                XCTAssertEqual(error as? FedFailure, expected, "\(code), \(behindTheHellos)")
            }
        }
    }

    /// ML-KEM doesn't report a damaged ciphertext, it returns another secret.
    /// The next message in either direction doesn't open, and the session ends.
    func testADamagedCiphertextEndsTheSessionAtTheNextMessage() async throws {
        guard let kem = FedSystemLinkKEM.ifAvailable else { throw XCTSkip("ML-KEM-768 needs macOS 26") }
        let (phone, computer) = try await LinkTestPhone.connected(to: .make(), kem: DamagingKEM(base: kem))
        let establishing = phone.establishing()
        _ = try await computer.exchangeHellos()
        try await computer.sendCatalog()
        do {
            _ = try await computer.next()
            XCTFail("the computer must not be able to read the phone's first frame")
        } catch {
            XCTAssertEqual(error as? FedNoiseError, .authenticationFailed)
        }
        let error = await phone.failure(of: establishing)
        let closed = await phone.session.isClosed
        XCTAssertTrue(closed)
        XCTAssertTrue(error is FedNoiseError || error is FedCarrierError, "\(error)")
    }

    /// The same from the phone's side alone, while its connection still stands.
    func testThePhoneEndsTheSessionAtAMessageUnderAnotherKey() async throws {
        let (phone, computer) = try await LinkTestPhone.connected(to: .make())
        let establishing = phone.establishing()
        let hello = try await { try await computer.sendBytes(computer.helloBytes()); return try await computer.next() }()
        XCTAssertNotNil(hello.header["link_kem"])
        // The computer goes on under the handshake's key.
        try await computer.sendCatalog()
        let error = await phone.failure(of: establishing)
        XCTAssertEqual(error as? FedNoiseError, .authenticationFailed)
        let closed = await phone.session.isClosed
        XCTAssertTrue(closed)
    }

    // MARK: - Readers that are too early

    /// A computer that opens the message behind the phone's hello before it has
    /// changed its keys can't read it, and its session is over.
    func testAReaderThatOpensTheNextMessageBeforeItChangesTheKeys() async throws {
        let (phone, computer) = try await LinkTestPhone.connected(to: .make())
        let establishing = phone.establishing()
        try await computer.sendBytes(computer.helloBytes())
        let hello = try await computer.next()
        do {
            _ = try await computer.next()
            XCTFail("the frame behind the hello must be under the new key")
        } catch {
            XCTAssertEqual(error as? FedNoiseError, .authenticationFailed)
        }
        XCTAssertNotNil(hello.header["link_kem"])
        _ = await phone.failure(of: establishing)
    }

    /// While the phone's hello is being written, a read waits. If it took the
    /// computer's next message then, it would open it with the old key.
    func testAReadDuringTheHelloWaitsForTheNewKeys() async throws {
        let (toPhone, toComputer) = (LinkTestQueue(), LinkTestQueue())
        let old = Data(repeating: 1, count: 32)
        let keys = FedLinkKeys(dialerToAcceptor: SymmetricKey(data: Data(repeating: 2, count: 32)),
                               acceptorToDialer: SymmetricKey(data: Data(repeating: 3, count: 32)))
        let session = try FedNoiseRecordSession(transportMaterial: .init(sendKey: old, receiveKey: old),
                                                carrier: LinkTestEnd(inbox: toPhone, outbox: toComputer))
        await toComputer.hold()
        var hello = Data("hello".utf8)
        let secret = FedSecretBytes(taking: &hello)
        let sending = Task { try await session.sendTransportPayload(secret, thenChangingKeysTo: keys) }
        try await linkTestWait { await toComputer.heldWrites == 1 }
        // The message is already here when the read starts.
        try await toPhone.push(FedNoiseChaChaPoly.seal(Data("next".utf8), key: keys.acceptorToDialer, nonce: 0, authenticatedData: Data()))
        let reading = Task { try await session.receiveTransportPayload() }
        for _ in 0..<200 { await Task.yield() }
        let taken = await toPhone.isDrained
        XCTAssertFalse(taken, "the read must not take the message before the keys have changed")
        await toComputer.release()
        try await sending.value
        let received = try await reading.value
        XCTAssertEqual(received, Data("next".utf8))
        // And a read that already waits is a mistake of the caller.
        let early = Task { try await session.receiveTransportPayload() }
        for _ in 0..<200 { await Task.yield() }
        do {
            try await session.sendTransportPayload(secret, thenChangingKeysTo: keys)
            XCTFail("a pending read could open a message with either key")
        } catch {
            XCTAssertEqual(error as? FedNoiseError, .handshakeState)
        }
        _ = try? await early.value
    }

    // MARK: - Without the exchange

    /// The computer offers and this side doesn't take part, because its system
    /// can't or because the app switched it off. Both go on as before.
    func testAnOldSystemAndASwitchedOffAppDontAnswer() async throws {
        let offer = LinkTestOffer(encapsulationKey: Data(repeating: 1, count: 1_184), random: Data(repeating: 2, count: 32),
                                  decapsulate: { _ in throw FedFailure.disconnected })
        let cases: [((any FedLinkKEM)?, Bool, String)] = [
            (nil, true, "this system can't do it"),
            (NoKEM(), false, "it's switched off in this app"),
        ]
        for (kem, switchedOn, reason) in cases {
            let (phone, computer) = try await LinkTestPhone.connected(to: offer, kem: kem, switchedOn: switchedOn)
            let establishing = phone.establishing()
            let hello = try await computer.exchangeHellos()
            XCTAssertNil(hello.header["link_kem"], reason)
            _ = try await computer.next()
            try await computer.sendCatalog()
            try await establishing.value
            let protected = await phone.engine.hasQuantumSafeLink
            XCTAssertFalse(protected)
            XCTAssertEqual(phone.log.lines, ["Hello of an ordinary session, without the quantum-safe exchange: \(reason)"])
            await phone.engine.disconnect()
        }
    }

    private struct NoKEM: FedLinkKEM {
        func encapsulate(to encapsulationKey: Data) throws -> (ciphertext: Data, sharedSecret: SymmetricKey) {
            XCTFail("a side that doesn't take part must not encapsulate")
            throw FedFailure.disconnected
        }
    }

    // MARK: - Helpers

    /// The phone's only message is a `bye` with `code` under the handshake's
    /// key, and its session ends.
    private func assertRefused(
        _ code: String, _ name: String = "", offer: LinkTestOffer? = nil,
        entropy: any FedNoiseEntropy = SystemFedNoiseEntropy(), file: StaticString = #filePath, line: UInt = #line,
        _ hello: (LinkTestComputer) throws -> LinkTestHello
    ) async throws {
        let (phone, computer) = try await LinkTestPhone.connected(to: offer ?? .make(), entropy: entropy)
        let establishing = phone.establishing()
        let bytes = try hello(computer)
        try await computer.sendBytes(bytes.bytes, cutAt: bytes.cuts)
        let error = await phone.failure(of: establishing, file: file, line: line)
        // It is decrypted with the keys of the handshake: this computer never
        // changed its own.
        let bye = try await computer.next()
        XCTAssertEqual(bye.typeName, "bye", name, file: file, line: line)
        XCTAssertEqual(bye.byeCode, code, name, file: file, line: line)
        let written = await phone.trace.steps.filter { $0 == .sent }.count
        XCTAssertEqual(written, 1, name, file: file, line: line)
        let protected = await phone.engine.hasQuantumSafeLink
        let phase = await phone.engine.currentPhase
        XCTAssertFalse(protected, name, file: file, line: line)
        XCTAssertEqual(phase, .closed, name, file: file, line: line)
        XCTAssertEqual(phone.log.lines, ["Refused the computer's hello of an ordinary session: \(code)"], file: file, line: line)
        await phone.assertNothingSecret(computer, error: error, file: file, line: line)
        await phone.session.close()
    }

    private func assertRefused(
        _ code: String, _ name: String = "", entropy: any FedNoiseEntropy = SystemFedNoiseEntropy(),
        file: StaticString = #filePath, line: UInt = #line, _ hello: (LinkTestComputer) throws -> Data
    ) async throws {
        try await assertRefused(code, name, offer: nil, entropy: entropy, file: file, line: line) {
            LinkTestHello(bytes: try hello($0), cuts: [])
        }
    }
}

struct LinkTestHello {
    let bytes: Data
    let cuts: [Int]
}

extension LinkTestComputer {
    func sendingHello(_ bytes: Data, cutAt cuts: [Int] = []) -> LinkTestHello { LinkTestHello(bytes: bytes, cuts: cuts) }
}

/// Polls until `condition` holds, for at most ten seconds.
func linkTestWait(until condition: () async throws -> Bool) async throws {
    let end = DispatchTime.now().uptimeNanoseconds + 10_000_000_000
    while try await !condition() {
        guard DispatchTime.now().uptimeNanoseconds < end else { throw FedTestTimeout() }
        try await Task.sleep(nanoseconds: 1_000_000)
    }
}
