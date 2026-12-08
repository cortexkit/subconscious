import Foundation

/// A failure to reset the local SubcFed identity. The codes are not exhaustive.
public struct FedIdentityResetError: LocalizedError, Equatable, Sendable {
    public let code: String
    public let errorDescription: String?

    public static let stateStoreInUse = Self("stateStoreInUse", "Close every owner of the SubcFed state store before resetting.")
    public static let stateStoreClosed = Self("stateStoreClosed", "Create a new SubcFed state store for the reset.")
    public static let stateStoreUnavailable = Self("stateStoreUnavailable", "Could not replace the SubcFed state on disk.")
    public static let keychainUnavailable = Self("keychainUnavailable", "Could not access or replace the SubcFed Noise key.")
    public static let overlappingKeychainItems = Self("overlappingKeychainItems", "The Noise and companion Keychain items must be distinct.")
    public static let pairingReceiptsUnavailable = Self("pairingReceiptsUnavailable", "Could not erase the old SubcFed remote-pair receipts.")
    public static let shareStoreUnavailable = Self("shareStoreUnavailable", "Could not erase the SubcFed share state.")

    private init(_ code: String, _ description: String) {
        self.code = code
        self.errorDescription = description
    }
}

public struct FedIdentityReset {
    private init() {}

    /// After account deletion, replaces the device's Noise X25519 key in place,
    /// removes old remote-pair receipts, and installs an empty state store bound
    /// to the new key. Returns the new 32-byte public key. If the Keychain item
    /// does not yet exist, uses ordinary first-load creation.
    ///
    /// Stop and tear down all `SubcFedClient` and rendezvous clients for the old
    /// identity, close their stores, and pass a fresh, unopened store pointing
    /// at the same directory. This operation acquires the store's exclusive
    /// lock itself and refuses an open store. Do not start clients during reset;
    /// a client that has not opened the store yet cannot be detected by the lock.
    /// The companion Ed25519 key is not accessed.
    ///
    /// The app must also clear saved computer pins, rendezvous credentials and
    /// any separate App Group share directory/ledger before enrolling again.
    /// Keychain and disk do not share a transaction: if reset throws, or is
    /// interrupted, do not enroll; retry reset with the clients still stopped.
    public static func replaceNoiseKey(
        keyStore: FedKeychainPrivateKeyStore, stateStore: FedSQLiteStateStore
    ) async throws -> Data {
        try await replaceNoiseKey(keyStore: keyStore, stateStore: stateStore) { oldKey in
            try FedKeychainRemotePairingStore().eraseReceipts(for: oldKey)
        }
    }

    static func replaceNoiseKey(
        keyStore: FedKeychainPrivateKeyStore, stateStore: FedSQLiteStateStore,
        eraseReceipts: @Sendable (Data) throws -> Void
    ) async throws -> Data {
        try await stateStore.replaceIdentity(keyStore: keyStore, eraseReceipts: eraseReceipts)
    }

    /// Erases the separately configured App Group share snapshot, ledger and
    /// staged payloads. Stop share operations in both the app and extension
    /// before calling, and keep them stopped until the new identity is ready.
    public static func eraseShareState(directory: FedShareDirectory, ledger: FedShareLedger) async throws {
        do {
            try await FedShareFiles.perform {
                try FedShareFiles.locked(at: directory.fileURL.appendingPathExtension("lock")) {
                    try FedShareFiles.remove([directory.fileURL])
                }
                try FedShareFiles.locked(at: ledger.lockURL) {
                    try FedShareFiles.remove([ledger.fileURL, ledger.payloadDirectoryURL])
                }
            }
        } catch {
            throw FedIdentityResetError.shareStoreUnavailable
        }
    }
}
