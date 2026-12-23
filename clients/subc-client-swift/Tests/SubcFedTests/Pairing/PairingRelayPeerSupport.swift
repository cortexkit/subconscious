import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

/// A manual clock that remembers every deadline somebody slept towards.
final class PairingRelayClock: FedMonotonicClock, @unchecked Sendable {
    private let base = FedFakeClock()
    private let lock = NSLock()
    private var recorded: [UInt64] = []

    var deadlines: [UInt64] { lock.withLock { recorded } }
    func nowNanoseconds() -> UInt64 { base.nowNanoseconds() }
    func sleep(untilNanoseconds deadline: UInt64) async throws {
        lock.withLock { recorded.append(deadline) }
        try await base.sleep(untilNanoseconds: deadline)
    }
    func advance(_ milliseconds: UInt64) { base.advance(byMilliseconds: milliseconds) }
}

/// The addresses in a code. An address refuses, connects to a pipe, or hangs
/// until `arrive`, whatever happens to the task that dials it.
actor PairingRelayRoutes {
    private(set) var dialed: [String] = []
    private var pipes: [String: RemotePairingPipe] = [:]
    private var refusing: Set<String> = []
    private var hanging: [String: CheckedContinuation<RemotePairingPipe, Error>] = [:]

    func refuse(_ hosts: String...) { refusing.formUnion(hosts) }
    func connect(_ host: String, to pipe: RemotePairingPipe) { pipes[host] = pipe }

    func dial(_ host: String) async throws -> RemotePairingPipe {
        dialed.append(host)
        if refusing.contains(host) { throw FedFailure.disconnected }
        if let pipe = pipes[host] { return pipe }
        return try await withCheckedThrowingContinuation { hanging[host] = $0 }
    }

    func arrive(_ host: String, _ pipe: RemotePairingPipe) { hanging.removeValue(forKey: host)?.resume(returning: pipe) }
    func fail(_ host: String) { hanging.removeValue(forKey: host)?.resume(throwing: FedFailure.disconnected) }
}

/// The computer's half of the handshake, which production code doesn't have.
/// A vector test pins it, so that both halves can't be wrong in the same way.
struct PairingCodeResponder {
    let key: FedNoiseKeyPair
    let secret: Data
    var ephemeral: Data?

    func respond(to message1: Data) throws -> (message2: Data, hash: Data, material: FedNoiseTransportMaterial) {
        let symmetric = try FedNoiseSymmetricState(
            protocolName: Data("Noise_IKpsk1_25519_ChaChaPoly_BLAKE2s".utf8), prologue: Data("subc-fed/1".utf8),
            responderStatic: key.publicKey)
        let own = try ephemeral.map { try FedNoiseKeyPair(privateKey: $0) } ?? .generate()
        let bytes = Data(message1)
        let phoneEphemeral = Data(bytes[0..<32])
        symmetric.mixHash(phoneEphemeral)
        symmetric.mixKey(phoneEphemeral)
        symmetric.mixKey(try Self.dh(key, phoneEphemeral))
        let phoneStatic = try symmetric.decryptAndHash(Data(bytes[32..<80]))
        symmetric.mixKey(try Self.dh(key, phoneStatic))
        symmetric.mixKeyAndHash(try FedPairingCrypto.derivePSK(secret: secret, computerStaticPublicKey: key.publicKey))
        _ = try symmetric.decryptAndHash(Data(bytes[80...]))

        symmetric.mixHash(own.publicKey)
        symmetric.mixKey(own.publicKey)
        symmetric.mixKey(try Self.dh(own, phoneEphemeral))
        symmetric.mixKey(try Self.dh(own, phoneStatic))
        let message2 = own.publicKey + (try symmetric.encryptAndHash(Data()))
        let split = symmetric.split()
        return (message2, symmetric.handshakeHash,
                FedNoiseTransportMaterial(sendKey: split.responderToInitiator, receiveKey: split.initiatorToResponder))
    }

    private static func dh(_ key: FedNoiseKeyPair, _ peer: Data) throws -> Data {
        try key.privateKey.sharedSecretFromKeyAgreement(with: .init(rawRepresentation: peer)).withUnsafeBytes { Data($0) }
    }
}

