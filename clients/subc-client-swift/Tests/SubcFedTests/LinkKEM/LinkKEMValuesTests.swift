import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

/// Encapsulation makes its own randomness, so the recorded result stands in.
private struct RecordedKEM: FedLinkKEM {
    let expectedKey: Data
    let ciphertext: Data
    let sharedSecret: SymmetricKey

    func encapsulate(to encapsulationKey: Data) throws -> (ciphertext: Data, sharedSecret: SymmetricKey) {
        XCTAssertEqual(encapsulationKey, expectedKey)
        return (ciphertext, sharedSecret)
    }
}

final class LinkKEMValuesTests: XCTestCase {
    private func bytes(_ key: SymmetricKey) -> Data { key.withUnsafeBytes { Data($0) } }
    private func secret(_ data: Data) -> FedSecretBytes {
        var data = data
        return FedSecretBytes(taking: &data)
    }

    // MARK: - The published samples

    /// The digest of the list is written here, not computed, so changed samples
    /// can't pass by bringing a list of their own.
    func testTheSamplesAreThePublishedOnes() throws {
        let list = try Data(contentsOf: LinkSample.directory.appendingPathComponent("SHA256SUMS"))
        XCTAssertEqual(Data(SHA256.hash(data: list)).lowercaseHex,
                       "b7d104003637fd8d5b8ba7b8cb0c5d23f0c75f987455bc45c3bc3bf25d7a7600")
        var names: Set<String> = ["SHA256SUMS"]
        for line in String(decoding: list, as: UTF8.self).split(separator: "\n") {
            let fields = line.split(separator: " ")
            let name = String(try XCTUnwrap(fields.last))
            let data = try Data(contentsOf: LinkSample.directory.appendingPathComponent(name))
            XCTAssertEqual(Data(SHA256.hash(data: data)).lowercaseHex, String(fields[0]), name)
            names.insert(name)
        }
        XCTAssertEqual(names, ["README.md", "exchange.json", "members.json", "SHA256SUMS"])
        XCTAssertEqual(Set(try FileManager.default.contentsOfDirectory(atPath: LinkSample.directory.path)), names)
    }

    func testTheKeysComeFromTheRecordedInputs() throws {
        let sample = try LinkSample()
        let h = try sample.bytes("noise_handshake", "h_hex"), ss = try sample.bytes("dialer_ml_kem", "ss_hex")
        let acceptorRandom = try sample.bytes("acceptor_ml_kem", "r_A_hex"), dialerRandom = try sample.bytes("dialer_ml_kem", "r_D_hex")
        let ek = try sample.bytes("acceptor_ml_kem", "ek_hex"), ct = try sample.bytes("dialer_ml_kem", "ct_hex")
        let keys = FedLinkKeySchedule.derive(
            handshakeHash: h, sharedSecret: SymmetricKey(data: ss), acceptorRandom: secret(acceptorRandom),
            dialerRandom: secret(dialerRandom), encapsulationKey: ek, ciphertext: ct
        )
        XCTAssertEqual(bytes(keys.dialerToAcceptor), try sample.bytes("keys", "K_DA_hex"))
        XCTAssertEqual(bytes(keys.acceptorToDialer), try sample.bytes("keys", "K_AD_hex"))
        XCTAssertEqual(FedLinkKeySchedule.dialerToAcceptorLabel, try sample.text("keys", "label_K_DA"))
        XCTAssertEqual(FedLinkKeySchedule.acceptorToDialerLabel, try sample.text("keys", "label_K_AD"))

        // The library doesn't hand out the values in between. They are checked
        // here so that a difference shows where it starts.
        let mixed = HKDF<SHA256>.extract(inputKeyMaterial: SymmetricKey(data: ss + acceptorRandom + dialerRandom), salt: h)
        XCTAssertEqual(mixed.withUnsafeBytes { Data($0) }, try sample.bytes("keys", "PRK_hex"))
        XCTAssertEqual(Data(SHA256.hash(data: ek + ct)), try sample.bytes("keys", "t_hex"))
    }

