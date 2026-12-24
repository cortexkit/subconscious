import CryptoKit
import Foundation
import XCTest
@testable import SubcFed

/// Noise messages or stream bytes on their way to one side. Reads give up after
/// ten seconds, so a side that waits for nothing fails its test instead of
/// hanging it.
actor LinkTestQueue {
    private var waiting: [Data] = []
    private var closed = false
    private var holding = false
    /// Everything that was written, as somebody who records the traffic sees it.
    private(set) var history: [Data] = []
    private(set) var heldWrites = 0

    var isClosed: Bool { closed }
    var isDrained: Bool { waiting.isEmpty }

    /// Writes from now on wait until `release` or the end of the connection.
    func hold() { holding = true }
    func release() { holding = false }
    func close() { closed = true }

    func push(_ bytes: Data) async throws {
        if holding {
            heldWrites += 1
            try await wait { !holding || closed }
        }
        guard !closed else { throw FedCarrierError.carrierClosed }
        history.append(bytes)
        waiting.append(bytes)
    }

    func pop() async throws -> Data {
        try await wait { !waiting.isEmpty || closed }
        guard !waiting.isEmpty else { throw FedCarrierError.carrierClosed }
        return waiting.removeFirst()
    }

    private func wait(for condition: () -> Bool) async throws {
        let end = DispatchTime.now().uptimeNanoseconds + 10_000_000_000
        while !condition() {
            guard DispatchTime.now().uptimeNanoseconds < end else { throw FedTestTimeout() }
            try await Task.sleep(nanoseconds: 500_000)
        }
    }
}

/// One end of an in-memory connection, usable as a TCP stream or directly for
/// whole Noise messages.
struct LinkTestEnd: FedTCPByteStream, FedNoiseMessageCarrier {
    let inbox: LinkTestQueue
    let outbox: LinkTestQueue

    static func pair() -> (phone: LinkTestEnd, computer: LinkTestEnd) {
        let toPhone = LinkTestQueue(), toComputer = LinkTestQueue()
        return (LinkTestEnd(inbox: toPhone, outbox: toComputer), LinkTestEnd(inbox: toComputer, outbox: toPhone))
    }

    func read() async throws -> Data? {
        do { return try await inbox.pop() } catch FedCarrierError.carrierClosed { return nil }
    }
    func write(_ bytes: Data) async throws { try await outbox.push(bytes) }
    func sendNoiseMessage(_ message: Data) async throws { try await outbox.push(message) }
    func receiveNoiseMessage() async throws -> Data { try await inbox.pop() }
    func close() async {
        await inbox.close()
        await outbox.close()
    }
}

/// What the phone does on its connection, in order.
actor LinkTestTrace: FedNoiseMessageCarrier {
    enum Step: Equatable { case asked, got, sent }
    private let end: LinkTestEnd
    private(set) var steps: [Step] = []

    init(_ end: LinkTestEnd) { self.end = end }
    func forgetHandshake() { steps = [] }

    func sendNoiseMessage(_ message: Data) async throws {
        steps.append(.sent)
        try await end.sendNoiseMessage(message)
    }

    func receiveNoiseMessage() async throws -> Data {
        steps.append(.asked)
        let message = try await end.receiveNoiseMessage()
        steps.append(.got)
        return message
    }

    func close() async { await end.close() }
}

final class LinkTestLog: @unchecked Sendable {
    private let lock = NSLock()
    private var stored: [String] = []
    var lines: [String] { lock.withLock { stored } }
    func add(_ line: String) { lock.withLock { stored.append(line) } }
}

/// The computer's side of one exchange: a fresh key pair and its random value.
struct LinkTestOffer: Sendable {
    let encapsulationKey: Data
    let random: Data
    let decapsulate: @Sendable (Data) throws -> SymmetricKey

    /// Skips the test on a system without ML-KEM-768.
    static func make() throws -> LinkTestOffer {
        #if compiler(>=6.2)
        if #available(macOS 26.0, iOS 26.0, *) {
            let key = try MLKEM768.PrivateKey()
            return LinkTestOffer(
                encapsulationKey: key.publicKey.rawRepresentation,
                random: try SystemFedNoiseEntropy().randomBytes(count: 32),
                decapsulate: { try key.decapsulate($0) }
            )
        }
        #endif
        throw XCTSkip("ML-KEM-768 needs macOS 26 and Swift 6.2")
    }

    var member: FedJSONValue { Self.member(key: encapsulationKey, random: random) }

    static func member(key: Data, random: Data) -> FedJSONValue {
        .object(["ek": .string(text(key)), "r": .string(text(random))])
    }

    static func text(_ data: Data) -> String { FedAppAttestCodec.base64URLEncode(data) }
}

/// The computer in a session, written for the tests from the wire contract. It
/// derives the new keys by its own steps, so the phone's derivation isn't
/// compared with itself.
final class LinkTestComputer: @unchecked Sendable {
    static let incarnation = "11111111-1111-4111-8111-111111111111"
    static let features: Set<String> = ["mgmt-v1", "effects-v1", "share-v1"]
    static let catalog = Data("""
    {"modules":[{"module_id":"sample","management":{"operations":[{"name":"read","kind":"query"}]}}]}
    """.utf8)