/// A phone with a control connection, a computer that shows a code, and one
/// relay pipe between them. Nothing here moves unless the test moves it.
struct PairingRelayFixture: Sendable {
    static let first = "192.0.2.1", second = "192.0.2.2"

    let clock = PairingRelayClock()
    let routes = PairingRelayRoutes()
    let relay = LoopbackWebSocketPair()
    let upgrades = Upgrades()
    let phonePrivate: Data
    let phone: FedNoiseKeyPair
    let computer: FedNoiseKeyPair
    let secret = Data(repeating: 0x5e, count: 32)
    let harness: RelayOpsHarness

    actor Upgrades {
        private(set) var count = 0
        private(set) var refuse = false
        func refuseAll() { refuse = true }
        func next() throws { count += 1; if refuse { throw FedWebSocketError.connectionFailed } }
    }

    init(phoneHigher: Bool = false) async throws {
        let keys = try [Data(repeating: 0x11, count: 32), Data(repeating: 0x22, count: 32)]
            .map { ($0, try FedNoiseKeyPair(privateKey: $0)) }
            .sorted { $0.1.publicKey.lexicographicallyPrecedes($1.1.publicKey) }
        (phonePrivate, phone) = keys[phoneHigher ? 1 : 0]
        computer = keys[phoneHigher ? 0 : 1].1
        harness = try await RelayOpsHarness.connect(localX25519Priv: phonePrivate)
    }

    var rendezvous: FedRendezvousClient { harness.client }

    func code(_ hosts: String..., expired: Bool = false) throws -> FedPairingQR {
        let expiry: UInt32 = expired ? 1 : 4_102_444_800
        var bytes = Data([1]) + computer.publicKey + secret
        withUnsafeBytes(of: expiry.bigEndian) { bytes.append(contentsOf: $0) }
        bytes += Data([1]) + Data("T".utf8) + Data([UInt8(hosts.count)])
        for host in hosts { bytes += Data(host.split(separator: ".").map { UInt8($0)! }) + Data([1, 187]) }
        return try FedPairingQR.parse(payload: bytes, now: Date(timeIntervalSince1970: 0))
    }

    private var factory: FedNetworkDialFactory {
        FedNetworkDialFactory(connect: { host, _ in try await routes.dial(host).device },
                              relayUpgrade: { _ in try await upgrades.next(); return relay.client })
    }

    func client() throws -> SubcFedClient {
        SubcFedClient(profile: try FedPublicTestSupport.humanProfile(),
                      keyStore: try FedMemoryPrivateKeyStore(noisePrivateKey: phonePrivate),
                      stateStore: FedMemoryStateStore(), observedNetwork: { FedObservedNetworkSnapshot() },
                      clock: clock, pairingDialFactory: factory)
    }

    func race(_ code: FedPairingQR) -> FedPairingRace {
        FedPairingRace(qr: code, staticKey: phone, factory: factory, rendezvous: rendezvous,
                       clock: clock, policy: FedDialPolicy(), entropy: SystemFedNoiseEntropy())
    }

    // MARK: The account service and the relay

    func nextRelayOpen() async throws -> RdvRelayOpen {
        guard case .text(let text) = try await Self.next(harness.server) else { throw FedCarrierError.webSocketText }
        return try RdvRelayOpen.decode(RdvJSONValue.parseObject(Data(text.utf8)))
    }

    func grant(_ open: RdvRelayOpen, serverSeq: String = "2") async throws {
        try await harness.pushPairingGrant(serverSeq: serverSeq, ofSeq: open.seq, side: .a,
            pipeID: String(repeating: "7", count: 26), device: phone.publicKey, peer: computer.publicKey)
    }

