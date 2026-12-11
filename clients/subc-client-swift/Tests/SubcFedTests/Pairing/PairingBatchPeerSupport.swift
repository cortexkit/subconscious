import Foundation
import XCTest
@testable import SubcFed

enum BatchPreview {
    static let directory = Bundle.module.resourceURL!.appendingPathComponent("remote-pairing-batch-v1")
    static let id = String(repeating: "42", count: 16)

    static func data(_ name: String) throws -> Data {
        try Data(contentsOf: directory.appendingPathComponent(name))
    }

    static func sample(_ name: String) throws -> FedJSONObject {
        try FedJSONObject(jsonData: data("\(name).json"))
    }

    static func watch(_ name: String) throws -> FedJSONObject {
        try object(sample(name)["d_watch"])
    }

    static func object(_ value: FedJSONValue?) throws -> FedJSONObject {
        guard case .object(let object) = value else { throw FedRemotePairingError.protocolViolation }
        return object
    }

    static func array(_ value: FedJSONValue?) throws -> [FedJSONValue] {
        guard case .array(let array) = value else { throw FedRemotePairingError.protocolViolation }
        return array
    }

    static func key(_ value: FedJSONValue?) throws -> Data {
        guard case .string(let text) = value else { throw FedRemotePairingError.protocolViolation }
        return try Data(hex: text)
    }

    static func adapted(_ name: String, edit: (Int, inout [String: FedJSONValue]) throws -> Void) throws -> FedJSONObject {
        var notice = try watch(name).dictionary
        notice["targets"] = .array(try array(notice["targets"]).enumerated().map { index, value in
            var target = try object(value).dictionary
            try edit(index, &target)
            return .object(FedJSONObject(target))
        })
        return FedJSONObject(notice)
    }

    static func substitute(_ name: String, keys: [Data]) throws -> FedJSONObject {
        try adapted(name) { index, target in
            if keys.indices.contains(index) { target["target_key"] = .string(keys[index].lowercaseHex) }
        }
    }

    static func coordinates(_ window: FedRemotePairWindow, hash: Data? = nil, to target: inout [String: FedJSONValue]) {
        let id = FedJSONValue.string(window.id.lowercaseHex)
        let generation = FedJSONValue.string(String(window.generation))
        target["window_id"] = id
        target["generation"] = generation
        if let hash {
            target["verdict"] = .object(["result": .string("matched"), "window_id": id,
                                         "generation": generation, "transcript_hash": .string(hash.lowercaseHex)])
        }
    }

    static func row(_ key: Data, name: String, port: Int? = nil) -> RdvJSONObject {
        let candidates = port.map {
            [RdvTestSigning.candidate(kind: "public", provenance: "observed", addr: "8.8.8.8:\($0)", expiresAtMs: "4102444800000")]
        } ?? []
        var row = RdvTestSigning.registryRow(x25519: key.lowercaseHex, name: name, platform: "macos", candidates: candidates).storage
        row["capabilities"] = .array([.string("fed-serve")])
        return RdvJSONObject(row)
    }
}

struct BatchTestHarness {
    let c: SubscriptionTestTransport
    let client: SubcFedClient
    let rdv: RemotePairingFixture
    let window: FedRemotePairWindow
    let ledger: FedMemoryStateStore

    static let watchOp = "callosum.remote_pairing_offer_watch"
    static let acceptOp = "callosum.remote_pairing_offer_accept"
    static let reportOp = "callosum.remote_pairing_offer_report"

