import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

/// Replays the recorded exchange in `Fixtures/link-kem-v1`. The values there are
/// made without this library (`generate.py`), so they can show a mistake in it.
///
/// Another set of samples replaces ours by replacing the folder. Only
/// `LinkSample` knows how the values are named.
struct LinkSample {
    static let directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent()
        .appendingPathComponent("Fixtures/link-kem-v1")

    struct Record {
        enum Key: String { case noise, dialerToAcceptor = "K_DA", acceptorToDialer = "K_AD" }
        let fromDialer: Bool
        let key: Key
        let nonce: UInt64
        let plaintext: Data
        let ciphertext: Data
    }

    let values: FedJSONObject

    init() throws {
        values = try FedJSONObject(jsonData: Data(contentsOf: Self.directory.appendingPathComponent("exchange.json")))
    }

    func bytes(_ group: String, _ name: String) throws -> Data {
        guard case .object(let object) = values[group], case .string(let text) = object[name] else {
            throw missingValue("\(group).\(name)")
        }
        return try Data(hex: text)
    }

    func records() throws -> [Record] {
        guard case .array(let rows) = values["records"] else { throw missingValue("records") }
        return try rows.map { row in
            guard case .object(let row) = row, case .string(let sender) = row["from"], case .string(let key) = row["key"],
                  let key = Record.Key(rawValue: key), case .integer(let nonce) = row["nonce"],
                  case .string(let plaintext) = row["plaintext"], case .string(let ciphertext) = row["ciphertext"]
            else { throw missingValue("record") }
            return try Record(fromDialer: sender == "dialer", key: key, nonce: nonce,
                              plaintext: Data(hex: plaintext), ciphertext: Data(hex: ciphertext))
        }
    }
}

private func missingValue(_ name: String) -> any Error {
    NSError(domain: "LinkSample", code: 1, userInfo: [NSLocalizedDescriptionKey: "no value \(name)"])
}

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

private struct ReplayCarrier: FedNoiseMessageCarrier {
    let inbox: LinkTestQueue
    let outbox: LinkTestQueue
    func sendNoiseMessage(_ message: Data) async throws { try await outbox.push(message) }
    func receiveNoiseMessage() async throws -> Data { try await inbox.pop() }
    func close() async { await inbox.close() }
}

final class LinkKEMValuesTests: XCTestCase {
    private func bytes(_ key: SymmetricKey) -> Data { key.withUnsafeBytes { Data($0) } }
    private func secret(_ data: Data) -> FedSecretBytes {
        var data = data
        return FedSecretBytes(taking: &data)
    }

    func testTheKeysComeFromTheRecordedInputs() throws {
        let sample = try LinkSample()
        let h = try sample.bytes("handshake", "h")
        let keys = FedLinkKeySchedule.derive(
            handshakeHash: h, sharedSecret: SymmetricKey(data: try sample.bytes("kem", "ss")),
            acceptorRandom: secret(try sample.bytes("random", "r_A")), dialerRandom: secret(try sample.bytes("random", "r_D")),
            encapsulationKey: try sample.bytes("kem", "ek"), ciphertext: try sample.bytes("kem", "ct")
        )
        XCTAssertEqual(bytes(keys.dialerToAcceptor), try sample.bytes("keys", "K_DA"))
        XCTAssertEqual(bytes(keys.acceptorToDialer), try sample.bytes("keys", "K_AD"))

        // The values in between, so that a wrong sample shows where it is wrong.
        let inputs = try sample.bytes("kem", "ss") + sample.bytes("random", "r_A") + sample.bytes("random", "r_D")
        let mixed = HKDF<SHA256>.extract(inputKeyMaterial: SymmetricKey(data: inputs), salt: h)
        XCTAssertEqual(mixed.withUnsafeBytes { Data($0) }, try sample.bytes("keys", "PRK"))
        XCTAssertEqual(Data(SHA256.hash(data: try sample.bytes("kem", "ek") + sample.bytes("kem", "ct"))),
                       try sample.bytes("keys", "t"))
    }