    /// Answers the relay's challenge exchange. Without `computerArrives` the
    /// phone is left waiting for the computer on the open pipe.
    func authenticateRelay(computerArrives: Bool = true) async throws {
        let ephemeral = Curve25519.KeyAgreement.PrivateKey().publicKey.rawRepresentation.lowercaseHex
        try await relay.server.send(.text("""
            {"type":"relay_challenge","challenge_id":"c","nonce":"n","server_eph_x25519_pubkey":"\(ephemeral)","expires_at_ms":"4102444800000"}
            """))
        guard case .text = try await Self.next(relay.server) else { throw FedCarrierError.invalidRelayProof }
        if computerArrives { try await relay.server.send(.text(#"{"type":"relay_ready"}"#)) }
    }

    func connectRelay() async throws {
        try await grant(nextRelayOpen())
        try await authenticateRelay()
    }

    func assertNoRelayAsked(_ message: String, file: StaticString = #filePath, line: UInt = #line) async {
        let frame = await harness.server.tryReceiveNow()
        XCTAssertNil(frame, message, file: file, line: line)
        let count = await upgrades.count
        XCTAssertEqual(count, 0, message, file: file, line: line)
    }

    // MARK: The computer

    /// The first handshake message on the relay pipe.
    func relayMessage1() async throws -> Data {
        guard case .binary(let record) = try await Self.next(relay.server) else { throw FedCarrierError.webSocketText }
        return try FedOuterRecordCodec.decodeWebSocketMessage(record)
    }

    func directMessage1(_ pipe: RemotePairingPipe) async throws -> Data {
        // Reading before the phone has written would leave the test hanging if it never does.
        try await Self.waitFor { await pipe.writes[0] > 0 }
        return try await FedTCPRecordCarrier(stream: pipe.target).receiveNoiseMessage()
    }

    /// Answers message 1 on `carrier` and returns the words the computer shows.
    func accept(_ message1: Data, on carrier: any FedNoiseMessageCarrier) async throws -> ([String], FedNoiseRecordSession) {
        let answer = try PairingCodeResponder(key: computer, secret: secret).respond(to: message1)
        let session = try FedNoiseRecordSession(transportMaterial: answer.material, carrier: carrier)
        try await carrier.sendNoiseMessage(answer.message2)
        return (try FedPairingCrypto.confirmationWords(handshakeHash: answer.hash), session)
    }

    var relayCarrier: FedWebSocketRecordCarrier { FedWebSocketRecordCarrier(stream: relay.server) }

    /// What a stranger that answers at the computer's address sends.
    static let wrongMessage2 = Data(repeating: 9, count: 48)

    // MARK: Waiting without a real clock

    static func waitFor(_ condition: @escaping @Sendable () async -> Bool) async throws {
        try await fedTestWithTimeout {
            while !(await condition()) {
                try Task.checkCancellation()
                await Task.yield()
            }
        }
    }

    static func next(_ stream: LoopbackWebSocketStream) async throws -> FedWebSocketMessage {
        try await fedTestWithTimeout {
            while true {
                if let message = await stream.tryReceiveNow() { return message }
                try Task.checkCancellation()
                await Task.yield()
            }
        }
    }
}

extension RelayOpsHarness {
    /// A grant that the phone can really redeem: its pipe token names the device.
    func pushPairingGrant(serverSeq: String, ofSeq: String?, side: FedRelaySide, pipeID: String,
                          device: Data, peer: Data) async throws {
        let now = UInt64(Date().timeIntervalSince1970 * 1_000)
        let token = FedPublicTestSupport.pipeTokenWireText(pipeID: pipeID, side: side,
            deviceX25519PublicKey: device, tokenVersion: 1, expiresAtMs: now + 60_000)
        var fields: [String: RdvJSONValue] = [
            "type": .string("relay_grant"), "server_seq": .string(serverSeq), "side": .string(side.rawValue),
            "pipe_id": .string(pipeID), "relay_url": .string("wss://rdv.test.invalid/v1/pipe/\(pipeID)"),
            "pipe_token": .string(token), "peer": .string(peer.lowercaseHex),
            "issued_at_ms": .string(String(now)), "expires_at_ms": .string(String(now + 60_000)),
        ]
        if let ofSeq { fields["of_seq"] = .string(ofSeq) }
        try await server.send(.text(try RdvCanonicalJSON.canonicalString(.object(RdvJSONObject(fields)))))
    }

    func refuseRelay(serverSeq: String, ofSeq: String) async throws {
        try await server.send(.text(try RdvCanonicalJSON.canonicalString(.object(RdvJSONObject([
            "type": .string("refusal"), "server_seq": .string(serverSeq), "of_type": .string("relay_open"),
            "of_seq": .string(ofSeq), "code": .string("target_offline"), "message": .string("peer unreachable"),
        ])))))
    }
}
