import Foundation

enum FedPairingBatchCodec {
    static let watch = "callosum.remote_pairing_offer_watch"
    static let accept = "callosum.remote_pairing_offer_accept"
    static let report = "callosum.remote_pairing_offer_report"

    enum Exclusion: String { case keyDisagrees = "key_disagrees", alreadyPaired = "already_paired", declined }

    struct Window: Equatable, Sendable {
        let id: Data
        let generation: UInt64

        init(_ value: FedJSONObject) throws {
            id = try hex(value, "window_id", bytes: 16)
            let text = try string(value, "generation")
            guard let generation = UInt64(text), generation > 0, String(generation) == text else { throw invalid }
            self.generation = generation
        }
    }

    struct Verdict: Equatable, Sendable {
        let window: Window
        let hash: Data

        init(_ value: FedJSONObject) throws {
            try members(value, ["result", "window_id", "generation", "transcript_hash"])
            guard value["result"] == .string("matched") else { throw invalid }
            window = try Window(value)
            hash = try hex(value, "transcript_hash", bytes: 32)
        }

        func matches(_ receipt: FedRemotePairReceipt) -> Bool {
            window.id == receipt.windowID && window.generation == receipt.generation && hash == receipt.transcriptHash
        }
    }

    struct Target: Sendable {
        enum State: String, Sendable {
            case waiting, skipped, opened, matched, granted, expired, mismatch, declined
            case notGranted = "not_granted", keyDisagrees = "key_disagrees", alreadyPaired = "already_paired"
            case resultUnknown = "result_unknown"
        }

        let key: Data
        let offeredName: String?
        // An unknown state cannot authorize anything, but does not hide other targets.
        let state: State?
        let code: String?
        let verdict: Verdict?

        init(_ value: FedJSONObject) throws {
            let base: Set<String> = ["fingerprint", "name", "target_key", "state"]
            let coordinates: Set<String> = ["window_id", "generation"]
            try members(value, base, optional: coordinates.union(["code", "verdict"]))
            _ = try hex(value, "fingerprint", bytes: 16)
            let name = try string(value, "name")
            offeredName = FedRemotePairCodec.displaySafe(name) && !name.unicodeScalars.contains { $0.value == 0x22 } ? name : nil
            key = try hex(value, "target_key", bytes: 32)
            let state = State(rawValue: try string(value, "state"))
            self.state = state
            let window = coordinates.isDisjoint(with: value.keys) ? nil : try Window(value)
            if value["code"] != nil {
                let code = try string(value, "code")
                guard FedRemotePairCodec.refusals.contains(code) || code == FedRemotePairCodec.failureBye else { throw invalid }
                self.code = code
            } else { code = nil }
            let verdict = try value["verdict"].map { try Verdict(object($0)) }
            if let verdict, verdict.window != window { throw invalid }

            guard let state else { self.verdict = nil; return }
            let needsCode = [State.skipped, .notGranted, .expired].contains(state)
            guard (code != nil) == needsCode, state != .expired || code == "fed_pairing_expired" else { throw invalid }
            let needsWindow = [State.opened, .matched, .granted, .notGranted, .mismatch, .resultUnknown].contains(state)
            guard state == .expired || (window != nil) == needsWindow else { throw invalid }
            let needsVerdict = [State.matched, .granted, .resultUnknown].contains(state)
            guard state == .notGranted || (verdict != nil) == needsVerdict else { throw invalid }
            self.verdict = verdict
        }
    }

    struct Notice: Sendable {
        let id: String
        let state: FedPairingBatch.State
        let targets: [Target]

        init(_ bytes: Data) throws {
            let value = try FedJSONObject(jsonData: bytes)
            _ = try hex(value, "batch_id", bytes: 16)
            id = try string(value, "batch_id")
            switch try string(value, "state") {
            case "offered": state = .offered
            case "pairing": state = .pairing
            case "ended":
                switch try string(value, "outcome") {
                case "completed": state = .ended(.completed)
                case "declined": state = .ended(.declined)
                case "cancelled": state = .ended(.cancelled)
                default: throw invalid
                }
            default: throw invalid
            }
            var required: Set<String> = ["batch_id", "state", "device", "targets"]
            if case .ended = state { required.insert("outcome") }
            try members(value, required)
            let device = try object(value["device"])
            try members(device, ["fingerprint", "name", "class"])
            _ = try hex(device, "fingerprint", bytes: 16)
            _ = try string(device, "name")
            guard FedRemotePairingClass(rawValue: try string(device, "class")) != nil,
                  case .array(let array) = value["targets"], array.count <= 16 else { throw invalid }
            targets = try array.map { try Target(object($0)) }
            guard Set(targets.map(\.key)).count == targets.count else { throw invalid }
        }
    }

    static func acceptParams(id: String, targets: [Data], excluded: [(Data, Exclusion)]) -> FedJSONObject {
        ["batch_id": .string(id), "targets": .array(targets.map { .string($0.lowercaseHex) }),
         "excluded": .array(excluded.map { .object(["target_key": .string($0.0.lowercaseHex), "reason": .string($0.1.rawValue)]) })]
    }

    static func reportParams(id: String, receipt: FedRemotePairReceipt) -> FedJSONObject {
        ["batch_id": .string(id), "target_key": .string(receipt.targetKey.lowercaseHex),
         "window_id": .string(receipt.windowID.lowercaseHex), "generation": .string(String(receipt.generation)),
         "transcript_hash": .string(receipt.transcriptHash.lowercaseHex)]
    }

    static func checkReply(_ bytes: Data) throws {
        try members(FedJSONObject(jsonData: bytes), [])
    }

    private static let invalid = FedRemotePairingError.protocolViolation

    private static func members(_ value: FedJSONObject, _ required: Set<String>, optional: Set<String> = []) throws {
        let keys = Set(value.keys)
        guard required.isSubset(of: keys), keys.isSubset(of: required.union(optional)) else { throw invalid }
    }

    private static func object(_ value: FedJSONValue?) throws -> FedJSONObject {
        guard case .object(let object) = value else { throw invalid }
        return object
    }

    private static func string(_ value: FedJSONObject, _ key: String) throws -> String {
        guard case .string(let text) = value[key] else { throw invalid }
        return text
    }

    private static func hex(_ value: FedJSONObject, _ key: String, bytes: Int) throws -> Data {
        guard let data = FedRemotePairCodec.hex(try string(value, key), count: bytes) else { throw invalid }
        return data
    }
}