    let session: FedNoiseRecordSession
    let handshakeHash: Data
    /// What somebody holds who has broken the X25519 half of the session.
    let noiseKeys: FedNoiseTransportMaterial
    let offer: LinkTestOffer?
    private(set) var newKeys: (toPhone: SymmetricKey, fromPhone: SymmetricKey)?
    private var decoder = FedFrameStreamDecoder(negotiationComplete: true, negotiatedFeatures: LinkTestComputer.features)

    private init(session: FedNoiseRecordSession, handshakeHash: Data, noiseKeys: FedNoiseTransportMaterial, offer: LinkTestOffer?) {
        self.session = session
        self.handshakeHash = handshakeHash
        self.noiseKeys = noiseKeys
        self.offer = offer
    }

    /// Runs the handshake as the side that was dialed.
    static func accept(on carrier: any FedNoiseMessageCarrier, offer: LinkTestOffer?) async throws -> LinkTestComputer {
        let responder = try FedNoiseIKResponder(staticPrivateKey: FedPublicTestSupport.responderPrivateKey)
        let response = try responder.readMessage1(try await carrier.receiveNoiseMessage())
        let keys = try responder.makeHandshakeResult().takeTransportMaterial()
        try await carrier.sendNoiseMessage(response)
        return LinkTestComputer(session: try FedNoiseRecordSession(transportMaterial: keys, carrier: carrier),
                                handshakeHash: responder.handshakeHash, noiseKeys: keys, offer: offer)
    }

    /// The bytes of a hello. `link` replaces the member that belongs to the
    /// offer; `changes` replaces other members. Nothing is checked.
    func helloBytes(link: FedJSONValue? = nil, changes: [String: FedJSONValue] = [:]) throws -> Data {
        var fields = FedHelloCodec.buildLocalHello(
            policy: try FedHelloPolicy(deviceName: "Computer", features: Self.features.sorted()),
            incarnation: Self.incarnation, ledgerEpoch: "computer-epoch", connectionAttemptID: nil
        ).header.dictionary
        fields["link_kem"] = link ?? offer?.member
        fields.merge(changes) { _, new in new }
        return try Self.frameBytes(FedJSONObject(fields).jsonData())
    }

    static func frameBytes(_ header: Data, body: Data = Data()) -> Data {
        func length(_ data: Data) -> Data { withUnsafeBytes(of: UInt32(data.count).littleEndian) { Data($0) } }
        return length(header) + header + length(body) + body
    }

    /// Sends `bytes` as one Noise message, or cut into several.
    func sendBytes(_ bytes: Data, cutAt cuts: [Int] = []) async throws {
        var start = 0
        for end in cuts + [bytes.count] {
            try await session.sendTransportPayload(Data(bytes[start..<end]))
            start = end
        }
    }

    func send(_ frame: FedFrame) async throws {
        try await sendBytes(FedFrameCodec.encode(frame, negotiatedFeatures: Self.features))
    }

    /// The frame in the phone's next Noise message, which must hold exactly one.
    func next() async throws -> FedFrame {
        let frames = try decoder.append(try await session.receiveTransportPayload())
        guard frames.count == 1, !decoder.hasPartialFrame else { throw FedFrameError.multipleFrames }
        return frames[0]
    }

    /// Reads the answer in the phone's hello and changes both keys, before
    /// anything else in the hello is looked at.
    func takeAnswer(from hello: FedFrame) async throws {
        let offer = try XCTUnwrap(self.offer)
        guard case .object(let answer) = hello.header["link_kem"], Set(answer.keys) == ["ct", "r"],
              case .string(let ciphertextText) = answer["ct"], case .string(let randomText) = answer["r"],
              let ciphertext = FedAppAttestCodec.base64URLDecode(ciphertextText), ciphertext.count == 1_088,
              let random = FedAppAttestCodec.base64URLDecode(randomText), random.count == 32,
              LinkTestOffer.text(ciphertext) == ciphertextText, LinkTestOffer.text(random) == randomText
        else { throw FedShareError.invalidFrame }
        let secret = try offer.decapsulate(ciphertext).withUnsafeBytes { Data($0) }
        let mixed = HKDF<SHA256>.extract(inputKeyMaterial: SymmetricKey(data: secret + offer.random + random), salt: handshakeHash)
        let exchange = Data(SHA256.hash(data: offer.encapsulationKey + ciphertext))
        func key(_ label: String) -> SymmetricKey {
            HKDF<SHA256>.expand(pseudoRandomKey: mixed, info: Data(label.utf8) + exchange, outputByteCount: 32)
        }
        let keys = (toPhone: key("ck-link-pq-v1 acceptor to dialer"), fromPhone: key("ck-link-pq-v1 dialer to acceptor"))
        newKeys = keys
        await session.changeKeys(send: keys.toPhone, receive: keys.fromPhone)
    }