    /// Encapsulating can't be replayed, so the phone's real result for the
    /// published `ek` is opened with the published private key instead. The
    /// recorded `ct` shows first that the test can do that.
    func testThePublishedPrivateKeyOpensThePhonesCiphertext() throws {
        guard let kem = FedSystemLinkKEM.ifAvailable else { throw XCTSkip("ML-KEM-768 needs macOS 26 and Swift 6.2") }
        let sample = try LinkSample()
        let ek = try sample.bytes("acceptor_ml_kem", "ek_hex")
        let privateKey = try sample.bytes("acceptor_ml_kem", "private_key_expanded_hex")
        XCTAssertEqual(ek, Data(privateKey[1_152..<2_336]))
        XCTAssertEqual(bytes(try LinkTestDecapsulation.sharedSecret(of: sample.bytes("dialer_ml_kem", "ct_hex"), privateKey: privateKey)),
                       try sample.bytes("dialer_ml_kem", "ss_hex"))

        let (ciphertext, sharedSecret) = try kem.encapsulate(to: ek)
        XCTAssertEqual(ciphertext.count, 1_088)
        XCTAssertEqual(bytes(try LinkTestDecapsulation.sharedSecret(of: ciphertext, privateKey: privateKey)), bytes(sharedSecret))
    }

    /// The recorded connection through the phone's own code, byte for byte:
    /// handshake, the computer's hello out of its Noise messages, the answer,
    /// the change of the keys and one call in each direction.
    func testTheRecordedConnectionByteForByte() async throws {
        let sample = try LinkSample()
        for recording in LinkSample.Recording.allCases {
            let records = try sample.records(recording)
            let hellos = records.filter(\.isHello), calls = records.filter { !$0.isHello }
            let messages = recording == .oneMessageForEachHello ? 1 : 3
            XCTAssertEqual([hellos.filter(\.fromDialer).count, hellos.filter { !$0.fromDialer }.count, calls.count], [messages, messages, 2])

            let (phoneEnd, _) = LinkTestEnd.pair()
            let (session, _) = try connect(sample, on: FedTCPRecordCarrier(stream: phoneEnd))
            let handshakeHash = await session.handshakeHash
            XCTAssertEqual(handshakeHash, try sample.bytes("noise_handshake", "h_hex"))
            // Everything of the computer is here at once and in small pieces, so
            // the carrier has its first message under the new key before the
            // phone has that key.
            let incoming = Data(records.filter { !$0.fromDialer }.map(\.wire).joined())
            for start in stride(from: 0, to: incoming.count, by: 97) {
                try await phoneEnd.inbox.push(Data(incoming[start..<min(start + 97, incoming.count)]))
            }

            var reader = FedPeerHelloReader()
            var first: FedPeerFirstFrame?
            while first == nil {
                let nonce = await session.nextReceiveNonce
                XCTAssertEqual(hellos.first { !$0.fromDialer && $0.nonce == nonce }?.key, .noise)
                var message = try await session.receiveTransportPayload()
                first = try reader.append(&message)
            }
            let peer = try XCTUnwrap(first)
            XCTAssertEqual(peer.frame, FedFrame(header: try sample.hello("acceptor_hello")))
            XCTAssertEqual(peer.bytesBehind, Data())
            let answer = try await recordedLink(sample).answer(to: peer, enabled: true, on: FedNoiseSessionByteTransport(session: session)).answer
            let exchange = try XCTUnwrap(answer)
            XCTAssertEqual(bytes(exchange.keys.dialerToAcceptor), try sample.bytes("keys", "K_DA_hex"))
            XCTAssertEqual(bytes(exchange.keys.acceptorToDialer), try sample.bytes("keys", "K_AD_hex"))

            // Our own encoding has the same content. The order of the members
            // is free, and ours differs, so the recorded bytes go out.
            let recorded = try sample.hello("dialer_hello")
            XCTAssertEqual(try FedFrameCodec.decode(Data(hellos.filter(\.fromDialer).map(\.plaintext).joined())), FedFrame(header: recorded))
            var plainFields = recorded.dictionary
            plainFields["link_kem"] = nil
            let encoded = try exchange.encode(FedFrame(header: FedJSONObject(plainFields))).withUnsafeBytes { Data($0) }
            XCTAssertEqual(try FedFrameCodec.decode(encoded).header, recorded)
            let parts = hellos.filter(\.fromDialer)
            for part in parts.dropLast() { try await session.sendTransportPayload(part.plaintext) }
            try await exchange.transport.sendHello(secret(try XCTUnwrap(parts.last).plaintext), thenChangingKeysTo: exchange.keys)

            for call in calls {
                XCTAssertEqual(call.key, call.fromDialer ? .dialerToAcceptor : .acceptorToDialer)
                XCTAssertEqual(call.nonce, UInt64(messages), "the counters go on")
                let counter = await call.fromDialer ? session.nextSendNonce : session.nextReceiveNonce
                XCTAssertEqual(counter, call.nonce)
                if call.fromDialer {
                    try await session.sendTransportPayload(call.plaintext)
                } else {
                    let received = try await session.receiveTransportPayload()
                    XCTAssertEqual(received, call.plaintext)
                }
            }
            let written = await phoneEnd.outbox.history
            XCTAssertEqual(written, records.filter(\.fromDialer).map(\.wire))
        }
    }