    static func make(rdv: RemotePairingFixture, pins: SubcFedClient.PairingPinsProvider? = { [] },
                     connector: FedNetworkDialFactory.Connect? = nil,
                     provider: (any FedAppAttestProvider)? = nil,
                     upgrade: @escaping FedNetworkDialFactory.RelayUpgrade = { _ in throw FedRemotePairingError.unavailable }) async throws -> Self {
        let c = SubscriptionTestTransport(features: ["mgmt-v1", "effects-v1", "subscribe-v1"], cap: 8, catalog: """
            {"modules":[{"module_id":"callosum","management":{"operations":[
              {"name":"\(watchOp)","kind":"query","delivery":"watch"},
              {"name":"\(acceptOp)","kind":"mutate"},
              {"name":"\(reportOp)","kind":"mutate"}
            ]}}]}
            """)
        let window = RemotePairingFixture.window(.phone)
        let profile = try FedPublicTestSupport.humanProfile(responderPublicKey: window.confirmerKey)
        let ledger = FedMemoryStateStore()
        let clock = SystemFedMonotonicClock()
        let engine = FedSessionEngine(deps: .init(transport: c, store: ledger, clock: clock,
            localPublicKey: rdv.deviceKey.publicKey, responderStaticPublicKey: window.confirmerKey,
            helloPolicy: try FedHelloPolicy(), connectionAttemptID: String(repeating: "a", count: 32)))
        let network = try FedPublicTestSupport.observedHomeLAN()
        let client = SubcFedClient(profile: profile, keyStore: try FedMemoryPrivateKeyStore(noisePrivateKey: rdv.devicePrivate),
            stateStore: ledger, observedNetwork: { network }, clock: clock,
            dialFactory: RecordingDialFactory { _, _ in FedDialedSession(engine: engine, transport: c) },
            pairingDialFactory: FedNetworkDialFactory(connect: connector ?? { _, _ in
                XCTFail("unexpected pairing dial"); throw FedRemotePairingError.unavailable
             }, relayUpgrade: upgrade), appAttestProvider: provider, remotePairingStore: rdv.store, pairingPins: pins)
        try await client.connect()
        return Self(c: c, client: client, rdv: rdv, window: window, ledger: ledger)
    }

    func sent(_ type: String, at index: Int = 0) async throws -> FedFrame {
        try await fedTestWithTimeout {
            while !Task.isCancelled {
                if let frame = await c.sentFrame(type, at: index) { return frame }
                await Task.yield()
            }
            throw CancellationError()
        }
    }

    func open() async throws -> (watch: FedPairingOfferWatch, id: UInt64) {
        let opening = Task { try await client.pairingOffers(rendezvous: rdv.rendezvous) }
        defer { opening.cancel() }
        let frame = try await sent("subscribe")
        XCTAssertEqual(frame.header["module"], .string("callosum"))
        XCTAssertEqual(frame.header["op"], .string(Self.watchOp))
        XCTAssertEqual(try FedJSONObject(jsonData: frame.body), [:])
        let id = try SubscriptionHarness.id(frame)
        try await c.push([SubscriptionHarness.frame("open", id: id)])
        return (try await opening.value, id)
    }

    func notice(_ payload: FedJSONObject, id: UInt64) async throws {
        try await c.push([SubscriptionHarness.frame("notice", id: id, body: payload.jsonData())])
    }

    func call(_ method: String, at index: Int = 0) async throws -> (FedFrame, FedJSONObject) {
        let frame = try await sent("call", at: index)
        XCTAssertEqual(frame.header["mutating"], .boolean(true))
        XCTAssertEqual(frame.header["module"], .string("callosum"))
        let call = try FedJSONObject(jsonData: frame.body)
        XCTAssertEqual(call["method"], .string(method))
        let unsettled = try await ledger.unsettledEffects(forResponderPublicKey: window.confirmerKey)
        XCTAssertEqual(unsettled.count, 1, "intent must precede the request")
        return (frame, try BatchPreview.object(call["params"]))
    }

    func reply(_ request: FedFrame) async throws {
        try await c.push([FedFrame(type: "call_frame", fields: [
            "effect": try XCTUnwrap(request.header["effect"]), "k": .string("response"),
            "binary": .boolean(false), "last": .boolean(true),
        ], body: Data("{}".utf8))])
    }

    func scoped(_ key: Data) -> String { FedRemotePairReceipt.batchScope(rdv.scope, target: key) }

    func shutdown() async {
        await client.disconnect()
        await rdv.rendezvous.disconnect()
    }
}

final class BatchTestPins: @unchecked Sendable {
    private let lock = NSLock()
    private var keys: Set<Data> = []
    func insert(_ key: Data) { _ = lock.withLock { keys.insert(key) } }
    func load() -> Set<Data> { lock.withLock { keys } }
}

actor BatchTestSockets {
    private var pipes: [UInt16: [RemotePairingPipe]]
    private(set) var ports: [UInt16] = []
    init(_ pipes: [UInt16: [RemotePairingPipe]]) { self.pipes = pipes }
    func next(host: String, port: UInt16) throws -> RemotePairingPipe.End {
        XCTAssertEqual(host, "8.8.8.8")
        ports.append(port)
        guard pipes[port]?.isEmpty == false, let pipe = pipes[port]?.removeFirst() else {
            XCTFail("unexpected dial to \(port)")
            throw FedRemotePairingError.unavailable
        }
        return pipe.device
    }
}