    /// Both hellos, with the exchange if this computer offers it.
    func exchangeHellos() async throws -> FedFrame {
        try await sendBytes(helloBytes())
        let hello = try await next()
        if offer != nil, hello.header["link_kem"] != nil { try await takeAnswer(from: hello) }
        return hello
    }

    func sendCatalog() async throws {
        try await send(FedFrame(type: "catalog", fields: ["generation": .integer(1)], body: Self.catalog))
    }

    func answer(_ call: FedFrame, body: Data = Data(#"{"ok":true}"#.utf8)) async throws {
        try await send(FedFrame(type: "call_frame", fields: [
            "effect": try XCTUnwrap(call.header["effect"]), "k": .string("response"),
            "binary": .boolean(false), "last": .boolean(true),
        ], body: body))
    }

    /// Serves the session behind the hellos until the phone ends it, and
    /// returns the types of the frames that came.
    func serve() async throws -> [String] {
        var types: [String] = []
        while true {
            let frame: FedFrame
            do { frame = try await next() } catch is FedCarrierError { return types } catch FedNoiseError.transportClosed { return types }
            types.append(frame.typeName ?? "")
            switch frame.typeName {
            case "catalog": try await sendCatalog()
            case "call": try await answer(frame)
            case "bye": return types
            default: break
            }
        }
    }
}

/// The phone's engine behind a finished handshake with a `LinkTestComputer`.
struct LinkTestPhone: Sendable {
    let engine: FedSessionEngine
    let session: FedNoiseRecordSession
    let trace: LinkTestTrace
    let log: LinkTestLog
    let end: LinkTestEnd

    static func connected(
        to offer: LinkTestOffer?, kem: (any FedLinkKEM)? = FedSystemLinkKEM.ifAvailable, switchedOn: Bool = true,
        entropy: any FedNoiseEntropy = SystemFedNoiseEntropy(), provider: (any FedAppAttestProvider)? = nil
    ) async throws -> (LinkTestPhone, LinkTestComputer) {
        let (phoneEnd, computerEnd) = LinkTestEnd.pair()
        let trace = LinkTestTrace(phoneEnd)
        let accepting = Task { try await LinkTestComputer.accept(on: computerEnd, offer: offer) }
        let initiator = try FedNoiseIKInitiator(staticPrivateKey: FedPublicTestSupport.localPrivateKey,
                                                pinnedResponderStatic: FedPublicTestSupport.responderPublicKey())
        let session = try await initiator.establish(on: trace, clock: SystemFedMonotonicClock())
        let computer = try await accepting.value
        await trace.forgetHandshake()

        var policy = try FedHelloPolicy(deviceName: "Phone")
        policy.quantumSafeLink = switchedOn
        let log = LinkTestLog()
        var deps = FedSessionEngine.Dependencies(
            transport: FedNoiseSessionByteTransport(session: session), store: FedMemoryStateStore(),
            clock: SystemFedMonotonicClock(), localPublicKey: try FedPublicTestSupport.localPublicKey(),
            responderStaticPublicKey: try FedPublicTestSupport.responderPublicKey(), helloPolicy: policy,
            connectionAttemptID: String(repeating: "a", count: 32), handshakeHash: initiator.handshakeHash,
            appAttestProvider: provider
        )
        deps.link = FedLinkSupport(kem: kem, entropy: entropy, log: { log.add($0) })
        return (LinkTestPhone(engine: FedSessionEngine(deps: deps), session: session, trace: trace, log: log, end: phoneEnd),
                computer)
    }

    func establishing() -> Task<Void, Error> { Task { [engine] in try await engine.establish() } }

    /// Runs `establish` where it must fail, and returns the reason.
    func failure(of establishing: Task<Void, Error>, file: StaticString = #filePath, line: UInt = #line) async -> any Error {
        do {
            try await establishing.value
            XCTFail("the session must not get ready", file: file, line: line)
            return FedFailure.cancelled
        } catch {
            return error
        }
    }

    /// Neither a value of the exchange nor its member may turn up in what the
    /// app or a log can see.
    func assertNothingSecret(
        _ computer: LinkTestComputer, error: (any Error)? = nil, answer: FedFrame? = nil,
        file: StaticString = #filePath, line: UInt = #line
    ) async {
        var secrets = ["link_kem"]
        if let offer = computer.offer { secrets += [offer.random, offer.encapsulationKey].flatMap(Self.spellings) }
        if case .object(let member) = answer?.header["link_kem"], case .string(let random) = member["r"] {
            secrets.append(random)
        }
        var seen = log.lines
        await seen.append(String(reflecting: engine.emittedFrames))
        await seen.append(String(reflecting: engine.lastFailure))
        await seen.append(String(reflecting: engine.negotiated))
        if let error { seen += [String(describing: error), String(reflecting: error), error.localizedDescription] }
        for text in seen {
            for secret in secrets where text.contains(secret) {
                XCTFail("a value of the exchange is visible: \(secret.prefix(12))", file: file, line: line)
            }
        }
    }

    private static func spellings(_ data: Data) -> [String] {
        [LinkTestOffer.text(data), data.base64EncodedString(), data.map { String(format: "%02x", $0) }.joined()]
    }
}