    /// The same computer in front of the app's whole session. What the phone
    /// sends is opened with the published keys, not with keys of the phone.
    func testTheAppsSessionAnswersTheRecordedComputer() async throws {
        let sample = try LinkSample()
        for recording in LinkSample.Recording.allCases {
            let hello = try sample.records(recording).filter { $0.isHello && !$0.fromDialer }
            let (phoneEnd, _) = LinkTestEnd.pair()
            let (session, noiseKeys) = try connect(sample, on: FedTCPRecordCarrier(stream: phoneEnd))
            var deps = FedSessionEngine.Dependencies(
                transport: FedNoiseSessionByteTransport(session: session), store: FedMemoryStateStore(),
                clock: SystemFedMonotonicClock(), localPublicKey: try sample.bytes("noise_handshake", "dialer_static_public_hex"),
                responderStaticPublicKey: try sample.bytes("noise_handshake", "acceptor_static_public_hex"),
                helloPolicy: try FedHelloPolicy(deviceName: "sample dialer", features: ["mgmt-v1", "effects-v1"]),
                connectionAttemptID: String(repeating: "a", count: 32)
            )
            deps.link = try recordedLink(sample)
            let engine = FedSessionEngine(deps: deps)
            let establishing: Task<Void, Error> = Task { try await engine.establish() }
            for part in hello { try await phoneEnd.inbox.push(part.wire) }
            let catalog = try FedFrameCodec.encode(FedFrame(type: "catalog", fields: ["generation": .integer(1)], body: LinkTestComputer.catalog))
            // The phone's catalog shows that it has changed its keys.
            try await linkTestWait { await phoneEnd.outbox.history.count == 2 }
            let sealed = try FedNoiseChaChaPoly.seal(catalog, key: SymmetricKey(data: sample.bytes("keys", "K_AD_hex")),
                                                     nonce: UInt64(hello.count), authenticatedData: Data())
            try await phoneEnd.inbox.push(withUnsafeBytes(of: UInt32(sealed.count).littleEndian) { Data($0) } + sealed)
            try await establishing.value
            let protected = await engine.hasQuantumSafeLink
            XCTAssertTrue(protected)

            var outer = FedTCPRecordDecoder()
            let messages = try outer.append(Data(await phoneEnd.outbox.history.joined()))
            XCTAssertEqual(messages.count, 2)
            let sent = try FedFrameCodec.decode(FedNoiseChaChaPoly.open(messages[0], key: noiseKeys.sendKey, nonce: 0, authenticatedData: Data()))
            var expected = try sample.hello("dialer_hello").dictionary
            // These belong to the phone and its attempt, not to the exchange.
            for own in ["incarnation", "ledger_epoch", "connection_attempt_id"] { expected[own] = sent.header[own] }
            XCTAssertEqual(sent.header, FedJSONObject(expected))
            let next = try FedNoiseChaChaPoly.open(messages[1], key: sample.bytes("keys", "K_DA_hex"), nonce: 1, authenticatedData: Data())
            XCTAssertEqual(try FedFrameCodec.decode(next, negotiationComplete: true).typeName, "catalog")
            await engine.disconnect()
        }
    }

