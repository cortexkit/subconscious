import Foundation
import Security

/// SubcFed owns the receipt, so app code and its dependencies cannot forge a
/// local match through the SDK API. This does not defend against hostile code
/// inside the embedding process, which shares the app's Keychain access.
/// A write must durably replace or delete only the record for that scope.
protocol FedRemotePairingStore: Sendable {
    func load(scope: String) throws -> Data?
    func replace(scope: String, record: Data?) throws
}

/// Default remote pairing storage. Records do not migrate to another device.
struct FedKeychainRemotePairingStore: FedRemotePairingStore {
    private func query(_ scope: String? = nil) -> [String: Any] {
        var attributes: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "io.cortexkit.subcfed.remote-pairing.v1",
            kSecUseDataProtectionKeychain as String: true,
        ]
        attributes[kSecAttrAccount as String] = scope
        return attributes
    }

    func load(scope: String) throws -> Data? {
        var query = query(scope)
        query[kSecReturnData as String] = true
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess, let value = result as? Data else { throw FedRemotePairingError.storageUnavailable }
        return value
    }

    func replace(scope: String, record: Data?) throws {
        let query = query(scope)
        guard let record else {
            let status = SecItemDelete(query as CFDictionary)
            guard status == errSecSuccess || status == errSecItemNotFound else {
                throw FedRemotePairingError.storageUnavailable
            }
            return
        }
        let update = [kSecValueData as String: record]
        var status = SecItemUpdate(query as CFDictionary, update as CFDictionary)
        if status == errSecItemNotFound {
            var item = query
            item[kSecValueData as String] = record
            item[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            status = SecItemAdd(item as CFDictionary, nil)
        }
        guard status == errSecSuccess else { throw FedRemotePairingError.storageUnavailable }
    }

    func eraseReceipts(for publicKey: Data) throws {
        var lookup = query()
        lookup[kSecReturnAttributes as String] = true
        lookup[kSecMatchLimit as String] = kSecMatchLimitAll
        var result: CFTypeRef?
        let status = SecItemCopyMatching(lookup as CFDictionary, &result)
        if status == errSecItemNotFound { return }
        guard status == errSecSuccess, let items = result as? [[String: Any]] else {
            throw FedRemotePairingError.storageUnavailable
        }
        let keyHex = publicKey.lowercaseHex
        for item in items {
            guard let scope = item[kSecAttrAccount as String] as? String else {
                throw FedRemotePairingError.storageUnavailable
            }
            guard FedRemotePairReceipt.scope(scope, namesIdentity: keyHex) else { continue }
            var removal = query(scope)
            removal[kSecAttrAccessGroup as String] = item[kSecAttrAccessGroup as String]
            let status = SecItemDelete(removal as CFDictionary)
            guard status == errSecSuccess || status == errSecItemNotFound else {
                throw FedRemotePairingError.storageUnavailable
            }
        }
    }
}

struct FedRemotePairReceipt: Codable, Equatable, Sendable {
    let windowID: Data
    let generation: UInt64
    let transcriptHash: Data
    let targetKey: Data
    let matched: Bool

    static let consumed = Data([0])

    // Keep the original account/device record and encoding for the single
    // flow. The suffix keeps batch scopes disjoint from legacy scopes (which
    // always end in a hex key), even if an account ID contains a colon.
    static func batchScope(_ scope: String, target: Data) -> String {
        "\(scope):\(target.lowercaseHex):batch"
    }

    static func scope(_ scope: String, namesIdentity keyHex: String) -> Bool {
        // Account IDs can contain colons, so examine the key components from
        // the end; the batch target may name a different device's Noise key.
        if scope.hasSuffix(":\(keyHex)") { return true }
        let components = scope.split(separator: ":", omittingEmptySubsequences: false)
        guard components.count >= 4, components.last == "batch",
              components[components.count - 3] == keyHex else { return false }
        let target = components[components.count - 2].utf8
        return target.count == 64 && target.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }

    static func load(_ record: Data?) throws -> Self? {
        guard let record, record != consumed else { return nil }
        guard let receipt = try? JSONDecoder().decode(Self.self, from: record), receipt.matched,
              receipt.windowID.count == 16, receipt.generation > 0,
              receipt.transcriptHash.count == 32, receipt.targetKey.count == 32 else {
            throw FedRemotePairingError.storageUnavailable
        }
        return receipt
    }

    var request: FedFrame {
        FedFrame(type: FedRemotePairCodec.status, fields: [
            "window_id": .string(windowID.lowercaseHex), "generation": .string(String(generation)),
            "transcript_hash": .string(transcriptHash.lowercaseHex),
        ])
    }
}