    /// CryptoKit's private half agrees with the recorded ciphertext. Samples
    /// that hold only the expanded private key can't be checked this way.
    func testTheRecordedExchangeIsMLKEM768() throws {
        let sample = try LinkSample()
        guard let seed = try? sample.bytes("kem", "dk_seed") else { throw XCTSkip("the samples hold no seed") }
        #if compiler(>=6.2)
        if #available(macOS 26.0, iOS 26.0, *) {
            let key = try MLKEM768.PrivateKey(seedRepresentation: seed, publicKey: nil)
            XCTAssertEqual(key.publicKey.rawRepresentation, try sample.bytes("kem", "ek"))
            XCTAssertEqual(bytes(try key.decapsulate(try sample.bytes("kem", "ct"))), try sample.bytes("kem", "ss"))
            return
        }
        #endif
        throw XCTSkip("ML-KEM-768 needs macOS 26 and Swift 6.2")
    }

    /// The whole recorded connection through the phone's own code: handshake,
    /// the computer's hello out of its Noise messages, the answer, the change of
    /// the keys and one call in each direction, byte for byte.
    func testTheRecordedConnectionByteForByte() async throws {
        let sample = try LinkSample()
        let initiator = try FedNoiseIKInitiator(
            staticPrivateKey: sample.bytes("handshake", "initiator_static_private"),
            pinnedResponderStatic: FedNoiseKeyPair(privateKey: sample.bytes("handshake", "responder_static_private")).publicKey
        )
        let message1 = try initiator.writeMessage1(
            using: FedFixedNoiseEntropy(try sample.bytes("handshake", "initiator_ephemeral_private")))
        XCTAssertEqual(message1, try sample.bytes("handshake", "message_1"))
        let carrier = ReplayCarrier(inbox: LinkTestQueue(), outbox: LinkTestQueue())
        let session = try initiator.readMessage2(sample.bytes("handshake", "message_2")).makeRecordSession(carrier: carrier)
        let handshakeHash = await session.handshakeHash
        XCTAssertEqual(handshakeHash, try sample.bytes("handshake", "h"))

        let records = try sample.records()
        for record in records where !record.fromDialer { try await carrier.inbox.push(record.ciphertext) }

        var reader = FedPeerHelloReader()
        var first: FedPeerFirstFrame?
        while first == nil {
            var message = try await session.receiveTransportPayload()
            first = try reader.append(&message)
        }
        let answer = try await FedLinkSupport(
            kem: RecordedKEM(expectedKey: try sample.bytes("kem", "ek"), ciphertext: try sample.bytes("kem", "ct"),
                             sharedSecret: SymmetricKey(data: try sample.bytes("kem", "ss"))),
            entropy: FedFixedNoiseEntropy(try sample.bytes("random", "r_D")), log: { _ in }
        ).answer(to: try XCTUnwrap(first), enabled: true, on: FedNoiseSessionByteTransport(session: session)).answer
        let exchange = try XCTUnwrap(answer)

        // Our own encoding of the recorded hello has the same content. Another
        // library may order the members differently, so the recorded bytes go out.
        let recordedHello = try sample.bytes("hellos", "dialer")
        let hello = try FedFrameCodec.decode(recordedHello)
        var plainFields = hello.header.dictionary
        plainFields["link_kem"] = nil
        let encoded = try exchange.encode(FedFrame(header: FedJSONObject(plainFields))).withUnsafeBytes { Data($0) }
        XCTAssertEqual(try FedFrameCodec.decode(encoded), hello)
        try await exchange.transport.sendHello(secret(recordedHello), thenChangingKeysTo: exchange.keys)

        for record in records where record.key != .noise {
            if record.fromDialer {
                try await session.sendTransportPayload(record.plaintext)
            } else {
                let received = try await session.receiveTransportPayload()
                XCTAssertEqual(received, record.plaintext)
            }
        }
        let written = await carrier.outbox.history
        XCTAssertEqual(written, records.filter(\.fromDialer).map(\.ciphertext))
    }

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
            carrier: ReplayCarrier(inbox: LinkTestQueue(), outbox: LinkTestQueue()))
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