    /// The recorded handshake through the library's own initiator.
    private func connect(_ sample: LinkSample, on carrier: any FedNoiseMessageCarrier) throws
        -> (session: FedNoiseRecordSession, keys: FedNoiseTransportMaterial) {
        let group = "noise_handshake"
        XCTAssertEqual(FedNoiseIKInitiator.protocolName, try sample.text(group, "pattern"))
        XCTAssertEqual(FedNoiseIKInitiator.prologue, Data(try sample.text(group, "prologue").utf8))
        let dialer = try FedNoiseKeyPair(privateKey: sample.bytes(group, "dialer_static_private_hex"))
        XCTAssertEqual(dialer.publicKey, try sample.bytes(group, "dialer_static_public_hex"))
        let acceptor = try FedNoiseKeyPair(privateKey: sample.bytes(group, "acceptor_static_private_hex"))
        XCTAssertEqual(acceptor.publicKey, try sample.bytes(group, "acceptor_static_public_hex"))
        let initiator = try FedNoiseIKInitiator(staticKey: dialer, pinnedResponderStatic: acceptor.publicKey)
        let message1 = try initiator.writeMessage1(using: FedFixedNoiseEntropy(try sample.bytes(group, "dialer_ephemeral_private_hex")))
        XCTAssertEqual(message1, try sample.bytes(group, "message_1_hex"))
        let result = try initiator.readMessage2(sample.bytes(group, "message_2_hex"))
        let keys = try result.takeTransportMaterial()
        return (try FedNoiseRecordSession(transportMaterial: keys, carrier: carrier, handshakeHash: result.handshakeHash), keys)
    }

    private func recordedLink(_ sample: LinkSample) throws -> FedLinkSupport {
        FedLinkSupport(
            kem: RecordedKEM(expectedKey: try sample.bytes("acceptor_ml_kem", "ek_hex"), ciphertext: try sample.bytes("dialer_ml_kem", "ct_hex"),
                             sharedSecret: SymmetricKey(data: try sample.bytes("dialer_ml_kem", "ss_hex"))),
            entropy: FedFixedNoiseEntropy(try sample.bytes("dialer_ml_kem", "r_D_hex")), log: { _ in })
    }

    // MARK: - Our own encoding

    func testSecretTextHasOneSpelling() throws {
        for count in 0...33 {
            let data = Data((0..<count).map { UInt8(truncatingIfNeeded: $0 &* 37 &+ 201) })
            let text = LinkTestOffer.text(data)
            XCTAssertEqual(FedSecretBase64URL.textLength(byteCount: count), text.utf8.count)
            XCTAssertEqual(FedSecretBase64URL.decode(text, count: count)?.withUnsafeBytes { Data($0) }, data)
            var written = Data(count: text.utf8.count)
            written.withUnsafeMutableBytes { FedSecretBase64URL.encode(secret(data), into: $0) }
            XCTAssertEqual(written, Data(text.utf8))
        }
        // 32 bytes leave two unused bits in the last character.
        let text = LinkTestOffer.text(Data(repeating: 0, count: 32))
        for wrong in [text + "=", String(text.dropLast()), text + "A", String(text.dropLast()) + "B",
                      String(text.dropLast()) + "+", String(text.dropLast()) + "é", " " + text.dropFirst()] {
            XCTAssertNil(FedSecretBase64URL.decode(wrong, count: 32), wrong)
        }
    }

    /// The hello's random value is written over a stand-in. A device name that
    /// looks like the stand-in must stay what it is.
    func testTheRandomValueReplacesOnlyItsStandIn() throws {
        let random = Data(repeating: 0xA7, count: 32)
        let name = #""r":""# + String(repeating: "_", count: 43) + "\""
        let hello = FedHelloCodec.buildLocalHello(policy: try FedHelloPolicy(deviceName: name),
            incarnation: LinkTestComputer.incarnation, ledgerEpoch: "e", connectionAttemptID: nil)
        let zero = SymmetricKey(data: Data(count: 32))
        let session = try FedNoiseRecordSession(
            transportMaterial: .init(sendKey: Data(count: 32), receiveKey: Data(count: 32)),
            carrier: LinkTestEnd.pair().phone)
        let answer = FedLinkAnswer(keys: .init(dialerToAcceptor: zero, acceptorToDialer: zero),
                                   ciphertext: Data(repeating: 1, count: 1_088), random: secret(random),
                                   transport: FedNoiseSessionByteTransport(session: session))
        let sent = try FedFrameCodec.decode(try answer.encode(hello).withUnsafeBytes { Data($0) })
        XCTAssertEqual(sent.header["device_name"], .string(name))
        XCTAssertEqual(sent.header["link_kem"], .object([
            "ct": .string(LinkTestOffer.text(Data(repeating: 1, count: 1_088))), "r": .string(LinkTestOffer.text(random)),
        ]))
    }
}
